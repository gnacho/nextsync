//! Autostart registration (Task 5.6).
//!
//! Mirrors `core/autostart.py` (v0.4.0): a single `.desktop` entry in
//! `$XDG_CONFIG_HOME/autostart` (`~/.config/autostart` by default) asks GNOME
//! to launch the app at login with `--background`. The launcher binary comes
//! from `$NEXTSYNC_LAUNCHER` when set (shell-quoted, as the Python does with
//! `shlex.quote`), falling back to `nextsync`.
//!
//! # Deviations from `autostart.py` (motivated)
//!
//! - **`set_enabled` returns `io::Result<()>`** instead of raising; the
//!   idempotent unlink treats a missing file as success (the Python's
//!   `unlink(missing_ok=True)`).
//! - **`command()` is public** (the Python `_command` is private) so tests
//!   and the Settings UI can render the exact `Exec=` value.
//! - **POSIX shell quoting is implemented inline** (the repo avoids adding
//!   dependencies); it matches Python's `shlex.quote` for the safe charset
//!   and single-quotes everything else.
//! - **`is_enabled` reports `path.is_file()`**: the Python had no getter and
//!   the `.desktop` presence is the source of truth.
//!
//! # Flatpak
//!
//! Inside the sandbox `$XDG_CONFIG_HOME` is private to the app and the desktop
//! never reads it, so the entry is requested from the
//! `org.freedesktop.portal.Background` portal instead, which writes it on the
//! host. The portal has no getter: its last answer is what gets stored.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use gio::prelude::*;

use crate::storage::config::{ConfigError, ConfigStore};
use crate::util::paths;

/// Application ID, used for the autostart file name and the desktop icon.
pub const APP_ID: &str = "io.github.gnacho.nextsync";

const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const BACKGROUND_INTERFACE: &str = "org.freedesktop.portal.Background";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
/// The portal may be waiting for the user to answer a permission dialog.
const PORTAL_ANSWER_TIMEOUT: Duration = Duration::from_secs(300);

/// Arguments of `Background.RequestBackground`: no parent window and the
/// options vardict. Flatpak turns `commandline` into a `flatpak run` line.
fn background_request(enabled: bool) -> glib::Variant {
    let commandline = vec!["nextsync".to_string(), "--background".to_string()];
    let options: HashMap<String, glib::Variant> = HashMap::from([
        ("autostart".to_string(), enabled.to_variant()),
        ("commandline".to_string(), commandline.to_variant()),
    ]);
    (String::new(), options).to_variant()
}

/// Read a `Request.Response` signal: whether autostart is now on, or `None`
/// when the portal could not tell.
fn background_answer(response: &glib::Variant) -> Option<bool> {
    let (code, results) = response.get::<(u32, HashMap<String, glib::Variant>)>()?;
    match code {
        0 => results.get("autostart")?.get::<bool>(),
        // The user, or the stored permission, said no.
        1 => Some(false),
        _ => None,
    }
}

/// What the switch has to show after asking for `wanted`. Without an answer
/// nothing is known to have changed, so it goes back.
pub fn settled_autostart(wanted: bool, answer: Option<bool>) -> bool {
    answer.unwrap_or(!wanted)
}

/// Ask the Background portal to turn autostart on or off. Must run on a GLib
/// main context.
pub async fn request_portal_autostart(enabled: bool) -> Option<bool> {
    match call_background_portal(enabled).await {
        Ok(answer) => answer,
        Err(error) => {
            eprintln!("nextsync: the background portal request failed: {error}");
            None
        }
    }
}

async fn call_background_portal(enabled: bool) -> Result<Option<bool>, glib::Error> {
    let connection = gio::bus_get_future(gio::BusType::Session).await?;
    let (sender, receiver) = async_channel::unbounded();
    // Subscribed before the call so a quick answer is not lost.
    let _subscription = connection.subscribe_to_signal(
        Some(PORTAL_NAME),
        Some(REQUEST_INTERFACE),
        Some("Response"),
        None,
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let _ = sender.try_send((signal.object_path.to_string(), signal.parameters.clone()));
        },
    );
    let reply = connection
        .call_future(
            Some(PORTAL_NAME),
            PORTAL_PATH,
            BACKGROUND_INTERFACE,
            "RequestBackground",
            Some(&background_request(enabled)),
            None,
            gio::DBusCallFlags::NONE,
            -1,
        )
        .await?;
    let Some(handle) = reply.try_child_value(0) else {
        return Ok(None);
    };
    let answer = glib::future_with_timeout(PORTAL_ANSWER_TIMEOUT, async {
        while let Ok((path, parameters)) = receiver.recv().await {
            if handle.str() == Some(path.as_str()) {
                return background_answer(&parameters);
            }
        }
        None
    })
    .await;
    Ok(answer.ok().flatten())
}

/// Store the autostart preference.
pub fn store_autostart(store: &ConfigStore, enabled: bool) -> Result<(), ConfigError> {
    let saved = store.load().and_then(|mut config| {
        config.general.autostart = enabled;
        store.save(&config)
    });
    if let Err(error) = &saved {
        eprintln!("nextsync: could not save the autostart preference: {error}");
    }
    saved
}

/// Owns the autostart `.desktop` entry for the current user.
pub struct AutostartManager {
    path: PathBuf,
}

impl AutostartManager {
    /// Create a manager for the given desktop file, defaulting to
    /// `~/.config/autostart/io.github.gnacho.nextsync.desktop`.
    pub fn new(desktop_path: Option<PathBuf>) -> Self {
        let path = desktop_path
            .unwrap_or_else(|| paths::autostart_dir().join(format!("{APP_ID}.desktop")));
        Self { path }
    }

    /// The `Exec=` value: the launcher from `$NEXTSYNC_LAUNCHER` (shell
    /// quoted) or `nextsync`, always with `--background`. Matches the
    /// Python `_command`.
    pub fn command(&self) -> String {
        match env::var("NEXTSYNC_LAUNCHER") {
            Ok(launcher) if !launcher.is_empty() => {
                format!("{} --background", shell_quote(&launcher))
            }
            _ => "nextsync --background".to_string(),
        }
    }

    /// Enable (write) or disable (unlink) the autostart entry. The file is
    /// written atomically (tmp + rename) with the exact fields of the
    /// Python `set_enabled`.
    pub fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        if !enabled {
            return match fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            };
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=NextSync\n\
             Exec={}\n\
             Icon={APP_ID}\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n\
             StartupNotify=false\n\
             \n",
            self.command()
        );
        let temporary = self.path.with_extension("tmp");
        fs::write(&temporary, content)?;
        fs::rename(&temporary, &self.path)
    }

    /// Write the entry when the preference is on and there is none. It is on by
    /// default, so a new installation has the preference before the entry
    /// (#399). One that is there stays as it is: the desktop may have edited it.
    pub fn ensure(&self, preferred: bool) -> io::Result<()> {
        if !preferred || fs::symlink_metadata(&self.path).is_ok() {
            return Ok(());
        }
        self.set_enabled(true)
    }

    /// Whether the autostart entry currently exists.
    pub fn is_enabled(&self) -> bool {
        self.path.is_file()
    }
}

/// POSIX shell single-quoting equivalent to Python's `shlex.quote` for the
/// "safe" character set: alphanumerics plus `_@%+=:,./-` are left alone,
/// everything else is wrapped in single quotes with `'` escaped as `'\''`.
fn shell_quote(value: &str) -> String {
    let safe = !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-')
        });
    if safe {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    /// Environment variables are process-global state; tests that touch them
    /// must not run concurrently (shared with the paths tests).
    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        crate::util::test_env::lock()
    }

    fn restore_env(previous: Option<OsString>) {
        match previous {
            Some(value) => env::set_var("NEXTSYNC_LAUNCHER", value),
            None => env::remove_var("NEXTSYNC_LAUNCHER"),
        }
    }

    #[test]
    fn ensure_writes_only_a_missing_entry_that_is_wanted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("autostart/entry.desktop");
        let manager = AutostartManager::new(Some(path.clone()));

        manager.ensure(false).unwrap();
        assert!(!manager.is_enabled());

        manager.ensure(true).unwrap();
        assert!(manager.is_enabled());

        fs::write(&path, "X-GNOME-Autostart-enabled=false\n").unwrap();
        manager.ensure(true).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "X-GNOME-Autostart-enabled=false\n"
        );
    }

    #[test]
    fn command_defaults_to_nextsync_when_unset() {
        let _env = lock_env();
        let previous = env::var_os("NEXTSYNC_LAUNCHER");
        env::remove_var("NEXTSYNC_LAUNCHER");
        let manager = AutostartManager::new(None);
        assert_eq!(manager.command(), "nextsync --background");
        restore_env(previous);
    }

    #[test]
    fn command_defaults_to_nextsync_when_empty() {
        let _env = lock_env();
        let previous = env::var_os("NEXTSYNC_LAUNCHER");
        env::set_var("NEXTSYNC_LAUNCHER", "");
        let manager = AutostartManager::new(None);
        assert_eq!(manager.command(), "nextsync --background");
        restore_env(previous);
    }

    #[test]
    fn command_respects_launcher_env_var() {
        let _env = lock_env();
        let previous = env::var_os("NEXTSYNC_LAUNCHER");
        env::set_var("NEXTSYNC_LAUNCHER", "/opt/nextsync/nextsync");
        let manager = AutostartManager::new(None);
        assert_eq!(manager.command(), "/opt/nextsync/nextsync --background");
        restore_env(previous);
    }

    #[test]
    fn command_quotes_launcher_with_spaces() {
        let _env = lock_env();
        let previous = env::var_os("NEXTSYNC_LAUNCHER");
        env::set_var("NEXTSYNC_LAUNCHER", "/opt/next sync/run");
        let manager = AutostartManager::new(None);
        assert_eq!(manager.command(), "'/opt/next sync/run' --background");
        restore_env(previous);
    }

    #[test]
    fn set_enabled_true_writes_desktop_file() {
        let _env = lock_env();
        let previous = env::var_os("NEXTSYNC_LAUNCHER");
        env::set_var("NEXTSYNC_LAUNCHER", "/opt/nextsync/nextsync");
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("autostart")
            .join("io.github.gnacho.nextsync.desktop");
        let manager = AutostartManager::new(Some(path.clone()));
        manager.set_enabled(true).unwrap();
        assert!(path.is_file());
        assert!(manager.is_enabled());
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("[Desktop Entry]\n"));
        assert!(content.contains("Exec=/opt/nextsync/nextsync --background\n"));
        assert!(content.contains("Icon=io.github.gnacho.nextsync\n"));
        assert!(content.contains("X-GNOME-Autostart-enabled=true\n"));
        assert!(content.ends_with("StartupNotify=false\n\n"));
        restore_env(previous);
    }

    #[test]
    fn set_enabled_false_removes_desktop_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("io.github.gnacho.nextsync.desktop");
        let manager = AutostartManager::new(Some(path.clone()));
        manager.set_enabled(true).unwrap();
        manager.set_enabled(false).unwrap();
        assert!(!path.exists());
        assert!(!manager.is_enabled());
    }

    #[test]
    fn set_enabled_false_is_idempotent_on_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("io.github.gnacho.nextsync.desktop");
        let manager = AutostartManager::new(Some(path.clone()));
        manager.set_enabled(false).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn set_enabled_true_writes_atomically_via_tmp_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("io.github.gnacho.nextsync.desktop");
        let manager = AutostartManager::new(Some(path.clone()));
        manager.set_enabled(true).unwrap();
        assert!(!path.with_extension("tmp").exists());
        assert!(path.is_file());
    }

    #[test]
    fn portal_request_asks_for_autostart_in_the_background() {
        for enabled in [true, false] {
            let request = background_request(enabled);
            assert_eq!(request.type_().as_str(), "(sa{sv})");
            let (window, options) = request
                .get::<(String, HashMap<String, glib::Variant>)>()
                .unwrap();
            assert_eq!(window, "");
            assert_eq!(options["autostart"].get::<bool>(), Some(enabled));
            assert_eq!(
                options["commandline"].get::<Vec<String>>().unwrap(),
                ["nextsync", "--background"]
            );
        }
    }

    fn response(code: u32, autostart: Option<bool>) -> glib::Variant {
        let results: HashMap<String, glib::Variant> = autostart
            .map(|value| ("autostart".to_string(), value.to_variant()))
            .into_iter()
            .collect();
        (code, results).to_variant()
    }

    #[test]
    fn portal_answer_reports_the_real_state() {
        assert_eq!(background_answer(&response(0, Some(true))), Some(true));
        assert_eq!(background_answer(&response(0, Some(false))), Some(false));
        assert_eq!(background_answer(&response(1, Some(false))), Some(false));
        assert_eq!(background_answer(&response(1, None)), Some(false));
        assert_eq!(background_answer(&response(2, Some(false))), None);
        assert_eq!(background_answer(&response(0, None)), None);
        assert_eq!(background_answer(&true.to_variant()), None);
    }

    #[test]
    fn switch_never_shows_an_unconfirmed_change() {
        assert!(!settled_autostart(true, Some(false)));
        assert!(settled_autostart(true, Some(true)));
        assert!(!settled_autostart(true, None));
        assert!(settled_autostart(false, None));
    }

    #[test]
    fn default_path_lives_under_autostart_dir() {
        let _env = lock_env();
        let previous = env::var_os("XDG_CONFIG_HOME");
        env::set_var("XDG_CONFIG_HOME", "/tmp/nxs-cfg");
        let manager = AutostartManager::new(None);
        assert!(manager
            .path
            .starts_with(PathBuf::from("/tmp/nxs-cfg/autostart")));
        match previous {
            Some(value) => env::set_var("XDG_CONFIG_HOME", value),
            None => env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}

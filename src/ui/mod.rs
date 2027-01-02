//! GTK4/libadwaita user interface. Fase 5.

use crate::nextcloud::api::{OpenCloudSpace, OpenCloudSpaceKind};
use crate::util::i18n::t;

/// Label of an OpenCloud space in the Add Folder selector (issue #333).
///
/// Received shares say so: the option mirrors somebody else's folder, and the
/// remote folder list below starts from it, which is otherwise easy to miss.
pub(crate) fn opencloud_space_choice_label(space: &OpenCloudSpace) -> String {
    match space.kind {
        OpenCloudSpaceKind::Share => format!("{} ({})", space.label(), t("shared")),
        _ => space.label(),
    }
}

/// A toast for text that may have a path in it, whose `&` is not markup.
pub(crate) fn plain_toast(message: &str) -> libadwaita::Toast {
    let toast = libadwaita::Toast::new("");
    toast.set_use_markup(false);
    toast.set_title(message);
    toast
}

pub mod about;
pub mod activity;
pub mod conflict_resolver;
pub mod deletion_presence;
pub mod deletion_restore;
pub(crate) mod file_chooser;
pub mod folder_emblems;
pub mod folder_status;
pub mod main_window;
pub(crate) mod open;
pub mod pending_changes;
pub mod safety_review;
pub mod server_trash;
pub mod settings;
pub mod setup;
pub mod startup_error;
pub mod tray;
pub mod tray_state;

#[cfg(test)]
pub(crate) mod test_helpers {
    use std::sync::mpsc;
    use std::sync::OnceLock;

    /// Run a GTK smoke test on a single shared worker thread, skipping when no
    /// display is available. With `NEXTSYNC_TEST_REQUIRE_DISPLAY` set, as in
    /// CI, a missing display is a failure: a skipped test reports `ok`.
    ///
    /// GTK is single-threaded, so two plain `#[test]`s that call
    /// `gtk4::init()` conflict (the second panics with "Attempted to
    /// initialize GTK from two different threads"). This mirrors
    /// `gtk4::test_synced` but tolerates an unavailable display instead of
    /// panicking. All GTK smoke tests must go through this helper.
    pub(crate) fn gtk_smoke(function: impl FnOnce() + Send + std::panic::UnwindSafe + 'static) {
        static WORKER: OnceLock<glib::ThreadPool> = OnceLock::new();
        static AVAILABLE: OnceLock<bool> = OnceLock::new();

        let pool = WORKER.get_or_init(|| {
            let pool = glib::ThreadPool::exclusive(1)
                .expect("could not create the GTK test worker thread");
            let (tx, rx) = mpsc::sync_channel(1);
            pool.push(move || {
                let _ = tx.send(gtk4::init().is_ok());
            })
            .expect("could not schedule GTK initialization");
            let available = rx.recv().expect("GTK initialization did not answer");
            let _ = AVAILABLE.set(available);
            pool
        });

        if !*AVAILABLE.get_or_init(|| false) {
            assert!(
                std::env::var_os("NEXTSYNC_TEST_REQUIRE_DISPLAY").is_none(),
                "no display available, and NEXTSYNC_TEST_REQUIRE_DISPLAY is set"
            );
            eprintln!("skipped: no display available");
            return;
        }

        let (tx, rx) = mpsc::sync_channel(1);
        pool.push(move || {
            let _ = tx.send(std::panic::catch_unwind(function));
        })
        .expect("could not schedule the GTK test");
        if let Ok(Err(payload)) = rx.recv() {
            std::panic::resume_unwind(payload);
        }
    }
}

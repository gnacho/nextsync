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

// libadwaita reads row titles and subtitles, and toasts, as Pango markup by
// default. Text with a file name, a folder, an account or a server answer in it
// goes through these (issue #405). The text is set after the row exists: a
// builder hands it to the label before markup is off, which logs a warning.

/// A row without markup. Set its subtitle with `set_subtitle`.
pub(crate) fn plain_row(title: &str) -> libadwaita::ActionRow {
    use libadwaita::prelude::*;
    let row = libadwaita::ActionRow::builder().use_markup(false).build();
    row.set_title(title);
    row
}

pub(crate) fn plain_expander_row(title: &str) -> libadwaita::ExpanderRow {
    use libadwaita::prelude::*;
    let row = libadwaita::ExpanderRow::builder().use_markup(false).build();
    row.set_title(title);
    row
}

/// A row that only lists one path.
pub(crate) fn path_row(path: &str) -> libadwaita::ActionRow {
    use libadwaita::prelude::*;
    let row = plain_row(path);
    row.set_activatable(false);
    row.set_selectable(false);
    row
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
pub(crate) mod remote_picker;
pub mod safety_review;
pub mod server_trash;
pub mod settings;
pub mod setup;
pub mod startup_error;
pub mod tray;
pub mod tray_state;

#[cfg(test)]
mod tests {
    use super::test_helpers::{assert_shown, gtk_smoke, hostile_names};
    use libadwaita::prelude::*;

    #[test]
    fn rows_show_names_literally() {
        gtk_smoke(|| {
            libadwaita::init().unwrap();
            for name in hostile_names() {
                let row = super::plain_row(&name);
                row.set_subtitle(&name);
                assert_shown(row.upcast_ref(), std::slice::from_ref(&name));
                assert_shown(super::path_row(&name).upcast_ref(), &[name]);
            }
        });
    }

    #[test]
    fn expander_rows_show_names_literally() {
        gtk_smoke(|| {
            libadwaita::init().unwrap();
            for name in hostile_names() {
                let row = super::plain_expander_row(&name);
                row.set_subtitle(&format!("sub {name}"));
                assert_shown(row.upcast_ref(), &[name.clone(), format!("sub {name}")]);
            }
        });
    }

    #[test]
    fn toasts_show_names_literally() {
        gtk_smoke(|| {
            libadwaita::init().unwrap();
            for name in hostile_names() {
                let overlay = libadwaita::ToastOverlay::new();
                overlay.add_toast(super::plain_toast(&name));
                assert_shown(overlay.upcast_ref(), &[name]);
            }
        });
    }

    /// The space selectors list names the server chose.
    #[test]
    fn combo_rows_show_names_literally() {
        gtk_smoke(|| {
            libadwaita::init().unwrap();
            for name in hostile_names() {
                let combo = libadwaita::ComboRow::new();
                combo.set_model(Some(&gtk4::StringList::new(&[name.as_str()])));
                let window = libadwaita::Window::new();
                window.set_content(Some(&combo));
                window.present();
                assert_shown(combo.upcast_ref(), &[name]);
                window.destroy();
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use std::sync::mpsc;
    use std::sync::OnceLock;

    use gtk4::prelude::*;

    /// A loopback WebDAV server whose root holds `folders`. Returns its URL.
    pub(crate) fn dav_server(folders: &[&str]) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let folders: Vec<String> = folders.iter().map(|name| name.to_string()).collect();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                // The whole request: closing with part of the body unread
                // resets the connection and loses the answer.
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                while !is_complete(&request) {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let listing;
                let (status, body) = if request.starts_with(b"PROPFIND") {
                    listing = listing_of(&request, &folders);
                    ("207 Multi-Status", listing.as_str())
                } else if request.starts_with(b"GET /graph/v1.0/me ") {
                    ("200 OK", r#"{"id":"alice"}"#)
                } else if request.starts_with(b"GET /graph/v1.0/drives ") {
                    let drives = r#"{"value":[{"id":"one","name":"One","driveType":"project"},
                        {"id":"two","name":"Two","driveType":"project"}]}"#;
                    ("200 OK", drives)
                } else {
                    ("404 Not Found", "")
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    }

    /// The multistatus of `folders` under the path the PROPFIND asked for.
    fn listing_of(request: &[u8], folders: &[String]) -> String {
        let text = String::from_utf8_lossy(request);
        let root = text.split_whitespace().nth(1).unwrap_or("/");
        let entries: String = folders
            .iter()
            .map(|name| {
                format!(
                    "<d:response><d:href>{root}{name}/</d:href>\
                     <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype>\
                     </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
                )
            })
            .collect();
        multistatus(&entries)
    }

    pub(crate) fn multistatus(entries: &str) -> String {
        format!("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\">{entries}</d:multistatus>")
    }

    /// The multistatus entry of a file of `size` bytes.
    pub(crate) fn file_entry(path: &str, size: u64) -> String {
        format!(
            "<d:response><d:href>{path}</d:href><d:propstat><d:prop><d:resourcetype/>\
             <d:getcontentlength>{size}</d:getcontentlength></d:prop>\
             <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        )
    }

    /// A loopback server that answers each whole request with the status and
    /// body of `answer`, and then reports its request line.
    pub(crate) fn http_server(
        answer: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> (String, mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (lines, received) = mpsc::channel();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                while !is_complete(&request) {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let (status, body) = answer(&request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = lines.send(request.lines().next().unwrap_or_default().to_string());
            }
        });
        (url, received)
    }

    /// A loopback HTTPS server with a self-signed certificate. Returns its URL.
    pub(crate) fn self_signed_server() -> String {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        use std::io::Read;
        let certificate = &include_bytes!("fixtures/self-signed-cert.der")[..];
        let key = &include_bytes!("fixtures/self-signed-key.der")[..];
        let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(certificate)],
                PrivatePkcs8KeyDer::from(key).into(),
            )
            .unwrap();
        let config = std::sync::Arc::new(config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let session = rustls::ServerConnection::new(config.clone()).unwrap();
                let _ = rustls::StreamOwned::new(session, stream).read(&mut [0_u8; 1024]);
            }
        });
        url
    }

    fn is_complete(request: &[u8]) -> bool {
        let text = String::from_utf8_lossy(request).to_ascii_lowercase();
        let Some((headers, body)) = text.split_once("\r\n\r\n") else {
            return false;
        };
        let length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        body.len() >= length
    }

    /// Every widget below `root`, itself included.
    pub(crate) fn descendants(root: &gtk4::Widget) -> Vec<gtk4::Widget> {
        let mut all = vec![root.clone()];
        let mut child = root.first_child();
        while let Some(widget) = child {
            all.extend(descendants(&widget));
            child = widget.next_sibling();
        }
        all
    }

    /// The text of every label below `root`.
    pub(crate) fn label_texts(root: &gtk4::Widget) -> Vec<String> {
        descendants(root)
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk4::Label>().ok())
            .map(|label| label.text().to_string())
            .collect()
    }

    /// Names that break, or are changed by, a widget reading them as markup.
    pub(crate) fn hostile_names() -> Vec<String> {
        ["a&b", "<b>x</b>", "a<b", "&amp;", &"n".repeat(300)]
            .map(str::to_string)
            .to_vec()
    }

    /// Each of `texts` is on screen exactly as written.
    pub(crate) fn assert_shown(root: &gtk4::Widget, texts: &[String]) {
        let shown = label_texts(root);
        for text in texts {
            assert!(shown.contains(text), "{text:?} not in {shown:?}");
        }
    }

    /// The entry row below `root` whose title starts with `title`.
    pub(crate) fn entry_row(root: &gtk4::Widget, title: &str) -> libadwaita::EntryRow {
        use libadwaita::prelude::*;
        descendants(root)
            .into_iter()
            .filter_map(|widget| widget.downcast::<libadwaita::EntryRow>().ok())
            .find(|row| row.title().starts_with(title))
            .expect("no such entry row")
    }

    /// Run the main loop until `done` answers true, for at most half a minute.
    pub(crate) fn pump_until(done: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !done() && std::time::Instant::now() < deadline {
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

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

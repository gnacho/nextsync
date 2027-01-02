//! Opening files, folders and links in other applications.
//!
//! Every such launch goes through here, with the window it was asked from:
//! GTK builds the launch context from it (or hands it to the portal), which
//! is what carries the activation token that lets the other application come
//! to the front (issue #468).

use std::path::Path;

use gtk4::prelude::*;

/// The window a widget is in, to parent what is launched from it.
pub(crate) fn window_of(widget: &impl IsA<gtk4::Widget>) -> Option<gtk4::Window> {
    widget.root().and_downcast::<gtk4::Window>()
}

/// Open a file or folder with its default application. The path is turned
/// into a URI by GIO, so `#`, `%` and the like stay part of the name.
pub(crate) fn open_path(parent: Option<&gtk4::Window>, path: &Path) {
    let file = gio::File::for_path(path);
    #[cfg(test)]
    recorded::push(file.uri().as_str(), parent);
    #[cfg(not(test))]
    {
        let parent_for_error = parent.cloned();
        gtk4::FileLauncher::new(Some(&file)).launch(
            parent,
            gio::Cancellable::NONE,
            move |result| report(parent_for_error.as_ref(), result),
        );
    }
}

/// Open a link in the default browser.
pub(crate) fn open_url(parent: Option<&gtk4::Window>, url: &str) {
    #[cfg(test)]
    recorded::push(url, parent);
    #[cfg(not(test))]
    {
        let parent_for_error = parent.cloned();
        gtk4::UriLauncher::new(url).launch(parent, gio::Cancellable::NONE, move |result| {
            report(parent_for_error.as_ref(), result)
        });
    }
}

/// Show why a launch failed. The message comes from GLib or GTK, already
/// translated. Closing the application chooser is not a failure.
#[cfg_attr(test, allow(dead_code))]
fn report(parent: Option<&gtk4::Window>, result: Result<(), glib::Error>) {
    let Err(error) = result else {
        return;
    };
    if error.matches(gtk4::DialogError::Dismissed) || error.matches(gtk4::DialogError::Cancelled) {
        return;
    }
    eprintln!("nextsync: could not open: {error}");
    gtk4::AlertDialog::builder()
        .message(error.message())
        .build()
        .show(parent);
}

/// What the launches asked for during a test, instead of starting anything.
#[cfg(test)]
pub(crate) mod recorded {
    use std::cell::RefCell;

    thread_local! {
        static OPENED: RefCell<Vec<(String, Option<gtk4::Window>)>> =
            const { RefCell::new(Vec::new()) };
    }

    pub(super) fn push(uri: &str, parent: Option<&gtk4::Window>) {
        OPENED.with(|opened| opened.borrow_mut().push((uri.to_string(), parent.cloned())));
    }

    pub(crate) fn take() -> Vec<(String, Option<gtk4::Window>)> {
        OPENED.with(|opened| opened.take())
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    fn sources(directory: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }

    /// Issue #468: a launch made anywhere else would have no parent window.
    #[test]
    fn every_launch_goes_through_this_module() {
        let mut files = Vec::new();
        sources(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let this = Path::new("ui").join("open.rs");
        let forbidden = [
            "launch_default_for_uri",
            "FileLauncher",
            "UriLauncher",
            "show_uri",
            "AppInfo",
            "xdg-open",
        ];
        for file in files.iter().filter(|file| !file.ends_with(&this)) {
            let text = std::fs::read_to_string(file).unwrap();
            for name in forbidden {
                assert!(!text.contains(name), "{} uses {name}", file.display());
            }
        }
        // Nor may a caller of this module leave the window out.
        for file in &files {
            let text = std::fs::read_to_string(file).unwrap();
            let text: String = text.split_whitespace().collect();
            for call in ["open_path", "open_url"] {
                let without = format!("{call}(None,");
                assert!(
                    file.ends_with(&this) || !text.contains(&without),
                    "{} calls {call} without a window",
                    file.display()
                );
            }
        }
        // The real launches are compiled out of tests, so pin that they
        // hand the window over.
        let own =
            std::fs::read_to_string(files.iter().find(|f| f.ends_with(&this)).unwrap()).unwrap();
        let own: String = own.split_whitespace().collect();
        let code = own.split("#[cfg(test)]modtests").next().unwrap();
        assert!(code.contains("FileLauncher::new(Some(&file)).launch(parent,"));
        assert!(code.contains("UriLauncher::new(url).launch(parent,"));
    }
}

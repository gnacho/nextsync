//! Shared behaviour of the native file choosers.

use gtk4::prelude::*;

/// One open file chooser, from the click until its callback is done.
///
/// A chooser without a parent is an unrelated window for the compositor: it
/// opens behind the app, `modal` has nothing to block, and every further click
/// opens one more (#365). This finds the parent and keeps the widget that
/// opened the chooser insensitive until the guard is dropped, so move it into
/// the callback.
pub(crate) struct OpenChooser {
    trigger: gtk4::Widget,
    parent: Option<gtk4::Window>,
}

impl OpenChooser {
    pub(crate) fn from(trigger: &impl IsA<gtk4::Widget>) -> Self {
        let trigger = trigger.clone().upcast::<gtk4::Widget>();
        let parent = trigger.root().and_downcast::<gtk4::Window>();
        trigger.set_sensitive(false);
        Self { trigger, parent }
    }

    pub(crate) fn parent(&self) -> Option<gtk4::Window> {
        self.parent.clone()
    }
}

impl Drop for OpenChooser {
    fn drop(&mut self) {
        self.trigger.set_sensitive(true);
    }
}

/// Present a folder chooser and write the selection into the entry row.
pub(crate) fn choose_folder(
    trigger: &impl IsA<gtk4::Widget>,
    entry: libadwaita::EntryRow,
    title: &str,
) {
    let chooser = OpenChooser::from(trigger);
    let dialog = gtk4::FileDialog::builder().title(title).modal(true).build();
    dialog.select_folder(
        chooser.parent().as_ref(),
        None::<&gio::Cancellable>,
        move |result| {
            let _open = chooser;
            if let Ok(file) = result {
                if let Some(path) = file.path() {
                    entry.set_text(&path.to_string_lossy());
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chooser_belongs_to_its_window_and_opens_only_once() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let button = gtk4::Button::new();
            let window = gtk4::Window::new();
            window.set_child(Some(&button));

            let chooser = OpenChooser::from(&button);
            assert_eq!(chooser.parent().as_ref(), Some(&window));
            assert!(!button.is_sensitive(), "a second click must do nothing");

            drop(chooser);
            assert!(button.is_sensitive(), "usable again once it closes");
        });
    }
}

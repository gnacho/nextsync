//! The remote-folder picker of the two Add Folder dialogs.
//!
//! It marks the folders the account already synchronizes and proposes the
//! first one it does not. It never forbids a choice: the entry next to it
//! stays the source of truth.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita::prelude::*;

use crate::nextcloud::api::ApiError;
use crate::storage::config::normalize_remote_path;
use crate::util::i18n::t;

/// How a remote folder relates to the ones already synchronized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncState {
    Free,
    Synced,
    /// It lies inside a synchronized folder.
    Inside,
    /// A synchronized folder lies inside it.
    Contains,
}

/// The path components, so that slashes at either end do not matter. Case and
/// encoding are compared as they are: the server tells them apart.
fn segments(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect()
}

fn sync_state(candidate: &str, synced: &[String]) -> SyncState {
    let candidate = segments(candidate);
    let synced: Vec<Vec<&str>> = synced.iter().map(|path| segments(path)).collect();
    if synced.contains(&candidate) {
        SyncState::Synced
    } else if synced.iter().any(|path| candidate.starts_with(path)) {
        SyncState::Inside
    } else if synced.iter().any(|path| path.starts_with(&candidate)) {
        SyncState::Contains
    } else {
        SyncState::Free
    }
}

/// The remote paths synchronized within `space`. `folders` are the account's
/// `(remote_path, space_id)` pairs; Nextcloud has no spaces, so `None` takes
/// them all.
fn synced_paths(folders: &[(String, Option<String>)], space: Option<&str>) -> Vec<String> {
    folders
        .iter()
        .filter(|(_, folder_space)| space.is_none() || folder_space.as_deref() == space)
        .map(|(path, _)| path.clone())
        .collect()
}

/// The first folder that shares nothing with a synchronized one and that the
/// app accepts: a server allows names such as `C#` that it refuses.
fn suggestion(candidates: &[String], synced: &[String]) -> Option<usize> {
    candidates.iter().position(|candidate| {
        sync_state(candidate, synced) == SyncState::Free && normalize_remote_path(candidate).is_ok()
    })
}

/// Why a folder or space list is empty. A refused certificate is named
/// (issue #513); anything else reads as `otherwise`.
pub(crate) fn listing_failure(error: Option<&ApiError>, otherwise: &str) -> String {
    match error {
        Some(error @ ApiError::Certificate) => error.message(),
        _ => otherwise.to_string(),
    }
}

/// Refuse a remote folder nobody named (`typed` empty) when the one the dialog
/// would take instead overlaps a synchronized one. What the user writes or
/// picks is accepted as it is.
pub(crate) fn check_default_remote(
    typed: &str,
    default: &str,
    configured: &[(String, Option<String>)],
    space: Option<&str>,
) -> Result<(), &'static str> {
    if typed.trim().is_empty()
        && sync_state(default, &synced_paths(configured, space)) != SyncState::Free
    {
        return Err(t(
            "The default remote folder would overlap one you already synchronize. Choose a remote folder.",
        ));
    }
    Ok(())
}

fn note(state: SyncState) -> Option<&'static str> {
    match state {
        SyncState::Free => None,
        SyncState::Synced => Some(t("Already synced")),
        SyncState::Inside => Some(t("Inside a synced folder")),
        SyncState::Contains => Some(t("Contains a synced folder")),
    }
}

/// A button that opens the list of remote folders and fills `entry`.
///
/// Not a `GtkDropDown`: it selects its first item on its own, which filled the
/// entry with that folder whether or not it was already synchronized.
#[derive(Clone)]
pub(crate) struct RemotePicker {
    list: gtk4::ListBox,
    entry: libadwaita::EntryRow,
    configured: Rc<Vec<(String, Option<String>)>>,
    names: Rc<RefCell<Vec<String>>>,
    initial: Rc<str>,
    /// The entry text the picker may replace: what it found or wrote there.
    /// Anything else was typed by the user and is kept.
    replaceable: Rc<RefCell<Option<String>>>,
}

impl RemotePicker {
    /// Add the picker to `entry`. `keep_entry` protects the text already there
    /// (the dialog being shown again with what the user had entered).
    pub(crate) fn new(
        entry: &libadwaita::EntryRow,
        configured: Vec<(String, Option<String>)>,
        keep_entry: bool,
    ) -> Self {
        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::None);
        let scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(320)
            .min_content_width(260)
            .child(&list)
            .build();
        let popover = gtk4::Popover::builder().child(&scroll).build();
        let button = gtk4::MenuButton::builder()
            .icon_name("pan-down-symbolic")
            .tooltip_text(t("Choose an existing remote folder"))
            .valign(gtk4::Align::Center)
            .css_classes(["flat"])
            .popover(&popover)
            .build();
        entry.add_suffix(&button);

        let initial: Rc<str> = entry.text().as_str().into();
        let picker = Self {
            list,
            entry: entry.clone(),
            configured: Rc::new(configured),
            names: Rc::default(),
            replaceable: Rc::new(RefCell::new((!keep_entry).then(|| initial.to_string()))),
            initial,
        };
        let names = picker.names.clone();
        let replaceable = picker.replaceable.clone();
        let entry = picker.entry.clone();
        let popover = popover.downgrade();
        picker.list.connect_row_activated(move |_, row| {
            let Some(name) = names.borrow().get(row.index() as usize).cloned() else {
                return;
            };
            entry.set_text(&name);
            replaceable.replace(Some(name));
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
        });
        picker
    }

    /// Show the `folders` of `space` (`None` on Nextcloud) and propose the
    /// first one that is not synchronized. Returns what the dialog should say
    /// about the list, empty when there is nothing to say.
    pub(crate) fn fill(&self, folders: &[String], space: Option<&str>) -> &'static str {
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        let synced = synced_paths(&self.configured, space);
        // Shown and written without the leading slash (issue #91); the stored
        // value normalizes back to a path.
        let names: Vec<String> = folders
            .iter()
            .map(|folder| folder.trim_start_matches('/').to_string())
            .collect();
        for name in &names {
            let content = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
            let label = gtk4::Label::builder()
                .label(name)
                .tooltip_text(name)
                .ellipsize(gtk4::pango::EllipsizeMode::Middle)
                .max_width_chars(40)
                .xalign(0.0)
                .build();
            content.append(&label);
            if let Some(text) = note(sync_state(name, &synced)) {
                let label = gtk4::Label::builder()
                    .label(text)
                    .xalign(0.0)
                    .css_classes(["caption", "dim-label"])
                    .build();
                content.append(&label);
            }
            self.list.append(&content);
        }
        let proposed = suggestion(&names, &synced).map(|index| names[index].clone());
        let message = if names.is_empty() {
            if space.is_some() {
                t("This space has no folders.")
            } else {
                t("There are no remote folders.")
            }
        } else if names
            .iter()
            .all(|name| sync_state(name, &synced) != SyncState::Free)
        {
            t("No remote folder is left unsynced.")
        } else {
            ""
        };
        self.names.replace(names);

        let current = self.entry.text();
        if self.replaceable.borrow().as_deref() == Some(current.as_str()) {
            // With nothing to propose, drop the folder of another space.
            let text = proposed.unwrap_or_else(|| self.initial.to_string());
            self.entry.set_text(&text);
            self.replaceable.replace(Some(text));
        }
        message
    }

    /// Say `message` under the entry and in place of an empty list.
    pub(crate) fn report(&self, status: &gtk4::Label, message: &str) {
        status.set_text(message);
        let placeholder = gtk4::Label::builder()
            .label(message)
            .wrap(true)
            .max_width_chars(30)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        self.list.set_placeholder(Some(&placeholder));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::i18n::{reset_locale, set_locale, Locale};

    fn owned(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    #[test]
    fn sync_state_compares_whole_path_components() {
        use SyncState::{Contains, Free, Inside, Synced};
        for (candidate, synced, expected) in [
            ("Docs", &["/Docs"][..], Synced),
            ("/Docs/", &["Docs"], Synced),
            ("/a//./b", &["/a/b/"], Synced),
            ("docs", &["/Docs"], Free),
            ("Docs2", &["/Docs"], Free),
            ("Doc", &["/Docs"], Free),
            ("My%20Docs", &["/My Docs"], Free),
            ("My Docs", &["/My Docs"], Synced),
            ("Docs", &["/Docs/Work"], Contains),
            ("Docs/Work", &["/Docs"], Inside),
            ("Docs", &[""], Inside),
            ("", &["/"], Synced),
            ("", &["/Docs"], Contains),
            ("Docs", &[], Free),
            // Synced itself wins over holding or lying in another one.
            ("Docs", &["", "/Docs"], Synced),
        ] {
            assert_eq!(
                sync_state(candidate, &owned(synced)),
                expected,
                "{candidate:?} against {synced:?}"
            );
        }
    }

    #[test]
    fn suggestion_is_the_first_unsynced_folder() {
        for (candidates, synced, expected) in [
            (&["a", "b"][..], &[][..], Some(0)),
            (&["a", "b"], &["/a"], Some(1)),
            (&["a", "b", "c"], &["/a/x", "/b"], Some(2)),
            (&["a", "b"], &["/b", "/a"], None),
            (&["a", "b"], &[""], None),
            (&["C#", "a\\b", "what?", "d"], &[], Some(3)),
            (&[], &["/a"], None),
        ] {
            assert_eq!(
                suggestion(&owned(candidates), &owned(synced)),
                expected,
                "{candidates:?} with {synced:?}"
            );
        }
    }

    #[test]
    fn synced_paths_keeps_to_the_chosen_space() {
        let folders = vec![
            ("/a".to_string(), Some("one".to_string())),
            ("/b".to_string(), Some("two".to_string())),
            ("/c".to_string(), None),
        ];
        assert_eq!(synced_paths(&folders, Some("two")), ["/b"]);
        assert_eq!(synced_paths(&folders, None), ["/a", "/b", "/c"]);
    }

    fn activate(picker: &RemotePicker, index: i32) {
        let row = picker.list.row_at_index(index).unwrap();
        picker
            .list
            .emit_by_name::<()>("row-activated", &[&row.upcast::<gtk4::ListBoxRow>()]);
    }

    #[test]
    fn only_an_unnamed_remote_folder_is_refused_for_overlapping() {
        let configured = vec![("/Docs".to_string(), None)];
        for typed in ["/", "Docs", "Docs/Sub"] {
            let default = typed.trim_matches('/');
            assert!(
                check_default_remote(typed, default, &configured, None).is_ok(),
                "{typed:?}"
            );
        }
        assert!(check_default_remote("  ", "", &configured, None).is_err());
    }

    #[test]
    fn nothing_left_counts_folders_around_and_inside_synced_ones() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let configured = vec![("/a/x".to_string(), None), ("/b".to_string(), None)];
            let picker = RemotePicker::new(&libadwaita::EntryRow::new(), configured, false);
            let message = picker.fill(&owned(&["/a", "/b/c"]), None);
            assert_eq!(message, "No remote folder is left unsynced.");
            reset_locale();
        });
    }

    #[test]
    fn picker_keeps_what_the_user_typed_and_follows_the_space() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let configured = vec![("/a".to_string(), Some("one".to_string()))];
            let entry = libadwaita::EntryRow::new();
            let picker = RemotePicker::new(&entry, configured.clone(), false);
            let folders = owned(&["/a", "/b"]);

            picker.fill(&folders, Some("one"));
            assert_eq!(entry.text(), "b");
            // Any row can be chosen, the synced and the proposed one included.
            activate(&picker, 0);
            assert_eq!(entry.text(), "a");
            activate(&picker, 1);
            assert_eq!(entry.text(), "b");
            activate(&picker, 0);
            // Another space: a picked folder is stale there.
            picker.fill(&owned(&["/c"]), Some("two"));
            assert_eq!(entry.text(), "c");
            picker.fill(&folders[..1], Some("one"));
            assert_eq!(entry.text(), "");
            entry.set_text("typed");
            picker.fill(&folders, Some("one"));
            assert_eq!(entry.text(), "typed");

            let entry = libadwaita::EntryRow::new();
            let picker = RemotePicker::new(&entry, configured, true);
            picker.fill(&folders, Some("one"));
            assert_eq!(entry.text(), "");
            reset_locale();
        });
    }

    #[test]
    fn picker_says_when_there_is_nothing_to_propose() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let entry = libadwaita::EntryRow::new();
            let configured = vec![("/a".to_string(), None)];
            let picker = RemotePicker::new(&entry, configured, false);
            let long = "x".repeat(240);

            assert_eq!(
                picker.fill(&owned(&["/a"]), None),
                "No remote folder is left unsynced."
            );
            assert_eq!(entry.text(), "");
            assert_eq!(picker.fill(&[], None), "There are no remote folders.");
            assert_eq!(picker.fill(&[], Some("one")), "This space has no folders.");
            assert_eq!(picker.fill(std::slice::from_ref(&long), None), "");
            let label = crate::ui::test_helpers::descendants(picker.list.upcast_ref())
                .into_iter()
                .find_map(|widget| widget.downcast::<gtk4::Label>().ok())
                .unwrap();
            assert_eq!(label.ellipsize(), gtk4::pango::EllipsizeMode::Middle);
            assert_eq!(label.text(), long.as_str());
            assert_eq!(label.tooltip_text().unwrap(), long.as_str());

            let status = gtk4::Label::new(None);
            picker.fill(&[], None);
            picker.report(&status, "nothing here");
            assert_eq!(status.text(), "nothing here");
            assert!(
                crate::ui::test_helpers::label_texts(picker.list.upcast_ref())
                    .contains(&"nothing here".to_string())
            );
            reset_locale();
        });
    }

    #[test]
    fn picker_says_in_words_why_a_folder_is_marked() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let entry = libadwaita::EntryRow::new();
            let configured = vec![("/a".to_string(), None), ("/b/c".to_string(), None)];
            let picker = RemotePicker::new(&entry, configured, false);
            picker.fill(&owned(&["/a", "/b", "/d"]), None);
            assert_eq!(
                crate::ui::test_helpers::label_texts(picker.list.upcast_ref()),
                ["a", "Already synced", "b", "Contains a synced folder", "d"]
            );
            picker.fill(&owned(&["/a/x"]), None);
            assert_eq!(
                crate::ui::test_helpers::label_texts(picker.list.upcast_ref()),
                ["a/x", "Inside a synced folder"]
            );
            // The button that opens the list has no text of its own.
            assert!(crate::ui::test_helpers::descendants(entry.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk4::MenuButton>().ok())
                .any(|button| button.tooltip_text().is_some()));
            reset_locale();
        });
    }
}

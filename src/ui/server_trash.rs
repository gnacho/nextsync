//! Server trash dialog (issue #38).
//!
//! The deletion review can offer a real restore from the Nextcloud
//! trashbin: the trash items are listed (name, original location and
//! deletion date) and a Restore All issues the WebDAV `MOVE`s that put back
//! what came from the folders synced on this computer. OpenCloud has no documented
//! trashbin endpoint, so the entry point stays hidden for those accounts.

use std::collections::HashSet;

use libadwaita::prelude::*;

use crate::nextcloud::api::{ApiError, NextcloudApi, TrashItem};
use crate::nextcloud::credentials::CredentialsStore;
use crate::storage::config::{AccountConfig, FolderConfig};
use crate::util::i18n::{plural, t};

/// Cap of trash rows rendered in the dialog; bigger trashbins show a
/// trailing "and N more" line (bounded like the pending-changes view).
pub const TRASH_LIST_CAP: usize = 50;

/// Network failures in a row after which Restore All gives up. One can be a
/// single slow folder or a blip; three mean the server is not reachable, and
/// each further try may wait out the whole request timeout.
const TRANSPORT_FAILURES_TO_STOP: usize = 3;

/// What a Restore All did: why the failed items failed, how many were left
/// untried after giving up, and what the trash says about the rest.
#[derive(Default)]
struct RestoreRun {
    failures: Vec<ApiError>,
    not_tried: usize,
    /// Trash names whose `MOVE` the server answered with success.
    accepted: Vec<String>,
    /// How many of those are still in the trash.
    not_restored: usize,
    /// Why the trash could not be listed afterwards.
    unverified: Option<ApiError>,
}

/// Where a trash item was deleted from, as far as this computer cares.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TrashScope {
    /// Inside a folder synced here: the only items Restore All brings back.
    Synced,
    Outside,
    /// The server gave no original location, or not a usable path.
    Unknown,
}

/// Compare the original location with the remote path of every folder of the
/// account, segment by segment and literally (no decoding, case matters). The
/// synced folder itself counts only as a folder; one of its parents does not.
fn trash_scope(item: &TrashItem, folders: &[FolderConfig]) -> TrashScope {
    let Some(location) = item.original_location.as_deref() else {
        return TrashScope::Unknown;
    };
    let path: Vec<&str> = location.trim_matches('/').split('/').collect();
    if path.iter().any(|part| matches!(*part, "" | "." | "..")) {
        return TrashScope::Unknown;
    }
    let synced = folders.iter().any(|folder| {
        let mut rest = path.iter();
        folder
            .remote_path
            .split('/')
            .filter(|part| !part.is_empty())
            .all(|part| rest.next() == Some(&part))
            && (rest.next().is_some() || item.is_collection)
    });
    if synced {
        TrashScope::Synced
    } else {
        TrashScope::Outside
    }
}

/// Title of one trash row: the original location when known, else the name.
pub fn trash_row_title(item: &TrashItem) -> String {
    match &item.original_location {
        Some(location) if !location.is_empty() => location.clone(),
        _ => item.filename.clone(),
    }
}

/// Subtitle of one trash row: folder marker, trash name and deletion date.
pub fn trash_row_subtitle(item: &TrashItem) -> String {
    let kind = if item.is_collection {
        t("Folder")
    } else {
        t("File")
    };
    let mut subtitle = format!("{kind} · {}", item.filename);
    if let Some(deletion_time) = item.deletion_time {
        subtitle.push_str(" · ");
        subtitle.push_str(&format_deletion_time(deletion_time));
    }
    subtitle
}

/// Localized date of a unix timestamp (empty when out of range).
pub fn format_deletion_time(unix_seconds: i64) -> String {
    glib::DateTime::from_unix_local(unix_seconds)
        .ok()
        .and_then(|datetime| datetime.format("%x %H:%M").ok())
        .map(|text| text.to_string())
        .unwrap_or_default()
}

/// The "and N more" suffix line for a list longer than the cap.
pub fn remaining_line(total: usize, shown: usize) -> Option<String> {
    let remaining = total.saturating_sub(shown);
    if remaining == 0 {
        return None;
    }
    Some(t("and {count} more…").replacen("{count}", &remaining.to_string(), 1))
}

/// Present the trash listing and the Restore All action, which covers only
/// the folders of this account.
///
/// The fetch runs off the UI thread (`gio::spawn_blocking`); only the
/// already-parsed items cross back to the main loop. Restoring re-issues
/// one `MOVE` per item sequentially off the UI thread and reports the
/// outcome in a closing dialog (failures keep the items in the trash, so
/// they can be retried).
pub fn present_server_trash(account: &AccountConfig, parent: &gtk4::Widget) {
    let account_for_probe = account.clone();
    let handle = gio::spawn_blocking(move || -> Result<Vec<TrashItem>, String> {
        let password = CredentialsStore::get_for_account(
            &account_for_probe.id,
            &account_for_probe.server_url,
            &account_for_probe.login_name,
        )
        .ok()
        .flatten()
        .ok_or_else(|| t("No saved credentials").to_string())?;
        NextcloudApi::new()
            .list_trash(
                &account_for_probe.server_url,
                &account_for_probe.login_name,
                &password,
            )
            .map_err(|error| error.message())
    });
    let parent = parent.clone();
    let account_for_list = account.clone();
    let account = account.clone();
    glib::spawn_future_local(async move {
        let items = match handle.await {
            Ok(Ok(items)) => items,
            Ok(Err(message)) => {
                let dialog = libadwaita::AlertDialog::new(Some(t("Server Trash")), Some(&message));
                dialog.add_response("close", t("Close"));
                dialog.present(Some(&parent));
                return;
            }
            Err(_) => return,
        };
        let widget = parent.clone();
        present_trash_list(&items, &account, &parent, move |items| {
            restore_all(items, &account_for_list, &widget)
        });
    });
}

/// Show the (already fetched) trash items with the Restore All action.
/// Once the user has confirmed, `on_restore` gets the items that belong to a
/// folder of `account`.
fn present_trash_list(
    items: &[TrashItem],
    account: &AccountConfig,
    parent: &gtk4::Widget,
    on_restore: impl Fn(Vec<TrashItem>) + 'static,
) -> libadwaita::AlertDialog {
    let shown: Vec<TrashItem> = items.iter().take(TRASH_LIST_CAP).cloned().collect();
    let list = gtk4::ListBox::builder()
        .css_classes(["boxed-list"])
        .selection_mode(gtk4::SelectionMode::None)
        .build();
    if items.is_empty() {
        let row = libadwaita::ActionRow::builder()
            .title(t("No restorable files were found in the server trash."))
            .build();
        list.append(&row);
    }
    for item in &shown {
        let row = crate::ui::plain_row(&trash_row_title(item));
        // The mark goes first: the line is cut at the end when it is long.
        let mark = match trash_scope(item, &account.folders) {
            TrashScope::Synced => None,
            TrashScope::Outside => Some(t("Not in a synced folder")),
            TrashScope::Unknown => Some(t("Original location unknown")),
        };
        let subtitle = trash_row_subtitle(item);
        row.set_subtitle(&match mark {
            Some(mark) => format!("{mark} · {subtitle}"),
            None => subtitle,
        });
        row.set_title_lines(1);
        row.set_subtitle_lines(1);
        let icon = gtk4::Image::builder()
            .icon_name(if item.is_collection {
                "folder-symbolic"
            } else {
                "text-x-generic-symbolic"
            })
            .pixel_size(16)
            .build();
        row.add_prefix(&icon);
        list.append(&row);
    }
    if let Some(line) = remaining_line(items.len(), shown.len()) {
        let row = libadwaita::ActionRow::builder().title(line).build();
        list.append(&row);
    }

    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .max_content_height(360)
        .propagate_natural_height(true)
        .child(&list)
        .build();
    let mut restorable = Vec::new();
    let (mut outside, mut unknown, mut hidden) = (0, 0, false);
    for (index, item) in items.iter().enumerate() {
        match trash_scope(item, &account.folders) {
            TrashScope::Synced => {
                hidden |= index >= shown.len();
                restorable.push(item.clone());
            }
            TrashScope::Outside => outside += 1,
            TrashScope::Unknown => unknown += 1,
        }
    }

    // The trashbin retention window is server-side (commonly 30 days);
    // the dates above tell what is still restorable.
    let mut body = t("Deleted files can be restored to their original location. The retention window depends on the server settings.").to_string();
    if !items.is_empty() {
        body.push_str("\n\n");
        body.push_str(&scope_note(
            restorable.len(),
            items.len(),
            account.folders.is_empty(),
        ));
    }

    let dialog = libadwaita::AlertDialog::new(Some(t("Server Trash")), Some(&body));
    dialog.set_extra_child(Some(&scrolled));
    dialog.add_response("close", t("Close"));
    dialog.add_response("restore", t("Restore All"));
    dialog.set_response_appearance("restore", libadwaita::ResponseAppearance::Suggested);
    dialog.set_response_enabled("restore", !restorable.is_empty());
    dialog.set_default_response(Some("close"));

    let parent_for_response = parent.clone();
    let on_restore = std::rc::Rc::new(on_restore);
    dialog.connect_response(None, move |dialog, response| {
        if response != "restore" {
            return;
        }
        dialog.force_close();
        let items = restorable.clone();
        let on_restore = on_restore.clone();
        let confirmation = confirmation_body(items.len(), outside, unknown, hidden);
        present_restore_confirmation(&confirmation, &parent_for_response, move || {
            on_restore(items.clone())
        });
    });
    dialog.present(Some(parent));
    dialog
}

/// What the list says about the reach of Restore All.
fn scope_note(restorable: usize, total: usize, no_folders: bool) -> String {
    if no_folders {
        return t("No folder of this account is synced on this computer. Items can be restored from the Nextcloud web page.").to_string();
    }
    if restorable == 0 {
        return t("None of these items comes from a folder synced on this computer. They can be restored from the Nextcloud web page.").to_string();
    }
    let mut note = t(
        "Restore All covers only items from folders synced on this computer: {count} of {total}.",
    )
    .replacen("{count}", &restorable.to_string(), 1)
    .replacen("{total}", &total.to_string(), 1);
    if restorable < total {
        note.push(' ');
        note.push_str(t(
            "The other items can be restored from the Nextcloud web page.",
        ));
    }
    note
}

/// What the confirmation says: how many items Restore All brings back and how
/// many it leaves in the trash, and why.
fn confirmation_body(restored: usize, outside: usize, unknown: usize, hidden: bool) -> String {
    let counted = |count: usize, one, other| {
        plural(count as u64, one, other).replacen("{count}", &count.to_string(), 1)
    };
    let mut sentences = vec![counted(
        restored,
        t("{count} item from a synced folder will be restored."),
        t("{count} items from synced folders will be restored."),
    )];
    if hidden {
        sentences.push(t("This includes items that are not shown in the list.").to_string());
    }
    if outside > 0 {
        sentences.push(counted(
            outside,
            t("{count} item outside the synced folders will stay in the server trash."),
            t("{count} items outside the synced folders will stay in the server trash."),
        ));
    }
    if unknown > 0 {
        sentences.push(counted(
            unknown,
            t("{count} item with an unknown original location will stay in the server trash."),
            t("{count} items with an unknown original location will stay in the server trash."),
        ));
    }
    sentences.join(" ")
}

/// Ask before restoring; cancelling is the default.
fn present_restore_confirmation(
    body: &str,
    parent: &gtk4::Widget,
    on_confirm: impl Fn() + 'static,
) {
    let dialog =
        libadwaita::AlertDialog::new(Some(t("Restore from the server trash?")), Some(body));
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("restore", t("Restore All"));
    dialog.set_response_appearance("restore", libadwaita::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "restore" {
            on_confirm();
        }
    });
    dialog.present(Some(parent));
}

/// Restore every item in turn. Rejected credentials stop the run at once, so
/// they are not sent again; so do repeated network failures.
fn restore_items(
    api: &NextcloudApi,
    server: &str,
    login: &str,
    password: &str,
    items: &[TrashItem],
) -> RestoreRun {
    let mut run = RestoreRun::default();
    let mut unreachable = 0;
    for (index, item) in items.iter().enumerate() {
        let Err(error) = api.restore_trash_item(server, login, password, item) else {
            run.accepted.push(item.trash_name.clone());
            unreachable = 0;
            continue;
        };
        unreachable = if matches!(error, ApiError::Transport | ApiError::Certificate) {
            unreachable + 1
        } else {
            0
        };
        let stop = error == ApiError::AuthRejected || unreachable == TRANSPORT_FAILURES_TO_STOP;
        run.failures.push(error);
        if stop {
            run.not_tried = items.len() - index - 1;
            break;
        }
    }
    run
}

/// Nextcloud answers 201 to a restore even when it did nothing (a server app
/// vetoed it, or the move failed), so only the listing tells: an accepted item
/// that is still in the trash was not restored. Listing once, after every
/// `MOVE`, also covers an item that a later one brought back with it.
fn verify_restore(
    api: &NextcloudApi,
    server: &str,
    login: &str,
    password: &str,
    run: &mut RestoreRun,
) {
    if run.accepted.is_empty() {
        return;
    }
    match api.list_trash(server, login, password) {
        Ok(left) => {
            let left: HashSet<&str> = left.iter().map(|item| item.trash_name.as_str()).collect();
            run.not_restored = run
                .accepted
                .iter()
                .filter(|name| left.contains(name.as_str()))
                .count();
        }
        Err(error) => run.unverified = Some(error),
    }
}

/// Why one restore failed, in words the user can act on.
fn restore_failure_cause(error: &ApiError) -> String {
    match error {
        ApiError::AuthRejected => t("The server rejected the account credentials.").to_string(),
        ApiError::Http { status: 403 } => t("The server did not allow the restore.").to_string(),
        ApiError::Http { status: 404 } => {
            t("Already restored or removed from the server trash.").to_string()
        }
        ApiError::Http { status: 423 } => {
            t("The file is locked on the server. Try again later.").to_string()
        }
        ApiError::Http { status: 507 } => t("Not enough free space on the server.").to_string(),
        ApiError::Http { status } => {
            t("The server returned HTTP {status}.").replacen("{status}", &status.to_string(), 1)
        }
        ApiError::Transport => t("Network error.").to_string(),
        _ => error.message(),
    }
}

/// Title and detail of the closing dialog: the count, then each distinct
/// cause once.
fn restore_report(total: usize, run: &RestoreRun) -> (String, String) {
    let RestoreRun {
        failures,
        not_tried,
        not_restored,
        unverified,
        ..
    } = run;
    // With no listing to check against, no count of restored items is known.
    let title = match unverified {
        Some(_) => t("The restore could not be confirmed.").to_string(),
        None => t("{count} of {total} items were restored from the server trash.")
            .replacen(
                "{count}",
                &(total - failures.len() - not_tried - not_restored).to_string(),
                1,
            )
            .replacen("{total}", &total.to_string(), 1),
    };
    let mut lines: Vec<String> = Vec::new();
    for cause in failures.iter().map(restore_failure_cause) {
        if !lines.contains(&cause) {
            lines.push(cause);
        }
    }
    if *not_tried > 0 {
        lines.push(
            plural(
                *not_tried as u64,
                t("{count} item was not tried."),
                t("{count} items were not tried."),
            )
            .replacen("{count}", &not_tried.to_string(), 1),
        );
    }
    if *not_restored > 0 {
        lines.push(
            plural(
                *not_restored as u64,
                t("The server did not restore {count} item."),
                t("The server did not restore {count} items."),
            )
            .replacen("{count}", &not_restored.to_string(), 1),
        );
    }
    if let Some(error) = unverified {
        lines.push(
            t("The server trash could not be checked: {error}").replacen(
                "{error}",
                &error.message(),
                1,
            ),
        );
    }
    // An item answering 404 is no longer in the trash.
    if *not_restored > 0
        || failures
            .iter()
            .any(|error| *error != ApiError::Http { status: 404 })
    {
        lines.push(t("Items that could not be restored stay in the server trash.").to_string());
    }
    (title, lines.join("\n"))
}

/// The closing dialog for a finished restore (`None`: there was no saved
/// password). Unless every item is known to be back, dismissing it runs
/// `refresh`.
fn present_restore_outcome(
    outcome: Option<(usize, RestoreRun)>,
    parent: &gtk4::Widget,
    refresh: impl Fn() + 'static,
) -> libadwaita::AlertDialog {
    let failed = matches!(&outcome, Some((_, run))
        if !run.failures.is_empty() || run.not_restored > 0 || run.unverified.is_some());
    let (title, detail) = match outcome {
        Some((total, run)) => restore_report(total, &run),
        None => (
            t("Server Trash").to_string(),
            t("No saved credentials").to_string(),
        ),
    };
    let dialog = libadwaita::AlertDialog::new(Some(&title), Some(&detail));
    dialog.add_response("close", t("Close"));
    dialog.set_close_response("close");
    dialog.connect_response(None, move |_, _| {
        if failed {
            refresh();
        }
    });
    dialog.present(Some(parent));
    dialog
}

/// `restore_items`, then the check of what really left the trash.
fn restore_and_verify(
    api: &NextcloudApi,
    server: &str,
    login: &str,
    password: &str,
    items: &[TrashItem],
) -> RestoreRun {
    let mut run = restore_items(api, server, login, password, items);
    verify_restore(api, server, login, password, &mut run);
    run
}

/// Restore every item sequentially off the UI thread, check, then report. If
/// something is left the trash is shown again, so the user sees what.
fn restore_all(items: Vec<TrashItem>, account: &AccountConfig, parent: &gtk4::Widget) {
    // The account travels as plain data; the password is resolved inside
    // the blocking closure and never leaves it.
    let parent = parent.clone();
    let account = account.clone();
    let account_for_restore = account.clone();
    let restore = gio::spawn_blocking(move || -> Option<(usize, RestoreRun)> {
        let account = account_for_restore;
        let password = CredentialsStore::get_for_account(
            &account.id,
            &account.server_url,
            &account.login_name,
        )
        .ok()
        .flatten()?;
        let run = restore_and_verify(
            &NextcloudApi::new(),
            &account.server_url,
            &account.login_name,
            &password,
            &items,
        );
        Some((items.len(), run))
    });
    glib::spawn_future_local(async move {
        let Ok(outcome) = restore.await else {
            return;
        };
        let widget = parent.clone();
        present_restore_outcome(outcome, &parent, move || {
            present_server_trash(&account, &widget)
        });
    });
}

/// Pure part of the wiring (kept public for tests): whether the trash
/// entry point applies to a provider.
pub fn trash_supported(account: &AccountConfig) -> bool {
    account.provider == crate::nextcloud::provider::Provider::Nextcloud
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nextcloud::api::TrashItem;
    use crate::nextcloud::provider::Provider;
    use crate::storage::config::{AccountConfig, FolderConfig};

    fn item(filename: &str, original: Option<&str>, deleted: Option<i64>) -> TrashItem {
        TrashItem {
            filename: filename.to_string(),
            trash_name: filename.to_string(),
            original_location: original.map(str::to_string),
            deletion_time: deleted,
            is_collection: false,
        }
    }

    fn syncing(remote_paths: &[&str]) -> AccountConfig {
        AccountConfig {
            folders: remote_paths
                .iter()
                .map(|remote_path| FolderConfig {
                    id: remote_path.to_string(),
                    local_root: "/data/docs".to_string(),
                    remote_path: remote_path.to_string(),
                    space_id: None,
                    size_confirmed: false,
                })
                .collect(),
            ..AccountConfig::default()
        }
    }

    fn syncing_root() -> AccountConfig {
        syncing(&[""])
    }

    #[test]
    fn row_title_prefers_the_original_location() {
        assert_eq!(
            trash_row_title(&item("a.txt.d1678", Some("Documents/a.txt"), None)),
            "Documents/a.txt"
        );
        assert_eq!(
            trash_row_title(&item("b.txt.d1678", None, None)),
            "b.txt.d1678"
        );
        assert_eq!(
            trash_row_title(&item("c.txt.d1678", Some(""), None)),
            "c.txt.d1678"
        );
    }

    #[test]
    fn row_subtitle_carries_kind_name_and_date() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let mut folder = item("dir.d1678", Some("Photos/dir"), Some(1700000000));
        folder.is_collection = true;
        let subtitle = trash_row_subtitle(&folder);
        assert!(
            subtitle.starts_with("Folder · dir.d1678 · "),
            "was: {subtitle}"
        );
        let plain = trash_row_subtitle(&item("b.txt.d1678", None, None));
        assert_eq!(plain, "File · b.txt.d1678");
        crate::util::i18n::reset_locale();
    }

    #[test]
    fn remaining_line_counts_past_the_cap() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        assert_eq!(remaining_line(50, 50), None);
        assert_eq!(remaining_line(3, 2).unwrap(), "and 1 more…");
        assert_eq!(remaining_line(120, 50).unwrap(), "and 70 more…");
        crate::util::i18n::reset_locale();
    }

    #[test]
    fn deletion_time_formats_or_stays_empty() {
        assert!(!format_deletion_time(1_700_000_000).is_empty());
        assert_eq!(format_deletion_time(i64::MAX), "");
    }

    #[test]
    fn trash_entry_point_is_nextcloud_only() {
        let nextcloud = AccountConfig {
            provider: Provider::Nextcloud,
            ..AccountConfig::default()
        };
        assert!(trash_supported(&nextcloud));
        let opencloud = AccountConfig {
            provider: Provider::OpenCloud,
            ..AccountConfig::default()
        };
        assert!(!trash_supported(&opencloud));
    }

    fn run(failures: &[ApiError], not_tried: usize) -> RestoreRun {
        RestoreRun {
            failures: failures.to_vec(),
            not_tried,
            ..RestoreRun::default()
        }
    }

    #[test]
    fn restore_report_names_each_cause_once() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let stays = "Items that could not be restored stay in the server trash.";
        assert_eq!(
            restore_report(2, &run(&[], 0)),
            (
                "2 of 2 items were restored from the server trash.".to_string(),
                String::new()
            )
        );
        let http = |status| ApiError::Http { status };
        let (title, detail) = restore_report(3, &run(&[http(507), http(507)], 0));
        assert_eq!(title, "1 of 3 items were restored from the server trash.");
        assert_eq!(
            detail,
            format!("Not enough free space on the server.\n{stays}")
        );
        // Gone from the trash: nothing to say it stays there.
        assert_eq!(
            restore_report(1, &run(&[http(404)], 0)).1,
            "Already restored or removed from the server trash."
        );
        for (error, cause) in [
            (
                ApiError::AuthRejected,
                "The server rejected the account credentials.",
            ),
            (http(403), "The server did not allow the restore."),
            (
                http(423),
                "The file is locked on the server. Try again later.",
            ),
            (http(409), "The server returned HTTP 409."),
            (ApiError::Transport, "Network error."),
        ] {
            assert_eq!(
                restore_report(1, &run(&[error], 0)).1,
                format!("{cause}\n{stays}")
            );
        }
        crate::util::i18n::reset_locale();
    }

    #[test]
    fn restore_report_says_how_many_were_not_tried() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let (title, detail) = restore_report(9, &run(&[ApiError::AuthRejected], 6));
        assert_eq!(title, "2 of 9 items were restored from the server trash.");
        assert_eq!(
            detail,
            "The server rejected the account credentials.\n6 items were not tried.\n\
             Items that could not be restored stay in the server trash."
        );
        crate::util::i18n::reset_locale();
    }

    /// Answers the user endpoint, then one status per `MOVE` (0: the network
    /// fails, 1: the certificate is refused). A `MOVE` past the last status panics.
    struct Statuses(std::cell::RefCell<Vec<u16>>);

    impl crate::nextcloud::api::HttpClient for Statuses {
        fn request(
            &self,
            method: &str,
            _url: &str,
            _headers: &[(&str, &str)],
            _body: Option<&[u8]>,
        ) -> Result<crate::nextcloud::api::HttpResponse, ApiError> {
            let (status, body) = if method == "MOVE" {
                match self.0.borrow_mut().remove(0) {
                    0 => return Err(ApiError::Transport),
                    1 => return Err(ApiError::Certificate),
                    status => (status, ""),
                }
            } else {
                (200, r#"{"ocs":{"data":{"id":"alice"}}}"#)
            };
            Ok(crate::nextcloud::api::HttpResponse {
                status,
                body: body.into(),
            })
        }
    }

    /// `restore_items` over `count` items against these answers.
    fn restore_against(statuses: &[u16], count: usize) -> RestoreRun {
        let api = NextcloudApi::with_http(Box::new(Statuses(statuses.to_vec().into())));
        let items: Vec<TrashItem> = (0..count)
            .map(|n| item(&format!("f{n}.d1"), None, None))
            .collect();
        restore_items(&api, "https://many.example.com", "alice", "pw", &items)
    }

    #[test]
    fn a_rejected_certificate_is_said_in_the_users_language() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::Spanish);
        for said in [
            ApiError::Certificate.message(),
            restore_failure_cause(&ApiError::Certificate),
        ] {
            assert!(said.starts_with("El certificado del servidor"), "{said}");
        }
        crate::util::i18n::reset_locale();
    }

    #[test]
    fn restore_items_goes_on_after_a_failure() {
        let done = restore_against(&[201, 404, 201, 409, 507], 5);
        let http = |status| ApiError::Http { status };
        assert_eq!(done.failures, vec![http(404), http(409), http(507)]);
        assert_eq!(done.not_tried, 0);
    }

    #[test]
    fn restore_items_stops_at_rejected_credentials() {
        let done = restore_against(&[201, 401], 6);
        assert_eq!(done.failures, vec![ApiError::AuthRejected]);
        assert_eq!(done.not_tried, 4);
    }

    #[test]
    fn restore_items_gives_up_after_network_failures_in_a_row() {
        // Two, an answer, two more: never three in a row.
        let done = restore_against(&[0, 0, 201, 0, 0, 404, 0, 201], 8);
        assert_eq!(done.failures.len(), 6);
        assert_eq!(done.not_tried, 0);
        let done = restore_against(&[201, 0, 0, 0], 10);
        assert_eq!(done.failures, vec![ApiError::Transport; 3]);
        assert_eq!(done.not_tried, 6);
        let done = restore_against(&[201, 1, 1, 1], 10);
        assert_eq!(done.failures, vec![ApiError::Certificate; 3]);
        assert_eq!(done.not_tried, 6);
    }

    #[test]
    fn only_a_failed_restore_lists_the_trash_again() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let window = gtk4::Window::new();
            let parent = window.upcast_ref::<gtk4::Widget>();
            for (outcome, refreshes) in [
                (Some((2, run(&[], 0))), 0),
                (Some((2, run(&[ApiError::Http { status: 409 }], 0))), 1),
                (None, 0),
            ] {
                let count = std::rc::Rc::new(std::cell::Cell::new(0));
                let seen = count.clone();
                let dialog =
                    present_restore_outcome(outcome, parent, move || seen.set(seen.get() + 1));
                assert_eq!(count.get(), 0);
                dialog.emit_by_name::<()>("response", &[&"close"]);
                assert_eq!(count.get(), refreshes);
            }
        });
    }

    #[test]
    fn restore_all_asks_with_the_total_before_moving_anything() {
        crate::ui::test_helpers::gtk_smoke(|| {
            crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
            let window = libadwaita::Window::new();
            window.present();
            let total = TRASH_LIST_CAP + 7;
            let items: Vec<TrashItem> = (0..total)
                .map(|n| item(&format!("f{n}.d1"), Some(&format!("f{n}")), None))
                .collect();
            let moves = std::rc::Rc::new(std::cell::Cell::new(0));
            let ask = || {
                let seen = moves.clone();
                let list = present_trash_list(
                    &items,
                    &syncing_root(),
                    window.upcast_ref(),
                    move |items| {
                        let api = NextcloudApi::with_http(Box::new(Statuses(
                            vec![201; items.len()].into(),
                        )));
                        let failures =
                            restore_items(&api, "https://ask.example.com", "alice", "pw", &items);
                        seen.set(seen.get() + items.len() - failures.failures.len());
                    },
                );
                list.emit_by_name::<()>("response", &[&"restore"]);
                window
                    .visible_dialog()
                    .and_downcast::<libadwaita::AlertDialog>()
                    .expect("the confirmation is on screen")
            };

            let confirm = ask();
            assert_eq!(
                confirm.body(),
                "57 items from synced folders will be restored. \
                 This includes items that are not shown in the list."
            );
            assert_eq!(confirm.default_response().as_deref(), Some("cancel"));
            assert_eq!(confirm.close_response(), "cancel");
            assert_eq!(moves.get(), 0);
            confirm.emit_by_name::<()>("response", &[&"cancel"]);
            confirm.force_close();
            assert_eq!(moves.get(), 0);

            let confirm = ask();
            confirm.emit_by_name::<()>("response", &[&"restore"]);
            assert_eq!(moves.get(), total);
            confirm.force_close();

            // With every item on screen there is nothing hidden to mention.
            let list =
                present_trash_list(&items[..2], &syncing_root(), window.upcast_ref(), |_| {});
            list.emit_by_name::<()>("response", &[&"restore"]);
            let confirm = window
                .visible_dialog()
                .and_downcast::<libadwaita::AlertDialog>()
                .expect("the confirmation is on screen");
            assert_eq!(
                confirm.body(),
                "2 items from synced folders will be restored."
            );
            confirm.force_close();
            crate::util::i18n::reset_locale();
        });
    }

    #[test]
    fn confirmation_counts_only_what_it_leaves_and_restores() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        assert_eq!(
            confirmation_body(1, 0, 0, false),
            "1 item from a synced folder will be restored."
        );
        assert_eq!(
            confirmation_body(2, 1, 2, false),
            "2 items from synced folders will be restored. \
             1 item outside the synced folders will stay in the server trash. \
             2 items with an unknown original location will stay in the server trash."
        );
        crate::util::i18n::reset_locale();
    }

    #[test]
    fn trash_dialog_constructs() {
        crate::ui::test_helpers::gtk_smoke(|| {
            crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
            let window = gtk4::Window::new();
            let items = vec![
                item("a.txt.d1678", Some("Documents/a.txt"), Some(1_700_000_000)),
                item("b.txt.d1678", None, None),
            ];
            present_trash_list(
                &items,
                &syncing_root(),
                window.upcast_ref::<gtk4::Widget>(),
                |_| {},
            );
            crate::util::i18n::reset_locale();
        });
    }

    #[test]
    fn trashed_names_are_shown_literally() {
        use crate::ui::test_helpers::{assert_shown, hostile_names};
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
            let window = libadwaita::Window::new();
            let items: Vec<TrashItem> = hostile_names()
                .iter()
                .map(|name| TrashItem {
                    filename: name.clone(),
                    trash_name: format!("{name}.d1"),
                    original_location: Some(format!("Docs/{name}")),
                    deletion_time: None,
                    is_collection: false,
                })
                .collect();
            let dialog = present_trash_list(&items, &syncing_root(), window.upcast_ref(), |_| {});
            let expected: Vec<String> = items
                .iter()
                .flat_map(|item| [trash_row_title(item), trash_row_subtitle(item)])
                .collect();
            assert_shown(dialog.upcast_ref(), &expected);
            window.destroy();
            crate::util::i18n::reset_locale();
        });
    }

    /// Answers 201 to every `MOVE`, but only the items not named `stays*`
    /// leave the trash; `video` leaves with `photo`, as a Live Photo does.
    struct Vetoing {
        trash: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        /// Answered to the listing instead of what is left.
        listing: Option<(u16, &'static str)>,
    }

    impl crate::nextcloud::api::HttpClient for Vetoing {
        fn request(
            &self,
            method: &str,
            url: &str,
            _headers: &[(&str, &str)],
            _body: Option<&[u8]>,
        ) -> Result<crate::nextcloud::api::HttpResponse, ApiError> {
            let mut trash = self.trash.borrow_mut();
            let (status, body) = match method {
                "MOVE" => {
                    let name = url.rsplit('/').next().unwrap();
                    if name == "photo.d1" {
                        trash.retain(|other| other != "video.d1" && other != name);
                    } else if !name.starts_with("stays") && name != "video.d1" {
                        trash.retain(|other| other != name);
                    }
                    (201, String::new())
                }
                "PROPFIND" if self.listing.is_some() => {
                    let (status, body) = self.listing.unwrap();
                    (status, body.to_string())
                }
                "PROPFIND" => {
                    let entries: String = std::iter::once(String::new())
                        .chain(trash.iter().cloned())
                        .map(|name| {
                            format!(
                                "<d:response><d:href>/remote.php/dav/trashbin/alice/trash/{name}\
                                 </d:href></d:response>"
                            )
                        })
                        .collect();
                    (
                        207,
                        format!("<d:multistatus xmlns:d=\"DAV:\">{entries}</d:multistatus>"),
                    )
                }
                _ => (200, r#"{"ocs":{"data":{"id":"alice"}}}"#.to_string()),
            };
            Ok(crate::nextcloud::api::HttpResponse {
                status,
                body: body.into_bytes(),
            })
        }
    }

    /// Restore `names` from a server that answers 201 to all of them.
    fn restore_vetoed(names: &[&str], listing_fails: bool) -> RestoreRun {
        restore_checked(names, listing_fails.then_some((503, "")))
    }

    fn restore_checked(names: &[&str], listing: Option<(u16, &'static str)>) -> RestoreRun {
        let items: Vec<TrashItem> = names.iter().map(|name| item(name, None, None)).collect();
        let api = NextcloudApi::with_http(Box::new(Vetoing {
            trash: std::rc::Rc::new(std::cell::RefCell::new(
                names.iter().map(|name| name.to_string()).collect(),
            )),
            listing,
        }));
        restore_and_verify(&api, "https://veto.example.com", "alice", "pw", &items)
    }

    /// Issue #498: a 201 is not proof of a restore.
    #[test]
    fn only_items_gone_from_the_trash_count_as_restored() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let stays = "Items that could not be restored stay in the server trash.";
        // The video is vetoed alone and then comes back with its photo.
        let done = restore_vetoed(&["a.d1", "stays.d1", "video.d1", "photo.d1"], false);
        assert_eq!(done.failures, Vec::new());
        assert_eq!(done.not_restored, 1);
        assert_eq!(
            restore_report(4, &done),
            (
                "3 of 4 items were restored from the server trash.".to_string(),
                format!("The server did not restore 1 item.\n{stays}")
            )
        );
        let done = restore_vetoed(&["stays.d1", "stays2.d1"], false);
        assert_eq!(
            restore_report(2, &done),
            (
                "0 of 2 items were restored from the server trash.".to_string(),
                format!("The server did not restore 2 items.\n{stays}")
            )
        );
        let done = restore_vetoed(&["a.d1"], true);
        assert_eq!(
            restore_report(1, &done),
            (
                "The restore could not be confirmed.".to_string(),
                "The server trash could not be checked: The server returned HTTP 503.".to_string()
            )
        );
        crate::util::i18n::reset_locale();
    }

    /// A check that gets a page that is not the trash listing proves nothing.
    #[test]
    fn a_listing_that_is_not_the_trash_confirms_no_restore() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        for body in [
            "<html><body>Maintenance</body></html>",
            "<d:multistatus xmlns:d=\"DAV:\"/>",
            // Lists the trash itself, but is not a multistatus.
            "<d:error xmlns:d=\"DAV:\"><d:response>\
             <d:href>/remote.php/dav/trashbin/alice/trash/</d:href></d:response></d:error>",
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/dav/trash/a.d1</d:href>\
             </d:response></d:multistatus>",
        ] {
            for status in [200, 207] {
                let done = restore_checked(&["stays.d1", "a.d1"], Some((status, body)));
                assert_eq!(
                    restore_report(2, &done).0,
                    "The restore could not be confirmed.",
                    "{status} {body}"
                );
            }
        }
        crate::util::i18n::reset_locale();
    }

    #[test]
    fn an_unconfirmed_restore_shows_the_trash_again() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let window = gtk4::Window::new();
            let parent = window.upcast_ref::<gtk4::Widget>();
            for done in [
                restore_vetoed(&["stays.d1"], false),
                restore_vetoed(&["a.d1"], true),
            ] {
                let count = std::rc::Rc::new(std::cell::Cell::new(0));
                let seen = count.clone();
                let dialog = present_restore_outcome(Some((1, done)), parent, move || {
                    seen.set(seen.get() + 1)
                });
                dialog.emit_by_name::<()>("response", &[&"close"]);
                assert_eq!(count.get(), 1);
            }
        });
    }

    /// A Nextcloud trash holding one item per entry: trash name, original
    /// location (`None`: the property is missing) and whether it is a folder.
    /// `moved` records what was restored.
    struct Located {
        entries: Vec<(&'static str, Option<&'static str>, bool)>,
        moved: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl crate::nextcloud::api::HttpClient for Located {
        fn request(
            &self,
            method: &str,
            url: &str,
            _headers: &[(&str, &str)],
            _body: Option<&[u8]>,
        ) -> Result<crate::nextcloud::api::HttpResponse, ApiError> {
            let (status, body) = match method {
                "MOVE" => {
                    let name = url.rsplit('/').next().unwrap().to_string();
                    self.moved.borrow_mut().push(name);
                    (201, String::new())
                }
                "PROPFIND" => {
                    let mut body = "<d:multistatus xmlns:d=\"DAV:\" \
                                    xmlns:nc=\"http://nextcloud.org/ns\"><d:response>\
                                    <d:href>/remote.php/dav/trashbin/alice/trash/</d:href>\
                                    </d:response>"
                        .to_string();
                    for (name, location, folder) in &self.entries {
                        if self.moved.borrow().iter().any(|moved| moved == name) {
                            continue;
                        }
                        let location = location.map_or(String::new(), |location| {
                            format!(
                                "<nc:trashbin-original-location>{location}\
                                 </nc:trashbin-original-location>"
                            )
                        });
                        let kind = if *folder {
                            "<d:resourcetype><d:collection/></d:resourcetype>"
                        } else {
                            "<d:resourcetype/>"
                        };
                        body.push_str(&format!(
                            "<d:response><d:href>/remote.php/dav/trashbin/alice/trash/{name}\
                             </d:href><d:propstat><d:prop>{kind}{location}</d:prop></d:propstat>\
                             </d:response>"
                        ));
                    }
                    body.push_str("</d:multistatus>");
                    (207, body)
                }
                _ => (200, r#"{"ocs":{"data":{"id":"alice"}}}"#.to_string()),
            };
            Ok(crate::nextcloud::api::HttpResponse {
                status,
                body: body.into_bytes(),
            })
        }
    }

    /// What the dialog says and restores for `account` with this trash.
    struct Flow {
        list_body: String,
        enabled: bool,
        /// The confirmation, when the button can be pressed.
        confirmation: Option<String>,
        /// Trash names restored after confirming, sorted.
        restored: Vec<String>,
        subtitles: Vec<String>,
    }

    fn subtitles_of(widget: &gtk4::Widget, out: &mut Vec<String>) {
        if let Some(row) = widget.downcast_ref::<libadwaita::ActionRow>() {
            out.extend(row.subtitle().map(|text| text.to_string()));
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            subtitles_of(&widget, out);
            child = widget.next_sibling();
        }
    }

    fn restore_flow(
        account: &AccountConfig,
        entries: &[(&'static str, Option<&'static str>, bool)],
    ) -> Flow {
        let moved = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let api = std::rc::Rc::new(NextcloudApi::with_http(Box::new(Located {
            entries: entries.to_vec(),
            moved: moved.clone(),
        })));
        let server = "https://located.example.com";
        let items = api.list_trash(server, "alice", "pw").unwrap();
        let window = libadwaita::Window::new();
        window.present();
        let restoring = api.clone();
        let list = present_trash_list(&items, account, window.upcast_ref(), move |items| {
            restore_items(&restoring, server, "alice", "pw", &items);
        });
        let mut subtitles = Vec::new();
        subtitles_of(&list.extra_child().unwrap(), &mut subtitles);
        let list_body = list.body().to_string();
        let enabled = list.is_response_enabled("restore");
        let mut confirmation = None;
        if enabled {
            list.emit_by_name::<()>("response", &[&"restore"]);
            let confirm = window
                .visible_dialog()
                .and_downcast::<libadwaita::AlertDialog>()
                .expect("the confirmation is on screen");
            confirmation = Some(confirm.body().to_string());
            assert!(moved.borrow().is_empty());
            confirm.emit_by_name::<()>("response", &[&"restore"]);
        }
        window.destroy();
        let mut restored = moved.borrow().clone();
        restored.sort();
        Flow {
            list_body,
            enabled,
            confirmation,
            restored,
            subtitles,
        }
    }

    fn with_trash(check: impl FnOnce() + Send + std::panic::UnwindSafe + 'static) {
        crate::ui::test_helpers::gtk_smoke(move || {
            libadwaita::init().unwrap();
            crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
            check();
            crate::util::i18n::reset_locale();
        });
    }

    #[test]
    fn restore_all_covers_only_the_synced_folders() {
        with_trash(|| {
            let flow = restore_flow(
                &syncing(&["/Docs", "/Photos/2026"]),
                &[
                    ("in.d1", Some("Docs/a.txt"), false),
                    ("deep.d1", Some("Docs/x/y/b.txt"), false),
                    ("folder.d1", Some("Docs"), true),
                    ("nested.d1", Some("Photos/2026/c.jpg"), false),
                    // Same prefix, another folder.
                    ("sibling.d1", Some("Docs2/a.txt"), false),
                    ("case.d1", Some("docs/a.txt"), false),
                    ("space.d1", Some(" Docs/a.txt"), false),
                    ("file.d1", Some("Docs"), false),
                    ("above.d1", Some("Photos"), true),
                    ("beside.d1", Some("Photos/2025/c.jpg"), false),
                    ("none.d1", None, false),
                    ("climbs.d1", Some("Docs/../Private/a.txt"), false),
                ],
            );
            assert_eq!(
                flow.restored,
                ["deep.d1", "folder.d1", "in.d1", "nested.d1"]
            );
            assert_eq!(
                flow.confirmation.unwrap(),
                "4 items from synced folders will be restored. \
                 6 items outside the synced folders will stay in the server trash. \
                 2 items with an unknown original location will stay in the server trash."
            );
            assert!(
                flow.list_body.ends_with(
                    "Restore All covers only items from folders synced on this computer: \
                     4 of 12. The other items can be restored from the Nextcloud web page."
                ),
                "{}",
                flow.list_body
            );
            let marked = |mark: &str| {
                flow.subtitles
                    .iter()
                    .filter(|s| s.starts_with(mark))
                    .count()
            };
            assert_eq!(marked("Not in a synced folder · "), 6);
            assert_eq!(marked("Original location unknown · "), 2);
            assert_eq!(flow.subtitles.len(), 12);
        });
    }

    #[test]
    fn paths_are_compared_as_the_server_and_the_config_write_them() {
        with_trash(|| {
            let flow = restore_flow(
                &syncing(&["/My Docs/a%20b/", "/Fotos &amp; más"]),
                &[
                    ("literal.d1", Some("My Docs/a%20b/x"), false),
                    ("decoded.d1", Some("My Docs/a b/x"), false),
                    ("slash.d1", Some("/My Docs/a%20b/dir/"), true),
                    ("entity.d1", Some("Fotos &amp;amp; más/x"), false),
                    ("plain.d1", Some("Fotos &amp; más/x"), false),
                ],
            );
            assert_eq!(flow.restored, ["entity.d1", "literal.d1", "slash.d1"]);
        });
    }

    #[test]
    fn the_synced_account_root_covers_every_known_location() {
        with_trash(|| {
            // Overlapping folders count an item once.
            let flow = restore_flow(
                &syncing(&["", "/Docs", "/Docs/x"]),
                &[
                    ("a.d1", Some("a.txt"), false),
                    ("b.d1", Some("Docs/x/b.txt"), false),
                    ("none.d1", None, false),
                ],
            );
            assert_eq!(flow.restored, ["a.d1", "b.d1"]);
            assert_eq!(
                flow.confirmation.unwrap(),
                "2 items from synced folders will be restored. \
                 1 item with an unknown original location will stay in the server trash."
            );
        });
    }

    #[test]
    fn restore_all_is_off_when_nothing_is_covered() {
        with_trash(|| {
            let entries = [
                ("a.d1", Some("Other/a.txt"), false),
                ("none.d1", None, false),
            ];
            let none_synced = restore_flow(&syncing(&[]), &entries);
            assert!(!none_synced.enabled);
            assert!(none_synced.restored.is_empty());
            assert!(
                none_synced.list_body.ends_with(
                    "No folder of this account is synced on this computer. \
                     Items can be restored from the Nextcloud web page."
                ),
                "{}",
                none_synced.list_body
            );
            let none_covered = restore_flow(&syncing(&["/Docs"]), &entries);
            assert!(!none_covered.enabled);
            assert!(
                none_covered.list_body.ends_with(
                    "None of these items comes from a folder synced on this computer. \
                     They can be restored from the Nextcloud web page."
                ),
                "{}",
                none_covered.list_body
            );
            assert!(!restore_flow(&syncing(&["/Docs"]), &[]).enabled);
        });
    }

    #[test]
    fn each_account_restores_from_its_own_folders() {
        with_trash(|| {
            let entries = [
                ("docs.d1", Some("Docs/a"), false),
                ("photos.d1", Some("Photos/b"), false),
            ];
            let docs = restore_flow(&syncing(&["/Docs"]), &entries);
            assert_eq!(docs.restored, ["docs.d1"]);
            let photos = restore_flow(&syncing(&["/Photos"]), &entries);
            assert_eq!(photos.restored, ["photos.d1"]);
        });
    }

    #[test]
    fn the_confirmation_mentions_covered_items_left_out_of_the_list() {
        with_trash(|| {
            let mut entries = vec![("out.d1", Some("Other/a"), false); TRASH_LIST_CAP];
            entries.push(("in.d1", Some("Docs/a"), false));
            let flow = restore_flow(&syncing(&["/Docs"]), &entries);
            assert_eq!(flow.restored, ["in.d1"]);
            assert_eq!(
                flow.confirmation.unwrap(),
                "1 item from a synced folder will be restored. \
                 This includes items that are not shown in the list. \
                 50 items outside the synced folders will stay in the server trash."
            );
        });
    }
}

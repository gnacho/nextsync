//! Server trash dialog (issue #38).
//!
//! The deletion review can offer a real restore from the Nextcloud
//! trashbin: the trash items are listed (name, original location and
//! deletion date) and a Restore All issues the WebDAV `MOVE`s that put
//! everything back where it came from. OpenCloud has no documented
//! trashbin endpoint, so the entry point stays hidden for those accounts.

use libadwaita::prelude::*;

use crate::nextcloud::api::{ApiError, NextcloudApi, TrashItem};
use crate::nextcloud::credentials::CredentialsStore;
use crate::storage::config::AccountConfig;
use crate::util::i18n::t;

/// Cap of trash rows rendered in the dialog; bigger trashbins show a
/// trailing "and N more" line (bounded like the pending-changes view).
pub const TRASH_LIST_CAP: usize = 50;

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

/// Present the trash listing and the Restore All action.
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
            .map_err(|error| error.to_string())
    });
    let parent = parent.clone();
    let account_for_list = account.clone();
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
        present_trash_list(&items, &account_for_list, &parent);
    });
}

/// Show the (already fetched) trash items with the Restore All action.
fn present_trash_list(items: &[TrashItem], account: &AccountConfig, parent: &gtk4::Widget) {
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
        let row = libadwaita::ActionRow::builder()
            .title(trash_row_title(item))
            .subtitle(trash_row_subtitle(item))
            .title_lines(1)
            .subtitle_lines(1)
            .build();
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
    // The trashbin retention window is server-side (commonly 30 days);
    // the dates above tell what is still restorable.
    let heading = t("Deleted files can be restored to their original location. The retention window depends on the server settings.");

    let dialog = libadwaita::AlertDialog::new(Some(t("Server Trash")), Some(heading));
    dialog.set_extra_child(Some(&scrolled));
    dialog.add_response("close", t("Close"));
    dialog.add_response("restore", t("Restore All"));
    dialog.set_response_appearance("restore", libadwaita::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("close"));

    let restorable: Vec<TrashItem> = items.to_vec();
    let account = account.clone();
    let parent_for_response = parent.clone();
    dialog.connect_response(None, move |dialog, response| {
        if response != "restore" {
            return;
        }
        dialog.force_close();
        restore_all(restorable.clone(), &account, &parent_for_response);
    });
    dialog.present(Some(parent));
}

/// Restore every item in turn and return why the failed ones failed.
fn restore_items(
    api: &NextcloudApi,
    server: &str,
    login: &str,
    password: &str,
    items: &[TrashItem],
) -> Vec<ApiError> {
    items
        .iter()
        .filter_map(|item| api.restore_trash_item(server, login, password, item).err())
        .collect()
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
        ApiError::InvalidResponse => error.to_string(),
    }
}

/// Title and detail of the closing dialog: the count, then each distinct
/// cause once.
fn restore_report(total: usize, failures: &[ApiError]) -> (String, String) {
    let title = t("{count} of {total} items were restored from the server trash.")
        .replacen("{count}", &(total - failures.len()).to_string(), 1)
        .replacen("{total}", &total.to_string(), 1);
    let mut lines: Vec<String> = Vec::new();
    for cause in failures.iter().map(restore_failure_cause) {
        if !lines.contains(&cause) {
            lines.push(cause);
        }
    }
    // An item answering 404 is no longer in the trash.
    if failures
        .iter()
        .any(|error| *error != ApiError::Http { status: 404 })
    {
        lines.push(t("Items that could not be restored stay in the server trash.").to_string());
    }
    (title, lines.join("\n"))
}

/// The closing dialog. `on_close` runs once the user dismisses it.
fn present_restore_report(
    title: &str,
    detail: &str,
    parent: &gtk4::Widget,
    on_close: impl Fn() + 'static,
) -> libadwaita::AlertDialog {
    let dialog = libadwaita::AlertDialog::new(Some(title), Some(detail));
    dialog.add_response("close", t("Close"));
    dialog.set_close_response("close");
    dialog.connect_response(None, move |_, _| on_close());
    dialog.present(Some(parent));
    dialog
}

/// Restore every item sequentially off the UI thread, then report. After a
/// failure the trash is listed again, so the user sees what is left.
fn restore_all(items: Vec<TrashItem>, account: &AccountConfig, parent: &gtk4::Widget) {
    // The account travels as plain data; the password is resolved inside
    // the blocking closure and never leaves it.
    let parent = parent.clone();
    let account = account.clone();
    let account_for_restore = account.clone();
    let restore = gio::spawn_blocking(move || -> Option<(usize, Vec<ApiError>)> {
        let account = account_for_restore;
        let password = CredentialsStore::get_for_account(
            &account.id,
            &account.server_url,
            &account.login_name,
        )
        .ok()
        .flatten()?;
        let failures = restore_items(
            &NextcloudApi::new(),
            &account.server_url,
            &account.login_name,
            &password,
            &items,
        );
        Some((items.len(), failures))
    });
    glib::spawn_future_local(async move {
        let Ok(outcome) = restore.await else {
            return;
        };
        let (title, detail, failed) = match outcome {
            Some((total, failures)) => {
                let (title, detail) = restore_report(total, &failures);
                (title, detail, !failures.is_empty())
            }
            None => (
                t("Server Trash").to_string(),
                t("No saved credentials").to_string(),
                false,
            ),
        };
        let widget = parent.clone();
        present_restore_report(&title, &detail, &parent, move || {
            if failed {
                present_server_trash(&account, &widget);
            }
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
    use crate::storage::config::AccountConfig;

    fn item(filename: &str, original: Option<&str>, deleted: Option<i64>) -> TrashItem {
        TrashItem {
            filename: filename.to_string(),
            trash_name: filename.to_string(),
            original_location: original.map(str::to_string),
            deletion_time: deleted,
            is_collection: false,
        }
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

    #[test]
    fn restore_report_names_each_cause_once() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let stays = "Items that could not be restored stay in the server trash.";
        assert_eq!(
            restore_report(2, &[]),
            (
                "2 of 2 items were restored from the server trash.".to_string(),
                String::new()
            )
        );
        let http = |status| ApiError::Http { status };
        let (title, detail) = restore_report(3, &[http(507), http(507)]);
        assert_eq!(title, "1 of 3 items were restored from the server trash.");
        assert_eq!(
            detail,
            format!("Not enough free space on the server.\n{stays}")
        );
        // Gone from the trash: nothing to say it stays there.
        assert_eq!(
            restore_report(1, &[http(404)]).1,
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
            assert_eq!(restore_report(1, &[error]).1, format!("{cause}\n{stays}"));
        }
        crate::util::i18n::reset_locale();
    }

    /// Answers the user endpoint, then one status per `MOVE`.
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
                (self.0.borrow_mut().remove(0), "")
            } else {
                (200, r#"{"ocs":{"data":{"id":"alice"}}}"#)
            };
            Ok(crate::nextcloud::api::HttpResponse {
                status,
                body: body.into(),
            })
        }
    }

    #[test]
    fn restore_items_goes_on_after_a_failure() {
        let api = NextcloudApi::with_http(Box::new(Statuses(vec![201, 404, 507].into())));
        let items = [
            item("a.d1", None, None),
            item("b.d1", None, None),
            item("c.d1", None, None),
        ];
        assert_eq!(
            restore_items(&api, "https://many.example.com", "alice", "pw", &items),
            vec![
                ApiError::Http { status: 404 },
                ApiError::Http { status: 507 }
            ]
        );
    }

    #[test]
    fn restore_report_dialog_runs_the_refresh_when_closed() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let window = gtk4::Window::new();
            let closed = std::rc::Rc::new(std::cell::Cell::new(0));
            let seen = closed.clone();
            let dialog = present_restore_report(
                "title",
                "detail",
                window.upcast_ref::<gtk4::Widget>(),
                move || seen.set(seen.get() + 1),
            );
            assert_eq!(closed.get(), 0);
            dialog.emit_by_name::<()>("response", &[&"close"]);
            assert_eq!(closed.get(), 1);
        });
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
            let account = AccountConfig::default();
            present_trash_list(&items, &account, window.upcast_ref::<gtk4::Widget>());
            crate::util::i18n::reset_locale();
        });
    }
}

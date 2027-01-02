//! Per-folder status row with a live state glyph.
//!
//! Fase 5 (Task 5.1): mirrors `ui/folder_status.py`. One row per synchronized
//! folder showing its current state (a check when synchronized, a spinner
//! while syncing), a subtitle with the remote path and the last sync stamp,
//! and a more (…) menu with the per-folder actions.
//!
//! The row subscribes to the folder's [`StateController`] and re-renders on
//! every change; when no controller is available it renders the
//! `Unconfigured` presentation statically.

use std::path::Path;
use std::rc::Rc;

use libadwaita::prelude::*;

use crate::core::account_runtime::FolderRuntime;
use crate::core::exclusions::ExclusionMatcher;
use crate::state::{AppState, StateController, StateSnapshot};
use crate::storage::config::FolderConfig;
use crate::util::i18n::{plural, t};

/// The `(icon_name, status_label)` pair for a folder state, mirroring the
/// Python `STATE_PRESENTATION` table. The label is translated through
/// [`t`]; because every msgid is a `'static` literal the signature keeps
/// `'static` lifetimes.
pub fn folder_status_presentation(state: AppState) -> (&'static str, &'static str) {
    match state {
        AppState::Unconfigured => (
            "io.github.gnacho.nextsync.row-not-configured",
            t("Not Configured"),
        ),
        AppState::IdleOk => ("io.github.gnacho.nextsync.row-ok", t("Synchronized")),
        AppState::IdleManualOnly => (
            "io.github.gnacho.nextsync.row-paused",
            t("Automatic Sync Is Off"),
        ),
        AppState::IdleNotSynced => (
            "io.github.gnacho.nextsync.row-paused",
            t("Not Synchronized Yet"),
        ),
        AppState::SyncQueued => (
            "io.github.gnacho.nextsync.row-paused",
            t("Waiting to synchronize"),
        ),
        AppState::Syncing => ("io.github.gnacho.nextsync.row-syncing", t("Synchronizing…")),
        AppState::PausedUser => ("io.github.gnacho.nextsync.row-paused", t("Paused")),
        AppState::PausedBattery => (
            "io.github.gnacho.nextsync.row-battery",
            t("Paused on Battery"),
        ),
        AppState::Offline => ("io.github.gnacho.nextsync.row-offline", t("Offline")),
        AppState::Error => (
            "io.github.gnacho.nextsync.row-error",
            t("Synchronization Error"),
        ),
        AppState::AuthRequired => (
            "io.github.gnacho.nextsync.row-error",
            t("Credentials rejected"),
        ),
        AppState::KeyringLocked => (
            "io.github.gnacho.nextsync.row-error",
            t("Password Keyring Locked"),
        ),
        AppState::KeyringUnavailable => (
            "io.github.gnacho.nextsync.row-error",
            t("Password Keyring Unavailable"),
        ),
        AppState::AnotherUser => (
            "io.github.gnacho.nextsync.row-error",
            t("User name belongs to another user"),
        ),
        AppState::DeleteReview => ("io.github.gnacho.nextsync.row-error", t("Review Deletions")),
    }
}

/// The color class a folder state's icon carries: green while synchronized
/// and red when the folder needs attention.
pub fn folder_status_color(state: AppState) -> Option<&'static str> {
    match state {
        AppState::IdleOk => Some("success"),
        AppState::Error
        | AppState::AuthRequired
        | AppState::KeyringLocked
        | AppState::KeyringUnavailable
        | AppState::AnotherUser
        | AppState::DeleteReview => Some("error"),
        _ => None,
    }
}

/// The translated subtitle segment for a synced folder ("Synced in local
/// {folder}", issue #78). The folder is the remote path without its leading
/// slash: the name is what matters, the slash is noise.
pub fn remote_label(remote_path: &str) -> String {
    let folder = remote_path.trim_start_matches('/');
    t("Remote folder: {folder}").replace("{folder}", folder)
}

/// The translated suffix for the folder's local used space ("{size} local",
/// issue #43).
pub fn local_size_label(bytes: u64) -> String {
    t("{size} local").replace("{size}", &crate::nextcloud::api::format_bytes(bytes))
}

/// One line of live progress for a folder row (issue #86): the translated
/// action, the file being operated on and, when the engine reports one, the
/// operation counter for the whole run.
pub fn progress_line_text(
    progress: &crate::nextcloud::sync_progress::SyncProgress,
    file: &str,
) -> String {
    if progress.action == "checking" && progress.processed > 0 {
        // Several folders are listed at once, so one path says little; the
        // growing count shows that the sync is alive.
        return plural(
            u64::from(progress.processed),
            t("Checking the server · {count} folder"),
            t("Checking the server · {count} folders"),
        )
        .replace("{count}", &progress.processed.to_string());
    }
    let action = match progress.action.as_str() {
        "download" => t("Downloading {file}"),
        "upload" => t("Uploading {file}"),
        "delete" => t("Deleting {file}"),
        "conflict" => t("Conflict on {file}"),
        "checking" => t("Checking {file}"),
        _ => t("Processing {file}"),
    }
    .replace("{file}", file);
    let action = if progress.bytes_total > 0 {
        use crate::nextcloud::sync_progress::human_bytes;
        format!(
            "{action} · {} / {}",
            human_bytes(progress.bytes_done, 1),
            human_bytes(progress.bytes_total, 1)
        )
    } else {
        action
    };
    if progress.processed > 0 {
        plural(
            u64::from(progress.processed),
            t("{action} · {count} file"),
            t("{action} · {count} files"),
        )
        .replace("{action}", &action)
        .replace("{count}", &progress.processed.to_string())
    } else {
        action
    }
}

fn title_column(widget: &gtk4::Widget) -> Option<gtk4::Box> {
    if let Some(column) = widget.downcast_ref::<gtk4::Box>() {
        if column.has_css_class("title") {
            return Some(column.clone());
        }
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(found) = title_column(&current) {
            return Some(found);
        }
        child = current.next_sibling();
    }
    None
}

/// Recursively sum the size of the regular files below `root`, skipping
/// symlinks entirely (their targets are not part of the synchronized tree) and
/// what the engine leaves out, such as its journal (issue #505).
///
/// Iterative like [`crate::core::delete_guard::scan_local_files`] so deep
/// trees cannot overflow the stack; unreadable directories contribute
/// nothing.
pub fn local_tree_size(root: &Path, matcher: &ExclusionMatcher) -> u64 {
    use std::fs;
    if !root.is_dir() {
        return 0;
    }
    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(children) = fs::read_dir(&directory) else {
            continue;
        };
        for child in children.flatten() {
            let Ok(kind) = child.file_type() else {
                continue;
            };
            let path = child.path();
            if matcher.excludes_below(root, &path, kind.is_dir()) {
                continue;
            }
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                total += child.metadata().map(|meta| meta.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// How a last-sync stamp is rendered, mirroring `AccountView._format_sync_stamp`.
///
/// Not-yet-synced folders show a "Not yet synchronized" label; otherwise the
/// stamp is re-formatted as `%x %H:%M` in the local timezone. Returns the
/// subtitle segment (empty when nothing is available).
pub fn format_sync_stamp(value: Option<&str>) -> String {
    match value {
        None | Some("") => t("Not yet synchronized").to_string(),
        Some(raw) => match parse_iso8601(raw) {
            Some((date, time)) => format!("{date} {time}"),
            None => raw.to_string(),
        },
    }
}

/// Best-effort ISO-8601 local rendering (`%x %H:%M` in a C-locale-free way):
/// splits the date part and the time part of a timestamp.
fn parse_iso8601(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    let (date_part, time_part) = raw.split_once(['T', ' '])?;
    let date = date_part.replace('-', "/");
    let time = time_part.chars().take(5).collect::<String>();
    Some((date, time))
}

/// Match folder sessions to folder runtimes by `folder.id` in session order.
/// A folder without a runtime yields `None` and the row degrades to a static
/// presentation.
pub fn pair_folder_runtimes(
    folders: &[FolderConfig],
    runtimes: &std::collections::HashMap<String, FolderRuntime>,
) -> Vec<(FolderConfig, Option<FolderRuntime>)> {
    folders
        .iter()
        .map(|folder| (folder.clone(), runtimes.get(&folder.id).cloned()))
        .collect()
}

/// Per-folder menu callbacks. All optional; the corresponding menu item is
/// omitted when `None`.
#[derive(Default)]
pub struct FolderRowCallbacks {
    pub on_open: Option<Rc<dyn Fn()>>,
    pub on_edit_ignored: Option<Rc<dyn Fn()>>,
    pub on_force_sync: Option<Rc<dyn Fn()>>,
    pub on_toggle_pause: Option<Rc<dyn Fn()>>,
    pub on_remove: Option<Rc<dyn Fn()>>,
    pub on_pending_changes: Option<Rc<dyn Fn()>>,
    pub on_review_deletions: Option<Rc<dyn Fn()>>,
    pub on_resolve_conflicts: Option<Rc<dyn Fn()>>,
}

/// A GTK action row rendering one synchronized folder with live status.
pub struct FolderStatusRow {
    pub row: libadwaita::ActionRow,
    /// The row plus its run-progress bar (issue #90); what the folder list
    /// appends.
    pub slot: gtk4::Box,
    icon: gtk4::Image,
    spinner: gtk4::Spinner,
    progress_bar: gtk4::ProgressBar,
    /// Suffix label with the folder's local used space (issue #43); hidden
    /// until a size is known.
    pub local_size: gtk4::Label,
    /// Suffix label with the live per-file progress (issue #86); hidden
    /// while no synchronization is running.
    progress_label: gtk4::Label,
    _menu_button: gtk4::MenuButton,
    menu_model: gio::Menu,
    pending_item: Option<gio::MenuItem>,
    _actions: std::collections::HashMap<String, gio::SimpleAction>,
    format_last_sync: Option<Rc<dyn Fn() -> String>>,
    remote_path: String,
    _subscription: Option<crate::state::Subscription>,
    _progress_subscription: Option<crate::state::Subscription>,
}

impl FolderStatusRow {
    /// Build the row for one folder. `state` drives the live rendering.
    pub fn new(
        folder: FolderConfig,
        state: Option<StateController>,
        callbacks: FolderRowCallbacks,
        format_last_sync: Option<Rc<dyn Fn() -> String>>,
        is_paused: Option<Rc<dyn Fn() -> bool>>,
    ) -> Self {
        let name = Path::new(&folder.local_root)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_string())
            .unwrap_or_else(|| folder.local_root.clone());
        let row = crate::ui::plain_row(&name);
        row.set_title_lines(1);
        row.set_subtitle_lines(1);
        row.set_activatable(true);
        row.set_selectable(false);
        // The bold folder name (issue #78) comes from the app-wide style
        // provider; the internal title label has no public handle.
        row.add_css_class("folder-source");

        let icon = gtk4::Image::builder()
            .icon_name("folder-symbolic")
            .pixel_size(22)
            .build();
        row.add_prefix(&icon);

        // Local used-space suffix (issue #43); stays hidden until the
        // background walk delivers a size.
        let local_size = gtk4::Label::builder()
            .css_classes(["dim-label"])
            .valign(gtk4::Align::Center)
            .visible(false)
            .build();
        row.add_suffix(&local_size);

        // Live per-file progress (issue #86): a full-width caption under the
        // run bar, matching the bar's width while a run is in flight, gone
        // when it ends.
        let progress_label = gtk4::Label::builder()
            .css_classes(["dim-label", "caption"])
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .visible(false)
            .build();

        let spinner = gtk4::Spinner::builder().build();
        spinner.set_visible(false);
        row.add_suffix(&spinner);

        // The green run progress under the row (issue #90): a slim
        // indeterminate bar while the run is in flight (the engine reports
        // operations done, never a total), gone when it ends. The row, the
        // bar and the progress caption share a vertical slot that the folder
        // list appends.
        // Issue #248: the bar keeps its 3 px height but is inset from the card
        // corners and separated from the row border, which used to disappear
        // under it while a run was in flight.
        let progress_bar = gtk4::ProgressBar::builder()
            .hexpand(true)
            .valign(gtk4::Align::End)
            .height_request(3)
            .margin_start(12)
            .margin_end(12)
            .margin_top(2)
            .visible(false)
            .build();
        progress_bar.add_css_class("nextsync-run-bar");
        let slot = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(0)
            .build();
        slot.append(&row);
        slot.append(&progress_bar);
        // Under the state text, wherever the icon and the theme put it: the
        // row's own column of title and subtitle (`box.title` in its CSS
        // nodes).
        match title_column(row.upcast_ref()) {
            Some(column) => column.append(&progress_label),
            None => slot.append(&progress_label),
        }

        let menu_button = gtk4::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(t("Folder options"))
            .valign(gtk4::Align::Center)
            .css_classes(["flat"])
            .build();
        row.add_suffix(&menu_button);

        let menu_actions = gio::SimpleActionGroup::new();
        row.insert_action_group("folder", Some(&menu_actions));

        let mut actions: std::collections::HashMap<String, gio::SimpleAction> =
            std::collections::HashMap::new();
        for (name, callback) in [
            ("open", callbacks.on_open.clone()),
            ("edit-ignored", callbacks.on_edit_ignored.clone()),
            ("force-sync", callbacks.on_force_sync.clone()),
            ("toggle-pause", callbacks.on_toggle_pause.clone()),
            ("remove", callbacks.on_remove.clone()),
            ("pending-changes", callbacks.on_pending_changes.clone()),
            ("review-deletions", callbacks.on_review_deletions.clone()),
            ("resolve-conflicts", callbacks.on_resolve_conflicts.clone()),
        ] {
            let Some(callback) = callback else { continue };
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(move |_action, _param| callback());
            menu_actions.add_action(&action);
            actions.insert(name.to_string(), action);
        }
        let menu = gio::Menu::new();
        if actions.contains_key("open") {
            let item = gio::MenuItem::new(Some(t("Open local folder")), Some("folder.open"));
            item.set_icon(&gio::ThemedIcon::new("folder-open-symbolic"));
            menu.append_item(&item);
        }
        if actions.contains_key("edit-ignored") {
            let item =
                gio::MenuItem::new(Some(t("Edit ignored files")), Some("folder.edit-ignored"));
            item.set_icon(&gio::ThemedIcon::new("text-x-generic-symbolic"));
            menu.append_item(&item);
        }
        if actions.contains_key("force-sync") {
            let item = gio::MenuItem::new(Some(t("Force sync now")), Some("folder.force-sync"));
            item.set_icon(&gio::ThemedIcon::new("emblem-synchronizing-symbolic"));
            menu.append_item(&item);
        }
        if actions.contains_key("resolve-conflicts") {
            let item = gio::MenuItem::new(
                Some(t("Resolve conflicts")),
                Some("folder.resolve-conflicts"),
            );
            item.set_icon(&gio::ThemedIcon::new(
                "io.github.gnacho.nextsync.list-checks-symbolic",
            ));
            menu.append_item(&item);
        }
        if actions.contains_key("review-deletions") {
            let item =
                gio::MenuItem::new(Some(t("Review deletions")), Some("folder.review-deletions"));
            item.set_icon(&gio::ThemedIcon::new("io.github.gnacho.nextsync.row-error"));
            menu.append_item(&item);
        }
        if actions.contains_key("toggle-pause") {
            let paused = is_paused.as_ref().map(|f| f()).unwrap_or(false);
            let item = gio::MenuItem::new(
                Some(if paused {
                    t("Resume sync")
                } else {
                    t("Pause sync")
                }),
                Some("folder.toggle-pause"),
            );
            item.set_icon(&gio::ThemedIcon::new(if paused {
                "media-playback-start-symbolic"
            } else {
                "media-playback-pause-symbolic"
            }));
            menu.append_item(&item);
        }
        if actions.contains_key("remove") {
            let item = gio::MenuItem::new(Some(t("Remove synchronization")), Some("folder.remove"));
            item.set_icon(&gio::ThemedIcon::new("user-trash-symbolic"));
            menu.append_item(&item);
        }
        // Pending-changes menu item (issue #92): only offered once a scan
        // finds something pending. The action exists from the start; the
        // item joins the model on demand.
        let pending_item = actions.contains_key("pending-changes").then(|| {
            let item =
                gio::MenuItem::new(Some(t("Pending changes…")), Some("folder.pending-changes"));
            item.set_icon(&gio::ThemedIcon::new(
                "io.github.gnacho.nextsync.list-checks-symbolic",
            ));
            item
        });
        let popover = gtk4::PopoverMenu::from_model(Some(&menu));
        menu_button.set_popover(Some(&popover));

        let remote_path = folder.remote_path.clone();
        let mut this = Self {
            row,
            slot,
            icon,
            spinner,
            progress_bar,
            local_size,
            progress_label,
            _menu_button: menu_button,
            menu_model: menu,
            pending_item,
            _actions: actions,
            format_last_sync,
            remote_path: remote_path.clone(),
            _subscription: None,
            _progress_subscription: None,
        };

        match state {
            Some(controller) => {
                let icon = this.icon.clone();
                let spinner = this.spinner.clone();
                let progress_bar = this.progress_bar.clone();
                let row = this.row.clone();
                let slot = this.slot.clone();
                let remote_path = this.remote_path.clone();
                let format_last_sync = this.format_last_sync.clone();
                let subscription = controller.subscribe(move |snapshot: &StateSnapshot| {
                    render(
                        &row,
                        &icon,
                        &spinner,
                        &progress_bar,
                        &remote_path,
                        format_last_sync.as_ref().map(|f| f()),
                        snapshot,
                    );
                    // Issue #150: GTK may not repaint the row when properties
                    // are updated from a subscription callback. Force a redraw
                    // of the whole slot so state, spinner, bar and caption all
                    // update together.
                    slot.queue_draw();
                });
                this._subscription = Some(subscription);
                // Live per-file progress (issue #86). Only the widgets are
                // captured, so the closure dies with the label and the row.
                let progress_label = this.progress_label.clone();
                let progress_subscription =
                    controller.subscribe_progress(move |progress| match progress {
                        Some(progress) if progress.is_operation() => {
                            let file = std::path::Path::new(&progress.path)
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| progress.path.clone());
                            progress_label.set_text(&progress_line_text(progress, &file));
                            progress_label.set_visible(true);
                            progress_label.queue_draw();
                        }
                        _ => {
                            progress_label.set_visible(false);
                            progress_label.queue_draw();
                        }
                    });
                this._progress_subscription = Some(progress_subscription);
            }
            None => {
                let snapshot = StateSnapshot::new(AppState::Unconfigured);
                render(
                    &this.row,
                    &this.icon,
                    &this.spinner,
                    &this.progress_bar,
                    &this.remote_path,
                    this.format_last_sync.as_ref().map(|f| f()),
                    &snapshot,
                );
            }
        }
        this
    }

    /// Show (or clear) the local used-space suffix (issue #43).
    pub fn set_local_size(&self, text: &str) {
        self.local_size.set_text(text);
        self.local_size.set_visible(!text.is_empty());
    }

    /// Handle for the pending-changes menu gating (issue #92): enough state
    /// to add or drop the item from another closure without owning the row.
    /// The labels in the folder's options menu.
    #[cfg(test)]
    pub(crate) fn menu_labels(&self) -> Vec<String> {
        (0..self.menu_model.n_items())
            .filter_map(|index| {
                self.menu_model
                    .item_attribute_value(index, "label", None)?
                    .get::<String>()
            })
            .collect()
    }

    pub fn pending_handle(&self) -> PendingMenuHandle {
        PendingMenuHandle {
            menu_model: self.menu_model.clone(),
            pending_item: self.pending_item.clone(),
            in_menu: std::cell::Cell::new(false),
        }
    }
}

impl Drop for FolderStatusRow {
    /// Unsubscribe the live state/progress callbacks so they stop touching the
    /// row's widgets once the row leaves the tree (issue #121). A plain drop
    /// keeps the subscription active and leaks the closures, the same crash
    /// vector fixed for the account view in #102.
    fn drop(&mut self) {
        if let Some(mut subscription) = self._subscription.take() {
            subscription.unsubscribe();
        }
        if let Some(mut progress) = self._progress_subscription.take() {
            progress.unsubscribe();
        }
    }
}

/// Detached control of the pending-changes menu item (issue #92): the scan
/// runs off the UI thread and reports through [`PendingMenuHandle`].
#[derive(Clone)]
pub struct PendingMenuHandle {
    menu_model: gio::Menu,
    pending_item: Option<gio::MenuItem>,
    in_menu: std::cell::Cell<bool>,
}

impl PendingMenuHandle {
    /// Offer (or drop) the entry based on a scan result.
    pub fn set_pending_changes(&self, pending: bool) {
        if pending && !self.in_menu.get() {
            if let Some(item) = &self.pending_item {
                self.menu_model.append_item(item);
                self.in_menu.set(true);
            }
        } else if !pending && self.in_menu.get() {
            let position = self.menu_model.n_items().saturating_sub(1);
            self.menu_model.remove(position);
            self.in_menu.set(false);
        }
    }
}

/// Render one snapshot into the row widgets.
fn render(
    row: &libadwaita::ActionRow,
    icon: &gtk4::Image,
    spinner: &gtk4::Spinner,
    progress_bar: &gtk4::ProgressBar,
    remote_path: &str,
    last_sync: Option<String>,
    snapshot: &StateSnapshot,
) {
    let (icon_name, status) = folder_status_presentation(snapshot.state);
    let syncing = snapshot.state == AppState::Syncing;
    let queued = snapshot.state == AppState::SyncQueued;
    // The state glyph carries its own color (fixed-color SVGs), so no CSS
    // tint class is needed; while syncing the spinner is the status.
    icon.set_visible(!syncing);
    icon.set_icon_name(Some(icon_name));
    spinner.set_visible(syncing);
    if syncing {
        spinner.start();
    } else {
        spinner.stop();
    }
    // Issue #90: the slim green run bar pulses while the run is in flight
    // and disappears when it ends (queued shows it idle at zero).
    progress_bar.set_visible(syncing || queued);
    if syncing {
        progress_bar.pulse();
    }
    // The synced-in-local segment belongs to the synchronized state only and
    // already says "Local copy of {folder}", so the redundant "Synchronized"
    // status is dropped there (issue #108): the green check already conveys it.
    // Attention states surface the scheduler's specific message (which says
    // what the attention is and what to do) instead of a generic label (#95).
    let mut parts: Vec<String> = Vec::new();
    if !remote_path.is_empty() && snapshot.state == AppState::IdleOk {
        parts.push(remote_label(remote_path));
    } else if matches!(
        snapshot.state,
        AppState::AuthRequired
            | AppState::KeyringLocked
            | AppState::KeyringUnavailable
            | AppState::AnotherUser
            | AppState::Error
    ) && !snapshot.message.is_empty()
    {
        parts.push(snapshot.message.clone());
    } else if snapshot.state == AppState::SyncQueued && !snapshot.message.is_empty() {
        // Issue #165: surface the specific reason the run is queued (e.g.
        // waiting behind the shared permit) instead of the generic
        // "Waiting to synchronize" label. When the message is exactly the
        // generic label the row keeps the label and does not repeat itself.
        if snapshot.message != status {
            parts.push(snapshot.message.clone());
        } else {
            parts.push(status.to_string());
        }
    } else {
        parts.push(status.to_string());
    }
    if let Some(last_sync) = last_sync {
        parts.push(last_sync);
    }
    row.set_subtitle(&parts.join(" · "));
    if !snapshot.message.is_empty() {
        row.set_tooltip_text(Some(&snapshot.message));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::i18n::{reset_locale, set_locale, Locale};

    #[test]
    fn presentation_covers_every_state() {
        set_locale(Locale::English);
        for state in [
            AppState::Unconfigured,
            AppState::IdleOk,
            AppState::IdleManualOnly,
            AppState::SyncQueued,
            AppState::Syncing,
            AppState::PausedUser,
            AppState::PausedBattery,
            AppState::Offline,
            AppState::Error,
            AppState::AuthRequired,
            AppState::KeyringLocked,
            AppState::KeyringUnavailable,
            AppState::AnotherUser,
            AppState::DeleteReview,
        ] {
            let (icon, label) = folder_status_presentation(state);
            assert!(!icon.is_empty());
            assert!(!label.is_empty());
        }
        reset_locale();
    }

    #[test]
    fn idle_ok_presents_as_synchronized() {
        set_locale(Locale::English);
        let (icon, label) = folder_status_presentation(AppState::IdleOk);
        assert_eq!(icon, "io.github.gnacho.nextsync.row-ok");
        assert_eq!(label, "Synchronized");
        assert_eq!(folder_status_color(AppState::IdleOk), Some("success"));
        reset_locale();
    }

    #[test]
    fn syncing_presents_with_spinner_icon() {
        set_locale(Locale::English);
        let (icon, label) = folder_status_presentation(AppState::Syncing);
        assert_eq!(icon, "io.github.gnacho.nextsync.row-syncing");
        assert_eq!(label, "Synchronizing…");
        assert_eq!(folder_status_color(AppState::Syncing), None);
        reset_locale();
    }

    #[test]
    fn per_state_icons_and_colors() {
        // Native theme icons; attention states turn red.
        assert_eq!(
            folder_status_presentation(AppState::SyncQueued).0,
            "io.github.gnacho.nextsync.row-paused"
        );
        assert_eq!(folder_status_color(AppState::SyncQueued), None);
        for state in [
            AppState::Error,
            AppState::AuthRequired,
            AppState::KeyringLocked,
            AppState::KeyringUnavailable,
            AppState::AnotherUser,
            AppState::DeleteReview,
        ] {
            assert_eq!(
                folder_status_presentation(state).0,
                "io.github.gnacho.nextsync.row-error",
                "state {state:?}"
            );
            assert_eq!(folder_status_color(state), Some("error"));
        }
        assert_eq!(
            folder_status_presentation(AppState::Offline).0,
            "io.github.gnacho.nextsync.row-offline"
        );
    }

    #[test]
    fn presentation_translates_to_spanish() {
        set_locale(Locale::Spanish);
        let (_, label) = folder_status_presentation(AppState::Syncing);
        assert_eq!(label, "Sincronizando…");
        let (_, label) = folder_status_presentation(AppState::IdleOk);
        assert_eq!(label, "Sincronizado");
        let (_, label) = folder_status_presentation(AppState::Offline);
        assert_eq!(label, "Sin conexión");
        assert_eq!(remote_label("/docs"), "Carpeta remota: docs");
        assert_eq!(remote_label("docs"), "Carpeta remota: docs");
        // Live progress line (issue #86): translated action plus counter.
        let mut progress =
            crate::nextcloud::sync_progress::SyncProgress::new("upload", "/tmp/a/b.txt");
        assert_eq!(progress_line_text(&progress, "b.txt"), "Subiendo b.txt");
        progress.processed = 7;
        assert_eq!(
            progress_line_text(&progress, "b.txt"),
            "Subiendo b.txt · 7 archivos"
        );
        reset_locale();
    }

    /// Issue #247: a single file must not read as a plural.
    #[test]
    fn progress_counter_uses_the_singular_for_one_file() {
        set_locale(Locale::English);
        let mut progress =
            crate::nextcloud::sync_progress::SyncProgress::new("upload", "/tmp/a/b.txt");
        progress.processed = 1;
        assert_eq!(
            progress_line_text(&progress, "b.txt"),
            "Uploading b.txt · 1 file"
        );
        progress.processed = 2;
        assert_eq!(
            progress_line_text(&progress, "b.txt"),
            "Uploading b.txt · 2 files"
        );
        set_locale(Locale::Spanish);
        progress.processed = 1;
        assert_eq!(
            progress_line_text(&progress, "b.txt"),
            "Subiendo b.txt · 1 archivo"
        );
        reset_locale();
    }

    #[test]
    fn listing_the_server_shows_how_many_folders_it_has_seen() {
        let mut progress = crate::nextcloud::sync_progress::SyncProgress::new("checking", "a/b");
        set_locale(Locale::English);
        assert_eq!(progress_line_text(&progress, "b"), "Checking b");
        progress.processed = 1;
        assert_eq!(
            progress_line_text(&progress, "b"),
            "Checking the server · 1 folder"
        );
        set_locale(Locale::Spanish);
        progress.processed = 1444;
        assert_eq!(
            progress_line_text(&progress, "b"),
            "Analizando el servidor · 1444 carpetas"
        );
        reset_locale();
    }

    #[test]
    fn sync_stamp_formats_iso_dates_locally() {
        set_locale(Locale::English);
        assert_eq!(
            format_sync_stamp(Some("2026-08-13T09:30:00Z")),
            "2026/08/13 09:30"
        );
        assert_eq!(
            format_sync_stamp(Some("2026-08-13 09:30")),
            "2026/08/13 09:30"
        );
        reset_locale();
    }

    #[test]
    fn sync_stamp_defaults_when_missing() {
        set_locale(Locale::English);
        assert_eq!(format_sync_stamp(None), "Not yet synchronized");
        assert_eq!(format_sync_stamp(Some("")), "Not yet synchronized");
        assert_eq!(format_sync_stamp(Some("garbage")), "garbage");
        reset_locale();
    }

    #[test]
    fn sync_stamp_defaults_translate_to_spanish() {
        set_locale(Locale::Spanish);
        assert_eq!(format_sync_stamp(None), "Aún no sincronizado");
        reset_locale();
    }

    #[test]
    fn pairing_matches_folders_to_runtimes_by_id() {
        let folders = vec![
            FolderConfig {
                id: "f1".to_string(),
                local_root: "/tmp/a".to_string(),
                remote_path: "/docs".to_string(),
                space_id: None,
                size_confirmed: false,
            },
            FolderConfig {
                id: "f2".to_string(),
                local_root: "/tmp/b".to_string(),
                remote_path: "/photos".to_string(),
                space_id: None,
                size_confirmed: false,
            },
        ];
        let runtimes = std::collections::HashMap::new();
        // Without a matching runtime every folder pairs to None.
        let paired = pair_folder_runtimes(&folders, &runtimes);
        assert_eq!(paired.len(), 2);
        assert!(paired[0].1.is_none());
        assert!(paired[1].1.is_none());
    }

    #[test]
    fn row_construction_smoke() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let folder = FolderConfig {
                id: "f1".to_string(),
                local_root: "/tmp/a".to_string(),
                remote_path: "/docs".to_string(),
                space_id: None,
                size_confirmed: false,
            };
            let state = StateController::new(AppState::IdleOk);
            let row = FolderStatusRow::new(
                folder,
                Some(state.clone()),
                FolderRowCallbacks::default(),
                None,
                None,
            );
            assert_eq!(row.row.title(), "a");
            assert_eq!(row.row.subtitle().as_deref(), Some("Remote folder: docs"));
            // The local-size suffix stays hidden until a size arrives and
            // leaves the subtitle alone (issue #43).
            assert!(!row.local_size.is_visible());
            row.set_local_size("12.4 KiB local");
            assert_eq!(row.local_size.label(), "12.4 KiB local");
            assert!(row.local_size.is_visible());
            assert_eq!(row.row.subtitle().as_deref(), Some("Remote folder: docs"));
            row.set_local_size("");
            assert!(!row.local_size.is_visible());
            // Outside the synchronized state the synced-in-local segment
            // disappears: queued and syncing rows show only the status.
            state.set(AppState::SyncQueued, "Waiting to synchronize");
            assert_eq!(
                row.row.subtitle().as_deref(),
                Some("Waiting to synchronize")
            );
            // A specific blocking reason replaces the generic label (issue
            // #165).
            state.set(
                AppState::SyncQueued,
                "Waiting for another folder to finish…",
            );
            assert_eq!(
                row.row.subtitle().as_deref(),
                Some("Waiting for another folder to finish…")
            );
            state.set(AppState::IdleOk, "ok");
            assert_eq!(row.row.subtitle().as_deref(), Some("Remote folder: docs"));
            // Live progress (issue #86): a progress event shows the line,
            // clearing it hides the label again.
            state.set_progress(Some(crate::nextcloud::sync_progress::SyncProgress {
                action: "download".to_string(),
                path: "/tmp/a/song.mp3".to_string(),
                processed: 3,
                bytes_done: 1_500_000_000,
                bytes_total: 3_000_000_000,
            }));
            assert!(row.progress_label.is_visible());
            assert_eq!(
                row.progress_label.label(),
                "Downloading song.mp3 · 1,4 GB / 2,8 GB · 3 files"
            );
            state.set_progress(None);
            assert!(!row.progress_label.is_visible());
            reset_locale();
        });
    }

    /// Issue #494: the quoted error is shown as it came.
    #[test]
    fn a_keyring_error_is_shown_literally_in_the_row() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let folder = FolderConfig {
                id: "f1".to_string(),
                local_root: "/tmp/a".to_string(),
                remote_path: "/docs".to_string(),
                space_id: None,
                size_confirmed: false,
            };
            let state = StateController::new(AppState::IdleOk);
            let row = FolderStatusRow::new(
                folder,
                Some(state.clone()),
                FolderRowCallbacks::default(),
                None,
                None,
            );
            state.set(AppState::KeyringUnavailable, "bus <closed> & gone");
            crate::ui::test_helpers::assert_shown(
                row.row.upcast_ref(),
                &["bus <closed> & gone".to_string()],
            );
        });
    }

    #[test]
    fn queued_row_surfaces_the_blocking_reason() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let folder = FolderConfig {
                id: "f1".to_string(),
                local_root: "/tmp/a".to_string(),
                remote_path: "/docs".to_string(),
                space_id: None,
                size_confirmed: false,
            };
            let state = StateController::new(AppState::SyncQueued);
            let row = FolderStatusRow::new(
                folder,
                Some(state.clone()),
                FolderRowCallbacks::default(),
                None,
                None,
            );
            // The generic wait shows the generic label when there is no
            // more specific reason (no message).
            assert_eq!(
                row.row.subtitle().as_deref(),
                Some("Waiting to synchronize")
            );
            // Issue #165: with a specific blocking reason present, the row
            // shows it instead of the generic label.
            state.set(
                AppState::SyncQueued,
                "Waiting for another folder to finish…",
            );
            assert_eq!(
                row.row.subtitle().as_deref(),
                Some("Waiting for another folder to finish…")
            );
            reset_locale();
        });
    }

    #[test]
    fn local_tree_size_sums_files_and_skips_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), vec![0u8; 100]).unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("nested/b.txt"), vec![0u8; 1024]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("a.txt"), dir.path().join("link")).unwrap();
        std::fs::create_dir(dir.path().join(".nextsync")).unwrap();
        std::fs::write(dir.path().join(".nextsync/state.db"), vec![0u8; 4096]).unwrap();
        let matcher = ExclusionMatcher::new([""; 0], true);
        assert_eq!(local_tree_size(dir.path(), &matcher), 100 + 1024);
        // A missing root contributes nothing.
        assert_eq!(
            local_tree_size(std::path::Path::new("/nonexistent-nextsync"), &matcher),
            0
        );
    }

    #[test]
    fn local_size_label_formats_and_translates() {
        set_locale(Locale::English);
        assert_eq!(local_size_label(512), "512 B local");
        assert_eq!(local_size_label(12 * 1024 * 1024 * 1024), "12.0 GiB local");
        set_locale(Locale::Spanish);
        assert_eq!(
            local_size_label(12 * 1024 * 1024 * 1024),
            "12.0 GiB en local"
        );
        reset_locale();
    }

    #[test]
    fn folder_names_and_server_messages_are_shown_literally() {
        use crate::ui::test_helpers::{assert_shown, hostile_names};
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            for name in hostile_names() {
                let folder = FolderConfig {
                    id: "f1".to_string(),
                    local_root: format!("/data/{}", name.replace('/', "|")),
                    remote_path: "/".to_string(),
                    space_id: None,
                    size_confirmed: false,
                };
                let state = StateController::new(AppState::IdleOk);
                let row = FolderStatusRow::new(
                    folder,
                    Some(state.clone()),
                    FolderRowCallbacks::default(),
                    None,
                    None,
                );
                state.set(AppState::Error, &name);
                assert_shown(row.row.upcast_ref(), &[name.replace('/', "|"), name]);
            }
            reset_locale();
        });
    }

    /// Issue #422: the progress line starts where the name and the state do.
    #[test]
    fn progress_is_capitalized_and_lined_up_with_the_state() {
        use crate::nextcloud::sync_progress::SyncProgress;
        use crate::ui::test_helpers::{descendants, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::Spanish);
            let mut progress = SyncProgress::new("download", "/tmp/a/foto.jpg");
            for (action, text) in [
                ("download", "Descargando foto.jpg"),
                ("upload", "Subiendo foto.jpg"),
                ("delete", "Eliminando foto.jpg"),
                ("conflict", "Conflicto en foto.jpg"),
                ("checking", "Comprobando foto.jpg"),
                ("other", "Procesando foto.jpg"),
            ] {
                progress.action = action.to_string();
                assert_eq!(progress_line_text(&progress, "foto.jpg"), text);
            }
            let folder = FolderConfig {
                id: "f1".to_string(),
                local_root: "/data/photos".to_string(),
                remote_path: "/".to_string(),
                space_id: None,
                size_confirmed: false,
            };
            let state = StateController::new(AppState::Syncing);
            let row = FolderStatusRow::new(
                folder,
                Some(state.clone()),
                FolderRowCallbacks::default(),
                None,
                None,
            );
            progress.action = "download".to_string();
            state.set_progress(Some(progress));

            let window = libadwaita::Window::new();
            window.set_default_size(660, 300);
            window.set_content(Some(&row.slot));
            window.present();
            let line = row.progress_label.clone();
            pump_until(|| line.width() > 0);
            let left = |widget: &gtk4::Widget| {
                widget
                    .compute_point(&window, &gtk4::graphene::Point::new(0.0, 0.0))
                    .unwrap()
                    .x()
            };
            let title = descendants(row.row.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk4::Label>().ok())
                .find(|label| label.text() == row.row.title())
                .unwrap();
            assert!(line.is_visible());
            assert!(left(title.upcast_ref()) > 0.0);
            assert_eq!(left(line.upcast_ref()), left(title.upcast_ref()));
            window.destroy();
            reset_locale();
        });
    }
}

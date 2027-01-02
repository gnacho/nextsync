//! Main application window with the account sidebar and folder-focused views.
//!
//! Fase 5 (Task 5.1): mirrors `ui/main_window.py` (v0.4.0 redesign, issue
//! #35). A `NavigationSplitView` shows the account list on the left and the
//! selected account's view on the right. The account view is focused on the
//! synchronized folders — one `FolderStatusRow` per folder with its live
//! status and a more (…) menu — plus the global Sync Now / Pause buttons.
//! Account management lives in Settings.
//!
//! Header buttons use the Lucide `settings-2` / `info` symbolic icons
//! (issue #21).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use libadwaita::prelude::*;

use crate::core::account_runtime::{AccountManager, AccountRuntime};
use crate::nextcloud::provider::Provider;
use crate::state::{AppState, StateSnapshot};
use crate::storage::config::{first_overlap, overlapping, Config, ConfigStore};
use crate::ui::about;
use crate::ui::folder_status::{pair_folder_runtimes, FolderRowCallbacks, FolderStatusRow};
use crate::ui::settings::{
    page as settings_page, present_add_folder_dialog, refresh_push_status, ExclusionsDialog,
    PushStateSubscription, SettingsCallbacks, SettingsHost, SettingsView,
};
use crate::util::i18n::{plural, t};

/// Translated window title (also used as a machine-readable page name).
pub fn window_title() -> &'static str {
    t("NextSync")
}

/// What a main-window close-request should do.
///
/// With a StatusNotifier tray registered the close hides the window and keeps
/// the app alive in the background (minimize to tray, issue #34); without one
/// the close is the only way out and quits the application. The launcher
/// drives this via [`MainWindow::set_tray_active`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// Hide the window, keep the app running in the tray.
    Hide,
    /// Quit the application outright.
    Quit,
}

/// Decide the close action from whether a tray is registered.
pub fn close_action(tray_active: bool) -> CloseAction {
    if tray_active {
        CloseAction::Hide
    } else {
        CloseAction::Quit
    }
}

/// Present the deletion-review dialog for a scheduler blocked on a deletion
/// alert. Keep Paused leaves the account blocked; Restore from Nextcloud
/// clears the alert and re-downloads the folder; Approve These Deletions Once
/// lets the run proceed for a single synchronization (the guard re-blocks if
/// the same mass deletion is still present afterwards).
///
/// Issue #38: Nextcloud accounts additionally get a server trash browser
/// that lists what the server kept and can restore everything (OpenCloud
/// has no documented trashbin, so the entry point stays hidden there).
/// Callback invoked with the local root of a folder to open it in the file
/// manager.
pub type OpenFolderCallback = Rc<dyn Fn(&str)>;
/// Callback invoked with the account and folder ids to drop a sync folder.
pub type RemoveFolderCallback = Rc<dyn Fn(&str, &str)>;
/// Callback invoked when the user wants to edit ignored files.
pub type EditIgnoredCallback = Rc<dyn Fn()>;
/// Callback invoked with the account and folder ids to preview pending
/// local changes (issue #46).
pub type PendingChangesCallback = Rc<dyn Fn(&str, &str)>;

/// Callback invoked with the account id and image bytes once a fresh
/// avatar has been fetched and cached (issue #50), so other surfaces
/// (the sidebar) can repaint.
pub type AvatarCachedCallback = Rc<dyn Fn(&str, &[u8])>;

/// What to do with the local folder when its synchronization is removed
/// (issue #37).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderRemoval {
    /// Unconfigure only; the local folder stays on disk untouched.
    Keep,
    /// Unconfigure and move the local folder to the system trash.
    Trash,
}

/// Map a removal-dialog response to the action it stands for. Unknown
/// responses (including closures) map to `None` and change nothing.
pub fn folder_removal_for_response(response: &str) -> Option<FolderRemoval> {
    match response {
        "keep" => Some(FolderRemoval::Keep),
        "trash" => Some(FolderRemoval::Trash),
        _ => None,
    }
}

/// Why a removed folder stayed where it was.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TrashError {
    /// Another configured folder is the same one, is inside it or contains it.
    Shared(String),
    Failed(String),
}

impl TrashError {
    fn message(&self) -> String {
        match self {
            Self::Shared(other) => shared_folder_message(other),
            Self::Failed(_) => t("The folder could not be moved to the trash.").to_string(),
        }
    }
}

impl std::fmt::Display for TrashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shared(other) => write!(f, "it overlaps {other}, which is also synchronized"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

fn shared_folder_message(other: &str) -> String {
    t("This folder cannot be moved to the trash because it overlaps {folder}, which is also synchronized.")
        .replacen("{folder}", other, 1)
}

/// Trash a folder that is no longer configured, unless one that still is
/// shares files with it. The settings are read again here: they may have
/// changed since the dialog was opened (issue #428).
fn trash_removed_folder(
    store: &ConfigStore,
    local_root: &str,
    trash: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), TrashError> {
    match store.folder_overlapping(local_root) {
        Ok(None) => trash(local_root).map_err(TrashError::Failed),
        Ok(Some(other)) => Err(TrashError::Shared(other)),
        Err(error) => Err(TrashError::Failed(error.localized())),
    }
}

/// Ask what to do with a folder that is leaving the app (issue #37): "keep"
/// only unconfigures it, "trash" also trashes the local folder. The trash is
/// not offered when `shared_with`, another configured folder, has files in it.
fn folder_removal_dialog(shared_with: Option<&str>) -> libadwaita::AlertDialog {
    let Some(other) = shared_with else {
        let dialog = libadwaita::AlertDialog::new(
            Some(t("Move folder to trash?")),
            Some(t(
                "Remove the synchronization and move the local folder to the \
                 trash, or keep the folder on disk without synchronizing it.",
            )),
        );
        dialog.add_response("keep", t("Keep Folder"));
        dialog.add_response("trash", t("Move Folder to Trash"));
        dialog.set_response_appearance("trash", libadwaita::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("keep"));
        dialog.set_response_appearance("keep", libadwaita::ResponseAppearance::Suggested);
        return dialog;
    };
    let dialog = libadwaita::AlertDialog::new(
        Some(t("Remove this folder from synchronization?")),
        Some(&format!(
            "{}\n\n{}",
            t("The local folder and all files inside it will remain untouched."),
            shared_folder_message(other)
        )),
    );
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("keep", t("Remove synchronization"));
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog
}

/// Shared holder for the Settings header-button handler, installed after the
/// window lives in a shared cell.
pub type SettingsHandler = Rc<RefCell<Option<Box<dyn FnMut()>>>>;

/// Shared holder for the Add Account sidebar-button handler.
pub type AddAccountHandler = Rc<RefCell<Option<Box<dyn FnMut()>>>>;

/// Folder row callbacks as plain functions the view can invoke.
pub struct AccountCallbacks {
    pub on_open_folder: Option<OpenFolderCallback>,
    pub on_remove_folder: Option<RemoveFolderCallback>,
    pub on_edit_ignored: Option<EditIgnoredCallback>,
    /// Invoked when the user opens the per-folder pending-changes view.
    pub on_pending_changes: Option<PendingChangesCallback>,
    /// Invoked when the user opens the deletion review for a folder (issue
    /// #105). Carries the account and folder ids.
    pub on_review_deletions: Option<PendingChangesCallback>,
    /// Invoked when the user opens the conflict resolver for a folder (issue
    /// #110). Carries the account and folder ids.
    pub on_resolve_conflicts: Option<PendingChangesCallback>,
    /// Invoked when a fresh avatar was fetched and cached (issue #50).
    pub on_avatar_cached: Option<AvatarCachedCallback>,
}

#[derive(Clone)]
struct AccountSummary {
    root: gtk4::Box,
    light: gtk4::Image,
    status: gtk4::Label,
    usage: gtk4::Label,
    file_count: gtk4::Label,
    usage_separator: gtk4::Label,
    file_count_separator: gtk4::Label,
}

impl AccountSummary {
    fn new(state: AppState) -> Self {
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .margin_bottom(4)
            .hexpand(true)
            .build();
        let light = gtk4::Image::builder().pixel_size(22).margin_end(10).build();
        light.set_icon_name(Some(summary_light_for(state)));
        root.append(&light);

        let status = gtk4::Label::builder()
            .label(summary_connection_text(state))
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .build();
        root.append(&status);

        let usage_separator = gtk4::Label::builder()
            .label(" - ")
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        root.append(&usage_separator);
        let usage = gtk4::Label::builder()
            .css_classes(["dim-label"])
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .build();
        root.append(&usage);

        let file_count_separator = gtk4::Label::builder()
            .label(" - ")
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        root.append(&file_count_separator);
        let file_count = gtk4::Label::builder()
            .css_classes(["dim-label"])
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .build();
        root.append(&file_count);

        Self {
            root,
            light,
            status,
            usage,
            file_count,
            usage_separator,
            file_count_separator,
        }
    }

    fn set_state(&self, state: AppState) {
        self.light.set_icon_name(Some(summary_light_for(state)));
        self.status.set_text(summary_connection_text(state));
    }

    fn set_usage(&self, used: &str) {
        self.usage.set_text(used);
        self.usage_separator.set_visible(!used.is_empty());
    }

    fn clear_usage(&self) {
        self.usage.set_text("");
        self.usage_separator.set_visible(false);
    }

    fn set_file_count(&self, count: u64) {
        self.file_count.set_text(&synchronized_files_label(count));
        self.file_count_separator.set_visible(true);
    }
}

/// One account rendered as the content of the split view: a list of folder
/// rows plus the Sync Now / Pause buttons.
pub struct AccountView {
    pub root: gtk4::Box,
    _account_runtime: AccountRuntime,
    _subscription: Option<crate::state::Subscription>,
    /// Per-folder state subscriptions (used-space refreshes after each
    /// completed synchronization, issue #43).
    _folder_subscriptions: Vec<crate::state::Subscription>,
    /// The folder rows, owned for the whole lifetime of the view (issue
    /// #151): dropping a FolderStatusRow unsubscribes its live state and
    /// progress callbacks (issue #121), so the rows must live exactly as
    /// long as they are on screen or they freeze at their initial state.
    _folder_rows: Vec<FolderStatusRow>,
}

impl AccountView {
    /// Build the folder-focused view for one account.
    pub fn new(
        account_runtime: AccountRuntime,
        callbacks: AccountCallbacks,
        logger: crate::core::log::LogBuffer,
    ) -> Self {
        let account = account_runtime.account.clone();
        let runtime = account_runtime.clone();

        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .margin_top(16)
            .margin_bottom(16)
            .margin_start(18)
            .margin_end(18)
            .vexpand(true)
            .build();

        let account_list = gtk4::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk4::SelectionMode::None)
            .build();

        // Status, quota and file count share one horizontal line. Separate
        // labels keep asynchronous updates independent and preserve the
        // status label as the anti-race guard for detached account views.
        let summary = AccountSummary::new(runtime.state().snapshot().state);
        {
            // Quota fetch: only plain data crosses to the blocking thread;
            // widget clones are captured in the main-loop continuation.
            let account_for_quota = account.clone();
            let handle = gio::spawn_blocking(move || {
                crate::nextcloud::credentials::CredentialsStore::get_for_account(
                    &account_for_quota.id,
                    &account_for_quota.server_url,
                    &account_for_quota.login_name,
                )
                .ok()
                .flatten()
                .and_then(|password| {
                    crate::nextcloud::api::NextcloudApi::new()
                        .account_summary_for_provider(
                            account_for_quota.provider,
                            &account_for_quota.server_url,
                            &account_for_quota.login_name,
                            &password,
                        )
                        .ok()
                })
            });
            let summary_widget = summary.clone();
            let title_for_check = summary_widget.status.text().to_string();
            glib::spawn_future_local(async move {
                let Ok(Some(account_summary)) = handle.await else {
                    return;
                };
                // The view may have been rebuilt for another account while
                // the fetch ran; a detached row keeps its title, so compare
                // against the one captured at fetch start.
                if summary_widget.status.text() != title_for_check {
                    return;
                }
                match account_summary
                    .used
                    .map(crate::nextcloud::api::format_bytes)
                    .map(|used| t("{used} used").replace("{used}", &used))
                {
                    Some(used) => summary_widget.set_usage(&used),
                    None => summary_widget.clear_usage(),
                }
            });
        }
        {
            // Journal reads stay off the main loop. A folder without a native
            // journal contributes zero files and no remote listing is needed.
            let local_roots = account
                .folders
                .iter()
                .map(|folder| crate::storage::config::expanduser(&folder.local_root))
                .collect::<Vec<_>>();
            let handle = gio::spawn_blocking(move || {
                crate::core::journal_stats::account_synchronized_file_count(&local_roots)
            });
            let summary_widget = summary.clone();
            let title_for_check = summary_widget.status.text().to_string();
            glib::spawn_future_local(async move {
                let Ok(count) = handle.await else {
                    return;
                };
                if summary_widget.status.text() != title_for_check {
                    return;
                }
                summary_widget.set_file_count(count);
            });
        }

        let pairs = pair_folder_runtimes(&account.folders, runtime.folders());
        let mut folder_subscriptions: Vec<crate::state::Subscription> = Vec::new();
        // The view owns its rows (issue #151): dropping one unsubscribes its
        // live callbacks, so they stay alive until the whole view is rebuilt.
        let mut folder_rows: Vec<FolderStatusRow> = Vec::new();
        for (folder, folder_runtime) in pairs {
            let local_root = folder.local_root.clone();
            let account_id = account.id.clone();
            let row_callbacks = FolderRowCallbacks {
                on_open: {
                    let cb = callbacks.on_open_folder.clone();
                    let local_root = local_root.clone();
                    Some(Rc::new(move || {
                        if let Some(cb) = &cb {
                            cb(&local_root);
                        }
                    }))
                },
                on_edit_ignored: callbacks.on_edit_ignored.clone(),
                on_force_sync: {
                    let folder_runtime = folder_runtime.clone();
                    Some(Rc::new(move || {
                        if let Some(fr) = &folder_runtime {
                            fr.sync_now();
                        }
                    }))
                },
                on_toggle_pause: {
                    let folder_runtime = folder_runtime.clone();
                    Some(Rc::new(move || {
                        if let Some(fr) = &folder_runtime {
                            fr.set_paused(!fr.user_paused());
                        }
                    }))
                },
                on_remove: {
                    let cb = callbacks.on_remove_folder.clone();
                    let folder_id = folder.id.clone();
                    let account_id = account_id.clone();
                    Some(Rc::new(move || {
                        if let Some(cb) = &cb {
                            cb(&account_id, &folder_id);
                        }
                    }))
                },
                on_pending_changes: {
                    let cb = callbacks.on_pending_changes.clone();
                    let folder_id = folder.id.clone();
                    let account_id = account_id.clone();
                    Some(Rc::new(move || {
                        if let Some(cb) = &cb {
                            cb(&account_id, &folder_id);
                        }
                    }))
                },
                on_review_deletions: {
                    let cb = callbacks.on_review_deletions.clone();
                    let folder_id = folder.id.clone();
                    let account_id = account_id.clone();
                    Some(Rc::new(move || {
                        if let Some(cb) = &cb {
                            cb(&account_id, &folder_id);
                        }
                    }))
                },
                on_resolve_conflicts: {
                    let cb = callbacks.on_resolve_conflicts.clone();
                    let folder_id = folder.id.clone();
                    let account_id = account_id.clone();
                    Some(Rc::new(move || {
                        if let Some(cb) = &cb {
                            cb(&account_id, &folder_id);
                        }
                    }))
                },
            };
            // No last-sync caption is rendered (the v0.4.0 folder-focused
            // redesign dropped it), so no scheduler query here: the row's state
            // subscription fires synchronously from within SchedulerInner
            // borrows, and calling back into the scheduler from there would
            // panic on the already-borrowed RefCell (crash on DeleteReview).
            let format_last_sync: Option<Rc<dyn Fn() -> String>> = None;
            let is_paused: Option<Rc<dyn Fn() -> bool>> = {
                let folder_runtime = folder_runtime.clone();
                Some(Rc::new(move || {
                    folder_runtime
                        .as_ref()
                        .map(|fr| fr.user_paused())
                        .unwrap_or(false)
                }))
            };
            let state = folder_runtime.as_ref().map(|fr| fr.state());
            let row = FolderStatusRow::new(
                folder.clone(),
                state,
                row_callbacks,
                format_last_sync,
                is_paused,
            );
            // Issue #43: show the folder's local used space, refreshed
            // whenever a synchronization completes.
            let matcher = crate::core::exclusions::ExclusionMatcher::for_sync(&account.sync);
            spawn_local_size_refresh(
                &row.row,
                &row.local_size,
                std::path::Path::new(&local_root),
                &matcher,
            );
            // Issue #92: the pending-changes entry only appears when a
            // background scan finds something pending for this folder.
            let pending_handle = Rc::new(row.pending_handle());
            spawn_pending_refresh(&pending_handle, &account, &folder);
            if let Some(fr) = &folder_runtime {
                let controller = fr.state();
                let row_for_updates = row.row.clone();
                let size_for_updates = row.local_size.clone();
                let local_root_for_updates = std::path::PathBuf::from(local_root.clone());
                let local_root_for_emblems = local_root_for_updates.clone();
                let logger_for_emblems = logger.clone();
                let previous = Rc::new(Cell::new(controller.snapshot().state));
                let account_for_pending = account.clone();
                let folder_for_pending = folder.clone();
                // Issue #342: without a gvfs metadata daemon (the Flatpak
                // sandbox) every emblem write fails, and this subscription runs
                // on each state change, so the same line filled the log. After
                // such a failure stop trying for this folder and log it once.
                let emblems_off = Rc::new(Cell::new(false));
                let emblem_failure_logged = Rc::new(Cell::new(false));
                let subscription = controller.subscribe(move |snapshot| {
                    // Issue #44: mirror the live state onto the folder as a
                    // file manager emblem (metadata::emblems via GIO).
                    if !emblems_off.get() {
                        let emblem = crate::ui::folder_emblems::folder_emblem_for(snapshot.state);
                        let emblem_root = local_root_for_emblems.clone();
                        let off_for_write = emblems_off.clone();
                        let logged_for_write = emblem_failure_logged.clone();
                        let handle = gio::spawn_blocking(move || {
                            crate::ui::folder_emblems::set_folder_emblem(&emblem_root, emblem)
                        });
                        let logger_for_emblems = logger_for_emblems.clone();
                        let local_root_for_log = local_root_for_emblems.clone();
                        glib::spawn_future_local(async move {
                            if let Ok(Err(error)) = handle.await {
                                if crate::ui::folder_emblems::emblems_unsupported(error.message()) {
                                    off_for_write.set(true);
                                }
                                if !logged_for_write.get() {
                                    logged_for_write.set(true);
                                    logger_for_emblems.append(&format!(
                                        "emblem update failed for {}: {error}",
                                        local_root_for_log.display()
                                    ));
                                }
                            }
                        });
                    }
                    // Issue #43: refresh the used space when a
                    // synchronization completes.
                    let now = snapshot.state;
                    let was = previous.replace(now);
                    if was == AppState::Syncing && now != AppState::Syncing {
                        spawn_local_size_refresh(
                            &row_for_updates,
                            &size_for_updates,
                            &local_root_for_updates,
                            &matcher,
                        );
                        spawn_pending_refresh(
                            &pending_handle,
                            &account_for_pending,
                            &folder_for_pending,
                        );
                    }
                });
                folder_subscriptions.push(subscription);
            }
            account_list.append(&row.slot);
            folder_rows.push(row);
        }
        if account.folders.is_empty() {
            let row = libadwaita::ActionRow::builder()
                .title(t("No Synchronization Folders"))
                .build();
            let icon = gtk4::Image::builder()
                .icon_name("folder-symbolic")
                .pixel_size(16)
                .build();
            row.add_prefix(&icon);
            account_list.append(&row);
        }

        root.append(&account_list);
        // The summary sits BELOW the folders and above the account settings
        // (issue #69).
        root.append(&summary.root);

        // Live update of the summary state light from the account state
        // (the Sync/Pause buttons are gone; the light carries the state).
        let aggregate = runtime.state();
        let subscription = aggregate.subscribe(move |snapshot: &StateSnapshot| {
            summary.set_state(snapshot.state);
        });

        Self {
            root,
            _account_runtime: account_runtime,
            _subscription: Some(subscription),
            _folder_subscriptions: folder_subscriptions,
            _folder_rows: folder_rows,
        }
    }
}

/// Paint image bytes onto an avatar widget as a circular custom image
/// (issue #50), keeping the initials fallback when the bytes do not decode.
fn paint_avatar(avatar: &libadwaita::Avatar, bytes: &[u8]) {
    let bytes = glib::Bytes::from(bytes);
    if let Ok(texture) = gtk4::gdk::Texture::from_bytes(&bytes) {
        avatar.set_custom_image(Some(&texture));
    }
}

/// Measure a folder's local used space off the UI thread and paint it into
/// the row's size suffix (issue #43).
///
/// Like the quota fetch of the summary card, the row title captured at walk
/// start guards against the view having been rebuilt for another folder
/// while the walk ran (detached rows keep their title).
fn spawn_local_size_refresh(
    row: &libadwaita::ActionRow,
    size: &gtk4::Label,
    local_root: &std::path::Path,
    matcher: &crate::core::exclusions::ExclusionMatcher,
) {
    let local_root = local_root.to_path_buf();
    let matcher = matcher.clone();
    let title_for_check = row.title().to_string();
    let handle = gio::spawn_blocking(move || {
        crate::ui::folder_status::local_tree_size(&local_root, &matcher)
    });
    let row = row.clone();
    let size = size.clone();
    glib::spawn_future_local(async move {
        let Ok(bytes) = handle.await else {
            return;
        };
        if row.title() != title_for_check {
            return;
        }
        size.set_text(&crate::ui::folder_status::local_size_label(bytes));
        size.set_visible(true);
    });
}

/// Scan a folder for pending changes off the UI thread and offer or drop the
/// menu entry (issue #92). It starts on the next main loop turn: a finished
/// run reports its state before it records the new baseline.
fn spawn_pending_refresh(
    handle: &Rc<crate::ui::folder_status::PendingMenuHandle>,
    account: &crate::storage::config::AccountConfig,
    folder: &crate::storage::config::FolderConfig,
) {
    let handle = handle.clone();
    let account = account.clone();
    let folder = folder.clone();
    glib::spawn_future_local(async move {
        let scan = gio::spawn_blocking(move || {
            let (changes, _available) =
                crate::core::pending_changes::pending_for_folder(&account, &folder);
            !changes.is_empty()
        });
        if let Ok(pending) = scan.await {
            handle.set_pending_changes(pending);
        }
    });
}

/// The main application window.
pub struct MainWindow {
    window: libadwaita::ApplicationWindow,
    application: libadwaita::Application,
    account_manager: AccountManager,
    config: Config,
    config_store: ConfigStore,
    logger: crate::core::log::LogBuffer,
    active_account_id: Option<String>,
    add_folder_action: gio::SimpleAction,
    /// The in-app settings view (official-client style); `None` until opened.
    settings_view: Option<SettingsView>,
    /// Outer stack that slides the settings view over the sync view.
    root_stack: gtk4::Stack,
    setup_window: Option<crate::ui::setup::SetupWindow>,
    /// The open activity window, with the account and folder ids it shows.
    conflicts_window: Option<(
        (String, String),
        crate::ui::conflict_resolver::ConflictResolverWindow,
    )>,
    about_dialog: Option<libadwaita::AboutDialog>,
    checking_dialog: Option<libadwaita::Dialog>,
    update_result_dialog: Option<libadwaita::Dialog>,
    accounts_list: gtk4::ListBox,
    content_stack: gtk4::Stack,
    toast_overlay: libadwaita::ToastOverlay,
    /// Says that two configured folders overlap. New ones are refused, but
    /// older settings may have them.
    overlap_banner: libadwaita::Banner,
    account_rows: std::collections::HashMap<String, gtk4::ListBoxRow>,
    /// Sidebar avatar widgets by account id, for avatar repaints (issue
    /// #50); rebuilt together with the rows.
    avatar_widgets: std::collections::HashMap<String, libadwaita::Avatar>,
    account_view: Option<AccountView>,
    settings_handler: SettingsHandler,
    add_account_handler: AddAccountHandler,
    self_weak: Weak<RefCell<MainWindow>>,
    /// Whether a StatusNotifier tray is registered. When `true`, closing the
    /// main window hides it instead of quitting (minimize to tray); the tray
    /// Quit item is the only way to fully exit (issue #34). The launcher sets
    /// it once the tray is up; without a tray the close keeps quitting.
    tray_active: Rc<Cell<bool>>,
    /// Fired when the global pause state changes (issue #42).
    on_pause_all_changed: Option<Rc<dyn Fn(bool)>>,
    _subscription: Option<crate::state::Subscription>,
    // Kept alive while the window exists.
    _sidebar_page: libadwaita::NavigationPage,
    _content_page: libadwaita::NavigationPage,
    // Kept alive for contract tests (the widget tree also owns a reference).
    _hamburger: gtk4::MenuButton,
    // Kept alive for contract tests (issue #54 visibility assertions).
    _back_button: gtk4::Button,
}

impl MainWindow {
    /// Build the window. `account_manager` must already be started.
    ///
    /// `self_weak` must be the `Weak` pointing back to the `Rc<RefCell<MainWindow>>`
    /// that owns this window. It is captured eagerly by the per-account
    /// callbacks constructed during `present_account`, so it has to be valid
    /// from the start; passing `Weak::new()` here would leave those account
    /// actions dead on first show.
    pub fn new(
        application: &libadwaita::Application,
        config: Config,
        config_store: ConfigStore,
        account_manager: AccountManager,
        logger: crate::core::log::LogBuffer,
        on_show_about: Option<Rc<dyn Fn()>>,
        self_weak: Weak<RefCell<MainWindow>>,
    ) -> Self {
        let window = libadwaita::ApplicationWindow::builder()
            .application(application)
            .title(window_title())
            .default_width(900)
            .default_height(600)
            .build();

        let toolbar = libadwaita::ToolbarView::new();
        let header = gtk4::HeaderBar::new();
        let title = libadwaita::WindowTitle::new(window_title(), "");
        header.set_title_widget(Some(&title));

        // gnome-text-editor layout: the back-to-sync button sits at the left
        // of the header; the hamburger menu sits at the far right, next to
        // the window close button.
        let back_button = gtk4::Button::builder()
            .icon_name("go-previous-symbolic")
            .tooltip_text(t("Synchronization"))
            .css_classes(["flat"])
            .build();
        let back_weak = self_weak.clone();
        back_button.connect_clicked(move |_button| {
            if let Some(main) = back_weak.upgrade() {
                main.borrow_mut().back_from_overlay();
            }
        });
        // Hidden while the sync view is already in front (issue #54); the
        // binding is completed once the root stack exists below.
        let back_button_for_binding = back_button.clone();
        header.pack_start(&back_button);

        let hamburger = gtk4::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text(t("Settings"))
            .css_classes(["flat"])
            .build();
        // The menu opens as a plain popover; the app always follows the
        // system color scheme (issue #53).
        hamburger.set_menu_model(Some(&hamburger_menu_model()));
        let actions = gio::SimpleActionGroup::new();
        actions.add_action(&{
            let weak = self_weak.clone();
            let action = gio::SimpleAction::new("add-account", None);
            action.connect_activate(move |_action, _param| {
                if let Some(main) = weak.upgrade() {
                    main.borrow_mut().show_add_account();
                }
            });
            action
        });
        let add_folder_action = gio::SimpleAction::new("add-folder", None);
        add_folder_action.set_enabled(false);
        add_folder_action.connect_activate({
            let weak = self_weak.clone();
            move |_action, _param| {
                if let Some(main) = weak.upgrade() {
                    main.borrow_mut().show_add_folder_dialog();
                }
            }
        });
        actions.add_action(&add_folder_action);
        actions.add_action(&{
            let weak = self_weak.clone();
            let action = gio::SimpleAction::new("preferences", None);
            action.connect_activate(move |_action, _param| {
                if let Some(main) = weak.upgrade() {
                    main.borrow_mut().show_preferences();
                }
            });
            action
        });
        actions.add_action(&{
            let on_about = on_show_about.clone();
            let action = gio::SimpleAction::new("about", None);
            action.connect_activate(move |_action, _param| {
                if let Some(cb) = &on_about {
                    cb();
                }
            });
            action
        });
        hamburger.insert_action_group("app", Some(&actions));
        header.pack_end(&hamburger);

        toolbar.add_top_bar(&header);
        let overlap_banner = libadwaita::Banner::new("");
        overlap_banner.set_use_markup(false);
        toolbar.add_top_bar(&overlap_banner);

        let toast_overlay = libadwaita::ToastOverlay::new();

        let split = libadwaita::NavigationSplitView::new();
        split.set_collapsed(false);
        split.set_sidebar_width_fraction(0.28);
        split.set_min_sidebar_width(220.0);

        let (sidebar, accounts_list) = build_sidebar();
        // Activating a sidebar row presents that account's sync view
        // (issue #49): the handler resolves the row back to its account id
        // through the id -> row map kept by `refresh_sidebar`.
        let weak = self_weak.clone();
        accounts_list.connect_row_activated(move |_list, row| {
            if let Some(main) = weak.upgrade() {
                let mut main = main.borrow_mut();
                if let Some(account_id) =
                    account_id_for_row(&main.account_rows, row).map(str::to_string)
                {
                    main.present_account(Some(&account_id));
                }
            }
        });
        let sidebar_page = libadwaita::NavigationPage::new(&sidebar, t("Accounts"));
        let add_account_handler: AddAccountHandler = Rc::new(RefCell::new(None));

        let content_stack = gtk4::Stack::builder()
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .build();
        let empty_label = gtk4::Label::builder()
            .label(t("Select an account to see its synchronization"))
            .css_classes(["dim-label"])
            .build();
        content_stack.add_named(&empty_label, Some("empty"));
        content_stack.set_visible_child_name("empty");
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let clamp = libadwaita::Clamp::builder()
            .maximum_size(660)
            .tightening_threshold(500)
            .build();
        clamp.set_child(Some(&content_stack));
        scroller.set_child(Some(&clamp));
        let content_page = libadwaita::NavigationPage::new(&scroller, window_title());

        split.set_sidebar(Some(&sidebar_page));
        split.set_content(Some(&content_page));

        // Outer stack: the sync view (split) and, slid over it, the in-app
        // settings view (official-client style).
        let root_stack = gtk4::Stack::builder()
            .transition_type(gtk4::StackTransitionType::SlideLeftRight)
            .build();
        root_stack.add_named(&split, Some("sync"));
        root_stack.set_visible_child_name("sync");
        // The back arrow only makes sense over the settings view (issue #54).
        {
            let button = back_button_for_binding.clone();
            root_stack.connect_visible_child_notify(move |stack| {
                let in_sync = stack.visible_child_name().is_none_or(|name| name == "sync");
                button.set_visible(!in_sync);
            });
            back_button_for_binding.set_visible(false);
        }

        // Over every view, or a toast raised in the settings would stay hidden.
        toast_overlay.set_child(Some(&root_stack));
        toolbar.set_content(Some(&toast_overlay));
        window.set_content(Some(&toolbar));

        // Close button minimizes to tray when a StatusNotifier tray is
        // registered (the tray Quit item is the only full exit); without a
        // tray the close keeps quitting the application. `tray_active` is a
        // shared cell the launcher flips once the tray is up, so the window
        // close handler always knows the real state.
        let tray_active = Rc::new(Cell::new(false));
        let tray_active_for_close = tray_active.clone();
        let app_for_close = application.clone();
        window.connect_close_request(move |window| {
            match close_action(tray_active_for_close.get()) {
                CloseAction::Hide => {
                    window.set_visible(false);
                    glib::Propagation::Stop
                }
                CloseAction::Quit => {
                    eprintln!("nextsync: main window close-request, quitting application");
                    app_for_close.quit();
                    glib::Propagation::Proceed
                }
            }
        });

        let settings_handler: SettingsHandler = Rc::new(RefCell::new(None));
        let mut main = Self {
            window,
            application: application.clone(),
            account_manager,
            config,
            config_store,
            logger,
            active_account_id: None,
            add_folder_action,
            settings_view: None,
            root_stack,
            setup_window: None,
            conflicts_window: None,
            about_dialog: None,
            checking_dialog: None,
            update_result_dialog: None,
            accounts_list,
            content_stack,
            toast_overlay,
            overlap_banner,
            account_rows: std::collections::HashMap::new(),
            avatar_widgets: std::collections::HashMap::new(),
            account_view: None,
            settings_handler,
            add_account_handler,
            self_weak,
            tray_active,
            on_pause_all_changed: None,
            _subscription: None,
            _sidebar_page: sidebar_page,
            _content_page: content_page,
            _hamburger: hamburger.clone(),
            _back_button: back_button.clone(),
        };
        // Install the Settings handler: opening Settings needs the whole
        // window, so it is wired once the shared cell exists.
        let settings_handler = main.settings_handler.clone();
        *settings_handler.borrow_mut() = Some(Box::new(move || {
            // Replaced after construction via `install_settings_handler`.
        }));
        main.refresh_sidebar();
        main.refresh_overlap_banner();
        main.present_account(None);
        main
    }

    /// The underlying window, for presentation and wiring.
    pub fn window(&self) -> &libadwaita::ApplicationWindow {
        &self.window
    }

    /// Mark the StatusNotifier tray as registered (or not).
    ///
    /// Called by the launcher right after a successful tray registration. With
    /// a tray, closing the main window hides it (minimize to tray) and the
    /// tray Quit item becomes the only way to exit; without one, closing the
    /// window keeps quitting the application (issue #34).
    pub fn set_tray_active(&self, active: bool) {
        self.tray_active.set(active);
    }

    /// Pause or resume every account at once (issue #42), then refresh the
    /// header button state.
    pub fn set_all_accounts_paused(&mut self, paused: bool) {
        self.account_manager.set_all_paused(paused);
        if let Some(on_change) = &self.on_pause_all_changed {
            on_change(paused);
        }
    }

    /// Install the callback fired whenever the global pause state changes
    /// (the launcher refreshes the tray label here, issue #42).
    pub fn install_pause_all_handler(&mut self, callback: Rc<dyn Fn(bool)>) {
        self.on_pause_all_changed = Some(callback);
    }

    /// Whether every account is currently paused (issue #42).
    pub fn all_accounts_paused(&self) -> bool {
        self.account_manager.all_paused()
    }

    /// Wire the Settings header button to open this window's Preferences.
    ///
    /// Called once from the launcher once the window lives in a shared cell.
    pub fn install_settings_handler(&mut self, weak: Weak<RefCell<MainWindow>>) {
        self.self_weak = weak.clone();
        let handler = self.settings_handler.clone();
        *handler.borrow_mut() = Some(Box::new(move || {
            if let Some(main) = weak.upgrade() {
                main.borrow_mut().show_preferences();
            }
        }));
    }

    /// Wire the Add Account sidebar button to open the setup wizard.
    ///
    /// Called once from the launcher once the window lives in a shared cell.
    pub fn install_add_account_handler(&mut self, weak: Weak<RefCell<MainWindow>>) {
        let handler = self.add_account_handler.clone();
        *handler.borrow_mut() = Some(Box::new(move || {
            if let Some(main) = weak.upgrade() {
                main.borrow_mut().show_add_account();
            }
        }));
    }

    /// Wire a proactive desktop notification for the deletion guard (issue
    /// #203). `notifier` raises a critical notification when a folder's guard
    /// flags a mass deletion; clicking "Review Now" (or the body) routes back
    /// to this window on the main loop to present the deletion review, even
    /// when the app runs only in the tray (background).
    pub fn install_delete_review_handler(
        &mut self,
        notifier: Rc<dyn crate::core::notifications::DesktopNotifier>,
        window_weak: Weak<RefCell<MainWindow>>,
    ) {
        // "Review Now" is fired on the notifier's worker thread, which cannot
        // carry a non-`Send` `Weak` to this window. Route it back through an
        // `mpsc` channel and a periodic poller on the main loop.
        let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
        let poll_weak = window_weak.clone();
        let _poll = glib::timeout_add_local(std::time::Duration::from_millis(150), move || {
            if let Ok((account_id, folder_id)) = rx.try_recv() {
                if let Some(main) = poll_weak.upgrade() {
                    main.borrow().present_delete_review(&account_id, &folder_id);
                }
            }
            glib::ControlFlow::Continue
        });
        self.account_manager.set_delete_review_handler(Rc::new(
            move |account_id, folder_id, raised, alert| {
                if !raised {
                    return;
                }
                let Some(alert) = alert else {
                    return;
                };
                let count = alert.missing_paths.len();
                let summary = t("Review Deletions").to_string();
                let body = plural(
                    count as u64,
                    t("Synchronization was paused before {count} file could be deleted from Nextcloud."),
                    t("Synchronization was paused before {count} files could be deleted from Nextcloud."),
                )
                .replace("{count}", &count.to_string());
                let on_review: Box<dyn Fn(&str) + Send + 'static> = Box::new({
                    let review_tx = tx.clone();
                    let account_id = account_id.to_string();
                    let folder_id = folder_id.to_string();
                    move |_action| {
                        let _ = review_tx.send((account_id.clone(), folder_id.clone()));
                    }
                });
                notifier.send_delete_review(&summary, &body, on_review);
            },
        ));
    }

    /// Open (or bring to front) the account setup wizard.
    /// Open (or bring to front) the activity/conflicts window for the active
    /// account's first synchronized folder.
    pub fn show_conflicts(&mut self) {
        let Some(account_id) = self.active_account_id.clone() else {
            return;
        };
        let Some(folder_id) = self
            .config
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .and_then(|account| account.folders.first())
            .map(|folder| folder.id.clone())
        else {
            return;
        };
        self.show_conflicts_for(&account_id, &folder_id);
    }

    /// Open (or raise) the conflict resolver for one folder (issue #110).
    pub fn show_conflicts_for(&mut self, account_id: &str, folder_id: &str) {
        if let Some((shown, window)) = &self.conflicts_window {
            if shown.0 == account_id && shown.1 == folder_id {
                window.present();
                return;
            }
        }
        let Some(account) = self
            .config
            .accounts
            .iter()
            .find(|account| account.id == account_id)
        else {
            return;
        };
        let Some(folder) = account.folders.iter().find(|folder| folder.id == folder_id) else {
            return;
        };
        let matcher = crate::core::exclusions::ExclusionMatcher::for_sync(&account.sync);
        let logger = self.logger.clone();
        let scheduler = self
            .account_manager
            .get(account_id)
            .and_then(|runtime| runtime.folders().get(folder_id).cloned())
            .map(|folder| folder.scheduler());
        let self_weak = self.self_weak.clone();
        let on_close = Rc::new(move || {
            // Already borrowed when `show_conflicts_for` is the one closing
            // it, and then it drops the window itself.
            if let Some(main) = self_weak.upgrade() {
                if let Ok(mut main) = main.try_borrow_mut() {
                    main.conflicts_window = None;
                }
            }
        });
        let window = crate::ui::conflict_resolver::ConflictResolverWindow::new(
            &self.application,
            &folder.local_root,
            matcher,
            Rc::new(logger),
            scheduler,
            Some(on_close),
        );
        if let Some(name) = Path::new(&folder.local_root).file_name() {
            window.window().set_title(Some(&format!(
                "{} - {}",
                crate::ui::conflict_resolver::window_title(),
                name.to_string_lossy()
            )));
        }
        if let Some((_, previous)) = self.conflicts_window.take() {
            previous.window().close();
        }
        window.present();
        self.conflicts_window = Some(((account_id.to_string(), folder_id.to_string()), window));
    }

    /// Open (or bring to front) the About dialog. The dialog's
    /// "Check for Updates" link is wired back to [`Self::check_for_updates`]
    /// via this window's shared cell.
    pub fn show_about(&mut self) {
        if let Some(dialog) = &self.about_dialog {
            dialog.present(Some(&self.window));
            return;
        }
        let version = env!("CARGO_PKG_VERSION");
        let dialog = about::build_about_dialog(version);
        let weak = self.self_weak.clone();
        dialog.connect_activate_link(move |_dialog, uri| {
            if uri == about::CHECK_UPDATES_URI {
                if let Some(main) = weak.upgrade() {
                    // Defer so the About dialog can close first (the checker
                    // opens its own modal spinner over the main window).
                    glib::idle_add_local_once(move || {
                        main.borrow_mut().check_for_updates();
                    });
                }
                return true;
            }
            false
        });
        dialog.present(Some(&self.window));

        // Drop our reference when the dialog is dismissed.
        let weak = self.self_weak.clone();
        dialog.connect_closed(move |_| {
            if let Some(main) = weak.upgrade() {
                main.borrow_mut().about_dialog = None;
            }
        });
        self.about_dialog = Some(dialog);
    }

    /// Run the update check off the main thread, showing a spinner dialog
    /// while the synchronous [`about::run_update_check`] runs on the Gio
    /// blocking pool, then present the result.
    pub fn check_for_updates(&mut self) {
        if self.checking_dialog.is_some() {
            // A check is already running; ignore the second click.
            return;
        }
        let version = env!("CARGO_PKG_VERSION").to_string();
        let checking = about::build_checking_dialog();
        checking.present(Some(&self.window));

        let weak = self.self_weak.clone();
        checking.connect_closed(move |_| {
            if let Some(main) = weak.upgrade() {
                main.borrow_mut().checking_dialog = None;
            }
        });
        self.checking_dialog = Some(checking);

        let weak = self.self_weak.clone();
        glib::spawn_future_local(async move {
            // Build the checker *inside* the blocking closure: the shared
            // `HttpClient` is not `Send`, so the checker never crosses the
            // thread boundary — only the version string does.
            let handle = gio::spawn_blocking(move || about::run_update_check(&version));
            match handle.await {
                Ok(result) => {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().finish_update_check(result);
                    }
                }
                Err(_panic) => {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().finish_update_check(
                            crate::core::updates::UpdateCheckResult {
                                error: Some(
                                    t("The version information could not be obtained. Check your connection and try again later.")
                                        .to_string(),
                                ),
                                ..Default::default()
                            },
                        );
                    }
                }
            }
        });
    }

    /// Replace the spinner with the result dialog.
    fn finish_update_check(&mut self, result: crate::core::updates::UpdateCheckResult) {
        if let Some(error) = &result.error {
            self.logger.append(&format!("update check failed: {error}"));
        }
        // Close the spinner first.
        if let Some(checking) = self.checking_dialog.take() {
            checking.force_close();
        }
        let outcome = about::classify_update_result(&result);
        let dialog = about::build_update_result_dialog(&outcome, env!("CARGO_PKG_VERSION"));
        dialog.present(Some(&self.window));

        let weak = self.self_weak.clone();
        dialog.connect_closed(move |_| {
            if let Some(main) = weak.upgrade() {
                main.borrow_mut().update_result_dialog = None;
            }
        });
        self.update_result_dialog = Some(dialog);
    }

    pub fn show_add_account(&mut self) {
        if self.setup_window.is_some() {
            self.root_stack.set_visible_child_name("add-account");
            return;
        }
        let callbacks = crate::ui::setup::SetupCallbacks {
            on_complete: Some(Rc::new({
                let weak = self.self_weak.clone();
                move |account: crate::storage::config::AccountConfig| {
                    if let Some(main) = weak.upgrade() {
                        let mut main = main.borrow_mut();
                        main.account_manager.ensure_account_runtime(account);
                        main.refresh_after_config_change();
                    }
                }
            })),
        };
        // Forget the wizard when it closes, so the next Add Account opens a
        // fresh one with empty fields instead of re-presenting the cached view
        // with whatever was typed before (issue #80).
        let weak = self.self_weak.clone();
        let on_close = Rc::new(move || {
            if let Some(main) = weak.upgrade() {
                main.borrow_mut().close_add_account();
            }
        });
        let view = crate::ui::setup::SetupWindow::new(
            self.window.upcast_ref::<gtk4::Widget>(),
            self.config_store.clone(),
            callbacks,
            Some(on_close),
        );
        self.root_stack
            .add_named(view.widget(), Some("add-account"));
        self.root_stack.set_visible_child_name("add-account");
        self.setup_window = Some(view);
    }

    /// Slide back to the synchronization view from the Add Account wizard.
    fn close_add_account(&mut self) {
        if let Some(setup) = self.setup_window.take() {
            setup.close();
            if let Some(child) = self.root_stack.child_by_name("add-account") {
                self.root_stack.remove(&child);
            }
        }
        self.root_stack.set_visible_child_name("sync");
    }

    /// Open the in-app Preferences view (slides over the sync view), building
    /// it for the active account on first use.
    pub fn show_preferences(&mut self) {
        self.show_settings_page(settings_page::ACCOUNT);
    }

    /// Ensure the settings view exists for the active account and slide to the
    /// given page.
    fn show_settings_page(&mut self, page: &str) {
        let Some(account_id) = self.active_account_id.clone() else {
            return;
        };
        let Some(account) = self
            .config
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .cloned()
        else {
            return;
        };
        if self.settings_view.is_none() {
            let host = SettingsHost::new(&self.window, &self.toast_overlay);
            let mut callbacks = self.build_settings_callbacks();
            callbacks.push_state = self.build_push_state_subscription();
            let view = SettingsView::new(
                self.config_store.clone(),
                account,
                account_id.clone(),
                callbacks,
                &host,
            );
            self.root_stack.add_named(view.widget(), Some("settings"));
            self.settings_view = Some(view);
        }
        if let Some(view) = &self.settings_view {
            view.show_page(page);
            self.root_stack.set_visible_child_name("settings");
        }
    }

    /// Slide back to the synchronization view from the settings view.
    fn show_sync_view(&mut self) {
        self.root_stack.set_visible_child_name("sync");
    }

    /// Back arrow from any overlaid page: closes the Add Account wizard, or
    /// simply slides back from Preferences (issue #97 follow-up).
    fn back_from_overlay(&mut self) {
        if self
            .root_stack
            .visible_child_name()
            .is_some_and(|name| name == "add-account")
        {
            self.close_add_account();
        } else {
            self.show_sync_view();
        }
    }

    /// Open the Add Folder dialog for the active account.
    /// On success it refreshes the account view, and validation errors surface as
    /// a toast on the main window's overlay (in addition to the dialog's own
    /// inline re-present).
    pub fn show_add_folder_dialog(&mut self) {
        let store = self.config_store.clone();
        let weak = self.self_weak.clone();
        let on_folder_added = Rc::new(move || {
            if let Some(main) = weak.upgrade() {
                main.borrow_mut().refresh_after_config_change();
            }
        });
        let overlay = self.toast_overlay.clone();
        let on_error = Rc::new(move |message: String| {
            overlay.add_toast(crate::ui::plain_toast(&message));
        });
        present_active_add_folder_dialog(self.active_account_id.as_deref(), |account_id| {
            present_add_folder_dialog(
                store,
                account_id,
                self.window.upcast_ref::<gtk4::Widget>(),
                on_folder_added,
                on_error,
                None,
                None,
            );
        });
    }

    /// Re-read the configuration, refresh the sidebar and re-present the
    /// active account (called after Settings mutates folders).
    fn refresh_after_config_change(&mut self) {
        self.config = self.config_store.load().unwrap_or_default();
        // Reconcile the folder runtimes first: the sync view reads the
        // runtimes (not the config), so an add/remove made in Settings would
        // otherwise stay invisible until restart.
        for account in self.config.accounts.clone() {
            self.account_manager.sync_folders(&account);
        }
        // Environment gates (metered networks, Wi-Fi allowlist, quiet hours)
        // may have changed in Settings; push the fresh values to the
        // schedulers.
        self.account_manager.apply_environment(&self.config);
        // Deletion-guard toggles (issue #104): re-install or remove the guard
        // in place; disabling also clears a pending deletion alert.
        self.account_manager.apply_guard_config(&self.config);
        self.account_manager.configuration_changed();
        self.apply_saved_preferences();
        self.refresh_sidebar();
        self.refresh_overlap_banner();
        let account_id = self.active_account_id.clone();
        self.present_account(account_id.as_deref());
    }

    /// An import replaces the accounts too, not only their folders.
    fn refresh_after_import(&mut self) {
        match self.config_store.load() {
            Ok(config) => self.account_manager.sync_accounts(&config),
            Err(error) => self.logger.append(&format!("import: {error}")),
        }
        self.refresh_after_config_change();
    }

    fn refresh_overlap_banner(&self) {
        let overlap = first_overlap(&self.config.accounts);
        if let Some(error) = &overlap {
            self.overlap_banner.set_title(&error.localized());
        }
        self.overlap_banner.set_revealed(overlap.is_some());
    }

    /// Reconcile the active account runtimes with the current configuration.
    fn reconfigure_active_account(&mut self) {
        self.config = self.config_store.load().unwrap_or_default();
        if let Some(account_id) = &self.active_account_id {
            if let Some(account) = self
                .config
                .accounts
                .iter()
                .find(|account| &account.id == account_id)
                .cloned()
            {
                self.account_manager.sync_folders(&account);
                // Deletion-guard toggles (issue #104): disabling clears a
                // pending alert so the folder unblocks in place.
                self.account_manager.apply_guard_config(&self.config);
            }
        }
    }

    /// Hand the saved Wi-Fi allow list and quiet hours to the schedulers.
    fn apply_saved_environment(&mut self) {
        self.config = self.config_store.load().unwrap_or_default();
        self.account_manager.apply_environment(&self.config);
    }

    /// Apply the saved notification and log preferences (issue #399). If the
    /// settings cannot be read, the current ones stay.
    fn apply_saved_preferences(&self) {
        if let Ok(config) = self.config_store.load() {
            self.account_manager
                .set_notifications_enabled(config.general.show_notifications);
            self.logger
                .configure(config.logging.save_logs, config.logging.retention_days);
        }
    }

    /// The user re-entered credentials for the active account (issue #72):
    /// refresh the runtime (the login name may have changed), lift the
    /// credential-rejection gate and reconcile immediately.
    fn credentials_renewed_for_active(&mut self) {
        self.reconfigure_active_account();
        if let Some(account_id) = self.active_account_id.clone() {
            self.account_manager.credentials_renewed(&account_id);
        }
    }

    /// Present the deletion-review dialog for a folder blocked on a deletion
    /// alert (issue #105). Keep Paused leaves it blocked; Restore from
    /// Nextcloud re-downloads the folder; Approve These Deletions Once lets a
    /// single run proceed. Nextcloud accounts additionally get the server
    /// trash browser.
    /// Present an `AlertDialog` transient for `window`, making sure the window
    /// is presented/mapped first. When the app runs only in the tray the main
    /// window is hidden (not mapped), and a dialog with `set_transient_for` a
    /// non-mapped parent is not shown by GTK; deferring the dialog by one idle
    /// lets the window map first (issue #203, upstream release 0.1.32).
    pub(crate) fn present_modal_dialog(
        dialog: &libadwaita::AlertDialog,
        window: &libadwaita::ApplicationWindow,
    ) {
        if !window.is_visible() {
            window.present();
        }
        let dialog = dialog.clone();
        let window = window.clone();
        glib::idle_add_local_once(move || {
            window.present();
            dialog.present(Some(window.upcast_ref::<gtk4::Widget>()));
        });
    }

    pub(crate) fn present_delete_review(&self, account_id: &str, folder_id: &str) {
        let Some(account) = self
            .config
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .cloned()
        else {
            return;
        };
        let Some(runtime) = self.account_manager.get(account_id) else {
            return;
        };
        let Some(folder) = runtime.folders().get(folder_id).cloned() else {
            return;
        };
        let scheduler = folder.scheduler();
        let alert = scheduler.delete_alert();
        let Some(alert) = alert else {
            let dialog = libadwaita::AlertDialog::new(
                Some(t("Review Deletions")),
                Some(t("No deletions are pending review.")),
            );
            dialog.add_response("close", t("Close"));
            MainWindow::present_modal_dialog(&dialog, &self.window);
            return;
        };
        let missing = alert.missing_paths.clone();
        let missing_len = missing.len();

        let body = if missing_len > 0 {
            plural(
                missing_len as u64,
                t("{count} file disappeared from the local folder."),
                t("{count} files disappeared from the local folder."),
            )
            .replace("{count}", &missing_len.to_string())
        } else {
            alert.message.clone()
        };

        let dialog = libadwaita::AlertDialog::new(Some(t("Review Deletions")), Some(&body));

        // List the files the guard detected as missing (issue #115), capped so
        // a very large deletion stays readable; the count above stays exact.
        // Issue #182: paths are grouped by their top-level directory so a
        // mass cleanup (a removed SDK, virtualenv or build cache) shows a
        // handful of expandable groups instead of a wall of paths.
        let folder_config = account
            .folders
            .iter()
            .find(|candidate| candidate.id == folder_id)
            .cloned();
        let mut presence = crate::ui::deletion_presence::PresenceJob::new();
        // Issue #302: a path the server already dropped often survives on disk
        // as a conflicted copy, so every row counts its copies and the dialog
        // offers to promote them back to the original name.
        let conflict_index = folder_config.as_ref().map(|config| {
            crate::core::conflict_files::ConflictIndex::new(Path::new(&config.local_root))
        });
        let mut restorable: Vec<crate::core::conflict_files::ConflictFile> = Vec::new();
        if !missing.is_empty() {
            let mut restored_paths: HashSet<PathBuf> = HashSet::new();
            let mut copies_of = |path: &str| -> usize {
                let Some(index) = conflict_index.as_ref() else {
                    return 0;
                };
                let found = index.copies(path);
                if let Some(newest) = found.first() {
                    if restored_paths.insert(newest.original_path.clone()) {
                        restorable.push(newest.clone());
                    }
                }
                found.len()
            };
            const DELETION_LIST_MAX: usize = 50;
            let list = gtk4::ListBox::builder()
                .css_classes(["boxed-list"])
                .selection_mode(gtk4::SelectionMode::None)
                .build();
            let review_rows = crate::core::delete_guard::deletion_review_rows(&missing);
            let note = if missing_len > DELETION_LIST_MAX {
                // Summary mode (issue #203 UX feedback): a mass deletion hides
                // the per-file wall. Show folder-level counters only (the alert
                // body already carries the exact total), so several hundred
                // flat files stay readable instead of a 200-row list.
                const LOOSE_PREVIEW_CAP: usize = 15;
                let mut loose_count = 0usize;
                let mut loose_preview: Vec<String> = Vec::new();
                let mut loose_all: Vec<String> = Vec::new();
                for row in &review_rows {
                    match row {
                        crate::core::delete_guard::DeletionReviewRow::Group {
                            prefix,
                            count,
                            paths,
                        } => {
                            let group_row = crate::ui::plain_expander_row(prefix);
                            group_row.set_subtitle(
                                &plural(*count as u64, t("{count} file"), t("{count} files"))
                                    .replace("{count}", &count.to_string()),
                            );
                            group_row.add_prefix(&gtk4::Image::from_icon_name("folder-symbolic"));
                            group_row.set_enable_expansion(false);
                            list.append(&group_row);
                            let group_copies: usize =
                                paths.iter().map(|path| copies_of(path)).sum();
                            presence.add_group(paths.clone(), &group_row, group_copies);
                        }
                        crate::core::delete_guard::DeletionReviewRow::File(path) => {
                            if loose_preview.len() < LOOSE_PREVIEW_CAP {
                                loose_preview.push(path.clone());
                            }
                            loose_all.push(path.clone());
                            loose_count += 1;
                        }
                    }
                }
                if loose_count > 0 {
                    let loose_row = libadwaita::ExpanderRow::builder()
                        .title(t("At the top level"))
                        .subtitle(
                            plural(loose_count as u64, t("{count} file"), t("{count} files"))
                                .replace("{count}", &loose_count.to_string()),
                        )
                        .build();
                    for path in &loose_preview {
                        let child = crate::ui::path_row(path);
                        loose_row.add_row(&child);
                        presence.add_row(path, &child, copies_of(path));
                    }
                    let loose_copies: usize = loose_all.iter().map(|path| copies_of(path)).sum();
                    presence.add_group(loose_all, &loose_row, loose_copies);
                    if loose_count > LOOSE_PREVIEW_CAP {
                        let more =
                            libadwaita::ActionRow::builder()
                                .title(t("{count} more…").replace(
                                    "{count}",
                                    &(loose_count - LOOSE_PREVIEW_CAP).to_string(),
                                ))
                                .activatable(false)
                                .selectable(false)
                                .build();
                        loose_row.add_row(&more);
                    }
                    list.append(&loose_row);
                }
                t("These deletions will be propagated to the server when it synchronizes.")
                    .to_string()
            } else {
                const GROUP_ROW_CAP: usize = 100;
                const GROUP_CHILD_CAP: usize = 25;
                const TOTAL_CHILD_CAP: usize = 200;
                let mut shown_rows = 0usize;
                let mut shown_children = 0usize;
                let mut truncated = false;
                for review_row in &review_rows {
                    if shown_rows >= GROUP_ROW_CAP {
                        truncated = true;
                        break;
                    }
                    match review_row {
                        crate::core::delete_guard::DeletionReviewRow::Group {
                            prefix,
                            count,
                            paths,
                        } => {
                            let group_row = crate::ui::plain_expander_row(prefix);
                            group_row.set_subtitle(
                                &t("{count} files").replace("{count}", &count.to_string()),
                            );
                            group_row.add_prefix(&gtk4::Image::from_icon_name("folder-symbolic"));
                            for path in paths.iter().take(GROUP_CHILD_CAP) {
                                if shown_children >= TOTAL_CHILD_CAP {
                                    truncated = true;
                                    break;
                                }
                                let child = crate::ui::path_row(path);
                                group_row.add_row(&child);
                                presence.add_row(path, &child, copies_of(path));
                                shown_children += 1;
                            }
                            if paths.len() > GROUP_CHILD_CAP {
                                let more = libadwaita::ActionRow::builder()
                                    .title(t("{count} more…").replace(
                                        "{count}",
                                        &(paths.len() - GROUP_CHILD_CAP).to_string(),
                                    ))
                                    .activatable(false)
                                    .selectable(false)
                                    .build();
                                group_row.add_row(&more);
                            }
                            list.append(&group_row);
                            let group_copies: usize =
                                paths.iter().map(|path| copies_of(path)).sum();
                            presence.add_group(paths.clone(), &group_row, group_copies);
                            shown_rows += 1;
                        }
                        crate::core::delete_guard::DeletionReviewRow::File(path) => {
                            let row = crate::ui::path_row(path);
                            list.append(&row);
                            presence.add_row(path, &row, copies_of(path));
                            shown_rows += 1;
                        }
                    }
                }
                if truncated {
                    t("{count} more…")
                        .replace("{count}", &(review_rows.len() - shown_rows).to_string())
                } else {
                    t("These deletions will be propagated to the server when it synchronizes.")
                        .to_string()
                }
            };
            let label = gtk4::Label::builder()
                .label(&note)
                .css_classes(["dim-label", "caption"])
                .xalign(0.0)
                .wrap(true)
                .margin_top(6)
                .build();
            let content = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(6)
                .build();
            let scroller = gtk4::ScrolledWindow::builder()
                .hscrollbar_policy(gtk4::PolicyType::Never)
                .min_content_height(160)
                .max_content_height(360)
                .vexpand(true)
                .build();
            scroller.set_child(Some(&list));
            content.append(&scroller);
            content.append(&label);
            dialog.set_extra_child(Some(&content));
        }

        dialog.add_response("keep", t("Keep my local files and stay paused"));
        if account.provider == Provider::Nextcloud {
            dialog.add_response("restore", t("Rescan the folder from the server"));
        }
        if alert.can_approve_once {
            dialog.add_response("approve", t("Delete these files on the server too"));
            // The destructive answer must not be the highlighted one: the
            // safe way out is keeping the local files (#277).
            dialog.set_response_appearance("approve", libadwaita::ResponseAppearance::Destructive);
        }
        if !restorable.is_empty() {
            dialog.add_response(
                "copies",
                &crate::ui::deletion_restore::restore_response_label(restorable.len()),
            );
        }
        if account.provider == Provider::Nextcloud {
            dialog.add_response("trash", t("Restore from server trash…"));
        }
        dialog.set_default_response(Some("keep"));
        dialog.set_response_appearance("keep", libadwaita::ResponseAppearance::Suggested);

        let approve = scheduler.clone();
        let restore = scheduler.clone();
        let restore_copies = scheduler;
        let account_for_trash = account.clone();
        let window = self.window.clone();
        let policy = account.sync.conflict_policy;
        dialog.connect_response(None, move |_dialog, response| match response {
            "approve" => approve.approve_delete_once(),
            "restore" => restore.restore_from_server(),
            "copies" => crate::ui::deletion_restore::present_restore_copies(
                restorable.clone(),
                policy,
                restore_copies.clone(),
                &window,
            ),
            "trash" => crate::ui::server_trash::present_server_trash(
                &account_for_trash,
                window.upcast_ref::<gtk4::Widget>(),
            ),
            _ => {}
        });
        MainWindow::present_modal_dialog(&dialog, &self.window);
        if let Some(folder_config) = folder_config {
            presence.start(&account, &folder_config);
        }
    }

    /// Build the Settings callbacks against this window's shared cell.
    fn build_settings_callbacks(&mut self) -> SettingsCallbacks {
        let weak = self.self_weak.clone();
        SettingsCallbacks {
            on_account_selected: {
                let weak = weak.clone();
                Some(Rc::new(move |account_id: String| {
                    if let Some(main) = weak.upgrade() {
                        let mut main = main.borrow_mut();
                        let transition = main.root_stack.transition_type();
                        main.root_stack
                            .set_transition_type(gtk4::StackTransitionType::None);
                        main.present_account(Some(&account_id));
                        main.show_settings_page(settings_page::ACCOUNT);
                        main.root_stack.set_transition_type(transition);
                    }
                }))
            },
            on_folder_changed: {
                let weak = weak.clone();
                Some(Rc::new(move || {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().refresh_after_config_change();
                    }
                }))
            },
            on_imported: {
                let weak = weak.clone();
                Some(Rc::new(move || {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().refresh_after_import();
                    }
                }))
            },
            on_reconfigure: {
                let weak = weak.clone();
                Some(Rc::new(move || {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().reconfigure_active_account();
                    }
                }))
            },
            on_environment_changed: {
                let weak = weak.clone();
                Some(Rc::new(move || {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().apply_saved_environment();
                    }
                }))
            },
            on_preferences_changed: {
                let weak = weak.clone();
                Some(Rc::new(move || {
                    if let Some(main) = weak.upgrade() {
                        main.borrow().apply_saved_preferences();
                    }
                }))
            },
            on_credentials_renewed: {
                let weak = weak.clone();
                Some(Rc::new(move || {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().credentials_renewed_for_active();
                    }
                }))
            },
            on_remove_account: {
                let weak = weak.clone();
                Some(Rc::new(move || {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().remove_active_account();
                    }
                }))
            },
            push_state: None,
        }
    }

    fn build_push_state_subscription(&self) -> Option<PushStateSubscription> {
        // Settings subscribes synchronously while building its rows, when the
        // caller may already hold a mutable borrow of the shared window.
        let account_id = self.active_account_id.as_ref()?;
        let runtime = self.account_manager.runtimes().get(account_id)?;
        let current = runtime.push_state();
        let receiver = runtime.subscribe_push_state();
        Some(Rc::new(move |row: &libadwaita::ActionRow| {
            refresh_push_status(row, current.clone());
            // The receiver lives in the main context and dies with the
            // row, which closes the channel on the runtime side.
            let row = row.downgrade();
            let receiver = receiver.clone();
            glib::spawn_future_local(async move {
                while let Ok(state) = receiver.recv().await {
                    let Some(row) = row.upgrade() else {
                        break;
                    };
                    refresh_push_status(&row, Some(state));
                }
            });
        }))
    }

    /// Remove the active account (config + runtime), then refresh the window.
    ///
    /// Issue #28: the server-side app password is revoked best-effort and the
    /// saved secret is removed from the keyring regardless of the outcome,
    /// mirroring `application.py`'s `remove_account`. The network call and the
    /// keyring writes run off the UI thread so an unreachable server never
    /// blocks the local removal; failures are only logged.
    fn remove_active_account(&mut self) {
        let Some(account_id) = self.active_account_id.clone() else {
            return;
        };
        let Some(account) = self
            .config
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .cloned()
        else {
            if !self.forget_account(&account_id) {
                return;
            }
            let _ = self.account_manager.remove(&account_id);
            // Best-effort: the account's cached avatar must not outlive it
            // (issue #135).
            let _ = crate::util::avatar_cache::delete_avatar(&account_id);
            self.refresh_after_config_change();
            return;
        };
        // Nothing is revoked or forgotten while the account stays configured.
        if !self.forget_account(&account_id) {
            return;
        }
        let _ = self.account_manager.remove(&account_id);
        let _ = crate::util::avatar_cache::delete_avatar(&account_id);
        self.refresh_after_config_change();

        // Best-effort cleanup off the UI thread: resolve the stored password,
        // revoke it on the server, then always drop the keyring entry. The
        // logger is only touched from the main thread.
        let logger = self.logger.clone();
        let task = gio::spawn_blocking(move || {
            use crate::nextcloud::credentials::CredentialsStore;
            let read = || {
                CredentialsStore::get_for_account(
                    &account.id,
                    &account.server_url,
                    &account.login_name,
                )
            };
            // Issue #396: a locked keyring would keep the password, and the
            // server its validity. The person asked for this, so ask them to
            // unlock it.
            let password = read().or_else(|_| {
                CredentialsStore::unlock_for(&account.id, &account.server_url, &account.login_name)
                    .and_then(|()| read())
            });
            let revoke_error = password.ok().flatten().and_then(|password| {
                crate::nextcloud::api::NextcloudApi::new()
                    .revoke_app_password(&account.server_url, &account.login_name, &password)
                    .err()
            });
            let delete_error =
                crate::nextcloud::credentials::CredentialsStore::delete(&account.id).err();
            (revoke_error, delete_error)
        });
        glib::spawn_future_local(async move {
            if let Ok((revoke_error, delete_error)) = task.await {
                if let Some(error) = revoke_error {
                    logger.append(&format!(
                        "account removal: could not revoke the app password on the server: {error}"
                    ));
                }
                if let Some(error) = delete_error {
                    logger.append(&format!(
                        "account removal: could not clear the saved password: {error}"
                    ));
                }
            }
        });
    }

    /// Take the account out of the settings file, or say why it cannot be done.
    fn forget_account(&self, account_id: &str) -> bool {
        let Err(error) = self.config_store.remove_account(account_id) else {
            return true;
        };
        self.logger.append(&format!("account removal: {error}"));
        self.toast_overlay
            .add_toast(crate::ui::plain_toast(&format!(
                "{}: {}",
                t("Could not remove the account"),
                error.localized()
            )));
        false
    }

    /// Refresh the account sidebar from the current configuration.
    pub fn refresh_sidebar(&mut self) {
        self.accounts_list.remove_all();
        self.account_rows.clear();
        self.avatar_widgets.clear();
        for account in &self.config.accounts {
            let row = gtk4::ListBoxRow::builder()
                .activatable(true)
                .selectable(true)
                .build();
            let box_container = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(10)
                .margin_top(8)
                .margin_bottom(8)
                .margin_start(8)
                .margin_end(8)
                .build();
            // Issue #50: the cached account avatar when we have one, the
            // initials fallback when we do not.
            let avatar = libadwaita::Avatar::new(28, Some(&account.login_name), true);
            let cached_avatar = crate::util::avatar_cache::read_cached_avatar(&account.id);
            if let Some(bytes) = &cached_avatar {
                paint_avatar(&avatar, bytes);
            } else {
                // The fetch was never wired in production, so the cache
                // stayed empty and every account fell back to initials.
                // Fetch in the background; the repaint goes through
                // avatar_widgets, resolved at completion so a sidebar
                // rebuilt meanwhile is not painted through a detached row.
                let account_for_fetch = account.clone();
                let weak = self.self_weak.clone();
                glib::spawn_future_local(async move {
                    let account_id = account_for_fetch.id.clone();
                    let handle = gio::spawn_blocking(move || {
                        let password =
                            crate::nextcloud::credentials::CredentialsStore::get_for_account(
                                &account_for_fetch.id,
                                &account_for_fetch.server_url,
                                &account_for_fetch.login_name,
                            )
                            .ok()
                            .flatten()?;
                        let bytes = crate::nextcloud::api::NextcloudApi::new()
                            .fetch_avatar(
                                account_for_fetch.provider,
                                &account_for_fetch.server_url,
                                &account_for_fetch.login_name,
                                &password,
                            )
                            .ok()
                            .flatten()?;
                        crate::util::avatar_cache::store_avatar(&account_for_fetch.id, &bytes)
                            .ok()?;
                        Some(bytes)
                    });
                    if let Ok(Some(bytes)) = handle.await {
                        if let Some(main) = weak.upgrade() {
                            let main = main.borrow();
                            if let Some(avatar) = main.avatar_widgets.get(&account_id) {
                                paint_avatar(avatar, &bytes);
                            }
                        }
                    }
                });
            }
            box_container.append(&avatar);
            let text = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(1)
                .build();
            let name = gtk4::Label::builder()
                .label(&account.login_name)
                .xalign(0.0)
                .ellipsize(gtk4::pango::EllipsizeMode::End)
                .build();
            let server = gtk4::Label::builder()
                .label(server_host(&account.server_url))
                .xalign(0.0)
                .ellipsize(gtk4::pango::EllipsizeMode::End)
                .css_classes(["dim-label"])
                .build();
            text.append(&name);
            text.append(&server);
            box_container.append(&text);
            row.set_child(Some(&box_container));
            let account_id = account.id.clone();
            self.accounts_list.append(&row);
            self.account_rows.insert(account_id.clone(), row);
            self.avatar_widgets.insert(account_id, avatar);
        }
        // Keep the highlight on the active account across rebuilds so a
        // refresh never leaves the sidebar without a selection (issue #49).
        self.select_active_sidebar_row();
    }

    /// Select the sidebar row of the active account (or none when no
    /// account is active).
    fn select_active_sidebar_row(&self) {
        let row = self
            .active_account_id
            .as_ref()
            .and_then(|account_id| self.account_rows.get(account_id));
        self.accounts_list.select_row(row);
    }

    /// Present the account with the given id (or the first one when `None`).
    pub fn present_account(&mut self, account_id: Option<&str>) {
        let account_id = match account_id {
            Some(id) if self.account_rows.contains_key(id) => Some(id.to_string()),
            _ => self
                .config
                .accounts
                .first()
                .map(|account| account.id.clone()),
        };
        self.active_account_id = account_id.clone();
        self.add_folder_action.set_enabled(account_id.is_some());
        self.select_active_sidebar_row();
        self.reset_settings_view();
        self.show_account(account_id.as_deref());
    }

    /// Drop the in-app settings view so the next open rebuilds it for the
    /// current account/configuration.
    fn reset_settings_view(&mut self) {
        if self.settings_view.take().is_some() {
            if let Some(child) = self.root_stack.child_by_name("settings") {
                self.root_stack.remove(&child);
            }
        }
        self.root_stack.set_visible_child_name("sync");
    }

    fn show_account(&mut self, account_id: Option<&str>) {
        if let Some(mut view) = self.account_view.take() {
            if let Some(mut sub) = view._subscription.take() {
                sub.unsubscribe();
            }
            // The per-folder subscriptions capture row widgets that leave the
            // tree when the view is dropped; without an explicit unsubscribe
            // the callbacks stay registered on the state controllers and keep
            // touching detached widgets (intermittent GTK layout crash).
            for sub in view._folder_subscriptions.iter_mut() {
                sub.unsubscribe();
            }
            self.content_stack.remove(&view.root);
        }
        let Some(account_id) = account_id else {
            self.content_stack.set_visible_child_name("empty");
            return;
        };
        let Some(runtime) = self.account_manager.get(account_id) else {
            self.content_stack.set_visible_child_name("empty");
            return;
        };
        let callbacks = AccountCallbacks {
            on_open_folder: Some(Rc::new({
                let window = self.window.downgrade();
                move |local_root| {
                    let window = window.upgrade();
                    crate::ui::open::open_path(
                        window.as_ref().map(|window| window.upcast_ref()),
                        &crate::storage::config::expanduser(local_root),
                    );
                }
            })),
            on_remove_folder: {
                let weak = self.self_weak.clone();
                let store = self.config_store.clone();
                let overlay = self.toast_overlay.clone();
                let logger = self.logger.clone();
                Some(Rc::new(move |account_id: &str, folder_id: &str| {
                    let Some(main) = weak.upgrade() else {
                        return;
                    };
                    let main = main.borrow_mut();
                    // Resolve the folder's local root before anything
                    // changes so the trash action always sees the path.
                    let local_root = main
                        .config
                        .accounts
                        .iter()
                        .find(|account| account.id == account_id)
                        .and_then(|account| {
                            account
                                .folders
                                .iter()
                                .find(|folder| folder.id == folder_id)
                                .map(|folder| folder.local_root.clone())
                        });
                    // Issue #37: confirm before removing. "Keep Folder"
                    // only unconfigures (the previous behavior); "Move
                    // Folder to Trash" also trashes the local folder.
                    let shared_with = local_root.as_deref().and_then(|local_root| {
                        let others = main
                            .config
                            .accounts
                            .iter()
                            .flat_map(|account| {
                                account.folders.iter().map(move |folder| (account, folder))
                            })
                            .filter(|(account, folder)| {
                                account.id != account_id || folder.id != folder_id
                            })
                            .map(|(_, folder)| folder.local_root.as_str());
                        overlapping(others, local_root)
                    });
                    let dialog = folder_removal_dialog(shared_with);
                    let store = store.clone();
                    let weak = weak.clone();
                    let overlay = overlay.clone();
                    let logger = logger.clone();
                    let account_id = account_id.to_string();
                    let folder_id = folder_id.to_string();
                    dialog.connect_response(None, move |_dialog, response| {
                        let Some(action) = folder_removal_for_response(response) else {
                            return;
                        };
                        // The configuration changes identically for both
                        // answers; only the folder's fate differs.
                        if let Err(error) = store.remove_folder(&account_id, &folder_id) {
                            logger.append(&format!("folder removal: {error}"));
                            overlay.add_toast(crate::ui::plain_toast(&format!(
                                "{}: {}",
                                t("Could not remove the folder"),
                                error.localized()
                            )));
                            return;
                        }
                        if let Some(main) = weak.upgrade() {
                            main.borrow_mut().refresh_after_config_change();
                        }
                        // Either way the folder leaves the app, so it must
                        // not keep a stale sync emblem (issue #44).
                        if let Some(local_root) = local_root.clone() {
                            let path = std::path::PathBuf::from(&local_root);
                            std::mem::drop(gio::spawn_blocking(move || {
                                crate::ui::folder_emblems::set_folder_emblem(&path, None)
                            }));
                        }
                        if action == FolderRemoval::Trash {
                            let Some(local_root) = local_root.clone() else {
                                return;
                            };
                            // Trash off the UI thread; a failure surfaces as
                            // a toast plus a log line (the removal itself
                            // already succeeded).
                            let local_root_for_trash = local_root.clone();
                            let store = store.clone();
                            let handle = gio::spawn_blocking(move || {
                                trash_removed_folder(&store, &local_root_for_trash, |folder| {
                                    gio::File::for_path(folder)
                                        .trash(None::<&gio::Cancellable>)
                                        .map_err(|error| error.to_string())
                                })
                            });
                            let local_root = local_root.clone();
                            let logger = logger.clone();
                            let overlay = overlay.clone();
                            glib::spawn_future_local(async move {
                                if let Ok(Err(error)) = handle.await {
                                    logger.append(&format!(
                                        "folder removal: could not move {} to the trash: \
                                         {error}",
                                        local_root
                                    ));
                                    overlay.add_toast(crate::ui::plain_toast(&error.message()));
                                }
                            });
                        }
                    });
                    dialog.present(Some(main.window.upcast_ref::<gtk4::Widget>()));
                }))
            },
            on_edit_ignored: {
                let weak = self.self_weak.clone();
                let store = self.config_store.clone();
                let account_id = account_id.to_string();
                let window = self.window.clone();
                Some(Rc::new(move || {
                    let callbacks = SettingsCallbacks {
                        on_reconfigure: {
                            let weak = weak.clone();
                            Some(Rc::new(move || {
                                if let Some(main) = weak.upgrade() {
                                    main.borrow_mut().reconfigure_active_account();
                                }
                            }))
                        },
                        ..SettingsCallbacks::default()
                    };
                    let dialog =
                        ExclusionsDialog::new(store.clone(), account_id.clone(), callbacks);
                    dialog.present(Some(window.upcast_ref::<gtk4::Widget>()));
                }))
            },
            on_pending_changes: {
                let store = self.config_store.clone();
                let window = self.window.clone();
                Some(Rc::new(move |account_id, folder_id| {
                    let Some(account) = store.account(account_id).ok().flatten() else {
                        return;
                    };
                    let Some(folder) = account
                        .folders
                        .iter()
                        .find(|folder| folder.id == folder_id)
                        .cloned()
                    else {
                        return;
                    };
                    crate::ui::pending_changes::present_pending_changes(
                        &account,
                        &folder,
                        window.upcast_ref::<gtk4::Widget>(),
                    );
                }))
            },
            on_review_deletions: {
                let weak = self.self_weak.clone();
                Some(Rc::new(move |account_id: &str, folder_id: &str| {
                    if let Some(main) = weak.upgrade() {
                        main.borrow().present_delete_review(account_id, folder_id);
                    }
                }))
            },
            on_resolve_conflicts: {
                let weak = self.self_weak.clone();
                Some(Rc::new(move |account_id: &str, folder_id: &str| {
                    if let Some(main) = weak.upgrade() {
                        main.borrow_mut().show_conflicts_for(account_id, folder_id);
                    }
                }))
            },
            on_avatar_cached: {
                let weak = self.self_weak.clone();
                Some(Rc::new(move |account_id: &str, bytes: &[u8]| {
                    if let Some(main) = weak.upgrade() {
                        let main = main.borrow();
                        if let Some(avatar) = main.avatar_widgets.get(account_id) {
                            paint_avatar(avatar, bytes);
                        }
                    }
                }))
            },
        };
        let view = AccountView::new(runtime, callbacks, self.logger.clone());

        self.content_stack.add_named(&view.root, Some("account"));
        self.content_stack.set_visible_child_name("account");
        self.account_view = Some(view);
    }
}

fn present_active_add_folder_dialog(active_account_id: Option<&str>, present: impl FnOnce(String)) {
    if let Some(account_id) = active_account_id {
        present(account_id.to_string());
    }
}

/// Build the hamburger menu model (official-client style): Synchronization
/// slides back to the sync view, Preferences/Advanced open the in-app
/// settings view over it and About keeps its dialog.
///
/// Extracted from [`MainWindow::new`] so the menu contract (sections, actions
/// and icons) is testable without a display.
/// The header menu model: Preferences and About — About last.
fn hamburger_menu_model() -> gio::Menu {
    let menu = gio::Menu::new();
    let items = gio::Menu::new();
    let add_account_item = gio::MenuItem::new(Some(t("Add Account")), Some("app.add-account"));
    add_account_item.set_icon(&gio::ThemedIcon::new("list-add-symbolic"));
    items.append_item(&add_account_item);
    let add_folder_item = gio::MenuItem::new(Some(t("Add Folder")), Some("app.add-folder"));
    add_folder_item.set_icon(&gio::ThemedIcon::new("folder-new-symbolic"));
    items.append_item(&add_folder_item);
    let preferences_item = gio::MenuItem::new(Some(t("Preferences")), Some("app.preferences"));
    preferences_item.set_icon(&gio::ThemedIcon::new("preferences-system-symbolic"));
    items.append_item(&preferences_item);
    let about_item = gio::MenuItem::new(Some(t("About")), Some("app.about"));
    about_item.set_icon(&gio::ThemedIcon::new(
        "io.github.gnacho.nextsync.info-symbolic",
    ));
    items.append_item(&about_item);
    menu.append_section(None, &items);
    menu
}

/// The all-ok light icon for the account summary card, from the aggregate
/// state: green when healthy, amber when paused/offline, red on problems.
pub fn summary_light_for(state: crate::state::AppState) -> &'static str {
    use crate::state::AppState;
    match state {
        AppState::IdleOk | AppState::IdleManualOnly | AppState::SyncQueued | AppState::Syncing => {
            "io.github.gnacho.nextsync.status-ok"
        }
        AppState::PausedUser
        | AppState::PausedBattery
        | AppState::Offline
        | AppState::IdleNotSynced => "io.github.gnacho.nextsync.status-paused",
        AppState::Error
        | AppState::AuthRequired
        | AppState::KeyringLocked
        | AppState::KeyringUnavailable
        | AppState::AnotherUser
        | AppState::DeleteReview => "io.github.gnacho.nextsync.status-error",
        AppState::Unconfigured => "io.github.gnacho.nextsync.status-offline",
    }
}

/// The connection text for the account summary card, mirroring the severity
/// the light already conveys (issue #129): not just "Connected", but a text
/// that matches the state so the card is not contradictory (issue #165).
///
/// - Healthy/paused/queued/syncing states read "Connected" (or a specific
///   positive/neutral status) — the server is reachable.
/// - `Offline` reads "Not connected".
/// - Problem states (error/auth/keyring/delete review) do not read
///   "Connected": they surface a clear attention message instead of a lying
///   green-ish label next to a red light.
pub fn summary_connection_text(state: crate::state::AppState) -> &'static str {
    use crate::state::AppState;
    match state {
        AppState::Offline => t("Not connected"),
        AppState::Error => t("Synchronization failed"),
        AppState::AuthRequired => t("Credentials rejected"),
        AppState::KeyringLocked => t("Password keyring is locked"),
        AppState::KeyringUnavailable => t("Password keyring is not available"),
        AppState::AnotherUser => t("User name belongs to another user"),
        AppState::DeleteReview => t("Review deletions"),
        AppState::Unconfigured => t("Not connected"),
        _ => t("Connected"),
    }
}

/// File count from the local journals, labelled as synchronized so it is not
/// mistaken for a fresh recursive count of the remote account.
pub fn synchronized_files_label(count: u64) -> String {
    plural(
        count,
        t("{count} synchronized file"),
        t("{count} synchronized files"),
    )
    .replace("{count}", &count.to_string())
}

/// Host part of a server URL (`https://cloud.example.com` ->
/// `cloud.example.com`); the raw URL when it does not parse as expected.
pub use crate::util::url::server_host;

/// Resolve an activated sidebar row back to its account id through the
/// id -> row map maintained by [`MainWindow::refresh_sidebar`].
///
/// GTK widgets compare by identity (reference-counted objects), so a row
/// detached by a later refresh no longer matches any entry.
pub fn account_id_for_row<'a>(
    rows: &'a std::collections::HashMap<String, gtk4::ListBoxRow>,
    row: &gtk4::ListBoxRow,
) -> Option<&'a str> {
    rows.iter()
        .find(|(_, candidate)| candidate == &row)
        .map(|(account_id, _)| account_id.as_str())
}

/// Build the sidebar: the container, the accounts list and the Add Account
/// button.
fn build_sidebar() -> (gtk4::Box, gtk4::ListBox) {
    let sidebar = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(6)
        .margin_end(6)
        .build();

    let label = gtk4::Label::builder()
        .label(t("Accounts"))
        .xalign(0.0)
        .css_classes(["heading"])
        .margin_start(8)
        .margin_bottom(4)
        .build();
    sidebar.append(&label);

    let accounts_list = gtk4::ListBox::builder()
        .css_classes(["boxed-list", "navigation-sidebar"])
        .selection_mode(gtk4::SelectionMode::Single)
        .build();
    sidebar.append(&accounts_list);

    // The Add Account action moved to the main menu (issue #70); the
    // sidebar shows the accounts only.
    (sidebar, accounts_list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::i18n::{reset_locale, set_locale, Locale};
    use crate::util::url::server_host;

    fn find_button_label(widget: &gtk4::Widget, label: &str) -> Option<gtk4::Button> {
        if let Ok(button) = widget.clone().downcast::<gtk4::Button>() {
            if button.label().as_deref() == Some(label) {
                return Some(button);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(button) = find_button_label(&widget, label) {
                return Some(button);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn contains_label_text(widget: &gtk4::Widget, label: &str) -> bool {
        if let Ok(text) = widget.clone().downcast::<gtk4::Label>() {
            if text.label().as_str() == label {
                return true;
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if contains_label_text(&widget, label) {
                return true;
            }
            child = widget.next_sibling();
        }
        false
    }

    fn find_account_drop_down(widget: &gtk4::Widget) -> Option<gtk4::DropDown> {
        if let Ok(drop_down) = widget.clone().downcast::<gtk4::DropDown>() {
            return Some(drop_down);
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(drop_down) = find_account_drop_down(&widget) {
                return Some(drop_down);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn find_settings_entry(widget: &gtk4::Widget, title: &str) -> Option<libadwaita::EntryRow> {
        if let Ok(row) = widget.clone().downcast::<libadwaita::EntryRow>() {
            if row.title().as_str() == title {
                return Some(row);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(row) = find_settings_entry(&widget, title) {
                return Some(row);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn find_settings_action(widget: &gtk4::Widget, title: &str) -> Option<libadwaita::ActionRow> {
        if let Ok(row) = widget.clone().downcast::<libadwaita::ActionRow>() {
            if row.title().as_str() == title {
                return Some(row);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(row) = find_settings_action(&widget, title) {
                return Some(row);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn find_preferences_page(
        widget: &gtk4::Widget,
        title: &str,
    ) -> Option<libadwaita::PreferencesPage> {
        if let Ok(page) = widget.clone().downcast::<libadwaita::PreferencesPage>() {
            if page.title().as_str() == title {
                return Some(page);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(page) = find_preferences_page(&widget, title) {
                return Some(page);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn find_settings_switch(widget: &gtk4::Widget, title: &str) -> Option<libadwaita::SwitchRow> {
        if let Ok(row) = widget.clone().downcast::<libadwaita::SwitchRow>() {
            if row.title().as_str() == title {
                return Some(row);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(row) = find_settings_switch(&widget, title) {
                return Some(row);
            }
            child = widget.next_sibling();
        }
        None
    }

    #[test]
    fn window_constants_are_stable() {
        set_locale(Locale::English);
        assert_eq!(window_title(), "NextSync");
        reset_locale();
    }

    #[test]
    fn close_action_hides_with_tray_and_quits_without() {
        assert_eq!(close_action(true), CloseAction::Hide);
        assert_eq!(close_action(false), CloseAction::Quit);
    }

    #[test]
    fn folder_removal_responses_map_to_actions() {
        assert_eq!(
            folder_removal_for_response("keep"),
            Some(FolderRemoval::Keep)
        );
        assert_eq!(
            folder_removal_for_response("trash"),
            Some(FolderRemoval::Trash)
        );
        assert_eq!(folder_removal_for_response("other"), None);
        assert_eq!(folder_removal_for_response(""), None);
    }

    #[test]
    fn the_trash_is_not_offered_for_a_folder_shared_with_another() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dialog = folder_removal_dialog(None);
            assert!(dialog.has_response("keep") && dialog.has_response("trash"));

            let dialog = folder_removal_dialog(Some("/data/nc & co/work"));
            assert!(dialog.has_response("keep") && !dialog.has_response("trash"));
            assert!(dialog.body().contains("/data/nc & co/work"));
            reset_locale();
        });
    }

    /// The settings decide at the moment of trashing, not the dialog.
    #[test]
    fn a_folder_shared_with_another_is_not_trashed() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let mut account = window_account();
        account.folders = vec![crate::storage::config::FolderConfig {
            id: String::new(),
            local_root: "/data/nc/work".to_string(),
            remote_path: "/Work".to_string(),
            space_id: None,
            size_confirmed: false,
        }];
        store.add_account(&account).unwrap();
        let trashed = Cell::new(0);
        let trash = |_: &str| {
            trashed.set(trashed.get() + 1);
            Ok(())
        };

        for shared in ["/data/nc", "/data/nc/work", "/data/nc/work/deep"] {
            assert_eq!(
                trash_removed_folder(&store, shared, trash),
                Err(TrashError::Shared("/data/nc/work".to_string()))
            );
        }
        assert_eq!(trashed.get(), 0);
        trash_removed_folder(&store, "/data/nc/other", trash).unwrap();
        assert_eq!(trashed.get(), 1);

        std::fs::write(store.path(), "{").unwrap();
        assert!(trash_removed_folder(&store, "/data/nc/other", trash).is_err());
        assert_eq!(trashed.get(), 1);
    }

    #[test]
    fn overlapping_folders_of_older_settings_show_a_banner() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let mut account = window_account();
            account.folders = ["/data/nc", "/data/nc/work"]
                .map(|local_root| crate::storage::config::FolderConfig {
                    id: String::new(),
                    local_root: local_root.to_string(),
                    remote_path: "/".to_string(),
                    space_id: None,
                    size_confirmed: false,
                })
                .to_vec();
            store
                .save(&Config {
                    accounts: vec![account],
                    ..Config::default()
                })
                .unwrap();
            let config = store.load().unwrap();
            let (account_id, folder_id) = (
                config.accounts[0].id.clone(),
                config.accounts[0].folders[1].id.clone(),
            );
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut manager = AccountManager::new(Rc::new(RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            manager.start(&config);
            let mut window = MainWindow::new(
                &app,
                config,
                store.clone(),
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            assert!(window.overlap_banner.is_revealed());
            assert!(window.overlap_banner.title().contains("/data/nc/work"));

            store.remove_folder(&account_id, &folder_id).unwrap();
            window.refresh_after_config_change();
            assert!(!window.overlap_banner.is_revealed());
        });
    }

    /// The real GIO trash round-trip for removed folders (issue #37). Like
    /// the keyring test, it skips when the environment cannot trash (no
    /// home-owned filesystem); the dialog logic itself is covered by the
    /// pure response-mapping test above.
    #[test]
    fn gio_trash_moves_a_home_directory() {
        let _env = crate::util::test_env::lock();
        let Ok(home) = std::env::var("HOME") else {
            eprintln!("skipped: no HOME to trash within");
            return;
        };
        let dir =
            std::path::Path::new(&home).join(format!("nextsync-trash-test-{}", std::process::id()));
        if std::fs::create_dir_all(&dir).is_err() {
            eprintln!("skipped: could not create the trash test directory");
            return;
        }
        std::fs::write(dir.join("marker.txt"), b"nextsync").unwrap();
        match gio::File::for_path(&dir).trash(None::<&gio::Cancellable>) {
            Ok(()) => {
                assert!(!dir.exists(), "the directory was moved to the trash");
            }
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                eprintln!("skipped: gio trash is unavailable here: {error}");
            }
        }
    }

    /// A minimal 1x1 PNG (generated with correct chunk CRCs) used to
    /// exercise the avatar paint path.
    const AVATAR_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    /// The sidebar shows the cached account avatar (issue #50) and paint
    /// failures keep the initials fallback.
    #[test]
    fn sidebar_avatar_uses_the_cached_image() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let _env = crate::util::test_env::lock();
            let state = tempfile::tempdir().unwrap();
            std::env::set_var("XDG_STATE_HOME", state.path());
            crate::util::avatar_cache::store_avatar("acct-avatar-1", AVATAR_PNG).unwrap();

            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let mut account = window_account();
            account.folders.clear();
            account.id = "acct-avatar-1".to_string();
            let config = Config {
                accounts: vec![account],
                ..Config::default()
            };
            let window = MainWindow::new(
                &app,
                config,
                ConfigStore::with_path(
                    std::env::temp_dir()
                        .join(format!("nextsync-avatar-{}.json", std::process::id())),
                ),
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            // The account with a cached avatar paints it on the sidebar.
            assert!(
                window
                    .avatar_widgets
                    .get("acct-avatar-1")
                    .unwrap()
                    .custom_image()
                    .is_some(),
                "cached avatar is painted on the sidebar"
            );

            // Decoding failures keep the initials fallback.
            let fresh = libadwaita::Avatar::new(28, Some("bob"), true);
            paint_avatar(&fresh, b"not an image");
            assert!(fresh.custom_image().is_none());
            paint_avatar(&fresh, AVATAR_PNG);
            assert!(fresh.custom_image().is_some());

            std::env::remove_var("XDG_STATE_HOME");
            reset_locale();
        });
    }

    #[test]
    fn account_id_for_row_resolves_rows_by_identity() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let row_a = gtk4::ListBoxRow::new();
            let row_b = gtk4::ListBoxRow::new();
            let mut rows = std::collections::HashMap::new();
            rows.insert("acct-a".to_string(), row_a.clone());
            rows.insert("acct-b".to_string(), row_b.clone());
            assert_eq!(account_id_for_row(&rows, &row_a), Some("acct-a"));
            assert_eq!(account_id_for_row(&rows, &row_b), Some("acct-b"));
            // A row the sidebar no longer tracks resolves to nothing.
            let detached = gtk4::ListBoxRow::new();
            assert_eq!(account_id_for_row(&rows, &detached), None);
        });
    }

    /// Activating a sidebar row presents that account, and the selection
    /// survives a sidebar rebuild (issue #49).
    #[test]
    fn sidebar_activation_switches_the_presented_account() {
        crate::ui::test_helpers::gtk_smoke(|| {
            use crate::storage::config::AccountConfig;
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));

            let mut account_a = window_account();
            account_a.folders.clear();
            account_a.server_url = "https://cloud-a.example.com".to_string();
            let mut account_b = AccountConfig {
                id: "acct-window-2".to_string(),
                server_url: "https://cloud-b.example.com".to_string(),
                login_name: "bob".to_string(),
                ..AccountConfig::default()
            };
            account_b.folders.clear();
            let id_a = store.add_account(&account_a).unwrap();
            let id_b = store.add_account(&account_b).unwrap();
            account_a.id = id_a.clone();
            account_b.id = id_b.clone();

            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let config = crate::storage::config::Config {
                accounts: vec![account_a.clone(), account_b.clone()],
                ..Default::default()
            };
            manager.start(&config);
            // The activation handler goes through the shared cell, so build
            // the window with a real weak pointer (what the launcher does).
            let main = std::rc::Rc::new_cyclic(|weak: &Weak<std::cell::RefCell<MainWindow>>| {
                std::cell::RefCell::new(MainWindow::new(
                    &app,
                    config,
                    store,
                    manager,
                    crate::core::log::LogBuffer::new(),
                    None,
                    weak.clone(),
                ))
            });

            // Startup presents the first account with its row selected.
            assert_eq!(
                main.borrow().active_account_id.as_deref(),
                Some(id_a.as_str())
            );
            assert_eq!(
                main.borrow().accounts_list.selected_row().as_ref(),
                main.borrow().account_rows.get(&id_a)
            );

            // Activating the second row (what a click does) switches the
            // presented account and the selection.
            let row_b = main.borrow().account_rows.get(&id_b).unwrap().clone();
            row_b.activate();
            assert_eq!(
                main.borrow().active_account_id.as_deref(),
                Some(id_b.as_str())
            );
            assert_eq!(
                main.borrow().accounts_list.selected_row().as_ref(),
                main.borrow().account_rows.get(&id_b)
            );
            assert_eq!(
                main.borrow()
                    .account_view
                    .as_ref()
                    .unwrap()
                    ._account_runtime
                    .account
                    .id,
                id_b
            );

            // A sidebar rebuild (refresh after a config change) keeps the
            // highlight on the active account.
            main.borrow_mut().refresh_sidebar();
            assert_eq!(
                main.borrow().accounts_list.selected_row().as_ref(),
                main.borrow().account_rows.get(&id_b)
            );
        });
    }

    #[test]
    fn server_host_strips_scheme_and_trailing_slash() {
        assert_eq!(
            server_host("https://cloud.example.com"),
            "cloud.example.com"
        );
        assert_eq!(
            server_host("https://cloud.example.com/"),
            "cloud.example.com"
        );
        assert_eq!(server_host("cloud.example.com"), "cloud.example.com");
    }

    #[test]
    fn summary_light_maps_severity() {
        use crate::state::AppState;
        assert_eq!(
            summary_light_for(AppState::IdleOk),
            "io.github.gnacho.nextsync.status-ok"
        );
        assert_eq!(
            summary_light_for(AppState::Syncing),
            "io.github.gnacho.nextsync.status-ok"
        );
        assert_eq!(
            summary_light_for(AppState::PausedUser),
            "io.github.gnacho.nextsync.status-paused"
        );
        assert_eq!(
            summary_light_for(AppState::Offline),
            "io.github.gnacho.nextsync.status-paused"
        );
        assert_eq!(
            summary_light_for(AppState::Error),
            "io.github.gnacho.nextsync.status-error"
        );
        assert_eq!(
            summary_light_for(AppState::DeleteReview),
            "io.github.gnacho.nextsync.status-error"
        );
    }

    #[test]
    fn summary_connection_text_matches_the_light() {
        // Issue #165: the text must not contradict the light. Problem states
        // read a clear message (the red light), not a lying "Connected".
        use crate::state::AppState;
        set_locale(Locale::English);
        assert_eq!(summary_connection_text(AppState::IdleOk), "Connected");
        assert_eq!(summary_connection_text(AppState::Syncing), "Connected");
        assert_eq!(summary_connection_text(AppState::Offline), "Not connected");
        assert_eq!(
            summary_connection_text(AppState::Error),
            "Synchronization failed"
        );
        assert_eq!(
            summary_connection_text(AppState::AuthRequired),
            "Credentials rejected"
        );
        assert_eq!(
            summary_connection_text(AppState::KeyringLocked),
            "Password keyring is locked"
        );
        assert_eq!(
            summary_connection_text(AppState::DeleteReview),
            "Review deletions"
        );
        reset_locale();
    }

    #[test]
    fn synchronized_files_label_translates_and_pluralizes() {
        set_locale(Locale::English);
        assert_eq!(synchronized_files_label(0), "0 synchronized files");
        assert_eq!(synchronized_files_label(1), "1 synchronized file");
        assert_eq!(synchronized_files_label(1234), "1234 synchronized files");
        set_locale(Locale::Spanish);
        assert_eq!(synchronized_files_label(0), "0 archivos sincronizados");
        assert_eq!(synchronized_files_label(1), "1 archivo sincronizado");
        assert_eq!(
            synchronized_files_label(1234),
            "1234 archivos sincronizados"
        );
        reset_locale();
    }

    #[test]
    fn account_summary_combines_async_sections_in_widget_order() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let summary = AccountSummary::new(AppState::IdleOk);

            // Complete the file count first: the later quota update must take
            // its own slot instead of replacing or reordering the count.
            summary.set_file_count(5432);
            summary.set_usage("1.2 GB used");

            assert_eq!(summary.root.orientation(), gtk4::Orientation::Horizontal);
            let mut text = String::new();
            let mut child = summary.root.first_child();
            while let Some(widget) = child {
                if let Ok(label) = widget.clone().downcast::<gtk4::Label>() {
                    if label.is_visible() {
                        text.push_str(&label.label());
                    }
                }
                child = widget.next_sibling();
            }
            assert_eq!(text, "Connected - 1.2 GB used - 5432 synchronized files");
            assert_eq!(
                summary.file_count.ellipsize(),
                gtk4::pango::EllipsizeMode::End
            );
            reset_locale();
        });
    }

    #[test]
    fn account_summary_without_quota_has_no_dangling_separator() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let summary = AccountSummary::new(AppState::IdleOk);
            summary.set_file_count(5432);
            summary.clear_usage();

            let mut text = String::new();
            let mut child = summary.root.first_child();
            while let Some(widget) = child {
                if let Ok(label) = widget.clone().downcast::<gtk4::Label>() {
                    if label.is_visible() {
                        text.push_str(&label.label());
                    }
                }
                child = widget.next_sibling();
            }
            assert_eq!(text, "Connected - 5432 synchronized files");
            assert!(!text.starts_with(" - "));
            assert!(!text.ends_with(" - "));
            assert_eq!(text.matches(" - ").count(), 1);
            reset_locale();
        });
    }

    #[test]
    fn main_window_construction_smoke() {
        // Must run through the shared GTK test worker: a second `gtk4::init()`
        // on a separate test thread panics (see `ui::test_helpers`).
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let store = ConfigStore::with_path(std::env::temp_dir().join("nextsync-smoke.json"));
            let window = MainWindow::new(
                &app,
                Config::default(),
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            assert_eq!(
                window.window().title().unwrap_or_default().to_string(),
                "NextSync"
            );
            reset_locale();
        });
    }

    /// A one-account configuration for the in-app settings contract tests.
    fn window_account() -> crate::storage::config::AccountConfig {
        crate::storage::config::AccountConfig {
            id: "acct-window-1".to_string(),
            server_url: "https://cloud.example.com".to_string(),
            login_name: "alice".to_string(),
            ..crate::storage::config::AccountConfig::default()
        }
    }

    #[test]
    fn hamburger_menu_offers_the_official_client_sections() {
        use gio::prelude::MenuModelExt;

        set_locale(Locale::English);
        let menu = hamburger_menu_model();
        // Preferences + About — About last (the theme selector is gone,
        // the app always follows the system; issue #53).
        assert_eq!(menu.n_items(), 1);
        let expected: [(&str, &str); 4] = [
            ("Add Account", "app.add-account"),
            ("Add Folder", "app.add-folder"),
            ("Preferences", "app.preferences"),
            ("About", "app.about"),
        ];
        let items_section = menu
            .item_link(0, gio::MENU_LINK_SECTION)
            .expect("items section");
        for (index, (expected_label, expected_action)) in expected.iter().enumerate() {
            let mut label = None;
            let mut action = None;
            let iter = items_section.iterate_item_attributes(i32::try_from(index).unwrap());
            while let Some((key, value)) = iter.next() {
                match key.as_str() {
                    "label" => label = value.str().map(str::to_string),
                    "action" => action = value.str().map(str::to_string),
                    _ => {}
                }
            }
            assert_eq!(label.as_deref(), Some(*expected_label));
            assert_eq!(action.as_deref(), Some(*expected_action));
        }
        // The Spanish catalog covers every menu entry (the menu is
        // user-visible on every launch).
        set_locale(Locale::Spanish);
        let menu = hamburger_menu_model();
        let items_section = menu
            .item_link(0, gio::MENU_LINK_SECTION)
            .expect("items section");
        let labels: Vec<String> = (0..4)
            .map(|index| {
                let mut label = None;
                let iter = items_section.iterate_item_attributes(index);
                while let Some((key, value)) = iter.next() {
                    if key == "label" {
                        label = value.str().map(str::to_string);
                    }
                }
                label.expect("label")
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "Añadir cuenta".to_string(),
                "Añadir carpeta".to_string(),
                "Preferencias".to_string(),
                "Acerca de".to_string(),
            ]
        );
        reset_locale();
    }

    #[test]
    fn preferences_open_during_a_mutable_window_borrow() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let store = ConfigStore::with_path(std::env::temp_dir().join(format!(
                "nextsync-preferences-borrow-{}.json",
                std::process::id()
            )));
            let config = Config {
                accounts: vec![window_account()],
                ..Config::default()
            };
            let mut manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            manager.start(&config);
            let main = std::rc::Rc::new_cyclic(|weak: &Weak<std::cell::RefCell<MainWindow>>| {
                std::cell::RefCell::new(MainWindow::new(
                    &app,
                    config,
                    store,
                    manager,
                    crate::core::log::LogBuffer::new(),
                    None,
                    weak.clone(),
                ))
            });

            let context = glib::MainContext::new();
            context
                .with_thread_default(|| {
                    main.borrow_mut().show_preferences();
                    assert!(main.borrow().settings_view.is_some());
                })
                .expect("the test main context is available");
            reset_locale();
        });
    }

    #[test]
    fn preferences_account_selector_switches_every_account_option() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let mut account_a = window_account();
            account_a.custom_proxy = Some("http://proxy-a.example.com:8080".to_string());
            let mut account_b = crate::storage::config::AccountConfig {
                id: "acct-window-2".to_string(),
                server_url: "https://cloud-b.example.com".to_string(),
                login_name: "bob".to_string(),
                custom_proxy: Some("http://proxy-b.example.com:8080".to_string()),
                ..crate::storage::config::AccountConfig::default()
            };
            account_b.sync.sync_hidden_files = true;
            let id_a = store.add_account(&account_a).unwrap();
            let id_b = store.add_account(&account_b).unwrap();
            account_a.id = id_a.clone();
            account_b.id = id_b.clone();
            let config = Config {
                accounts: vec![account_a, account_b],
                ..Config::default()
            };
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            manager.start(&config);
            let main = std::rc::Rc::new_cyclic(|weak: &Weak<std::cell::RefCell<MainWindow>>| {
                std::cell::RefCell::new(MainWindow::new(
                    &app,
                    config,
                    store.clone(),
                    manager,
                    crate::core::log::LogBuffer::new(),
                    None,
                    weak.clone(),
                ))
            });

            main.borrow_mut().show_preferences();
            let selector = {
                let main = main.borrow();
                let view = main.settings_view.as_ref().expect("Preferences opens");
                find_account_drop_down(view.widget().upcast_ref())
                    .expect("Preferences has an account selector")
            };
            let observed_transitions = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let root_stack = main.borrow().root_stack.clone();
            root_stack.connect_visible_child_notify({
                let observed_transitions = observed_transitions.clone();
                move |stack| {
                    observed_transitions
                        .borrow_mut()
                        .push(stack.transition_type());
                }
            });
            selector.set_selected(1);
            assert!(
                !observed_transitions.borrow().is_empty(),
                "the account selector rebuilds Preferences"
            );
            assert!(
                observed_transitions
                    .borrow()
                    .iter()
                    .all(|transition| *transition == gtk4::StackTransitionType::None),
                "account changes never slide through the sync view"
            );

            let hidden_b = {
                let main = main.borrow();
                assert_eq!(main.active_account_id.as_deref(), Some(id_b.as_str()));
                let view = main.settings_view.as_ref().expect("Preferences stays open");
                let widget = view.widget().upcast_ref::<gtk4::Widget>();
                let proxy = find_settings_entry(widget, "Custom HTTP proxy")
                    .expect("the selected account exposes its proxy");
                assert_eq!(proxy.text().as_str(), "http://proxy-b.example.com:8080");
                for title in ["Sign in again", "Remove account"] {
                    let row = find_settings_action(widget, title)
                        .unwrap_or_else(|| panic!("the selected account exposes {title}"));
                    assert!(row.is_activatable(), "{title} remains actionable");
                }
                assert!(find_settings_action(widget, "Add Folder").is_none());
                let account_page = find_preferences_page(widget, "Account")
                    .expect("Preferences has an Account page");
                let hidden = find_settings_switch(
                    account_page.upcast_ref(),
                    "Sync hidden files and folders",
                )
                .expect("the Account page exposes hidden-file synchronization");
                assert!(hidden.is_active());
                let sync_page = find_preferences_page(widget, "Synchronization")
                    .expect("the Synchronization page remains available");
                assert!(
                    find_settings_switch(sync_page.upcast_ref(), "Sync hidden files and folders")
                        .is_none(),
                    "the toggle lives only on the Account page"
                );
                hidden
            };
            hidden_b.set_active(false);
            assert!(
                !store
                    .account(&id_b)
                    .unwrap()
                    .unwrap()
                    .sync
                    .sync_hidden_files
            );
            assert!(
                !store
                    .account(&id_a)
                    .unwrap()
                    .unwrap()
                    .sync
                    .sync_hidden_files
            );

            let selector = {
                let main = main.borrow();
                let view = main.settings_view.as_ref().expect("rebuilt Preferences");
                find_account_drop_down(view.widget().upcast_ref())
                    .expect("the rebuilt view has an account selector")
            };
            selector.set_selected(0);
            let hidden_a = {
                let main = main.borrow();
                let view = main
                    .settings_view
                    .as_ref()
                    .expect("Preferences switches back");
                let widget = view.widget().upcast_ref::<gtk4::Widget>();
                let proxy = find_settings_entry(widget, "Custom HTTP proxy")
                    .expect("the original account exposes its proxy again");
                assert_eq!(proxy.text().as_str(), "http://proxy-a.example.com:8080");
                let account_page =
                    find_preferences_page(widget, "Account").expect("the rebuilt Account page");
                let hidden = find_settings_switch(
                    account_page.upcast_ref(),
                    "Sync hidden files and folders",
                )
                .expect("the original account exposes hidden-file synchronization");
                assert!(!hidden.is_active());
                hidden
            };
            hidden_a.set_active(true);
            assert!(
                store
                    .account(&id_a)
                    .unwrap()
                    .unwrap()
                    .sync
                    .sync_hidden_files
            );
            assert!(
                !store
                    .account(&id_b)
                    .unwrap()
                    .unwrap()
                    .sync
                    .sync_hidden_files
            );
            assert!(
                observed_transitions
                    .borrow()
                    .iter()
                    .all(|transition| *transition == gtk4::StackTransitionType::None),
                "switching back is instantaneous too"
            );
            assert_eq!(
                main.borrow().root_stack.transition_type(),
                gtk4::StackTransitionType::SlideLeftRight,
                "normal Preferences navigation keeps its transition"
            );
            reset_locale();
        });
    }

    #[test]
    fn outer_stack_slides_the_settings_view_over_sync() {
        // Must run through the shared GTK test worker (see
        // `ui::test_helpers`): the assertions build the real window.
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let store = ConfigStore::with_path(
                std::env::temp_dir().join(format!("nextsync-stack-{}.json", std::process::id())),
            );
            let config = Config {
                accounts: vec![window_account()],
                ..Config::default()
            };
            let mut window = MainWindow::new(
                &app,
                config,
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );

            // One window, one outer stack: the sync page only, until the
            // settings view slides over it (issue #10 acceptance).
            assert!(window.about_dialog.is_none());
            assert_eq!(
                window.root_stack.transition_type(),
                gtk4::StackTransitionType::SlideLeftRight
            );
            assert!(window.root_stack.child_by_name("sync").is_some());
            assert!(window.root_stack.child_by_name("settings").is_none());
            assert_eq!(
                window.root_stack.visible_child_name().as_deref(),
                Some("sync")
            );
            // The back arrow is hidden while the sync view is in front
            // (issue #54). `visible()` reads the flag, not the mapped state.
            assert!(!window._back_button.property::<bool>("visible"));

            // Preferences slides the in-app settings view in; the stack then
            // holds exactly the 'sync' and 'settings' pages.
            window.show_preferences();
            assert!(window.root_stack.child_by_name("settings").is_some());
            assert!(window.settings_view.is_some());
            assert_eq!(
                window.root_stack.visible_child_name().as_deref(),
                Some("settings")
            );
            assert!(window._back_button.property::<bool>("visible"));

            // Synchronization slides back without dropping the view.
            window.show_sync_view();
            assert_eq!(
                window.root_stack.visible_child_name().as_deref(),
                Some("sync")
            );
            assert!(window.settings_view.is_some());

            // About keeps the dialog presentation (no in-app page for it).
            window.show_about();
            assert!(window.about_dialog.is_some());
            assert!(window.root_stack.child_by_name("settings").is_some());

            reset_locale();
        });
    }

    #[test]
    fn reset_settings_view_drops_the_view_on_account_change() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let store = ConfigStore::with_path(
                std::env::temp_dir().join(format!("nextsync-reset-{}.json", std::process::id())),
            );
            let config = Config {
                accounts: vec![window_account()],
                ..Config::default()
            };
            let mut window = MainWindow::new(
                &app,
                config,
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            window.show_preferences();
            assert!(window.root_stack.child_by_name("settings").is_some());

            // Re-presenting an account drops the embedded view so a stale
            // account's settings can never come back (issue #10).
            window.present_account(None);
            assert!(window.settings_view.is_none());
            assert!(window.root_stack.child_by_name("settings").is_none());
            assert_eq!(
                window.root_stack.visible_child_name().as_deref(),
                Some("sync")
            );

            // Re-opening after the reset rebuilds the view cleanly.
            window.show_preferences();
            assert!(window.root_stack.child_by_name("settings").is_some());
            assert!(window.settings_view.is_some());
            reset_locale();
        });
    }

    #[test]
    fn show_settings_without_an_active_account_is_a_noop() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let store = ConfigStore::with_path(
                std::env::temp_dir().join(format!("nextsync-noop-{}.json", std::process::id())),
            );
            let mut window = MainWindow::new(
                &app,
                Config::default(),
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            window.show_preferences();
            assert!(window.settings_view.is_none());
            assert!(window.root_stack.child_by_name("settings").is_none());
            assert_eq!(
                window.root_stack.visible_child_name().as_deref(),
                Some("sync")
            );
            reset_locale();
        });
    }

    /// Adding a folder through the store (what Settings does) plus the
    /// `on_folder_changed` callback path must repaint the sync view without
    /// a restart (issue #13).
    #[test]
    fn folder_add_and_remove_refresh_in_place() {
        crate::ui::test_helpers::gtk_smoke(|| {
            use crate::storage::config::FolderConfig;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            let store = ConfigStore::with_path(path.clone());

            let mut account = window_account();
            account.folders.clear();
            let account_id = store.add_account(&account).unwrap();
            account.id = account_id.clone();

            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let config = crate::storage::config::Config {
                accounts: vec![account.clone()],
                ..Default::default()
            };
            manager.start(&config);
            let mut window = MainWindow::new(
                &app,
                config,
                store.clone(),
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            window.present_account(Some(&account_id));
            let view = window.account_view.as_ref().expect("account view");
            assert!(
                view._account_runtime.account.folders.is_empty(),
                "starts with no folders"
            );

            // What the main view's Add Folder flow does: mutate the store,
            // then refresh_after_config_change.
            store
                .add_folder(
                    &account_id,
                    &FolderConfig {
                        id: String::new(),
                        local_root: dir.path().join("one").to_string_lossy().into_owned(),
                        remote_path: "/one".to_string(),
                        space_id: None,
                        size_confirmed: false,
                    },
                )
                .unwrap();
            window.refresh_after_config_change();
            let view = window.account_view.as_ref().expect("account view");
            assert_eq!(
                view._account_runtime.account.folders.len(),
                1,
                "added folder is visible without restart"
            );

            // And the remove path (trash button in the folder list).
            let folder_id = view._account_runtime.account.folders[0].id.clone();
            store.remove_folder(&account_id, &folder_id).unwrap();
            window.refresh_after_config_change();
            let view = window.account_view.as_ref().expect("account view");
            assert!(
                view._account_runtime.account.folders.is_empty(),
                "removed folder disappears without restart"
            );
        });
    }

    /// Issue #398: every account follows an import, not only the active one.
    #[test]
    fn saved_log_preferences_reach_the_running_logger() {
        crate::ui::test_helpers::gtk_smoke(|| {
            use crate::core::log::{LogBuffer, LogBufferOptions};
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let logs = dir.path().join("logs");
            let logger = LogBuffer::with_options(LogBufferOptions {
                directory: logs.clone(),
                ..Default::default()
            });
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut config = store.load().unwrap();
            let window = MainWindow::new(
                &app,
                config.clone(),
                store.clone(),
                AccountManager::new(Rc::new(RefCell::new(
                    crate::core::debounce::FakeTimeoutSource::default(),
                ))),
                logger.clone(),
                None,
                Weak::new(),
            );
            for (save, files) in [(false, 0), (true, 1)] {
                config.logging.save_logs = save;
                store.save(&config).unwrap();
                window.apply_saved_preferences();
                logger.append("a line");
                let written = std::fs::read_dir(&logs).map_or(0, |found| found.count());
                assert_eq!(written, files);
            }
        });
    }

    #[test]
    fn an_import_refreshes_every_account_in_place() {
        crate::ui::test_helpers::gtk_smoke(|| {
            use crate::storage::config::{AccountConfig, FolderConfig};
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let account = |login: &str| AccountConfig {
                login_name: login.to_string(),
                id: String::new(),
                ..window_account()
            };
            let alice = store.add_account(&account("alice")).unwrap();
            let bob = store.add_account(&account("bob")).unwrap();
            let config = store.load().unwrap();
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut manager = AccountManager::new(Rc::new(RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            manager.start(&config);
            let mut window = MainWindow::new(
                &app,
                config,
                store.clone(),
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            window.present_account(Some(&alice));

            // Without alice, with a folder for bob and with carol.
            let other = ConfigStore::with_path(dir.path().join("other.json"));
            other.add_account(&account("bob")).unwrap();
            other
                .add_folder(
                    &bob,
                    &FolderConfig {
                        id: String::new(),
                        local_root: dir.path().join("one").to_string_lossy().into_owned(),
                        remote_path: "/one".to_string(),
                        space_id: None,
                        size_confirmed: false,
                    },
                )
                .unwrap();
            let carol = other.add_account(&account("carol")).unwrap();
            store.import(&other.load().unwrap()).unwrap();
            // Through the callback Settings calls, as the dialog does.
            let window = Rc::new(RefCell::new(window));
            window.borrow_mut().self_weak = Rc::downgrade(&window);
            let callbacks = window.borrow_mut().build_settings_callbacks();
            (callbacks.on_imported.expect("an import callback"))();
            let window = window.borrow();

            let runtimes = window.account_manager.runtimes();
            assert_eq!(runtimes.len(), 2);
            assert_eq!(runtimes[&bob].folders().len(), 1);
            assert!(runtimes.contains_key(&carol));
            assert_eq!(window.account_rows.len(), 2);
            assert_eq!(window.active_account_id.as_deref(), Some(bob.as_str()));
        });
    }

    #[test]
    fn account_view_has_no_add_folder_button() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let mut account = window_account();
            account.folders.clear();
            let mut runtime = AccountRuntime::new(
                account,
                crate::storage::config::NetworkConfig::default(),
                std::rc::Rc::new(std::cell::RefCell::new(
                    crate::core::debounce::FakeTimeoutSource::default(),
                )),
                None,
                false,
            );
            runtime.start_without_watchers();
            let callbacks = AccountCallbacks {
                on_open_folder: None,
                on_remove_folder: None,
                on_edit_ignored: None,
                on_pending_changes: None,
                on_review_deletions: None,
                on_resolve_conflicts: None,
                on_avatar_cached: None,
            };
            let view = AccountView::new(runtime, callbacks, crate::core::log::LogBuffer::new());

            assert!(
                find_button_label(view.root.upcast_ref::<gtk4::Widget>(), "Add Folder").is_none()
            );
            reset_locale();
        });
    }

    #[test]
    fn add_folder_dialog_targets_only_the_active_account() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let store = ConfigStore::with_path(
                std::env::temp_dir()
                    .join(format!("nextsync-add-active-{}.json", std::process::id())),
            );
            let account_a = window_account();
            let account_b = crate::storage::config::AccountConfig {
                id: "acct-window-2".to_string(),
                server_url: "https://cloud-b.example.com".to_string(),
                login_name: "bob".to_string(),
                ..crate::storage::config::AccountConfig::default()
            };
            let config = Config {
                accounts: vec![account_a, account_b],
                ..Config::default()
            };
            let manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let mut window = MainWindow::new(
                &app,
                config,
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            assert!(window.add_folder_action.is_enabled());
            window.present_account(Some("acct-window-2"));
            assert!(window.add_folder_action.is_enabled());

            let presented = Rc::new(RefCell::new(Vec::new()));
            present_active_add_folder_dialog(window.active_account_id.as_deref(), {
                let presented = presented.clone();
                move |account_id| presented.borrow_mut().push(account_id)
            });
            assert_eq!(presented.borrow().as_slice(), ["acct-window-2"]);

            present_active_add_folder_dialog(None, {
                let presented = presented.clone();
                move |account_id| presented.borrow_mut().push(account_id)
            });
            assert_eq!(presented.borrow().len(), 1, "no account means no dialog");
        });
    }

    #[test]
    fn add_folder_menu_action_is_disabled_without_an_account() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            let window = MainWindow::new(
                &app,
                Config::default(),
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            assert!(!window.add_folder_action.is_enabled());
        });
    }

    /// Regression test for issue #151: the view must own its FolderStatusRow
    /// objects for as long as they are on screen. Dropping a row unsubscribes
    /// its live state/progress callbacks (the Drop impl from issue #121), so
    /// a view that does not retain its rows freezes every row at the state it
    /// had when the view was built: no spinner, no run bar, no live file
    /// progress, no queued state until the whole view is rebuilt.
    type SharedWindow = std::rc::Rc<std::cell::RefCell<MainWindow>>;

    /// A main window whose account syncs the two given local folders.
    fn window_with_folders(
        settings_dir: &std::path::Path,
        roots: [&std::path::Path; 2],
    ) -> (libadwaita::Application, SharedWindow) {
        let mut account = window_account();
        account.folders = roots
            .iter()
            .enumerate()
            .map(|(index, root)| crate::storage::config::FolderConfig {
                id: format!("f{}", index + 1),
                local_root: root.to_string_lossy().into_owned(),
                remote_path: format!("/remote{}", index + 1),
                space_id: None,
                size_confirmed: false,
            })
            .collect();
        let config = Config {
            accounts: vec![account],
            ..Config::default()
        };
        let app = libadwaita::Application::builder()
            .application_id("io.github.gnacho.nextsync")
            .build();
        let mut manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
            crate::core::debounce::FakeTimeoutSource::default(),
        )));
        manager.start(&config);
        let store = ConfigStore::with_path(settings_dir.join("settings.json"));
        let main = std::rc::Rc::new_cyclic(|weak: &Weak<std::cell::RefCell<MainWindow>>| {
            std::cell::RefCell::new(MainWindow::new(
                &app,
                config,
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                weak.clone(),
            ))
        });
        (app, main)
    }

    fn pump_until(done: impl Fn() -> bool) -> bool {
        let context = glib::MainContext::default();
        for _ in 0..500 {
            while context.iteration(false) {}
            if done() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    /// Issues #408 and #468: the folder opens from the main window, and a
    /// name with `#` or `%` is still that folder.
    #[test]
    fn open_folder_escapes_the_path_and_passes_the_window() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let odd = dir.path().join("a#b 100%");
            let (_app, main) = window_with_folders(dir.path(), [&odd, &dir.path().join("two")]);
            crate::ui::open::recorded::take();

            let row = main.borrow().account_view.as_ref().unwrap()._folder_rows[0]
                .row
                .clone();
            row.activate_action("folder.open", None).unwrap();

            let opened = crate::ui::open::recorded::take();
            assert_eq!(opened.len(), 1);
            assert!(opened[0].0.ends_with("/a%23b%20100%25"), "{}", opened[0].0);
            assert_eq!(
                opened[0].1.as_ref(),
                Some(main.borrow().window().upcast_ref::<gtk4::Window>())
            );
            reset_locale();
        });
    }

    #[test]
    fn open_log_folder_passes_the_window() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let _env = crate::util::test_env::lock();
            let dir = tempfile::tempdir().unwrap();
            let previous = std::env::var_os("XDG_STATE_HOME");
            std::env::set_var("XDG_STATE_HOME", dir.path());
            let (_app, main) =
                window_with_folders(dir.path(), [&dir.path().join("1"), &dir.path().join("2")]);
            main.borrow_mut().show_preferences();
            let row = {
                let main = main.borrow();
                let view = main.settings_view.as_ref().unwrap();
                find_settings_action(view.widget().upcast_ref(), "Log folder")
                    .expect("Preferences offers the log folder")
            };
            crate::ui::open::recorded::take();

            row.emit_by_name::<()>("activated", &[]);

            let opened = crate::ui::open::recorded::take();
            match previous {
                Some(value) => std::env::set_var("XDG_STATE_HOME", value),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
            assert_eq!(opened.len(), 1);
            assert_eq!(
                opened[0].1.as_ref(),
                Some(main.borrow().window().upcast_ref::<gtk4::Window>())
            );
            reset_locale();
        });
    }

    /// Issue #408: a change made after the row was built shows up when the
    /// run ends, and goes away again.
    #[test]
    fn pending_changes_entry_follows_the_end_of_a_run() {
        crate::ui::test_helpers::gtk_smoke(|| {
            use crate::state::AppState;

            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("docs");
            std::fs::create_dir(&root).unwrap();
            let (_app, main) = window_with_folders(dir.path(), [&root, &dir.path().join("two")]);
            let offered = || {
                main.borrow().account_view.as_ref().unwrap()._folder_rows[0]
                    .menu_labels()
                    .iter()
                    .any(|label| label == "Pending changes…")
            };
            let state = main
                .borrow()
                .account_manager
                .get("acct-window-1")
                .and_then(|runtime| runtime.folders().get("f1").map(|f| f.state()))
                .unwrap();
            // Let the scan made for the new row finish first.
            let built = std::time::Instant::now();
            pump_until(|| built.elapsed() > std::time::Duration::from_millis(300));
            assert!(!offered());

            let file = root.join("new.txt");
            std::fs::write(&file, "x").unwrap();
            state.set(AppState::Syncing, "");
            state.set(AppState::IdleOk, "");
            assert!(pump_until(offered), "the new change is offered");

            // The run records what it did right after reporting its end: the
            // scan must not run before that.
            state.set(AppState::Syncing, "");
            state.set(AppState::IdleOk, "");
            std::thread::sleep(std::time::Duration::from_millis(200));
            std::fs::remove_file(&file).unwrap();
            assert!(pump_until(|| !offered()), "the entry is dropped");
            reset_locale();
        });
    }

    /// Issue #408: asking for another folder's activity does not show the
    /// previous folder's again.
    #[test]
    fn activity_window_follows_the_requested_folder() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let (_app, main) = window_with_folders(
                dir.path(),
                [&dir.path().join("one"), &dir.path().join("two")],
            );
            let shown = || {
                let main = main.borrow();
                let (_, window) = main.conflicts_window.as_ref().expect("window open");
                window.window().clone()
            };

            main.borrow_mut().show_conflicts_for("acct-window-1", "f1");
            let first = shown();
            assert!(first.title().unwrap().ends_with(" - one"));
            main.borrow_mut().show_conflicts_for("acct-window-1", "f1");
            assert_eq!(shown(), first, "the same folder reuses its window");

            main.borrow_mut().show_conflicts_for("acct-window-1", "f2");
            let second = shown();
            assert_ne!(second, first);
            assert!(second.title().unwrap().ends_with(" - two"));
            assert!(!first.is_visible(), "the previous window is closed");

            second.close();
            assert!(main.borrow().conflicts_window.is_none());
            reset_locale();
        });
    }

    #[test]
    fn folder_rows_follow_live_state_changes() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let mut account = window_account();
            account.folders = vec![crate::storage::config::FolderConfig {
                id: "f1".to_string(),
                local_root: dir.path().join("docs").to_string_lossy().into_owned(),
                remote_path: "/docs".to_string(),
                space_id: None,
                size_confirmed: false,
            }];
            let mut runtime = AccountRuntime::new(
                account,
                crate::storage::config::NetworkConfig::default(),
                std::rc::Rc::new(std::cell::RefCell::new(
                    crate::core::debounce::FakeTimeoutSource::default(),
                )),
                None,
                false,
            );
            runtime.start_without_watchers();
            let callbacks = AccountCallbacks {
                on_open_folder: None,
                on_remove_folder: None,
                on_edit_ignored: None,
                on_pending_changes: None,
                on_review_deletions: None,
                on_resolve_conflicts: None,
                on_avatar_cached: None,
            };
            let view = AccountView::new(
                runtime.clone(),
                callbacks,
                crate::core::log::LogBuffer::new(),
            );

            // Locate the folder row: ListBox > ListBoxRow > slot > ActionRow.
            let mut sibling = view.root.first_child();
            let mut list = None;
            while let Some(widget) = sibling {
                if let Ok(candidate) = widget.clone().downcast::<gtk4::ListBox>() {
                    list = Some(candidate);
                    break;
                }
                sibling = widget.next_sibling();
            }
            let list = list.expect("folder list present");
            let list_row = list.row_at_index(0).expect("one folder row");
            let slot = list_row
                .child()
                .and_then(|widget| widget.downcast::<gtk4::Box>().ok())
                .expect("row slot");
            let action_row = slot
                .first_child()
                .and_then(|widget| widget.downcast::<libadwaita::ActionRow>().ok())
                .expect("folder action row");
            assert_eq!(
                action_row.subtitle().as_deref(),
                Some("Not Synchronized Yet")
            );

            // A live state change must repaint the row without a view rebuild.
            let state = runtime.folders().get("f1").expect("folder runtime").state();
            state.set(crate::state::AppState::Syncing, "");
            assert_eq!(action_row.subtitle().as_deref(), Some("Synchronizing…"));
            state.set(crate::state::AppState::IdleOk, "");
            assert_eq!(
                action_row.subtitle().as_deref(),
                Some("Remote folder: docs")
            );
            reset_locale();
        });
    }

    #[test]
    fn main_view_has_no_account_settings_panel() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let store = ConfigStore::with_path(std::env::temp_dir().join(format!(
                "nextsync-settings-toggle-{}.json",
                std::process::id()
            )));
            let config = Config {
                accounts: vec![window_account()],
                ..Config::default()
            };
            let mut manager = AccountManager::new(std::rc::Rc::new(std::cell::RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            manager.start(&config);
            let window = MainWindow::new(
                &app,
                config,
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );

            let view = window.account_view.as_ref().expect("the sync view remains");
            assert!(!contains_label_text(
                view.root.upcast_ref(),
                "Account settings"
            ));
            assert_eq!(
                window.content_stack.visible_child_name().as_deref(),
                Some("account")
            );
            reset_locale();
        });
    }

    /// Issue #404: the back arrow is the only way out of the wizard.
    #[test]
    fn leaving_the_wizard_cancels_the_browser_sign_in() {
        use crate::ui::test_helpers::{entry_row, http_server};
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let roots = [dir.path().join("a"), dir.path().join("b")];
            let (_app, main) = window_with_folders(dir.path(), [&roots[0], &roots[1]]);
            let (release, held) = std::sync::mpsc::channel::<()>();
            let (server, requests) = http_server(move |request| {
                let host = request
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("host: ")
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                let body = if request.starts_with("POST /index.php/login/v2 ") {
                    format!(
                        r#"{{"poll":{{"token":"t","endpoint":"http://{host}/poll"}},"login":"http://{host}/login"}}"#
                    )
                } else if request.starts_with("POST /poll ") {
                    let _ = held.recv();
                    format!(
                        r#"{{"server":"http://{host}","loginName":"alice","appPassword":"fresh"}}"#
                    )
                } else {
                    String::new()
                };
                (200, body)
            });

            main.borrow_mut().show_add_account();
            let root = main.borrow().root_stack.clone().upcast::<gtk4::Widget>();
            let wizard = main.borrow().root_stack.visible_child().unwrap();
            entry_row(&wizard, "Nextcloud server URL").set_text(&server);
            let page = entry_row(&wizard, "Nextcloud server URL")
                .ancestor(gtk4::Stack::static_type())
                .and_downcast::<gtk4::Stack>()
                .unwrap();
            let server_page = page.child_by_name("server").unwrap();
            find_button_label(&server_page, "Continue")
                .unwrap()
                .emit_clicked();
            let browser = crate::ui::test_helpers::descendants(&root)
                .into_iter()
                .filter_map(|widget| widget.downcast::<libadwaita::ActionRow>().ok())
                .find(|row| row.title() == "Sign in with browser")
                .unwrap();
            browser.emit_by_name::<()>("activated", &[]);
            let seen = |start: &str| {
                let line = std::cell::RefCell::new(String::new());
                pump_until(|| {
                    if let Ok(request) = requests.try_recv() {
                        *line.borrow_mut() = request;
                    }
                    !line.borrow().is_empty()
                });
                assert!(line.borrow().starts_with(start), "{}", line.borrow());
            };
            seen("POST /index.php/login/v2 ");
            // One poll is on its way when the user leaves.
            let waited = std::time::Instant::now();
            pump_until(|| waited.elapsed() > std::time::Duration::from_millis(3000));

            main.borrow_mut().back_from_overlay();
            assert!(main.borrow().setup_window.is_none());
            drop(release);
            seen("POST /poll ");
            seen("DELETE /ocs/v2.php/core/apppassword");
            reset_locale();
        });
    }

    /// Issue #405: the person approves deletions from these lists.
    #[test]
    fn the_deletion_review_lists_names_literally() {
        use crate::ui::test_helpers::{assert_shown, hostile_names, label_texts, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let mut account = window_account();
            account.folders = vec![crate::storage::config::FolderConfig {
                id: String::new(),
                local_root: dir.path().join("sync").to_string_lossy().into_owned(),
                remote_path: "/".to_string(),
                space_id: None,
                size_confirmed: false,
            }];
            store
                .save(&Config {
                    accounts: vec![account],
                    ..Config::default()
                })
                .unwrap();
            let config = store.load().unwrap();
            let (account_id, folder_id) = (
                config.accounts[0].id.clone(),
                config.accounts[0].folders[0].id.clone(),
            );
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut manager = AccountManager::new(Rc::new(RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            manager.start(&config);
            let scheduler = manager
                .get(&account_id)
                .unwrap()
                .folders()
                .get(&folder_id)
                .unwrap()
                .scheduler();
            let window = MainWindow::new(
                &app,
                config,
                store,
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );

            // A few files are listed one by one, a mass deletion by folder.
            let names = hostile_names();
            let grouped: Vec<String> = (0..60).map(|n| format!("r&d <{n}/f.txt")).collect();
            for many in [false, true] {
                let mut missing = names.clone();
                let group = if many { 60 } else { 12 };
                missing.extend((0..group).map(|n| format!("a&b <i>/{n}&<.txt")));
                if many {
                    missing.extend(grouped.clone());
                }
                scheduler.set_delete_alert(crate::core::scheduler::DeleteAlert {
                    reason: "mass_local_deletion".to_string(),
                    missing_paths: missing,
                    ..Default::default()
                });
                window.present_delete_review(&account_id, &folder_id);
                let root: gtk4::Widget = window.window.clone().upcast();
                pump_until(|| label_texts(&root).contains(&"a&b <i>".to_string()));
                let mut expected = names.clone();
                // "<b>x</b>" has a slash: it is a file inside a folder.
                expected.push("a&b <i>".to_string());
                if !many {
                    expected.push("a&b <i>/0&<.txt".to_string());
                }
                assert_shown(&root, &expected);
                window.window.visible_dialog().unwrap().force_close();
            }

            let conflicts = crate::ui::conflict_resolver::ConflictResolverWindow::new(
                &app,
                dir.path(),
                crate::core::exclusions::ExclusionMatcher::defaults(),
                Rc::new(crate::core::log::LogBuffer::new()),
                Some(scheduler),
                None,
            );
            assert_shown(conflicts.window().upcast_ref(), &names);
            conflicts.window().destroy();
            window.window.destroy();
            reset_locale();
        });
    }

    /// Issue #406: the app password is not revoked for an account that stays.
    #[test]
    fn an_account_that_cannot_be_removed_stays_and_says_so() {
        use crate::ui::test_helpers::label_texts;
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            ConfigStore::with_path(path.clone())
                .save(&Config {
                    accounts: vec![window_account()],
                    ..Config::default()
                })
                .unwrap();
            // Readable, but the temporary name of a save is too long.
            let long = dir.path().join(format!("{}.json", "s".repeat(245)));
            std::fs::copy(&path, &long).unwrap();
            let store = ConfigStore::with_path(long);
            let config = store.load().unwrap();
            let account_id = config.accounts[0].id.clone();
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut manager = AccountManager::new(Rc::new(RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            manager.start(&config);
            let mut window = MainWindow::new(
                &app,
                config,
                store.clone(),
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            );
            window.present_account(Some(&account_id));
            window.show_settings_page(settings_page::ACCOUNT);
            // The settings sit below the overlay, or its toasts are not seen.
            let view = window.settings_view.as_ref().unwrap().widget().clone();
            assert!(view.is_ancestor(&window.toast_overlay));

            window.remove_active_account();

            assert!(window.account_manager.get(&account_id).is_some());
            assert_eq!(store.load().unwrap().accounts.len(), 1);
            let shown = label_texts(window.toast_overlay.upcast_ref());
            assert!(
                shown
                    .iter()
                    .any(|text| text.starts_with("Could not remove the account: Could not save ")),
                "{shown:?}"
            );
            window.window.destroy();
            reset_locale();
        });
    }

    /// Issue #406: a folder that stays configured is not trashed.
    #[test]
    fn a_folder_that_cannot_be_removed_stays_on_disk_and_says_so() {
        use crate::ui::test_helpers::label_texts;
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let synced = dir.path().join("sync");
            std::fs::create_dir(&synced).unwrap();
            let mut account = window_account();
            account.folders = vec![crate::storage::config::FolderConfig {
                id: String::new(),
                local_root: synced.to_string_lossy().into_owned(),
                remote_path: "/".to_string(),
                space_id: None,
                size_confirmed: false,
            }];
            let path = dir.path().join("settings.json");
            ConfigStore::with_path(path.clone())
                .save(&Config {
                    accounts: vec![account],
                    ..Config::default()
                })
                .unwrap();
            // Readable, but the temporary name of a save is too long.
            let long = dir.path().join(format!("{}.json", "s".repeat(245)));
            std::fs::copy(&path, &long).unwrap();
            let store = ConfigStore::with_path(long);
            let config = store.load().unwrap();
            let account_id = config.accounts[0].id.clone();
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let mut manager = AccountManager::new(Rc::new(RefCell::new(
                crate::core::debounce::FakeTimeoutSource::default(),
            )));
            manager.start(&config);
            let window = Rc::new(RefCell::new(MainWindow::new(
                &app,
                config,
                store.clone(),
                manager,
                crate::core::log::LogBuffer::new(),
                None,
                Weak::new(),
            )));
            window.borrow_mut().self_weak = Rc::downgrade(&window);
            window.borrow_mut().present_account(Some(&account_id));

            let (row, gtk_window, overlay) = {
                let main = window.borrow();
                (
                    main.account_view.as_ref().unwrap()._folder_rows[0]
                        .row
                        .clone(),
                    main.window.clone(),
                    main.toast_overlay.clone(),
                )
            };
            row.activate_action("folder.remove", None).unwrap();
            let dialog = gtk_window
                .visible_dialog()
                .and_downcast::<libadwaita::AlertDialog>()
                .unwrap();
            dialog.emit_by_name::<()>("response", &[&"trash"]);

            assert_eq!(store.load().unwrap().accounts[0].folders.len(), 1);
            assert!(synced.is_dir());
            let shown = label_texts(overlay.upcast_ref());
            assert!(
                shown
                    .iter()
                    .any(|text| text.starts_with("Could not remove the folder: Could not save ")),
                "{shown:?}"
            );
            dialog.force_close();
            gtk_window.destroy();
            reset_locale();
        });
    }
}

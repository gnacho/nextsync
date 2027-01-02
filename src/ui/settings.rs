//! Settings window (Task 5.2).
//!
//! Port of `ui/settings.py` (v0.4.0) to gtk-rs/libadwaita: a single in-app
//! `SettingsView` (ToolbarView + ViewStack + ViewSwitcherBar) with Account,
//! General, Synchronization, Advanced synchronization, Network and Advanced
//! pages, and the typed Remove account confirmation. The Account page selects
//! the configured account and groups folder creation, connection and account
//! actions. Folder status lives in the sync view.
//!
//! # Deviations from `settings.py` (motivated)
//!
//! - i18n (Task 6.1): user-visible strings go through [`crate::util::i18n::t`];
//!   msgids missing from the Spanish catalog fall back to the English source.
//! - No `runtime` parameter. The window only receives a [`ConfigStore`], the
//!   [`AccountConfig`] snapshot, the account id and the [`SettingsCallbacks`]
//!   closures. The inotify watch diagnostics row is dropped because the window
//!   has no handle to the runtimes; `runtime.last_exit_code` is shown instead.
//!   The push channel is the exception: the window gets its state through a
//!   closure that reads the runtime, so the Remote Changes group can explain
//!   why push is not working on a given server (issue #283).
//! - Desktop integrations (`_build_desktop_integrations`): the three switches
//!   target the account's FIRST folder instead of the Python's "active"
//!   folder (the rewrite has no active-account concept); with no folders the
//!   switches are absent, like the Python. The [`DesktopIntegration`] runs on
//!   the UI thread (tiny file/metadata writes, same as the Python handlers).
//! - Autostart is persisted to the configuration and mirrored into the
//!   desktop session immediately (atomic `~/.config/autostart` entry, or the
//!   Background portal under Flatpak).
//! - The Add Folder dialog is rebuilt on every open so a failed attempt can
//!   show an inline error label; the previous values are carried over.
//!   libadwaita 0.9 `AlertDialog` closes on response, so errors surface as
//!   toasts on the window.
//! - The "Detailed synchronization output" switch persists on its own (it
//!   lives in the Logging group on the Advanced page); the Python saves it
//!   from the same `_save_sync` handler.
//! - Proxy validation is replicated locally (light check) so the Network page
//!   can mark the row with the `error` CSS class without coupling to the
//!   private validator in `storage::config`.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use libadwaita::prelude::*;

use crate::state::PushState;

use crate::core::autostart;
use crate::core::sync_safety::{
    local_folder_is_empty, review_required, stale_artifact_names, FirstSyncFacts,
};
use crate::core::triggers::TriggerSettings;
use crate::nextcloud::api::{
    default_opencloud_space_index, ApiError, NextcloudApi, OpenCloudSpace,
};
use crate::nextcloud::credentials::{CredentialsStore, SavePassword, LOOKUP_LIMIT};
use crate::nextcloud::provider::Provider;
use crate::storage::config::{
    default_sync_root_for, expanduser, parse_export, remote_path_for, validate_pattern,
    AccountConfig, Config, ConfigError, ConfigStore, FolderConfig, GeneralConfig, LoggingConfig,
    DEFAULT_PATTERNS,
};
use crate::ui::remote_picker::{check_default_remote, listing_failure, RemotePicker};
use crate::util::i18n::t;
use crate::util::paths::{self, state_dir};

/// A simple no-argument callback.
pub type SettingsCallback = Rc<dyn Fn()>;

/// Selects another configured account and rebuilds its preferences.
pub type AccountSelectionCallback = Rc<dyn Fn(String)>;

/// Attaches a live listener for the remote push channel to its status row:
/// renders the current state and then every later change (issue #283).
pub type PushStateSubscription = Rc<dyn Fn(&libadwaita::ActionRow)>;

/// Callbacks the Settings window invokes after mutating the configuration.
#[derive(Clone, Default)]
pub struct SettingsCallbacks {
    /// Invoked when the Preferences account selector chooses another account.
    pub on_account_selected: Option<AccountSelectionCallback>,
    /// Invoked after the typed Remove account confirmation succeeds.
    pub on_remove_account: Option<SettingsCallback>,
    /// Invoked after a folder is added or removed (refreshes the account view).
    pub on_folder_changed: Option<SettingsCallback>,
    /// Invoked after the whole configuration was replaced by an imported one.
    pub on_imported: Option<SettingsCallback>,
    /// Invoked after trigger/logging settings change (hot-reconfigures the
    /// account runtimes).
    pub on_reconfigure: Option<SettingsCallback>,
    /// The Wi-Fi allow list or the quiet hours were saved.
    pub on_environment_changed: Option<SettingsCallback>,
    /// The notification or log preferences were saved.
    pub on_preferences_changed: Option<SettingsCallback>,
    /// Invoked after the user re-enters credentials ("Sign in again",
    /// issue #72): lifts the credential-rejection gate and reconciles.
    pub on_credentials_renewed: Option<SettingsCallback>,
    /// Attaches the push channel state to its status row so the Remote
    /// Changes group can explain an unavailable or failing channel
    /// (issue #283).
    pub push_state: Option<PushStateSubscription>,
}

/// Where an in-app settings view anchors its dialogs and toasts.
///
/// The official-client style keeps preferences inside the main window instead
/// of a separate `PreferencesWindow`; dialogs present over `parent` and toasts
/// surface through `toast`. `Clone` is cheap (widget handles).
#[derive(Clone)]
pub struct SettingsHost {
    parent: gtk4::Widget,
    toast: libadwaita::ToastOverlay,
}

impl SettingsHost {
    /// Anchor over `parent` (the main window) with the given toast overlay.
    pub fn new(parent: &impl IsA<gtk4::Widget>, toast: &libadwaita::ToastOverlay) -> Self {
        Self {
            parent: parent.upcast_ref::<gtk4::Widget>().clone(),
            toast: toast.clone(),
        }
    }

    /// The widget dialogs present over.
    pub fn parent(&self) -> &gtk4::Widget {
        &self.parent
    }

    /// Surface a toast on the anchored overlay.
    pub fn add_toast(&self, toast: libadwaita::Toast) {
        self.toast.add_toast(toast);
    }
}

/// The in-app settings view: the five preference pages in a `ViewStack` with
/// a `ViewSwitcherBar`, rendered inside the main window (official-client
/// style) instead of a separate `PreferencesWindow`. Dialogs and toasts anchor
/// on the shared [`SettingsHost`].
pub struct SettingsView {
    root: libadwaita::ToolbarView,
    stack: libadwaita::ViewStack,
    switcher: libadwaita::ViewSwitcherBar,
    page_names: Vec<String>,
}

impl SettingsView {
    /// Build the view for one account.
    ///
    /// `account` is the snapshot used for the initial widget values;
    /// `account_id` is the key every write operation uses against the store.
    pub fn new(
        config_store: ConfigStore,
        account: AccountConfig,
        account_id: String,
        callbacks: SettingsCallbacks,
        host: &SettingsHost,
    ) -> Self {
        // Top-level sections (general/logging/network) come from the current
        // configuration; account-owned settings come from the snapshot.
        let config = config_store.load().unwrap_or_default();

        let account_page = build_account_page(
            &config_store,
            &config.accounts,
            &account_id,
            &account,
            &callbacks,
            host,
        );
        let general = build_general_page(&config_store, &config.general, &callbacks);
        let (sync_groups, sync_advanced_groups) =
            sync_option_groups(&config_store, &account_id, &account, &callbacks, host);
        let synchronization = build_sync_page(sync_groups);
        let sync_advanced = build_sync_advanced_page(
            sync_advanced_groups,
            &config_store,
            &account_id,
            &account,
            &callbacks,
        );
        let network = build_network_page(&config_store, &config.network, &callbacks);
        let advanced = build_advanced_page(&config_store, &config.logging, &callbacks);

        let stack = libadwaita::ViewStack::new();
        let toolbar = libadwaita::ToolbarView::new();
        let switcher = libadwaita::ViewSwitcherBar::new();
        switcher.set_stack(Some(&stack));
        // The bar defaults to hidden (reveal = false); without this the four
        // pages are unreachable (issue #51).
        switcher.set_reveal(true);
        toolbar.add_bottom_bar(&switcher);
        toolbar.set_content(Some(&stack));
        let page_names = Vec::new();
        let mut view = Self {
            root: toolbar,
            stack: stack.clone(),
            switcher: switcher.clone(),
            page_names,
        };
        view.add_page("account", account_page);
        view.add_page("general", general);
        view.add_page("synchronization", synchronization);
        view.add_page("synchronization-advanced", sync_advanced);
        view.add_page("network", network);
        view.add_page("advanced", advanced);
        stack.set_visible_child_name("account");
        view
    }

    fn add_page(&mut self, name: &str, page: libadwaita::PreferencesPage) {
        let title = page.title().to_string();
        let icon = page.icon_name().unwrap_or_default().to_string();
        self.stack.add_titled(&page, Some(name), &title);
        if !icon.is_empty() {
            self.stack.page(&page).set_icon_name(Some(&icon));
        }
        self.page_names.push(name.to_string());
    }

    /// The root widget to embed in the main window.
    pub fn widget(&self) -> &libadwaita::ToolbarView {
        &self.root
    }

    /// Whether the bottom page switcher is revealed (issue #51: it must
    /// always be, or the non-visible pages are unreachable).
    pub fn switcher_revealed(&self) -> bool {
        self.switcher.property::<bool>("reveal")
    }

    /// Show the page identified by `name` (see [`SettingsPage`] constants).
    pub fn show_page(&self, name: &str) {
        self.stack.set_visible_child_name(name);
    }

    /// The ordered page names, as added.
    pub fn page_names(&self) -> &[String] {
        &self.page_names
    }
}

/// Stable identifiers for the settings pages.
pub mod page {
    pub const ACCOUNT: &str = "account";
    pub const GENERAL: &str = "general";
    pub const SYNCHRONIZATION: &str = "synchronization";
    pub const SYNCHRONIZATION_ADVANCED: &str = "synchronization-advanced";
    pub const NETWORK: &str = "network";
    pub const ADVANCED: &str = "advanced";
}

// ---------------------------------------------------------------------------
// Page builders
// ---------------------------------------------------------------------------

fn build_account_page(
    store: &ConfigStore,
    accounts: &[AccountConfig],
    account_id: &str,
    account: &AccountConfig,
    callbacks: &SettingsCallbacks,
    host: &SettingsHost,
) -> libadwaita::PreferencesPage {
    let page = libadwaita::PreferencesPage::builder()
        .title(t("Account"))
        .icon_name("avatar-default-symbolic")
        .build();

    let selector_group = libadwaita::PreferencesGroup::new();
    let selector_row = libadwaita::ActionRow::builder()
        .title(t("Account"))
        .activatable(false)
        .build();
    let labels: Vec<String> = accounts
        .iter()
        .map(|account| {
            format!(
                "{} @ {}",
                account.login_name,
                crate::util::url::server_host(&account.server_url)
            )
        })
        .collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let selector = gtk4::DropDown::from_strings(&label_refs);
    let selected = accounts
        .iter()
        .position(|candidate| candidate.id == account_id)
        .unwrap_or(0);
    selector.set_selected(selected as u32);
    selector.set_sensitive(accounts.len() > 1 && callbacks.on_account_selected.is_some());
    selector.set_valign(gtk4::Align::Center);
    if let Some(on_account_selected) = callbacks.on_account_selected.clone() {
        let account_ids: Vec<String> = accounts
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect();
        selector.connect_selected_notify(move |selector| {
            let Some(account_id) = account_ids.get(selector.selected() as usize) else {
                return;
            };
            on_account_selected(account_id.clone());
        });
    }
    selector_row.add_suffix(&selector);
    selector_group.add(&selector_row);
    page.add(&selector_group);
    page.add(&hidden_files_group(store, account_id, account, callbacks));
    page.add(&account_connection_group(
        store, account_id, account, callbacks,
    ));
    for group in account_action_groups(account_id, account, callbacks, host) {
        page.add(&group);
    }
    page
}

fn hidden_files_group(
    store: &ConfigStore,
    account_id: &str,
    account: &AccountConfig,
    callbacks: &SettingsCallbacks,
) -> libadwaita::PreferencesGroup {
    let group = libadwaita::PreferencesGroup::new();
    let hidden_files = libadwaita::SwitchRow::builder()
        .title(t("Sync hidden files and folders"))
        .subtitle(t(
            "Dot-prefixed files and folders are skipped when off. Exclude patterns still apply.",
        ))
        .active(account.sync.sync_hidden_files)
        .build();
    let store = store.clone();
    let account_id = account_id.to_string();
    let callbacks = callbacks.clone();
    hidden_files.connect_active_notify(move |row| {
        if restoring() {
            return;
        }
        if let Err(error) = persist_account(&store, &account_id, |account| {
            account.sync.sync_hidden_files = row.is_active();
        }) {
            save_failed(row, &error, {
                let (row, store, account_id) = (row.clone(), store.clone(), account_id.to_string());
                move || {
                    if let Some(saved) = saved_account(&store, &account_id) {
                        row.set_active(saved.sync.sync_hidden_files);
                    }
                }
            });
            return;
        }
        invoke(&callbacks.on_reconfigure);
    });
    group.add(&hidden_files);
    group
}

fn account_connection_group(
    store: &ConfigStore,
    account_id: &str,
    account: &AccountConfig,
    callbacks: &SettingsCallbacks,
) -> libadwaita::PreferencesGroup {
    let connection = libadwaita::PreferencesGroup::builder()
        .title(t("Connection"))
        .description(t("Changes here apply after you restart NextSync."))
        .build();
    let proxy = libadwaita::EntryRow::new();
    proxy.set_title(t("Custom HTTP proxy"));
    proxy.set_text(account.custom_proxy.as_deref().unwrap_or(""));
    proxy.set_show_apply_button(true);
    proxy.set_tooltip_text(Some(t("Save the custom HTTP proxy")));
    let trust = libadwaita::SwitchRow::builder()
        .title(t("Allow invalid or self-signed certificates"))
        .active(account.trust_invalid_certificates)
        .build();
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let proxy_guard = proxy.clone();
        let trust_guard = trust.clone();
        proxy.connect_apply({
            let store = store.clone();
            let account_id = account_id.clone();
            let callbacks = callbacks.clone();
            let proxy_guard = proxy_guard.clone();
            let trust_guard = trust_guard.clone();
            move |_| {
                save_account_network(&store, &account_id, &proxy_guard, &trust_guard, &callbacks)
            }
        });
        trust.connect_active_notify(move |_| {
            save_account_network(&store, &account_id, &proxy_guard, &trust_guard, &callbacks);
        });
    }
    connection.add(&proxy);
    connection.add(&trust);
    connection
}

/// General page: Startup and Notifications switches.
fn build_general_page(
    store: &ConfigStore,
    general: &GeneralConfig,
    callbacks: &SettingsCallbacks,
) -> libadwaita::PreferencesPage {
    let page = libadwaita::PreferencesPage::builder()
        .title(t("General"))
        .icon_name("preferences-system-symbolic")
        .build();

    let startup = libadwaita::PreferencesGroup::builder()
        .title(t("Startup"))
        .build();
    let autostart = libadwaita::SwitchRow::builder()
        .title(t("Start NextSync when I sign in"))
        .active(general.autostart)
        .build();

    let notifications = libadwaita::SwitchRow::builder()
        .title(t("Show desktop notifications"))
        .active(general.show_notifications)
        .build();

    let server_notifications = libadwaita::SwitchRow::builder()
        .title(t("Show server notifications"))
        .active(general.show_server_notifications)
        .build();

    let quiet = libadwaita::SwitchRow::builder()
        .title(t("Quiet hours"))
        .subtitle(t(
            "Suspend automatic synchronization inside a daily time window",
        ))
        .active(general.quiet_hours.is_some())
        .build();
    let quiet_start = libadwaita::EntryRow::new();
    quiet_start.set_title(t("Starts at"));
    quiet_start.set_text(
        general
            .quiet_hours
            .as_ref()
            .map_or("", |pair| pair.0.as_str()),
    );
    quiet_start.set_input_purpose(gtk4::InputPurpose::Alpha);
    let quiet_end = libadwaita::EntryRow::new();
    quiet_end.set_title(t("Ends at"));
    quiet_end.set_text(
        general
            .quiet_hours
            .as_ref()
            .map_or("", |pair| pair.1.as_str()),
    );

    {
        let store = store.clone();
        let autostart_guard = autostart.clone();
        let notifications_guard = notifications.clone();
        let server_guard = server_notifications.clone();
        let quiet_guard = quiet.clone();
        let quiet_start_guard = quiet_start.clone();
        let quiet_end_guard = quiet_end.clone();
        // Set while the switch is moved to match the portal's answer.
        let settling = Rc::new(Cell::new(false));
        if paths::is_flatpak() && general.autostart {
            request_sandbox_autostart(&store, &autostart, &settling, true, false);
        }
        autostart.connect_active_notify(move |row| {
            if settling.get() {
                return;
            }
            // Nothing outside the settings file changes if it was not saved.
            if !save_general(
                &store,
                &autostart_guard,
                &notifications_guard,
                &server_guard,
                &quiet_guard,
                &quiet_start_guard,
                &quiet_end_guard,
            ) {
                return;
            }
            if paths::is_flatpak() {
                request_sandbox_autostart(&store, row, &settling, row.is_active(), true);
            } else if let Err(error) =
                autostart::AutostartManager::new(None).set_enabled(row.is_active())
            {
                eprintln!("Settings: could not update the autostart entry: {error}");
                show_failure(
                    overlay_of(row).as_ref(),
                    &t("Could not update the autostart entry: {error}").replacen(
                        "{error}",
                        &error.to_string(),
                        1,
                    ),
                );
                // The switch and the setting go back to what the entry says,
                // read again then: more presses may have come in between.
                let previous = autostart::AutostartManager::new(None).is_enabled();
                let _ = persist_config(&store, |config| config.general.autostart = previous);
                let (row, store) = (row.clone(), store.clone());
                put_back(move || {
                    if let Ok(saved) = store.load() {
                        row.set_active(saved.general.autostart);
                    }
                });
            }
        });
    }
    {
        let store = store.clone();
        let autostart_guard = autostart.clone();
        let notifications_guard = notifications.clone();
        let server_guard = server_notifications.clone();
        let quiet_guard = quiet.clone();
        let quiet_start_guard = quiet_start.clone();
        let quiet_end_guard = quiet_end.clone();
        notifications.connect_active_notify(move |_| {
            save_general(
                &store,
                &autostart_guard,
                &notifications_guard,
                &server_guard,
                &quiet_guard,
                &quiet_start_guard,
                &quiet_end_guard,
            );
        });
    }
    {
        let store = store.clone();
        let autostart_guard = autostart.clone();
        let notifications_guard = notifications.clone();
        let server_guard = server_notifications.clone();
        let quiet_guard = quiet.clone();
        let quiet_start_guard = quiet_start.clone();
        let quiet_end_guard = quiet_end.clone();
        server_notifications.connect_active_notify(move |_| {
            save_general(
                &store,
                &autostart_guard,
                &notifications_guard,
                &server_guard,
                &quiet_guard,
                &quiet_start_guard,
                &quiet_end_guard,
            );
        });
    }
    {
        let store = store.clone();
        let autostart_guard = autostart.clone();
        let notifications_guard = notifications.clone();
        let server_guard = server_notifications.clone();
        let quiet_guard = quiet.clone();
        let quiet_start_guard = quiet_start.clone();
        let quiet_end_guard = quiet_end.clone();
        let save = move || {
            save_general(
                &store,
                &autostart_guard,
                &notifications_guard,
                &server_guard,
                &quiet_guard,
                &quiet_start_guard,
                &quiet_end_guard,
            );
        };
        quiet.connect_active_notify(move |_| {
            save();
        });
    }
    {
        let store = store.clone();
        let autostart_guard = autostart.clone();
        let notifications_guard = notifications.clone();
        let server_guard = server_notifications.clone();
        let quiet_guard = quiet.clone();
        let quiet_start_guard = quiet_start.clone();
        let quiet_end_guard = quiet_end.clone();
        quiet_start.connect_apply(move |_| {
            save_general(
                &store,
                &autostart_guard,
                &notifications_guard,
                &server_guard,
                &quiet_guard,
                &quiet_start_guard,
                &quiet_end_guard,
            );
        });
    }
    {
        let store = store.clone();
        let autostart_guard = autostart.clone();
        let notifications_guard = notifications.clone();
        let server_guard = server_notifications.clone();
        let quiet_guard = quiet.clone();
        let quiet_start_guard = quiet_start.clone();
        let quiet_end_guard = quiet_end.clone();
        quiet_end.connect_apply(move |_| {
            save_general(
                &store,
                &autostart_guard,
                &notifications_guard,
                &server_guard,
                &quiet_guard,
                &quiet_start_guard,
                &quiet_end_guard,
            );
        });
    }

    startup.add(&autostart);
    page.add(&startup);

    let notifications_group = libadwaita::PreferencesGroup::builder()
        .title(t("Notifications"))
        .build();
    notifications_group.add(&notifications);
    notifications_group.add(&server_notifications);
    page.add(&notifications_group);

    quiet_start.set_show_apply_button(true);
    quiet_end.set_show_apply_button(true);
    // Connected after the handlers that save, so the file is already written.
    notifications.connect_active_notify({
        let changed = callbacks.on_preferences_changed.clone();
        move |_| invoke(&changed)
    });
    quiet.connect_active_notify({
        let changed = callbacks.on_environment_changed.clone();
        move |_| invoke(&changed)
    });
    for row in [&quiet_start, &quiet_end] {
        let changed = callbacks.on_environment_changed.clone();
        row.connect_apply(move |_| invoke(&changed));
    }
    let quiet_group = libadwaita::PreferencesGroup::builder()
        .title(t("Quiet Hours"))
        .build();
    quiet_group.add(&quiet);
    quiet_group.add(&quiet_start);
    quiet_group.add(&quiet_end);
    page.add(&quiet_group);

    page
}

/// Build the per-account synchronization option groups (issue #56) for the
/// Synchronization pages in Preferences.
///
/// Returns the everyday groups (manual-only banner, local and remote changes)
/// and the advanced ones (exclusions and reliability). Issue
/// #249 splits them across two pages because the whole block did not fit in a 960 px tall
/// window.
/// Render the push channel message into its status row. A channel without a
/// message (connected, or no runtime yet) hides the row instead of showing it
/// empty.
pub(crate) fn refresh_push_status(row: &libadwaita::ActionRow, state: Option<(PushState, String)>) {
    match state {
        Some((_, message)) if !message.is_empty() => {
            row.set_subtitle(&message);
            row.set_visible(true);
        }
        _ => row.set_visible(false),
    }
}

pub(crate) fn sync_option_groups(
    store: &ConfigStore,
    account_id: &str,
    account: &AccountConfig,
    callbacks: &SettingsCallbacks,
    _host: &SettingsHost,
) -> (
    Vec<libadwaita::PreferencesGroup>,
    Vec<libadwaita::PreferencesGroup>,
) {
    let sync = &account.sync;
    let mut groups: Vec<libadwaita::PreferencesGroup> = Vec::new();
    let mut advanced: Vec<libadwaita::PreferencesGroup> = Vec::new();

    let manual_group = libadwaita::PreferencesGroup::new();
    let banner = libadwaita::Banner::new(t(
        "Automatic synchronization is off. Files synchronize only with Sync Now.",
    ));
    banner.set_revealed(crate::core::triggers::manual_only(&TriggerSettings::from(
        sync,
    )));
    manual_group.add(&banner);
    groups.push(manual_group);

    let local = libadwaita::PreferencesGroup::builder()
        .title(t("Local Changes"))
        .build();
    let inotify = libadwaita::SwitchRow::builder()
        .title(t("Monitor filesystem changes"))
        .active(sync.local_inotify_enabled)
        .build();
    let local_timer = libadwaita::SwitchRow::builder()
        .title(t("Run a local interval"))
        .active(sync.local_interval_enabled)
        .build();
    let local_minutes = spin_row(
        t("Local interval (minutes)"),
        1.0,
        1440.0,
        sync.local_interval_minutes as f64,
    );
    local_minutes.set_visible(sync.local_interval_enabled);
    local.add(&inotify);
    local.add(&local_timer);
    local.add(&local_minutes);
    groups.push(local);

    let remote = libadwaita::PreferencesGroup::builder()
        .title(t("Remote Changes"))
        .build();
    let push = libadwaita::SwitchRow::builder()
        .title(t("Use server push notifications"))
        .active(sync.remote_push_enabled)
        .build();
    let push_status = crate::ui::plain_row(t("Push status"));
    push_status.set_visible(false);
    if let Some(subscribe) = callbacks.push_state.clone() {
        subscribe(&push_status);
    }
    let remote_timer = libadwaita::SwitchRow::builder()
        .title(t("Run a remote interval"))
        .active(sync.remote_interval_enabled)
        .build();
    let remote_minutes = spin_row(
        t("Remote interval (minutes)"),
        1.0,
        1440.0,
        sync.remote_interval_minutes as f64,
    );
    remote_minutes.set_visible(sync.remote_interval_enabled);
    remote.add(&push);
    remote.add(&push_status);
    remote.add(&remote_timer);
    remote.add(&remote_minutes);
    groups.push(remote);

    let excluded = libadwaita::PreferencesGroup::builder()
        .title(t("Excluded Files"))
        .build();
    let exclusions_enabled = libadwaita::SwitchRow::builder()
        .title(t("Exclude disposable files"))
        .active(sync.exclude_patterns_enabled)
        .build();
    excluded.add(&exclusions_enabled);
    let edit_row = libadwaita::ActionRow::builder()
        .title(t("File patterns"))
        .subtitle(t("Names, extensions, and wildcard patterns"))
        .activatable(true)
        .build();
    let next = gtk4::Image::builder()
        .icon_name("go-next-symbolic")
        .pixel_size(16)
        .build();
    edit_row.add_suffix(&next);
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let row = edit_row.clone();
        edit_row.connect_activated(move |_| {
            let dialog =
                ExclusionsDialog::new(store.clone(), account_id.clone(), callbacks.clone());
            dialog.present(Some(row.upcast_ref::<gtk4::Widget>()));
        });
    }
    excluded.add(&edit_row);
    advanced.push(excluded);

    let reliability = libadwaita::PreferencesGroup::builder()
        .title(t("Reliability"))
        .build();
    let retries = spin_row(
        t("Maximum sync retries"),
        1.0,
        10.0,
        sync.max_sync_retries as f64,
    );
    reliability.add(&retries);
    advanced.push(reliability);

    let widgets = SyncWidgets {
        banner,
        inotify,
        local_timer,
        local_minutes,
        push,
        remote_timer,
        remote_minutes,
        exclusions_enabled,
        retries,
    };

    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let widgets_guard = widgets.clone();
        widgets.inotify.connect_active_notify(move |_| {
            save_sync(&store, &account_id, &callbacks, &widgets_guard);
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let widgets_guard = widgets.clone();
        widgets.local_timer.connect_active_notify(move |_| {
            save_sync(&store, &account_id, &callbacks, &widgets_guard);
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let widgets_guard = widgets.clone();
        widgets.local_minutes.connect_value_notify(move |_| {
            save_sync(&store, &account_id, &callbacks, &widgets_guard);
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let widgets_guard = widgets.clone();
        widgets.push.connect_active_notify(move |_| {
            save_sync(&store, &account_id, &callbacks, &widgets_guard);
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let widgets_guard = widgets.clone();
        widgets.remote_timer.connect_active_notify(move |_| {
            save_sync(&store, &account_id, &callbacks, &widgets_guard);
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let widgets_guard = widgets.clone();
        widgets.remote_minutes.connect_value_notify(move |_| {
            save_sync(&store, &account_id, &callbacks, &widgets_guard);
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let widgets_guard = widgets.clone();
        widgets.exclusions_enabled.connect_active_notify(move |_| {
            save_sync(&store, &account_id, &callbacks, &widgets_guard);
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let widgets_guard = widgets.clone();
        widgets.retries.connect_value_notify(move |_| {
            save_sync(&store, &account_id, &callbacks, &widgets_guard);
        });
    }

    let _ = widgets;
    (groups, advanced)
}

/// Synchronization page: the everyday trigger switches. Exclusions,
/// reliability, detailed output and the deletion guard live on the advanced
/// synchronization page since #249.
fn build_sync_page(groups: Vec<libadwaita::PreferencesGroup>) -> libadwaita::PreferencesPage {
    let page = libadwaita::PreferencesPage::builder()
        .title(t("Synchronization"))
        .icon_name("emblem-synchronizing-symbolic")
        .build();
    for group in groups {
        page.add(&group);
    }
    page
}

/// Advanced synchronization page: exclusions, reliability, detailed output and
/// the deletion guard (issue #249). Kept apart from the everyday switches so
/// neither page has to be scrolled at 1440x960.
fn build_sync_advanced_page(
    groups: Vec<libadwaita::PreferencesGroup>,
    store: &ConfigStore,
    account_id: &str,
    account: &AccountConfig,
    callbacks: &SettingsCallbacks,
) -> libadwaita::PreferencesPage {
    let page = libadwaita::PreferencesPage::builder()
        .title(t("Advanced synchronization"))
        .icon_name("preferences-other-symbolic")
        .build();
    for group in groups {
        page.add(&group);
    }
    let detailed_group = libadwaita::PreferencesGroup::new();
    detailed_group.add(&conflict_policy_row(store, account_id, callbacks, account));
    detailed_group.add(&detailed_output_row(store, account_id, callbacks, account));
    page.add(&detailed_group);
    page.add(&deletion_guard_group(store, account_id, account, callbacks));
    page
}

/// Global folder-size confirmation threshold (issue #36 / #56): `0` disables.
pub(crate) fn size_confirmation_group(store: &ConfigStore) -> libadwaita::PreferencesGroup {
    let size_group = libadwaita::PreferencesGroup::builder()
        .title(t("Folder Size Confirmation"))
        .build();
    let threshold_mb = store
        .load()
        .map(|config| config.general.size_confirm_threshold_mb)
        .unwrap_or(500);
    let size_row = spin_row(
        t("Ask before syncing folders larger than"),
        0.0,
        1_000_000.0,
        threshold_mb as f64,
    );
    let unit = gtk4::Label::new(Some(t("MB")));
    unit.set_valign(gtk4::Align::Center);
    size_row.add_suffix(&unit);
    size_group.add(&size_row);
    let store = store.clone();
    size_row.connect_value_notify(move |row| {
        let megabytes = row.value() as i64;
        if restoring() {
            return;
        }
        if let Err(error) = persist_config(&store, |config| {
            config.general.size_confirm_threshold_mb = megabytes;
        }) {
            save_failed(row, &error, {
                let (row, store) = (row.clone(), store.clone());
                move || {
                    if let Ok(saved) = store.load() {
                        row.set_value(saved.general.size_confirm_threshold_mb as f64);
                    }
                }
            });
        }
    });
    size_group
}

/// Network page: global network-wide settings (Wi-Fi allowlist and transfer
/// impact, issue #56). The proxy and TLS trust moved to the per-account
/// panel in the main window.
fn build_network_page(
    store: &ConfigStore,
    network: &crate::storage::config::NetworkConfig,
    callbacks: &SettingsCallbacks,
) -> libadwaita::PreferencesPage {
    let page = libadwaita::PreferencesPage::builder()
        .title(t("Network"))
        .icon_name("network-wired-symbolic")
        .build();

    let impact = libadwaita::SwitchRow::builder()
        .title(t("Reduce transfer impact"))
        .subtitle(t(
            "Runs the sync engine with idle IO priority and low CPU priority so transfers do not saturate the machine. It is a priority hint, not a speed limit.",
        ))
        .active(network.reduce_transfer_impact)
        .build();

    let ssids = libadwaita::EntryRow::new();
    ssids.set_title(t("Only sync on these Wi-Fi networks"));
    ssids.set_text(network.allowed_ssids.as_deref().unwrap_or(""));
    ssids.set_show_apply_button(true);
    ssids.set_tooltip_text(Some(t(
        "Comma-separated network names. Leave empty to sync on any network.",
    )));

    {
        let store = store.clone();
        let impact_guard = impact.clone();
        let ssids_guard = ssids.clone();
        impact.connect_active_notify(move |_| {
            save_network(&store, &impact_guard, &ssids_guard);
        });
    }
    {
        let store = store.clone();
        let impact_guard = impact.clone();
        let ssids_guard = ssids.clone();
        ssids.connect_apply(move |_| {
            save_network(&store, &impact_guard, &ssids_guard);
        });
    }
    ssids.connect_apply({
        let changed = callbacks.on_environment_changed.clone();
        move |_| invoke(&changed)
    });

    let wifi = libadwaita::PreferencesGroup::builder()
        .title(t("Wi-Fi"))
        .build();
    wifi.add(&ssids);
    page.add(&wifi);

    let transfers = libadwaita::PreferencesGroup::builder()
        .title(t("Transfers"))
        .build();
    transfers.add(&impact);
    page.add(&transfers);

    page
}

/// Advanced page: logging, detailed output, deletion guard, diagnostics and
/// the typed account removal.
#[allow(clippy::too_many_arguments)]
fn build_advanced_page(
    store: &ConfigStore,
    logging: &LoggingConfig,
    callbacks: &SettingsCallbacks,
) -> libadwaita::PreferencesPage {
    let page = libadwaita::PreferencesPage::builder()
        .title(t("Advanced"))
        .icon_name("applications-system-symbolic")
        .build();

    // Logging (top-level config section).
    let logging_group = libadwaita::PreferencesGroup::builder()
        .title(t("Logging"))
        .build();
    let save_logs = libadwaita::SwitchRow::builder()
        .title(t("Save log files"))
        .subtitle(t(
            "Live activity remains available when file logging is off.",
        ))
        .active(logging.save_logs)
        .build();
    let log_retention = spin_row(
        t("Keep daily logs (days)"),
        1.0,
        365.0,
        logging.retention_days as f64,
    );
    log_retention.set_sensitive(save_logs.is_active());

    {
        let store = store.clone();
        let save_logs_guard = save_logs.clone();
        let retention_guard = log_retention.clone();
        save_logs.connect_active_notify(move |_| {
            save_logging(&store, &save_logs_guard, &retention_guard);
        });
    }
    {
        let store = store.clone();
        let save_logs_guard = save_logs.clone();
        let retention_guard = log_retention.clone();
        log_retention.connect_value_notify(move |_| {
            save_logging(&store, &save_logs_guard, &retention_guard);
        });
    }
    save_logs.connect_active_notify({
        let changed = callbacks.on_preferences_changed.clone();
        move |_| invoke(&changed)
    });
    log_retention.connect_value_notify({
        let changed = callbacks.on_preferences_changed.clone();
        move |_| invoke(&changed)
    });

    logging_group.add(&save_logs);
    logging_group.add(&log_retention);

    let log_dir = state_dir();
    let log_folder = crate::ui::plain_row(t("Log folder"));
    log_folder.set_subtitle(&log_dir.to_string_lossy());
    log_folder.set_activatable(true);
    let folder_icon = gtk4::Image::builder()
        .icon_name("folder-symbolic")
        .pixel_size(16)
        .build();
    log_folder.add_prefix(&folder_icon);
    let next = gtk4::Image::builder()
        .icon_name("go-next-symbolic")
        .pixel_size(16)
        .build();
    log_folder.add_suffix(&next);
    log_folder.connect_activated(open_log_folder);
    logging_group.add(&log_folder);

    logging_group.add(
        &libadwaita::ActionRow::builder()
            .title(t("Daily file naming"))
            .subtitle("nextsync-YYYY-MM-DD.log")
            .build(),
    );
    page.add(&logging_group);

    page.add(&size_confirmation_group(store));

    // Configuration backup (issue #47): export/import the whole settings
    // file. Keyring secrets are never part of it.
    let backup_group = libadwaita::PreferencesGroup::builder()
        .title(t("Backup"))
        .build();
    let export_row = libadwaita::ActionRow::builder()
        .title(t("Export configuration…"))
        .subtitle(t(
            "Save every account, folder and preference to a JSON file",
        ))
        .activatable(true)
        .build();
    let import_row = libadwaita::ActionRow::builder()
        .title(t("Import configuration…"))
        .subtitle(t("Replace the current configuration from a backup file"))
        .activatable(true)
        .build();
    for (row, icon) in [
        (&export_row, "document-save-symbolic"),
        (&import_row, "document-open-symbolic"),
    ] {
        let glyph = gtk4::Image::builder()
            .icon_name(icon)
            .pixel_size(16)
            .build();
        row.add_prefix(&glyph);
        let next = gtk4::Image::builder()
            .icon_name("go-next-symbolic")
            .pixel_size(16)
            .build();
        row.add_suffix(&next);
    }
    {
        let store = store.clone();
        export_row.connect_activated(move |row| export_configuration(row, &store));
    }
    {
        let store = store.clone();
        let callbacks = callbacks.clone();
        import_row.connect_activated(move |row| import_configuration(row, &store, &callbacks));
    }
    backup_group.add(&export_row);
    backup_group.add(&import_row);
    page.add(&backup_group);

    page
}

/// Conflict policy (issue #338): what happens when a path changed on both
/// sides. Keeping both is the default; "newest" avoids conflict copies.
pub(crate) fn conflict_policy_row(
    store: &ConfigStore,
    account_id: &str,
    callbacks: &SettingsCallbacks,
    account: &AccountConfig,
) -> libadwaita::ComboRow {
    let row = libadwaita::ComboRow::new();
    row.set_title(t("When a file changed on both sides"));
    row.set_subtitle(t(
        "Keeping both writes a conflicted copy. Keeping the newest drops the older version.",
    ));
    row.set_model(Some(&gtk4::StringList::new(&[
        t("Keep both copies"),
        t("Keep the newest"),
    ])));
    row.set_selected(match account.sync.conflict_policy {
        crate::storage::config::ConflictPolicy::KeepBoth => 0,
        crate::storage::config::ConflictPolicy::KeepNewest => 1,
    });
    let store = store.clone();
    let account_id = account_id.to_string();
    let callbacks = callbacks.clone();
    let guard = row.clone();
    row.connect_selected_notify(move |_| {
        if restoring() {
            return;
        }
        let policy = if guard.selected() == 1 {
            crate::storage::config::ConflictPolicy::KeepNewest
        } else {
            crate::storage::config::ConflictPolicy::KeepBoth
        };
        if let Err(error) = persist_account(&store, &account_id, |account| {
            account.sync.conflict_policy = policy;
        }) {
            save_failed(&guard, &error, {
                let (guard, store, account_id) =
                    (guard.clone(), store.clone(), account_id.to_string());
                move || {
                    if let Some(saved) = saved_account(&store, &account_id) {
                        guard.set_selected(match saved.sync.conflict_policy {
                            crate::storage::config::ConflictPolicy::KeepBoth => 0,
                            crate::storage::config::ConflictPolicy::KeepNewest => 1,
                        });
                    }
                }
            });
            return;
        }
        invoke(&callbacks.on_reconfigure);
    });
    row
}

/// Detailed-output switch row (account-owned, issue #56).
pub(crate) fn detailed_output_row(
    store: &ConfigStore,
    account_id: &str,
    callbacks: &SettingsCallbacks,
    account: &AccountConfig,
) -> libadwaita::SwitchRow {
    let detailed = libadwaita::SwitchRow::builder()
        .title(t("Detailed synchronization output"))
        .active(account.sync.detailed_output)
        .build();
    let store = store.clone();
    let account_id = account_id.to_string();
    let callbacks = callbacks.clone();
    let detailed_guard = detailed.clone();
    detailed.connect_active_notify(move |_| {
        if restoring() {
            return;
        }
        if let Err(error) = persist_account(&store, &account_id, |account| {
            account.sync.detailed_output = detailed_guard.is_active();
        }) {
            save_failed(&detailed_guard, &error, {
                let (detailed_guard, store, account_id) = (
                    detailed_guard.clone(),
                    store.clone(),
                    account_id.to_string(),
                );
                move || {
                    if let Some(saved) = saved_account(&store, &account_id) {
                        detailed_guard.set_active(saved.sync.detailed_output);
                    }
                }
            });
            return;
        }
        invoke(&callbacks.on_reconfigure);
    });
    detailed
}

/// Deletion-guard group (account-owned, issue #56): reused by the account
/// settings panel.
pub(crate) fn deletion_guard_group(
    store: &ConfigStore,
    account_id: &str,
    account: &AccountConfig,
    callbacks: &SettingsCallbacks,
) -> libadwaita::PreferencesGroup {
    let guard = libadwaita::PreferencesGroup::builder()
        .title(t("Deletion Guard"))
        .build();
    let guard_enabled = libadwaita::SwitchRow::builder()
        .title(t("Protect against mass local deletion"))
        .subtitle(t(
            "Recommended. Stops sync when the local folder loses many files at once.",
        ))
        .active(account.delete_guard.enabled)
        .build();
    let guard_count = spin_row(
        t("Review after this many missing files"),
        1.0,
        100_000.0,
        account.delete_guard.count_threshold as f64,
    );
    let guard_percent = spin_row(
        t("Review after this percentage is missing"),
        1.0,
        100.0,
        account.delete_guard.percent_threshold as f64,
    );

    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let enabled_guard = guard_enabled.clone();
        let count_guard = guard_count.clone();
        let percent_guard = guard_percent.clone();
        guard_enabled.connect_active_notify(move |_| {
            save_delete_guard(
                &store,
                &account_id,
                &enabled_guard,
                &count_guard,
                &percent_guard,
                &callbacks,
            );
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let enabled_guard = guard_enabled.clone();
        let count_guard = guard_count.clone();
        let percent_guard = guard_percent.clone();
        guard_count.connect_value_notify(move |_| {
            save_delete_guard(
                &store,
                &account_id,
                &enabled_guard,
                &count_guard,
                &percent_guard,
                &callbacks,
            );
        });
    }
    {
        let store = store.clone();
        let account_id = account_id.to_string();
        let callbacks = callbacks.clone();
        let enabled_guard = guard_enabled.clone();
        let count_guard = guard_count.clone();
        let percent_guard = guard_percent.clone();
        guard_percent.connect_value_notify(move |_| {
            save_delete_guard(
                &store,
                &account_id,
                &enabled_guard,
                &count_guard,
                &percent_guard,
                &callbacks,
            );
        });
    }

    guard.add(&guard_enabled);
    guard.add(&guard_count);
    guard.add(&guard_percent);
    guard
}

/// Authentication and account-removal groups for the Account page.
fn account_action_groups(
    account_id: &str,
    account: &AccountConfig,
    callbacks: &SettingsCallbacks,
    host: &SettingsHost,
) -> Vec<libadwaita::PreferencesGroup> {
    let auth_group = libadwaita::PreferencesGroup::builder()
        .title(t("Authentication"))
        .build();
    let sign_in_again = libadwaita::ActionRow::builder()
        .title(t("Sign in again"))
        .tooltip_text(t("Re-enter credentials without removing the account"))
        .activatable(true)
        .build();
    let auth_icon = gtk4::Image::builder()
        .icon_name("dialog-password-symbolic")
        .pixel_size(16)
        .build();
    sign_in_again.add_prefix(&auth_icon);
    let auth_next = gtk4::Image::builder()
        .icon_name("go-next-symbolic")
        .pixel_size(16)
        .build();
    sign_in_again.add_suffix(&auth_next);
    let account_id_for_signin = account_id.to_string();
    let account_for_signin = account.clone();
    let host_for_signin = host.clone();
    let callbacks_for_signin = callbacks.clone();
    sign_in_again.connect_activated(move |_| {
        present_sign_in_again_dialog(
            &account_id_for_signin,
            &account_for_signin,
            &host_for_signin,
            &callbacks_for_signin,
        );
    });
    auth_group.add(&sign_in_again);

    let account_group = libadwaita::PreferencesGroup::builder()
        .title(t("Account"))
        .build();
    let remove = libadwaita::ActionRow::builder()
        .title(t("Remove account"))
        .tooltip_text(t("Disconnect this account; local files are kept"))
        .activatable(true)
        .build();
    remove.add_css_class("error");
    let login_name = account.login_name.clone();
    let callbacks = callbacks.clone();
    let host = host.clone();
    remove.connect_activated(move |_| {
        present_remove_account(&login_name, &host, &callbacks);
    });
    account_group.add(&remove);

    vec![auth_group, account_group]
}

// ---------------------------------------------------------------------------
// Save helpers
// ---------------------------------------------------------------------------

/// Load → mutate → save the top-level configuration.
fn persist_config(
    store: &ConfigStore,
    mutate: impl FnOnce(&mut Config),
) -> Result<(), ConfigError> {
    let mut config = store.load()?;
    mutate(&mut config);
    store.save(&config)
}

/// Load → mutate → save one account (mirrors the Python `_sync_back` + save).
fn persist_account(
    store: &ConfigStore,
    account_id: &str,
    mutate: impl FnOnce(&mut AccountConfig),
) -> Result<(), ConfigError> {
    let Some(mut account) = store.account(account_id)? else {
        return Err(ConfigError::new("Account not found."));
    };
    mutate(&mut account);
    store.update_account(&account)
}

thread_local! {
    /// Set while controls go back to the saved values, so that their handlers
    /// do not save again.
    static RESTORING: Cell<bool> = const { Cell::new(false) };
}

fn restoring() -> bool {
    RESTORING.get()
}

/// A change could not be saved: say so and put the controls back.
fn save_failed(
    widget: &impl IsA<gtk4::Widget>,
    error: &ConfigError,
    restore: impl FnOnce() + 'static,
) {
    eprintln!("Settings: {error}");
    show_failure(overlay_of(widget).as_ref(), &error.localized());
    put_back(restore);
}

/// Move controls back without their handlers saving again. It waits for the
/// main loop: a control changed inside its own handler is only notified once
/// that handler has returned, too late for the flag.
fn put_back(restore: impl FnOnce() + 'static) {
    glib::idle_add_local_once(move || {
        RESTORING.set(true);
        restore();
        RESTORING.set(false);
    });
}

fn saved_account(store: &ConfigStore, account_id: &str) -> Option<AccountConfig> {
    store.account(account_id).ok().flatten()
}

/// The toast overlay around `widget`.
fn overlay_of(widget: &impl IsA<gtk4::Widget>) -> Option<libadwaita::ToastOverlay> {
    widget
        .ancestor(libadwaita::ToastOverlay::static_type())
        .and_downcast()
}

#[cfg(test)]
thread_local! {
    /// Failures reported so far: the overlay shows one toast and queues the rest.
    static REPORTED: Cell<u32> = const { Cell::new(0) };
}

fn show_failure(overlay: Option<&libadwaita::ToastOverlay>, message: &str) {
    #[cfg(test)]
    REPORTED.set(REPORTED.get() + 1);
    if let Some(overlay) = overlay {
        overlay.add_toast(crate::ui::plain_toast(message));
    }
}

fn invoke(callback: &Option<SettingsCallback>) {
    if let Some(callback) = callback {
        callback();
    }
}

/// Persist an account's proxy + TLS-trust overrides and refresh the runtime
/// network config (issue #56).
fn save_account_network(
    store: &ConfigStore,
    account_id: &str,
    proxy: &libadwaita::EntryRow,
    trust: &libadwaita::SwitchRow,
    callbacks: &SettingsCallbacks,
) {
    if restoring() {
        return;
    }
    let value = proxy.text().trim().to_string();
    if !value.is_empty() && !valid_proxy_url(&value) {
        proxy.set_title(t("Invalid HTTP proxy URL"));
        proxy.add_css_class("error");
        return;
    }
    if let Err(error) = persist_account(store, account_id, |account| {
        account.custom_proxy = if value.is_empty() {
            None
        } else {
            Some(value.clone())
        };
        account.trust_invalid_certificates = trust.is_active();
    }) {
        save_failed(trust, &error, {
            let (store, account_id, proxy, trust) = (
                store.clone(),
                account_id.to_string(),
                proxy.clone(),
                trust.clone(),
            );
            move || {
                if let Some(saved) = saved_account(&store, &account_id) {
                    proxy.set_text(saved.custom_proxy.as_deref().unwrap_or(""));
                    trust.set_active(saved.trust_invalid_certificates);
                }
            }
        });
        return;
    }
    proxy.set_title(t("Custom HTTP proxy"));
    proxy.remove_css_class("error");
    invoke(&callbacks.on_reconfigure);
}

#[allow(clippy::too_many_arguments)]
fn save_general(
    store: &ConfigStore,
    autostart: &libadwaita::SwitchRow,
    notifications: &libadwaita::SwitchRow,
    server_notifications: &libadwaita::SwitchRow,
    quiet: &libadwaita::SwitchRow,
    quiet_start: &libadwaita::EntryRow,
    quiet_end: &libadwaita::EntryRow,
) -> bool {
    if restoring() {
        return false;
    }
    let hours = if quiet.is_active() {
        let start = quiet_start.text().trim().to_string();
        let end = quiet_end.text().trim().to_string();
        if crate::storage::config::valid_hhmm_public(&start)
            && crate::storage::config::valid_hhmm_public(&end)
        {
            Some((start, end))
        } else {
            quiet_start.add_css_class("error");
            quiet_end.add_css_class("error");
            None
        }
    } else {
        None
    };
    let hours_valid = quiet.is_active() == hours.is_some() || !quiet.is_active();
    if let Err(error) = persist_config(store, |config| {
        config.general.autostart = autostart.is_active();
        config.general.show_notifications = notifications.is_active();
        config.general.show_server_notifications = server_notifications.is_active();
        config.general.quiet_hours = hours.clone();
    }) {
        save_failed(autostart, &error, {
            let (
                store,
                autostart,
                notifications,
                server_notifications,
                quiet,
                quiet_start,
                quiet_end,
            ) = (
                store.clone(),
                autostart.clone(),
                notifications.clone(),
                server_notifications.clone(),
                quiet.clone(),
                quiet_start.clone(),
                quiet_end.clone(),
            );
            move || {
                if let Ok(saved) = store.load() {
                    let saved = saved.general;
                    autostart.set_active(saved.autostart);
                    notifications.set_active(saved.show_notifications);
                    server_notifications.set_active(saved.show_server_notifications);
                    quiet.set_active(saved.quiet_hours.is_some());
                    let (start, end) = saved.quiet_hours.unwrap_or_default();
                    quiet_start.set_text(&start);
                    quiet_end.set_text(&end);
                    quiet_start.remove_css_class("error");
                    quiet_end.remove_css_class("error");
                }
            }
        });
        return false;
    }
    if hours_valid || !quiet.is_active() {
        quiet_start.remove_css_class("error");
        quiet_end.remove_css_class("error");
    }
    true
}

/// Ask the portal for `wanted` and move the switch to what really happened.
/// An unanswered request is only stored when it comes from a toggle, so that
/// opening Preferences never drops the preference on a passing failure.
fn request_sandbox_autostart(
    store: &ConfigStore,
    row: &libadwaita::SwitchRow,
    settling: &Rc<Cell<bool>>,
    wanted: bool,
    toggled: bool,
) {
    let (store, row, settling) = (store.clone(), row.clone(), settling.clone());
    row.set_sensitive(false);
    glib::spawn_future_local(async move {
        let answer = autostart::request_portal_autostart(wanted).await;
        let shown = autostart::settled_autostart(wanted, answer);
        if answer.is_some() || toggled {
            if let Err(error) = autostart::store_autostart(&store, shown) {
                show_failure(overlay_of(&row).as_ref(), &error.localized());
            }
        }
        settling.set(true);
        row.set_active(shown);
        settling.set(false);
        row.set_subtitle(if shown == wanted {
            ""
        } else {
            t("The system did not apply this change")
        });
        row.set_sensitive(true);
    });
}

fn save_sync(
    store: &ConfigStore,
    account_id: &str,
    callbacks: &SettingsCallbacks,
    widgets: &SyncWidgets,
) {
    if restoring() {
        return;
    }
    widgets
        .local_minutes
        .set_visible(widgets.local_timer.is_active());
    widgets
        .remote_minutes
        .set_visible(widgets.remote_timer.is_active());
    let local_minutes = widgets.local_minutes.value() as i64;
    let remote_minutes = widgets.remote_minutes.value() as i64;
    let retries = widgets.retries.value() as i64;
    if let Err(error) = persist_account(store, account_id, |account| {
        account.sync.local_inotify_enabled = widgets.inotify.is_active();
        account.sync.local_interval_enabled = widgets.local_timer.is_active();
        account.sync.local_interval_minutes = local_minutes;
        account.sync.remote_push_enabled = widgets.push.is_active();
        account.sync.remote_interval_enabled = widgets.remote_timer.is_active();
        account.sync.remote_interval_minutes = remote_minutes;
        account.sync.exclude_patterns_enabled = widgets.exclusions_enabled.is_active();
        account.sync.max_sync_retries = retries;
    }) {
        save_failed(&widgets.inotify, &error, {
            let (store, account_id, widgets) =
                (store.clone(), account_id.to_string(), widgets.clone());
            move || {
                if let Some(saved) = saved_account(&store, &account_id) {
                    let sync = &saved.sync;
                    widgets.inotify.set_active(sync.local_inotify_enabled);
                    widgets.local_timer.set_active(sync.local_interval_enabled);
                    widgets
                        .local_minutes
                        .set_value(sync.local_interval_minutes as f64);
                    widgets
                        .local_minutes
                        .set_visible(sync.local_interval_enabled);
                    widgets.push.set_active(sync.remote_push_enabled);
                    widgets
                        .remote_timer
                        .set_active(sync.remote_interval_enabled);
                    widgets
                        .remote_minutes
                        .set_value(sync.remote_interval_minutes as f64);
                    widgets
                        .remote_minutes
                        .set_visible(sync.remote_interval_enabled);
                    widgets
                        .exclusions_enabled
                        .set_active(sync.exclude_patterns_enabled);
                    widgets.retries.set_value(sync.max_sync_retries as f64);
                    widgets
                        .banner
                        .set_revealed(crate::core::triggers::manual_only(&TriggerSettings::from(
                            sync,
                        )));
                }
            }
        });
        return;
    }
    let manual = crate::core::triggers::manual_only(&TriggerSettings {
        local_inotify_enabled: widgets.inotify.is_active(),
        local_interval_enabled: widgets.local_timer.is_active(),
        local_interval_minutes: local_minutes,
        remote_push_enabled: widgets.push.is_active(),
        remote_interval_enabled: widgets.remote_timer.is_active(),
        remote_interval_minutes: remote_minutes,
    });
    widgets.banner.set_revealed(manual);
    invoke(&callbacks.on_reconfigure);
}

fn save_logging(
    store: &ConfigStore,
    save_logs: &libadwaita::SwitchRow,
    retention: &libadwaita::SpinRow,
) {
    if restoring() {
        return;
    }
    let enabled = save_logs.is_active();
    let days = retention.value() as i64;
    retention.set_sensitive(enabled);
    if let Err(error) = persist_config(store, |config| {
        config.logging.save_logs = enabled;
        config.logging.retention_days = days;
    }) {
        save_failed(save_logs, &error, {
            let (store, save_logs, retention) =
                (store.clone(), save_logs.clone(), retention.clone());
            move || {
                if let Ok(saved) = store.load() {
                    save_logs.set_active(saved.logging.save_logs);
                    retention.set_value(saved.logging.retention_days as f64);
                    retention.set_sensitive(saved.logging.save_logs);
                }
            }
        });
    }
}

fn save_delete_guard(
    store: &ConfigStore,
    account_id: &str,
    enabled: &libadwaita::SwitchRow,
    count: &libadwaita::SpinRow,
    percent: &libadwaita::SpinRow,
    callbacks: &SettingsCallbacks,
) {
    if restoring() {
        return;
    }
    if let Err(error) = persist_account(store, account_id, |account| {
        account.delete_guard.enabled = enabled.is_active();
        account.delete_guard.count_threshold = count.value() as i64;
        account.delete_guard.percent_threshold = percent.value() as i64;
    }) {
        save_failed(enabled, &error, {
            let (store, account_id, enabled, count, percent) = (
                store.clone(),
                account_id.to_string(),
                enabled.clone(),
                count.clone(),
                percent.clone(),
            );
            move || {
                if let Some(saved) = saved_account(&store, &account_id) {
                    enabled.set_active(saved.delete_guard.enabled);
                    count.set_value(saved.delete_guard.count_threshold as f64);
                    percent.set_value(saved.delete_guard.percent_threshold as f64);
                }
            }
        });
        return;
    }
    invoke(&callbacks.on_reconfigure);
}

fn save_network(store: &ConfigStore, impact: &libadwaita::SwitchRow, ssids: &libadwaita::EntryRow) {
    if restoring() {
        return;
    }
    let ssid_value = ssids.text().trim().to_string();
    if let Err(error) = persist_config(store, |config| {
        config.network.reduce_transfer_impact = impact.is_active();
        config.network.allowed_ssids = if ssid_value.is_empty() {
            None
        } else {
            Some(ssid_value.clone())
        };
    }) {
        save_failed(impact, &error, {
            let (store, impact, ssids) = (store.clone(), impact.clone(), ssids.clone());
            move || {
                if let Ok(saved) = store.load() {
                    impact.set_active(saved.network.reduce_transfer_impact);
                    ssids.set_text(saved.network.allowed_ssids.as_deref().unwrap_or(""));
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Add Folder dialog
// ---------------------------------------------------------------------------

fn add_folder_account_label(account: &AccountConfig) -> gtk4::Label {
    gtk4::Label::builder()
        .label(format!(
            "{}: {} ({})",
            t("Account"),
            account.login_name,
            account.server_url
        ))
        .xalign(0.0)
        .wrap(true)
        .css_classes(["dim-label"])
        .build()
}

/// A folder the Add Folder dialog is about to create (issue #327 added the
/// space, because an OpenCloud folder mirrors one space and a received share
/// is a space of its own).
struct NewFolder {
    local_root: String,
    remote_path: String,
    space_id: Option<String>,
}

/// The OpenCloud space controls of the Add Folder dialog.
///
/// The combo's model and `spaces` share one order, so the selected index maps
/// straight back to the space id the new folder must store (issue #327).
#[derive(Clone)]
struct AddFolderSpaceControls {
    combo: libadwaita::ComboRow,
    picker: RemotePicker,
    status: gtk4::Label,
    spaces: Rc<RefCell<Vec<OpenCloudSpace>>>,
}

impl AddFolderSpaceControls {
    /// The space currently selected in the combo, if any.
    fn selected_space_id(&self) -> Option<String> {
        let index = self.combo.selected();
        if index == u32::MAX {
            return None;
        }
        self.spaces
            .borrow()
            .get(index as usize)
            .map(|space| space.id.clone())
    }
}

/// Present the Add Folder dialog for an account against a config store.
///
/// This is the single construction site for the dialog opened from the main
/// window's application menu. `parent`
/// is the transient-for widget — the Settings `PreferencesWindow` or the main
/// `ApplicationWindow`. `on_folder_added` runs after a folder is committed;
/// `on_error` is invoked with the validation message (the caller usually
/// surfaces it as a toast) in addition to the dialog's own inline re-present.
///
/// The remote-folder picker is always sensitive (see `populate_remote_picker`):
/// when the lookup fails or returns nothing the user can still type a remote
/// path into the adjacent entry, which is the actual source of truth.
pub fn present_add_folder_dialog(
    store: ConfigStore,
    account_id: String,
    parent: &gtk4::Widget,
    on_folder_added: Rc<dyn Fn()>,
    on_error: Rc<dyn Fn(String)>,
    previous: Option<(String, String)>,
    error: Option<String>,
) {
    let account = store.account(&account_id).ok().flatten();
    let reopened = previous.is_some();
    let (previous_local, previous_remote) = previous.unwrap_or_default();
    let provider = account
        .as_ref()
        .map(|account| account.provider)
        .unwrap_or_default();
    let local_default = if previous_local.is_empty() {
        default_sync_root_for(provider)
            .to_string_lossy()
            .into_owned()
    } else {
        previous_local
    };

    let dialog = libadwaita::AlertDialog::new(
        Some(t("Add Folder")),
        Some(t(
            "Choose a local folder and an optional remote folder to mirror from this account.",
        )),
    );
    let entry_box = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    if let Some(account) = account.as_ref() {
        entry_box.append(&add_folder_account_label(account));
    }
    // A floor on the dialog width (issue #75): with narrow defaults the
    // entries clip the paths they display.
    entry_box.set_width_request(560);

    let local_entry = libadwaita::EntryRow::new();
    local_entry.set_title(t("Local folder"));
    // Fold the home directory for display; the handler runs the value
    // through expanduser before storing it.
    local_entry.set_text(&crate::util::paths::fold_home(&local_default));

    let choose = gtk4::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text(t("Choose a local folder to synchronize"))
        .valign(gtk4::Align::Center)
        .css_classes(["flat"])
        .build();
    let entry_for_picker = local_entry.clone();
    choose.connect_clicked(move |button| {
        choose_local_folder(button, entry_for_picker.clone(), provider);
    });
    local_entry.add_suffix(&choose);
    entry_box.append(&local_entry);

    // OpenCloud folders mirror one space, and a received share is a space of
    // its own (issue #327), so the dialog has to let the user choose it. The
    // row sits right above the remote folder it narrows (issue #333).
    let space_combo = account
        .as_ref()
        .filter(|account| account.provider == Provider::OpenCloud)
        .map(|_| {
            let combo = libadwaita::ComboRow::new();
            combo.set_title(t("Space"));
            combo.set_model(Some(&gtk4::StringList::new(&[])));
            entry_box.append(&combo);
            combo
        });

    let remote_entry = libadwaita::EntryRow::new();
    remote_entry.set_title(t("Remote folder (empty: use the local folder name)"));
    if !previous_remote.is_empty() {
        remote_entry.set_text(&previous_remote);
    }
    let configured = account
        .iter()
        .flat_map(|account| &account.folders)
        .map(|folder| (folder.remote_path.clone(), folder.space_id.clone()))
        .collect();
    let picker = RemotePicker::new(&remote_entry, configured, reopened);
    entry_box.append(&remote_entry);

    let picker_status = gtk4::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .css_classes(["caption"])
        .build();
    entry_box.append(&picker_status);

    if let Some(message) = error {
        let label = gtk4::Label::builder()
            .label(message)
            .xalign(0.0)
            .wrap(true)
            .css_classes(["error"])
            .build();
        entry_box.append(&label);
    }

    dialog.set_extra_child(Some(&entry_box));
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("add", t("Add"));
    dialog.set_response_appearance("add", libadwaita::ResponseAppearance::Suggested);

    // The OpenCloud space choices, in the same order as the combo's model:
    // the "add" handler maps the selected index back to an id.
    let space_controls = space_combo.clone().map(|combo| AddFolderSpaceControls {
        combo,
        picker: picker.clone(),
        status: picker_status.clone(),
        spaces: Rc::new(RefCell::new(Vec::new())),
    });
    if let Some(account) = account.as_ref() {
        match (account.provider, space_controls.as_ref()) {
            (Provider::OpenCloud, Some(controls)) => populate_opencloud_space_combo(
                &account_id,
                &account.server_url,
                &account.login_name,
                account,
                controls,
            ),
            _ => populate_remote_picker(
                &account_id,
                &account.server_url,
                &account.login_name,
                &picker,
                &picker_status,
            ),
        }
    }

    let store_for_response = store;
    let account_id_for_response = account_id;
    let space_controls_for_response = space_controls.clone();
    let on_folder_added_for_response = on_folder_added.clone();
    let on_error_for_response = on_error.clone();
    let parent_for_response = parent.clone();
    dialog.connect_response(None, move |_dialog, response| {
        if response != "add" {
            return;
        }
        let local_root = local_entry.text().to_string();
        let remote_text = remote_entry.text().to_string();
        let space_id = space_controls_for_response
            .as_ref()
            .and_then(|controls| controls.selected_space_id());
        let root = expanduser(&local_root);
        let outcome = if !root.is_absolute() {
            Err(ConfigError::new(t("Choose an absolute local folder.")))
        } else {
            // Before the review: starting fresh would drop the journal of the
            // folder that is already synchronizing (issue #371).
            store_for_response
                .check_local_root_free(&local_root)
                .and_then(|()| remote_path_for(&local_root, &remote_text))
                .and_then(|remote| {
                    let account = store_for_response.account(&account_id_for_response)?;
                    let folders = account.map(|account| account.folders).unwrap_or_default();
                    // The space `review_then_add_folder` falls back to.
                    let space = space_id
                        .clone()
                        .or_else(|| folders.iter().find_map(|f| f.space_id.clone()));
                    let configured: Vec<_> = folders
                        .into_iter()
                        .map(|f| (f.remote_path, f.space_id))
                        .collect();
                    check_default_remote(&remote_text, &remote, &configured, space.as_deref())
                        .map(|()| remote)
                        .map_err(ConfigError::new)
                })
        };
        match outcome {
            Ok(remote) => {
                // Issue #35: probe both sides and review the facts (merge,
                // previously synchronized folder) before committing.
                review_then_add_folder(
                    store_for_response.clone(),
                    account_id_for_response.clone(),
                    NewFolder {
                        local_root: root.to_string_lossy().into_owned(),
                        remote_path: remote,
                        space_id,
                    },
                    &parent_for_response,
                    on_folder_added_for_response.clone(),
                    on_error_for_response.clone(),
                );
            }
            Err(error) => {
                let message = error.localized();
                on_error_for_response(message.clone());
                // Re-open with the typed values and an inline error so the user
                // can correct them without losing what was entered.
                present_add_folder_dialog(
                    store_for_response.clone(),
                    account_id_for_response.clone(),
                    &parent_for_response,
                    on_folder_added_for_response.clone(),
                    on_error_for_response.clone(),
                    Some((local_root, remote_text)),
                    Some(message),
                );
            }
        }
    });

    dialog.present(Some(parent));
}

/// Probe the folder pair and run the blocking first-sync review (issue #35)
/// before committing a new folder added through the Add Folder dialog.
///
/// The probe mirrors the wizard's: remote emptiness over a shallow WebDAV
/// PROPFIND (or the OpenCloud space probe on the space the dialog selected,
/// falling back to the space of the account's existing folders when the
/// dialog carried none). With an unknown remote state or missing credentials
/// only an empty local folder is added without asking.
fn review_then_add_folder(
    store: ConfigStore,
    account_id: String,
    folder: NewFolder,
    parent: &gtk4::Widget,
    on_folder_added: Rc<dyn Fn()>,
    on_error: Rc<dyn Fn(String)>,
) {
    let Some(account) = store.account(&account_id).ok().flatten() else {
        return;
    };
    let server = account.server_url.clone();
    let login = account.login_name.clone();
    let provider = account.provider;
    let NewFolder {
        local_root,
        remote_path,
        space_id,
    } = folder;
    // The dialog chooses the space for OpenCloud accounts (the personal
    // space, a project space or a received share). Older call paths keep
    // reusing the space already configured for the account.
    let space_id = if provider == Provider::OpenCloud {
        space_id.or_else(|| account.folders.iter().find_map(|f| f.space_id.clone()))
    } else {
        None
    };
    let remote_for_probe = remote_path.clone();
    let account_id_for_probe = account_id.clone();
    // Issue #36: the probe also estimates the remote size.
    let space_id_for_probe = space_id.clone();
    let probe = gio::spawn_blocking(move || -> Option<(bool, Option<u64>)> {
        let password = CredentialsStore::get_for_account(&account_id_for_probe, &server, &login)
            .ok()
            .flatten()?;
        let api = NextcloudApi::new();
        match provider {
            Provider::OpenCloud => {
                let space = space_id_for_probe?;
                let size = api
                    .opencloud_space_size(&server, &login, &password, &space, &remote_for_probe)
                    .ok()
                    .flatten();
                api.probe_opencloud_space(&server, &login, &password, &space, &remote_for_probe)
                    .ok()
                    .map(|has_children| (has_children, size))
            }
            Provider::Nextcloud => {
                let size = api
                    .remote_size(&server, &login, &password, &remote_for_probe)
                    .ok()
                    .flatten();
                api.probe_remote(&server, &login, &password, &remote_for_probe)
                    .ok()
                    .map(|has_children| (has_children, size))
            }
        }
    });

    // Issue #36: the confirmation threshold lives in the general settings.
    let threshold_bytes = size_threshold_bytes(&store);
    let local_root_for_facts = local_root.clone();
    let parent = parent.clone();
    let store_for_commit = store.clone();
    let account_id_for_commit = account_id.clone();
    let on_folder_added_for_commit = on_folder_added.clone();
    glib::spawn_future_local(async move {
        let (remote_empty, remote_size): (Option<bool>, Option<u64>) = match probe.await {
            Ok(Some((has_children, size))) => (Some(!has_children), size),
            Ok(None) | Err(_) => (None, None),
        };
        let facts = FirstSyncFacts {
            local_empty: local_folder_is_empty(&local_root_for_facts),
            remote_empty,
            remote_size,
            journal_names: stale_artifact_names(&expanduser(&local_root_for_facts)),
        };
        // Issue #36: remember that this folder's size was explicitly
        // accepted so the prompt is not repeated for it.
        let oversized = crate::core::sync_safety::first_sync_warnings(&facts, threshold_bytes)
            .contains(&crate::core::sync_safety::FirstSyncWarning::Oversized);
        let commit = {
            let store = store_for_commit.clone();
            let account_id = account_id_for_commit.clone();
            let local_root = local_root_for_facts.clone();
            let remote_path = remote_path.clone();
            let space_id = space_id.clone();
            let on_folder_added = on_folder_added_for_commit.clone();
            let on_error = on_error.clone();
            let parent = parent.clone();
            Rc::new(move |fresh: crate::ui::safety_review::FreshStart| {
                crate::ui::safety_review::apply_fresh_start(&local_root, fresh);
                match store.add_folder(
                    &account_id,
                    &FolderConfig {
                        id: String::new(),
                        local_root: local_root.clone(),
                        remote_path: remote_path.clone(),
                        space_id: space_id.clone(),
                        size_confirmed: oversized,
                    },
                ) {
                    Ok(_) => on_folder_added(),
                    Err(error) => {
                        let message = error.localized();
                        on_error(message.clone());
                        present_add_folder_dialog(
                            store.clone(),
                            account_id.clone(),
                            &parent,
                            on_folder_added.clone(),
                            on_error.clone(),
                            Some((local_root.clone(), remote_path.clone())),
                            Some(message),
                        );
                    }
                }
            })
        };
        if review_required(&facts, threshold_bytes) {
            crate::ui::safety_review::present_first_sync_review(
                &parent,
                crate::ui::safety_review::FirstSyncReview {
                    title: t("Add Folder"),
                    base_body: t("Start synchronizing this folder now?"),
                    facts: &facts,
                    threshold_bytes,
                    size_target: &local_root_for_facts,
                    cancel_label: t("Cancel"),
                },
                commit,
                Rc::new(|| {}),
            );
        } else {
            commit(crate::ui::safety_review::FreshStart::No);
        }
    });
}

/// The folder-size confirmation threshold in bytes; `0` (disabled) and a
/// missing configuration map to `None` (issue #36).
fn size_threshold_bytes(store: &ConfigStore) -> Option<u64> {
    let megabytes = store
        .load()
        .map(|config| config.general.size_confirm_threshold_mb)
        .unwrap_or(500);
    if megabytes <= 0 {
        return None;
    }
    Some(megabytes as u64 * 1024 * 1024)
}

/// Present a folder chooser and write the selection into the entry row.
fn choose_local_folder(button: &gtk4::Button, entry: libadwaita::EntryRow, provider: Provider) {
    let title = match provider {
        Provider::OpenCloud => t("Choose OpenCloud Folder"),
        Provider::Nextcloud => t("Choose NextCloud Folder"),
    };
    crate::ui::file_chooser::choose_folder(button, entry, title);
}

/// Outcome of resolving the remote-folder list for the Add Folder picker.
///
/// Every error path maps to one of these variants so the UI can surface a
/// short, translated hint instead of silently graying out the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteFolderLookup {
    /// Folders resolved successfully (possibly empty).
    Ok(Vec<String>),
    /// No usable credential was found in the keyring.
    NoCredentials,
    /// The server rejected the stored credentials.
    AuthFailed,
    /// The folder list could not be retrieved (network or HTTP).
    Network,
    /// The server answered, but the listing was refused: broken or too large.
    Unreadable,
    /// The server certificate was refused.
    Certificate,
}

/// Map the resolved keyring credential and the remote-folder fetch into a
/// single picker outcome.
///
/// Pure on purpose: the blocking I/O (Secret Service lookup + WebDAV PROPFIND)
/// happens in the caller, which feeds the already-resolved results here. This
/// keeps the three error paths unit-testable without a keyring or a live
/// server. `None` covers both "no item stored" and "the keyring itself was
/// unavailable" — in either case there is no password to authenticate with.
fn classify_remote_lookup(
    resolved: Option<(String, Result<Vec<String>, ApiError>)>,
) -> RemoteFolderLookup {
    match resolved {
        None => RemoteFolderLookup::NoCredentials,
        Some((_password, folders)) => match folders {
            Ok(list) => RemoteFolderLookup::Ok(list),
            Err(ApiError::AuthRejected) => RemoteFolderLookup::AuthFailed,
            Err(ApiError::Certificate) => RemoteFolderLookup::Certificate,
            Err(ApiError::InvalidResponse | ApiError::TooLarge) => RemoteFolderLookup::Unreadable,
            Err(_) => RemoteFolderLookup::Network,
        },
    }
}

/// Fill the Add Folder space combo for an OpenCloud account.
///
/// The choices are the account's personal space, its project spaces and the
/// shares other people sent it (named after the original folder, issue #327).
/// Selecting one re-reads that space's top-level folders for the remote
/// picker, so a received share is offered by its own name instead of the
/// aggregate `Shares` node of the Nextcloud tree.
fn populate_opencloud_space_combo(
    account_id: &str,
    server: &str,
    username: &str,
    account: &AccountConfig,
    controls: &AddFolderSpaceControls,
) {
    let account_id = account_id.to_string();
    let server = server.to_string();
    let username = username.to_string();
    let configured = account
        .folders
        .iter()
        .find_map(|folder| folder.space_id.clone());
    let account_id_for_lookup = account_id.clone();
    let server_for_lookup = server.clone();
    let username_for_lookup = username.clone();
    let handle = gio::spawn_blocking(move || -> Result<Vec<OpenCloudSpace>, Option<ApiError>> {
        let password = CredentialsStore::get_for_account(
            &account_id_for_lookup,
            &server_for_lookup,
            &username_for_lookup,
        )
        .ok()
        .flatten()
        .ok_or(None)?;
        NextcloudApi::new()
            .list_opencloud_spaces(&server_for_lookup, &username_for_lookup, &password)
            .map_err(Some)
    });
    let controls = controls.clone();
    glib::spawn_future_local(async move {
        let AddFolderSpaceControls {
            combo,
            picker: _,
            status,
            spaces: spaces_for_fill,
        } = controls.clone();
        let list = match handle.await.unwrap_or(Err(None)) {
            Ok(list) => list,
            Err(error) => {
                let generic = t("Could not list the spaces.");
                status.set_text(&listing_failure(error.as_ref(), generic));
                return;
            }
        };
        let model = gtk4::StringList::new(&[]);
        for space in &list {
            model.append(&crate::ui::opencloud_space_choice_label(space));
        }
        let index = default_opencloud_space_index(&list, configured.as_deref());
        *spaces_for_fill.borrow_mut() = list;
        combo.set_model(Some(&model));
        let controls_for_change = controls.clone();
        let spaces_for_change = spaces_for_fill.clone();
        let account_id_for_change = account_id.clone();
        let server_for_change = server.clone();
        let username_for_change = username.clone();
        combo.connect_selected_notify(move |combo| {
            let space_id = spaces_for_change
                .borrow()
                .get(combo.selected() as usize)
                .map(|space| space.id.clone());
            populate_opencloud_remote_picker(
                &account_id_for_change,
                &server_for_change,
                &username_for_change,
                space_id,
                &controls_for_change,
            );
        });
        let current = combo.selected();
        combo.set_selected(index as u32);
        if current == index as u32 {
            // `set_model` kept the selection: no notify arrives, so fetch the
            // folders of the chosen space here.
            let space_id = spaces_for_fill
                .borrow()
                .get(index)
                .map(|space| space.id.clone());
            populate_opencloud_remote_picker(&account_id, &server, &username, space_id, &controls);
        }
    });
}

/// Fill the remote picker with the top-level folders of one OpenCloud space.
///
/// Runs the keyring lookup and the PROPFIND off the UI thread and replaces
/// the picker's model back on the main loop. A missing space or a failed
/// lookup leaves the model empty and explains itself in the caption; the
/// adjacent entry stays the source of truth.
fn populate_opencloud_remote_picker(
    account_id: &str,
    server: &str,
    username: &str,
    space_id: Option<String>,
    controls: &AddFolderSpaceControls,
) {
    let account_id = account_id.to_string();
    let server = server.to_string();
    let username = username.to_string();
    let picker = controls.picker.clone();
    let status = controls.status.clone();
    let space_for_marks = space_id.clone();
    let handle = gio::spawn_blocking(move || -> Result<Vec<String>, Option<ApiError>> {
        let space = space_id.ok_or(None)?;
        let password = CredentialsStore::get_for_account(&account_id, &server, &username)
            .ok()
            .flatten()
            .ok_or(None)?;
        NextcloudApi::new()
            .list_opencloud_space_folders(&server, &username, &password, &space)
            .map_err(Some)
    });
    glib::spawn_future_local(async move {
        match handle.await.unwrap_or(Err(None)) {
            Ok(folders) => {
                let message = picker.fill(&folders, space_for_marks.as_deref());
                picker.report(&status, message);
            }
            Err(error) => {
                picker.fill(&[], space_for_marks.as_deref());
                let generic = t("Could not list the remote folders.");
                picker.report(&status, &listing_failure(error.as_ref(), generic));
            }
        }
    });
}

/// Fill the remote picker with folders that already exist on the server, and
/// report why when that is not possible.
///
/// The keyring lookup and the PROPFIND run off the UI thread (blocking Secret
/// Service + network); the model and the status label are updated back on the
/// main loop. The picker itself is left always-sensitive by the caller: an
/// empty list is harmless because the adjacent remote EntryRow is the source
/// of truth.
fn populate_remote_picker(
    account_id: &str,
    server: &str,
    username: &str,
    picker: &RemotePicker,
    status: &gtk4::Label,
) {
    let account_id = account_id.to_string();
    let server = server.to_string();
    let username = username.to_string();
    let picker = picker.clone();
    let status = status.clone();
    let handle = gio::spawn_blocking(move || -> RemoteFolderLookup {
        let server_for_lookup = server.clone();
        let username_for_lookup = username.clone();
        let password = match CredentialsStore::get_for_account(
            &account_id,
            &server_for_lookup,
            &username_for_lookup,
        ) {
            Ok(Some(password)) => Some(password),
            Ok(None) => None,
            Err(_) => None,
        };
        let Some(password) = password else {
            return classify_remote_lookup(None);
        };
        let folders = NextcloudApi::new().list_remote_folders(&server, &username, &password);
        classify_remote_lookup(Some((password, folders)))
    });
    glib::spawn_future_local(async move {
        let Ok(outcome) = handle.await else {
            return;
        };
        match outcome {
            RemoteFolderLookup::Ok(folders) => {
                // An empty list is fine: the user can still type a remote path.
                let message = picker.fill(&folders, None);
                picker.report(&status, message);
            }
            RemoteFolderLookup::NoCredentials => {
                picker.report(&status, t("No saved credentials for this account."));
            }
            RemoteFolderLookup::AuthFailed => {
                picker.report(&status, t("Could not authenticate with the server."));
            }
            RemoteFolderLookup::Network => {
                picker.report(&status, t("Could not reach the server."));
            }
            RemoteFolderLookup::Unreadable => {
                picker.report(&status, t("Could not list the remote folders."));
            }
            RemoteFolderLookup::Certificate => {
                picker.report(&status, &ApiError::Certificate.message());
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Desktop integration switches
// ---------------------------------------------------------------------------

/// The folder the desktop integration switches target: the account's first
/// folder (the Python used the "active" folder; the rewrite has none).
/// Build the three desktop integration switches for the first folder of the
/// account, replicating `_build_desktop_integrations`: "Show in Files
/// sidebar" (Nautilus bookmark), "Show on Desktop" (shortcut) and "Use
/// special folder icon". Returns an empty list when the account has no
/// folders (the Python also hides the rows in that case).
///
/// Each switch applies its [`DesktopIntegration`] setter on toggle; a `false`
/// result (e.g. a missing icon asset) reverts the switch to the real state
/// and surfaces a toast.
/// Open the log folder in the file manager, creating it when missing.
fn open_log_folder(row: &libadwaita::ActionRow) {
    let directory = state_dir();
    if let Err(error) = std::fs::create_dir_all(&directory) {
        eprintln!("Settings: could not create log folder: {error}");
        return;
    }
    crate::ui::open::open_path(crate::ui::open::window_of(row).as_ref(), &directory);
}

// ---------------------------------------------------------------------------
// ExclusionsDialog
// ---------------------------------------------------------------------------

/// Dialog to edit the account exclusion patterns.
///
/// Mirrors `ExclusionsDialog` from `settings.py`: a list of patterns with an
/// add row, per-pattern removal and a Restore Defaults action. Every mutation
/// persists through `update_account` and invokes `on_reconfigure`.
pub struct ExclusionsDialog {
    dialog: libadwaita::Dialog,
    store: ConfigStore,
    account_id: String,
    callbacks: SettingsCallbacks,
    listbox: gtk4::ListBox,
    entry: gtk4::Entry,
    error_label: gtk4::Label,
}

impl ExclusionsDialog {
    /// Build the dialog. Call [`present`](Self::present) to show it.
    pub fn new(store: ConfigStore, account_id: String, callbacks: SettingsCallbacks) -> Self {
        let dialog = libadwaita::Dialog::new();
        dialog.set_title(t("Excluded Files"));
        dialog.set_content_width(520);
        dialog.set_content_height(580);

        let toolbar = libadwaita::ToolbarView::new();
        let header = gtk4::HeaderBar::new();
        let done = gtk4::Button::builder()
            .label(t("Done"))
            .css_classes(["suggested-action"])
            .build();
        let dialog_guard = dialog.clone();
        done.connect_clicked(move |_| {
            dialog_guard.close();
        });
        header.pack_end(&done);
        toolbar.add_top_bar(&header);

        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        content.set_margin_top(18);
        content.set_margin_bottom(18);
        content.set_margin_start(18);
        content.set_margin_end(18);
        let explanation = gtk4::Label::builder()
            .label(t("Only file names, extensions, and wildcard patterns are allowed. Folders and paths cannot be excluded."))
            .wrap(true)
            .xalign(0.0)
            .css_classes(["dim-label"])
            .build();
        content.append(&explanation);

        let listbox = gtk4::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk4::SelectionMode::None)
            .build();
        content.append(&listbox);

        let entry_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let entry = gtk4::Entry::new();
        entry.set_placeholder_text(Some(t("Example: *.swp")));
        entry.set_hexpand(true);
        entry_box.append(&entry);
        let add = gtk4::Button::builder()
            .label(t("Add Pattern"))
            .css_classes(["suggested-action"])
            .build();
        entry_box.append(&add);
        content.append(&entry_box);

        let error_label = gtk4::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["error"])
            .build();
        content.append(&error_label);

        let restore = gtk4::Button::builder()
            .label(t("Restore Defaults"))
            .tooltip_text(t(
                "Reset the exclusion patterns to the recommended defaults",
            ))
            .halign(gtk4::Align::Start)
            .build();
        content.append(&restore);

        let scroller = gtk4::ScrolledWindow::new();
        scroller.set_vexpand(true);
        scroller.set_child(Some(&content));
        toolbar.set_content(Some(&scroller));
        dialog.set_child(Some(&toolbar));

        let dialog_self = Self {
            dialog,
            store,
            account_id,
            callbacks,
            listbox,
            entry,
            error_label,
        };

        let state = dialog_self.handle();
        let entry_state = Rc::clone(&state);
        let entry_handle = dialog_self.entry.clone();
        entry_handle.connect_activate(move |_| {
            entry_state.borrow_mut().add();
        });
        let add_state = Rc::clone(&state);
        add.connect_clicked(move |_| {
            add_state.borrow_mut().add();
        });
        let restore_state = Rc::clone(&state);
        restore.connect_clicked(move |_| {
            restore_state.borrow_mut().restore();
        });

        dialog_self.refresh();
        dialog_self
    }

    /// An independent handle to the same underlying widgets, so closures can
    /// mutate the dialog without borrowing `self`.
    fn handle(&self) -> Rc<RefCell<ExclusionsDialog>> {
        Rc::new(RefCell::new(ExclusionsDialog {
            dialog: self.dialog.clone(),
            store: self.store.clone(),
            account_id: self.account_id.clone(),
            callbacks: self.callbacks.clone(),
            listbox: self.listbox.clone(),
            entry: self.entry.clone(),
            error_label: self.error_label.clone(),
        }))
    }

    /// Present the dialog as a child of `parent`.
    pub fn present(&self, parent: Option<&gtk4::Widget>) {
        self.dialog.present(parent);
    }

    fn patterns(&self) -> Vec<String> {
        match self.store.account(&self.account_id) {
            Ok(Some(account)) => account.sync.exclude_patterns.clone(),
            _ => Vec::new(),
        }
    }

    /// Save, and say in the dialog when it cannot be done.
    fn save_patterns(&self, patterns: &[String]) -> bool {
        if let Err(error) = persist_account(&self.store, &self.account_id, |account| {
            account.sync.exclude_patterns = patterns.to_vec();
        }) {
            eprintln!("Settings: could not save exclusion patterns: {error}");
            self.error_label.set_text(&error.localized());
            return false;
        }
        self.error_label.set_text("");
        invoke(&self.callbacks.on_reconfigure);
        true
    }

    fn refresh(&self) {
        self.listbox.remove_all();
        for pattern in self.patterns() {
            let row = crate::ui::plain_row(&pattern);
            let remove = gtk4::Button::builder()
                .icon_name("user-trash-symbolic")
                .valign(gtk4::Align::Center)
                .tooltip_text(t("Remove pattern"))
                .css_classes(["flat"])
                .build();
            let state = self.handle();
            let pattern = pattern.clone();
            remove.connect_clicked(move |_| {
                state.borrow_mut().remove(&pattern);
            });
            row.add_suffix(&remove);
            self.listbox.append(&row);
        }
    }

    fn add(&mut self) {
        match validate_pattern(&self.entry.text()) {
            Ok(pattern) => {
                let mut patterns = self.patterns();
                if !patterns.iter().any(|item| item == &pattern) {
                    patterns.push(pattern);
                    // The entry keeps what was typed, to try again.
                    if !self.save_patterns(&patterns) {
                        return;
                    }
                }
                self.entry.set_text("");
                self.error_label.set_text("");
                self.refresh();
            }
            Err(error) => {
                self.error_label.set_text(&error.localized());
            }
        }
    }

    fn remove(&mut self, pattern: &str) {
        let mut patterns = self.patterns();
        patterns.retain(|item| item != pattern);
        self.save_patterns(&patterns);
        self.refresh();
    }

    fn restore(&mut self) {
        let defaults = DEFAULT_PATTERNS
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        self.save_patterns(&defaults);
        self.refresh();
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// Widgets touched by the Synchronization page save handler.
#[derive(Clone)]
struct SyncWidgets {
    banner: libadwaita::Banner,
    inotify: libadwaita::SwitchRow,
    local_timer: libadwaita::SwitchRow,
    local_minutes: libadwaita::SpinRow,
    push: libadwaita::SwitchRow,
    remote_timer: libadwaita::SwitchRow,
    remote_minutes: libadwaita::SpinRow,
    exclusions_enabled: libadwaita::SwitchRow,
    retries: libadwaita::SpinRow,
}

/// Build an integer `SpinRow` (mirrors the Python `_spin_row`).
fn spin_row(title: &str, lower: f64, upper: f64, value: f64) -> libadwaita::SpinRow {
    let row = libadwaita::SpinRow::with_range(lower, upper, 1.0);
    row.set_title(title);
    row.set_value(value);
    row
}

/// Light proxy validation (scheme + non-empty authority, no userinfo).
fn valid_proxy_url(value: &str) -> bool {
    let value = value.trim();
    let Some(rest) = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))
    else {
        return false;
    };
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !netloc.is_empty() && !netloc.contains('@')
}

/// The typed "remove" confirmation matches case-insensitively, like Python.
fn typed_confirmation_matches(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("remove")
}

/// The explanation of the sign-in-again dialog. An OpenCloud account signs in
/// with an App Token, which always expires (issue #395).
fn sign_in_again_body(provider: Provider) -> String {
    let body = t("Re-enter the credentials for this account. The previous password is replaced.");
    match provider {
        Provider::OpenCloud => format!("{body} {}", t("The App Token may have expired.")),
        Provider::Nextcloud => body.to_string(),
    }
}

/// The user name as "Sign in again" shows it: to be read, not changed.
fn sign_in_username_row(login_name: &str) -> libadwaita::EntryRow {
    let row = libadwaita::EntryRow::builder()
        .title(t("Username"))
        .editable(false)
        .build();
    row.set_text(login_name);
    row
}

/// What "Sign in again" makes of the server's answer: only a confirmed
/// sign-in goes on to the keyring. The error is the message to show.
fn confirmed_sign_in(result: Result<bool, ApiError>) -> Result<(), String> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(t("This user name now belongs to another user of the server. Nothing was saved. Remove the account and add it again, with another local folder if it is another person.").to_string()),
        Err(ApiError::AuthRejected) => {
            Err(t("Could not authenticate with the server.").to_string())
        }
        Err(other) => Err(other.message()),
    }
}

/// Save on a thread of its own, as a sync run reads the keyring: the call may
/// wait on a prompt or never return (issue #517). A save that succeeds after
/// `limit` still changed the keyring, so `late` runs then.
async fn save_password(
    save: SavePassword,
    account_id: String,
    password: String,
    limit: Duration,
    late: impl FnOnce() + 'static,
) -> Result<(), String> {
    let (sender, saved) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let result = save(&account_id, &password).map_err(|error| error.to_string());
        let _ = sender.send_blocking(result);
    });
    let failed = |why: &str| format!("{} {why}", t("Could not save credentials."));
    match glib::future_with_timeout(limit, saved.recv()).await {
        Ok(Ok(result)) => result.map_err(|why| failed(&why)),
        Ok(Err(_)) => Err(failed("the keyring call panicked")),
        Err(_) => {
            glib::spawn_future_local(async move {
                if let Ok(Ok(())) = saved.recv().await {
                    late();
                }
            });
            Err(failed(t("The keyring did not answer in time.")))
        }
    }
}

/// Re-enter the credentials for an account without removing it. The dialog
/// validates against the server, then stores the new password in the keyring.
/// The user name stays: the account is identified by it (issue #396). Stays
/// open with an inline error on failure so the user can retry without losing
/// what they typed.
fn present_sign_in_again_dialog(
    account_id: &str,
    account: &AccountConfig,
    host: &SettingsHost,
    callbacks: &SettingsCallbacks,
) {
    let save = std::sync::Arc::new(CredentialsStore::set);
    sign_in_again_dialog(account_id, account, host, callbacks, save, LOOKUP_LIMIT);
}

fn sign_in_again_dialog(
    account_id: &str,
    account: &AccountConfig,
    host: &SettingsHost,
    callbacks: &SettingsCallbacks,
    save: SavePassword,
    limit: Duration,
) {
    let dialog = libadwaita::AlertDialog::new(
        Some(t("Sign in again")),
        Some(&sign_in_again_body(account.provider)),
    );
    let entry_box = gtk4::Box::new(gtk4::Orientation::Vertical, 12);

    let username = sign_in_username_row(&account.login_name);

    let password = libadwaita::PasswordEntryRow::new();
    password.set_title(t("Password"));

    let status = gtk4::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .css_classes(["caption"])
        .build();

    entry_box.append(&username);
    entry_box.append(
        &gtk4::Label::builder()
            .label(t("To use another user name, add it as a new account."))
            .xalign(0.0)
            .wrap(true)
            .css_classes(["caption", "dim-label"])
            .build(),
    );
    entry_box.append(&password);
    entry_box.append(&status);
    dialog.set_extra_child(Some(&entry_box));

    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("signin", t("Sign In"));
    dialog.set_response_appearance("signin", libadwaita::ResponseAppearance::Suggested);
    dialog.set_can_close(false);
    let closed = Rc::new(Cell::new(false));
    {
        let closed = closed.clone();
        dialog.connect_closed(move |_| closed.set(true));
    }

    let account_id = account_id.to_string();
    let account_w = account.clone();
    let password_w = password.clone();
    let status_w = status.clone();
    let parent_w = host.clone();
    let callbacks_w = callbacks.clone();
    dialog.connect_response(None, move |dialog, response| {
        if response == "cancel" {
            closed.set(true);
            dialog.force_close();
            return;
        }
        if response != "signin" || !dialog.is_response_enabled("signin") {
            return;
        }
        let pass = password_w.text().to_string();
        if pass.is_empty() {
            status_w.set_text(t("Username and password are required."));
            return;
        }
        status_w.set_text(t("Checking credentials…"));
        // One check and one save at a time.
        dialog.set_response_enabled("signin", false);

        let account_c = account_w.clone();
        let pass_c = pass.clone();
        let handle =
            gio::spawn_blocking(move || NextcloudApi::new().sign_in_again(&account_c, &pass_c));

        let account_id = account_id.clone();
        let pass_save = pass.clone();
        let (save, closed) = (save.clone(), closed.clone());
        let status_w2 = status_w.clone();
        let parent_w2 = parent_w.clone();
        let dialog_w = dialog.clone();
        // The response handler is `Fn` (the user may retry), so clone the
        // callback out of the shared struct for each async run.
        let on_credentials_renewed = callbacks_w.on_credentials_renewed.clone();
        glib::spawn_future_local(async move {
            let answer = handle.await;
            // Cancelled during the check: nothing was asked of the keyring.
            if closed.get() {
                return;
            }
            let signed_in = {
                let (closed, dialog) = (closed.clone(), dialog_w.clone());
                move || {
                    // Issue #72: the renewed credentials lift the
                    // credential-rejection gate and reconcile right away.
                    invoke(&on_credentials_renewed);
                    let toast = libadwaita::Toast::new(t("Signed in."));
                    parent_w2.add_toast(toast);
                    if !closed.get() {
                        dialog.force_close();
                    }
                }
            };
            let saved = match answer.map(confirmed_sign_in) {
                Ok(Ok(())) => {
                    let late = signed_in.clone();
                    save_password(save, account_id, pass_save, limit, late).await
                }
                Ok(Err(message)) => Err(message),
                Err(_) => Err(t("Could not verify the credentials.").to_string()),
            };
            match saved {
                Ok(()) => signed_in(),
                Err(message) if closed.get() => eprintln!("Settings: {message}"),
                Err(message) => {
                    status_w2.set_text(&message);
                    dialog_w.set_response_enabled("signin", true);
                }
            }
        });
    });

    dialog.present(Some(host.parent()));
}

/// The two-step Remove account flow (issue #35).
fn present_remove_account(login_name: &str, host: &SettingsHost, callbacks: &SettingsCallbacks) {
    let dialog = libadwaita::AlertDialog::new(
        Some(t("Remove Nextcloud Account?")),
        Some(t("No files are deleted: neither the local synchronized folders nor anything on the server. Only this app forgets the account, its credentials and its sync configuration.")),
    );
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("remove", t("Continue"));
    dialog.set_response_appearance("remove", libadwaita::ResponseAppearance::Destructive);

    let login_name = login_name.to_string();
    let host_for_response = host.clone();
    let callbacks_for_response = callbacks.clone();
    dialog.connect_response(None, move |_dialog, response| {
        if response == "remove" {
            present_remove_account_step_two(
                &login_name,
                &host_for_response,
                &callbacks_for_response,
            );
        }
    });
    dialog.present(Some(host.parent()));
}

/// Second step: the user must type “remove” to proceed.
fn present_remove_account_step_two(
    login_name: &str,
    host: &SettingsHost,
    callbacks: &SettingsCallbacks,
) {
    let dialog = libadwaita::AlertDialog::new(
        Some(&t("Remove {name}?").replace("{name}", login_name)),
        Some(t("Type “remove” to confirm. This cannot be undone and stops synchronization immediately. No files are deleted, locally or on the server; the account is simply forgotten in this app.")),
    );
    let entry = gtk4::Entry::new();
    let entry_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    entry_box.append(&entry);
    dialog.set_extra_child(Some(&entry_box));
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("remove", t("Remove account"));
    dialog.set_response_appearance("remove", libadwaita::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));

    let host_for_response = host.clone();
    let callbacks_for_response = callbacks.clone();
    dialog.connect_response(None, move |_dialog, response| {
        if response != "remove" {
            return;
        }
        if !typed_confirmation_matches(&entry.text()) {
            let toast = libadwaita::Toast::new(t("Type “remove” to confirm account removal."));
            host_for_response.add_toast(toast);
            return;
        }
        invoke(&callbacks_for_response.on_remove_account);
    });
    dialog.present(Some(host.parent()));
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Export the full configuration to a user-chosen JSON file (issue #47).
fn export_configuration(row: &libadwaita::ActionRow, store: &ConfigStore) {
    let dialog = gtk4::FileDialog::new();
    dialog.set_title(t("Export configuration"));
    dialog.set_initial_name(Some("nextsync-config.json"));
    let overlay = overlay_of(row);
    let config = match store.load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Settings: export could not read the configuration: {error}");
            show_failure(overlay.as_ref(), &error.localized());
            return;
        }
    };
    let chooser = crate::ui::file_chooser::OpenChooser::from(row);
    dialog.save(
        chooser.parent().as_ref(),
        None::<&gio::Cancellable>,
        move |result| {
            let _open = chooser;
            let Ok(file) = result else {
                // A dismissed dialog is a plain cancel, not a failure.
                return;
            };
            if let Err(message) = write_export(&file.path().unwrap_or_default(), &config) {
                eprintln!("Settings: {message}");
                show_failure(overlay.as_ref(), &message);
            }
        },
    );
}

/// Write the exported file. The error is the message to show.
fn write_export(path: &Path, config: &Config) -> Result<(), String> {
    serde_json::to_string_pretty(config)
        .map_err(std::io::Error::other)
        .and_then(|body| std::fs::write(path, body))
        .map_err(|error| {
            t("Could not export the configuration: {error}").replacen(
                "{error}",
                &error.to_string(),
                1,
            )
        })
}

/// Import a configuration backup (issue #47). Nothing changes until the file
/// has been validated and the user has confirmed (issue #398).
fn import_configuration(
    row: &libadwaita::ActionRow,
    store: &ConfigStore,
    callbacks: &SettingsCallbacks,
) {
    let dialog = gtk4::FileDialog::new();
    dialog.set_title(t("Import configuration"));
    let store = store.clone();
    let callbacks = callbacks.clone();
    // The window, because the row may be gone when the file is chosen.
    let parent = row.root().map(|root| root.upcast::<gtk4::Widget>());
    let chooser = crate::ui::file_chooser::OpenChooser::from(row);
    dialog.open(
        chooser.parent().as_ref(),
        None::<&gio::Cancellable>,
        move |result| {
            let _open = chooser;
            let Ok(file) = result else {
                return;
            };
            let dialog = match read_export(&file.path().unwrap_or_default()) {
                Ok(config) => import_confirmation(&store, config, &callbacks, parent.clone()),
                Err(error) => import_failure(&error),
            };
            dialog.present(parent.as_ref());
        },
    );
}

/// The configuration in the file the user chose.
fn read_export(path: &Path) -> Result<Config, ConfigError> {
    let content = std::fs::read(path).map_err(|error| ConfigError::new(error.to_string()))?;
    parse_export(&content)
}

/// Ask before replacing the configuration. `parent` is for the error dialog,
/// should the import fail.
fn import_confirmation(
    store: &ConfigStore,
    config: Config,
    callbacks: &SettingsCallbacks,
    parent: Option<gtk4::Widget>,
) -> libadwaita::AlertDialog {
    let mut body = t("Your accounts, folders and preferences will be replaced by those in the file. The current configuration will be saved as {file}.")
        .replacen("{file}", &store.backup_path().to_string_lossy(), 1);
    // Settings that do not load have no account to name.
    let removed: Vec<String> = store
        .load()
        .unwrap_or_default()
        .accounts
        .iter()
        .filter(|old| !config.accounts.iter().any(|new| new.id == old.id))
        .map(|account| format!("{} ({})", account.login_name, account.server_url))
        .collect();
    if !removed.is_empty() {
        body.push_str("\n\n");
        body.push_str(&t("These accounts will be removed: {accounts}").replacen(
            "{accounts}",
            &removed.join(", "),
            1,
        ));
    }
    body.push_str("\n\n");
    body.push_str(t("Importing does not delete any file."));
    let dialog =
        libadwaita::AlertDialog::new(Some(t("Replace the current configuration?")), Some(&body));
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("replace", t("Replace"));
    dialog.set_response_appearance("replace", libadwaita::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let store = store.clone();
    let callbacks = callbacks.clone();
    dialog.connect_response(None, move |_dialog, response| {
        if response != "replace" {
            return;
        }
        match store.import(&config) {
            Ok(()) => invoke(&callbacks.on_imported),
            Err(error) => import_failure(&error).present(parent.as_ref()),
        }
    });
    dialog
}

fn import_failure(error: &ConfigError) -> libadwaita::AlertDialog {
    let dialog = libadwaita::AlertDialog::new(
        Some(t("Could not import the configuration")),
        Some(&error.localized()),
    );
    dialog.add_response("ok", t("OK"));
    dialog
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::i18n::{reset_locale, set_locale, Locale};
    use tempfile::tempdir;

    fn sample_account() -> AccountConfig {
        AccountConfig {
            server_url: "https://cloud.example.com".to_string(),
            login_name: "alice".to_string(),
            authentication_type: "manual".to_string(),
            folders: vec![FolderConfig {
                id: "folder-1".to_string(),
                local_root: "/tmp/nsync-sample".to_string(),
                remote_path: "/docs".to_string(),
                space_id: None,
                size_confirmed: false,
            }],
            ..AccountConfig::default()
        }
    }

    #[test]
    fn space_choices_mark_received_shares() {
        set_locale(Locale::English);
        let share = OpenCloudSpace {
            id: "share-1".to_owned(),
            display_name: Some("2026".to_owned()),
            kind: crate::nextcloud::api::OpenCloudSpaceKind::Share,
        };
        let personal = OpenCloudSpace {
            id: "personal-1".to_owned(),
            display_name: Some("Ana Xu".to_owned()),
            kind: crate::nextcloud::api::OpenCloudSpaceKind::Personal,
        };
        assert_eq!(
            crate::ui::opencloud_space_choice_label(&share),
            "2026 (shared)"
        );
        assert_eq!(crate::ui::opencloud_space_choice_label(&personal), "Ana Xu");
        set_locale(Locale::Spanish);
        assert_eq!(
            crate::ui::opencloud_space_choice_label(&share),
            "2026 (compartida)"
        );
        reset_locale();
    }

    #[test]
    fn add_folder_space_controls_map_the_selected_index_to_a_space_id() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let combo = libadwaita::ComboRow::new();
            let model = gtk4::StringList::new(&["alice", "publico"]);
            combo.set_model(Some(&model));
            let controls = AddFolderSpaceControls {
                combo: combo.clone(),
                picker: RemotePicker::new(&libadwaita::EntryRow::new(), Vec::new(), false),
                status: gtk4::Label::new(None),
                spaces: Rc::new(RefCell::new(vec![
                    OpenCloudSpace {
                        id: "personal-1".to_owned(),
                        display_name: Some("alice".to_owned()),
                        kind: crate::nextcloud::api::OpenCloudSpaceKind::Personal,
                    },
                    OpenCloudSpace {
                        id: "share-1".to_owned(),
                        display_name: Some("publico".to_owned()),
                        kind: crate::nextcloud::api::OpenCloudSpaceKind::Share,
                    },
                ])),
            };
            combo.set_selected(1);
            assert_eq!(controls.selected_space_id().as_deref(), Some("share-1"));
            combo.set_selected(0);
            assert_eq!(controls.selected_space_id().as_deref(), Some("personal-1"));
        });
    }

    // ---- pure helpers ------------------------------------------------------

    #[test]
    fn add_folder_dialog_identifies_the_destination_account() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let account = AccountConfig {
                server_url: "https://cloud-b.example.com".to_string(),
                login_name: "bob".to_string(),
                ..AccountConfig::default()
            };
            let label = add_folder_account_label(&account);
            assert_eq!(
                label.text().as_str(),
                "Account: bob (https://cloud-b.example.com)"
            );
            reset_locale();
        });
    }

    #[test]
    fn add_folder_dialog_proposes_a_remote_folder_that_is_not_synced() {
        use crate::ui::test_helpers::{dav_server, entry_row, label_texts, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let server = dav_server(&["Docs", "Photos"]);
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let mut account = sample_account();
            account.server_url = server.clone();
            account.id = crate::storage::config::account_id(&server, "alice");
            account.folders[0].local_root = dir.path().join("docs").display().to_string();
            account.folders[0].remote_path = "/Docs".to_string();
            let id = store.add_account(&account).unwrap();
            crate::nextcloud::credentials::seed_cache_for_tests(&id, "secret");

            let window = libadwaita::Window::new();
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            present_add_folder_dialog(
                store,
                id,
                window.upcast_ref::<gtk4::Widget>(),
                Rc::new(|| {}),
                Rc::new(|_| {}),
                None,
                None,
            );
            let root = window.upcast_ref::<gtk4::Widget>();
            let remote = entry_row(root, "Remote folder");
            pump_until(|| !remote.text().is_empty());

            assert_eq!(remote.text(), "Photos");
            assert!(label_texts(root).contains(&"Already synced".to_string()));
            window.destroy();
            reset_locale();
        });
    }

    #[test]
    fn only_opencloud_is_told_the_app_token_may_have_expired() {
        set_locale(Locale::English);
        assert!(sign_in_again_body(Provider::OpenCloud).ends_with("App Token may have expired."));
        assert!(!sign_in_again_body(Provider::Nextcloud).contains("App Token"));
        reset_locale();
    }

    /// Open Add Folder for an account on a fake server listing `Docs` and
    /// `Photos`, wait for the list, and return the window and the remote entry.
    fn open_add_folder(
        provider: Provider,
        configured: &[(&str, Option<&str>)],
        previous: Option<(String, String)>,
    ) -> (libadwaita::Window, libadwaita::EntryRow) {
        use crate::ui::test_helpers::{dav_server, entry_row, label_texts, pump_until};
        libadwaita::init().unwrap();
        set_locale(Locale::English);
        let server = dav_server(&["Docs", "Photos"]);
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let mut account = sample_account();
        account.provider = provider;
        account.server_url = server.clone();
        account.id = crate::storage::config::account_id(&server, "alice");
        account.folders = configured
            .iter()
            .enumerate()
            .map(|(index, (remote, space))| FolderConfig {
                id: String::new(),
                local_root: dir.path().join(index.to_string()).display().to_string(),
                remote_path: remote.to_string(),
                space_id: space.map(str::to_string),
                size_confirmed: false,
            })
            .collect();
        let id = store.add_account(&account).unwrap();
        crate::nextcloud::credentials::seed_cache_for_tests(&id, "secret");
        let window = libadwaita::Window::new();
        present_add_folder_dialog(
            store,
            id,
            window.upcast_ref::<gtk4::Widget>(),
            Rc::new(|| {}),
            Rc::new(|_| {}),
            previous,
            None,
        );
        let root = window.clone().upcast::<gtk4::Widget>();
        let remote = entry_row(&root, "Remote folder");
        pump_until(|| label_texts(&root).contains(&"Photos".to_string()));
        reset_locale();
        (window, remote)
    }

    #[test]
    fn reopened_add_folder_dialog_keeps_the_typed_remote_folder() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            let previous = Some(("/tmp/nsync-reopen".to_string(), "mine".to_string()));
            let (window, remote) = open_add_folder(Provider::Nextcloud, &[], previous);
            assert_eq!(remote.text(), "mine");
            window.destroy();
        });
    }

    #[test]
    fn add_folder_dialog_marks_only_the_chosen_opencloud_space() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            // The dialog starts on the space of the first folder, "one".
            let configured = [("/Other", Some("one")), ("/Docs", Some("two"))];
            let (window, remote) = open_add_folder(Provider::OpenCloud, &configured, None);
            assert_eq!(remote.text(), "Docs");
            window.destroy();
        });
    }

    #[test]
    fn opencloud_sign_in_again_dialog_says_the_token_may_have_expired() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let window = libadwaita::Window::new();
            let host = SettingsHost::new(&window, &libadwaita::ToastOverlay::new());
            let mut account = sample_account();
            account.provider = Provider::OpenCloud;
            present_sign_in_again_dialog("id", &account, &host, &SettingsCallbacks::default());
            let body = crate::ui::test_helpers::descendants(window.upcast_ref())
                .into_iter()
                .find_map(|widget| widget.downcast::<libadwaita::AlertDialog>().ok())
                .expect("no dialog")
                .body();
            assert!(body.ends_with("App Token may have expired."), "{body}");
            window.destroy();
            reset_locale();
        });
    }

    #[test]
    fn refused_listing_is_said_in_the_add_folder_dialog() {
        assert_eq!(
            classify_remote_lookup(Some(("pw".to_string(), Err(ApiError::TooLarge)))),
            RemoteFolderLookup::Unreadable
        );
        // A folder named "<" leaves the server's XML broken.
        let server = crate::ui::test_helpers::dav_server(&["<"]);
        add_folder_dialog_says(
            server,
            Provider::Nextcloud,
            "Could not list the remote folders.",
        );
    }

    #[test]
    fn refused_space_listing_is_said_in_the_add_folder_dialog() {
        let server = crate::ui::test_helpers::dav_server(&["<"]);
        add_folder_dialog_says(
            server,
            Provider::OpenCloud,
            "Could not list the remote folders.",
        );
    }

    #[test]
    fn unreachable_server_is_said_in_the_add_folder_dialog() {
        // Nothing listens on the port once the listener is dropped.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        add_folder_dialog_says(server, Provider::Nextcloud, "Could not reach the server.");
    }

    /// Issue #404: add a local folder with files to `/Docs` of an OpenCloud
    /// space that has files elsewhere. Returns the review, if it was asked.
    fn review_of_opencloud_docs(docs: (u16, String)) -> Option<String> {
        use crate::ui::test_helpers::{file_entry, http_server, multistatus, pump_until};
        let (server, _requests) =
            http_server(
                move |request| match request.split(' ').nth(1).unwrap_or_default() {
                    "/remote.php/dav/spaces/one/Docs/" => docs.clone(),
                    "/remote.php/dav/spaces/one/" => (207, multistatus(&file_entry("/other", 1))),
                    _ => (200, r#"{"quota":{"used":900000000}}"#.to_string()),
                },
            );
        let dir = tempdir().unwrap();
        let local = dir.path().join("docs");
        std::fs::create_dir(&local).unwrap();
        std::fs::write(local.join("notes.txt"), "x").unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let mut account = sample_account();
        account.provider = Provider::OpenCloud;
        account.folders.clear();
        account.server_url = server.clone();
        account.id = crate::storage::config::account_id(&server, "alice");
        let id = store.add_account(&account).unwrap();
        crate::nextcloud::credentials::seed_cache_for_tests(&id, "secret");
        let window = libadwaita::Window::new();
        let added = Rc::new(std::cell::Cell::new(false));
        let on_added = added.clone();
        review_then_add_folder(
            store,
            id,
            NewFolder {
                local_root: local.to_string_lossy().into_owned(),
                remote_path: "/Docs".to_string(),
                space_id: Some("one".to_string()),
            },
            window.upcast_ref(),
            Rc::new(move || on_added.set(true)),
            Rc::new(|message| panic!("{message}")),
        );
        pump_until(|| added.get() || window.visible_dialog().is_some());
        let body = window
            .visible_dialog()
            .and_downcast::<libadwaita::AlertDialog>()
            .map(|dialog| dialog.body().to_string());
        assert_ne!(added.get(), body.is_some());
        window.destroy();
        body
    }

    #[test]
    fn add_folder_checks_the_chosen_opencloud_subfolder() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let empty = crate::ui::test_helpers::multistatus("");
            assert_eq!(review_of_opencloud_docs((207, empty)), None);
            let body = review_of_opencloud_docs((503, String::new())).unwrap();
            assert!(body.contains("could not be checked"), "{body}");
            reset_locale();
        });
    }

    /// Open "Add Folder" for an account on `server` and wait for `expected`.
    fn add_folder_dialog_says(server: String, provider: Provider, expected: &'static str) {
        use crate::ui::test_helpers::{label_texts, pump_until};
        crate::ui::test_helpers::gtk_smoke(move || {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let mut account = sample_account();
            account.provider = provider;
            account.folders.clear();
            account.server_url = server.clone();
            account.id = crate::storage::config::account_id(&server, "alice");
            let id = store.add_account(&account).unwrap();
            crate::nextcloud::credentials::seed_cache_for_tests(&id, "secret");
            let window = libadwaita::Window::new();
            present_add_folder_dialog(
                store,
                id,
                window.upcast_ref::<gtk4::Widget>(),
                Rc::new(|| {}),
                Rc::new(|_| {}),
                None,
                None,
            );
            let root = window.clone().upcast::<gtk4::Widget>();
            let said = || label_texts(&root).contains(&expected.into());
            pump_until(said);
            assert!(said(), "{:?}", label_texts(&root));
            window.destroy();
            reset_locale();
        });
    }

    /// Issue #513.
    #[test]
    fn a_refused_certificate_is_named_in_the_add_folder_dialog() {
        for provider in [Provider::Nextcloud, Provider::OpenCloud] {
            add_folder_dialog_says(
                crate::ui::test_helpers::self_signed_server(),
                provider,
                crate::nextcloud::api::CERTIFICATE_MESSAGE,
            );
        }
    }

    /// Press "Add" with an empty remote folder for `alice`, next to folders
    /// `alice` and `bob` (same server) already synchronize. Returns the errors
    /// said at once and alice's remote paths once she gained a folder.
    fn add_with_empty_remote(
        provider: Provider,
        alice: &[(&str, Option<&str>)],
        bob: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        use crate::ui::test_helpers::{dav_server, descendants, entry_row, pump_until};
        libadwaita::init().unwrap();
        set_locale(Locale::English);
        let server = dav_server(&["Docs"]);
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let add = |login: &str, remotes: &[(&str, Option<&str>)]| {
            let mut account = sample_account();
            account.provider = provider;
            account.login_name = login.to_string();
            account.server_url = server.clone();
            account.id = crate::storage::config::account_id(&server, login);
            account.folders = remotes
                .iter()
                .enumerate()
                .map(|(index, (remote, space))| FolderConfig {
                    id: String::new(),
                    local_root: dir
                        .path()
                        .join(format!("{login}{index}"))
                        .display()
                        .to_string(),
                    remote_path: remote.to_string(),
                    space_id: space.map(str::to_string),
                    size_confirmed: false,
                })
                .collect();
            let id = store.add_account(&account).unwrap();
            crate::nextcloud::credentials::seed_cache_for_tests(&id, "secret");
            id
        };
        let bob: Vec<_> = bob.iter().map(|remote| (*remote, None)).collect();
        add("bob", &bob);
        let id = add("alice", alice);
        let window = libadwaita::Window::new();
        let errors = Rc::new(RefCell::new(Vec::new()));
        present_add_folder_dialog(
            store.clone(),
            id.clone(),
            window.upcast_ref::<gtk4::Widget>(),
            Rc::new(|| {}),
            Rc::new({
                let errors = errors.clone();
                move |message| errors.borrow_mut().push(message)
            }),
            None,
            None,
        );
        let root = window.clone().upcast::<gtk4::Widget>();
        // Missing, it would not count as empty and "Add" would ask first.
        let local = dir.path().join("NextCloud");
        std::fs::create_dir(&local).unwrap();
        entry_row(&root, "Local folder").set_text(&local.display().to_string());
        entry_row(&root, "Remote folder").set_text("");
        descendants(&root)
            .into_iter()
            .find_map(|widget| widget.downcast::<libadwaita::AlertDialog>().ok())
            .expect("no dialog")
            .emit_by_name::<()>("response", &[&"add"]);
        let folders = || store.account(&id).unwrap().unwrap().folders;
        let said = errors.borrow().clone();
        if said.is_empty() {
            pump_until(|| folders().len() > alice.len());
        }
        let remotes = folders().into_iter().map(|f| f.remote_path).collect();
        window.destroy();
        reset_locale();
        (said, remotes)
    }

    #[test]
    fn add_folder_refuses_an_empty_remote_that_would_overlap() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            // Empty means "/NextCloud", inside the synchronized root.
            let (said, remotes) = add_with_empty_remote(Provider::Nextcloud, &[("", None)], &[]);
            assert!(said.iter().any(|m| m.contains("would overlap")), "{said:?}");
            assert_eq!(remotes, [""]);
        });
    }

    #[test]
    fn folders_of_another_account_do_not_block_an_empty_remote() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            let (said, remotes) = add_with_empty_remote(Provider::Nextcloud, &[], &[""]);
            assert!(said.is_empty(), "{said:?}");
            assert_eq!(remotes, ["/NextCloud"]);
        });
    }

    #[test]
    fn folders_of_another_space_do_not_block_an_empty_remote() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            // The dialog opens on the space of the first folder, "one". The
            // root synchronized in "two" has nothing to do with it.
            let alice = [("/Docs", Some("one")), ("", Some("two"))];
            let (said, remotes) = add_with_empty_remote(Provider::OpenCloud, &alice, &[]);
            assert!(said.is_empty(), "{said:?}");
            assert_eq!(remotes, ["/Docs", "", "/NextCloud"]);
        });
    }

    #[test]
    fn typed_confirmation_requires_literal_remove() {
        assert!(typed_confirmation_matches("remove"));
        assert!(typed_confirmation_matches(" REMOVE "));
        assert!(!typed_confirmation_matches("remov"));
        assert!(!typed_confirmation_matches(""));
        assert!(!typed_confirmation_matches("remove now"));
    }

    #[test]
    fn proxy_validation_is_light() {
        assert!(valid_proxy_url("http://proxy.example.com:8080"));
        assert!(valid_proxy_url("https://proxy.example.com"));
        assert!(!valid_proxy_url(""));
        assert!(!valid_proxy_url("ftp://proxy.example.com"));
        assert!(!valid_proxy_url("proxy.example.com"));
        assert!(!valid_proxy_url("http://user@proxy.example.com"));
    }

    #[test]
    fn classify_lookup_success_keeps_the_folder_list() {
        assert_eq!(
            classify_remote_lookup(Some((
                "pw".to_string(),
                Ok(vec!["/Documents".to_string(), "/Photos".to_string()])
            ))),
            RemoteFolderLookup::Ok(vec!["/Documents".to_string(), "/Photos".to_string()])
        );
    }

    #[test]
    fn classify_lookup_empty_success_is_still_ok() {
        // An empty folder list is a legitimate result, not an error: the user
        // can still type a remote path next to the picker.
        assert_eq!(
            classify_remote_lookup(Some(("pw".to_string(), Ok(Vec::new())))),
            RemoteFolderLookup::Ok(Vec::new())
        );
    }

    #[test]
    fn classify_lookup_auth_rejection_maps_to_auth_failed() {
        assert_eq!(
            classify_remote_lookup(Some(("pw".to_string(), Err(ApiError::AuthRejected)))),
            RemoteFolderLookup::AuthFailed
        );
    }

    #[test]
    fn classify_lookup_non_auth_api_errors_map_to_network() {
        // Transport, unexpected HTTP status and a malformed body are all
        // "could not reach the server" from the user's point of view.
        assert_eq!(
            classify_remote_lookup(Some(("pw".to_string(), Err(ApiError::Transport)))),
            RemoteFolderLookup::Network
        );
        assert_eq!(
            classify_remote_lookup(Some((
                "pw".to_string(),
                Err(ApiError::Http { status: 500 })
            ))),
            RemoteFolderLookup::Network
        );
        assert_eq!(
            classify_remote_lookup(Some(("pw".to_string(), Err(ApiError::InvalidResponse)))),
            RemoteFolderLookup::Unreadable
        );
    }

    #[test]
    fn classify_lookup_missing_credential_maps_to_no_credentials() {
        assert_eq!(
            classify_remote_lookup(None),
            RemoteFolderLookup::NoCredentials
        );
    }

    #[test]
    fn manual_only_predicate_drives_the_banner() {
        let sync = crate::storage::config::SyncConfig {
            local_inotify_enabled: false,
            local_interval_enabled: false,
            remote_push_enabled: false,
            remote_interval_enabled: false,
            ..crate::storage::config::SyncConfig::default()
        };
        assert!(crate::core::triggers::manual_only(&TriggerSettings::from(
            &sync
        )));
        let mut enabled = sync;
        enabled.local_inotify_enabled = true;
        assert!(!crate::core::triggers::manual_only(&TriggerSettings::from(
            &enabled
        )));
    }

    #[test]
    fn validate_pattern_rejects_paths_and_broad_glob() {
        assert!(validate_pattern("a/b").is_err());
        assert!(validate_pattern("*").is_err());
        assert_eq!(validate_pattern("*.swp").unwrap(), "*.swp");
    }

    // ---- persistence without GTK ------------------------------------------
    #[test]
    fn add_and_remove_folder_persist_on_disk() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let account_id = store.add_account(&sample_account()).unwrap();

        let folder = FolderConfig {
            id: String::new(),
            local_root: "/tmp/nsync-settings-a".to_string(),
            remote_path: "/A".to_string(),
            space_id: None,
            size_confirmed: false,
        };
        let folder_id = store.add_folder(&account_id, &folder).unwrap();
        assert!(!folder_id.is_empty());

        let loaded = store.account(&account_id).unwrap().unwrap();
        assert_eq!(loaded.folders.len(), 2);
        assert!(loaded
            .folders
            .iter()
            .any(|item| item.local_root == "/tmp/nsync-settings-a"));

        assert!(store.remove_folder(&account_id, &folder_id).unwrap());
        let loaded = store.account(&account_id).unwrap().unwrap();
        assert_eq!(loaded.folders.len(), 1);
    }

    #[test]
    fn duplicate_folder_is_rejected_by_the_store() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let account_id = store.add_account(&sample_account()).unwrap();
        let folder = FolderConfig {
            id: String::new(),
            local_root: "/tmp/nsync-settings-b".to_string(),
            remote_path: "/B".to_string(),
            space_id: None,
            size_confirmed: false,
        };
        store.add_folder(&account_id, &folder).unwrap();
        let error = store.add_folder(&account_id, &folder).unwrap_err();
        assert!(error.to_string().contains("/tmp/nsync-settings-b"));
    }

    /// Issue #398: the configuration only changes after the confirmation, and a
    /// failure is shown.
    #[test]
    fn an_import_waits_for_the_confirmation() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            store.add_account(&sample_account()).unwrap();
            let before = store.load().unwrap();
            let refreshed = Rc::new(Cell::new(0));
            let callbacks = SettingsCallbacks {
                on_imported: Some(Rc::new({
                    let refreshed = refreshed.clone();
                    move || refreshed.set(refreshed.get() + 1)
                })),
                ..SettingsCallbacks::default()
            };
            let imported = Config::default();
            let dialog = import_confirmation(&store, imported.clone(), &callbacks, None);
            let backup = store.backup_path().to_string_lossy().into_owned();
            assert!(dialog.body().contains(&backup));
            assert!(dialog.body().contains("alice (https://cloud.example.com)"));
            assert!(dialog.body().contains("does not delete any file"));
            let same = import_confirmation(&store, before.clone(), &callbacks, None);
            assert!(!same.body().contains("alice"), "{}", same.body());

            dialog.emit_by_name::<()>("response", &[&"cancel"]);
            assert_eq!(store.load().unwrap(), before);
            assert_eq!(refreshed.get(), 0);

            dialog.emit_by_name::<()>("response", &[&"replace"]);
            assert_eq!(store.load().unwrap(), imported);
            assert_eq!(refreshed.get(), 1);

            let failure = import_failure(&parse_export(b"{}").unwrap_err());
            assert_eq!(failure.body(), "This file is not a NextSync configuration.");
            reset_locale();
        });
    }

    /// `validate_config` would take an empty object and wipe the settings
    /// (issue #398).
    #[test]
    fn the_chosen_file_has_to_be_an_export() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("export.json");
        std::fs::write(&file, "{}").unwrap();
        assert_eq!(
            read_export(&file).unwrap_err().message,
            "This file is not a NextSync configuration."
        );
        std::fs::write(&file, r#"{"schema_version": 7, "accounts": []}"#).unwrap();
        assert!(read_export(&file).unwrap().accounts.is_empty());
        assert!(read_export(&dir.path().join("missing.json")).is_err());
    }

    // ---- i18n --------------------------------------------------------------

    #[test]
    fn known_settings_strings_translate_to_spanish_and_back() {
        set_locale(Locale::Spanish);
        assert_eq!(t("Settings"), "Configuración");
        assert_eq!(t("Synchronization"), "Sincronización");
        assert_eq!(
            t("Sync hidden files and folders"),
            "Sincronizar archivos y carpetas ocultos"
        );
        assert_eq!(
            t("Dot-prefixed files and folders are skipped when off. Exclude patterns still apply."),
            "Cuando está desactivado, se omiten los archivos y carpetas que empiezan por punto. Los patrones de exclusión se siguen aplicando."
        );
        assert_eq!(
            t("Start NextSync when I sign in"),
            "Iniciar NextSync al iniciar sesión"
        );
        set_locale(Locale::English);
        assert_eq!(t("Settings"), "Settings");
        assert_eq!(t("Synchronization"), "Synchronization");
        reset_locale();
    }

    // ---- GTK smoke --------------------------------------------------------

    #[test]
    fn settings_window_construction_smoke() {
        crate::ui::test_helpers::gtk_smoke(|| {
            // The ambient environment is Spanish (LANG=es_ES.UTF-8); pin the
            // locale on the GTK worker thread so the assertions are
            // deterministic, then verify the view actually localizes.
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let account = sample_account();
            let account_id = store.add_account(&account).unwrap();
            let host = test_host();
            let view = SettingsView::new(
                store.clone(),
                account.clone(),
                account_id.clone(),
                SettingsCallbacks::default(),
                &host,
            );
            assert_eq!(view.page_names().len(), 6);
            assert!(view
                .page_names()
                .iter()
                .any(|name| name == crate::ui::settings::page::ADVANCED));

            set_locale(Locale::Spanish);
            let view = SettingsView::new(
                store,
                account.clone(),
                account_id.clone(),
                SettingsCallbacks::default(),
                &host,
            );
            assert_eq!(view.page_names().len(), 6);
            reset_locale();
        });
    }

    fn find_action_row(widget: &gtk4::Widget, title: &str) -> Option<libadwaita::ActionRow> {
        if let Ok(row) = widget.clone().downcast::<libadwaita::ActionRow>() {
            if row.title().as_str() == title {
                return Some(row);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(row) = find_action_row(&widget, title) {
                return Some(row);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn find_preferences_group(
        widget: &gtk4::Widget,
        title: &str,
    ) -> Option<libadwaita::PreferencesGroup> {
        if let Ok(group) = widget.clone().downcast::<libadwaita::PreferencesGroup>() {
            if group.title().as_str() == title {
                return Some(group);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(group) = find_preferences_group(&widget, title) {
                return Some(group);
            }
            child = widget.next_sibling();
        }
        None
    }

    #[test]
    fn account_page_keeps_add_folder_only_in_the_main_view() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let account = sample_account();
            let account_id = store.add_account(&account).unwrap();
            let view = SettingsView::new(
                store,
                account,
                account_id,
                SettingsCallbacks::default(),
                &test_host(),
            );
            let page = view
                .stack
                .child_by_name(page::ACCOUNT)
                .expect("account page");

            assert!(find_action_row(&page, "Add Folder").is_none());
            assert!(find_preferences_group(&page, "Synchronization Folders").is_none());
            reset_locale();
        });
    }

    /// A `SettingsHost` anchored to a bare window + toast overlay for tests.
    fn test_host() -> SettingsHost {
        let window = gtk4::Window::new();
        let toast = libadwaita::ToastOverlay::new();
        SettingsHost::new(&window, &toast)
    }

    fn find_switch(widget: &gtk4::Widget, title: &str) -> Option<libadwaita::SwitchRow> {
        if let Ok(row) = widget.clone().downcast::<libadwaita::SwitchRow>() {
            if row.title().as_str() == title {
                return Some(row);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(row) = find_switch(&widget, title) {
                return Some(row);
            }
            child = widget.next_sibling();
        }
        None
    }

    #[test]
    fn quiet_hours_are_announced_once_saved() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let announced = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let callbacks = SettingsCallbacks {
                on_environment_changed: Some(std::rc::Rc::new({
                    let announced = announced.clone();
                    let store = store.clone();
                    move || {
                        let saved = store.load().unwrap().general.quiet_hours;
                        announced.borrow_mut().push(saved.is_some());
                    }
                })),
                ..SettingsCallbacks::default()
            };
            let general = GeneralConfig {
                quiet_hours: Some(("22:00".to_owned(), "07:00".to_owned())),
                ..GeneralConfig::default()
            };
            let page = build_general_page(&store, &general, &callbacks);
            let row = find_switch(page.upcast_ref(), "Quiet hours")
                .expect("the General page exposes the quiet-hours switch");
            row.set_active(false);
            assert_eq!(*announced.borrow(), vec![false]);
            reset_locale();
        });
    }

    #[test]
    fn the_wifi_list_is_announced_once_saved() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let announced = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let callbacks = SettingsCallbacks {
                on_environment_changed: Some(std::rc::Rc::new({
                    let announced = announced.clone();
                    let store = store.clone();
                    move || {
                        let saved = store.load().unwrap().network.allowed_ssids;
                        announced.borrow_mut().push(saved);
                    }
                })),
                ..SettingsCallbacks::default()
            };
            let network = crate::storage::config::NetworkConfig::default();
            let page = build_network_page(&store, &network, &callbacks);
            let row = find_entry(page.upcast_ref(), "Only sync on these Wi-Fi networks")
                .expect("the Network page exposes the allow list");
            row.set_text("HomeNet");
            row.emit_by_name::<()>("apply", &[]);
            assert_eq!(*announced.borrow(), vec![Some("HomeNet".to_owned())]);
            reset_locale();
        });
    }

    #[test]
    fn the_autostart_switch_writes_and_removes_the_entry() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let _guard = crate::util::test_env::lock();
            let dir = tempdir().unwrap();
            let previous = std::env::var_os("XDG_CONFIG_HOME");
            std::env::set_var("XDG_CONFIG_HOME", dir.path());
            set_locale(Locale::English);
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let general = GeneralConfig {
                autostart: false,
                ..GeneralConfig::default()
            };
            let page = build_general_page(&store, &general, &SettingsCallbacks::default());
            let switch = find_switch(page.upcast_ref(), "Start NextSync when I sign in");
            let entry = paths::autostart_dir().join(format!("{}.desktop", autostart::APP_ID));
            let written = [true, false].map(|on| {
                switch.as_ref().unwrap().set_active(on);
                entry.exists()
            });
            reset_locale();
            match previous {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            assert_eq!(written, [true, false]);
        });
    }

    #[test]
    fn notification_and_log_preferences_are_announced_once_saved() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let announced = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let callbacks = SettingsCallbacks {
                on_preferences_changed: Some(std::rc::Rc::new({
                    let announced = announced.clone();
                    let store = store.clone();
                    move || {
                        let saved = store.load().unwrap();
                        announced
                            .borrow_mut()
                            .push((saved.general.show_notifications, saved.logging.save_logs));
                    }
                })),
                ..SettingsCallbacks::default()
            };
            let page = build_general_page(&store, &GeneralConfig::default(), &callbacks);
            find_switch(page.upcast_ref(), "Show desktop notifications")
                .expect("the General page exposes the notifications switch")
                .set_active(false);
            let page = build_advanced_page(&store, &LoggingConfig::default(), &callbacks);
            find_switch(page.upcast_ref(), "Save log files")
                .expect("the Advanced page exposes the log switch")
                .set_active(false);
            assert_eq!(*announced.borrow(), vec![(false, true), (false, false)]);
            reset_locale();
        });
    }

    fn find_entry(widget: &gtk4::Widget, title: &str) -> Option<libadwaita::EntryRow> {
        if let Some(row) = widget.downcast_ref::<libadwaita::EntryRow>() {
            if row.title() == title {
                return Some(row.clone());
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(row) = find_entry(&widget, title) {
                return Some(row);
            }
            child = widget.next_sibling();
        }
        None
    }

    #[test]
    fn hidden_files_switch_persists_and_reconfigures_the_account() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let account_id = store.add_account(&sample_account()).unwrap();
            let account = store.account(&account_id).unwrap().unwrap();
            let reconfigured = std::rc::Rc::new(std::cell::Cell::new(false));
            let reconfigured_from_callback = reconfigured.clone();
            let callbacks = SettingsCallbacks {
                on_reconfigure: Some(std::rc::Rc::new(move || {
                    reconfigured_from_callback.set(true);
                })),
                ..SettingsCallbacks::default()
            };
            let page = build_account_page(
                &store,
                std::slice::from_ref(&account),
                &account_id,
                &account,
                &callbacks,
                &test_host(),
            );
            let row = find_switch(page.upcast_ref(), "Sync hidden files and folders")
                .expect("the Account page exposes the hidden-files switch");

            assert!(!row.is_active());
            assert_eq!(
                row.subtitle().as_deref(),
                Some(
                    "Dot-prefixed files and folders are skipped when off. Exclude patterns still apply."
                )
            );
            row.set_active(true);

            let saved = store.account(&account_id).unwrap().unwrap();
            assert!(saved.sync.sync_hidden_files);
            assert!(reconfigured.get());
            reset_locale();
        });
    }

    /// The in-app view embeds exactly the six preference pages and switches
    /// between them in place (issue #10: no separate window anywhere).
    #[test]
    fn settings_view_embeds_six_pages_and_switches_in_place() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let account = sample_account();
            let account_id = store.add_account(&account).unwrap();
            let view = SettingsView::new(
                store,
                account,
                account_id,
                SettingsCallbacks::default(),
                &test_host(),
            );

            let names: Vec<&str> = view.page_names().iter().map(String::as_str).collect();
            assert_eq!(
                names,
                [
                    page::ACCOUNT,
                    page::GENERAL,
                    page::SYNCHRONIZATION,
                    page::SYNCHRONIZATION_ADVANCED,
                    page::NETWORK,
                    page::ADVANCED
                ]
            );
            for name in view.page_names() {
                assert!(
                    view.stack.child_by_name(name).is_some(),
                    "page {name} must live in the embedded ViewStack"
                );
            }

            // The pages switch in place inside the single embedded view.
            assert_eq!(
                view.stack.visible_child_name().as_deref(),
                Some(page::ACCOUNT)
            );
            // The page switcher must be revealed or only General is ever
            // reachable (issue #51).
            assert!(
                view.switcher_revealed(),
                "the ViewSwitcherBar must be revealed"
            );
            view.show_page(page::ADVANCED);
            assert_eq!(
                view.stack.visible_child_name().as_deref(),
                Some(page::ADVANCED)
            );
            view.show_page(page::NETWORK);
            assert_eq!(
                view.stack.visible_child_name().as_deref(),
                Some(page::NETWORK)
            );
            reset_locale();
        });
    }

    /// Issue #396: a refused or failed sign-in never reaches the keyring.
    #[test]
    fn only_a_confirmed_sign_in_goes_on_to_the_keyring() {
        assert!(confirmed_sign_in(Ok(false)).is_err());
        assert!(confirmed_sign_in(Err(ApiError::AuthRejected)).is_err());
        assert!(confirmed_sign_in(Err(ApiError::InvalidResponse)).is_err());
        assert!(confirmed_sign_in(Ok(true)).is_ok());
    }

    #[test]
    fn sign_in_again_says_a_rejected_certificate_in_the_users_language() {
        set_locale(Locale::Spanish);
        let said = confirmed_sign_in(Err(ApiError::Certificate)).unwrap_err();
        assert!(said.starts_with("El certificado del servidor"), "{said}");
        reset_locale();
    }

    /// "Sign in again" against a server that takes any password, saving with
    /// `save`. Returns the window, the dialog, its status line and how many
    /// times the credentials were reported renewed.
    fn signing_in(
        save: SavePassword,
        limit: Duration,
    ) -> (
        libadwaita::Window,
        libadwaita::AlertDialog,
        gtk4::Label,
        Rc<Cell<u32>>,
    ) {
        use crate::ui::test_helpers::{descendants, http_server};
        libadwaita::init().unwrap();
        set_locale(Locale::English);
        let (server, _requests) = http_server(|_| (200, r#"{"id":"alice"}"#.to_string()));
        let window = libadwaita::Window::new();
        let host = SettingsHost::new(&window, &libadwaita::ToastOverlay::new());
        let mut account = sample_account();
        account.provider = Provider::OpenCloud;
        account.server_url = server;
        account.folders.clear();
        let renewed = Rc::new(Cell::new(0));
        let callbacks = SettingsCallbacks {
            on_credentials_renewed: Some({
                let renewed = renewed.clone();
                Rc::new(move || renewed.set(renewed.get() + 1))
            }),
            ..SettingsCallbacks::default()
        };
        sign_in_again_dialog("id", &account, &host, &callbacks, save, limit);
        let dialog = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<libadwaita::AlertDialog>().ok())
            .expect("no dialog");
        let inside = descendants(&dialog.extra_child().unwrap());
        inside
            .iter()
            .find_map(|widget| {
                widget
                    .clone()
                    .downcast::<libadwaita::PasswordEntryRow>()
                    .ok()
            })
            .unwrap()
            .set_text("pw");
        let status = inside
            .iter()
            .filter_map(|widget| widget.clone().downcast::<gtk4::Label>().ok())
            .rfind(|label| label.parent() == dialog.extra_child())
            .unwrap();
        (window, dialog, status, renewed)
    }

    fn sign_in(dialog: &libadwaita::AlertDialog) {
        dialog.emit_by_name::<()>("response", &[&"signin"]);
    }

    /// A keyring that counts the saves and ends each when the test says so,
    /// failing for `false`.
    fn held_save() -> (
        SavePassword,
        std::sync::mpsc::Sender<bool>,
        std::sync::Arc<std::sync::atomic::AtomicU32>,
    ) {
        let (release, held) = std::sync::mpsc::channel();
        let held = std::sync::Mutex::new(held);
        let saves = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = saves.clone();
        let save: SavePassword = std::sync::Arc::new(move |_: &str, _: &str| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match held.lock().unwrap().recv_timeout(Duration::from_secs(5)) {
                Ok(false) => Err(crate::nextcloud::credentials::CredentialError::Utf8),
                _ => Ok(()),
            }
        });
        (save, release, saves)
    }

    fn pump_for(milliseconds: u64) {
        let started = std::time::Instant::now();
        crate::ui::test_helpers::pump_until(|| {
            started.elapsed() > Duration::from_millis(milliseconds)
        });
    }

    /// Issue #517.
    #[test]
    fn sign_in_again_waits_for_the_keyring_off_the_ui_thread() {
        use std::sync::atomic::Ordering::SeqCst;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (save, release, saves) = held_save();
            let (window, dialog, status, renewed) = signing_in(save, Duration::from_secs(60));
            let started = std::time::Instant::now();
            sign_in(&dialog);
            crate::ui::test_helpers::pump_until(|| saves.load(SeqCst) == 1);
            pump_for(200);
            assert!(started.elapsed() < Duration::from_secs(4), "the UI froze");
            assert!(window.visible_dialog().is_some(), "closed before the save");
            assert_eq!(renewed.get(), 0);
            assert!(!dialog.is_response_enabled("signin"));
            sign_in(&dialog);

            release.send(false).unwrap();
            crate::ui::test_helpers::pump_until(|| dialog.is_response_enabled("signin"));
            assert!(
                status.text().starts_with("Could not save credentials."),
                "{}",
                status.text()
            );
            assert!(window.visible_dialog().is_some());
            assert_eq!((renewed.get(), saves.load(SeqCst)), (0, 1));

            sign_in(&dialog);
            release.send(true).unwrap();
            crate::ui::test_helpers::pump_until(|| renewed.get() == 1);
            assert_eq!((renewed.get(), saves.load(SeqCst)), (1, 2));
            crate::ui::test_helpers::pump_until(|| window.visible_dialog().is_none());
            assert!(window.visible_dialog().is_none());
            window.destroy();
            reset_locale();
        });
    }

    #[test]
    fn sign_in_again_stops_waiting_for_a_silent_keyring() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (save, release, _saves) = held_save();
            let (window, dialog, status, renewed) = signing_in(save, Duration::from_millis(100));
            sign_in(&dialog);
            crate::ui::test_helpers::pump_until(|| dialog.is_response_enabled("signin"));
            assert_eq!(
                status.text(),
                "Could not save credentials. The keyring did not answer in time."
            );
            assert_eq!(renewed.get(), 0);
            assert!(window.visible_dialog().is_some());
            drop(release);
            window.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_save_that_ends_after_the_limit_still_signs_in() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (save, release, _saves) = held_save();
            let (window, dialog, _status, renewed) = signing_in(save, Duration::from_millis(100));
            sign_in(&dialog);
            crate::ui::test_helpers::pump_until(|| dialog.is_response_enabled("signin"));
            assert_eq!(renewed.get(), 0);
            release.send(true).unwrap();
            crate::ui::test_helpers::pump_until(|| renewed.get() == 1);
            assert_eq!(renewed.get(), 1);
            pump_for(200);
            assert!(window.visible_dialog().is_none());
            window.destroy();
            reset_locale();
        });
    }

    /// A save already asked for still counts; one not asked for never starts.
    #[test]
    fn cancelling_sign_in_again_midway() {
        use std::sync::atomic::Ordering::SeqCst;
        crate::ui::test_helpers::gtk_smoke(|| {
            for saving in [false, true] {
                let (save, release, saves) = held_save();
                let (window, dialog, _status, renewed) = signing_in(save, Duration::from_secs(60));
                sign_in(&dialog);
                if saving {
                    crate::ui::test_helpers::pump_until(|| saves.load(SeqCst) == 1);
                }
                dialog.emit_by_name::<()>("response", &[&"cancel"]);
                release.send(true).unwrap();
                pump_for(500);
                assert!(window.visible_dialog().is_none());
                assert_eq!(saves.load(SeqCst), u32::from(saving));
                assert_eq!(renewed.get(), u32::from(saving));
                window.destroy();
            }
            reset_locale();
        });
    }

    /// Issue #396: the user name identifies the account.
    #[test]
    fn sign_in_again_does_not_let_the_user_name_change() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let row = sign_in_username_row("ana@example.com");
            assert_eq!(row.text(), "ana@example.com");
            assert!(!row.is_editable());
        });
    }

    /// A store that reads its file and cannot write it: the temporary name of
    /// a save is longer than the filesystem allows.
    pub(crate) fn store_that_cannot_save(dir: &Path, account: AccountConfig) -> ConfigStore {
        let first = ConfigStore::with_path(dir.join("settings.json"));
        first
            .save(&Config {
                accounts: vec![account],
                ..Config::default()
            })
            .unwrap();
        let path = dir.join(format!("{}.json", "s".repeat(245)));
        std::fs::copy(dir.join("settings.json"), &path).unwrap();
        let store = ConfigStore::with_path(path);
        let config = store.load().unwrap();
        assert!(store.save(&config).is_err());
        store
    }

    /// A value of every control that saves, as text.
    fn saving_controls(root: &gtk4::Widget) -> Vec<gtk4::Widget> {
        crate::ui::test_helpers::descendants(root)
            .into_iter()
            .filter(|widget| {
                widget.is::<libadwaita::SwitchRow>()
                    || widget.is::<libadwaita::SpinRow>()
                    || widget.is::<libadwaita::EntryRow>()
                    || widget
                        .downcast_ref::<libadwaita::ComboRow>()
                        .and_then(|combo| combo.model())
                        .is_some_and(|model| model.n_items() > 1)
            })
            .collect()
    }

    fn control_value(control: &gtk4::Widget) -> String {
        if let Some(row) = control.downcast_ref::<libadwaita::SwitchRow>() {
            row.is_active().to_string()
        } else if let Some(row) = control.downcast_ref::<libadwaita::SpinRow>() {
            row.value().to_string()
        } else if let Some(row) = control.downcast_ref::<libadwaita::ComboRow>() {
            row.selected().to_string()
        } else {
            control
                .downcast_ref::<libadwaita::EntryRow>()
                .map(|row| row.text().to_string())
                .unwrap()
        }
    }

    fn change_control(control: &gtk4::Widget) {
        if let Some(row) = control.downcast_ref::<libadwaita::SwitchRow>() {
            row.set_active(!row.is_active());
        } else if let Some(row) = control.downcast_ref::<libadwaita::SpinRow>() {
            let adjustment = row.adjustment();
            let step = if row.value() < adjustment.upper() {
                1.0
            } else {
                -1.0
            };
            row.set_value(row.value() + step);
        } else if let Some(row) = control.downcast_ref::<libadwaita::ComboRow>() {
            row.set_selected(1 - row.selected());
        } else if let Some(row) = control.downcast_ref::<libadwaita::EntryRow>() {
            row.set_text("http://proxy.example.com:8080");
            row.emit_by_name::<()>("apply", &[]);
        }
    }

    /// Run what the change left for the main loop, without hanging on a loop
    /// that never empties it.
    fn run_pending() {
        let context = glib::MainContext::default();
        for _ in 0..1000 {
            if !context.iteration(false) {
                break;
            }
        }
    }

    /// Turn the autostart switch with an autostart directory that takes no
    /// writes: (switch, saved setting, entry there, failures, changes seen).
    fn turn_autostart_without_permission(start: bool) -> (bool, bool, bool, u32, u32) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let _guard = crate::util::test_env::lock();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", dir.path().join("config"));
        let directory = paths::autostart_dir();
        std::fs::create_dir_all(&directory).unwrap();
        let entry = directory.join(format!("{}.desktop", autostart::APP_ID));
        if start {
            std::fs::write(&entry, "[Desktop Entry]\n").unwrap();
        }
        let mode = |mode| {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o500);
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let general = GeneralConfig {
            autostart: start,
            ..GeneralConfig::default()
        };
        let config = Config {
            general: general.clone(),
            ..Config::default()
        };
        store.save(&config).unwrap();
        let page = build_general_page(&store, &general, &SettingsCallbacks::default());
        let switch = find_switch(page.upcast_ref(), "Start NextSync when I sign in").unwrap();
        // Should the switch start bouncing, let the writes through after a few
        // rounds, so that the test fails instead of never ending.
        let changes = Rc::new(Cell::new(0));
        switch.connect_active_notify({
            let (changes, directory) = (changes.clone(), directory.clone());
            let started = std::time::Instant::now();
            move |_| {
                changes.set(changes.get() + 1);
                if changes.get() > 10 || started.elapsed().as_secs() > 5 {
                    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
            }
        });
        REPORTED.set(0);
        switch.set_active(!start);
        run_pending();
        let result = (
            switch.is_active(),
            store.load().unwrap().general.autostart,
            entry.exists(),
            REPORTED.get(),
            changes.get(),
        );
        mode(0o700);
        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        result
    }

    /// The switch goes back once, says so once and stays there.
    #[test]
    fn an_autostart_entry_that_cannot_change_does_not_bounce_the_switch() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            for start in [true, false] {
                // Moved by the user, then moved back.
                assert_eq!(
                    turn_autostart_without_permission(start),
                    (start, start, start, 1, 2),
                    "from {start}"
                );
            }
            reset_locale();
        });
    }

    /// Turn the switch once per item of `writable`, before the main loop can
    /// run, and return (switch, saved setting, entry there).
    fn press_autostart(start: bool, writable: &[bool]) -> (bool, bool, bool) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let _guard = crate::util::test_env::lock();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", dir.path().join("config"));
        let directory = paths::autostart_dir();
        std::fs::create_dir_all(&directory).unwrap();
        let entry = directory.join(format!("{}.desktop", autostart::APP_ID));
        if start {
            std::fs::write(&entry, "[Desktop Entry]\n").unwrap();
        }
        let mode = |mode| {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let general = GeneralConfig {
            autostart: start,
            ..GeneralConfig::default()
        };
        let config = Config {
            general: general.clone(),
            ..Config::default()
        };
        store.save(&config).unwrap();
        let page = build_general_page(&store, &general, &SettingsCallbacks::default());
        let switch = find_switch(page.upcast_ref(), "Start NextSync when I sign in").unwrap();
        for writable in writable {
            mode(if *writable { 0o700 } else { 0o500 });
            switch.set_active(!switch.is_active());
        }
        run_pending();
        let result = (
            switch.is_active(),
            store.load().unwrap().general.autostart,
            entry.exists(),
        );
        mode(0o700);
        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        result
    }

    #[test]
    fn quick_presses_of_the_autostart_switch_end_on_what_was_saved() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            for (start, writable) in [
                (true, &[false, false][..]),
                (true, &[false, true, true]),
                (false, &[false, true, true]),
                (false, &[false, false]),
            ] {
                let (switch, saved, entry) = press_autostart(start, writable);
                assert_eq!(
                    (switch, saved),
                    (entry, entry),
                    "from {start} with {writable:?}"
                );
            }
            reset_locale();
        });
    }

    /// Issue #406: a control never stays on a value that was not saved.
    #[test]
    fn a_change_that_cannot_be_saved_is_said_and_undone() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let dir = tempdir().unwrap();
            let store = store_that_cannot_save(dir.path(), sample_account());
            let account = store.load().unwrap().accounts[0].clone();
            let mut checked = 0;
            for index in 0.. {
                let overlay = libadwaita::ToastOverlay::new();
                let window = libadwaita::Window::new();
                let host = SettingsHost::new(&window, &overlay);
                let view = SettingsView::new(
                    store.clone(),
                    account.clone(),
                    account.id.clone(),
                    SettingsCallbacks::default(),
                    &host,
                );
                overlay.set_child(Some(view.widget()));
                let controls = saving_controls(view.widget().upcast_ref());
                let Some(control) = controls.get(index) else {
                    break;
                };
                let title = control
                    .downcast_ref::<libadwaita::PreferencesRow>()
                    .map(|row| row.title().to_string())
                    .unwrap();
                let saved = control_value(control);
                REPORTED.set(0);
                change_control(control);
                run_pending();
                assert_eq!(control_value(control), saved, "{title}");
                assert_eq!(REPORTED.get(), 1, "{title}");
                let shown = crate::ui::test_helpers::label_texts(overlay.upcast_ref());
                assert!(
                    shown.iter().any(|text| text.starts_with("Could not save ")),
                    "{title}: {shown:?}"
                );
                checked += 1;
                window.destroy();
            }
            assert_eq!(checked, 27);
            reset_locale();
        });
    }

    #[test]
    fn exclusion_patterns_that_cannot_be_saved_say_so() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::Spanish);
            let dir = tempdir().unwrap();
            let store = store_that_cannot_save(dir.path(), sample_account());
            let account_id = store.load().unwrap().accounts[0].id.clone();
            let mut dialog = ExclusionsDialog::new(store, account_id, SettingsCallbacks::default());
            dialog.entry.set_text("*.bak");
            dialog.add();
            assert!(
                dialog.error_label.text().starts_with("No se pudo guardar "),
                "{}",
                dialog.error_label.text()
            );
            assert_eq!(dialog.entry.text(), "*.bak");
            dialog.entry.set_text("");
            dialog.add();
            assert_eq!(dialog.error_label.text(), "El patrón no puede estar vacío.");
            reset_locale();
        });
    }

    #[test]
    fn exclusion_patterns_are_shown_literally() {
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            // A pattern takes no `/` (so no closing tag) and 255 bytes.
            let mut names = crate::ui::test_helpers::hostile_names();
            names[1] = "<b>x<b>".to_string();
            names.retain(|name| name.len() <= 255);
            let mut account = sample_account();
            account.sync.exclude_patterns = names.clone();
            let config = Config {
                accounts: vec![account],
                ..Config::default()
            };
            store.save(&config).unwrap();
            let account_id = store.load().unwrap().accounts[0].id.clone();
            let dialog = ExclusionsDialog::new(store, account_id, SettingsCallbacks::default());
            crate::ui::test_helpers::assert_shown(dialog.listbox.upcast_ref(), &names);
        });
    }

    #[test]
    fn a_failed_export_has_a_message() {
        set_locale(Locale::Spanish);
        let dir = tempdir().unwrap();
        let message = write_export(dir.path(), &Config::default()).unwrap_err();
        assert!(
            message.starts_with("No se pudo exportar la configuración: "),
            "{message}"
        );
        reset_locale();
    }
}

#[cfg(test)]
mod push_status_tests {
    use super::refresh_push_status;
    use crate::state::PushState;
    use crate::ui::test_helpers::gtk_smoke;
    use crate::util::i18n::t;
    use libadwaita::prelude::*;

    #[test]
    fn the_status_row_hides_when_the_channel_has_no_message() {
        gtk_smoke(|| {
            let row = libadwaita::ActionRow::builder()
                .title("Push status")
                .build();
            refresh_push_status(&row, None);
            assert!(!row.is_visible());

            refresh_push_status(&row, Some((PushState::Connected, String::new())));
            assert!(!row.is_visible());
        });
    }

    #[test]
    fn the_status_row_explains_a_server_without_notify_push() {
        gtk_smoke(|| {
            let row = libadwaita::ActionRow::builder()
                .title("Push status")
                .build();
            let message = t("This server does not offer a push channel.");

            refresh_push_status(&row, Some((PushState::Unsupported, message.to_string())));

            assert!(row.is_visible());
            assert_eq!(row.subtitle().as_deref(), Some(message));
        });
    }
}

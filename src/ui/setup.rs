//! Account setup wizard (Task 5.3).
//!
//! Port of `ui/setup.py` (v0.4.0) plus the **provider selector** introduced by
//! the Rust rewrite plan. A single [`libadwaita::ApplicationWindow`] with a
//! `gtk4::Stack` walks the user through: welcome (provider selection) → server
//! → authentication (browser flow v2 or manual sign-in) → folders →
//! first-sync confirmation → account creation.
//!
//! # Deviations from `setup.py` (motivated)
//!
//! - **Provider selector (new)**: the rewrite lets the user pick Nextcloud or
//!   OpenCloud before entering any detail (plan Task 5.3). The Python wizard
//!   is Nextcloud-only. For OpenCloud the sign-in asks for an **app password**
//!   (HTTP Basic, no browser/device flow, see `memory/opencloud.md`). The
//!   browser sign-in row is therefore hidden for OpenCloud.
//! - **Browser flow v2 (port of `login_flow.py`)**: the "Sign in with
//!   browser" row starts [`crate::nextcloud::login_flow::LoginFlowV2`]. The
//!   HTTP work runs in `gio::spawn_blocking` and the polling timer is a
//!   `glib::timeout_add_seconds_local` source on the main loop (like the
//!   Python GLib timer); cancellation is generation-based (a stale async
//!   continuation or timer tick becomes a no-op). While waiting, the wizard
//!   shows the login URL (ellipsized so a long URL never stretches the
//!   window) with a copy-to-clipboard button next to the Python "Open Browser
//!   Again" and "Cancel" actions.
//! - **OpenCloud remote folder is optional**: OpenCloud folders mirror a whole
//!   space by default; the remote field normalizes like Nextcloud's (blank or
//!   `/` = the space root, which omits the `--remote-folder` flag).
//! - **OpenCloud credential check**: OpenCloud has no OCS user endpoint, so
//!   the wizard validates username + app token against the LibreGraph API
//!   (`GET /graph/v1.0/me`, `Basic user:app-token`; verified against a real
//!   deployment, which also returns the display name). 401/403 surface as a
//!   rejected-credentials error, same as Nextcloud.
//! - **Space discovery**: for OpenCloud the spaces are listed through
//!   LibreGraph (`NextcloudApi::list_opencloud_spaces`, `GET
//!   /graph/v1.0/drives`; the user's own personal space plus project spaces;
//!   other users' personal spaces and the virtual shares aggregate are
//!   excluded). The id is assigned from the discovery (never editable:
//!   without a discovered space the Add Folder dialog is blocked with an
//!   inline error, because the engine requires a space id to sync).
//! - **Not the app's main window**: the Python wizard is the first-run main
//!   window and quits the application on close. In the rewrite it is a
//!   secondary window opened from the main window, so closing it does not quit
//!   the app, and on successful completion it closes itself after invoking
//!   [`SetupCallbacks::on_complete`].
//! - **First-sync probe errors finish setup directly** (matching the Python
//!   `on_remote` error branch), and the conflicted-copy wording keeps the
//!   literal `{name}` / `.<ext>.` placeholders of the Python message.
//! - **i18n (Task 6.1)**: user-visible strings go through
//!   [`crate::util::i18n::t`]; msgids missing from the Spanish catalog fall
//!   back to the English source.

use std::cell::RefCell;
use std::rc::Rc;

use glib::ControlFlow;
use libadwaita::prelude::*;

use crate::core::sync_safety::{combine_remote_checks, local_folder_is_empty, RemoteCheck};
use crate::nextcloud::api::{
    default_opencloud_space_index, ApiError, NextcloudApi, OpenCloudSpace,
};
use crate::nextcloud::credentials::{CredentialError, CredentialsStore, SavePassword};
use crate::nextcloud::login_flow::{
    LoginFlowError, LoginFlowResult, LoginFlowStart, LoginFlowV2, PollOutcome, MAX_POLLS,
    POLL_INTERVAL_SECONDS,
};
use crate::nextcloud::provider::Provider;
use crate::storage::config::{
    account_id, default_sync_root_for, expanduser, normalize_remote_path, normalize_server_url,
    require_separate, AccountConfig, Config, ConfigError, ConfigStore, FolderConfig,
};
use crate::ui::remote_picker::{check_default_remote, listing_failure, RemotePicker};
use crate::util::i18n::t;

const WINDOW_TITLE: &str = "Add Account";

/// Callback invoked once an account has been created and persisted.
pub type SetupCompleteCallback = Rc<dyn Fn(AccountConfig)>;

/// Callbacks the setup wizard invokes during its lifecycle.
#[derive(Clone, Default)]
pub struct SetupCallbacks {
    /// Invoked with the freshly created (validated) account after the wizard
    /// finishes, so the application can start its runtime and refresh the
    /// sidebar.
    pub on_complete: Option<SetupCompleteCallback>,
}

/// A folder pair collected by the wizard, before validation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WizardFolder {
    local_root: String,
    remote_path: String,
    space_id: Option<String>,
}

/// Mutable flow state of the wizard, shared between the page handlers.
#[derive(Debug, Default)]
struct WizardState {
    provider: Provider,
    server: String,
    username: String,
    authentication_type: String,
    trust_invalid: bool,
    folders: Vec<WizardFolder>,
    /// Spaces discovered for an OpenCloud account: personal space, project
    /// spaces and received shares (issue #327).
    spaces: Vec<OpenCloudSpace>,
    /// Discovered OpenCloud space id used as the default for new folders.
    space_id: Option<String>,
    /// Whether the user accepted a download over the size threshold
    /// (issue #36); recorded on the persisted folders.
    size_confirmed: bool,
    /// The password this wizard stored, until its account exists.
    stored_credential: Option<StoredCredential>,
    /// Whether the user left the wizard (issue #404).
    closed: bool,
    /// Bumped on every sign-in, so that what the server says later about the
    /// previous account is ignored.
    sign_in: u64,
    /// Bumped on leaving the sign-in page: what was started there is void.
    visit: u64,
    /// Visit and account of the last password sent to the keyring.
    last_save: Option<(u64, String)>,
    /// Why the spaces could not be listed.
    space_refusal: Option<ApiError>,
}

/// A password in the keyring that no account uses yet.
#[derive(Debug)]
struct StoredCredential {
    account_id: String,
    /// The visit whose sign-in wrote it.
    visit: u64,
    /// The app password, when the server issued it for this sign-in.
    issued: Option<LoginFlowResult>,
}

/// What the polling timer should do at a given tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollDecision {
    /// Stop the timer (flow cancelled, session gone or budget exhausted).
    Stop,
    /// Keep the timer running but skip this round (a poll is in flight).
    Skip,
    /// Issue poll number N (the caller posts it in `gio::spawn_blocking`).
    Poll,
}

/// Live state of the browser sign-in flow (the Rust analogue of the Python
/// `LoginFlowV2` timer fields, minus the HTTP client which is created per
/// blocking call so nothing non-`Send` crosses threads).
#[derive(Debug, Default)]
struct BrowserFlowState {
    /// The initiated session (`poll.endpoint`/`token`/`login`), if any.
    start: Option<LoginFlowStart>,
    /// Monotonic token: bumped on every cancel so stale continuations of a
    /// previous flow (timers, in-flight polls, stores) become no-ops.
    generation: u64,
    /// Polls issued so far (the Python `_poll_count`).
    poll_count: usize,
    /// Whether a poll HTTP call is still pending (the Python
    /// `_poll_in_flight` guard against overlapping requests).
    poll_in_flight: bool,
}

impl BrowserFlowState {
    /// Cancel the flow and invalidate every pending continuation.
    fn cancel(&mut self) {
        self.generation += 1;
        self.start = None;
        self.poll_count = 0;
        self.poll_in_flight = false;
    }

    /// Decide (and account) what the timer tick at `generation` should do,
    /// replicating the Python `_poll` bookkeeping.
    fn begin_poll(&mut self, generation: u64) -> PollDecision {
        if self.generation != generation || self.start.is_none() {
            return PollDecision::Stop;
        }
        if self.poll_in_flight {
            return PollDecision::Skip;
        }
        self.poll_count += 1;
        if self.poll_count > MAX_POLLS {
            self.start = None;
            return PollDecision::Stop;
        }
        self.poll_in_flight = true;
        PollDecision::Poll
    }
}

/// Every widget the handlers need to reach across pages.
#[derive(Clone)]
struct SetupWidgets {
    provider_row: libadwaita::ComboRow,
    server_title: gtk4::Label,
    server_entry: libadwaita::EntryRow,
    trust_invalid: gtk4::CheckButton,
    server_error: gtk4::Label,
    auth_title: gtk4::Label,
    opencloud_hint: gtk4::Box,
    browser_group: libadwaita::PreferencesGroup,
    browser_row: libadwaita::ActionRow,
    waiting_box: gtk4::Box,
    login_url_label: gtk4::Label,
    username_entry: libadwaita::EntryRow,
    password_entry: libadwaita::PasswordEntryRow,
    auth_error: gtk4::Label,
    manual_button: gtk4::Button,
    folder_list: gtk4::ListBox,
    space_label: gtk4::Label,
    folder_error: gtk4::Label,
    finish_button: gtk4::Button,
}

impl SetupWidgets {
    fn new() -> Self {
        let provider_row = libadwaita::ComboRow::builder()
            .title(t("Sync provider"))
            .tooltip_text(t("Choose the synchronization provider"))
            .build();
        let model = gtk4::StringList::new(&["Nextcloud", "OpenCloud"]);
        provider_row.set_model(Some(&model));

        let server_title = title_label(t("Connect to Nextcloud"));
        let server_entry = libadwaita::EntryRow::new();
        server_entry.set_title(t("Nextcloud server URL"));
        server_entry.set_tooltip_text(Some(t("The address of your Nextcloud or OpenCloud server")));
        server_entry.set_text("https://");
        let trust_invalid =
            gtk4::CheckButton::with_label(t("Allow invalid or self-signed certificates"));
        trust_invalid.set_tooltip_text(Some(t(
            "This weakens connection security. Enable only for a server you trust.",
        )));
        let server_error = error_label("");

        let auth_title = title_label(t("Sign In"));
        let opencloud_hint = info_box(&format!(
            "{} {}",
            t("Create an App Token in the server web UI (account settings, App Tokens, + New) and paste it here. Your account password does not work for OpenCloud."),
            t("App Tokens expire, so choose a long duration."),
        ));
        opencloud_hint.set_visible(false);

        let browser_row = libadwaita::ActionRow::builder()
            .title(t("Sign in with browser"))
            .subtitle(t("Recommended. Supports two-factor authentication."))
            .tooltip_text(t("Sign in by authorizing the app in your browser"))
            .activatable(true)
            .build();
        let browser_icon = gtk4::Image::builder()
            .icon_name("web-browser-symbolic")
            .pixel_size(16)
            .build();
        browser_row.add_prefix(&browser_icon);
        let browser_next = gtk4::Image::builder()
            .icon_name("go-next-symbolic")
            .pixel_size(16)
            .build();
        browser_row.add_suffix(&browser_next);
        let browser_group = libadwaita::PreferencesGroup::new();
        browser_group.add(&browser_row);

        let waiting_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        waiting_box.set_visible(false);
        let spinner = gtk4::Spinner::new();
        spinner.set_spinning(true);
        spinner.set_halign(gtk4::Align::Center);
        waiting_box.append(&spinner);
        waiting_box.append(&centered_label(t(
            "Waiting for authorization in your browser…",
        )));
        let login_url_label = gtk4::Label::builder()
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .max_width_chars(40)
            .selectable(true)
            .halign(gtk4::Align::Center)
            .css_classes(["dim-label"])
            .build();
        waiting_box.append(&login_url_label);

        let username_entry = libadwaita::EntryRow::new();
        username_entry.set_title(t("Username"));
        username_entry.set_tooltip_text(Some(t("Your account user name")));
        let password_entry = libadwaita::PasswordEntryRow::new();
        password_entry.set_title(t("Password or app password"));
        password_entry.set_tooltip_text(Some(t("Your account password or app password")));
        let auth_error = error_label("");
        let manual_button = gtk4::Button::with_label(t("Sign In"));
        manual_button.add_css_class("suggested-action");

        let folder_list = gtk4::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk4::SelectionMode::None)
            .build();
        let space_label = dim_label("");
        space_label.set_visible(false);
        let folder_error = error_label("");
        let finish_button = gtk4::Button::with_label(t("Finish Setup"));
        finish_button.add_css_class("suggested-action");

        Self {
            provider_row,
            server_title,
            server_entry,
            trust_invalid,
            server_error,
            auth_title,
            opencloud_hint,
            browser_group,
            browser_row,
            waiting_box,
            login_url_label,
            username_entry,
            password_entry,
            auth_error,
            manual_button,
            folder_list,
            space_label,
            folder_error,
            finish_button,
        }
    }
}

/// Shared context every wizard handler needs (stack, widgets, state, stores).
#[derive(Clone)]
struct SetupContext {
    stack: gtk4::Stack,
    widgets: SetupWidgets,
    state: Rc<RefCell<WizardState>>,
    browser: Rc<RefCell<BrowserFlowState>>,
    config_store: ConfigStore,
    callbacks: SetupCallbacks,
    window: gtk4::Widget,
    on_close: Option<Rc<dyn Fn()>>,
    save_password: SavePassword,
    keyring: std::sync::Arc<KeyringTurns>,
}

/// What the keyring threads of the wizard share.
///
/// An app password is only revoked after checking, right then, that it is not
/// the one stored, or about to be stored, for any account. In doubt it stays:
/// a credential too many on the server does less harm than an account without
/// one (issue #514).
#[derive(Default)]
struct KeyringTurns {
    /// Held while the keyring is written or erased, one at a time.
    turn: std::sync::Mutex<()>,
    /// Visit of the last sign-in sent to the keyring: only that one writes.
    wanted: std::sync::atomic::AtomicU64,
    saved: std::sync::Mutex<SavedPasswords>,
    settled: std::sync::Condvar,
}

#[derive(Default)]
struct SavedPasswords {
    /// Saves that have not ended.
    queued: usize,
    /// What the wizard has written, by account id, and the visit that did.
    written: std::collections::HashMap<String, (u64, String)>,
}

impl KeyringTurns {
    fn saved(&self) -> std::sync::MutexGuard<'_, SavedPasswords> {
        self.saved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn turn(&self) -> std::sync::MutexGuard<'_, ()> {
        self.turn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A save counted in [`SavedPasswords::queued`] until it is dropped.
struct QueuedSave(std::sync::Arc<KeyringTurns>);

impl Drop for QueuedSave {
    fn drop(&mut self) {
        self.0.saved().queued -= 1;
        self.0.settled.notify_all();
    }
}

/// The account setup wizard: a stack-based multi-page widget embedded in the
/// main window (issue #97), instead of a separate window.
pub struct SetupWindow {
    toolbar: libadwaita::ToolbarView,
    context: SetupContext,
}

impl SetupWindow {
    /// Build the wizard content (already wired, not yet shown). `parent` is
    /// the main window, used as the transient parent for the wizard's dialogs.
    pub fn new(
        parent: &gtk4::Widget,
        config_store: ConfigStore,
        callbacks: SetupCallbacks,
        on_close: Option<Rc<dyn Fn()>>,
    ) -> Self {
        let toolbar = libadwaita::ToolbarView::new();
        let header = gtk4::HeaderBar::new();
        // Embedded in the main window (issue #97): the main window's header
        // already carries the window controls and the back arrow, so this bar
        // only shows the title and never duplicates minimize/close buttons.
        header.set_show_title_buttons(false);
        let title = gtk4::Label::builder()
            .label(t(WINDOW_TITLE))
            .css_classes(["title-4"])
            .build();
        header.set_title_widget(Some(&title));
        toolbar.add_top_bar(&header);

        let stack = gtk4::Stack::builder()
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .transition_duration(200)
            .build();
        toolbar.set_content(Some(&stack));

        let context = SetupContext {
            stack: stack.clone(),
            widgets: SetupWidgets::new(),
            state: Rc::new(RefCell::new(WizardState::default())),
            browser: Rc::new(RefCell::new(BrowserFlowState::default())),
            config_store,
            callbacks,
            window: parent.clone(),
            on_close,
            save_password: std::sync::Arc::new(CredentialsStore::set),
            keyring: Default::default(),
        };
        let context_for_pages = context.clone();
        build_welcome_page(&context_for_pages);
        build_server_page(&context_for_pages);
        build_authentication_page(&context_for_pages);
        build_folders_page(&context_for_pages);
        stack.set_visible_child_name("welcome");
        let ctx = context.clone();
        stack.connect_visible_child_name_notify(move |stack| {
            if stack.visible_child_name().as_deref() != Some("authentication") {
                leave_sign_in(&ctx);
            }
        });

        Self { toolbar, context }
    }

    /// The wizard content, to embed in the main window's stack.
    pub fn widget(&self) -> &libadwaita::ToolbarView {
        &self.toolbar
    }

    /// The wizard is gone: stop waiting for the browser, and forget the
    /// password of an account that was never created (issue #404).
    pub fn close(&self) {
        cancel_browser_flow(&self.context);
        let stored = {
            let mut state = self.context.state.borrow_mut();
            state.closed = true;
            state.stored_credential.take()
        };
        if let Some(stored) = stored {
            discard_credential(&self.context, stored);
        }
    }

    /// Present the wizard content (legacy helper kept for tests).
    pub fn present(&self) {
        self.toolbar.set_visible(true);
    }
}

#[cfg(test)]
impl SetupWindow {
    /// The wizard widgets, for smoke tests.
    fn widgets(&self) -> &SetupWidgets {
        &self.context.widgets
    }

    /// Re-run the provider-specific authentication layout for a provider.
    fn configure_authentication_for(&self, provider: Provider) {
        self.context.state.borrow_mut().provider = provider;
        configure_authentication(&self.context);
    }
}

// ---------------------------------------------------------------------------
// Page builders
// ---------------------------------------------------------------------------

fn build_welcome_page(ctx: &SetupContext) {
    let (page, content) = page();
    // AdwStatusPage embeds a GtkScrolledWindow, so a page short on vertical
    // space grew an unwanted scrollbar around the icon/title/description
    // (issue #80). This compact header never scrolls.
    let header = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(12)
        .vexpand(true)
        .valign(gtk4::Align::Center)
        .build();

    let icon = gtk4::Image::builder()
        .icon_name("io.github.gnacho.nextsync")
        .pixel_size(64)
        .halign(gtk4::Align::Center)
        .build();
    header.append(&icon);

    let title = gtk4::Label::builder()
        .label("NextSync")
        .css_classes(["title-2"])
        .halign(gtk4::Align::Center)
        .build();
    header.append(&title);

    let description = gtk4::Label::builder()
        .label(t(
            "A lightweight desktop synchronizer for Nextcloud and OpenCloud.",
        ))
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .max_width_chars(40)
        .halign(gtk4::Align::Center)
        .build();
    header.append(&description);

    content.append(&header);

    content.append(
        &dim_label(
            t("Your complete file tree will be stored physically on this computer and synchronized in both directions."),
        ),
    );

    let provider_group = libadwaita::PreferencesGroup::builder()
        .title(t("Provider"))
        .build();
    provider_group.add(&ctx.widgets.provider_row);
    content.append(&provider_group);

    let continue_button = gtk4::Button::with_label(t("Continue"));
    continue_button.set_tooltip_text(Some(t("Continue to the next step")));
    continue_button.add_css_class("suggested-action");
    continue_button.add_css_class("pill");
    continue_button.set_halign(gtk4::Align::Center);
    {
        let ctx = ctx.clone();
        continue_button.connect_clicked(move |_| {
            ctx.stack.set_visible_child_name("server");
        });
    }
    content.append(&continue_button);

    ctx.stack.add_named(&page, Some("welcome"));
}

fn build_server_page(ctx: &SetupContext) {
    let (page, content) = page();
    content.append(&ctx.widgets.server_title);
    content.append(&dim_label(t(
        "Enter the address you normally use to open the server in a browser.",
    )));

    let group = libadwaita::PreferencesGroup::new();
    group.add(&ctx.widgets.server_entry);
    group.add(&ctx.widgets.trust_invalid);
    content.append(&group);
    content.append(&ctx.widgets.server_error);

    let actions = action_box();
    actions.append(&back_button(&ctx.stack, "welcome"));
    let continue_button = gtk4::Button::with_label(t("Continue"));
    continue_button.set_tooltip_text(Some(t("Continue to the next step")));
    continue_button.add_css_class("suggested-action");
    {
        let ctx = ctx.clone();
        continue_button.connect_clicked(move |_| {
            let server = match normalize_server_url(&ctx.widgets.server_entry.text()) {
                Ok(server) => server,
                Err(error) => {
                    ctx.widgets.server_error.set_text(&error.localized());
                    return;
                }
            };
            let provider = provider_from_combo(&ctx.widgets.provider_row);
            {
                let mut state = ctx.state.borrow_mut();
                state.provider = provider;
                state.server = server.clone();
                state.trust_invalid = ctx.widgets.trust_invalid.is_active();
            }
            ctx.widgets.server_error.set_text("");
            configure_authentication(&ctx);
            ctx.stack.set_visible_child_name("authentication");
        });
    }
    actions.append(&continue_button);
    content.append(&actions);

    ctx.stack.add_named(&page, Some("server"));
}

fn build_authentication_page(ctx: &SetupContext) {
    let (page, content) = page();
    content.append(&ctx.widgets.auth_title);
    content.append(&ctx.widgets.opencloud_hint);

    content.append(&ctx.widgets.browser_group);
    {
        let ctx_for_browser = ctx.clone();
        ctx.widgets.browser_row.connect_activated(move |_| {
            browser_login(&ctx_for_browser);
        });
    }

    content.append(&ctx.widgets.waiting_box);
    let waiting_actions = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk4::Align::Center)
        .build();
    let copy = gtk4::Button::with_label(t("Copy Link"));
    copy.set_tooltip_text(Some(t("Copy the login link to the clipboard")));
    {
        let url_label = ctx.widgets.login_url_label.clone();
        copy.connect_clicked(move |_| {
            let url = url_label.text().to_string();
            if url.is_empty() {
                return;
            }
            if let Some(display) = gtk4::gdk::Display::default() {
                display.clipboard().set_text(&url);
            }
        });
    }
    waiting_actions.append(&copy);
    let reopen = gtk4::Button::with_label(t("Open Browser Again"));
    reopen.set_tooltip_text(Some(t("Open the login page in the browser again")));
    {
        let url_label = ctx.widgets.login_url_label.clone();
        reopen.connect_clicked(move |button| {
            let url = url_label.text().to_string();
            if !url.is_empty() {
                let window = crate::ui::open::window_of(button);
                crate::ui::open::open_url(window.as_ref(), &url);
            }
        });
    }
    waiting_actions.append(&reopen);
    let cancel = gtk4::Button::with_label(t("Cancel"));
    cancel.set_tooltip_text(Some(t("Cancel the browser sign-in")));
    {
        let ctx_for_cancel = ctx.clone();
        cancel.connect_clicked(move |_| {
            cancel_browser_flow(&ctx_for_cancel);
            ctx_for_cancel.widgets.waiting_box.set_visible(false);
        });
    }
    waiting_actions.append(&cancel);
    ctx.widgets.waiting_box.append(&waiting_actions);

    let manual_group = libadwaita::PreferencesGroup::builder()
        .title(t("Manual Sign In"))
        .build();
    manual_group.add(&ctx.widgets.username_entry);
    manual_group.add(&ctx.widgets.password_entry);
    content.append(&manual_group);
    content.append(&ctx.widgets.auth_error);

    let actions = action_box();
    actions.append(&back_button(&ctx.stack, "server"));
    let ctx_for_login = ctx.clone();
    let manual_button = ctx.widgets.manual_button.clone();
    manual_button.connect_clicked(move |_| {
        manual_login(&ctx_for_login);
    });
    actions.append(&manual_button);
    content.append(&actions);

    ctx.stack.add_named(&page, Some("authentication"));
}

fn build_folders_page(ctx: &SetupContext) {
    let (page, content) = page();
    content.append(&title_label(t("Synchronization Folders")));
    content.append(&dim_label(
        t("Choose the local folders to mirror from this account. You can add several, or finish now and add folders later from Settings."),
    ));
    content.append(&ctx.widgets.space_label);
    content.append(&ctx.widgets.folder_list);
    content.append(&ctx.widgets.folder_error);

    let add_list = gtk4::ListBox::builder()
        .css_classes(["boxed-list"])
        .selection_mode(gtk4::SelectionMode::None)
        .build();
    let add_row = libadwaita::ActionRow::builder()
        .title(t("Add Folder"))
        .subtitle(t("Mirror another local folder from this account"))
        .tooltip_text(t("Add a local folder to synchronize"))
        .activatable(true)
        .build();
    let add_icon = gtk4::Image::builder()
        .icon_name("folder-new-symbolic")
        .pixel_size(16)
        .build();
    add_row.add_prefix(&add_icon);
    let next = gtk4::Image::builder()
        .icon_name("go-next-symbolic")
        .pixel_size(16)
        .build();
    add_row.add_suffix(&next);
    add_list.append(&add_row);
    content.append(&add_list);

    let actions = action_box();
    actions.append(&back_button(&ctx.stack, "authentication"));
    // Issue #73: this is the last step. Signing in already happened on the
    // previous page, so the button finishes setup; with folders it opens the
    // first-sync review, without them it connects right away. The old
    // summary page in between only repeated what was just picked.
    let review = ctx.widgets.finish_button.clone();
    {
        let ctx = ctx.clone();
        review.connect_clicked(move |_| {
            start_syncing(&ctx);
        });
    }
    actions.append(&review);
    content.append(&actions);

    {
        let ctx = ctx.clone();
        add_row.connect_activated(move |_| {
            ctx.widgets.folder_error.set_text("");
            present_add_folder_dialog(&ctx, None, None);
        });
    }

    ctx.stack.add_named(&page, Some("folders"));
}

// ---------------------------------------------------------------------------
// Flow handlers
// ---------------------------------------------------------------------------

/// Re-label the authentication page widgets for the selected provider.
fn configure_authentication(ctx: &SetupContext) {
    let provider = ctx.state.borrow().provider;
    let opencloud = provider == Provider::OpenCloud;
    ctx.widgets.server_title.set_text(if opencloud {
        t("Connect to OpenCloud")
    } else {
        t("Connect to Nextcloud")
    });
    ctx.widgets.auth_title.set_text(if opencloud {
        t("Connect to OpenCloud")
    } else {
        t("Sign In")
    });
    ctx.widgets.password_entry.set_title(if opencloud {
        t("App Token")
    } else {
        t("Password or app password")
    });
    ctx.widgets.password_entry.set_tooltip_text(if opencloud {
        Some(t("Create an App Token in the server web UI: account settings, App Tokens, + New. Your account password does not work here."))
    } else {
        Some(t("Your account password or app password"))
    });
    ctx.widgets.opencloud_hint.set_visible(opencloud);
    // The browser flow is Nextcloud-only (OpenCloud has no login/v2 endpoint).
    if opencloud {
        cancel_browser_flow(ctx);
        ctx.widgets.waiting_box.set_visible(false);
    }
    ctx.widgets.browser_group.set_visible(!opencloud);
    ctx.widgets.manual_button.set_sensitive(true);
}

/// Validate the manual credentials, store them in the keyring and advance.
fn manual_login(ctx: &SetupContext) {
    let username = ctx.widgets.username_entry.text().trim().to_string();
    let password = ctx.widgets.password_entry.text().to_string();
    if username.is_empty() || password.is_empty() {
        ctx.widgets
            .auth_error
            .set_text(t("Enter a username and password or app password."));
        return;
    }
    ctx.widgets.manual_button.set_sensitive(false);
    ctx.widgets.auth_error.set_text(t("Checking account…"));

    let server = ctx.state.borrow().server.clone();
    let provider = ctx.state.borrow().provider;
    let visit = ctx.state.borrow().visit;
    let server_for_validate = server.clone();
    let username_for_validate = username.clone();
    let password_for_validate = password.clone();
    let validate = gio::spawn_blocking(move || {
        if provider == Provider::OpenCloud {
            NextcloudApi::new().validate_opencloud_credentials(
                &server_for_validate,
                &username_for_validate,
                &password_for_validate,
            )
        } else {
            NextcloudApi::new().validate_credentials(
                &server_for_validate,
                &username_for_validate,
                &password_for_validate,
            )
        }
    });

    let ctx = ctx.clone();
    glib::spawn_future_local(async move {
        let validation = match validate.await {
            Ok(result) => result,
            Err(_) => Err(ApiError::Transport),
        };
        if ctx.state.borrow().closed || ctx.state.borrow().visit != visit {
            return;
        }
        match validation {
            Ok(_display_name) => {
                let account_id = account_id(&server, &username);
                let id_for_store = account_id.clone();
                // Issue #267: reject a duplicate (server, username) before
                // touching the keyring, so a rejected add cannot overwrite
                // the password of the account that already exists.
                if account_exists(&ctx.config_store, &account_id) {
                    ctx.widgets.manual_button.set_sensitive(true);
                    ctx.widgets.auth_error.set_text(t(
                        "An account with the same server and username already exists.",
                    ));
                    return;
                }
                ctx.state.borrow_mut().username = username.clone();
                ctx.state.borrow_mut().authentication_type = "manual".to_string();
                let (visit, store) = start_save(&ctx, id_for_store, password.clone());
                let ctx_for_store = ctx.clone();
                glib::spawn_future_local(async move {
                    let stored = match store.await {
                        Ok(Some(result)) => result,
                        // A later sign-in took its place.
                        Ok(None) => return,
                        Err(_) => Err("the keyring call panicked".to_string()),
                    };
                    let left = ctx_for_store.state.borrow().visit != visit;
                    match stored {
                        Ok(()) => {
                            let stored = StoredCredential {
                                account_id,
                                visit,
                                issued: None,
                            };
                            if left {
                                discard_abandoned(&ctx_for_store, visit, stored);
                                return;
                            }
                            if !credential_stored(&ctx_for_store, stored) {
                                return;
                            }
                            if ctx_for_store.state.borrow().provider == Provider::OpenCloud {
                                start_space_discovery(
                                    &ctx_for_store,
                                    &server,
                                    &username,
                                    &password,
                                );
                            }
                        }
                        Err(_) if left => {}
                        Err(message) => {
                            ctx_for_store.widgets.manual_button.set_sensitive(true);
                            ctx_for_store.widgets.auth_error.set_text(
                                &t("Could not store the account password: {message}").replacen(
                                    "{message}",
                                    &message,
                                    1,
                                ),
                            );
                        }
                    }
                });
            }
            Err(error) => {
                ctx.widgets.manual_button.set_sensitive(true);
                ctx.widgets.auth_error.set_text(&sign_in_error_text(&error));
            }
        }
    });
}

/// Why a password sign-in failed.
fn sign_in_error_text(error: &ApiError) -> String {
    match error {
        ApiError::AuthRejected => t("The server rejected the account credentials.").to_string(),
        ApiError::Transport => t("Network error.").to_string(),
        _ => error.message(),
    }
}

/// The password is in the keyring: move on to the folders. Returns `false`
/// when the user left in the meantime, and then the password goes too.
fn credential_stored(ctx: &SetupContext, stored: StoredCredential) -> bool {
    if ctx.state.borrow().closed {
        discard_credential(ctx, stored);
        return false;
    }
    let account_id = stored.account_id.clone();
    let previous = {
        let mut state = ctx.state.borrow_mut();
        state.sign_in += 1;
        state.stored_credential.replace(stored)
    };
    match previous {
        // Signed in again as somebody else: nobody wants the first one.
        Some(previous) if previous.account_id != account_id => discard_credential(ctx, previous),
        // The same account: the keyring holds the new password by now, and
        // the server still takes the one it issued before (issue #514).
        Some(StoredCredential {
            issued: Some(issued),
            ..
        }) if account_unused(ctx, &account_id) => revoke_unused_password(ctx, issued),
        _ => {}
    }
    ctx.widgets.auth_error.set_text("");
    ctx.widgets.password_entry.set_text("");
    ctx.widgets.manual_button.set_sensitive(true);
    ctx.widgets.finish_button.set_sensitive(true);
    ctx.stack.set_visible_child_name("folders");
    true
}

/// Forget a password this wizard stored, unless an account uses it or the
/// configuration cannot tell.
fn discard_credential(ctx: &SetupContext, stored: StoredCredential) {
    let StoredCredential {
        account_id,
        visit,
        issued,
    } = stored;
    if !account_unused(ctx, &account_id) {
        return;
    }
    let (keyring, config_store) = (ctx.keyring.clone(), ctx.config_store.clone());
    std::thread::spawn(move || {
        {
            let _turn = keyring.turn();
            let newer = keyring
                .saved()
                .written
                .get(&account_id)
                .is_some_and(|(later, _)| *later > visit);
            // A later sign-in has written over it: that item is not ours.
            if !newer {
                if let Err(error) = CredentialsStore::delete(&account_id) {
                    eprintln!("Setup: could not delete the unused password: {error}");
                }
                keyring.saved().written.remove(&account_id);
            }
        }
        if let Some(issued) = issued {
            revoke_if_not_stored(&keyring, &config_store, &issued);
        }
    });
}

/// Whether the configuration says that no account has this id.
fn account_unused(ctx: &SetupContext, account_id: &str) -> bool {
    ctx.config_store
        .load()
        .is_ok_and(|config| config.accounts.iter().all(|item| item.id != account_id))
}

/// A password saved for a sign-in the user left while the keyring worked.
fn discard_abandoned(ctx: &SetupContext, visit: u64, stored: StoredCredential) {
    // Written over what the wizard holds: this is the password it holds now.
    let older = ctx
        .state
        .borrow()
        .stored_credential
        .as_ref()
        .is_some_and(|held| held.account_id == stored.account_id && held.visit < visit);
    if older {
        let previous = ctx.state.borrow_mut().stored_credential.replace(stored);
        if let Some(issued) = previous.and_then(|previous| previous.issued) {
            revoke_unused_password(ctx, issued);
        }
        return;
    }
    let replaced = {
        let state = ctx.state.borrow();
        let held = state
            .stored_credential
            .as_ref()
            .map(|held| &held.account_id);
        let coming = state
            .last_save
            .as_ref()
            .filter(|(later, _)| *later != visit);
        held == Some(&stored.account_id) || coming.is_some_and(|(_, id)| *id == stored.account_id)
    };
    // A later sign-in writes the same keyring item after this one.
    if !replaced {
        discard_credential(ctx, stored);
    } else if account_unused(ctx, &stored.account_id) {
        if let Some(issued) = stored.issued {
            revoke_unused_password(ctx, issued);
        }
    }
}

/// The user left the sign-in page: stop waiting for the browser, and drop
/// what a sign-in still under way brings (issue #512).
fn leave_sign_in(ctx: &SetupContext) {
    cancel_browser_flow(ctx);
    ctx.state.borrow_mut().visit += 1;
    ctx.widgets.waiting_box.set_visible(false);
    ctx.widgets.manual_button.set_sensitive(true);
    ctx.widgets.auth_error.set_text("");
}

// ---------------------------------------------------------------------------
// Browser sign-in flow (Login Flow v2)
// ---------------------------------------------------------------------------

/// Cancel the browser flow (timer continuations become no-ops).
fn cancel_browser_flow(ctx: &SetupContext) {
    ctx.browser.borrow_mut().cancel();
}

/// Start the browser sign-in: initiate the flow, open the login URL and let
/// the polling timer take over. Mirrors the Python `_browser_login`.
fn browser_login(ctx: &SetupContext) {
    cancel_browser_flow(ctx);
    ctx.widgets.auth_error.set_text("");
    ctx.widgets.login_url_label.set_text("");
    ctx.widgets.waiting_box.set_visible(true);

    let server = ctx.state.borrow().server.clone();
    let generation = ctx.browser.borrow().generation;
    let initiate = gio::spawn_blocking(move || LoginFlowV2::new().initiate(&server));

    let ctx = ctx.clone();
    glib::spawn_future_local(async move {
        let answer = initiate.await;
        // The refusal of an abandoned attempt must not end the current one.
        if ctx.browser.borrow().generation != generation {
            return;
        }
        let start = match answer {
            Ok(Ok(start)) => start,
            Ok(Err(error)) => {
                browser_flow_failed(&ctx, &error);
                return;
            }
            Err(_) => {
                browser_flow_failed(&ctx, &LoginFlowError::Transport);
                return;
            }
        };
        ctx.browser.borrow_mut().start = Some(start.clone());
        let window = crate::ui::open::window_of(&ctx.window);
        crate::ui::open::open_url(window.as_ref(), &start.login_url);
        ctx.widgets.login_url_label.set_text(&start.login_url);
        schedule_browser_poll(&ctx, generation);
    });
}

/// Install the recurring poll timer (one source per flow generation).
fn schedule_browser_poll(ctx: &SetupContext, generation: u64) {
    let ctx_for_poll = ctx.clone();
    glib::timeout_add_seconds_local(POLL_INTERVAL_SECONDS, move || {
        browser_poll_tick(&ctx_for_poll, generation)
    });
}

/// One timer tick: decide, issue the poll off-thread and keep waiting.
fn browser_poll_tick(ctx: &SetupContext, generation: u64) -> ControlFlow {
    let start = {
        let mut browser = ctx.browser.borrow_mut();
        match browser.begin_poll(generation) {
            PollDecision::Stop => {
                // The Python flow only stops by itself when the 20-minute
                // budget runs out; cancellation is user-driven.
                if browser.poll_count > MAX_POLLS {
                    drop(browser);
                    ctx.widgets.waiting_box.set_visible(false);
                    ctx.widgets
                        .auth_error
                        .set_text(t("Browser authorization expired after 20 minutes."));
                }
                return ControlFlow::Break;
            }
            PollDecision::Skip => return ControlFlow::Continue,
            PollDecision::Poll => browser.start.clone(),
        }
        .expect("begin_poll only issues polls with a live session")
    };

    let poll = gio::spawn_blocking(move || LoginFlowV2::new().poll(&start));
    let ctx = ctx.clone();
    glib::spawn_future_local(async move {
        let outcome = poll.await;
        // Checked after the answer: the flow may be cancelled while it is on
        // its way, and then nobody wants the password it brings.
        if ctx.browser.borrow().generation != generation {
            if let Ok(Ok(PollOutcome::Authorized(result))) = outcome {
                revoke_unused_password(&ctx, result);
            }
            return;
        }
        ctx.browser.borrow_mut().poll_in_flight = false;
        match outcome {
            Ok(Ok(PollOutcome::Pending)) => {}
            Ok(Ok(PollOutcome::Authorized(result))) => browser_flow_succeeded(&ctx, result),
            // The Python ignores transport failures during polling (a flaky
            // network just skips one round) and so does this driver.
            Ok(Err(LoginFlowError::Transport)) => {}
            Ok(Err(error)) => browser_flow_failed(&ctx, &error),
            Err(_) => eprintln!("Setup: the browser sign-in poll panicked"),
        }
    });
    ControlFlow::Continue
}

/// Whether the account is already configured.
fn account_exists(store: &ConfigStore, account_id: &str) -> bool {
    store
        .load()
        .map(|config| config.accounts.iter().any(|item| item.id == account_id))
        .unwrap_or(false)
}

/// Save a password off the main loop. It voids any other sign-in under way,
/// so the last one is the only one still to be written: `None` for a save that
/// a later one voided before its turn.
fn start_save(
    ctx: &SetupContext,
    account_id: String,
    password: String,
) -> (u64, gio::JoinHandle<Option<Result<(), String>>>) {
    use std::sync::atomic::Ordering::SeqCst;
    let visit = {
        let mut state = ctx.state.borrow_mut();
        state.visit += 1;
        state.last_save = Some((state.visit, account_id.clone()));
        state.visit
    };
    let keyring = ctx.keyring.clone();
    keyring.wanted.store(visit, SeqCst);
    keyring.saved().queued += 1;
    let queued = QueuedSave(keyring.clone());
    let save = ctx.save_password.clone();
    let store = gio::spawn_blocking(move || {
        let _queued = queued;
        let _turn = keyring.turn();
        if keyring.wanted.load(SeqCst) != visit {
            return None;
        }
        let result = save(&account_id, &password).map_err(|error| error.to_string());
        if result.is_ok() {
            keyring
                .saved()
                .written
                .insert(account_id, (visit, password));
        }
        Some(result)
    });
    (visit, store)
}

/// Best effort: take back an app password the server issued and the app is not
/// going to store.
fn revoke_unused_password(ctx: &SetupContext, issued: LoginFlowResult) {
    let (keyring, config_store) = (ctx.keyring.clone(), ctx.config_store.clone());
    std::thread::spawn(move || revoke_if_not_stored(&keyring, &config_store, &issued));
}

/// Revoke, unless the password may be in use. Blocks until no save is left.
fn revoke_if_not_stored(
    keyring: &KeyringTurns,
    config_store: &ConfigStore,
    issued: &LoginFlowResult,
) {
    let written = keyring
        .settled
        .wait_while(keyring.saved(), |saved| saved.queued > 0)
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .written
        .values()
        .any(|(_, password)| *password == issued.app_password);
    if written {
        return;
    }
    let Ok(config) = config_store.load() else {
        return;
    };
    let free = config.accounts.iter().all(|account| {
        CredentialsStore::get_for_account(&account.id, &account.server_url, &account.login_name)
            .is_ok_and(|stored| stored.as_deref() != Some(issued.app_password.as_str()))
    });
    if !free {
        return;
    }
    if let Err(error) = NextcloudApi::new().revoke_app_password(
        &issued.server,
        &issued.login_name,
        &issued.app_password,
    ) {
        eprintln!("Setup: could not revoke the unused app password: {error}");
    }
}

/// The user authorized the app: adopt the credentials and store the secret.
fn browser_flow_succeeded(ctx: &SetupContext, result: LoginFlowResult) {
    cancel_browser_flow(ctx);
    ctx.widgets.waiting_box.set_visible(false);
    let server = match normalize_server_url(&result.server) {
        Ok(server) => server,
        Err(error) => {
            ctx.widgets.auth_error.set_text(&error.localized());
            return;
        }
    };
    let account_id = account_id(&server, &result.login_name);
    // Issue #396: as in the manual path, before the keyring is touched.
    if account_exists(&ctx.config_store, &account_id) {
        ctx.widgets.auth_error.set_text(t(
            "An account with the same server and username already exists.",
        ));
        revoke_unused_password(ctx, result);
        return;
    }
    {
        let mut state = ctx.state.borrow_mut();
        state.server = server.clone();
        state.username = result.login_name.clone();
        state.authentication_type = "browser".to_string();
    }
    ctx.widgets
        .auth_error
        .set_text(t("Saving account securely…"));
    let (visit, store) = start_save(ctx, account_id.clone(), result.app_password.clone());

    let ctx = ctx.clone();
    glib::spawn_future_local(async move {
        let stored = match store.await {
            Ok(Some(result)) => result,
            // A later sign-in took its place before it was written.
            Ok(None) => return revoke_unused_password(&ctx, result),
            Err(_) => Err("the keyring call panicked".to_string()),
        };
        let left = ctx.state.borrow().visit != visit;
        match stored {
            Ok(()) => {
                let issued = Some(result);
                let stored = StoredCredential {
                    account_id,
                    visit,
                    issued,
                };
                if left {
                    discard_abandoned(&ctx, visit, stored);
                } else {
                    credential_stored(&ctx, stored);
                }
            }
            // Nobody is going to store it.
            Err(_) if left => revoke_unused_password(&ctx, result),
            Err(message) => {
                // A password sign-in this one voided left the button off.
                ctx.widgets.manual_button.set_sensitive(true);
                ctx.widgets.auth_error.set_text(
                    &t("Could not store the account password: {message}").replacen(
                        "{message}",
                        &message,
                        1,
                    ),
                );
            }
        }
    });
}

/// The flow failed: cancel it and surface the (translated) error.
fn browser_flow_failed(ctx: &SetupContext, error: &LoginFlowError) {
    cancel_browser_flow(ctx);
    ctx.widgets.waiting_box.set_visible(false);
    ctx.widgets.auth_error.set_text(&error.message());
}

/// Discover the OpenCloud spaces in the background and remember the first one.
///
/// The spaces come from the LibreGraph listing
/// (`NextcloudApi::list_opencloud_spaces`).
fn start_space_discovery(ctx: &SetupContext, server: &str, username: &str, password: &str) {
    let server = server.to_string();
    let username = username.to_string();
    let password = password.to_string();
    let discovery = gio::spawn_blocking(move || {
        NextcloudApi::new().list_opencloud_spaces(&server, &username, &password)
    });
    let ctx = ctx.clone();
    let sign_in = ctx.state.borrow().sign_in;
    glib::spawn_future_local(async move {
        let answer = discovery.await;
        if ctx.state.borrow().sign_in != sign_in {
            return;
        }
        let (spaces, refusal) = match answer {
            Ok(Ok(spaces)) => (spaces, None),
            Ok(Err(error)) => (Vec::new(), Some(error)),
            Err(_) => (Vec::new(), None),
        };
        // The personal space is the sane default; a received share is only
        // used when the account has nothing else (issue #327).
        let default_index = default_opencloud_space_index(&spaces, None);
        let space_id = spaces.get(default_index).map(|space| space.id.clone());
        let default_name = spaces
            .iter()
            .find(|space| Some(&space.id) == space_id.as_ref())
            .map(|space| space.label());
        {
            let mut state = ctx.state.borrow_mut();
            state.spaces = spaces;
            state.space_id = space_id;
            state.space_refusal = refusal;
        }
        update_space_label(&ctx, default_name.as_deref());
    });
}

/// Show an inline error on the folders page (used when the Add Folder
/// dialog cannot even open).
fn present_folder_error(ctx: &SetupContext, message: &str) {
    ctx.widgets.folder_error.set_text(message);
}

fn update_space_label(ctx: &SetupContext, default_space_name: Option<&str>) {
    match default_space_name {
        Some(name) => {
            ctx.widgets
                .space_label
                .set_text(&t("Default space: {name}").replace("{name}", name));
            ctx.widgets.space_label.set_visible(true);
        }
        None => {
            ctx.widgets.space_label.set_text(&listing_failure(
                ctx.state.borrow().space_refusal.as_ref(),
                t("No space discovered for this account. Sign in again to retry the discovery."),
            ));
            ctx.widgets.space_label.set_visible(true);
        }
    }
}

/// Present the Add Folder dialog. `previous`/`error` re-open a failed attempt
/// with the typed values and an inline message (the AlertDialog closes on
/// response, so errors are shown in the rebuilt dialog).
fn present_add_folder_dialog(
    ctx: &SetupContext,
    previous: Option<(String, String)>,
    error: Option<String>,
) {
    let provider = ctx.state.borrow().provider;
    let opencloud = provider == Provider::OpenCloud;
    let spaces = ctx.state.borrow().spaces.clone();
    let discovered_space = ctx.state.borrow().space_id.clone();
    if opencloud && spaces.is_empty() {
        // The engine requires a space id; without one the folder cannot
        // sync, so block the dialog instead of accepting a doomed folder.
        let message = listing_failure(
            ctx.state.borrow().space_refusal.as_ref(),
            t("No OpenCloud space was discovered for this account. Sign in again to retry the discovery."),
        );
        present_folder_error(ctx, &message);
        return;
    }
    let reopened = previous.is_some();
    let (previous_local, previous_remote) = previous.unwrap_or_default();
    let local_default = if previous_local.is_empty() {
        default_sync_root_for(ctx.state.borrow().provider)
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

    let local_entry = libadwaita::EntryRow::new();
    local_entry.set_title(t("Local folder"));
    local_entry.set_text(&local_default);
    let choose = gtk4::Button::builder()
        .icon_name("folder-open-symbolic")
        .valign(gtk4::Align::Center)
        .css_classes(["flat"])
        .build();
    let entry_for_picker = local_entry.clone();
    choose.connect_clicked(move |button| {
        choose_local_folder(button, entry_for_picker.clone(), provider);
    });
    local_entry.add_suffix(&choose);
    entry_box.append(&local_entry);

    // OpenCloud folders mirror one space. Received shares are spaces of their
    // own, named after the original resource (issue #327), and the row sits
    // right above the remote folder it narrows (issue #333).
    let space_combo = if opencloud {
        let combo = libadwaita::ComboRow::new();
        combo.set_title(t("Space"));
        let model = gtk4::StringList::new(&[]);
        for space in &spaces {
            model.append(&crate::ui::opencloud_space_choice_label(space));
        }
        combo.set_model(Some(&model));
        let default_index = default_opencloud_space_index(&spaces, discovered_space.as_deref());
        combo.set_selected(default_index as u32);
        entry_box.append(&combo);
        Some(combo)
    } else {
        None
    };

    let remote_entry = libadwaita::EntryRow::new();
    remote_entry.set_title(t("Remote folder (optional, default /)"));
    // With folders already added, "/" would hold them: propose nothing.
    let nothing_added = ctx.state.borrow().folders.is_empty();
    remote_entry.set_text(if previous_remote.is_empty() && nothing_added {
        "/"
    } else {
        &previous_remote
    });
    // Existing remote folders as a list (issue #82), with the manual entry as
    // the source of truth for new paths.
    let configured = ctx
        .state
        .borrow()
        .folders
        .iter()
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

    match space_combo.as_ref() {
        Some(combo) => {
            let (server, username) = {
                let state = ctx.state.borrow();
                (state.server.clone(), state.username.clone())
            };
            let spaces_for_change = spaces.clone();
            let picker_for_change = picker.clone();
            let status_for_change = picker_status.clone();
            let server_for_change = server.clone();
            let username_for_change = username.clone();
            combo.connect_selected_notify(move |combo| {
                let space = spaces_for_change
                    .get(combo.selected() as usize)
                    .map(|space| space.id.clone());
                populate_wizard_space_picker(
                    &server_for_change,
                    &username_for_change,
                    space.as_deref(),
                    &picker_for_change,
                    &status_for_change,
                );
            });
            let default_space = spaces
                .get(combo.selected() as usize)
                .map(|space| space.id.clone());
            populate_wizard_space_picker(
                &server,
                &username,
                default_space.as_deref(),
                &picker,
                &picker_status,
            );
        }
        None => populate_wizard_remote_picker(ctx, &picker, &picker_status),
    }

    if let Some(message) = error {
        entry_box.append(&error_label(&message));
    }

    dialog.set_extra_child(Some(&entry_box));
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("add", t("Add"));
    dialog.set_response_appearance("add", libadwaita::ResponseAppearance::Suggested);

    let window = ctx.window.clone();
    let ctx = ctx.clone();
    dialog.connect_response(None, move |_dialog, response| {
        if response != "add" {
            return;
        }
        let local_root = local_entry.text().to_string();
        let remote_text = remote_entry.text().to_string();
        let provider = ctx.state.borrow().provider;
        let chosen_space = space_combo
            .as_ref()
            .and_then(|combo| {
                let index = combo.selected();
                if index == u32::MAX {
                    return None;
                }
                spaces.get(index as usize).map(|space| space.id.clone())
            })
            .or_else(|| ctx.state.borrow().space_id.clone());
        let folder =
            validate_add_folder(provider, &local_root, &remote_text, chosen_space.as_deref())
                .and_then(|folder| {
                    let typed = &ctx.state.borrow().folders;
                    let configured: Vec<_> = typed
                        .iter()
                        .map(|f| (f.remote_path.clone(), f.space_id.clone()))
                        .collect();
                    let space = folder.space_id.as_deref();
                    check_default_remote(&remote_text, &folder.remote_path, &configured, space)?;
                    check_typed_folder(&ctx.config_store, typed, &folder.local_root)
                        .map(|()| folder)
                        .map_err(|error| error.localized())
                });
        match folder {
            Ok(folder) => {
                ctx.state.borrow_mut().folders.push(folder.clone());
                append_folder_row(&ctx, &folder);
                ctx.widgets.folder_error.set_text("");
            }
            Err(message) => {
                present_add_folder_dialog(&ctx, Some((local_root, remote_text)), Some(message));
            }
        }
    });
    dialog.present(Some(&window));
}

fn append_folder_row(ctx: &SetupContext, folder: &WizardFolder) {
    let remote_label = if folder.remote_path.is_empty() {
        "/"
    } else {
        folder.remote_path.as_str()
    };
    let row = crate::ui::plain_row(&crate::util::paths::fold_home(&folder.local_root));
    // The folded path is for display; the absolute one stays a tooltip
    // away (issue #75). The remote name drops its leading slash too
    // (issue #91).
    row.set_tooltip_text(Some(&folder.local_root));
    row.set_subtitle(&t("Remote: {remote}").replacen(
        "{remote}",
        remote_label.trim_start_matches('/'),
        1,
    ));
    let icon = gtk4::Image::builder()
        .icon_name("folder-symbolic")
        .pixel_size(16)
        .build();
    row.add_prefix(&icon);
    let remove = gtk4::Button::builder()
        .icon_name("user-trash-symbolic")
        .valign(gtk4::Align::Center)
        .tooltip_text(t("Remove folder"))
        .css_classes(["flat"])
        .build();
    let list = ctx.widgets.folder_list.clone();
    let row_for_remove = row.clone();
    let local_root = folder.local_root.clone();
    let state = ctx.state.clone();
    remove.connect_clicked(move |_| {
        list.remove(&row_for_remove);
        state
            .borrow_mut()
            .folders
            .retain(|item| item.local_root != local_root);
    });
    row.add_suffix(&remove);
    ctx.widgets.folder_list.append(&row);
}

/// Ask the server whether the remote side of `folder` has files, and how big
/// it is (issue #36).
fn check_remote(
    api: &NextcloudApi,
    provider: Provider,
    server: &str,
    username: &str,
    password: &str,
    folder: &WizardFolder,
) -> RemoteCheck {
    let path = folder.remote_path.as_str();
    if provider == Provider::OpenCloud {
        // The Nextcloud files/ tree does not exist there.
        let space = folder.space_id.as_deref().map(str::trim)?;
        if space.is_empty() {
            return None;
        }
        let has_children = api
            .probe_opencloud_space(server, username, password, space, path)
            .ok()?;
        let size = api.opencloud_space_size(server, username, password, space, path);
        return Some((has_children, size.ok().flatten()));
    }
    let has_children = api.probe_remote(server, username, password, path).ok()?;
    let size = api.remote_size(server, username, password, path);
    Some((has_children, size.ok().flatten()))
}

/// Start synchronization: without folders it finishes immediately; otherwise
/// it checks every remote folder and asks for the first-sync confirmation.
fn start_syncing(ctx: &SetupContext) {
    if ctx.state.borrow().folders.is_empty() {
        finish_setup(ctx);
        return;
    }
    let (server, username, provider, folders) = {
        let state = ctx.state.borrow();
        (
            state.server.clone(),
            state.username.clone(),
            state.provider,
            state.folders.clone(),
        )
    };
    ctx.widgets.finish_button.set_sensitive(false);
    let account_id = account_id(&server, &username);
    let server_for_probe = server.clone();
    let username_for_probe = username.clone();
    let folders_for_probe = folders.clone();
    let probe = gio::spawn_blocking(move || -> Vec<RemoteCheck> {
        let (server, username) = (server_for_probe, username_for_probe);
        let Ok(Some(password)) = CredentialsStore::get_for_account(&account_id, &server, &username)
        else {
            return vec![None; folders_for_probe.len()];
        };
        let api = NextcloudApi::new();
        folders_for_probe
            .iter()
            .map(|folder| check_remote(&api, provider, &server, &username, &password, folder))
            .collect()
    });
    let ctx = ctx.clone();
    let sign_in = ctx.state.borrow().sign_in;
    glib::spawn_future_local(async move {
        let checks = probe.await.unwrap_or_else(|_| vec![None]);
        // The button belongs to the new sign-in by now.
        if ctx.state.borrow().sign_in != sign_in {
            return;
        }
        ctx.widgets.finish_button.set_sensitive(true);
        // The user left, or went back a page, while the server answered.
        if ctx.state.borrow().closed || ctx.stack.visible_child_name().as_deref() != Some("folders")
        {
            return;
        }
        // The page stays usable: what was checked may no longer be the list.
        // An emptied one is not a request to finish without folders.
        let current = ctx.state.borrow().folders.clone();
        if current != folders {
            if !current.is_empty() {
                start_syncing(&ctx);
            }
            return;
        }
        let local_empty = folders
            .iter()
            .all(|folder| local_folder_is_empty(&folder.local_root));
        let (remote_empty, remote_size) = combine_remote_checks(&checks);
        present_first_sync_dialog(
            &ctx,
            &server,
            &username,
            local_empty,
            remote_empty,
            remote_size,
        );
    });
}

fn present_first_sync_dialog(
    ctx: &SetupContext,
    server: &str,
    username: &str,
    local_empty: bool,
    remote_empty: Option<bool>,
    remote_size: Option<u64>,
) {
    let account = format!("{username}@{server}");
    let (count, folder_label) = {
        let state = ctx.state.borrow();
        (state.folders.len(), folders_short_names(&state.folders))
    };
    // Issue #35: the review also inspects the local roots for engine
    // journals, so a previously synchronized folder is always confirmed and
    // a merge of two populated trees is stated explicitly.
    let journal_names = {
        let state = ctx.state.borrow();
        let mut names: Vec<String> = state
            .folders
            .iter()
            .flat_map(|folder| {
                crate::core::sync_safety::stale_artifact_names(&expanduser(&folder.local_root))
            })
            .collect();
        names.sort();
        names.dedup();
        names
    };
    let facts = crate::core::sync_safety::FirstSyncFacts {
        local_empty,
        remote_empty,
        remote_size,
        journal_names,
    };
    // Issue #36: the confirmation threshold lives in the general settings.
    let threshold_bytes = size_threshold_bytes(&ctx.config_store);
    let size_target = ctx
        .state
        .borrow()
        .folders
        .iter()
        .map(|folder| folder.local_root.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let oversized = crate::core::sync_safety::first_sync_warnings(&facts, threshold_bytes)
        .contains(&crate::core::sync_safety::FirstSyncWarning::Oversized);
    let body = first_sync_body(&account, count, &folder_label, local_empty, remote_empty);
    let local_roots: Vec<String> = ctx
        .state
        .borrow()
        .folders
        .iter()
        .map(|folder| folder.local_root.clone())
        .collect();
    let ctx_for_decision = ctx.clone();
    let on_decision = Rc::new(move |fresh: crate::ui::safety_review::FreshStart| {
        for root in &local_roots {
            crate::ui::safety_review::apply_fresh_start(root, fresh);
        }
        // The user explicitly accepted the large download (issue #36).
        if oversized {
            ctx_for_decision.state.borrow_mut().size_confirmed = true;
        }
        finish_setup(&ctx_for_decision);
    });
    let ctx_for_cancel = ctx.clone();
    crate::ui::safety_review::present_first_sync_review(
        ctx.window.upcast_ref::<gtk4::Widget>(),
        crate::ui::safety_review::FirstSyncReview {
            title: t("Start Synchronizing?"),
            base_body: &body,
            facts: &facts,
            threshold_bytes,
            size_target: &size_target,
            cancel_label: t("Back to setup"),
        },
        on_decision,
        Rc::new(move || ctx_for_cancel.stack.set_visible_child_name("folders")),
    );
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

/// Create the local roots, persist the account and the TLS trust choice, then
/// invoke `on_complete` with the validated account and close the wizard.
fn finish_setup(ctx: &SetupContext) {
    let (provider, server, username, authentication_type, folders, trust_invalid, size_confirmed) = {
        let state = ctx.state.borrow();
        (
            state.provider,
            state.server.clone(),
            state.username.clone(),
            state.authentication_type.clone(),
            state.folders.clone(),
            state.trust_invalid,
            state.size_confirmed,
        )
    };
    for folder in &folders {
        let _ = std::fs::create_dir_all(expanduser(&folder.local_root));
    }
    let account = match build_account(
        provider,
        &server,
        &username,
        &authentication_type,
        &folders,
        size_confirmed,
    ) {
        Ok(account) => account,
        Err(error) => {
            eprintln!("Setup: could not build the account: {error}");
            return;
        }
    };
    match ctx.config_store.add_account(&account) {
        Ok(account_id) => {
            ctx.state.borrow_mut().stored_credential = None;
            if let Err(error) = persist_config(&ctx.config_store, |config| {
                config.network.trust_invalid_certificates = trust_invalid;
            }) {
                eprintln!("Setup: could not save network settings: {error}");
            }
            if let Some(validated) = ctx.config_store.account(&account_id).ok().flatten() {
                if let Some(callback) = &ctx.callbacks.on_complete {
                    callback(validated);
                }
            }
            if let Some(on_close) = &ctx.on_close {
                on_close();
            }
        }
        Err(error) => {
            let dialog = libadwaita::AlertDialog::new(
                Some(t("Could Not Add the Account")),
                Some(&error.localized()),
            );
            dialog.add_response("ok", t("OK"));
            dialog.present(Some(&ctx.window));
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Build the validated account from the wizard inputs.
///
/// Mirrors what `ConfigStore::add_account` re-validates (normalized server,
/// trimmed login, recomputed account id); the folder ids are left empty and
/// recomputed by the store's validation.
fn build_account(
    provider: Provider,
    server: &str,
    username: &str,
    authentication_type: &str,
    folders: &[WizardFolder],
    size_confirmed: bool,
) -> Result<AccountConfig, ConfigError> {
    let server_url = normalize_server_url(server)?;
    let login_name = username.trim().to_string();
    let mut folder_configs = Vec::new();
    for folder in folders {
        let root = expanduser(&folder.local_root);
        if !root.is_absolute() {
            return Err(ConfigError::new(
                "The local synchronization folder must be absolute.",
            ));
        }
        let local_root = root.to_string_lossy().into_owned();
        let remote_path = normalize_remote_path(&folder.remote_path)?;
        let space_id = if provider == Provider::OpenCloud {
            let trimmed = folder.space_id.as_deref().map(str::trim).unwrap_or("");
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        } else {
            None
        };
        folder_configs.push(FolderConfig {
            id: String::new(),
            local_root,
            remote_path,
            space_id,
            size_confirmed,
        });
    }
    Ok(AccountConfig {
        id: account_id(&server_url, &login_name),
        server_url,
        login_name,
        authentication_type: authentication_type.to_string(),
        provider,
        folders: folder_configs,
        ..AccountConfig::default()
    })
}

/// Normalize one Add Folder dialog submission into a [`WizardFolder`].
///
/// `space_id` is the space discovered for the account (OpenCloud only); it
/// is not user-editable: without a discovered space the dialog is blocked
/// upstream, so an `Ok` folder for OpenCloud always carries one.
fn validate_add_folder(
    provider: Provider,
    local_root: &str,
    remote_text: &str,
    space_id: Option<&str>,
) -> Result<WizardFolder, String> {
    let root = expanduser(local_root);
    if !root.is_absolute() {
        return Err(t("Choose an absolute local folder.").to_string());
    }
    let remote_path = normalize_remote_path(remote_text).map_err(|error| error.localized())?;
    let space_id = if provider == Provider::OpenCloud {
        let trimmed = space_id.unwrap_or("").trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    } else {
        None
    };
    Ok(WizardFolder {
        local_root: root.to_string_lossy().into_owned(),
        remote_path,
        space_id,
    })
}

/// Check a local folder against the configured ones and against the ones typed
/// so far, which are not in the configuration yet.
fn check_typed_folder(
    store: &ConfigStore,
    typed: &[WizardFolder],
    local_root: &str,
) -> Result<(), ConfigError> {
    store.check_local_root_free(local_root)?;
    let typed = typed.iter().map(|folder| folder.local_root.as_str());
    require_separate(typed, local_root)
}

/// Comma-separated base names of the local folders (Python `", ".join(...)`).
fn folders_short_names(folders: &[WizardFolder]) -> String {
    folders
        .iter()
        .filter_map(|folder| std::path::Path::new(&folder.local_root).file_name())
        .filter_map(|name| name.to_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The first-sync confirmation body, replicating the Python wording.
///
/// The catalog stores the whole sentence as a `{account}`/`{count}`/`{folders}`
/// (and `{conflict}`) template, so the translation is looked up first and the
/// placeholders substituted afterwards; in English `t` is the identity and
/// the output matches the source template verbatim.
fn first_sync_body(
    account: &str,
    count: usize,
    folders: &str,
    local_empty: bool,
    remote_empty: Option<bool>,
) -> String {
    let Some(remote_empty) = remote_empty else {
        let template = t("Connect {account} and start syncing {count} folder(s) ({folders}) now?");
        let body = fill_first_sync_template(template, account, count, folders);
        // With local files, the merge warning of the review says it.
        return if local_empty {
            format!("{body} {}", t("The remote folder could not be checked."))
        } else {
            body
        };
    };
    let template = if local_empty && remote_empty {
        t("Connect {account} and start syncing {count} folder(s) ({folders}) now? Both sides are empty; synchronization will keep them in sync as empty mirrors.")
    } else if local_empty {
        t("Connect {account} and start syncing {count} folder(s) ({folders}) now? The remote folders already contain files; they will be downloaded.")
    } else if remote_empty {
        t("Connect {account} and start syncing {count} folder(s) ({folders}) now? The local folders already contain files; they will be uploaded.")
    } else {
        t("Connect {account} and start syncing {count} folder(s) ({folders}) now? Files that changed on both sides will be preserved as {conflict} (Nextcloud conflicted copy <date>).<ext>.")
    };
    fill_first_sync_template(template, account, count, folders).replacen("{conflict}", "{name}", 1)
}

/// Substitute the first-sync template placeholders.
fn fill_first_sync_template(template: &str, account: &str, count: usize, folders: &str) -> String {
    template
        .replacen("{account}", account, 1)
        .replacen("{count}", &count.to_string(), 1)
        .replacen("{folders}", folders, 1)
}

// ---------------------------------------------------------------------------
// Widget helpers
// ---------------------------------------------------------------------------

/// The wizard page shell: a top-aligned `Clamp`-wrapped content column.
fn page() -> (gtk4::Box, gtk4::Box) {
    let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    let clamp = libadwaita::Clamp::builder()
        .maximum_size(480)
        .tightening_threshold(360)
        .vexpand(true)
        .build();
    let content = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(18)
        .margin_top(36)
        .margin_bottom(36)
        .margin_start(18)
        .margin_end(18)
        .build();
    clamp.set_child(Some(&content));
    outer.append(&clamp);
    (outer, content)
}

fn action_box() -> gtk4::Box {
    gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(12)
        .homogeneous(true)
        .build()
}

fn back_button(stack: &gtk4::Stack, page: &'static str) -> gtk4::Button {
    let button = gtk4::Button::with_label(t("Back"));
    button.set_tooltip_text(Some(t("Go back to the previous step")));
    let stack = stack.clone();
    button.connect_clicked(move |_| stack.set_visible_child_name(page));
    button
}

fn title_label(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .xalign(0.0)
        .css_classes(["title-1"])
        .build()
}

fn dim_label(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .css_classes(["dim-label"])
        .build()
}

/// A wrap-aware centered label (the waiting-box texts).
fn centered_label(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .build()
}

/// An informational bubble: an info icon beside a wrap-aware hint, so
/// guidance is visible without being confused with an error.
fn info_box(text: &str) -> gtk4::Box {
    let box_container = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    let icon = gtk4::Image::builder()
        .icon_name("dialog-information-symbolic")
        .pixel_size(16)
        .valign(gtk4::Align::Start)
        .build();
    let label = gtk4::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .css_classes(["dim-label"])
        .build();
    box_container.append(&icon);
    box_container.append(&label);
    box_container
}

fn error_label(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .css_classes(["error"])
        .build()
}

fn provider_from_combo(row: &libadwaita::ComboRow) -> Provider {
    if row.selected() == 1 {
        Provider::OpenCloud
    } else {
        Provider::Nextcloud
    }
}

/// Resolve the password the wizard should use to list remote folders.
///
/// After a successful sign-in (browser or manual) the wizard clears the
/// password field and stores the secret in the credential store, so the
/// picker must read it back from there (issue #147, the same source the
/// Settings remote picker uses) and never from the now-empty field. Returns
/// `Ok(Some(password))` when credentials are available, `Ok(None)` when they
/// are simply absent, and `Err` when the store is locked or unreachable.
fn wizard_remote_picker_password(
    server: &str,
    username: &str,
) -> Result<Option<String>, CredentialError> {
    if server.is_empty() || username.is_empty() {
        return Ok(None);
    }
    CredentialsStore::get_for_account(&account_id(server, username), server, username)
}

/// List the remote folders for the wizard's picker (issue #82), resolving the
/// password from the credential store (issue #147).
///
/// Kept synchronous and API-injectable so tests can drive it with a fake
/// transport without a live server: it is exactly the logic the async
/// [`populate_wizard_remote_picker`] runs off the main loop.
fn fetch_wizard_remote_folders(
    api: &NextcloudApi,
    server: &str,
    username: &str,
) -> Result<Vec<String>, Option<ApiError>> {
    let password = wizard_remote_picker_password(server, username)
        .ok()
        .flatten()
        .ok_or(None)?;
    api.list_remote_folders(server, username, &password)
        .map_err(Some)
}

/// Fill the wizard's remote-folder dropdown with the top-level folders of one
/// OpenCloud space.
///
/// The password is read back from the credential store, exactly like the
/// Nextcloud listing, and the WebDAV work runs off the main loop.
fn populate_wizard_space_picker(
    server: &str,
    username: &str,
    space_id: Option<&str>,
    picker: &RemotePicker,
    status: &gtk4::Label,
) {
    let server = server.to_string();
    let username = username.to_string();
    let space = space_id.map(str::to_string);
    let space_for_marks = space.clone();
    let picker = picker.clone();
    let status = status.clone();
    let handle = gio::spawn_blocking(move || -> Result<Vec<String>, Option<ApiError>> {
        let space = space.ok_or(None)?;
        let password = wizard_remote_picker_password(&server, &username)
            .ok()
            .flatten()
            .ok_or(None)?;
        NextcloudApi::new()
            .list_opencloud_space_folders(&server, &username, &password, &space)
            .map_err(Some)
    });
    glib::spawn_future_local(async move {
        let answer = handle.await.unwrap_or(Err(None));
        match answer {
            Ok(folders) => {
                let message = picker.fill(&folders, space_for_marks.as_deref());
                picker.report(&status, message);
            }
            // The dialog stays usable: the manual entry is the source of
            // truth, an empty list just offers no shortcuts.
            Err(error) => {
                picker.fill(&[], space_for_marks.as_deref());
                let generic = t("Could not list the remote folders.");
                picker.report(&status, &listing_failure(error.as_ref(), generic));
            }
        }
    });
}

/// Fill the wizard's remote-folder dropdown with the server's existing
/// folders (issue #82). The credentials come from the wizard itself: the
/// user signed in on the previous page but the account is not persisted
/// yet, so the secret is read back from the keyring (issue #147). Nextcloud
/// only; the OpenCloud wizard keeps the manual entry until its listing
/// lands.
fn populate_wizard_remote_picker(ctx: &SetupContext, picker: &RemotePicker, status: &gtk4::Label) {
    let (server, username) = {
        let state = ctx.state.borrow();
        (state.server.clone(), state.username.clone())
    };
    let picker = picker.clone();
    let status = status.clone();
    let handle = gio::spawn_blocking(move || {
        fetch_wizard_remote_folders(&NextcloudApi::new(), &server, &username)
    });
    glib::spawn_future_local(async move {
        let Ok(folders) = handle.await else {
            return;
        };
        match folders {
            Ok(folders) => {
                let message = picker.fill(&folders, None);
                picker.report(&status, message);
            }
            // The dialog stays usable: the manual entry is the source of
            // truth, an empty list just offers no shortcuts.
            Err(error) => {
                let generic = t("Could not list the remote folders.");
                picker.report(&status, &listing_failure(error.as_ref(), generic));
            }
        }
    });
}

/// Present a folder chooser and write the selection into the entry row.
fn choose_local_folder(button: &gtk4::Button, entry: libadwaita::EntryRow, provider: Provider) {
    let title = match provider {
        Provider::OpenCloud => t("Choose OpenCloud Folder"),
        Provider::Nextcloud => t("Choose NextCloud Folder"),
    };
    crate::ui::file_chooser::choose_folder(button, entry, title);
}

/// Load → mutate → save the top-level configuration.
fn persist_config(
    store: &ConfigStore,
    mutate: impl FnOnce(&mut Config),
) -> Result<(), ConfigError> {
    let mut config = store.load()?;
    mutate(&mut config);
    store.save(&config)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nextcloud::api::CERTIFICATE_MESSAGE;
    use crate::nextcloud::credentials::seed_cache_for_tests;
    use crate::util::i18n::{reset_locale, set_locale, Locale};
    use std::cell::RefCell;
    use std::rc::Rc;
    use tempfile::tempdir;

    // ---- pure helpers ------------------------------------------------------

    #[test]
    fn build_account_builds_nextcloud_account() {
        let account = build_account(
            Provider::Nextcloud,
            "https://cloud.example.com",
            "alice",
            "manual",
            &[WizardFolder {
                local_root: "/tmp/nsync-wizard".to_string(),
                remote_path: "/Docs/".to_string(),
                space_id: Some("space:should-be-dropped".to_string()),
            }],
            false,
        )
        .unwrap();
        assert_eq!(account.provider, Provider::Nextcloud);
        assert_eq!(account.server_url, "https://cloud.example.com");
        assert_eq!(account.login_name, "alice");
        assert_eq!(account.authentication_type, "manual");
        assert_eq!(account.folders.len(), 1);
        assert_eq!(account.folders[0].remote_path, "/Docs");
        assert_eq!(account.folders[0].space_id, None);
        assert!(!account.folders[0].size_confirmed);
        assert_eq!(account.id, account_id("https://cloud.example.com", "alice"));
    }

    #[test]
    fn build_account_opencloud_keeps_space_id_and_trims() {
        let account = build_account(
            Provider::OpenCloud,
            "https://open.example.com",
            "bob",
            "manual",
            &[WizardFolder {
                local_root: "/tmp/nsync-oc".to_string(),
                remote_path: String::new(),
                space_id: Some(" space:42 ".to_string()),
            }],
            true,
        )
        .unwrap();
        assert_eq!(account.provider, Provider::OpenCloud);
        assert_eq!(account.folders[0].space_id.as_deref(), Some("space:42"));
        assert_eq!(account.folders[0].remote_path, "");
        assert!(account.folders[0].size_confirmed);
    }

    #[test]
    fn build_account_blank_space_id_maps_to_none() {
        let account = build_account(
            Provider::OpenCloud,
            "https://open.example.com",
            "bob",
            "manual",
            &[WizardFolder {
                local_root: "/tmp/nsync-oc2".to_string(),
                remote_path: "/".to_string(),
                space_id: Some("   ".to_string()),
            }],
            false,
        )
        .unwrap();
        assert_eq!(account.folders[0].space_id, None);
        assert_eq!(account.folders[0].remote_path, "");
    }

    #[test]
    fn build_account_rejects_invalid_server_and_relative_local_root() {
        assert!(build_account(
            Provider::Nextcloud,
            "example.com",
            "alice",
            "manual",
            &[],
            false
        )
        .is_err());
        let relative = build_account(
            Provider::Nextcloud,
            "https://cloud.example.com",
            "alice",
            "manual",
            &[WizardFolder {
                local_root: "relative".to_string(),
                remote_path: String::new(),
                space_id: None,
            }],
            false,
        );
        assert!(relative.is_err());
    }

    #[test]
    fn validate_add_folder_normalizes_inputs() {
        set_locale(Locale::English);
        let folder =
            validate_add_folder(Provider::Nextcloud, "/tmp/nsync-wz", "/Docs/", None).unwrap();
        assert_eq!(folder.local_root, "/tmp/nsync-wz");
        assert_eq!(folder.remote_path, "/Docs");
        assert_eq!(folder.space_id, None);
        let error = validate_add_folder(Provider::Nextcloud, "relative", "/", None).unwrap_err();
        assert!(error.contains("absolute"));
        reset_locale();
    }

    #[test]
    fn validate_add_folder_keeps_the_discovered_space_id() {
        let folder = validate_add_folder(
            Provider::OpenCloud,
            "/tmp/nsync-oc",
            "/",
            Some(" space:42 "),
        )
        .unwrap();
        assert_eq!(folder.space_id.as_deref(), Some("space:42"));
        assert_eq!(folder.remote_path, "");
        let missing =
            validate_add_folder(Provider::OpenCloud, "/tmp/nsync-oc2", "/", None).unwrap();
        assert_eq!(missing.space_id, None);
        // Nextcloud ignores the discovered space entirely.
        let nextcloud =
            validate_add_folder(Provider::Nextcloud, "/tmp/nsync-nc", "/", Some("space:42"))
                .unwrap();
        assert_eq!(nextcloud.space_id, None);
    }

    #[test]
    fn a_typed_folder_must_be_separate_from_the_others() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let root = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let folder = |local_root: String| WizardFolder {
            local_root,
            remote_path: "/".to_string(),
            space_id: None,
        };
        let typed = [folder(root("one")), folder(root("two/deep"))];

        for name in ["one", "one/", "one/inside", "two"] {
            assert!(check_typed_folder(&store, &typed, &root(name)).is_err());
        }
        check_typed_folder(&store, &typed, &root("three")).unwrap();

        let mut account = AccountConfig {
            server_url: "https://cloud.example.com".to_string(),
            login_name: "alice".to_string(),
            ..AccountConfig::default()
        };
        account.folders.push(FolderConfig {
            id: String::new(),
            local_root: root("three"),
            remote_path: "/".to_string(),
            space_id: None,
            size_confirmed: false,
        });
        store.add_account(&account).unwrap();
        assert!(check_typed_folder(&store, &typed, &root("three/inside")).is_err());
    }

    #[test]
    fn local_folder_is_empty_detects_emptiness() {
        let dir = tempdir().unwrap();
        assert!(local_folder_is_empty(dir.path().to_str().unwrap()));
        std::fs::create_dir(dir.path().join(".nextsync")).unwrap();
        assert!(local_folder_is_empty(dir.path().to_str().unwrap()));
        std::fs::write(dir.path().join("file.txt"), "x").unwrap();
        assert!(!local_folder_is_empty(dir.path().to_str().unwrap()));
        assert!(!local_folder_is_empty("/nonexistent-path-xyz"));
    }

    #[test]
    fn folders_short_names_joins_folder_names() {
        let folders = vec![
            WizardFolder {
                local_root: "/tmp/A".to_string(),
                remote_path: String::new(),
                space_id: None,
            },
            WizardFolder {
                local_root: "/tmp/B".to_string(),
                remote_path: String::new(),
                space_id: None,
            },
        ];
        assert_eq!(folders_short_names(&folders), "A, B");
    }

    #[test]
    fn first_sync_body_both_empty() {
        set_locale(Locale::English);
        let body = first_sync_body(
            "alice@https://cloud.example.com",
            1,
            "NextCloud",
            true,
            Some(true),
        );
        assert_eq!(
            body,
            "Connect alice@https://cloud.example.com and start syncing 1 folder(s) (NextCloud) now? Both sides are empty; synchronization will keep them in sync as empty mirrors."
        );
        reset_locale();
    }

    #[test]
    fn first_sync_body_local_empty_downloads() {
        set_locale(Locale::English);
        let body = first_sync_body(
            "alice@https://cloud.example.com",
            1,
            "NextCloud",
            true,
            Some(false),
        );
        assert_eq!(
            body,
            "Connect alice@https://cloud.example.com and start syncing 1 folder(s) (NextCloud) now? The remote folders already contain files; they will be downloaded."
        );
        reset_locale();
    }

    #[test]
    fn first_sync_body_remote_empty_uploads() {
        set_locale(Locale::English);
        let body = first_sync_body(
            "alice@https://cloud.example.com",
            1,
            "NextCloud",
            false,
            Some(true),
        );
        assert_eq!(
            body,
            "Connect alice@https://cloud.example.com and start syncing 1 folder(s) (NextCloud) now? The local folders already contain files; they will be uploaded."
        );
        reset_locale();
    }

    #[test]
    fn first_sync_body_both_populated_mentions_conflicts() {
        set_locale(Locale::English);
        let body = first_sync_body(
            "bob@https://cloud.example.com",
            2,
            "A, B",
            false,
            Some(false),
        );
        assert_eq!(
            body,
            "Connect bob@https://cloud.example.com and start syncing 2 folder(s) (A, B) now? Files that changed on both sides will be preserved as {name} (Nextcloud conflicted copy <date>).<ext>."
        );
        reset_locale();
    }

    // ---- i18n --------------------------------------------------------------

    #[test]
    fn wizard_title_translates_to_spanish_and_back() {
        set_locale(Locale::Spanish);
        assert_eq!(t(WINDOW_TITLE), "Añadir cuenta");
        assert_eq!(t("Start Synchronizing?"), "¿Empezar a sincronizar?");
        set_locale(Locale::English);
        assert_eq!(t(WINDOW_TITLE), "Add Account");
        assert_eq!(t("Start Synchronizing?"), "Start Synchronizing?");
        reset_locale();
    }

    #[test]
    fn first_sync_body_translates_the_catalog_template() {
        set_locale(Locale::Spanish);
        let body = first_sync_body(
            "alice@https://cloud.example.com",
            2,
            "A, B",
            true,
            Some(false),
        );
        assert_eq!(
            body,
            "¿Conectar alice@https://cloud.example.com y empezar a sincronizar 2 carpeta(s) (A, B)? Las carpetas remotas ya contienen archivos; se descargarán."
        );
        let conflict = first_sync_body(
            "bob@https://cloud.example.com",
            1,
            "Docs",
            false,
            Some(false),
        );
        assert!(conflict.starts_with("¿Conectar bob@https://cloud.example.com"));
        assert!(conflict
            .contains("se conservarán como {name} (Nextcloud conflicted copy <date>).<ext>."));
        set_locale(Locale::English);
        reset_locale();
    }

    // ---- browser sign-in state ----------------------------------------------

    fn live_browser_state() -> BrowserFlowState {
        BrowserFlowState {
            start: Some(LoginFlowStart {
                poll_endpoint: "https://cloud.example.com/index.php/login/v2/poll".to_string(),
                poll_token: "token".to_string(),
                login_url: "https://cloud.example.com/index.php/login/v2/flow/X".to_string(),
            }),
            ..BrowserFlowState::default()
        }
    }

    #[test]
    fn begin_poll_issues_polls_for_the_live_generation() {
        let mut state = live_browser_state();
        assert_eq!(state.begin_poll(0), PollDecision::Poll);
        assert_eq!(state.poll_count, 1);
        assert!(state.poll_in_flight);
        // Overlapping ticks are skipped while a poll is in flight.
        assert_eq!(state.begin_poll(0), PollDecision::Skip);
        state.poll_in_flight = false;
        assert_eq!(state.begin_poll(0), PollDecision::Poll);
        assert_eq!(state.poll_count, 2);
    }

    #[test]
    fn begin_poll_stops_for_a_stale_generation() {
        let mut state = live_browser_state();
        state.cancel();
        assert_eq!(state.begin_poll(0), PollDecision::Stop);
        assert_eq!(state.generation, 1);
        assert!(state.start.is_none());
    }

    #[test]
    fn begin_poll_expires_after_the_twenty_minute_budget() {
        let mut state = live_browser_state();
        state.poll_in_flight = false;
        state.poll_count = MAX_POLLS;
        assert_eq!(state.begin_poll(0), PollDecision::Stop);
        assert!(
            state.start.is_none(),
            "the session must be dropped on expiry"
        );
        // A fresh flow starts counting from zero.
        let mut fresh = live_browser_state();
        assert_eq!(fresh.begin_poll(0), PollDecision::Poll);
        assert_eq!(fresh.poll_count, 1);
    }

    #[test]
    fn begin_poll_stops_without_a_session() {
        let mut state = BrowserFlowState::default();
        assert_eq!(state.begin_poll(0), PollDecision::Stop);
    }

    #[test]
    fn browser_flow_messages_translate_to_spanish() {
        set_locale(Locale::Spanish);
        assert_eq!(
            t("Browser authorization expired after 20 minutes."),
            "La autorización del navegador caducó tras 20 minutos."
        );
        assert_eq!(
            t("Could not store the account password: {message}").replacen("{message}", "locked", 1),
            "No se pudo guardar la contraseña de la cuenta: locked"
        );
        assert_eq!(
            t("Browser sign-in was cancelled."),
            "Se canceló el inicio de sesión con el navegador."
        );
        set_locale(Locale::English);
        reset_locale();
    }

    // ---- GTK smoke --------------------------------------------------------

    #[test]
    fn wizard_add_folder_skips_the_folders_already_added() {
        use crate::ui::test_helpers::{dav_server, entry_row, label_texts, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let server = dav_server(&["Docs", "Photos"]);
            seed_cache_for_tests(&account_id(&server, "alice"), "secret");
            let parent = libadwaita::Window::new();
            let dir = tempdir().unwrap();
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                ConfigStore::with_path(dir.path().join("settings.json")),
                SetupCallbacks::default(),
                None,
            );
            {
                let mut state = window.context.state.borrow_mut();
                state.server = server;
                state.username = "alice".to_string();
                state.folders.push(WizardFolder {
                    local_root: "/tmp/nsync-wizard-docs".to_string(),
                    remote_path: "/Docs".to_string(),
                    space_id: None,
                });
            }
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            present_add_folder_dialog(&window.context, None, None);
            let root = parent.upcast_ref::<gtk4::Widget>();
            let remote = entry_row(root, "Remote folder");
            pump_until(|| !remote.text().is_empty());

            assert_eq!(remote.text(), "Photos");
            assert!(label_texts(root).contains(&"Already synced".to_string()));
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn opencloud_sign_in_says_the_app_token_expires() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let parent = gtk4::Window::new();
            let dir = tempdir().unwrap();
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                ConfigStore::with_path(dir.path().join("settings.json")),
                SetupCallbacks::default(),
                None,
            );
            let hint = window.widgets().opencloud_hint.clone();
            let texts = crate::ui::test_helpers::label_texts(hint.upcast_ref());
            assert!(texts
                .iter()
                .any(|text| text.ends_with("App Tokens expire, so choose a long duration.")));
            window.configure_authentication_for(Provider::Nextcloud);
            assert!(!hint.is_visible());
            reset_locale();
        });
    }

    /// Open the wizard's Add Folder with `added` folders already typed, on a
    /// fake server listing `Docs` and `Photos`, and wait for the list.
    fn open_wizard_add_folder(
        provider: Provider,
        added: &[(&str, Option<&str>)],
        previous: Option<(String, String)>,
    ) -> (libadwaita::Window, SetupWindow, libadwaita::EntryRow) {
        use crate::ui::test_helpers::{dav_server, entry_row, label_texts, pump_until};
        libadwaita::init().unwrap();
        set_locale(Locale::English);
        let server = dav_server(&["Docs", "Photos"]);
        seed_cache_for_tests(&account_id(&server, "alice"), "secret");
        let parent = libadwaita::Window::new();
        let dir = tempdir().unwrap();
        let window = SetupWindow::new(
            parent.upcast_ref::<gtk4::Widget>(),
            ConfigStore::with_path(dir.path().join("settings.json")),
            SetupCallbacks::default(),
            None,
        );
        {
            let mut state = window.context.state.borrow_mut();
            state.provider = provider;
            state.server = server;
            state.username = "alice".to_string();
            if provider == Provider::OpenCloud {
                state.spaces = ["one", "two"]
                    .map(|id| OpenCloudSpace {
                        id: id.to_string(),
                        display_name: None,
                        kind: crate::nextcloud::api::OpenCloudSpaceKind::Project,
                    })
                    .to_vec();
            }
            state.folders = added
                .iter()
                .map(|(remote, space)| WizardFolder {
                    local_root: format!("/tmp/nsync-wizard{remote}"),
                    remote_path: remote.to_string(),
                    space_id: space.map(str::to_string),
                })
                .collect();
        }
        present_add_folder_dialog(&window.context, previous, None);
        let root = parent.clone().upcast::<gtk4::Widget>();
        let remote = entry_row(&root, "Remote folder");
        pump_until(|| label_texts(&root).contains(&"Photos".to_string()));
        reset_locale();
        (parent, window, remote)
    }

    #[test]
    fn wizard_proposes_nothing_when_every_folder_is_synced() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            let added = [("/Docs", None), ("/Photos", None)];
            let (window, _wizard, remote) =
                open_wizard_add_folder(Provider::Nextcloud, &added, None);
            assert_eq!(remote.text(), "");
            assert!(crate::ui::test_helpers::label_texts(window.upcast_ref())
                .contains(&"No remote folder is left unsynced.".to_string()));
            window.destroy();
        });
    }

    #[test]
    fn reopened_wizard_dialog_keeps_the_typed_remote_folder() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            let previous = Some(("/tmp/nsync-reopen".to_string(), "mine".to_string()));
            let (window, _wizard, remote) =
                open_wizard_add_folder(Provider::Nextcloud, &[], previous);
            assert_eq!(remote.text(), "mine");
            window.destroy();
        });
    }

    #[test]
    fn wizard_marks_only_the_chosen_opencloud_space() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            let added = [("/Docs", Some("two"))];
            let (window, _wizard, remote) =
                open_wizard_add_folder(Provider::OpenCloud, &added, None);
            assert_eq!(remote.text(), "Docs");
            window.destroy();
        });
    }

    #[test]
    fn refused_listing_is_said_in_the_wizard_dialog() {
        use crate::ui::test_helpers::{dav_server, label_texts, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            // A folder named "<" leaves the server's XML broken.
            let server = dav_server(&["<"]);
            seed_cache_for_tests(&account_id(&server, "alice"), "secret");
            let parent = libadwaita::Window::new();
            let dir = tempdir().unwrap();
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                ConfigStore::with_path(dir.path().join("settings.json")),
                SetupCallbacks::default(),
                None,
            );
            {
                let mut state = window.context.state.borrow_mut();
                state.server = server;
                state.username = "alice".to_string();
            }
            present_add_folder_dialog(&window.context, None, None);
            let root = parent.clone().upcast::<gtk4::Widget>();
            let said = || label_texts(&root).contains(&"Could not list the remote folders.".into());
            pump_until(said);
            assert!(said(), "{:?}", label_texts(&root));
            parent.destroy();
            reset_locale();
        });
    }

    /// Press "Add" in the wizard with an empty remote folder, after `added`,
    /// and return the remote paths the wizard holds then.
    fn wizard_add_with_empty_remote(
        provider: Provider,
        added: &[(&str, Option<&str>)],
    ) -> (Vec<String>, String) {
        use crate::ui::test_helpers::{descendants, label_texts};
        let (parent, wizard, remote) = open_wizard_add_folder(provider, added, None);
        remote.set_text("");
        set_locale(Locale::English);
        descendants(parent.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<libadwaita::AlertDialog>().ok())
            .expect("no dialog")
            .emit_by_name::<()>("response", &[&"add"]);
        let said = label_texts(parent.upcast_ref()).join("\n");
        let folders = wizard.context.state.borrow().folders.clone();
        parent.destroy();
        reset_locale();
        (folders.into_iter().map(|f| f.remote_path).collect(), said)
    }

    #[test]
    fn wizard_refuses_an_empty_remote_that_would_overlap() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            let (remotes, said) =
                wizard_add_with_empty_remote(Provider::Nextcloud, &[("/Docs", None)]);
            assert_eq!(remotes, ["/Docs"]);
            assert!(said.contains("would overlap"), "{said}");
        });
    }

    #[test]
    fn wizard_takes_an_empty_remote_as_the_root_when_nothing_overlaps() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            assert_eq!(
                wizard_add_with_empty_remote(Provider::Nextcloud, &[]).0,
                [""]
            );
        });
    }

    #[test]
    fn wizard_ignores_folders_of_another_space_for_an_empty_remote() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let context = glib::MainContext::default();
            let _guard = context.acquire().unwrap();
            // The dialog opens on space "one".
            let added = [("/Docs", Some("two"))];
            let (remotes, _) = wizard_add_with_empty_remote(Provider::OpenCloud, &added);
            assert_eq!(remotes, ["/Docs", ""]);
        });
    }

    #[test]
    fn setup_window_construction_smoke() {
        crate::ui::test_helpers::gtk_smoke(|| {
            // The ambient environment is Spanish (LANG=es_ES.UTF-8); pin the
            // locale on the GTK worker thread so the title assertion is
            // deterministic.
            set_locale(Locale::English);
            let parent = gtk4::Window::new();
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                store,
                SetupCallbacks::default(),
                None,
            );
            let _ = window.widget();
            reset_locale();
        });
    }

    fn find_button(widget: &gtk4::Widget, label: &str) -> Option<gtk4::Button> {
        if let Ok(button) = widget.clone().downcast::<gtk4::Button>() {
            if button.label().as_deref() == Some(label) {
                return Some(button);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(button) = find_button(&widget, label) {
                return Some(button);
            }
            child = widget.next_sibling();
        }
        None
    }

    /// Issue #468.
    #[test]
    fn open_browser_again_passes_the_window() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let parent = gtk4::Window::new();
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                store,
                SetupCallbacks::default(),
                None,
            );
            parent.set_child(Some(window.widget()));
            window
                .widgets()
                .login_url_label
                .set_text("https://cloud.example.com/login");
            let button = find_button(window.widget().upcast_ref(), "Open Browser Again")
                .expect("the waiting page offers it");
            crate::ui::open::recorded::take();

            button.emit_clicked();

            assert_eq!(
                crate::ui::open::recorded::take(),
                vec![(
                    "https://cloud.example.com/login".to_string(),
                    Some(parent.clone())
                )]
            );
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn browser_sign_in_row_is_present_for_nextcloud() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let parent = gtk4::Window::new();
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                store,
                SetupCallbacks::default(),
                None,
            );
            let widgets = window.widgets();
            assert_eq!(widgets.browser_row.title().as_str(), "Sign in with browser");
            assert_eq!(
                widgets.browser_row.subtitle().unwrap_or_default().as_str(),
                "Recommended. Supports two-factor authentication."
            );
            assert!(widgets.browser_row.is_activatable());
            assert!(widgets.browser_group.get_visible());
            assert!(!widgets.waiting_box.get_visible());
            assert_eq!(widgets.login_url_label.text().as_str(), "");
            reset_locale();
        });
    }

    #[test]
    fn browser_sign_in_row_is_hidden_for_opencloud() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let parent = gtk4::Window::new();
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                store,
                SetupCallbacks::default(),
                None,
            );
            window.configure_authentication_for(Provider::OpenCloud);
            assert!(!window.widgets().browser_group.get_visible());
            assert!(!window.widgets().waiting_box.get_visible());
            // Switching back restores the row.
            window.configure_authentication_for(Provider::Nextcloud);
            assert!(window.widgets().browser_group.get_visible());
            reset_locale();
        });
    }

    #[test]
    fn login_url_label_is_ellipsized_and_keeps_the_full_url() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let parent = gtk4::Window::new();
            let dir = tempdir().unwrap();
            let store = ConfigStore::with_path(dir.path().join("settings.json"));
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                store,
                SetupCallbacks::default(),
                None,
            );
            let label = window.widgets().login_url_label.clone();
            assert_eq!(label.ellipsize(), gtk4::pango::EllipsizeMode::End);
            assert!(
                label.max_width_chars() > 0,
                "the login URL label must not stretch the window"
            );
            assert!(!label.wraps(), "wrapping defeats ellipsis");
            assert!(label.is_selectable());
            // The whole URL stays on the widget so "Copy Link" (which reads
            // `label.text()`) copies the complete link even when truncated.
            let url = "https://cloud.example.com/index.php/login/v2/flow?token=AVeryLongTokenValue";
            label.set_text(url);
            assert_eq!(label.text().as_str(), url);
            reset_locale();
        });
    }

    // ---- remote-folder picker (issue #147) --------------------------------

    /// One recorded request: the `METHOD URL` line plus the headers.
    type RecordedRequest = (String, Vec<(String, String)>);

    /// A fake WebDAV transport serving a `207` multistatus (like the real
    /// server) and recording the requests, so the picker can be exercised
    /// without a live Nextcloud instance.
    struct FakeWebDav {
        status: u16,
        body: Vec<u8>,
        requests: Rc<RefCell<Vec<RecordedRequest>>>,
    }

    impl FakeWebDav {
        fn new(status: u16, body: &[u8]) -> Self {
            Self {
                status,
                body: body.to_vec(),
                requests: Rc::new(RefCell::new(Vec::new())),
            }
        }
    }

    impl crate::nextcloud::api::HttpClient for FakeWebDav {
        fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            _body: Option<&[u8]>,
        ) -> Result<crate::nextcloud::api::HttpResponse, crate::nextcloud::api::ApiError> {
            self.requests.borrow_mut().push((
                format!("{method} {url}"),
                headers
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
            ));
            Ok(crate::nextcloud::api::HttpResponse {
                status: self.status,
                body: self.body.clone(),
            })
        }
    }

    /// A root listing with two real folders (plus the root itself), so the
    /// picker has something to offer.
    const WIZARD_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/nacho/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/nacho/Documents/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/nacho/Photos/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    /// Issue #147: after a browser (or manual) sign-in the wizard clears the
    /// password field and keeps the secret only in the credential store, so
    /// the picker must resolve the password from there, not from the widget,
    /// or the folder listing is never even attempted. This seeds the store
    /// (what `CredentialsStore::set` does on a successful sign-in) and proves
    /// the listing is reached and returned.
    #[test]
    fn wizard_picker_lists_remote_folders_from_stored_credentials() {
        let server = "https://wizard.example.net";
        let username = "nacho";
        let password = "app-password";
        seed_cache_for_tests(&account_id(server, username), password);

        let webdav = FakeWebDav::new(207, WIZARD_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(webdav));
        let folders = fetch_wizard_remote_folders(&api, server, username)
            .expect("stored credentials must resolve the picker password");
        assert_eq!(
            folders,
            vec!["/Documents".to_string(), "/Photos".to_string()]
        );
    }

    /// The pre-fix symptom, pinned: when the picker cannot resolve any
    /// password (the cleared widget field, or a store without a secret), it
    /// never calls the server and the dropdown stays empty. The dialog keeps
    /// working because the manual entry remains the source of truth.
    #[test]
    fn wizard_picker_without_credentials_never_lists_and_stays_empty() {
        let server = "https://wizard-no-creds.example.net";
        let username = "nobody";
        let webdav = FakeWebDav::new(207, WIZARD_PROPFIND);
        let requests = webdav.requests.clone();
        let api = NextcloudApi::with_http(Box::new(webdav));
        let folders = fetch_wizard_remote_folders(&api, server, username);
        assert!(
            folders.is_err(),
            "no password in the store → no listing, dropdown stays empty"
        );
        assert!(
            !requests.borrow().iter().any(|(request, _)| {
                request == "PROPFIND https://wizard-no-creds.example.net/remote.php/dav/files/nobody/"
            }),
            "without a password the picker must not even reach the server"
        );
    }

    /// The store lookup short-circuits on a blank server or login, so the
    /// picker never attempts a keyring call with garbage.
    #[test]
    fn wizard_picker_password_returns_none_for_blank_server_or_login() {
        let resolved = wizard_remote_picker_password("", "nacho").unwrap();
        assert!(resolved.is_none());
        let resolved = wizard_remote_picker_password("https://x.example.net", "").unwrap();
        assert!(resolved.is_none());
    }

    // ---- issue #396: app passwords nobody is going to store ------------------

    /// A local server that reports each request line. The login poll is held
    /// until `answer` is sent.
    fn login_server() -> (
        String,
        std::sync::mpsc::Receiver<String>,
        std::sync::mpsc::Sender<()>,
    ) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (lines, received) = std::sync::mpsc::channel();
        let (answer, held) = std::sync::mpsc::channel::<()>();
        let server = url.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    request.push(byte[0]);
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let line = request.lines().next().unwrap_or_default().to_string();
                let length: usize = request
                    .lines()
                    .find_map(|header| {
                        let header = header.to_ascii_lowercase();
                        header.strip_prefix("content-length:")?.trim().parse().ok()
                    })
                    .unwrap_or(0);
                let _ = stream.read_exact(&mut vec![0; length]);
                let body = if line.starts_with("POST") {
                    let _ = held.recv();
                    format!(r#"{{"server":"{server}","loginName":"alice","appPassword":"fresh"}}"#)
                } else {
                    String::new()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = lines.send(line);
            }
        });
        (url, received, answer)
    }

    fn in_main_loop(run: impl FnOnce(&glib::MainContext, &SetupContext, ConfigStore)) {
        set_locale(Locale::English);
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let parent = gtk4::Window::new();
                let dir = tempdir().unwrap();
                let store = ConfigStore::with_path(dir.path().join("settings.json"));
                let window = SetupWindow::new(
                    parent.upcast_ref::<gtk4::Widget>(),
                    store.clone(),
                    SetupCallbacks::default(),
                    None,
                );
                run(&context, &window.context, store);
            })
            .unwrap();
        reset_locale();
    }

    /// Iterate the main loop until the server reports a request.
    fn next_request(
        context: &glib::MainContext,
        requests: &std::sync::mpsc::Receiver<String>,
    ) -> String {
        for _ in 0..500 {
            context.iteration(false);
            if let Ok(line) = requests.try_recv() {
                return line;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("no request arrived");
    }

    #[test]
    fn browser_sign_in_of_an_existing_account_stores_nothing_and_revokes() {
        crate::ui::test_helpers::gtk_smoke(|| {
            in_main_loop(|context, ctx, store| {
                let (server, requests, _answer) = login_server();
                let folder = WizardFolder {
                    local_root: "/tmp/nsync-duplicate".to_string(),
                    remote_path: "/Docs".to_string(),
                    space_id: None,
                };
                let account = build_account(
                    Provider::Nextcloud,
                    &server,
                    "alice",
                    "browser",
                    &[folder],
                    false,
                )
                .unwrap();
                store.add_account(&account).unwrap();
                seed_cache_for_tests(&account.id, "configured");

                browser_flow_succeeded(
                    ctx,
                    LoginFlowResult {
                        server,
                        login_name: "alice".to_string(),
                        app_password: "fresh".to_string(),
                    },
                );
                assert_eq!(
                    ctx.widgets.auth_error.text(),
                    "An account with the same server and username already exists."
                );
                assert!(next_request(context, &requests)
                    .starts_with("DELETE /ocs/v2.php/core/apppassword"));
            });
        });
    }

    #[test]
    fn a_browser_sign_in_cancelled_during_a_poll_is_discarded_and_revoked() {
        crate::ui::test_helpers::gtk_smoke(|| {
            in_main_loop(|context, ctx, _store| {
                let (server, requests, answer) = login_server();
                let generation = {
                    let mut browser = ctx.browser.borrow_mut();
                    browser.start = Some(LoginFlowStart {
                        poll_endpoint: format!("{server}/poll"),
                        poll_token: "token".to_string(),
                        login_url: format!("{server}/login"),
                    });
                    browser.generation
                };
                let _ = browser_poll_tick(ctx, generation);
                for _ in 0..20 {
                    context.iteration(false);
                }
                assert!(ctx.browser.borrow().poll_in_flight, "one poll at a time");

                cancel_browser_flow(ctx);
                answer.send(()).unwrap();
                assert!(next_request(context, &requests).starts_with("POST /poll"));
                assert!(next_request(context, &requests)
                    .starts_with("DELETE /ocs/v2.php/core/apppassword"));
                assert!(ctx.state.borrow().username.is_empty());
            });
        });
    }

    // ---- issue #404 ----------------------------------------------------------

    /// A wizard on its folders page, signed in to `server` as `alice`, with a
    /// window that can show its dialogs.
    fn wizard_with_folders(
        provider: Provider,
        server: &str,
        folders: &[(&std::path::Path, &str)],
    ) -> (libadwaita::Window, SetupWindow, tempfile::TempDir) {
        libadwaita::init().unwrap();
        set_locale(Locale::English);
        seed_cache_for_tests(&account_id(server, "alice"), "secret");
        let parent = libadwaita::Window::new();
        let dir = tempdir().unwrap();
        let window = SetupWindow::new(
            parent.upcast_ref::<gtk4::Widget>(),
            ConfigStore::with_path(dir.path().join("settings.json")),
            SetupCallbacks::default(),
            None,
        );
        parent.set_content(Some(window.widget()));
        let mut state = window.context.state.borrow_mut();
        state.provider = provider;
        state.server = server.to_string();
        state.username = "alice".to_string();
        state.authentication_type = "manual".to_string();
        state.folders = folders
            .iter()
            .map(|(local, remote)| WizardFolder {
                local_root: local.to_string_lossy().into_owned(),
                remote_path: remote.to_string(),
                space_id: (provider == Provider::OpenCloud).then(|| "one".to_string()),
            })
            .collect();
        drop(state);
        window.context.stack.set_visible_child_name("folders");
        (parent, window, dir)
    }

    fn finish_button(window: &SetupWindow) -> gtk4::Button {
        find_button(window.widget().upcast_ref(), "Finish Setup").unwrap()
    }

    /// Press Finish Setup and return the text of the review it must show.
    fn review_body(parent: &libadwaita::Window, window: &SetupWindow) -> String {
        use crate::ui::test_helpers::pump_until;
        let accounts = || window.context.config_store.load().unwrap().accounts.len();
        finish_button(window).emit_clicked();
        pump_until(|| parent.visible_dialog().is_some() || accounts() > 0);
        assert_eq!(accounts(), 0, "the account was created without asking");
        let dialog = parent
            .visible_dialog()
            .and_downcast::<libadwaita::AlertDialog>()
            .expect("the review is on screen");
        let body = dialog.body().to_string();
        dialog.force_close();
        body
    }

    fn folder_with_a_file() -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        dir
    }

    #[test]
    fn a_failed_remote_check_is_reviewed_as_unknown() {
        use crate::ui::test_helpers::http_server;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, _requests) = http_server(|_| (503, String::new()));
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &server, &[(full.path(), "/Docs")]);
            let body = review_body(&parent, &window);
            assert!(body.contains("could not be checked"), "{body}");
            assert!(body.contains("they will be merged"), "{body}");
            parent.destroy();

            let empty = tempdir().unwrap();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &server, &[(empty.path(), "/Docs")]);
            let body = review_body(&parent, &window);
            assert!(body.contains("could not be checked"), "{body}");
            assert!(!body.contains("merged"), "{body}");
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn every_folder_is_checked_on_the_server() {
        use crate::ui::test_helpers::{file_entry, http_server, multistatus};
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, _requests) = http_server(|request| {
                let path = request.split(' ').nth(1).unwrap_or_default();
                if !request.starts_with("PROPFIND") {
                    (404, String::new())
                } else if path.ends_with("/Full/") {
                    let entry = file_entry(&format!("{path}film.mkv"), 700 << 20);
                    (207, multistatus(&entry))
                } else {
                    (207, multistatus(""))
                }
            });
            let first = tempdir().unwrap();
            let second = folder_with_a_file();
            let (parent, window, _dir) = wizard_with_folders(
                Provider::Nextcloud,
                &server,
                &[(first.path(), "/Empty"), (second.path(), "/Full")],
            );
            let body = review_body(&parent, &window);
            assert!(body.contains("want to merge"), "{body}");
            assert!(body.contains("about 700.0 MiB"), "{body}");
            assert!(body.contains(&*second.path().to_string_lossy()), "{body}");
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn an_opencloud_subfolder_is_checked_instead_of_its_space() {
        use crate::ui::test_helpers::{file_entry, http_server, multistatus};
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, requests) = http_server(|request| {
                let path = request.split(' ').nth(1).unwrap_or_default();
                match path {
                    "/remote.php/dav/spaces/one/Docs/" => (207, multistatus("")),
                    "/remote.php/dav/spaces/one/" => {
                        (207, multistatus(&file_entry(&format!("{path}a"), 1)))
                    }
                    _ => (200, r#"{"quota":{"used":900000000}}"#.to_string()),
                }
            });
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::OpenCloud, &server, &[(full.path(), "/Docs")]);
            let body = review_body(&parent, &window);
            assert!(body.contains("they will be uploaded"), "{body}");
            assert!(!body.contains("want to merge"), "{body}");
            assert!(!body.contains("holds about"), "{body}");
            assert!(requests.try_iter().all(|line| line.contains("/one/Docs/")));
            parent.destroy();
            reset_locale();
        });
    }

    /// The engine creates it, so there is nothing to merge with.
    #[test]
    fn a_remote_folder_that_does_not_exist_yet_counts_as_empty() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, _requests) =
                crate::ui::test_helpers::http_server(|_| (404, String::new()));
            let full = folder_with_a_file();
            for provider in [Provider::Nextcloud, Provider::OpenCloud] {
                let (parent, window, _dir) =
                    wizard_with_folders(provider, &server, &[(full.path(), "/New")]);
                let body = review_body(&parent, &window);
                assert!(body.contains("they will be uploaded"), "{body}");
                parent.destroy();
            }
            reset_locale();
        });
    }

    #[test]
    fn finish_setup_is_disabled_while_the_remote_check_runs() {
        use crate::ui::test_helpers::{http_server, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let (server, _requests) = http_server(move |_| {
                let _ = held.recv();
                (503, String::new())
            });
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &server, &[(full.path(), "/Docs")]);
            let button = finish_button(&window);
            button.emit_clicked();
            assert!(
                !button.is_sensitive(),
                "a second press starts another check"
            );
            drop(release);
            pump_until(|| parent.visible_dialog().is_some());
            assert!(button.is_sensitive(), "Back to setup must leave it usable");
            parent.visible_dialog().unwrap().force_close();
            parent.destroy();
            reset_locale();
        });
    }

    /// Sign in to `server` with a password or the browser, and return the
    /// error the page ends up with.
    fn sign_in_error(server: &str, browser: bool) -> String {
        let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, server, &[]);
        let ctx = &window.context;
        ctx.widgets.username_entry.set_text("alice");
        ctx.widgets.password_entry.set_text("secret");
        if browser {
            browser_login(ctx);
        } else {
            manual_login(ctx);
        }
        let text = || ctx.widgets.auth_error.text().to_string();
        crate::ui::test_helpers::pump_until(|| !text().is_empty() && text() != "Checking account…");
        let error = text();
        assert!(ctx.widgets.manual_button.is_sensitive());
        parent.destroy();
        error
    }

    #[test]
    fn a_rejected_certificate_has_its_own_sign_in_error() {
        use crate::ui::test_helpers::{http_server, self_signed_server};
        crate::ui::test_helpers::gtk_smoke(|| {
            let untrusted = self_signed_server();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed = format!("https://{}", listener.local_addr().unwrap());
            drop(listener);
            for browser in [false, true] {
                let error = sign_in_error(&untrusted, browser);
                assert!(error.contains("certificate is not valid"), "{error}");
                assert_eq!(sign_in_error(&closed, browser), "Network error.");
            }
            let (server, _requests) = http_server(|_| (401, String::new()));
            assert_eq!(
                sign_in_error(&server, false),
                "The server rejected the account credentials."
            );
            reset_locale();
        });
    }

    #[test]
    fn the_server_address_field_says_what_it_takes() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, "https://unused.example.com", &[]);
            let ctx = &window.context;
            let page = ctx.stack.child_by_name("server").unwrap();
            let submit = |typed: &str| {
                ctx.stack.set_visible_child_name("server");
                ctx.widgets.server_entry.set_text(typed);
                find_button(&page, "Continue").unwrap().emit_clicked();
                let moved = ctx.stack.visible_child_name().as_deref() == Some("authentication");
                assert_eq!(moved, ctx.widgets.server_error.text().is_empty());
                moved.then(|| ctx.state.borrow().server.clone())
            };
            for (typed, stored) in [
                ("https://cloud.example.com", "https://cloud.example.com"),
                ("http://cloud.example.com", "http://cloud.example.com"),
                ("https://cloud.example.com/", "https://cloud.example.com"),
                ("  https://cloud.example.com  ", "https://cloud.example.com"),
                (
                    "https://cloud.example.com:8443/nextcloud/",
                    "https://cloud.example.com:8443/nextcloud",
                ),
            ] {
                assert_eq!(submit(typed).as_deref(), Some(stored), "{typed}");
            }
            for typed in [
                "",
                "https://",
                "cloud.example.com",
                "ftp://cloud.example.com",
                "https://alice:secret@cloud.example.com",
            ] {
                assert_eq!(submit(typed), None, "{typed}");
            }
            parent.destroy();
            reset_locale();
        });
    }

    /// A sign-in as `user` whose password is already stored.
    fn stored(ctx: &SetupContext, user: &str, browser: bool) -> StoredCredential {
        let server = ctx.state.borrow().server.clone();
        let account_id = account_id(&server, user);
        seed_cache_for_tests(&account_id, "fresh");
        StoredCredential {
            account_id,
            visit: 0,
            issued: browser.then(|| LoginFlowResult {
                server,
                login_name: user.to_string(),
                app_password: "fresh".to_string(),
            }),
        }
    }

    #[test]
    fn leaving_the_wizard_forgets_the_password_it_stored() {
        use crate::nextcloud::credentials::cached_for_tests;
        use crate::ui::test_helpers::{http_server, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, requests) = http_server(|_| (200, String::new()));
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let ctx = &window.context;
            let id = |user: &str| account_id(&server, user);
            let gone = |user: &str| {
                pump_until(|| cached_for_tests(&id(user)).is_none());
                cached_for_tests(&id(user)).is_none()
            };

            // Signing in again as somebody else drops the first password.
            assert!(credential_stored(ctx, stored(ctx, "bob", false)));
            assert!(credential_stored(ctx, stored(ctx, "alice", true)));
            assert!(gone("bob"));
            assert!(cached_for_tests(&id("alice")).is_some());

            window.close();
            assert!(gone("alice"));
            let revoked = requests.recv_timeout(std::time::Duration::from_secs(20));
            assert!(revoked
                .unwrap()
                .starts_with("DELETE /ocs/v2.php/core/apppassword"));

            // The keyring answers after the user left.
            assert!(!credential_stored(ctx, stored(ctx, "carol", false)));
            assert!(gone("carol"));
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn closing_after_a_finished_setup_keeps_the_password() {
        use crate::nextcloud::credentials::cached_for_tests;
        crate::ui::test_helpers::gtk_smoke(|| {
            let server = "https://finished.example.com";
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, server, &[]);
            let ctx = &window.context;
            assert!(credential_stored(ctx, stored(ctx, "alice", false)));
            finish_button(&window).emit_clicked();
            assert_eq!(ctx.config_store.load().unwrap().accounts.len(), 1);
            assert!(ctx.state.borrow().stored_credential.is_none());
            window.close();
            // Not even when told to: an account uses it.
            discard_credential(ctx, stored(ctx, "alice", false));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(cached_for_tests(&account_id(server, "alice")).is_some());
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn going_back_from_the_folders_page_can_sign_in_again() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let server = "https://back.example.com";
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, server, &[]);
            let ctx = &window.context;
            ctx.widgets.manual_button.set_sensitive(false);
            assert!(credential_stored(ctx, stored(ctx, "alice", false)));
            let page = ctx.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            assert_eq!(
                ctx.stack.visible_child_name().as_deref(),
                Some("authentication")
            );
            assert!(ctx.widgets.manual_button.is_sensitive());
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_remote_check_answered_after_leaving_asks_nothing() {
        use crate::ui::test_helpers::{http_server, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let (server, _requests) = http_server(move |_| {
                let _ = held.recv();
                (503, String::new())
            });
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &server, &[(full.path(), "/Docs")]);
            let button = finish_button(&window);
            button.emit_clicked();
            window.close();
            drop(release);
            pump_until(|| button.is_sensitive());
            assert!(button.is_sensitive());
            assert!(parent.visible_dialog().is_none());
            assert!(window
                .context
                .config_store
                .load()
                .unwrap()
                .accounts
                .is_empty());
            parent.destroy();
            reset_locale();
        });
    }

    /// Answers every request only once the returned sender is dropped.
    fn held_server(
        answer: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> (
        std::sync::mpsc::Sender<()>,
        String,
        std::sync::mpsc::Receiver<String>,
    ) {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (server, requests) = crate::ui::test_helpers::http_server(move |request| {
            let _ = held.recv();
            answer(request)
        });
        (release, server, requests)
    }

    fn pump_for(milliseconds: u64) {
        let started = std::time::Instant::now();
        crate::ui::test_helpers::pump_until(|| {
            started.elapsed() > std::time::Duration::from_millis(milliseconds)
        });
    }

    #[test]
    fn removing_every_folder_during_the_check_creates_no_account() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, server, _requests) = held_server(|_| (503, String::new()));
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &server, &[(full.path(), "/Docs")]);
            let button = finish_button(&window);
            button.emit_clicked();
            window.context.state.borrow_mut().folders.clear();
            drop(release);
            crate::ui::test_helpers::pump_until(|| button.is_sensitive());
            pump_for(300);
            let accounts = window.context.config_store.load().unwrap().accounts;
            assert!(accounts.is_empty(), "nobody asked for it");
            assert!(parent.visible_dialog().is_none());
            assert!(button.is_sensitive());
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_folder_changed_during_the_check_is_checked_too() {
        use crate::ui::test_helpers::{file_entry, multistatus, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, server, _requests) = held_server(|request| {
                let path = request.split(' ').nth(1).unwrap_or_default();
                let full = path.ends_with("/Full/");
                let entry = full.then(|| file_entry(&format!("{path}a"), 1));
                (207, multistatus(&entry.unwrap_or_default()))
            });
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &server, &[(full.path(), "/Empty")]);
            finish_button(&window).emit_clicked();
            window.context.state.borrow_mut().folders[0].remote_path = "/Full".to_string();
            drop(release);
            pump_until(|| parent.visible_dialog().is_some());
            let dialog = parent
                .visible_dialog()
                .and_downcast::<libadwaita::AlertDialog>()
                .unwrap();
            assert!(dialog.body().contains("want to merge"), "{}", dialog.body());
            dialog.force_close();
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_remote_check_answered_after_going_back_asks_nothing() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, server, _requests) = held_server(|_| (503, String::new()));
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &server, &[(full.path(), "/Docs")]);
            let button = finish_button(&window);
            button.emit_clicked();
            let page = window.context.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            drop(release);
            crate::ui::test_helpers::pump_until(|| button.is_sensitive());
            pump_for(300);
            assert!(button.is_sensitive());
            assert!(parent.visible_dialog().is_none());
            parent.destroy();
            reset_locale();
        });
    }

    /// Alice's remote folder has files and bob's has none.
    #[test]
    fn a_remote_check_of_the_previous_account_is_ignored() {
        use crate::ui::test_helpers::{file_entry, multistatus, pump_until};
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, server, _requests) = held_server(|request| {
                let path = request.split(' ').nth(1).unwrap_or_default();
                let alice = path.contains("/alice/");
                let entry = alice.then(|| file_entry(&format!("{path}a"), 1));
                (207, multistatus(&entry.unwrap_or_default()))
            });
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &server, &[(full.path(), "/Docs")]);
            let ctx = &window.context;
            let button = finish_button(&window);
            button.emit_clicked();
            let page = ctx.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            ctx.state.borrow_mut().username = "bob".to_string();
            assert!(credential_stored(ctx, stored(ctx, "bob", false)));
            assert!(button.is_sensitive(), "bob waits for alice's answer");

            button.emit_clicked();
            drop(release);
            pump_until(|| parent.visible_dialog().is_some());
            let dialog = parent
                .visible_dialog()
                .and_downcast::<libadwaita::AlertDialog>()
                .unwrap();
            let body = dialog.body();
            assert!(body.contains("bob@"), "{body}");
            assert!(body.contains("they will be uploaded"), "{body}");
            dialog.force_close();
            pump_for(300);
            assert!(parent.visible_dialog().is_none(), "only one question");
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn the_spaces_of_the_previous_account_are_ignored() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, server, requests) = held_server(|_| {
                let drives = r#"{"value":[{"id":"one","name":"One","driveType":"project"}]}"#;
                (200, drives.to_string())
            });
            let (parent, window, _dir) = wizard_with_folders(Provider::OpenCloud, &server, &[]);
            let ctx = &window.context;
            let discover = |user: &str| start_space_discovery(ctx, &server, user, "secret");
            let answered = || {
                let wait = std::time::Duration::from_secs(20);
                requests.recv_timeout(wait).unwrap();
                pump_for(300);
            };
            discover("alice");
            assert!(credential_stored(ctx, stored(ctx, "bob", false)));
            drop(release);
            answered();
            assert!(ctx.state.borrow().spaces.is_empty());
            assert!(!ctx.widgets.space_label.is_visible());
            discover("bob");
            answered();
            assert_eq!(ctx.state.borrow().spaces.len(), 1);
            parent.destroy();
            reset_locale();
        });
    }

    /// The address to poll comes from the server, and may be another one.
    #[test]
    fn a_certificate_rejected_while_waiting_for_the_browser_is_said() {
        use crate::ui::test_helpers::{http_server, self_signed_server};
        crate::ui::test_helpers::gtk_smoke(|| {
            let untrusted = self_signed_server();
            let (server, _requests) = http_server(move |_| {
                let flow = format!(
                    r#"{{"poll":{{"token":"t","endpoint":"{untrusted}/poll"}},"login":"{untrusted}/login"}}"#
                );
                (200, flow)
            });
            assert_eq!(sign_in_error(&server, true), CERTIFICATE_MESSAGE);
            reset_locale();
        });
    }

    #[test]
    fn wizard_folders_are_shown_literally() {
        use crate::ui::test_helpers::{assert_shown, hostile_names};
        crate::ui::test_helpers::gtk_smoke(|| {
            libadwaita::init().unwrap();
            set_locale(Locale::English);
            let parent = libadwaita::Window::new();
            let dir = tempdir().unwrap();
            let window = SetupWindow::new(
                parent.upcast_ref::<gtk4::Widget>(),
                ConfigStore::with_path(dir.path().join("settings.json")),
                SetupCallbacks::default(),
                None,
            );
            for name in hostile_names() {
                append_folder_row(
                    &window.context,
                    &WizardFolder {
                        local_root: format!("/data/{name}"),
                        remote_path: format!("/{name}"),
                        space_id: None,
                    },
                );
                assert_shown(
                    window.context.widgets.folder_list.upcast_ref(),
                    &[format!("/data/{name}"), format!("Remote: {name}")],
                );
            }
            parent.destroy();
            reset_locale();
        });
    }

    // ---- issues #512 to #514 -------------------------------------------------

    /// Start a browser sign-in that is already waiting for its authorization.
    fn waiting_for_the_browser(ctx: &SetupContext, server: &str) -> u64 {
        ctx.stack.set_visible_child_name("authentication");
        ctx.widgets.waiting_box.set_visible(true);
        let mut browser = ctx.browser.borrow_mut();
        browser.start = Some(LoginFlowStart {
            poll_endpoint: format!("{server}/poll"),
            poll_token: "token".to_string(),
            login_url: format!("{server}/login"),
        });
        browser.generation
    }

    #[test]
    fn leaving_the_sign_in_page_stops_asking_the_server() {
        use crate::ui::test_helpers::http_server;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, requests) = http_server(|_| (404, String::new()));
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let ctx = &window.context;
            let generation = waiting_for_the_browser(ctx, &server);
            let page = ctx.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            assert!(browser_poll_tick(ctx, generation) == ControlFlow::Break);
            assert!(!ctx.widgets.waiting_box.is_visible());
            pump_for(300);
            assert_eq!(requests.try_iter().count(), 0);
            parent.destroy();
            reset_locale();
        });
    }

    /// The refusal of the first attempt arrives after the user moved on.
    #[test]
    fn a_late_answer_to_an_abandoned_browser_sign_in_is_ignored() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, old, requests) = held_server(|_| (503, String::new()));
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &old, &[]);
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            browser_login(ctx);
            let page = ctx.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            ctx.stack.set_visible_child_name("authentication");
            drop(release);
            requests
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
            pump_for(300);
            assert_eq!(ctx.widgets.auth_error.text(), "");
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_late_password_check_of_another_server_is_ignored() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (release, old, requests) = held_server(|_| (401, String::new()));
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &old, &[]);
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            ctx.widgets.username_entry.set_text("alice");
            ctx.widgets.password_entry.set_text("secret");
            manual_login(ctx);
            let page = ctx.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            ctx.stack.set_visible_child_name("authentication");
            assert!(ctx.widgets.manual_button.is_sensitive());
            ctx.widgets.manual_button.set_sensitive(false);
            drop(release);
            requests
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
            pump_for(300);
            assert_eq!(ctx.widgets.auth_error.text(), "");
            assert!(!ctx.widgets.manual_button.is_sensitive());
            parent.destroy();
            reset_locale();
        });
    }

    /// A server that reports the `Authorization` of each revocation.
    fn revocation_server(status: u16) -> (String, std::sync::mpsc::Receiver<String>) {
        let (sender, revoked) = std::sync::mpsc::channel();
        let (server, _requests) = crate::ui::test_helpers::http_server(move |request| {
            if request.starts_with("DELETE /ocs/v2.php/core/apppassword") {
                let header = request.lines().find_map(|line| {
                    line.split_once(": ")
                        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                });
                let _ = sender.send(
                    header
                        .map(|(_, value)| value.to_string())
                        .unwrap_or_default(),
                );
            }
            // Enough for a password check to pass.
            (status, r#"{"ocs":{"data":{}}}"#.to_string())
        });
        (server, revoked)
    }

    /// A browser sign-in as `alice` that was issued `app_password`.
    fn issued(ctx: &SetupContext, app_password: &str) -> StoredCredential {
        let mut stored = stored(ctx, "alice", true);
        stored.issued.as_mut().unwrap().app_password = app_password.to_string();
        stored
    }

    /// `Basic alice:first`.
    const FIRST_PASSWORD: &str = "Basic YWxpY2U6Zmlyc3Q=";

    #[test]
    fn signing_in_again_revokes_the_app_password_it_replaces() {
        crate::ui::test_helpers::gtk_smoke(|| {
            for (status, manual) in [(200, false), (200, true), (503, false)] {
                let (server, revoked) = revocation_server(status);
                let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
                let ctx = &window.context;
                assert!(credential_stored(ctx, issued(ctx, "first")));
                let second = if manual {
                    stored(ctx, "alice", false)
                } else {
                    issued(ctx, "second")
                };
                assert!(credential_stored(ctx, second));
                let wait = std::time::Duration::from_secs(20);
                assert_eq!(revoked.recv_timeout(wait).unwrap(), FIRST_PASSWORD);
                pump_for(300);
                assert_eq!(revoked.try_iter().count(), 0, "only the replaced one");
                assert_eq!(ctx.stack.visible_child_name().as_deref(), Some("folders"));
                parent.destroy();
            }
            reset_locale();
        });
    }

    #[test]
    fn the_replaced_password_of_a_saved_account_is_not_revoked() {
        use crate::nextcloud::credentials::cached_for_tests;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let ctx = &window.context;
            assert!(credential_stored(ctx, issued(ctx, "first")));
            let account =
                build_account(Provider::Nextcloud, &server, "alice", "browser", &[], false)
                    .unwrap();
            ctx.config_store.add_account(&account).unwrap();
            assert!(credential_stored(ctx, issued(ctx, "second")));
            window.close();
            pump_for(500);
            assert_eq!(revoked.try_iter().count(), 0);
            assert!(cached_for_tests(&account.id).is_some());
            parent.destroy();
            reset_locale();
        });
    }

    /// A keyring whose save ends when the test says so.
    fn held_keyring(ctx: &mut SetupContext) -> std::sync::mpsc::Sender<()> {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        ctx.save_password = std::sync::Arc::new(move |account_id: &str, password: &str| {
            let _ = held.lock().unwrap().recv();
            seed_cache_for_tests(account_id, password);
            Ok(())
        });
        release
    }

    #[test]
    fn a_password_saved_after_leaving_the_page_is_dropped() {
        use crate::nextcloud::credentials::cached_for_tests;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let release = held_keyring(&mut window.context);
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(
                ctx,
                LoginFlowResult {
                    server: server.clone(),
                    login_name: "alice".to_string(),
                    app_password: "first".to_string(),
                },
            );
            let page = ctx.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            release.send(()).unwrap();
            let wait = std::time::Duration::from_secs(20);
            pump_for(500);
            assert_eq!(revoked.recv_timeout(wait).unwrap(), FIRST_PASSWORD);
            assert!(cached_for_tests(&account_id(&server, "alice")).is_none());
            assert!(ctx.state.borrow().stored_credential.is_none());
            assert_eq!(ctx.stack.visible_child_name().as_deref(), Some("server"));
            parent.destroy();
            reset_locale();
        });
    }

    /// The last sign-in is the one kept; the one it replaces is taken back.
    #[test]
    fn a_second_save_of_the_same_page_keeps_the_stored_password() {
        use crate::nextcloud::credentials::cached_for_tests;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let release = held_keyring(&mut window.context);
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            for app_password in ["first", "second"] {
                browser_flow_succeeded(
                    ctx,
                    LoginFlowResult {
                        server: server.clone(),
                        login_name: "alice".to_string(),
                        app_password: app_password.to_string(),
                    },
                );
            }
            release.send(()).unwrap();
            release.send(()).unwrap();
            pump_for(500);
            let gone: Vec<String> = revoked.try_iter().collect();
            assert_eq!(gone, [FIRST_PASSWORD]);
            let id = account_id(&server, "alice");
            assert_eq!(cached_for_tests(&id).as_deref(), Some("second"));
            assert_eq!(ctx.stack.visible_child_name().as_deref(), Some("folders"));
            parent.destroy();
            reset_locale();
        });
    }

    /// Only the old check answers; the new one is still running.
    #[test]
    fn an_old_answer_does_not_enable_finish_setup() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (alice, old, requests) = held_server(|_| (503, String::new()));
            let (bob, new, _requests) = held_server(|_| (503, String::new()));
            let full = folder_with_a_file();
            let (parent, window, _dir) =
                wizard_with_folders(Provider::Nextcloud, &old, &[(full.path(), "/Docs")]);
            let ctx = &window.context;
            let button = finish_button(&window);
            button.emit_clicked();
            let page = ctx.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            ctx.state.borrow_mut().server = new;
            ctx.state.borrow_mut().username = "bob".to_string();
            assert!(credential_stored(ctx, stored(ctx, "bob", false)));
            button.emit_clicked();
            drop(alice);
            requests
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
            pump_for(500);
            assert!(!button.is_sensitive());
            drop(bob);
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_refused_certificate_is_named_by_the_wizard_folder_lists() {
        use crate::ui::test_helpers::{label_texts, pump_until, self_signed_server};
        crate::ui::test_helpers::gtk_smoke(|| {
            let server = self_signed_server();
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let ctx = &window.context;
            let root = parent.clone().upcast::<gtk4::Widget>();
            let said = || label_texts(&root).contains(&CERTIFICATE_MESSAGE.into());

            present_add_folder_dialog(ctx, None, None);
            pump_until(said);
            assert!(said(), "{:?}", label_texts(&root));
            parent.visible_dialog().unwrap().force_close();

            ctx.state.borrow_mut().provider = Provider::OpenCloud;
            let status = gtk4::Label::new(None);
            let picker = RemotePicker::new(&libadwaita::EntryRow::new(), Vec::new(), false);
            populate_wizard_space_picker(&server, "alice", Some("one"), &picker, &status);
            pump_until(|| !status.text().is_empty());
            assert_eq!(status.text(), CERTIFICATE_MESSAGE);

            start_space_discovery(ctx, &server, "alice", "secret");
            pump_until(|| !ctx.widgets.space_label.text().is_empty());
            assert_eq!(ctx.widgets.space_label.text(), CERTIFICATE_MESSAGE);
            present_add_folder_dialog(ctx, None, None);
            assert_eq!(ctx.widgets.folder_error.text(), CERTIFICATE_MESSAGE);
            parent.destroy();
            reset_locale();
        });
    }

    // ---- issue #514: no password in use is ever revoked ----------------------

    fn issued_to(server: &str, login: &str, app_password: &str) -> LoginFlowResult {
        LoginFlowResult {
            server: server.to_string(),
            login_name: login.to_string(),
            app_password: app_password.to_string(),
        }
    }

    /// `Basic alice:second`.
    const SECOND_PASSWORD: &str = "Basic YWxpY2U6c2Vjb25k";

    /// Two sign-ins of one account whose keyring writes would end in the
    /// opposite order if nothing ordered them.
    fn saves_that_try_to_end_backwards(stall: bool) {
        use crate::nextcloud::credentials::cached_for_tests;
        use crate::ui::test_helpers::pump_until;
        crate::ui::test_helpers::gtk_smoke(move || {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let (second_wrote, wait) = std::sync::mpsc::channel::<()>();
            let wait = std::sync::Mutex::new(wait);
            let (started, first_started) = std::sync::mpsc::channel::<()>();
            window.context.save_password = std::sync::Arc::new(move |id: &str, password: &str| {
                if password == "first" {
                    let _ = started.send(());
                    let _ = wait
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_millis(500));
                }
                seed_cache_for_tests(id, password);
                if password == "second" {
                    let _ = second_wrote.send(());
                }
                Ok(())
            });
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "first"));
            first_started
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
            let page = ctx.stack.visible_child().unwrap();
            find_button(&page, "Back").unwrap().emit_clicked();
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "second"));
            if stall {
                std::thread::sleep(std::time::Duration::from_millis(900));
            }
            let id = account_id(&server, "alice");
            pump_until(|| {
                ctx.state.borrow().stored_credential.is_some()
                    && cached_for_tests(&id).as_deref() == Some("second")
            });
            pump_for(900);
            assert_eq!(cached_for_tests(&id).as_deref(), Some("second"));
            let gone: Vec<String> = revoked.try_iter().collect();
            assert_eq!(gone, [FIRST_PASSWORD], "{SECOND_PASSWORD} is in use");
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn saves_in_the_wrong_order_keep_the_password_in_use() {
        saves_that_try_to_end_backwards(false);
    }

    #[test]
    fn saves_in_the_wrong_order_with_a_busy_loop_keep_the_password_in_use() {
        saves_that_try_to_end_backwards(true);
    }

    /// Both saves wait for the same lock, which promises no order.
    #[test]
    fn racing_saves_never_revoke_the_password_in_use() {
        use crate::nextcloud::credentials::cached_for_tests;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let basic = |password: &str| {
                format!(
                    "Basic {}",
                    gtk4::glib::base64_encode(format!("alice:{password}").as_bytes())
                )
            };
            for round in 0..80 {
                let (parent, mut window, _dir) =
                    wizard_with_folders(Provider::Nextcloud, &server, &[]);
                let lock = std::sync::Arc::new(std::sync::Mutex::new(()));
                let held = lock.clone();
                window.context.save_password =
                    std::sync::Arc::new(move |id: &str, password: &str| {
                        let _lock = held.lock().unwrap();
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        seed_cache_for_tests(id, password);
                        Ok(())
                    });
                let ctx = &window.context;
                let guard = lock.lock().unwrap();
                let (first, second) = (format!("a{round}"), format!("b{round}"));
                ctx.stack.set_visible_child_name("authentication");
                browser_flow_succeeded(ctx, issued_to(&server, "alice", &first));
                pump_for(3);
                ctx.stack.set_visible_child_name("server");
                ctx.stack.set_visible_child_name("authentication");
                browser_flow_succeeded(ctx, issued_to(&server, "alice", &second));
                drop(guard);
                std::thread::sleep(std::time::Duration::from_millis(30));
                pump_for(60);
                let stored = cached_for_tests(&account_id(&server, "alice")).unwrap();
                let gone: Vec<String> = revoked.try_iter().collect();
                assert_eq!(stored, second, "round {round}");
                assert!(!gone.contains(&basic(&stored)), "round {round}");
                parent.destroy();
            }
            reset_locale();
        });
    }

    /// A password sign-in with the e-mail and the browser as `alice`, both
    /// being saved at once.
    fn two_names_for_one_person(browser_first: bool) {
        use crate::nextcloud::credentials::{cached_for_tests, CredentialsStore};
        use crate::ui::test_helpers::pump_until;
        use std::sync::atomic::Ordering::SeqCst;
        crate::ui::test_helpers::gtk_smoke(move || {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let started = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
            let count = started.clone();
            let (go, wait) = std::sync::mpsc::channel::<()>();
            let wait = std::sync::Mutex::new(wait);
            window.context.save_password = std::sync::Arc::new(move |id: &str, password: &str| {
                count.fetch_add(1, SeqCst);
                let _ = wait
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5));
                seed_cache_for_tests(id, password);
                Ok(())
            });
            CredentialsStore::invalidate(&account_id(&server, "alice"));
            CredentialsStore::invalidate(&account_id(&server, "alice@example.com"));
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            let manual = || {
                ctx.widgets.username_entry.set_text("alice@example.com");
                ctx.widgets.password_entry.set_text("typed");
                manual_login(ctx);
            };
            let browser = || browser_flow_succeeded(ctx, issued_to(&server, "alice", "first"));
            if browser_first {
                browser();
                pump_until(|| started.load(SeqCst) == 1);
                manual();
            } else {
                manual();
                pump_until(|| started.load(SeqCst) == 1);
                browser();
            }
            assert!(started.load(SeqCst) >= 1, "nothing reached the keyring");
            pump_for(300);
            go.send(()).unwrap();
            pump_for(300);
            let _ = go.send(());
            pump_until(|| ctx.stack.visible_child_name().as_deref() == Some("folders"));
            pump_for(900);
            finish_button(&window).emit_clicked();
            pump_until(|| !ctx.config_store.load().unwrap().accounts.is_empty());
            pump_for(300);
            let account = ctx.config_store.load().unwrap().accounts.remove(0);
            // The last sign-in that reached the keyring wins.
            let (login, password) = if browser_first {
                ("alice@example.com", "typed")
            } else {
                ("alice", "first")
            };
            assert_eq!(account.login_name, login);
            assert_eq!(cached_for_tests(&account.id).as_deref(), Some(password));
            let gone: Vec<String> = revoked.try_iter().collect();
            let expected: &[&str] = if browser_first {
                &[FIRST_PASSWORD]
            } else {
                &[]
            };
            assert_eq!(gone, expected);
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_password_and_then_the_browser_keep_the_account_password() {
        two_names_for_one_person(false);
    }

    #[test]
    fn the_browser_and_then_a_password_keep_the_account_password() {
        two_names_for_one_person(true);
    }

    fn basic_of(login: &str, password: &str) -> String {
        let pair = format!("{login}:{password}");
        format!("Basic {}", gtk4::glib::base64_encode(pair.as_bytes()))
    }

    #[test]
    fn a_password_about_to_be_stored_is_not_revoked() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let release = held_keyring(&mut window.context);
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "first"));
            revoke_unused_password(ctx, issued_to(&server, "alice", "first"));
            pump_for(500);
            assert_eq!(revoked.try_iter().count(), 0);
            release.send(()).unwrap();
            pump_for(500);
            assert_eq!(revoked.try_iter().count(), 0);
            parent.destroy();
            reset_locale();
        });
    }

    /// The later sign-in never reaches the keyring, so the earlier password
    /// is the one left in it.
    #[test]
    fn a_replaced_password_stays_when_its_replacement_cannot_be_stored() {
        use crate::nextcloud::credentials::{cached_for_tests, CredentialError};
        use crate::ui::test_helpers::pump_until;
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let writing = std::sync::Arc::new(AtomicBool::new(false));
            let started = writing.clone();
            let (release, held) = std::sync::mpsc::channel::<()>();
            let held = std::sync::Mutex::new(held);
            window.context.save_password = std::sync::Arc::new(move |id: &str, password: &str| {
                if password == "second" {
                    return Err(CredentialError::Utf8);
                }
                started.store(true, SeqCst);
                let _ = held.lock().unwrap().recv();
                seed_cache_for_tests(id, password);
                Ok(())
            });
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "first"));
            pump_until(|| writing.load(SeqCst));
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "second"));
            release.send(()).unwrap();
            pump_for(900);
            let id = account_id(&server, "alice");
            assert_eq!(cached_for_tests(&id).as_deref(), Some("first"));
            assert_eq!(revoked.try_iter().count(), 0);
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn dropping_a_password_spares_what_a_later_sign_in_wrote() {
        use crate::nextcloud::credentials::cached_for_tests;
        use crate::ui::test_helpers::pump_until;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let release = held_keyring(&mut window.context);
            drop(release);
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "first"));
            pump_until(|| ctx.state.borrow().stored_credential.is_some());
            let first = ctx.state.borrow_mut().stored_credential.take().unwrap();
            let id = account_id(&server, "alice");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "second"));
            pump_until(|| ctx.state.borrow().stored_credential.is_some());
            discard_credential(ctx, first);
            pump_for(900);
            assert_eq!(cached_for_tests(&id).as_deref(), Some("second"));
            assert_eq!(revoked.try_iter().collect::<Vec<_>>(), [FIRST_PASSWORD]);
            parent.destroy();
            reset_locale();
        });
    }

    /// The same server and user as the saved account, however they are
    /// written, and its e-mail address, which the app takes for another one.
    #[test]
    fn only_a_password_no_saved_account_uses_is_revoked() {
        use crate::nextcloud::credentials::{cached_for_tests, CredentialsStore};
        use crate::ui::test_helpers::pump_until;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let release = held_keyring(&mut window.context);
            drop(release);
            let ctx = &window.context;
            let account =
                build_account(Provider::Nextcloud, &server, "alice", "browser", &[], false)
                    .unwrap();
            ctx.config_store.add_account(&account).unwrap();
            let wait = std::time::Duration::from_secs(20);

            let spellings = [
                (format!("{server}/"), "alice"),
                (server.replace("http", "HTTP"), "ALICE"),
            ];
            for (spelling, login) in spellings {
                seed_cache_for_tests(&account.id, "configured");
                ctx.stack.set_visible_child_name("authentication");
                browser_flow_succeeded(ctx, issued_to(&spelling, login, "fresh"));
                assert_eq!(
                    revoked.recv_timeout(wait).unwrap(),
                    basic_of(login, "fresh")
                );
                assert_eq!(cached_for_tests(&account.id).as_deref(), Some("configured"));
            }

            // The password the account uses, issued or not for this sign-in.
            revoke_unused_password(ctx, issued_to(&server, "alice", "configured"));
            revoke_unused_password(ctx, issued_to(&server, "alice@example.com", "configured"));
            pump_for(500);
            assert_eq!(revoked.try_iter().count(), 0);

            // A keyring that cannot tell leaves the password alone.
            CredentialsStore::invalidate(&account.id);
            revoke_unused_password(ctx, issued_to(&server, "alice", "unknown"));
            pump_for(900);
            assert_eq!(revoked.try_iter().count(), 0);

            seed_cache_for_tests(&account.id, "configured");
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice@example.com", "other"));
            pump_until(|| ctx.stack.visible_child_name().as_deref() == Some("folders"));
            assert_eq!(cached_for_tests(&account.id).as_deref(), Some("configured"));
            assert_eq!(revoked.try_iter().count(), 0);
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_refused_duplicate_does_not_rename_the_sign_in_under_way() {
        use crate::ui::test_helpers::pump_until;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, _revoked) = revocation_server(200);
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let ctx = &window.context;
            let account =
                build_account(Provider::Nextcloud, &server, "bob", "browser", &[], false).unwrap();
            ctx.config_store.add_account(&account).unwrap();
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "bob", "first"));
            assert_eq!(ctx.state.borrow().username, "alice");
            ctx.widgets.username_entry.set_text("bob");
            ctx.widgets.password_entry.set_text("typed");
            manual_login(ctx);
            pump_until(|| ctx.widgets.manual_button.is_sensitive());
            assert_eq!(ctx.state.borrow().username, "alice");
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_browser_save_that_fails_gives_sign_in_back() {
        use crate::nextcloud::credentials::CredentialError;
        use crate::ui::test_helpers::pump_until;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, _revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            window.context.save_password =
                std::sync::Arc::new(|_: &str, _: &str| Err(CredentialError::Utf8));
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            ctx.widgets.username_entry.set_text("alice@example.com");
            ctx.widgets.password_entry.set_text("typed");
            manual_login(ctx);
            assert!(!ctx.widgets.manual_button.is_sensitive());
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "first"));
            pump_until(|| ctx.widgets.manual_button.is_sensitive());
            assert!(ctx.widgets.manual_button.is_sensitive());
            parent.destroy();
            reset_locale();
        });
    }

    /// The old server gets the request, with its own password; the new one
    /// never sees it.
    #[test]
    fn the_password_of_the_previous_server_is_revoked_there() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let (old, revoked_old) = revocation_server(200);
            let (new, revoked_new) = revocation_server(200);
            let (parent, window, _dir) = wizard_with_folders(Provider::Nextcloud, &old, &[]);
            let ctx = &window.context;
            assert!(credential_stored(ctx, issued(ctx, "first")));
            ctx.state.borrow_mut().server = new;
            assert!(credential_stored(ctx, issued(ctx, "second")));
            let wait = std::time::Duration::from_secs(20);
            assert_eq!(revoked_old.recv_timeout(wait).unwrap(), FIRST_PASSWORD);
            pump_for(500);
            assert_eq!(revoked_new.try_iter().count(), 0);
            parent.destroy();
            reset_locale();
        });
    }

    #[test]
    fn a_second_sign_in_left_midway_hands_its_password_to_the_wizard() {
        use crate::nextcloud::credentials::cached_for_tests;
        use crate::ui::test_helpers::pump_until;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let (release, held) = std::sync::mpsc::channel::<()>();
            let held = std::sync::Mutex::new(held);
            window.context.save_password = std::sync::Arc::new(move |id: &str, password: &str| {
                if password == "second" {
                    let _ = held.lock().unwrap().recv();
                }
                seed_cache_for_tests(id, password);
                Ok(())
            });
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "first"));
            pump_until(|| ctx.state.borrow().stored_credential.is_some());
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "second"));
            ctx.stack.set_visible_child_name("server");
            release.send(()).unwrap();
            let wait = std::time::Duration::from_secs(20);
            pump_for(500);
            assert_eq!(revoked.recv_timeout(wait).unwrap(), FIRST_PASSWORD);
            let id = account_id(&server, "alice");
            assert_eq!(cached_for_tests(&id).as_deref(), Some("second"));

            window.close();
            assert_eq!(
                revoked.recv_timeout(wait).unwrap(),
                basic_of("alice", "second")
            );
            parent.destroy();
            reset_locale();
        });
    }

    /// A save still waiting its turn could otherwise be written after a later
    /// one: the keyring lock keeps no order.
    #[test]
    fn a_voided_save_never_reaches_the_keyring() {
        use crate::ui::test_helpers::pump_until;
        crate::ui::test_helpers::gtk_smoke(|| {
            let (server, _revoked) = revocation_server(200);
            let (parent, mut window, _dir) = wizard_with_folders(Provider::Nextcloud, &server, &[]);
            let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen = writes.clone();
            let (release, held) = std::sync::mpsc::channel::<()>();
            let held = std::sync::Mutex::new(held);
            window.context.save_password = std::sync::Arc::new(move |id: &str, password: &str| {
                seen.lock().unwrap().push(password.to_string());
                if password == "first" {
                    let _ = held.lock().unwrap().recv();
                }
                seed_cache_for_tests(id, password);
                Ok(())
            });
            let ctx = &window.context;
            ctx.stack.set_visible_child_name("authentication");
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "first"));
            pump_until(|| !writes.lock().unwrap().is_empty());
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "second"));
            browser_flow_succeeded(ctx, issued_to(&server, "alice", "third"));
            release.send(()).unwrap();
            pump_until(|| ctx.stack.visible_child_name().as_deref() == Some("folders"));
            pump_for(500);
            assert_eq!(*writes.lock().unwrap(), ["first", "third"]);
            parent.destroy();
            reset_locale();
        });
    }
}

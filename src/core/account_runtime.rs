//! Account runtimes: the glue between configuration and the UI.
//!
//! Fase 5 (Task 5.1): mirrors `core/account_manager.py`. One [`FolderRuntime`]
//! owns the [`Scheduler`], the deletion guard, the interval timers and the
//! [`StateController`] for a single local/remote folder pair. An
//! [`AccountRuntime`] groups them and exposes the *worst* state through an
//! [`AggregateStateController`] plus the neutral scheduler facade used by the
//! account controls when the account has no folders. The [`AccountManager`]
//! owns one runtime per configured account.
//!
//! The actual reconciliation is plugged in through a
//! `Box<dyn SyncRunner>` (the native engine in production, a fake in tests) so
//! this module is testable without a GLib main loop. Timing goes through a
//! shared `Rc<RefCell<dyn TimeoutSource>>` (the app uses
//! [`GlibTimeoutSource`], tests use [`FakeTimeoutSource`]).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use crate::core::debounce::TimeoutSource;
use crate::core::delete_guard::DeleteGuard;
use crate::core::engine_writes::EngineWrites;
use crate::core::exclusions::ExclusionMatcher;
use crate::core::log::LogBuffer;
use crate::core::network::NetworkWatcher;
use crate::core::power::PowerWatcher;
use crate::core::scheduler::{DeleteAlert, Scheduler, SyncOutcome, SyncRunner};
use crate::core::server_notifications::ServerNotificationWatcher;
use crate::core::suspend::SuspendWatcher;
use crate::core::sync_permit::SyncPermit;
use crate::core::triggers::Trigger;
use crate::core::watcher::{FsWatcher, WatcherError, WatcherEvent};
use crate::nextcloud::push::{
    push_suppresses_interval_poll, remote_push_supported, server_notifications_supported,
    NotifyPushClient,
};
use crate::nextcloud::sync_progress::SyncProgress;
use crate::state::{AggregateStateController, AppState, PushState, StateController};
use crate::storage::config::{AccountConfig, Config, ConfigStore, FolderConfig, NetworkConfig};
use crate::util::i18n::t;

/// One set of system watchers built together by a factory.
///
/// The default factory wires the production GLib/sysfs/login1 backends; tests
/// install a factory that returns inert, fake-backed watchers so the runtimes
/// stay deterministic without a main loop or real hardware.
pub(crate) struct WatcherBundle {
    network: NetworkWatcher,
    power: PowerWatcher,
    suspend: SuspendWatcher,
}

/// Builds a fresh [`WatcherBundle`] on demand.
pub(crate) type WatcherFactory = Rc<dyn Fn() -> WatcherBundle>;

/// The default factory: GLib network monitor, ACPI sysfs power supply and the
/// login1 suspend signal — the same backends `network.py`/`power.py`/
/// `suspend.py` use.
fn default_watcher_factory() -> WatcherFactory {
    Rc::new(|| WatcherBundle {
        network: NetworkWatcher::gio(),
        power: PowerWatcher::sysfs(),
        suspend: SuspendWatcher::login1(),
    })
}

/// How often the battery state is read again: sysfs does not push changes.
const POWER_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How long to wait before asking again for a Wi-Fi name that could not be
/// read (issue #377).
const SSID_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Reads the password of an account and hands it over, or `None` when there is
/// none or the keyring is locked. It must not answer from inside the call: a
/// finished run may ask while its scheduler is still busy.
pub type PasswordLookup = Rc<dyn Fn(&AccountConfig, Box<dyn FnOnce(Option<String>)>)>;

/// Told about every deletion review: account id, folder id, whether it was
/// raised or cleared, and the alert when raised. It runs inside the scheduler
/// and must not call back into it.
pub type DeleteReviewHandler = Rc<dyn Fn(&str, &str, bool, Option<DeleteAlert>)>;

/// What the push client needs to sign in, and how far that went.
struct PushSetup {
    password: PasswordLookup,
    account: AccountConfig,
    /// The client got a password. Until then every good run tries again, since
    /// the keyring may have been locked at startup.
    configured: bool,
    asking: bool,
    /// Grows with each lookup, so that only the newest one is used.
    lookup: u64,
}

/// Live scheduler/push handles the system watchers fan out to.
///
/// Watcher callbacks arrive asynchronously (from the GLib main loop or the
/// probe backends) and must reflect the *current* folder set, which changes as
/// folders are added or removed. They therefore capture an
/// `Rc<RefCell<WatcherTargets>>` that [`AccountRuntime`] keeps in sync, instead
/// of a snapshot taken at start time.
#[derive(Default)]
struct WatcherTargets {
    schedulers: Vec<Scheduler>,
    push: Option<NotifyPushClient>,
    /// Global "pause on battery" preference (honored in addition to the live
    /// `on_battery` reading, like `application.py`'s `_power_changed`).
    pause_on_battery: bool,
    /// Last battery reading reported by the power watcher.
    on_battery: bool,
    /// Last notify_push state/message reported by the push client.
    push_state: Option<(PushState, String)>,
    /// Live listeners for `push_state` changes (issue #283). A dropped
    /// receiver closes its channel and is pruned on the next change.
    push_watchers: Vec<async_channel::Sender<(PushState, String)>>,
    /// App-layer hook for the push `notify_notification` hint (issue #31): set
    /// by the launcher to poke the server-notifications poller.
    on_server_notification: Option<Rc<dyn Fn()>>,
    /// Environment gates shared by every scheduler (issues #40, #41, #45).
    skip_metered: bool,
    allowed_ssids: Vec<String>,
    quiet_hours: Option<(String, String)>,
    /// Shared probe reference to re-read metering/SSID on network changes
    /// (issue #40/#41). The default Gio probe reads NetworkManager on
    /// demand; tests leave it unset.
    network_probe: Option<Rc<dyn crate::core::network::NetworkProbe>>,
    /// The Wi-Fi name lookup in flight, set to `true` when the network is
    /// reported again before it answers. There is one at a time.
    ssid_lookup: Option<Rc<Cell<bool>>>,
    /// Timer that asks again after a lookup that could not read the name.
    ssid_retry: Option<u64>,
    /// Backend for that timer.
    source: Option<Rc<RefCell<dyn TimeoutSource>>>,
    /// What the schedulers were last told, for the folders added later (#400).
    offline: bool,
    metered: bool,
    active_ssid: Option<String>,
    remote_push_ready: bool,
    all_paused: bool,
    /// [`AccountRuntime::set_environment`] ran, so the gates above are real.
    environment_known: bool,
    push_setup: Option<PushSetup>,
}

impl WatcherTargets {
    /// Bring the scheduler of a new folder to the state the others are in. It
    /// has to happen before its first request (#400).
    fn inherit(&self, scheduler: &Scheduler) {
        if self.environment_known {
            scheduler.set_skip_metered(self.skip_metered);
            scheduler.set_allowed_ssids(self.allowed_ssids.clone());
            scheduler.set_quiet_hours(self.quiet_hours.clone());
        }
        scheduler.set_metered(self.metered);
        scheduler.set_active_ssid(self.active_ssid.clone());
        scheduler.set_remote_push_ready(self.remote_push_ready);
        if self.offline {
            scheduler.set_online(false);
        }
        if self.pause_on_battery && self.on_battery {
            scheduler.set_battery_paused(true);
        }
        if self.all_paused {
            scheduler.set_user_paused(true);
        }
    }

    /// Look the password up and hand it to the push client.
    fn configure_push(targets: &Rc<RefCell<WatcherTargets>>) {
        let (password, account, lookup) = {
            let mut current = targets.borrow_mut();
            if current.push.is_none() {
                return;
            }
            let Some(setup) = current.push_setup.as_mut() else {
                return;
            };
            setup.asking = true;
            setup.lookup += 1;
            (setup.password.clone(), setup.account.clone(), setup.lookup)
        };
        let weak = Rc::downgrade(targets);
        password(
            &account,
            Box::new(move |password| {
                let Some(targets) = weak.upgrade() else {
                    return;
                };
                let (client, account, password) = {
                    let mut current = targets.borrow_mut();
                    // `stop` forgets the client: a removed account must not
                    // open a channel.
                    let Some(client) = current.push.clone() else {
                        return;
                    };
                    let Some(setup) = current.push_setup.as_mut() else {
                        return;
                    };
                    if setup.lookup != lookup {
                        return;
                    }
                    setup.asking = false;
                    let Some(password) = password else {
                        return;
                    };
                    setup.configured = true;
                    (client, setup.account.clone(), password)
                };
                client.configure(
                    &account.server_url,
                    &account.login_name,
                    &password,
                    account.sync.remote_push_enabled,
                );
            }),
        );
    }

    /// A run just used the password, so it can be read by now.
    fn configure_push_if_missing(targets: &Rc<RefCell<WatcherTargets>>) {
        let missing = targets
            .borrow()
            .push_setup
            .as_ref()
            .is_some_and(|setup| !setup.configured && !setup.asking);
        if missing {
            WatcherTargets::configure_push(targets);
        }
    }

    /// Network availability reaches every folder scheduler and the push client
    /// (mirrors `_network_changed`: `scheduler.set_online` + `push.set_online`).
    fn apply_online(targets: &Rc<RefCell<WatcherTargets>>, online: bool) {
        // Clone the handles and release the borrow before calling out: the
        // push client emits state synchronously through `on_state`, which
        // borrows `targets` again.
        let (schedulers, push) = {
            let mut current = targets.borrow_mut();
            current.offline = !online;
            (current.schedulers.clone(), current.push.clone())
        };
        for scheduler in &schedulers {
            scheduler.set_online(online);
        }
        if let Some(push) = &push {
            push.set_online(online);
        }
        // Network changes also re-evaluate metering and the active SSID.
        WatcherTargets::apply_environment(targets);
    }

    /// Re-read metering/Wi-Fi from the network probe and push the
    /// environment gates (metered, SSID allowlist, quiet hours) to every
    /// scheduler (issues #40, #41, #45).
    fn apply_environment(targets: &Rc<RefCell<WatcherTargets>>) {
        let (skip_metered, allowed_ssids, quiet_hours, probe) = {
            let current = targets.borrow();
            (
                current.skip_metered,
                current.allowed_ssids.clone(),
                current.quiet_hours.clone(),
                current.network_probe.clone(),
            )
        };
        let schedulers = targets.borrow().schedulers.clone();
        let metered = probe.as_ref().map(|probe| probe.is_metered());
        if let Some(metered) = metered {
            targets.borrow_mut().metered = metered;
        }
        for scheduler in &schedulers {
            scheduler.set_skip_metered(skip_metered);
            scheduler.set_allowed_ssids(allowed_ssids.clone());
            scheduler.set_quiet_hours(quiet_hours.clone());
            if let Some(metered) = metered {
                scheduler.set_metered(metered);
            }
        }

        // A lookup starts below if one is still wanted.
        WatcherTargets::cancel_ssid_retry(targets);
        if probe.is_none() || allowed_ssids.is_empty() {
            return;
        }
        // Forget the old name so nothing starts on it while the new one is read.
        targets.borrow_mut().active_ssid = None;
        for scheduler in &schedulers {
            scheduler.set_active_ssid(None);
        }
        WatcherTargets::request_ssid(targets);
    }

    /// Read the Wi-Fi name, unless a lookup is already in flight: that one is
    /// then asked again, because its answer may be older than this call.
    fn request_ssid(targets: &Rc<RefCell<WatcherTargets>>) {
        let (probe, asked_again) = {
            let mut current = targets.borrow_mut();
            if current.allowed_ssids.is_empty() {
                return;
            }
            let Some(probe) = current.network_probe.clone() else {
                return;
            };
            if let Some(asked_again) = &current.ssid_lookup {
                asked_again.set(true);
                return;
            }
            let asked_again = Rc::new(Cell::new(false));
            current.ssid_lookup = Some(asked_again.clone());
            (probe, asked_again)
        };
        let weak = Rc::downgrade(targets);
        probe.request_wifi_ssid(Box::new(move |ssid| {
            let Some(targets) = weak.upgrade() else {
                return;
            };
            {
                let mut current = targets.borrow_mut();
                // `stop` forgets the lookup, and then nobody wants the answer.
                if !current
                    .ssid_lookup
                    .as_ref()
                    .is_some_and(|flight| Rc::ptr_eq(flight, &asked_again))
                {
                    return;
                }
                current.ssid_lookup = None;
            }
            if asked_again.get() {
                WatcherTargets::request_ssid(&targets);
                return;
            }
            let Ok(ssid) = ssid else {
                // The schedulers already have no name, so they keep holding.
                WatcherTargets::arm_ssid_retry(&targets);
                return;
            };
            let schedulers = {
                let mut current = targets.borrow_mut();
                current.active_ssid = ssid.clone();
                current.schedulers.clone()
            };
            for scheduler in &schedulers {
                scheduler.set_active_ssid(ssid.clone());
            }
        }));
    }

    /// Without this the automatic runs of a stable network would stay held
    /// until it changed (issue #377).
    fn arm_ssid_retry(targets: &Rc<RefCell<WatcherTargets>>) {
        WatcherTargets::cancel_ssid_retry(targets);
        let mut current = targets.borrow_mut();
        if current.allowed_ssids.is_empty() {
            return;
        }
        let Some(source) = current.source.clone() else {
            return;
        };
        let weak = Rc::downgrade(targets);
        current.ssid_retry = Some(source.borrow_mut().add_timeout(
            SSID_RETRY_DELAY,
            Box::new(move || {
                let Some(targets) = weak.upgrade() else {
                    return;
                };
                // A fired source must not be cancelled again.
                targets.borrow_mut().ssid_retry = None;
                WatcherTargets::request_ssid(&targets);
            }),
        ));
    }

    fn cancel_ssid_retry(targets: &Rc<RefCell<WatcherTargets>>) {
        let mut current = targets.borrow_mut();
        if let Some(id) = current.ssid_retry.take() {
            if let Some(source) = &current.source {
                source.borrow_mut().cancel(id);
            }
        }
    }

    /// Battery state gates sync only when the global preference is on, exactly
    /// like `_power_changed`'s `pause = general.pause_on_battery and on_battery`.
    fn apply_on_battery(targets: &Rc<RefCell<WatcherTargets>>, on_battery: bool) {
        let pause = {
            let mut current = targets.borrow_mut();
            current.on_battery = on_battery;
            current.pause_on_battery && on_battery
        };
        let schedulers = targets.borrow().schedulers.clone();
        for scheduler in &schedulers {
            scheduler.set_battery_paused(pause);
        }
    }

    /// On wake: replace the push socket, which may be dead without knowing it,
    /// and request a resume sync (mirrors `_resumed`). The client keeps its
    /// credentials, and `connect` does nothing while disabled or offline.
    fn apply_resume(targets: &Rc<RefCell<WatcherTargets>>) {
        let (schedulers, push) = {
            let current = targets.borrow();
            (current.schedulers.clone(), current.push.clone())
        };
        if let Some(push) = &push {
            push.disconnect(true);
            push.connect();
        }
        for scheduler in &schedulers {
            scheduler.request(Trigger::Resume);
        }
    }

    /// Route a remote file hint to every folder of the account.
    ///
    /// The hint carries no folder mapping the app can resolve on its own, so
    /// a `notify_file_id` (issue #183) and a legacy `notify_file` both fan out
    /// to every folder, preserving the original `NotifyPushClient` behaviour.
    fn apply_remote_push(targets: &Rc<RefCell<WatcherTargets>>, _file_ids: Vec<i64>) {
        let schedulers = targets.borrow().schedulers.clone();
        for scheduler in &schedulers {
            scheduler.request(Trigger::RemotePush);
        }
    }

    /// Record the latest push state reported by the client (used for the UI).
    ///
    /// `replaces_interval_poll` says whether a connected channel is trustworthy
    /// enough to stand in for the periodic poll; see
    /// [`push_suppresses_interval_poll`].
    fn store_push_state(
        targets: &Rc<RefCell<WatcherTargets>>,
        state: PushState,
        message: String,
        replaces_interval_poll: bool,
    ) {
        if let Ok(mut current) = targets.try_borrow_mut() {
            let payload = (state, message);
            current.push_state = Some(payload.clone());
            // Issue #185: while push is connected it is the real-time source of
            // truth, so the periodic remote-interval poll can be skipped. Tell
            // every folder scheduler whether to drop `RemoteInterval`.
            //
            // Issue #346: not for every channel. An OpenCloud SSE stream can go
            // silently dead with no way for the client to tell, so there the
            // poll stays armed and the stream only makes it faster.
            let ready = replaces_interval_poll && state == PushState::Connected;
            current.remote_push_ready = ready;
            for scheduler in &current.schedulers {
                scheduler.set_remote_push_ready(ready);
            }
            // Issue #283: the views that show the channel listen here instead
            // of polling. A closed receiver is dropped for good.
            current
                .push_watchers
                .retain(|watcher| watcher.try_send(payload.clone()).is_ok());
        }
    }

    /// A `notify_notification` hint from the push client pokes the app layer's
    /// server-notifications poller (issue #31), when one is installed.
    fn apply_server_notification(targets: &Rc<RefCell<WatcherTargets>>) {
        let callback = targets.borrow().on_server_notification.clone();
        if let Some(callback) = callback {
            callback();
        }
    }
}

/// One running synchronization runtime for a single folder pair.
pub struct FolderRuntime {
    pub folder: FolderConfig,
    state: StateController,
    scheduler: Scheduler,
    timers: crate::core::scheduler::SyncTimers,
    progress_rx: Option<async_channel::Receiver<SyncProgress>>,
    /// Live filesystem watcher feeding `Trigger::LocalInotify`, when enabled.
    ///
    /// The watcher itself is moved into [`Self::watcher_task`]'s closure (it
    /// is not `Clone`); the task owns it and keeps it alive.
    watcher_task: Option<glib::JoinHandle<()>>,
}

impl Clone for FolderRuntime {
    fn clone(&self) -> Self {
        // The clone keeps the live state and scheduler (shared by Rc); the
        // interval timers are rebuilt unarmed, the progress receiver and the
        // watcher task are not moved — the original runtime owns them.
        Self {
            folder: self.folder.clone(),
            state: self.state.clone(),
            scheduler: self.scheduler.clone(),
            timers: self.scheduler.timers(),
            progress_rx: None,
            watcher_task: None,
        }
    }
}

/// Initial delay before retrying a failed filesystem watch, doubling on every
/// failure up to [`WATCHER_RETRY_MAX`] so a permanently broken backend cannot
/// spin the loop (issue #378).
const WATCHER_RETRY_INITIAL: Duration = Duration::from_secs(1);
const WATCHER_RETRY_MAX: Duration = Duration::from_secs(60);

/// How the consumer reacts to a degraded watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DegradedReaction {
    /// Re-register immediately: the event history is incomplete (overflow).
    Rescan,
    /// Warn, request one run and re-register later with a growing delay.
    BackOff,
}

/// Only an [`WatcherError::Overflow`] re-registers immediately. A watch limit,
/// an unavailable backend or an I/O error would fail again right away and spin
/// the loop, so those back off and retry with a growing delay instead
/// (issue #378).
fn react_to_degraded(error: &WatcherError) -> DegradedReaction {
    match error {
        WatcherError::Overflow => DegradedReaction::Rescan,
        WatcherError::WatchLimit(_) | WatcherError::Unavailable(_) | WatcherError::Io(_) => {
            DegradedReaction::BackOff
        }
    }
}

/// The next retry delay after a failed watch: exponential backoff capped at
/// [`WATCHER_RETRY_MAX`].
fn next_retry_delay(previous: Duration) -> Duration {
    (previous * 2).min(WATCHER_RETRY_MAX)
}

impl FolderRuntime {
    /// Build the runtime for one folder pair.
    ///
    /// `runner` performs the reconciliation, `progress_rx` (optional) forwards
    /// parsed progress events to `state` on the GLib main loop, and `source`
    /// is the shared timer backend.
    pub fn new(
        account: &AccountConfig,
        folder: FolderConfig,
        network: &NetworkConfig,
        runner: Box<dyn SyncRunner>,
        source: Rc<RefCell<dyn TimeoutSource>>,
        sync_permit: Option<SyncPermit>,
        progress_rx: Option<async_channel::Receiver<SyncProgress>>,
    ) -> Self {
        let state = StateController::new(AppState::IdleNotSynced);
        let settings = crate::core::triggers::TriggerSettings::from(&account.sync);
        let scheduler = Scheduler::new(
            state.clone(),
            settings,
            runner,
            source.clone(),
            sync_permit,
            None,
        );
        // Issue #35: the scheduler knows which local tree it reconciles so
        // the permit can queue overlapping folders and the external-engine
        // scan can guard the same root.
        scheduler.set_local_root(Some(std::path::PathBuf::from(&folder.local_root)));
        scheduler.set_provider(account.provider);
        if account.delete_guard.enabled {
            scheduler.set_guard(Some(Box::new(DeleteGuard::for_folder(account, &folder))));
        }
        let mut timers = scheduler.timers();
        timers.configure(&crate::core::triggers::TriggerSettings::from(&account.sync));
        let _ = network;
        Self {
            folder,
            state,
            scheduler,
            timers,
            progress_rx,
            watcher_task: None,
        }
    }

    /// Start the filesystem watcher for this folder, when local inotify is
    /// enabled, and forward its events to the scheduler on the main loop.
    ///
    /// Must be called once from the thread owning the main context (the app
    /// startup, never inside unit tests). When the watcher cannot start, the
    /// reason is written to the activity log and the task retries with a
    /// growing delay (issue #378). `Change` events request a
    /// [`Trigger::LocalInotify`] sync; a degraded watcher is rebuilt through
    /// [`FsWatcher::rescan`], which re-registers the tree and emits a
    /// [`WatcherEvent::Rescan`].
    pub fn connect_watcher(&mut self, account: &AccountConfig, logger: Option<LogBuffer>) {
        if !account.sync.local_inotify_enabled || self.watcher_task.is_some() {
            return;
        }
        let root = std::path::PathBuf::from(&self.folder.local_root);
        let matcher = ExclusionMatcher::for_sync(&account.sync);
        let scheduler = self.scheduler.clone();
        let task = glib::spawn_future_local(async move {
            // Start the watcher, retrying with a growing delay while the
            // backend stays unavailable (folder on an unmounted disk, no
            // watches left). Each failure is written to the activity log so
            // the user knows why local changes wait for the poll (issue #378).
            let mut start_delay = WATCHER_RETRY_INITIAL;
            let (mut watcher, receiver) = loop {
                match FsWatcher::start(&root, matcher.clone()) {
                    Ok(pair) => break pair,
                    Err(error) => {
                        if let Some(logger) = &logger {
                            let folder = root.display().to_string();
                            logger.append(
                                &t("Cannot monitor changes in {folder}: {reason}")
                                    .replace("{folder}", &folder)
                                    .replace("{reason}", error.reason()),
                            );
                        }
                        glib::timeout_future(start_delay).await;
                        start_delay = next_retry_delay(start_delay);
                    }
                }
            };
            let mut retry_delay = WATCHER_RETRY_INITIAL;
            while let Ok(event) = receiver.recv().await {
                // An overflow may have been flagged while the buffer was full
                // (issue #134): it cannot be delivered through the full
                // channel, so the consumer rescans on the flag instead.
                if watcher.take_overflow() {
                    watcher.rescan();
                }
                match event {
                    WatcherEvent::Change(path) => {
                        // Issue #374: pass the changed path so the scheduler can
                        // ignore the engine's own writes and only queue genuine
                        // local edits.
                        scheduler.local_change(path);
                    }
                    WatcherEvent::Rescan => {
                        scheduler.request(Trigger::LocalInotify);
                    }
                    WatcherEvent::Degraded(error) => match react_to_degraded(&error) {
                        DegradedReaction::Rescan => watcher.rescan(),
                        DegradedReaction::BackOff => {
                            // Re-registering right away would fail again and
                            // spin the loop (issue #378): warn, ask for one run
                            // so the missed events reconcile, and retry later.
                            if let Some(logger) = &logger {
                                let folder = root.display().to_string();
                                logger.append(
                                    &t("Change monitoring was interrupted for {folder}: {reason}")
                                        .replace("{folder}", &folder)
                                        .replace("{reason}", error.reason()),
                                );
                            }
                            scheduler.request(Trigger::LocalInotify);
                            glib::timeout_future(retry_delay).await;
                            watcher.rescan();
                            retry_delay = next_retry_delay(retry_delay);
                        }
                    },
                }
            }
        });
        self.watcher_task = Some(task);
    }

    /// Abort the filesystem watcher task, if one is running, and forget it.
    ///
    /// Aborting (not dropping) the [`glib::JoinHandle`] stops the task: a
    /// dropped handle detaches it and a removed folder would keep its inotify
    /// watches until the app closes (issue #378).
    fn abort_watcher(&mut self) {
        if let Some(task) = self.watcher_task.take() {
            task.abort();
        }
    }

    /// Reconcile the filesystem watcher with the current sync settings: create
    /// it when local inotify is enabled, abort it otherwise, applying any new
    /// exclusion patterns. Must be called from the main-loop thread (production)
    /// like [`connect_watcher`](Self::connect_watcher).
    pub fn reconcile_watcher(&mut self, account: &AccountConfig, logger: Option<LogBuffer>) {
        self.abort_watcher();
        self.connect_watcher(account, logger);
    }

    /// Forward parsed progress events to `state` on the GLib main loop.
    ///
    /// Must be called once from the thread owning the main context (the app
    /// startup, never inside unit tests); the receiver is moved and the
    /// forwarder runs until the engine closes the channel.
    pub fn connect_progress(&mut self) {
        let Some(progress_rx) = self.progress_rx.take() else {
            return;
        };
        let state_for_progress = self.state.clone();
        // Issue #145: the engine's sender survives across runs, so events
        // still in the buffer after a run finishes are drained AFTER the
        // scheduler cleared the label. The scheduler flips this flag off at
        // run end; while it is off, residual events are dropped so they
        // cannot repaint the row.
        let run_active = std::rc::Rc::new(std::cell::Cell::new(false));
        self.scheduler.set_run_active(run_active.clone());
        // Issue #148: startup syncs begin before connect_progress() wires the
        // forwarder, so the flag would stay false for the entire first run and
        // the UI would show no per-file progress. Seed it from the scheduler
        // state when connecting, so an in-flight run keeps emitting events.
        if self.scheduler.is_running() {
            run_active.set(true);
        }
        glib::spawn_future_local(async move {
            while let Ok(progress) = progress_rx.recv().await {
                if !run_active.get() {
                    continue;
                }
                state_for_progress.set_progress(Some(progress));
            }
        });
    }

    /// Build the production runner (the native engine) and its progress
    /// channel for one folder pair.
    pub fn engine_for(
        account: &AccountConfig,
        folder: &FolderConfig,
        network: &NetworkConfig,
        credentials: Option<std::sync::Arc<dyn crate::nextcloud::credentials::CredentialSource>>,
        engine_writes: EngineWrites,
    ) -> (Box<dyn SyncRunner>, async_channel::Receiver<SyncProgress>) {
        let (tx, rx) = async_channel::bounded(256);
        let mut runner = crate::nextcloud::native_runner::NativeEngineRunner::new(
            account.clone(),
            folder.clone(),
            network.clone(),
            tx,
        )
        .with_engine_writes(engine_writes);
        if let Some(source) = credentials {
            runner = runner.with_credentials(source);
        }
        (Box::new(runner), rx)
    }

    /// The state controller for this folder.
    pub fn state(&self) -> StateController {
        self.state.clone()
    }

    /// The scheduler driving this folder.
    pub fn scheduler(&self) -> Scheduler {
        self.scheduler.clone()
    }

    /// Request an immediate manual synchronization.
    pub fn sync_now(&self) {
        self.scheduler
            .request(crate::core::triggers::Trigger::Manual);
    }

    /// Pause or resume this folder by user request.
    pub fn set_paused(&self, paused: bool) {
        self.scheduler.set_user_paused(paused);
    }

    /// Whether the user has paused this folder.
    pub fn user_paused(&self) -> bool {
        self.scheduler.user_paused()
    }

    /// Reconfigure the scheduler, runner and interval timers from the account
    /// sync settings.
    pub fn reconfigure(&mut self, account: &AccountConfig) {
        self.scheduler.update_sync_config(&account.sync);
        self.scheduler.update_login_name(&account.login_name);
        self.timers
            .configure(&crate::core::triggers::TriggerSettings::from(&account.sync));
    }

    /// Install or remove the deletion guard from the running scheduler
    /// (issue #104). Disabling also clears a pending deletion alert so the
    /// folder unblocks immediately, without a restart.
    pub fn set_guard_enabled(&self, enabled: bool, account: &AccountConfig) {
        // Push the setting to the engine as well, so a change in Settings
        // reaches the engine guard on the next run without a restart (#418).
        self.scheduler.update_delete_guard(&account.delete_guard);
        if enabled {
            self.scheduler
                .set_guard(Some(Box::new(DeleteGuard::for_folder(
                    account,
                    &self.folder,
                ))));
        } else {
            self.scheduler.set_guard(None);
            self.scheduler.clear_delete_alert();
        }
    }

    /// Lift the credential-rejection gate on this folder (issue #72): the
    /// scheduler then reconciles manually with the renewed credentials.
    pub fn credentials_renewed(&self) {
        self.scheduler.credentials_renewed();
    }

    /// Stop the scheduler, cancelling pending work and timers, and abort the
    /// filesystem watcher so a removed folder drops its inotify watches
    /// (issue #378).
    pub fn stop(&mut self) {
        self.scheduler.stop();
        self.timers.stop();
        self.abort_watcher();
    }
}

/// Neutral scheduler facade for an account without sync folders.
///
/// The account controls read the scheduler state unconditionally; without
/// folders there is no real scheduler, so these return neutral values.
#[derive(Clone, Default)]
pub struct NeutralScheduler;

impl NeutralScheduler {
    pub fn user_paused(&self) -> bool {
        false
    }
    pub fn battery_paused(&self) -> bool {
        false
    }
    pub fn delete_alert(&self) -> Option<DeleteAlert> {
        None
    }
    pub fn sync_now(&self) {}
    pub fn set_paused(&self, _paused: bool) {}
    pub fn approve_delete_once(&self) {}
    pub fn restore_from_server(&self) {}
}

/// The account-level scheduler surface the view consumes.
#[derive(Clone)]
pub enum SchedulerFacade {
    Real(Scheduler),
    Neutral(NeutralScheduler),
}

/// One activity-log line for a finished run, translated to the active locale.
pub fn outcome_log_line(outcome: &crate::core::scheduler::SyncOutcome) -> &'static str {
    match outcome {
        crate::core::scheduler::SyncOutcome::Success => t("Synchronization completed"),
        crate::core::scheduler::SyncOutcome::Conflict => {
            t("Synchronization completed with conflicts")
        }
        crate::core::scheduler::SyncOutcome::AuthFailed => {
            t("Synchronization failed: credentials rejected")
        }
        crate::core::scheduler::SyncOutcome::NoCredentials => {
            t("Synchronization blocked: no saved credentials")
        }
        crate::core::scheduler::SyncOutcome::KeyringLocked => {
            t("Synchronization blocked: password keyring is locked")
        }
        crate::core::scheduler::SyncOutcome::KeyringUnavailable => {
            t("Synchronization blocked: password keyring is not available")
        }
        crate::core::scheduler::SyncOutcome::AnotherUser => {
            t("Synchronization blocked: the user name belongs to another user")
        }
        crate::core::scheduler::SyncOutcome::ConfiguredTwice => {
            t("This local folder is configured twice. Remove one of them.")
        }
        crate::core::scheduler::SyncOutcome::Failed => t("Synchronization failed — view the log"),
        crate::core::scheduler::SyncOutcome::NetworkError => {
            t("Synchronization blocked: the server is unreachable")
        }
        crate::core::scheduler::SyncOutcome::DeleteGuardBlocked => {
            t("Synchronization blocked: review the deletion")
        }
    }
}

impl SchedulerFacade {
    pub fn user_paused(&self) -> bool {
        match self {
            Self::Real(scheduler) => scheduler.user_paused(),
            Self::Neutral(neutral) => neutral.user_paused(),
        }
    }
    pub fn battery_paused(&self) -> bool {
        match self {
            Self::Real(scheduler) => scheduler.battery_paused(),
            Self::Neutral(neutral) => neutral.battery_paused(),
        }
    }
    pub fn delete_alert(&self) -> Option<DeleteAlert> {
        match self {
            Self::Real(scheduler) => scheduler.delete_alert(),
            Self::Neutral(neutral) => neutral.delete_alert(),
        }
    }
    pub fn sync_now(&self) {
        match self {
            Self::Real(scheduler) => scheduler.request(crate::core::triggers::Trigger::Manual),
            Self::Neutral(neutral) => neutral.sync_now(),
        }
    }
    pub fn set_paused(&self, paused: bool) {
        match self {
            Self::Real(scheduler) => scheduler.set_user_paused(paused),
            Self::Neutral(neutral) => neutral.set_paused(paused),
        }
    }
    pub fn approve_delete_once(&self) {
        match self {
            Self::Real(scheduler) => scheduler.approve_delete_once(),
            Self::Neutral(neutral) => neutral.approve_delete_once(),
        }
    }
    pub fn restore_from_server(&self) {
        match self {
            Self::Real(scheduler) => scheduler.restore_from_server(),
            Self::Neutral(neutral) => neutral.restore_from_server(),
        }
    }
}

/// One account with zero or more running folder runtimes.
#[derive(Clone)]
pub struct AccountRuntime {
    pub account: AccountConfig,
    folders: HashMap<String, FolderRuntime>,
    aggregate: AggregateStateController,
    idle: Option<StateController>,
    source: Rc<RefCell<dyn TimeoutSource>>,
    sync_permit: Option<SyncPermit>,
    network: NetworkConfig,
    /// System-wide watchers (network/power/suspend), owned per account like the
    /// Python `RuntimeController`. Started in [`Self::start`], stopped in
    /// [`Self::stop`].
    network_watcher: Option<NetworkWatcher>,
    power_watcher: Option<PowerWatcher>,
    /// Repeating timer that re-reads the battery while the preference is on.
    power_poll: Option<u64>,
    suspend_watcher: Option<SuspendWatcher>,
    /// Push client (notify_push, or SSE on OpenCloud). Built even when the
    /// account has remote push disabled; `configure` decides whether it runs.
    push: Option<NotifyPushClient>,
    /// Live handles the watcher callbacks fan out to (shared with the closures).
    targets: Rc<RefCell<WatcherTargets>>,
    /// Builds the production watchers on `start`; tests swap in fakes.
    watcher_factory: WatcherFactory,
    /// Whether [`Self::connect_glue`] ran: folders added later need it too.
    glue_connected: bool,
    /// What [`Self::connect_logger`] was given, for folders added later.
    activity: Option<ActivitySink>,
    /// What [`Self::set_delete_review_handler`] was given, for the same.
    delete_review: Option<DeleteReviewHandler>,
    /// Poller of the notifications the server keeps for this account.
    server_notifications: Option<Rc<ServerNotificationWatcher>>,
    /// Folders stopped because the login is of another user, which is told once
    /// for the whole account (#396).
    another_user: Rc<RefCell<HashSet<String>>>,
}

/// Whether the end of a run of `folder` may raise a notification. All the
/// folders of an account stop for the same reason when its login is of another
/// user, so only the first one tells. That is over when one of them (`stopped`)
/// synchronizes again: a network error in between says nothing, and neither
/// does a folder that never stopped.
fn worth_telling(stopped: &mut HashSet<String>, folder: &str, outcome: &SyncOutcome) -> bool {
    match outcome {
        SyncOutcome::AnotherUser => {
            let first = stopped.is_empty();
            stopped.insert(folder.to_string());
            first
        }
        SyncOutcome::Success | SyncOutcome::Conflict => {
            if stopped.contains(folder) {
                stopped.clear();
            }
            true
        }
        _ => true,
    }
}

/// Where finished runs are reported: the activity log and, when enabled, a
/// desktop notification for problem outcomes.
#[derive(Clone)]
pub struct ActivitySink {
    pub logger: crate::core::log::LogBuffer,
    pub notifier: Option<Rc<dyn crate::core::notifications::DesktopNotifier>>,
    /// Shared, so that a change in Settings reaches every folder (#399).
    pub notifications_enabled: Rc<Cell<bool>>,
}

/// One activity-log line for a finished run: a human readable account label
/// (`login@host`) and the folder's local path instead of the internal SHA-256
/// ids, so the Recent tab rows read naturally (issue #33). A failed run also
/// carries the engine's error text so the log names the cause (issue #373).
pub fn activity_line(
    login_name: &str,
    server_url: &str,
    local_root: &str,
    result: &crate::core::scheduler::SyncResult,
) -> String {
    let mut line = format!(
        "{}@{} · {}: {}",
        login_name,
        crate::util::url::server_host(server_url),
        local_root,
        match result.server_failure {
            Some(failure) if result.outcome == crate::core::scheduler::SyncOutcome::Failed =>
                crate::core::scheduler::server_failure_message(failure),
            cause @ Some(_)
                if result.outcome == crate::core::scheduler::SyncOutcome::NetworkError =>
                crate::core::scheduler::unavailable_message(cause),
            _ => outcome_log_line(&result.outcome).to_string(),
        }
    );
    if let Some(error) = &result.error {
        // A keyring error is a fragment, not a sentence of its own.
        if result.outcome == crate::core::scheduler::SyncOutcome::KeyringUnavailable {
            line.push_str(&format!(" ({error})"));
        } else {
            line.push(' ');
            line.push_str(error);
        }
    }
    line
}

impl AccountRuntime {
    /// Create a runtime for one account. No folders are started yet; call
    /// [`start`](Self::start) or [`sync_folders`](Self::sync_folders).
    ///
    /// `pause_on_battery` applies the global `general.pause_on_battery`
    /// preference at construction time (the Python applies it live in
    /// `_power_changed`; the runtime also exposes
    /// [`set_pause_on_battery`](Self::set_pause_on_battery) for changes).
    pub fn new(
        account: AccountConfig,
        network: NetworkConfig,
        source: Rc<RefCell<dyn TimeoutSource>>,
        sync_permit: Option<SyncPermit>,
        pause_on_battery: bool,
    ) -> Self {
        let targets = WatcherTargets {
            pause_on_battery,
            source: Some(source.clone()),
            ..WatcherTargets::default()
        };
        Self {
            account,
            folders: HashMap::new(),
            aggregate: AggregateStateController::new(),
            idle: None,
            source,
            sync_permit,
            network,
            network_watcher: None,
            power_watcher: None,
            power_poll: None,
            suspend_watcher: None,
            push: None,
            targets: Rc::new(RefCell::new(targets)),
            watcher_factory: default_watcher_factory(),
            glue_connected: false,
            another_user: Rc::default(),
            activity: None,
            delete_review: None,
            server_notifications: None,
        }
    }

    pub fn account_id(&self) -> &str {
        &self.account.id
    }

    /// The aggregated (worst) state across this account's folders.
    pub fn state(&self) -> AggregateStateController {
        self.aggregate.clone()
    }

    /// The `StateController`s that feed this account's aggregate. The manager
    /// subscribes these to build its own global aggregate.
    pub fn state_sources(&self) -> Vec<StateController> {
        let mut sources: Vec<StateController> =
            self.folders.values().map(|folder| folder.state()).collect();
        if let Some(idle) = &self.idle {
            sources.push(idle.clone());
        }
        sources
    }

    /// The folder runtimes keyed by folder id.
    pub fn folders(&self) -> &HashMap<String, FolderRuntime> {
        &self.folders
    }

    /// The scheduler surface used by the account controls: the first folder's
    /// scheduler, or a neutral facade when there are no folders.
    pub fn scheduler(&self) -> SchedulerFacade {
        match self.folders.values().next() {
            Some(folder_runtime) => SchedulerFacade::Real(folder_runtime.scheduler()),
            None => SchedulerFacade::Neutral(NeutralScheduler),
        }
    }

    /// The last successful sync timestamp of the account, if any.
    pub fn last_successful_sync(&self) -> Option<&str> {
        self.account.runtime.last_successful_sync.as_deref()
    }

    /// The notify_push client for this account, if one was mounted.
    ///
    /// The app layer holds the account credentials and calls
    /// [`NotifyPushClient::configure`] with them (the Python does this in
    /// `_configure_push` once the keyring resolves the password). The runtime
    /// owns the client lifecycle (construction, online/offline and resume
    /// wiring) but not the credential handshake.
    pub fn push_client(&self) -> Option<NotifyPushClient> {
        self.push.clone()
    }

    /// Show the server's own notifications (shares, comments, mentions) on the
    /// desktop (issue #31). Nextcloud only: OpenCloud has no such API, even if
    /// it has a push channel (issue #346). A push hint asks at once, and the
    /// poller covers the rest. Reads what [`Self::connect_logger`] was given.
    fn connect_server_notifications(&mut self, store: &ConfigStore) {
        if !server_notifications_supported(self.account.provider) {
            return;
        }
        let Some((logger, notifier)) = self
            .activity
            .as_ref()
            .and_then(|sink| Some((sink.logger.clone(), sink.notifier.clone()?)))
        else {
            return;
        };
        self.stop_server_notifications();
        let watcher = Rc::new(ServerNotificationWatcher::new(
            store.clone(),
            self.account.id.clone(),
            self.account.server_url.clone(),
            self.account.login_name.clone(),
            notifier,
            logger,
        ));
        self.targets.borrow_mut().on_server_notification = Some(Rc::new({
            let watcher = Rc::clone(&watcher);
            move || watcher.poke()
        }));
        watcher.start();
        self.server_notifications = Some(watcher);
    }

    fn stop_server_notifications(&mut self) {
        if let Some(watcher) = self.server_notifications.take() {
            watcher.stop();
        }
        self.targets.borrow_mut().on_server_notification = None;
    }

    /// Sign the push client in with the password `password` finds, now and
    /// whenever the credentials change.
    fn connect_push(&self, password: PasswordLookup) {
        self.targets.borrow_mut().push_setup = Some(PushSetup {
            password,
            account: self.account.clone(),
            configured: false,
            asking: false,
            lookup: 0,
        });
        WatcherTargets::configure_push(&self.targets);
    }

    /// Report the deletion reviews of every folder, including later ones.
    fn set_delete_review_handler(&mut self, handler: DeleteReviewHandler) {
        for runtime in self.folders.values() {
            self.connect_folder_review(runtime, &handler);
        }
        self.delete_review = Some(handler);
    }

    fn connect_folder_review(&self, runtime: &FolderRuntime, handler: &DeleteReviewHandler) {
        let account_id = self.account.id.clone();
        let folder_id = runtime.folder.id.clone();
        let handler = handler.clone();
        runtime
            .scheduler()
            .set_on_delete_review(Some(Rc::new(move |raised, alert| {
                handler(&account_id, &folder_id, raised, alert)
            })));
    }

    /// Pause or resume every folder, and keep it for the ones added later.
    fn set_all_paused(&self, paused: bool) {
        self.targets.borrow_mut().all_paused = paused;
        for runtime in self.folders.values() {
            runtime.set_paused(paused);
        }
    }

    /// Connect an activity logger to every folder scheduler: one line per
    /// finished run with its outcome. The logger is shared (`LogBuffer` is
    /// `Clone` over a shared buffer), so the UI recent/log views see the same
    /// lines the engine writes. When `notifications` is enabled, problem
    /// outcomes also raise a desktop notification through `notifier`.
    pub fn connect_logger(&mut self, activity: ActivitySink) {
        for runtime in self.folders.values() {
            self.connect_folder_logger(runtime, &activity);
        }
        self.activity = Some(activity);
        self.connect_push_logger();
    }

    /// Log when the push channel stops working and when it is back. The client
    /// and the logger arrive in either order.
    fn connect_push_logger(&self) {
        if let (Some(push), Some(activity)) = (&self.push, &self.activity) {
            let logger = activity.logger.clone();
            push.set_on_log(move |line| logger.append(line));
        }
    }

    fn connect_folder_logger(&self, runtime: &FolderRuntime, activity: &ActivitySink) {
        // Human readable account label (`login@host`) and folder local path
        // instead of the internal SHA-256 ids, so the Recent tab rows read
        // naturally (issue #33).
        let login_name = self.account.login_name.clone();
        let server_url = self.account.server_url.clone();
        let folder_path = runtime.folder.local_root.clone();
        let activity = activity.clone();
        let folder_id = runtime.folder.id.clone();
        let stopped = Rc::clone(&self.another_user);
        let targets = Rc::downgrade(&self.targets);
        // A server error is retried for as long as it lasts: one notification
        // until a run ends well (#478).
        let server_failure_notified = Cell::new(false);
        runtime
            .scheduler()
            .set_on_completed(Some(Box::new(move |result| {
                if matches!(result.outcome, SyncOutcome::Success | SyncOutcome::Conflict) {
                    server_failure_notified.set(false);
                    if let Some(targets) = targets.upgrade() {
                        WatcherTargets::configure_push_if_missing(&targets);
                    }
                }
                activity.logger.append(&activity_line(
                    &login_name,
                    &server_url,
                    &folder_path,
                    result,
                ));
                let tell = worth_telling(&mut stopped.borrow_mut(), &folder_id, &result.outcome);
                let enabled = activity.notifications_enabled.get();
                if !enabled {
                    // Nothing was told.
                    stopped.borrow_mut().clear();
                }
                if !tell {
                    return;
                }
                // An unavailable server is not notified, so it does not count.
                let repeated = enabled
                    && result.outcome == SyncOutcome::Failed
                    && result.server_failure.is_some()
                    && server_failure_notified.replace(true);
                if let Some(notifier) = activity.notifier.as_ref().filter(|_| !repeated) {
                    crate::core::notifications::notify_for_result(
                        notifier,
                        enabled,
                        &folder_path,
                        result,
                    );
                }
            })));
    }

    /// The latest notify_push state and message reported by the client.
    pub fn push_state(&self) -> Option<(PushState, String)> {
        self.targets.borrow().push_state.clone()
    }

    /// Listen for later push state changes (issue #283). Read `push_state`
    /// first for the current value: the receiver only yields what happens next.
    pub fn subscribe_push_state(&self) -> async_channel::Receiver<(PushState, String)> {
        let (sender, receiver) = async_channel::unbounded();
        self.targets.borrow_mut().push_watchers.push(sender);
        receiver
    }

    /// Apply a change of the global `pause_on_battery` preference at runtime,
    /// re-evaluating the current battery state.
    pub fn set_pause_on_battery(&mut self, enabled: bool) {
        let pause = {
            let mut current = self.targets.borrow_mut();
            current.pause_on_battery = enabled;
            current.pause_on_battery && current.on_battery
        };
        let schedulers = self.targets.borrow().schedulers.clone();
        for scheduler in &schedulers {
            scheduler.set_battery_paused(pause);
        }
        self.poll_power();
    }

    /// (Re)arm the battery poll, only while the preference asks for it.
    fn poll_power(&mut self) {
        if let Some(id) = self.power_poll.take() {
            self.source.borrow_mut().cancel(id);
        }
        if !self.targets.borrow().pause_on_battery {
            return;
        }
        let Some(watcher) = self.power_watcher.clone() else {
            return;
        };
        self.power_poll = Some(self.source.borrow_mut().add_repeating(
            POWER_POLL_INTERVAL,
            Box::new(move || watcher.clone().refresh()),
        ));
    }

    /// Start runtimes for every configured folder and wire the system watchers
    /// (network/power/suspend) and the notify_push client.
    /// Apply the global environment gates (metered networks, Wi-Fi allowlist,
    /// quiet hours) to this account's schedulers (issues #40, #41, #45).
    /// The network probe re-reads metering/SSID immediately; later network
    /// changes re-apply the same values through the watcher callback.
    pub fn set_environment(
        &self,
        skip_metered: bool,
        allowed_ssids: Vec<String>,
        quiet_hours: Option<(String, String)>,
    ) {
        {
            let mut targets = self.targets.borrow_mut();
            targets.skip_metered = skip_metered;
            targets.allowed_ssids = allowed_ssids;
            targets.quiet_hours = quiet_hours;
            targets.environment_known = true;
            if targets.network_probe.is_none() {
                targets.network_probe = Some(Rc::new(crate::core::network::GioNetworkProbe::new()));
            }
        }
        WatcherTargets::apply_environment(&self.targets);
    }

    pub fn start(&mut self) {
        self.prime();
        self.mount_watchers();
    }

    /// Bring the folder runtimes up without the system watchers (used by
    /// [`start`](Self::start) and by tests that drive the watchers themselves).
    fn prime(&mut self) {
        self.sync_folders();
        if self.folders.is_empty() && self.idle.is_none() {
            let idle = StateController::new(AppState::IdleOk);
            idle.set(AppState::IdleOk, t("Connected. Add folders from Settings."));
            self.aggregate.add(idle.clone());
            self.idle = Some(idle);
        }
    }

    /// Build the production watchers through [`Self::watcher_factory`] and the
    /// push client, then mount them.
    fn mount_watchers(&mut self) {
        let WatcherBundle {
            network,
            power,
            suspend,
        } = (self.watcher_factory)();
        let push = self.default_push();
        self.mount(network, power, suspend, push);
        // Synchronize every folder once at startup (production only; tests
        // drive their own triggers). Without this the app sits idle until an
        // event or interval fires, so a fresh install never compares the
        // trees and the not-yet-synchronized state sticks until a manual run.
        //
        // Issue #154: request the runs in the configured folder order, not
        // the HashMap's (random) iteration order. The shared one-at-a-time
        // permit wakes its waiters FIFO, so the request order IS the run
        // order; following the configuration keeps the startup backlog
        // stable and matching the folder list the window shows.
        for runtime in self.ordered_folders() {
            runtime.scheduler().request(Trigger::Startup);
        }
    }

    /// The folder runtimes in the account's configured order.
    ///
    /// `self.folders` is a HashMap, so its iteration order is random per
    /// process; any fan-out whose order is user-visible (the startup sync
    /// requests and the watcher target list, issue #154) must follow the
    /// configuration instead.
    fn ordered_folders(&self) -> Vec<&FolderRuntime> {
        self.account
            .folders
            .iter()
            .filter_map(|folder| self.folders.get(&folder.id))
            .collect()
    }

    /// Wire the GLib main-loop consumers for every folder runtime: the local
    /// filesystem watcher and the live progress forwarder.
    ///
    /// Production only: called by the app after [`Self::start`], on the thread
    /// owning the main context. The unit tests drive the runtimes through
    /// [`start_without_watchers`](Self::start_without_watchers) and never call
    /// this, so they stay deterministic without a GLib loop.
    pub fn connect_glue(&mut self) {
        let account = self.account.clone();
        let logger = self
            .activity
            .as_ref()
            .map(|activity| activity.logger.clone());
        for runtime in self.folders.values_mut() {
            runtime.connect_watcher(&account, logger.clone());
            runtime.connect_progress();
        }
        self.glue_connected = true;
    }

    /// Wire callbacks to the given watchers, start them and keep them for
    /// [`Self::stop`]. Injecting the watchers keeps tests deterministic.
    fn mount(
        &mut self,
        mut network: NetworkWatcher,
        mut power: PowerWatcher,
        mut suspend: SuspendWatcher,
        push: Option<NotifyPushClient>,
    ) {
        {
            let mut targets = self.targets.borrow_mut();
            targets.push = push.clone();
        }
        let network_targets = Rc::clone(&self.targets);
        network.set_callback(move |online| WatcherTargets::apply_online(&network_targets, online));
        let refresh_targets = Rc::clone(&self.targets);
        network.set_refresh_callback(move || WatcherTargets::apply_environment(&refresh_targets));
        let power_targets = Rc::clone(&self.targets);
        power.set_callback(move |on_battery| {
            WatcherTargets::apply_on_battery(&power_targets, on_battery)
        });
        let suspend_targets = Rc::clone(&self.targets);
        let resumed_power = power.clone();
        suspend.set_on_resume(move || {
            // The charger may have been plugged or pulled while asleep.
            resumed_power.clone().refresh();
            WatcherTargets::apply_resume(&suspend_targets);
        });

        // `start` reports the current network/battery state synchronously, which
        // fans out to the schedulers through the callbacks above.
        network.start();
        power.start();
        suspend.start();

        self.network_watcher = Some(network);
        self.power_watcher = Some(power);
        self.suspend_watcher = Some(suspend);
        self.push = push;
        self.connect_push_logger();
        self.poll_power();
    }

    /// Build the notify_push client for this account, or `None` when the
    /// provider has no push channel or the account disabled it.
    fn default_push(&self) -> Option<NotifyPushClient> {
        // Built whenever the provider has a channel, even if the account keeps
        // it disabled: the Settings switch must be able to turn it on without
        // a restart (issue #287). `configure` decides whether it runs.
        if !remote_push_supported(self.account.provider) {
            return None;
        }
        let file_targets = Rc::clone(&self.targets);
        let notification_targets = Rc::clone(&self.targets);
        let state_targets = Rc::clone(&self.targets);
        Some(NotifyPushClient::new(
            self.account.provider,
            move |file_ids| WatcherTargets::apply_remote_push(&file_targets, file_ids),
            move || WatcherTargets::apply_server_notification(&notification_targets),
            {
                let replaces_interval_poll = push_suppresses_interval_poll(self.account.provider);
                move |state, message| {
                    WatcherTargets::store_push_state(
                        &state_targets,
                        state,
                        message,
                        replaces_interval_poll,
                    )
                }
            },
        ))
    }

    /// Refresh the shared scheduler list watched by the system callbacks from
    /// the current folder runtimes (folders can be added or removed at runtime).
    ///
    /// The resume and remote-push callbacks request one sync per folder
    /// through this list, so it follows the configured folder order (issue
    /// #154), exactly like the startup fan-out.
    fn sync_targets(&self) {
        let schedulers: Vec<Scheduler> = self
            .ordered_folders()
            .iter()
            .map(|folder| folder.scheduler())
            .collect();
        self.targets.borrow_mut().schedulers = schedulers;
    }

    /// Take a fresh account configuration: reconcile the folders and start or
    /// stop the push channel when its preference changed (issue #287).
    fn apply_account(&mut self, account: &AccountConfig) {
        let push_was_enabled = self.account.sync.remote_push_enabled;
        let renamed = self.account.login_name != account.login_name;
        // The proxy and the certificate switch wait for a restart, also for a
        // folder added meanwhile: the folders of an account connect alike.
        let started = std::mem::replace(&mut self.account, account.clone());
        self.account.custom_proxy = started.custom_proxy;
        self.account.trust_invalid_certificates = started.trust_invalid_certificates;
        if let Some(setup) = self.targets.borrow_mut().push_setup.as_mut() {
            setup.account = account.clone();
        }
        for runtime in self.folders.values_mut() {
            runtime.reconfigure(account);
            // Reconcile the filesystem watcher with the new settings ("Monitor
            // filesystem changes" and the exclusion patterns). Only in
            // production (the main-loop thread): the tests drive the runtimes
            // without GLib, so the watcher task is left untouched there.
            if self.glue_connected {
                let logger = self
                    .activity
                    .as_ref()
                    .map(|activity| activity.logger.clone());
                runtime.reconcile_watcher(account, logger);
            }
        }
        // The log lines name the user.
        if let Some(activity) = self.activity.as_ref().filter(|_| renamed) {
            for runtime in self.folders.values() {
                self.connect_folder_logger(runtime, activity);
            }
        }
        self.sync_folders();
        if push_was_enabled != account.sync.remote_push_enabled {
            if let Some(client) = &self.push {
                client.set_enabled(account.sync.remote_push_enabled);
            }
        }
    }

    /// Reconcile the folder runtimes with the account's current folders.
    pub fn sync_folders(&mut self) {
        let desired = self.account.folders.clone();
        // The id leaves the space out, and an import may bring another one.
        let wanted: HashSet<(String, Option<String>)> = desired
            .iter()
            .map(|folder| (folder.id.clone(), folder.space_id.clone()))
            .collect();
        for (folder_id, space_id) in self
            .folders
            .iter()
            .map(|(id, runtime)| (id.clone(), runtime.folder.space_id.clone()))
            .collect::<Vec<_>>()
        {
            if !wanted.contains(&(folder_id.clone(), space_id)) {
                if let Some(mut runtime) = self.folders.remove(&folder_id) {
                    self.another_user.borrow_mut().remove(&folder_id);
                    let state = runtime.state();
                    runtime.stop();
                    self.aggregate.remove(&state);
                }
            }
        }
        for folder in desired {
            self.ensure_folder(folder);
        }
        // "Connected. Add folders from Settings." is over with the first one.
        if !self.folders.is_empty() {
            if let Some(idle) = self.idle.take() {
                self.aggregate.remove(&idle);
            }
        }
        self.sync_targets();
    }

    /// Lift the credential-rejection gate on every folder (issue #72):
    /// called after the user re-enters credentials for this account. The push
    /// client takes the new password too.
    pub fn credentials_renewed(&self) {
        WatcherTargets::configure_push(&self.targets);
        for runtime in self.folders.values() {
            runtime.credentials_renewed();
        }
    }

    /// Apply the deletion-guard setting to every folder runtime in place
    /// (issue #104). Disabling also clears a pending deletion alert so a
    /// blocked folder unblocks without a restart.
    pub fn apply_guard_config(&self, account: &AccountConfig) {
        for runtime in self.folders.values() {
            runtime.set_guard_enabled(account.delete_guard.enabled, account);
        }
    }

    fn ensure_folder(&mut self, folder: FolderConfig) {
        if self.folders.contains_key(&folder.id) {
            return;
        }
        let engine_writes = EngineWrites::default();
        let (runner, progress_rx) = FolderRuntime::engine_for(
            &self.account,
            &folder,
            &self.network,
            None,
            engine_writes.clone(),
        );
        let mut runtime = FolderRuntime::new(
            &self.account,
            folder,
            &self.network,
            runner,
            self.source.clone(),
            self.sync_permit.clone(),
            Some(progress_rx),
        );
        // Issue #374: the scheduler shares the engine-write registry with the
        // runner, so it can ignore only the paths the engine itself wrote.
        runtime.scheduler().set_engine_writes(engine_writes);
        let state = runtime.state();
        self.aggregate.add(state);
        // The app wires the folders it starts with once, at startup. One added
        // later has to be wired here, before its first run (#356).
        if self.glue_connected {
            let logger = self
                .activity
                .as_ref()
                .map(|activity| activity.logger.clone());
            runtime.connect_watcher(&self.account, logger);
            runtime.connect_progress();
        }
        if let Some(activity) = &self.activity {
            self.connect_folder_logger(&runtime, activity);
        }
        if let Some(handler) = &self.delete_review {
            self.connect_folder_review(&runtime, handler);
        }
        self.targets.borrow().inherit(&runtime.scheduler());
        // A folder added while the app runs starts synchronizing right away
        // (in production; tests mount their own watchers and triggers).
        if self.network_watcher.is_some() {
            runtime.scheduler().request(Trigger::Startup);
        }
        self.folders.insert(runtime.folder.id.clone(), runtime);
    }

    /// Stop every folder runtime, the system watchers, the push client and
    /// reset the aggregate.
    pub fn stop(&mut self) {
        for (_, mut runtime) in self.folders.drain() {
            runtime.stop();
        }
        if let Some(idle) = self.idle.take() {
            self.aggregate.remove(&idle);
        }
        self.aggregate.clear();
        self.targets.borrow_mut().ssid_lookup = None;
        WatcherTargets::cancel_ssid_retry(&self.targets);
        if let Some(mut network) = self.network_watcher.take() {
            network.stop();
        }
        if let Some(mut power) = self.power_watcher.take() {
            power.stop();
        }
        if let Some(id) = self.power_poll.take() {
            self.source.borrow_mut().cancel(id);
        }
        if let Some(mut suspend) = self.suspend_watcher.take() {
            suspend.stop();
        }
        // Forget the client first, so a password still being read finds none.
        self.targets.borrow_mut().push = None;
        if let Some(push) = self.push.take() {
            push.disconnect(false);
        }
        self.stop_server_notifications();
    }
}

/// Owns one [`AccountRuntime`] per configured account.
#[derive(Clone)]
pub struct AccountManager {
    runtimes: HashMap<String, AccountRuntime>,
    aggregate: AggregateStateController,
    /// State controllers this manager subscribed for each account runtime, so
    /// a removed account leaves the global aggregate consistent.
    aggregate_sources: HashMap<String, Vec<StateController>>,
    source: Rc<RefCell<dyn TimeoutSource>>,
    sync_permit: SyncPermit,
    /// Global `general.pause_on_battery` preference, applied to new runtimes.
    pause_on_battery: bool,
    /// Global network snapshot; each runtime receives the effective network
    /// config (account overrides merged on top, issue #56).
    network: NetworkConfig,
    /// Builds the production watchers; tests swap in fakes.
    watcher_factory: WatcherFactory,
    /// Whether [`Self::connect_all_glue`] ran: accounts added later need it.
    glue_connected: bool,
    /// What [`Self::connect_logger`] was given, for accounts added later.
    activity: Option<ActivitySink>,
    /// The rest of what the launcher sets up once, for the same reason.
    push_password: Option<PasswordLookup>,
    notifications_store: Option<ConfigStore>,
    delete_review: Option<DeleteReviewHandler>,
    /// Everything is paused: what is added now starts paused too (#400).
    all_paused: bool,
    /// What [`Self::apply_environment`] last applied.
    gates: Option<Gates>,
}

/// Metered networks, Wi-Fi allow-list and quiet hours, as the settings have them.
#[derive(Clone)]
struct Gates {
    skip_metered: bool,
    allowed_ssids: Vec<String>,
    quiet_hours: Option<(String, String)>,
}

impl Gates {
    fn from_config(config: &Config) -> Self {
        Self {
            skip_metered: true,
            allowed_ssids: config
                .network
                .allowed_ssids
                .as_deref()
                .map(crate::core::network::parse_allowed_ssids)
                .unwrap_or_default(),
            quiet_hours: config.general.quiet_hours.clone(),
        }
    }

    fn apply(&self, runtime: &AccountRuntime) {
        runtime.set_environment(
            self.skip_metered,
            self.allowed_ssids.clone(),
            self.quiet_hours.clone(),
        );
    }
}

/// The network config an account's engine runs with: the account's proxy and
/// trust overrides on top of the global preferences (issue #56). A proxy set
/// on the account replaces the global one; trust is enabled when either side
/// asks for it.
pub fn effective_network(account: &AccountConfig, global: &NetworkConfig) -> NetworkConfig {
    NetworkConfig {
        custom_proxy: account
            .custom_proxy
            .clone()
            .filter(|proxy| !proxy.trim().is_empty())
            .or_else(|| global.custom_proxy.clone()),
        trust_invalid_certificates: account.trust_invalid_certificates
            || global.trust_invalid_certificates,
        reduce_transfer_impact: global.reduce_transfer_impact,
        allowed_ssids: global.allowed_ssids.clone(),
    }
}

impl AccountManager {
    /// Create an empty manager. Populate it with [`start`](Self::start).
    pub fn new(source: Rc<RefCell<dyn TimeoutSource>>) -> Self {
        Self {
            runtimes: HashMap::new(),
            aggregate: AggregateStateController::new(),
            aggregate_sources: HashMap::new(),
            source,
            sync_permit: SyncPermit::try_new(1).expect("permit max 1"),
            pause_on_battery: false,
            network: NetworkConfig::default(),
            watcher_factory: default_watcher_factory(),
            glue_connected: false,
            activity: None,
            push_password: None,
            notifications_store: None,
            delete_review: None,
            all_paused: false,
            gates: None,
        }
    }

    /// Start a runtime for every account in the configuration. The global
    /// `general.pause_on_battery` preference is captured for the runtimes.
    ///
    /// This wires the system watchers (network/power/suspend) but NOT the
    /// per-folder GLib consumers; call [`connect_all_glue`](Self::connect_all_glue)
    /// from the main thread afterwards to start the filesystem watchers and
    /// the progress forwarders.
    pub fn start(&mut self, config: &Config) {
        self.pause_on_battery = config.general.pause_on_battery;
        self.network = config.network.clone();
        self.gates = Some(Gates::from_config(config));
        for account in config.accounts.clone() {
            self.ensure_runtime(account);
        }
    }

    /// Push the global environment gates (metered networks, Wi-Fi allowlist,
    /// quiet hours) to every runtime (issues #40, #41, #45). Called on start
    /// and whenever the settings change.
    pub fn apply_environment(&mut self, config: &Config) {
        let gates = Gates::from_config(config);
        for runtime in self.runtimes.values() {
            gates.apply(runtime);
        }
        self.gates = Some(gates);
    }

    /// Start the per-folder GLib main-loop consumers (filesystem watchers and
    /// progress forwarders) for every account runtime. Must be called from the
    /// thread owning the main context (the app startup), never in tests.
    pub fn connect_all_glue(&mut self) {
        for runtime in self.runtimes.values_mut() {
            runtime.connect_glue();
        }
        self.glue_connected = true;
    }

    /// Report the finished runs of every folder, including the ones added
    /// later, to the activity log and the desktop notifications.
    pub fn connect_logger(&mut self, activity: ActivitySink) {
        for runtime in self.runtimes.values_mut() {
            runtime.connect_logger(activity.clone());
        }
        self.activity = Some(activity);
    }

    /// Turn the desktop notifications about finished runs on or off.
    pub fn set_notifications_enabled(&self, enabled: bool) {
        if let Some(activity) = &self.activity {
            activity.notifications_enabled.set(enabled);
        }
    }

    /// Sign in the push client of every account, including the ones added later.
    pub fn connect_push(&mut self, password: PasswordLookup) {
        for runtime in self.runtimes.values() {
            runtime.connect_push(password.clone());
        }
        self.push_password = Some(password);
    }

    /// Show the server notifications of every account, including the ones added
    /// later. Call it after [`Self::connect_logger`], whose notifier it uses.
    pub fn connect_server_notifications(&mut self, store: ConfigStore) {
        for runtime in self.runtimes.values_mut() {
            runtime.connect_server_notifications(&store);
        }
        self.notifications_store = Some(store);
    }

    /// Report the deletion reviews of every folder, including later ones.
    pub fn set_delete_review_handler(&mut self, handler: DeleteReviewHandler) {
        for runtime in self.runtimes.values_mut() {
            runtime.set_delete_review_handler(handler.clone());
        }
        self.delete_review = Some(handler);
    }

    /// Pause or resume every folder of every account (issue #42), including the
    /// ones added while it lasts.
    pub fn set_all_paused(&mut self, paused: bool) {
        self.all_paused = paused;
        for runtime in self.runtimes.values() {
            runtime.set_all_paused(paused);
        }
    }

    pub fn all_paused(&self) -> bool {
        self.all_paused
    }

    /// The account runtimes keyed by account id.
    pub fn runtimes(&self) -> &HashMap<String, AccountRuntime> {
        &self.runtimes
    }

    /// The global aggregated state across all accounts.
    pub fn aggregate_state(&self) -> AggregateStateController {
        self.aggregate.clone()
    }

    /// Get one account runtime.
    pub fn get(&self, account_id: &str) -> Option<AccountRuntime> {
        self.runtimes.get(account_id).cloned()
    }

    /// Start the runtime for one account when it is not already running.
    pub fn ensure_account_runtime(&mut self, account: AccountConfig) {
        self.ensure_runtime(account);
    }

    /// Reconcile the folder runtimes of an existing account with a fresh
    /// account configuration (folders added or removed in Settings).
    ///
    /// The runtime keeps running; only the folder set is reconciled. Returns
    /// `false` when the account has no runtime yet.
    pub fn sync_folders(&mut self, account: &AccountConfig) -> bool {
        let Some(runtime) = self.runtimes.get_mut(&account.id) else {
            return false;
        };
        runtime.apply_account(account);
        let sources = runtime.state_sources();
        self.replace_sources(&account.id, sources);
        true
    }

    /// Feed the global state from the folders an account has now.
    fn replace_sources(&mut self, account_id: &str, sources: Vec<StateController>) {
        for source in self
            .aggregate_sources
            .remove(account_id)
            .unwrap_or_default()
        {
            self.aggregate.remove(&source);
        }
        for source in &sources {
            self.aggregate.add(source.clone());
        }
        self.aggregate_sources
            .insert(account_id.to_string(), sources);
    }

    /// Match the accounts of a configuration that was replaced as a whole. The
    /// ones that stay keep running; [`Self::sync_folders`] updates them.
    pub fn sync_accounts(&mut self, config: &Config) {
        let gone: Vec<String> = self
            .runtimes
            .keys()
            .filter(|id| !config.accounts.iter().any(|account| account.id == **id))
            .cloned()
            .collect();
        for account_id in gone {
            self.remove(&account_id);
        }
        for account in &config.accounts {
            self.ensure_runtime(account.clone());
        }
    }

    /// Drop a single account runtime, leaving the rest running.
    pub fn remove(&mut self, account_id: &str) -> bool {
        let Some(mut runtime) = self.runtimes.remove(account_id) else {
            return false;
        };
        if let Some(sources) = self.aggregate_sources.remove(account_id) {
            for source in sources {
                self.aggregate.remove(&source);
            }
        }
        runtime.stop();
        true
    }

    fn ensure_runtime(&mut self, account: AccountConfig) {
        if self.runtimes.contains_key(&account.id) {
            return;
        }
        let network = effective_network(&account, &self.network);
        let mut runtime = AccountRuntime::new(
            account,
            network,
            self.source.clone(),
            Some(self.sync_permit.clone()),
            self.pause_on_battery,
        );
        runtime.watcher_factory = self.watcher_factory.clone();
        // Everything that can hold a run back goes before `start`, which asks
        // for the first one (#400).
        runtime.set_all_paused(self.all_paused);
        if let Some(gates) = &self.gates {
            gates.apply(&runtime);
        }
        runtime.start();
        if let Some(activity) = &self.activity {
            runtime.connect_logger(activity.clone());
        }
        if self.glue_connected {
            runtime.connect_glue();
        }
        if let Some(handler) = &self.delete_review {
            runtime.set_delete_review_handler(handler.clone());
        }
        if let Some(store) = &self.notifications_store {
            runtime.connect_server_notifications(store);
        }
        if let Some(password) = &self.push_password {
            runtime.connect_push(password.clone());
        }
        let sources = runtime.state_sources();
        self.replace_sources(&runtime.account.id, sources);
        self.runtimes.insert(runtime.account.id.clone(), runtime);
    }

    /// Apply the deletion-guard setting of every account to its folder
    /// runtimes in place (issue #104), after the setting changed in Settings.
    pub fn apply_guard_config(&mut self, config: &Config) {
        let accounts: Vec<AccountConfig> = config.accounts.clone();
        for (account_id, runtime) in self.runtimes.iter() {
            let Some(account) = accounts.iter().find(|account| &account.id == account_id) else {
                continue;
            };
            runtime.apply_guard_config(account);
        }
    }

    /// Retry the folders that shared their local folder with another one, in
    /// any account, after the configuration changed (issue #371).
    pub fn configuration_changed(&self) {
        for runtime in self.runtimes.values() {
            for folder in runtime.folders.values() {
                folder.scheduler().configuration_changed();
            }
        }
    }

    /// Stop every account runtime.
    pub fn stop(&mut self) {
        for (_, mut runtime) in self.runtimes.drain() {
            runtime.stop();
        }
        self.aggregate_sources.clear();
        self.aggregate.clear();
    }

    /// Lift the credential-rejection gate on every folder of one account
    /// (issue #72). No-op for unknown accounts.
    pub fn credentials_renewed(&mut self, account_id: &str) {
        if let Some(runtime) = self.runtimes.get_mut(account_id) {
            runtime.credentials_renewed();
            // The poller keeps the user name it was created with.
            if let Some(store) = &self.notifications_store {
                runtime.connect_server_notifications(store);
            }
        }
    }
}

#[cfg(test)]
impl AccountRuntime {
    /// Bring the folder runtimes up without the production system watchers, so
    /// the existing tests stay deterministic without GLib/sysfs/login1.
    pub(crate) fn start_without_watchers(&mut self) {
        self.prime();
    }

    /// Mount specific (fake-backed) watchers and an optional push client.
    pub(crate) fn mount_test(
        &mut self,
        network: NetworkWatcher,
        power: PowerWatcher,
        suspend: SuspendWatcher,
        push: Option<NotifyPushClient>,
    ) {
        self.mount(network, power, suspend, push);
    }

    /// Drive the notify_push file-notification fan-out (what the client's
    /// `on_file_notification` callback runs in production). An empty list is
    /// the legacy `notify_file` fan-out; non-empty ids route to the folders
    /// that contain them (issue #183).
    pub(crate) fn simulate_remote_push(&self, file_ids: Vec<i64>) {
        WatcherTargets::apply_remote_push(&self.targets, file_ids);
    }

    /// Build the push client for the current account (test mirror of
    /// `default_push`).
    pub(crate) fn default_push_for_test(&self) -> Option<NotifyPushClient> {
        self.default_push()
    }
}

#[cfg(test)]
impl AccountManager {
    /// Install a watcher factory before [`Self::start`] (tests pass inerts).
    pub(crate) fn set_watcher_factory(&mut self, factory: WatcherFactory) {
        self.watcher_factory = factory;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::debounce::FakeTimeoutSource;
    use crate::core::network::{NetworkProbe, SsidUnreadable, WifiName};
    use crate::core::power::PowerProbe;
    use crate::core::suspend::SuspendProbe;
    use crate::nextcloud::provider::Provider;
    use crate::state::StateSnapshot;

    fn fake_source() -> Rc<RefCell<FakeTimeoutSource>> {
        // Pin English so the translated state messages stay deterministic
        // regardless of the ambient locale (LANG=es_ES on the dev machine).
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        Rc::new(RefCell::new(FakeTimeoutSource::default()))
    }

    #[derive(Clone, Default)]
    struct SyncConfigRecorder {
        hidden_files_updates: Rc<RefCell<Vec<bool>>>,
    }

    impl SyncRunner for SyncConfigRecorder {
        fn start(
            &mut self,
            _reasons: &[Trigger],
            _on_finished: Box<dyn FnOnce(crate::core::scheduler::SyncResult) + 'static>,
        ) {
        }

        fn update_sync_config(&mut self, sync: &crate::storage::config::SyncConfig) {
            self.hidden_files_updates
                .borrow_mut()
                .push(sync.sync_hidden_files);
        }
    }

    fn sample_account(with_folders: bool) -> AccountConfig {
        let mut account = AccountConfig {
            id: "acc-1".to_string(),
            server_url: "https://cloud.example.com".to_string(),
            login_name: "alice".to_string(),
            ..AccountConfig::default()
        };
        // Keep the timer backend deterministic: disable interval triggers so
        // the only pending timer after `sync_now` is the start idle.
        account.sync.local_interval_enabled = false;
        account.sync.remote_interval_enabled = false;
        if with_folders {
            account.folders = vec![FolderConfig {
                id: "folder-1".to_string(),
                local_root: "/tmp/nsync-folder-1".to_string(),
                remote_path: "/docs".to_string(),
                space_id: None,
                size_confirmed: false,
            }];
        }
        account
    }

    // ---- fake system probes (deterministic, no GLib/sysfs/D-Bus) -----------

    #[derive(Clone, Default)]
    struct FakeNetProbe {
        inner: Rc<RefCell<FakeNetInner>>,
    }
    #[derive(Default)]
    struct FakeNetInner {
        available: bool,
        callback: Option<Rc<dyn Fn(bool)>>,
    }
    impl FakeNetProbe {
        fn set(&self, available: bool) {
            let callback = self.inner.borrow().callback.clone();
            if let Some(callback) = callback {
                callback(available);
            }
        }
    }
    impl NetworkProbe for FakeNetProbe {
        fn is_available(&self) -> bool {
            self.inner.borrow().available
        }
        fn is_metered(&self) -> bool {
            false
        }
        fn wifi_ssid(&self) -> WifiName {
            Ok(None)
        }
        fn subscribe(&self, callback: Rc<dyn Fn(bool)>) -> u64 {
            self.inner.borrow_mut().callback = Some(callback);
            1
        }
        fn unsubscribe(&self, _id: u64) {
            self.inner.borrow_mut().callback = None;
        }
    }

    #[derive(Clone, Default)]
    struct FakePowerProbe {
        inner: Rc<RefCell<FakePowerInner>>,
    }
    #[derive(Default)]
    struct FakePowerInner {
        on_battery: bool,
        callback: Option<Rc<dyn Fn(bool)>>,
    }
    impl FakePowerProbe {
        fn set(&self, on_battery: bool) {
            let callback = self.inner.borrow().callback.clone();
            if let Some(callback) = callback {
                callback(on_battery);
            }
        }
    }
    impl PowerProbe for FakePowerProbe {
        fn on_battery(&self) -> bool {
            self.inner.borrow().on_battery
        }
        fn subscribe(&self, callback: Rc<dyn Fn(bool)>) -> u64 {
            self.inner.borrow_mut().callback = Some(callback);
            1
        }
        fn unsubscribe(&self, _id: u64) {
            self.inner.borrow_mut().callback = None;
        }
    }

    #[derive(Clone, Default)]
    struct FakeSuspendProbe {
        inner: Rc<RefCell<FakeSuspendInner>>,
    }
    #[derive(Default)]
    struct FakeSuspendInner {
        on_resume: Option<Rc<dyn Fn()>>,
    }
    impl FakeSuspendProbe {
        fn fire_resume(&self) {
            let callback = self.inner.borrow().on_resume.clone();
            if let Some(callback) = callback {
                callback();
            }
        }
    }
    impl SuspendProbe for FakeSuspendProbe {
        fn subscribe(&self, on_resume: Rc<dyn Fn()>) -> u64 {
            self.inner.borrow_mut().on_resume = Some(on_resume);
            1
        }
        fn unsubscribe(&self, _id: u64) {
            self.inner.borrow_mut().on_resume = None;
        }
    }

    /// A factory whose watchers start online/on-mains and never push changes.
    fn inert_watcher_factory() -> WatcherFactory {
        Rc::new(|| {
            let net = FakeNetProbe::default();
            net.inner.borrow_mut().available = true;
            WatcherBundle {
                network: NetworkWatcher::new(Box::new(net)),
                power: PowerWatcher::new(Box::new(FakePowerProbe::default())),
                suspend: SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            }
        })
    }

    /// A network watcher that reports "online" on start and never changes, for
    /// tests focused on power/suspend/push.
    fn online_network_watcher() -> NetworkWatcher {
        let net = FakeNetProbe::default();
        net.inner.borrow_mut().available = true;
        NetworkWatcher::new(Box::new(net))
    }

    // ---- existing runtime/manager tests (watchers kept inert) --------------

    #[test]
    fn account_without_folders_aggregates_to_idle_ok() {
        let source = fake_source();
        let mut runtime = AccountRuntime::new(
            sample_account(false),
            NetworkConfig::default(),
            source,
            None,
            false,
        );
        runtime.start_without_watchers();
        assert_eq!(runtime.state().snapshot().state, AppState::IdleOk);
        let scheduler = runtime.scheduler();
        assert!(!scheduler.user_paused());
        assert!(scheduler.delete_alert().is_none());
    }

    #[test]
    fn account_with_folder_creates_runtime_and_sync_now_requests() {
        let source = fake_source();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source.clone(),
            None,
            false,
        );
        runtime.start_without_watchers();
        assert_eq!(runtime.folders().len(), 1);
        let folder = runtime.folders().values().next().unwrap().clone();
        assert_eq!(folder.folder.id, "folder-1");
        // A fresh folder has never synchronized (issue #59).
        assert_eq!(runtime.state().snapshot().state, AppState::IdleNotSynced);

        folder.sync_now();
        // A queued manual sync schedules an idle source on the shared backend.
        assert_eq!(source.borrow().pending(), 1);
        // The request is queued on the scheduler; the actual engine start runs
        // on the GLib main context, which cannot be exercised from a test
        // thread that does not own it (see the integration tests instead).
        assert_eq!(source.borrow().pending(), 1);
    }

    #[test]
    fn set_paused_propagates_to_the_first_folder_scheduler() {
        let source = fake_source();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source,
            None,
            false,
        );
        runtime.start_without_watchers();
        runtime.scheduler().set_paused(true);
        assert!(runtime.scheduler().user_paused());
        assert_eq!(runtime.state().snapshot().state, AppState::PausedUser);
    }

    /// Issue #72: "Sign in again" must reach every folder scheduler of the
    /// account, lifting the credential gate and queuing a manual run each.
    #[test]
    fn credentials_renewed_fans_out_to_every_folder() {
        let source = fake_source();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source.clone(),
            None,
            false,
        );
        runtime.start_without_watchers();
        let mut account = sample_account(true);
        account.folders.push(FolderConfig {
            id: "folder-2".to_string(),
            local_root: "/tmp/nsync-folder-2".to_string(),
            remote_path: "/photos".to_string(),
            space_id: None,
            size_confirmed: false,
        });
        runtime.account = account;
        runtime.sync_folders();
        assert_eq!(runtime.folders().len(), 2);
        assert_eq!(source.borrow().pending(), 0);

        runtime.credentials_renewed();
        // One queued manual start per folder scheduler.
        assert_eq!(source.borrow().pending(), 2);
    }

    #[test]
    fn sync_folders_starts_and_removes_runtimes() {
        let source = fake_source();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source,
            None,
            false,
        );
        runtime.start_without_watchers();
        assert_eq!(runtime.folders().len(), 1);

        let mut account = sample_account(true);
        account.folders.push(FolderConfig {
            id: "folder-2".to_string(),
            local_root: "/tmp/nsync-folder-2".to_string(),
            remote_path: "/photos".to_string(),
            space_id: None,
            size_confirmed: false,
        });
        runtime.account = account;
        runtime.sync_folders();
        assert_eq!(runtime.folders().len(), 2);

        runtime.account.folders[1].space_id = Some("space".to_string());
        runtime.sync_folders();
        assert_eq!(
            runtime.folders()["folder-2"].folder.space_id.as_deref(),
            Some("space")
        );

        runtime.account.folders.clear();
        runtime.sync_folders();
        assert_eq!(runtime.folders().len(), 0);
        // With folders gone the aggregate falls back to unconfigured until
        // start() is called again to install the idle state.
        assert_eq!(runtime.state().snapshot().state, AppState::Unconfigured);
    }

    /// #356: nobody read the progress of a folder added while the app runs, so
    /// its first sync stalled once the channel was full.
    #[test]
    fn a_folder_added_later_is_wired_like_the_first_ones() {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let mut account = sample_account(false);
                account.sync.local_inotify_enabled = false;
                let mut runtime = AccountRuntime::new(
                    account.clone(),
                    NetworkConfig::default(),
                    fake_source(),
                    None,
                    false,
                );
                runtime.start_without_watchers();
                runtime.connect_glue();
                assert_eq!(runtime.state().snapshot().state, AppState::IdleOk);

                account.folders = sample_account(true).folders;
                runtime.apply_account(&account);

                assert!(
                    runtime.folders["folder-1"].progress_rx.is_none(),
                    "the receiver moved into the forwarder"
                );
                assert_eq!(
                    runtime.state().snapshot().state,
                    AppState::IdleNotSynced,
                    "the placeholder for an empty account is gone"
                );
            })
            .unwrap();
    }

    // ---- issue #400: what is added while the app runs ----------------------

    fn running_manager() -> AccountManager {
        let mut manager = AccountManager::new(fake_source());
        manager.watcher_factory = inert_watcher_factory();
        manager
    }

    fn folder_scheduler(manager: &AccountManager) -> Scheduler {
        manager.runtimes["acc-1"].folders["folder-1"].scheduler()
    }

    fn assert_held_until_resumed(manager: &mut AccountManager) {
        let scheduler = folder_scheduler(manager);
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedUser);
        assert!(!scheduler.queue_contains(Trigger::Startup));

        manager.set_all_paused(false);
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);
        assert!(scheduler.queue_contains(Trigger::Resume));
    }

    #[test]
    fn a_folder_added_while_all_is_paused_waits_for_the_resume() {
        let mut manager = running_manager();
        manager.ensure_runtime(sample_account(false));
        manager.set_all_paused(true);

        manager.sync_folders(&sample_account(true));

        assert_held_until_resumed(&mut manager);
    }

    #[test]
    fn an_account_added_while_all_is_paused_waits_for_the_resume() {
        let mut manager = running_manager();
        manager.set_all_paused(true);

        manager.ensure_runtime(sample_account(true));

        assert_held_until_resumed(&mut manager);
    }

    #[test]
    fn a_folder_added_after_the_resume_starts() {
        let mut manager = running_manager();
        manager.ensure_runtime(sample_account(false));
        manager.set_all_paused(true);
        manager.set_all_paused(false);

        manager.sync_folders(&sample_account(true));

        assert!(folder_scheduler(&manager).queue_contains(Trigger::Startup));
    }

    #[test]
    fn an_account_added_later_follows_the_saved_restrictions() {
        let mut config = Config::default();
        config.network.allowed_ssids = Some("HomeNet".to_string());
        config.general.quiet_hours = Some(("22:00".to_string(), "07:00".to_string()));
        // Its watcher must not end up in the context the GTK tests run.
        glib::MainContext::new()
            .with_thread_default(|| {
                let mut manager = running_manager();
                manager.start(&config);

                manager.ensure_runtime(sample_account(true));

                let targets = manager.runtimes["acc-1"].targets.borrow();
                assert!(targets.skip_metered);
                assert_eq!(targets.allowed_ssids, ["HomeNet"]);
                assert_eq!(targets.quiet_hours, config.general.quiet_hours);
            })
            .unwrap();
    }

    /// On the GTK thread, because the poller uses a timer of its context.
    #[test]
    fn an_account_added_later_shows_its_server_notifications() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let dir = tempfile::tempdir().unwrap();
            let mut manager = running_manager();
            manager.connect_logger(ActivitySink {
                logger: offline_logger(),
                notifier: Some(Rc::new(CountingNotifier::default())),
                notifications_enabled: Rc::new(Cell::new(true)),
            });
            manager.connect_server_notifications(ConfigStore::with_path(
                dir.path().join("settings.json"),
            ));

            manager.ensure_runtime(sample_account(false));

            let runtime = manager.runtimes.get_mut("acc-1").unwrap();
            assert!(runtime.server_notifications.is_some());
            runtime.stop_server_notifications();
        });
    }

    /// The proxy and the certificate switch apply after a restart. Until then
    /// every folder of the account connects as the first ones do.
    #[test]
    fn a_folder_added_later_connects_like_the_first_ones() {
        let mut account = sample_account(false);
        account.custom_proxy = Some("http://old.invalid:1".to_string());
        let mut manager = running_manager();
        manager.ensure_runtime(account);

        let mut saved = sample_account(true);
        saved.custom_proxy = Some("http://new.invalid:1".to_string());
        saved.trust_invalid_certificates = true;
        saved.login_name = "bob".to_string();
        manager.sync_folders(&saved);

        let runtime = &manager.runtimes["acc-1"];
        assert_eq!(runtime.folders.len(), 1);
        assert_eq!(runtime.account.login_name, "bob");
        for proxy in [&runtime.account.custom_proxy, &runtime.network.custom_proxy] {
            assert_eq!(proxy.as_deref(), Some("http://old.invalid:1"));
        }
        assert!(!runtime.account.trust_invalid_certificates);
        assert!(!runtime.network.trust_invalid_certificates);
    }

    /// A runtime without folders whose system state the test drives.
    fn empty_runtime(net: &FakeNetProbe, power: &FakePowerProbe) -> AccountRuntime {
        net.inner.borrow_mut().available = true;
        let mut runtime = AccountRuntime::new(
            sample_account(false),
            NetworkConfig::default(),
            fake_source(),
            None,
            true,
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            NetworkWatcher::new(Box::new(net.clone())),
            PowerWatcher::new(Box::new(power.clone())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );
        runtime
    }

    #[test]
    fn a_folder_added_later_inherits_the_network_and_the_battery() {
        let (net, power) = (FakeNetProbe::default(), FakePowerProbe::default());
        let mut runtime = empty_runtime(&net, &power);
        net.set(false);
        runtime.apply_account(&sample_account(true));
        let scheduler = runtime.folders["folder-1"].scheduler();
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        net.set(true);
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);

        let (net, power) = (FakeNetProbe::default(), FakePowerProbe::default());
        let mut runtime = empty_runtime(&net, &power);
        power.set(true);
        runtime.apply_account(&sample_account(true));
        let scheduler = runtime.folders["folder-1"].scheduler();
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedBattery);
        power.set(false);
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);
    }

    #[test]
    fn a_folder_added_later_inherits_the_metered_gate_and_the_push_channel() {
        struct Metered;
        impl NetworkProbe for Metered {
            fn is_available(&self) -> bool {
                true
            }
            fn is_metered(&self) -> bool {
                true
            }
            fn wifi_ssid(&self) -> WifiName {
                Ok(None)
            }
            fn subscribe(&self, _callback: Rc<dyn Fn(bool)>) -> u64 {
                1
            }
            fn unsubscribe(&self, _id: u64) {}
        }
        let mut runtime = empty_runtime(&FakeNetProbe::default(), &FakePowerProbe::default());
        runtime.targets.borrow_mut().network_probe = Some(Rc::new(Metered));
        runtime.set_environment(true, Vec::new(), None);
        WatcherTargets::store_push_state(
            &runtime.targets,
            PushState::Connected,
            "Connected".to_string(),
            true,
        );

        runtime.apply_account(&sample_account(true));

        let scheduler = runtime.folders["folder-1"].scheduler();
        assert_eq!(
            scheduler.state().snapshot().message,
            "Waiting for an unmetered network connection"
        );
        scheduler.request(Trigger::RemoteInterval);
        assert!(
            !scheduler.queue_contains(Trigger::RemoteInterval),
            "push already covers the remote poll"
        );
    }

    #[test]
    fn a_folder_added_later_inherits_the_allowed_networks() {
        let probe = SlowSsidProbe::default();
        let mut runtime = empty_runtime(&FakeNetProbe::default(), &FakePowerProbe::default());
        runtime.targets.borrow_mut().network_probe = Some(Rc::new(probe.clone()));
        allow(&runtime, &["HomeNet"]);
        answer(&probe, Ok(Some("Cafe".to_owned())));

        runtime.apply_account(&sample_account(true));
        let scheduler = runtime.folders["folder-1"].scheduler();
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);

        allow(&runtime, &["HomeNet"]);
        answer(&probe, Ok(Some("HomeNet".to_owned())));
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);
    }

    #[test]
    fn deletion_reviews_of_later_folders_and_accounts_are_reported() {
        let mut manager = running_manager();
        let seen = Rc::new(RefCell::new(Vec::new()));
        manager.set_delete_review_handler(Rc::new({
            let seen = seen.clone();
            move |account: &str, folder: &str, raised, _alert| {
                seen.borrow_mut()
                    .push((account.to_string(), folder.to_string(), raised));
            }
        }));
        manager.ensure_runtime(sample_account(true));
        let mut account = sample_account(true);
        let mut second = account.folders[0].clone();
        second.id = "folder-2".to_string();
        second.local_root = "/tmp/nsync-folder-2".to_string();
        account.folders.push(second);
        manager.sync_folders(&account);

        for folder in ["folder-1", "folder-2"] {
            manager.runtimes["acc-1"].folders[folder]
                .scheduler()
                .set_delete_alert(DeleteAlert::default());
        }

        assert_eq!(
            seen.borrow().as_slice(),
            &[
                ("acc-1".to_string(), "folder-1".to_string(), true),
                ("acc-1".to_string(), "folder-2".to_string(), true),
            ]
        );
    }

    type PasswordReply = Box<dyn FnOnce(Option<String>)>;

    /// The push client of an account added later signs in, tries again when the
    /// keyring was locked, and takes a new password.
    #[test]
    fn push_of_a_later_account_signs_in_when_the_password_can_be_read() {
        let mut manager = running_manager();
        let asked: Rc<RefCell<Vec<(String, PasswordReply)>>> = Rc::default();
        manager.connect_push(Rc::new({
            let asked = asked.clone();
            move |account: &AccountConfig, reply: PasswordReply| {
                asked.borrow_mut().push((account.login_name.clone(), reply));
            }
        }));
        let mut account = sample_account(true);
        // No server: the client keeps the switch and opens no socket.
        account.server_url = String::new();
        manager.ensure_runtime(account.clone());
        let client = manager.runtimes["acc-1"].push_client().expect("client");
        assert!(!client.is_enabled());
        let next = || asked.borrow_mut().remove(0);

        let (login, locked) = next();
        assert_eq!(login, "alice");
        locked(None);
        assert!(!client.is_enabled());

        let targets = manager.runtimes["acc-1"].targets.clone();
        WatcherTargets::configure_push_if_missing(&targets);
        WatcherTargets::configure_push_if_missing(&targets);
        assert_eq!(asked.borrow().len(), 1, "one lookup at a time");
        next().1(Some("secret".to_string()));
        assert!(client.is_enabled());
        WatcherTargets::configure_push_if_missing(&targets);
        assert!(asked.borrow().is_empty(), "already signed in");

        account.login_name = "bob".to_string();
        manager.sync_folders(&account);
        manager.credentials_renewed("acc-1");
        assert_eq!(asked.borrow()[0].0, "bob");

        manager.remove("acc-1");
        asked.borrow_mut().clear();
        manager.ensure_runtime(account);
        let client = manager.runtimes["acc-1"].push_client().expect("client");
        manager.remove("acc-1");
        next().1(Some("secret".to_string()));
        assert!(!client.is_enabled(), "a removed account opens no channel");
    }

    /// Issue #154: the startup fan-out must follow the configured folder
    /// order. `self.folders` is a HashMap (random iteration order per
    /// process), so the startup requests used to go out in a different order
    /// on every launch and the shared permit's FIFO ran the backlog in that
    /// random order; the window lists folders in configuration order, hence
    /// the visible hopping.
    #[test]
    fn startup_requests_follow_the_configured_folder_order() {
        let source = fake_source();
        let mut account = sample_account(true);
        account.folders = vec![
            FolderConfig {
                id: "f-one".to_string(),
                local_root: "/tmp/nsync-order-1".to_string(),
                remote_path: "/one".to_string(),
                space_id: None,
                size_confirmed: false,
            },
            FolderConfig {
                id: "f-two".to_string(),
                local_root: "/tmp/nsync-order-2".to_string(),
                remote_path: "/two".to_string(),
                space_id: None,
                size_confirmed: false,
            },
            FolderConfig {
                id: "f-three".to_string(),
                local_root: "/tmp/nsync-order-3".to_string(),
                remote_path: "/three".to_string(),
                space_id: None,
                size_confirmed: false,
            },
        ];
        let mut runtime =
            AccountRuntime::new(account, NetworkConfig::default(), source, None, false);
        runtime.start_without_watchers();
        assert_eq!(runtime.folders().len(), 3);
        // The same ordering source `mount_watchers` uses for the startup
        // Trigger::Startup requests: configuration order, never HashMap order.
        let order: Vec<&str> = runtime
            .ordered_folders()
            .iter()
            .map(|runtime| runtime.folder.id.as_str())
            .collect();
        assert_eq!(order, vec!["f-one", "f-two", "f-three"]);
    }

    #[test]
    fn manager_starts_every_account_and_removes_one() {
        let source = fake_source();
        let mut manager = AccountManager::new(source);
        manager.set_watcher_factory(inert_watcher_factory());
        let mut config = Config {
            accounts: vec![sample_account(true), sample_account(false)],
            ..Config::default()
        };
        config.accounts[1].id = "acc-2".to_string();
        manager.start(&config);
        assert_eq!(manager.runtimes().len(), 2);
        assert!(manager.get("acc-1").is_some());

        assert!(manager.remove("acc-1"));
        assert_eq!(manager.runtimes().len(), 1);
        assert!(!manager.remove("acc-1"));
        assert!(manager.get("acc-2").is_some());
    }

    #[test]
    fn state_subscription_forwarded_through_the_aggregate() {
        let source = fake_source();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source,
            None,
            false,
        );
        runtime.start_without_watchers();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let collect = {
            let seen = Rc::clone(&seen);
            move |snapshot: &StateSnapshot| seen.borrow_mut().push(snapshot.state)
        };
        let _sub = runtime.state().subscribe(collect);
        let folder = runtime.folders().values().next().unwrap().clone();
        folder.set_paused(true);
        assert_eq!(
            *seen.borrow(),
            vec![AppState::IdleNotSynced, AppState::PausedUser]
        );
    }

    #[test]
    fn manager_aggregate_tracks_removed_accounts() {
        let source = fake_source();
        let mut manager = AccountManager::new(source);
        manager.set_watcher_factory(inert_watcher_factory());
        let mut config = Config {
            accounts: vec![sample_account(false)],
            ..Config::default()
        };
        config.accounts[0].id = "acc-1".to_string();
        manager.start(&config);
        assert_eq!(manager.aggregate_state().snapshot().state, AppState::IdleOk);
        manager.remove("acc-1");
        assert_eq!(
            manager.aggregate_state().snapshot().state,
            AppState::Unconfigured
        );
    }

    /// Issue #72: the manager fans "credentials renewed" out to the right
    /// account and ignores unknown ids.
    #[test]
    fn manager_credentials_renewed_targets_one_account() {
        let source = fake_source();
        let mut manager = AccountManager::new(source.clone());
        manager.set_watcher_factory(inert_watcher_factory());
        let mut config = Config {
            accounts: vec![sample_account(true), sample_account(true)],
            ..Config::default()
        };
        config.accounts[1].id = "acc-2".to_string();
        manager.start(&config);

        // Each foldered account queued its startup reconciliation; the
        // renewed-credentials manual run joins acc-1's scheduler queue
        // (its startup idle is already pending, so counting idle sources
        // would not move).
        manager.credentials_renewed("acc-1");
        let folder = manager
            .get("acc-1")
            .unwrap()
            .folders()
            .values()
            .next()
            .unwrap()
            .clone();
        assert!(folder.scheduler().queue_len() >= 2);

        // Unknown ids are ignored instead of panicking.
        manager.credentials_renewed("missing");
    }

    #[test]
    fn neutral_facade_is_inert() {
        let facade = SchedulerFacade::Neutral(NeutralScheduler);
        assert!(!facade.user_paused());
        assert!(!facade.battery_paused());
        assert!(facade.delete_alert().is_none());
        facade.sync_now();
        facade.set_paused(true);
        facade.approve_delete_once();
        facade.restore_from_server();
    }

    // ---- network watcher wiring -------------------------------------------

    #[test]
    fn network_offline_then_online_drives_the_scheduler_state() {
        let source = fake_source();
        let net = FakeNetProbe::default();
        net.inner.borrow_mut().available = true;
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source.clone(),
            None,
            false,
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            NetworkWatcher::new(Box::new(net.clone())),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );
        // mount reports the initial online state, so the folder stays IdleOk.
        assert_eq!(runtime.state().snapshot().state, AppState::IdleNotSynced);

        net.set(false);
        assert_eq!(runtime.state().snapshot().state, AppState::Offline);

        // Reconnecting requests a NetworkRestored sync because the default
        // account has inotify watching on (manual_only() is false), mirroring
        // the Python reconnect behaviour.
        net.set(true);
        assert_eq!(runtime.state().snapshot().state, AppState::SyncQueued);
    }

    #[test]
    fn network_reconnect_stays_idle_for_manual_only_accounts() {
        let source = fake_source();
        let net = FakeNetProbe::default();
        net.inner.borrow_mut().available = true;
        let mut account = sample_account(true);
        account.sync.local_inotify_enabled = false;
        account.sync.remote_push_enabled = false;
        let mut runtime =
            AccountRuntime::new(account, NetworkConfig::default(), source, None, false);
        runtime.start_without_watchers();
        runtime.mount_test(
            NetworkWatcher::new(Box::new(net.clone())),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );
        assert_eq!(runtime.state().snapshot().state, AppState::IdleNotSynced);

        net.set(false);
        assert_eq!(runtime.state().snapshot().state, AppState::Offline);

        // With every automatic trigger off the queue stays empty, so the
        // scheduler returns to the manual-only idle instead of queueing a
        // reconnect sync.
        net.set(true);
        assert_eq!(runtime.state().snapshot().state, AppState::IdleManualOnly);
    }

    #[test]
    fn repeated_network_state_does_not_reemit() {
        let source = fake_source();
        let net = FakeNetProbe::default();
        net.inner.borrow_mut().available = true;
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source,
            None,
            false,
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            NetworkWatcher::new(Box::new(net.clone())),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );
        assert_eq!(runtime.state().snapshot().state, AppState::IdleNotSynced);
        net.set(true);
        // Still online: no transition, no Offline state; a folder that has
        // never synchronized stays not-synced (issue #59).
        assert_eq!(runtime.state().snapshot().state, AppState::IdleNotSynced);
    }

    // ---- power watcher wiring ---------------------------------------------

    #[test]
    fn battery_pauses_only_when_the_preference_is_on() {
        let source = fake_source();
        let power = FakePowerProbe::default(); // starts on mains
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source,
            None,
            true, // pause_on_battery enabled
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(power.clone())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );

        power.set(true);
        assert_eq!(runtime.state().snapshot().state, AppState::PausedBattery);

        power.set(false);
        assert_eq!(runtime.state().snapshot().state, AppState::IdleNotSynced);
    }

    #[test]
    fn battery_is_ignored_when_the_preference_is_off() {
        let source = fake_source();
        let power = FakePowerProbe::default();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source,
            None,
            false, // pause_on_battery disabled
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(power.clone())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );

        power.set(true);
        assert_eq!(runtime.state().snapshot().state, AppState::IdleNotSynced);
    }

    #[test]
    fn set_pause_on_battery_re_evaluates_the_current_state() {
        let source = fake_source();
        let power = FakePowerProbe::default();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source,
            None,
            false,
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(power.clone())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );

        // On battery, but preference off: not paused.
        power.set(true);
        assert_eq!(runtime.state().snapshot().state, AppState::IdleNotSynced);

        // Flip the preference while still on battery: now paused.
        runtime.set_pause_on_battery(true);
        assert_eq!(runtime.state().snapshot().state, AppState::PausedBattery);
    }

    // ---- environment gates ------------------------------------------------

    #[derive(Clone, Default)]
    struct CountingEnvProbe {
        metered: Rc<std::cell::Cell<bool>>,
        metered_reads: Rc<std::cell::Cell<u32>>,
        ssid_reads: Rc<std::cell::Cell<u32>>,
    }
    impl NetworkProbe for CountingEnvProbe {
        fn is_available(&self) -> bool {
            true
        }
        fn is_metered(&self) -> bool {
            self.metered_reads.set(self.metered_reads.get() + 1);
            self.metered.get()
        }
        fn wifi_ssid(&self) -> WifiName {
            self.ssid_reads.set(self.ssid_reads.get() + 1);
            Ok(None)
        }
        fn subscribe(&self, _callback: Rc<dyn Fn(bool)>) -> u64 {
            1
        }
        fn unsubscribe(&self, _id: u64) {}
    }

    fn runtime_with_folders(folders: usize, probe: &CountingEnvProbe) -> AccountRuntime {
        let mut account = sample_account(true);
        for n in 1..folders {
            account.folders.push(FolderConfig {
                id: format!("folder-{n}"),
                local_root: format!("/tmp/nsync-folder-{n}"),
                remote_path: format!("/docs{n}"),
                space_id: None,
                size_confirmed: false,
            });
        }
        let mut runtime = AccountRuntime::new(
            account,
            NetworkConfig::default(),
            fake_source(),
            None,
            false,
        );
        runtime.start_without_watchers();
        runtime.targets.borrow_mut().network_probe = Some(Rc::new(probe.clone()));
        runtime
    }

    #[test]
    fn the_network_name_is_not_looked_up_without_an_allow_list() {
        let probe = CountingEnvProbe::default();
        let runtime = runtime_with_folders(4, &probe);
        runtime.set_environment(true, Vec::new(), None);
        assert_eq!(probe.ssid_reads.get(), 0);
    }

    #[test]
    fn the_network_name_is_looked_up_once_for_all_folders() {
        let probe = CountingEnvProbe::default();
        let runtime = runtime_with_folders(4, &probe);
        runtime.set_environment(true, vec!["HomeNet".to_owned()], None);
        assert_eq!(probe.ssid_reads.get(), 1);
    }

    type SsidReply = Box<dyn FnOnce(WifiName)>;

    /// Keeps every lookup pending until the test answers it.
    #[derive(Clone, Default)]
    struct SlowSsidProbe(Rc<RefCell<Vec<SsidReply>>>);
    impl NetworkProbe for SlowSsidProbe {
        fn is_available(&self) -> bool {
            true
        }
        fn is_metered(&self) -> bool {
            false
        }
        fn wifi_ssid(&self) -> WifiName {
            unreachable!("the lookup must not block")
        }
        fn request_wifi_ssid(&self, reply: SsidReply) {
            self.0.borrow_mut().push(reply);
        }
        fn subscribe(&self, _callback: Rc<dyn Fn(bool)>) -> u64 {
            1
        }
        fn unsubscribe(&self, _id: u64) {}
    }

    #[test]
    fn a_burst_of_network_changes_looks_the_name_up_twice() {
        let net = FakeNetProbe::default();
        net.inner.borrow_mut().available = true;
        let probe = SlowSsidProbe::default();
        let mut runtime = runtime_with_folders(1, &CountingEnvProbe::default());
        {
            let mut targets = runtime.targets.borrow_mut();
            targets.network_probe = Some(Rc::new(probe.clone()));
            targets.allowed_ssids = vec!["HomeNet".to_owned()];
        }
        runtime.mount_test(
            NetworkWatcher::new(Box::new(net.clone())),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );
        for _ in 0..50 {
            net.set(true);
        }
        assert_eq!(probe.0.borrow().len(), 1, "one lookup in flight");
        let scheduler = runtime.folders().values().next().unwrap().scheduler();
        scheduler.request(Trigger::RemotePush);

        // The first answer is older than the last change: ask once more.
        let first = probe.0.borrow_mut().remove(0);
        first(Ok(Some("HomeNet".to_owned())));
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        assert_eq!(probe.0.borrow().len(), 1, "one repeat");

        let last = probe.0.borrow_mut().remove(0);
        last(Ok(Some("HomeNet".to_owned())));
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);
        assert!(probe.0.borrow().is_empty());
    }

    #[test]
    fn a_stopped_account_drops_the_pending_lookup() {
        let probe = SlowSsidProbe::default();
        let mut runtime = runtime_with_folders(1, &CountingEnvProbe::default());
        runtime.targets.borrow_mut().network_probe = Some(Rc::new(probe.clone()));
        runtime.set_environment(true, vec!["HomeNet".to_owned()], None);
        runtime.set_environment(true, vec!["HomeNet".to_owned()], None);
        runtime.stop();
        let pending: Vec<_> = probe.0.borrow_mut().drain(..).collect();
        for reply in pending {
            reply(Ok(Some("HomeNet".to_owned())));
        }
        assert!(probe.0.borrow().is_empty(), "looked up again after stop");
    }

    /// A runtime restricted to `HomeNet`, with its first lookup pending.
    fn runtime_waiting_for_the_name() -> (
        AccountRuntime,
        SlowSsidProbe,
        Rc<RefCell<FakeTimeoutSource>>,
    ) {
        let source = fake_source();
        let probe = SlowSsidProbe::default();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source.clone(),
            None,
            false,
        );
        runtime.start_without_watchers();
        runtime.targets.borrow_mut().network_probe = Some(Rc::new(probe.clone()));
        allow(&runtime, &["HomeNet"]);
        (runtime, probe, source)
    }

    fn allow(runtime: &AccountRuntime, names: &[&str]) {
        let names = names.iter().map(|name| name.to_string()).collect();
        runtime.set_environment(true, names, None);
    }

    fn answer(probe: &SlowSsidProbe, name: WifiName) {
        let reply = probe.0.borrow_mut().remove(0);
        reply(name);
    }

    fn pending_retry(runtime: &AccountRuntime) -> Option<u64> {
        runtime.targets.borrow().ssid_retry
    }

    #[test]
    fn an_unreadable_name_is_asked_again_after_a_minute() {
        let (runtime, probe, source) = runtime_waiting_for_the_name();
        let scheduler = runtime.folders().values().next().unwrap().scheduler();
        scheduler.request(Trigger::RemotePush);

        answer(&probe, Err(SsidUnreadable));
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        let retry = pending_retry(&runtime).expect("no retry");
        assert_eq!(source.borrow().delay(retry), Some(Duration::from_secs(60)));

        crate::core::debounce::fire_timer(&source, retry);
        answer(&probe, Ok(Some("HomeNet".to_owned())));
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);
        assert_eq!(pending_retry(&runtime), None);
    }

    #[test]
    fn a_name_that_was_read_is_not_asked_again() {
        for name in [Some("Cafe".to_owned()), None] {
            let (runtime, probe, source) = runtime_waiting_for_the_name();
            let before = source.borrow().pending();
            answer(&probe, Ok(name));
            assert_eq!(pending_retry(&runtime), None);
            assert_eq!(source.borrow().pending(), before);
        }
    }

    #[test]
    fn retries_do_not_pile_up() {
        let (runtime, probe, source) = runtime_waiting_for_the_name();
        let idle = source.borrow().pending();
        for _ in 0..3 {
            answer(&probe, Err(SsidUnreadable));
            assert_eq!(source.borrow().pending(), idle + 1);
            crate::core::debounce::fire_timer(&source, pending_retry(&runtime).unwrap());
            assert_eq!(source.borrow().pending(), idle);
        }
        answer(&probe, Err(SsidUnreadable));

        // A network change replaces the timer with a lookup of its own.
        WatcherTargets::apply_environment(&runtime.targets);
        assert_eq!(source.borrow().pending(), idle);
        assert_eq!(probe.0.borrow().len(), 1);
    }

    #[test]
    fn a_late_failure_does_not_override_a_newer_lookup() {
        let (runtime, probe, _source) = runtime_waiting_for_the_name();
        WatcherTargets::apply_environment(&runtime.targets);
        answer(&probe, Err(SsidUnreadable));
        assert_eq!(pending_retry(&runtime), None);
        answer(&probe, Ok(Some("HomeNet".to_owned())));
        assert_eq!(pending_retry(&runtime), None);
        assert!(probe.0.borrow().is_empty());
    }

    #[test]
    fn emptying_the_allow_list_ends_the_retries() {
        let (runtime, probe, source) = runtime_waiting_for_the_name();
        let idle = source.borrow().pending();
        answer(&probe, Err(SsidUnreadable));
        let retry = pending_retry(&runtime).unwrap();
        allow(&runtime, &[]);
        assert!(!source.borrow().has(retry));
        assert!(probe.0.borrow().is_empty());

        // Emptied while the lookup is still out.
        allow(&runtime, &["HomeNet"]);
        allow(&runtime, &[]);
        answer(&probe, Err(SsidUnreadable));
        assert_eq!(pending_retry(&runtime), None);
        assert!(source.borrow().pending() <= idle + 1);
        assert!(probe.0.borrow().is_empty());
    }

    #[test]
    fn a_stopped_account_cancels_the_retry() {
        let (mut runtime, probe, source) = runtime_waiting_for_the_name();
        answer(&probe, Err(SsidUnreadable));
        let retry = pending_retry(&runtime).unwrap();
        runtime.stop();
        assert!(!source.borrow().has(retry));
    }

    #[test]
    fn metering_is_reread_when_the_network_changes_but_stays_available() {
        let net = FakeNetProbe::default();
        net.inner.borrow_mut().available = true;
        let env = CountingEnvProbe::default();
        let mut runtime = runtime_with_folders(1, &env);
        runtime.mount_test(
            NetworkWatcher::new(Box::new(net.clone())),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            None,
        );
        let before = env.metered_reads.get();
        env.metered.set(true);
        net.set(true);
        assert!(env.metered_reads.get() > before, "metering not read again");
    }

    fn write_battery_status(root: &std::path::Path, status: &str) {
        let battery = root.join("BAT0");
        std::fs::create_dir_all(&battery).unwrap();
        std::fs::write(battery.join("type"), "Battery\n").unwrap();
        std::fs::write(battery.join("status"), format!("{status}\n")).unwrap();
    }

    /// A runtime that pauses on battery over a fake sysfs tree, started while
    /// discharging.
    fn runtime_on_battery(
        root: &std::path::Path,
        source: Rc<RefCell<FakeTimeoutSource>>,
        suspend: &FakeSuspendProbe,
    ) -> AccountRuntime {
        write_battery_status(root, "Discharging");
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source,
            None,
            true,
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(crate::core::power::SysfsPowerProbe::with_path(
                root,
            ))),
            SuspendWatcher::new(Box::new(suspend.clone())),
            None,
        );
        assert_eq!(runtime.state().snapshot().state, AppState::PausedBattery);
        runtime
    }

    #[test]
    fn plugging_in_is_noticed_without_a_power_signal() {
        let dir = tempfile::tempdir().unwrap();
        let source = fake_source();
        let mut runtime =
            runtime_on_battery(dir.path(), source.clone(), &FakeSuspendProbe::default());
        write_battery_status(dir.path(), "Charging");
        let ids = source.borrow().ids();
        for id in ids {
            if source.borrow().has(id) {
                crate::core::debounce::fire_timer(&source, id);
            }
        }
        assert_ne!(runtime.state().snapshot().state, AppState::PausedBattery);
        runtime.stop();
        assert_eq!(source.borrow().pending(), 0, "the poll is cancelled");
    }

    #[test]
    fn the_power_supply_is_reread_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let suspend = FakeSuspendProbe::default();
        let runtime = runtime_on_battery(dir.path(), fake_source(), &suspend);
        write_battery_status(dir.path(), "Charging");
        suspend.fire_resume();
        assert_ne!(runtime.state().snapshot().state, AppState::PausedBattery);
    }

    /// Resuming on the charger does both: the battery pause ends with a sync
    /// queued, and push reconnects (#376 with #377).
    #[test]
    fn resuming_on_the_charger_syncs_and_reconnects_push() {
        use std::time::Instant;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let sockets = RefCell::new(Vec::new());
        let next_attempt = || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(15) {
                if let Ok((socket, _)) = listener.accept() {
                    sockets.borrow_mut().push(socket);
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        };
        crate::nextcloud::push::test_main_context()
            .with_thread_default(|| {
                let dir = tempfile::tempdir().unwrap();
                let suspend = FakeSuspendProbe::default();
                let mut runtime = runtime_on_battery(dir.path(), fake_source(), &suspend);
                runtime.account.provider = Provider::Nextcloud;
                let client = runtime.default_push_for_test().expect("push client");
                runtime.targets.borrow_mut().push = Some(client.clone());
                client.configure(&url, "alice", "secret", true);
                assert!(next_attempt(), "first attempt");

                write_battery_status(dir.path(), "Charging");
                suspend.fire_resume();

                assert!(next_attempt(), "push must reconnect after resume");
                let scheduler = runtime.folders().values().next().unwrap().scheduler();
                assert!(!scheduler.battery_paused());
                assert!(scheduler.queue_contains(Trigger::Resume));
                client.disconnect(false);
            })
            .expect("test context");
    }

    // ---- suspend watcher wiring -------------------------------------------

    #[test]
    fn resume_requests_a_sync_trigger() {
        let source = fake_source();
        let suspend = FakeSuspendProbe::default();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source.clone(),
            None,
            false,
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(suspend.clone())),
            None,
        );
        assert_eq!(source.borrow().pending(), 0);

        suspend.fire_resume();
        // The resume trigger schedules a start through the shared backend.
        assert!(source.borrow().pending() >= 1);
    }

    /// A mounted runtime with a push client that is connecting to a server
    /// which accepts and never answers, so one accepted socket is one attempt.
    fn with_connecting_push(
        test: impl FnOnce(&mut AccountRuntime, &FakeSuspendProbe, &dyn Fn() -> bool),
    ) {
        use std::time::{Duration, Instant};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        crate::nextcloud::push::test_main_context()
            .with_thread_default(|| {
                let suspend = FakeSuspendProbe::default();
                let mut account = sample_account(true);
                account.provider = Provider::Nextcloud;
                let mut runtime = AccountRuntime::new(
                    account,
                    NetworkConfig::default(),
                    fake_source(),
                    None,
                    false,
                );
                runtime.start_without_watchers();
                let push = runtime.default_push_for_test();
                runtime.mount_test(
                    online_network_watcher(),
                    PowerWatcher::new(Box::new(FakePowerProbe::default())),
                    SuspendWatcher::new(Box::new(suspend.clone())),
                    push,
                );
                let sockets = RefCell::new(Vec::new());
                let next_attempt = || {
                    let deadline = Instant::now() + Duration::from_secs(15);
                    while Instant::now() < deadline {
                        if let Ok((socket, _)) = listener.accept() {
                            sockets.borrow_mut().push(socket);
                            return true;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    false
                };
                let client = runtime.push_client().expect("push client");
                client.configure(&url, "alice", "secret", true);
                assert!(next_attempt(), "first attempt");
                WatcherTargets::store_push_state(
                    &runtime.targets,
                    PushState::Connected,
                    "Connected".to_string(),
                    true,
                );
                test(&mut runtime, &suspend, &next_attempt);
                client.disconnect(false);
            })
            .expect("test context");
    }

    #[test]
    fn resume_reconnects_push_and_polls_until_it_is_back() {
        with_connecting_push(|runtime, suspend, next_attempt| {
            suspend.fire_resume();

            assert!(next_attempt(), "push must reconnect after resume");
            assert_eq!(
                runtime.push_state().map(|(state, _)| state),
                Some(PushState::Connecting)
            );
            let scheduler = runtime.folders().values().next().unwrap().scheduler();
            scheduler.request(Trigger::RemoteInterval);
            assert!(
                scheduler.queue_contains(Trigger::RemoteInterval),
                "the poll must run while push is not connected"
            );
        });
    }

    #[test]
    fn losing_the_network_stops_showing_push_as_connected() {
        with_connecting_push(|runtime, _suspend, _next_attempt| {
            runtime.push_client().unwrap().set_online(false);

            assert_eq!(
                runtime.push_state().map(|(state, _)| state),
                Some(PushState::Reconnecting)
            );
        });
    }

    #[test]
    fn applying_an_account_updates_the_existing_folder_runner() {
        let source = fake_source();
        let account = sample_account(true);
        let mut runtime = AccountRuntime::new(
            account.clone(),
            NetworkConfig::default(),
            source.clone(),
            None,
            false,
        );
        runtime.start_without_watchers();
        let recorder = SyncConfigRecorder::default();
        let folder = account.folders[0].clone();
        let folder_runtime = FolderRuntime::new(
            &account,
            folder.clone(),
            &NetworkConfig::default(),
            Box::new(recorder.clone()),
            source,
            None,
            None,
        );
        runtime.folders.insert(folder.id.clone(), folder_runtime);
        let mut updated = account;
        updated.sync.sync_hidden_files = true;

        runtime.apply_account(&updated);

        assert_eq!(recorder.hidden_files_updates.borrow().as_slice(), &[true]);
    }

    /// Issue #384: the guard leaves out what the folder leaves out now, from the
    /// start and after a change in Settings.
    #[test]
    fn the_deletion_guard_follows_the_filters_of_the_account() {
        use crate::core::delete_guard::{DeleteGuardManifest, ManifestFile};

        let _env = crate::util::test_env::lock();
        let state = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("XDG_STATE_HOME");
        std::env::set_var("XDG_STATE_HOME", state.path());
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), "x").unwrap();
        let filtered = |hidden: bool, patterns: &[&str]| {
            let mut account = sample_account(true);
            account.folders[0].local_root = root.path().to_string_lossy().into_owned();
            account.sync.sync_hidden_files = hidden;
            account.sync.exclude_patterns = patterns.iter().map(|p| p.to_string()).collect();
            account.sync.exclude_patterns_enabled = true;
            account.delete_guard.enabled = true;
            account.delete_guard.count_threshold = 1;
            account.delete_guard.percent_threshold = 1;
            account
        };
        let out = filtered(false, &["*.own"]);
        let inside = filtered(true, &[]);
        let folder = out.folders[0].clone();
        let server = (&out.server_url, &out.login_name);
        let pair = (&folder.local_root, &folder.remote_path);
        let gone = |path: &str| ManifestFile {
            path: path.to_string(),
            size: 1,
            mtime: 1,
        };
        DeleteGuardManifest::for_folder(server.0, server.1, pair.0, pair.1)
            .save(
                &crate::storage::config::folder_fingerprint(server.0, server.1, pair.0, pair.1),
                root.path(),
                &[gone("a"), gone(".hidden"), gone("b.own")],
            )
            .unwrap();

        let missing = |at_start: &AccountConfig, in_settings: Option<&AccountConfig>| {
            let source = fake_source();
            let runtime = FolderRuntime::new(
                at_start,
                folder.clone(),
                &NetworkConfig::default(),
                Box::new(SyncConfigRecorder::default()),
                source.clone(),
                None,
                None,
            );
            if let Some(account) = in_settings {
                runtime.set_guard_enabled(true, account);
            }
            runtime.sync_now();
            let timers = source.borrow().ids();
            for id in timers {
                crate::core::debounce::fire_timer(&source, id);
            }
            let alert = runtime.scheduler().delete_alert();
            alert.map(|alert| alert.missing_paths)
        };
        let both = Some(vec![".hidden".to_string(), "b.own".to_string()]);
        let results = [
            missing(&out, None),
            missing(&inside, None),
            missing(&inside, Some(&out)),
            missing(&out, Some(&inside)),
        ];
        match previous {
            Some(value) => std::env::set_var("XDG_STATE_HOME", value),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
        assert_eq!(results, [None, both.clone(), None, both]);
    }

    // ---- issue #399: settings changed while the app runs -------------------

    #[derive(Default)]
    struct CountingNotifier(Cell<usize>);

    impl crate::core::notifications::DesktopNotifier for CountingNotifier {
        fn send(&self, _summary: &str, _body: &str) {
            self.0.set(self.0.get() + 1);
        }
        fn send_delete_review(
            &self,
            _summary: &str,
            _body: &str,
            _on_review: Box<dyn Fn(&str) + Send + 'static>,
        ) {
        }
    }

    #[test]
    fn notifications_and_the_user_name_change_without_a_restart() {
        let (mut manager, source, engines) = syncing_manager(&[("acc", &["a"])]);
        let logger = offline_logger();
        let notifier = Rc::new(CountingNotifier::default());
        manager.connect_logger(ActivitySink {
            logger: logger.clone(),
            notifier: Some(notifier.clone()),
            notifications_enabled: Rc::new(Cell::new(false)),
        });
        let fail = |manager: &AccountManager| {
            engines.end_with(
                "a",
                crate::core::scheduler::SyncResult {
                    outcome: crate::core::scheduler::SyncOutcome::NoCredentials,
                    ..Default::default()
                },
            );
            manager.runtimes["acc"].folders["a"].sync_now();
            run_pending(&source);
        };
        fail(&manager);
        assert_eq!(notifier.0.get(), 0);

        manager.set_notifications_enabled(true);
        let mut account = manager.runtimes["acc"].account.clone();
        account.login_name = "bob".to_string();
        manager.sync_folders(&account);
        fail(&manager);
        assert_eq!(notifier.0.get(), 1);
        let lines = logger.recent_lines(2);
        assert!(lines[0].contains("alice@"), "{lines:?}");
        assert!(lines[1].contains("bob@"), "{lines:?}");

        manager.set_notifications_enabled(false);
        fail(&manager);
        assert_eq!(notifier.0.get(), 1);
    }

    /// Issue #478: a server error is logged on every run, in words, and
    /// notified once until a run ends well.
    #[test]
    fn a_lasting_server_error_notifies_once() {
        use crate::core::scheduler::{ServerFailure, SyncOutcome, SyncResult};
        let (mut manager, source, engines) = syncing_manager(&[("acc", &["a"])]);
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let logger = offline_logger();
        let notifier = Rc::new(CountingNotifier::default());
        manager.connect_logger(ActivitySink {
            logger: logger.clone(),
            notifier: Some(notifier.clone()),
            notifications_enabled: Rc::new(Cell::new(true)),
        });
        let end = |result: SyncResult| {
            engines.end_with("a", result);
            manager.runtimes["acc"].folders["a"].sync_now();
            run_pending(&source);
        };
        let failure = || SyncResult {
            outcome: SyncOutcome::Failed,
            server_failure: Some(ServerFailure {
                status: 500,
                saving: true,
            }),
            ..SyncResult::default()
        };
        for expected in [1, 1, 1] {
            end(failure());
            assert_eq!(notifier.0.get(), expected);
            let line = logger.recent_lines(1).remove(0);
            assert!(
                line.ends_with(": The server could not save the changes (HTTP 500)"),
                "{line}"
            );
        }
        end(SyncResult::default());
        end(failure());
        assert_eq!(notifier.0.get(), 2);
        crate::util::i18n::reset_locale();
    }

    /// An unavailable server (502 to 504) is logged with its code but not
    /// notified, so the error that follows still is.
    #[test]
    fn a_server_error_after_an_unavailable_server_notifies() {
        use crate::core::scheduler::{ServerFailure, SyncOutcome, SyncResult};
        let (mut manager, source, engines) = syncing_manager(&[("acc", &["a"])]);
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let logger = offline_logger();
        let notifier = Rc::new(CountingNotifier::default());
        manager.connect_logger(ActivitySink {
            logger: logger.clone(),
            notifier: Some(notifier.clone()),
            notifications_enabled: Rc::new(Cell::new(true)),
        });
        let unavailable = "The server is not available right now (HTTP 503)";
        let refused = "The server could not save the changes (HTTP 500)";
        for (outcome, status, notified, text) in [
            (SyncOutcome::NetworkError, 503, 0, unavailable),
            (SyncOutcome::Failed, 500, 1, refused),
            (SyncOutcome::Failed, 500, 1, refused),
        ] {
            let server_failure = Some(ServerFailure {
                status,
                saving: true,
            });
            engines.end_with(
                "a",
                SyncResult {
                    outcome,
                    server_failure,
                    ..SyncResult::default()
                },
            );
            assert_eq!(notifier.0.get(), notified);
            let line = logger.recent_lines(1).remove(0);
            assert!(line.ends_with(text), "{line}");
            manager.runtimes["acc"].folders["a"].sync_now();
            run_pending(&source);
        }
        crate::util::i18n::reset_locale();
    }

    // ---- issue #372: removing folders and accounts during a sync ----------

    /// Engines alive at the same time across every folder. Like the real one,
    /// a cancelled engine stays alive until the test ends it.
    #[derive(Clone, Default)]
    struct Engines(Rc<RefCell<EnginesState>>);

    type EngineEnd = Box<dyn FnOnce(crate::core::scheduler::SyncResult)>;

    #[derive(Default)]
    struct EnginesState {
        alive: Vec<(String, EngineEnd)>,
        most_alive: usize,
    }

    impl Engines {
        fn alive(&self) -> Vec<String> {
            let state = self.0.borrow();
            state.alive.iter().map(|(name, _)| name.clone()).collect()
        }

        fn end(&self, name: &str) {
            // Success: these tests exercise permit turn-passing, not the
            // failure retry, so a clean end must not queue a self-retry (#373).
            self.end_with(name, crate::core::scheduler::SyncResult::default());
        }

        fn end_with(&self, name: &str, result: crate::core::scheduler::SyncResult) {
            let mut state = self.0.borrow_mut();
            let index = state.alive.iter().position(|(id, _)| id == name);
            let (_, on_finished) = state.alive.remove(index.expect("engine alive"));
            drop(state);
            on_finished(result);
        }
    }

    struct HeldRunner {
        name: String,
        engines: Engines,
    }

    impl SyncRunner for HeldRunner {
        fn start(&mut self, _reasons: &[Trigger], on_finished: EngineEnd) {
            let mut state = self.engines.0.borrow_mut();
            state.alive.push((self.name.clone(), on_finished));
            state.most_alive = state.most_alive.max(state.alive.len());
        }
    }

    /// Run every pending timer, including the ones they schedule.
    fn run_pending(source: &Rc<RefCell<FakeTimeoutSource>>) {
        for _ in 0..50 {
            let Some(id) = source.borrow().ids().into_iter().min() else {
                return;
            };
            crate::core::debounce::fire_timer(source, id);
        }
        panic!("the timers never settle");
    }

    #[test]
    fn a_rejected_app_token_is_said_to_have_possibly_expired() {
        use crate::nextcloud::provider::Provider;
        use crate::util::i18n::{reset_locale, set_locale, Locale};
        set_locale(Locale::English);
        for (provider, hinted) in [(Provider::OpenCloud, true), (Provider::Nextcloud, false)] {
            let source = fake_source();
            let engines = Engines::default();
            let mut account = sample_account(true);
            account.provider = provider;
            account.delete_guard.enabled = false;
            let runtime = FolderRuntime::new(
                &account,
                account.folders[0].clone(),
                &NetworkConfig::default(),
                Box::new(HeldRunner {
                    name: "docs".to_string(),
                    engines: engines.clone(),
                }),
                source.clone(),
                None,
                None,
            );
            runtime.scheduler.request(Trigger::Manual);
            run_pending(&source);
            let (_, on_finished) = engines.0.borrow_mut().alive.pop().expect("no engine");
            on_finished(crate::core::scheduler::SyncResult {
                outcome: crate::core::scheduler::SyncOutcome::AuthFailed,
                deletions_attempted: 0,
                error: None,
                server_failure: None,
            });
            let message = runtime.state.snapshot().message;
            assert!(message.starts_with("Credentials rejected."), "{message}");
            assert_eq!(
                message.ends_with("The App Token may have expired."),
                hinted,
                "{message}"
            );
        }
        reset_locale();
    }

    /// A manager with one account per entry, whose folders already asked for a
    /// sync in the given order: the first one runs and the rest wait.
    fn syncing_manager(
        accounts: &[(&str, &[&str])],
    ) -> (AccountManager, Rc<RefCell<FakeTimeoutSource>>, Engines) {
        let source = fake_source();
        let engines = Engines::default();
        let mut manager = AccountManager::new(source.clone());
        for (account_id, folders) in accounts {
            let mut account = sample_account(false);
            account.id = account_id.to_string();
            account.delete_guard.enabled = false;
            account.folders = folders
                .iter()
                .map(|name| FolderConfig {
                    id: name.to_string(),
                    local_root: format!("/nonexistent-nsync/{name}"),
                    remote_path: format!("/{name}"),
                    space_id: None,
                    size_confirmed: true,
                })
                .collect();
            let mut runtime = AccountRuntime::new(
                account.clone(),
                NetworkConfig::default(),
                source.clone(),
                Some(manager.sync_permit.clone()),
                false,
            );
            for folder in &account.folders {
                let folder_runtime = FolderRuntime::new(
                    &account,
                    folder.clone(),
                    &NetworkConfig::default(),
                    Box::new(HeldRunner {
                        name: folder.id.clone(),
                        engines: engines.clone(),
                    }),
                    source.clone(),
                    Some(manager.sync_permit.clone()),
                    None,
                );
                folder_runtime.sync_now();
                run_pending(&source);
                runtime.folders.insert(folder.id.clone(), folder_runtime);
            }
            runtime.sync_targets();
            manager.runtimes.insert(account.id.clone(), runtime);
        }
        (manager, source, engines)
    }

    fn remove_folder(manager: &mut AccountManager, account_id: &str, folder_id: &str) {
        let mut account = manager.runtimes[account_id].account.clone();
        account.folders.retain(|folder| folder.id != folder_id);
        assert!(manager.sync_folders(&account));
        assert!(!manager.runtimes[account_id].folders.contains_key(folder_id));
    }

    fn ended(outcome: SyncOutcome) -> crate::core::scheduler::SyncResult {
        crate::core::scheduler::SyncResult {
            outcome,
            ..Default::default()
        }
    }

    /// Issue #396: every run checks it again, which must not raise a
    /// notification each time.
    #[test]
    fn another_user_is_told_once_until_it_is_solved() {
        let (mut manager, source, engines) = syncing_manager(&[("home", &["photos"])]);
        let sent = Rc::new(crate::core::notifications::CountingNotifier::default());
        let enabled = Rc::new(Cell::new(false));
        manager.connect_logger(ActivitySink {
            logger: offline_logger(),
            notifier: Some(sent.clone()),
            notifications_enabled: enabled.clone(),
        });
        for (outcome, total) in [
            (SyncOutcome::AnotherUser, 0),
            (SyncOutcome::AnotherUser, 1),
            (SyncOutcome::AnotherUser, 1),
            (SyncOutcome::NetworkError, 1),
            (SyncOutcome::AnotherUser, 1),
            (SyncOutcome::Success, 1),
            (SyncOutcome::AnotherUser, 2),
        ] {
            engines.end_with("photos", ended(outcome));
            assert_eq!(sent.sent.get(), total);
            // Nothing told while they were off: the next run does.
            enabled.set(true);
            manager.runtimes["home"].folders["photos"].sync_now();
            run_pending(&source);
        }
    }

    /// Issue #396: the whole account has the same trouble, told once.
    #[test]
    fn another_user_is_told_once_for_all_the_folders() {
        let names: Vec<String> = (0..10).map(|n| format!("f{n}")).collect();
        let folders: Vec<&str> = names.iter().map(String::as_str).collect();
        let (mut manager, source, engines) =
            syncing_manager(&[("home", &folders), ("work", &["music"])]);
        let sent = Rc::new(crate::core::notifications::CountingNotifier::default());
        manager.connect_logger(ActivitySink {
            logger: offline_logger(),
            notifier: Some(sent.clone()),
            notifications_enabled: Rc::new(Cell::new(true)),
        });
        for _ in 0..11 {
            let folder = engines.alive().remove(0);
            engines.end_with(&folder, ended(SyncOutcome::AnotherUser));
            run_pending(&source);
        }
        assert_eq!(sent.sent.get(), 2, "one in each account");
    }

    /// Issue #396: a folder that always works must not make another one tell
    /// it again and again.
    #[test]
    fn a_folder_that_never_stopped_does_not_solve_it() {
        let mut stopped = HashSet::new();
        let mut tells = |folder, outcome| worth_telling(&mut stopped, folder, &outcome);
        assert!(tells("old", SyncOutcome::AnotherUser));
        assert!(tells("fine", SyncOutcome::Success));
        assert!(!tells("old", SyncOutcome::AnotherUser));
        assert!(!tells("paused", SyncOutcome::AnotherUser));
        assert!(tells("old", SyncOutcome::Conflict));
        assert!(tells("paused", SyncOutcome::AnotherUser));
    }

    #[test]
    fn folder_removed_mid_sync_frees_the_others_when_its_engine_ends() {
        let (mut manager, source, engines) =
            syncing_manager(&[("home", &["photos", "documents"]), ("work", &["music"])]);
        assert_eq!(engines.alive(), ["photos"]);

        remove_folder(&mut manager, "home", "photos");
        run_pending(&source);
        assert_eq!(engines.alive(), ["photos"], "its engine has not ended yet");

        for next in ["documents", "music"] {
            let current = engines.alive().remove(0);
            engines.end(&current);
            run_pending(&source);
            assert_eq!(engines.alive(), [next]);
        }
        engines.end("music");
        assert!(manager.sync_permit.available());
        assert_eq!(engines.0.borrow().most_alive, 1);
    }

    #[test]
    fn account_removed_mid_sync_frees_the_others_when_its_engine_ends() {
        let (mut manager, source, engines) =
            syncing_manager(&[("home", &["photos", "documents"]), ("work", &["music"])]);

        assert!(manager.remove("home"));
        run_pending(&source);
        assert_eq!(engines.alive(), ["photos"], "its engine has not ended yet");

        // `documents` was waiting in the same account: its turn goes on too.
        engines.end("photos");
        run_pending(&source);
        assert_eq!(engines.alive(), ["music"]);
        engines.end("music");
        assert!(manager.sync_permit.available());
        assert_eq!(engines.0.borrow().most_alive, 1);
    }

    #[test]
    fn folder_removed_while_waiting_does_not_keep_its_turn() {
        let (mut manager, source, engines) =
            syncing_manager(&[("home", &["photos", "documents"]), ("work", &["music"])]);

        remove_folder(&mut manager, "home", "documents");
        engines.end("photos");
        run_pending(&source);
        assert_eq!(engines.alive(), ["music"]);
        engines.end("music");
        assert_eq!(manager.sync_permit.waiter_count(), 0);
        assert_eq!(engines.0.borrow().most_alive, 1);
    }

    // ---- push wiring ------------------------------------------------------

    #[test]
    fn nextcloud_account_with_push_enabled_gets_a_client() {
        let source = fake_source();
        let mut account = sample_account(true);
        account.provider = Provider::Nextcloud;
        account.sync.remote_push_enabled = true;
        let mut runtime =
            AccountRuntime::new(account, NetworkConfig::default(), source, None, false);
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            runtime.default_push_for_test(),
        );
        assert!(runtime.push_client().is_some());
    }

    #[test]
    fn opencloud_account_now_gets_a_push_client() {
        // Issue #346: it used to get none, because the provider had no channel
        // at all. It has one now (SSE), discovered by the same worker.
        let source = fake_source();
        let mut account = sample_account(true);
        account.provider = Provider::OpenCloud;
        account.sync.remote_push_enabled = true;
        let mut runtime =
            AccountRuntime::new(account, NetworkConfig::default(), source, None, false);
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            runtime.default_push_for_test(),
        );
        assert!(runtime.push_client().is_some());
    }

    #[test]
    fn only_a_nextcloud_channel_disarms_the_interval_poll() {
        // Issue #185 against issue #346, on the one report they share: a channel
        // saying it is connected disarms the periodic poll on Nextcloud, where
        // notify_push proves liveness with ping/pong, and leaves it armed on
        // OpenCloud, where a silent SSE stream and a dead one are
        // indistinguishable.
        for provider in [Provider::Nextcloud, Provider::OpenCloud] {
            let source = fake_source();
            let mut account = sample_account(true);
            account.provider = provider;
            account.sync.remote_push_enabled = true;
            let mut runtime = AccountRuntime::new(
                account,
                NetworkConfig::default(),
                source.clone(),
                None,
                false,
            );
            runtime.start_without_watchers();
            let scheduler = runtime
                .folders()
                .values()
                .next()
                .expect("the sample account has a folder")
                .scheduler();
            let targets = Rc::clone(&runtime.targets);
            targets.borrow_mut().schedulers.push(scheduler.clone());

            // Exactly what the worker reports once the channel is up.
            WatcherTargets::store_push_state(
                &targets,
                PushState::Connected,
                "connected".to_string(),
                push_suppresses_interval_poll(provider),
            );

            // The startup already armed timers, so only the delta is telling.
            let before = source.borrow().pending();
            scheduler.request(Trigger::RemoteInterval);
            let after = source.borrow().pending();

            match provider {
                Provider::Nextcloud => assert_eq!(
                    (after, scheduler.queue_len()),
                    (before, 0),
                    "notify_push must swallow the interval poll"
                ),
                Provider::OpenCloud => assert!(
                    after > before || scheduler.queue_len() > 0,
                    "the SSE channel must leave the interval poll working"
                ),
            }
        }
    }

    #[test]
    fn disabled_push_still_gets_a_client_that_can_be_turned_on_later() {
        let source = fake_source();
        let mut account = sample_account(true);
        account.sync.remote_push_enabled = false;
        let mut runtime =
            AccountRuntime::new(account, NetworkConfig::default(), source, None, false);
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            runtime.default_push_for_test(),
        );
        let client = runtime
            .push_client()
            .expect("a client is built even when disabled");
        assert!(!client.is_enabled());
    }

    #[test]
    fn changing_the_push_preference_applies_without_a_restart() {
        let source = fake_source();
        let mut account = sample_account(true);
        account.sync.remote_push_enabled = false;
        // No server: the client must record the switch without opening a
        // socket, so the test stays offline.
        account.server_url = String::new();
        let mut runtime = AccountRuntime::new(
            account.clone(),
            NetworkConfig::default(),
            source,
            None,
            false,
        );
        runtime.start_without_watchers();
        runtime.mount_test(
            online_network_watcher(),
            PowerWatcher::new(Box::new(FakePowerProbe::default())),
            SuspendWatcher::new(Box::new(FakeSuspendProbe::default())),
            runtime.default_push_for_test(),
        );
        assert!(!runtime.push_client().expect("client").is_enabled());

        let mut enabling = account;
        enabling.sync.remote_push_enabled = true;
        runtime.apply_account(&enabling);
        assert!(runtime.push_client().expect("client").is_enabled());

        let mut disabling = enabling;
        disabling.sync.remote_push_enabled = false;
        runtime.apply_account(&disabling);
        assert!(!runtime.push_client().expect("client").is_enabled());
    }

    #[test]
    fn incoming_push_message_requests_a_remote_sync() {
        let source = fake_source();
        let mut runtime = AccountRuntime::new(
            sample_account(true),
            NetworkConfig::default(),
            source.clone(),
            None,
            false,
        );
        runtime.start_without_watchers();
        assert_eq!(source.borrow().pending(), 0);

        // `simulate_remote_push` runs exactly what the NotifyPushClient
        // `on_file_notification` callback runs in production.
        runtime.simulate_remote_push(Vec::new());
        assert!(source.borrow().pending() >= 1);
    }

    // ---- activity log wiring ----------------------------------------------

    #[test]
    fn outcome_log_line_covers_every_outcome_in_english_and_spanish() {
        use crate::core::scheduler::SyncOutcome;
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        for outcome in [
            SyncOutcome::Success,
            SyncOutcome::Conflict,
            SyncOutcome::AuthFailed,
            SyncOutcome::NoCredentials,
            SyncOutcome::KeyringLocked,
            SyncOutcome::KeyringUnavailable,
            SyncOutcome::AnotherUser,
            SyncOutcome::Failed,
            SyncOutcome::NetworkError,
            SyncOutcome::DeleteGuardBlocked,
        ] {
            let line = outcome_log_line(&outcome);
            assert!(!line.is_empty(), "English label for {outcome:?}");
            assert!(
                line.starts_with("Synchronization"),
                "EN line for {outcome:?}"
            );
        }
        crate::util::i18n::set_locale(crate::util::i18n::Locale::Spanish);
        assert_eq!(
            outcome_log_line(&SyncOutcome::Success),
            "Sincronización completada"
        );
        crate::util::i18n::reset_locale();
    }

    #[test]
    fn activity_line_uses_readable_account_and_folder_identifiers() {
        use crate::core::scheduler::{SyncOutcome, SyncResult};
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let line = activity_line(
            "alice",
            "https://cloud.example.com/",
            "/home/alice/Nextcloud",
            &SyncResult {
                outcome: SyncOutcome::Success,
                ..SyncResult::default()
            },
        );
        assert_eq!(
            line,
            "alice@cloud.example.com · /home/alice/Nextcloud: Synchronization completed"
        );
        assert!(
            !line.contains("  "),
            "single spaces only, no double separator"
        );
        crate::util::i18n::reset_locale();
    }

    /// Issue #373: a failed run's activity line names the cause instead of the
    /// generic "view the log".
    #[test]
    fn activity_line_includes_the_failure_reason() {
        use crate::core::scheduler::{SyncOutcome, SyncResult};
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let line = activity_line(
            "alice",
            "https://cloud.example.com/",
            "/home/alice/Nextcloud",
            &SyncResult {
                outcome: SyncOutcome::Failed,
                error: Some("safety abort: mass delete".to_string()),
                ..SyncResult::default()
            },
        );
        assert_eq!(
            line,
            "alice@cloud.example.com · /home/alice/Nextcloud: Synchronization failed — view the log safety abort: mass delete"
        );
        crate::util::i18n::reset_locale();
    }

    /// Issue #494: the keyring error is set apart from the sentence.
    #[test]
    fn activity_line_quotes_a_keyring_error() {
        use crate::core::scheduler::{SyncOutcome, SyncResult};
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let line = activity_line(
            "alice",
            "https://cloud.example.com/",
            "/data/docs",
            &SyncResult {
                outcome: SyncOutcome::KeyringUnavailable,
                error: Some("bus closed".to_string()),
                ..SyncResult::default()
            },
        );
        assert!(line.ends_with("password keyring is not available (bus closed)"));
        crate::util::i18n::reset_locale();
    }

    // ---- filesystem watcher lifecycle (issue #378) -------------------------

    /// Build a folder runtime whose local root is `root` and whose local
    /// inotify switch follows `enabled`.
    fn watcher_runtime(root: &str, enabled: bool) -> (FolderRuntime, AccountConfig) {
        let mut account = sample_account(false);
        account.sync.local_inotify_enabled = enabled;
        let folder = FolderConfig {
            id: "watcher-folder".to_string(),
            local_root: root.to_string(),
            remote_path: "/docs".to_string(),
            space_id: None,
            size_confirmed: false,
        };
        let runtime = FolderRuntime::new(
            &account,
            folder,
            &NetworkConfig::default(),
            Box::new(SyncConfigRecorder::default()),
            fake_source(),
            None,
            None,
        );
        (runtime, account)
    }

    fn offline_logger() -> LogBuffer {
        LogBuffer::with_options(crate::core::log::LogBufferOptions {
            save_to_disk: false,
            ..crate::core::log::LogBufferOptions::default()
        })
    }

    /// Only an overflow re-registers immediately; a watch limit, an unavailable
    /// backend or an I/O error would fail again right away and spin the loop
    /// (issue #378).
    #[test]
    fn only_an_overflow_re_registers_immediately() {
        assert_eq!(
            react_to_degraded(&WatcherError::Overflow),
            DegradedReaction::Rescan
        );
        assert_eq!(
            react_to_degraded(&WatcherError::WatchLimit("too many watches".to_string())),
            DegradedReaction::BackOff
        );
        assert_eq!(
            react_to_degraded(&WatcherError::Unavailable("not a directory".to_string())),
            DegradedReaction::BackOff
        );
        assert_eq!(
            react_to_degraded(&WatcherError::Io("permission denied".to_string())),
            DegradedReaction::BackOff
        );
    }

    #[test]
    fn the_retry_delay_grows_and_caps() {
        assert_eq!(
            next_retry_delay(WATCHER_RETRY_INITIAL),
            Duration::from_secs(2)
        );
        assert_eq!(next_retry_delay(Duration::from_secs(32)), WATCHER_RETRY_MAX);
        assert_eq!(next_retry_delay(WATCHER_RETRY_MAX), WATCHER_RETRY_MAX);
    }

    /// A watcher that cannot start (the local root does not exist) writes the
    /// reason to the activity log instead of failing silently (issue #378).
    #[test]
    fn a_watcher_that_cannot_start_logs_the_reason() {
        let logger = offline_logger();
        let (mut runtime, account) = watcher_runtime("/nonexistent-nxs-watch-root", true);
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                runtime.connect_watcher(&account, Some(logger.clone()));
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    context.iteration(false);
                    if logger
                        .recent_lines(10)
                        .iter()
                        .any(|line| line.contains("Cannot monitor changes in"))
                    {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the watcher failure was not written to the log"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                runtime.stop();
            })
            .unwrap();
    }

    /// Turning "Monitor filesystem changes" on starts the watcher, turning it
    /// off aborts it, and `stop` aborts it too, so a removed folder does not
    /// keep its inotify watches (issue #378).
    #[test]
    fn monitoring_creates_aborts_and_stop_aborts_the_watcher() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let (mut runtime, account) = watcher_runtime(&root, true);
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                runtime.connect_watcher(&account, None);
                assert!(
                    runtime.watcher_task.is_some(),
                    "enabling monitoring must start the watcher"
                );

                let mut disabled = account.clone();
                disabled.sync.local_inotify_enabled = false;
                runtime.reconcile_watcher(&disabled, None);
                assert!(
                    runtime.watcher_task.is_none(),
                    "disabling monitoring must abort the watcher"
                );

                runtime.reconcile_watcher(&account, None);
                assert!(
                    runtime.watcher_task.is_some(),
                    "re-enabling monitoring must restart the watcher"
                );

                runtime.stop();
                assert!(
                    runtime.watcher_task.is_none(),
                    "stop must abort the watcher"
                );
            })
            .unwrap();
    }
}

#[cfg(test)]
mod push_watcher_tests {
    use super::WatcherTargets;
    use crate::state::PushState;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn a_push_state_change_reaches_every_subscriber() {
        let targets = Rc::new(RefCell::new(WatcherTargets::default()));
        let (sender_a, receiver_a) = async_channel::unbounded();
        let (sender_b, receiver_b) = async_channel::unbounded();
        {
            let mut current = targets.borrow_mut();
            current.push_watchers.push(sender_a);
            current.push_watchers.push(sender_b);
        }

        WatcherTargets::store_push_state(
            &targets,
            PushState::Unsupported,
            "no notify_push".to_string(),
            true,
        );

        for receiver in [&receiver_a, &receiver_b] {
            let (state, message) = receiver.try_recv().expect("subscriber was not told");
            assert_eq!(state, PushState::Unsupported);
            assert_eq!(message, "no notify_push");
        }
        assert_eq!(
            targets.borrow().push_state,
            Some((PushState::Unsupported, "no notify_push".to_string()))
        );
    }

    #[test]
    fn a_closed_subscriber_is_dropped_and_stops_receiving() {
        let targets = Rc::new(RefCell::new(WatcherTargets::default()));
        let (sender, receiver) = async_channel::unbounded();
        targets.borrow_mut().push_watchers.push(sender);
        drop(receiver);

        WatcherTargets::store_push_state(
            &targets,
            PushState::Connected,
            "connected".to_string(),
            true,
        );

        assert!(targets.borrow().push_watchers.is_empty());
    }
}

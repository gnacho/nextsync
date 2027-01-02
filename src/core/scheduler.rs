//! Sync scheduler.
//!
//! Fase 2 (Task 2.2): coalesces sync triggers, debounces local feedback, and
//! starts at most one reconciliation at a time (optionally gated by a shared
//! [`SyncPermit`]). Mirrors `core/scheduler.py`: the request gating (pause,
//! offline, keyring, deletion guard), the state transitions and the post-run
//! cooldown. The periodic interval triggers live in [`SyncTimers`] (the
//! Python `core/timers.py`).
//!
//! The actual reconciliation (credential lookup + native engine run) is
//! plugged in through the [`SyncRunner`] trait. Timing goes through
//! `crate::core::debounce::TimeoutSource`, so tests run without a GLib loop.
//!
//! Re-entrancy note: methods borrow the inner `Rc<RefCell<_>>` while running,
//! so callbacks handed to [`SyncRunner`] or `on_completed` must not call back
//! into the same scheduler synchronously (they fire from the loop/other
//! threads). Permit waiters defer through an idle source for the same reason.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Duration;

use crate::core::debounce::{DebounceGate, TimeoutSource};
use crate::core::delete_guard::GuardCheck;
use crate::core::engine_writes::EngineWrites;
use crate::core::sync_permit::SyncPermit;
use crate::core::triggers::{manual_only, CoalescingQueue, Trigger, TriggerSettings};
use crate::nextcloud::provider::Provider;
use crate::state::{AppState, StateController};
use crate::storage::config::{DeleteGuardConfig, SyncConfig};
use crate::util::i18n::t;

pub use native_engine::ServerFailure;

/// Quiet window before local feedback collapses into a start (ms).
pub const DEBOUNCE_MS: u64 = 2000;
/// Upper bound on the total delay from the first local notice before the
/// debounce fires, however often the folder keeps changing (issue #374). A log
/// or recording written every second must not postpone the sync forever.
pub const DEBOUNCE_CAP_MS: u64 = 30_000;
/// Cooldown after a sync finishes before the next one may start (s).
pub const COOLDOWN_SECONDS: u64 = 4;

/// Issue #170: budget of back-to-back keyring retries before the folder falls
/// back to the slow keyring watch (issue #214). A transiently-unavailable
/// Secret Service (bus coming up after login) recovers within these, but a
/// genuinely locked collection must not retry at a fast pace forever.
pub const KEYRING_RETRY_MAX: u32 = 5;
/// Starting retry delay for the keyring backoff (ms); each attempt doubles it.
pub const KEYRING_RETRY_BASE_MS: u64 = 2000;
/// Interval (ms) between keyring re-checks once the fast retry budget is
/// exhausted (issue #214). Mirrors the server probe (issue #179): uncapped,
/// so the folder recovers without a restart whenever the keyring is unlocked
/// later, by any means.
pub const KEYRING_WATCH_INTERVAL_MS: u64 = 60_000;
/// Interval (ms) between server health probes while a folder is parked as
/// server-unreachable (issue #179). Kept short so recovery is noticed quickly
/// without hammering the network.
pub const SERVER_PROBE_INTERVAL_MS: u64 = 30_000;
/// Issue #373: minimum delay (s) before a failed sync retries on its own. The
/// backoff table starts at 0 for the first two failures (fine when external
/// triggers queue work), but a self-retry must wait so a permanent failure
/// does not spin on the 4s cooldown.
pub const FAILURE_RETRY_MIN_SECONDS: u64 = 10;
/// Issue #373: budget of automatic self-retries after a failed sync before the
/// folder parks in the error state. A permanent failure (the deletion guard, a
/// full disk) must not rescan and notify every minute; a transient one
/// recovers within this budget.
pub const FAILURE_RETRY_MAX: u32 = 5;

/// Return the delay (seconds) before the next run after `consecutive`
/// failing syncs, mirroring the official client's `scheduleFolder` backoff
/// (issue #184): a folder that fails repeatedly is not re-run on every
/// trigger in a tight loop (3-4 fails -> 10s, 5-6 -> 30s, more -> 60s).
/// Runs with fewer than three consecutive failures are scheduled normally.
pub fn failure_backoff_seconds(consecutive: u32) -> u64 {
    match consecutive {
        0..=2 => 0,
        3..=4 => 10,
        5..=6 => 30,
        _ => 60,
    }
}

/// How a scheduler [`start`](SchedulerInner::start) attempt ended (issue #197).
///
/// A shared-permit waiter that wakes up but aborts must pass the turn on
/// (`SyncPermit::release`), or the release is swallowed and every other
/// waiter stays asleep forever with the permit free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartAttempt {
    /// A run is in flight (the permit was taken).
    Ran,
    /// The scheduler registered a permit waiter and stays queued.
    Waiting,
    /// Nothing launched and nothing is waiting: the attempt is over.
    Aborted,
}

/// How a finished reconciliation turned out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncOutcome {
    /// Synchronization completed without conflicts.
    #[default]
    Success,
    /// Synchronization completed but produced conflicted copies.
    Conflict,
    /// The server rejected the account credentials.
    AuthFailed,
    /// The password keyring was locked during the credential lookup.
    KeyringLocked,
    /// No password keyring service answered the credential lookup.
    KeyringUnavailable,
    /// No credentials are stored for this account (issue #95).
    NoCredentials,
    /// The server gives the login to another user than the one this folder was
    /// synchronized with (issue #396).
    AnotherUser,
    /// Another configured folder uses the same local folder (issue #371).
    ConfiguredTwice,
    /// The synchronization failed (any other error).
    Failed,
    /// The account's server is unreachable (transport failure). Treated as
    /// Offline for that account only: the machine has a network link but the
    /// specific server does not answer (issue #162).
    NetworkError,
    /// The engine's own deletion guard stopped the run. The app raises the
    /// same review it would for a mass local deletion, so the user can approve
    /// or restore instead of staring at a generic failure (issue #418).
    DeleteGuardBlocked,
}

/// What one finished reconciliation produced.
#[derive(Debug, Clone, Default)]
pub struct SyncResult {
    /// How the run ended.
    pub outcome: SyncOutcome,
    /// Deletions the run attempted, local and server ones, refused ones
    /// included. A failed run returns no summary, so this is the only signal
    /// the deletion guard can use (issue #276).
    pub deletions_attempted: u64,
    /// Engine error text for a failed run; `None` for a clean end. Surfaced
    /// in the activity log so a failure names its cause (issue #373). A run
    /// that had to rebuild its journal says so here too (issue #467).
    pub error: Option<String>,
    /// The server error behind a failed run, if that was the cause (#478).
    pub server_failure: Option<ServerFailure>,
}

/// Why a run ended in [`SyncOutcome::Failed`], for the folder and the log.
pub fn failure_message(cause: Option<ServerFailure>) -> String {
    match cause {
        Some(failure) => server_failure_message(failure),
        None => t("Synchronization failed — view the log").to_string(),
    }
}

/// A server error in words. What the server answered is never shown: it is
/// often a whole HTML page.
pub fn server_failure_message(failure: ServerFailure) -> String {
    let text = if failure.saving {
        t("The server could not save the changes (HTTP {status})")
    } else {
        t("The server reported an internal error (HTTP {status})")
    };
    text.replace("{status}", &failure.status.to_string())
}

/// Why the server cannot be used now. One that answers with an error is there:
/// it may be under maintenance, and the connection is not to blame (#478).
pub fn unavailable_message(cause: Option<ServerFailure>) -> String {
    match cause {
        Some(failure) => t("The server is not available right now (HTTP {status})")
            .replace("{status}", &failure.status.to_string()),
        None => t("Synchronization blocked: the server is unreachable").to_string(),
    }
}

/// A one-time deletion approval handed to the runner for the next run
/// (issue #418). The runner translates it into the engine guard's exemption.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DeleteApproval {
    /// No approval: the engine's deletion guard runs as configured.
    #[default]
    None,
    /// Approve only these relative paths for the next run, so later deletions
    /// are not excused along with the reviewed ones.
    Paths(Vec<String>),
    /// Approve every deletion for the next run: the engine guard is disabled.
    /// Used when the engine itself stopped the run and the exact paths were
    /// not surfaced to the app.
    All,
}

/// Executes a reconciliation. Production uses the native engine runner.
pub trait SyncRunner {
    /// Begin a reconciliation for the given reasons. `on_finished` must be
    /// invoked exactly once when the run ends, and never synchronously from
    /// inside `start`.
    fn start(&mut self, reasons: &[Trigger], on_finished: Box<dyn FnOnce(SyncResult) + 'static>);

    /// Apply fresh synchronization settings to runs started after this call.
    fn update_sync_config(&mut self, _sync: &SyncConfig) {}

    /// Sign in with this user name from the next run on (issue #399).
    fn update_login_name(&mut self, _login_name: &str) {}

    /// Hand a one-time deletion approval to the next run (issue #418).
    fn set_delete_approval(&mut self, _approval: DeleteApproval) {}

    /// Apply deletion-guard settings to runs started after this call, so a
    /// change in Settings reaches the engine without a restart (issue #418).
    fn update_delete_guard(&mut self, _guard: &DeleteGuardConfig) {}

    /// Cancel a running reconciliation (best effort).
    fn cancel(&mut self) {}

    /// Whether the run that just finished left work for another one. Reading
    /// it clears it.
    fn take_another_sync_needed(&mut self) -> bool {
        false
    }

    /// The folders that are not synchronized now because a disk was mounted or
    /// removed there, for display (#506).
    fn folders_left_alone(&self) -> Vec<String> {
        Vec::new()
    }
}

/// A deletion-guard alert that blocks synchronization until reviewed.
#[derive(Debug, Clone, Default)]
pub struct DeleteAlert {
    /// Stable reason: `folder_missing`, `folder_emptied` or `mass_local_deletion`.
    pub reason: String,
    /// Human-readable message surfaced in the review state.
    pub message: String,
    /// Relative paths that disappeared from the local tree.
    pub missing_paths: Vec<String>,
    /// Number of files in the last manifest.
    pub previous_count: usize,
    /// Number of files found now.
    pub current_count: usize,
    /// Whether a one-time approval is allowed (only explicit deletions;
    /// structural failures like a missing folder never are).
    pub can_approve_once: bool,
}

/// Keeps the deletion alert unanswerable, and so any run from starting, while
/// copies are being restored. Released on drop, however the restore ends.
pub struct RestoreHold(Scheduler);

impl Drop for RestoreHold {
    fn drop(&mut self) {
        let mut inner = self.0.inner.borrow_mut();
        inner.restoring = false;
        if std::mem::take(&mut inner.clear_requested) {
            inner.clear_delete_alert();
        } else {
            inner.show_delete_alert();
        }
    }
}

/// Coalescing scheduler for one account runtime.
///
/// Clone to get another handle on the same scheduler.
#[derive(Clone)]
pub struct Scheduler {
    inner: Rc<RefCell<SchedulerInner>>,
}

/// Callback invoked once per finished run with its result.
type CompletedCallback = Box<dyn Fn(&SyncResult) + 'static>;

/// Callback fired when the deletion guard raises (`true`) or clears (`false`)
/// a review, carrying the alert when raised. See `Scheduler::set_on_delete_review`.
type DeleteReviewCallback = Rc<dyn Fn(bool, Option<DeleteAlert>)>;

struct SchedulerInner {
    state: StateController,
    /// Decides what a rejected credential is explained with (issue #395).
    provider: Provider,
    permit: Option<SyncPermit>,
    queue: CoalescingQueue,
    source: Rc<RefCell<dyn TimeoutSource>>,
    debounce: Option<DebounceGate>,
    runner: Box<dyn SyncRunner>,
    guard: Option<Box<dyn GuardCheck>>,
    on_completed: Option<CompletedCallback>,
    /// Fired with `true` and the alert when the deletion guard raises a review
    /// and `false` (with `None`) when it clears (approve/restore/stop). Used to
    /// raise a proactive desktop notification (issue #203). Runs wherever the
    /// inner is borrowed, so it must never call back into the scheduler; the
    /// alert is cloned into the callback for that reason.
    delete_review_cb: Option<DeleteReviewCallback>,
    settings: TriggerSettings,
    self_ref: Weak<RefCell<SchedulerInner>>,
    online: bool,
    user_paused: bool,
    battery_paused: bool,
    local_dirty: bool,
    remote_pending: bool,
    start_source: Option<u64>,
    preparing: bool,
    running: bool,
    stopped: bool,
    keyring_locked: bool,
    /// Issue #170: how many times the keyring retry has run back-to-back.
    /// A transient locked service recovers on its own, but a genuinely
    /// locked collection must not retry forever: once the budget is spent the
    /// folder parks in the keyring-locked state until a manual action.
    keyring_retry_count: u32,
    /// Issue #184: how many consecutive failed syncs this folder has had.
    /// Mirrors the official client's `consecutiveFailingSyncs`: a run that
    /// fails backs off (10/30/60s) instead of re-running on every trigger in a
    /// tight loop. Reset on any successful/conflicted run.
    consecutive_failing_syncs: u32,
    /// Issue #185: whether this account's notify_push channel is delivering
    /// change notifications (see [`Scheduler::set_remote_push_ready`]). When
    /// it is, the periodic remote-interval poll is dropped: push is the
    /// real-time source of truth and the interval would only re-run a full
    /// reconciliation on top of it (the official client skips the ETag poll
    /// for accounts whose push is ready).
    remote_push_ready: bool,
    delete_alert: Option<DeleteAlert>,
    /// A [`RestoreHold`] is alive.
    restoring: bool,
    /// The alert was cleared meanwhile, which waits for the hold to end.
    clear_requested: bool,
    delete_bypass_once: bool,
    /// Paths (or the whole run) approved for deletion on the next run. Kept
    /// separate from the bypass flag so it survives the permit wait and is
    /// consumed exactly when the engine starts (issue #418).
    delete_approval: DeleteApproval,
    /// Whether a synchronization has ever completed successfully. Drives the
    /// not-yet-synchronized idle state (issue #59): "Synchronized" is only
    /// truthful after a real successful run.
    ever_synced: bool,
    /// The last finished outcome when it is one the idle row must keep
    /// surfacing (a failure or a conflict), cleared on success (issue #373).
    /// Without it, a failed or conflicted run flips back to IdleOk or
    /// IdleNotSynced when the cooldown ends with an empty queue.
    last_outcome: Option<SyncOutcome>,
    /// Cause of the last failed run, if it was a server error (#478).
    server_failure: Option<ServerFailure>,
    /// Slow retry of a server error once the fast ones are spent (#478).
    recovery_source: Option<u64>,
    /// Canonical local root this scheduler reconciles (issue #35): drives
    /// the overlap-aware permit acquisition.
    local_root: Option<std::path::PathBuf>,
    /// Skip syncs while the connection is metered (issue #40).
    skip_metered: bool,
    /// Whether the current connection is metered (issue #40).
    metered: bool,
    /// Wi-Fi SSIDs syncs are restricted to; empty means any (issue #41).
    allowed_ssids: Vec<String>,
    /// Active Wi-Fi SSID, when known (issue #41).
    active_ssid: Option<String>,
    /// Quiet-hours window in local time; blocks new runs inside it
    /// (issue #45).
    quiet_hours: Option<(String, String)>,
    /// Timer for the end of the quiet hours while they hold queued work.
    quiet_source: Option<u64>,
    /// The server rejected the credentials on the last run (issue #72):
    /// automatic triggers stay queued until the user signs in again, so a
    /// revoked password cannot hammer the server into a brute-force lockout.
    auth_required: bool,
    /// The account server is unreachable (issue #179): the last run failed
    /// and a health probe confirmed the server is not answering (a reverse
    /// proxy 502, a dead backend). Automatic triggers stay queued so the
    /// folder stops occupying the global permit (the other account keeps
    /// syncing); a recovery probe periodically re-checks the server and
    /// clears the gate on the first success.
    server_unreachable: bool,
    /// What it answered, if it answered at all.
    unavailable_cause: Option<ServerFailure>,
    /// The last run was refused because the local folder is configured twice.
    configured_twice: bool,
    /// Shared flag: true while a run is in flight, false the moment it
    /// finishes. The progress forwarder reads it so stale events drained
    /// after the run's `set_progress(None)` cannot repaint the label
    /// (issue #145).
    run_active: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    /// Local paths the engine wrote during the current run, so its own watcher
    /// feedback is ignored instead of re-queuing the folder (issue #374). The
    /// runner records into it from the engine thread.
    engine_writes: EngineWrites,
}

impl Scheduler {
    /// Create a scheduler. `sync_permit` is optional (the Python default);
    /// `on_completed` is called once per finished run.
    pub fn new(
        state: StateController,
        settings: TriggerSettings,
        runner: Box<dyn SyncRunner>,
        source: Rc<RefCell<dyn TimeoutSource>>,
        sync_permit: Option<SyncPermit>,
        on_completed: Option<CompletedCallback>,
    ) -> Self {
        let inner = SchedulerInner {
            state,
            provider: Provider::default(),
            permit: sync_permit,
            queue: CoalescingQueue::new(),
            source: source.clone(),
            debounce: None,
            runner,
            guard: None,
            on_completed,
            delete_review_cb: None,
            settings,
            self_ref: Weak::new(),
            online: true,
            user_paused: false,
            battery_paused: false,
            local_dirty: false,
            remote_pending: false,
            start_source: None,
            preparing: false,
            running: false,
            stopped: false,
            keyring_locked: false,
            keyring_retry_count: 0,
            delete_alert: None,
            restoring: false,
            clear_requested: false,
            delete_bypass_once: false,
            delete_approval: DeleteApproval::None,
            ever_synced: false,
            last_outcome: None,
            server_failure: None,
            recovery_source: None,
            local_root: None,
            skip_metered: true,
            metered: false,
            allowed_ssids: Vec::new(),
            active_ssid: None,
            quiet_hours: None,
            quiet_source: None,
            auth_required: false,
            server_unreachable: false,
            unavailable_cause: None,
            configured_twice: false,
            run_active: None,
            consecutive_failing_syncs: 0,
            remote_push_ready: false,
            engine_writes: EngineWrites::default(),
        };
        let inner = Rc::new(RefCell::new(inner));
        {
            let weak = Rc::downgrade(&inner);
            let mut borrow = inner.borrow_mut();
            borrow.self_ref = weak.clone();
            borrow.debounce = Some(DebounceGate::new(
                DEBOUNCE_MS,
                COOLDOWN_SECONDS,
                DEBOUNCE_CAP_MS,
                move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.borrow_mut().schedule_start();
                    }
                },
                source,
            ));
        }
        Self { inner }
    }

    /// Request a synchronization for the given reason.
    pub fn request(&self, trigger: Trigger) {
        self.inner.borrow_mut().request(trigger);
    }

    /// Report a local file change at `path` (the watcher's absolute path).
    ///
    /// A change the engine itself made during the run is ignored, so its own
    /// writes do not re-queue the folder (issue #181/#374). Any other change
    /// is queued and reconciles when the current run and its cooldown end, so
    /// a user edit made while the engine is busy is never lost (issue #374).
    pub fn local_change(&self, path: std::path::PathBuf) {
        self.inner.borrow_mut().local_change(path);
    }

    /// Record a local path the engine wrote, so its own watcher feedback is
    /// ignored instead of re-queuing the folder (issue #374). Mirrors the
    /// official client's `Folder::wasFileTouched`.
    pub fn note_engine_write(&self, path: std::path::PathBuf) {
        self.inner.borrow().engine_writes.record(path);
    }

    /// Share the engine-write registry with the runner (issue #374): the
    /// runner records the paths it writes into the same set the scheduler
    /// consults in [`Scheduler::local_change`].
    pub fn set_engine_writes(&self, engine_writes: EngineWrites) {
        self.inner.borrow_mut().engine_writes = engine_writes;
    }

    /// Pause or resume synchronization by user request.
    pub fn set_user_paused(&self, paused: bool) {
        self.inner.borrow_mut().set_user_paused(paused);
    }

    /// Pause or resume synchronization because of battery status.
    pub fn set_battery_paused(&self, paused: bool) {
        self.inner.borrow_mut().set_battery_paused(paused);
    }

    /// Report network availability.
    pub fn set_online(&self, online: bool) {
        self.inner.borrow_mut().set_online(online);
    }

    /// Report whether the current connection is metered (issue #40). A
    /// metered connection blocks non-manual runs while
    /// [`Scheduler::set_skip_metered`] is enabled.
    pub fn set_metered(&self, metered: bool) {
        self.inner.borrow_mut().set_metered(metered);
    }

    /// Enable or disable skipping syncs on metered networks (issue #40).
    pub fn set_skip_metered(&self, skip: bool) {
        self.inner
            .borrow_mut()
            .update_gate(|inner| inner.skip_metered = skip);
    }

    /// Configure the Wi-Fi SSIDs syncs are restricted to; an empty list
    /// means any network (issue #41).
    pub fn set_allowed_ssids(&self, ssids: Vec<String>) {
        self.inner
            .borrow_mut()
            .update_gate(|inner| inner.allowed_ssids = ssids);
    }

    /// Report the active Wi-Fi SSID, if known (issue #41).
    pub fn set_active_ssid(&self, ssid: Option<String>) {
        self.inner
            .borrow_mut()
            .update_gate(|inner| inner.active_ssid = ssid);
    }

    /// Configure the quiet-hours window (`"HH:MM"` start and end, local
    /// time); `None` disables it (issue #45).
    pub fn set_quiet_hours(&self, hours: Option<(String, String)>) {
        let mut inner = self.inner.borrow_mut();
        let held = inner.quiet_source.is_some();
        inner.update_gate(|inner| inner.quiet_hours = hours);
        inner.arm_quiet_timer();
        // The window can be over by the clock before the timer says so.
        if held && inner.quiet_source.is_none() && !inner.queue.is_empty() {
            inner.request(Trigger::Retry);
        }
    }

    /// Block the scheduler with a deletion-guard alert.
    pub fn set_delete_alert(&self, alert: DeleteAlert) {
        self.inner.borrow_mut().set_delete_alert(alert);
    }

    /// Install (or remove) the deletion guard checked before every run. The
    /// guard is a filesystem walk, so it runs inline on the main loop.
    pub fn set_guard(&self, guard: Option<Box<dyn GuardCheck>>) {
        self.inner.borrow_mut().guard = guard;
    }

    /// Declare the local root this scheduler reconciles (issue #35). The
    /// root makes the permit acquisition overlap-aware and enables the
    /// external-engine scan before every run.
    pub fn set_local_root(&self, local_root: Option<std::path::PathBuf>) {
        self.inner.borrow_mut().local_root = local_root;
    }

    /// Tell the scheduler which kind of server the account signs in to.
    pub fn set_provider(&self, provider: Provider) {
        self.inner.borrow_mut().provider = provider;
    }

    /// Apply fresh synchronization settings to the scheduler and its runner.
    pub fn update_sync_config(&self, sync: &SyncConfig) {
        let mut inner = self.inner.borrow_mut();
        inner.settings = TriggerSettings::from(sync);
        inner.runner.update_sync_config(sync);
    }

    /// Hand a changed user name to the runner (issue #399).
    pub fn update_login_name(&self, login_name: &str) {
        self.inner.borrow_mut().runner.update_login_name(login_name);
    }

    /// Apply deletion-guard settings to the runner, so a change in Settings
    /// reaches the engine on the next run without a restart (issue #418).
    pub fn update_delete_guard(&self, guard: &DeleteGuardConfig) {
        self.inner.borrow_mut().runner.update_delete_guard(guard);
    }

    /// Tell the scheduler whether the account's notify_push channel is ready
    /// (issue #185). When it is, periodic remote-interval polls are dropped:
    /// push already surfaces remote changes in real time, and the interval
    /// would only run a full reconciliation on top of them.
    pub fn set_remote_push_ready(&self, ready: bool) {
        self.inner.borrow_mut().remote_push_ready = ready;
    }

    /// Share the run-active flag with the progress forwarder (issue #145):
    /// the forwarder must not repaint the label from stale events once a run
    /// has finished and cleared it.
    pub fn set_run_active(&self, flag: std::rc::Rc<std::cell::Cell<bool>>) {
        self.inner.borrow_mut().run_active = Some(flag);
    }

    /// Replace the per-run completion callback (called once per finished run
    /// with its outcome). Used by the app to feed the activity log.
    pub fn set_on_completed(&self, on_completed: Option<CompletedCallback>) {
        self.inner.borrow_mut().on_completed = on_completed;
    }

    /// Register a callback fired when the deletion guard raises (`true`) or
    /// clears (`false`) a review. See `SchedulerInner::delete_review_cb`.
    pub fn set_on_delete_review(&self, cb: Option<DeleteReviewCallback>) {
        self.inner.borrow_mut().delete_review_cb = cb;
    }

    /// Approve one synchronization despite a deletion alert.
    pub fn approve_delete_once(&self) {
        self.inner.borrow_mut().approve_delete_once();
    }

    /// Clear the deletion alert and restore the folder from the server.
    pub fn restore_from_server(&self) {
        self.inner.borrow_mut().restore_from_server();
    }

    /// Make the engine forget `paths` before something is restored there, so
    /// no run takes the restored files for ones the server deleted. `None`
    /// when it is not safe to restore: the alert is gone, another restore is
    /// in progress or the journal could not be cleaned.
    ///
    /// Nothing runs until the hold is dropped: a download already under way
    /// would overwrite a copy put back in its place.
    pub fn forget_before_restoring(&self, paths: &[std::path::PathBuf]) -> Option<RestoreHold> {
        let mut inner = self.inner.borrow_mut();
        if inner.restoring || !inner.forget_before_restoring(paths) {
            return None;
        }
        inner.restoring = true;
        inner.show_delete_alert();
        Some(RestoreHold(self.clone()))
    }

    /// Whether copies are being restored right now.
    pub fn is_restoring(&self) -> bool {
        self.inner.borrow().restoring
    }

    /// Clear the deletion alert and unblock the folder without touching the
    /// local files (issue #104): used when the deletion guard is disabled from
    /// Settings while a folder is already blocked.
    pub fn clear_delete_alert(&self) {
        self.inner.borrow_mut().clear_delete_alert();
    }

    /// Stop the scheduler, cancelling pending work and timers.
    pub fn stop(&self) {
        self.inner.borrow_mut().stop();
    }

    /// Whether synchronization is paused (user or battery).
    pub fn paused(&self) -> bool {
        self.inner.borrow().paused()
    }

    /// Whether the user has manually paused synchronization.
    pub fn user_paused(&self) -> bool {
        self.inner.borrow().user_paused
    }

    /// Whether synchronization is paused because of battery status.
    pub fn battery_paused(&self) -> bool {
        self.inner.borrow().battery_paused
    }

    /// The current deletion-guard alert, if the scheduler is blocked on one.
    pub fn delete_alert(&self) -> Option<DeleteAlert> {
        self.inner.borrow().delete_alert.clone()
    }

    /// Whether only manual synchronization is allowed.
    pub fn manual_only(&self) -> bool {
        self.inner.borrow().manual_only()
    }

    /// Whether the keyring is currently locked.
    pub fn keyring_locked(&self) -> bool {
        self.inner.borrow().keyring_locked
    }

    /// Whether automatic syncs are suspended because the server rejected
    /// the credentials (issue #72).
    pub fn auth_required(&self) -> bool {
        self.inner.borrow().auth_required
    }

    /// Whether automatic syncs are suspended because the account server is
    /// unreachable (issue #179).
    pub fn server_unreachable(&self) -> bool {
        self.inner.borrow().server_unreachable
    }

    /// Clear the credential-rejection gate and reconcile immediately
    /// (issue #72). Called after the user re-enters credentials ("Sign in
    /// again"); the manual reconciliation verifies them right away and
    /// re-arms the gate if they are still wrong.
    pub fn credentials_renewed(&self) {
        self.inner.borrow_mut().credentials_renewed();
    }

    /// The configuration changed: a folder that was stopped for sharing its
    /// local folder tries again, in case the other one is gone (issue #371).
    pub fn configuration_changed(&self) {
        let mut inner = self.inner.borrow_mut();
        if std::mem::take(&mut inner.configured_twice) {
            inner.request(Trigger::Retry);
        }
    }

    /// Whether a reconciliation is currently running.
    pub fn is_running(&self) -> bool {
        self.inner.borrow().running
    }

    /// A clone of the state controller driven by this scheduler.
    pub fn state(&self) -> StateController {
        self.inner.borrow().state.clone()
    }

    /// Number of pending trigger reasons.
    pub fn queue_len(&self) -> usize {
        self.inner.borrow().queue.len()
    }

    /// Whether a given trigger reason is currently pending in the queue.
    pub fn queue_contains(&self, trigger: Trigger) -> bool {
        self.inner.borrow().queue.contains(trigger)
    }

    /// Periodic interval timers wired to this scheduler's `request`.
    pub fn timers(&self) -> SyncTimers {
        let weak = Rc::downgrade(&self.inner);
        let source = self.inner.borrow().source.clone();
        SyncTimers::new(
            move |trigger: Trigger| {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().request(trigger);
                }
            },
            source,
        )
    }
}

impl SchedulerInner {
    fn paused(&self) -> bool {
        self.user_paused || self.battery_paused
    }

    fn manual_only(&self) -> bool {
        manual_only(&self.settings)
    }

    fn debounce(&self) -> &DebounceGate {
        self.debounce
            .as_ref()
            .expect("debounce is initialized by Scheduler::new")
    }

    /// Handle a local filesystem change at `path` (issue #374).
    ///
    /// While the engine is running, preparing or the folder is in its post-run
    /// cooldown, the engine's own writes (recorded through `note_engine_write`)
    /// are ignored so they do not re-queue the folder (issue #181). Any other
    /// change is a genuine local edit: it is queued now and reconciles when the
    /// run and cooldown end.
    fn local_change(&mut self, path: std::path::PathBuf) {
        if self.stopped {
            return;
        }
        if (self.running || self.preparing || self.debounce().in_cooldown())
            && self.engine_writes.contains(&path)
        {
            return;
        }
        self.request(Trigger::LocalInotify);
    }

    fn request(&mut self, trigger: Trigger) {
        if self.stopped {
            return;
        }
        // Issue #185: while the account's push channel is ready, a periodic
        // remote-interval poll is redundant (push delivers changes in real
        // time) and would only force a full reconciliation. Drop it; the remote
        // Interval timer stays armed and is skipped until push is unready.
        if trigger == Trigger::RemoteInterval && self.remote_push_ready {
            return;
        }
        // Issue #374: a `LocalInotify` reason arriving here is a genuine local
        // change. The engine's own writes never reach `request`: `local_change`
        // filters them against the engine-write registry before queuing. While
        // a run is in flight the change is queued (the `running`/`preparing`
        // branch below) and reconciles once the run and its cooldown end, so a
        // user edit made during a run is not lost (issue #181 covered the
        // engine's own journal/download feedback, which is now handled by path).
        if self.delete_alert.is_some() && !self.delete_bypass_once {
            self.queue.add(trigger);
            self.show_delete_alert();
            return;
        }
        if self.running || self.preparing {
            self.queue.add(trigger);
            return;
        }
        if self.paused() && trigger != Trigger::Manual {
            match trigger {
                Trigger::LocalInotify | Trigger::LocalInterval | Trigger::LocalRecovery => {
                    self.local_dirty = true;
                }
                _ => self.remote_pending = true,
            }
            // The row may still show why it was held before the pause.
            self.set_idle_state();
            return;
        }
        // Issue #72: once the server rejects the credentials, automatic
        // triggers only queue up; a revoked password must not keep hitting
        // the server until it trips the brute-force protection.
        if self.auth_required && trigger != Trigger::Manual {
            self.queue.add(trigger);
            self.state
                .set(AppState::AuthRequired, self.credentials_rejected());
            return;
        }
        // Issue #179: while the account server is unreachable, automatic
        // triggers only queue up. The folder stops occupying the global
        // permit, so the other account keeps syncing, and a periodic probe
        // clears the gate when the server answers again. Manual syncs still
        // go through so the user can retry explicitly.
        if self.server_unreachable && trigger != Trigger::Manual {
            self.queue.add(trigger);
            self.state.set(
                AppState::Offline,
                unavailable_message(self.unavailable_cause),
            );
            // The probe is one-shot: it is gone if it fired while something
            // else held the run.
            self.schedule_server_probe();
            return;
        }
        if !self.online {
            self.queue.add(trigger);
            self.state
                .set(AppState::Offline, t("Waiting for a network connection"));
            return;
        }
        if self.keyring_locked && trigger != Trigger::Manual {
            // Issue #85: the keyring was locked or unreachable when the last
            // run started (common right after login while the secret service
            // comes up). Re-attempt on the next automatic trigger instead of
            // parking the folder in needs-attention: the lookup is cheap and
            // this state carries no brute-force risk (that is the auth gate).
            self.queue.add(trigger);
            self.schedule_start();
            return;
        }
        if let Some((_reason, message)) = self.environment_gate(trigger == Trigger::Manual) {
            self.queue.add(trigger);
            self.state.set(AppState::Offline, message);
            self.arm_quiet_timer();
            return;
        }
        self.queue.add(trigger);
        if self.keyring_locked && trigger == Trigger::Manual {
            self.start();
        } else if trigger == Trigger::LocalInotify {
            self.schedule_debounce();
        } else {
            // Issue #373: a manual sync overrides a pending backoff/wait timer,
            // so "Sync Now" runs immediately instead of waiting out the delay
            // (the timer occupies `start_source` and `schedule_start` would
            // otherwise bail out).
            if trigger == Trigger::Manual {
                self.cancel_start_source();
            }
            self.schedule_start();
        }
    }

    fn schedule_debounce(&mut self) {
        self.state.set(
            AppState::SyncQueued,
            t("Waiting for local changes to settle"),
        );
        self.debounce().kick();
    }

    fn schedule_start(&mut self) {
        if self.stopped
            || self.debounce().in_cooldown()
            || self.start_source.is_some()
            || self.preparing
            || self.running
        {
            return;
        }
        self.state
            .set(AppState::SyncQueued, t("Waiting to synchronize"));
        let weak = self.self_ref.clone();
        let id = self.source.borrow_mut().add_idle(Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.borrow_mut().start();
            }
        }));
        self.start_source = Some(id);
    }

    /// Schedule a keyring retry with a capped exponential backoff (issue
    /// #170). The retry re-enters `start` on a timer WITHOUT changing the
    /// visible state, so the informative keyring-locked label is preserved
    /// while it re-attempts. Once the fast budget is exhausted the folder
    /// falls back to a slow periodic watch (issue #214) instead of parking
    /// until a restart: a locked keyring is often unlocked later in the
    /// session (by the user, the session itself, or the engine's own unlock
    /// attempt), and the folder must notice on its own.
    fn schedule_keyring_retry(&mut self) {
        if self.stopped || self.start_source.is_some() || self.preparing || self.running {
            return;
        }
        if self.keyring_retry_count >= KEYRING_RETRY_MAX {
            self.schedule_keyring_watch();
            return;
        }
        let attempt = self.keyring_retry_count;
        self.keyring_retry_count += 1;
        let delay = Duration::from_millis(KEYRING_RETRY_BASE_MS << attempt.min(4));
        let weak = self.self_ref.clone();
        let id = self.source.borrow_mut().add_timeout(
            delay,
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().start();
                }
            }),
        );
        self.start_source = Some(id);
    }

    /// Slow periodic re-check while the keyring stays locked (issue #214),
    /// mirroring the server probe (issue #179): each tick re-enters `start`
    /// WITHOUT changing the visible state; a run that still finds the keyring
    /// locked re-arms the watch from `finished`, and the first run that
    /// resolves credentials clears the gate.
    fn schedule_keyring_watch(&mut self) {
        if self.stopped
            || self.start_source.is_some()
            || self.preparing
            || self.running
            || !self.keyring_locked
        {
            return;
        }
        let weak = self.self_ref.clone();
        let id = self.source.borrow_mut().add_timeout(
            Duration::from_millis(KEYRING_WATCH_INTERVAL_MS),
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().start();
                }
            }),
        );
        self.start_source = Some(id);
    }

    /// Schedule a periodic probe while the account server is unreachable
    /// (issue #179). Unlike the keyring retry this has no budget cap: it keeps
    /// re-checking the server every [`SERVER_PROBE_INTERVAL_MS`] until a run
    /// succeeds and clears the gate. The probe re-enters `start` on a timer
    /// WITHOUT changing the visible state, so the Offline label is preserved
    /// while it re-attempts.
    fn schedule_server_probe(&mut self) {
        if self.stopped
            || self.start_source.is_some()
            || self.preparing
            || self.running
            || !self.server_unreachable
        {
            return;
        }
        let weak = self.self_ref.clone();
        let id = self.source.borrow_mut().add_timeout(
            Duration::from_millis(SERVER_PROBE_INTERVAL_MS),
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().start();
                }
            }),
        );
        self.start_source = Some(id);
    }

    /// Seconds to wait before re-running after the cooldown. Zero means
    /// schedule now. A folder with recent failures applies a minimum wait
    /// (issue #373): the backoff table starts at 0 for the first two failures,
    /// but a self-retry must not re-run on the 4s cooldown alone.
    fn failure_retry_delay(&self) -> u64 {
        if self.consecutive_failing_syncs == 0 {
            return 0;
        }
        FAILURE_RETRY_MIN_SECONDS.max(failure_backoff_seconds(self.consecutive_failing_syncs))
    }

    /// Re-arm `start` after `seconds`, using the same timeout source as the
    /// server probe and keyring retry. Guards against double-arming.
    fn schedule_after(&mut self, seconds: u64) {
        if self.stopped
            || self.start_source.is_some()
            || self.preparing
            || self.running
            || seconds == 0
        {
            return;
        }
        let weak = self.self_ref.clone();
        let id = self.source.borrow_mut().add_timeout(
            Duration::from_secs(seconds),
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().start();
                }
            }),
        );
        self.start_source = Some(id);
    }

    /// Keep retrying a server error at the remote interval once the fast
    /// retries are spent: with push ready nothing else would run the folder
    /// until the next change (#478). It goes through `request`, so a pause, the
    /// battery or a metered network hold it like any automatic run.
    fn schedule_recovery(&mut self) {
        self.cancel_recovery();
        let minutes = self.settings.remote_interval_minutes.max(1) as u64;
        let weak = self.self_ref.clone();
        let id = self.source.borrow_mut().add_timeout(
            Duration::from_secs(minutes * 60),
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    let mut inner = inner.borrow_mut();
                    inner.recovery_source = None;
                    if !inner.manual_only() {
                        inner.request(Trigger::Retry);
                    }
                }
            }),
        );
        self.recovery_source = Some(id);
    }

    fn cancel_recovery(&mut self) {
        if let Some(id) = self.recovery_source.take() {
            self.source.borrow_mut().cancel(id);
        }
    }

    /// Cancel a pending start/backoff timer (issue #373). Used by a manual
    /// request so "Sync Now" runs immediately instead of waiting out a backoff
    /// delay that occupies `start_source`.
    fn cancel_start_source(&mut self) {
        if let Some(id) = self.start_source.take() {
            self.source.borrow_mut().cancel(id);
        }
    }

    fn start(&mut self) -> StartAttempt {
        self.start_with_permit_turn(false)
    }

    fn start_after_permit_release(&mut self) -> StartAttempt {
        if let Some(permit) = &self.permit {
            permit.claim_released_turn();
        }
        self.start_with_permit_turn(true)
    }

    fn start_with_permit_turn(&mut self, released_turn: bool) -> StartAttempt {
        self.start_source = None;
        if self.stopped || self.preparing || self.running || self.queue.is_empty() || !self.online {
            return StartAttempt::Aborted;
        }
        let reasons = self.queue.take();
        if let Some((_reason, message)) = self.environment_gate(reasons.contains(&Trigger::Manual))
        {
            self.queue.extend(reasons.iter().copied());
            self.state.set(AppState::Offline, message);
            self.arm_quiet_timer();
            return StartAttempt::Aborted;
        }
        if self.paused() && !reasons.contains(&Trigger::Manual) {
            self.local_dirty = true;
            return StartAttempt::Aborted;
        }
        // Issue #72: re-check the credential gate here too — automatic
        // reasons may reach `start` through paths that bypass `request`
        // (permit release, cooldown finish).
        if self.auth_required && !reasons.contains(&Trigger::Manual) {
            self.queue.extend(reasons.iter().copied());
            self.state
                .set(AppState::AuthRequired, self.credentials_rejected());
            return StartAttempt::Aborted;
        }
        if self.delete_alert.is_some() && !self.delete_bypass_once {
            self.queue.extend(reasons.iter().copied());
            self.show_delete_alert();
            return StartAttempt::Aborted;
        }
        // Fase 3: the deletion guard runs before every reconciliation. When it
        // finds a mass deletion the run is blocked and the app must review it.
        // A one-time approval (delete_bypass_once) skips the guard so the run
        // can propagate the deletions; the baseline is refreshed afterwards
        // and the next run is guarded again.
        if let Some(guard) = &mut self.guard {
            if !self.delete_bypass_once {
                if let Some(alert) = guard.check() {
                    self.queue.extend(reasons.iter().copied());
                    self.set_delete_alert(alert);
                    return StartAttempt::Aborted;
                }
            }
        }
        self.prepare_sync(reasons, released_turn)
    }

    fn prepare_sync(&mut self, reasons: Vec<Trigger>, released_turn: bool) -> StartAttempt {
        if let Some(flag) = &self.run_active {
            flag.set(true);
        }
        self.state.set(AppState::Syncing, t("Synchronizing files…"));
        self.state.set_progress(None);
        self.preparing = true;
        self.begin_run(reasons, released_turn)
    }

    fn begin_run(&mut self, reasons: Vec<Trigger>, released_turn: bool) -> StartAttempt {
        self.preparing = false;
        if let Some(permit) = &self.permit {
            // Issue #309: a release wakes the oldest waiter through an idle
            // callback. Until that callback runs, new attempts must join the
            // FIFO instead of acquiring the free slot ahead of it. The woken
            // waiter itself keeps the released turn even with waiters behind.
            let acquired = if released_turn || permit.waiter_count() == 0 {
                // Issue #35: acquire for the local root when known so another
                // scheduler on an overlapping folder is queued instead of run.
                match &self.local_root {
                    Some(root) => permit.try_acquire_root(root),
                    None => permit.try_acquire(),
                }
            } else {
                false
            };
            if !acquired {
                self.queue.extend(reasons.iter().copied());
                // Issue #165/#169: name the folder the queue is waiting on only
                // when this scheduler is the next in line (no waiters ahead of
                // it). Behind it the message stays generic, so a run of many
                // queued folders does not repeat the same folder name on every
                // row and does not name one that may already be done.
                let message = if permit.waiter_count() == 0 {
                    match permit.active_folder_name() {
                        Some(name) => {
                            t("Waiting for {folder} to finish…").replace("{folder}", &name)
                        }
                        None => t("Waiting for another folder to finish…").to_string(),
                    }
                } else {
                    t("Waiting for another folder to finish…").to_string()
                };
                self.state.set(AppState::SyncQueued, message);
                let source = self.source.clone();
                let weak = self.self_ref.clone();
                let turn = permit.clone();
                permit.wait_for_release(Box::new(move || {
                    // Defer through the loop so this never runs while the
                    // releasing scheduler holds its borrow. One idle hop runs
                    // `start` directly, like Python's `idle_add(self._start)`.
                    let _ = source.borrow_mut().add_idle(Box::new(move || {
                        if let Some(inner) = weak.upgrade() {
                            let attempt = inner.borrow_mut().start_after_permit_release();
                            if attempt == StartAttempt::Aborted {
                                // Issue #197: this waiter was woken by a
                                // release but could not start (empty queue,
                                // already running, paused, ...). Pass the turn
                                // on: without this, the release is swallowed
                                // and every other waiter stays asleep forever
                                // while the permit sits free (the tray then
                                // shows syncing with nothing running).
                                turn.release();
                            }
                        } else {
                            // Issue #372: the folder was removed while it
                            // waited. Nobody else can pass its turn on.
                            turn.claim_released_turn();
                            turn.release();
                        }
                    }));
                }));
                return StartAttempt::Waiting;
            }
        }
        self.running = true;
        self.cancel_recovery();
        // Issue #374: a fresh run starts with a clean engine-write registry, so
        // the paths the previous run wrote cannot hide a genuine edit made now.
        self.engine_writes.clear();
        let weak = self.self_ref.clone();
        // Issue #372: the permit belongs to the engine run, not to the
        // scheduler, which may be stopped or gone by the time the run ends.
        // This is the only release for a run: `stop` must not add another,
        // because a cancelled engine keeps working on the folder for a while.
        let permit = self.permit.clone();
        // Consume the one-time approval only now that the run is really about
        // to start: if this folder had to wait its turn behind another one,
        // the approval survives the wait instead of being spent up front
        // (issue #418).
        let approval = std::mem::take(&mut self.delete_approval);
        self.delete_bypass_once = false;
        self.runner.set_delete_approval(approval);
        self.runner.start(
            &reasons,
            Box::new(move |result| {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().finished(result);
                }
                if let Some(permit) = permit {
                    permit.release();
                }
            }),
        );
        StartAttempt::Ran
    }

    fn finished(&mut self, result: SyncResult) {
        if self.stopped {
            return;
        }
        let outcome = result.outcome;
        let deletions_attempted = result.deletions_attempted;
        // `conflicted` marks a run that ended with conflicted copies: the row
        // carries the "review the log" message and the sync stays parked until
        // the user addresses the conflict (issue #165), instead of re-running
        // in a loop.
        let (ran, _conflicted) = match outcome {
            SyncOutcome::Success => {
                self.keyring_locked = false;
                self.keyring_retry_count = 0;
                self.auth_required = false;
                self.server_unreachable = false;
                self.consecutive_failing_syncs = 0;
                self.ever_synced = true;
                self.last_outcome = None;
                self.server_failure = None;
                self.set_idle_state();
                (true, false)
            }
            SyncOutcome::Conflict => {
                self.keyring_locked = false;
                self.keyring_retry_count = 0;
                self.auth_required = false;
                self.server_unreachable = false;
                self.consecutive_failing_syncs = 0;
                self.ever_synced = true;
                self.last_outcome = Some(SyncOutcome::Conflict);
                self.server_failure = None;
                if !self.show_left_alone() {
                    self.state.set(
                        AppState::IdleOk,
                        t("Synchronized with conflicts — review the log"),
                    );
                }
                (true, true)
            }
            SyncOutcome::AuthFailed => {
                self.keyring_locked = false;
                // Issue #72: arm the credential gate so the periodic and
                // inotify triggers stop retrying a dead password.
                self.auth_required = true;
                self.consecutive_failing_syncs += 1;
                self.state
                    .set(AppState::AuthRequired, self.credentials_rejected());
                (false, false)
            }
            SyncOutcome::NoCredentials => {
                self.keyring_locked = false;
                // No stored credentials: park the folder like a rejection so
                // the triggers do not hammer the server (issue #95).
                self.auth_required = true;
                self.consecutive_failing_syncs += 1;
                self.state.set(
                    AppState::AuthRequired,
                    t("No saved credentials. Use Sign in again in Account settings."),
                );
                (false, false)
            }
            // Both wait for the keyring: `keyring_locked` drives the retries.
            SyncOutcome::KeyringLocked => {
                self.keyring_locked = true;
                self.consecutive_failing_syncs += 1;
                self.state.set(
                    AppState::KeyringLocked,
                    t("Password keyring is locked. Unlock it to synchronize."),
                );
                (false, false)
            }
            SyncOutcome::KeyringUnavailable => {
                self.keyring_locked = true;
                self.consecutive_failing_syncs += 1;
                let message = match &result.error {
                    Some(error) => {
                        t("Could not read the password keyring: {error}").replace("{error}", error)
                    }
                    None => t("No password keyring service. Install or start one to synchronize.")
                        .to_string(),
                };
                self.state.set(AppState::KeyringUnavailable, message);
                (false, false)
            }
            SyncOutcome::AnotherUser => {
                self.keyring_locked = false;
                self.auth_required = false;
                self.server_unreachable = false;
                self.consecutive_failing_syncs = 0;
                self.last_outcome = Some(SyncOutcome::AnotherUser);
                self.show_another_user();
                (false, false)
            }
            SyncOutcome::ConfiguredTwice => {
                self.configured_twice = true;
                self.keyring_locked = false;
                self.server_unreachable = false;
                self.state.set(
                    AppState::Error,
                    t("This local folder is configured twice. Remove one of them."),
                );
                (false, false)
            }
            SyncOutcome::Failed => {
                self.keyring_locked = false;
                self.consecutive_failing_syncs += 1;
                self.last_outcome = Some(SyncOutcome::Failed);
                self.server_failure = result.server_failure;
                if self.server_failure.is_some() {
                    // It answered, so it can be reached.
                    self.server_unreachable = false;
                }
                self.state
                    .set(AppState::Error, failure_message(self.server_failure));
                (true, false)
            }
            SyncOutcome::NetworkError => {
                // Issue #162/#179: the account server is unreachable (a
                // transport failure, or a 5xx confirmed by the health probe).
                // Mark this folder Offline with its own message so the account
                // no longer reads as Connected and stops spinning in a wait
                // loop; a periodic probe clears the gate once the server
                // answers again. This only applies to the failing
                // account/folder, never to other accounts.
                self.keyring_locked = false;
                self.server_unreachable = true;
                self.unavailable_cause = result.server_failure;
                self.consecutive_failing_syncs += 1;
                self.state.set(
                    AppState::Offline,
                    unavailable_message(self.unavailable_cause),
                );
                (false, false)
            }
            SyncOutcome::DeleteGuardBlocked => {
                // The engine's own deletion guard stopped the run. Offer the
                // same review the app guard would, so the user can approve the
                // deletion or restore from the server instead of a bare
                // failure (issue #418). The exact paths never reached the app,
                // so the approval is whole-run.
                self.keyring_locked = false;
                self.server_unreachable = false;
                self.set_delete_alert(DeleteAlert {
                    reason: "engine_guard".to_string(),
                    message: t(
                        "An unusual number of files would be deleted. Review them before continuing.",
                    )
                    .to_string(),
                    missing_paths: Vec::new(),
                    previous_count: 0,
                    current_count: 0,
                    can_approve_once: true,
                });
                (false, false)
            }
        };
        // A run that deletes a folder leaves what it keeps for one more run.
        // Nobody else would ask for it with push ready, and watcher events are
        // dropped while a run is in flight. A run that only skipped files ends
        // as failed and still gets one: the engine decides.
        if self.runner.take_another_sync_needed() {
            self.queue.add(Trigger::Retry);
        }
        // Fase 3: after a successful run the guard baseline is refreshed so
        // it reflects what the run just reconciled (Python: only for
        // `result.successful`, which covers conflicts too).
        // Issue #276: a run that mirrored server deletions and then failed
        // leaves a stale baseline, so the next run reports a mass local
        // deletion that never happened. The baseline may move after a failed
        // run that attempted any deletion: the guard keeps every missing file
        // the journal still lists, so a refused one is still counted.
        let reconciled = matches!(outcome, SyncOutcome::Success | SyncOutcome::Conflict);
        if self.delete_alert.is_none() {
            if let Some(guard) = &mut self.guard {
                if reconciled {
                    let _ = guard.record_current();
                } else if deletions_attempted > 0 {
                    let _ = guard.record_deletions();
                }
            }
        }
        if let Some(callback) = &self.on_completed {
            callback(&result);
        }
        self.running = false;
        // The run is over: clear the shared run-active flag BEFORE the
        // progress is cleared, so the forwarder stops repainting the label
        // from stale events drained after this point (issue #145).
        if let Some(flag) = &self.run_active {
            flag.set(false);
        }
        if ran {
            // Issue #374: a genuine local change queued while the run was in
            // flight stays queued (it is a `LocalInotify` that `local_change`
            // did not filter out as the engine's own write), so the folder
            // reconciles again once the cooldown ends. The engine's own
            // feedback never reaches the queue: it is ignored by path in
            // `local_change`, so there is nothing to discard here.
            self.state.set_progress(None);
            // Issue #373: a failed run queues a self-retry so a transient
            // failure (server hiccup, dropped connection) recovers without
            // waiting for the next external trigger. The retry is budgeted: a
            // permanent failure parks in the error state instead of rescanning
            // and notifying forever.
            if matches!(outcome, SyncOutcome::Failed) {
                if self.consecutive_failing_syncs <= FAILURE_RETRY_MAX {
                    self.queue.add(Trigger::Retry);
                } else if self.server_failure.is_some() {
                    self.schedule_recovery();
                }
            }
            let weak = self.self_ref.clone();
            self.debounce().begin_cooldown(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().cooldown_finished();
                }
            });
        } else {
            self.state.set_progress(None);
            // Issue #170: a keyring-locked outcome is often transient — the
            // Secret Service may not be up right after login. Rather than
            // waiting for the next external trigger (which may never come
            // within the session), schedule a capped backoff retry so the next
            // run re-reads the credentials and clears the flag once the
            // service is ready. The retry does not touch the visible
            // keyring-locked state.
            if matches!(
                outcome,
                SyncOutcome::KeyringLocked | SyncOutcome::KeyringUnavailable
            ) {
                self.queue.add(Trigger::Retry);
                self.schedule_keyring_retry();
            }
            // Issue #179: while the account server is unreachable, schedule a
            // periodic probe that re-checks it without waiting for the next
            // external trigger. Each probe runs the engine (which cuts on the
            // health probe if the server is still down, or reconciles once it
            // answers again); the first success clears the gate.
            if matches!(outcome, SyncOutcome::NetworkError) {
                self.queue.add(Trigger::Retry);
                self.schedule_server_probe();
            }
        }
    }

    fn cooldown_finished(&mut self) {
        if self.stopped {
            return;
        }
        // Re-read the real queue instead of the snapshot captured when the
        // run ended: a trigger arriving during the 4s cooldown was queued
        // (schedule_start aborts on in_cooldown) and must start now
        // (issue #127).
        if !self.queue.is_empty() && self.online && !self.paused() {
            let delay = self.failure_retry_delay();
            if delay == 0 {
                self.schedule_start();
            } else {
                // Issue #184: a folder that keeps failing backs off instead of
                // re-running on every trigger in a tight loop (this mirrors the
                // official client's delay tied to consecutiveFailingSyncs).
                self.schedule_after(delay);
            }
        } else if !self.paused() {
            self.set_idle_state();
        }
    }

    fn set_user_paused(&mut self, paused: bool) {
        self.user_paused = paused;
        if paused {
            self.state
                .set(AppState::PausedUser, t("Synchronization is paused"));
        } else {
            let should_reconcile =
                self.local_dirty || self.remote_pending || !self.queue.is_empty();
            self.local_dirty = false;
            self.remote_pending = false;
            if should_reconcile && !self.manual_only() {
                self.request(Trigger::Resume);
            } else {
                self.set_idle_state();
            }
        }
    }

    fn set_battery_paused(&mut self, paused: bool) {
        let was_paused = self.battery_paused;
        self.battery_paused = paused;
        if paused {
            let message = if self.running {
                t("Will pause after the current synchronization")
            } else {
                t("Paused on battery")
            };
            self.state.set(AppState::PausedBattery, message);
        } else if was_paused && !self.user_paused {
            let should_reconcile =
                self.local_dirty || self.remote_pending || !self.queue.is_empty();
            self.local_dirty = false;
            self.remote_pending = false;
            if should_reconcile && !self.manual_only() {
                self.request(Trigger::Resume);
            } else {
                self.set_idle_state();
            }
        } else if was_paused {
            self.set_idle_state();
        }
    }

    fn set_metered(&mut self, metered: bool) {
        let was = self.metered;
        self.metered = metered;
        if was && !metered && self.online {
            // Leaving a metered network re-enables queued work.
            if !self.queue.is_empty() || !self.manual_only() {
                self.request(Trigger::NetworkRestored);
            } else {
                self.set_idle_state();
            }
        }
    }

    /// Nothing else wakes the folder when the quiet hours end, so arm a timer
    /// for that moment. It is computed again on every call, which covers a
    /// changed window and the time the machine spent asleep.
    fn arm_quiet_timer(&mut self) {
        if let Some(id) = self.quiet_source.take() {
            self.source.borrow_mut().cancel(id);
        }
        if self.stopped || self.queue.is_empty() {
            return;
        }
        let Some((start, end)) = &self.quiet_hours else {
            return;
        };
        let Ok(now) = glib::DateTime::now_local() else {
            return;
        };
        let hhmm = format!("{:02}:{:02}", now.hour(), now.minute());
        if !time_in_window(&hhmm, start, end) {
            return;
        }
        let Some(delay) = until_hhmm(&hhmm, now.second() as u64, end) else {
            return;
        };
        let weak = self.self_ref.clone();
        let id = self.source.borrow_mut().add_timeout(
            delay,
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    let mut inner = inner.borrow_mut();
                    inner.quiet_source = None;
                    if !inner.queue.is_empty() {
                        inner.request(Trigger::Retry);
                    }
                }
            }),
        );
        self.quiet_source = Some(id);
    }

    /// What a folder says once the server rejects its credentials. An
    /// OpenCloud App Token always expires, so that is named too.
    fn credentials_rejected(&self) -> String {
        let message = t("Credentials rejected. Sign in again in Account settings.");
        match self.provider {
            Provider::OpenCloud => format!("{message} {}", t("The App Token may have expired.")),
            Provider::Nextcloud => message.to_string(),
        }
    }

    /// Change an environment setting, then run the work it was holding back.
    fn update_gate(&mut self, change: impl FnOnce(&mut Self)) {
        let before = self.environment_gate(false);
        change(self);
        let Some((_, shown)) = before else {
            return;
        };
        match self.environment_gate(false) {
            None if self.online && !self.queue.is_empty() => {
                self.request(Trigger::NetworkRestored);
            }
            // Still held for another reason. A pause or a review on screen
            // does not show the old one and is left alone.
            Some((_, message)) if self.state.snapshot().message == shown => {
                self.state.set(AppState::Offline, message);
            }
            _ => {}
        }
    }

    /// Combined gate for metered connections, Wi-Fi restrictions and quiet
    /// hours (issues #40, #41, #45). Returns the paused-state message when
    /// the run must not start, mirroring the offline gate.
    fn environment_gate(&self, manual: bool) -> Option<(&'static str, String)> {
        if manual {
            return None;
        }
        if self.metered && self.skip_metered {
            return Some((
                "metered",
                t("Waiting for an unmetered network connection").to_owned(),
            ));
        }
        if !self.allowed_ssids.is_empty() {
            let allowed = self
                .active_ssid
                .as_ref()
                .map(|ssid| self.allowed_ssids.iter().any(|entry| entry == ssid))
                .unwrap_or(false);
            if !allowed {
                return Some(("ssid", t("Waiting for an allowed Wi-Fi network").to_owned()));
            }
        }
        if let Some((start, end)) = &self.quiet_hours {
            if let Some(now) = local_hhmm() {
                if time_in_window(&now, start, end) {
                    return Some((
                        "quiet",
                        t("Quiet hours: synchronization is suspended").to_owned(),
                    ));
                }
            }
        }
        None
    }

    fn set_online(&mut self, online: bool) {
        let was_online = self.online;
        self.online = online;
        if !online {
            self.state
                .set(AppState::Offline, t("Waiting for a network connection"));
        } else if !was_online {
            // Issue #207: the recovery probe is a one-shot timer; if it fired
            // while the machine was offline, `start` aborted on !online and
            // the timer died. Re-arm it now so the folder recovers by itself
            // once the network is back, instead of sitting queued behind the
            // server_unreachable gate until a manual sync. The probe guard
            // (start_source) makes the re-arm a no-op if one is still pending.
            if self.server_unreachable {
                self.queue.add(Trigger::Retry);
                self.schedule_server_probe();
            }
            if !self.queue.is_empty() || !self.manual_only() {
                self.request(Trigger::NetworkRestored);
            } else {
                self.set_idle_state();
            }
            // Issue #444: the request only queues while a run is in progress
            // or a retry is waiting, and then nothing replaces "Offline".
            if self.running {
                self.show_running_state();
            } else if self.state.snapshot().message == t("Waiting for a network connection") {
                self.set_idle_state();
            }
        }
    }

    /// The state of a folder whose run is in progress. A pause or a review on
    /// top of it stays visible: the run ends, but no other follows.
    fn show_running_state(&mut self) {
        if self.delete_alert.is_some() || self.user_paused {
            self.set_idle_state();
        } else if self.battery_paused {
            self.state.set(
                AppState::PausedBattery,
                t("Will pause after the current synchronization"),
            );
        } else {
            self.state.set(AppState::Syncing, t("Synchronizing files…"));
        }
    }

    fn set_idle_state(&mut self) {
        if self.delete_alert.is_some() {
            self.show_delete_alert();
        } else if self.user_paused {
            self.state
                .set(AppState::PausedUser, t("Synchronization is paused"));
        } else if self.battery_paused {
            self.state
                .set(AppState::PausedBattery, t("Paused on battery"));
        } else if !self.online {
            self.state
                .set(AppState::Offline, t("Waiting for a network connection"));
        } else if self.auth_required {
            self.state
                .set(AppState::AuthRequired, self.credentials_rejected());
        } else if self.last_outcome == Some(SyncOutcome::AnotherUser) {
            self.show_another_user();
        } else if self.show_left_alone() {
            // Issue #506: part of the folder has no copy on the server now.
        } else if self.manual_only() {
            self.state.set(
                AppState::IdleManualOnly,
                t("Automatic synchronization is off"),
            );
        } else if self.last_outcome == Some(SyncOutcome::Failed) {
            // Issue #373: the last run failed; keep the error visible instead
            // of painting the folder green (or "not synchronized yet") when
            // the cooldown ends with an empty queue.
            self.state
                .set(AppState::Error, failure_message(self.server_failure));
        } else if self.last_outcome == Some(SyncOutcome::Conflict) {
            self.state.set(
                AppState::IdleOk,
                t("Synchronized with conflicts — review the log"),
            );
        } else if !self.ever_synced {
            self.state
                .set(AppState::IdleNotSynced, t("Not synchronized yet"));
        } else {
            self.state.set(AppState::IdleOk, t("Synchronized"));
        }
    }

    /// Name the folders that are left alone, unless the last run failed.
    fn show_left_alone(&mut self) -> bool {
        let folders = self.runner.folders_left_alone();
        if folders.is_empty() || self.last_outcome == Some(SyncOutcome::Failed) {
            return false;
        }
        let message = crate::nextcloud::native_runner::left_alone_message(&folders);
        self.state.set(AppState::Error, message);
        true
    }

    fn show_another_user(&mut self) {
        self.state.set(
                AppState::AnotherUser,
                t("This user name now belongs to another user of the server. Nothing was synchronized. Sign in again as the previous user, or remove the account and add it again, with another local folder if it is another person."),
            );
    }

    fn notify_delete_review(&self, raised: bool, alert: Option<&DeleteAlert>) {
        if let Some(cb) = &self.delete_review_cb {
            cb(raised, alert.cloned());
        }
    }

    fn set_delete_alert(&mut self, alert: DeleteAlert) {
        self.state
            .set(AppState::DeleteReview, alert.message.clone());
        self.delete_alert = Some(alert.clone());
        self.notify_delete_review(true, Some(&alert));
    }

    fn show_delete_alert(&self) {
        let Some(alert) = &self.delete_alert else {
            return;
        };
        if self.restoring {
            self.state.set(
                AppState::SyncQueued,
                t("Restoring files from their local copies…"),
            );
        } else {
            self.state
                .set(AppState::DeleteReview, alert.message.clone());
        }
    }

    fn approve_delete_once(&mut self) {
        if self.restoring {
            return;
        }
        let Some(alert) = &self.delete_alert else {
            return;
        };
        if !alert.can_approve_once {
            return;
        }
        // The app guard knows the exact paths that went missing; excusing only
        // those keeps later deletions guarded. When the engine itself stopped
        // the run the paths never reached the app, so the whole run is excused.
        self.delete_approval = if alert.reason == "engine_guard" {
            DeleteApproval::All
        } else {
            DeleteApproval::Paths(alert.missing_paths.clone())
        };
        self.delete_alert = None;
        self.delete_bypass_once = true;
        self.notify_delete_review(false, None);
        self.request(Trigger::Manual);
    }

    /// Issue #72: lift the credential gate after the user re-entered the
    /// password, then reconcile manually to verify the new credentials.
    fn credentials_renewed(&mut self) {
        if self.stopped {
            return;
        }
        self.auth_required = false;
        self.request(Trigger::Manual);
    }

    fn restore_from_server(&mut self) {
        if self.restoring || self.delete_alert.is_none() {
            return;
        }
        // The engine has to forget the missing files before anything runs, or
        // the next run deletes them on the server instead of downloading them.
        // If it could not, the folder stays blocked (#370).
        if let Some(guard) = &mut self.guard {
            if let Err(error) = guard.restore_from_server() {
                self.restore_failed(error);
                return;
            }
        }
        self.delete_alert = None;
        self.delete_bypass_once = false;
        self.delete_approval = DeleteApproval::None;
        self.notify_delete_review(false, None);
        self.request(Trigger::Manual);
    }

    fn forget_before_restoring(&mut self, paths: &[std::path::PathBuf]) -> bool {
        if self.delete_alert.is_none() {
            return false;
        }
        if let Some(guard) = &mut self.guard {
            if let Err(error) = guard.forget(paths) {
                self.restore_failed(error);
                return false;
            }
        }
        true
    }

    fn restore_failed(&self, error: native_engine::Error) {
        eprintln!("rescan from the server: {error}");
        let message = match error {
            native_engine::Error::NotFound(_) => t(
                "The local folder does not exist. Check that its disk is mounted and try again.",
            ),
            // The journal is in use, or damaged and being repaired (#467).
            native_engine::Error::Db(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(
                        rusqlite::ErrorCode::DatabaseBusy
                            | rusqlite::ErrorCode::DatabaseLocked
                            | rusqlite::ErrorCode::DatabaseCorrupt
                    )
                ) =>
            {
                t("The missing files could not be restored. Nothing was changed. Try again in a moment.")
            }
            _ => t("The missing files could not be restored. Nothing was changed."),
        };
        self.state.set(AppState::DeleteReview, message);
    }

    fn clear_delete_alert(&mut self) {
        if self.restoring {
            self.clear_requested = true;
            return;
        }
        if self.delete_alert.is_none() {
            return;
        }
        self.delete_alert = None;
        self.delete_bypass_once = false;
        self.delete_approval = DeleteApproval::None;
        self.notify_delete_review(false, None);
        self.state
            .set(AppState::IdleNotSynced, t("Not synchronized yet"));
        self.request(Trigger::Manual);
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.cancel_recovery();
        self.debounce().stop();
        if let Some(id) = self.start_source.take() {
            self.source.borrow_mut().cancel(id);
        }
        if let Some(id) = self.quiet_source.take() {
            self.source.borrow_mut().cancel(id);
        }
        self.queue.clear();
        self.local_dirty = false;
        self.remote_pending = false;
        self.delete_approval = DeleteApproval::None;
        if self.delete_alert.is_some() {
            self.delete_alert = None;
            self.notify_delete_review(false, None);
        }
        if self.running {
            self.runner.cancel();
        }
        self.running = false;
    }
}

/// Periodic interval timers that emit `LocalInterval`/`RemoteInterval`.
///
/// Mirrors `core/timers.py`: arming is driven by the same settings switches
/// and the period is `max(1, minutes) * 60` seconds.
pub struct SyncTimers {
    request: Rc<dyn Fn(Trigger)>,
    source: Rc<RefCell<dyn TimeoutSource>>,
    local_source: Option<u64>,
    remote_source: Option<u64>,
}

impl SyncTimers {
    pub fn new(
        request: impl Fn(Trigger) + 'static,
        source: Rc<RefCell<dyn TimeoutSource>>,
    ) -> Self {
        Self {
            request: Rc::new(request),
            source,
            local_source: None,
            remote_source: None,
        }
    }

    /// (Re)arm the interval timers from the trigger settings.
    pub fn configure(&mut self, settings: &TriggerSettings) {
        self.stop();
        if settings.local_interval_enabled {
            let seconds = settings.local_interval_minutes.max(1) * 60;
            let request = Rc::clone(&self.request);
            let id = self.source.borrow_mut().add_repeating(
                Duration::from_secs(seconds as u64),
                Box::new(move || request(Trigger::LocalInterval)),
            );
            self.local_source = Some(id);
        }
        if settings.remote_interval_enabled {
            let seconds = settings.remote_interval_minutes.max(1) * 60;
            let request = Rc::clone(&self.request);
            let id = self.source.borrow_mut().add_repeating(
                Duration::from_secs(seconds as u64),
                Box::new(move || request(Trigger::RemoteInterval)),
            );
            self.remote_source = Some(id);
        }
    }

    /// Cancel both interval timers.
    pub fn stop(&mut self) {
        if let Some(id) = self.local_source.take() {
            self.source.borrow_mut().cancel(id);
        }
        if let Some(id) = self.remote_source.take() {
            self.source.borrow_mut().cancel(id);
        }
    }

    /// Timer id of the armed local interval, if any.
    pub fn local_interval(&self) -> Option<u64> {
        self.local_source
    }

    /// Timer id of the armed remote interval, if any.
    pub fn remote_interval(&self) -> Option<u64> {
        self.remote_source
    }
}

impl From<&SyncConfig> for TriggerSettings {
    fn from(sync: &SyncConfig) -> Self {
        TriggerSettings {
            local_inotify_enabled: sync.local_inotify_enabled,
            local_interval_enabled: sync.local_interval_enabled,
            local_interval_minutes: sync.local_interval_minutes,
            remote_push_enabled: sync.remote_push_enabled,
            remote_interval_enabled: sync.remote_interval_enabled,
            remote_interval_minutes: sync.remote_interval_minutes,
        }
    }
}

/// Current local time formatted as `HH:MM`, or `None` outside the
/// representable range.
fn local_hhmm() -> Option<String> {
    let now = glib::DateTime::now_local().ok()?;
    Some(format!("{:02}:{:02}", now.hour(), now.minute()))
}

/// Whether `now` (`HH:MM`) falls inside the `[start, end)` window, which may
/// cross midnight (`22:00` to `06:30`). Inclusive start, exclusive end.
fn time_in_window(now: &str, start: &str, end: &str) -> bool {
    let Some(now) = parse_hhmm(now) else {
        return false;
    };
    let Some(start) = parse_hhmm(start) else {
        return false;
    };
    let Some(end) = parse_hhmm(end) else {
        return false;
    };
    if start <= end {
        now >= start && now < end
    } else {
        // Window crossing midnight: [22:00, 24:00) or [00:00, 06:30).
        now >= start || now < end
    }
}

/// Time left from `now` (`HH:MM` plus `second`) to the next `end`, one second
/// late so the timer does not fire inside the window.
fn until_hhmm(now: &str, second: u64, end: &str) -> Option<Duration> {
    let now = u64::from(parse_hhmm(now)?);
    let end = u64::from(parse_hhmm(end)?);
    let minutes = (end + 24 * 60 - now) % (24 * 60);
    Some(Duration::from_secs(
        (minutes * 60 + 1).saturating_sub(second),
    ))
}

/// `"HH:MM"` to minutes since midnight.
fn parse_hhmm(value: &str) -> Option<u32> {
    let (hours, minutes) = value.trim().split_once(':')?;
    let hours: u32 = hours.parse().ok()?;
    let minutes: u32 = minutes.parse().ok()?;
    if hours < 24 && minutes < 60 {
        Some(hours * 60 + minutes)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::debounce::{fire_timer, FakeTimeoutSource};

    #[derive(Clone, Default)]
    struct FakeRunner(Rc<RefCell<FakeRunnerState>>);

    #[derive(Default)]
    struct FakeRunnerState {
        start_calls: usize,
        reasons: Vec<Vec<Trigger>>,
        pending: Option<Box<dyn FnOnce(SyncResult)>>,
        cancelled: bool,
        another_sync_needed: bool,
        left_alone: Vec<String>,
        approvals: Vec<DeleteApproval>,
    }

    impl SyncRunner for FakeRunner {
        fn start(&mut self, reasons: &[Trigger], on_finished: Box<dyn FnOnce(SyncResult)>) {
            let mut state = self.0.borrow_mut();
            state.start_calls += 1;
            state.reasons.push(reasons.to_vec());
            state.pending = Some(on_finished);
        }

        fn set_delete_approval(&mut self, approval: DeleteApproval) {
            self.0.borrow_mut().approvals.push(approval);
        }

        fn take_another_sync_needed(&mut self) -> bool {
            std::mem::take(&mut self.0.borrow_mut().another_sync_needed)
        }

        fn folders_left_alone(&self) -> Vec<String> {
            self.0.borrow().left_alone.clone()
        }

        fn cancel(&mut self) {
            self.0.borrow_mut().cancelled = true;
        }
    }

    fn auto_settings() -> TriggerSettings {
        TriggerSettings {
            local_inotify_enabled: true,
            remote_push_enabled: true,
            ..TriggerSettings::default()
        }
    }

    fn fake_source() -> Rc<RefCell<FakeTimeoutSource>> {
        Rc::new(RefCell::new(FakeTimeoutSource::default()))
    }

    fn make_scheduler_with(
        permit: Option<SyncPermit>,
        settings: TriggerSettings,
    ) -> (Scheduler, Rc<RefCell<FakeTimeoutSource>>, FakeRunner) {
        // Pin English so the translated state messages are deterministic
        // regardless of the ambient locale (LANG=es_ES on the dev machine).
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let source = fake_source();
        let source_dyn: Rc<RefCell<dyn TimeoutSource>> = source.clone();
        let runner = FakeRunner::default();
        let scheduler = Scheduler::new(
            StateController::new(AppState::IdleOk),
            settings,
            Box::new(runner.clone()),
            source_dyn,
            permit,
            None,
        );
        (scheduler, source, runner)
    }

    fn make_scheduler(
        permit: Option<SyncPermit>,
    ) -> (Scheduler, Rc<RefCell<FakeTimeoutSource>>, FakeRunner) {
        make_scheduler_with(permit, auto_settings())
    }

    fn run_idle(source: &Rc<RefCell<FakeTimeoutSource>>) {
        let id = source.borrow().only_id();
        fire_timer(source, id);
    }

    fn finish(runner: &FakeRunner, outcome: SyncOutcome) {
        let callback = runner.0.borrow_mut().pending.take().unwrap();
        callback(SyncResult {
            outcome,
            deletions_attempted: 0,
            error: None,
            server_failure: None,
        });
    }

    /// Completes the pending run with a server error (issue #478).
    fn finish_with_server_failure(runner: &FakeRunner, status: u16, saving: bool) {
        let callback = runner.0.borrow_mut().pending.take().unwrap();
        callback(SyncResult {
            outcome: SyncOutcome::Failed,
            server_failure: Some(ServerFailure { status, saving }),
            ..SyncResult::default()
        });
    }

    /// Fail with HTTP 500 until the fast retries are spent. Only the slow
    /// retry is left armed.
    fn exhaust_with_server_failures(
        scheduler: &Scheduler,
        source: &Rc<RefCell<FakeTimeoutSource>>,
        runner: &FakeRunner,
    ) {
        scheduler.request(Trigger::Manual);
        run_idle(source);
        for _ in 0..FAILURE_RETRY_MAX {
            finish_with_server_failure(runner, 500, true);
            run_idle(source); // cooldown
            run_idle(source); // fast retry
        }
        finish_with_server_failure(runner, 500, true);
        end_cooldown(source);
    }

    fn armed_delays(source: &Rc<RefCell<FakeTimeoutSource>>) -> Vec<Duration> {
        let source = source.borrow();
        let delays = source.ids().into_iter().filter_map(|id| source.delay(id));
        delays.collect()
    }

    fn end_cooldown(source: &Rc<RefCell<FakeTimeoutSource>>) {
        let id = source.borrow().ids().into_iter().max().unwrap();
        fire_timer(source, id);
    }

    /// Completes the pending run with a deletion count, covering a run that
    /// failed after applying local deletions (issue #276).
    fn finish_after_deleting(runner: &FakeRunner, outcome: SyncOutcome, deletions_attempted: u64) {
        let callback = runner.0.borrow_mut().pending.take().unwrap();
        callback(SyncResult {
            outcome,
            deletions_attempted,
            error: None,
            server_failure: None,
        });
    }

    /// Completes the pending run with an engine error text (issue #373).
    fn finish_with_error(runner: &FakeRunner, outcome: SyncOutcome, error: &str) {
        let callback = runner.0.borrow_mut().pending.take().unwrap();
        callback(SyncResult {
            outcome,
            deletions_attempted: 0,
            error: Some(error.to_owned()),
            server_failure: None,
        });
    }

    /// Issue #506: the folder does not look synchronized while part of it is not,
    /// also with automatic synchronization off.
    #[test]
    fn a_folder_left_alone_shows_until_it_goes_on() {
        for settings in [auto_settings(), TriggerSettings::default()] {
            let (scheduler, source, runner) = make_scheduler_with(None, settings);
            let run = |outcome, left_alone: &[&str]| {
                scheduler.request(Trigger::Manual);
                run_idle(&source);
                runner.0.borrow_mut().left_alone =
                    left_alone.iter().map(|f| f.to_string()).collect();
                finish(&runner, outcome);
                let ended = scheduler.state().snapshot();
                run_idle(&source); // cooldown
                let rest = scheduler.state().snapshot();
                assert_eq!(
                    ended.message.contains("old disk"),
                    rest.message.contains("old disk")
                );
                rest
            };
            for outcome in [SyncOutcome::Success, SyncOutcome::Conflict] {
                let held = run(outcome, &["docs/old disk"]);
                assert_eq!(held.state, AppState::Error);
                assert!(
                    held.message.ends_with("as it was: docs/old disk"),
                    "{held:?}"
                );
            }
            run(SyncOutcome::Failed, &["docs/old disk"]);
            scheduler.inner.borrow_mut().set_idle_state();
            let failed = scheduler.state().snapshot();
            assert!(
                !failed.message.contains("old disk"),
                "the failure comes first"
            );
            assert_ne!(run(SyncOutcome::Success, &[]).state, AppState::Error);
        }
    }

    #[test]
    fn work_left_by_a_run_starts_one_more_with_push_ready() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_remote_push_ready(true);
        scheduler.request(Trigger::RemotePush);
        run_idle(&source);

        runner.0.borrow_mut().another_sync_needed = true;
        finish(&runner, SyncOutcome::Success);
        assert_eq!(runner.0.borrow().start_calls, 1, "waits for the cooldown");
        run_idle(&source); // cooldown
        run_idle(&source); // start

        assert_eq!(runner.0.borrow().start_calls, 2);
        assert_eq!(runner.0.borrow().reasons[1], vec![Trigger::Retry]);

        finish(&runner, SyncOutcome::Success);
        run_idle(&source); // cooldown
        assert_eq!(source.borrow().pending(), 0);
        assert_eq!(runner.0.borrow().start_calls, 2);
    }

    #[test]
    fn work_left_by_a_failed_run_starts_one_more() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);

        runner.0.borrow_mut().another_sync_needed = true;
        finish(&runner, SyncOutcome::Failed);
        run_idle(&source); // cooldown
        run_idle(&source); // start (the extra pass)

        assert_eq!(runner.0.borrow().start_calls, 2);
        // The extra pass fails again with no further work left: the work-left
        // mechanism does not loop, and the failure self-retry (issue #373) is
        // queued instead of a third immediate run.
        finish(&runner, SyncOutcome::Failed);
        run_idle(&source); // cooldown -> schedules the failure self-retry
        assert_eq!(source.borrow().pending(), 1, "the self-retry is armed");
        assert_eq!(
            runner.0.borrow().start_calls,
            2,
            "the self-retry has not run"
        );
    }

    #[test]
    fn preparation_coalesces_new_triggers() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        assert_eq!(source.borrow().pending(), 1);
        scheduler.request(Trigger::RemoteInterval);
        assert_eq!(source.borrow().pending(), 1);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        // A write by the engine itself during the run is ignored by path
        // (issue #181/#374): it must not coalesce into a follow-up run.
        scheduler.note_engine_write(std::path::PathBuf::from("/f/state.db"));
        scheduler.local_change(std::path::PathBuf::from("/f/state.db"));
        assert_eq!(runner.0.borrow().start_calls, 1);
        assert_eq!(scheduler.queue_len(), 0);
        // The run finishes; self-generated feedback leaves the queue empty.
        finish(&runner, SyncOutcome::Success);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
        assert_eq!(scheduler.queue_len(), 0);
    }

    /// Issue #165: a run that ends with conflicted copies must not re-queue
    /// the engine's own feedback in a loop. The queue is left empty (only the
    /// interval/remote triggers will retry later) and the folder stays in the
    /// 'review the log' state until the user addresses the conflict.
    #[test]
    fn conflicted_run_does_not_requeue_local_feedback() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        // The engine writes while it runs, exactly like the success case; its
        // own feedback is ignored by path (issue #374).
        scheduler.note_engine_write(std::path::PathBuf::from("/f/a.txt"));
        scheduler.local_change(std::path::PathBuf::from("/f/a.txt"));
        finish(&runner, SyncOutcome::Conflict);
        assert_eq!(
            scheduler.state().snapshot().state,
            AppState::IdleOk,
            "the folder stays IdleOk with the conflict message"
        );
        assert_eq!(
            scheduler.state().snapshot().message,
            "Synchronized with conflicts — review the log"
        );
        // The engine's own feedback is not re-enqueued, so the folder does not
        // bounce back into a sync loop.
        assert_eq!(
            scheduler.queue_len(),
            0,
            "no engine feedback re-queued on conflict"
        );
    }

    /// Issue #181: the heavy-folder bounce. The engine writes its sync
    /// journal and materializes downloads inside the watched folder, so every
    /// run emits local feedback that arrives while the run is in flight and,
    /// asynchronously, during the 4s cooldown. Before the fix the feedback was
    /// re-queued as a follow-up and the delayed cooldown events kept the queue
    /// non-empty, so `cooldown_finished` started another run immediately (a
    /// folder ran back-to-back, 8 engine runs in 27s in the field). With only
    /// self-generated feedback the folder must NOT re-run: it stays parked
    /// until a genuine trigger (a real local edit after the cooldown, a
    /// remote push, an interval) arrives.
    #[test]
    fn finished_folder_with_only_self_generated_feedback_is_not_requeued() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        // The engine writes inside the watched folder while it runs.
        scheduler.note_engine_write(std::path::PathBuf::from("/f/a.txt"));
        scheduler.local_change(std::path::PathBuf::from("/f/a.txt"));
        // The run ends cleanly; more engine feedback lands during the 4s
        // cooldown.
        finish(&runner, SyncOutcome::Success);
        scheduler.note_engine_write(std::path::PathBuf::from("/f/b.txt"));
        scheduler.local_change(std::path::PathBuf::from("/f/b.txt"));
        // Both bursts are self-generated feedback: the queue must stay empty.
        assert_eq!(
            scheduler.queue_len(),
            0,
            "self-generated feedback must not re-queue the folder"
        );
        // Fire the cooldown; with an empty queue the folder parks idle
        // instead of starting another run.
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        // A genuine change arriving after the cooldown still reconciles.
        scheduler.local_change(std::path::PathBuf::from("/f/c.txt"));
        run_idle(&source); // debounce elapsed -> ready -> idle armed
        run_idle(&source); // idle -> start
        assert_eq!(runner.0.borrow().start_calls, 2);
    }

    /// Issue #181: engine feedback that lands during the post-run cooldown
    /// must not re-queue the folder either; only feedback arriving after the
    /// cooldown counts as a real local change.
    #[test]
    fn local_feedback_during_cooldown_is_not_requeued() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        // The run ended with an empty queue; the engine's delayed writes land
        // during the 4s cooldown and are ignored by path.
        assert_eq!(scheduler.queue_len(), 0);
        scheduler.note_engine_write(std::path::PathBuf::from("/f/a.txt"));
        scheduler.local_change(std::path::PathBuf::from("/f/a.txt"));
        assert_eq!(
            scheduler.queue_len(),
            0,
            "cooldown feedback must not re-queue the folder"
        );
        run_idle(&source); // cooldown elapses -> idle
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    /// Issue #181: a conflicted heavy folder stays parked (issue #165) and
    /// does not re-run back-to-back even when the engine keeps writing
    /// feedback inside its tree. This is the field case that ran 6 times
    /// consecutively: the conflict suppression only cleared the mid-run
    /// feedback, but the delayed cooldown events re-armed the queue.
    #[test]
    fn conflicted_folder_does_not_rerun_on_its_own_feedback() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        // Mid-run engine feedback, like the success case.
        scheduler.note_engine_write(std::path::PathBuf::from("/f/a.txt"));
        scheduler.local_change(std::path::PathBuf::from("/f/a.txt"));
        finish(&runner, SyncOutcome::Conflict);
        // Delayed feedback landing during the cooldown.
        scheduler.note_engine_write(std::path::PathBuf::from("/f/b.txt"));
        scheduler.local_change(std::path::PathBuf::from("/f/b.txt"));
        assert_eq!(
            scheduler.queue_len(),
            0,
            "conflicted folder must not re-queue itself"
        );
        run_idle(&source); // cooldown elapses -> idle
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    /// Issue #374: a user edit made while the engine is running must not be
    /// lost. The watcher reports it on a path the engine did not write, so it
    /// is queued and reconciles once the run and its cooldown end. With push
    /// ready no periodic interval follows, so without this fix the change is
    /// only picked up by the next accidental trigger.
    #[test]
    fn a_foreign_change_during_a_run_is_not_lost() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_remote_push_ready(true);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        // A user saves `informe.odt` while the folder downloads a large batch.
        scheduler.local_change(std::path::PathBuf::from("/f/informe.odt"));
        assert_eq!(scheduler.queue_len(), 1, "the foreign change is queued");
        finish(&runner, SyncOutcome::Success);
        run_idle(&source); // cooldown -> schedules the queued change
        run_idle(&source); // idle -> start the second pass
        assert_eq!(
            runner.0.borrow().start_calls,
            2,
            "the change is uploaded by a second pass"
        );
    }

    /// Issue #374: the engine's own writes (a download materialized, a server
    /// deletion applied) must not re-queue the folder, or a heavy folder runs
    /// back-to-back forever (issue #181). Only paths the engine recorded are
    /// ignored while the run is in flight; a genuine edit to the same path
    /// after the cooldown still reconciles.
    #[test]
    fn the_engines_own_writes_are_not_requeued() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        scheduler.note_engine_write(std::path::PathBuf::from("/f/a.txt"));
        scheduler.local_change(std::path::PathBuf::from("/f/a.txt"));
        finish(&runner, SyncOutcome::Success);
        run_idle(&source); // cooldown -> idle (the queue is empty)
        assert_eq!(runner.0.borrow().start_calls, 1, "no follow-up run");
        // A genuine edit to the same path, once the folder is idle, reconciles.
        scheduler.local_change(std::path::PathBuf::from("/f/a.txt"));
        run_idle(&source); // debounce elapsed -> ready -> idle armed
        run_idle(&source); // idle -> start
        assert_eq!(runner.0.borrow().start_calls, 2);
    }

    /// Issue #374: a file written every second (a log, a recording, a
    /// database) used to restart the 2 s debounce forever, so the folder never
    /// synced and other saved files never uploaded. The cap stops extending the
    /// window, so 60 notices collapse into one run instead of zero.
    #[test]
    fn repeated_local_changes_collapse_into_one_run_at_the_cap() {
        let (scheduler, source, runner) = make_scheduler(None);
        for _ in 0..60 {
            source
                .borrow_mut()
                .advance(std::time::Duration::from_secs(1));
            scheduler.local_change(std::path::PathBuf::from("/f/log.txt"));
        }
        // The cap is reached and the debounce stopped resetting. Firing the
        // pending debounce timer starts exactly one reconciliation.
        let debounce_id = source.borrow().only_id();
        fire_timer(&source, debounce_id); // debounce -> ready -> idle armed
        let start_id = source.borrow().only_id();
        fire_timer(&source, start_id); // idle -> start
        assert_eq!(
            runner.0.borrow().start_calls,
            1,
            "60 notices collapse into one run at the cap"
        );
    }

    #[test]
    fn stop_removes_pending_sources_and_cancels_process() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        assert_eq!(source.borrow().pending(), 1);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        assert!(scheduler.is_running());
        scheduler.stop();
        assert!(runner.0.borrow().cancelled);
        assert_eq!(source.borrow().pending(), 0);
        assert_eq!(scheduler.queue_len(), 0);
        assert!(!scheduler.is_running());
    }

    #[test]
    fn locked_keyring_retries_on_the_next_automatic_trigger() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        finish(&runner, SyncOutcome::KeyringLocked);
        assert!(scheduler.keyring_locked());
        assert_eq!(scheduler.state().snapshot().state, AppState::KeyringLocked);

        // An automatic trigger queues up (the keyring retry is already
        // pending from the locked outcome), so it does not start a second,
        // parallel run; the existing retry still re-enters the engine and
        // recovers once the service is ready.
        scheduler.request(Trigger::LocalInotify);
        // The keyring retry (queued from the locked outcome) plus this trigger.
        assert_eq!(scheduler.queue_len(), 2);
        let retry_id = source.borrow().only_id();
        fire_timer(&source, retry_id);
        assert_eq!(runner.0.borrow().start_calls, 2);
        finish(&runner, SyncOutcome::Success);
        assert!(!scheduler.keyring_locked());
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #494: an unexpected keyring error is not reported as a missing
    /// service, and is retried like one.
    #[test]
    fn an_unknown_keyring_error_is_named_and_retried() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        let on_finished = runner.0.borrow_mut().pending.take().unwrap();
        on_finished(SyncResult {
            outcome: SyncOutcome::KeyringUnavailable,
            error: Some("bus <closed>".to_string()),
            ..Default::default()
        });
        let snapshot = scheduler.state().snapshot();
        assert_eq!(snapshot.state, AppState::KeyringUnavailable);
        assert_eq!(
            snapshot.message,
            "Could not read the password keyring: bus <closed>"
        );
        assert!(scheduler.keyring_locked());
        assert!(scheduler.queue_contains(Trigger::Retry));
    }

    /// Issue #397: a missing keyring service has its own state and message,
    /// and is retried until it answers.
    #[test]
    fn a_missing_keyring_service_is_named_and_retried() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        finish(&runner, SyncOutcome::KeyringUnavailable);
        let snapshot = scheduler.state().snapshot();
        assert_eq!(snapshot.state, AppState::KeyringUnavailable);
        assert!(snapshot.message.contains("keyring service"));

        let retry_id = source.borrow().only_id();
        fire_timer(&source, retry_id);
        assert_eq!(runner.0.borrow().start_calls, 2);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #170: a keyring-locked outcome schedules its own backoff retry,
    /// so the folder recovers as soon as the Secret Service is ready even if
    /// no external trigger arrives later in the session.
    #[test]
    fn keyring_locked_schedules_its_own_retry() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        finish(&runner, SyncOutcome::KeyringLocked);
        assert!(scheduler.keyring_locked());
        assert_eq!(scheduler.state().snapshot().state, AppState::KeyringLocked);

        // A backoff retry is already pending without any new external trigger:
        // firing it re-enters the engine (the visible state stays keyring
        // locked while it re-attempts).
        assert_eq!(source.borrow().pending(), 1);
        let retry_id = source.borrow().only_id();
        fire_timer(&source, retry_id);
        assert_eq!(runner.0.borrow().start_calls, 2);
        finish(&runner, SyncOutcome::Success);
        assert!(!scheduler.keyring_locked());
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #170: the fast keyring retry has a capped budget, so a genuinely
    /// locked collection does not retry back-to-back forever. Issue #214:
    /// once the budget is exhausted the folder falls back to a slow periodic
    /// watch instead of parking until a restart.
    #[test]
    fn keyring_retry_budget_is_capped_and_falls_back_to_a_watch() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        // Burn the whole fast retry budget with back-to-back locked outcomes.
        for _ in 0..KEYRING_RETRY_MAX {
            finish(&runner, SyncOutcome::KeyringLocked);
            let retry_id = source.borrow().only_id();
            fire_timer(&source, retry_id);
        }
        assert_eq!(
            runner.0.borrow().start_calls,
            1 + KEYRING_RETRY_MAX as usize
        );
        // The next locked outcome exhausts the budget: no further fast retry,
        // but a slow watch keeps re-checking the keyring.
        finish(&runner, SyncOutcome::KeyringLocked);
        assert!(scheduler.keyring_locked());
        assert_eq!(
            source.borrow().pending(),
            1,
            "a keyring watch must keep re-checking after the retry budget"
        );
    }

    /// Issue #214: after the fast retry budget is exhausted, the slow keyring
    /// watch keeps re-entering the engine on its own, so the folder recovers
    /// without restarting the app as soon as the keyring is unlocked - by the
    /// user, the session, or the app's own unlock attempt.
    #[test]
    fn keyring_watch_recovers_without_restart_once_unlocked() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        for _ in 0..KEYRING_RETRY_MAX {
            finish(&runner, SyncOutcome::KeyringLocked);
            let retry_id = source.borrow().only_id();
            fire_timer(&source, retry_id);
        }
        // The budget is exhausted: the folder sits keyring-locked with only
        // the slow watch pending, no external trigger in sight.
        finish(&runner, SyncOutcome::KeyringLocked);
        let calls = runner.0.borrow().start_calls;
        assert!(scheduler.keyring_locked());
        // The keyring gets unlocked; the next watch tick reconciles.
        let watch_id = source.borrow().only_id();
        fire_timer(&source, watch_id);
        assert_eq!(runner.0.borrow().start_calls, calls + 1);
        finish(&runner, SyncOutcome::Success);
        assert!(!scheduler.keyring_locked());
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #179: a NetworkError outcome arms the server-unreachable gate:
    /// automatic triggers only queue up (they stop occupying the global permit
    /// so the other account keeps syncing) and a recovery probe is scheduled
    /// to re-check the server without waiting for the next interval tick.
    #[test]
    fn network_error_arms_server_unreachable_and_schedules_a_recovery_probe() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);

        finish(&runner, SyncOutcome::NetworkError);
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        assert!(scheduler.server_unreachable());
        // A recovery probe is already pending without any new external trigger.
        assert_eq!(source.borrow().pending(), 1);
        let probe_id = source.borrow().only_id();

        // Automatic triggers no longer launch the engine while the server is
        // down: they queue (the Retry probe trigger is already there) and the
        // folder stays Offline (the global permit stays free for the healthy
        // account).
        scheduler.request(Trigger::RemoteInterval);
        assert_eq!(runner.0.borrow().start_calls, 1);
        assert_eq!(scheduler.queue_len(), 2);
        assert!(scheduler.queue_contains(Trigger::RemoteInterval));
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);

        // Firing the probe re-enters the engine; a Success clears the gate.
        fire_timer(&source, probe_id);
        assert_eq!(runner.0.borrow().start_calls, 2);
        finish(&runner, SyncOutcome::Success);
        assert!(!scheduler.server_unreachable());
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #207: the recovery probe is a one-shot timer. If it fires while
    /// the machine is offline, `start` aborts on !online and the timer is
    /// gone for good. When the network comes back, the folder must still
    /// recover on its own - the probe is re-armed and the queued retry runs -
    /// without a manual sync or an app restart.
    #[test]
    fn network_restore_rearms_a_probe_that_died_while_offline() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        finish(&runner, SyncOutcome::NetworkError);
        assert!(scheduler.server_unreachable());
        let probe_id = source.borrow().only_id();

        // Connectivity drops before the probe fires; the probe fires anyway
        // and its one-shot start() aborts on !online: the timer is dead.
        scheduler.set_online(false);
        fire_timer(&source, probe_id);
        assert_eq!(
            runner.0.borrow().start_calls,
            1,
            "an offline probe must not run the engine"
        );
        assert_eq!(
            source.borrow().pending(),
            0,
            "the one-shot probe timer is gone"
        );

        // Connectivity returns: the folder recovers without a manual sync.
        scheduler.set_online(true);
        assert!(
            source.borrow().pending() >= 1,
            "the recovery probe is re-armed on network restore"
        );
        let rearmed_id = source.borrow().only_id();
        fire_timer(&source, rearmed_id);
        assert_eq!(runner.0.borrow().start_calls, 2);
        finish(&runner, SyncOutcome::Success);
        assert!(!scheduler.server_unreachable());
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #179: after the server recovers (Success clears the gate), a
    /// fresh automatic trigger runs the engine again.
    #[test]
    fn server_recovery_allows_automatic_triggers_again() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        finish(&runner, SyncOutcome::NetworkError);
        assert!(scheduler.server_unreachable());
        // Clear the pending recovery probe without firing it (the server came
        // back on its own); simulate that by resolving it as a Success run.
        let probe_id = source.borrow().only_id();
        fire_timer(&source, probe_id);
        finish(&runner, SyncOutcome::Success);
        assert!(!scheduler.server_unreachable());

        scheduler.request(Trigger::RemoteInterval);
        // The previous Success left the folder in its 4s cooldown: the first
        // idle consumption fires cooldown_finished (which schedules the start
        // because the queue is non-empty), the second runs the engine.
        run_idle(&source);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 3);
        assert_eq!(scheduler.state().snapshot().state, AppState::Syncing);
    }

    #[test]
    fn shared_permit_queues_a_second_account_until_release() {
        let permit = SyncPermit::try_new(1).unwrap();
        let (first, source_first, runner_first) = make_scheduler(Some(permit.clone()));
        let (second, source_second, runner_second) = make_scheduler(Some(permit));

        first.request(Trigger::Manual);
        run_idle(&source_first);
        assert_eq!(runner_first.0.borrow().start_calls, 1);

        second.request(Trigger::Manual);
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 0);
        assert_eq!(second.queue_len(), 1);

        finish(&runner_first, SyncOutcome::Success);
        // The waiter defers through an idle on the second scheduler.
        assert_eq!(source_second.borrow().pending(), 1);
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 1);
    }

    /// Issue #418: a deletion approval is consumed when the engine starts, not
    /// when the run is first attempted. If this folder has to wait its turn
    /// behind another one, the approval survives the wait and reaches the
    /// runner instead of being spent up front and asking for the review again.
    #[test]
    fn a_deletion_approval_survives_waiting_for_the_permit() {
        let permit = SyncPermit::try_new(1).unwrap();
        let (first, source_first, runner_first) = make_scheduler(Some(permit.clone()));
        let (second, source_second, runner_second) = make_scheduler(Some(permit));
        let guard = FakeGuard::default();
        guard.0.borrow_mut().alert = Some(DeleteAlert {
            reason: "mass_local_deletion".to_string(),
            message: "Many files were removed".to_string(),
            missing_paths: vec!["a.txt".to_string(), "b.txt".to_string()],
            previous_count: 4,
            current_count: 2,
            can_approve_once: true,
        });
        second.set_guard(Some(Box::new(guard.clone())));

        // The first folder holds the only permit slot.
        first.request(Trigger::Manual);
        run_idle(&source_first);
        assert_eq!(runner_first.0.borrow().start_calls, 1);

        // The second folder blocks on its guard, then the user approves.
        second.request(Trigger::Manual);
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 0);
        assert_eq!(second.state().snapshot().state, AppState::DeleteReview);
        second.approve_delete_once();

        // The approved run queues behind the permit; the approval is not spent.
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 0);
        assert!(runner_second.0.borrow().approvals.is_empty());

        // Once the first folder finishes, the second runs and gets the approval.
        finish(&runner_first, SyncOutcome::Success);
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 1);
        assert_eq!(
            runner_second.0.borrow().approvals,
            vec![DeleteApproval::Paths(vec![
                "a.txt".to_string(),
                "b.txt".to_string()
            ])]
        );
    }

    /// Issue #169: only the head of the wait queue names the folder it is
    /// waiting on; the schedulers behind it use the generic wording instead
    /// of repeating the same folder name / naming one that may already finish.
    #[test]
    fn queued_schedulers_only_name_the_holder_at_the_head() {
        let permit = SyncPermit::try_new(1).unwrap();
        let root = tempfile::tempdir().expect("tempdir");
        let (first, source_first, runner_first) = make_scheduler(Some(permit.clone()));
        first.set_local_root(Some(std::path::PathBuf::from(root.path())));
        let (second, source_second, _runner_second) = make_scheduler(Some(permit.clone()));
        second.set_local_root(Some(root.path().join("a")));
        let (third, source_third, _runner_third) = make_scheduler(Some(permit.clone()));
        third.set_local_root(Some(root.path().join("b")));

        // The holder runs; two schedulers queue behind it.
        first.request(Trigger::Manual);
        run_idle(&source_first);
        assert_eq!(runner_first.0.borrow().start_calls, 1);
        assert!(permit.active_folder_name().is_some());

        second.request(Trigger::Manual);
        run_idle(&source_second);
        // Only one waiter so far: it is the head and names the folder.
        let expected = format!(
            "Waiting for {} to finish…",
            root.path().file_name().unwrap().to_string_lossy()
        );
        assert_eq!(second.state().snapshot().message, expected);

        third.request(Trigger::Manual);
        run_idle(&source_third);
        // The third is behind the second: it uses the generic wording, not the
        // same folder name as the head.
        assert_eq!(
            third.state().snapshot().message,
            "Waiting for another folder to finish…"
        );
    }

    /// Issue #154: the startup backlog runs strictly one folder at a time in
    /// the exact order the startup triggers were requested. Every scheduler
    /// defers its start through one idle hop (dispatched FIFO, like the GLib
    /// equal-priority idle sources in production) and the shared permit
    /// wakes its waiters oldest-first, so the request order IS the run order
    /// across all accounts and folders.
    #[test]
    fn startup_backlog_runs_strictly_in_request_order() {
        let permit = SyncPermit::try_new(1).unwrap();
        let (first, source_first, runner_first) = make_scheduler(Some(permit.clone()));
        let (second, source_second, runner_second) = make_scheduler(Some(permit.clone()));
        let (third, source_third, runner_third) = make_scheduler(Some(permit));

        // The startup fan-out requests one run per folder; the idles then
        // fire in request order.
        first.request(Trigger::Startup);
        second.request(Trigger::Startup);
        third.request(Trigger::Startup);
        run_idle(&source_first);
        run_idle(&source_second);
        run_idle(&source_third);

        // Exactly one run started; the rest of the backlog waits on the
        // permit, oldest request first.
        assert_eq!(runner_first.0.borrow().start_calls, 1);
        assert_eq!(runner_second.0.borrow().start_calls, 0);
        assert_eq!(runner_third.0.borrow().start_calls, 0);

        // Finishing a run wakes only the oldest waiter: the second folder
        // runs next, never the third.
        finish(&runner_first, SyncOutcome::Success);
        assert_eq!(source_second.borrow().pending(), 1);
        assert_eq!(source_third.borrow().pending(), 0);
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 1);
        assert_eq!(runner_third.0.borrow().start_calls, 0);

        finish(&runner_second, SyncOutcome::Success);
        assert_eq!(source_third.borrow().pending(), 1);
        run_idle(&source_third);
        assert_eq!(runner_third.0.borrow().start_calls, 1);
    }

    #[test]
    fn overlapping_folder_waits_for_the_permit_even_with_free_slots() {
        let permit = SyncPermit::try_new(2).unwrap();
        let root = tempfile::tempdir().expect("tempdir");
        let child = root.path().join("child");
        let (first, source_first, runner_first) = make_scheduler(Some(permit.clone()));
        first.set_local_root(Some(root.path().to_path_buf()));
        let (second, source_second, runner_second) = make_scheduler(Some(permit));
        second.set_local_root(Some(child));

        first.request(Trigger::Manual);
        run_idle(&source_first);
        assert_eq!(runner_first.0.borrow().start_calls, 1);

        // The child folder overlaps the running root: queued, not started,
        // even though the permit still has a free slot.
        second.request(Trigger::Manual);
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 0);
        assert_eq!(second.queue_len(), 1);

        finish(&runner_first, SyncOutcome::Success);
        // The waiter defers through an idle on the second scheduler.
        assert_eq!(source_second.borrow().pending(), 1);
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 1);
    }

    #[test]
    fn local_inotify_is_debounced() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::LocalInotify);
        assert_eq!(source.borrow().pending(), 1);
        assert_eq!(runner.0.borrow().start_calls, 0);
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);
        // A second burst event restarts the window; still one timer.
        scheduler.request(Trigger::LocalInotify);
        assert_eq!(source.borrow().pending(), 1);
        run_idle(&source); // debounce elapsed → ready → idle armed
        assert_eq!(source.borrow().pending(), 1);
        run_idle(&source); // idle → start
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn offline_defers_requests_and_blocks_start() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_online(false);
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        scheduler.request(Trigger::RemotePush);
        assert_eq!(scheduler.queue_len(), 1);
        assert_eq!(runner.0.borrow().start_calls, 0);
        assert_eq!(source.borrow().pending(), 0);
        scheduler.set_online(true);
        assert_eq!(scheduler.queue_len(), 2);
        assert!(source.borrow().pending() >= 1);
    }

    /// Issue #444.
    #[test]
    fn a_run_that_survives_a_network_drop_shows_as_syncing_again() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);

        scheduler.set_online(false);
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        scheduler.set_online(true);

        assert_eq!(scheduler.state().snapshot().state, AppState::Syncing);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn a_pause_during_the_run_still_shows_after_a_network_drop() {
        let (scheduler, source, _runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        scheduler.set_user_paused(true);

        scheduler.set_online(false);
        scheduler.set_online(true);
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedUser);

        scheduler.set_user_paused(false);
        scheduler.set_battery_paused(true);
        scheduler.set_online(false);
        scheduler.set_online(true);
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedBattery);
    }

    /// The network really went away and took the run with it: nothing may
    /// stay "Syncing", and the folder has to recover by itself.
    #[test]
    fn a_run_that_dies_with_the_network_ends_offline_and_recovers() {
        for outcome in [SyncOutcome::Failed, SyncOutcome::NetworkError] {
            let (scheduler, source, runner) = make_scheduler(None);
            scheduler.request(Trigger::Manual);
            run_idle(&source);

            scheduler.set_online(false);
            finish(&runner, outcome);
            drain(&source);
            assert_eq!(
                scheduler.state().snapshot().state,
                AppState::Offline,
                "{outcome:?}"
            );

            scheduler.set_online(true);
            drain(&source);
            assert_eq!(runner.0.borrow().start_calls, 2, "{outcome:?}");
            finish(&runner, SyncOutcome::Success);
            assert_eq!(
                scheduler.state().snapshot().state,
                AppState::IdleOk,
                "{outcome:?}"
            );
        }
    }

    /// The network came back before the run gave up.
    #[test]
    fn a_run_that_fails_after_the_network_returns_shows_the_failure() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        scheduler.set_online(false);
        scheduler.set_online(true);
        finish(&runner, SyncOutcome::Failed);
        assert_eq!(scheduler.state().snapshot().state, AppState::Error);

        // A second drop while it waits to retry does not leave "Offline".
        drain(&source);
        scheduler.set_online(false);
        scheduler.set_online(true);
        assert_eq!(scheduler.state().snapshot().state, AppState::Error);
    }

    #[test]
    fn paused_defers_local_triggers_and_resume_reconciles() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_user_paused(true);
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedUser);
        scheduler.request(Trigger::LocalInotify);
        scheduler.request(Trigger::RemotePush);
        assert_eq!(scheduler.queue_len(), 0);
        assert_eq!(runner.0.borrow().start_calls, 0);
        scheduler.set_user_paused(false);
        assert_eq!(source.borrow().pending(), 1);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn battery_pause_defers_until_resumed() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_battery_paused(true);
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedBattery);
        scheduler.request(Trigger::RemotePush);
        assert_eq!(scheduler.queue_len(), 0);
        scheduler.set_battery_paused(false);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn manual_only_settings_show_idle_manual_only() {
        let (scheduler, _, runner) = make_scheduler_with(None, TriggerSettings::default());
        assert!(scheduler.manual_only());
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
        assert!(runner.0.borrow().start_calls == 0);
        // No automatic trigger fires, so the state stays idle-manual after the
        // first idle evaluation.
        scheduler.request(Trigger::Retry);
        assert!(scheduler.queue_len() >= 1);
    }

    #[test]
    fn cooldown_gates_the_next_run_and_sets_idle() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        // A cooldown timer is now pending; a new request cannot start yet.
        assert!(source.borrow().pending() >= 1);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
        run_idle(&source); // cooldown elapses with nothing queued → idle
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    #[test]
    fn trigger_queued_during_cooldown_starts_when_it_elapses() {
        // Issue #127: a trigger arriving while the 4s cooldown is pending is
        // queued (schedule_start aborts on in_cooldown); when the cooldown
        // finishes it must start, not park in idle because of the snapshot
        // captured at run end.
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        // The run ended cleanly with an empty queue; a new trigger arrives
        // during the cooldown.
        assert!(source.borrow().pending() >= 1);
        scheduler.request(Trigger::Manual);
        assert!(scheduler.queue_len() >= 1);
        run_idle(&source); // cooldown elapses with the queue non-empty
        run_idle(&source); // the scheduled start fires
        assert_eq!(runner.0.borrow().start_calls, 2);
    }

    #[test]
    fn run_active_flag_tracks_the_run_lifecycle() {
        // Issue #145: the flag is true while the run is in flight and off
        // once it finishes, so the progress forwarder can drop stale events.
        let (scheduler, source, runner) = make_scheduler(None);
        let flag = std::rc::Rc::new(std::cell::Cell::new(false));
        scheduler.set_run_active(flag.clone());
        assert!(!flag.get());
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        assert!(flag.get(), "the flag must be on while the run is in flight");
        finish(&runner, SyncOutcome::Success);
        assert!(!flag.get(), "the flag must clear when the run finishes");
    }

    #[test]
    fn delete_alert_blocks_and_approve_once_bypasses() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_delete_alert(DeleteAlert {
            reason: "mass_local_deletion".to_string(),
            message: "Many files were removed".to_string(),
            can_approve_once: true,
            ..DeleteAlert::default()
        });
        assert_eq!(scheduler.state().snapshot().state, AppState::DeleteReview);
        scheduler.request(Trigger::RemotePush);
        assert_eq!(runner.0.borrow().start_calls, 0);
        scheduler.approve_delete_once();
        assert!(source.borrow().pending() >= 1);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn clear_delete_alert_unblocks_the_folder_and_requests_a_run() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_delete_alert(DeleteAlert {
            reason: "mass_local_deletion".to_string(),
            message: "Many files were removed".to_string(),
            can_approve_once: true,
            ..DeleteAlert::default()
        });
        assert_eq!(scheduler.state().snapshot().state, AppState::DeleteReview);
        scheduler.clear_delete_alert();
        assert!(scheduler.delete_alert().is_none());
        assert_ne!(scheduler.state().snapshot().state, AppState::DeleteReview);
        assert!(source.borrow().pending() >= 1);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn delete_review_callback_fires_raised_then_cleared() {
        // Issue #203: the proactive notification hook fires `true` with the
        // alert when the guard raises a review and `false` when it clears.
        let (scheduler, _source, _runner) = make_scheduler(None);
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(bool, bool)>::new()));
        let cb_events = events.clone();
        scheduler.set_on_delete_review(Some(Rc::new(move |raised, alert| {
            cb_events.borrow_mut().push((raised, alert.is_some()));
        })));
        scheduler.set_delete_alert(DeleteAlert {
            reason: "mass_local_deletion".to_string(),
            message: "Many files were removed".to_string(),
            can_approve_once: true,
            ..DeleteAlert::default()
        });
        assert_eq!(*events.borrow(), vec![(true, true)]);
        scheduler.clear_delete_alert();
        assert_eq!(*events.borrow(), vec![(true, true), (false, false)]);
    }

    #[test]
    fn pause_and_delete_alert_getters_reflect_the_inner_state() {
        let (scheduler, _, _) = make_scheduler(None);
        assert!(!scheduler.user_paused());
        assert!(!scheduler.battery_paused());
        assert!(scheduler.delete_alert().is_none());

        scheduler.set_user_paused(true);
        assert!(scheduler.user_paused());
        scheduler.set_battery_paused(true);
        assert!(scheduler.battery_paused());

        scheduler.set_user_paused(false);
        scheduler.set_battery_paused(false);

        scheduler.set_delete_alert(DeleteAlert {
            reason: "folder_emptied".to_string(),
            message: "The local folder was emptied".to_string(),
            can_approve_once: false,
            ..DeleteAlert::default()
        });
        let alert = scheduler.delete_alert().expect("alert is present");
        assert_eq!(alert.reason, "folder_emptied");
    }

    #[test]
    fn failed_sync_sets_error_state() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Failed);
        assert_eq!(scheduler.state().snapshot().state, AppState::Error);
    }

    /// Issue #373: a conflicted run must keep the "with conflicts" message once
    /// the cooldown ends with an empty queue, instead of repainting IdleOk
    /// "Synchronized".
    #[test]
    fn conflicted_folder_keeps_the_conflict_message_after_the_cooldown() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Conflict);
        run_idle(&source); // cooldown -> set_idle_state
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
        assert_eq!(
            scheduler.state().snapshot().message,
            "Synchronized with conflicts — review the log"
        );
    }

    /// Issue #373: a failed run that exhausts its self-retry budget keeps the
    /// error visible when the cooldown ends with an empty queue, instead of
    /// flipping back to IdleOk (the folder synced before) or IdleNotSynced.
    #[test]
    fn failed_folder_that_exhausts_its_retries_stays_in_error() {
        let (scheduler, source, runner) = make_scheduler(None);
        // A folder that synced once: the buggy idle state would repaint IdleOk.
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        run_idle(&source); // cooldown -> IdleOk

        // Fail FAILURE_RETRY_MAX + 1 times. Each failure within the budget
        // queues a self-retry; the last one exhausts it and parks.
        scheduler.request(Trigger::Manual);
        run_idle(&source); // start the first failure
        for _ in 0..FAILURE_RETRY_MAX {
            finish(&runner, SyncOutcome::Failed);
            run_idle(&source); // cooldown -> schedules the retry
            run_idle(&source); // retry timer -> start the next run
        }
        // The last run (consecutive = FAILURE_RETRY_MAX + 1) exhausts the
        // budget, so its cooldown finishes into set_idle_state.
        finish(&runner, SyncOutcome::Failed);
        assert_eq!(scheduler.state().snapshot().state, AppState::Error);
        run_idle(&source); // cooldown -> set_idle_state (must keep the error)
        assert_eq!(
            scheduler.state().snapshot().state,
            AppState::Error,
            "the error must survive the cooldown once the retries are exhausted"
        );
    }

    /// Issue #478: a server error names itself and is retried for as long as
    /// it lasts, at the remote interval, with push ready too.
    #[test]
    fn a_server_error_recovers_by_itself_after_the_fast_retries() {
        let (scheduler, source, runner) = make_scheduler_with(
            None,
            TriggerSettings {
                remote_interval_minutes: 10,
                ..auto_settings()
            },
        );
        scheduler.set_remote_push_ready(true);
        exhaust_with_server_failures(&scheduler, &source, &runner);
        let calls = runner.0.borrow().start_calls;
        for round in 1..=3 {
            let snapshot = scheduler.state().snapshot();
            assert_eq!(snapshot.state, AppState::Error);
            assert_eq!(
                snapshot.message,
                "The server could not save the changes (HTTP 500)"
            );
            assert_eq!(armed_delays(&source), [Duration::from_secs(600)]);
            run_idle(&source); // slow retry
            run_idle(&source); // start
            assert_eq!(runner.0.borrow().start_calls, calls + round);
            finish_with_server_failure(&runner, 500, true);
            end_cooldown(&source);
        }
        run_idle(&source);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        run_idle(&source); // cooldown
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
        assert_eq!(source.borrow().pending(), 0);
    }

    /// Issue #478: a server under maintenance is not a broken connection, and
    /// one that answers a run with an error can be reached again.
    #[test]
    fn a_server_that_answers_with_an_error_is_not_called_unreachable() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        let end = |server_failure| {
            let callback = runner.0.borrow_mut().pending.take().unwrap();
            callback(SyncResult {
                outcome: SyncOutcome::NetworkError,
                server_failure,
                ..SyncResult::default()
            });
        };
        let assert_offline = |message| {
            let snapshot = scheduler.state().snapshot();
            assert_eq!(snapshot.state, AppState::Offline);
            assert_eq!(snapshot.message, message);
        };
        end(Some(ServerFailure {
            status: 503,
            saving: false,
        }));
        assert_offline("The server is not available right now (HTTP 503)");
        scheduler.request(Trigger::RemoteInterval);
        assert_offline("The server is not available right now (HTTP 503)");

        run_idle(&source); // probe
        end(None);
        assert_offline("Synchronization blocked: the server is unreachable");

        run_idle(&source); // probe
        finish_with_server_failure(&runner, 500, true);
        assert!(!scheduler.server_unreachable());
        scheduler.request(Trigger::LocalInotify);
        assert_ne!(scheduler.state().snapshot().state, AppState::Offline);
    }

    #[test]
    fn the_slow_retry_waits_for_a_pause_and_ends_with_the_folder() {
        let (scheduler, source, runner) = make_scheduler(None);
        exhaust_with_server_failures(&scheduler, &source, &runner);
        let calls = runner.0.borrow().start_calls;
        scheduler.set_battery_paused(true);
        run_idle(&source); // slow retry
        assert_eq!(source.borrow().pending(), 0);
        assert_eq!(runner.0.borrow().start_calls, calls);
        scheduler.set_battery_paused(false);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, calls + 1);

        finish_with_server_failure(&runner, 503, false);
        end_cooldown(&source);
        assert_eq!(
            scheduler.state().snapshot().message,
            "The server reported an internal error (HTTP 503)"
        );
        // A run asked for by hand takes the place of the slow retry.
        scheduler.request(Trigger::Manual);
        end_cooldown(&source);
        assert_eq!(runner.0.borrow().start_calls, calls + 2);
        assert_eq!(source.borrow().pending(), 0);
        finish_with_server_failure(&runner, 503, false);
        end_cooldown(&source);
        scheduler.stop();
        assert_eq!(source.borrow().pending(), 0);
    }

    #[test]
    fn the_slow_retry_does_not_run_with_automatic_sync_off() {
        let (scheduler, source, runner) = make_scheduler(None);
        exhaust_with_server_failures(&scheduler, &source, &runner);
        let calls = runner.0.borrow().start_calls;
        scheduler.inner.borrow_mut().settings = TriggerSettings::default();
        assert!(scheduler.manual_only());
        run_idle(&source); // slow retry
        assert_eq!(source.borrow().pending(), 0);
        assert_eq!(runner.0.borrow().start_calls, calls);
    }

    /// Issue #373: a failed run queues a self-retry so a transient failure
    /// recovers without waiting for the next external trigger. The retry is
    /// armed with a minimum delay (not the 0s first-tier backoff).
    #[test]
    fn failed_sync_queues_a_self_retry() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Failed);
        assert_eq!(runner.0.borrow().start_calls, 1);
        // The cooldown is armed, not a start: the retry waits for it.
        run_idle(&source); // cooldown -> schedules the failure retry
        assert!(
            source.borrow().pending() >= 1,
            "a failed run must queue a self-retry"
        );
        // Firing it re-enters the engine; a success then clears the failure.
        run_idle(&source); // retry timer -> start
        assert_eq!(runner.0.borrow().start_calls, 2);
        finish(&runner, SyncOutcome::Success);
        run_idle(&source); // cooldown
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #373: a manual "Sync Now" overrides a pending failure backoff, so
    /// it runs immediately instead of waiting out the delayed timer that
    /// occupies `start_source`.
    #[test]
    fn manual_sync_overrides_a_pending_failure_backoff() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        // Two failures settle and re-run; the third leaves a 10s backoff armed.
        for _ in 0..2 {
            finish(&runner, SyncOutcome::Failed);
            run_idle(&source); // cooldown -> schedules the backoff retry
            run_idle(&source); // retry timer -> start the next run
        }
        finish(&runner, SyncOutcome::Failed); // consecutive reaches 3
        run_idle(&source); // cooldown -> schedule_after(10)
        let backoff_id = source.borrow().only_id();
        assert!(
            source.borrow().has(backoff_id),
            "the backoff timer is armed"
        );

        // A manual request cancels the backoff and starts immediately.
        scheduler.request(Trigger::Manual);
        assert!(
            !source.borrow().has(backoff_id),
            "the manual sync must cancel the pending backoff timer"
        );
        run_idle(&source); // the freshly scheduled start
        assert_eq!(runner.0.borrow().start_calls, 4, "the manual sync ran now");
    }

    /// Issue #373: the engine error text travels with the result to the
    /// completion callback, so the log can name the failure cause.
    #[test]
    fn on_completed_reports_the_error_text() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let source = fake_source();
        let source_dyn: Rc<RefCell<dyn TimeoutSource>> = source.clone();
        let runner = FakeRunner::default();
        let completed = Rc::new(RefCell::new(Vec::new()));
        let scheduler = Scheduler::new(
            StateController::new(AppState::IdleOk),
            auto_settings(),
            Box::new(runner.clone()),
            source_dyn,
            None,
            Some(Box::new({
                let completed = Rc::clone(&completed);
                move |result: &SyncResult| {
                    completed
                        .borrow_mut()
                        .push((result.outcome, result.error.clone()))
                }
            })),
        );
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish_with_error(&runner, SyncOutcome::Failed, "safety abort: mass delete");
        assert_eq!(
            *completed.borrow(),
            vec![(
                SyncOutcome::Failed,
                Some("safety abort: mass delete".to_string())
            )]
        );
    }

    /// Issue #162: an unreachable server (transport failure) marks the folder
    /// Offline instead of Connected, and does not arm the credential gate or
    /// leave the account spinning. The scheduler keeps retrying on the next
    /// automatic trigger, so it recovers once the server answers again.
    #[test]
    fn network_error_sets_offline_and_recovers_on_retry() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::NetworkError);
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        assert!(!scheduler.auth_required());
        assert!(!scheduler.keyring_locked());

        // A later automatic trigger retries (unlike the credential gate, which
        // defers): the run starts again and, when the server answers, the
        // folder is no longer Offline.
        scheduler.request(Trigger::RemoteInterval);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 2);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    #[test]
    fn auth_failure_sets_auth_required() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::AuthFailed);
        assert_eq!(scheduler.state().snapshot().state, AppState::AuthRequired);
    }

    /// Issue #72: after an AuthFailed run, automatic triggers queue up
    /// without starting a new reconciliation (a revoked password must not
    /// keep hitting the server).
    #[test]
    fn auth_required_defers_automatic_triggers() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::AuthFailed);
        assert!(scheduler.auth_required());

        scheduler.request(Trigger::LocalInotify);
        scheduler.request(Trigger::RemoteInterval);
        assert_eq!(runner.0.borrow().start_calls, 1);
        assert_eq!(scheduler.queue_len(), 2);
        assert_eq!(scheduler.state().snapshot().state, AppState::AuthRequired);
    }

    /// Issue #72: a manual sync bypasses the credential gate (the user
    /// decides to try again), and a successful manual run lifts the gate so
    /// automatic triggers flow once more.
    #[test]
    fn manual_sync_bypasses_and_success_lifts_the_auth_gate() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::AuthFailed);

        scheduler.request(Trigger::Manual);
        assert_eq!(source.borrow().pending(), 1);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 2);
        // Queue the automatic trigger while the run is in flight so the
        // post-success cooldown carries it (queued=true at finish time).
        scheduler.request(Trigger::RemoteInterval);
        finish(&runner, SyncOutcome::Success);
        assert!(!scheduler.auth_required());

        // Fire the cooldown, then the queued automatic start.
        run_idle(&source);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 3);
        finish(&runner, SyncOutcome::Success);
    }

    /// Issue #72: `credentials_renewed` (the "Sign in again" path) lifts
    /// the gate and reconciles immediately; still-wrong credentials re-arm
    /// it with a single failing run instead of a retry loop.
    #[test]
    fn credentials_renewed_reconciles_and_rearms_on_failure() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::AuthFailed);
        assert!(scheduler.auth_required());

        scheduler.credentials_renewed();
        assert!(!scheduler.auth_required());
        assert_eq!(source.borrow().pending(), 1);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 2);
        // The renewed password is still wrong: the gate re-arms.
        finish(&runner, SyncOutcome::AuthFailed);
        assert!(scheduler.auth_required());
        assert_eq!(scheduler.state().snapshot().state, AppState::AuthRequired);

        scheduler.request(Trigger::LocalInterval);
        assert_eq!(runner.0.borrow().start_calls, 2);
    }

    /// Issue #72: automatic reasons queued while the gate is armed never
    /// start a run on their own (also covers the defensive re-check in
    /// `start` for queued reasons).
    #[test]
    fn auth_gate_rechecks_in_start_for_queued_reasons() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::AuthFailed);
        // Queue an automatic reason directly (what a permit waiter does).
        scheduler.request(Trigger::RemoteInterval);
        assert_eq!(scheduler.queue_len(), 1);
        // A manual sync starts and fails again; the queued automatic reason
        // must not trigger a follow-up run.
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::AuthFailed);
        assert_eq!(runner.0.borrow().start_calls, 2);
        assert!(scheduler.auth_required());
    }

    /// Issue #72: the idle state keeps surfacing the credential problem, so
    /// a pause/resume cycle cannot paint the account green again.
    #[test]
    fn idle_state_prefers_auth_required_over_synchronized() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        // Drain the post-success cooldown before the next run.
        run_idle(&source);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::AuthFailed);

        scheduler.set_user_paused(true);
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedUser);
        scheduler.set_user_paused(false);
        assert_eq!(scheduler.state().snapshot().state, AppState::AuthRequired);
    }

    #[test]
    fn on_completed_reports_the_outcome() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let source = fake_source();
        let source_dyn: Rc<RefCell<dyn TimeoutSource>> = source.clone();
        let runner = FakeRunner::default();
        let completed = Rc::new(RefCell::new(Vec::new()));
        let scheduler = Scheduler::new(
            StateController::new(AppState::IdleOk),
            auto_settings(),
            Box::new(runner.clone()),
            source_dyn,
            None,
            Some(Box::new({
                let completed = Rc::clone(&completed);
                move |result: &SyncResult| completed.borrow_mut().push(result.outcome)
            })),
        );
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Conflict);
        assert_eq!(*completed.borrow(), vec![SyncOutcome::Conflict]);
    }

    #[test]
    fn set_on_completed_replaces_the_callback() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let source = fake_source();
        let source_dyn: Rc<RefCell<dyn TimeoutSource>> = source.clone();
        let runner = FakeRunner::default();
        let first = Rc::new(RefCell::new(Vec::new()));
        let second = Rc::new(RefCell::new(Vec::new()));
        let scheduler = Scheduler::new(
            StateController::new(AppState::IdleOk),
            auto_settings(),
            Box::new(runner.clone()),
            source_dyn,
            None,
            Some(Box::new({
                let first = Rc::clone(&first);
                move |result: &SyncResult| first.borrow_mut().push(result.outcome)
            })),
        );
        scheduler.set_on_completed(Some(Box::new({
            let second = Rc::clone(&second);
            move |result: &SyncResult| second.borrow_mut().push(result.outcome)
        })));
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(*first.borrow(), Vec::<SyncOutcome>::new());
        assert_eq!(*second.borrow(), vec![SyncOutcome::Success]);
    }

    #[test]
    fn settings_convert_from_sync_config() {
        let sync = SyncConfig {
            local_inotify_enabled: false,
            remote_interval_minutes: 42,
            ..SyncConfig::default()
        };
        let settings = TriggerSettings::from(&sync);
        assert!(!settings.local_inotify_enabled);
        assert_eq!(settings.remote_interval_minutes, 42);
        assert!(sync.remote_push_enabled);
    }

    #[test]
    fn timers_arm_local_and_remote_intervals() {
        let source = fake_source();
        let source_dyn: Rc<RefCell<dyn TimeoutSource>> = source.clone();
        let requested = Rc::new(RefCell::new(Vec::new()));
        let mut timers = SyncTimers::new(
            {
                let requested = Rc::clone(&requested);
                move |trigger: Trigger| requested.borrow_mut().push(trigger)
            },
            source_dyn,
        );
        let settings = TriggerSettings {
            local_interval_enabled: true,
            local_interval_minutes: 5,
            remote_interval_enabled: true,
            remote_interval_minutes: 10,
            ..TriggerSettings::default()
        };
        timers.configure(&settings);
        assert_eq!(source.borrow().pending(), 2);
        assert!(timers.local_interval().is_some());
        assert!(timers.remote_interval().is_some());

        // Firing an interval emits the trigger and keeps the timer armed.
        let local_id = timers.local_interval().unwrap();
        fire_timer(&source, local_id);
        assert_eq!(*requested.borrow(), vec![Trigger::LocalInterval]);
        assert_eq!(source.borrow().pending(), 2);
        let remote_id = timers.remote_interval().unwrap();
        fire_timer(&source, remote_id);
        assert_eq!(
            *requested.borrow(),
            vec![Trigger::LocalInterval, Trigger::RemoteInterval]
        );

        timers.configure(&TriggerSettings::default());
        assert_eq!(source.borrow().pending(), 0);
        assert!(timers.local_interval().is_none());
    }

    #[test]
    fn interval_period_never_underflows_to_zero() {
        let source = fake_source();
        let source_dyn: Rc<RefCell<dyn TimeoutSource>> = source.clone();
        let mut timers = SyncTimers::new(move |_| {}, source_dyn);
        let settings = TriggerSettings {
            local_interval_enabled: true,
            local_interval_minutes: 0,
            ..TriggerSettings::default()
        };
        timers.configure(&settings);
        assert!(timers.local_interval().is_some());
        timers.stop();
    }

    // ---- deletion guard integration -----------------------------------------

    #[derive(Clone, Default)]
    struct FakeGuard(Rc<RefCell<FakeGuardState>>);

    #[derive(Default)]
    struct FakeGuardState {
        alert: Option<DeleteAlert>,
        check_calls: usize,
        record_calls: usize,
        restore_calls: usize,
        restore_fails: bool,
    }

    impl GuardCheck for FakeGuard {
        fn check(&mut self) -> Option<DeleteAlert> {
            self.0.borrow_mut().check_calls += 1;
            self.0.borrow().alert.clone()
        }

        fn record_current(&mut self) -> bool {
            self.0.borrow_mut().record_calls += 1;
            true
        }

        fn restore_from_server(&mut self) -> native_engine::Result<usize> {
            self.0.borrow_mut().restore_calls += 1;
            if self.0.borrow().restore_fails {
                return Err(native_engine::Error::Safety("test".into()));
            }
            Ok(2)
        }

        fn forget(&mut self, _paths: &[std::path::PathBuf]) -> native_engine::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn guard_blocks_a_mass_deletion_and_approve_once_bypasses() {
        let (scheduler, source, runner) = make_scheduler(None);
        let guard = FakeGuard::default();
        guard.0.borrow_mut().alert = Some(DeleteAlert {
            reason: "mass_local_deletion".to_string(),
            message: "An unusual number of local files disappeared".to_string(),
            missing_paths: vec!["a.txt".to_string(), "b.txt".to_string()],
            previous_count: 4,
            current_count: 2,
            can_approve_once: true,
        });
        scheduler.set_guard(Some(Box::new(guard.clone())));

        scheduler.request(Trigger::Manual);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 0);
        assert_eq!(scheduler.state().snapshot().state, AppState::DeleteReview);
        assert_eq!(scheduler.queue_len(), 1);
        assert_eq!(guard.0.borrow().check_calls, 1);

        // Approve once WITHOUT clearing the guard: the bypass must skip the
        // still-active guard check this once and let the run proceed.
        scheduler.approve_delete_once();
        assert!(source.borrow().pending() >= 1);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
        // The guard was not consulted again on the bypassed run.
        assert_eq!(guard.0.borrow().check_calls, 1);
    }

    #[test]
    fn guard_never_runs_while_an_alert_is_already_active() {
        let (scheduler, source, runner) = make_scheduler(None);
        let guard = FakeGuard::default();
        scheduler.set_guard(Some(Box::new(guard.clone())));
        scheduler.set_delete_alert(DeleteAlert {
            reason: "folder_emptied".to_string(),
            message: "The folder is empty".to_string(),
            can_approve_once: true,
            ..DeleteAlert::default()
        });
        scheduler.request(Trigger::RemotePush);
        // The request is queued and blocked; nothing is scheduled to start.
        assert_eq!(source.borrow().pending(), 0);
        assert_eq!(runner.0.borrow().start_calls, 0);
        assert_eq!(guard.0.borrow().check_calls, 0);
        assert_eq!(scheduler.queue_len(), 1);
    }

    #[test]
    fn restore_from_server_delegates_to_the_guard_and_resumes() {
        let (scheduler, source, runner) = make_scheduler(None);
        let guard = FakeGuard::default();
        scheduler.set_guard(Some(Box::new(guard.clone())));
        scheduler.set_delete_alert(DeleteAlert {
            reason: "folder_missing".to_string(),
            message: "The local folder is missing".to_string(),
            can_approve_once: false,
            ..DeleteAlert::default()
        });

        scheduler.restore_from_server();
        assert_eq!(guard.0.borrow().restore_calls, 1);
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn a_failed_restore_keeps_the_alert_and_does_not_run() {
        let (scheduler, source, runner) = make_scheduler(None);
        let guard = FakeGuard::default();
        guard.0.borrow_mut().restore_fails = true;
        scheduler.set_guard(Some(Box::new(guard.clone())));
        scheduler.set_delete_alert(DeleteAlert {
            reason: "mass_local_deletion".to_string(),
            can_approve_once: true,
            ..DeleteAlert::default()
        });

        scheduler.restore_from_server();

        assert_eq!(guard.0.borrow().restore_calls, 1);
        assert!(scheduler.delete_alert().is_some());
        assert_eq!(scheduler.state().snapshot().state, AppState::DeleteReview);
        assert_eq!(source.borrow().pending(), 0);
        assert_eq!(runner.0.borrow().start_calls, 0);
    }

    #[test]
    fn successful_run_records_the_guard_baseline() {
        let (scheduler, source, runner) = make_scheduler(None);
        let guard = FakeGuard::default();
        scheduler.set_guard(Some(Box::new(guard.clone())));

        scheduler.request(Trigger::Manual);
        run_idle(&source);
        assert_eq!(guard.0.borrow().record_calls, 0);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(guard.0.borrow().record_calls, 1);
    }

    #[test]
    fn a_failed_run_that_deleted_locally_refreshes_the_baseline() {
        let (scheduler, source, runner) = make_scheduler(None);
        let guard = FakeGuard::default();
        scheduler.set_guard(Some(Box::new(guard.clone())));

        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish_after_deleting(&runner, SyncOutcome::Failed, 3);
        assert_eq!(guard.0.borrow().record_calls, 1);
    }

    #[test]
    fn failed_run_does_not_touch_the_baseline() {
        let (scheduler, source, runner) = make_scheduler(None);
        let guard = FakeGuard::default();
        scheduler.set_guard(Some(Box::new(guard.clone())));

        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Failed);
        assert_eq!(guard.0.borrow().record_calls, 0);
    }

    #[test]
    fn conflict_run_records_the_baseline_like_the_python_successful_result() {
        let (scheduler, source, runner) = make_scheduler(None);
        let guard = FakeGuard::default();
        scheduler.set_guard(Some(Box::new(guard.clone())));

        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Conflict);
        assert_eq!(guard.0.borrow().record_calls, 1);
    }

    // ---- i18n ---------------------------------------------------------------

    #[test]
    fn synchronized_message_translates_from_the_spanish_catalog() {
        // "Synchronized" is the one core state message present in the embedded
        // Spanish catalog (src/util/translations/es.rs); under a Spanish locale
        // the idle state surfaces its translation instead of the source string.
        let (scheduler, source, runner) = make_scheduler(None);
        crate::util::i18n::set_locale(crate::util::i18n::Locale::Spanish);
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
        assert_eq!(scheduler.state().snapshot().message, "Sincronizado");
    }

    #[test]
    fn scheduler_messages_translate_to_spanish() {
        // Every scheduler state message is in the Spanish catalog (the
        // i18n coverage test enforces this for the whole crate); this pins
        // the live behavior for one queued-state message.
        let (scheduler, _source, _runner) = make_scheduler(None);
        crate::util::i18n::set_locale(crate::util::i18n::Locale::Spanish);
        scheduler.request(Trigger::LocalInotify);
        assert_eq!(scheduler.state().snapshot().state, AppState::SyncQueued);
        assert_eq!(
            scheduler.state().snapshot().message,
            "Esperando a que los cambios locales se asienten"
        );
    }

    // ---- environment gates (#40, #41, #45) ---------------------------------

    #[test]
    fn metered_connection_blocks_automatic_but_not_manual_runs() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_metered(true);
        scheduler.request(Trigger::LocalInterval);
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        assert_eq!(
            scheduler.state().snapshot().message,
            "Waiting for an unmetered network connection"
        );
        assert_eq!(runner.0.borrow().start_calls, 0);
        // Manual runs ignore the gate.
        scheduler.request(Trigger::Manual);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    #[test]
    fn leaving_a_metered_network_requeues_blocked_work() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_metered(true);
        scheduler.request(Trigger::RemotePush);
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        assert_eq!(scheduler.queue_len(), 1);
        scheduler.set_metered(false);
        assert_eq!(scheduler.queue_len(), 2);
        assert!(source.borrow().pending() >= 1);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    #[test]
    fn ssid_allowlist_blocks_unknown_networks() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_allowed_ssids(vec!["HomeNet".to_owned()]);
        scheduler.set_active_ssid(Some("CoffeeShop".to_owned()));
        scheduler.request(Trigger::RemotePush);
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        assert_eq!(
            scheduler.state().snapshot().message,
            "Waiting for an allowed Wi-Fi network"
        );
        // Joining an allowed network unblocks it.
        scheduler.set_active_ssid(Some("HomeNet".to_owned()));
        scheduler.request(Trigger::NetworkRestored);
        run_idle(&source);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    #[test]
    fn quiet_hours_block_automatic_runs() {
        let (scheduler, _source, runner) = make_scheduler(None);
        scheduler.set_quiet_hours(around_now());
        scheduler.request(Trigger::RemotePush);
        assert_eq!(scheduler.state().snapshot().state, AppState::Offline);
        assert_eq!(
            scheduler.state().snapshot().message,
            "Quiet hours: synchronization is suspended"
        );
        assert_eq!(runner.0.borrow().start_calls, 0);
    }

    #[test]
    fn time_in_window_handles_simple_and_overnight_ranges() {
        assert!(time_in_window("10:00", "08:00", "18:00"));
        assert!(!time_in_window("19:00", "08:00", "18:00"));
        // Overnight window crossing midnight.
        assert!(time_in_window("23:30", "22:00", "06:30"));
        assert!(time_in_window("02:00", "22:00", "06:30"));
        assert!(!time_in_window("12:00", "22:00", "06:30"));
        // Degenerate values never match.
        assert!(!time_in_window("12:00", "bad", "06:30"));
    }

    /// Issue #184: the backoff table mirrors the official client's
    /// `scheduleFolder` delays (10/30/60s) based on consecutive failures.
    #[test]
    fn failure_backoff_seconds_matches_the_terminal_delays() {
        assert_eq!(failure_backoff_seconds(0), 0);
        assert_eq!(failure_backoff_seconds(2), 0);
        assert_eq!(failure_backoff_seconds(3), 10);
        assert_eq!(failure_backoff_seconds(4), 10);
        assert_eq!(failure_backoff_seconds(5), 30);
        assert_eq!(failure_backoff_seconds(6), 30);
        assert_eq!(failure_backoff_seconds(7), 60);
        assert_eq!(failure_backoff_seconds(100), 60);
    }

    /// Issue #185: when the account's push channel is ready, a periodic
    /// remote-interval poll is dropped instead of queuing a full sync.
    #[test]
    fn remote_interval_is_dropped_while_push_is_ready() {
        let (scheduler, source, _runner) = make_scheduler(None);
        scheduler.set_remote_push_ready(true);
        scheduler.request(Trigger::RemoteInterval);
        assert!(source.borrow().pending() == 0, "no start was scheduled");
        assert_eq!(scheduler.queue_len(), 0, "the interval was not queued");
        // Disabling push readiness lets the interval through again.
        scheduler.set_remote_push_ready(false);
        scheduler.request(Trigger::RemoteInterval);
        assert!(
            source.borrow().pending() >= 1,
            "interval now schedules a run"
        );
    }

    /// Issue #309: releasing a permit schedules the oldest waiter through an
    /// idle callback. A new run from the busy folder must not acquire the free
    /// permit before that callback gets its turn.
    #[test]
    fn new_run_cannot_overtake_an_existing_permit_waiter() {
        let permit = SyncPermit::try_new(1).unwrap();
        let (busy, source_busy, runner_busy) = make_scheduler(Some(permit.clone()));
        let (queued, source_queued, runner_queued) = make_scheduler(Some(permit.clone()));

        busy.request(Trigger::Manual);
        run_idle(&source_busy);
        assert_eq!(runner_busy.0.borrow().start_calls, 1);

        queued.request(Trigger::Manual);
        run_idle(&source_queued);
        assert_eq!(runner_queued.0.borrow().start_calls, 0);

        finish(&runner_busy, SyncOutcome::Success);
        assert_eq!(source_queued.borrow().pending(), 1);

        run_idle(&source_busy); // cooldown elapsed
        busy.request(Trigger::LocalInotify);
        run_idle(&source_busy); // debounce elapsed -> start idle armed

        // A different ready callback may run before the waiter's idle. The
        // busy folder must join the FIFO instead of taking its released slot.
        run_idle(&source_busy);
        assert!(permit.available());
        assert_eq!(runner_busy.0.borrow().start_calls, 1);
        assert_eq!(queued.queue_len(), 1);
        run_idle(&source_queued);

        assert_eq!(
            runner_queued.0.borrow().start_calls,
            1,
            "the existing waiter must run before the busy folder's follow-up"
        );
        assert_eq!(runner_busy.0.borrow().start_calls, 1);

        finish(&runner_queued, SyncOutcome::Success);
        run_idle(&source_busy);
        assert_eq!(runner_busy.0.borrow().start_calls, 2);
    }

    /// Issue #197: a permit waiter that wakes up but cannot start must pass
    /// the turn on. Reproduction: `first` holds the permit; `second` queues
    /// behind it and registers a SECOND waiter (a new trigger while queued
    /// re-enters `schedule_start` -> `begin_run`); `third` waits behind both.
    /// When `first` releases, `second` runs and finishes; its release wakes
    /// `second`'s leftover waiter, whose start finds an empty queue. Without
    /// the propagation that release is swallowed and `third` stays queued
    /// forever (the tray shows syncing with nothing running).
    #[test]
    fn aborted_permit_waiter_passes_the_turn_to_the_next_folder() {
        let permit = SyncPermit::try_new(1).unwrap();
        let (first, source_first, runner_first) = make_scheduler(Some(permit.clone()));
        let (second, source_second, runner_second) = make_scheduler(Some(permit.clone()));
        let (third, source_third, runner_third) = make_scheduler(Some(permit.clone()));

        // `first` holds the permit.
        first.request(Trigger::Manual);
        run_idle(&source_first);
        assert_eq!(runner_first.0.borrow().start_calls, 1);

        // `second` queues behind it (first waiter registered).
        second.request(Trigger::Manual);
        run_idle(&source_second);
        assert_eq!(second.state().snapshot().state, AppState::SyncQueued);

        // A second trigger while queued registers another waiter for
        // `second` (the queue coalesces, but begin_run runs again).
        second.request(Trigger::Manual);
        run_idle(&source_second);

        // `third` waits behind `second`.
        third.request(Trigger::Manual);
        run_idle(&source_third);
        assert_eq!(third.state().snapshot().state, AppState::SyncQueued);

        // `first` finishes: the release wakes `second`'s first waiter, which
        // runs and finishes.
        finish(&runner_first, SyncOutcome::Success);
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 1);
        finish(&runner_second, SyncOutcome::Success);

        // The leftover waiter of `second` wakes, cannot start (empty queue)
        // and must pass the turn to `third`.
        let second_ids = source_second.borrow().ids();
        for id in second_ids {
            fire_timer(&source_second, id);
        }
        run_idle(&source_third);
        assert_eq!(
            runner_third.0.borrow().start_calls,
            1,
            "third must start on the propagated release"
        );
        finish(&runner_third, SyncOutcome::Success);

        // Nobody stays queued forever.
        assert_eq!(first.state().snapshot().state, AppState::IdleOk);
        assert_eq!(second.state().snapshot().state, AppState::IdleOk);
        assert_eq!(third.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #371: not a credential problem, and over as soon as the other
    /// folder leaves the configuration.
    #[test]
    fn a_folder_configured_twice_shows_an_error_and_retries_when_the_settings_change() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.configuration_changed();
        assert_eq!(source.borrow().pending(), 0, "nothing to retry");
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        finish(&runner, SyncOutcome::NetworkError);
        run_idle(&source);
        finish(&runner, SyncOutcome::ConfiguredTwice);

        let snapshot = scheduler.state().snapshot();
        assert_eq!(snapshot.state, AppState::Error);
        assert_eq!(
            snapshot.message,
            t("This local folder is configured twice. Remove one of them.")
        );
        assert!(!scheduler.auth_required());
        assert!(!scheduler.keyring_locked());

        scheduler.configuration_changed();
        run_idle(&source);
        assert_eq!(runner.0.borrow().start_calls, 3);
        finish(&runner, SyncOutcome::Success);
        assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
    }

    /// Issue #396: neither a rejected password nor a network problem. Nothing
    /// retries on its own, and the next run that goes well clears it.
    #[test]
    fn another_user_has_its_own_error_until_the_right_one_is_back() {
        for back in [Some(Trigger::RemoteInterval), None] {
            let (scheduler, source, runner) = make_scheduler(None);
            scheduler.request(Trigger::Startup);
            run_idle(&source);
            finish(&runner, SyncOutcome::AnotherUser);
            drain(&source);

            assert_eq!(runner.0.borrow().start_calls, 1, "it does not retry");
            let snapshot = scheduler.state().snapshot();
            assert_eq!(snapshot.state, AppState::AnotherUser);
            assert!(snapshot.message.contains("belongs to another user"));
            assert!(!scheduler.auth_required());

            match back {
                Some(trigger) => scheduler.request(trigger),
                None => scheduler.credentials_renewed(),
            }
            run_idle(&source);
            assert_eq!(runner.0.borrow().start_calls, 2);
            finish(&runner, SyncOutcome::Success);
            drain(&source);
            assert_eq!(scheduler.state().snapshot().state, AppState::IdleOk);
        }
    }

    fn drain(source: &Rc<RefCell<FakeTimeoutSource>>) {
        let ids = source.borrow().ids();
        for id in ids {
            fire_timer(source, id);
        }
    }

    fn around_now() -> Option<(String, String)> {
        Some(window_around(minute_of_day()))
    }

    #[test]
    fn returning_to_an_allowed_network_starts_the_held_run() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_allowed_ssids(vec!["HomeNet".to_owned()]);
        scheduler.set_online(false);
        scheduler.set_active_ssid(None);
        // The order the runtime uses: availability first, then the name.
        scheduler.set_online(true);
        scheduler.set_active_ssid(Some("HomeNet".to_owned()));
        drain(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn allowing_the_current_network_starts_the_held_run() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_allowed_ssids(vec!["Office".to_owned()]);
        scheduler.set_active_ssid(Some("HomeNet".to_owned()));
        scheduler.request(Trigger::RemotePush);
        scheduler.set_allowed_ssids(vec!["Office".to_owned(), "HomeNet".to_owned()]);
        drain(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn removing_quiet_hours_starts_the_held_run() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_quiet_hours(around_now());
        scheduler.request(Trigger::RemotePush);
        scheduler.set_quiet_hours(None);
        drain(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn a_run_held_by_quiet_hours_starts_when_the_timer_fires() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_quiet_hours(around_now());
        scheduler.request(Trigger::RemotePush);
        scheduler.request(Trigger::RemotePush);
        assert_eq!(source.borrow().pending(), 1, "one timer for the window");
        // The window is over by the time the timer fires.
        scheduler.inner.borrow_mut().quiet_hours = None;
        drain(&source); // end of window -> idle armed
        drain(&source); // idle -> start
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn stopping_cancels_the_quiet_hours_timer() {
        let (scheduler, source, _runner) = make_scheduler(None);
        scheduler.set_quiet_hours(around_now());
        scheduler.request(Trigger::RemotePush);
        scheduler.stop();
        assert_eq!(source.borrow().pending(), 0);
    }

    #[test]
    fn the_quiet_hours_timer_reaches_the_end_of_the_window() {
        let secs = |now, second, end| until_hhmm(now, second, end).map(|d| d.as_secs());
        assert_eq!(secs("23:30", 0, "07:00"), Some(7 * 3600 + 30 * 60 + 1));
        assert_eq!(secs("06:59", 59, "07:00"), Some(2));
        assert_eq!(secs("06:59", 0, "bad"), None);
    }

    #[test]
    fn a_paused_folder_does_not_stay_offline_when_the_network_returns() {
        let (scheduler, _source, _runner) = make_scheduler(None);
        scheduler.set_user_paused(true);
        scheduler.set_online(false);
        scheduler.set_online(true);
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedUser);
    }

    #[test]
    fn leaving_battery_pause_shows_the_remaining_user_pause() {
        let (scheduler, _source, _runner) = make_scheduler(None);
        scheduler.set_user_paused(true);
        scheduler.set_battery_paused(true);
        scheduler.set_battery_paused(false);
        assert_eq!(scheduler.state().snapshot().state, AppState::PausedUser);
    }

    /// Like `drain`, but skips the timers cancelled by an earlier one.
    fn drain_live(source: &Rc<RefCell<FakeTimeoutSource>>) {
        let ids = source.borrow().ids();
        for id in ids {
            if source.borrow().has(id) {
                fire_timer(source, id);
            }
        }
    }

    fn hhmm(minute_of_day: i32) -> String {
        let at = minute_of_day.rem_euclid(24 * 60);
        format!("{:02}:{:02}", at / 60, at % 60)
    }

    fn minute_of_day() -> i32 {
        let now = glib::DateTime::now_local().unwrap();
        now.hour() * 60 + now.minute()
    }

    fn minutes_from_now(offset: i32) -> String {
        hhmm(minute_of_day() + offset)
    }

    fn window_around(minute: i32) -> (String, String) {
        (hhmm(minute - 120), hhmm(minute + 120))
    }

    fn already_over() -> Option<(String, String)> {
        Some((minutes_from_now(-120), minutes_from_now(-60)))
    }

    /// Runs started once the gate has closed and opened again over an
    /// unreachable server.
    fn runs_after_gated_probe(close: impl Fn(&Scheduler), open: impl Fn(&Scheduler)) -> usize {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_active_ssid(Some("HomeNet".to_owned()));
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        finish(&runner, SyncOutcome::NetworkError);
        close(&scheduler);
        drain_live(&source); // the server probe fires behind the gate
        open(&scheduler);
        for _ in 0..5 {
            scheduler.request(Trigger::RemoteInterval);
            drain_live(&source);
        }
        let runs = runner.0.borrow().start_calls;
        runs
    }

    #[test]
    fn the_server_probe_survives_quiet_hours() {
        let runs = runs_after_gated_probe(
            |s| s.set_quiet_hours(around_now()),
            |s| s.set_quiet_hours(None),
        );
        assert_eq!(runs, 2, "nothing probes the server again");
    }

    #[test]
    fn the_server_probe_survives_the_end_of_quiet_hours() {
        let runs = runs_after_gated_probe(
            |s| s.set_quiet_hours(around_now()),
            |s| s.inner.borrow_mut().quiet_hours = already_over(),
        );
        assert_eq!(runs, 2, "nothing probes the server again");
    }

    #[test]
    fn the_server_probe_survives_a_wifi_that_is_not_allowed() {
        let runs = runs_after_gated_probe(
            |s| s.set_allowed_ssids(vec!["Office".to_owned()]),
            |s| s.set_allowed_ssids(vec!["HomeNet".to_owned()]),
        );
        assert_eq!(runs, 2, "nothing probes the server again");
    }

    /// The clock jumped past the end (DST, clock set by hand) with the timer
    /// still pending, and then a network change applies the same window again.
    #[test]
    fn reapplying_a_finished_window_keeps_the_held_run() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_quiet_hours(around_now());
        scheduler.request(Trigger::RemotePush);
        assert_eq!(source.borrow().pending(), 1);
        scheduler.inner.borrow_mut().quiet_hours = already_over();
        scheduler.set_quiet_hours(already_over());
        for _ in 0..3 {
            drain_live(&source);
        }
        assert_eq!(runner.0.borrow().start_calls, 1, "held work was forgotten");
    }

    #[test]
    fn the_message_follows_the_remaining_cause() {
        let (scheduler, _source, _runner) = make_scheduler(None);
        scheduler.set_allowed_ssids(vec!["HomeNet".to_owned()]);
        scheduler.set_quiet_hours(around_now());
        scheduler.set_online(false);
        scheduler.set_active_ssid(None);
        scheduler.set_online(true);
        scheduler.set_active_ssid(Some("HomeNet".to_owned()));
        assert_eq!(
            scheduler.state().snapshot().message,
            "Quiet hours: synchronization is suspended"
        );
    }

    #[test]
    fn the_blocking_window_of_the_tests_holds_at_any_time_of_day() {
        for minute in 0..24 * 60 {
            let (start, end) = window_around(minute);
            // The clock may move on by a minute while a test runs.
            for now in [minute, minute + 1] {
                assert!(time_in_window(&hhmm(now), &start, &end), "{}", hhmm(now));
            }
        }
    }

    #[test]
    fn turning_off_skip_metered_starts_the_held_run() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_metered(true);
        scheduler.request(Trigger::RemotePush);
        scheduler.set_skip_metered(false);
        drain_live(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);
    }

    #[test]
    fn a_pause_over_an_unreachable_server_leaves_one_probe() {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.request(Trigger::Startup);
        run_idle(&source);
        finish(&runner, SyncOutcome::NetworkError);
        scheduler.set_user_paused(true);
        drain_live(&source); // the server probe fires during the pause
        scheduler.set_user_paused(false);
        for _ in 0..5 {
            scheduler.request(Trigger::RemoteInterval);
        }
        assert_eq!(source.borrow().pending(), 1, "exactly one probe");
        drain_live(&source);
        assert_eq!(runner.0.borrow().start_calls, 2);
        finish(&runner, SyncOutcome::NetworkError);
        scheduler.stop();
        assert_eq!(
            source.borrow().pending(),
            0,
            "a removed folder keeps no timer"
        );
    }

    /// What happens to a scheduler while its engine runs or while it waits.
    #[derive(Clone, Copy, PartialEq)]
    enum Fate {
        Kept,
        /// Stopped, with another handle keeping it alive (the watcher task).
        Stopped,
        /// Stopped and gone, like a removed folder nothing else refers to.
        Dropped,
    }

    fn apply_fate(scheduler: Scheduler, fate: Fate) -> Option<Scheduler> {
        if fate != Fate::Kept {
            scheduler.stop();
        }
        (fate != Fate::Dropped).then_some(scheduler)
    }

    /// `first` runs with `second` and `third` queued behind it. Its permit must
    /// stay taken until its engine ends, and then wake `second` only.
    fn assert_the_turn_passes_once_after_the_engine_ends(fate: Fate) {
        let permit = SyncPermit::try_new(1).unwrap();
        let (first, source_first, runner_first) = make_scheduler(Some(permit.clone()));
        let (second, source_second, runner_second) = make_scheduler(Some(permit.clone()));
        let (third, source_third, runner_third) = make_scheduler(Some(permit.clone()));
        first.request(Trigger::Manual);
        run_idle(&source_first);
        second.request(Trigger::Manual);
        run_idle(&source_second);
        third.request(Trigger::Manual);
        run_idle(&source_third);

        let _first = apply_fate(first, fate);
        assert!(!permit.available(), "the engine is still running");
        assert_eq!(source_second.borrow().pending(), 0);

        finish(&runner_first, SyncOutcome::Failed);
        assert!(permit.available(), "the ended run kept the permit");
        assert_eq!(source_second.borrow().pending(), 1);
        assert_eq!(source_third.borrow().pending(), 0, "released twice");
        run_idle(&source_second);
        assert_eq!(runner_second.0.borrow().start_calls, 1);
        assert_eq!(runner_third.0.borrow().start_calls, 0);

        finish(&runner_second, SyncOutcome::Success);
        run_idle(&source_third);
        assert_eq!(runner_third.0.borrow().start_calls, 1);
        finish(&runner_third, SyncOutcome::Success);
        assert!(permit.available());
        assert_eq!(permit.waiter_count(), 0);
    }

    #[test]
    fn finished_run_releases_the_permit_once() {
        assert_the_turn_passes_once_after_the_engine_ends(Fate::Kept);
    }

    /// Issue #372: stopping a folder mid-run left the permit taken for good.
    #[test]
    fn stopped_run_releases_the_permit_once_its_engine_ends() {
        assert_the_turn_passes_once_after_the_engine_ends(Fate::Stopped);
    }

    #[test]
    fn dropped_scheduler_releases_the_permit_once_its_engine_ends() {
        assert_the_turn_passes_once_after_the_engine_ends(Fate::Dropped);
    }

    /// `queued` goes away while it waits behind `busy`. The turn it is given
    /// must reach `third`, and a later run must find no phantom waiter.
    fn assert_a_removed_waiter_passes_the_turn(fate: Fate) {
        let permit = SyncPermit::try_new(1).unwrap();
        let (busy, source_busy, runner_busy) = make_scheduler(Some(permit.clone()));
        let (queued, source_queued, runner_queued) = make_scheduler(Some(permit.clone()));
        let (third, source_third, runner_third) = make_scheduler(Some(permit.clone()));
        busy.request(Trigger::Manual);
        run_idle(&source_busy);
        queued.request(Trigger::Manual);
        run_idle(&source_queued);
        third.request(Trigger::Manual);
        run_idle(&source_third);

        let _queued = apply_fate(queued, fate);
        finish(&runner_busy, SyncOutcome::Success);
        run_idle(&source_queued);
        assert_eq!(runner_queued.0.borrow().start_calls, 0);
        assert_eq!(permit.waiter_count(), 1, "only the third folder waits");
        run_idle(&source_third);
        assert_eq!(runner_third.0.borrow().start_calls, 1);
        assert_eq!(permit.waiter_count(), 0);
        assert!(!permit.available());
    }

    #[test]
    fn stopped_waiter_passes_the_turn_to_the_next_folder() {
        assert_a_removed_waiter_passes_the_turn(Fate::Stopped);
    }

    /// Issue #372: with no watcher holding the scheduler, the turn was given to
    /// a folder that no longer existed and nobody passed it on.
    #[test]
    fn dropped_waiter_passes_the_turn_to_the_next_folder() {
        assert_a_removed_waiter_passes_the_turn(Fate::Dropped);
    }

    /// A waiter whose Wi-Fi or quiet hours gate closed gives its turn to the
    /// next folder, and still runs once the gate opens (#372 with #377).
    fn assert_a_gated_waiter_passes_the_turn(
        close: impl Fn(&Scheduler),
        open: impl Fn(&Scheduler),
    ) {
        let permit = SyncPermit::try_new(1).unwrap();
        let (busy, source_busy, runner_busy) = make_scheduler(Some(permit.clone()));
        let (gated, source_gated, runner_gated) = make_scheduler(Some(permit.clone()));
        let (third, source_third, runner_third) = make_scheduler(Some(permit.clone()));
        busy.request(Trigger::Manual);
        run_idle(&source_busy);
        gated.request(Trigger::RemotePush);
        drain_live(&source_gated);
        third.request(Trigger::RemotePush);
        drain_live(&source_third);
        assert_eq!(permit.waiter_count(), 2);

        close(&gated);
        finish(&runner_busy, SyncOutcome::Success);
        drain_live(&source_gated);
        assert_eq!(runner_gated.0.borrow().start_calls, 0);
        assert_eq!(gated.state().snapshot().state, AppState::Offline);
        drain_live(&source_third);
        assert_eq!(runner_third.0.borrow().start_calls, 1, "the turn was lost");

        open(&gated);
        drain_live(&source_gated);
        assert_eq!(runner_gated.0.borrow().start_calls, 0, "one at a time");
        finish(&runner_third, SyncOutcome::Success);
        drain_live(&source_gated);
        assert_eq!(runner_gated.0.borrow().start_calls, 1);
        finish(&runner_gated, SyncOutcome::Success);
        assert!(permit.available());
        assert_eq!(permit.waiter_count(), 0);
    }

    #[test]
    fn a_waiter_held_by_the_wifi_list_passes_the_turn() {
        assert_a_gated_waiter_passes_the_turn(
            |s| s.set_allowed_ssids(vec!["HomeNet".to_owned()]),
            |s| s.set_active_ssid(Some("HomeNet".to_owned())),
        );
    }

    #[test]
    fn a_waiter_held_by_quiet_hours_passes_the_turn() {
        assert_a_gated_waiter_passes_the_turn(
            |s| s.set_quiet_hours(around_now()),
            |s| s.set_quiet_hours(None),
        );
    }

    /// A run leaves work for another one while the gate closes: that work
    /// waits for the gate, and is done once it opens (#411 with #377).
    fn assert_work_left_by_a_run_survives_the_gate(
        close: impl Fn(&Scheduler),
        open: impl Fn(&Scheduler),
    ) {
        let (scheduler, source, runner) = make_scheduler(None);
        scheduler.set_remote_push_ready(true);
        scheduler.request(Trigger::RemotePush);
        drain_live(&source);
        assert_eq!(runner.0.borrow().start_calls, 1);

        close(&scheduler);
        runner.0.borrow_mut().another_sync_needed = true;
        finish(&runner, SyncOutcome::Success);
        drain_live(&source); // cooldown
        drain_live(&source); // start, if anything armed it
        assert_eq!(runner.0.borrow().start_calls, 1, "the gate is closed");
        assert!(scheduler.queue_contains(Trigger::Retry));

        open(&scheduler);
        drain_live(&source); // end of the window, or start
        drain_live(&source);
        assert_eq!(runner.0.borrow().start_calls, 2);
        assert!(runner.0.borrow().reasons[1].contains(&Trigger::Retry));
        finish(&runner, SyncOutcome::Success);
        drain_live(&source); // cooldown
        assert_eq!(source.borrow().pending(), 0);
        assert_eq!(runner.0.borrow().start_calls, 2);
    }

    #[test]
    fn work_left_by_a_run_waits_for_an_allowed_wifi() {
        assert_work_left_by_a_run_survives_the_gate(
            |s| s.set_allowed_ssids(vec!["HomeNet".to_owned()]),
            |s| s.set_active_ssid(Some("HomeNet".to_owned())),
        );
    }

    #[test]
    fn work_left_by_a_run_waits_for_the_end_of_quiet_hours() {
        assert_work_left_by_a_run_survives_the_gate(
            |s| s.set_quiet_hours(around_now()),
            // The window is over by the time the timer fires.
            |s| s.inner.borrow_mut().quiet_hours = None,
        );
    }

    /// A folder with a file the server refuses fails on every run (#416). It
    /// still passes the turn on (#372) and waits for its Wi-Fi (#377).
    #[test]
    fn a_folder_that_fails_every_time_passes_the_turn_and_waits_for_the_gate() {
        let permit = SyncPermit::try_new(1).unwrap();
        let (failing, source_failing, runner_failing) = make_scheduler(Some(permit.clone()));
        let (other, source_other, runner_other) = make_scheduler(Some(permit.clone()));
        for n in 1..=8 {
            failing.request(Trigger::RemotePush);
            drain_live(&source_failing);
            assert_eq!(runner_failing.0.borrow().start_calls, n);
            other.request(Trigger::RemotePush);
            drain_live(&source_other);
            assert_eq!(permit.waiter_count(), 1);

            finish(&runner_failing, SyncOutcome::Failed);
            assert_eq!(failing.state().snapshot().state, AppState::Error);
            drain_live(&source_failing); // cooldown
                                         // Issue #373: a failed run queues its own retry while the budget
                                         // lasts, then parks (no timer) once it is exhausted.
            let self_retry = if n <= FAILURE_RETRY_MAX as usize {
                1
            } else {
                0
            };
            assert_eq!(
                source_failing.borrow().pending(),
                self_retry,
                "the self-retry is armed only within the budget"
            );
            drain_live(&source_other);
            assert_eq!(runner_other.0.borrow().start_calls, n);
            finish(&runner_other, SyncOutcome::Success);
            drain_live(&source_other); // cooldown
        }

        failing.set_allowed_ssids(vec!["HomeNet".to_owned()]);
        failing.request(Trigger::RemotePush);
        drain_live(&source_failing);
        assert_eq!(runner_failing.0.borrow().start_calls, 8);
        assert_eq!(failing.state().snapshot().state, AppState::Offline);
        failing.set_active_ssid(Some("HomeNet".to_owned()));
        drain_live(&source_failing);
        assert_eq!(runner_failing.0.borrow().start_calls, 9);
    }
}

//! [`SyncRunner`] backed by the native engine crate.
//!
//! Runs the reconciliation in-process against the provider's WebDAV API; the
//! app no longer shells out to an external sync binary.

use crate::core::engine_writes::EngineWrites;
use crate::core::exclusions::ExclusionMatcher;
use crate::core::scheduler::{DeleteApproval, SyncOutcome, SyncResult, SyncRunner};
use crate::nextcloud::credentials::{
    lookup_off_thread, CredentialLookup, CredentialSource, KeyringCredentialSource, LOOKUP_LIMIT,
};
use crate::nextcloud::sync_progress::SyncProgress;
use crate::storage::config::{
    expanduser, AccountConfig, ConfigStore, DeleteGuardConfig, FolderConfig, NetworkConfig,
};
use crate::util::i18n::t;
use native_engine::{CancelToken, Engine, EngineConfig, ExitState, Progress, ProgressSink};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// Whether a progress action writes (or removes) a local file, so the engine's
/// own feedback must be ignored by the scheduler (issue #374). Uploads only
/// read the local file and `checking` only walks the tree, so neither counts.
/// Nor does `move`, a rename on the server of a file that already has the new
/// name here (issue #421): an edit saved there is the user's.
fn writes_locally(action: &str) -> bool {
    matches!(action, "download" | "delete" | "mkdir" | "conflict")
}

/// Counts the deletions a run attempted, here or on the server; those on the
/// server are reported before the request, so refused ones count too. A failed
/// run returns no summary, so this is what tells the deletion guard that its
/// baseline may be stale (#276).
struct CountingSink {
    inner: ChannelSink,
    deletions_attempted: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ProgressSink for CountingSink {
    fn event(&self, p: Progress) {
        if p.action == "delete" {
            self.deletions_attempted
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.inner.event(p);
    }
}

struct ChannelSink {
    sender: async_channel::Sender<SyncProgress>,
    local_root: std::path::PathBuf,
    engine_writes: EngineWrites,
}

impl ProgressSink for ChannelSink {
    fn event(&self, p: Progress) {
        // Issue #374: publish the local path this action writes, so the
        // scheduler can tell the engine's own feedback apart from a user edit.
        // The event fires before the transfer, so the path is registered before
        // the watcher sees the resulting file change.
        if writes_locally(&p.action) {
            self.engine_writes.record(self.local_root.join(&p.path));
        }
        let mut progress = SyncProgress::new(p.action, p.path);
        progress.processed = p.processed;
        progress.bytes_done = p.bytes_done;
        progress.bytes_total = p.bytes_total;
        if progress.bytes_total > 0 {
            eprintln!(
                "sync: {} {} ({}/{})",
                progress.action, progress.path, progress.bytes_done, progress.bytes_total
            );
        } else {
            eprintln!("sync: {} {}", progress.action, progress.path);
        }
        // Progress only feeds a label. If nobody reads it fast enough, drop the
        // update: waiting here would stall the transfer itself (#356).
        let _ = self.sender.try_send(progress);
    }
}

pub struct NativeEngineRunner {
    account: AccountConfig,
    folder: FolderConfig,
    network: NetworkConfig,
    progress: async_channel::Sender<SyncProgress>,
    credentials: Option<Arc<dyn CredentialSource>>,
    keyring_limit: Duration,
    config_store: Option<ConfigStore>,
    cancel: CancelToken,
    another_sync_needed: Rc<Cell<bool>>,
    /// Where a disk was mounted or removed, as the last complete run found it.
    left_alone: Rc<RefCell<Vec<String>>>,
    delete_approval: DeleteApproval,
    engine_writes: EngineWrites,
}

impl NativeEngineRunner {
    pub fn new(
        account: AccountConfig,
        folder: FolderConfig,
        network: NetworkConfig,
        progress: async_channel::Sender<SyncProgress>,
    ) -> Self {
        Self {
            account,
            folder,
            network,
            progress,
            credentials: Some(Arc::new(KeyringCredentialSource)),
            keyring_limit: LOOKUP_LIMIT,
            config_store: ConfigStore::new().ok(),
            cancel: CancelToken::new(),
            another_sync_needed: Rc::default(),
            left_alone: Rc::default(),
            delete_approval: DeleteApproval::None,
            engine_writes: EngineWrites::default(),
        }
    }

    pub fn with_credentials(mut self, source: Arc<dyn CredentialSource>) -> Self {
        self.credentials = Some(source);
        self
    }

    /// Share the engine-write registry with the scheduler (issue #374), so the
    /// paths this runner writes are the ones the scheduler ignores.
    pub fn with_engine_writes(mut self, engine_writes: EngineWrites) -> Self {
        self.engine_writes = engine_writes;
        self
    }

    pub fn with_config_store(mut self, store: ConfigStore) -> Self {
        self.config_store = Some(store);
        self
    }

    /// The journals of the other folders of the account, as it is saved now.
    fn sibling_journals(&self) -> Vec<std::path::PathBuf> {
        let saved = self.config_store.as_ref().and_then(|s| s.load().ok());
        let accounts = saved.map(|config| config.accounts).unwrap_or_default();
        accounts
            .iter()
            .find(|account| account.id == self.account.id)
            .unwrap_or(&self.account)
            .folders
            .iter()
            .filter(|folder| folder.id != self.folder.id)
            .map(|folder| native_engine::journal_path(&expanduser(&folder.local_root)))
            .collect()
    }

    fn config(&self, password: &str) -> EngineConfig {
        let mut cfg = EngineConfig::new(
            self.account.provider.into(),
            self.account.server_url.clone(),
            self.account.login_name.clone(),
            password,
            self.folder.local_root.clone(),
            self.folder.remote_path.clone(),
        );
        cfg.space_id = self.folder.space_id.clone();
        cfg.sibling_journals = self.sibling_journals();
        cfg.trust_invalid_certificates =
            self.account.trust_invalid_certificates || self.network.trust_invalid_certificates;
        cfg.proxy = self
            .account
            .custom_proxy
            .clone()
            .or_else(|| self.network.custom_proxy.clone());
        cfg.max_retries = self.account.sync.max_sync_retries.clamp(0, 10) as u32;
        let filters = ExclusionMatcher::for_sync(&self.account.sync);
        cfg.sync_hidden_files = filters.syncs_hidden_files();
        cfg.exclude_patterns = filters.active_patterns().to_vec();
        cfg.delete_guard.enabled = self.account.delete_guard.enabled;
        // The engine guard uses the account's own thresholds, not its own
        // hardcoded defaults, so a limit changed in Settings applies (issue #418).
        cfg.delete_guard.max_delete_ratio =
            self.account.delete_guard.percent_threshold.clamp(1, 100) as f64 / 100.0;
        cfg.delete_guard.min_group = self.account.delete_guard.count_threshold.max(1) as usize;
        // A one-time approval exempts the reviewed paths (or the whole run)
        // from the engine guard, for that run only (issue #418).
        match &self.delete_approval {
            DeleteApproval::None => {}
            DeleteApproval::Paths(paths) => {
                cfg.delete_guard.approved_paths = paths.clone();
            }
            DeleteApproval::All => {
                cfg.delete_guard.enabled = false;
            }
        }
        cfg.conflict_policy = match self.account.sync.conflict_policy {
            crate::storage::config::ConflictPolicy::KeepBoth => {
                native_engine::ConflictPolicy::KeepBoth
            }
            crate::storage::config::ConflictPolicy::KeepNewest => {
                native_engine::ConflictPolicy::KeepNewest
            }
        };
        cfg
    }
}

impl SyncRunner for NativeEngineRunner {
    fn start(
        &mut self,
        reasons: &[crate::core::triggers::Trigger],
        on_finished: Box<dyn FnOnce(SyncResult) + 'static>,
    ) {
        // Two pairs on one local folder would copy the files of each remote
        // to the other. Read on every pass, so that removing one is enough
        // for the other to go on (issue #371).
        if let Some(store) = &self.config_store {
            let refused = match store.is_configured_twice(&self.folder.local_root) {
                Ok(false) => None,
                Ok(true) => Some((SyncOutcome::ConfiguredTwice, None)),
                Err(error) => {
                    eprintln!("sync: could not check the configured folders: {error}");
                    Some((SyncOutcome::Failed, Some(error.to_string())))
                }
            };
            if let Some((outcome, error)) = refused {
                let result = SyncResult {
                    outcome,
                    deletions_attempted: 0,
                    error,
                    server_failure: None,
                };
                glib::spawn_future_local(async move { on_finished(result) });
                return;
            }
        }
        let Some(source) = self.credentials.clone() else {
            glib::spawn_future_local(async move {
                on_finished(SyncResult {
                    outcome: SyncOutcome::Failed,
                    deletions_attempted: 0,
                    error: None,
                    server_failure: None,
                })
            });
            return;
        };
        // Everything the run needs is taken now; the password comes last.
        let mut cfg = self.config("");
        let account = self.account.clone();
        let limit = self.keyring_limit;
        let manual = reasons.contains(&crate::core::triggers::Trigger::Manual);
        let deletions_attempted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sink = CountingSink {
            inner: ChannelSink {
                sender: self.progress.clone(),
                local_root: std::path::PathBuf::from(&self.folder.local_root),
                engine_writes: self.engine_writes.clone(),
            },
            deletions_attempted: std::sync::Arc::clone(&deletions_attempted),
        };
        let cancel = self.cancel.clone();
        let account_id = self.account.id.clone();
        let another_sync_needed = Rc::clone(&self.another_sync_needed);
        another_sync_needed.set(false);
        let left_alone = Rc::clone(&self.left_alone);
        glib::spawn_future_local(async move {
            // Issue #494: off this thread, which draws the window.
            let answer = lookup_off_thread(&source, &account, limit).await;
            let ended = |outcome, error| SyncResult {
                outcome,
                deletions_attempted: 0,
                error,
                server_failure: None,
            };
            // The folder was removed while the keyring was being read.
            if cancel.is_cancelled() {
                return on_finished(ended(SyncOutcome::Failed, None));
            }
            let password = match answer {
                Some(CredentialLookup::Found(password)) => password,
                Some(CredentialLookup::Missing) => {
                    return on_finished(ended(SyncOutcome::NoCredentials, None));
                }
                Some(CredentialLookup::Locked) => {
                    source.request_unlock(&account, manual);
                    return on_finished(ended(SyncOutcome::KeyringLocked, None));
                }
                Some(CredentialLookup::Unavailable) => {
                    return on_finished(ended(SyncOutcome::KeyringUnavailable, None));
                }
                Some(CredentialLookup::Failed(error)) => {
                    eprintln!("keyring: lookup failed: {error}");
                    return on_finished(ended(SyncOutcome::KeyringUnavailable, Some(error)));
                }
                None => {
                    eprintln!("keyring: no answer after {} s", limit.as_secs());
                    let error = t("it did not answer in time").to_string();
                    return on_finished(ended(SyncOutcome::KeyringUnavailable, Some(error)));
                }
            };
            cfg.password = password;
            let engine = Engine::new(cfg);
            let result = gio::spawn_blocking(move || engine.run(&sink, &cancel)).await;
            if let Ok(Ok(summary)) = &result {
                eprintln!(
                    "sync: done actions={} downloaded={} uploaded={} deleted_local={} deleted_remote={} conflicts={} errors={}",
                    summary.actions,
                    summary.downloaded,
                    summary.uploaded,
                    summary.deleted_local,
                    summary.deleted_remote,
                    summary.conflicts,
                    summary.errors
                );
                another_sync_needed.set(summary.another_sync_needed);
            }
            let server_failure = match &result {
                Ok(Ok(summary)) => summary.server_failure,
                Ok(Err(e)) => e.server_failure(false),
                Err(_) => None,
            };
            let (outcome, error) = match result {
                Ok(Ok(summary)) => {
                    let outcome = match summary.exit {
                        ExitState::Success => SyncOutcome::Success,
                        ExitState::Conflict => SyncOutcome::Conflict,
                        ExitState::AuthFailed => SyncOutcome::AuthFailed,
                        ExitState::Failed => SyncOutcome::Failed,
                    };
                    let journal = summary
                        .journal_rebuilt
                        .as_ref()
                        .map(|note| format!("({note})"));
                    let before = left_alone.replace(summary.mounts_changed.clone());
                    let notes: Vec<String> = journal
                        .into_iter()
                        .chain(not_synced_note(&summary, &before))
                        .collect();
                    (outcome, (!notes.is_empty()).then(|| notes.join(" ")))
                }
                Ok(Err(e)) => {
                    let (outcome, error) = classify_error(&e);
                    if error.is_some() {
                        eprintln!(
                            "native engine failed: {}",
                            error.as_deref().unwrap_or_default()
                        );
                    }
                    // The cause says it in words; the raw answer was printed.
                    (outcome, error.filter(|_| server_failure.is_none()))
                }
                Err(e) => {
                    eprintln!("native engine task failed: {e:?}");
                    (SyncOutcome::Failed, Some(format!("{e:?}")))
                }
            };
            // Read again next time, in case the keyring has the right one.
            if matches!(outcome, SyncOutcome::AuthFailed | SyncOutcome::AnotherUser) {
                source.invalidate(&account_id);
            }
            on_finished(SyncResult {
                outcome,
                deletions_attempted: deletions_attempted.load(std::sync::atomic::Ordering::Relaxed),
                error,
                server_failure,
            });
        });
    }

    fn update_login_name(&mut self, login_name: &str) {
        self.account.login_name = login_name.to_owned();
    }

    fn update_sync_config(&mut self, sync: &crate::storage::config::SyncConfig) {
        self.account.sync = sync.clone();
    }

    fn set_delete_approval(&mut self, approval: DeleteApproval) {
        self.delete_approval = approval;
    }

    fn update_delete_guard(&mut self, guard: &DeleteGuardConfig) {
        self.account.delete_guard = guard.clone();
    }

    fn take_another_sync_needed(&mut self) -> bool {
        self.another_sync_needed.take()
    }

    fn folders_left_alone(&self) -> Vec<String> {
        self.left_alone.borrow().clone()
    }

    fn cancel(&mut self) {
        self.cancel.cancel();
    }
}

/// The first entries of a list, for one line of the activity log.
fn listed(items: &[String], shown: usize) -> String {
    let mut text = items[..items.len().min(shown)].join(", ");
    if items.len() > shown {
        text.push_str(", …");
    }
    text
}

/// What to say about folders where a disk was mounted or removed (#506).
pub(crate) fn left_alone_message(folders: &[String]) -> String {
    format!(
        "{} {}",
        t("Not synchronized until the disk that was mounted or removed there is back as it was:"),
        listed(folders, 10)
    )
}

/// The activity-log text naming the folders that could not be listed, what
/// could not be synchronized on either side because of its name, where a disk
/// was mounted or removed, and how much the server has no room for (#388, #389,
/// #451, #506, #391). The folders in `told` were named since the app started.
fn not_synced_note(summary: &native_engine::SyncSummary, told: &[String]) -> Option<String> {
    let mut notes = Vec::new();
    if !summary.unlisted.is_empty() {
        let folders: Vec<String> = summary
            .unlisted
            .iter()
            .map(|(folder, why)| format!("/{folder} [{why}]"))
            .collect();
        notes.push(format!(
            "({} {})",
            t("could not be listed:"),
            listed(&folders, 3)
        ));
    }
    if !summary.not_synced.is_empty() {
        notes.push(format!(
            "({} {}: {})",
            summary.not_synced.len(),
            t("not synchronized, the name cannot be used on this system"),
            listed(&summary.not_synced, 10)
        ));
    }
    if !summary.not_synced_local.is_empty() {
        notes.push(format!(
            "({} {}: {})",
            summary.not_synced_local.len(),
            t("not synchronized, rename them without backslashes or unreadable characters"),
            listed(&summary.not_synced_local, 10)
        ));
    }
    let mut left_alone = summary.mounts_changed.clone();
    left_alone.retain(|folder| !told.contains(folder));
    if !left_alone.is_empty() {
        notes.push(format!("({})", left_alone_message(&left_alone)));
    }
    if !summary.leftovers.is_empty() {
        notes.push(format!(
            "({} {}: {})",
            summary.leftovers.len(),
            t("partial downloads of files no longer on the server, delete them if you do not need them"),
            listed(&summary.leftovers, 10)
        ));
    }
    if summary.over_quota > 0 {
        notes.push(format!(
            "({} {})",
            summary.over_quota,
            t("not uploaded, the storage on the server is full"),
        ));
    }
    if !summary.deletions_held_by.is_empty() {
        notes.push(format!(
            "({} {})",
            t("Some deletions are not applied while these names exist:"),
            listed(&summary.deletions_held_by, 10)
        ));
    }
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// Classify an engine error into an outcome plus, for a real failure, the
/// error text to surface (issue #373).
///
/// Transport failures and reverse-proxy 502/503/504 answers are transient:
/// the account server is unreachable, so they become [`SyncOutcome::NetworkError`]
/// and the scheduler's recovery probe takes over. Everything else is a genuine
/// failure that carries the engine's error text (redacted later by the log).
fn classify_error(error: &native_engine::Error) -> (SyncOutcome, Option<String>) {
    match error {
        native_engine::Error::Auth(_) => (SyncOutcome::AuthFailed, None),
        native_engine::Error::Cancelled => (SyncOutcome::Failed, None),
        native_engine::Error::Transport(_) => (SyncOutcome::NetworkError, None),
        native_engine::Error::Http { status, .. } if matches!(*status, 502..=504) => {
            (SyncOutcome::NetworkError, None)
        }
        // The engine's deletion guard stopped the run: the app raises the same
        // review it would for a mass local deletion (issue #418).
        native_engine::Error::Safety(_) => (SyncOutcome::DeleteGuardBlocked, None),
        native_engine::Error::AnotherUser => (SyncOutcome::AnotherUser, None),
        other => (SyncOutcome::Failed, Some(other.to_string())),
    }
}

#[cfg(test)]
#[path = "../../crates/native-engine/tests/support/mod.rs"]
mod webdav;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::triggers::Trigger;
    use crate::storage::config::{AccountConfig, FolderConfig, NetworkConfig};
    use native_engine::Engine;
    use std::time::Duration;

    #[test]
    fn a_listing_over_ten_mebibytes_gives_the_folder_size() {
        let server = webdav::Server::start();
        let body = format!(
            "<d:multistatus xmlns:d=\"DAV:\"><!--{}--><d:response><d:href>/a</d:href><d:propstat><d:prop><d:getcontentlength>7</d:getcontentlength></d:prop></d:propstat></d:response></d:multistatus>",
            "x".repeat(11 << 20)
        );
        server.answer("PROPFIND", "", 207, body);

        let size =
            crate::nextcloud::api::NextcloudApi::new().remote_size(&server.url, "user", "x", "");
        assert_eq!(size, Ok(Some(7)));
    }

    /// What the run could not do reaches the activity line, not only stderr.
    #[test]
    fn a_folder_that_cannot_be_listed_and_a_held_deletion_reach_the_log() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let server = super::webdav::Server::start();
        server.mkdir("Docs/sub");
        server.write("Docs/sub/a.txt", "a");
        server.write("Docs/gone.txt", "g");
        let root = tempfile::tempdir().unwrap();
        activity_line_of_a_run(&server.url, root.path());

        server.mkdir("Docs/x\\y");
        server.remove("Docs/gone.txt");
        let line = activity_line_of_a_run(&server.url, root.path());
        assert_eq!(
            line.matches("while these names exist: x\\y)").count(),
            1,
            "{line}"
        );

        server.write("Docs/sub/new.txt", "n");
        server.answer(
            "PROPFIND",
            "Docs/sub",
            207,
            "<d:multistatus xmlns:d=\"DAV:\"/>",
        );
        let line = activity_line_of_a_run(&server.url, root.path());
        assert!(line.contains("/sub [bad server response"), "{line}");
        assert!(line.contains("the listing is empty"), "{line}");
    }

    #[test]
    fn names_that_cannot_be_used_are_named_in_the_log() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let mut summary = native_engine::SyncSummary::default();
        assert_eq!(not_synced_note(&summary, &[]), None);
        summary.not_synced = (0..12).map(|i| format!("a\\{i}")).collect();
        summary.deletions_held_by = vec!["docs/a\\b".into()];
        let note = not_synced_note(&summary, &[]).unwrap();
        assert!(note.starts_with("(12 not synchronized"), "{note}");
        assert!(note.contains("a\\9, \u{2026}"), "{note}");
        assert!(
            note.contains("while these names exist: docs/a\\b"),
            "{note}"
        );
    }

    #[test]
    fn local_names_and_a_full_server_are_explained_in_the_log() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let summary = native_engine::SyncSummary {
            not_synced_local: vec!["a\\xF1o.txt".into()],
            over_quota: 3,
            ..Default::default()
        };
        let note = not_synced_note(&summary, &[]).unwrap();
        assert!(note.contains("(1 not synchronized, rename"), "{note}");
        assert!(note.contains(": a\\xF1o.txt)"), "{note}");
        assert!(note.contains("(3 not uploaded, the storage"), "{note}");
    }

    /// Once each time the app starts, and the folder below which nothing was
    /// deleted is named for as long as it lasts.
    #[test]
    fn a_folder_whose_disk_is_gone_reaches_the_log_with_each_start() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let server = super::webdav::Server::start();
        server.mkdir("Docs");
        server.mkdir("Docs/old disk");
        server.write("Docs/old disk/a.txt", "a");
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("old disk/a.txt");
        activity_line_of_a_run(&server.url, root.path());
        assert!(file.exists());
        let db = native_engine::StateDb::open(&root.path().join(".nextsync/state.db")).unwrap();
        db.set_meta("mounts", r#"{"folders":["old disk"]}"#)
            .unwrap();
        drop(db);
        std::fs::remove_file(&file).unwrap();

        let context = glib::MainContext::new();
        let started = || {
            let provider = crate::nextcloud::provider::Provider::Nextcloud;
            let mut account = account(provider, &server.url);
            account.custom_proxy = None;
            let folder = folder(root.path().to_str().unwrap());
            let (tx, _rx) = async_channel::bounded(4);
            let mut runner = NativeEngineRunner::new(account, folder, NetworkConfig::default(), tx)
                .with_credentials(Arc::new(Password));
            runner.config_store = None;
            runner
        };
        let told = |runner: &mut NativeEngineRunner| {
            let note = run_on(&context, runner).error.unwrap_or_default();
            note.contains("is back as it was: old disk)")
        };
        context
            .with_thread_default(|| {
                let mut runner = started();
                assert!(told(&mut runner));
                assert!(!told(&mut runner));
                assert_eq!(runner.folders_left_alone(), ["old disk"]);
                let mut runner = started();
                assert!(told(&mut runner), "after a restart");
                assert!(server.exists("Docs/old disk/a.txt"));

                std::fs::write(&file, "a").unwrap();
                assert!(!told(&mut runner));
                assert!(runner.folders_left_alone().is_empty());
            })
            .unwrap();
    }

    fn account(provider: crate::nextcloud::provider::Provider, url: &str) -> AccountConfig {
        let sync = crate::storage::config::SyncConfig {
            max_sync_retries: 7,
            exclude_patterns_enabled: true,
            exclude_patterns: vec!["*.tmp".into()],
            sync_hidden_files: false,
            ..crate::storage::config::SyncConfig::default()
        };
        AccountConfig {
            id: "acc-test".into(),
            server_url: url.into(),
            login_name: "admin".into(),
            provider,
            sync,
            custom_proxy: Some("http://proxy.invalid:3128".into()),
            trust_invalid_certificates: true,
            ..AccountConfig::default()
        }
    }

    fn folder(local_root: &str) -> FolderConfig {
        FolderConfig {
            id: "folder-test".into(),
            local_root: local_root.into(),
            remote_path: "/Docs".into(),
            space_id: Some("space-1".into()),
            size_confirmed: true,
        }
    }

    struct Password;

    impl CredentialSource for Password {
        fn lookup(&self, _: &AccountConfig) -> CredentialLookup {
            CredentialLookup::Found("secret".into())
        }
    }

    /// One run of the runner: how it ended and whether it asks for one more.
    fn run_once(runner: &mut NativeEngineRunner) -> (SyncOutcome, bool) {
        run_for(runner, &[])
    }

    fn run_for(runner: &mut NativeEngineRunner, reasons: &[Trigger]) -> (SyncOutcome, bool) {
        let context = glib::MainContext::new();
        let outcome = context
            .with_thread_default(|| {
                let done = Rc::new(std::cell::RefCell::new(None));
                let slot = Rc::clone(&done);
                runner.start(
                    reasons,
                    Box::new(move |result| *slot.borrow_mut() = Some(result.outcome)),
                );
                while done.borrow().is_none() {
                    context.iteration(true);
                }
                done.take().unwrap()
            })
            .unwrap();
        (outcome, runner.take_another_sync_needed())
    }

    /// A synchronized `docs/a.txt` that is then edited here while the server
    /// deletes `docs`. With `rejected`, another file was already being skipped.
    fn kept_after_folder_deletion(rejected: bool) {
        let server = super::webdav::Server::start();
        server.mkdir("docs");
        server.write("docs/a.txt", "synced");
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = async_channel::bounded(64);
        let mut acc = AccountConfig {
            server_url: server.url.clone(),
            login_name: "user".into(),
            provider: crate::nextcloud::provider::Provider::Nextcloud,
            ..AccountConfig::default()
        };
        acc.delete_guard.enabled = false;
        let mut local = folder(root.path().to_str().unwrap());
        local.remote_path = String::new();
        local.space_id = None;
        let mut runner = NativeEngineRunner::new(acc, local, NetworkConfig::default(), tx)
            .with_credentials(Arc::new(Password));
        assert_eq!(run_once(&mut runner), (SyncOutcome::Success, false));

        let ending = if rejected {
            std::fs::write(root.path().join("bad.txt"), "bad").unwrap();
            server.fail("PUT", "bad.txt", 400, usize::MAX);
            for _ in 0..4 {
                assert_eq!(run_once(&mut runner), (SyncOutcome::Failed, false));
            }
            SyncOutcome::Failed
        } else {
            SyncOutcome::Success
        };
        std::fs::write(root.path().join("docs/a.txt"), "edited here").unwrap();
        server.remove("docs");

        assert_eq!(run_once(&mut runner), (ending, true), "one more is needed");
        assert!(!server.exists("docs/a.txt"));
        for _ in 0..4 {
            assert_eq!(run_once(&mut runner), (ending, false), "and only one");
        }
        assert_eq!(server.read("docs/a.txt").as_deref(), Some("edited here"));
    }

    #[test]
    fn what_a_deletion_keeps_asks_for_one_more_run() {
        kept_after_folder_deletion(false);
    }

    #[test]
    fn a_skipped_file_does_not_take_the_extra_run_away() {
        kept_after_folder_deletion(true);
    }

    #[test]
    fn config_maps_account_and_network_settings() {
        let (tx, _rx) = async_channel::bounded(4);
        let runner = NativeEngineRunner::new(
            account(
                crate::nextcloud::provider::Provider::OpenCloud,
                "https://cloud.example.com/",
            ),
            folder("/tmp/ignored"),
            NetworkConfig::default(),
            tx,
        );
        let cfg = runner.config("secret");
        assert_eq!(cfg.provider, native_engine::Provider::OpenCloud);
        assert_eq!(cfg.base_url, "https://cloud.example.com");
        assert_eq!(cfg.username, "admin");
        assert_eq!(cfg.remote_path, "/Docs");
        assert_eq!(cfg.space_id.as_deref(), Some("space-1"));
        assert_eq!(cfg.max_retries, 7);
        assert_eq!(cfg.exclude_patterns, vec!["*.tmp".to_string()]);
        assert!(!cfg.sync_hidden_files);
        assert_eq!(cfg.proxy.as_deref(), Some("http://proxy.invalid:3128"));
        assert!(cfg.trust_invalid_certificates);
        assert!(!cfg.dry_run);
    }

    #[test]
    fn sync_config_update_changes_hidden_files_for_the_next_run() {
        let (tx, _rx) = async_channel::bounded(4);
        let mut runner = NativeEngineRunner::new(
            account(
                crate::nextcloud::provider::Provider::OpenCloud,
                "https://cloud.example.com/",
            ),
            folder("/tmp/ignored"),
            NetworkConfig::default(),
            tx,
        );
        let sync = crate::storage::config::SyncConfig {
            sync_hidden_files: true,
            ..crate::storage::config::SyncConfig::default()
        };

        <NativeEngineRunner as crate::core::scheduler::SyncRunner>::update_sync_config(
            &mut runner,
            &sync,
        );

        assert!(runner.config("secret").sync_hidden_files);
    }

    /// Issue #384: the engine leaves out what the scans of the app leave out,
    /// also with patterns that were written to the configuration by hand.
    #[test]
    fn the_engine_gets_the_patterns_of_the_application() {
        let (tx, _rx) = async_channel::bounded(4);
        let mut account = account(
            crate::nextcloud::provider::Provider::Nextcloud,
            "https://cloud.example.com/",
        );
        account.sync.exclude_patterns = ["*", "a/b", "*.tmp"].map(String::from).to_vec();
        for (enabled, wanted) in [(true, &["*.tmp"][..]), (false, &[])] {
            account.sync.exclude_patterns_enabled = enabled;
            let runner = NativeEngineRunner::new(
                account.clone(),
                folder("/tmp/ignored"),
                NetworkConfig::default(),
                tx.clone(),
            );
            assert_eq!(runner.config("secret").exclude_patterns, wanted);
        }
    }

    /// Issue #399: the user name of "Sign in again" goes with its password.
    #[test]
    fn a_new_user_name_reaches_the_engine_on_the_next_run() {
        let (tx, _rx) = async_channel::bounded(4);
        let mut runner = NativeEngineRunner::new(
            account(
                crate::nextcloud::provider::Provider::Nextcloud,
                "https://cloud.example.com/",
            ),
            folder("/tmp/ignored"),
            NetworkConfig::default(),
            tx,
        );

        crate::core::scheduler::SyncRunner::update_login_name(&mut runner, "bob");

        assert_eq!(runner.config("secret").username, "bob");
    }

    /// Issue #418: turning the guard off in Settings must reach the engine on
    /// the next run, without restarting the app.
    #[test]
    fn delete_guard_update_changes_the_engine_for_the_next_run() {
        let (tx, _rx) = async_channel::bounded(4);
        let mut runner = NativeEngineRunner::new(
            account(
                crate::nextcloud::provider::Provider::OpenCloud,
                "https://cloud.example.com/",
            ),
            folder("/tmp/ignored"),
            NetworkConfig::default(),
            tx,
        );
        assert!(runner.config("secret").delete_guard.enabled);

        let guard = crate::storage::config::DeleteGuardConfig {
            enabled: false,
            count_threshold: 42,
            percent_threshold: 33,
        };
        <NativeEngineRunner as crate::core::scheduler::SyncRunner>::update_delete_guard(
            &mut runner,
            &guard,
        );

        let cfg = runner.config("secret");
        assert!(!cfg.delete_guard.enabled);
        // The account's thresholds feed the engine guard, not its defaults.
        assert_eq!(cfg.delete_guard.min_group, 42);
        assert!((cfg.delete_guard.max_delete_ratio - 0.33).abs() < 1e-9);
    }

    /// Issue #418: a one-time approval reaches the engine config for that run
    /// only, either as the approved paths or as a whole-run exemption.
    #[test]
    fn a_delete_approval_reaches_the_engine_config() {
        let (tx, _rx) = async_channel::bounded(4);
        let mut runner = NativeEngineRunner::new(
            account(
                crate::nextcloud::provider::Provider::OpenCloud,
                "https://cloud.example.com/",
            ),
            folder("/tmp/ignored"),
            NetworkConfig::default(),
            tx,
        );

        // No approval: the guard runs with its default (empty) exemption.
        assert!(runner
            .config("secret")
            .delete_guard
            .approved_paths
            .is_empty());

        runner.set_delete_approval(DeleteApproval::Paths(vec!["a.txt".into()]));
        assert_eq!(
            runner.config("secret").delete_guard.approved_paths,
            vec!["a.txt".to_string()]
        );

        runner.set_delete_approval(DeleteApproval::All);
        assert!(!runner.config("secret").delete_guard.enabled);
    }

    #[test]
    fn channel_sink_forwards_progress_to_the_app_channel() {
        let (tx, rx) = async_channel::bounded(4);
        let sink = ChannelSink {
            sender: tx,
            local_root: std::path::PathBuf::from("/tmp/root"),
            engine_writes: EngineWrites::default(),
        };
        sink.event(native_engine::Progress::new("upload", "Docs/a.txt"));
        let received = rx.try_recv().expect("progress event forwarded");
        assert_eq!(received.action, "upload");
        assert_eq!(received.path, "Docs/a.txt");
        assert!(received.is_operation());
    }

    #[test]
    fn channel_sink_records_the_local_paths_the_engine_writes() {
        // Issue #374: download/delete/mkdir/conflict actions write or remove a
        // local file, so their absolute path is recorded for the scheduler to
        // ignore; upload/checking do not touch the local tree and are not.
        let (tx, _rx) = async_channel::bounded(4);
        let writes = EngineWrites::default();
        let sink = ChannelSink {
            sender: tx,
            local_root: std::path::PathBuf::from("/home/u/Fotos"),
            engine_writes: writes.clone(),
        };
        sink.event(Progress::new("download", "docs/report.txt"));
        sink.event(Progress::new("delete", "docs/old.txt"));
        sink.event(Progress::new("upload", "docs/new.txt"));
        sink.event(Progress::new("move", "docs/renamed.txt"));
        sink.event(Progress::new("checking", "docs/whatever.txt"));
        assert!(writes.contains(std::path::Path::new("/home/u/Fotos/docs/report.txt")));
        assert!(writes.contains(std::path::Path::new("/home/u/Fotos/docs/old.txt")));
        assert!(!writes.contains(std::path::Path::new("/home/u/Fotos/docs/new.txt")));
        assert!(!writes.contains(std::path::Path::new("/home/u/Fotos/docs/renamed.txt")));
        assert!(!writes.contains(std::path::Path::new("/home/u/Fotos/docs/whatever.txt")));
    }

    #[test]
    fn progress_nobody_reads_never_stalls_a_transfer() {
        let (tx, _rx) = async_channel::bounded(4);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let sink = ChannelSink {
                sender: tx,
                local_root: std::path::PathBuf::from("/tmp/root"),
                engine_writes: EngineWrites::default(),
            };
            for n in 0..10 {
                sink.event(Progress::new("download", format!("{n}.txt")));
            }
            let _ = done.send(());
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a full channel must not block the engine");
    }

    /// Runs the native engine through the same config path and progress sink
    /// the app uses. Needs a live server, so it is ignored by default:
    /// `NXS_E2E_NC_URL=http://127.0.0.1:8081 cargo test -- --ignored native_engine_runs`
    #[test]
    #[ignore]
    fn native_engine_runs_through_app_wiring() {
        let url =
            std::env::var("NXS_E2E_NC_URL").unwrap_or_else(|_| "http://127.0.0.1:8081".into());
        let password = std::env::var("NXS_E2E_PASS").unwrap_or_else(|_| "admin1234".into());
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("runner.txt"), b"runner wiring").expect("write file");
        let local = dir.path().to_string_lossy().to_string();

        let (tx, rx) = async_channel::bounded(64);
        let acc = AccountConfig {
            custom_proxy: None, // the config test uses a dead proxy on purpose
            trust_invalid_certificates: false,
            ..account(crate::nextcloud::provider::Provider::Nextcloud, &url)
        };
        let runner = NativeEngineRunner::new(
            acc,
            FolderConfig {
                id: "runner".into(),
                local_root: local.clone(),
                remote_path: format!("/nxs-runner-e2e-{}", std::process::id()),
                space_id: None,
                size_confirmed: true,
            },
            NetworkConfig::default(),
            tx.clone(),
        );
        let cfg = runner.config(&password);
        let summary = Engine::new(cfg)
            .run(
                &ChannelSink {
                    sender: tx,
                    local_root: std::path::PathBuf::from(&local),
                    engine_writes: EngineWrites::default(),
                },
                &native_engine::CancelToken::new(),
            )
            .expect("engine run");
        assert_eq!(summary.exit, native_engine::ExitState::Success);
        assert_eq!(summary.errors, 0);
        assert!(summary.uploaded >= 1, "expected the file to be uploaded");
        let event = rx.try_recv().expect("progress event");
        assert!(!event.action.is_empty());
    }

    struct FixedCredentials(CredentialLookup);

    impl CredentialSource for FixedCredentials {
        fn lookup(&self, _account: &AccountConfig) -> CredentialLookup {
            self.0.clone()
        }
    }

    /// A keyring that answers the same every time and counts what is asked.
    struct CountingCredentials {
        answer: CredentialLookup,
        unlocks: std::sync::atomic::AtomicUsize,
        forgotten: std::sync::Mutex<Vec<String>>,
        manual: std::sync::Mutex<Vec<bool>>,
    }

    impl CredentialSource for CountingCredentials {
        fn lookup(&self, _: &AccountConfig) -> CredentialLookup {
            self.answer.clone()
        }
        fn request_unlock(&self, _: &AccountConfig, manual: bool) {
            self.manual.lock().unwrap().push(manual);
            self.unlocks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn invalidate(&self, account_id: &str) {
            self.forgotten.lock().unwrap().push(account_id.to_string());
        }
    }

    fn counted_run(
        url: &str,
        root: &std::path::Path,
        answer: CredentialLookup,
    ) -> (SyncOutcome, usize, Vec<String>) {
        let source = Arc::new(CountingCredentials {
            answer,
            unlocks: Default::default(),
            forgotten: Default::default(),
            manual: Default::default(),
        });
        let mut account = account(crate::nextcloud::provider::Provider::Nextcloud, url);
        account.custom_proxy = None;
        account.sync.max_sync_retries = 0;
        let (tx, _rx) = async_channel::bounded(4);
        let mut runner = NativeEngineRunner::new(
            account,
            folder(root.to_str().unwrap()),
            NetworkConfig::default(),
            tx,
        )
        .with_credentials(source.clone());
        runner.config_store = None;
        let (outcome, _) = run_once(&mut runner);
        let unlocks = source.unlocks.load(std::sync::atomic::Ordering::SeqCst);
        let forgotten = source.forgotten.lock().unwrap().clone();
        (outcome, unlocks, forgotten)
    }

    /// Issue #397: each keyring trouble ends the run in its own way, and only
    /// a locked one asks for an unlock.
    #[test]
    fn keyring_troubles_end_the_run_apart() {
        let root = tempfile::tempdir().unwrap();
        for (answer, expected, unlocks) in [
            (CredentialLookup::Locked, SyncOutcome::KeyringLocked, 1),
            (
                CredentialLookup::Unavailable,
                SyncOutcome::KeyringUnavailable,
                0,
            ),
            (CredentialLookup::Missing, SyncOutcome::NoCredentials, 0),
        ] {
            let run = counted_run("http://127.0.0.1:1", root.path(), answer);
            assert_eq!((run.0, run.1), (expected, unlocks));
            assert!(run.2.is_empty());
        }
    }

    /// A keyring that only answers once the main loop has moved, and reports
    /// whether it ever did.
    struct SlowKeyring(Arc<std::sync::atomic::AtomicUsize>);

    impl CredentialSource for SlowKeyring {
        fn lookup(&self, _: &AccountConfig) -> CredentialLookup {
            let ticks = || self.0.load(std::sync::atomic::Ordering::SeqCst);
            let start = ticks();
            for _ in 0..200 {
                if ticks() >= start + 3 {
                    return CredentialLookup::Missing;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            CredentialLookup::Unavailable
        }
    }

    /// Issue #494: a slow keyring does not freeze the window.
    #[test]
    fn the_main_loop_keeps_running_while_the_keyring_is_read() {
        let context = glib::MainContext::new();
        let outcome = context
            .with_thread_default(|| {
                let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let beat = ticks.clone();
                let beating = glib::spawn_future_local(async move {
                    loop {
                        glib::timeout_future(Duration::from_millis(5)).await;
                        beat.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
                let (tx, _rx) = async_channel::bounded(4);
                let mut runner = NativeEngineRunner::new(
                    account(
                        crate::nextcloud::provider::Provider::Nextcloud,
                        "http://127.0.0.1:1",
                    ),
                    folder("/nonexistent"),
                    NetworkConfig::default(),
                    tx,
                )
                .with_credentials(Arc::new(SlowKeyring(ticks)));
                runner.config_store = None;
                let done = Rc::new(Cell::new(None));
                let slot = Rc::clone(&done);
                runner.start(&[], Box::new(move |result| slot.set(Some(result.outcome))));
                while done.get().is_none() {
                    context.iteration(true);
                }
                beating.abort();
                done.get().unwrap()
            })
            .unwrap();
        assert_eq!(outcome, SyncOutcome::NoCredentials);
    }

    /// A keyring that answers once the test lets it.
    struct Gated(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);

    impl CredentialSource for Gated {
        fn lookup(&self, _: &AccountConfig) -> CredentialLookup {
            let _ = self.0.lock().unwrap().recv();
            CredentialLookup::Found("secret".into())
        }
    }

    /// Runs one pass on a gated keyring, calling `meanwhile` while it reads.
    fn gated_run(
        url: &str,
        root: &std::path::Path,
        limit: Duration,
        meanwhile: impl FnOnce(&mut NativeEngineRunner, std::sync::mpsc::Sender<()>),
    ) -> SyncResult {
        let (release, gate) = std::sync::mpsc::channel();
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let mut account = account(crate::nextcloud::provider::Provider::Nextcloud, url);
                account.custom_proxy = None;
                let (tx, _rx) = async_channel::bounded(4);
                let mut runner = NativeEngineRunner::new(
                    account,
                    folder(root.to_str().unwrap()),
                    NetworkConfig::default(),
                    tx,
                )
                .with_credentials(Arc::new(Gated(std::sync::Mutex::new(gate))));
                runner.config_store = None;
                runner.keyring_limit = limit;
                let done = Rc::new(std::cell::RefCell::new(None));
                let slot = Rc::clone(&done);
                runner.start(
                    &[],
                    Box::new(move |result| *slot.borrow_mut() = Some(result)),
                );
                meanwhile(&mut runner, release);
                while done.borrow().is_none() {
                    context.iteration(true);
                }
                let result = done.borrow_mut().take().unwrap();
                result
            })
            .unwrap()
    }

    /// Issue #494: a run does not wait for a keyring that hangs.
    #[test]
    fn a_keyring_that_does_not_answer_ends_the_run() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let root = tempfile::tempdir().unwrap();
        let mut held = None;
        let result = gated_run(
            "http://127.0.0.1:1",
            root.path(),
            Duration::from_millis(50),
            |_, release| held = Some(release),
        );
        assert_eq!(result.outcome, SyncOutcome::KeyringUnavailable);
        assert_eq!(result.error.as_deref(), Some("it did not answer in time"));
        crate::util::i18n::reset_locale();
    }

    /// Issue #494: the limit a run really gets. The other tests shorten it.
    #[test]
    fn a_run_waits_thirty_seconds_for_the_keyring() {
        let (tx, _rx) = async_channel::bounded(4);
        let runner = NativeEngineRunner::new(
            account(
                crate::nextcloud::provider::Provider::Nextcloud,
                "http://127.0.0.1:1",
            ),
            folder("/nonexistent"),
            NetworkConfig::default(),
            tx,
        );
        assert_eq!(runner.keyring_limit, Duration::from_secs(30));
    }

    /// Issue #494: a folder removed while the keyring is read does not sync.
    #[test]
    fn a_run_cancelled_during_the_lookup_does_not_start_the_engine() {
        let server = super::webdav::Server::start();
        server.mkdir("Docs");
        server.write("Docs/a.txt", "a");
        let root = tempfile::tempdir().unwrap();
        let result = gated_run(&server.url, root.path(), LOOKUP_LIMIT, |runner, release| {
            runner.cancel();
            release.send(()).unwrap();
        });
        assert_eq!(result.outcome, SyncOutcome::Failed);
        assert_eq!(result.error, None);
        // The password never reached the server.
        assert_eq!(server.user_lookups(), 0);
        assert!(!root.path().join("a.txt").exists());
    }

    /// Issue #494: an unexpected keyring error carries its text.
    #[test]
    fn an_unknown_keyring_error_reaches_the_result() {
        let root = tempfile::tempdir().unwrap();
        let mut account = account(
            crate::nextcloud::provider::Provider::Nextcloud,
            "http://127.0.0.1:1",
        );
        account.custom_proxy = None;
        let context = glib::MainContext::new();
        let result = context
            .with_thread_default(|| {
                let (tx, _rx) = async_channel::bounded(4);
                let mut runner = NativeEngineRunner::new(
                    account,
                    folder(root.path().to_str().unwrap()),
                    NetworkConfig::default(),
                    tx,
                )
                .with_credentials(Arc::new(FixedCredentials(
                    CredentialLookup::Failed("bus closed".into()),
                )));
                runner.config_store = None;
                let done = Rc::new(std::cell::RefCell::new(None));
                let slot = Rc::clone(&done);
                runner.start(
                    &[],
                    Box::new(move |result| *slot.borrow_mut() = Some(result)),
                );
                while done.borrow().is_none() {
                    context.iteration(true);
                }
                let result = done.borrow_mut().take().unwrap();
                result
            })
            .unwrap();
        assert_eq!(result.outcome, SyncOutcome::KeyringUnavailable);
        assert_eq!(result.error.as_deref(), Some("bus closed"));
    }

    /// Issue #397: the keyring source is told whether the user asked for the
    /// run, which is what allows another unlock prompt.
    #[test]
    fn a_manual_run_says_so_to_the_keyring() {
        let root = tempfile::tempdir().unwrap();
        let source = Arc::new(CountingCredentials {
            answer: CredentialLookup::Locked,
            unlocks: Default::default(),
            forgotten: Default::default(),
            manual: Default::default(),
        });
        let (tx, _rx) = async_channel::bounded(4);
        let mut runner = NativeEngineRunner::new(
            account(
                crate::nextcloud::provider::Provider::Nextcloud,
                "http://127.0.0.1:1",
            ),
            folder(root.path().to_str().unwrap()),
            NetworkConfig::default(),
            tx,
        )
        .with_credentials(source.clone());
        runner.config_store = None;
        run_for(&mut runner, &[Trigger::Retry]);
        run_for(&mut runner, &[Trigger::Manual]);
        assert_eq!(*source.manual.lock().unwrap(), [false, true]);
    }

    /// Issue #396: a rejected password is read again from the keyring.
    #[test]
    fn a_rejected_password_is_forgotten() {
        let server = super::webdav::Server::start();
        server.mkdir("Docs");
        server.fail("PROPFIND", "Docs", 401, usize::MAX);
        let root = tempfile::tempdir().unwrap();
        let answer = CredentialLookup::Found("old".into());
        let (outcome, _, forgotten) = counted_run(&server.url, root.path(), answer);
        assert_eq!(outcome, SyncOutcome::AuthFailed);
        assert_eq!(forgotten, ["acc-test"]);
    }

    /// Issue #396: so is the one that signs in as another user, as the keyring
    /// may have that of the right one by now.
    #[test]
    fn the_password_of_another_user_is_forgotten() {
        let server = super::webdav::Server::start_for("ana");
        server.mkdir("Docs");
        server.write("Docs/a.txt", "ana");
        let root = tempfile::tempdir().unwrap();
        let run = || {
            let answer = CredentialLookup::Found("secret".into());
            counted_run(&server.url, root.path(), answer)
        };
        let (outcome, _, forgotten) = run();
        assert_eq!((outcome, forgotten.len()), (SyncOutcome::Success, 0));
        server.set_user("eve");
        let (outcome, _, forgotten) = run();
        assert_eq!(outcome, SyncOutcome::AnotherUser);
        assert_eq!(forgotten, ["acc-test"]);
        assert!(root.path().join("a.txt").exists());
    }

    /// Issue #396: a folder whose journal does not say its user is not given
    /// to another one than its siblings, also one added after the start.
    #[test]
    fn a_folder_without_a_user_listens_to_the_rest_of_the_account() {
        let server = super::webdav::Server::start_for("ana");
        server.mkdir("Docs");
        server.write("Docs/a.txt", "ana");
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let mut account = account(crate::nextcloud::provider::Provider::Nextcloud, &server.url);
        account.custom_proxy = None;
        account.id = crate::storage::config::account_id(&server.url, &account.login_name);
        let [old, late] = ["old", "late"].map(|name| {
            let root = dir.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let mut folder = folder(root.to_str().unwrap());
            folder.id = name.into();
            folder
        });
        let secret = || CredentialLookup::Found("secret".into());
        for folder in [&old, &late] {
            assert_eq!(
                pass(&store, &account, folder, secret()),
                SyncOutcome::Success
            );
        }
        let journal = native_engine::journal_path(std::path::Path::new(&late.local_root));
        rusqlite::Connection::open(journal)
            .unwrap()
            .execute("DELETE FROM meta WHERE key = 'user_id'", [])
            .unwrap();
        let mut saved = account.clone();
        saved.folders = vec![old, late.clone()];
        let config = crate::storage::config::Config {
            accounts: vec![saved],
            ..Default::default()
        };
        store.save(&config).unwrap();
        server.remove("Docs");
        server.mkdir("Docs");
        server.write("Docs/b.txt", "eve");
        server.set_user("eve");

        assert_eq!(
            pass(&store, &account, &late, secret()),
            SyncOutcome::AnotherUser
        );
        assert!(std::path::Path::new(&late.local_root)
            .join("a.txt")
            .exists());
    }

    /// One pass of the pair, as the scheduler starts it.
    fn pass(
        store: &ConfigStore,
        account: &AccountConfig,
        folder: &FolderConfig,
        credentials: CredentialLookup,
    ) -> SyncOutcome {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let (tx, _rx) = async_channel::bounded(4);
                let mut runner = NativeEngineRunner::new(
                    account.clone(),
                    folder.clone(),
                    NetworkConfig::default(),
                    tx,
                )
                .with_credentials(Arc::new(FixedCredentials(credentials)))
                .with_config_store(store.clone());
                let outcome = std::rc::Rc::new(std::cell::Cell::new(None));
                let done = outcome.clone();
                runner.start(&[], Box::new(move |result| done.set(Some(result.outcome))));
                while outcome.get().is_none() {
                    context.iteration(true);
                }
                outcome.get().unwrap()
            })
            .unwrap()
    }

    /// One run through the app's runner, as the line it leaves in the log.
    fn activity_line_of_a_run(url: &str, root: &std::path::Path) -> String {
        let mut account = account(crate::nextcloud::provider::Provider::Nextcloud, url);
        account.custom_proxy = None;
        let folder = folder(root.to_str().unwrap());
        let result = run_folder(&account, &folder);
        crate::core::account_runtime::activity_line("me", url, "/f", &result)
    }

    fn run_folder(account: &AccountConfig, folder: &FolderConfig) -> SyncResult {
        run_with(account, folder, DeleteApproval::None)
    }

    fn run_approved(account: &AccountConfig, folder: &FolderConfig) -> SyncResult {
        run_with(account, folder, DeleteApproval::All)
    }

    fn run_with(
        account: &AccountConfig,
        folder: &FolderConfig,
        approval: DeleteApproval,
    ) -> SyncResult {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let (tx, _rx) = async_channel::bounded(4);
                let mut runner = NativeEngineRunner::new(
                    account.clone(),
                    folder.clone(),
                    NetworkConfig::default(),
                    tx,
                )
                .with_credentials(Arc::new(Password));
                runner.config_store = None;
                runner.set_delete_approval(approval);
                run_on(&context, &mut runner)
            })
            .unwrap()
    }

    fn run_on(context: &glib::MainContext, runner: &mut NativeEngineRunner) -> SyncResult {
        let done = Rc::new(RefCell::new(None));
        let slot = Rc::clone(&done);
        runner.start(
            &[],
            Box::new(move |result| *slot.borrow_mut() = Some(result)),
        );
        while done.borrow().is_none() {
            context.iteration(true);
        }
        let result = done.borrow_mut().take().unwrap();
        result
    }

    /// Issue #507: the count includes the server deletions the run only asked
    /// for, and refreshing the guard baseline on it is still right: what the
    /// server kept stays missing, what it removed is not asked about again.
    #[test]
    fn refused_deletions_stay_in_the_guard_baseline() {
        use crate::core::delete_guard::{DeleteGuard, DeleteGuardManifest};
        for (refused, still_asked) in [(11, Some(11)), (1, None)] {
            let server = super::webdav::Server::start();
            server.mkdir("Docs");
            let names: Vec<String> = (0..60).map(|i| format!("f{i:02}.txt")).collect();
            for name in &names {
                server.write(&format!("Docs/{name}"), name);
            }
            let root = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let mut account = account(crate::nextcloud::provider::Provider::Nextcloud, &server.url);
            account.custom_proxy = None;
            account.sync.max_sync_retries = 0;
            let folder = folder(root.path().to_str().unwrap());
            let guard = DeleteGuard::new(
                "pair".into(),
                root.path(),
                ExclusionMatcher::new([""; 0], false),
                DeleteGuardConfig::default(),
                DeleteGuardManifest::new(state.path().join("manifest.json")),
            );
            assert_eq!(run_folder(&account, &folder).outcome, SyncOutcome::Success);
            assert!(guard.record_current());

            for (i, name) in names.iter().take(12).enumerate() {
                std::fs::remove_file(root.path().join(name)).unwrap();
                if i < refused {
                    server.fail("DELETE", &format!("Docs/{name}"), 500, 1);
                }
            }
            // The user approved the review, so the engine runs the deletions.
            let result = run_approved(&account, &folder);
            assert_eq!(result.outcome, SyncOutcome::Failed);
            assert_eq!(result.deletions_attempted, 12);
            assert!(guard.record_deletions());
            assert_eq!(
                guard.check().map(|alert| alert.missing_paths.len()),
                still_asked
            );
        }
    }

    /// Issue #478: one refused upload and a run cut short by the server both
    /// carry the HTTP status, without the text of the answer.
    #[test]
    fn a_server_error_reaches_the_result_of_the_run() {
        let server = super::webdav::Server::start();
        server.mkdir("Docs");
        server.write("Docs/b.txt", "b");
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "a").unwrap();
        let mut account = account(crate::nextcloud::provider::Provider::Nextcloud, &server.url);
        account.login_name = "user".into();
        account.custom_proxy = None;
        account.sync.max_sync_retries = 0;
        let folder = folder(root.path().to_str().unwrap());
        let assert_failure = |saving| {
            let result = run_folder(&account, &folder);
            assert_eq!(result.outcome, SyncOutcome::Failed);
            let failure = result.server_failure.expect("a server error");
            assert_eq!((failure.status, failure.saving), (500, saving));
        };
        server.fail("PUT", "Docs/a.txt", 500, 1);
        assert_failure(true);
        std::fs::remove_file(root.path().join("b.txt")).unwrap();
        server.fail("DELETE", "Docs/b.txt", 500, 1);
        assert_failure(true);

        let result = run_folder(&account, &folder);
        assert_eq!(result.outcome, SyncOutcome::Success);
        assert_eq!(result.server_failure, None);

        server.fail("PROPFIND", "Docs", 500, usize::MAX);
        assert_failure(false);
    }

    /// Issue #478: a server under maintenance keeps its code too.
    #[test]
    fn an_unavailable_server_reaches_the_result_with_its_code() {
        let server = super::webdav::Server::start();
        server.mkdir("Docs");
        server.fail("PROPFIND", "Docs", 503, usize::MAX);
        let root = tempfile::tempdir().unwrap();
        let mut account = account(crate::nextcloud::provider::Provider::Nextcloud, &server.url);
        account.custom_proxy = None;
        let result = run_folder(&account, &folder(root.path().to_str().unwrap()));
        assert_eq!(result.outcome, SyncOutcome::NetworkError);
        assert_eq!(result.server_failure.map(|f| f.status), Some(503));
    }

    /// Issue #467: the run that rebuilt the journal says so in the activity log.
    #[test]
    fn a_rebuilt_journal_reaches_the_activity_log() {
        let server = super::webdav::Server::start();
        server.mkdir("Docs");
        server.write("Docs/a.txt", "a");
        let root = tempfile::tempdir().unwrap();
        let run = || activity_line_of_a_run(&server.url, root.path());
        assert!(!run().contains("history"));

        // The index of the entries, emptied behind the back of the table.
        let journal = rusqlite::Connection::open(native_engine::journal_path(root.path())).unwrap();
        journal
            .execute_batch(
                "CREATE TABLE empty(path TEXT PRIMARY KEY);
                 PRAGMA writable_schema = ON;
                 UPDATE sqlite_schema SET rootpage = (SELECT rootpage FROM sqlite_schema
                     WHERE name = 'sqlite_autoindex_empty_1')
                     WHERE name = 'sqlite_autoindex_entries_1';
                 PRAGMA writable_schema = RESET;",
            )
            .unwrap();
        drop(journal);

        let line = run();
        assert!(
            line.ends_with(
                "(the synchronization history was damaged and has been rebuilt. \
                 Files deleted recently may come back)"
            ),
            "{line}"
        );
        assert!(!run().contains("history"));
    }

    /// Issue #371: settings written before the check on adding a folder may
    /// hold the same one several times, in one account or in two.
    #[test]
    fn a_folder_configured_twice_does_not_sync_until_one_is_removed() {
        let server = super::webdav::Server::start();
        for dir in ["a", "b", "c"] {
            server.mkdir(dir);
            server.write(&format!("{dir}/{dir}.txt"), dir);
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Docs");
        let link = dir.path().join("link");
        let journal = native_engine::journal_path(&root);
        let db = native_engine::StateDb::open(&journal).unwrap();
        db.set_meta("marker", "1").unwrap();
        drop(db);
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let before = std::fs::read(&journal).unwrap();
        let pair = |local: &std::path::Path, remote: &str| FolderConfig {
            id: String::new(),
            local_root: local.to_str().unwrap().into(),
            remote_path: remote.into(),
            space_id: None,
            size_confirmed: true,
        };
        let user = |login: &str, folders| AccountConfig {
            server_url: server.url.clone(),
            login_name: login.into(),
            folders,
            ..AccountConfig::default()
        };
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        store
            .save(&crate::storage::config::Config {
                accounts: vec![
                    user("user", vec![pair(&root, "/a"), pair(&link, "/b")]),
                    user("other", vec![pair(&root, "/c")]),
                ],
                ..Default::default()
            })
            .unwrap();
        let accounts = store.load().unwrap().accounts;
        let password = || CredentialLookup::Found("secret".into());

        for account in &accounts {
            for folder in &account.folders {
                for credentials in [password(), CredentialLookup::Missing] {
                    assert_eq!(
                        pass(&store, account, folder, credentials),
                        SyncOutcome::ConfiguredTwice
                    );
                }
            }
        }
        assert_eq!(server.take_log(), Vec::<String>::new());
        assert_eq!(std::fs::read(&journal).unwrap(), before);
        assert!(!journal.with_file_name("state.db.previous").exists());

        let (first, second) = (&accounts[0].folders[0], &accounts[0].folders[1]);
        store.remove_folder(&accounts[0].id, &second.id).unwrap();
        assert_eq!(
            pass(&store, &accounts[0], first, password()),
            SyncOutcome::ConfiguredTwice,
            "the other account still has it"
        );
        store.remove_account(&accounts[1].id).unwrap();
        assert_eq!(
            pass(&store, &accounts[0], first, password()),
            SyncOutcome::Success
        );
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "a");
        assert!(!root.join("b.txt").exists() && !root.join("c.txt").exists());
    }

    /// Issue #380: an account set up with an email reaches the folder of its
    /// user id, and goes on with the same ids and the same journal.
    #[test]
    fn an_account_signed_in_by_email_syncs_without_signing_in_again() {
        let server = super::webdav::Server::start_for("alice");
        server.write("a.txt", "a");
        let root = tempfile::tempdir().unwrap();
        let mut local = folder(root.path().to_str().unwrap());
        local.remote_path = String::new();
        local.space_id = None;
        let account = AccountConfig {
            server_url: server.url.clone(),
            login_name: "alice@example.com".into(),
            ..AccountConfig::default()
        };
        let (tx, _rx) = async_channel::bounded(64);
        let mut runner = NativeEngineRunner::new(account, local, NetworkConfig::default(), tx)
            .with_credentials(Arc::new(Password));

        assert_eq!(run_once(&mut runner), (SyncOutcome::Success, false));
        assert_eq!(run_once(&mut runner), (SyncOutcome::Success, false));

        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "a"
        );
        let journal = root.path().join(".nextsync/state.db");
        let identity = native_engine::StateDb::open(&journal)
            .unwrap()
            .get_meta("identity")
            .unwrap();
        let login = native_engine::account_identity(&server.url, "alice@example.com");
        assert!(identity.is_some_and(|identity| identity.contains(&login)));
        assert!(!journal.with_file_name("state.db.previous").exists());
    }

    /// Issue #373: transport failures and reverse-proxy 502/503/504 answers are
    /// transient (the server is unreachable), so they map to `NetworkError`;
    /// every other engine error stays a `Failed` carrying its error text.
    #[test]
    fn engine_errors_map_to_network_error_or_a_failed_result_with_text() {
        let http = |status| native_engine::Error::Http {
            status,
            url: "https://cloud.example.com/".to_string(),
            body: String::new(),
        };
        assert_eq!(
            classify_error(&native_engine::Error::Transport("timeout".into())),
            (SyncOutcome::NetworkError, None)
        );
        assert_eq!(
            classify_error(&http(502)),
            (SyncOutcome::NetworkError, None)
        );
        assert_eq!(
            classify_error(&http(503)),
            (SyncOutcome::NetworkError, None)
        );
        assert_eq!(
            classify_error(&http(504)),
            (SyncOutcome::NetworkError, None)
        );

        // A plain 500 is a real failure, not a gateway answer.
        let (outcome, error) = classify_error(&http(500));
        assert_eq!(outcome, SyncOutcome::Failed);
        assert_eq!(
            error.as_deref(),
            Some("http 500 for https://cloud.example.com/: ")
        );

        // A safety abort (the deletion guard) raises a deletion review instead
        // of a bare failure (issue #418).
        assert_eq!(
            classify_error(&native_engine::Error::AnotherUser),
            (SyncOutcome::AnotherUser, None)
        );
        let (outcome, error) = classify_error(&native_engine::Error::Safety("mass delete".into()));
        assert_eq!(outcome, SyncOutcome::DeleteGuardBlocked);
        assert_eq!(error, None);

        assert_eq!(
            classify_error(&native_engine::Error::Auth("bad".into())),
            (SyncOutcome::AuthFailed, None)
        );
    }
}

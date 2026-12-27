//! [`SyncRunner`] backed by the native engine crate.
//!
//! Runs the reconciliation in-process against the provider's WebDAV API; the
//! app no longer shells out to an external sync binary.

use crate::core::scheduler::{SyncOutcome, SyncRunner};
use crate::nextcloud::credentials::{CredentialLookup, CredentialSource, KeyringCredentialSource};
use crate::nextcloud::sync_progress::SyncProgress;
use crate::storage::config::{AccountConfig, FolderConfig, NetworkConfig};
use native_engine::{
    CancelToken, Engine, EngineConfig, ExitState, Progress, ProgressSink, Provider,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../crates/native-engine/tests/support/mod.rs"]
mod fake_server;

/// Counts the deletions the run applied locally. A failed run returns no
/// summary, so this is the only signal the deletion guard can use to tell a
/// local deletion caused by the server from a truncated local scan (#276).
struct CountingSink {
    inner: ChannelSink,
    deleted_local: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ProgressSink for CountingSink {
    fn event(&self, p: Progress) {
        if p.action == "delete" {
            self.deleted_local
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.inner.event(p);
    }
}

struct ChannelSink(async_channel::Sender<SyncProgress>);

impl ProgressSink for ChannelSink {
    fn event(&self, p: Progress) {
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
        let _ = self.0.try_send(progress);
    }
}

pub struct NativeEngineRunner {
    account: AccountConfig,
    folder: FolderConfig,
    network: NetworkConfig,
    progress: async_channel::Sender<SyncProgress>,
    credentials: Option<Arc<dyn CredentialSource>>,
    cancel: CancelToken,
    another_sync_needed: Rc<Cell<bool>>,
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
            cancel: CancelToken::new(),
            another_sync_needed: Rc::default(),
        }
    }

    pub fn with_credentials(mut self, source: Arc<dyn CredentialSource>) -> Self {
        self.credentials = Some(source);
        self
    }

    fn config(&self, password: &str) -> EngineConfig {
        let mut cfg = EngineConfig::new(
            match self.account.provider {
                crate::nextcloud::provider::Provider::OpenCloud => Provider::OpenCloud,
                crate::nextcloud::provider::Provider::Nextcloud => Provider::Nextcloud,
            },
            self.account.server_url.clone(),
            self.account.login_name.clone(),
            password,
            self.folder.local_root.clone(),
            self.folder.remote_path.clone(),
        );
        cfg.space_id = self.folder.space_id.clone();
        cfg.trust_invalid_certificates =
            self.account.trust_invalid_certificates || self.network.trust_invalid_certificates;
        cfg.proxy = self
            .account
            .custom_proxy
            .clone()
            .or_else(|| self.network.custom_proxy.clone());
        cfg.max_retries = self.account.sync.max_sync_retries.clamp(0, 10) as u32;
        cfg.sync_hidden_files = self.account.sync.sync_hidden_files;
        cfg.exclude_patterns = if self.account.sync.exclude_patterns_enabled {
            self.account.sync.exclude_patterns.clone()
        } else {
            Vec::new()
        };
        cfg.delete_guard.enabled = self.account.delete_guard.enabled;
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
        _reasons: &[crate::core::triggers::Trigger],
        on_finished: Box<dyn FnOnce(SyncOutcome, u64) + 'static>,
    ) {
        let Some(source) = self.credentials.clone() else {
            glib::spawn_future_local(async move { on_finished(SyncOutcome::Failed, 0) });
            return;
        };
        let password = match source.lookup(&self.account) {
            CredentialLookup::Found(p) => p,
            CredentialLookup::Missing => {
                glib::spawn_future_local(async move { on_finished(SyncOutcome::NoCredentials, 0) });
                return;
            }
            CredentialLookup::Locked => {
                glib::spawn_future_local(async move { on_finished(SyncOutcome::KeyringLocked, 0) });
                return;
            }
            CredentialLookup::Unavailable => {
                glib::spawn_future_local(async move { on_finished(SyncOutcome::Failed, 0) });
                return;
            }
        };
        let engine = Engine::new(self.config(&password));
        let deleted_local = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sink = CountingSink {
            inner: ChannelSink(self.progress.clone()),
            deleted_local: std::sync::Arc::clone(&deleted_local),
        };
        let cancel = self.cancel.clone();
        let another_sync_needed = Rc::clone(&self.another_sync_needed);
        another_sync_needed.set(false);
        glib::spawn_future_local(async move {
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
            let outcome = match result {
                Ok(Ok(summary)) => match summary.exit {
                    ExitState::Success => SyncOutcome::Success,
                    ExitState::Conflict => SyncOutcome::Conflict,
                    ExitState::AuthFailed => SyncOutcome::AuthFailed,
                    ExitState::Failed => SyncOutcome::Failed,
                },
                Ok(Err(native_engine::Error::Auth(_))) => SyncOutcome::AuthFailed,
                Ok(Err(native_engine::Error::Cancelled)) => SyncOutcome::Failed,
                Ok(Err(e)) => {
                    eprintln!("native engine failed: {e}");
                    SyncOutcome::Failed
                }
                Err(e) => {
                    eprintln!("native engine task failed: {e:?}");
                    SyncOutcome::Failed
                }
            };
            on_finished(
                outcome,
                deleted_local.load(std::sync::atomic::Ordering::Relaxed),
            );
        });
    }

    fn update_sync_config(&mut self, sync: &crate::storage::config::SyncConfig) {
        self.account.sync = sync.clone();
    }

    fn take_another_sync_needed(&mut self) -> bool {
        self.another_sync_needed.take()
    }

    fn cancel(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::config::{AccountConfig, FolderConfig, NetworkConfig};
    use native_engine::Engine;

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
        let context = glib::MainContext::new();
        let outcome = context
            .with_thread_default(|| {
                let done = Rc::new(std::cell::RefCell::new(None));
                let slot = Rc::clone(&done);
                runner.start(
                    &[],
                    Box::new(move |outcome, _| *slot.borrow_mut() = Some(outcome)),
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
        let server = super::fake_server::Server::start();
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

    #[test]
    fn channel_sink_forwards_progress_to_the_app_channel() {
        let (tx, rx) = async_channel::bounded(4);
        let sink = ChannelSink(tx);
        sink.event(native_engine::Progress::new("upload", "Docs/a.txt"));
        let received = rx.try_recv().expect("progress event forwarded");
        assert_eq!(received.action, "upload");
        assert_eq!(received.path, "Docs/a.txt");
        assert!(received.is_operation());
    }

    #[test]
    fn progress_nobody_reads_never_stalls_a_transfer() {
        let (tx, _rx) = async_channel::bounded(4);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let sink = ChannelSink(tx);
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
                local_root: local,
                remote_path: format!("/nxs-runner-e2e-{}", std::process::id()),
                space_id: None,
                size_confirmed: true,
            },
            NetworkConfig::default(),
            tx.clone(),
        );
        let cfg = runner.config(&password);
        let summary = Engine::new(cfg)
            .run(&ChannelSink(tx), &native_engine::CancelToken::new())
            .expect("engine run");
        assert_eq!(summary.exit, native_engine::ExitState::Success);
        assert_eq!(summary.errors, 0);
        assert!(summary.uploaded >= 1, "expected the file to be uploaded");
        let event = rx.try_recv().expect("progress event");
        assert!(!event.action.is_empty());
    }
}

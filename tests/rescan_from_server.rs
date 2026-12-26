//! "Rescan the folder from the server" with the real scheduler, deletion guard
//! and engine against an in-memory server: what went missing locally has to
//! come back, and the server must not lose a single file (#370).

#[path = "../crates/native-engine/tests/support/mod.rs"]
mod support;

use nextsync::core::conflict_files::{find_conflicts, keep_remote};
use nextsync::core::debounce::TimeoutSource;
use nextsync::core::delete_guard::{DeleteGuard, DeleteGuardManifest};
use nextsync::core::exclusions::ExclusionMatcher;
use nextsync::core::scheduler::Scheduler;
use nextsync::core::triggers::{Trigger, TriggerSettings};
use nextsync::nextcloud::credentials::{CredentialLookup, CredentialSource};
use nextsync::nextcloud::native_runner::NativeEngineRunner;
use nextsync::nextcloud::provider::Provider;
use nextsync::state::{AppState, StateController};
use nextsync::storage::config::{AccountConfig, DeleteGuardConfig, FolderConfig};
use nextsync::util::i18n::t;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::Server;

struct Password;

impl CredentialSource for Password {
    fn lookup(&self, _account: &AccountConfig) -> CredentialLookup {
        CredentialLookup::Found("secret".into())
    }
}

/// Timers that are due on the next turn of the loop, whatever their delay: the
/// GLib ones belong to the main context, which only one test could own.
#[derive(Default)]
struct Timers {
    next_id: u64,
    pending: Vec<(u64, Box<dyn FnOnce()>)>,
}

impl TimeoutSource for Timers {
    fn add_timeout(&mut self, _delay: Duration, callback: Box<dyn FnOnce()>) -> u64 {
        self.add_idle(callback)
    }

    fn add_repeating(&mut self, _interval: Duration, _callback: Box<dyn Fn()>) -> u64 {
        unreachable!("the scheduler itself has no repeating timers")
    }

    fn add_idle(&mut self, callback: Box<dyn FnOnce()>) -> u64 {
        self.next_id += 1;
        self.pending.push((self.next_id, callback));
        self.next_id
    }

    fn cancel(&mut self, id: u64) -> bool {
        let before = self.pending.len();
        self.pending.retain(|(pending, _)| *pending != id);
        self.pending.len() < before
    }
}

/// A synced folder of `FILES` files, half of them inside `sub/deep`.
struct Fixture {
    server: Server,
    /// Where the synced folder lives in the server's tree.
    base: &'static str,
    root: tempfile::TempDir,
    _state: tempfile::TempDir,
    context: glib::MainContext,
    timers: Rc<RefCell<Timers>>,
    scheduler: Scheduler,
    runs: Rc<Cell<usize>>,
}

const FILES: usize = 100;

fn name(n: usize) -> String {
    if n % 2 == 0 {
        format!("f{n:03}.txt")
    } else {
        format!("sub/deep/f{n:03}.txt")
    }
}

impl Fixture {
    fn new(context: &glib::MainContext, provider: Provider) -> Self {
        let server = Server::start();
        // The fake server only answers below the Nextcloud WebDAV prefix, so
        // an OpenCloud account gets that prefix as part of its server address.
        let (url, base, space_id) = match provider {
            Provider::OpenCloud => (
                format!("{}/remote.php/dav/files/user", server.url),
                "dav/spaces/space/docs",
                Some("space".to_string()),
            ),
            _ => (server.url.clone(), "docs", None),
        };
        let mut dir = String::new();
        for part in base.split('/').chain(["sub", "deep"]) {
            dir = format!("{dir}/{part}").trim_matches('/').to_string();
            server.mkdir(&dir);
        }
        for n in 0..FILES {
            server.write(&format!("{base}/{}", name(n)), &format!("data {n}"));
        }

        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut account = AccountConfig {
            id: "acc".into(),
            provider,
            server_url: url,
            login_name: "user".into(),
            ..AccountConfig::default()
        };
        account.sync.max_sync_retries = 0;
        let folder = FolderConfig {
            id: "folder".into(),
            local_root: root.path().to_string_lossy().into_owned(),
            remote_path: "/docs".into(),
            space_id,
            size_confirmed: true,
        };
        let (progress, _) = async_channel::bounded(256);
        let runner = NativeEngineRunner::new(account.clone(), folder, Default::default(), progress)
            .with_credentials(Arc::new(Password));
        let timers = Rc::new(RefCell::new(Timers::default()));
        let scheduler = Scheduler::new(
            StateController::new(AppState::IdleOk),
            TriggerSettings::from(&account.sync),
            Box::new(runner),
            timers.clone(),
            None,
            None,
        );
        scheduler.set_guard(Some(Box::new(DeleteGuard::new(
            "test".into(),
            root.path(),
            Vec::new(),
            true,
            DeleteGuardConfig::default(),
            DeleteGuardManifest::new(state.path().join("manifest.json")),
        ))));
        let runs = Rc::new(Cell::new(0));
        let counter = runs.clone();
        scheduler.set_on_completed(Some(Box::new(move |_| counter.set(counter.get() + 1))));

        let fixture = Self {
            server,
            base,
            root,
            _state: state,
            context: context.clone(),
            timers,
            scheduler,
            runs,
        };
        fixture.sync();
        assert_eq!(fixture.present_locally(), FILES);
        fixture.server.take_log();
        fixture
    }

    fn turn(&self) {
        let due = std::mem::take(&mut self.timers.borrow_mut().pending);
        for (_, callback) in due {
            callback();
        }
        self.context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }

    fn pump(&self, what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(60), "stuck: {what}");
            self.turn();
        }
    }

    fn sync(&self) {
        let before = self.runs.get();
        self.scheduler.request(Trigger::Manual);
        self.pump("a run", || self.runs.get() > before);
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn lose(&self, count: usize) {
        for n in 0..count {
            std::fs::remove_file(self.path(&name(n))).unwrap();
        }
    }

    /// Ask for a run and wait for the deletion guard to stop it.
    fn alert(&self) {
        self.scheduler.request(Trigger::Manual);
        self.pump("the alert", || self.scheduler.delete_alert().is_some());
        assert_eq!(self.deletes(), 0);
    }

    /// Press the button and wait for the run it asks for.
    fn rescan(&self) {
        let before = self.runs.get();
        self.scheduler.restore_from_server();
        assert!(self.scheduler.delete_alert().is_none());
        self.pump("the rescan", || self.runs.get() > before);
    }

    fn deletes(&self) -> usize {
        self.server
            .take_log()
            .iter()
            .filter(|line| line.starts_with("DELETE"))
            .count()
    }

    fn present_locally(&self) -> usize {
        (0..FILES)
            .filter(|n| {
                std::fs::read_to_string(self.path(&name(*n))).ok() == Some(format!("data {n}"))
            })
            .count()
    }

    fn present_remotely(&self) -> usize {
        (0..FILES)
            .filter(|n| self.on_server(&name(*n)) == Some(format!("data {n}")))
            .count()
    }

    fn on_server(&self, rel: &str) -> Option<String> {
        self.server.read(&format!("{}/{rel}", self.base))
    }

    fn conflicts(&self) -> usize {
        find_conflicts(self.root.path(), &ExclusionMatcher::new([""; 0], true)).len()
    }
}

/// Every test drives its own main context, so they can run side by side.
fn with_context(test: impl FnOnce(&glib::MainContext)) {
    let context = glib::MainContext::new();
    context.with_thread_default(|| test(&context)).unwrap();
}

fn missing_files_come_back(provider: Provider, lost: usize) {
    with_context(|context| {
        let folder = Fixture::new(context, provider);
        folder.lose(lost);
        folder.alert();

        folder.rescan();

        assert_eq!(
            (
                folder.deletes(),
                folder.present_locally(),
                folder.present_remotely(),
                folder.conflicts()
            ),
            (0, FILES, FILES, 0),
            "(DELETE requests, local files, server files, conflicts)"
        );
        folder.sync();
        assert!(folder.scheduler.delete_alert().is_none());
        let log = folder.server.take_log();
        assert!(
            !log.iter()
                .any(|line| ["GET", "PUT", "DELETE"].iter().any(|m| line.starts_with(m))),
            "nothing left to do: {log:?}"
        );
    });
}

#[test]
fn rescan_brings_back_a_few_files() {
    missing_files_come_back(Provider::Nextcloud, 12);
}

#[test]
fn rescan_brings_back_many_files() {
    missing_files_come_back(Provider::Nextcloud, 60);
}

#[test]
fn rescan_brings_back_every_file() {
    missing_files_come_back(Provider::Nextcloud, FILES);
}

#[test]
fn rescan_brings_files_back_from_opencloud() {
    missing_files_come_back(Provider::OpenCloud, 12);
}

#[test]
fn rescan_brings_back_whole_directories() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        std::fs::remove_dir_all(folder.path("sub")).unwrap();
        folder.alert();

        folder.rescan();

        assert_eq!(
            (folder.deletes(), folder.present_locally()),
            (0, FILES),
            "(DELETE requests, local files)"
        );
    });
}

/// The journal still has to know what did not go missing: an edit made while
/// the folder was blocked is an upload, not a conflict.
#[test]
fn rescan_uploads_a_pending_edit_without_a_conflict() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        folder.lose(12);
        std::fs::write(folder.path(&name(50)), "edited").unwrap();
        folder.alert();

        folder.rescan();

        assert_eq!(
            (
                folder.deletes(),
                folder.present_locally(),
                folder.conflicts()
            ),
            (0, FILES - 1, 0),
            "(DELETE requests, untouched local files, conflicts)"
        );
        assert_eq!(folder.on_server(&name(50)).as_deref(), Some("edited"));
    });
}

/// "Restore N files from local conflicted copies" ends in the same rescan: the
/// files without a copy have to come back from the server.
#[test]
fn restoring_a_conflicted_copy_brings_back_the_other_files() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        folder.lose(12);
        std::fs::write(
            folder.path("f000 (Nextcloud conflicted copy 2026-12-01 10-00-00).txt"),
            "from the copy",
        )
        .unwrap();
        folder.alert();
        let copies = find_conflicts(folder.root.path(), &ExclusionMatcher::new([""; 0], true));
        assert_eq!(copies.len(), 1);
        assert!(keep_remote(&copies[0]));

        folder.rescan();

        assert_eq!(
            (folder.deletes(), folder.present_locally()),
            (0, FILES - 1),
            "(DELETE requests, files as they were on the server)"
        );
        assert_eq!(folder.on_server(&name(0)).as_deref(), Some("from the copy"));
    });
}

const NOT_RESTORED: &str = "The missing files could not be restored. Nothing was changed.";

fn stays_blocked(message: &str, break_it: impl FnOnce(&Path)) {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        folder.lose(12);
        folder.alert();
        break_it(folder.root.path());
        let runs = folder.runs.get();

        folder.scheduler.restore_from_server();

        assert!(folder.scheduler.delete_alert().is_some(), "alert cleared");
        let shown = folder.scheduler.state().snapshot();
        assert_eq!(shown.state, AppState::DeleteReview);
        assert_eq!(shown.message, t(message));
        for _ in 0..300 {
            folder.turn();
        }
        assert_eq!((folder.runs.get(), folder.deletes()), (runs, 0));
        // The baseline still remembers the lost files.
        folder.scheduler.clear_delete_alert();
        folder.pump("the alert again", || {
            folder.scheduler.delete_alert().is_some()
        });
    });
}

#[test]
fn an_unreadable_journal_keeps_the_folder_blocked() {
    stays_blocked(NOT_RESTORED, |root| {
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(root.join(format!(".nextsync/state.db{suffix}")));
        }
        std::fs::write(root.join(".nextsync/state.db"), "not a database, really").unwrap();
    });
}

/// Symbolic links are not synchronized, so the rescan stops there.
#[test]
fn a_symlink_over_a_missing_file_keeps_the_folder_blocked() {
    stays_blocked(NOT_RESTORED, |root| {
        std::os::unix::fs::symlink("missing", root.join(name(0))).unwrap();
    });
}

#[test]
fn a_missing_folder_keeps_the_folder_blocked() {
    stays_blocked(
        "The local folder does not exist. Check that its disk is mounted and try again.",
        |root| std::fs::remove_dir_all(root).unwrap(),
    );
}

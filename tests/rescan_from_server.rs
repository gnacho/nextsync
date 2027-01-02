//! "Rescan the folder from the server" with the real scheduler, deletion guard
//! and engine against an in-memory server: what went missing locally has to
//! come back, and the server must not lose a single file (#370).

#[path = "../crates/native-engine/tests/support/mod.rs"]
mod support;

use nextsync::core::conflict_files::{find_conflicts, ConflictFile};
use nextsync::core::debounce::TimeoutSource;
use nextsync::core::delete_guard::{DeleteGuard, DeleteGuardManifest};
use nextsync::core::exclusions::ExclusionMatcher;
use nextsync::core::scheduler::Scheduler;
use nextsync::core::triggers::{Trigger, TriggerSettings};
use nextsync::nextcloud::credentials::{CredentialLookup, CredentialSource};
use nextsync::nextcloud::native_runner::NativeEngineRunner;
use nextsync::nextcloud::provider::Provider;
use nextsync::state::{AppState, StateController};
use nextsync::storage::config::{
    parse_export, AccountConfig, Config, ConfigStore, ConflictPolicy, DeleteGuardConfig,
    FolderConfig,
};
use nextsync::ui::deletion_restore::{promotion, restore_copies};
use nextsync::util::i18n::t;
use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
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

    fn now(&self) -> Duration {
        Duration::ZERO
    }
}

/// A synced folder of `FILES` files, half of them inside `sub/deep`.
struct Fixture {
    server: Server,
    /// Where the synced folder lives in the server's tree.
    base: &'static str,
    root: tempfile::TempDir,
    state: tempfile::TempDir,
    context: glib::MainContext,
    timers: Rc<RefCell<Timers>>,
    scheduler: Scheduler,
    runs: Rc<Cell<usize>>,
    policy: ConflictPolicy,
    /// How many synced files the folder starts with.
    files: usize,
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
        Self::with_policy(context, provider, ConflictPolicy::KeepBoth)
    }

    fn with_policy(
        context: &glib::MainContext,
        provider: Provider,
        policy: ConflictPolicy,
    ) -> Self {
        Self::with_files(context, provider, policy, FILES)
    }

    /// A folder with `files` synced files, for tests that need a larger tree
    /// than the default (issue #375: a deletion below the engine guard's 20 %).
    fn with_files(
        context: &glib::MainContext,
        provider: Provider,
        policy: ConflictPolicy,
        files: usize,
    ) -> Self {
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
        for n in 0..files {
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
        account.sync.conflict_policy = policy;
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
            ExclusionMatcher::new([""; 0], true),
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
            state,
            context: context.clone(),
            timers,
            scheduler,
            runs,
            policy,
            files,
        };
        fixture.sync();
        assert_eq!(fixture.present_locally(), files);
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
        (0..self.files)
            .filter(|n| {
                std::fs::read_to_string(self.path(&name(*n))).ok() == Some(format!("data {n}"))
            })
            .count()
    }

    fn present_remotely(&self) -> usize {
        (0..self.files)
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

/// A rescan is a fresh start: a file the engine had given up on for a while is
/// tried again now, whether it went missing or never arrived.
#[test]
fn rescan_tries_the_skipped_files_again() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        let never_arrived = format!("{}/new.txt", folder.base);
        let updated = format!("{}/{}", folder.base, name(0));
        for path in [&never_arrived, &updated] {
            folder.server.write(path, "new version");
            folder.server.fail("GET", path, 400, 3);
        }
        let mine = format!("{}/mine.txt", folder.base);
        std::fs::write(folder.path("mine.txt"), "mine").unwrap();
        folder.server.fail("PUT", &mine, 400, 3);
        for _ in 0..4 {
            folder.sync();
        }
        let log = folder.server.take_log();
        for path in [&never_arrived, &updated] {
            let tries = log.iter().filter(|l| **l == format!("GET {path}")).count();
            assert_eq!(tries, 3, "the fourth run skips {path}");
        }
        assert_eq!(folder.on_server("mine.txt"), None);
        folder.lose(12);
        folder.alert();

        folder.rescan();

        assert_eq!(folder.on_server("mine.txt").as_deref(), Some("mine"));
        let read = |rel: &str| std::fs::read_to_string(folder.path(rel)).ok();
        assert_eq!(read(&name(0)).as_deref(), Some("new version"));
        assert_eq!(read("new.txt").as_deref(), Some("new version"));
        assert_eq!(folder.scheduler.state().snapshot().state, AppState::IdleOk);
        assert_eq!(folder.deletes(), 0);
    });
}

/// One file the server refuses makes the rescan end with an error. The files
/// that did come back are guarded all the same.
#[test]
fn a_rescan_that_misses_a_file_still_guards_the_others() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        let refused = format!("{}/{}", folder.base, name(FILES - 1));
        folder.server.fail("GET", &refused, 400, usize::MAX);
        folder.lose(FILES);
        folder.alert();
        folder.rescan();
        assert_eq!(folder.present_locally(), FILES - 1);
        assert_eq!(folder.scheduler.state().snapshot().state, AppState::Error);

        folder.lose(12);

        assert_eq!(folder.answer(), (true, 0));
    });
}

/// A folder whose rescan missed one of the `lost` files, which the server
/// refuses forever: no run ends well from here on.
fn after_a_failed_rescan(context: &glib::MainContext, lost: usize) -> Fixture {
    let folder = Fixture::new(context, Provider::Nextcloud);
    let refused = format!("{}/{}", folder.base, name(lost - 1));
    folder.server.fail("GET", &refused, 400, usize::MAX);
    folder.lose(lost);
    folder.alert();
    folder.rescan();
    assert_eq!(folder.present_locally(), FILES - 1);
    folder.server.take_log();
    folder
}

impl Fixture {
    /// Ask for a run. Whether it ended in an alert, and the DELETE requests.
    fn answer(&self) -> (bool, usize) {
        let before = self.runs.get();
        self.scheduler.request(Trigger::Manual);
        self.pump("an answer", || {
            self.scheduler.delete_alert().is_some() || self.runs.get() > before
        });
        (self.scheduler.delete_alert().is_some(), self.deletes())
    }

    /// The same, but the server cannot be listed: the existence probe, the root
    /// ETag and the directory listing all fail (three PROPFINDs since #415 made
    /// the engine check the remote folder with a PROPFIND before the MKCOL).
    fn answer_unlisted(&self) -> (bool, usize) {
        self.server.fail("PROPFIND", self.base, 503, 3);
        self.answer()
    }

    fn remove(&self, files: std::ops::Range<usize>) {
        for n in files {
            std::fs::remove_file(self.path(&name(n))).unwrap();
        }
    }
}

/// Small losses while no run gets to compare with the server: the engine saw
/// none of them, so they add up until there are enough to ask.
#[test]
fn losses_add_up_while_runs_fail_after_a_rescan() {
    with_context(|context| {
        for (lost, batch) in [(12, 6), (12, 3), (FILES, 6), (FILES, 3)] {
            let folder = after_a_failed_rescan(context, lost);
            for start in (50..62).step_by(batch) {
                folder.remove(start..start + batch);
                assert_eq!(folder.answer_unlisted().1, 0);
            }
            assert_eq!(folder.answer(), (true, 0), "lost {lost}, {batch} at a time");
        }
    });
}

/// The app is closed before the rescan ends: what it had brought back is
/// guarded the next time.
#[test]
fn a_rescan_cut_short_guards_what_came_back() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        folder.lose(FILES);
        folder.alert();
        let before = folder.runs.get();
        folder.scheduler.restore_from_server();
        // Whatever the end of the run records is lost.
        let manifest = folder.state.path().join("manifest.json");
        let baseline = std::fs::read(&manifest).unwrap();
        folder.pump("the rescan", || folder.runs.get() > before);
        std::fs::write(&manifest, baseline).unwrap();
        assert_eq!(folder.present_locally(), FILES);

        folder.lose(12);

        assert_eq!(folder.answer(), (true, 0));
    });
}

/// A run that fails after deleting something is not the end of the rescan:
/// the files that arrive later are guarded as well.
#[test]
fn files_that_arrive_after_a_deletion_are_guarded() {
    with_context(|context| {
        let folder = after_a_failed_rescan(context, FILES);
        folder.remove(50..51);
        assert_eq!(folder.answer(), (false, 1));
        let late = |n| format!("late{n}.txt");
        for n in 0..12 {
            let path = format!("{}/{}", folder.base, late(n));
            folder.server.write(&path, "late");
        }
        assert_eq!(folder.answer(), (false, 0));

        (0..12).for_each(|n| std::fs::remove_file(folder.path(&late(n))).unwrap());

        assert_eq!(folder.answer(), (true, 0));
    });
}

/// An interrupted download leaves its marks next to the file until it ends.
/// They are not files of the user, so nobody asks when they go.
#[test]
fn finished_downloads_are_not_losses_after_a_rescan() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        for n in 0..12 {
            let path = format!("{}/{}", folder.base, name(n));
            folder.server.fail("GET", &path, 503, 1);
        }
        let refused = format!("{}/{}", folder.base, name(FILES - 1));
        folder.server.fail("GET", &refused, 400, usize::MAX);
        folder.lose(FILES);
        folder.alert();
        folder.rescan();
        assert_eq!(folder.present_locally(), FILES - 13);
        assert_eq!(folder.answer(), (false, 0));
        assert_eq!(folder.present_locally(), FILES - 1);

        assert_eq!(folder.answer(), (false, 0));
    });
}

/// Deletions the server has already followed are not asked about again, even
/// if no run ends well.
#[test]
fn settled_deletions_do_not_add_up_after_a_rescan() {
    with_context(|context| {
        let folder = after_a_failed_rescan(context, 12);
        for start in [20, 25, 30] {
            folder.remove(start..start + 5);
            assert_eq!(folder.answer(), (false, 5));
        }
        // Gone on the server too: the engine has nothing to delete.
        for start in [35, 41] {
            folder.remove(start..start + 6);
            (start..start + 6).for_each(|n| folder.drop_from_server(n));
            folder.server.take_log();
            assert_eq!(folder.answer(), (false, 0));
        }

        folder.remove(50..62);
        assert_eq!(folder.answer(), (true, 0));
        folder.approve();
        assert_eq!(folder.deletes(), 12);
        assert_eq!(folder.answer(), (false, 0));
    });
}

/// Issue #418: a mass deletion approved by the user must reach the engine, so
/// the files actually leave the server. Today the engine guard aborts the run
/// anyway and the same review comes back; the fix lets one approval delete the
/// 30 files of 100.
#[test]
fn approving_a_mass_deletion_deletes_the_files_from_the_server() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        folder.lose(30);
        folder.alert();

        folder.approve();

        assert_eq!(folder.present_remotely(), FILES - 30);
        assert_eq!(folder.present_locally(), FILES - 30);
        assert!(folder.scheduler.delete_alert().is_none());
    });
}

/// The approval is for one run. If that run cannot compare with the server,
/// the files are still missing and it has to be asked again.
#[test]
fn an_approved_run_that_fails_does_not_end_the_rescan() {
    with_context(|context| {
        let folder = after_a_failed_rescan(context, FILES);
        folder.remove(50..62);
        assert_eq!(folder.answer(), (true, 0));
        folder.server.fail("PROPFIND", folder.base, 503, 3);
        let before = folder.runs.get();
        folder.scheduler.approve_delete_once();
        folder.pump("the approved run", || folder.runs.get() > before);
        assert_eq!(folder.deletes(), 0);

        assert_eq!(folder.answer(), (true, 0));
    });
}

/// The journal is only the baseline until a run ends well.
#[test]
fn a_good_run_ends_the_rescan() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        let manifest = DeleteGuardManifest::new(folder.state.path().join("manifest.json"));
        let rescanned = || manifest.load().unwrap().rescanned;
        let refused = format!("{}/{}", folder.base, name(0));
        folder.server.fail("GET", &refused, 400, 1);
        folder.lose(12);
        folder.alert();
        folder.rescan();
        assert_eq!(folder.present_locally(), FILES - 1);
        assert!(rescanned(), "the first run failed");

        folder.sync();

        assert_eq!(folder.present_locally(), FILES);
        assert!(!rescanned(), "the second one did not");
    });
}

#[test]
fn renames_are_not_losses_after_a_rescan() {
    with_context(|context| {
        let folder = after_a_failed_rescan(context, 12);
        let renamed = |n| format!("renamed{n}.txt");
        for n in 50..62 {
            let size = std::fs::File::options()
                .append(true)
                .open(folder.path(&name(n)))
                .unwrap();
            // A size of its own, or any file would do as the renamed one.
            (&size).write_all(&vec![b'.'; n]).unwrap();
        }
        folder.sync();
        for n in 50..62 {
            std::fs::rename(folder.path(&name(n)), folder.path(&renamed(n))).unwrap();
        }
        folder.server.take_log();
        assert_eq!(folder.answer_unlisted(), (false, 0));

        assert!(!folder.answer().0);

        for n in 50..62 {
            assert_eq!(folder.remote(n), None);
            assert!(folder.on_server(&renamed(n)).is_some());
        }
    });
}

/// What an interrupted download left behind is only continued when it belongs
/// to the version the server has now.
#[test]
fn rescan_never_mixes_an_old_partial_download_with_the_server_file() {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        let remote = |n| format!("{}/{}", folder.base, name(n));
        let part = |n, suffix: &str, content: &str| {
            std::fs::write(folder.path(&format!("{}.part{suffix}", name(n))), content).unwrap();
        };
        let [changed, unmarked, same] = [0, 2, 4];
        for n in [changed, unmarked, same] {
            part(n, "", "da");
        }
        part(changed, ".etag", &folder.server.etag(&remote(changed)));
        part(same, ".etag", &folder.server.etag(&remote(same)));
        folder.server.write(&remote(changed), "another version");
        folder.lose(12);
        folder.alert();

        folder.rescan();

        assert_eq!(folder.local(changed).as_deref(), Some("another version"));
        assert_eq!(folder.present_locally(), FILES - 1);
        assert_eq!(folder.deletes(), 0);
        // Without a version marker it may be a file of the user (#386).
        let parts: Vec<_> = std::fs::read_dir(folder.root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains(".part"))
            .collect();
        assert_eq!(parts, [format!("{}.part", name(unmarked))]);
    });
}

/// A folder that lost 12 files, with a conflicted copy of each of `COPIED`.
/// `on_server` changes the server before the alert shows up.
fn with_copies(context: &glib::MainContext, on_server: impl FnOnce(&Fixture)) -> Fixture {
    with_copies_and_policy(context, ConflictPolicy::KeepBoth, on_server)
}

fn with_copies_and_policy(
    context: &glib::MainContext,
    policy: ConflictPolicy,
    on_server: impl FnOnce(&Fixture),
) -> Fixture {
    let folder = Fixture::with_policy(context, Provider::Nextcloud, policy);
    folder.lose(12);
    for n in COPIED {
        std::fs::write(folder.copy_of(n), format!("copy {n}")).unwrap();
    }
    on_server(&folder);
    folder.server.take_log();
    folder.alert();
    folder
}

const COPIED: [usize; 2] = [0, 2];

impl Fixture {
    fn copy_of(&self, n: usize) -> PathBuf {
        self.path(&format!(
            "f{n:03} (Nextcloud conflicted copy 2026-12-01 10-00-00).txt"
        ))
    }

    fn copies(&self) -> Vec<ConflictFile> {
        let copies = find_conflicts(self.root.path(), &ExclusionMatcher::new([""; 0], true));
        assert_eq!(copies.len(), COPIED.len());
        copies
    }

    /// What the window does for "Restore N files from local conflicted
    /// copies", with `promote` putting each one back.
    fn restore_with(
        &self,
        copies: Vec<ConflictFile>,
        promote: impl Fn(&ConflictFile) -> bool + Send + 'static,
    ) -> Option<usize> {
        self.context
            .block_on(restore_copies(copies, promote, self.scheduler.clone()))
    }

    /// Press that button and wait for the run it asks for.
    fn restore_copies(&self) {
        let before = self.runs.get();
        let restored = self.restore_with(self.copies(), promotion(self.policy));
        assert_eq!(restored, Some(COPIED.len()));
        self.pump("the rescan", || self.runs.get() > before);
    }

    /// "Delete these files on the server too", and the run it asks for.
    fn approve(&self) {
        let before = self.runs.get();
        self.scheduler.approve_delete_once();
        self.pump("the approved run", || self.runs.get() > before);
    }

    /// What each conflicted copy holds.
    fn kept(&self) -> Vec<Option<String>> {
        let mut kept: Vec<_> = self
            .copies()
            .iter()
            .map(|c| std::fs::read_to_string(&c.path).ok())
            .collect();
        kept.sort();
        kept
    }

    fn local(&self, n: usize) -> Option<String> {
        std::fs::read_to_string(self.path(&name(n))).ok()
    }

    fn remote(&self, n: usize) -> Option<String> {
        self.on_server(&name(n))
    }

    fn drop_from_server(&self, n: usize) {
        let mut socket =
            std::net::TcpStream::connect(self.server.url.trim_start_matches("http://")).unwrap();
        write!(
            socket,
            "DELETE /remote.php/dav/files/user/{}/{} HTTP/1.1\r\n\r\n",
            self.base,
            name(n)
        )
        .unwrap();
        socket.read_to_string(&mut String::new()).unwrap();
        assert_eq!(self.remote(n), None);
    }
}

fn copy(n: usize) -> Option<String> {
    Some(format!("copy {n}"))
}

/// What the answer is for: the copy is the only version left, so the rescan
/// has to upload it. The files without a copy come back from the server.
#[test]
fn a_restored_copy_survives_when_the_server_lost_the_file_too() {
    with_context(|context| {
        let folder = with_copies(context, |folder| {
            COPIED.iter().for_each(|n| folder.drop_from_server(*n));
        });

        folder.restore_copies();

        assert_eq!(COPIED.map(|n| folder.local(n)), COPIED.map(copy));
        assert_eq!(COPIED.map(|n| folder.remote(n)), COPIED.map(copy));
        assert_eq!(
            (
                folder.deletes(),
                folder.present_locally(),
                folder.conflicts()
            ),
            (0, FILES - COPIED.len(), 0),
            "(DELETE requests, files as they were on the server, conflicts)"
        );
    });
}

#[test]
fn a_restored_copy_and_another_version_on_the_server_are_both_kept() {
    with_context(|context| {
        let folder = with_copies(context, |_| {});

        folder.restore_copies();

        assert_eq!(
            (folder.deletes(), folder.present_locally()),
            (0, FILES),
            "(DELETE requests, files as they were on the server)"
        );
        assert_eq!(folder.present_remotely(), FILES);
        assert_eq!(folder.kept(), COPIED.map(copy));
    });
}

/// "Keep newest" may choose the server version, but not at the cost of what
/// was restored: the copy stays, whichever side is newer.
#[test]
fn keep_newest_does_not_lose_the_restored_copy() {
    with_context(|context| {
        let [newer, older] = COPIED;
        let folder = with_copies_and_policy(context, ConflictPolicy::KeepNewest, |folder| {
            let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400);
            std::fs::File::options()
                .write(true)
                .open(folder.copy_of(older))
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        });

        folder.restore_copies();

        assert_eq!(
            (folder.local(newer), folder.remote(newer)),
            (copy(newer), copy(newer))
        );
        let server = Some(format!("data {older}"));
        assert_eq!(
            (folder.local(older), folder.remote(older)),
            (server.clone(), server)
        );
        assert_eq!(folder.kept(), COPIED.map(copy));
        assert_eq!(folder.deletes(), 0);
    });
}

#[test]
fn keep_newest_restores_a_read_only_copy() {
    with_context(|context| {
        let folder = with_copies_and_policy(context, ConflictPolicy::KeepNewest, |folder| {
            for n in COPIED {
                let read_only = std::fs::Permissions::from_mode(0o444);
                std::fs::set_permissions(folder.copy_of(n), read_only).unwrap();
            }
        });

        folder.restore_copies();

        assert_eq!(COPIED.map(|n| folder.local(n)), COPIED.map(copy));
        assert_eq!(COPIED.map(|n| folder.remote(n)), COPIED.map(copy));
        assert_eq!(folder.kept(), COPIED.map(copy));
    });
}

#[test]
fn a_restored_copy_equal_to_the_server_file_transfers_nothing() {
    with_context(|context| {
        let date = |path: PathBuf| std::fs::metadata(path).unwrap().modified().unwrap();
        let folder = with_copies(context, |folder| {
            for n in COPIED {
                std::fs::write(folder.copy_of(n), format!("data {n}")).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(folder.copy_of(n))
                    .unwrap()
                    .set_modified(date(folder.path(&name(50))))
                    .unwrap();
            }
        });

        folder.restore_copies();

        let log = folder.server.take_log();
        for n in COPIED {
            assert!(
                !log.iter()
                    .any(|line| !line.starts_with("PROPFIND") && line.ends_with(&name(n))),
                "{log:?}"
            );
        }
        assert_eq!(
            (folder.present_locally(), folder.present_remotely()),
            (FILES, FILES)
        );
        assert_eq!(folder.conflicts(), 0);
    });
}

/// The rescan after the copies can fail, and that leaves the alert to be
/// answered with "delete": the restored copies are not part of that answer.
#[test]
fn a_restored_copy_survives_an_approved_deletion_after_a_failed_rescan() {
    with_context(|context| {
        let folder = with_copies(context, |folder| {
            COPIED.iter().for_each(|n| folder.drop_from_server(*n));
        });
        std::os::unix::fs::symlink("missing", folder.path(&name(4))).unwrap();
        let restored = folder.restore_with(folder.copies(), promotion(folder.policy));
        assert_eq!(restored, Some(COPIED.len()));
        assert!(folder.scheduler.delete_alert().is_some());

        folder.approve();

        assert_eq!(COPIED.map(|n| folder.local(n)), COPIED.map(copy));
        assert_eq!(COPIED.map(|n| folder.remote(n)), COPIED.map(copy));
    });
}

/// Issue #448: a file written again while the review is open is newer than its
/// copy. It syncs as an edit, and the copy stays.
#[test]
fn a_file_written_again_during_the_review_is_not_restored_over() {
    for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::KeepNewest] {
        with_context(|context| {
            let [rewritten, restored] = COPIED;
            let folder = with_copies_and_policy(context, policy, |folder| {
                folder.drop_from_server(restored);
            });
            let copies = folder.copies();
            std::fs::write(folder.path(&name(rewritten)), "written again").unwrap();
            let before = folder.runs.get();

            assert_eq!(folder.restore_with(copies, promotion(policy)), Some(1));
            folder.pump("the rescan", || folder.runs.get() > before);

            let mine = Some("written again".to_string());
            assert_eq!(
                (folder.local(rewritten), folder.remote(rewritten)),
                (mine.clone(), mine)
            );
            assert_eq!(folder.local(restored), copy(restored));
            let kept = std::fs::read_to_string(folder.copy_of(rewritten)).ok();
            assert_eq!(kept, copy(rewritten));
            assert_eq!(folder.deletes(), 0);
        });
    }
}

/// Press the button and stop while the first copy is being put back. The
/// restore goes on when the sender is dropped, and leaves its result.
fn pause_restoring(folder: &Fixture) -> (Sender<()>, Rc<Cell<Option<usize>>>) {
    let (started, has_started) = channel();
    let (go, wait) = channel::<()>();
    let promote = promotion(folder.policy);
    let restore = restore_copies(
        folder.copies(),
        move |copy| {
            let _ = started.send(());
            let _ = wait.recv();
            promote(copy)
        },
        folder.scheduler.clone(),
    );
    let result = Rc::new(Cell::new(None));
    let done = result.clone();
    folder
        .context
        .spawn_local(async move { done.set(restore.await) });
    folder.pump("the first copy", || has_started.try_recv().is_ok());
    (go, result)
}

fn nothing_runs(folder: &Fixture) {
    assert!(folder.scheduler.delete_alert().is_some());
    assert!(!folder.scheduler.is_running());
    assert!(folder.timers.borrow().pending.is_empty());
    assert_eq!(folder.server.take_log(), [""; 0]);
}

/// A run started now could be downloading a file when its copy is put back,
/// and overwrite it.
#[test]
fn the_alert_cannot_be_answered_while_copies_are_being_restored() {
    with_context(|context| {
        let folder = with_copies(context, |_| {});
        let before = folder.runs.get();
        let (go, result) = pause_restoring(&folder);

        folder.scheduler.approve_delete_once();
        folder.scheduler.restore_from_server();
        folder.scheduler.request(Trigger::Manual);

        nothing_runs(&folder);
        let shown = folder.scheduler.state().snapshot();
        assert_eq!(shown.state, AppState::SyncQueued);
        assert_eq!(shown.message, t("Restoring files from their local copies…"));
        // Pressing it again has nothing to report, least of all a failure.
        let again = folder.restore_with(folder.copies(), promotion(folder.policy));
        assert_eq!(again, None);

        drop(go);
        folder.pump("the rescan", || folder.runs.get() > before);

        assert_eq!(result.get(), Some(COPIED.len()));
        assert_eq!(folder.kept(), COPIED.map(copy));
        assert_eq!((folder.deletes(), folder.present_locally()), (0, FILES));
    });
}

/// Turning the deletion guard off in Settings clears the alert, but not under
/// a restore.
#[test]
fn turning_the_guard_off_waits_for_the_copies() {
    with_context(|context| {
        let folder = with_copies(context, |_| {});
        let before = folder.runs.get();
        let (go, result) = pause_restoring(&folder);

        folder.scheduler.set_guard(None);
        folder.scheduler.clear_delete_alert();

        nothing_runs(&folder);
        drop(go);
        folder.pump("the run", || folder.runs.get() > before);
        assert_eq!(result.get(), Some(COPIED.len()));
        assert!(folder.scheduler.delete_alert().is_none());
        assert_eq!(folder.kept(), COPIED.map(copy));
    });
}

#[test]
fn a_restore_that_panics_leaves_the_alert_to_be_answered() {
    with_context(|context| {
        let folder = with_copies(context, |_| {});

        let restored = folder.restore_with(folder.copies(), |_| panic!("on purpose"));

        assert_eq!(restored, None);
        let shown = folder.scheduler.state().snapshot();
        assert_eq!(shown.state, AppState::DeleteReview);
        folder.rescan();
        assert_eq!((folder.deletes(), folder.present_locally()), (0, FILES));
        assert_eq!(folder.kept(), COPIED.map(copy));
    });
}

#[test]
fn a_copy_that_cannot_be_promoted_gives_way_to_the_server_version() {
    with_context(|context| {
        let [restored, failed] = COPIED;
        let folder = with_copies(context, |folder| folder.drop_from_server(restored));
        let copies = folder.copies();
        std::fs::remove_file(folder.copy_of(failed)).unwrap();
        let before = folder.runs.get();

        assert_eq!(
            folder.restore_with(copies, promotion(folder.policy)),
            Some(1)
        );
        folder.pump("the rescan", || folder.runs.get() > before);

        assert_eq!(
            (folder.local(restored), folder.remote(restored)),
            (copy(restored), copy(restored))
        );
        assert_eq!(folder.local(failed), Some(format!("data {failed}")));
        assert_eq!((folder.deletes(), folder.present_locally()), (0, FILES - 1));
    });
}

#[test]
fn nothing_is_restored_when_the_journal_cannot_be_cleaned() {
    with_context(|context| {
        let folder = with_copies(context, |_| {});
        break_journal(folder.root.path());

        let restored = folder.restore_with(folder.copies(), promotion(folder.policy));

        assert_eq!(restored, Some(0));
        assert_eq!(folder.kept(), COPIED.map(copy));
        assert_eq!(COPIED.map(|n| folder.local(n)), [None, None]);
        assert!(folder.scheduler.delete_alert().is_some());
        let shown = folder.scheduler.state().snapshot();
        assert_eq!(shown.state, AppState::DeleteReview);
        assert_eq!(shown.message, t(NOT_RESTORED));
    });
}

#[test]
fn nothing_is_restored_once_the_alert_is_gone() {
    with_context(|context| {
        let folder = with_copies(context, |_| {});
        let copies = folder.copies();
        folder.approve();

        let restored = folder.restore_with(copies, promotion(folder.policy));

        assert_eq!(restored, Some(0));
        assert_eq!(folder.kept(), COPIED.map(copy));
        assert_eq!(COPIED.map(|n| folder.local(n)), [None, None]);
    });
}

fn break_journal(root: &Path) {
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(root.join(format!(".nextsync/state.db{suffix}")));
    }
    std::fs::write(root.join(".nextsync/state.db"), "not a database, really").unwrap();
}

const NOT_RESTORED: &str = "The missing files could not be restored. Nothing was changed.";
const TRY_AGAIN: &str =
    "The missing files could not be restored. Nothing was changed. Try again in a moment.";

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
    stays_blocked(NOT_RESTORED, break_journal);
}

/// Every page but the first, which says what the file is.
#[test]
fn a_damaged_journal_keeps_the_folder_blocked_and_asks_to_try_again() {
    stays_blocked(TRY_AGAIN, |root| {
        let path = root.join(".nextsync/state.db");
        let journal = rusqlite::Connection::open(&path).unwrap();
        journal
            .pragma_update_and_check(None, "journal_mode", "DELETE", |_| Ok(()))
            .unwrap();
        drop(journal);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[4096..].fill(0xff);
        std::fs::write(&path, bytes).unwrap();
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

/// A folder the server deleted and that stays for its ignored files is not
/// created again by a rescan (#370 with #411), whether it is still on disk or
/// went missing with the rest.
fn a_kept_folder_after_a_rescan(gone: bool) {
    with_context(|context| {
        let folder = Fixture::new(context, Provider::Nextcloud);
        let marks = || {
            native_engine::StateDb::open(&folder.path(".nextsync/state.db"))
                .unwrap()
                .kept_dirs()
                .unwrap()
        };
        folder.server.mkdir("docs/extra");
        folder.server.write("docs/extra/a.txt", "a");
        folder.sync();
        std::fs::write(folder.path("extra/.notes"), "hidden").unwrap();
        folder.server.remove("docs/extra");
        folder.sync();
        assert!(!folder.path("extra/a.txt").exists());
        assert_eq!(marks().len(), 1);
        folder.server.take_log();

        folder.lose(12);
        if gone {
            std::fs::remove_dir_all(folder.path("extra")).unwrap();
        }
        folder.alert();
        folder.rescan();
        folder.sync();

        assert_eq!(folder.deletes(), 0);
        assert_eq!(
            (folder.present_locally(), folder.present_remotely()),
            (FILES, FILES)
        );
        assert!(!folder.server.exists("docs/extra"));
        assert_eq!(folder.path("extra/.notes").exists(), !gone);
        assert_eq!(marks().len(), usize::from(!gone), "stale mark");

        // The mark does not get in the way when the folder comes back.
        folder.server.mkdir("docs/extra");
        folder.server.write("docs/extra/b.txt", "b");
        folder.sync();
        assert_eq!(
            std::fs::read_to_string(folder.path("extra/b.txt")).unwrap(),
            "b"
        );
        assert!(marks().is_empty());
    });
}

#[test]
fn a_rescan_does_not_create_a_kept_folder_again() {
    a_kept_folder_after_a_rescan(false);
}

#[test]
fn a_rescan_after_losing_a_kept_folder_leaves_no_mark() {
    a_kept_folder_after_a_rescan(true);
}

/// While no run ends well after a rescan the journal is the baseline. A folder
/// the server deletes meanwhile is not a loss, and what it keeps still gets its
/// extra run (#370 with #411).
#[test]
fn a_folder_deleted_on_the_server_is_not_a_loss_after_a_rescan() {
    with_context(|context| {
        let folder = after_a_failed_rescan(context, 13);
        folder.server.mkdir("docs/extra");
        for n in 0..15 {
            folder
                .server
                .write(&format!("docs/extra/x{n}.txt"), &format!("extra {n}"));
        }
        for _ in 0..3 {
            folder.sync();
        }
        std::fs::write(folder.path("extra/x0.txt"), "edited here").unwrap();
        folder.server.remove("docs/extra");
        folder.server.take_log();
        let before = folder.runs.get();

        assert_eq!(folder.answer(), (false, 0));
        assert!(!folder.path("extra/x1.txt").exists());
        folder.pump("the extra run", || {
            folder.scheduler.delete_alert().is_some() || folder.runs.get() > before + 1
        });

        assert!(folder.scheduler.delete_alert().is_none());
        assert_eq!(
            folder.on_server("extra/x0.txt").as_deref(),
            Some("edited here")
        );
        assert_eq!(folder.answer(), (false, 0));
        folder.remove(50..62);
        assert_eq!(folder.answer(), (true, 0), "real losses are still asked");
    });
}

/// The same for files the server renames to names that are taken here (#370
/// with #417).
#[test]
fn renames_to_taken_names_are_not_losses_after_a_rescan() {
    with_context(|context| {
        let folder = after_a_failed_rescan(context, 13);
        let taken = |n| format!("taken{n}.txt");
        for n in 50..62 {
            std::fs::write(folder.path(&taken(n)), format!("mine {n}")).unwrap();
            folder
                .server
                .rename(&format!("docs/{}", name(n)), &format!("docs/{}", taken(n)));
        }

        assert_eq!(folder.answer(), (false, 0));
        assert_eq!(folder.conflicts(), 12);
        for n in 50..62 {
            assert!(!folder.path(&name(n)).exists());
            let content = std::fs::read_to_string(folder.path(&taken(n))).unwrap();
            assert_eq!(content, format!("data {n}"));
        }
        assert_eq!(folder.answer(), (false, 0));
        (50..62).for_each(|n| std::fs::remove_file(folder.path(&taken(n))).unwrap());
        assert_eq!(folder.answer(), (true, 0), "real losses are still asked");
    });
}

/// The `DELETE` of each of these files answers 503 from now on.
fn refuse_deletes(folder: &Fixture, files: std::ops::Range<usize>) {
    for n in files {
        let path = format!("{}/{}", folder.base, name(n));
        folder.server.fail("DELETE", &path, 503, usize::MAX);
    }
}

fn missing_in_review(folder: &Fixture) -> Option<usize> {
    let alert = folder.scheduler.delete_alert();
    alert.map(|alert| alert.missing_paths.len())
}

/// Issue #436: deletions the server refused are still pending, so they add up
/// with the next ones. 18 of 200 files stay below the engine guard's 20 %.
#[test]
fn deletions_the_server_refused_still_count() {
    with_context(|context| {
        let folder =
            Fixture::with_files(context, Provider::Nextcloud, ConflictPolicy::KeepBoth, 200);
        refuse_deletes(&folder, 0..18);
        folder.remove(0..9);
        let (reviewed, deletes) = folder.answer();
        assert!(!reviewed);
        assert!(deletes >= 9, "{deletes}");
        assert_eq!(folder.scheduler.state().snapshot().state, AppState::Error);
        assert_eq!(folder.present_remotely(), 200);

        folder.remove(9..18);

        assert_eq!(folder.answer(), (true, 0));
        assert_eq!(missing_in_review(&folder), Some(18));
    });
}

/// Issue #436, second case: a run fails for lack of space, and 30 files are
/// removed while it is going. Before it, one file was deleted or, if `renamed`,
/// became the new one that does not fit.
fn files_removed_during_a_failed_run(renamed: bool) {
    with_context(|context| {
        let folder =
            Fixture::with_files(context, Provider::Nextcloud, ConflictPolicy::KeepBoth, 200);
        if renamed {
            std::fs::rename(folder.path(&name(0)), folder.path("new.txt")).unwrap();
        }
        // Before the deletion, or the new file could get the inode that it
        // frees and look like the same file renamed.
        std::fs::write(folder.path("new.txt"), "new").unwrap();
        if !renamed {
            folder.remove(0..1);
        }
        folder.server.fail("PUT", "docs/new.txt", 507, usize::MAX);
        let root = folder.root.path().to_path_buf();
        folder.server.on("PUT", "docs/new.txt", move || {
            for n in 50..80 {
                std::fs::remove_file(root.join(name(n))).unwrap();
            }
        });
        // The old name stays on the server until the new one gets there.
        let deleted = usize::from(!renamed);

        assert_eq!(folder.answer(), (false, deleted));
        assert_eq!(folder.scheduler.state().snapshot().state, AppState::Error);
        assert_eq!(folder.present_locally(), 200 - 31);

        assert_eq!(folder.answer(), (true, 0));
        assert_eq!(missing_in_review(&folder), Some(31 - deleted));
        assert_eq!(folder.present_remotely(), 200 - deleted);
    });
}

/// The deletion reaches the server in the run that fails.
#[test]
fn files_removed_during_a_failed_run_with_a_deletion_are_reviewed() {
    files_removed_during_a_failed_run(false);
}

/// The deletion is still pending (#421), so it adds up with the others.
#[test]
fn files_removed_during_a_failed_run_with_a_rename_are_reviewed() {
    files_removed_during_a_failed_run(true);
}

/// Issue #375: files removed locally while a run is uploading must be noticed
/// by the next run. Today the post-run baseline is scanned from the disk as it
/// is, so the removal is silently deleted on the server the next time.
///
/// The folder has 200 files, so 30 deletions stay below the engine guard's 20 %
/// and only the app guard (threshold 10 files) can stop them: the exact gap the
/// issue is about.
#[test]
fn files_removed_during_an_upload_are_reviewed_before_deleting() {
    const LOST: usize = 30;
    with_context(|context| {
        let folder =
            Fixture::with_files(context, Provider::Nextcloud, ConflictPolicy::KeepBoth, 200);
        // One new file, so the next run uploads something while the removal
        // below happens (the hook fires when that PUT reaches the server).
        std::fs::write(folder.path("new.txt"), "new").unwrap();
        let root = folder.root.path().to_path_buf();
        folder.server.on("PUT", "docs/new.txt", move || {
            for n in 0..LOST {
                std::fs::remove_file(root.join(name(n))).unwrap();
            }
        });
        folder.sync();

        // The run ended cleanly: new.txt is on the server, nothing was deleted,
        // and the 30 files are still in the journal but gone from the disk.
        assert_eq!(folder.on_server("new.txt").as_deref(), Some("new"));
        assert_eq!(folder.present_locally(), 200 - LOST);
        assert_eq!(folder.present_remotely(), 200);
        assert!(folder.scheduler.delete_alert().is_none());

        // The next request must raise the app guard's review, not sync the 30
        // deletions through.
        folder.alert();
        assert_eq!(
            folder
                .scheduler
                .delete_alert()
                .as_ref()
                .map(|a| a.reason.as_str()),
            Some("mass_local_deletion")
        );
        assert_eq!(folder.deletes(), 0);

        // Approving deletes exactly those 30 files on the server.
        folder.approve();
        assert_eq!(folder.deletes(), LOST);
        assert_eq!(folder.present_remotely(), 200 - LOST);
    });
}

// ---- deletions waiting for an answer survive an import (#487) --------------

/// Run `folder` from settings, as the app does: the guard's manifest is the one
/// of the configured path, not the test's own.
fn attach(folder: &mut Fixture, config: &Config) {
    let account = config.accounts[0].clone();
    let pair = account.folders[0].clone();
    let (progress, _) = async_channel::bounded(256);
    let runner =
        NativeEngineRunner::new(account.clone(), pair.clone(), Default::default(), progress)
            .with_credentials(Arc::new(Password));
    folder.timers.borrow_mut().pending.clear();
    folder.scheduler = Scheduler::new(
        StateController::new(AppState::IdleOk),
        TriggerSettings::from(&account.sync),
        Box::new(runner),
        folder.timers.clone(),
        None,
        None,
    );
    folder
        .scheduler
        .set_guard(Some(Box::new(DeleteGuard::for_folder(&account, &pair))));
    let counter = folder.runs.clone();
    folder
        .scheduler
        .set_on_completed(Some(Box::new(move |_| counter.set(counter.get() + 1))));
}

/// 30 of 200 files are gone and the guard has asked about them; the settings are
/// then imported with the folder written as `spelling` says. Below the engine's
/// own guard, so only the manifest stands between them and the server.
fn a_pending_deletion_survives_an_import(spelling: impl Fn(&Path) -> String) {
    with_context(|context| {
        let mut folder =
            Fixture::with_files(context, Provider::Nextcloud, ConflictPolicy::KeepBoth, 200);
        let store = ConfigStore::with_path(folder.state.path().join("settings.json"));
        let mut account = AccountConfig {
            server_url: folder.server.url.clone(),
            login_name: "user".into(),
            ..AccountConfig::default()
        };
        account.sync.max_sync_retries = 1;
        let id = store.add_account(&account).unwrap();
        store
            .add_folder(
                &id,
                &FolderConfig {
                    id: String::new(),
                    local_root: folder.root.path().to_string_lossy().into_owned(),
                    remote_path: "/docs".into(),
                    space_id: None,
                    size_confirmed: true,
                },
            )
            .unwrap();
        let before = store.load().unwrap();
        attach(&mut folder, &before);
        folder.sync();
        folder.lose(30);
        folder.alert();

        let mut exported = before.clone();
        exported.accounts[0].folders[0].local_root = spelling(folder.root.path());
        let imported = parse_export(&serde_json::to_vec(&exported).unwrap()).unwrap();
        store.import(&imported).unwrap();
        attach(&mut folder, &store.load().unwrap());

        let runs = folder.runs.get();
        folder.scheduler.request(Trigger::Manual);
        folder.pump("a run or the alert", || {
            folder.runs.get() > runs || folder.scheduler.delete_alert().is_some()
        });

        assert!(folder.scheduler.delete_alert().is_some(), "no alert");
        assert_eq!((folder.deletes(), folder.present_remotely()), (0, 200));
    });
}

#[test]
fn an_import_with_a_trailing_slash_keeps_deletions_waiting() {
    a_pending_deletion_survives_an_import(|root| format!("{}/", root.display()));
}

#[test]
fn an_import_through_a_symlink_keeps_deletions_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("link");
    a_pending_deletion_survives_an_import(|root| {
        std::os::unix::fs::symlink(root, &link).unwrap();
        link.to_string_lossy().into_owned()
    });
}

#[test]
fn an_import_with_dot_segments_keeps_deletions_waiting() {
    a_pending_deletion_survives_an_import(|root| {
        let (parent, name) = (root.parent().unwrap(), root.file_name().unwrap());
        let (parent, name) = (parent.display(), name.to_string_lossy());
        format!("{parent}/./{name}/../{name}")
    });
}

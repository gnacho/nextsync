//! A deletion on the server only takes away what was synchronized and has not
//! changed since. Everything else stays on disk, and a deletion that fails is
//! retried.

mod support;

use native_engine::db::StateDb;
use native_engine::{
    CancelToken, Engine, EngineConfig, NullSink, Progress, ProgressSink, Provider, SyncSummary,
};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use support::{Pace, Server};

fn config(server: &Server, root: &Path) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        "",
    );
    cfg.max_retries = 0;
    cfg.delete_guard.enabled = false;
    cfg.exclude_patterns = vec!["*.tmp".to_string()];
    cfg
}

fn run(cfg: EngineConfig) -> SyncSummary {
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn sync(server: &Server, root: &Path) -> SyncSummary {
    run(config(server, root))
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

fn write_local(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// `(uploaded, deleted_local, deleted_remote, errors)`
fn counts(summary: &SyncSummary) -> (u32, u32, u32, u32) {
    (
        summary.uploaded,
        summary.deleted_local,
        summary.deleted_remote,
        summary.errors,
    )
}

/// A synchronized `docs` folder next to a file that stays.
fn synced_docs(files: &[&str]) -> (Server, tempfile::TempDir) {
    let server = Server::start();
    server.write("keep.txt", "keep");
    server.mkdir("docs");
    for file in files {
        if let Some((dir, _)) = file.rsplit_once('/') {
            if !server.exists(dir) {
                server.mkdir(dir);
            }
        }
        server.write(file, "synced");
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());
    (server, root)
}

#[test]
fn a_folder_deleted_on_the_server_keeps_what_the_server_never_had() {
    let (server, root) = synced_docs(&["docs/same.txt", "docs/sub/deep.txt", "docs/edited.txt"]);
    let root = root.path();
    write_local(root, "docs/new.txt", "new");
    write_local(root, "docs/.notes", "hidden");
    write_local(root, "docs/scratch.tmp", "excluded");
    write_local(root, "docs/edited.txt", "edited after the sync");
    std::os::unix::fs::symlink("../keep.txt", root.join("docs/link")).unwrap();
    server.remove("docs");

    let first = sync(&server, root);

    assert_eq!(read(root, "docs/new.txt").as_deref(), Some("new"));
    assert_eq!(read(root, "docs/.notes").as_deref(), Some("hidden"));
    assert_eq!(read(root, "docs/scratch.tmp").as_deref(), Some("excluded"));
    assert_eq!(
        read(root, "docs/edited.txt").as_deref(),
        Some("edited after the sync")
    );
    assert!(root.join("docs/link").is_symlink());
    assert!(!root.join("docs/same.txt").exists());
    assert!(!root.join("docs/sub").exists());
    // same.txt, sub/deep.txt and sub
    assert_eq!(counts(&first), (0, 3, 0, 0));

    // What is left and in scope goes back to the server.
    let second = sync(&server, root);
    assert_eq!(counts(&second), (2, 0, 0, 0));
    assert_eq!(server.read("docs/new.txt").as_deref(), Some("new"));
    assert_eq!(
        server.read("docs/edited.txt").as_deref(),
        Some("edited after the sync")
    );
    assert!(!server.exists("docs/.notes"));
    assert!(!server.exists("docs/scratch.tmp"));
    assert!(!server.exists("docs/same.txt"));

    assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 0));
    assert_eq!(read(root, "docs/.notes").as_deref(), Some("hidden"));
}

#[test]
fn a_folder_kept_only_for_ignored_files_is_not_created_again() {
    let (server, root) = synced_docs(&["docs/a.txt", "docs/sub/b.txt"]);
    let root = root.path();
    write_local(root, "docs/sub/.notes", "hidden");
    server.remove("docs");
    sync(&server, root);
    server.take_log();

    for _ in 0..2 {
        let summary = sync(&server, root);
        assert_eq!(counts(&summary), (0, 0, 0, 0));
        assert!(!server.exists("docs"));
    }
    let writes: Vec<String> = server
        .take_log()
        .into_iter()
        .filter(|line| !line.starts_with("PROPFIND"))
        .collect();
    assert_eq!(writes, Vec::<String>::new());
    assert_eq!(read(root, "docs/sub/.notes").as_deref(), Some("hidden"));

    // Something to upload brings the folder back.
    write_local(root, "docs/later.txt", "later");
    let summary = sync(&server, root);
    assert_eq!(counts(&summary), (1, 0, 0, 0));
    assert_eq!(server.read("docs/later.txt").as_deref(), Some("later"));
    assert!(!server.exists("docs/sub"));
}

/// Like [`synced_docs`], for any layout.
fn synced_tree(files: &[&str]) -> (Server, tempfile::TempDir) {
    let server = Server::start();
    server.write("keep.txt", "keep");
    for file in files {
        for (at, _) in file.match_indices('/') {
            if !server.exists(&file[..at]) {
                server.mkdir(&file[..at]);
            }
        }
        server.write(file, "synced");
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());
    (server, root)
}

/// The run that deletes leaves what it keeps for one more run, and says so.
#[test]
fn a_deletion_that_keeps_something_to_upload_asks_for_one_more_run() {
    for (rel, content) in [("docs/new", "new"), ("docs/a", "a longer edit")] {
        let (server, root) = synced_docs(&["docs/a"]);
        let root = root.path();
        write_local(root, rel, content);
        server.remove("docs");

        let runs: Vec<bool> = (0..3)
            .map(|_| sync(&server, root).another_sync_needed)
            .collect();

        assert_eq!(runs, [true, false, false], "{rel}");
        assert_eq!(server.read(rel).as_deref(), Some(content));
    }
}

#[test]
fn a_deletion_that_keeps_only_ignored_files_asks_for_no_more_runs() {
    let (server, root) = synced_docs(&["docs/a"]);
    let root = root.path();
    write_local(root, "docs/.notes", "hidden");
    server.remove("docs");

    assert!(!sync(&server, root).another_sync_needed);
}

/// Removes write permission, and gives it back so the directory can be cleaned.
struct ReadOnly(std::path::PathBuf);

impl ReadOnly {
    fn new(path: std::path::PathBuf) -> Self {
        set_mode(&path, 0o555).unwrap();
        Self(path)
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = set_mode(&self.0, 0o755);
    }
}

fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Something that gets in the way of a run. It is put there from inside the
/// run, after the scan, and unlike permission bits it also stops root.
enum Obstacle {
    /// A file where a directory was: nothing below it can be reached.
    FileForDirectory,
    /// A directory with content where a file has to go.
    DirectoryForFile,
}

struct Obstruct {
    root: std::path::PathBuf,
    at: &'static str,
    obstacle: Obstacle,
    /// Deleting this entry takes the obstacle away again, before the run ends.
    until: Option<&'static str>,
    placed: std::sync::atomic::AtomicBool,
}

impl Obstruct {
    fn new(root: &Path, at: &'static str, obstacle: Obstacle) -> Self {
        Self {
            root: root.to_path_buf(),
            at,
            obstacle,
            until: None,
            placed: Default::default(),
        }
    }

    fn lift(&self) {
        if !self.placed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let at = self.root.join(self.at);
        match self.obstacle {
            Obstacle::FileForDirectory => {
                std::fs::remove_file(&at).unwrap();
                std::fs::rename(self.root.join(".aside"), at).unwrap();
            }
            Obstacle::DirectoryForFile => std::fs::remove_dir_all(at).unwrap(),
        }
    }
}

impl ProgressSink for Obstruct {
    fn event(&self, p: Progress) {
        let placed = self.placed.load(std::sync::atomic::Ordering::SeqCst);
        if p.action == "mkdir" && !placed {
            let at = self.root.join(self.at);
            match self.obstacle {
                Obstacle::FileForDirectory => {
                    std::fs::rename(&at, self.root.join(".aside")).unwrap();
                    std::fs::write(at, "").unwrap();
                }
                Obstacle::DirectoryForFile => std::fs::create_dir_all(at.join("x")).unwrap(),
            }
            self.placed.store(true, std::sync::atomic::Ordering::SeqCst);
        } else if p.action == "delete" && Some(p.path.as_str()) == self.until {
            self.lift();
        }
    }
}

/// A run with `obstruct` in the way. The server gets a new folder first, whose
/// creation here is what tells the obstacle to step in.
fn obstructed(server: &Server, obstruct: &std::sync::Arc<Obstruct>) -> SyncSummary {
    static FOLDERS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = FOLDERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    server.mkdir(&format!("fresh{n}"));
    let summary = Engine::new(config(server, &obstruct.root))
        .run(obstruct.as_ref(), &CancelToken::new())
        .unwrap();
    assert!(
        obstruct.root.join(format!("fresh{n}")).exists(),
        "the run did not reach the obstacle"
    );
    obstruct.lift();
    summary
}

/// Makes the journal and the disk hold `rel` as synchronized, so that the next
/// run deletes it.
fn seed(root: &Path, rel: &str) {
    write_local(root, rel, "seeded");
    let meta = std::fs::metadata(root.join(rel)).unwrap();
    let mtime = meta.modified().unwrap();
    native_engine::StateDb::open(&root.join(".nextsync/state.db"))
        .unwrap()
        .upsert(&native_engine::DbEntry {
            path: rel.to_string(),
            is_dir: false,
            size: meta.len(),
            mtime: mtime
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            etag: "seeded".to_string(),
            fileid: None,
            inode: 0,
        })
        .unwrap();
}

#[test]
fn a_local_deletion_that_fails_is_retried_and_not_uploaded_back() {
    let (server, root) = synced_docs(&["docs/a.txt", "docs/b.txt"]);
    let root = root.path();
    let blocked = std::sync::Arc::new(Obstruct::new(root, "docs", Obstacle::FileForDirectory));
    server.remove("docs/a.txt");

    for _ in 0..3 {
        let summary = obstructed(&server, &blocked);
        assert_eq!(counts(&summary), (0, 0, 0, 1));
        assert!(!server.exists("docs/a.txt"));
    }

    assert_eq!(counts(&sync(&server, root)), (0, 1, 0, 0));
    assert!(!root.join("docs/a.txt").exists());
}

/// `docs/locked.txt` is deleted right after the content of `docs/locked` and
/// before the folders, so that is when the obstacle steps out.
fn blocked_folder(root: &Path) -> std::sync::Arc<Obstruct> {
    let mut blocked = Obstruct::new(root, "docs/locked", Obstacle::FileForDirectory);
    blocked.until = Some("docs/locked.txt");
    std::sync::Arc::new(blocked)
}

#[test]
fn a_failed_deletion_inside_a_deleted_folder_does_not_bring_the_folder_back() {
    let (server, root) = synced_docs(&["docs/locked/a.txt", "docs/locked.txt", "docs/b.txt"]);
    let root = root.path();
    let blocked = blocked_folder(root);
    server.remove("docs");

    for run in 0..3 {
        if run > 0 {
            seed(root, "docs/locked.txt");
        }
        let summary = obstructed(&server, &blocked);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.uploaded, 0);
        assert!(!server.exists("docs"));
    }

    sync(&server, root);
    assert!(!root.join("docs").exists());
    assert!(!server.exists("docs"));
}

#[test]
fn a_new_file_next_to_a_failed_deletion_still_reaches_the_server() {
    let (server, root) = synced_docs(&["docs/locked/a.txt", "docs/locked.txt"]);
    let root = root.path();
    let blocked = blocked_folder(root);
    write_local(root, "docs/new.txt", "new");
    server.remove("docs");
    let first = obstructed(&server, &blocked);
    assert_eq!((first.errors, first.another_sync_needed), (1, false));

    seed(root, "docs/locked.txt");
    assert!(!obstructed(&server, &blocked).another_sync_needed);

    assert_eq!(server.read("docs/new.txt").as_deref(), Some("new"));
    assert!(!server.exists("docs/locked/a.txt"));
}

/// The file cannot be moved to its new place: the old folder must not come
/// back on the server.
#[test]
fn a_move_that_fails_does_not_bring_the_old_folder_back() {
    let (server, root) = synced_tree(&["docs/a"]);
    let root = root.path();
    let blocked = std::sync::Arc::new(Obstruct::new(root, "papers/a", Obstacle::DirectoryForFile));
    server.rename("docs", "papers");

    let first = obstructed(&server, &blocked);
    let second = obstructed(&server, &blocked);
    let back = server.exists("docs");
    sync(&server, root);
    sync(&server, root);

    assert_eq!((first.errors, second.errors), (1, 1));
    assert_eq!(server.read("papers/a").as_deref(), Some("synced"));
    assert_eq!(read(root, "papers/a").as_deref(), Some("synced"));
    assert!(!back, "the old folder was created on the server again");
}

/// Same, when it is the destination folder that cannot be used.
#[test]
fn a_move_blocked_at_the_destination_does_not_bring_the_old_folder_back() {
    let (server, root) = synced_tree(&["docs/a", "dst/k"]);
    let root = root.path();
    let blocked = std::sync::Arc::new(Obstruct::new(root, "dst", Obstacle::FileForDirectory));
    server.rename("docs/a", "dst/a");
    server.remove("docs");

    let first = obstructed(&server, &blocked);
    sync(&server, root);
    let back = server.exists("docs");

    assert_eq!(first.errors, 1);
    assert!(!back, "the old folder was created on the server again");
}

/// Makes permission bits count for this thread even as root, which only skips
/// them because of `CAP_DAC_OVERRIDE`. Giving a capability up needs no
/// privileges.
fn obey_permissions() {
    const CAPABILITY_VERSION_3: u32 = 0x2008_0522;
    const CAP_DAC_OVERRIDE: u32 = 1;
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    unsafe extern "C" {
        fn capget(header: *mut Header, data: *mut Data) -> i32;
        fn capset(header: *mut Header, data: *const Data) -> i32;
    }
    let mut header = Header {
        version: CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [Data::default(); 2];
    // SAFETY: both pointers are valid for the call, and version 3 takes one
    // header and two data blocks.
    let read = unsafe { capget(&mut header, data.as_mut_ptr()) };
    assert_eq!(read, 0, "capget: {}", std::io::Error::last_os_error());
    data[0].effective &= !(1 << CAP_DAC_OVERRIDE);
    // SAFETY: as above.
    let written = unsafe { capset(&mut header, data.as_ptr()) };
    assert_eq!(written, 0, "capset: {}", std::io::Error::last_os_error());
}

/// The removal itself is refused, not the look at the file before it.
#[test]
fn a_removal_refused_by_the_system_is_retried() {
    // In its own thread: the capability is not given back.
    std::thread::spawn(|| {
        obey_permissions();
        let (server, root) = synced_docs(&["docs/a.txt"]);
        let root = root.path();
        let locked = ReadOnly::new(root.join("docs"));
        assert!(
            std::fs::write(root.join("docs/probe"), "").is_err(),
            "permissions are not enforced, so no removal can be refused"
        );
        server.remove("docs/a.txt");

        for _ in 0..2 {
            assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 1));
            assert!(!server.exists("docs/a.txt"));
        }

        drop(locked);
        assert_eq!(counts(&sync(&server, root)), (0, 1, 0, 0));
    })
    .join()
    .unwrap();
}

struct Events(std::sync::Mutex<Vec<String>>);

impl ProgressSink for Events {
    fn event(&self, p: Progress) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{} {}", p.action, p.path));
    }
}

/// The application log and the progress label are fed from these events.
#[test]
fn a_kept_file_is_not_announced_as_deleted() {
    let (server, root) = synced_tree(&["docs/edited"]);
    write_local(root.path(), "docs/edited", "a longer edit");
    server.remove("docs/edited");
    let sink = Events(Default::default());
    Engine::new(config(&server, root.path()))
        .run(&sink, &CancelToken::new())
        .unwrap();
    let events = sink.0.into_inner().unwrap();
    assert!(root.path().join("docs/edited").exists());
    assert!(
        !events.contains(&"delete docs/edited".to_string()),
        "{events:?}"
    );
}

fn marks(root: &Path) -> Vec<String> {
    native_engine::StateDb::open(&root.join(".nextsync/state.db"))
        .unwrap()
        .kept_dirs()
        .unwrap()
        .into_iter()
        .collect()
}

fn writes(server: &Server) -> Vec<String> {
    server
        .take_log()
        .into_iter()
        .filter(|l| !l.starts_with("PROPFIND"))
        .collect()
}

struct CancelAfter(CancelToken, std::sync::atomic::AtomicU32);

impl ProgressSink for CancelAfter {
    fn event(&self, p: Progress) {
        use std::sync::atomic::Ordering::SeqCst;
        if p.action == "delete" && self.1.fetch_sub(1, SeqCst) == 1 {
            self.0.cancel();
        }
    }
}

#[test]
fn an_untouched_folder_goes_away_downloaded_and_uploaded() {
    let (server, root) = synced_tree(&["docs/a", "docs/b", "docs/c"]);
    let root = root.path();
    // Uploaded from here: real nanosecond mtimes, one odd, one before 1970.
    write_local(root, "up/now.txt", "now");
    write_local(root, "up/frac.txt", "frac");
    write_local(root, "up/old.txt", "old");
    let set = |p: &str, s: i64, n: u32| {
        filetime::set_file_mtime(root.join(p), filetime::FileTime::from_unix_time(s, n)).unwrap()
    };
    set("up/frac.txt", 1_700_000_001, 999_999_999);
    set("up/old.txt", -5, 5);
    sync(&server, root);
    assert!(server.exists("up/old.txt"));
    // And one pass in between that only records.
    sync(&server, root);
    server.remove("docs");
    server.remove("up");
    server.take_log();
    let s = sync(&server, root);
    assert_eq!(counts(&s), (0, 8, 0, 0));
    assert!(!root.join("docs").exists() && !root.join("up").exists());
    assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 0));
    assert_eq!(writes(&server), Vec::<String>::new());
    assert!(marks(root).is_empty());
}

#[test]
fn a_file_edited_or_touched_wins_over_a_server_deletion() {
    let (server, root) = synced_tree(&["docs/edited", "docs/touched", "docs/same"]);
    let root = root.path();
    write_local(root, "docs/edited", "a longer edit");
    filetime::set_file_mtime(root.join("docs/touched"), filetime::FileTime::now()).unwrap();
    for f in ["edited", "touched", "same"] {
        server.remove(&format!("docs/{f}"));
    }
    // The edited and touched files are uploaded again in the same run, the
    // untouched one is deleted (#412).
    assert_eq!(counts(&sync(&server, root)), (2, 1, 0, 0));
    assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 0));
    assert_eq!(server.read("docs/edited").as_deref(), Some("a longer edit"));
    assert!(server.exists("docs/touched") && !server.exists("docs/same"));
}

/// A file deleted here but uploaded again on the server must not be deleted
/// from the server: the newer version wins and is downloaded (#412).
#[test]
fn a_local_deletion_does_not_take_a_newer_server_version() {
    let (server, root) = synced_tree(&["docs/a"]);
    let root = root.path();
    std::fs::remove_file(root.join("docs/a")).unwrap();
    server.write("docs/a", "newer version");

    let summary = sync(&server, root);

    assert_eq!(summary.downloaded, 1);
    assert_eq!(summary.deleted_remote, 0);
    assert_eq!(summary.errors, 0);
    assert_eq!(read(root, "docs/a").as_deref(), Some("newer version"));
    assert_eq!(server.read("docs/a").as_deref(), Some("newer version"));
}

/// The server takes everything below a folder with its DELETE, so nothing
/// below it is asked for on its own (#425).
#[test]
fn a_folder_deleted_here_costs_one_delete() {
    let flat: Vec<String> = (0..200).map(|n| format!("docs/f{n}")).collect();
    // The PROPFINDs: one for the root, two for the folder and one for each
    // folder in it before it goes, and two that close the run. None of them
    // grows with the number of files.
    for (files, listings) in [
        (vec!["docs/a", "docs/sub/b"], 6),
        (flat.iter().map(String::as_str).collect(), 5),
    ] {
        let (server, root) = synced_tree(&files);
        let root = root.path();
        std::fs::remove_dir_all(root.join("docs")).unwrap();
        server.take_log();

        assert_eq!(sync(&server, root).errors, 0);

        let (propfinds, rest): (Vec<String>, Vec<String>) = server
            .take_log()
            .into_iter()
            .partition(|line| line.starts_with("PROPFIND"));
        assert_eq!(rest, ["DELETE docs"]);
        assert_eq!(propfinds.len(), listings, "{propfinds:?}");
        assert!(!server.exists("docs") && server.exists("keep.txt"));

        sync(&server, root);
        assert!(!server.take_log().iter().any(|l| l.starts_with("DELETE")));
    }
}

/// Names that only share their start are not inside each other. Many of them
/// sort between a folder and what it holds.
#[test]
fn folders_deleted_together_cost_one_delete_each() {
    for (folders, gone) in [
        (vec!["docs", "docs-old"], vec!["docs", "docs-old"]),
        (
            vec!["docs", "docs 2", "docs.bak"],
            vec!["docs", "docs 2", "docs.bak"],
        ),
        (
            vec!["docs", "docs2", "docs_old"],
            vec!["docs", "docs2", "docs_old"],
        ),
        (vec!["a", "a/b", "a-b"], vec!["a", "a-b"]),
    ] {
        let files: Vec<String> = folders
            .iter()
            .flat_map(|dir| [format!("{dir}/f"), format!("{dir}/sub/g")])
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let (server, root) = synced_tree(&files);
        let root = root.path();
        for dir in &gone {
            std::fs::remove_dir_all(root.join(dir)).unwrap();
        }
        server.take_log();

        let summary = sync(&server, root);

        assert_eq!(summary.errors, 0);
        let mut log = server.take_log();
        log.retain(|line| !line.starts_with("PROPFIND"));
        let expected: Vec<String> = gone.iter().map(|dir| format!("DELETE {dir}")).collect();
        assert_eq!(log, expected);
        assert!(folders.iter().all(|dir| !server.exists(dir)));
    }
}

/// A folder that goes away says nothing about the one next to it: that one is
/// still looked at, and what was never synchronized keeps it.
#[test]
fn a_deleted_folder_does_not_speak_for_its_neighbour() {
    let (server, root) = synced_tree(&["docs/a", "docs-old/a", "docs-old/theirs.tmp"]);
    let root = root.path();
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    std::fs::remove_dir_all(root.join("docs-old")).unwrap();
    server.take_log();

    assert_eq!(sync(&server, root).errors, 0);

    let mut log = server.take_log();
    log.retain(|line| !line.starts_with("PROPFIND"));
    assert_eq!(log, ["DELETE docs", "DELETE docs-old/a"]);
    assert_eq!(
        server.read("docs-old/theirs.tmp").as_deref(),
        Some("synced")
    );
}

/// A dry run reports each side's deletions as the run that follows does, and
/// changes nothing on the server, on disk or in the journal (#425).
#[test]
fn a_dry_run_counts_deletions_on_the_side_they_happen() {
    for (here, there, expected) in [
        (true, false, (0, 0, 4, 0)),
        (false, true, (0, 3, 0, 0)),
        (true, true, (0, 3, 4, 0)),
    ] {
        let (server, root) = synced_tree(&["docs/a", "docs/sub/b", "theirs/c", "theirs/d"]);
        let root = root.path();
        if here {
            std::fs::remove_dir_all(root.join("docs")).unwrap();
        }
        if there {
            server.remove("theirs");
        }
        let mut cfg = config(&server, root);
        let journal = StateDb::open(&cfg.db_path()).unwrap();
        let rows = journal.load_all().unwrap();
        cfg.dry_run = true;
        server.take_log();

        let dry = run(cfg);

        assert_eq!(counts(&dry), expected);
        let log = server.take_log();
        assert!(log.iter().all(|l| l.starts_with("PROPFIND")), "{log:?}");
        assert_eq!(root.join("docs").exists(), !here);
        assert!(root.join("theirs/c").exists() && root.join("theirs/d").exists());
        assert_eq!(journal.load_all().unwrap(), rows);
        assert_eq!(counts(&sync(&server, root)), expected);
    }
}

/// What a folder deleted here holds says nothing about one next to it.
#[test]
fn a_folder_whose_name_starts_like_a_deleted_one_stays() {
    let (server, root) = synced_tree(&["docs/a", "docs-old/a"]);
    let root = root.path();
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    server.take_log();

    assert_eq!(sync(&server, root).errors, 0);

    let mut log = server.take_log();
    log.retain(|line| !line.starts_with("PROPFIND"));
    assert_eq!(log, ["DELETE docs"]);
    assert!(server.exists("docs-old/a") && root.join("docs-old/a").exists());
}

/// A file someone added to a folder deleted here survives: the folder is not
/// deleted recursively, the file is downloaded, and no request gets a 404.
#[test]
fn a_new_server_file_in_a_locally_deleted_folder_survives() {
    let (server, root) = synced_tree(&["docs/a"]);
    let root = root.path();
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    server.write("docs/new.txt", "new");

    let summary = sync(&server, root);

    assert_eq!(summary.downloaded, 1);
    assert_eq!(summary.errors, 0);
    assert!(!server.exists("docs/a"));
    assert_eq!(server.read("docs/new.txt").as_deref(), Some("new"));
    assert_eq!(read(root, "docs/new.txt").as_deref(), Some("new"));
}

#[test]
fn a_changed_server_file_keeps_a_locally_deleted_folder() {
    let (server, root) = synced_tree(&["docs/a", "docs/sub/b"]);
    let root = root.path();
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    server.write("docs/sub/b", "newer version");
    server.take_log();

    let summary = sync(&server, root);

    assert_eq!(summary.errors, 0);
    let mut log = server.take_log();
    log.retain(|line| line.starts_with("DELETE"));
    assert_eq!(log, ["DELETE docs/a"]);
    assert_eq!(server.read("docs/sub/b").as_deref(), Some("newer version"));
    assert_eq!(read(root, "docs/sub/b").as_deref(), Some("newer version"));
}

/// A hidden file on the server is dropped from the listing, so only the folder
/// ETag moving says the folder still has content. It must not be deleted with
/// the folder (#412).
#[test]
fn a_hidden_server_file_keeps_a_locally_deleted_folder() {
    let (server, root) = synced_tree(&["docs/a"]);
    let root = root.path();
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    server.write("docs/.secret", "hidden");

    let summary = sync(&server, root);

    assert_eq!(summary.errors, 0);
    assert!(!server.exists("docs/a"));
    assert_eq!(server.read("docs/.secret").as_deref(), Some("hidden"));
}

#[test]
fn removing_a_kept_folder_leaves_no_mark() {
    let (server, root) = synced_tree(&["docs/a", "docs/sub/b"]);
    let root = root.path();
    write_local(root, "docs/sub/.h", "h");
    server.remove("docs");
    sync(&server, root);
    assert_eq!(marks(root), ["docs", "docs/sub"]);
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    server.take_log();
    assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 0));
    assert_eq!(writes(&server), Vec::<String>::new());
    assert!(marks(root).is_empty());
}

#[test]
fn a_kept_folder_back_on_the_server_is_merged() {
    let (server, root) = synced_tree(&["docs/a", "docs/sub/b"]);
    let root = root.path();
    write_local(root, "docs/sub/.h", "h");
    server.remove("docs");
    sync(&server, root);
    server.mkdir("docs");
    server.mkdir("docs/sub");
    server.write("docs/sub/z", "other");
    let s = sync(&server, root);
    assert_eq!(counts(&s), (0, 0, 0, 0));
    assert_eq!(read(root, "docs/sub/z").as_deref(), Some("other"));
    assert_eq!(read(root, "docs/sub/.h").as_deref(), Some("h"));
    assert!(marks(root).is_empty());
    // And a second deletion works the same way.
    server.remove("docs");
    assert_eq!(counts(&sync(&server, root)), (0, 1, 0, 0));
    assert_eq!(read(root, "docs/sub/.h").as_deref(), Some("h"));
    sync(&server, root);
    assert!(!server.exists("docs"));
}

#[test]
fn ignored_files_that_come_into_scope_are_uploaded() {
    let (server, root) = synced_tree(&["docs/a", "docs/sub/b"]);
    let root = root.path();
    write_local(root, "docs/sub/.h", "h");
    write_local(root, "docs/x.tmp", "x");
    server.remove("docs");
    sync(&server, root);
    let mut cfg = config(&server, root);
    cfg.sync_hidden_files = true;
    cfg.exclude_patterns.clear();
    let s = run(cfg);
    assert_eq!(counts(&s), (2, 0, 0, 0));
    assert_eq!(server.read("docs/sub/.h").as_deref(), Some("h"));
    assert_eq!(server.read("docs/x.tmp").as_deref(), Some("x"));
    assert!(marks(root).is_empty());
}

#[test]
fn a_new_file_inside_an_inner_kept_folder_is_uploaded() {
    let (server, root) = synced_tree(&["docs/a", "docs/sub/b"]);
    let root = root.path();
    write_local(root, "docs/sub/.h", "h");
    server.remove("docs");
    sync(&server, root);
    write_local(root, "docs/sub/new", "n");
    assert_eq!(counts(&sync(&server, root)), (1, 0, 0, 0));
    assert_eq!(server.read("docs/sub/new").as_deref(), Some("n"));
    assert!(marks(root).is_empty());
}

#[test]
fn the_next_run_uploads_what_was_kept_with_an_unchanged_root_etag() {
    let (server, root) = synced_tree(&["docs/a"]);
    let root = root.path();
    write_local(root, "docs/new", "new");
    server.remove("docs");
    sync(&server, root);
    server.take_log();
    sync(&server, root);
    let log = server.take_log();
    assert!(!log[..log
        .iter()
        .position(|l| l.starts_with("MKCOL docs"))
        .unwrap()]
        .iter()
        .any(|l| l == "PROPFIND keep.txt"));
    assert_eq!(server.read("docs/new").as_deref(), Some("new"));
}

#[test]
fn cancelled_at_every_point_the_next_runs_finish() {
    for n in 1..=3 {
        let (server, root) = synced_tree(&["docs/a", "docs/sub/b", "docs/edited", "docs/z"]);
        let root = root.path();
        write_local(root, "docs/new", "new");
        write_local(root, "docs/edited", "a longer edit");
        write_local(root, "docs/sub/.h", "h");
        server.remove("docs");
        let cancel = CancelToken::new();
        let sink = CancelAfter(cancel.clone(), n.into());
        let r = Engine::new(config(&server, root)).run(&sink, &cancel);
        assert!(r.is_err());
        for _ in 0..3 {
            sync(&server, root);
        }
        assert_eq!(server.read("docs/new").as_deref(), Some("new"), "{n}");
        assert_eq!(server.read("docs/edited").as_deref(), Some("a longer edit"));
        assert_eq!(read(root, "docs/sub/.h").as_deref(), Some("h"));
        for gone in ["docs/a", "docs/z", "docs/sub/b"] {
            assert!(
                !server.exists(gone) && !root.join(gone).exists(),
                "{n} {gone}"
            );
        }
        assert!(!server.exists("docs/sub"), "{n}");
    }
}

#[test]
fn the_engine_guard_stops_a_deleted_folder_before_it_is_touched() {
    let files: Vec<String> = (0..6).map(|n| format!("docs/f{n}")).collect();
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    let (server, root) = synced_tree(&names);
    let root = root.path();
    write_local(root, "docs/new", "new");
    server.remove("docs");
    let mut cfg = config(&server, root);
    cfg.delete_guard.enabled = true;
    let r = Engine::new(cfg).run(&NullSink, &CancelToken::new());
    assert!(matches!(r, Err(native_engine::Error::Safety(_))));
    assert!(root.join("docs/f0").exists() && root.join("docs/new").exists());
    assert!(marks(root).is_empty());
}

/// Renaming a synchronized folder locally must not read as a mass deletion in
/// the engine guard (issue #418): the old names match the new uploads by size
/// and mtime, so the run propagates the rename instead of aborting every pass.
#[test]
fn renaming_a_folder_locally_does_not_trip_the_engine_guard() {
    let files: Vec<String> = (0..30).map(|n| format!("docs/f{n:02}")).collect();
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    let (server, root) = synced_tree(&names);
    let root = root.path();
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    let mut cfg = config(&server, root);
    cfg.delete_guard.enabled = true;

    let summary = run(cfg);

    assert_eq!(summary.exit, native_engine::ExitState::Success);
    assert!(!server.exists("docs"));
    for n in 0..30 {
        assert_eq!(
            server.read(&format!("papers/f{n:02}")).as_deref(),
            Some("synced"),
            "papers/f{n:02}"
        );
    }
}

#[test]
fn a_folder_renamed_on_the_server_is_not_duplicated() {
    let (server, root) = synced_tree(&["docs/a", "docs/sub/b", "docs/edited"]);
    let root = root.path();
    write_local(root, "docs/edited", "a longer edit");
    server.rename("docs", "papers");
    for _ in 0..3 {
        sync(&server, root);
    }
    assert!(!root.join("docs").exists());
    assert!(!server.exists("docs"));
    assert_eq!(server.read("papers/a").as_deref(), Some("synced"));
    assert_eq!(
        server.read("papers/edited").as_deref(),
        Some("a longer edit")
    );
    assert_eq!(read(root, "papers/sub/b").as_deref(), Some("synced"));
}

#[test]
fn a_renamed_folder_keeps_its_new_and_hidden_files() {
    let (server, root) = synced_tree(&["docs/a"]);
    let root = root.path();
    write_local(root, "docs/new", "new");
    write_local(root, "docs/.h", "h");
    server.rename("docs", "papers");
    for _ in 0..3 {
        sync(&server, root);
    }
    assert_eq!(read(root, "docs/new").as_deref(), Some("new"));
    assert_eq!(read(root, "docs/.h").as_deref(), Some("h"));
    assert!(!root.join("docs/a").exists() && !server.exists("docs/a"));
    assert_eq!(server.read("docs/new").as_deref(), Some("new"));
}

/// Replaces `link` with a link to `target` before anything is deleted.
struct LinkOnMkdir {
    link: std::path::PathBuf,
    target: std::path::PathBuf,
}

impl ProgressSink for LinkOnMkdir {
    fn event(&self, p: Progress) {
        if p.action == "mkdir" {
            std::fs::remove_file(&self.link).unwrap();
            std::os::unix::fs::symlink(&self.target, &self.link).unwrap();
        }
    }
}

#[test]
fn symlinks_are_kept_and_not_followed() {
    let (server, root) = synced_tree(&["docs/a", "docs/sub/b", "other/b", "target/kept"]);
    let root = root.path();
    std::os::unix::fs::symlink(root.join("target"), root.join("docs/dirlink")).unwrap();
    std::os::unix::fs::symlink(root.join("nothing"), root.join("docs/broken")).unwrap();
    // A synchronized folder replaced by a link to another one.
    std::fs::remove_dir_all(root.join("docs/sub")).unwrap();
    std::os::unix::fs::symlink(root.join("other"), root.join("docs/sub")).unwrap();
    server.remove("docs");
    server.take_log();
    sync(&server, root);
    sync(&server, root);
    assert!(root.join("docs/dirlink").is_symlink() && root.join("docs/broken").is_symlink());
    assert!(root.join("docs/sub").is_symlink());
    assert_eq!(read(root, "target/kept").as_deref(), Some("synced"));
    assert_eq!(read(root, "other/b").as_deref(), Some("synced"));
    assert_eq!(server.read("other/b").as_deref(), Some("synced"));
    assert_eq!(writes(&server), Vec::<String>::new());

    // A file that turns into a link during the run, to one with the same size
    // and date.
    let (server, root) = synced_tree(&["docs/a", "other/a"]);
    let root = root.path();
    server.remove("docs");
    server.mkdir("fresh");
    let sink = LinkOnMkdir {
        link: root.join("docs/a"),
        target: root.join("other/a"),
    };
    Engine::new(config(&server, root))
        .run(&sink, &CancelToken::new())
        .unwrap();
    assert!(root.join("docs/a").is_symlink(), "the link was deleted");
    assert_eq!(read(root, "other/a").as_deref(), Some("synced"));
}

#[test]
fn a_stuck_deletion_is_retried_and_always_reported() {
    let (server, root) = synced_tree(&["docs/sub/a", "docs/sub/b"]);
    let root = root.path();
    let blocked = std::sync::Arc::new(Obstruct::new(root, "docs/sub", Obstacle::FileForDirectory));
    server.remove("docs/sub/a");
    server.remove("docs/sub/b");

    for _ in 0..6 {
        let summary = obstructed(&server, &blocked);
        assert_eq!(summary.exit, native_engine::ExitState::Failed);
        assert_eq!(counts(&summary), (0, 0, 0, 2));
    }

    assert!(!server.exists("docs/sub/a") && !server.exists("docs/sub/b"));
    assert_eq!(counts(&sync(&server, root)), (0, 2, 0, 0));
}

/// Has the server refuse `up.txt` until the engine leaves it alone. From then
/// on every run ends with one error (#416).
fn refuse_a_file(server: &Server, root: &Path) {
    write_local(root, "up.txt", "refused");
    server.fail("PUT", "up.txt", 400, 3);
    for _ in 0..3 {
        assert_eq!(counts(&sync(server, root)), (0, 0, 0, 1));
    }
    server.take_log();
    assert_eq!(counts(&sync(server, root)), (0, 0, 0, 1));
    assert!(!server.take_log().contains(&"PUT up.txt".to_string()));
}

/// Deletions are never skipped, however often they fail, and the error of a
/// skipped file is not taken for theirs (#411 with #416).
#[test]
fn a_failed_deletion_next_to_a_skipped_file_is_retried_until_it_works() {
    let (server, root) = synced_tree(&["docs/sub/a"]);
    let root = root.path();
    refuse_a_file(&server, root);
    let blocked = std::sync::Arc::new(Obstruct::new(root, "docs/sub", Obstacle::FileForDirectory));
    server.remove("docs/sub/a");

    for _ in 0..5 {
        assert_eq!(counts(&obstructed(&server, &blocked)), (0, 0, 0, 2));
    }

    assert_eq!(counts(&sync(&server, root)), (0, 1, 0, 1));
    assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 1));
    assert!(!server.exists("docs/sub/a") && !root.join("docs/sub/a").exists());
}

#[test]
fn a_skipped_file_does_not_hold_back_what_a_deleted_folder_keeps() {
    let (server, root) = synced_docs(&["docs/a"]);
    let root = root.path();
    refuse_a_file(&server, root);
    write_local(root, "docs/new", "new");
    server.remove("docs");

    let summary = sync(&server, root);
    assert_eq!(counts(&summary), (0, 1, 0, 1));
    assert!(summary.another_sync_needed);

    assert_eq!(counts(&sync(&server, root)), (1, 0, 0, 1));
    assert_eq!(server.read("docs/new").as_deref(), Some("new"));
}

/// Deletions never enter the list of skipped paths (#416).
#[test]
fn a_deletion_the_server_refuses_many_times_is_never_skipped() {
    let (server, root) = synced_docs(&["docs/a.txt", "docs/b.txt"]);
    let root = root.path();
    std::fs::remove_file(root.join("docs/a.txt")).unwrap();
    server.fail("DELETE", "docs/a.txt", 400, 5);

    for _ in 0..5 {
        assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 1));
        assert!(!root.join("docs/a.txt").exists());
    }

    assert_eq!(counts(&sync(&server, root)), (0, 0, 1, 0));
    assert!(!server.exists("docs/a.txt"));
}

/// An upload skipped after repeated failures is still only on this computer.
#[test]
fn a_kept_file_the_server_keeps_refusing_stays_on_disk() {
    let (server, root) = synced_docs(&["docs/a.txt"]);
    let root = root.path();
    write_local(root, "docs/a.txt", "edited here");
    server.remove("docs");
    server.fail("PUT", "docs/a.txt", 400, usize::MAX);

    sync(&server, root);
    for _ in 0..5 {
        assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 1));
        assert_eq!(read(root, "docs/a.txt").as_deref(), Some("edited here"));
    }
}

/// What a cut download leaves behind belongs to the engine (#419), so it does
/// not keep a folder the server deleted. A file of the user named alike does.
#[test]
fn a_cut_download_does_not_keep_a_deleted_folder() {
    let (server, root) = synced_docs(&["docs/b.txt", "other/b.txt"]);
    let root = root.path();
    write_local(root, "other/mine.part", "mine");
    server.mkdir("docs/sub");
    server.write("docs/sub/big", "0123456789");
    server.write("docs/big", "0123456789");
    server.pace(Some(Pace {
        piece: 4,
        gap: Duration::ZERO,
        silent_after: Some(4),
    }));
    let mut cfg = config(&server, root);
    cfg.timeout = Duration::from_secs(1);
    assert_eq!(run(cfg).errors, 2);
    let part = |rel: &str| native_engine::transfer::temp_path(&root.join(rel));
    assert!(part("docs/big").exists() && part("docs/sub/big").exists());

    server.pace(None);
    server.remove("docs");
    server.remove("other");
    sync(&server, root);

    assert!(
        !root.join("docs").exists(),
        "the folder stayed for a leftover"
    );
    assert_eq!(read(root, "other/mine.part").as_deref(), Some("mine"));
    assert!(!server.exists("docs") && !server.exists("other"));
}

/// #387: the local scan stopped at 64 levels while the server listing did not,
/// so the next run deleted from the server whatever was below.
#[test]
fn a_very_deep_tree_is_never_deleted_from_the_server() {
    let server = Server::start();
    let mut dir = String::from("d");
    server.mkdir(&dir);
    for _ in 1..70 {
        dir.push_str("/d");
        server.mkdir(&dir);
    }
    let file = format!("{dir}/a.txt");
    server.write(&file, "deep");
    let root = tempfile::tempdir().unwrap();
    let root = root.path();

    assert_eq!(sync(&server, root).downloaded, 1);
    assert_eq!(counts(&sync(&server, root)), (0, 0, 0, 0));
    assert_eq!(server.read(&file).as_deref(), Some("deep"));

    // That deep, local changes travel like anywhere else.
    write_local(root, &file, "edited here");
    write_local(root, &format!("{dir}/new.txt"), "new");
    assert_eq!(counts(&sync(&server, root)), (2, 0, 0, 0));
    assert_eq!(server.read(&file).as_deref(), Some("edited here"));
    std::fs::remove_file(root.join(&file)).unwrap();
    assert_eq!(counts(&sync(&server, root)), (0, 0, 1, 0));
    assert!(!server.exists(&file) && server.exists(&dir));
}

/// An earlier version uploaded the journal of a folder configured inside this
/// one. Leaving it out now must not read as a deletion on either side.
#[test]
fn a_nested_journal_that_was_uploaded_survives_on_both_sides() {
    const JOURNAL: &str = "docs/.nextsync/state.db";
    // With the same listing as before, and with a server that changed.
    for changed in [false, true] {
        let (server, root) = synced_docs(&["docs/a.txt"]);
        let root = root.path();
        server.mkdir("docs/.nextsync");
        server.write(JOURNAL, "seeded");
        let run_hidden = || {
            let mut cfg = config(&server, root);
            cfg.sync_hidden_files = true;
            run(cfg)
        };
        run_hidden();
        seed(root, JOURNAL);
        if changed {
            server.write("docs/b.txt", "b");
        }
        server.take_log();

        for _ in 0..2 {
            let summary = run_hidden();
            assert_eq!(counts(&summary), (0, 0, 0, 0));
        }

        assert_eq!(read(root, JOURNAL).as_deref(), Some("seeded"));
        assert_eq!(server.read(JOURNAL).as_deref(), Some("seeded"));
        let writes: Vec<String> = server
            .take_log()
            .into_iter()
            .filter(|line| !line.starts_with("PROPFIND") && !line.starts_with("GET"))
            .collect();
        assert_eq!(writes, Vec::<String>::new());
        let rows = native_engine::StateDb::open(&root.join(".nextsync/state.db"))
            .unwrap()
            .load_all()
            .unwrap();
        assert!(!rows.iter().any(|row| row.path.contains(".nextsync")));
    }
}

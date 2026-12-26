//! A deletion on the server only takes away what was synchronized and has not
//! changed since. Everything else stays on disk, and a deletion that fails is
//! retried.

mod support;

use native_engine::{
    CancelToken, Engine, EngineConfig, NullSink, Progress, ProgressSink, Provider, SyncSummary,
};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use support::Server;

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
        set_mode(&path, 0o555);
        Self(path)
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        set_mode(&self.0, 0o755);
    }
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_local_deletion_that_fails_is_retried_and_not_uploaded_back() {
    let (server, root) = synced_docs(&["docs/a.txt", "docs/b.txt"]);
    let root = root.path();
    let locked = ReadOnly::new(root.join("docs"));
    server.remove("docs/a.txt");

    for _ in 0..3 {
        let summary = sync(&server, root);
        assert_eq!(counts(&summary), (0, 0, 0, 1));
        assert!(!server.exists("docs/a.txt"));
    }

    drop(locked);
    assert_eq!(counts(&sync(&server, root)), (0, 1, 0, 0));
    assert!(!root.join("docs/a.txt").exists());
}

#[test]
fn a_failed_deletion_inside_a_deleted_folder_does_not_bring_the_folder_back() {
    let (server, root) = synced_docs(&["docs/locked/a.txt", "docs/b.txt"]);
    let root = root.path();
    let locked = ReadOnly::new(root.join("docs/locked"));
    server.remove("docs");

    for _ in 0..3 {
        let summary = sync(&server, root);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.uploaded, 0);
        assert!(!server.exists("docs"));
    }

    // A new file next to the stuck one still reaches the server.
    write_local(root, "docs/new.txt", "new");
    sync(&server, root);
    sync(&server, root);
    assert_eq!(server.read("docs/new.txt").as_deref(), Some("new"));
    assert!(!server.exists("docs/locked/a.txt"));

    drop(locked);
    sync(&server, root);
    assert!(!root.join("docs/locked").exists());
    assert!(!server.exists("docs/locked"));
    assert_eq!(read(root, "docs/new.txt").as_deref(), Some("new"));
}

/// The file cannot be moved out of the old folder: the old folder must not
/// come back on the server.
#[test]
fn a_move_that_fails_does_not_bring_the_old_folder_back() {
    let (server, root) = synced_tree(&["docs/a"]);
    let root = root.path();
    server.rename("docs", "papers");
    let mode = |m| {
        std::fs::set_permissions(root.join("docs"), std::fs::Permissions::from_mode(m)).unwrap()
    };
    mode(0o555);
    let first = sync(&server, root);
    let second = sync(&server, root);
    let back = server.exists("docs");
    mode(0o755);
    sync(&server, root);
    sync(&server, root);
    assert_eq!((first.errors, second.errors), (1, 1));
    assert_eq!(server.read("papers/a").as_deref(), Some("synced"));
    assert_eq!(read(root, "papers/a").as_deref(), Some("synced"));
    assert!(!back, "the old folder was created on the server again");
}

/// Same, when it is the destination that cannot be written.
#[test]
fn a_move_blocked_at_the_destination_does_not_bring_the_old_folder_back() {
    let (server, root) = synced_tree(&["docs/a", "dst/k"]);
    let root = root.path();
    server.rename("docs/a", "dst/a");
    server.remove("docs");
    let mode =
        |m| std::fs::set_permissions(root.join("dst"), std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    sync(&server, root);
    let after_first = read(root, "docs/a");
    sync(&server, root);
    let back = server.exists("docs");
    mode(0o755);
    sync(&server, root);
    assert!(!back, "the old folder was created on the server again");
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

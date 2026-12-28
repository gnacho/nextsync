//! An edit made while a run is in flight must never be overwritten or taken
//! for synchronized (#413). The plan comes from a scan made at the start of
//! the run, so every destructive step checks the file again just before it
//! acts, and the journal records what was downloaded right after it landed.

mod support;

use native_engine::{
    CancelToken, Engine, EngineConfig, NullSink, Progress, ProgressSink, Provider, SyncSummary,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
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
    cfg
}

fn sync(server: &Server, root: &Path) -> SyncSummary {
    Engine::new(config(server, root))
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

/// The content of the conflicted copy of `a.txt`, if one was written.
fn conflicted_copy(root: &Path) -> Option<String> {
    for entry in std::fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("a (Nextcloud conflicted copy ") {
            return std::fs::read_to_string(entry.path()).ok();
        }
    }
    None
}

/// Edits `a.txt` the first time its download starts, as if the user saved the
/// file while the run was fetching it.
struct EditOnDownload<'a> {
    root: &'a Path,
    done: AtomicBool,
}

impl ProgressSink for EditOnDownload<'_> {
    fn event(&self, p: Progress) {
        if p.action == "download" && p.path == "a.txt" && !self.done.swap(true, Ordering::SeqCst) {
            std::fs::write(self.root.join("a.txt"), "my edit").unwrap();
        }
    }
}

#[test]
fn an_edit_made_when_its_download_starts_is_kept_and_resolved_as_a_conflict() {
    let server = Server::start();
    server.write("a.txt", "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.write("a.txt", "new version");
    let sink = EditOnDownload {
        root: root.path(),
        done: AtomicBool::new(false),
    };
    let summary = Engine::new(config(&server, root.path()))
        .run(&sink, &CancelToken::new())
        .unwrap();

    // The edit survives in place and nothing is counted as a failure.
    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("my edit"));
    assert_eq!(summary.downloaded, 0);
    assert_eq!(summary.errors, 0);
    assert!(summary.another_sync_needed);

    // The next run resolves it: the edit survives as a conflicted copy.
    let second = sync(&server, root.path());
    assert_eq!(second.conflicts, 1);
    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("new version"));
    assert_eq!(conflicted_copy(root.path()).as_deref(), Some("my edit"));
}

/// Edits `a.txt` when `b.txt` starts to download. With one download worker,
/// `a.txt` has already landed by then, so the edit happens after its arrival
/// but before the batch ends and the journal is written.
struct EditAfterArrival<'a>(&'a Path);

impl ProgressSink for EditAfterArrival<'_> {
    fn event(&self, p: Progress) {
        if p.action == "download" && p.path == "b.txt" {
            std::fs::write(self.0.join("a.txt"), "my edit").unwrap();
        }
    }
}

#[test]
fn an_edit_after_arrival_but_before_the_batch_ends_is_uploaded_next() {
    std::env::set_var("NATIVE_DOWNLOAD_WORKERS", "1");
    let server = Server::start();
    server.write("a.txt", "old-a");
    server.write("b.txt", "old-b");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.write("a.txt", "new-a");
    server.write("b.txt", "new-b");
    let summary = Engine::new(config(&server, root.path()))
        .run(&EditAfterArrival(root.path()), &CancelToken::new())
        .unwrap();

    assert_eq!(summary.downloaded, 2);
    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("my edit"));
    assert_eq!(read(root.path(), "b.txt").as_deref(), Some("new-b"));

    // The edit is not journaled as synchronized: the next run uploads it.
    let second = sync(&server, root.path());
    assert_eq!(second.uploaded, 1);
    assert_eq!(server.read("a.txt").as_deref(), Some("my edit"));
}

/// Moves `a.txt` away when `b.txt` starts to download, so that the file is
/// gone before the batch ends. Reading its metadata then must not abort the
/// run and stop the rest of the batch from being recorded.
struct MoveAfterArrival<'a>(&'a Path);

impl ProgressSink for MoveAfterArrival<'_> {
    fn event(&self, p: Progress) {
        if p.action == "download" && p.path == "b.txt" {
            let _ = std::fs::rename(self.0.join("a.txt"), self.0.join("a.txt.moved"));
        }
    }
}

#[test]
fn a_download_moved_before_the_batch_ends_does_not_abort_the_run() {
    std::env::set_var("NATIVE_DOWNLOAD_WORKERS", "1");
    let server = Server::start();
    server.write("a.txt", "old-a");
    server.write("b.txt", "old-b");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.write("a.txt", "new-a");
    server.write("b.txt", "new-b");
    let result = Engine::new(config(&server, root.path()))
        .run(&MoveAfterArrival(root.path()), &CancelToken::new());

    assert!(result.is_ok(), "the run must not abort: {result:?}");
    assert_eq!(read(root.path(), "b.txt").as_deref(), Some("new-b"));
    assert_eq!(read(root.path(), "a.txt.moved").as_deref(), Some("new-a"));
}

/// Writes a newer version on the server the moment our upload of `a.txt`
/// finishes, before the end-of-run listing that used to supply the journal's
/// ETag.
struct WriteAfterUpload<'a>(&'a Server);

impl ProgressSink for WriteAfterUpload<'_> {
    fn event(&self, p: Progress) {
        if p.action == "upload" && p.bytes_total > 0 && p.bytes_done == p.bytes_total {
            self.0.write("a.txt", "theirs");
        }
    }
}

#[test]
fn a_version_saved_by_someone_else_after_our_upload_is_not_recorded_as_ours() {
    let server = Server::start();
    server.write("a.txt", "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    std::fs::write(root.path().join("a.txt"), "mine").unwrap();
    let summary = Engine::new(config(&server, root.path()))
        .run(&WriteAfterUpload(&server), &CancelToken::new())
        .unwrap();

    assert_eq!(summary.uploaded, 1);
    assert_eq!(server.read("a.txt").as_deref(), Some("theirs"));

    // "theirs" is a remote change, not ours: the next run downloads it.
    let third = sync(&server, root.path());
    assert_eq!(third.downloaded, 1);
    assert_eq!(server.read("a.txt").as_deref(), Some("theirs"));
    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("theirs"));
}

/// Writes a newer version on the server the moment our upload of `a.txt`
/// starts, after the listing but before the PUT goes out (#414).
struct WriteBeforeUpload<'a>(&'a Server);

impl ProgressSink for WriteBeforeUpload<'_> {
    fn event(&self, p: Progress) {
        if p.action == "upload"
            && p.path == "a.txt"
            && p.bytes_done == 0
            && self.0.read("a.txt").as_deref() == Some("base")
        {
            self.0.write("a.txt", "theirs");
        }
    }
}

/// #414: the upload of an already-synchronized file is guarded by the listed
/// ETag, so a version another client saved after the listing survives.
#[test]
fn a_version_saved_after_the_listing_but_before_the_upload_is_not_overwritten() {
    let server = Server::start();
    server.write("a.txt", "base");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    // A local edit queues an upload of the already-synchronized file.
    std::fs::write(root.path().join("a.txt"), "mine").unwrap();
    let summary = Engine::new(config(&server, root.path()))
        .run(&WriteBeforeUpload(&server), &CancelToken::new())
        .unwrap();

    // The other version survives: our upload was refused, never recorded done.
    assert_eq!(summary.uploaded, 0);
    assert_eq!(summary.errors, 1);
    assert_eq!(server.read("a.txt").as_deref(), Some("theirs"));

    // The next run sees both sides and keeps both.
    let second = sync(&server, root.path());
    assert_eq!(second.conflicts, 1);
    assert_eq!(server.read("a.txt").as_deref(), Some("theirs"));
    assert_eq!(conflicted_copy(root.path()).as_deref(), Some("mine"));
}

//! A file this computer uploaded must never come back as somebody else's
//! change: not while OpenCloud still processes it (#383), not when the run
//! ends before its journal row is written (#382). And a conflicted copy put
//! back in place must always be seen as an edit (#433).

mod support;

use native_engine::{
    CancelToken, ConflictPolicy, Engine, EngineConfig, NullSink, Progress, ProgressSink, Provider,
    SyncSummary,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use support::{Server, MODIFIED_EPOCH};

/// A date for local edits, far from the one the server gives.
const EDITED: i64 = 1_700_000_000;

struct Folder {
    server: Server,
    dir: tempfile::TempDir,
    policy: ConflictPolicy,
    chunk_threshold: Option<u64>,
    provider: Provider,
}

impl Folder {
    /// `a.txt` is synchronized with the content `first`.
    fn new() -> Self {
        let folder = Self {
            server: Server::start(),
            dir: tempfile::tempdir().unwrap(),
            policy: ConflictPolicy::KeepBoth,
            chunk_threshold: None,
            provider: Provider::Nextcloud,
        };
        folder.server.keep_dates(true);
        folder.server.write("a.txt", "first");
        folder.clean_sync();
        folder.server.take_log();
        folder
    }

    /// The same on OpenCloud.
    fn on_opencloud() -> Self {
        let mut folder = Self::new();
        folder.provider = Provider::OpenCloud;
        folder.server.set_space("space");
        std::fs::remove_file(folder.config().db_path()).unwrap();
        folder.clean_sync();
        folder.server.take_log();
        folder
    }

    fn config(&self) -> EngineConfig {
        let mut cfg = EngineConfig::new(
            self.provider,
            self.server.url.clone(),
            "user",
            "secret",
            self.dir.path(),
            "",
        );
        cfg.space_id = (self.provider == Provider::OpenCloud).then(|| "space".to_string());
        cfg.max_retries = 0;
        cfg.conflict_policy = self.policy;
        if let Some(threshold) = self.chunk_threshold {
            cfg.chunk_threshold = threshold;
        }
        cfg
    }

    fn run(&self, sink: &dyn ProgressSink) -> native_engine::Result<SyncSummary> {
        Engine::new(self.config()).run(sink, &CancelToken::new())
    }

    fn sync(&self) -> SyncSummary {
        self.run(&NullSink).unwrap()
    }

    fn clean_sync(&self) -> SyncSummary {
        let summary = self.sync();
        assert_eq!((summary.errors, summary.conflicts), (0, 0), "{summary:?}");
        assert_eq!(self.copies(), Vec::<PathBuf>::new());
        summary
    }

    fn edit(&self, rel: &str, content: &str, mtime: i64) {
        let path = self.dir.path().join(rel);
        std::fs::write(&path, content).unwrap();
        set_date(&path, mtime);
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join(rel)).ok()
    }

    fn on_server(&self, rel: &str) -> Option<String> {
        self.server.read(rel)
    }

    fn copies(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains("conflicted copy"))
            .collect()
    }

    /// The next run finds a conflict in `a.txt` and no version is lost.
    fn assert_both_kept(&self, theirs: &str, mine: &str, case: &str) {
        assert_eq!(self.sync().conflicts, 1, "{case}");
        assert_eq!(self.read("a.txt").as_deref(), Some(theirs), "{case}");
        assert_eq!(self.on_server("a.txt").as_deref(), Some(theirs), "{case}");
        let copies = self.copies();
        assert_eq!(copies.len(), 1, "{case}");
        assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), mine, "{case}");
    }

    /// How many files a table of the journal has.
    fn noted(&self, table: &str) -> i64 {
        let db = rusqlite::Connection::open(self.config().db_path()).unwrap();
        db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn requests(&self, method: &str) -> usize {
        let log = self.server.take_log();
        log.iter().filter(|line| line.starts_with(method)).count()
    }

    /// Run until `a.txt` has been uploaded and die before writing it down: the
    /// journal stays as it was when the upload started.
    fn die_after_uploading(&self) {
        let journal = Journal {
            db: self.config().db_path(),
            kept: tempfile::tempdir().unwrap(),
        };
        let _ = self.run(&journal);
        journal.put_back();
        self.server.take_log();
    }
}

fn set_date(path: &Path, mtime: i64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(mtime as u64))
        .unwrap();
}

fn date(path: &Path) -> i64 {
    let modified: SystemTime = std::fs::metadata(path).unwrap().modified().unwrap();
    modified.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

struct Watch<'a>(&'a (dyn Fn(Progress) + Sync));

impl ProgressSink for Watch<'_> {
    fn event(&self, p: Progress) {
        (self.0)(p);
    }
}

/// Keeps the journal as it is when the first upload starts.
struct Journal {
    db: PathBuf,
    kept: tempfile::TempDir,
}

impl Journal {
    fn files(&self) -> Vec<(PathBuf, PathBuf)> {
        ["", "-wal"]
            .iter()
            .map(|suffix| {
                let name = format!("{}{suffix}", self.db.file_name().unwrap().to_string_lossy());
                (self.db.with_file_name(&name), self.kept.path().join(&name))
            })
            .collect()
    }

    fn put_back(&self) {
        assert!(self.files()[0].1.exists(), "nothing was uploaded");
        let shm = format!("{}-shm", self.db.display());
        let _ = std::fs::remove_file(shm);
        for (live, kept) in self.files() {
            let _ = std::fs::remove_file(&live);
            if kept.exists() {
                std::fs::copy(kept, live).unwrap();
            }
        }
    }
}

impl ProgressSink for Journal {
    fn event(&self, p: Progress) {
        if p.action != "upload" || self.files()[0].1.exists() {
            return;
        }
        for (live, kept) in self.files() {
            if live.exists() {
                std::fs::copy(live, kept).unwrap();
            }
        }
    }
}

// ---- #383: OpenCloud is still processing the file ---------------------------

#[test]
fn an_upload_still_in_processing_is_not_a_remote_change() {
    let f = Folder::new();
    f.server.process_uploads();
    f.server.hide_upload_etags();
    f.edit("a.txt", "second", EDITED);
    assert_eq!(f.clean_sync().uploaded, 1);

    // Nothing else happened, and processing is not over.
    let summary = f.clean_sync();
    assert_eq!((summary.downloaded, summary.uploaded), (0, 0));
    // Older versions give it another ETag at the end.
    f.server.write("a.txt", "second");
    f.server.set_date("a.txt", EDITED);
    f.server.take_log();
    f.clean_sync();
    assert_eq!(f.requests("GET"), 1, "the contents are compared");

    // The user keeps editing while the next one is processed. Without its
    // ETag nobody can tell whose file it is, so the edit waits.
    f.edit("a.txt", "third", EDITED + 60);
    f.clean_sync();
    f.edit("a.txt", "fourth", EDITED + 120);
    assert_eq!(f.clean_sync().uploaded, 0);
    assert_eq!(f.read("a.txt").as_deref(), Some("fourth"));
    f.server.set_processing("a.txt", false);
    assert_eq!(f.clean_sync().uploaded, 1);
    assert_eq!(f.on_server("a.txt").as_deref(), Some("fourth"));
}

#[test]
fn an_edit_is_uploaded_while_the_one_before_is_in_processing() {
    let f = Folder::on_opencloud();
    f.server.process_uploads();
    f.edit("a.txt", "second", EDITED);
    f.clean_sync();
    f.edit("a.txt", "third", EDITED + 60);
    assert_eq!(f.clean_sync().uploaded, 1);
    assert_eq!(f.on_server("a.txt").as_deref(), Some("third"));
}

/// A listing without the ETag says nothing about an upload to be confirmed.
#[test]
fn an_upload_listed_without_an_etag_is_not_taken_back() {
    let f = Folder::on_opencloud();
    f.server.process_uploads();
    f.edit("a.txt", "second", EDITED);
    f.clean_sync();
    f.server.hide_listed_etag(Some("a.txt"));
    f.clean_sync();
    f.server.hide_listed_etag(None);
    f.server.set_processing("a.txt", false);
    f.server.take_log();

    let summary = f.clean_sync();

    assert_eq!((summary.uploaded, summary.downloaded), (0, 0));
    assert_eq!(f.requests("GET"), 0, "its ETag was not forgotten");
}

#[test]
fn a_file_of_someone_else_in_processing_waits_without_an_error() {
    for deleted_here in [false, true] {
        let f = Folder::new();
        f.server.write("a.txt", "theirs");
        f.server.write("new.txt", "theirs");
        for path in ["a.txt", "new.txt"] {
            f.server.set_processing(path, true);
        }
        if deleted_here {
            std::fs::remove_file(f.dir.path().join("a.txt")).unwrap();
        }
        let before = f.read("a.txt");
        for _ in 0..2 {
            let summary = f.clean_sync();
            assert!(!summary.another_sync_needed, "it would never stop");
            assert_eq!(f.requests("GET"), 0);
            assert_eq!(f.read("a.txt"), before);
            assert_eq!(f.read("new.txt"), None);
        }

        for path in ["a.txt", "new.txt"] {
            f.server.set_processing(path, false);
        }
        assert_eq!(f.clean_sync().downloaded, 2);
        assert_eq!(f.read("a.txt").as_deref(), Some("theirs"));
        assert_eq!(f.read("new.txt").as_deref(), Some("theirs"));
        assert_eq!(f.on_server("a.txt").as_deref(), Some("theirs"));
    }
}

#[test]
fn a_real_conflict_waits_for_processing_and_keeps_both() {
    let f = Folder::new();
    f.server.write("a.txt", "theirs");
    f.server.set_processing("a.txt", true);
    f.edit("a.txt", "mine", EDITED);
    f.clean_sync();
    assert_eq!(f.read("a.txt").as_deref(), Some("mine"));
    assert_eq!(f.on_server("a.txt").as_deref(), Some("theirs"));

    f.server.set_processing("a.txt", false);
    assert_eq!(f.sync().conflicts, 1);
    assert_eq!(f.read("a.txt").as_deref(), Some("theirs"));
    let copies = f.copies();
    assert_eq!(copies.len(), 1);
    assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), "mine");
}

#[test]
fn a_renamed_file_keeps_its_old_name_while_the_new_one_is_processed() {
    let f = Folder::new();
    f.server.write("b.txt", "theirs");
    f.server.set_processing("b.txt", true);
    std::fs::rename(f.dir.path().join("a.txt"), f.dir.path().join("b.txt")).unwrap();
    f.clean_sync();
    assert_eq!(f.on_server("a.txt").as_deref(), Some("first"));
    assert_eq!(f.read("b.txt").as_deref(), Some("first"));
}

#[test]
fn keeping_the_newest_does_not_replace_a_newer_file_in_processing() {
    let mut f = Folder::new();
    f.policy = ConflictPolicy::KeepNewest;
    f.edit("a.txt", "mine, older", EDITED);
    f.server.write("a.txt", "theirs, newer");
    f.server.set_date("a.txt", EDITED + 60);
    f.server.set_processing("a.txt", true);
    f.clean_sync();
    assert_eq!(f.on_server("a.txt").as_deref(), Some("theirs, newer"));

    f.server.set_processing("a.txt", false);
    f.clean_sync();
    assert_eq!(f.read("a.txt").as_deref(), Some("theirs, newer"));
    assert_eq!(f.on_server("a.txt").as_deref(), Some("theirs, newer"));
}

#[test]
fn a_file_refused_after_processing_is_kept_here() {
    // A new file: OpenCloud deletes it.
    let f = Folder::new();
    std::fs::create_dir(f.dir.path().join("sub")).unwrap();
    f.edit("sub/new.txt", "mine", EDITED);
    f.server.process_uploads();
    f.clean_sync();
    f.clean_sync();
    // No folder above shows that it is gone.
    f.server.keep_etags_above();
    f.server.remove("sub/new.txt");
    f.server.take_log();
    // It is not sent over and over, and every run says so.
    for _ in 0..3 {
        let summary = f.sync();
        assert_eq!((summary.errors, summary.uploaded), (1, 0));
        assert!(!summary.another_sync_needed);
        assert_eq!(f.read("sub/new.txt").as_deref(), Some("mine"));
    }
    assert_eq!(f.requests("PUT"), 0);
    // Until it changes.
    f.edit("sub/new.txt", "mine, clean", EDITED + 60);
    assert_eq!(f.clean_sync().uploaded, 1);
    f.server.set_processing("sub/new.txt", false);
    f.clean_sync();
    assert_eq!(f.on_server("sub/new.txt"), f.read("sub/new.txt"));
}

/// The user deleted it too, so there is nothing to report or to hold back.
#[test]
fn a_refused_file_that_is_gone_here_can_be_sent_again() {
    let f = Folder::new();
    f.edit("new.txt", "mine", EDITED);
    f.server.process_uploads();
    f.clean_sync();
    f.server.remove("new.txt");
    std::fs::remove_file(f.dir.path().join("new.txt")).unwrap();
    f.clean_sync();
    f.edit("new.txt", "mine", EDITED);
    assert_eq!(f.clean_sync().uploaded, 1);
}

/// An upload whose ETag never came, in every way it can go missing.
fn without_an_etag() -> Vec<(String, Folder)> {
    let mut cases = Vec::new();
    for opencloud in [false, true] {
        for chunked in [false, true] {
            for lost in [false, true] {
                if opencloud && chunked {
                    continue; // TUS, in tests/opencloud_tus.rs.
                }
                let mut f = if opencloud {
                    Folder::on_opencloud()
                } else {
                    Folder::new()
                };
                f.chunk_threshold = chunked.then_some(1);
                if lost {
                    f.server.lose_the_next_upload_answer();
                } else {
                    f.server.hide_upload_etags();
                }
                let case = format!("opencloud: {opencloud}, chunked: {chunked}, lost: {lost}");
                cases.push((case, f));
            }
        }
    }
    cases
}

/// Somebody else saves a file of the same size and second before the listing.
/// Nothing but its contents tells it from the one that was sent.
#[test]
fn an_upload_without_an_etag_does_not_claim_the_file_of_someone_else() {
    for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::KeepNewest] {
        for name in ["a.txt", "new.txt"] {
            for edited_again in [false, true] {
                for (case, mut f) in without_an_etag() {
                    let case = format!("{case}, {policy:?}, {name}, edited again: {edited_again}");
                    f.policy = policy;
                    f.edit(name, "mine!!", EDITED);
                    let replace = |p: Progress| {
                        if p.action == "upload" && f.on_server(name).as_deref() == Some("mine!!") {
                            f.server.write(name, "theirs");
                            f.server.set_date(name, EDITED);
                        }
                    };
                    let _ = f.run(&Watch(&replace));
                    if f.on_server(name).as_deref() != Some("theirs") {
                        f.server.write(name, "theirs");
                        f.server.set_date(name, EDITED);
                    }
                    let mine = if edited_again { "again!" } else { "mine!!" };
                    if edited_again && policy == ConflictPolicy::KeepBoth {
                        f.edit(name, mine, EDITED + 60);
                    } else if edited_again {
                        continue; // The date decides, as the user asked for.
                    }
                    f.sync();
                    f.sync();
                    let copies = f.copies();
                    assert_eq!(copies.len(), 1, "{case}");
                    let copy = std::fs::read_to_string(&copies[0]).unwrap();
                    assert_eq!(copy, mine, "{case}");
                    assert_eq!(f.read(name).as_deref(), Some("theirs"), "{case}");
                    assert_eq!(f.on_server(name).as_deref(), Some("theirs"), "{case}");
                }
            }
        }
    }
}

/// The server took the file and nobody read its answer: a lost connection, or
/// a run that was cancelled right then. The next run knows it by its contents.
#[test]
fn an_upload_without_an_etag_is_recognized_by_its_contents() {
    for name in ["a.txt", "new.txt"] {
        for edited_again in [false, true] {
            for (case, f) in without_an_etag() {
                let case = format!("{case}, {name}, edited again: {edited_again}");
                f.edit(name, "second", EDITED);
                let _ = f.run(&NullSink);
                assert_eq!(f.on_server(name).as_deref(), Some("second"), "{case}");
                f.server.take_log();
                if edited_again {
                    f.edit(name, "third, longer", EDITED + 60);
                }
                let summary = f.clean_sync();
                assert_eq!(summary.uploaded, u32::from(edited_again), "{case}");
                assert_eq!(summary.downloaded, 0, "{case}");
                assert_eq!(f.requests("GET"), 1, "{case}");
                assert_eq!(f.on_server(name), f.read(name), "{case}");
                // It is settled, and nothing is compared twice.
                f.clean_sync();
                f.server.take_log();
                f.clean_sync();
                assert_eq!(f.requests("GET"), 0, "{case}");
            }
        }
    }
}

/// The run ends before it looks at the folders again, and the server tells
/// only the nearest one about the upload. The others say nothing changed.
#[test]
fn a_cancelled_upload_is_looked_for_below_folders_that_did_not_change() {
    let f = Folder::new();
    std::fs::create_dir_all(f.dir.path().join("sub/deep")).unwrap();
    f.edit("sub/deep/old.txt", "old", EDITED);
    f.clean_sync();
    f.clean_sync();
    f.server.keep_etags_above();
    f.edit("sub/deep/new.txt", "second", EDITED);
    f.server.lose_the_next_upload_answer();
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    f.server
        .on("PUT", "sub/deep/new.txt", move || stop.cancel());
    let _ = Engine::new(f.config()).run(&NullSink, &cancel);
    assert_eq!(f.on_server("sub/deep/new.txt").as_deref(), Some("second"));

    f.edit("sub/deep/new.txt", "third, longer", EDITED + 60);
    assert_eq!(f.clean_sync().uploaded, 1);
    assert_eq!(
        f.on_server("sub/deep/new.txt").as_deref(),
        Some("third, longer")
    );
}

/// A folder that could not be listed does not say that the file is missing.
#[test]
fn an_incomplete_listing_does_not_forget_what_was_sent() {
    let f = Folder::new();
    std::fs::create_dir(f.dir.path().join("sub")).unwrap();
    f.edit("sub/old.txt", "old", EDITED);
    f.clean_sync();
    f.edit("sub/new.txt", "second", EDITED);
    f.server.lose_the_next_upload_answer();
    let _ = f.run(&NullSink);
    f.server.fail("PROPFIND", "sub", 500, 1);
    assert_eq!(f.sync().errors, 1);

    f.edit("sub/new.txt", "third, longer", EDITED + 60);
    assert_eq!(f.clean_sync().uploaded, 1);
    assert_eq!(f.on_server("sub/new.txt").as_deref(), Some("third, longer"));
}

/// The ETag already says that the server still has the version before.
#[test]
fn an_upload_that_did_not_arrive_is_not_compared() {
    let f = Folder::new();
    f.edit("a.txt", "other", EDITED);
    f.server.fail("PUT", "a.txt", 503, 1);
    assert_eq!(f.sync().errors, 1);
    f.server.take_log();
    assert_eq!(f.clean_sync().uploaded, 1);
    let log = f.server.take_log();
    assert!(!log.iter().any(|line| line.starts_with("GET")), "{log:?}");
}

/// A date the server cannot store is not sent, so the one it gives the file
/// never matches (#391). Nothing depends on it.
#[test]
fn an_upload_with_an_odd_date_is_recognized_by_its_contents() {
    for date in [-86_400, 0, 0xFFFF_FFFF] {
        for name in ["a.txt", "new.txt"] {
            for edited_again in [false, true] {
                for (case, f) in without_an_etag() {
                    let case = format!("{case}, {name}, {date}, edited again: {edited_again}");
                    let edit = |content: &str| {
                        let path = f.dir.path().join(name);
                        std::fs::write(&path, content).unwrap();
                        let date = filetime::FileTime::from_unix_time(date, 0);
                        filetime::set_file_mtime(&path, date).unwrap();
                    };
                    edit("second");
                    let _ = f.run(&NullSink);
                    assert_eq!(f.server.dates().last(), Some(&None), "{case}");
                    assert_eq!(f.on_server(name).as_deref(), Some("second"), "{case}");
                    if edited_again {
                        edit("third, longer");
                    }
                    let summary = f.clean_sync();
                    let moved = (summary.uploaded, summary.downloaded);
                    assert_eq!(moved, (u32::from(edited_again), 0), "{case}");
                    f.clean_sync();
                    f.server.take_log();
                    let summary = f.clean_sync();
                    assert_eq!((summary.uploaded, summary.downloaded), (0, 0), "{case}");
                    assert_eq!(f.requests("GET"), 0, "{case}");
                    assert_eq!(f.on_server(name), f.read(name), "{case}");
                }
            }
        }
    }
}

/// The same when it is the file of someone else: one copy, and only once.
#[test]
fn a_file_of_someone_else_over_one_with_an_odd_date_leaves_one_copy() {
    for date in [0, 0xFFFF_FFFF] {
        for (case, f) in without_an_etag() {
            let case = format!("{case}, {date}");
            f.edit("a.txt", "mine!!", date);
            let _ = f.run(&NullSink);
            f.server.write("a.txt", "theirs");
            f.assert_both_kept("theirs", "mine!!", &case);
            for _ in 0..3 {
                let summary = f.sync();
                assert_eq!((summary.errors, summary.conflicts), (0, 0), "{case}");
            }
            assert_eq!(f.copies().len(), 1, "{case}");
        }
    }
}

/// A file that does not fit was not accepted, so there is nothing to confirm
/// (#391), and it says nothing about the file the server has.
#[test]
fn an_upload_without_room_is_not_to_be_confirmed() {
    for opencloud in [false, true] {
        for (chunked, chunks) in [(false, false), (true, true), (true, false)] {
            if opencloud && chunked {
                continue;
            }
            for name in ["a.txt", "new.txt"] {
                for theirs in [None, Some("theirs")] {
                    if chunks && name == "new.txt" && theirs.is_some() {
                        // Nothing was sent that could publish it, so this is
                        // like the first sync of a folder that was already
                        // here: the same size and date are taken as equal.
                        continue;
                    }
                    let case = format!("{opencloud} {chunked} {chunks} {name} {theirs:?}");
                    let mut f = if opencloud {
                        Folder::on_opencloud()
                    } else {
                        Folder::new()
                    };
                    f.chunk_threshold = chunked.then_some(1);
                    f.edit(name, "mine!!", EDITED);
                    f.server.set_room(Some(4), chunks);
                    for _ in 0..3 {
                        let summary = f.sync();
                        assert_eq!((summary.errors, summary.over_quota), (1, 1), "{case}");
                        assert_eq!(summary.conflicts, 0, "{case}");
                        assert_eq!(f.noted("uploads"), 0, "{case}");
                    }
                    f.server.set_room(None, false);
                    if let Some(theirs) = theirs {
                        f.server.write(name, theirs);
                        f.server.set_date(name, EDITED);
                        assert_eq!(f.sync().conflicts, 1, "{case}");
                        assert_eq!(f.read(name).as_deref(), Some(theirs), "{case}");
                        assert_eq!(f.copies().len(), 1, "{case}");
                    } else {
                        assert_eq!(f.clean_sync().uploaded, 1, "{case}");
                        assert_eq!(f.on_server(name).as_deref(), Some("mine!!"), "{case}");
                    }
                    f.sync();
                    assert_eq!((f.noted("sent"), f.noted("uploads")), (0, 0), "{case}");
                }
            }
        }
    }
}

/// An upload is noted before it is sent, and a cancelled run does not read the
/// answer. Without an entry, the note is all the next run has.
#[test]
fn an_upload_cancelled_before_its_answer_is_recognized() {
    for edited_again in [false, true] {
        let f = Folder::new();
        f.edit("new.txt", "second", EDITED);
        f.server.lose_the_next_upload_answer();
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        f.server.on("PUT", "new.txt", move || stop.cancel());
        let _ = Engine::new(f.config()).run(&NullSink, &cancel);
        assert_eq!(f.on_server("new.txt").as_deref(), Some("second"));
        let db = rusqlite::Connection::open(f.config().db_path()).unwrap();
        let count = |table: &str| -> i64 {
            let query = format!("SELECT COUNT(*) FROM {table} WHERE path = 'new.txt'");
            db.query_row(&query, [], |r| r.get(0)).unwrap()
        };
        assert_eq!((count("entries"), count("uploads")), (0, 0));
        if edited_again {
            f.edit("new.txt", "third, longer", EDITED + 60);
        }
        let summary = f.clean_sync();
        assert_eq!(summary.uploaded, u32::from(edited_again));
        assert_eq!(f.on_server("new.txt"), f.read("new.txt"));
        assert!(f.copies().is_empty());
    }
}

/// Without the ETag of the answer, a file of the same size is not ours if its
/// date is another one (#413).
#[test]
fn an_upload_without_an_etag_does_not_take_the_one_of_someone_else() {
    let f = Folder::new();
    f.server.hide_upload_etags();
    f.edit("a.txt", "mine!!", EDITED);
    let replace = |p: Progress| {
        if p.action == "upload" && f.on_server("a.txt").as_deref() == Some("mine!!") {
            f.server.write("a.txt", "theirs");
            f.server.set_date("a.txt", EDITED + 60);
        }
    };
    assert_eq!(f.run(&Watch(&replace)).unwrap().uploaded, 1);
    f.assert_both_kept("theirs", "mine!!", "no ETag");
}

/// OpenCloud puts the version before the refused one back, older or newer than
/// what was sent.
#[test]
fn a_version_refused_after_processing_is_kept_as_a_copy() {
    for sent in [EDITED, MODIFIED_EPOCH - 60] {
        let f = Folder::new();
        f.edit("a.txt", "mine!", sent);
        f.server.process_uploads();
        f.clean_sync();
        f.server.write("a.txt", "first");
        f.assert_both_kept("first", "mine!", &format!("{sent}"));

        // Putting the copy back asks for it to be sent once more.
        let copy = f.copies().remove(0);
        std::fs::rename(&copy, f.dir.path().join("a.txt")).unwrap();
        assert_eq!(f.clean_sync().uploaded, 1);
    }
}

#[test]
fn keeping_the_newest_does_not_send_a_refused_version_again() {
    let mut f = Folder::new();
    f.policy = ConflictPolicy::KeepNewest;
    f.edit("a.txt", "second", EDITED);
    f.server.process_uploads();
    f.clean_sync();
    f.server.write("a.txt", "first");
    f.server.take_log();
    for _ in 0..3 {
        assert_eq!(f.sync().errors, 1);
        assert_eq!(f.read("a.txt").as_deref(), Some("second"));
    }
    assert_eq!(f.requests("PUT"), 0);
}

/// The server may refuse it before the run ends, or the last listing may fail.
#[test]
fn a_version_refused_during_the_same_run_is_kept_as_a_copy() {
    let f = Folder::on_opencloud();
    f.edit("a.txt", "second", EDITED);
    let refuse = |p: Progress| {
        if p.action == "upload" && f.on_server("a.txt").as_deref() == Some("second") {
            f.server.write("a.txt", "first");
            f.server.set_date("a.txt", EDITED + 60);
        }
    };
    assert_eq!(f.run(&Watch(&refuse)).unwrap().uploaded, 1);
    f.assert_both_kept("first", "second", "before the last listing");

    let f = Folder::on_opencloud();
    f.edit("a.txt", "second", EDITED);
    f.server.fail_listings_after_upload(Some(500));
    let _ = f.run(&NullSink);
    f.server.fail_listings_after_upload(None);
    f.server.write("a.txt", "first");
    f.server.set_date("a.txt", EDITED + 60);
    f.assert_both_kept("first", "second", "without the last listing");
}

/// Nextcloud does not take anything back.
#[test]
fn a_later_version_on_nextcloud_is_just_downloaded() {
    let f = Folder::new();
    f.edit("a.txt", "second", EDITED);
    f.server.fail_listings_after_upload(Some(500));
    let _ = f.run(&NullSink);
    f.server.fail_listings_after_upload(None);
    f.server.write("a.txt", "theirs");
    f.server.set_date("a.txt", EDITED + 60);
    assert_eq!(f.clean_sync().downloaded, 1);
    assert_eq!(f.read("a.txt").as_deref(), Some("theirs"));
}

/// Until the upload is confirmed, nothing tells a change of someone else from
/// the version the server put back and somebody edited.
#[test]
fn a_change_of_someone_else_during_processing_keeps_both() {
    let f = Folder::new();
    // Enough files for one deletion not to look like a disaster.
    for n in 0..9 {
        f.server.write(&format!("other{n}.txt"), "other");
    }
    f.clean_sync();
    f.server.process_uploads();
    f.edit("a.txt", "second", EDITED);
    f.clean_sync();
    f.server.write("a.txt", "theirs");
    f.server.set_date("a.txt", EDITED);
    f.assert_both_kept("theirs", "second", "same size and date");

    // Once processed and seen, a change is a change and a deletion a deletion.
    f.edit("a.txt", "third", EDITED + 120);
    f.sync();
    f.server.set_processing("a.txt", false);
    f.sync();
    f.server.write("a.txt", "theirs again");
    assert_eq!(f.sync().downloaded, 1);
    assert_eq!(f.copies().len(), 1);
    f.server.remove("a.txt");
    assert_eq!(f.sync().deleted_local, 1);
    assert_eq!(f.read("a.txt"), None);
}

/// A folder that was not listed, or not as a whole, does not say that the
/// server took the file back (#389).
#[test]
fn an_incomplete_listing_decides_nothing_about_an_upload() {
    let new = || {
        let f = Folder::new();
        std::fs::create_dir(f.dir.path().join("sub")).unwrap();
        f.edit("sub/new.txt", "mine!!", EDITED);
        f.server.process_uploads();
        f.clean_sync();
        f
    };
    let f = new();
    f.server.fail("PROPFIND", "sub", 500, 1);
    assert_eq!(f.sync().errors, 1);
    f.server.write("sub/new.txt", "theirs");
    f.server.set_date("sub/new.txt", EDITED);
    assert_eq!(f.sync().conflicts, 1);
    assert_eq!(f.read("sub/new.txt").as_deref(), Some("theirs"));

    // It may have been moved into the folder that cannot be held here.
    let f = new();
    f.server.mkdir("x\\y");
    f.server.remove("sub/new.txt");
    f.server.take_log();
    let summary = f.sync();
    assert_eq!((summary.errors, summary.deletions_held_by.len()), (0, 1));
    assert_eq!(f.read("sub/new.txt").as_deref(), Some("mine!!"));
    f.server.remove("x\\y");
    assert_eq!(f.sync().errors, 1);
    assert_eq!(f.read("sub/new.txt").as_deref(), Some("mine!!"));
    assert_eq!(f.requests("PUT"), 0);
}

/// The server can take a file back under the name it got since (#421).
#[test]
fn a_renamed_upload_is_still_to_be_confirmed() {
    for renamed_here in [true, false] {
        let f = Folder::new();
        f.edit("new.txt", "mine", EDITED);
        f.server.process_uploads();
        f.clean_sync();
        if renamed_here {
            let (from, to) = (f.dir.path().join("new.txt"), f.dir.path().join("b.txt"));
            std::fs::rename(from, to).unwrap();
        } else {
            f.server.rename("new.txt", "b.txt");
        }
        f.server.take_log();
        f.clean_sync();
        assert_eq!(f.requests("PUT"), 0, "here: {renamed_here}");
        assert!(f.server.exists("b.txt") && !f.server.exists("new.txt"));
        assert_eq!(f.read("b.txt").as_deref(), Some("mine"));

        f.server.remove("b.txt");
        assert_eq!(f.sync().errors, 1, "here: {renamed_here}");
        assert_eq!(f.read("b.txt").as_deref(), Some("mine"));
    }
}

/// A journal of an older version has no list of uploads. It is taken as it is.
#[test]
fn a_journal_of_an_older_version_does_not_synchronize_again() {
    let f = Folder::new();
    let db = rusqlite::Connection::open(f.config().db_path()).unwrap();
    let version = |db: &rusqlite::Connection| -> i64 {
        db.pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    };
    let before = version(&db);
    db.execute_batch("DROP TABLE uploads").unwrap();
    drop(db);
    f.clean_sync();
    let log = f.server.take_log();
    assert!(log.iter().all(|line| line == "PROPFIND "), "{log:?}");
    let db = rusqlite::Connection::open(f.config().db_path()).unwrap();
    assert_eq!(version(&db), before);
    drop(db);

    f.edit("a.txt", "second", EDITED);
    f.server.process_uploads();
    f.clean_sync();
    f.server.write("a.txt", "first");
    f.assert_both_kept("first", "second", "the list works");
}

// ---- #382: the run ends before the upload is written down --------------------

#[test]
fn an_upload_is_recorded_when_the_last_listing_fails() {
    for (status, dates) in [(500, true), (401, true), (500, false), (401, false)] {
        for edited_again in [false, true] {
            let f = Folder::new();
            // The ETag of the answer is enough, without the date.
            f.server.keep_dates(dates);
            f.edit("a.txt", "second", EDITED);
            f.server.fail_listings_after_upload(Some(status));
            let _ = f.run(&NullSink);
            f.server.fail_listings_after_upload(None);
            assert_eq!(f.on_server("a.txt").as_deref(), Some("second"));
            if edited_again {
                f.edit("a.txt", "third", EDITED + 60);
            }
            f.server.take_log();
            let summary = f.clean_sync();
            assert_eq!(summary.uploaded, u32::from(edited_again), "{status}");
            assert_eq!(f.requests("GET"), 0, "{status}");
            assert_eq!(f.on_server("a.txt"), f.read("a.txt"));
        }
    }
}

/// The process died with the file on its way: the journal has the note that
/// goes before each upload, and nothing else of it.
#[test]
fn an_edit_after_the_process_died_is_uploaded() {
    for name in ["a.txt", "new.txt"] {
        for theirs in [false, true] {
            let f = Folder::new();
            f.edit(name, "second", EDITED);
            let journal = Journal {
                db: f.config().db_path(),
                kept: tempfile::tempdir().unwrap(),
            };
            let files = journal.files();
            f.server.on("PUT", name, move || {
                for (live, kept) in files {
                    std::fs::copy(live, kept).unwrap();
                }
            });
            f.sync();
            journal.put_back();
            f.edit(name, "third, longer", EDITED + 60);
            if theirs {
                f.server.write(name, "theirs");
                f.server.set_date(name, EDITED);
                assert_eq!(f.sync().conflicts, 1, "{name}");
                assert_eq!(f.read(name).as_deref(), Some("theirs"), "{name}");
                let copy = std::fs::read_to_string(&f.copies()[0]).unwrap();
                assert_eq!(copy, "third, longer", "{name}");
                continue;
            }
            assert_eq!(f.clean_sync().uploaded, 1, "{name}");
            assert_eq!(f.on_server(name), f.read(name), "{name}");
        }
    }
}

/// The same with a journal that has no note, as versions before it left them.
#[test]
fn an_upload_is_recognized_after_the_process_died() {
    for (chunked, known, edited_again) in [
        (false, true, false),
        (false, true, true),
        (false, false, false),
        (false, false, true),
        (true, true, false),
        (true, true, true),
        (true, false, true),
    ] {
        let case = format!("chunked: {chunked}, known: {known}, edited again: {edited_again}");
        let mut f = Folder::new();
        f.chunk_threshold = chunked.then_some(1);
        let name = if known { "a.txt" } else { "new.txt" };
        f.edit(name, "second", EDITED);
        f.die_after_uploading();
        assert_eq!(f.on_server(name).as_deref(), Some("second"), "{case}");

        if edited_again {
            // What was sent is nowhere else to compare with.
            f.edit(name, "third, longer", EDITED + 60);
            assert_eq!(f.sync().conflicts, 1, "{case}");
            assert_eq!(f.read(name).as_deref(), Some("second"), "{case}");
            let copy = std::fs::read_to_string(&f.copies()[0]).unwrap();
            assert_eq!(copy, "third, longer", "{case}");
            continue;
        }
        let summary = f.clean_sync();
        assert_eq!((summary.uploaded, summary.downloaded), (0, 0), "{case}");
        assert!(f.requests("GET") <= 1, "{case}");
        assert_eq!(f.on_server(name), f.read(name), "{case}");
    }
}

#[test]
fn a_file_deleted_after_an_unrecorded_upload_stays_on_the_server() {
    let f = Folder::new();
    f.edit("a.txt", "second", EDITED);
    f.die_after_uploading();
    std::fs::remove_file(f.dir.path().join("a.txt")).unwrap();
    f.clean_sync();
    assert_eq!(f.on_server("a.txt").as_deref(), Some("second"));
    assert_eq!(f.read("a.txt").as_deref(), Some("second"));
}

#[test]
fn a_change_of_someone_else_after_an_unrecorded_upload_is_a_conflict() {
    for (theirs, mtime) in [("theirs!", EDITED), ("theirs", EDITED + 1)] {
        let f = Folder::new();
        f.edit("a.txt", "second", EDITED);
        f.die_after_uploading();
        f.server.write("a.txt", theirs);
        f.server.set_date("a.txt", mtime);
        f.edit("a.txt", "third", EDITED + 60);
        assert_eq!(f.sync().conflicts, 1, "{theirs}");
        assert_eq!(f.read("a.txt").as_deref(), Some(theirs));
        let copies = f.copies();
        assert_eq!(copies.len(), 1);
        assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), "third");
    }
}

/// An upload that failed says nothing about the file the server has now, not
/// even if that one has the same size and date.
#[test]
fn a_failed_upload_does_not_claim_the_file_of_someone_else() {
    for (chunked, status) in [(false, 503), (false, 412), (true, 503), (true, 412)] {
        for edited_again in [false, true] {
            let case = format!("chunked: {chunked}, {status}, edited again: {edited_again}");
            let mut f = Folder::new();
            f.chunk_threshold = chunked.then_some(1);
            f.edit("a.txt", "mine!!", EDITED);
            if chunked {
                f.server.fail_next_assembly(status);
            } else {
                f.server.fail("PUT", "a.txt", status, 1);
            }
            assert_eq!(f.sync().errors, 1, "{case}");
            f.server.write("a.txt", "theirs");
            f.server.set_date("a.txt", EDITED);
            let mine = if edited_again {
                "mine, again"
            } else {
                "mine!!"
            };
            if edited_again {
                f.edit("a.txt", mine, EDITED + 60);
            }
            f.assert_both_kept("theirs", mine, &case);
        }
    }
}

/// The server has the file but its answer never came, and somebody else saved
/// another one of the same size and date since.
#[test]
fn an_upload_without_an_answer_does_not_claim_the_file_of_someone_else() {
    for edited_again in [false, true] {
        let case = format!("edited again: {edited_again}");
        let f = Folder::new();
        f.edit("a.txt", "mine!!", EDITED);
        f.die_after_uploading();
        f.server.write("a.txt", "theirs");
        f.server.set_date("a.txt", EDITED);
        let mine = if edited_again {
            "mine, again"
        } else {
            "mine!!"
        };
        if edited_again {
            f.edit("a.txt", mine, EDITED + 60);
        }
        f.assert_both_kept("theirs", mine, &case);
    }
}

/// Without the date there is nothing to recognize the upload by, so the two
/// files are compared.
#[test]
fn equal_files_are_never_a_conflict() {
    let f = Folder::new();
    f.edit("a.txt", "the same", EDITED);
    f.server.write("a.txt", "the same");
    f.clean_sync();
    assert_eq!(date(&f.dir.path().join("a.txt")), EDITED, "left alone");
    f.server.take_log();
    let summary = f.clean_sync();
    assert_eq!((summary.uploaded, summary.downloaded), (0, 0));

    // A failure while comparing leaves everything in place.
    f.edit("a.txt", "the nexT", EDITED + 60);
    f.server.write("a.txt", "the next");
    f.server.fail("GET", "a.txt", 500, 1);
    assert_eq!(f.sync().errors, 1);
    assert_eq!(f.read("a.txt").as_deref(), Some("the nexT"));
    assert_eq!(f.sync().conflicts, 1);
    assert_eq!(f.read("a.txt").as_deref(), Some("the next"));
    assert_eq!(f.copies().len(), 1);
}

// ---- #433: a conflicted copy is put back --------------------------------------

#[test]
fn a_restored_copy_is_uploaded_even_with_the_size_and_date_of_the_server_file() {
    for edited_before in [false, true] {
        let f = Folder::new();
        f.edit("a.txt", "mine!!", MODIFIED_EPOCH);
        f.server.write("a.txt", "theirs");
        assert_eq!(f.sync().conflicts, 1);
        assert_eq!(f.read("a.txt").as_deref(), Some("theirs"));
        let copy = f.copies().remove(0);
        // FAT keeps the date in steps of two seconds.
        assert!(date(&copy) >= MODIFIED_EPOCH + 2);

        if edited_before {
            f.edit("a.txt", "theirs, and mine", EDITED);
        }
        std::fs::rename(&copy, f.dir.path().join("a.txt")).unwrap();
        assert_eq!(f.clean_sync().uploaded, 1);
        assert_eq!(f.on_server("a.txt").as_deref(), Some("mine!!"));
    }
}

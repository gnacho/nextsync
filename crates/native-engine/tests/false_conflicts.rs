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
}

impl Folder {
    /// `a.txt` is synchronized with the content `first`.
    fn new() -> Self {
        let folder = Self {
            server: Server::start(),
            dir: tempfile::tempdir().unwrap(),
            policy: ConflictPolicy::KeepBoth,
            chunk_threshold: None,
        };
        folder.server.keep_dates(true);
        folder.server.write("a.txt", "first");
        folder.clean_sync();
        folder.server.take_log();
        folder
    }

    fn config(&self) -> EngineConfig {
        let mut cfg = EngineConfig::new(
            Provider::Nextcloud,
            self.server.url.clone(),
            "user",
            "secret",
            self.dir.path(),
            "",
        );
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
    assert_eq!(f.requests("GET"), 0);

    // The user keeps editing while the next one is processed.
    f.edit("a.txt", "third", EDITED + 60);
    f.clean_sync();
    f.edit("a.txt", "fourth", EDITED + 120);
    assert_eq!(f.clean_sync().uploaded, 1);
    assert_eq!(f.on_server("a.txt").as_deref(), Some("fourth"));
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
    f.clean_sync();
    assert_eq!(f.read("sub/new.txt").as_deref(), Some("mine"));

    // A new version: OpenCloud puts the one before it back.
    let f = Folder::new();
    f.edit("a.txt", "second", EDITED);
    f.server.process_uploads();
    f.clean_sync();
    f.server.write("a.txt", "first");
    assert_eq!(f.sync().conflicts, 1);
    let copies = f.copies();
    assert_eq!(copies.len(), 1);
    assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), "second");
}

#[test]
fn a_change_of_someone_else_after_processing_is_just_downloaded() {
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
    f.server.set_date("a.txt", EDITED + 60);
    assert_eq!(f.clean_sync().downloaded, 1);
    assert_eq!(f.read("a.txt").as_deref(), Some("theirs"));

    // And once processed and seen, a deletion is a deletion.
    f.edit("a.txt", "third", EDITED + 120);
    f.clean_sync();
    f.server.set_processing("a.txt", false);
    f.clean_sync();
    f.server.remove("a.txt");
    f.clean_sync();
    assert_eq!(f.read("a.txt"), None);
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
            f.edit(name, "third, longer", EDITED + 60);
        }
        let summary = f.clean_sync();
        assert_eq!(summary.uploaded, u32::from(edited_again), "{case}");
        assert_eq!(summary.downloaded, 0, "{case}");
        assert_eq!(f.requests("GET"), 0, "{case}");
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

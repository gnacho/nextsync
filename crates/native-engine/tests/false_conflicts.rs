//! A conflicted copy put back in place must always be seen as an edit (#433).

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

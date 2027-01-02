//! A damaged journal is rebuilt from what it still says, and the run after it
//! neither repeats transfers nor deletes or overwrites anything. One that
//! cannot be rebuilt stops the run (#467).

mod support;

use native_engine::db::{DbEntry, StateDb};
use native_engine::{
    CancelToken, ConflictPolicy, Engine, EngineConfig, Error, NullSink, Provider, SyncSummary,
};
use rusqlite::{params, Connection};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use support::Server;

/// Enough for the entries and their index to take several pages.
const FILES: usize = 150;

struct Synced {
    server: Server,
    root: tempfile::TempDir,
}

impl Synced {
    fn new() -> Self {
        let server = Server::start();
        server.mkdir("docs");
        server.mkdir("docs/sub");
        for n in 0..FILES {
            server.write(&path_on_server(n), &format!("version one of {n}"));
        }
        let synced = Self {
            server,
            root: tempfile::tempdir().unwrap(),
        };
        assert_eq!(synced.sync().downloaded as usize, FILES);
        assert_eq!(moved(&synced.sync()), [0; 6]);
        synced.server.take_log();
        synced
    }

    fn config(&self) -> EngineConfig {
        let mut cfg = EngineConfig::new(
            Provider::Nextcloud,
            self.server.url.clone(),
            "user",
            "secret",
            self.root.path(),
            "docs",
        );
        cfg.max_retries = 0;
        cfg
    }

    fn run(&self) -> native_engine::Result<SyncSummary> {
        Engine::new(self.config()).run(&NullSink, &CancelToken::new())
    }

    fn sync(&self) -> SyncSummary {
        self.run().unwrap()
    }

    /// A run that settles conflicts by date, with `change` made to its settings.
    fn run_newest(
        &self,
        change: impl FnOnce(&mut EngineConfig),
    ) -> native_engine::Result<SyncSummary> {
        let mut cfg = self.config();
        cfg.conflict_policy = ConflictPolicy::KeepNewest;
        change(&mut cfg);
        Engine::new(cfg).run(&NullSink, &CancelToken::new())
    }

    /// Whether `text` is in some file of the folder.
    fn holds(&self, text: &str) -> bool {
        std::fs::read_dir(self.root.path().join("sub"))
            .unwrap()
            .any(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap() == text)
    }

    fn journal(&self) -> PathBuf {
        native_engine::journal_path(self.root.path())
    }

    fn beside(&self, suffix: &str) -> PathBuf {
        self.journal().with_file_name(format!("state.db{suffix}"))
    }

    fn local(&self, n: usize) -> PathBuf {
        self.root.path().join(name(n))
    }

    /// Requests that changed or fetched a file since the last call.
    fn transfers(&self) -> Vec<String> {
        let reads = ["PROPFIND", "MKCOL", "OPTIONS", "HEAD"];
        self.server
            .take_log()
            .into_iter()
            .filter(|line| !reads.iter().any(|method| line.starts_with(method)))
            .collect()
    }

    fn assert_sound(&self) {
        let conn = Connection::open(self.journal()).unwrap();
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
    }

    /// The run stops, and neither side nor the journal changed.
    fn assert_stops(&self) -> Error {
        let before = std::fs::read(self.journal()).unwrap();
        let error = self.run().unwrap_err();
        assert_eq!(self.transfers(), Vec::<String>::new());
        assert_eq!(std::fs::read(self.journal()).unwrap(), before);
        assert!(!self.beside(".damaged").exists());
        for n in 0..FILES {
            assert!(self.local(n).is_file());
        }
        error
    }
}

fn name(n: usize) -> String {
    format!("sub/a rather long file name to fill the pages {n:04}.txt")
}

fn path_on_server(n: usize) -> String {
    format!("docs/{}", name(n))
}

fn moved(summary: &SyncSummary) -> [u32; 6] {
    [
        summary.downloaded,
        summary.uploaded,
        summary.deleted_local,
        summary.deleted_remote,
        summary.conflicts,
        summary.errors,
    ]
}

/// Run `change` while `table` has no index, so the index misses it.
fn behind_the_index(journal: &Path, table: &str, change: impl FnOnce(&Connection)) {
    let conn = Connection::open(journal).unwrap();
    let index = format!("sqlite_autoindex_{table}_1");
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = ?1",
            [table],
            |r| r.get(0),
        )
        .unwrap();
    let root: i64 = conn
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = ?1",
            [&index],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute_batch("PRAGMA writable_schema = ON").unwrap();
    conn.execute("DELETE FROM sqlite_schema WHERE name = ?1", [&index])
        .unwrap();
    conn.execute(
        "UPDATE sqlite_schema SET sql = ?1 WHERE name = ?2",
        params![sql.replace(" PRIMARY KEY", ""), table],
    )
    .unwrap();
    conn.execute_batch("PRAGMA writable_schema = RESET")
        .unwrap();
    change(&conn);
    conn.execute_batch("PRAGMA writable_schema = ON").unwrap();
    conn.execute(
        "UPDATE sqlite_schema SET sql = ?1 WHERE name = ?2",
        params![sql, table],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sqlite_schema(type, name, tbl_name, rootpage, sql)
         VALUES('index', ?1, ?2, ?3, NULL)",
        params![index, table, root],
    )
    .unwrap();
    conn.execute_batch("PRAGMA writable_schema = RESET")
        .unwrap();
}

/// A second row for each of `files`, of an older version.
fn repeat(journal: &Path, files: std::ops::Range<usize>) {
    behind_the_index(journal, "entries", |conn| {
        for n in files {
            let added = conn
                .execute(
                    "INSERT INTO entries SELECT path, is_dir, size + 1, mtime - 60, 'older',
                     fileid, inode FROM entries WHERE path = ?1",
                    [name(n)],
                )
                .unwrap();
            assert_eq!(added, 1);
        }
    });
}

/// Overwrite the leaf pages of a table or index: the first, or all of them.
fn wreck(journal: &Path, what: &str, all: bool) {
    wreck_pages(journal, what, |count| 0..if all { count } else { 1 });
}

fn wreck_pages(journal: &Path, what: &str, which: impl Fn(usize) -> std::ops::Range<usize>) {
    let conn = Connection::open(journal).unwrap();
    let size: u64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
        .unwrap() as u64;
    let pages: Vec<i64> = conn
        .prepare("SELECT pageno FROM dbstat WHERE name = ?1 AND pagetype = 'leaf' ORDER BY path")
        .unwrap()
        .query_map([what], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    drop(conn);
    assert!(!journal.with_file_name("state.db-wal").exists());
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(journal)
        .unwrap();
    for page in &pages[which(pages.len())] {
        file.write_all_at(&vec![0xff; size as usize], (*page as u64 - 1) * size)
            .unwrap();
    }
}

#[test]
fn an_index_that_does_not_match_is_rebuilt_without_repeating_work() {
    let synced = Synced::new();
    let journal = synced.journal();
    let db = StateDb::open(&journal).unwrap();
    let identity = db.get_meta("identity").unwrap();
    assert!(identity.is_some());
    db.keep_dir("left here").unwrap();
    db.record_failure("other.txt", "l:1:1", "boom").unwrap();
    let entries = db.count().unwrap();
    drop(db);
    repeat(&journal, 0..11);
    behind_the_index(&journal, "meta", |conn| {
        conn.execute("INSERT INTO meta VALUES('root_etag', 'older')", [])
            .unwrap();
    });

    // Whoever opens it first rebuilds it, and the next run tells the user.
    let db = StateDb::open(&journal).unwrap();
    assert_eq!(db.count().unwrap(), entries - 11);
    assert_eq!(db.get_meta("identity").unwrap(), identity);
    assert!(db.kept_dirs().unwrap().contains("left here"));
    let failure = db.failure("other.txt", "l:1:1").unwrap();
    assert_eq!(failure.map(|(attempts, _)| attempts), Some(1));
    drop(db);
    let summary = synced.sync();

    assert_eq!(moved(&summary), [0; 6]);
    assert_eq!(synced.transfers(), Vec::<String>::new());
    let note = summary.journal_rebuilt.unwrap();
    assert!(!note.contains("could not be read"), "{note}");
    synced.assert_sound();
    assert!(synced.beside(".damaged").is_file());
    assert!(!synced.beside(".rebuild").exists());
    let db = StateDb::open(&journal).unwrap();
    assert_eq!(db.count().unwrap(), entries);
    drop(db);

    // Said once, and the next one takes the place of the copy.
    let summary = synced.sync();
    assert_eq!(moved(&summary), [0; 6]);
    assert_eq!(summary.journal_rebuilt, None);
    repeat(&journal, 0..1);
    assert!(synced.sync().journal_rebuilt.is_some());
    let mut beside: Vec<_> = std::fs::read_dir(journal.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.ends_with("-wal") && !name.ends_with("-shm"))
        .collect();
    beside.sort();
    assert_eq!(beside, ["state.db", "state.db.damaged", "state.db.synced"]);
}

#[test]
fn a_file_with_two_versions_in_the_journal_is_never_lost() {
    let synced = Synced::new();
    repeat(&synced.journal(), 0..4);
    std::fs::write(synced.local(0), "edited here").unwrap();
    std::fs::remove_file(synced.local(1)).unwrap();
    synced.server.remove(&path_on_server(2));

    let summary = synced.sync();

    assert_eq!((summary.deleted_local, summary.deleted_remote), (0, 0));
    assert_eq!(summary.conflicts, 1);
    let texts: Vec<String> = std::fs::read_dir(synced.root.path().join("sub"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    for text in ["edited here", "version one of 0", "version one of 1"] {
        assert!(texts.iter().any(|t| t == text), "{text} is gone");
    }
    assert!(synced.local(2).is_file());
    for n in 0..4 {
        assert!(synced.server.exists(&path_on_server(n)), "{n}");
    }
}

const OLD_EDIT: &str = "the only copy, restored with an old date";

/// Edit file `n` as an archive would restore it: older than the server's.
fn edit_with_an_old_date(synced: &Synced, n: usize) {
    std::fs::write(synced.local(n), OLD_EDIT).unwrap();
    std::fs::File::options()
        .write(true)
        .open(synced.local(n))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
        .unwrap();
}

/// Without its row nothing says that only this side changed, and by date the
/// server's copy would win.
#[test]
fn keeping_the_newest_drops_nothing_after_a_rebuild() {
    for page in [false, true] {
        let synced = Synced::new();
        if page {
            wreck(&synced.journal(), "entries", false);
        } else {
            repeat(&synced.journal(), 0..1);
        }
        edit_with_an_old_date(&synced, 0);

        let summary = synced.run_newest(|_| {}).unwrap();

        assert_eq!(moved(&summary), [0, 0, 0, 0, 1, 0], "page: {page}");
        assert!(synced.holds(OLD_EDIT) && synced.holds("version one of 0"));

        // Everything is reconciled, so from here on the date decides again.
        std::fs::write(synced.local(1), "edited here").unwrap();
        synced.server.write(&path_on_server(1), "edited there");
        assert_eq!(synced.run_newest(|_| {}).unwrap().conflicts, 0);
    }
}

#[test]
fn a_recovery_lasts_until_a_run_reconciles_everything() {
    type Unfinished = fn(&Synced);
    let unfinished: [(&str, Unfinished); 6] = [
        ("processing", |s| {
            std::fs::remove_file(s.local(0)).unwrap();
            s.server.set_processing(&path_on_server(0), true);
            assert_eq!(s.run_newest(|_| {}).unwrap().errors, 0);
            s.server.set_processing(&path_on_server(0), false);
        }),
        ("failed", |s| {
            // Without its row and its file, so that this run cannot record it.
            std::fs::remove_file(s.local(0)).unwrap();
            s.server.fail("GET", &path_on_server(0), 500, 1);
            assert_eq!(s.run_newest(|_| {}).unwrap().errors, 1);
        }),
        ("partial", |s| {
            s.server.fail("PROPFIND", "docs/sub", 403, 1);
            assert!(s.run_newest(|_| {}).unwrap().errors > 0);
        }),
        ("stopped", |s| {
            s.server.fail("PROPFIND", "docs/sub", 401, 1);
            s.run_newest(|_| {}).unwrap_err();
        }),
        ("cancelled", |s| {
            let cancel = CancelToken::new();
            let (stop, mut cfg) = (cancel.clone(), s.config());
            cfg.conflict_policy = ConflictPolicy::KeepNewest;
            s.server.on("PROPFIND", "docs/sub", move || stop.cancel());
            let ended = Engine::new(cfg).run(&NullSink, &cancel);
            assert!(matches!(ended, Err(Error::Cancelled)));
        }),
        ("dry run", |s| {
            s.run_newest(|cfg| cfg.dry_run = true).unwrap();
        }),
    ];
    for (how, run) in unfinished {
        let synced = Synced::new();
        repeat(&synced.journal(), 0..1);
        StateDb::open(&synced.journal()).unwrap();
        run(&synced);
        let db = StateDb::open(&synced.journal()).unwrap();
        assert!(db.recovering().unwrap(), "{how}");
        drop(db);
        edit_with_an_old_date(&synced, 0);

        let summary = synced.run_newest(|_| {}).unwrap();

        assert_eq!(summary.conflicts, 1, "{how}");
        assert!(synced.holds(OLD_EDIT), "{how}");
        let db = StateDb::open(&synced.journal()).unwrap();
        assert!(!db.recovering().unwrap(), "{how}");
    }
}

/// What the server may still take back is not forgotten: it would be deleted
/// here as well, or replaced (#383).
#[test]
fn an_upload_to_confirm_survives_a_rebuild() {
    let synced = Synced::new();
    synced.server.process_uploads();
    std::fs::write(synced.root.path().join("sub/new.txt"), "only here").unwrap();
    std::fs::write(synced.local(1), "edited here").unwrap();
    assert_eq!(synced.sync().uploaded, 2);
    repeat(&synced.journal(), 0..1);
    synced.server.remove("docs/sub/new.txt");
    synced.server.write(&path_on_server(1), "version one of 1");

    let summary = synced.sync();

    assert!(summary.journal_rebuilt.is_some());
    assert_eq!((summary.deleted_local, summary.conflicts), (0, 1));
    assert!(synced.holds("only here") && synced.holds("edited here"));
}

/// Neither is what was sent without reading the answer (#382).
#[test]
fn an_upload_without_an_answer_survives_a_rebuild() {
    let synced = Synced::new();
    std::fs::write(synced.local(1), "edited here").unwrap();
    synced.server.lose_the_next_upload_answer();
    synced.sync();
    repeat(&synced.journal(), 0..1);
    std::fs::write(synced.local(1), "edited here again").unwrap();

    let summary = synced.sync();

    assert!(summary.journal_rebuilt.is_some());
    assert_eq!((summary.uploaded, summary.conflicts), (1, 0));
    assert!(synced.holds("edited here again"));
}

/// What a name that cannot travel keeps on the server (#451) is remembered
/// along with the uploads to confirm, and a rebuild loses neither.
#[test]
fn held_names_and_uploads_survive_a_rebuild_together() {
    let synced = Synced::new();
    let bad = synced.root.path().join("sub/a\\o");
    std::fs::rename(synced.local(3), &bad).unwrap();
    synced.sync();
    // Saved by an editor: only the memory says which file it was.
    std::fs::write(synced.root.path().join("sub/save"), "saved, and longer").unwrap();
    std::fs::rename(synced.root.path().join("sub/save"), &bad).unwrap();
    synced.server.process_uploads();
    std::fs::write(synced.root.path().join("sub/new.txt"), "only here").unwrap();
    assert_eq!(synced.sync().uploaded, 1);
    std::fs::write(synced.local(1), "edited here").unwrap();
    synced.server.lose_the_next_upload_answer();
    synced.sync();
    std::fs::remove_file(synced.local(5)).unwrap();
    repeat(&synced.journal(), 0..1);
    synced.server.remove("docs/sub/new.txt");
    synced.server.set_processing(&path_on_server(1), false);

    let summary = synced.sync();

    assert!(summary.journal_rebuilt.is_some());
    assert_eq!((summary.deleted_local, summary.conflicts), (0, 0));
    // Without the memory, no deletion could be told from the name.
    assert_eq!((summary.uploaded, summary.deleted_remote), (0, 1));
    assert!(!synced.server.exists(&path_on_server(5)));
    assert!(synced.holds("only here") && synced.holds("edited here"));
    assert!(synced.server.exists(&path_on_server(3)));
    // It was the name that kept it.
    std::fs::remove_file(bad).unwrap();
    synced.sync();
    synced.sync();
    assert!(!synced.server.exists(&path_on_server(3)));
}

/// The user is told by the first run that ends, even if it has to go on.
#[test]
fn an_unfinished_recovery_is_told_once() {
    let synced = Synced::new();
    repeat(&synced.journal(), 0..1);
    synced.server.write("docs/new.txt", "new");
    synced.server.fail("GET", "docs/new.txt", 500, 2);

    let told = [(); 3].map(|()| synced.sync().journal_rebuilt.is_some());

    assert_eq!(told, [true, false, false]);
}

/// The dates differ, for example after copying the folder without them.
#[test]
fn equal_files_leave_no_conflict_copies_after_a_rebuild() {
    for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::KeepNewest] {
        let synced = Synced::new();
        repeat(&synced.journal(), 0..2);
        std::fs::write(synced.local(0), "version one of 0").unwrap();
        std::fs::write(synced.local(1), "version two of 1").unwrap();

        let summary = synced
            .run_newest(|cfg| cfg.conflict_policy = policy)
            .unwrap();

        assert_eq!(moved(&summary), [0, 0, 0, 0, 1, 0]);
        let files = std::fs::read_dir(synced.root.path().join("sub")).unwrap();
        assert_eq!(files.count(), FILES + 1);
        assert!(synced.holds("version two of 1") && synced.holds("version one of 1"));
    }
}

/// What is hidden or excluded here is not listed: only the ETag of its folder
/// says that something changed there (#412), and a rebuild forgets it.
#[test]
fn a_folder_deleted_here_keeps_what_only_the_server_has() {
    for interrupted in [false, true] {
        let synced = Synced::new();
        synced.server.mkdir("docs/small");
        synced.server.mkdir("docs/small/deep");
        synced.server.write("docs/small/a.txt", "a");
        synced.server.write("docs/small/deep/b.txt", "b");
        synced.sync();
        synced.server.write("docs/small/.private", "only there");
        synced
            .server
            .write("docs/small/deep/.private", "only there");
        repeat(&synced.journal(), 0..1);
        if interrupted {
            synced.server.fail("GET", &path_on_server(0), 500, 1);
            std::fs::remove_file(synced.local(0)).unwrap();
            synced.server.fail("PROPFIND", "docs/small", 403, 1);
            assert!(synced.sync().errors > 0);
        }
        std::fs::remove_dir_all(synced.root.path().join("small")).unwrap();

        for run in 0..4 {
            let summary = synced.sync();
            assert_eq!(summary.errors, 0);
            for kept in ["docs/small/.private", "docs/small/deep/.private"] {
                assert!(synced.server.exists(kept), "{kept}, run {run}");
            }
        }
        // What was deleted here is gone there, and the folders are back.
        assert!(!synced.server.exists("docs/small/a.txt"));
        assert!(!synced.server.exists("docs/small/deep/b.txt"));
        assert!(synced.root.path().join("small/deep").is_dir());
        assert_eq!(moved(&synced.sync()), [0; 6]);

        // Deleted again with a journal that is whole, they stay too (#421).
        std::fs::remove_dir_all(synced.root.path().join("small")).unwrap();
        for _ in 0..3 {
            assert_eq!(synced.sync().errors, 0);
            assert!(synced.server.exists("docs/small/.private"));
            assert!(synced.server.exists("docs/small/deep/.private"));
        }
    }
}

/// A lost row says nothing about where its file went. What was renamed here
/// without one is new, and its old name comes back; the rest is moved (#421).
#[test]
fn a_lost_row_is_never_the_start_of_a_rename() {
    let synced = Synced::new();
    repeat(&synced.journal(), 0..1);
    std::fs::rename(
        synced.root.path().join("sub"),
        synced.root.path().join("new"),
    )
    .unwrap();

    let summary = synced.sync();

    let log = synced.transfers();
    let count = |method: &str| log.iter().filter(|l| l.starts_with(method)).count();
    assert_eq!(
        (count("MOVE"), count("PUT"), count("GET"), count("DELETE")),
        (FILES - 1, 1, 1, 0)
    );
    assert!(!log.contains(&format!("MOVE {}", path_on_server(0))));
    assert_eq!((summary.errors, summary.deleted_remote), (0, 0));
    for n in 0..FILES {
        let there = path_on_server(n).replace("/sub/", "/new/");
        let text = format!("version one of {n}");
        assert_eq!(synced.server.read(&there), Some(text), "{n}");
    }
    assert!(synced.server.exists(&path_on_server(0)) && synced.local(0).is_file());
    assert_eq!(moved(&synced.sync()), [0; 6]);
    assert_eq!(synced.transfers(), Vec::<String>::new());
}

/// The new name was another file that the journal forgot. It is still on the
/// server, so the rename must not take its place there.
#[test]
fn a_rename_onto_a_file_without_its_row_replaces_nothing() {
    for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::KeepNewest] {
        let synced = Synced::new();
        // Of another size: with the same one and the same date, a file without
        // its row is taken for the server's.
        synced
            .server
            .write(&path_on_server(0), "a longer version of 0");
        assert_eq!(synced.sync().downloaded, 1);
        synced.server.take_log();
        repeat(&synced.journal(), 1..2);
        std::fs::rename(synced.local(0), synced.local(1)).unwrap();

        for _ in 0..3 {
            let summary = synced
                .run_newest(|cfg| cfg.conflict_policy = policy)
                .unwrap();
            assert_eq!(summary.errors, 0);
        }

        assert_eq!(
            synced.server.read(&path_on_server(1)).as_deref(),
            Some("version one of 1")
        );
        assert!(synced.holds("a longer version of 0") && synced.holds("version one of 1"));
        // Ours follows as the conflict copy, still the same file there.
        let log = synced.transfers();
        assert!(
            log.contains(&format!("MOVE {}", path_on_server(0))),
            "{log:?}"
        );
        assert!(!log.iter().any(|l| l.starts_with("DELETE")), "{log:?}");
        assert_eq!(moved(&synced.sync()), [0; 6]);
    }
}

#[test]
fn a_rebuilt_journal_keeps_its_permissions() {
    let synced = Synced::new();
    let mode = |path: PathBuf| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    for wanted in [0o600, 0o640] {
        std::fs::set_permissions(synced.journal(), PermissionsExt::from_mode(wanted)).unwrap();
        repeat(&synced.journal(), 0..1);
        assert!(synced.sync().journal_rebuilt.is_some());
        assert_eq!(mode(synced.journal()), wanted);
        assert_eq!(mode(synced.beside(".damaged")), wanted);
    }
}

/// Those that end up dropped for being repeated were readable all the same.
#[test]
fn repeated_rows_do_not_count_as_unreadable() {
    let synced = Synced::new();
    behind_the_index(&synced.journal(), "entries", |conn| {
        conn.execute(
            "INSERT INTO entries(rowid, path, is_dir, size, mtime, etag, fileid, inode)
             SELECT -rowid, path, is_dir, size + 1, mtime, 'older', fileid, inode
             FROM entries WHERE is_dir = 0 AND path < ?1",
            [name(FILES - 40)],
        )
        .unwrap();
    });
    wreck_pages(&synced.journal(), "entries", |count| count - 1..count);

    let summary = synced.sync();

    assert!(summary
        .journal_rebuilt
        .unwrap()
        .contains("could not be read"));
    assert_eq!(synced.transfers(), Vec::<String>::new());
}

#[test]
fn repeated_rows_that_differ_in_anything_are_dropped() {
    for change in ["size = size + 1", "mtime = mtime + 1", "etag = 'older'"] {
        let synced = Synced::new();
        behind_the_index(&synced.journal(), "entries", |conn| {
            conn.execute(
                "INSERT INTO entries SELECT * FROM entries WHERE path = ?1",
                [name(0)],
            )
            .unwrap();
            conn.execute(
                &format!("UPDATE entries SET {change} WHERE rowid = last_insert_rowid()"),
                [],
            )
            .unwrap();
        });

        let db = StateDb::open(&synced.journal()).unwrap();

        assert!(db.entry(&name(0)).unwrap().is_none(), "{change}");
        assert_eq!(db.count().unwrap(), FILES, "{change}");
    }
}

/// Version 2 recorded files that never arrived. They must not be taken for
/// files deleted here (#355).
#[test]
fn a_damaged_journal_of_an_old_version_deletes_nothing() {
    let synced = Synced::new();
    repeat(&synced.journal(), 0..1);
    let conn = Connection::open(synced.journal()).unwrap();
    conn.execute("UPDATE entries SET inode = 0 WHERE path = ?1", [name(5)])
        .unwrap();
    conn.pragma_update(None, "user_version", 2).unwrap();
    drop(conn);
    std::fs::remove_file(synced.local(5)).unwrap();

    let summary = synced.sync();

    assert!(summary.journal_rebuilt.is_some());
    assert_eq!(moved(&summary), [1, 0, 0, 0, 0, 0]);
    assert!(synced.server.exists(&path_on_server(5)));
}

#[test]
fn a_journal_with_two_identities_stops_the_run() {
    let synced = Synced::new();
    behind_the_index(&synced.journal(), "meta", |conn| {
        conn.execute("INSERT INTO meta VALUES('identity', 'another')", [])
            .unwrap();
    });
    synced.run().unwrap_err();
    assert!(matches!(synced.assert_stops(), Error::Journal(_)));
}

/// Adopted without its user, it could be the history of another one (#396).
#[test]
fn a_journal_that_lost_its_user_stops_the_run() {
    let synced = Synced::new();
    behind_the_index(&synced.journal(), "meta", |conn| {
        conn.execute("DELETE FROM meta WHERE key = 'user_id'", [])
            .unwrap();
    });
    synced.run().unwrap_err();
    assert!(matches!(synced.assert_stops(), Error::Journal(_)));
}

/// A rebuilt journal is still of the same user, and one that never had any
/// takes the current one.
#[test]
fn a_rebuilt_journal_keeps_its_user() {
    for had_user in [true, false] {
        let synced = Synced::new();
        let journal = synced.journal();
        if !had_user {
            Connection::open(&journal)
                .unwrap()
                .execute("DELETE FROM meta WHERE key = 'user_id'", [])
                .unwrap();
        }
        repeat(&journal, 0..3);
        if had_user {
            drop(StateDb::open(&journal).unwrap());
        } else {
            synced.sync();
        }
        let db = StateDb::open(&journal).unwrap();
        assert_eq!(db.get_meta("user_id").unwrap().as_deref(), Some("user"));
        drop(db);

        synced.server.set_user("eve");
        native_engine::user_id::forget(&synced.server.url, "user");
        synced.server.take_log();
        assert!(matches!(synced.run(), Err(Error::AnotherUser)));
        assert_eq!(synced.server.take_log(), [""; 0]);
    }
}

#[test]
fn a_row_repeated_as_it_was_still_counts() {
    let synced = Synced::new();
    behind_the_index(&synced.journal(), "entries", |conn| {
        conn.execute(
            "INSERT INTO entries SELECT * FROM entries WHERE path = ?1",
            [name(0)],
        )
        .unwrap();
    });
    std::fs::remove_file(synced.local(0)).unwrap();

    let summary = synced.sync();

    assert!(summary.journal_rebuilt.is_some());
    assert_eq!(moved(&summary), [0, 0, 0, 1, 0, 0]);
    assert!(!synced.server.exists(&path_on_server(0)));
}

#[test]
fn an_unreadable_page_only_loses_its_own_entries() {
    let synced = Synced::new();
    wreck(&synced.journal(), "entries", false);

    let summary = synced.sync();

    assert_eq!(moved(&summary), [0; 6]);
    assert_eq!(synced.transfers(), Vec::<String>::new());
    let note = summary.journal_rebuilt.unwrap();
    assert!(note.contains("entries could not be read"), "{note}");
    synced.assert_sound();
    let db = StateDb::open(&synced.journal()).unwrap();
    assert_eq!(db.count().unwrap(), FILES + 1);
}

#[test]
fn an_unreadable_index_loses_nothing() {
    let synced = Synced::new();
    wreck(&synced.journal(), "sqlite_autoindex_entries_1", true);
    std::fs::remove_file(synced.local(0)).unwrap();

    let summary = synced.sync();

    let note = summary.journal_rebuilt.clone().unwrap();
    assert!(!note.contains("could not be read"), "{note}");
    assert_eq!(moved(&summary), [0, 0, 0, 1, 0, 0]);
}

/// As many rows in the index as in the table, but not the same ones: only the
/// full check sees it, and the first run always does it.
#[test]
fn the_full_check_finds_rows_swapped_behind_the_index() {
    let synced = Synced::new();
    let swap = |from: usize, to: &str| {
        behind_the_index(&synced.journal(), "entries", |conn| {
            conn.execute(
                "UPDATE entries SET path = ?2 WHERE path = ?1",
                params![name(from), to],
            )
            .unwrap();
        });
    };
    swap(0, "gone.txt");
    assert!(synced.sync().journal_rebuilt.is_none(), "checked today");

    let conn = Connection::open(synced.journal()).unwrap();
    conn.execute("UPDATE meta SET value = '1' WHERE key = 'checked'", [])
        .unwrap();
    drop(conn);
    swap(1, "gone too.txt");
    let summary = synced.sync();

    assert!(summary.journal_rebuilt.is_some());
    assert_eq!(moved(&summary), [0; 6]);
    synced.assert_sound();
}

/// The rows of two files change places and the index does not know: it leads to
/// the row of the other one. Only the full check sees it.
fn exchange(journal: &Path, one: usize, other: usize) {
    behind_the_index(journal, "entries", |conn| {
        let rowid = |n: usize| -> i64 {
            conn.query_row(
                "SELECT rowid FROM entries WHERE path = ?1",
                [name(n)],
                |r| r.get(0),
            )
            .unwrap()
        };
        let (first, second) = (rowid(one), rowid(other));
        for (from, to) in [(first, -1), (second, first), (-1, second)] {
            conn.execute(
                "UPDATE entries SET rowid = ?2 WHERE rowid = ?1",
                params![from, to],
            )
            .unwrap();
        }
    });
}

/// A row that is only in the index, next to one that is only in the table: the
/// numbers match, so the quick check sees nothing and the run trips over it. It
/// repairs the journal for the next one, without waiting for the full check of
/// the next day.
#[test]
fn a_run_that_finds_the_journal_damaged_repairs_it() {
    let synced = Synced::new();
    repeat(&synced.journal(), 1..2);
    behind_the_index(&synced.journal(), "entries", |conn| {
        conn.execute("DELETE FROM entries WHERE path = ?1", [name(0)])
            .unwrap();
    });
    let mut cfg = synced.config();
    cfg.dry_run = true;
    let _ = Engine::new(cfg).run(&NullSink, &CancelToken::new());
    assert!(!synced.beside(".damaged").exists());

    let error = synced.run().unwrap_err();
    assert!(error.is_damaged_journal(), "{error}");
    assert!(synced.beside(".damaged").is_file());
    synced.assert_sound();

    let summary = synced.sync();
    assert!(summary.journal_rebuilt.is_some());
    assert_eq!(moved(&summary), [0; 6]);
    for n in 0..FILES {
        assert!(synced.local(n).is_file() && synced.server.exists(&path_on_server(n)));
    }
}

/// The damage may also show up while a change is noted down. Nothing else is
/// deleted with that journal: the next run does it with the repaired one.
#[test]
fn a_change_that_finds_the_journal_damaged_repairs_it() {
    let synced = Synced::new();
    std::fs::remove_file(synced.local(0)).unwrap();
    std::fs::remove_file(synced.local(1)).unwrap();
    let journal = synced.journal();
    synced.server.on("DELETE", &path_on_server(0), move || {
        behind_the_index(&journal, "entries", |conn| {
            conn.execute("UPDATE entries SET rowid = 9999 WHERE path = ?1", [name(0)])
                .unwrap();
        });
    });

    let error = synced.run().unwrap_err();
    assert!(error.is_damaged_journal(), "{error}");
    assert!(!synced.server.exists(&path_on_server(0)));
    assert!(synced.server.exists(&path_on_server(1)));
    synced.assert_sound();

    let summary = synced.sync();
    assert!(summary.journal_rebuilt.is_some());
    assert_eq!(moved(&summary), [0, 0, 0, 1, 0, 0]);
    for n in 2..FILES {
        assert!(synced.local(n).is_file() && synced.server.exists(&path_on_server(n)));
    }
}

/// The same while an upload is noted down. What was sent is known by the note
/// made before, so the edit that follows leaves no copy (#382).
#[test]
fn an_upload_that_finds_the_journal_damaged_is_recognized_later() {
    let synced = Synced::new();
    std::fs::write(synced.local(0), "edited here").unwrap();
    let journal = synced.journal();
    synced.server.on("PUT", &path_on_server(0), move || {
        behind_the_index(&journal, "entries", |conn| {
            conn.execute("UPDATE entries SET rowid = 9999 WHERE path = ?1", [name(0)])
                .unwrap();
        });
    });

    let error = synced.run().unwrap_err();
    assert!(error.is_damaged_journal(), "{error}");
    let sent = synced.server.read(&path_on_server(0));
    assert_eq!(sent.as_deref(), Some("edited here"));
    synced.assert_sound();

    std::fs::write(synced.local(0), "edited here again").unwrap();
    let summary = synced.sync();
    assert!(summary.journal_rebuilt.is_some());
    assert_eq!((summary.uploaded, summary.conflicts), (1, 0));
    assert_eq!(
        synced.server.read(&path_on_server(0)).as_deref(),
        Some("edited here again")
    );
}

/// The rows below a folder that went away are removed later, after a folder
/// next to it. Damage found there stops the run too, and the next one does not
/// bring back or delete again what is already gone.
#[test]
fn damage_below_a_deleted_folder_stops_the_other_deletions() {
    let synced = Synced::new();
    for dir in ["sub-old", "zz"] {
        synced.server.mkdir(&format!("docs/{dir}"));
        synced.server.write(&format!("docs/{dir}/f"), "x");
    }
    synced.server.write("docs/stays", "x");
    synced.sync();
    for dir in ["sub", "sub-old", "zz"] {
        std::fs::remove_dir_all(synced.root.path().join(dir)).unwrap();
    }
    synced.server.take_log();
    let deletions = || {
        let mut log = synced.server.take_log();
        log.retain(|line| line.starts_with("DELETE"));
        log
    };
    let journal = synced.journal();
    synced.server.on("DELETE", "docs/sub", move || {
        behind_the_index(&journal, "entries", |conn| {
            conn.execute("UPDATE entries SET rowid = 9999 WHERE path = ?1", [name(0)])
                .unwrap();
        });
    });

    let run = || synced.run_newest(|cfg| cfg.delete_guard.max_delete_ratio = 1.0);
    let error = run().unwrap_err();
    assert!(error.is_damaged_journal(), "{error}");
    assert_eq!(deletions(), ["DELETE docs/sub", "DELETE docs/sub-old"]);
    synced.assert_sound();

    assert_eq!(moved(&run().unwrap())[..3], [0; 3]);
    // After a rebuild a folder is not deleted whole: it may hold more there.
    assert_eq!(deletions(), ["DELETE docs/zz/f"]);
    assert!(!synced.root.path().join("sub").exists() && !synced.server.exists("docs/sub"));
}

/// The same for what is deleted here, which another loop does.
#[test]
fn a_local_deletion_that_finds_the_journal_damaged_stops_the_run() {
    let synced = Synced::new();
    synced.server.remove(&path_on_server(0));
    synced.server.remove(&path_on_server(1));
    std::fs::create_dir(synced.root.path().join("new")).unwrap();
    // The last one goes first.
    let journal = synced.journal();
    let new = path_on_server(0).replace(&name(0), "new");
    synced.server.on("MKCOL", &new, move || {
        behind_the_index(&journal, "entries", |conn| {
            conn.execute("UPDATE entries SET rowid = 9999 WHERE path = ?1", [name(1)])
                .unwrap();
        });
    });

    let error = synced.run().unwrap_err();
    assert!(error.is_damaged_journal(), "{error}");
    assert!(synced.local(0).is_file() && synced.local(1).is_file());
    synced.assert_sound();
}

#[test]
fn the_repair_finds_what_the_quick_check_misses() {
    let synced = Synced::new();
    exchange(&synced.journal(), 0, 1);
    std::fs::remove_file(synced.local(0)).unwrap();
    let forget = || {
        StateDb::open_unchecked(&synced.journal())
            .and_then(|db| db.forget_missing(synced.root.path()))
    };
    assert!(forget().unwrap_err().is_damaged_journal());
    drop(StateDb::open(&synced.journal()).unwrap());
    assert!(forget().unwrap_err().is_damaged_journal());

    StateDb::repair(&synced.journal()).unwrap();

    assert_eq!(forget().unwrap(), 1);
}

/// A row that the index misses would come back with the rebuild, and its file
/// would be deleted on the server.
#[test]
fn forgetting_fails_when_the_index_misses_a_missing_file() {
    let synced = Synced::new();
    behind_the_index(&synced.journal(), "entries", |conn| {
        conn.execute(
            "INSERT INTO entries SELECT 'only in the table', is_dir, size, mtime, etag,
             fileid, inode FROM entries WHERE path = ?1",
            [name(0)],
        )
        .unwrap();
    });
    std::fs::remove_file(synced.local(0)).unwrap();
    let db = StateDb::open_unchecked(&synced.journal()).unwrap();

    let error = db.forget_missing(synced.root.path()).unwrap_err();

    assert!(error.is_damaged_journal(), "{error}");
    assert!(db.entry(&name(0)).unwrap().is_some());
}

#[test]
fn a_file_that_is_not_a_database_stops_the_run() {
    let synced = Synced::new();
    std::fs::write(synced.journal(), "not a database, really".repeat(500)).unwrap();

    let error = synced.assert_stops();

    assert!(matches!(error, Error::Journal(_)), "{error}");
    assert!(error.to_string().contains("add it again"), "{error}");
}

#[test]
fn a_journal_without_most_of_its_entries_stops_the_run() {
    let synced = Synced::new();
    wreck(&synced.journal(), "entries", true);
    synced.run().unwrap_err();
    assert!(matches!(synced.assert_stops(), Error::Journal(_)));
}

/// Adopted without its identity, it could be the history of another remote.
#[test]
fn a_journal_that_lost_its_identity_stops_the_run() {
    let synced = Synced::new();
    wreck(&synced.journal(), "meta", true);
    synced.run().unwrap_err();
    assert!(matches!(synced.assert_stops(), Error::Journal(_)));
}

/// What a power cut may leave of a journal (#485).
fn empty(synced: &Synced) {
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(synced.beside(suffix));
    }
    std::fs::write(synced.journal(), "").unwrap();
}

#[test]
fn an_empty_journal_of_a_synced_folder_is_told_and_loses_nothing() {
    let synced = Synced::new();
    empty(&synced);
    std::fs::remove_file(synced.local(0)).unwrap();
    std::fs::write(synced.local(1), "edited here").unwrap();
    filetime::set_file_mtime(synced.local(1), filetime::FileTime::from_unix_time(1, 0)).unwrap();
    synced.server.write(&path_on_server(1), "edited there");

    let summary = synced.run_newest(|_| {}).unwrap();

    let note = summary.journal_rebuilt.clone().unwrap();
    assert!(note.contains("was lost"), "{note}");
    assert!(note.ends_with("Files deleted recently may come back"));
    assert_eq!((summary.deleted_local, summary.deleted_remote), (0, 0));
    assert!(synced.local(0).is_file());
    assert!(synced.holds("edited here") && synced.holds("edited there"));

    // It is told once, and from then on the history counts again.
    for _ in 0..2 {
        assert_eq!(synced.sync().journal_rebuilt, None);
    }
    std::fs::remove_file(synced.local(2)).unwrap();
    assert_eq!(moved(&synced.sync()), [0, 0, 0, 1, 0, 0]);
}

/// Neither a run that stops halfway nor a dry run uses up the warning, nor the
/// care that goes with it.
#[test]
fn an_empty_journal_is_told_by_the_run_that_finishes() {
    let synced = Synced::new();
    empty(&synced);
    let mut cfg = synced.config();
    cfg.dry_run = true;
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap();
    let cancel = CancelToken::new();
    cancel.cancel();
    let stopped = Engine::new(synced.config()).run(&NullSink, &cancel);
    assert!(matches!(stopped, Err(Error::Cancelled)), "{stopped:?}");
    assert!(synced.journal().metadata().unwrap().len() > 0);

    assert!(synced.sync().journal_rebuilt.is_some());
}

/// A dry run plans what the recovery will do: it keeps both versions, where a
/// first sync would follow the setting and replace the older one.
#[test]
fn a_dry_run_plans_the_recovery_of_an_empty_journal() {
    let synced = Synced::new();
    empty(&synced);
    std::fs::write(synced.local(1), "edited here").unwrap();
    filetime::set_file_mtime(synced.local(1), filetime::FileTime::from_unix_time(1, 0)).unwrap();
    synced.server.write(&path_on_server(1), "edited there");

    let summary = synced.run_newest(|cfg| cfg.dry_run = true).unwrap();

    assert_eq!(summary.exit, native_engine::ExitState::Conflict);
    assert!(synced.sync().journal_rebuilt.is_some(), "still to be told");
}

#[test]
fn an_empty_journal_of_an_interrupted_first_sync_is_not_told() {
    let server = Server::start();
    server.mkdir("docs");
    server.mkdir("docs/sub");
    server.write(&path_on_server(0), "one");
    let synced = Synced {
        server,
        root: tempfile::tempdir().unwrap(),
    };
    let cancel = CancelToken::new();
    cancel.cancel();
    Engine::new(synced.config())
        .run(&NullSink, &cancel)
        .unwrap_err();
    assert!(synced.journal().is_file());
    empty(&synced);

    let summary = synced.sync();

    assert_eq!(summary.journal_rebuilt, None);
    assert_eq!(summary.downloaded, 1);
}

#[test]
fn a_missing_journal_of_a_synced_folder_is_told_and_loses_nothing() {
    let synced = Synced::new();
    empty(&synced);
    std::fs::remove_file(synced.journal()).unwrap();
    std::fs::remove_file(synced.local(0)).unwrap();
    std::fs::write(synced.local(1), "edited here").unwrap();
    filetime::set_file_mtime(synced.local(1), filetime::FileTime::from_unix_time(1, 0)).unwrap();
    synced.server.write(&path_on_server(1), "edited there");
    synced.server.remove(&path_on_server(2));

    let summary = synced.run_newest(|_| {}).unwrap();

    assert!(summary.journal_rebuilt.is_some());
    assert_eq!((summary.deleted_local, summary.deleted_remote), (0, 0));
    assert!(synced.local(0).is_file() && synced.local(2).is_file());
    assert!(synced.holds("edited here") && synced.holds("edited there"));
    assert_eq!(synced.sync().journal_rebuilt, None);
}

/// The app sets the journal aside when a folder is removed or starts over.
#[test]
fn a_journal_that_was_set_aside_is_a_first_sync() {
    let synced = Synced::new();
    assert!(native_engine::db::set_aside(&synced.journal()).unwrap());
    assert!(!synced.beside(".synced").exists());
    assert_eq!(synced.sync().journal_rebuilt, None);
    assert!(synced.beside(".synced").is_file());
}

#[test]
fn a_rebuild_that_cannot_be_written_changes_nothing() {
    let synced = Synced::new();
    repeat(&synced.journal(), 0..3);
    let obstacle = synced.beside(".rebuild");
    std::fs::create_dir_all(obstacle.join("x")).unwrap();
    synced.run().unwrap_err();
    synced.assert_stops();
    std::fs::remove_dir_all(&obstacle).unwrap();

    let folder = synced.journal().parent().unwrap().to_path_buf();
    let mode = |mode| std::fs::set_permissions(&folder, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o555);
    let writable = std::fs::write(folder.join("probe"), "").is_ok();
    if !writable {
        synced.assert_stops();
    }
    mode(0o755);

    let summary = synced.sync();
    assert!(summary.journal_rebuilt.is_some());
    assert_eq!(moved(&summary), [0; 6]);
}

/// The child half of the next test.
#[test]
#[ignore = "run by a_rebuild_without_room_changes_nothing"]
fn open_the_journal_given() {
    let path = std::env::var_os("DAMAGED_JOURNAL").unwrap();
    let error = StateDb::open(Path::new(&path)).err().unwrap();
    println!("failed with: {error}");
}

/// A limit on the size of the files it writes stands in for a full disk.
#[test]
fn a_rebuild_without_room_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("state.db");
    let db = StateDb::open_for(&journal, "one", false).unwrap();
    for n in 0..2000 {
        db.upsert(&DbEntry {
            path: name(n),
            is_dir: false,
            size: 1,
            mtime: 100,
            etag: "e".into(),
            fileid: None,
            inode: 1,
        })
        .unwrap();
    }
    drop(db);
    repeat(&journal, 0..3);
    // Out of WAL mode, as the rebuild leaves it before it writes anything.
    let conn = Connection::open(&journal).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "DELETE", |_| Ok(()))
        .unwrap();
    drop(conn);
    let before = std::fs::read(&journal).unwrap();

    let out = std::process::Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 100; exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", "--nocapture"])
        .arg("open_the_journal_given")
        .env("DAMAGED_JOURNAL", &journal)
        // Under coverage the child would write its profile within the same
        // limit, and a cut profile makes the whole coverage report fail.
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .output()
        .unwrap();

    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("failed with"),
        "{said}"
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["state.db"]);
    assert_eq!(StateDb::open(&journal).unwrap().count().unwrap(), 1997);
}

#[test]
fn a_damaged_journal_in_use_is_left_alone() {
    let synced = Synced::new();
    let open = StateDb::open(&synced.journal()).unwrap();
    repeat(&synced.journal(), 0..3);

    assert!(matches!(synced.run(), Err(Error::Db(_))));
    assert!(!synced.beside(".damaged").exists());
    assert_eq!(synced.transfers(), Vec::<String>::new());

    drop(open);
    assert_eq!(moved(&synced.sync()), [0; 6]);
}

#[test]
fn a_dry_run_reads_a_damaged_journal_without_touching_it() {
    let synced = Synced::new();
    repeat(&synced.journal(), 0..3);
    let before = std::fs::read(synced.journal()).unwrap();
    let mut cfg = synced.config();
    cfg.dry_run = true;

    let summary = Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap();

    assert_eq!(moved(&summary), [0; 6]);
    assert_eq!(std::fs::read(synced.journal()).unwrap(), before);
    assert!(!synced.beside(".damaged").exists());
}

#[test]
fn a_sound_journal_is_checked_in_full_once_a_day() {
    let synced = Synced::new();
    let checked = |value: Option<i64>| {
        let db = StateDb::open(&synced.journal()).unwrap();
        if let Some(value) = value {
            db.set_meta("checked", &value.to_string()).unwrap();
        }
        let now = db.get_meta("checked").unwrap().unwrap();
        now.parse::<i64>().unwrap()
    };
    let now = checked(None);
    for (stored, kept) in [
        (now - 3600, true),
        (now - 25 * 3600, false),
        (now + 3600, false),
    ] {
        checked(Some(stored));
        assert_eq!(synced.sync().journal_rebuilt, None);
        assert_eq!(checked(None) == stored, kept, "{}", stored - now);
    }
    assert!(!synced.beside(".damaged").exists());
}

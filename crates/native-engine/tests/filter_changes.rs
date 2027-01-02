//! Runs of the whole engine before and after the filters change (#384): the
//! hidden files switch and the exclusion patterns. A change of filters never
//! deletes anything, on either side.

mod support;

use native_engine::db::StateDb;
use native_engine::{
    CancelToken, ConflictPolicy, Engine, EngineConfig, NullSink, Provider, SyncSummary,
};
use std::collections::BTreeSet;
use std::path::Path;
use support::{Server, MODIFIED_EPOCH};

/// Filters of a run: whether hidden files travel, and the patterns.
type Filters = (bool, &'static [&'static str]);

const PLAIN: Filters = (false, &[]);
const HIDDEN: Filters = (true, &[]);

fn config(server: &Server, root: &Path, filters: Filters) -> EngineConfig {
    let url = server.url.clone();
    let mut cfg = EngineConfig::new(Provider::Nextcloud, url, "user", "secret", root, "");
    cfg.max_retries = 0;
    cfg.sync_hidden_files = filters.0;
    cfg.exclude_patterns = filters.1.iter().map(|p| p.to_string()).collect();
    cfg
}

fn run(cfg: EngineConfig) -> SyncSummary {
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn sync(server: &Server, root: &Path, filters: Filters) -> SyncSummary {
    run(config(server, root, filters))
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

fn write_local(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn age(root: &Path, rel: &str, seconds: u64) {
    let file = std::fs::File::options()
        .write(true)
        .open(root.join(rel))
        .unwrap();
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
    file.set_modified(then).unwrap();
}

/// A local file with the date the server gives to all of its own.
fn write_same_date(root: &Path, rel: &str, content: &str) {
    write_local(root, rel, content);
    let file = std::fs::File::options().write(true).open(root.join(rel));
    let date = std::time::UNIX_EPOCH + std::time::Duration::from_secs(MODIFIED_EPOCH as u64);
    file.unwrap().set_modified(date).unwrap();
}

fn journal(root: &Path) -> StateDb {
    StateDb::open(&root.join(".nextsync/state.db")).unwrap()
}

fn rows(root: &Path) -> Vec<String> {
    let all = journal(root).load_all().unwrap();
    all.into_iter().map(|e| e.path).collect()
}

/// Everything in the folder but the journal, sorted.
fn tree(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().into();
            if rel == ".nextsync" {
                continue;
            }
            out.push(rel);
            if path.is_dir() {
                walk(&path, root, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// The content of every file in the folder, but for unfinished downloads.
fn contents(root: &Path) -> BTreeSet<String> {
    let mut all = tree(root);
    all.retain(|rel| !rel.contains(".part"));
    all.iter().filter_map(|rel| read(root, rel)).collect()
}

fn copies(root: &Path) -> Vec<String> {
    let mut all = tree(root);
    all.retain(|rel| rel.contains("conflicted copy"));
    all
}

fn assert_nothing_deleted(server: &Server, summary: &SyncSummary, what: &str) {
    assert_eq!(summary.errors, 0, "{what}");
    assert_eq!(
        (summary.deleted_local, summary.deleted_remote),
        (0, 0),
        "{what}"
    );
    let log = server.take_log();
    assert!(
        !log.iter().any(|l| l.starts_with("DELETE")),
        "{what}: {log:?}"
    );
}

/// `files` on the server, synchronized with `filters`.
fn synced(files: &[&str], filters: Filters) -> (Server, tempfile::TempDir) {
    let server = Server::start();
    for file in files {
        for (end, _) in file.match_indices('/') {
            if !server.exists(&file[..end]) {
                server.mkdir(&file[..end]);
            }
        }
        server.write(file, "synced");
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path(), filters);
    server.take_log();
    (server, root)
}

#[test]
fn hidden_files_arrive_when_they_come_into_scope() {
    let (server, root) = synced(&["a", ".notes", "docs/b", "docs/.deep"], PLAIN);
    let root = root.path();
    assert_eq!(tree(root), ["a", "docs", "docs/b"]);

    let s = sync(&server, root, HIDDEN);
    assert_eq!(s.downloaded, 2);
    assert_nothing_deleted(&server, &s, "widened");
    assert_eq!(tree(root), [".notes", "a", "docs", "docs/.deep", "docs/b"]);

    // The listing of every folder was for that run only.
    sync(&server, root, HIDDEN);
    assert_eq!(server.take_log(), ["PROPFIND "]);
}

/// Every kind of pattern, with what was synchronized before it existed.
#[test]
fn excluding_what_is_synchronized_deletes_nothing() {
    let files = [
        "keep",
        ".h",
        "build/x",
        "build/sub/y",
        "docs/build/z",
        "docs/c.tmp",
        "docs/a1",
        "other/o",
    ];
    let cases: [(Filters, &[&str]); 6] = [
        (PLAIN, &[".h"]),
        (
            (true, &["build"]),
            &[
                "build",
                "build/x",
                "build/sub",
                "build/sub/y",
                "docs/build",
                "docs/build/z",
            ],
        ),
        ((true, &["*.tmp"]), &["docs/c.tmp"]),
        ((true, &["a[0-9]"]), &["docs/a1"]),
        ((true, &["a?"]), &["docs/a1"]),
        (
            (true, &["doc*"]),
            &["docs", "docs/a1", "docs/build/z", "docs/c.tmp"],
        ),
    ];
    for (filters, out) in cases {
        // With the root unchanged, and with only one folder unchanged.
        for elsewhere in [false, true] {
            let what = format!("{filters:?} {elsewhere}");
            let (server, root) = synced(&files, HIDDEN);
            let root = root.path();
            let before = tree(root);
            if elsewhere {
                server.write("other/o", "changed there");
            }
            let s = sync(&server, root, filters);
            assert_nothing_deleted(&server, &s, &what);
            assert_eq!(tree(root), before, "{what}");
            for file in files {
                assert!(server.exists(file), "{what}: {file}");
            }
            let known = rows(root);
            for rel in out {
                assert!(!known.iter().any(|row| row == rel), "{what}: {rel}");
            }

            // Later runs, and going back.
            let s = sync(&server, root, filters);
            assert_nothing_deleted(&server, &s, &what);
            let s = sync(&server, root, HIDDEN);
            assert_nothing_deleted(&server, &s, &what);
            assert_eq!((s.uploaded, s.conflicts), (0, 0), "{what}");
            assert_eq!(tree(root), before, "{what}");
        }
    }
}

/// What happens to a file while it is out of scope is not news afterwards.
#[test]
fn what_was_deleted_while_excluded_comes_back() {
    let (server, root) = synced(&["keep", "docs/a.tmp", "docs/b.tmp"], PLAIN);
    let root = root.path();
    let narrow: Filters = (false, &["*.tmp"]);
    sync(&server, root, narrow);
    std::fs::remove_file(root.join("docs/a.tmp")).unwrap();
    server.remove("docs/b.tmp");
    let s = sync(&server, root, narrow);
    assert_nothing_deleted(&server, &s, "excluded");

    let s = sync(&server, root, PLAIN);
    assert_nothing_deleted(&server, &s, "back in scope");
    assert_eq!(read(root, "docs/a.tmp").as_deref(), Some("synced"));
    assert_eq!(server.read("docs/b.tmp").as_deref(), Some("synced"));
}

/// A listing that fails keeps the rows. Those out of scope must go even so, or
/// the next change of filters finds them.
#[test]
fn a_failed_listing_leaves_no_row_out_of_scope() {
    let (server, root) = synced(&["keep", "docs/a.tmp", "bad/x"], PLAIN);
    let root = root.path();
    let narrow: Filters = (false, &["*.tmp"]);
    server.fail("PROPFIND", "bad", 500, 1);
    run(config(&server, root, narrow));
    std::fs::remove_file(root.join("docs/a.tmp")).unwrap();
    server.take_log();

    let s = sync(&server, root, PLAIN);
    assert_nothing_deleted(&server, &s, "back in scope");
    assert_eq!(read(root, "docs/a.tmp").as_deref(), Some("synced"));
}

/// The same file on both sides while it was out of scope (the 412 of #384).
#[test]
fn files_on_both_sides_meet_as_on_a_first_run() {
    for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::KeepNewest] {
        for local_is_older in [false, true] {
            let what = format!("{policy:?} {local_is_older}");
            let (server, root) = synced(&["a", ".same", "docs/.other", "docs/b"], PLAIN);
            let root = root.path();
            write_local(root, ".same", "synced");
            write_local(root, "docs/.other", "from here");
            for rel in [".same", "docs/.other"] {
                age(
                    root,
                    rel,
                    if local_is_older {
                        9_000_000_000 / 10
                    } else {
                        50
                    },
                );
            }
            sync(&server, root, PLAIN);
            server.take_log();

            let wide = || {
                let mut cfg = config(&server, root, HIDDEN);
                cfg.conflict_policy = policy;
                cfg
            };
            let s = run(wide());
            assert_nothing_deleted(&server, &s, &what);
            assert_eq!(s.conflicts, 1, "{what}");
            assert_eq!(read(root, ".same").as_deref(), Some("synced"), "{what}");
            assert_eq!(
                read(root, "docs/.other").as_deref(),
                Some("synced"),
                "{what}"
            );
            let copies = copies(root);
            assert_eq!(copies.len(), 1, "{what}: {copies:?}");
            assert_eq!(
                read(root, &copies[0]).as_deref(),
                Some("from here"),
                "{what}"
            );
            assert_eq!(
                server.read("docs/.other").as_deref(),
                Some("synced"),
                "{what}"
            );

            let s = run(wide());
            assert_nothing_deleted(&server, &s, &what);
            let s = run(wide());
            assert_eq!((s.errors, s.conflicts, s.uploaded), (0, 0, 0), "{what}");
        }
    }
}

/// The new filters count as known only for what was really brought.
#[test]
fn a_download_that_fails_after_the_change_is_tried_again() {
    let (server, root) = synced(&["a", "docs/b", "docs/.deep"], PLAIN);
    let root = root.path();
    server.fail("GET", "docs/.deep", 500, 1);
    assert_eq!(sync(&server, root, HIDDEN).errors, 1);
    let s = sync(&server, root, HIDDEN);
    assert_eq!((s.errors, s.downloaded), (0, 1));
    assert_eq!(read(root, "docs/.deep").as_deref(), Some("synced"));
}

#[test]
fn a_run_cancelled_after_the_change_loses_nothing() {
    let (server, root) = synced(&["a", "docs/b", "docs/.deep", ".both"], PLAIN);
    let root = root.path();
    write_local(root, ".both", "from here, and newer");
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    server.on("GET", "docs/.deep", move || stop.cancel());
    let second = cancel.clone();
    server.on("GET", ".both", move || second.cancel());
    let mut cfg = config(&server, root, HIDDEN);
    cfg.conflict_policy = ConflictPolicy::KeepNewest;
    let _ = Engine::new(cfg.clone()).run(&NullSink, &cancel);
    for _ in 0..3 {
        run(cfg.clone());
    }
    assert_eq!(read(root, "docs/.deep").as_deref(), Some("synced"));
    assert_eq!(server.read(".both").as_deref(), Some("synced"));
    let copies = copies(root);
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(
        read(root, &copies[0]).as_deref(),
        Some("from here, and newer")
    );
}

/// A journal written before the filters were remembered is listed once more,
/// and nothing travels because of that.
#[test]
fn a_journal_without_filters_is_read_again_without_transfers() {
    let (server, root) = synced(&["a", "docs/b", "docs/sub/c"], PLAIN);
    let root = root.path();
    let before = rows(root);
    let db = journal(root);
    db.set_meta("filters", "").unwrap();
    drop(db);

    let s = sync(&server, root, PLAIN);
    assert_nothing_deleted(&server, &s, "upgraded");
    assert_eq!((s.downloaded, s.uploaded, s.conflicts), (0, 0, 0));
    assert_eq!(rows(root), before);
    sync(&server, root, PLAIN);
    assert_eq!(server.take_log(), ["PROPFIND "]);
}

/// "Keep the newest" still decides the first run of a folder.
#[test]
fn a_first_run_follows_the_conflict_policy() {
    let server = Server::start();
    server.write("a", "theirs");
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "a", "newer, from here");
    let mut cfg = config(&server, root.path(), PLAIN);
    cfg.conflict_policy = ConflictPolicy::KeepNewest;
    let s = run(cfg);
    assert_eq!((s.conflicts, s.errors), (0, 0));
    assert_eq!(server.read("a").as_deref(), Some("newer, from here"));
}

/// A preview writes nothing, so the next run still has to look.
#[test]
fn a_dry_run_does_not_take_note_of_the_filters() {
    let (server, root) = synced(&["a", ".notes"], PLAIN);
    let root = root.path();
    let mut cfg = config(&server, root, HIDDEN);
    cfg.dry_run = true;
    run(cfg);
    assert_eq!(sync(&server, root, HIDDEN).downloaded, 1);
}

/// The pattern names the folder, not the files in it. With the listing taken
/// from the journal they looked deleted here, and were deleted on the server.
#[test]
fn a_pattern_for_a_folder_keeps_its_files_on_the_server() {
    for changed_elsewhere in [false, true] {
        let (server, root) = synced(&["build/x", "docs/build/y", "other/o"], PLAIN);
        let root = root.path();
        if changed_elsewhere {
            server.write("other/o", "changed there");
        }
        let s = sync(&server, root, (false, &["build"]));
        let log = server.take_log();
        assert!(!log.iter().any(|l| l.starts_with("DELETE")), "{log:?}");
        assert_eq!(s.deleted_remote, 0);
        assert!(server.exists("build/x") && server.exists("docs/build/y"));
        assert_eq!(read(root, "build/x").as_deref(), Some("synced"));
    }
}

/// An earlier run could journal the state folder itself. Those rows go, and
/// nothing is deleted because of them.
#[test]
fn old_rows_of_the_state_folder_are_forgotten() {
    let (server, root) = synced(&["a"], HIDDEN);
    let root = root.path();
    server.mkdir(".nextsync");
    server.write(".nextsync/state.db", "sent by mistake");
    let db = journal(root);
    let mut row = db.load_all().unwrap().remove(0);
    for (path, is_dir) in [(".nextsync", true), (".nextsync/state.db", false)] {
        row.path = path.to_string();
        row.is_dir = is_dir;
        db.upsert(&row).unwrap();
    }
    drop(db);
    let s = sync(&server, root, HIDDEN);
    assert_nothing_deleted(&server, &s, "state folder");
    assert_eq!(rows(root), ["a"]);
    assert!(server.exists(".nextsync/state.db"));
}

/// Cuts a run short after some events.
struct StopAfter(CancelToken, std::sync::atomic::AtomicI64);

impl native_engine::ProgressSink for StopAfter {
    fn event(&self, _: native_engine::Progress) {
        if self.1.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            self.0.cancel();
        }
    }
}

/// Any order of filters, edits on both sides, failures and runs cut short.
/// Files are only deleted here by hand, and only while they are out of scope,
/// so the engine must never delete anything nor lose a version.
#[test]
fn no_sequence_of_filters_ever_deletes_anything() {
    const FILES: [&str; 9] = [
        "keep",
        ".h",
        ".d/x",
        "build/x",
        "build/sub/y",
        "docs/build/z",
        "docs/c.tmp",
        "docs/.e",
        "docs/a1",
    ];
    const FILTERS: [Filters; 7] = [
        HIDDEN,
        PLAIN,
        (true, &["build"]),
        (true, &["*.tmp", "a[0-9]"]),
        (false, &["doc*"]),
        (true, &["sub"]),
        (false, &["build", "*.tmp"]),
    ];
    let seeds = std::env::var("NXS_FILTER_SEEDS").ok();
    let seeds: u64 = seeds.and_then(|n| n.parse().ok()).unwrap_or(8);
    let first: u64 = std::env::var("NXS_FILTER_FIRST").map_or(1, |n| n.parse().unwrap());
    for seed in first..=seeds {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut pick = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 20) as usize % n
        };
        let (server, root) = synced(&FILES, FILTERS[pick(7)]);
        let root = root.path();
        let mut steps = Vec::new();
        // What each side has ever had. Only a version the other side has had
        // may be replaced.
        let mut here = contents(root);
        let mut there = here.clone();
        for step in 0..12 {
            let filters = FILTERS[pick(7)];
            let mut cfg = config(&server, root, filters);
            if pick(2) == 0 {
                cfg.conflict_policy = ConflictPolicy::KeepNewest;
            }
            let cancel = CancelToken::new();
            let limit = if pick(3) == 0 { pick(14) as i64 } else { -1 };
            let stop = StopAfter(cancel.clone(), std::sync::atomic::AtomicI64::new(limit));
            let failing = [
                ("PROPFIND", "docs"),
                ("PROPFIND", "build"),
                ("GET", "docs/.e"),
            ];
            if pick(3) == 0 {
                let (method, path) = failing[pick(3)];
                server.fail(method, path, 500, 1);
            }
            let held = contents(root);
            let held_there: BTreeSet<String> =
                FILES.iter().filter_map(|f| server.read(f)).collect();
            here.extend(held.iter().cloned());
            there.extend(held_there.iter().cloned());
            let ended = Engine::new(cfg.clone()).run(&stop, &cancel);
            steps.push(format!(
                "{filters:?} stop {limit} -> {:?}",
                ended.map(|s| s.exit)
            ));
            let log = server.take_log();
            assert!(
                !log.iter().any(|l| l.starts_with("DELETE")),
                "seed {seed}: {steps:#?} {log:?}"
            );
            for file in FILES {
                assert!(server.exists(file), "seed {seed}: {file} {steps:#?}");
            }

            let now = contents(root);
            let now_there: BTreeSet<String> = FILES.iter().filter_map(|f| server.read(f)).collect();
            for text in &held {
                let kept = now.contains(text) || now_there.contains(text) || there.contains(text);
                assert!(kept, "seed {seed}: lost here {text:?} {steps:#?}");
            }
            for text in &held_there {
                let kept = now.contains(text) || now_there.contains(text) || here.contains(text);
                assert!(kept, "seed {seed}: lost there {text:?} {steps:#?}");
            }

            let file = FILES[pick(9)];
            let out = native_engine::local::ignored(file, false, &cfg);
            let text = format!("version {step} of {seed}{}", ".".repeat(20 * (step + 1)));
            match pick(6) {
                0 if out => {
                    let _ = std::fs::remove_file(root.join(file));
                    steps.push(format!("rm {file}"));
                }
                1 if out => {
                    write_local(root, file, &text);
                    steps.push(format!("edit {file} here"));
                }
                2 => {
                    server.write(file, &text);
                    steps.push(format!("edit {file} there"));
                }
                // The same size and date on both sides.
                3 | 4 if out => {
                    let equal = pick(3) == 0;
                    let other = if equal {
                        text.clone()
                    } else {
                        text.replace('v', "V")
                    };
                    write_same_date(root, file, &text);
                    server.write(file, &other);
                    steps.push(format!("edit {file} on both sides, equal {equal}"));
                }
                _ => {}
            }
        }
        // Failures not used yet may take some runs.
        for _ in 0..12 {
            sync(&server, root, HIDDEN);
        }
        let log = server.take_log();
        assert!(!log.iter().any(|l| l.starts_with("DELETE")), "{log:?}");
        let s = sync(&server, root, HIDDEN);
        assert_nothing_deleted(&server, &s, &format!("seed {seed}: {steps:#?}"));
        let quiet = (s.uploaded, s.downloaded, s.conflicts);
        assert_eq!(quiet, (0, 0, 0), "seed {seed}: {steps:#?} {:?}", tree(root));
        for file in FILES {
            assert_eq!(read(root, file), server.read(file), "seed {seed} {file}");
        }
    }
}

/// The rows go before the server is asked. If that run is cut short and the
/// filters are put back, the ETags must not pass for a listing without them.
#[test]
fn filters_put_back_after_a_run_cut_short_lose_nothing() {
    let (server, root) = synced(&["a", "docs/.h", "docs/.i"], HIDDEN);
    let root = root.path();
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    server.on("PROPFIND", "docs", move || stop.cancel());
    let cut = Engine::new(config(&server, root, PLAIN)).run(&NullSink, &cancel);
    assert!(cut.is_err());
    std::fs::remove_file(root.join("docs/.h")).unwrap();

    let s = sync(&server, root, HIDDEN);
    assert_nothing_deleted(&server, &s, "put back");
    assert_eq!((s.uploaded, s.conflicts), (0, 0));
    assert_eq!(read(root, "docs/.h").as_deref(), Some("synced"));
}

/// A folder deleted by the user takes along only what is in scope.
#[test]
fn deleting_a_folder_spares_what_was_excluded_in_it() {
    let narrow: Filters = (false, &["*.tmp", "build"]);
    let spared = ["docs/c.tmp", "docs/build/x", "docs/.h"];
    let files = ["keep", "docs/a", "docs/c.tmp", "docs/build/x", "docs/.h"];
    for settled in [false, true] {
        for here in [false, true] {
            let what = format!("settled {settled}, deleted here {here}");
            let (server, root) = synced(&files, HIDDEN);
            let root = root.path();
            if settled {
                sync(&server, root, narrow);
            }
            if here {
                std::fs::remove_dir_all(root.join("docs")).unwrap();
            } else {
                server.remove("docs");
            }
            for _ in 0..3 {
                sync(&server, root, narrow);
            }
            for rel in spared {
                let kept = if here {
                    server.read(rel)
                } else {
                    read(root, rel)
                };
                assert_eq!(kept.as_deref(), Some("synced"), "{what}: {rel}");
            }
        }
    }
}

/// A journal of an earlier version without any row, because all there was
/// was hidden, is not one of a first run.
#[test]
fn an_old_journal_without_rows_is_not_a_first_run() {
    let (server, root) = synced(&[".h"], PLAIN);
    let root = root.path();
    assert_eq!(rows(root), [""; 0]);
    journal(root).remove_meta("filters").unwrap();
    write_local(root, ".h", "newer, from here");
    let mut cfg = config(&server, root, HIDDEN);
    cfg.conflict_policy = ConflictPolicy::KeepNewest;
    assert_eq!(run(cfg).conflicts, 1);
    assert_eq!(server.read(".h").as_deref(), Some("synced"));
    assert_eq!(copies(root).len(), 1);
}

/// Once everything has met, the conflict policy decides again.
#[test]
fn the_conflict_policy_is_back_after_the_change() {
    let (server, root) = synced(&["a", ".h"], PLAIN);
    let root = root.path();
    sync(&server, root, HIDDEN);
    server.write("new", "theirs");
    write_local(root, "new", "newer, from here");
    let mut cfg = config(&server, root, HIDDEN);
    cfg.conflict_policy = ConflictPolicy::KeepNewest;
    assert_eq!(run(cfg).conflicts, 0);
    assert_eq!(server.read("new").as_deref(), Some("newer, from here"));
}

/// Equal size and date say nothing about the content. Taken for equal, the
/// next edit here would replace the version of the server without a copy.
#[test]
fn different_files_of_equal_size_and_date_are_both_kept() {
    let hidden: (Filters, Filters, &str) = (PLAIN, HIDDEN, "docs/.vars");
    let pattern: (Filters, Filters, &str) = ((false, &["*.cfg"]), PLAIN, "docs/a.cfg");
    for (before, after, rel) in [hidden, pattern] {
        for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::KeepNewest] {
            let what = format!("{rel} {policy:?}");
            let (server, root) = synced(&["a", "docs/b"], before);
            let root = root.path();
            server.write(rel, "made=server");
            write_same_date(root, rel, "made=laptop");
            sync(&server, root, before);

            let run = || {
                let mut cfg = config(&server, root, after);
                cfg.conflict_policy = policy;
                run(cfg)
            };
            let s = run();
            assert_eq!((s.conflicts, s.errors), (1, 0), "{what}");
            assert_eq!(read(root, rel).as_deref(), Some("made=server"), "{what}");
            assert_eq!(server.read(rel).as_deref(), Some("made=server"), "{what}");
            let copies = copies(root);
            assert_eq!(copies.len(), 1, "{what}: {copies:?}");

            write_local(root, rel, "edited afterwards");
            run();
            run();
            assert_eq!(server.read(rel).as_deref(), Some("edited afterwards"));
            let copy = server.read(&copies[0]);
            assert_eq!(copy.as_deref(), Some("made=laptop"), "{what}");
        }
    }
}

/// Only what differs gets a copy. To find out, each of them is downloaded once.
#[test]
fn equal_files_get_no_copy_when_they_come_into_scope() {
    for same_date in [false, true] {
        let what = format!("same date {same_date}");
        let (server, root) = synced(&["a", "docs/b"], PLAIN);
        let root = root.path();
        let write_here = if same_date {
            write_same_date
        } else {
            write_local
        };
        for n in 0..50 {
            server.write(&format!("docs/.same{n}"), "equal content");
            write_here(root, &format!("docs/.same{n}"), "equal content");
        }
        server.write("docs/.other", "made=server");
        write_here(root, "docs/.other", "made=laptop");
        server.take_log();

        let s = sync(&server, root, HIDDEN);
        let log = server.take_log();
        let downloads = log.iter().filter(|l| l.starts_with("GET")).count();
        assert_eq!((s.conflicts, s.errors, s.uploaded), (1, 0, 0), "{what}");
        assert_eq!(downloads, 51, "{what}");
        let copies = copies(root);
        assert_eq!(copies.len(), 1, "{what}: {copies:?}");
        assert_eq!(read(root, &copies[0]).as_deref(), Some("made=laptop"));

        sync(&server, root, HIDDEN);
        let s = sync(&server, root, HIDDEN);
        assert_eq!((s.conflicts, s.uploaded, s.downloaded), (0, 0, 0), "{what}");
        assert_eq!(server.take_log().last().unwrap(), "PROPFIND ");
    }
}

/// A file that could not be compared stays where it was, without a copy, and
/// is compared by the next run.
#[test]
fn a_failed_comparison_leaves_the_file_in_place() {
    for local in ["synced", "Synced"] {
        let (server, root) = synced(&["a", "docs/.h"], PLAIN);
        let root = root.path();
        write_same_date(root, "docs/.h", local);
        server.fail("GET", "docs/.h", 500, 1);
        assert_eq!(sync(&server, root, HIDDEN).errors, 1);
        assert_eq!(read(root, "docs/.h").as_deref(), Some(local));
        assert_eq!(copies(root), [""; 0]);

        let s = sync(&server, root, HIDDEN);
        let differ = (local != "synced") as usize;
        assert_eq!((s.errors, s.conflicts as usize), (0, differ));
        assert_eq!(copies(root).len(), differ);
        assert_eq!(server.read("docs/.h").as_deref(), Some("synced"));
    }
}

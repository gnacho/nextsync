//! Local filesystem scan.

use crate::unsynced_local::{can_travel, key, shown, Trace, Unsynced};
use crate::{EngineConfig, Error, Result};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub inode: u64,
}

/// What is in the synchronized folder.
pub(crate) struct Scan {
    pub entries: Vec<LocalEntry>,
    /// What is there too, under a name that cannot travel (#451).
    pub unsynced: Vec<Unsynced>,
    /// The folders in `entries` that are mount points (#506).
    pub mounts: BTreeSet<String>,
    /// The version markers of partial downloads, which `entries` leaves out.
    pub markers: Vec<String>,
}

pub fn scan_local(root: &Path, cfg: &EngineConfig) -> Result<Vec<LocalEntry>> {
    scan_all(root, cfg).map(|found| found.entries)
}

pub(crate) fn scan_all(root: &Path, cfg: &EngineConfig) -> Result<Scan> {
    #[cfg(test)]
    if let Some(change) = tests::DURING_THE_SCAN.take() {
        return scan(root, cfg, change);
    }
    scan(root, cfg, |_| {})
}

/// The scan behind [`scan_all`]. `seen` gets each entry as soon as it is
/// noted, so that the tests can change the tree at that very moment.
///
/// Whatever the scan leaves out looks like a deletion and would be deleted
/// from the server. So there is no depth limit (#387), and a folder that is
/// moved while it is being read is an error instead of an empty folder.
/// Symlinks are not followed, so the walk always ends.
fn scan(root: &Path, cfg: &EngineConfig, mut seen: impl FnMut(&str)) -> Result<Scan> {
    let db_path = cfg.db_path();
    let mut out = Vec::new();
    let mut unsynced: Vec<Unsynced> = Vec::new();
    let mut mounts = BTreeSet::new();
    let mut markers = Vec::new();
    let top = match std::fs::metadata(root) {
        Ok(meta) => identity(&meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Scan {
                entries: out,
                unsynced,
                mounts,
                markers,
            })
        }
        Err(e) => return Err(Error::Io(e)),
    };
    let names = names_in(std::fs::read_dir(root)?)?;
    // The folders from the root to the current one, with the names still to
    // visit. They hold no open directory, however deep the tree is. The last
    // part is true below a folder that is the last one in `unsynced`.
    let mut open = vec![(root.to_path_buf(), names, false)];
    while let Some((dir, names, left_out)) = open.last_mut() {
        let mut left_out = *left_out;
        let Some(name) = names.next() else {
            open.pop();
            continue;
        };
        let path = dir.join(&name);
        let travels = can_travel(&name);
        let name = name.to_string_lossy().to_string();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let below_root = path
            .strip_prefix(root)
            .map_err(|_| Error::Config("path outside root".into()))?;
        let rel = below_root.to_string_lossy().to_string();
        if rel.is_empty() {
            continue;
        }
        if path == db_path {
            continue;
        }
        let is_dir = meta.is_dir();
        if travels && meta.is_file() && name.ends_with(".part.etag") {
            markers.push(rel.clone());
        }
        if excluded(&rel, &name, is_dir, cfg) {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let size = if is_dir { 0 } else { meta.len() };
        let inode = inode_of(&meta);
        if !left_out && !travels {
            left_out = true;
            unsynced.push(Unsynced {
                shown: shown(below_root),
                traces: Vec::new(),
            });
        }
        match unsynced.last_mut() {
            Some(top) if left_out => top.traces.push(Trace {
                key: key(below_root),
                is_dir,
                inode,
                size,
                mtime,
            }),
            _ => out.push(LocalEntry {
                rel: rel.clone(),
                is_dir,
                size,
                mtime,
                inode,
            }),
        }
        seen(&rel);
        if is_dir {
            if !left_out && is_mount_point(&path, &rel)? {
                mounts.insert(rel.clone());
            }
            let names = names_in(std::fs::read_dir(&path)?)?;
            // Another folder may have taken the name since it was noted.
            if identity(&std::fs::symlink_metadata(&path)?) != identity(&meta) {
                return Err(replaced(&rel));
            }
            open.push((path, names, left_out));
        }
    }
    // Nor may the root change, as when a disk is mounted on it or removed.
    if identity(&std::fs::metadata(root)?) != top {
        return Err(replaced("the local folder"));
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    unsynced.sort_by(|a, b| a.shown.cmp(&b.shown));
    Ok(Scan {
        entries: out,
        unsynced,
        mounts,
        markers,
    })
}

fn is_mount_point(path: &Path, _rel: &str) -> std::io::Result<bool> {
    #[cfg(test)]
    if let Some(mounted) = MOUNTED.with_borrow(|all| all.as_ref().map(|all| all.contains(_rel))) {
        return Ok(mounted);
    }
    crate::mounts::is_mount_point(path)
}

#[cfg(test)]
thread_local! {
    /// The mount points the scans of this thread find, instead of the real ones.
    pub(crate) static MOUNTED: std::cell::RefCell<Option<BTreeSet<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// What tells a folder from another one that takes its name.
fn identity(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn replaced(what: &str) -> Error {
    Error::Io(std::io::Error::other(format!(
        "{what} was replaced during the scan"
    )))
}

fn names_in(dir: std::fs::ReadDir) -> std::io::Result<std::vec::IntoIter<OsString>> {
    let names: std::io::Result<Vec<_>> = dir.map(|entry| Ok(entry?.file_name())).collect();
    Ok(names?.into_iter())
}

#[cfg(unix)]
fn inode_of(meta: &std::fs::Metadata) -> u64 {
    meta.ino()
}

#[cfg(not(unix))]
fn inode_of(_meta: &std::fs::Metadata) -> u64 {
    0
}

/// Whether `rel` is the state folder of a synchronized folder, or something in
/// it. Any depth counts: a folder configured inside this one has its own
/// journal, which must never travel with the files (issue #428).
pub(crate) fn in_state_folder(rel: &str) -> bool {
    rel.split('/').any(|segment| segment == ".nextsync")
}

/// Whether a relative path is outside the sync scope. Shared by the local scan
/// and the remote listing so both sides agree on what the engine ignores: an
/// entry missing from one side because it is ignored must never look like a
/// deletion (#271).
pub fn ignored(rel: &str, is_dir: bool, cfg: &EngineConfig) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    excluded(rel, name, is_dir, cfg)
}

fn excluded(rel: &str, name: &str, is_dir: bool, cfg: &EngineConfig) -> bool {
    if in_state_folder(rel) {
        return true;
    }
    // The engine's own download artefacts must never pass for user files
    // (issue #272): a part file, its range bookkeeping and its version marker.
    if !is_dir
        && (name.ends_with(".part")
            || name.ends_with(".part.ranges")
            || name.ends_with(".part.etag"))
    {
        return true;
    }
    // Check every segment, not just the leaf: when a hidden directory is out
    // of scope its children are too, and the remote listing still returns them.
    if !cfg.sync_hidden_files
        && rel
            .split('/')
            .any(|segment| segment.starts_with('.') && segment != ".")
    {
        return true;
    }
    cfg.exclude_patterns.iter().any(|p| {
        matches_pattern(p, rel)
            || matches_pattern(p, name)
            || (is_dir && matches_pattern(p, &format!("{rel}/")))
    })
}

/// Minimal glob: `*` (any run), `?` (one char). Everything else literal.
pub fn matches_pattern(pattern: &str, value: &str) -> bool {
    fn go(p: &[u8], v: &[u8]) -> bool {
        match p.first() {
            None => v.is_empty(),
            Some(b'*') => {
                let rest = &p[1..];
                if go(rest, v) {
                    return true;
                }
                let mut i = 0;
                while i < v.len() {
                    if go(rest, &v[i + 1..]) {
                        return true;
                    }
                    i += 1;
                }
                false
            }
            Some(b'?') => !v.is_empty() && go(&p[1..], &v[1..]),
            Some(c) => !v.is_empty() && v[0] == *c && go(&p[1..], &v[1..]),
        }
    }
    go(pattern.as_bytes(), value.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Provider;

    fn cfg(root: &Path) -> EngineConfig {
        EngineConfig::new(Provider::Nextcloud, "http://x", "u", "p", root, "")
    }

    type Change = Box<dyn FnMut(&str)>;

    thread_local! {
        /// What the next scan of a whole run does as it notes each entry.
        pub(super) static DURING_THE_SCAN: std::cell::Cell<Option<Change>> =
            const { std::cell::Cell::new(None) };
    }

    fn touch(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn scans_and_skips_excluded_and_hidden() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("keep.txt"), "x");
        touch(&dir.path().join(".hidden"), "x");
        touch(&dir.path().join("node_modules/a.js"), "x");
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let mut c = cfg(dir.path());
        c.exclude_patterns = vec!["node_modules".into()];
        let found = scan_local(dir.path(), &c).unwrap();
        let names: Vec<_> = found.iter().map(|e| e.rel.clone()).collect();
        assert!(names.contains(&"keep.txt".to_string()));
        assert!(names.contains(&"sub".to_string()));
        assert!(!names.iter().any(|n| n.contains("hidden")));
        assert!(!names.iter().any(|n| n.contains("node_modules")));
    }

    #[test]
    fn sync_hidden_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join(".hidden"), "x");
        let mut c = cfg(dir.path());
        c.sync_hidden_files = true;
        let found = scan_local(dir.path(), &c).unwrap();
        assert!(found.iter().any(|e| e.rel == ".hidden"));
    }

    #[test]
    fn does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("a.txt"), "x");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();
        let found = scan_local(dir.path(), &cfg(dir.path())).unwrap();
        assert!(!found.iter().any(|e| e.rel == "loop"));
    }

    /// Folders `a` and `b` with two files each, `victim` moved out of the root
    /// when the scan notes `moment` and, with `replace`, an empty one in its
    /// place. Returns the scan and the inode `victim` had.
    fn scan_moving(
        root: &Path,
        victim: &str,
        moment: &str,
        replace: bool,
    ) -> (Result<Vec<LocalEntry>>, u64) {
        for rel in ["a/1", "a/2", "b/1", "b/2"] {
            touch(&root.join(rel), "x");
        }
        let elsewhere = tempfile::tempdir().unwrap();
        let from = root.join(victim);
        let inode = std::fs::metadata(&from).unwrap().ino();
        let found = scan(root, &cfg(root), |rel| {
            if rel == moment {
                std::fs::rename(&from, elsewhere.path().join("moved")).unwrap();
                if replace {
                    std::fs::create_dir(&from).unwrap();
                }
            }
        });
        (found.map(|found| found.entries), inode)
    }

    /// The folder would look empty, and its files deleted.
    #[test]
    fn a_folder_moved_before_it_is_read_fails_the_scan() {
        for victim in ["a", "b"] {
            for replace in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (found, _) = scan_moving(dir.path(), victim, victim, replace);
                assert!(matches!(found, Err(Error::Io(_))), "{victim} {replace}");
                // Nothing of that failure stays for the next run.
                let again = scan_local(dir.path(), &cfg(dir.path())).unwrap();
                assert_eq!(again.iter().any(|e| e.rel == victim), replace);
            }
        }
    }

    /// Whenever a folder is moved, the scan has all of its files or fails.
    #[test]
    fn a_folder_is_never_listed_without_its_files() {
        for victim in ["a", "b"] {
            for moment in ["a", "a/1", "a/2", "b", "b/1", "b/2"] {
                for replace in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let (found, inode) = scan_moving(dir.path(), victim, moment, replace);
                    let Ok(found) = found else { continue };
                    if found.iter().any(|e| e.rel == victim && e.inode == inode) {
                        let inside = format!("{victim}/");
                        let files = found.iter().filter(|e| e.rel.starts_with(&inside));
                        assert_eq!(files.count(), 2, "{victim} {moment} {replace}");
                    }
                }
            }
        }
    }

    /// The roots of two file systems have the same inode.
    #[test]
    fn a_folder_of_another_disk_is_another_folder() {
        let [a, b] = ["/proc", "/sys"].map(|dir| std::fs::metadata(dir).unwrap());
        assert_eq!(a.ino(), b.ino());
        assert_ne!(identity(&a), identity(&b));
    }

    /// Syncs a folder where a file got a name that cannot travel and another one
    /// was deleted, while `change` puts something else in the place of the
    /// folder that holds that name, or has it itself. `undo` takes it away.
    fn change_around_a_bad_name(change: fn(&Path, &Path), undo: fn(&Path, &Path)) {
        for folder_too in [false, true] {
            let server = crate::support::Server::start();
            server.mkdir("docs");
            for file in ["docs/a.txt", "docs/b.txt", "gone.txt", "keep.txt"] {
                server.write(file, file);
            }
            let (dir, away) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (root, away) = (dir.path().to_path_buf(), away.path().join("docs"));
            let mut c = cfg(&root);
            (c.base_url, c.max_retries) = (server.url.clone(), 0);
            let run = || crate::Engine::new(c.clone()).run(&crate::NullSink, &Default::default());
            let remembered = || {
                let db = crate::StateDb::open(&c.db_path()).unwrap();
                db.held_by_local_name().unwrap().text().unwrap()
            };
            let deletions = || {
                let mut log = server.take_log();
                log.retain(|line| line.starts_with("DELETE"));
                log
            };
            run().unwrap();
            let before = remembered();
            std::fs::remove_file(root.join("gone.txt")).unwrap();
            let mut docs = root.join("docs");
            std::fs::rename(docs.join("a.txt"), docs.join("a\\o")).unwrap();
            if folder_too {
                docs = root.join("do\\cs");
                std::fs::rename(root.join("docs"), &docs).unwrap();
            }

            let (place, moved) = (docs.clone(), away.clone());
            let name = docs.file_name().unwrap().to_str().unwrap().to_string();
            DURING_THE_SCAN.set(Some(Box::new(move |rel| {
                if rel == name {
                    change(&place, &moved);
                }
            })));
            let error = run().unwrap_err().to_string();
            assert!(error.contains("was replaced during the scan"), "{error}");
            assert_eq!(deletions(), [""; 0]);
            assert_eq!(remembered(), before);

            undo(&docs, &away);
            run().unwrap();
            assert_eq!(deletions(), ["DELETE gone.txt"]);
            assert!(server.exists("docs/a.txt") && server.exists("docs/b.txt"));
            assert!(remembered().contains("docs/a.txt"));
        }
    }

    #[test]
    fn a_folder_replaced_around_a_bad_name_deletes_and_remembers_nothing() {
        change_around_a_bad_name(
            |docs, away| {
                std::fs::rename(docs, away).unwrap();
                std::fs::create_dir(docs).unwrap();
            },
            |docs, away| {
                std::fs::remove_dir(docs).unwrap();
                std::fs::rename(away, docs).unwrap();
            },
        );
    }

    #[test]
    fn a_root_that_changes_fails_the_scan() {
        for replace in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            touch(&root.join("f"), "x");
            let found = scan(&root, &cfg(&root), |_| {
                std::fs::rename(&root, dir.path().join("moved")).unwrap();
                if replace {
                    std::fs::create_dir(&root).unwrap();
                }
            })
            .map(|found| found.entries);
            assert!(matches!(found, Err(Error::Io(_))), "{replace}: {found:?}");
        }
    }

    #[test]
    fn a_missing_root_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gone");
        assert!(scan_local(&root, &cfg(&root)).unwrap().is_empty());
    }

    #[test]
    fn glob() {
        assert!(matches_pattern("*.tmp", "a.tmp"));
        assert!(matches_pattern("build*", "build-x"));
        assert!(!matches_pattern("*.tmp", "a.txt"));
        assert!(matches_pattern("a?c", "abc"));
    }

    #[test]
    fn engine_temp_files_are_never_synced() {
        let config = cfg(Path::new("/tmp/nothing"));
        for name in [
            "foto.jpg.part",
            "foto.jpg.part.ranges",
            "foto.jpg.part.etag",
            "a/b/video.mp4.part",
        ] {
            assert!(ignored(name, false, &config), "{name} must be ignored");
        }
        assert!(!ignored("foto.jpg", false, &config));
        assert!(!ignored("part", false, &config));
    }

    #[test]
    fn ignored_hidden_entries_and_their_children() {
        let mut config = cfg(Path::new("/tmp/nothing"));
        config.sync_hidden_files = false;
        assert!(ignored(".comments/x.xml", false, &config));
        assert!(ignored(".nextsync/state.db", false, &config));
        assert!(ignored(".mediaartlocal", true, &config));
        assert!(!ignored("Documents/notes.md", false, &config));
        assert!(!ignored(
            "a/.hidden/b.txt",
            false,
            &EngineConfig {
                sync_hidden_files: true,
                ..config.clone()
            }
        ));
    }

    #[test]
    fn state_folders_are_ignored_at_any_depth() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("sub/.nextsync/state.db"), "x");
        touch(&dir.path().join("sub/.nextsync.txt"), "x");
        let mut config = cfg(dir.path());
        config.sync_hidden_files = true;

        assert!(ignored("sub/.nextsync", true, &config));
        assert!(ignored("a/b/.nextsync/state.db-wal", false, &config));
        assert!(!ignored("sub/.nextsync.txt", false, &config));
        let found = scan_local(dir.path(), &config).unwrap();
        let names: Vec<_> = found.iter().map(|e| e.rel.as_str()).collect();
        assert_eq!(names, ["sub", "sub/.nextsync.txt"]);
    }

    #[test]
    fn ignored_entries_follow_exclude_patterns() {
        let mut config = cfg(Path::new("/tmp/nothing"));
        config.exclude_patterns = vec!["*.tmp".to_string(), "build".to_string()];
        assert!(ignored("a/b.tmp", false, &config));
        assert!(ignored("build", true, &config));
        assert!(!ignored("a/b.txt", false, &config));
    }
}

//! Folders below the synchronized one that are mount points (#506).
//!
//! A file system mounted on a folder hides what it held, and one that is
//! removed takes its files along. Neither is a deletion. So the journal keeps
//! which folders were mount points, and a folder where that changed is left
//! alone, in both directions, while files would be lost.
//!
//! Only whether there is a mount is kept. Device numbers and mount ids are
//! given out when mounting, so they change with every start of the system.

use crate::db::{DbEntry, StateDb};
use crate::http::RemoteEntry;
use crate::local::LocalEntry;
use crate::reconcile::same_mtime;
use crate::unsynced::within;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// `meta` key for [`Mounts`].
pub(crate) const MOUNTS: &str = "mounts";

/// Whether a file system is mounted on this folder. A subvolume that is only a
/// folder of its disk is not a mount. Before Linux 5.8 the answer is always no,
/// and then nothing is ever seen to change.
pub fn is_mount_point(path: &Path) -> std::io::Result<bool> {
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut found = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: `name` ends in a zero byte and `found` has room for the answer.
    let failed = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            name.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            0,
            found.as_mut_ptr(),
        )
    } != 0;
    if failed {
        let error = std::io::Error::last_os_error();
        // Missing from the kernel, or kept away by a sandbox.
        return match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EPERM) => Ok(false),
            _ => Err(error),
        };
    }
    // SAFETY: all zeros is a valid value, and the call filled it in.
    let found = unsafe { found.assume_init() };
    Ok(found.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0)
}

/// Whether the file or folder found at the path of `row` can be what was
/// synchronized there, or a later version. An older file cannot: it is one that
/// the mount hid.
pub fn still_here(row: &DbEntry, is_dir: bool, mtime: i64) -> bool {
    row.is_dir == is_dir && (is_dir || mtime >= row.mtime || same_mtime(mtime, Some(row.mtime)))
}

/// Whether `path` is one of `folders` or below one.
pub fn covers(folders: &[String], path: &str) -> bool {
    folders
        .iter()
        .any(|folder| folder == path || within(path, folder))
}

/// The mount points of a synchronized folder when it was last in order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mounts {
    folders: BTreeSet<String>,
    /// The folders left alone that the user was told about.
    told: BTreeSet<String>,
}

impl Mounts {
    /// `None` when the journal does not say, as one of an earlier version. Then
    /// there is nothing to compare with.
    pub(crate) fn stored(db: &StateDb) -> Result<Option<Self>> {
        let stored = db.get_meta(MOUNTS)?;
        Ok(stored.and_then(|text| serde_json::from_str(&text).ok()))
    }

    pub(crate) fn store(&self, db: &StateDb) -> Result<()> {
        let text = serde_json::to_string(self).map_err(|e| Error::Journal(e.to_string()))?;
        if db.get_meta(MOUNTS)?.as_ref() != Some(&text) {
            db.set_meta(MOUNTS, &text)?;
        }
        Ok(())
    }

    /// What a run starts from. Without anything stored that is what it found,
    /// because there is nothing to compare it with. A folder that is not
    /// synchronized any more is forgotten.
    pub(crate) fn for_run(
        db: &StateDb,
        now: &BTreeSet<String>,
        ignored: impl Fn(&str) -> bool,
    ) -> Result<Self> {
        let mut mounts = Self::stored(db)?.unwrap_or_else(|| Self {
            folders: now.clone(),
            ..Self::default()
        });
        mounts.folders.retain(|folder| !ignored(folder));
        Ok(mounts)
    }

    pub fn folders(&self) -> &BTreeSet<String> {
        &self.folders
    }

    /// The folders to leave alone now that the mount points are `now`: those
    /// that started or stopped being one and have a row in `journal` below them
    /// that is not `safe`.
    pub fn changed<'a>(
        &self,
        now: &BTreeSet<String>,
        journal: &'a [DbEntry],
        safe: impl Fn(&'a DbEntry) -> bool,
    ) -> Vec<String> {
        let mut changed: Vec<String> = Vec::new();
        // Sorted, so a folder comes before those in it.
        for folder in self.folders.symmetric_difference(now) {
            if !covers(&changed, folder)
                && journal
                    .iter()
                    .any(|row| within(&row.path, folder) && !safe(row))
            {
                changed.push(folder.clone());
            }
        }
        changed
    }

    /// [`Self::changed`] for a run. A file is safe while it is here, also under
    /// another name, and when the server does not have it any more, because
    /// then there is nothing to lose.
    pub(crate) fn changed_in_run(
        &self,
        now: &BTreeSet<String>,
        local: &[LocalEntry],
        remote: &[RemoteEntry],
        complete: bool,
        journal: &[DbEntry],
    ) -> Vec<String> {
        if self.folders == *now {
            return Vec::new();
        }
        let here: BTreeMap<&str, &LocalEntry> = local.iter().map(|l| (l.rel.as_str(), l)).collect();
        let on_server: HashSet<&str> = remote.iter().map(|r| r.path.as_str()).collect();
        let version = |is_dir: bool, inode, size, mtime| {
            let (size, mtime) = if is_dir { (0, 0) } else { (size, mtime) };
            (is_dir, inode, size, mtime)
        };
        let versions: HashSet<_> = local
            .iter()
            .map(|l| version(l.is_dir, l.inode, l.size, l.mtime))
            .collect();
        self.changed(now, journal, |row| {
            (complete && !on_server.contains(row.path.as_str()))
                || here
                    .get(row.path.as_str())
                    .is_some_and(|l| still_here(row, l.is_dir, l.mtime))
                || (row.inode != 0
                    && versions.contains(&version(row.is_dir, row.inode, row.size, row.mtime)))
        })
    }

    /// Remember `now`, except in the folders left alone: they go on as soon as
    /// they are what they were.
    pub(crate) fn update(&mut self, now: &BTreeSet<String>, left_alone: &[String]) {
        self.folders.retain(|folder| covers(left_alone, folder));
        let settled = now.iter().filter(|folder| !covers(left_alone, folder));
        self.folders.extend(settled.cloned());
        self.told.retain(|folder| left_alone.contains(folder));
    }

    /// Those the user has not been told about.
    pub(crate) fn tell(&mut self, left_alone: &[String]) -> Vec<String> {
        let news = left_alone.iter().filter(|f| !self.told.contains(*f));
        let news: Vec<String> = news.cloned().collect();
        self.told.extend(news.iter().cloned());
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::MOUNTED;
    use crate::support::Server;
    use crate::{Engine, EngineConfig, NullSink, Provider, SyncSummary};
    use std::path::PathBuf;

    /// A synchronized folder whose mounts are simulated: what a mount hides or
    /// takes along is moved out of the folder.
    struct Case {
        server: Server,
        dir: tempfile::TempDir,
    }

    impl Case {
        /// Synchronized with `files`, each of which holds its own name.
        fn synced(files: &[&str], mounted: &[&str]) -> Self {
            let server = Server::start();
            for file in files {
                for (end, _) in file.match_indices('/') {
                    if !server.exists(&file[..end]) {
                        server.mkdir(&file[..end]);
                    }
                }
                server.write(file, file);
            }
            let case = Self {
                server,
                dir: tempfile::tempdir().unwrap(),
            };
            std::fs::create_dir(case.dir.path().join("root")).unwrap();
            for folder in mounted {
                std::fs::create_dir_all(case.path(folder)).unwrap();
            }
            case.mounts(mounted);
            case.run();
            // With the ETags in the journal, as in a folder that is in use.
            case.run();
            case.server.take_log();
            case
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join("root").join(rel)
        }

        fn mounts(&self, mounted: &[&str]) {
            MOUNTED.set(Some(mounted.iter().map(|m| m.to_string()).collect()));
        }

        fn config(&self) -> EngineConfig {
            let root = self.path("");
            let url = self.server.url.clone();
            let mut cfg = EngineConfig::new(Provider::Nextcloud, url, "user", "secret", &root, "");
            cfg.max_retries = 0;
            cfg
        }

        fn run(&self) -> SyncSummary {
            self.try_run(&self.config()).unwrap()
        }

        fn try_run(&self, cfg: &EngineConfig) -> Result<SyncSummary> {
            Engine::new(cfg.clone()).run(&NullSink, &Default::default())
        }

        /// What the last runs changed on the server.
        fn writes(&self) -> Vec<String> {
            let mut log = self.server.take_log();
            log.retain(|l| !["PROPFIND", "GET", "HEAD"].iter().any(|m| l.starts_with(m)));
            log
        }

        /// Another file system takes the place of `rel`, an empty folder.
        fn swap(&self, rel: &str) {
            std::fs::rename(self.path(rel), self.dir.path().join("away")).unwrap();
            std::fs::create_dir(self.path(rel)).unwrap();
        }

        fn swap_back(&self, rel: &str) {
            let _ = std::fs::remove_dir_all(self.path(rel));
            std::fs::rename(self.dir.path().join("away"), self.path(rel)).unwrap();
        }

        fn write(&self, rel: &str, text: &str) {
            std::fs::write(self.path(rel), text).unwrap();
        }

        fn read(&self, rel: &str) -> Option<String> {
            std::fs::read_to_string(self.path(rel)).ok()
        }

        fn age(&self, path: &Path, seconds: i64) {
            let then = filetime::FileTime::from_unix_time(seconds, 0);
            filetime::set_file_mtime(path, then).unwrap();
        }
    }

    const FILES: [&str; 6] = [
        "docs/sub/a",
        "docs/sub/in/b",
        "docs/o1",
        "docs/o2",
        "k1",
        "k2",
    ];

    /// Both cases of the issue: a disk that appears over synchronized files, and
    /// one that is gone and leaves an empty folder.
    #[test]
    fn a_mount_that_comes_or_goes_deletes_nothing() {
        for (before, after) in [(vec![], vec!["docs/sub"]), (vec!["docs/sub"], vec![])] {
            let case = Case::synced(&FILES, &before);
            case.swap("docs/sub");
            case.mounts(&after);
            case.write("docs/sub/stranger", "not to be uploaded");
            case.server.write("docs/sub/a", "changed on the server");
            case.server.write("docs/sub/new", "new on the server");
            std::fs::remove_file(case.path("docs/o1")).unwrap();
            case.write("docs/o3", "created meanwhile");

            let first = case.run();
            assert_eq!(first.mounts_changed, ["docs/sub"], "{before:?}");
            assert_eq!((first.deleted_remote, first.downloaded), (1, 0));
            assert_eq!(first.errors, 0);
            assert!(!first.another_sync_needed);
            let mut writes = case.writes();
            writes.sort();
            assert_eq!(writes, ["DELETE docs/o1", "PUT docs/o3"]);
            for _ in 0..2 {
                let later = case.run();
                assert!(later.mounts_changed.is_empty(), "told twice");
                assert_eq!(later.downloaded, 0);
            }
            assert!(case.writes().is_empty());
            assert!(case.read("docs/sub/new").is_none());

            // Back as it was: everything goes on by itself.
            case.swap_back("docs/sub");
            case.mounts(&before);
            let back = case.run();
            assert_eq!((back.downloaded, back.conflicts), (2, 0), "{back:?}");
            assert!(case.writes().is_empty());
            assert_eq!(case.read("docs/sub/a").unwrap(), "changed on the server");
            assert!(case.read("docs/sub/in/b").is_some());

            // A deletion is a deletion again, and the next time is told again.
            std::fs::remove_file(case.path("docs/sub/in/b")).unwrap();
            case.run();
            assert_eq!(case.writes(), ["DELETE docs/sub/in/b"]);
            case.swap("docs/sub");
            case.mounts(&after);
            assert_eq!(case.run().mounts_changed, ["docs/sub"]);
            assert!(case.writes().is_empty());
        }
    }

    /// As when the folder of a disk is removed along with it, or what is above.
    #[test]
    fn a_disk_that_takes_its_folder_along_deletes_nothing() {
        for gone in ["docs/sub", "docs"] {
            let case = Case::synced(&FILES, &["docs/sub"]);
            let away = case.dir.path().join("away");
            std::fs::rename(case.path(gone), &away).unwrap();
            case.mounts(&[]);
            let run = case.run();
            assert_eq!(run.mounts_changed, ["docs/sub"]);
            assert!(!run.another_sync_needed, "the folder above was to go");
            case.run();
            assert!(case.server.exists("docs/sub/a") && case.server.exists("docs/sub/in/b"));
            let writes = case.writes();
            assert!(!writes.iter().any(|w| w.contains("docs/sub")), "{writes:?}");
            assert!(!writes.contains(&"DELETE docs".to_string()), "{writes:?}");

            let _ = std::fs::remove_dir_all(case.path(gone));
            std::fs::rename(&away, case.path(gone)).unwrap();
            case.mounts(&["docs/sub"]);
            case.run();
            assert!(case.server.exists("docs/sub/a") && case.read("docs/sub/a").is_some());
        }
    }

    /// The folder above turned into a file while the disk was away.
    #[test]
    fn a_file_in_place_of_the_folder_above_deletes_nothing_below() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        std::fs::rename(case.path("docs"), case.dir.path().join("away")).unwrap();
        case.write("docs", "a file now");
        case.mounts(&[]);
        for _ in 0..3 {
            let _ = case.try_run(&case.config());
        }
        assert!(case.server.exists("docs/sub/a") && case.server.exists("docs/sub/in/b"));
    }

    #[test]
    fn what_was_always_a_mount_changes_nothing() {
        for forget in [false, true] {
            let case = Case::synced(&FILES, &["docs", "docs/sub"]);
            if forget {
                // A journal of an earlier version adopts what it finds.
                rusqlite::Connection::open(case.config().db_path())
                    .unwrap()
                    .execute("DELETE FROM meta WHERE key = 'mounts'", [])
                    .unwrap();
            }
            std::fs::remove_file(case.path("docs/sub/a")).unwrap();
            let run = case.run();
            assert!(run.mounts_changed.is_empty());
            assert_eq!(case.writes(), ["DELETE docs/sub/a"]);
        }
    }

    /// A disk mounted on a folder with the files that were in it, even if some
    /// were edited since, is the same folder.
    #[test]
    fn a_disk_with_the_same_files_goes_on() {
        let case = Case::synced(&FILES, &[]);
        case.write("docs/sub/a", "edited after moving it");
        case.mounts(&["docs/sub"]);
        let run = case.run();
        assert!(run.mounts_changed.is_empty());
        assert_eq!(case.writes(), ["PUT docs/sub/a"]);
        std::fs::remove_file(case.path("docs/sub/a")).unwrap();
        case.run();
        assert_eq!(case.writes(), ["DELETE docs/sub/a"]);
    }

    /// Files copied to a disk that stayed below it are not a new version.
    #[test]
    fn older_files_below_a_removed_disk_are_not_uploaded() {
        let case = Case::synced(&["sub/a", "k"], &["sub"]);
        case.swap("sub");
        case.write("sub/a", "old");
        case.age(&case.path("sub/a"), 1_000_000);
        case.mounts(&[]);
        assert_eq!(case.run().mounts_changed, ["sub"]);
        assert!(case.writes().is_empty());
        assert_eq!(case.read("sub/a").unwrap(), "old");
    }

    #[test]
    fn a_renamed_folder_with_a_mount_in_it_is_a_rename() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        std::fs::rename(case.path("docs"), case.path("texts")).unwrap();
        case.mounts(&["texts/sub"]);
        for _ in 0..2 {
            assert!(case.run().mounts_changed.is_empty());
        }
        assert!(case.server.exists("texts/sub/a") && !case.server.exists("docs"));
    }

    /// The way out for a change that is meant to last.
    #[test]
    fn deleting_the_files_on_the_server_ends_it() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        case.swap("docs/sub");
        case.mounts(&[]);
        case.run();
        case.server.remove("docs/sub");
        case.server.take_log();
        case.run();
        assert!(!case.path("docs/sub").exists());
        std::fs::create_dir(case.path("docs/sub")).unwrap();
        case.write("docs/sub/fresh", "x");
        case.run();
        let writes = case.writes();
        assert!(
            writes.contains(&"PUT docs/sub/fresh".to_string()),
            "{writes:?}"
        );
        assert!(
            !writes.iter().any(|w| w.starts_with("DELETE")),
            "{writes:?}"
        );
    }

    #[test]
    fn a_folder_that_could_not_be_listed_is_not_gone_from_the_server() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        case.swap("docs/sub");
        case.mounts(&[]);
        case.server.write("docs/sub/a", "moves the etags");
        case.server.fail("PROPFIND", "docs", 500, 1);
        assert_eq!(case.run().mounts_changed, ["docs/sub"]);
        case.run();
        assert!(case.writes().is_empty());
    }

    #[test]
    fn what_a_mount_hides_does_not_count_as_deleted() {
        let hidden: Vec<String> = (0..40).map(|i| format!("sub/{i}")).collect();
        let mut files: Vec<&str> = hidden.iter().map(String::as_str).collect();
        files.extend(["k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8"]);
        let case = Case::synced(&files, &[]);
        case.swap("sub");
        case.mounts(&["sub"]);
        for gone in ["k1", "k2", "k3", "k4", "k5", "k6"] {
            std::fs::remove_file(case.path(gone)).unwrap();
        }
        // Six of 50 pass. Six of the ten that can be seen would not.
        assert_eq!(case.run().deleted_remote, 6);
        for gone in ["k7", "k8"] {
            std::fs::remove_file(case.path(gone)).unwrap();
        }
        assert_eq!(case.run().deleted_remote, 2);
        assert!(hidden.iter().all(|file| case.server.exists(file)));
    }

    /// What was moved onto the new disk is not on the server under its new name.
    #[test]
    fn a_file_moved_into_a_folder_left_alone_stays_on_the_server() {
        let case = Case::synced(&FILES, &[]);
        case.swap("docs/sub");
        case.mounts(&["docs/sub"]);
        std::fs::rename(case.path("k1"), case.path("docs/sub/k1")).unwrap();
        case.run();
        case.run();
        assert!(case.writes().is_empty());
        assert!(case.server.exists("k1"));
    }

    #[test]
    fn a_dry_run_holds_the_same_and_remembers_nothing() {
        let case = Case::synced(&FILES, &[]);
        let stored = || {
            let db = StateDb::open(&case.config().db_path()).unwrap();
            db.get_meta(MOUNTS).unwrap()
        };
        let before = stored();
        case.swap("docs/sub");
        case.mounts(&["docs/sub"]);
        let mut cfg = case.config();
        cfg.dry_run = true;
        assert_eq!(case.try_run(&cfg).unwrap().deleted_remote, 0);
        assert_eq!(stored(), before);
    }

    #[test]
    fn an_excluded_mount_is_forgotten() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        let mut cfg = case.config();
        cfg.exclude_patterns = vec!["docs/sub*".into()];
        case.mounts(&[]);
        assert!(case.try_run(&cfg).unwrap().mounts_changed.is_empty());
        assert!(case.writes().is_empty());
    }

    /// A name that cannot travel holds a deletion (#451). It is not gone because
    /// a mount hides it.
    #[test]
    fn a_hidden_name_still_holds_its_file() {
        let case = Case::synced(&FILES, &[]);
        std::fs::rename(case.path("docs/sub/a"), case.path("docs/sub/a\\b")).unwrap();
        case.run();
        let held = || {
            let db = StateDb::open(&case.config().db_path()).unwrap();
            let memory = db.held_by_local_name().unwrap();
            memory.paths().contains("docs/sub/a")
        };
        assert!(held());
        case.swap("docs/sub");
        case.mounts(&["docs/sub"]);
        case.run();
        case.run();
        assert!(held());
        case.swap_back("docs/sub");
        case.mounts(&[]);
        case.write("docs/sub/a\\b", "edited, with nothing left to know it by");
        case.run();
        assert!(held() && case.server.exists("docs/sub/a"));
        assert!(case.writes().is_empty());
    }

    /// The real question to the kernel, without the simulation.
    #[test]
    fn the_kernel_tells_mounts_from_folders() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/proc", &link).unwrap();
        assert!(is_mount_point(Path::new("/proc")).unwrap());
        assert!(!is_mount_point(Path::new("/proc/self")).unwrap());
        assert!(!is_mount_point(dir.path()).unwrap());
        assert!(!is_mount_point(&link).unwrap());
        assert!(is_mount_point(&dir.path().join("gone")).is_err());

        MOUNTED.set(None);
        let cfg = EngineConfig::new(Provider::Nextcloud, "http://x", "u", "p", "/", "");
        let mut only_dev = cfg.clone();
        only_dev.exclude_patterns = std::fs::read_dir("/")
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "proc")
            .chain(["proc/?*".to_string()])
            .collect();
        let found = crate::local::scan_all(Path::new("/"), &only_dev).unwrap();
        assert_eq!(found.mounts.iter().collect::<Vec<_>>(), ["proc"]);
    }
}

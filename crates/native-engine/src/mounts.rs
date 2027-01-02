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
        return no_answer(std::io::Error::last_os_error());
    }
    // SAFETY: all zeros is a valid value, and the call filled it in.
    let found = unsafe { found.assume_init() };
    Ok(found.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0)
}

/// The question is missing from the kernel, or kept away by a sandbox.
fn no_answer(error: std::io::Error) -> std::io::Result<bool> {
    match error.raw_os_error() {
        Some(libc::ENOSYS | libc::EPERM) => Ok(false),
        _ => Err(error),
    }
}

/// What became of a synchronized file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// It is the same file, not a copy.
    Same,
    /// It is here, as a copy or in a later version.
    Here,
    /// The server does not have it any more, so there is nothing to lose.
    Gone,
    Missing,
}

impl Found {
    /// What the file at the path of `row` is. An older one is not what was
    /// synchronized there: it is one that the mount hid.
    pub fn at_its_path(row: &DbEntry, inode: u64, size: u64, mtime: i64) -> Self {
        let same_time = same_mtime(mtime, Some(row.mtime));
        if same_time && inode == row.inode && size == row.size {
            Self::Same
        } else if same_time || mtime >= row.mtime {
            Self::Here
        } else {
            Self::Missing
        }
    }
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
    /// The folders left alone, with the mount points in them.
    #[serde(default)]
    held: BTreeSet<String>,
    /// Those that were excluded since. The journal has no rows of their files,
    /// so whether their disk is back is all that can be told (#384).
    #[serde(default)]
    excluded: BTreeSet<String>,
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
    /// because there is nothing to compare it with.
    pub(crate) fn for_run(db: &StateDb, now: &BTreeSet<String>) -> Result<Self> {
        Ok(Self::stored(db)?.unwrap_or_else(|| Self {
            folders: now.clone(),
            ..Self::default()
        }))
    }

    /// Note that the folders that are `ignored` now lose their rows.
    pub(crate) fn exclude(db: &StateDb, ignored: impl Fn(&str) -> bool) -> Result<()> {
        let Some(mut mounts) = Self::stored(db)? else {
            return Ok(());
        };
        let known = mounts.folders.iter().chain(&mounts.held);
        let out: Vec<String> = known.filter(|folder| ignored(folder)).cloned().collect();
        mounts.excluded.extend(out);
        mounts.store(db)
    }

    /// The folders to leave alone now that the mount points are `now`: those
    /// that started or stopped being one and lack a file of `journal`.
    ///
    /// One that was left alone before does not go on because there is a mount
    /// again, which can be another disk. Without all its files, at least half of
    /// them have to be the same ones. Copies do not count for that, or the files
    /// that are still to be copied would be deleted. Folders never count: there
    /// is nothing in them to lose.
    pub fn changed<'a>(
        &self,
        now: &BTreeSet<String>,
        journal: &'a [DbEntry],
        find: impl Fn(&'a DbEntry) -> Found,
    ) -> Vec<String> {
        let mut changed: Vec<String> = Vec::new();
        if self.is_settled(now) {
            return changed;
        }
        let differ = self.folders.symmetric_difference(now);
        // Sorted, so a folder comes before those in it.
        for folder in differ.chain(&self.held).collect::<BTreeSet<_>>() {
            if covers(&changed, folder) {
                continue;
            }
            let files = journal
                .iter()
                .filter(|row| !row.is_dir && within(&row.path, folder));
            let found: Vec<Found> = files.map(&find).filter(|f| *f != Found::Gone).collect();
            let as_before = self.folders.contains(folder) == now.contains(folder);
            let same = found.iter().filter(|f| **f == Found::Same).count();
            let unknown = self.excluded.contains(folder) && !as_before;
            if unknown || found.contains(&Found::Missing) && !(as_before && same * 2 >= found.len())
            {
                changed.push(folder.clone());
            }
        }
        changed
    }

    /// Whether no folder can have to be left alone.
    pub fn is_settled(&self, now: &BTreeSet<String>) -> bool {
        self.held.is_empty() && self.folders == *now
    }

    /// [`Self::changed`] for a run, which also knows a file by another name, and
    /// what the server has in a folder without rows.
    pub(crate) fn changed_in_run(
        &self,
        now: &BTreeSet<String>,
        local: &[LocalEntry],
        remote: &[RemoteEntry],
        complete: bool,
        journal: &[DbEntry],
    ) -> Vec<String> {
        if self.is_settled(now) {
            return Vec::new();
        }
        let files = || local.iter().filter(|l| !l.is_dir);
        let here: BTreeMap<&str, &LocalEntry> = files().map(|l| (l.rel.as_str(), l)).collect();
        let on_server: HashSet<&str> = remote.iter().map(|r| r.path.as_str()).collect();
        let versions: HashSet<_> = files().map(|l| (l.inode, l.size, l.mtime)).collect();
        let mut changed = self.changed(now, journal, |row| {
            if complete && !on_server.contains(row.path.as_str()) {
                Found::Gone
            } else if row.inode != 0 && versions.contains(&(row.inode, row.size, row.mtime)) {
                Found::Same
            } else {
                here.get(row.path.as_str()).map_or(Found::Missing, |l| {
                    Found::at_its_path(row, l.inode, l.size, l.mtime)
                })
            }
        });
        changed.retain(|folder| {
            let missing = |r: &RemoteEntry| {
                !r.is_dir && within(&r.path, folder) && !here.contains_key(r.path.as_str())
            };
            !self.excluded.contains(folder) || !complete || remote.iter().any(missing)
        });
        changed
    }

    /// Remember `now`, except in the folders left alone, which go on as soon as
    /// they are what they were, and in those that are `ignored` for now.
    pub(crate) fn update(
        &mut self,
        now: &BTreeSet<String>,
        left_alone: &[String],
        ignored: impl Fn(&str) -> bool,
    ) {
        self.excluded
            .retain(|folder| ignored(folder) || covers(left_alone, folder));
        let out = self.excluded.iter().filter(|folder| ignored(folder));
        let left_alone = &[left_alone, &out.cloned().collect::<Vec<_>>()].concat();
        self.folders.retain(|folder| covers(left_alone, folder));
        // With the disks mounted below them, which have to be back as well.
        self.held = self.folders.iter().chain(left_alone).cloned().collect();
        let settled = now.iter().filter(|folder| !covers(left_alone, folder));
        self.folders.extend(settled.cloned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::MOUNTED;
    use crate::support::Server;
    use crate::{Engine, EngineConfig, NullSink, Provider, SyncSummary};
    use std::os::unix::fs::MetadataExt;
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
                assert_eq!(later.mounts_changed, ["docs/sub"]);
                assert_eq!(later.downloaded, 0);
            }
            assert!(case.writes().is_empty());
            assert!(case.read("docs/sub/new").is_none());

            // Back as it was: everything goes on by itself.
            case.swap_back("docs/sub");
            case.mounts(&before);
            let back = case.run();
            assert!(back.mounts_changed.is_empty());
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

    /// The journal forgets the files of an excluded folder (#384), but not that
    /// its disk is away: without the pattern it is left alone again.
    #[test]
    fn a_folder_left_alone_still_is_after_it_was_excluded() {
        for (before, after) in [(vec![], vec!["docs/sub"]), (vec!["docs/sub"], vec![])] {
            let case = Case::synced(&FILES, &before);
            let mut excluded = case.config();
            excluded.exclude_patterns = vec!["sub".into()];
            case.swap("docs/sub");
            case.mounts(&after);
            case.write("docs/sub/stranger", "not to be uploaded");
            assert_eq!(case.run().mounts_changed, ["docs/sub"]);
            for _ in 0..2 {
                let run = case.try_run(&excluded).unwrap();
                assert!(run.mounts_changed.is_empty());
                assert_eq!(run.errors, 0);
            }
            for _ in 0..3 {
                let run = case.run();
                assert_eq!(run.mounts_changed, ["docs/sub"], "{before:?}");
                assert_eq!((run.downloaded, run.conflicts), (0, 0));
            }
            assert!(case.writes().is_empty());
            assert!(case.read("docs/sub/a").is_none());

            // What was deleted or edited on the disk meanwhile is no deletion.
            case.swap_back("docs/sub");
            case.mounts(&before);
            std::fs::remove_file(case.path("docs/sub/in/b")).unwrap();
            case.write("docs/sub/a", "edited on the disk");
            let back = case.run();
            assert!(back.mounts_changed.is_empty());
            assert_eq!((back.errors, back.conflicts), (0, 1));
            case.run();
            let writes = case.writes();
            assert!(
                !writes.iter().any(|w| w.starts_with("DELETE")),
                "{writes:?}"
            );
            assert_eq!(case.read("docs/sub/in/b").unwrap(), "docs/sub/in/b");
            assert_eq!(case.server.read("docs/sub/a").unwrap(), "docs/sub/a");
            let case_run = case.run();
            assert_eq!((case_run.downloaded, case_run.uploaded), (0, 0));
        }
    }

    /// The run that forgets the files may end before it gets to the mounts.
    #[test]
    fn a_run_that_fails_after_an_exclusion_releases_nothing() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        case.swap("docs/sub");
        case.mounts(&[]);
        case.run();
        let mut excluded = case.config();
        excluded.exclude_patterns = vec!["sub".into()];
        // A folder that cannot be read ends the run in the local scan.
        use std::os::unix::fs::PermissionsExt;
        let closed = case.path("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::set_permissions(&closed, PermissionsExt::from_mode(0o000)).unwrap();
        assert!(case.try_run(&excluded).is_err());
        std::fs::remove_dir(&closed).unwrap();

        assert_eq!(case.run().mounts_changed, ["docs/sub"]);
        assert!(case.read("docs/sub/a").is_none());
        assert!(case.writes().is_empty());
    }

    /// An excluded folder is not reported, not even when the server could not
    /// be listed.
    #[test]
    fn an_excluded_folder_is_not_reported_as_left_alone() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        case.swap("docs/sub");
        case.mounts(&[]);
        assert_eq!(case.run().mounts_changed, ["docs/sub"]);
        let mut excluded = case.config();
        excluded.exclude_patterns = vec!["sub".into()];
        case.server.take_log();
        case.server.fail("PROPFIND", "docs", 500, 1);
        let run = case.try_run(&excluded).unwrap();
        let log = case.server.take_log();
        assert!(log.contains(&"PROPFIND docs".to_string()), "{log:?}");
        assert!(run.mounts_changed.is_empty(), "{run:?}");
        assert_eq!(case.run().mounts_changed, ["docs/sub"]);
    }

    /// The disk is removed while its folder is excluded.
    #[test]
    fn a_disk_removed_while_its_folder_was_excluded_is_missed() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        let mut excluded = case.config();
        excluded.exclude_patterns = vec!["sub".into()];
        case.try_run(&excluded).unwrap();
        case.swap("docs/sub");
        case.mounts(&[]);
        case.try_run(&excluded).unwrap();
        for _ in 0..2 {
            let run = case.run();
            assert_eq!(run.mounts_changed, ["docs/sub"]);
            assert_eq!(run.downloaded, 0);
        }
        assert!(case.writes().is_empty());
        case.swap_back("docs/sub");
        case.mounts(&["docs/sub"]);
        assert!(case.run().mounts_changed.is_empty());
        assert!(case.writes().is_empty());

        // With the disk in its place all along there is nothing to miss.
        case.try_run(&excluded).unwrap();
        assert!(case.run().mounts_changed.is_empty());
        std::fs::remove_file(case.path("docs/sub/a")).unwrap();
        case.run();
        assert_eq!(case.writes(), ["DELETE docs/sub/a"]);
    }

    /// Both ways out of a change that is meant to last also work without the
    /// rows of the files.
    #[test]
    fn a_folder_that_was_excluded_can_go_on_without_its_disk() {
        for copied in [false, true] {
            let case = Case::synced(&FILES, &["docs/sub"]);
            let mut excluded = case.config();
            excluded.exclude_patterns = vec!["sub".into()];
            case.swap("docs/sub");
            case.mounts(&[]);
            case.run();
            case.try_run(&excluded).unwrap();
            assert_eq!(case.run().mounts_changed, ["docs/sub"]);
            if copied {
                std::fs::create_dir(case.path("docs/sub/in")).unwrap();
                case.write("docs/sub/a", "docs/sub/a");
                assert_eq!(case.run().mounts_changed, ["docs/sub"], "not all");
                case.write("docs/sub/in/b", "docs/sub/in/b");
            } else {
                case.server.remove("docs/sub/a");
                case.server.remove("docs/sub/in/b");
            }
            case.write("docs/sub/fresh", "x");
            case.server.take_log();
            case.server.fail("PROPFIND", "docs/sub", 500, 1);
            assert_eq!(case.run().mounts_changed, ["docs/sub"], "not listed");
            let run = case.run();
            assert!(run.mounts_changed.is_empty(), "{copied} {run:?}");
            assert_eq!(run.conflicts, 0);
            case.run();
            let writes = case.writes();
            assert!(writes.contains(&"PUT docs/sub/fresh".to_string()));
            assert!(!writes.iter().any(|w| w.starts_with("DELETE docs/sub/a")));
        }
    }

    /// Hidden files come into scope (#384) while a disk is away. Nothing in its
    /// folder is compared or downloaded until it is back, and then all of it is.
    #[test]
    fn hidden_files_in_a_folder_left_alone_wait_for_its_disk() {
        for (before, after) in [(vec![], vec!["docs/sub"]), (vec!["docs/sub"], vec![])] {
            let files: Vec<&str> = [
                &FILES[..],
                &[
                    "docs/.out",
                    "docs/sub/.new",
                    "docs/sub/.same",
                    "docs/sub/.other",
                ],
            ]
            .concat();
            let case = Case::synced(&files, &before);
            case.write("docs/sub/.same", "docs/sub/.same");
            case.write("docs/sub/.other", "docs/sub/.OTHER");
            case.swap("docs/sub");
            case.mounts(&after);
            case.write("docs/sub/.same", "of another disk");
            case.run();
            let mut hidden = case.config();
            hidden.sync_hidden_files = true;
            case.server.take_log();
            for n in 0..3 {
                let run = case.try_run(&hidden).unwrap();
                assert_eq!(run.mounts_changed, ["docs/sub"]);
                assert_eq!((run.errors, run.conflicts), (0, 0));
                assert_eq!(run.downloaded, (n == 0) as u32, "only docs/.out");
            }
            let log = case.server.take_log();
            let moved = log.iter().filter(|l| !l.starts_with("PROPFIND"));
            assert_eq!(moved.collect::<Vec<_>>(), ["GET docs/.out"]);
            assert_eq!(case.read("docs/sub/.same").unwrap(), "of another disk");

            case.swap_back("docs/sub");
            case.mounts(&before);
            let back = case.try_run(&hidden).unwrap();
            assert!(back.mounts_changed.is_empty());
            assert_eq!((back.errors, back.conflicts), (0, 1), "{back:?}");
            assert_eq!(case.read("docs/sub/.new").unwrap(), "docs/sub/.new");
            assert_eq!(case.read("docs/sub/.other").unwrap(), "docs/sub/.other");
            assert!(case.writes().is_empty());
        }
    }

    /// Neither what is left alone nor what is excluded counts as deleted.
    #[test]
    fn what_is_left_alone_or_excluded_is_no_deletion() {
        let files: Vec<String> = ["away", "out", "k"]
            .iter()
            .flat_map(|dir| (0..20).map(move |i| format!("{dir}/{i}")))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let case = Case::synced(&files, &["away"]);
        let mut cfg = case.config();
        cfg.exclude_patterns = vec!["out".into()];
        case.swap("away");
        case.mounts(&[]);
        std::fs::remove_dir_all(case.path("out")).unwrap();
        std::fs::remove_file(case.path("k/1")).unwrap();
        let run = case.try_run(&cfg).unwrap();
        assert_eq!((run.deleted_remote, run.errors), (1, 0));
        assert_eq!(case.writes(), ["DELETE k/1"]);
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

    /// A folder without files is not a loss, so it holds nothing back (#506).
    #[test]
    fn an_empty_folder_that_is_missing_holds_nothing_back() {
        let case = Case::synced(&["sub/a", "sub/in/b", "k"], &[]);
        case.swap("sub");
        case.mounts(&["sub"]);
        case.write("sub/fresh", "on the new disk");
        assert_eq!(case.run().mounts_changed, ["sub"]);
        // The way out: the files are deleted on the server, their folders stay.
        case.server.remove("sub/a");
        case.server.remove("sub/in/b");
        case.server.take_log();
        let run = case.run();
        assert!(run.mounts_changed.is_empty(), "{run:?}");
        assert!(case.writes().contains(&"PUT sub/fresh".to_string()));
        // Nothing is left of the old folder one run later.
        case.run();
        assert_eq!(case.writes(), ["DELETE sub/in"]);
        assert_eq!(case.run().errors, 0);
        assert!(case.writes().is_empty());
    }

    /// The other way out: the files are copied to the new disk, one by one. What
    /// was copied so far does not decide about the rest.
    #[test]
    fn copying_the_files_to_the_new_disk_ends_it() {
        for before in [vec![], vec!["sub"]] {
            let case = Case::synced(&["sub/a", "sub/b", "sub/c", "sub/in/d"], &before);
            case.server.mkdir("sub/empty");
            case.run();
            case.server.take_log();
            case.swap("sub");
            if !before.is_empty() {
                // Unplugged, before the new disk takes its place.
                case.mounts(&[]);
                case.run();
            }
            case.mounts(&["sub"]);
            std::fs::create_dir(case.path("sub/in")).unwrap();
            for file in ["a", "b", "c", "in/d"] {
                assert_eq!(case.run().mounts_changed, ["sub"], "{before:?} {file}");
                assert!(case.writes().is_empty());
                let (from, to) = (
                    case.dir.path().join("away").join(file),
                    format!("sub/{file}"),
                );
                std::fs::copy(&from, case.path(&to)).unwrap();
                let time = std::fs::metadata(&from).unwrap();
                case.age(&case.path(&to), time.mtime());
            }
            assert!(case.run().mounts_changed.is_empty());
            for file in ["sub/a", "sub/b", "sub/c", "sub/in/d"] {
                assert!(case.server.exists(file), "{file}");
            }
            case.write("sub/fresh", "x");
            case.run();
            assert!(case.server.exists("sub/fresh"));
        }
    }

    /// What is new on the server in a folder that is missing here stays there.
    #[test]
    fn a_new_file_in_a_missing_empty_folder_is_downloaded() {
        let case = Case::synced(&["sub/a"], &[]);
        case.server.mkdir("sub/empty");
        case.run();
        case.swap("sub");
        case.mounts(&["sub"]);
        case.run();
        case.server.write("sub/empty/new", "new");
        case.server.remove("sub/a");
        case.run();
        case.run();
        assert!(case.server.exists("sub/empty/new"));
        assert_eq!(case.read("sub/empty/new").unwrap(), "new");
    }

    /// A folder that is left alone does not go on because there is a mount
    /// again. It has to be the one with the files.
    #[test]
    fn another_disk_does_not_end_it() {
        for stranger in [false, true] {
            let case = Case::synced(&FILES, &["docs/sub"]);
            case.swap("docs/sub");
            case.mounts(&[]);
            case.run();
            case.mounts(&["docs/sub"]);
            if stranger {
                case.write("docs/sub/stranger", "not to be uploaded");
                // The same name with a later date says nothing about the rest.
                case.write("docs/sub/a", "of the other disk");
            }
            for _ in 0..3 {
                assert_eq!(case.run().mounts_changed, ["docs/sub"]);
            }
            assert!(case.writes().is_empty());

            case.swap_back("docs/sub");
            std::fs::remove_file(case.path("docs/sub/a")).unwrap();
            assert!(case.run().mounts_changed.is_empty());
            assert_eq!(case.writes(), ["DELETE docs/sub/a"]);
        }
    }

    /// The disk is back with fewer files. Few of them do not tell that the rest
    /// was deleted.
    #[test]
    fn half_of_the_files_have_to_be_the_same() {
        for (gone, goes_on) in [(2, true), (3, false)] {
            let case = Case::synced(&["sub/1", "sub/2", "sub/3", "sub/4", "k"], &["sub"]);
            case.swap("sub");
            case.mounts(&[]);
            case.run();
            case.swap_back("sub");
            case.mounts(&["sub"]);
            for n in 1..=gone {
                std::fs::remove_file(case.path(&format!("sub/{n}"))).unwrap();
            }
            assert_eq!(case.run().mounts_changed.is_empty(), goes_on);
            assert_eq!(case.writes().len(), if goes_on { gone } else { 0 });
        }
    }

    /// A disk mounted in a folder of another disk, both gone. Only the outer one
    /// is back as it was.
    #[test]
    fn each_disk_has_to_be_back() {
        let files = ["a/1", "a/2", "a/3", "a/b/4", "a/b/5"];
        let case = Case::synced(&files, &["a", "a/b"]);
        case.swap("a");
        case.mounts(&[]);
        assert_eq!(case.run().mounts_changed, ["a"]);
        case.swap_back("a");
        case.swap("a/b");
        case.mounts(&["a", "a/b"]);
        assert_eq!(case.run().mounts_changed, ["a/b"]);
        assert!(case.writes().is_empty());
        case.swap_back("a/b");
        assert!(case.run().mounts_changed.is_empty());
        assert!(files.iter().all(|file| case.server.exists(file)));
    }

    /// Another mount that changes says nothing about this one.
    #[test]
    fn a_deletion_next_to_a_changed_mount_is_a_deletion() {
        let case = Case::synced(&["old/a", "old/b", "old/c", "sub/d", "k"], &["old"]);
        case.swap("sub");
        case.mounts(&["old", "sub"]);
        // Most of them, which would not be enough to end a hold.
        std::fs::remove_file(case.path("old/a")).unwrap();
        std::fs::remove_file(case.path("old/b")).unwrap();
        assert_eq!(case.run().mounts_changed, ["sub"]);
        let mut writes = case.writes();
        writes.sort();
        assert_eq!(writes, ["DELETE old/a", "DELETE old/b"]);
        assert!(case.server.exists("sub/d"));
    }

    /// Without the question there are no mounts, and a deletion is one.
    #[test]
    fn a_kernel_without_an_answer_holds_nothing_back() {
        for code in [libc::ENOSYS, libc::EPERM] {
            assert!(!no_answer(std::io::Error::from_raw_os_error(code)).unwrap());
        }
        assert!(no_answer(std::io::Error::from_raw_os_error(libc::EIO)).is_err());
        let case = Case::synced(&["sub/a", "k"], &[]);
        case.swap("sub");
        assert!(case.run().mounts_changed.is_empty());
        assert_eq!(case.writes(), ["DELETE sub/a"]);
    }

    /// The same disk has another device number after each start. Here the whole
    /// folder moves to another file system.
    #[test]
    fn a_new_device_number_is_not_a_change() {
        let case = Case::synced(&FILES, &["docs/sub"]);
        let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        let device = || std::fs::metadata(case.path("docs/sub")).unwrap().dev();
        let before = device();
        let copied = std::process::Command::new("cp")
            .arg("-a")
            .args([case.path(""), other.path().join("root")])
            .status();
        assert!(copied.unwrap().success());
        std::fs::remove_dir_all(case.path("")).unwrap();
        std::os::unix::fs::symlink(other.path().join("root"), case.dir.path().join("root"))
            .unwrap();
        assert_ne!(device(), before);
        std::fs::remove_file(case.path("docs/sub/a")).unwrap();
        assert!(case.run().mounts_changed.is_empty());
        assert_eq!(case.writes(), ["DELETE docs/sub/a"]);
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
        // A process that ends while its folder is looked at fails the scan.
        let scan = |_| crate::local::scan_all(Path::new("/"), &only_dev).ok();
        let found = (0..100).find_map(scan).unwrap();
        assert_eq!(found.mounts.iter().collect::<Vec<_>>(), ["proc"]);
    }
}

//! Local filesystem scan.

use crate::{EngineConfig, Error, Result};
use std::ffi::OsString;
use std::fs::Metadata;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub inode: u64,
}

pub fn scan_local(root: &Path, cfg: &EngineConfig) -> Result<Vec<LocalEntry>> {
    scan(root, cfg, |_| {}, &Kernel)
}

/// The scan behind [`scan_local`]. `seen` gets each entry as soon as it is
/// noted, so that the tests can change the tree at that very moment.
///
/// Whatever the scan leaves out looks like a deletion and would be deleted
/// from the server. So there is no depth limit (#387), and a folder that is
/// moved while it is being read is an error instead of an empty folder.
/// Symlinks are not followed, so the walk always ends.
///
/// `mounts` lets the tests, which cannot mount anything, play an automount.
fn scan(
    root: &Path,
    cfg: &EngineConfig,
    mut seen: impl FnMut(&str),
    mounts: &impl Mounts,
) -> Result<Vec<LocalEntry>> {
    let look = |path: &Path| -> std::io::Result<(Metadata, (u64, u64))> {
        // Only the root may be a symbolic link.
        let (meta, device) = mounts.look(path, path == root)?;
        let identity = (device, meta.ino());
        Ok((meta, identity))
    };
    let db_path = cfg.db_path();
    let mut out = Vec::new();
    let top = match look(root) {
        Ok((_, top)) => top,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(Error::Io(e)),
    };
    let names = names_in(std::fs::read_dir(root)?)?;
    // The folders from the root to the current one, with the names still to
    // visit. They hold no open directory, however deep the tree is.
    let mut open = vec![(root.to_path_buf(), names, top)];
    while let Some((dir, names, parent)) = open.last_mut() {
        let Some(name) = names.next() else {
            open.pop();
            continue;
        };
        let path = dir.join(&name);
        let name = name.to_string_lossy().to_string();
        let (meta, noted) = look(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|_| Error::Config("path outside root".into()))?
            .to_string_lossy()
            .replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        if path == db_path {
            continue;
        }
        let is_dir = meta.is_dir();
        if excluded(&rel, &name, is_dir, cfg) {
            continue;
        }
        out.push(LocalEntry {
            rel: rel.clone(),
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            mtime: mtime_of(&meta),
            inode: inode_of(&meta),
        });
        seen(&rel);
        if is_dir {
            let automount = noted.0 != parent.0 && mounts.is_untriggered_automount(&path)?;
            let mut names = names_in(std::fs::read_dir(&path)?)?;
            let (_, mut read) = look(&path)?;
            let mut same = read == noted;
            // Reading an automount point mounts it, so its device changes. The
            // folder is listed again, and nothing may change any more, not even
            // the folder it is in (#484). Only there: whatever else is mounted
            // meanwhile may hide files that were synchronized. And an empty
            // list would delete everything, so it does not count either.
            if automount && read.0 != noted.0 && mounts.is_mount_point(&path, dir)? {
                names = names_in(std::fs::read_dir(&path)?)?;
                let (now, again) = look(&path)?;
                same = again == read && names.len() > 0 && look(dir)?.1 == *parent;
                read = again;
                if let Some(entry) = out.last_mut() {
                    entry.inode = inode_of(&now);
                    entry.mtime = mtime_of(&now);
                }
            }
            // Another folder may have taken the name since it was noted.
            if !same {
                return Err(replaced(&rel));
            }
            open.push((path, names, read));
        }
    }
    // A disk mounted on the root, or removed, while it was being read.
    if look(root)?.1 != top {
        return Err(replaced("the local folder"));
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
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

/// What the scan asks about mounts.
trait Mounts {
    /// The metadata of `path` and its device.
    fn look(&self, path: &Path, follow: bool) -> std::io::Result<(Metadata, u64)>;

    /// Whether `path` is an automount point with nothing mounted on it yet.
    /// Asking does not mount it.
    fn is_untriggered_automount(&self, path: &Path) -> std::io::Result<bool>;

    /// Whether something is mounted on `path`, a folder in `dir`. A device of
    /// its own does not tell: a Btrfs subvolume has one too, and can be moved.
    fn is_mount_point(&self, path: &Path, dir: &Path) -> std::io::Result<bool>;
}

struct Kernel;

impl Mounts for Kernel {
    fn look(&self, path: &Path, follow: bool) -> std::io::Result<(Metadata, u64)> {
        let meta = if follow {
            std::fs::metadata(path)?
        } else {
            std::fs::symlink_metadata(path)?
        };
        let device = meta.dev();
        Ok((meta, device))
    }

    fn is_untriggered_automount(&self, path: &Path) -> std::io::Result<bool> {
        Ok(file_system(path)? == libc::AUTOFS_SUPER_MAGIC)
    }

    fn is_mount_point(&self, path: &Path, dir: &Path) -> std::io::Result<bool> {
        Ok(mount_id(path)? != mount_id(dir)?)
    }
}

/// Open a folder only to ask about it. With `O_PATH` an automount point is not
/// mounted, see open(2).
fn open_to_ask(dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(dir)
}

/// The type of the file system `dir` is on, as in statfs(2).
fn file_system(dir: &Path) -> std::io::Result<libc::c_long> {
    let open = open_to_ask(dir)?;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor is open, and `info` is only read once filled in.
    let info = unsafe {
        if libc::fstatfs(open.as_raw_fd(), info.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        info.assume_init()
    };
    Ok(info.f_type as libc::c_long)
}

fn mount_id(dir: &Path) -> std::io::Result<u64> {
    let open = open_to_ask(dir)?;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", open.as_raw_fd()))?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| std::io::Error::other("no mount id"))
}

fn mtime_of(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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
        let swap = |rel: &str| {
            if rel == moment {
                std::fs::rename(&from, elsewhere.path().join("moved")).unwrap();
                if replace {
                    std::fs::create_dir(&from).unwrap();
                }
            }
        };
        let found = scan(root, &cfg(root), swap, &Kernel);
        (found, inode)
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

    /// Plays what happens to the folder `at`. `devices` are the ones the scan
    /// sees there: when it is noted, after each listing. `act` runs before each.
    struct Stage<F: Fn(usize)> {
        at: std::path::PathBuf,
        untriggered: bool,
        mounted: bool,
        devices: [u64; 3],
        looks: std::cell::Cell<usize>,
        act: F,
    }

    impl<F: Fn(usize)> Mounts for Stage<F> {
        fn look(&self, path: &Path, follow: bool) -> std::io::Result<(Metadata, u64)> {
            if path != self.at {
                return Kernel.look(path, follow);
            }
            let look = self.looks.get();
            self.looks.set(look + 1);
            (self.act)(look);
            let (meta, _) = Kernel.look(path, follow)?;
            Ok((meta, self.devices[look.min(2)]))
        }

        fn is_untriggered_automount(&self, _: &Path) -> std::io::Result<bool> {
            Ok(self.untriggered)
        }

        fn is_mount_point(&self, _: &Path, _: &Path) -> std::io::Result<bool> {
            Ok(self.mounted)
        }
    }

    const AUTOFS: u64 = 1;
    const DISK: u64 = 2;
    const OTHER: u64 = 3;

    /// A scan of `a/auto`, empty when it is listed first, and `a/z`.
    fn scan_staged(
        root: &Path,
        (untriggered, mounted): (bool, bool),
        devices: [u64; 3],
        act: impl Fn(usize),
    ) -> Result<Vec<LocalEntry>> {
        let at = root.join("a/auto");
        std::fs::create_dir_all(&at).unwrap();
        touch(&root.join("a/z"), "x");
        let stage = Stage {
            at,
            untriggered,
            mounted,
            devices,
            looks: Default::default(),
            act,
        };
        scan(root, &cfg(root), |_| {}, &stage)
    }

    /// Issue #484.
    #[test]
    fn an_automount_point_is_listed_once_it_is_mounted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let auto = root.join("a/auto");
        let found = scan_staged(root, (true, true), [AUTOFS, DISK, DISK], |look| {
            if look == 1 {
                std::fs::rename(&auto, root.join(".under")).unwrap();
                touch(&auto.join("inside"), "x");
                filetime::set_file_mtime(&auto, filetime::FileTime::from_unix_time(5, 0)).unwrap();
            }
        })
        .unwrap();
        let names: Vec<_> = found.iter().map(|e| e.rel.as_str()).collect();
        assert_eq!(names, ["a", "a/auto", "a/auto/inside", "a/z"]);
        let now = std::fs::metadata(&auto).unwrap();
        assert_eq!((found[1].inode, found[1].mtime), (now.ino(), 5));
    }

    /// Anything else that changes the device of a folder may hide or uncover
    /// files, so the run fails and deletes nothing.
    #[test]
    fn a_mount_that_may_hide_files_fails_the_scan() {
        let automount = (true, true);
        for (what, asked, devices, content, move_parent) in [
            (
                "mounted on a folder",
                (false, true),
                [OTHER, DISK, DISK],
                true,
                false,
            ),
            (
                "unmounted",
                (false, false),
                [DISK, OTHER, OTHER],
                true,
                false,
            ),
            (
                "the automount was removed",
                (true, false),
                [AUTOFS, OTHER, OTHER],
                true,
                false,
            ),
            (
                "nothing in what was mounted",
                automount,
                [AUTOFS, DISK, DISK],
                false,
                false,
            ),
            (
                "mounted twice",
                automount,
                [AUTOFS, DISK, OTHER],
                true,
                false,
            ),
            (
                "another parent",
                automount,
                [AUTOFS, DISK, DISK],
                true,
                true,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let found = scan_staged(root, asked, devices, |look| {
                if look == 1 && content {
                    touch(&root.join("a/auto/inside"), "x");
                }
                if look == 2 && move_parent {
                    std::fs::rename(root.join("a"), root.join(".a")).unwrap();
                    std::fs::create_dir(root.join("a")).unwrap();
                    std::fs::rename(root.join(".a/auto"), root.join("a/auto")).unwrap();
                }
            });
            let error = found.expect_err(what).to_string();
            assert!(
                error.contains("a/auto was replaced during the scan"),
                "{what}: {error}"
            );
        }
    }

    /// The root is never listed twice, not even an automounted one: the engine
    /// has already written in it.
    #[test]
    fn a_root_that_changes_fails_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("f"), "x");
        let stage = Stage {
            at: root.to_path_buf(),
            untriggered: true,
            mounted: true,
            devices: [AUTOFS, DISK, DISK],
            looks: Default::default(),
            act: |_| {},
        };
        let error = scan(root, &cfg(root), |_| {}, &stage).unwrap_err();
        assert!(error.to_string().contains("was replaced"), "{error}");
    }

    #[test]
    fn the_kernel_tells_mounts_from_folders() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let (proc, top) = (Path::new("/proc"), Path::new("/"));
        assert!(!Kernel.is_mount_point(&sub, dir.path()).unwrap());
        assert!(Kernel.is_mount_point(proc, top).unwrap());
        assert!(!Kernel.is_untriggered_automount(&sub).unwrap());
        assert!(!Kernel.is_untriggered_automount(proc).unwrap());
        assert_eq!(file_system(proc).unwrap(), libc::PROC_SUPER_MAGIC);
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

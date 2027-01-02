//! Renames that never replace what already has the new name.

use crate::engine::{conflict_name, conflict_name_n};
use crate::{Error, Result};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Move `src` to `dst`. A file that appeared at `dst` since the scan is kept as
/// a conflicted copy, whose path is returned.
pub(crate) fn move_file(src: &Path, dst: &Path) -> Result<Option<PathBuf>> {
    match rename_noreplace(src, dst) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        other => {
            other?;
            return Ok(None);
        }
    }
    if same_file(src, dst)? {
        // Only the case changes, on a filesystem that ignores it.
        std::fs::rename(src, dst)?;
        return Ok(None);
    }
    if std::fs::symlink_metadata(dst)?.is_dir() {
        return Err(Error::Io(io::Error::new(
            ErrorKind::AlreadyExists,
            format!("a directory is in the way: {}", dst.display()),
        )));
    }
    let copy = set_aside(dst)?;
    log::warn!("{} was taken, kept as {}", dst.display(), copy.display());
    rename_noreplace(src, dst)?;
    Ok(Some(copy))
}

fn set_aside(path: &Path) -> Result<PathBuf> {
    let mut target = path.with_file_name(conflict_name(path)?);
    let mut n = 2;
    loop {
        match rename_noreplace(path, &target) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                target = path.with_file_name(conflict_name_n(path, n)?);
                n += 1;
            }
            other => {
                other?;
                return Ok(target);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let from = CString::new(src.as_os_str().as_bytes())?;
    let to = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // The filesystem or the kernel does not know the flag.
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => checked_rename(src, dst),
        _ => Err(error),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    checked_rename(src, dst)
}

/// Not atomic, but it only leaves the instant between the two calls.
fn checked_rename(src: &Path, dst: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dst) {
        Ok(_) => Err(ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == ErrorKind::NotFound => std::fs::rename(src, dst),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (std::fs::symlink_metadata(a)?, std::fs::symlink_metadata(b)?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

#[cfg(not(unix))]
fn same_file(_a: &Path, _b: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn both_renames_refuse_a_taken_name() {
        for rename in [rename_noreplace, checked_rename] {
            let dir = tempfile::tempdir().unwrap();
            let (a, b) = (dir.path().join("a"), dir.path().join("b"));
            std::fs::write(&a, "a").unwrap();
            std::fs::write(&b, "b").unwrap();
            let error = rename(&a, &b).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists);
            assert_eq!((read(&a), read(&b)), ("a".into(), "b".into()));

            rename(&a, &dir.path().join("c")).unwrap();
            assert_eq!(read(&dir.path().join("c")), "a");
            assert!(!a.exists());
        }
    }

    #[test]
    fn a_file_in_the_way_is_kept_as_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        for (moved, taken) in [("1", "first"), ("2", "second")] {
            std::fs::write(&a, moved).unwrap();
            std::fs::write(&b, taken).unwrap();
            let copy = move_file(&a, &b).unwrap().unwrap();
            assert_eq!(read(&copy), taken);
            assert_eq!(read(&b), moved);
            assert!(!a.exists());
        }
        let mut copies: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| *path != b)
            .map(|path| read(&path))
            .collect();
        copies.sort();
        assert_eq!(copies, ["first", "second"]);
    }

    #[test]
    fn a_directory_in_the_way_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, "a").unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(b.join("child"), "child").unwrap();
        assert!(move_file(&a, &b).is_err());
        assert_eq!(
            (read(&a), read(&b.join("child"))),
            ("a".into(), "child".into())
        );
    }

    /// Two names of one file, which is what a change of case looks like where
    /// the filesystem ignores it: there is nothing to set aside.
    #[cfg(unix)]
    #[test]
    fn a_name_of_the_same_file_is_not_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, "a").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        assert_eq!(move_file(&a, &b).unwrap(), None);
        assert_eq!(read(&b), "a");
        assert!(std::fs::read_dir(dir.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_str()
            .unwrap()
            .contains("copy")));
    }
}

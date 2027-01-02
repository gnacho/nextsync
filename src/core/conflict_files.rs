//! Conflicted-copy detection and resolution (Task 5.4).
//!
//! Mirrors `core/conflict_files.py` (v0.4.0): the sync engine preserves files
//! that changed on both sides as `<name> (Nextcloud conflicted copy <date>)
//! <ext>` and this module finds them, describes them and performs the local
//! resolution actions ([`keep`]). It never runs `nextcloudcmd`; it only scans
//! the synchronized folder.
//!
//! Copies made by the official client (`<name> (conflicted copy [<user>]
//! <date>)<ext>`) are listed too.
//!
//! The working file keeps the server version and the conflicted copy holds the
//! local one. Whatever a resolution discards goes to the trash. When the trash
//! cannot be used, the window may delete it after asking.
//!
//! # Deviations from `conflict_files.py` (motivated)
//!
//! - **Exclusion matcher parameter**: `find_conflicts` takes an
//!   [`ExclusionMatcher`] and skips what it leaves out during the walk, keeping
//!   the conflict scan consistent with the watcher and the deletion guard
//!   (both agree with `nextcloudcmd`'s `--exclude`). The Python walker had no
//!   exclusions.
//! - **No progress callback**: the Python `find_conflicts(root, progress=...)`
//!   reports `(index, total)` while walking; the Rust signature drops it
//!   (nothing in the ported UI consumes it).
//! - **Manual parser instead of `re`**: the pattern is matched with a small
//!   hand-rolled scanner (the repo avoids the `regex` crate). Semantics
//!   replicate `CONFLICT_RE` including the non-greedy stem backtracking over
//!   repeated ` (Nextcloud conflicted copy ` markers and the
//!   `(?:\d{4}-\d{2}-\d{2}(?:[- ][\d: -]+)?)` date grammar.
//! - **`describe_modified` uses `glib::DateTime`** (already a dependency)
//!   instead of Python's `datetime.strftime("%x %H:%M")`; both render a
//!   locale-dependent short date + time.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use gio::prelude::FileExt;

use crate::core::exclusions::ExclusionMatcher;
use crate::storage::config::expanduser;

/// The literal marker the engine inserts before the conflict timestamp,
/// matched case-insensitively (like the Python `re.IGNORECASE`).
const CONFLICT_MARKER: &str = " (Nextcloud conflicted copy ";
/// The one of the official desktop client, optionally followed by a user name.
const CLIENT_MARKER: &str = " (conflicted copy ";

/// The parse result of one conflicted-copy name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictNameParts {
    /// Everything before the ` (Nextcloud conflicted copy ` marker.
    pub stem: String,
    /// The captured conflict timestamp (e.g. `2026-08-11 23-45-12`).
    pub date: String,
    /// The trailing extension (`.pdf`), when present.
    pub extension: Option<String>,
}

/// One `* (Nextcloud conflicted copy <date>).*` file found in a sync root.
#[derive(Debug, Clone, PartialEq)]
pub struct ConflictFile {
    /// Absolute path of the conflicted copy itself.
    pub path: PathBuf,
    /// The name the file would have had without the conflict suffix.
    pub original_name: String,
    /// The derived path of the "original" working file (may not exist).
    pub original_path: PathBuf,
    /// The raw conflict timestamp from the file name.
    pub conflict_date: String,
    /// Size in bytes.
    pub size: u64,
    /// Last modification time as seconds since the Unix epoch.
    pub modified: f64,
}

impl ConflictFile {
    /// The file name of the conflicted copy.
    pub fn name(&self) -> &str {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
    }

    /// One-line description: `original · conflicted copy name`.
    pub fn description(&self) -> String {
        format!("{} · {}", self.original_name, self.name())
    }
}

/// Try to parse a file name as a conflicted copy.
///
/// Replicates `CONFLICT_RE.match(name)`:
/// `^(?P<stem>.*?) (Nextcloud conflicted copy (?P<date>\d{4}-\d{2}-\d{2}(?:[- ][\d: -]+)?)\)(?P<extension>\.[^.]*)?$`
/// with `re.IGNORECASE`. Because the stem is non-greedy the first marker that
/// yields a full match wins (later markers are only tried if the first one
/// fails to reach end-of-string).
pub fn parse_conflict_name(name: &str) -> Option<ConflictNameParts> {
    let upper = name.to_ascii_uppercase();
    let marker = CONFLICT_MARKER.to_ascii_uppercase();
    let mut from = 0;
    while let Some(relative) = upper[from..].find(&marker) {
        let marker_start = from + relative;
        let stem = &name[..marker_start];
        let after = &name[marker_start + CONFLICT_MARKER.len()..];
        if let Some((date, rest)) = parse_date(after) {
            if let Some(rest) = rest.strip_prefix(')') {
                let (extension, tail) = parse_extension(skip_number(rest));
                if tail.is_empty() {
                    return Some(ConflictNameParts {
                        stem: stem.to_string(),
                        date: date.to_string(),
                        extension: extension.map(str::to_string),
                    });
                }
            }
        }
        from = marker_start + 1;
    }
    parse_client_name(name)
}

/// `<stem> (conflicted copy [<user> ]YYYY-MM-DD HHMMSS)<extension>`.
fn parse_client_name(name: &str) -> Option<ConflictNameParts> {
    let lower = name.to_ascii_lowercase();
    for (marker_start, marker) in lower.match_indices(CLIENT_MARKER) {
        let after = &name[marker_start + marker.len()..];
        for (close, _) in after.match_indices(')') {
            let Some((user, date)) = after[..close]
                .len()
                .checked_sub(17)
                .and_then(|at| after[..close].split_at_checked(at))
            else {
                continue;
            };
            let dated = date.bytes().enumerate().all(|(at, byte)| match at {
                4 | 7 => byte == b'-',
                10 => byte == b' ',
                _ => byte.is_ascii_digit(),
            });
            let (extension, tail) = parse_extension(&after[close + 1..]);
            if dated && (user.is_empty() || user.ends_with(' ')) && tail.is_empty() {
                return Some(ConflictNameParts {
                    stem: name[..marker_start].to_string(),
                    date: date.to_string(),
                    extension: extension.map(str::to_string),
                });
            }
        }
    }
    None
}

/// Skip the ` 2`, ` 3`... the engine adds when the name is already taken.
fn skip_number(rest: &str) -> &str {
    let Some(number) = rest.strip_prefix(' ') else {
        return rest;
    };
    let tail = number.trim_start_matches(|c: char| c.is_ascii_digit());
    if tail.len() < number.len() {
        tail
    } else {
        rest
    }
}

/// Parse `\d{4}-\d{2}-\d{2}(?:[- ][\d: -]+)?` at the start of `rest`, returning
/// the matched date and the remainder.
fn parse_date(rest: &str) -> Option<(&str, &str)> {
    let bytes = rest.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let all_digits = |slice: &[u8]| slice.iter().all(u8::is_ascii_digit);
    if !all_digits(&bytes[..4]) || bytes[4] != b'-' {
        return None;
    }
    if !all_digits(&bytes[5..7]) || bytes[7] != b'-' {
        return None;
    }
    if !all_digits(&bytes[8..10]) {
        return None;
    }
    // Optional greedy tail `[- ][\d: -]+` (must contribute at least one char
    // past the separator, exactly like the regex backtracking).
    let mut end = 10;
    if bytes
        .get(10)
        .is_some_and(|byte| *byte == b'-' || *byte == b' ')
    {
        let mut run = 11;
        while run < bytes.len() && is_date_tail_char(bytes[run]) {
            run += 1;
        }
        if run > 11 {
            end = run;
        }
    }
    Some((&rest[..end], &rest[end..]))
}

/// Whether a byte belongs to `[\d: -]`, the greedy date-tail class.
fn is_date_tail_char(byte: u8) -> bool {
    byte.is_ascii_digit() || byte == b':' || byte == b' ' || byte == b'-'
}

/// Parse the optional extension `\.[^.]*` at the start of `rest`.
fn parse_extension(rest: &str) -> (Option<&str>, &str) {
    let Some(after_dot) = rest.strip_prefix('.') else {
        return (None, rest);
    };
    let end = after_dot.find('.').unwrap_or(after_dot.len());
    (Some(&rest[..end + 1]), &rest[end + 1..])
}

/// Walk a sync folder and return every conflicted copy inside it.
///
/// Only regular files matching the engine's naming pattern are returned; the
/// walk is iterative, never follows symlinks and skips trash folders and what
/// the engine leaves out. The
/// original path is derived from the file name (stripping the conflict
/// suffix), so the "original" may not exist locally.
pub fn find_conflicts(root: &Path, matcher: &ExclusionMatcher) -> Vec<ConflictFile> {
    find_outside_trash(root, matcher, &glib::user_data_dir().join("Trash"))
}

fn find_outside_trash(
    root: &Path,
    matcher: &ExclusionMatcher,
    home_trash: &Path,
) -> Vec<ConflictFile> {
    let root = absolute_root(root);
    let mut matches: Vec<ConflictFile> = Vec::new();
    if !root.is_dir() {
        return matches;
    }

    let left_out = |path: &Path, is_dir: bool| matcher.excludes_below(&root, path, is_dir);
    let mut stack: Vec<PathBuf> = vec![root.clone()];
    while let Some(directory) = stack.pop() {
        let found = scan_dir(&directory, left_out, &mut matches);
        stack.extend(found.into_iter().filter(|dir| !is_trash(dir, home_trash)));
    }
    matches.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
    matches
}

/// The user's trash, or the one at the top of a mounted file system.
fn is_trash(directory: &Path, home_trash: &Path) -> bool {
    directory == home_trash
        || directory
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == ".Trash" || name.starts_with(".Trash-"))
}

/// Collect the conflicted copies found directly inside `directory` and return
/// its subdirectories for the caller to walk.
fn scan_dir(
    directory: &Path,
    left_out: impl Fn(&Path, bool) -> bool,
    out: &mut Vec<ConflictFile>,
) -> Vec<PathBuf> {
    let mut subdirectories: Vec<PathBuf> = Vec::new();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(_) => return subdirectories,
    };
    for entry in entries.flatten() {
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(_) => continue,
        };
        if left_out(&entry.path(), kind.is_dir()) {
            continue;
        }
        if kind.is_dir() {
            subdirectories.push(entry.path());
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Some(parts) = parse_conflict_name(&name) else {
            continue;
        };
        let path = entry.path();
        let original_name = original_name(&parts);
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        out.push(ConflictFile {
            original_path: path.with_file_name(&original_name),
            path,
            original_name,
            conflict_date: parts.date,
            size: metadata.len(),
            modified: modified_seconds(&metadata),
        });
    }
    subdirectories
}

/// Conflicted copies that shadow the paths of one deletion review (issue
/// #302).
///
/// A review names hundreds of files that are usually spread over a handful of
/// folders, so each lookup lists only the folder holding the path and the
/// answer is cached per folder: one `read_dir` per directory, never a walk of
/// the whole tree from the UI thread.
pub struct ConflictIndex {
    root: PathBuf,
    folders: RefCell<HashMap<PathBuf, Vec<ConflictFile>>>,
}

impl ConflictIndex {
    /// Build an index rooted at the folder being reviewed.
    pub fn new(root: &Path) -> Self {
        Self {
            root: absolute_root(root),
            folders: RefCell::new(HashMap::new()),
        }
    }

    /// Every conflicted copy that would restore `relative_path`, newest
    /// first (a path can accumulate several copies over time and the newest
    /// one is the best guess at the lost content).
    pub fn copies(&self, relative_path: &str) -> Vec<ConflictFile> {
        let path = Path::new(relative_path);
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Vec::new();
        };
        let folder = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => self.root.join(parent),
            _ => self.root.clone(),
        };
        let mut folders = self.folders.borrow_mut();
        if let std::collections::hash_map::Entry::Vacant(entry) = folders.entry(folder.clone()) {
            let mut found = Vec::new();
            scan_dir(&folder, |_, _| false, &mut found);
            entry.insert(found);
        }
        let mut copies: Vec<ConflictFile> = folders
            .get(&folder)
            .map(|found| {
                found
                    .iter()
                    .filter(|conflict| conflict.original_name == name)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        copies.sort_by(|a, b| {
            b.modified
                .partial_cmp(&a.modified)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.name().cmp(b.name()))
        });
        copies
    }
}

/// Derive the original (conflict-free) file name from the parsed parts. The
/// engine always builds stem plus extension, even when the stem already ends in
/// it, whether or not the working file is on disk.
fn original_name(parts: &ConflictNameParts) -> String {
    let extension = parts.extension.as_deref().unwrap_or_default();
    format!("{}{}", parts.stem, extension)
}

/// Last modification time as `f64` seconds since the Unix epoch (0 when the
/// filesystem cannot report it).
fn modified_seconds(metadata: &fs::Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Return an ISO-ish timestamp for display from the conflicted-copy date.
pub fn conflict_iso_date(value: &str) -> String {
    value.trim().replace(' ', "T")
}

/// The version the person wants to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Their own changes, which the engine moved into the conflicted copy.
    Local,
    /// The server version, which the engine downloaded over the working file.
    Remote,
}

/// Move a file to the system trash.
pub fn system_trash(path: &Path) -> io::Result<()> {
    gio::File::for_path(path)
        .trash(None::<&gio::Cancellable>)
        .map_err(io::Error::other)
        .inspect_err(|error| {
            eprintln!(
                "conflicts: could not move {} to the trash: {error}",
                path.display()
            );
        })
}

/// The copies of each working file, newest first, in the order the files first
/// appear in `conflicts`.
pub fn group_by_file(conflicts: &[ConflictFile]) -> Vec<Vec<ConflictFile>> {
    let mut files: Vec<Vec<ConflictFile>> = Vec::new();
    let mut index: HashMap<&Path, usize> = HashMap::new();
    for conflict in conflicts {
        let at = *index.entry(&conflict.original_path).or_insert_with(|| {
            files.push(Vec::new());
            files.len() - 1
        });
        files[at].push(conflict.clone());
    }
    for copies in &mut files {
        copies.sort_by(|a, b| {
            b.modified
                .total_cmp(&a.modified)
                .then_with(|| b.conflict_date.cmp(&a.conflict_date))
        });
    }
    files
}

/// The files that keeping `side` throws away, among the copies of one working
/// file, newest first.
pub fn discarded(side: Side, copies: &[ConflictFile]) -> Vec<PathBuf> {
    let skipped = match side {
        Side::Local => 1,
        Side::Remote => 0,
    };
    let older = copies.iter().skip(skipped).map(|copy| copy.path.clone());
    let working = copies
        .first()
        .filter(|_| side == Side::Local)
        .map(|copy| copy.original_path.clone())
        .filter(|path| fs::symlink_metadata(path).is_ok());
    working.into_iter().chain(older).collect()
}

/// The file that keeping `side` leaves in place of all the others.
pub fn survivor(side: Side, copies: &[ConflictFile]) -> Option<&Path> {
    copies.first().map(|copy| match side {
        Side::Local => copy.path.as_path(),
        Side::Remote => copy.original_path.as_path(),
    })
}

/// Whether `path` holds a version of a file: a link or a folder does not.
pub fn is_version(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// Delete `path` once the person has agreed to lose it, if the trash still
/// fails.
///
/// A permanent deletion never runs unless at least one version of the file is
/// left on disk afterwards, so `survivor` must be there as a regular file.
/// The working file is not removed here: keeping the local side renames the
/// copy over it, which replaces it in one step or leaves it as it was.
pub fn delete_for_good(
    path: &Path,
    survivor: &Path,
    working: &Path,
    trash: &dyn Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    trash(path).or_else(|error| {
        if path == survivor || !is_version(survivor) {
            return Err(error);
        }
        if path != working {
            fs::remove_file(path)?;
            eprintln!("conflicts: permanently deleted {}", path.display());
        }
        Ok(())
    })
}

/// Keep one side of every conflict in `conflicts`, returning how many working
/// files were resolved and how many could not be.
///
/// A file can have several conflicted copies: keeping the local side promotes
/// the newest one and discards the others.
pub fn keep(
    side: Side,
    conflicts: &[ConflictFile],
    trash: &dyn Fn(&Path) -> io::Result<()>,
) -> (usize, usize) {
    let (mut resolved, mut failed) = (0, 0);
    for copies in group_by_file(conflicts) {
        let done = match side {
            // The older copies go first: while any of them stays, the working
            // file keeps the server version, as the buttons say (issue #480).
            Side::Local => {
                can_promote(&copies[0])
                    && discard_copies(&copies[1..], trash)
                    && promote_copy(&copies[0], trash)
            }
            Side::Remote => discard_copies(&copies, trash),
        };
        if done {
            resolved += 1;
        } else {
            failed += 1;
        }
    }
    (resolved, failed)
}

fn can_promote(conflict: &ConflictFile) -> bool {
    fs::symlink_metadata(&conflict.path).is_ok()
        && match fs::symlink_metadata(&conflict.original_path) {
            Ok(current) => !current.is_dir(),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
}

fn discard_copies(copies: &[ConflictFile], trash: &dyn Fn(&Path) -> io::Result<()>) -> bool {
    let mut done = true;
    for copy in copies {
        done &= discard_copy(copy, trash);
    }
    done
}

/// Move the conflicted copy to the trash, leaving the working file in place.
pub fn discard_copy(conflict: &ConflictFile, trash: &dyn Fn(&Path) -> io::Result<()>) -> bool {
    match fs::symlink_metadata(&conflict.path) {
        Ok(_) => trash(&conflict.path).is_ok(),
        // Already gone, so there is nothing left to discard.
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

/// Make the conflicted copy the working file, moving the current working file
/// to the trash.
pub fn promote_copy(conflict: &ConflictFile, trash: &dyn Fn(&Path) -> io::Result<()>) -> bool {
    (|| -> io::Result<()> {
        // A stale entry must not send the working file to the trash.
        let copy = fs::symlink_metadata(&conflict.path)?;
        match fs::symlink_metadata(&conflict.original_path) {
            Ok(current) if current.is_dir() => {
                return Err(io::ErrorKind::IsADirectory.into());
            }
            Ok(current) => {
                // The engine tells a change by size and modification second. A
                // copy matching the working file in both would never be sent.
                let modified = copy.modified()?;
                let bumped = current.len() == copy.len()
                    && modified_seconds(&current).floor() == modified_seconds(&copy).floor();
                if bumped {
                    fs::File::open(&conflict.path)?
                        .set_modified(modified + Duration::from_secs(1))?;
                }
                if let Err(error) = trash(&conflict.original_path) {
                    // Nothing was resolved, so the copy is left as it was.
                    if bumped {
                        fs::File::open(&conflict.path)?.set_modified(modified)?;
                    }
                    return Err(error);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::rename(&conflict.path, &conflict.original_path)
    })()
    .is_ok()
}

/// Render a Unix timestamp as a locale short date + time (`%x %H:%M`).
///
/// Returns an empty string when the timestamp is out of range for the locale
/// (mirroring the Python `except (OSError, ValueError, OverflowError)`).
pub fn describe_modified(timestamp: f64) -> String {
    glib::DateTime::from_unix_local(timestamp as i64)
        .ok()
        .and_then(|date_time| date_time.format("%x %H:%M").ok())
        .map(|formatted| formatted.to_string())
        .unwrap_or_default()
}

/// Absolute, `~`-expanded form of a root path.
fn absolute_root(path: &Path) -> PathBuf {
    let expanded = expanduser(&path.to_string_lossy());
    std::path::absolute(&expanded).unwrap_or(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::{tempdir, TempDir};

    fn root() -> TempDir {
        tempdir().expect("tempdir works")
    }

    fn empty_matcher() -> ExclusionMatcher {
        ExclusionMatcher::new(Vec::<String>::new(), true)
    }

    fn write(base: &Path, name: &str) {
        let path = base.join(name);
        fs::create_dir_all(path.parent().expect("has a parent")).expect("mkdir");
        fs::write(&path, "content").expect("write");
    }

    fn name_of(conflicts: &[ConflictFile]) -> Vec<String> {
        conflicts
            .iter()
            .map(|conflict| conflict.name().to_string())
            .collect()
    }

    // ---- pattern ------------------------------------------------------------

    #[test]
    fn matches_engine_pattern() {
        let parts =
            parse_conflict_name("report.pdf (Nextcloud conflicted copy 2026-08-11 23-45-12).pdf")
                .expect("matches");
        assert_eq!(parts.stem, "report.pdf");
        assert_eq!(parts.extension.as_deref(), Some(".pdf"));
        assert_eq!(parts.date, "2026-08-11 23-45-12");
    }

    #[test]
    fn matches_date_only() {
        let parts = parse_conflict_name("notes (Nextcloud conflicted copy 2026-08-11).txt")
            .expect("matches");
        assert_eq!(parts.stem, "notes");
        assert_eq!(parts.date, "2026-08-11");
        assert_eq!(parts.extension.as_deref(), Some(".txt"));
    }

    #[test]
    fn matches_marker_case_insensitively() {
        let parts =
            parse_conflict_name("REPORT.PDF (NEXTCLOUD CONFLICTED COPY 2026-08-11 09-30-00).PDF")
                .expect("matches");
        assert_eq!(parts.stem, "REPORT.PDF");
        assert_eq!(parts.extension.as_deref(), Some(".PDF"));
        assert_eq!(parts.date, "2026-08-11 09-30-00");
    }

    #[test]
    fn does_not_match_plain_files() {
        for name in ["report.pdf", "conflicted copy.txt", "Nextcloud conflicted"] {
            assert!(
                parse_conflict_name(name).is_none(),
                "expected {name:?} to be rejected"
            );
        }
    }

    #[test]
    fn no_extension_ends_at_the_closing_paren() {
        let parts =
            parse_conflict_name("readme (Nextcloud conflicted copy 2026-08-11)").expect("matches");
        assert_eq!(parts.extension, None);
        assert_eq!(parts.stem, "readme");
    }

    #[test]
    fn repeated_marker_backtracks_to_the_last_complete_one() {
        let parts = parse_conflict_name(
            "a (Nextcloud conflicted copy 2026-08-11) b (Nextcloud conflicted copy 2026-08-12).txt",
        )
        .expect("matches");
        assert_eq!(parts.date, "2026-08-12");
        assert_eq!(parts.stem, "a (Nextcloud conflicted copy 2026-08-11) b");
        assert_eq!(parts.extension.as_deref(), Some(".txt"));
    }

    /// Issue #423: the names the engine gives when the first one is taken.
    #[test]
    fn numbered_copies_are_listed() {
        let dir = root();
        for (file, n) in [("notes.txt", 2), ("notes.txt", 13), ("LICENSE", 2)] {
            let name = native_engine::engine::conflict_name_n(&dir.path().join(file), n)
                .expect("a valid name");
            write(dir.path(), &name);
        }
        let mut originals: Vec<_> = find_conflicts(dir.path(), &empty_matcher())
            .into_iter()
            .map(|conflict| conflict.original_name)
            .collect();
        originals.sort();
        assert_eq!(originals, ["LICENSE", "notes.txt", "notes.txt"]);
        for name in [
            "a (Nextcloud conflicted copy 2026-08-11) .txt",
            "a (Nextcloud conflicted copy 2026-08-11) b.txt",
            "a (Nextcloud conflicted copy 2026-08-11) 2b.txt",
        ] {
            assert!(parse_conflict_name(name).is_none(), "{name}");
        }
    }

    #[test]
    fn copies_of_the_official_client_are_listed() {
        for name in [
            "a (conflicted copy 2026-01-15 103000).txt",
            "a (conflicted copy Ann (work) 2026-01-15 103000).txt",
        ] {
            let parts = parse_conflict_name(name).expect(name);
            assert_eq!(parts.stem, "a");
            assert_eq!(parts.date, "2026-01-15 103000");
            assert_eq!(parts.extension.as_deref(), Some(".txt"));
        }
        for name in [
            "a (conflicted copy).txt",
            "a (conflicted copy of my notes).txt",
            "a (conflicted copy x2026-01-15 103000).txt",
            "a (conflicted copy añañañañaña).txt",
        ] {
            assert!(parse_conflict_name(name).is_none(), "{name}");
        }
    }

    // ---- find_conflicts -----------------------------------------------------

    /// Issue #423: what was thrown away is not listed again.
    #[test]
    fn copies_in_trash_folders_are_not_listed() {
        let dir = root();
        let name = "a (Nextcloud conflicted copy 2026-08-11).txt";
        for folder in [
            ".Trash-1000/files",
            ".Trash/1000/files",
            "share/Trash/files",
        ] {
            write(dir.path(), &format!("{folder}/{name}"));
        }
        write(dir.path(), &format!("Trash/{name}"));
        let home_trash = dir.path().join("share/Trash");
        let found = find_outside_trash(dir.path(), &empty_matcher(), &home_trash);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, dir.path().join("Trash").join(name));
    }

    #[test]
    fn finds_only_conflicted_copies() {
        let dir = root();
        write(dir.path(), "normal.txt");
        write(
            dir.path(),
            "report.pdf (Nextcloud conflicted copy 2026-08-11 09-30-00).pdf",
        );
        write(
            dir.path(),
            "docs/note (Nextcloud conflicted copy 2026-08-10).md",
        );
        let names = name_of(&find_conflicts(dir.path(), &empty_matcher()));
        assert_eq!(names.len(), 2);
        assert!(names.contains(
            &"report.pdf (Nextcloud conflicted copy 2026-08-11 09-30-00).pdf".to_string()
        ));
        assert!(names.contains(&"note (Nextcloud conflicted copy 2026-08-10).md".to_string()));
    }

    #[test]
    fn original_path_is_derived() {
        let dir = root();
        let name = "report (Nextcloud conflicted copy 2026-08-11 09-30-00).pdf";
        write(dir.path(), name);
        let conflicts = find_conflicts(dir.path(), &empty_matcher());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].original_name, "report.pdf");
        assert_eq!(conflicts[0].original_path, dir.path().join("report.pdf"));
        assert_eq!(conflicts[0].conflict_date, "2026-08-11 09-30-00");
    }

    #[test]
    fn original_name_keeps_a_doubled_extension() {
        let dir = root();
        write(dir.path(), "foto.jpg");
        write(dir.path(), "foto.jpg.jpg");
        let name = native_engine::engine::conflict_name(&dir.path().join("foto.jpg.jpg"))
            .expect("a valid name");
        write(dir.path(), &name);
        let conflicts = find_conflicts(dir.path(), &empty_matcher());
        assert_eq!(conflicts[0].original_path, dir.path().join("foto.jpg.jpg"));
    }

    #[test]
    fn doubled_extension_without_its_working_file() {
        let dir = root();
        write(dir.path(), "foto.jpg");
        let name = native_engine::engine::conflict_name(&dir.path().join("foto.jpg.jpg"))
            .expect("a valid name");
        write(dir.path(), &name);
        let conflicts = find_conflicts(dir.path(), &empty_matcher());
        assert_eq!(conflicts[0].original_path, dir.path().join("foto.jpg.jpg"));
    }

    #[test]
    fn empty_root_yields_no_conflicts() {
        assert!(find_conflicts(root().path(), &empty_matcher()).is_empty());
    }

    #[test]
    fn missing_root_yields_no_conflicts() {
        assert!(
            find_conflicts(Path::new("/nonexistent/conflict-root"), &empty_matcher()).is_empty()
        );
    }

    #[test]
    fn walk_skips_symlinks() {
        let dir = root();
        write(
            dir.path(),
            "real (Nextcloud conflicted copy 2026-08-11).txt",
        );
        let link = dir
            .path()
            .join("link (Nextcloud conflicted copy 2026-08-11).txt");
        let _ = std::os::unix::fs::symlink(
            dir.path()
                .join("real (Nextcloud conflicted copy 2026-08-11).txt"),
            &link,
        );
        let conflicts = find_conflicts(dir.path(), &empty_matcher());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].name(),
            "real (Nextcloud conflicted copy 2026-08-11).txt"
        );
    }

    #[test]
    fn excluded_names_are_skipped() {
        let dir = root();
        write(
            dir.path(),
            "draft.swp (Nextcloud conflicted copy 2026-08-11 09-30-00).swp",
        );
        write(
            dir.path(),
            "report.pdf (Nextcloud conflicted copy 2026-08-11 09-30-00).pdf",
        );
        let matcher = ExclusionMatcher::new(["*.swp"], true);
        let conflicts = find_conflicts(dir.path(), &matcher);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].name(),
            "report.pdf (Nextcloud conflicted copy 2026-08-11 09-30-00).pdf"
        );
    }

    #[test]
    fn results_are_sorted_by_name() {
        let dir = root();
        write(
            dir.path(),
            "zeta (Nextcloud conflicted copy 2026-08-11).txt",
        );
        write(
            dir.path(),
            "alpha (Nextcloud conflicted copy 2026-08-11).txt",
        );
        let names = name_of(&find_conflicts(dir.path(), &empty_matcher()));
        assert_eq!(names.len(), 2);
        assert!(names[0] < names[1]);
    }

    // ---- resolution ---------------------------------------------------------

    fn remove(path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn pair(dir: &Path) -> ConflictFile {
        let name = "report (Nextcloud conflicted copy 2026-08-11 09-30-00).pdf";
        fs::write(dir.join(name), "local-content").expect("write");
        fs::write(dir.join("report.pdf"), "server-content").expect("write");
        find_conflicts(dir, &empty_matcher()).remove(0)
    }

    #[test]
    fn discarding_accepts_a_missing_copy() {
        let dir = root();
        let conflict = pair(dir.path());
        fs::remove_file(&conflict.path).expect("remove");
        assert!(discard_copy(&conflict, &remove));
    }

    #[test]
    fn promoting_a_missing_copy_leaves_the_working_file() {
        let dir = root();
        let conflict = pair(dir.path());
        fs::remove_file(&conflict.path).expect("remove");
        assert!(!promote_copy(&conflict, &remove));
        assert_eq!(
            fs::read_to_string(&conflict.original_path).unwrap(),
            "server-content"
        );
    }

    #[test]
    fn a_failing_trash_changes_nothing() {
        let dir = root();
        let conflict = pair(dir.path());
        let broken = |_: &Path| Err(io::ErrorKind::Unsupported.into());
        for side in [Side::Local, Side::Remote] {
            assert_eq!(keep(side, std::slice::from_ref(&conflict), &broken), (0, 1));
        }
        assert_eq!(fs::read_to_string(&conflict.path).unwrap(), "local-content");
        assert_eq!(
            fs::read_to_string(&conflict.original_path).unwrap(),
            "server-content"
        );
    }

    /// A copy that looks like the working file gets its time moved so it is
    /// sent, and only when it does replace it.
    #[test]
    fn a_failing_trash_leaves_the_copy_time_alone() {
        let dir = root();
        let name = "a (Nextcloud conflicted copy 2026-08-11).txt";
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for file in [name, "a.txt"] {
            fs::write(dir.path().join(file), "same size").expect("write");
            fs::File::options()
                .write(true)
                .open(dir.path().join(file))
                .and_then(|file| file.set_modified(modified))
                .expect("set time");
        }
        let conflict = find_conflicts(dir.path(), &empty_matcher()).remove(0);
        let broken = |_: &Path| Err(io::ErrorKind::Unsupported.into());
        assert!(!promote_copy(&conflict, &broken));
        let after = fs::metadata(&conflict.path).unwrap().modified().unwrap();
        assert_eq!(after, modified);
    }

    #[test]
    fn older_copies_stay_when_the_newest_cannot_take_the_place() {
        let dir = root();
        for day in [11, 12] {
            write(
                dir.path(),
                &format!("a (Nextcloud conflicted copy 2026-08-{day}).txt"),
            );
        }
        fs::create_dir(dir.path().join("a.txt")).expect("mkdir");
        let conflicts = find_conflicts(dir.path(), &empty_matcher());
        assert_eq!(keep(Side::Local, &conflicts, &remove), (0, 1));
        assert_eq!(find_conflicts(dir.path(), &empty_matcher()).len(), 2);
    }

    /// Issue #424: a permanent deletion always leaves a version behind.
    #[test]
    fn nothing_is_deleted_for_good_unless_a_version_stays() {
        let dir = root();
        let [doomed, survivor, working] =
            ["doomed", "survivor", "working"].map(|name| dir.path().join(name));
        let broken = |_: &Path| Err(io::ErrorKind::Unsupported.into());
        for state in ["missing", "a symlink", "a folder"] {
            write(dir.path(), "doomed");
            match state {
                "a symlink" => std::os::unix::fs::symlink(&doomed, &survivor).expect("link"),
                "a folder" => fs::create_dir(&survivor).expect("mkdir"),
                _ => {}
            }
            assert!(
                delete_for_good(&doomed, &survivor, &working, &broken).is_err(),
                "{state}"
            );
            assert!(doomed.is_file(), "{state}");
            let _ = fs::remove_file(&survivor).or_else(|_| fs::remove_dir(&survivor));
        }
        assert!(delete_for_good(&doomed, &doomed, &working, &broken).is_err());
        assert!(doomed.is_file());

        write(dir.path(), "survivor");
        delete_for_good(&doomed, &survivor, &working, &broken).expect("deleted");
        assert!(!doomed.exists());
    }

    /// Issue #424: the rename replaces it, so it is never missing in between.
    #[test]
    fn the_working_file_is_left_for_the_rename() {
        let dir = root();
        write(dir.path(), "survivor");
        write(dir.path(), "working");
        let [survivor, working] = ["survivor", "working"].map(|name| dir.path().join(name));
        let broken = |_: &Path| Err(io::ErrorKind::Unsupported.into());
        delete_for_good(&working, &survivor, &working, &broken).expect("agreed");
        assert!(working.is_file());
    }

    #[test]
    fn a_directory_is_never_replaced() {
        let dir = root();
        let conflict = pair(dir.path());
        fs::remove_file(&conflict.original_path).expect("remove");
        fs::create_dir(&conflict.original_path).expect("mkdir");
        assert!(!promote_copy(&conflict, &remove));
        assert!(conflict.path.exists());
        assert!(conflict.original_path.is_dir());
    }

    // ---- helpers ------------------------------------------------------------

    #[test]
    fn conflict_iso_date_normalizes_separators() {
        assert_eq!(
            conflict_iso_date("2026-08-11 23-45-12"),
            "2026-08-11T23-45-12"
        );
        assert_eq!(conflict_iso_date(" 2026-08-11 "), "2026-08-11");
    }

    #[test]
    fn describe_modified_formats_a_valid_timestamp() {
        let rendered = describe_modified(0.0);
        assert!(!rendered.is_empty());
        assert!(rendered.contains(':'));
    }

    #[test]
    fn describe_modified_is_empty_outside_range() {
        // `f64::INFINITY as i64` saturates to `i64::MAX`, which GDateTime
        // cannot represent (the Python raises OverflowError for the same
        // input).
        assert!(describe_modified(f64::INFINITY).is_empty());
    }

    // ---- ConflictIndex (issue #302) ----------------------------------------

    #[test]
    fn index_lists_the_copies_of_one_path() {
        let dir = root();
        write(
            dir.path(),
            "report (Nextcloud conflicted copy 2026-08-11 09-30-00).pdf",
        );
        write(
            dir.path(),
            "other (Nextcloud conflicted copy 2026-08-11).txt",
        );
        write(dir.path(), "report.pdf.txt");
        let index = ConflictIndex::new(dir.path());
        let copies = index.copies("report.pdf");
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].original_name, "report.pdf");
        assert_eq!(copies[0].original_path, dir.path().join("report.pdf"));
    }

    #[test]
    fn index_returns_the_newest_copy_first() {
        let dir = root();
        write(
            dir.path(),
            "notes (Nextcloud conflicted copy 2026-08-11).txt",
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        write(
            dir.path(),
            "notes (Nextcloud conflicted copy 2026-08-12).txt",
        );
        let index = ConflictIndex::new(dir.path());
        let copies = index.copies("notes.txt");
        assert_eq!(copies.len(), 2);
        assert_eq!(copies[0].conflict_date, "2026-08-12");
        assert_eq!(copies[1].conflict_date, "2026-08-11");
    }

    #[test]
    fn index_follows_nested_paths() {
        let dir = root();
        write(
            dir.path(),
            "docs/deep/report (Nextcloud conflicted copy 2026-08-11).pdf",
        );
        let index = ConflictIndex::new(dir.path());
        assert_eq!(index.copies("docs/deep/report.pdf").len(), 1);
        assert!(index.copies("report.pdf").is_empty());
    }

    #[test]
    fn index_is_empty_for_unknown_paths_and_missing_folders() {
        let dir = root();
        let index = ConflictIndex::new(dir.path());
        assert!(index.copies("nothing.txt").is_empty());
        assert!(index.copies("gone/away.txt").is_empty());
        assert!(index.copies("").is_empty());
    }

    #[test]
    fn description_mentions_both_names() {
        let dir = root();
        let name = "report.pdf (Nextcloud conflicted copy 2026-08-11 09-30-00).pdf";
        write(dir.path(), name);
        let conflicts = find_conflicts(dir.path(), &empty_matcher());
        let description = conflicts[0].description();
        assert!(description.contains("report.pdf"));
        assert!(description.contains(name));
    }
}

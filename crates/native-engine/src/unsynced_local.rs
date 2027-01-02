//! Local files and folders whose name cannot travel to the server (#451): a
//! name that is not UTF-8, which WebDAV has no way to write, and one with a
//! backslash, which both servers and the other systems take for a separator.
//!
//! They are left out of the sync but they exist. A synchronized file that got
//! such a name must not be read as deleted.

use crate::db::DbEntry;
use crate::reconcile::Action;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Whether a file or folder with this name can be synchronized.
pub fn can_travel(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| !name.contains('\\'))
}

/// What identifies a file or folder whatever its name is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trace {
    pub is_dir: bool,
    pub inode: u64,
    pub size: u64,
    pub mtime: i64,
}

/// An entry that is left out because of its own name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unsynced {
    /// Its path in a form that can be shown.
    pub shown: String,
    /// The entry itself first, then everything below it.
    pub traces: Vec<Trace>,
}

impl Unsynced {
    /// Changes when the user has to be told again. What happens inside a
    /// folder does not count, and neither does its date, which moves with it.
    fn version(&self) -> String {
        let own = &self.traces[0];
        let version = if own.is_dir {
            format!("{}|dir|{}", self.shown, own.inode)
        } else {
            format!("{}|{}|{}", self.shown, own.size, own.mtime)
        };
        crate::transfer::sha1_hex_bytes(version.as_bytes())[..16].to_string()
    }
}

/// `path` with every byte that is not text as `\xF1`, and line breaks and the
/// like escaped, so that it fits in one line of the activity log.
pub(crate) fn shown(path: &Path) -> String {
    let mut text = String::new();
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            if c.is_control() {
                text.extend(c.escape_default());
            } else {
                text.push(c);
            }
        }
        for byte in chunk.invalid() {
            text.push_str(&format!("\\x{byte:02X}"));
        }
    }
    text
}

/// The paths of `journal` that are still here under a name that cannot travel.
///
/// The inode is enough, because the file may have been edited since. A copy
/// has one the journal does not know, so then the same size and date count. A
/// folder is here with everything that was in it. In doubt the server keeps
/// its file: the user is told about the name, and a deletion that was meant is
/// applied once that entry is renamed or gone.
pub fn still_here<'a>(
    traces: impl IntoIterator<Item = &'a Trace>,
    journal: &BTreeMap<&str, &DbEntry>,
) -> BTreeSet<String> {
    let known: HashSet<u64> = journal.values().map(|row| row.inode).collect();
    let mut inodes = HashSet::new();
    let mut versions = HashSet::new();
    for trace in traces {
        if trace.inode != 0 {
            inodes.insert((trace.is_dir, trace.inode));
        }
        if !trace.is_dir && trace.size > 0 && !known.contains(&trace.inode) {
            versions.insert((trace.size, trace.mtime));
        }
    }
    let mut here = BTreeSet::new();
    let mut folders_here: HashSet<&str> = HashSet::new();
    // The journal is sorted, so a folder comes before what is in it.
    for (path, row) in journal {
        let same = inodes.contains(&(row.is_dir, row.inode))
            || (!row.is_dir && versions.contains(&(row.size, row.mtime)));
        if same || ancestors(path).any(|dir| folders_here.contains(dir)) {
            if row.is_dir {
                folders_here.insert(path);
            }
            here.insert(path.to_string());
        }
    }
    here
}

/// Takes out of `plan` the server deletions of what is still here under a name
/// that cannot travel, and of the folders above it. Tells how many they were.
pub(crate) fn hold_deletions(
    plan: Vec<Action>,
    unsynced: &[Unsynced],
    journal: &BTreeMap<&str, &DbEntry>,
) -> (Vec<Action>, usize) {
    if unsynced.is_empty() {
        return (plan, 0);
    }
    let here = still_here(unsynced.iter().flat_map(|u| &u.traces), journal);
    let above: HashSet<&str> = here.iter().flat_map(|path| ancestors(path)).collect();
    let before = plan.len();
    let plan: Vec<Action> = plan
        .into_iter()
        .filter(|action| match action {
            Action::DeleteRemote { rel } => !here.contains(rel) && !above.contains(rel.as_str()),
            _ => true,
        })
        .collect();
    let held = before - plan.len();
    (plan, held)
}

fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(end, _)| &path[..end])
}

/// The entries the user has not been told about, and what to store so that the
/// next run does not repeat them. `told` is what the last run stored.
pub(crate) fn news(unsynced: &[Unsynced], told: &str) -> (Vec<String>, String) {
    let told: HashSet<&str> = told.split(' ').collect();
    let mut names = Vec::new();
    let mut versions = Vec::new();
    for entry in unsynced {
        let version = entry.version();
        if !told.contains(version.as_str()) {
            names.push(entry.shown.clone());
        }
        versions.push(version);
    }
    (names, versions.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_shown_in_one_readable_line() {
        let show = |bytes: &[u8]| shown(Path::new(OsStr::from_bytes(bytes)));
        assert_eq!(
            show(b"fotos/a\xf1o \xff\xfe.jpg"),
            "fotos/a\\xF1o \\xFF\\xFE.jpg"
        );
        assert_eq!(show("año\n\u{1b}[1m".as_bytes()), "año\\n\\u{1b}[1m");
        assert_eq!(show(b"a\\b"), "a\\b");
    }

    #[test]
    fn only_text_without_backslashes_can_travel() {
        for (name, can) in [
            (&b"a.txt"[..], true),
            ("año \u{fffd}".as_bytes(), true),
            (b"a\xf1o", false),
            (b"a\\b", false),
        ] {
            assert_eq!(can_travel(OsStr::from_bytes(name)), can, "{name:?}");
        }
    }
}

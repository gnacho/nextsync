//! The one rule for what is out of the sync (#384). The engine applies it to
//! the local scan, the listing and the journal, and the application to every
//! scan of its own, so that none of them takes for a deletion what another one
//! does not look at.
//!
//! Names that cannot be written on the server are another matter: those files
//! count as left behind, not as unwanted (see [`crate::unsynced_local`]).

/// Changes with the rule itself, so that a journal written under another one
/// is not trusted to say what is on the server.
const VERSION: u32 = 1;

/// The filters of a synchronized folder.
#[derive(Debug, Clone, Copy)]
pub struct Scope<'a> {
    pub sync_hidden_files: bool,
    pub patterns: &'a [String],
}

impl Scope<'_> {
    /// Whether `rel`, a path relative to the synchronized folder, is out of the
    /// sync. What is in a folder that is out is out too: the journal and the
    /// server still name it, and it must not look deleted here (#271).
    pub fn excludes(&self, rel: &str, is_dir: bool) -> bool {
        let rel = rel.trim_end_matches('/');
        let mut start = 0;
        loop {
            let end = rel[start..].find('/').map(|at| start + at);
            let name = &rel[start..end.unwrap_or(rel.len())];
            let path = &rel[..end.unwrap_or(rel.len())];
            if self.excludes_entry(path, name, is_dir || end.is_some()) {
                return true;
            }
            match end {
                Some(end) => start = end + 1,
                None => return false,
            }
        }
    }

    fn excludes_entry(&self, path: &str, name: &str, is_dir: bool) -> bool {
        name == STATE_FOLDER
            || (!is_dir && (is_download_artefact(name) || is_sync_database_name(name)))
            || (!self.sync_hidden_files && name.starts_with('.') && name != ".")
            || self.patterns.iter().any(|pattern| {
                // `Cache/` only means folders, and any other slash a path.
                let (wanted, only_folders) = match pattern.strip_suffix('/') {
                    Some(wanted) => (wanted, true),
                    None => (pattern.as_str(), false),
                };
                let value = if wanted.contains('/') { path } else { name };
                (is_dir || !only_folders) && matches_pattern(wanted, value)
            })
    }

    /// Changes whenever these filters may leave out something else.
    pub fn fingerprint(&self) -> String {
        let mut patterns: Vec<&str> = self.patterns.iter().map(String::as_str).collect();
        patterns.sort_unstable();
        patterns.dedup();
        format!("{VERSION} {} {patterns:?}", self.sync_hidden_files)
    }
}

const STATE_FOLDER: &str = ".nextsync";

/// Whether `rel` is the state folder of a synchronized folder, or something in
/// it. Any depth counts: a folder configured inside this one has its own
/// journal, which must never travel with the files (issue #428).
pub(crate) fn in_state_folder(rel: &str) -> bool {
    rel.split('/').any(|segment| segment == STATE_FOLDER)
}

/// What a download leaves next to its target while it lasts (issue #272): a
/// part file, its range bookkeeping and its version marker.
fn is_download_artefact(name: &str) -> bool {
    [".part", ".part.ranges", ".part.etag"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

/// Whether a file name is a `nextcloudcmd` journal database: `.sync_<hex>.db`,
/// the older `._sync_<hex>.db`, or one of their SQLite side files. Anything
/// looser would match the user's own databases, like `sync_clients.db`.
pub fn is_sync_database_name(name: &str) -> bool {
    let Some(tail) = name
        .strip_prefix(".sync_")
        .or_else(|| name.strip_prefix("._sync_"))
    else {
        return false;
    };
    let Some((id, suffix)) = tail.split_once(".db") else {
        return false;
    };
    !id.is_empty()
        && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && matches!(suffix, "" | "-wal" | "-shm" | "-journal")
}

/// Case-sensitive glob match over bytes, replicating the subset of
/// `fnmatch.fnmatchcase` a pattern can contain (`*`, `?` and
/// `[...]` character classes with `!` negation and ranges). A `[` without a
/// closing `]` is treated as a literal character, like fnmatch does.
pub fn matches_pattern(pattern: &str, value: &str) -> bool {
    let (pattern, text) = (pattern.as_bytes(), value.as_bytes());
    let mut p = 0;
    let mut t = 0;
    // Backtracking positions: when a `*` stops matching we retry with the
    // star consuming one more byte of text (`t = ++star_t`, `p = star_p + 1`).
    let mut star_p = usize::MAX;
    let mut star_t = 0;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'[' {
            match match_class(pattern, p, text[t]) {
                Some((next, matched)) => {
                    if matched {
                        p = next;
                        t += 1;
                    } else if !backtrack(&mut p, &mut t, &mut star_p, &mut star_t) {
                        return false;
                    }
                }
                None => {
                    // Unclosed class: `[` is a literal.
                    if !backtrack(&mut p, &mut t, &mut star_p, &mut star_t) {
                        return false;
                    }
                }
            }
        } else if p < pattern.len() && pattern[p] == b'*' {
            star_p = p;
            star_t = t;
            p += 1;
        } else if !backtrack(&mut p, &mut t, &mut star_p, &mut star_t) {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// Let the most recent `*` consume one more text byte. Returns `false` when
/// there is no star to fall back to.
fn backtrack(p: &mut usize, t: &mut usize, star_p: &mut usize, star_t: &mut usize) -> bool {
    if *star_p == usize::MAX {
        return false;
    }
    *star_t += 1;
    *t = *star_t;
    *p = *star_p + 1;
    true
}

/// Try to parse the character class starting at `pattern[start]` (`[`), which
/// must match byte `text_byte`. Returns the position just past the class and
/// whether it matched, or `None` when the class is unterminated.
fn match_class(pattern: &[u8], start: usize, text_byte: u8) -> Option<(usize, bool)> {
    let mut p = start + 1;
    let negated = p < pattern.len() && (pattern[p] == b'!' || pattern[p] == b'^');
    if negated {
        p += 1;
    }
    let mut matched = false;
    let mut first = true;
    loop {
        if p >= pattern.len() {
            return None;
        }
        let byte = pattern[p];
        if byte == b']' && !first {
            break;
        }
        first = false;
        if p + 2 < pattern.len() && pattern[p + 1] == b'-' && pattern[p + 2] != b']' {
            let lo = byte;
            let hi = pattern[p + 2];
            if lo <= text_byte && text_byte <= hi {
                matched = true;
            }
            p += 3;
        } else {
            if byte == text_byte {
                matched = true;
            }
            p += 1;
        }
    }
    Some((p + 1, if negated { !matched } else { matched }))
}

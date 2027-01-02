//! Persistent sync journal.

use crate::unsynced_local::{Memory, MEMORY};
use crate::{Error, Result};
use rusqlite::{params, Connection, ErrorCode, OpenFlags, Row};
use std::collections::{btree_map, BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 3;

/// `meta` key naming the remote folder the journal describes (#371).
const IDENTITY: &str = "identity";

/// `meta` key with the server's id of the user the journal was made with
/// (#396). Older versions leave it alone.
const USER_ID: &str = "user_id";

/// `meta` key with the time of the last full check (#467).
const CHECKED: &str = "checked";

/// `meta` key that is there from a rebuild until a run reconciles everything.
/// Holds what to tell the user, and nothing once that was said.
const REBUILT: &str = "rebuilt";

/// Suffix of the file next to the journal that names the remote folder of the
/// last finished run (#485).
const SYNCED: &str = ".synced";

/// What to tell the user about a journal that lost everything.
const EMPTY: &str = "the synchronization history was lost and has been started again. \
                     Files deleted recently may come back";

/// Every open pays for `quick_check`, which finds an index with missing or
/// extra rows. `integrity_check` also compares their contents but takes ten
/// times longer, a second for 100,000 rows, so a run does it once a day.
const FULL_CHECK_SECONDS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbEntry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub etag: String,
    pub fileid: Option<String>,
    pub inode: u64,
}

/// A version of a file that was sent to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
    pub sha1: String,
}

fn read_sent(r: &Row) -> rusqlite::Result<Sent> {
    Ok(Sent {
        path: r.get(0)?,
        size: r.get::<_, i64>(1)? as u64,
        mtime: r.get(2)?,
        sha1: r.get(3)?,
    })
}

pub struct StateDb {
    conn: Connection,
}

impl StateDb {
    /// Open a journal, rebuilding it first when it is damaged (#467).
    pub fn open(path: &Path) -> Result<Self> {
        Self::prepare(sound(connect(path)?, path, false)?)
    }

    /// Rebuild a journal if the full check finds damage. For when an operation
    /// failed because of it: [`Self::open`] may see nothing wrong (#467).
    pub fn repair(path: &Path) -> Result<()> {
        sound(connect(path)?, path, true).map(drop)
    }

    /// Open a journal without checking it, for the thread that draws the
    /// window: the check takes a tenth of a second for 100,000 rows, and a
    /// rebuild far longer. Only for [`Self::forget`] and
    /// [`Self::forget_missing`], which fail on a damaged journal.
    pub fn open_unchecked(path: &Path) -> Result<Self> {
        Self::prepare(Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?)
    }

    /// As [`Self::open`], with the full check when it is due.
    fn open_for_run(path: &Path) -> Result<Self> {
        let conn = connect(path)?;
        let full = full_check_due(&conn);
        let db = Self::prepare(sound(conn, path, full)?)?;
        if full {
            db.set_meta(CHECKED, &crate::http::now_epoch().to_string())?;
        }
        Ok(db)
    }

    /// As [`Self::open`], but what a damaged journal still holds goes to memory.
    fn open_for_dry_run(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Self::prepare(Connection::open_in_memory()?);
        }
        let conn = connect(path)?;
        if damage(&conn, false)?.is_none() {
            return Self::prepare(conn);
        }
        let salvage = Salvage::read(&conn).map_err(|e| beyond_repair(path, e))?;
        let db = Self::prepare(Connection::open_in_memory()?)?;
        salvage.write(&db)?;
        Ok(db)
    }

    /// Open the journal of the remote folder `identity` names. A journal of
    /// another one is set aside and an empty one takes its place, which makes
    /// this a first sync: read as history of this remote, it would delete and
    /// overwrite local files (#371).
    ///
    /// Journals written before the identity existed cannot be checked. The app
    /// sets them aside when a folder is added, so the ones that get here belong
    /// to a folder that was already configured, and are adopted.
    ///
    /// An empty or missing journal, of a folder that has finished a run with
    /// this remote, lost its history: it starts again as a rebuilt one (#485).
    /// Whoever wants a folder to start over uses [`set_aside`].
    ///
    /// A dry run changes nothing: it plans against an empty journal instead.
    pub fn open_for(path: &Path, identity: &str, dry_run: bool) -> Result<Self> {
        let mark = with_suffix(path, SYNCED);
        let db = if dry_run {
            Self::open_for_dry_run(path)?
        } else {
            Self::open_for_run(path)?
        };
        match db.get_meta(IDENTITY)? {
            Some(stored) if stored == identity => return Ok(db),
            Some(_) => {}
            None => {
                let lost = db.count()? == 0
                    && std::fs::read_to_string(&mark).is_ok_and(|synced| synced == identity);
                let db = match (lost, dry_run) {
                    (false, true) => return Ok(db),
                    (true, true) => Self::prepare(Connection::open_in_memory()?)?,
                    (_, false) => db,
                };
                let tx = db.conn.unchecked_transaction()?;
                if lost {
                    db.set_meta(REBUILT, EMPTY)?;
                }
                db.set_meta(IDENTITY, identity)?;
                tx.commit()?;
                if lost {
                    eprintln!("{} was empty or missing: starting again", path.display());
                }
                return Ok(db);
            }
        }
        drop(db);
        if dry_run {
            return Self::prepare(Connection::open_in_memory()?);
        }
        set_aside(path)?;
        eprintln!(
            "{} belongs to another remote folder: set aside, starting with a first sync",
            path.display()
        );
        Self::open_for(path, identity, dry_run)
    }

    /// Leave a mark next to the journal that this folder has finished a run, so
    /// that an empty journal is not taken for a first sync later (#485). It is
    /// a file of its own, safely on disk and not written again, so what empties
    /// the journal does not reach it. It moves along with the folder.
    pub fn mark_synced(path: &Path, identity: &str) -> Result<()> {
        let mark = with_suffix(path, SYNCED);
        if std::fs::read_to_string(&mark).is_ok_and(|synced| synced == identity) {
            return Ok(());
        }
        let fresh = with_suffix(&mark, ".new");
        remove_if_present(&fresh)?;
        create_like(&fresh, path)?;
        std::fs::write(&fresh, identity)?;
        std::fs::File::open(&fresh)?.sync_all()?;
        std::fs::rename(&fresh, &mark)?;
        sync_parent(&mark);
        Ok(())
    }

    /// Keep the user the journal is of, unless it says one already.
    pub(crate) fn adopt_user(&self, id: &str) -> Result<()> {
        if self.get_meta(USER_ID)?.is_none() {
            self.set_meta(USER_ID, id)?;
        }
        Ok(())
    }

    fn prepare(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version < SCHEMA_VERSION {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS entries(
                    path TEXT PRIMARY KEY,
                    is_dir INTEGER NOT NULL,
                    size INTEGER NOT NULL,
                    mtime INTEGER NOT NULL,
                    etag TEXT NOT NULL,
                    fileid TEXT,
                    inode INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )?;
            // Version 2 journaled files that failed to download as if they were
            // on disk (inode 0), and marked their directories as up to date.
            // Forget those rows, or the next run deletes the files from the
            // server, and list every directory once more (#355).
            conn.execute_batch(
                "DELETE FROM entries WHERE inode = 0;
                UPDATE entries SET etag = '' WHERE is_dir = 1;
                DELETE FROM meta WHERE key = 'root_etag';",
            )?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        // Retry blacklist: a transfer that keeps failing must not be retried
        // on every single run, or it burns the whole pass. The official engine
        // blacklists an item after three consecutive errors
        // (nc-desktop src/libsync/syncengine.cpp, checkErrorBlacklisting).
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS failures(
                path TEXT PRIMARY KEY,
                signature TEXT NOT NULL,
                attempts INTEGER NOT NULL,
                last_error TEXT NOT NULL,
                at INTEGER NOT NULL
            );",
        )?;
        // Files the server accepted and may still take back, each with its
        // entry. Older versions leave the table alone, and without it there is
        // just nothing to confirm, so the version stays as it is (#383).
        // The other one has what was sent and has no entry yet, so that the
        // contents on the server can tell whether it arrived (#382).
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS uploads(path TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS sent(
                path TEXT PRIMARY KEY,
                size INTEGER NOT NULL,
                mtime INTEGER NOT NULL,
                sha1 TEXT NOT NULL
            );",
        )?;
        Ok(Self { conn })
    }

    pub fn load_all(&self) -> Result<Vec<DbEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, is_dir, size, mtime, etag, fileid, inode FROM entries ORDER BY path",
        )?;
        let rows = stmt.query_map([], read_entry)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn entry(&self, path: &str) -> Result<Option<DbEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT path, is_dir, size, mtime, etag, fileid, inode FROM entries WHERE path = ?1",
        )?;
        let mut rows = stmt.query(params![path])?;
        Ok(match rows.next()? {
            Some(r) => Some(read_entry(r)?),
            None => None,
        })
    }

    pub fn upsert(&self, e: &DbEntry) -> Result<()> {
        self.conn.execute(
            "INSERT INTO entries(path,is_dir,size,mtime,etag,fileid,inode)
             VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(path) DO UPDATE SET is_dir=?2,size=?3,mtime=?4,etag=?5,fileid=?6,inode=?7",
            params![
                e.path,
                e.is_dir as i64,
                e.size as i64,
                e.mtime,
                e.etag,
                e.fileid,
                e.inode as i64
            ],
        )?;
        Ok(())
    }

    pub fn etag(&self, path: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT etag FROM entries WHERE path = ?1")?;
        let mut rows = stmt.query(params![path])?;
        Ok(match rows.next()? {
            Some(row) => Some(row.get(0)?),
            None => None,
        })
    }

    pub fn set_etag(&self, path: &str, etag: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE entries SET etag = ?2 WHERE path = ?1",
            params![path, etag],
        )?;
        Ok(())
    }

    pub fn remove(&self, path: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM entries WHERE path = ?1", params![path])?;
        self.forget_sent(path)?;
        self.confirm_upload(path)
    }

    /// An upload to confirm goes along: the server can still take it back
    /// under its new name.
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for table in ["entries", "uploads"] {
            tx.execute(
                &format!("UPDATE OR REPLACE {table} SET path = ?2 WHERE path = ?1"),
                params![from, to],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        self.conn
            .execute_batch("DELETE FROM entries; DELETE FROM uploads; DELETE FROM sent;")?;
        Ok(())
    }

    /// Forget every entry that is no longer on disk below `root`, so the next
    /// run downloads it instead of deleting it from the server. Returns how
    /// many went. The rest of the journal stays: without it, a local edit that
    /// was not uploaded yet would come back as a conflict.
    ///
    /// Directories lose their ETags too. While those match, the engine takes
    /// the server's tree from the journal and would never see what is missing.
    ///
    /// The failures go as well, all of them: a file that never arrived has no
    /// entry, and the next run would still skip it.
    ///
    /// Fails without changing anything when a symbolic link took the place of
    /// an entry: symbolic links are not synchronized.
    pub fn forget_missing(&self, root: &Path) -> Result<usize> {
        let mut directories = HashMap::new();
        let mut missing = Vec::new();
        for (rowid, path) in self.rows()? {
            if !on_disk(root, &path, &mut directories)? {
                missing.push((rowid, path));
            }
        }
        let tx = self.conn.unchecked_transaction()?;
        self.forget_rows(&missing)?;
        tx.execute("DELETE FROM failures", [])?;
        tx.commit()?;
        Ok(missing.len())
    }

    /// Forget `paths`, all of them or none, so the next run takes whatever it
    /// finds there as new. Directories lose their ETags, as in
    /// [`Self::forget_missing`].
    pub fn forget(&self, paths: &[String]) -> Result<()> {
        let mut rows = self.rows()?;
        let paths: BTreeSet<&String> = paths.iter().collect();
        rows.retain(|(_, path)| paths.contains(path));
        let tx = self.conn.unchecked_transaction()?;
        for path in paths {
            self.clear_failure(path)?;
        }
        self.forget_rows(&rows)?;
        tx.commit()?;
        Ok(())
    }

    /// Every row and its path, from the table itself. A row the index misses
    /// must not be skipped: a rebuild would bring it back, and its file would
    /// be deleted on the server (#467).
    fn rows(&self) -> Result<Vec<(i64, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT rowid, path FROM entries NOT INDEXED")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deleting by rowid, SQLite fails if the index does not have the row.
    fn forget_rows(&self, rows: &[(i64, String)]) -> Result<()> {
        for (rowid, path) in rows {
            self.conn
                .execute("DELETE FROM entries WHERE rowid = ?1", params![rowid])?;
            self.forget_sent(path)?;
            self.confirm_upload(path)?;
            self.clear_failure(path)?;
        }
        self.conn
            .execute("UPDATE entries SET etag = '' WHERE is_dir = 1", [])?;
        self.conn
            .execute("DELETE FROM meta WHERE key = 'root_etag'", [])?;
        Ok(())
    }

    pub fn count(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare("SELECT value FROM meta WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        Ok(match rows.next()? {
            Some(r) => Some(r.get(0)?),
            None => None,
        })
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=?2",
            params![key, value],
        )?;
        Ok(())
    }

    /// Whether the journal was rebuilt and no run has reconciled everything
    /// since. Until then a row may be missing that would say which side changed.
    pub fn recovering(&self) -> Result<bool> {
        Ok(self.get_meta(REBUILT)?.is_some())
    }

    /// The paths a local name that cannot travel keeps on the server (#451).
    pub fn held_by_local_name(&self) -> Result<Memory> {
        let stored = self.get_meta(MEMORY)?;
        Ok(Memory::read(stored.as_deref(), self.recovering()?))
    }

    pub fn hold_by_local_name(&self, memory: &Memory) -> Result<()> {
        let text = memory.text()?;
        if self.get_meta(MEMORY)?.as_ref() != Some(&text) {
            self.set_meta(MEMORY, &text)?;
        }
        Ok(())
    }

    /// What to tell the user about a rebuild, once. `reconciled` ends the
    /// recovery.
    pub fn take_rebuilt(&self, reconciled: bool) -> Result<Option<String>> {
        let Some(notice) = self.get_meta(REBUILT)? else {
            return Ok(None);
        };
        if reconciled {
            self.conn
                .execute("DELETE FROM meta WHERE key = ?1", params![REBUILT])?;
        } else if !notice.is_empty() {
            self.set_meta(REBUILT, "")?;
        }
        Ok(Some(notice).filter(|notice| !notice.is_empty()))
    }

    /// Remember a directory the server deleted that stayed on disk. While it
    /// holds nothing to upload, it must not be created on the server again.
    pub fn keep_dir(&self, path: &str) -> Result<()> {
        self.set_meta(&format!("kept:{path}"), "")
    }

    pub fn kept_dirs(&self) -> Result<BTreeSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT substr(key, 6) FROM meta WHERE key LIKE 'kept:%'")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        let mut out = BTreeSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    pub fn forget_kept_dir(&self, path: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM meta WHERE key = ?1",
            params![format!("kept:{path}")],
        )?;
        Ok(())
    }

    /// How many runs in a row this version of `path` failed, and when it last
    /// did. `None` when it has no failures, or only those of another version.
    pub fn failure(&self, path: &str, signature: &str) -> Result<Option<(u32, i64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT attempts, at FROM failures WHERE path = ?1 AND signature = ?2")?;
        let mut rows = stmt.query(params![path, signature])?;
        match rows.next()? {
            Some(row) => {
                let attempts: i64 = row.get(0)?;
                Ok(Some((attempts.max(0) as u32, row.get(1)?)))
            }
            None => Ok(None),
        }
    }

    pub fn record_failure(&self, path: &str, signature: &str, error: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO failures(path, signature, attempts, last_error, at)
             VALUES(?1, ?2, 1, ?3, ?4)
             ON CONFLICT(path) DO UPDATE SET
                attempts = CASE WHEN failures.signature = ?2 THEN failures.attempts + 1 ELSE 1 END,
                signature = ?2,
                last_error = ?3,
                at = ?4",
            params![path, signature, error, crate::http::now_epoch()],
        )?;
        Ok(())
    }

    /// Journal a file the server accepted, with the ETag it has there. Unless
    /// it is `confirmed`, the server may still take it back (#383).
    pub fn record_upload(&self, entry: &DbEntry, confirmed: bool) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.upsert(entry)?;
        self.forget_sent(&entry.path)?;
        if confirmed {
            self.confirm_upload(&entry.path)?;
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO uploads(path) VALUES(?1)",
                params![entry.path],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Note what is about to be sent. It proves nothing by itself: the server
    /// has it only if the contents there have the same SHA-1 (#382).
    pub fn note_sent(&self, sent: &Sent) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sent(path, size, mtime, sha1) VALUES(?1, ?2, ?3, ?4)",
            params![sent.path, sent.size as i64, sent.mtime, sent.sha1],
        )?;
        Ok(())
    }

    /// What was sent and may or may not have arrived.
    pub fn sent(&self) -> Result<Vec<Sent>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, size, mtime, sha1 FROM sent")?;
        let sent = stmt.query_map([], read_sent)?;
        Ok(sent.collect::<rusqlite::Result<_>>()?)
    }

    pub fn forget_sent(&self, path: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM sent WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// The accepted uploads the server may still take back.
    pub fn unconfirmed_uploads(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT path FROM uploads")?;
        let paths = stmt.query_map([], |r| r.get(0))?;
        Ok(paths.collect::<rusqlite::Result<_>>()?)
    }

    pub fn confirm_upload(&self, path: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM uploads WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// The old names of the remote renames that failed.
    pub fn failed_moves(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT path FROM failures
             WHERE signature GLOB 'move:*' OR signature GLOB 'refused:*'",
        )?;
        let paths = stmt.query_map([], |row| row.get(0))?;
        Ok(paths.collect::<rusqlite::Result<_>>()?)
    }

    pub fn clear_failure(&self, path: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM failures WHERE path = ?1", params![path])?;
        Ok(())
    }
}

/// The first seven columns of `entries`.
fn read_entry(r: &Row) -> rusqlite::Result<DbEntry> {
    Ok(DbEntry {
        path: r.get(0)?,
        is_dir: r.get::<_, i64>(1)? != 0,
        size: r.get::<_, i64>(2)? as u64,
        mtime: r.get(3)?,
        etag: r.get(4)?,
        fileid: r.get(5)?,
        inode: r.get::<_, i64>(6)? as u64,
    })
}

/// The entries of a journal, one for each path, without checking, changing or
/// rebuilding it. Read from the table itself, so an index that does not match
/// hides nothing. For the thread that draws the window.
pub fn peek(path: &Path) -> Result<Vec<DbEntry>> {
    // Not read-only: the last one to close it could not remove the `-wal`.
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "query_only", "ON")?;
    // Without the files of an old version that never arrived, as in `prepare`.
    let mut stmt = conn.prepare(
        "SELECT path, is_dir, size, mtime, etag, fileid, inode FROM entries NOT INDEXED
         WHERE inode != 0 OR (SELECT user_version FROM pragma_user_version) >= ?1
         ORDER BY rowid",
    )?;
    let mut entries = BTreeMap::new();
    for entry in stmt.query_map([SCHEMA_VERSION], read_entry)? {
        let entry = entry?;
        entries.insert(entry.path.clone(), entry);
    }
    Ok(entries.into_values().collect())
}

/// What [`StateDb::held_by_local_name`] returns, read as in [`peek`].
pub fn peek_held_by_local_name(path: &Path) -> Result<Memory> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "query_only", "ON")?;
    StateDb { conn }.held_by_local_name()
}

/// The user of the server whose files the journal at `path` describes, `None`
/// when it does not say. Neither does one of another `account`, as
/// [`crate::account_identity`] names it: the folder changed hands on purpose
/// (#371). Like [`peek`], it changes nothing and reads a damaged journal too.
pub fn user_of(path: &Path, provider: crate::Provider, account: &str) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "query_only", "ON")?;
    let (mut identity, mut user) = (None, None);
    let read = scan(
        &conn,
        "SELECT key, value FROM meta NOT INDEXED WHERE key IN ('identity', 'user_id')",
        |r| {
            if let (Ok(key), Ok(value)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                let found = if key == IDENTITY {
                    &mut identity
                } else {
                    &mut user
                };
                *found = Some(value);
            }
        },
    );
    match read {
        Ok(_) => {}
        // An empty file has no tables yet.
        Err(Error::Db(e)) if e.sqlite_error_code() == Some(ErrorCode::Unknown) => {}
        Err(e) => return Err(e),
    }
    let account = format!("{}\n{account}\n", provider.as_str());
    Ok(user.filter(|_| identity.is_none_or(|stored| stored.starts_with(&account))))
}

fn connect(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(Connection::open(path)?)
}

fn full_check_due(conn: &Connection) -> bool {
    let last = conn
        .query_row(
            "SELECT value FROM meta NOT INDEXED WHERE key = ?1",
            params![CHECKED],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|at| at.parse::<i64>().ok());
    !last.is_some_and(|at| (0..FULL_CHECK_SECONDS).contains(&(crate::http::now_epoch() - at)))
}

/// Whether SQLite says the file itself is wrong. A busy, full or failing disk
/// says nothing about the journal.
pub(crate) fn is_damage(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// The first problem SQLite finds in the file, if any.
fn damage(conn: &Connection, full: bool) -> Result<Option<String>> {
    let check = if full {
        "PRAGMA integrity_check(1)"
    } else {
        "PRAGMA quick_check(1)"
    };
    match conn.query_row(check, [], |r| r.get::<_, String>(0)) {
        Ok(answer) if answer == "ok" => Ok(None),
        Ok(problem) => Ok(Some(problem)),
        Err(e) if is_damage(&e) => Ok(Some(e.to_string())),
        Err(e) => Err(e.into()),
    }
}

/// `conn`, or a connection to the journal that replaces it when it is damaged.
/// Nothing may be written before this: with an index that does not match its
/// table, updating a row adds a second one.
fn sound(conn: Connection, path: &Path, full: bool) -> Result<Connection> {
    if damage(&conn, full)?.is_none() {
        return Ok(conn);
    }
    drop(conn);
    rebuild(path, full).map_err(|e| beyond_repair(path, e))?;
    Ok(Connection::open(path)?)
}

/// An empty journal would take the place of one that cannot be read without
/// deleting anything, but what was deleted on one side would come back and
/// what changed on one side would become a conflict. That is for the user to
/// decide, so the run stops.
fn beyond_repair(path: &Path, error: Error) -> Error {
    let reason = match error {
        Error::Db(e) if is_damage(&e) => e.to_string(),
        Error::Journal(reason) => reason,
        other => return other,
    };
    Error::Journal(format!(
        "the synchronization history in {} is damaged and cannot be rebuilt ({reason}). \
         Nothing was changed. Remove this folder and add it again to start over",
        path.display()
    ))
}

/// Replace a damaged journal with a sound one holding what it still says. The
/// original is kept as `<name>.damaged`, only the latest one. Until the last
/// step, a rename, the original is in place, so a failure changes nothing.
fn rebuild(path: &Path, full: bool) -> Result<()> {
    static REBUILDING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = REBUILDING.lock().unwrap_or_else(PoisonError::into_inner);
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let Some(problem) = damage(&conn, full)? else {
        return Ok(());
    };
    // A `-wal` left next to the new file would be replayed into it. Folding it
    // also fails while somebody else has the journal open.
    leave_wal(&conn)?;
    conn.execute_batch("BEGIN EXCLUSIVE")?;
    let salvage = Salvage::read(&conn)?;
    let fresh = with_suffix(path, ".rebuild");
    let replaced = remove_database(&fresh)
        .and_then(|()| create_like(&fresh, path))
        .and_then(|()| salvage.write_file(&fresh))
        .and_then(|()| keep_copy(path, &with_suffix(path, ".damaged")))
        .and_then(|()| Ok(std::fs::rename(&fresh, path)?));
    if let Err(e) = replaced {
        let _ = remove_database(&fresh);
        return Err(e);
    }
    sync_parent(path);
    eprintln!("{} was damaged ({problem}): rebuilt", path.display());
    Ok(())
}

/// Put a rename to `path` safely on disk.
fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
    }
}

/// An empty file with the permissions of `original`, never wider.
fn create_like(path: &Path, original: &Path) -> Result<()> {
    let permissions = std::fs::metadata(original)?.permissions();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .set_permissions(permissions)?;
    Ok(())
}

fn leave_wal(conn: &Connection) -> Result<()> {
    conn.pragma_update_and_check(None, "journal_mode", "DELETE", |row| {
        row.get::<_, String>(0)
    })?;
    Ok(())
}

fn remove_database(path: &Path) -> Result<()> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        remove_if_present(&with_suffix(path, suffix))?;
    }
    Ok(())
}

/// A second name for `path`, or a copy where the file system has no links.
fn keep_copy(path: &Path, copy: &Path) -> Result<()> {
    remove_database(copy)?;
    if std::fs::hard_link(path, copy).is_err() {
        std::fs::copy(path, copy)?;
    }
    Ok(())
}

/// What can still be read from a damaged journal.
struct Salvage {
    entries: Vec<DbEntry>,
    meta: Vec<(String, String)>,
    failures: Vec<(String, String, i64, String, i64)>,
    uploads: Vec<String>,
    sent: Vec<Sent>,
    /// Rows that could not be read.
    lost: usize,
}

impl Salvage {
    /// Fails when it cannot tell what is missing, when most of it is, or when
    /// it cannot tell which remote folder the journal belongs to.
    fn read(conn: &Connection) -> Result<Self> {
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let (rows, lost) = read_entries(conn)?;
        if lost > rows.len() {
            return Err(Error::Journal(format!(
                "{lost} of {} entries are unreadable",
                lost + rows.len()
            )));
        }
        let mut entries = without_repeats(rows);
        if version < SCHEMA_VERSION {
            // What `prepare` does to a journal of that version (#355).
            entries.retain(|e| e.inode != 0);
        }
        let mut failures = Vec::new();
        // Without its failures a file is only tried again sooner.
        let _ = scan(
            conn,
            "SELECT path, signature, attempts, last_error, at FROM failures NOT INDEXED
             ORDER BY rowid",
            |r| {
                if let (Ok(path), Ok(signature), Ok(attempts), Ok(error), Ok(at)) =
                    (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4))
                {
                    failures.push((path, signature, attempts, error, at));
                }
            },
        );
        let mut uploads = Vec::new();
        // Without them, a file the server takes back is a deletion or a change
        // like any other. Older journals do not have the table.
        let _ = scan(conn, "SELECT path FROM uploads NOT INDEXED", |r| {
            uploads.extend(r.get::<_, String>(0));
        });
        let mut sent = Vec::new();
        let _ = scan(
            conn,
            "SELECT path, size, mtime, sha1 FROM sent NOT INDEXED",
            |r| sent.extend(read_sent(r)),
        );
        Ok(Self {
            entries,
            meta: read_meta(conn)?,
            failures,
            uploads,
            sent,
            lost,
        })
    }

    /// Fill an empty journal. Directories have no ETags and neither has the
    /// root, so the next run lists the whole server once: while they match,
    /// rows that were lost would be taken for files the server does not have.
    fn write(&self, db: &StateDb) -> Result<()> {
        let tx = db.conn.unchecked_transaction()?;
        for entry in &self.entries {
            db.upsert(entry)?;
        }
        for (key, value) in &self.meta {
            db.set_meta(key, value)?;
        }
        for row in &self.failures {
            tx.execute(
                "INSERT OR REPLACE INTO failures(path, signature, attempts, last_error, at)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![row.0, row.1, row.2, row.3, row.4],
            )?;
        }
        for path in &self.uploads {
            tx.execute(
                "INSERT OR IGNORE INTO uploads(path) VALUES(?1)",
                params![path],
            )?;
        }
        for sent in &self.sent {
            db.note_sent(sent)?;
        }
        db.forget_rows(&[])?;
        let mut notice = "the synchronization history was damaged and has been rebuilt".to_string();
        if self.lost > 0 {
            notice.push_str(&format!(", {} entries could not be read", self.lost));
        }
        notice.push_str(". Files deleted recently may come back");
        db.set_meta(REBUILT, &notice)?;
        tx.commit()?;
        Ok(())
    }

    /// Write a journal to `path` as a single file that is safely on disk.
    fn write_file(&self, path: &Path) -> Result<()> {
        let db = StateDb::prepare(Connection::open(path)?)?;
        self.write(&db)?;
        leave_wal(&db.conn)?;
        if let Some(problem) = damage(&db.conn, true)? {
            return Err(Error::Journal(format!(
                "the new one is not sound: {problem}"
            )));
        }
        db.conn.close().map_err(|(_, e)| e)?;
        std::fs::File::open(path)?.sync_all()?;
        Ok(())
    }
}

/// Run `query` to its end, or until the damage stops it. Returns which.
fn scan(conn: &Connection, query: &str, mut each: impl FnMut(&Row)) -> Result<bool> {
    let mut read = || -> rusqlite::Result<()> {
        let mut stmt = conn.prepare(query)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            each(row);
        }
        Ok(())
    };
    match read() {
        Ok(()) => Ok(true),
        Err(e) if is_damage(&e) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The rows of a damaged journal and how many more it had. The table is
/// what counts, read by rowid. The index only tells which rows are missing
/// from it, and leads to the ones after an unreadable page.
fn read_entries(conn: &Connection) -> Result<(Vec<DbEntry>, usize)> {
    const COLUMNS: &str = "path, is_dir, size, mtime, etag, fileid, inode";
    let mut found: BTreeMap<i64, DbEntry> = BTreeMap::new();
    let mut lost: BTreeSet<i64> = BTreeSet::new();
    let whole_table = scan(
        conn,
        &format!("SELECT {COLUMNS}, rowid FROM entries NOT INDEXED ORDER BY rowid"),
        |r| {
            let Ok(rowid) = r.get(7) else { return };
            match read_entry(r) {
                Ok(entry) => {
                    found.insert(rowid, entry);
                }
                Err(_) => {
                    lost.insert(rowid);
                }
            }
        },
    )?;
    let mut indexed = Vec::new();
    let whole_index = scan(
        conn,
        "SELECT rowid FROM entries INDEXED BY sqlite_autoindex_entries_1 ORDER BY path",
        |r| indexed.extend(r.get::<_, i64>(0)),
    )?;
    if !whole_table && !whole_index {
        return Err(Error::Journal(
            "neither its entries nor their index can be read".into(),
        ));
    }
    let mut by_rowid = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM entries NOT INDEXED WHERE rowid = ?1"
    ))?;
    for rowid in indexed {
        if found.contains_key(&rowid) {
            continue;
        }
        match by_rowid.query_row(params![rowid], read_entry) {
            Ok(entry) => {
                found.insert(rowid, entry);
            }
            Err(e) if e.sqlite_error_code().is_some() && !is_damage(&e) => return Err(e.into()),
            Err(_) => {
                lost.insert(rowid);
            }
        }
    }
    Ok((found.into_values().collect(), lost.len()))
}

/// One entry for each path. Copies that describe different versions of a file
/// are all dropped: the wrong one could upload old content over the server's,
/// while a file without an entry is recorded again if both sides are equal,
/// is never deleted, and is a conflict if they differ (see `recovering`).
fn without_repeats(entries: Vec<DbEntry>) -> Vec<DbEntry> {
    let mut kept: BTreeMap<String, Option<DbEntry>> = BTreeMap::new();
    for entry in entries {
        match kept.entry(entry.path.clone()) {
            btree_map::Entry::Vacant(slot) => {
                slot.insert(Some(entry));
            }
            btree_map::Entry::Occupied(mut slot) => {
                let agree = slot.get().as_ref().is_some_and(|other| {
                    other.is_dir == entry.is_dir
                        && (entry.is_dir
                            || (other.size, other.mtime, &other.etag)
                                == (entry.size, entry.mtime, &entry.etag))
                });
                slot.insert(agree.then_some(entry));
            }
        }
    }
    kept.into_values().flatten().collect()
}

/// The `meta` rows of a damaged journal, oldest first. A journal without an
/// identity is adopted, so it must be certain that it never had one: read as
/// history of another remote folder, it would delete local files (#371). The
/// same goes for its user, unless what is left says that it had none (#396).
fn read_meta(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut meta: Vec<(String, String)> = Vec::new();
    let whole = scan(
        conn,
        "SELECT key, value FROM meta NOT INDEXED ORDER BY rowid",
        |r| {
            if let (Ok(key), Ok(value)) = (r.get(0), r.get(1)) {
                meta.push((key, value));
            }
        },
    )?;
    let identities: BTreeSet<&String> = meta
        .iter()
        .filter(|(key, _)| key == IDENTITY)
        .map(|(_, value)| value)
        .collect();
    let known = match identities.len() {
        0 => {
            let mut indexed = false;
            let whole_index = scan(
                conn,
                "SELECT 1 FROM meta INDEXED BY sqlite_autoindex_meta_1 WHERE key = 'identity'",
                |_| indexed = true,
            )?;
            whole && whole_index && !indexed
        }
        1 => true,
        _ => false,
    };
    if !known {
        return Err(Error::Journal(
            "it does not say which remote folder it belongs to".into(),
        ));
    }
    if !meta.iter().any(|(key, _)| key == USER_ID) {
        let mut indexed = false;
        let whole_index = scan(
            conn,
            "SELECT 1 FROM meta INDEXED BY sqlite_autoindex_meta_1 WHERE key = 'user_id'",
            |_| indexed = true,
        )?;
        if indexed || !(whole || whole_index) {
            return Err(Error::Journal(
                "it does not say which user it belongs to".into(),
            ));
        }
    }
    meta.retain(|(key, _)| key != CHECKED);
    Ok(meta)
}

/// `path` with `suffix` appended to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Rename a journal to `<name>.previous`, replacing an older one, so the next
/// run starts with a first sync. One without entries is deleted instead: it
/// has no history, and the older one may. Returns whether there was a journal. Fails,
/// without touching it, while somebody else has it open.
pub fn set_aside(path: &Path) -> Result<bool> {
    let found = set_journal_aside(path)?;
    forget_synced(path)?;
    Ok(found)
}

/// Remove the mark of [`StateDb::mark_synced`], so that the engine does not
/// miss a journal that was removed on purpose (#485).
pub fn forget_synced(path: &Path) -> Result<()> {
    remove_if_present(&with_suffix(path, SYNCED))
}

fn set_journal_aside(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    // Leaving WAL mode needs exclusive access, so it tells whether the journal
    // is in use, and it folds the `-wal` file into the one that is renamed.
    let released =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).and_then(|conn| {
            conn.busy_timeout(Duration::from_secs(1))?;
            conn.pragma_update_and_check(None, "journal_mode", "DELETE", |row| {
                row.get::<_, String>(0)
            })?;
            conn.query_row("SELECT EXISTS(SELECT 1 FROM entries)", [], |row| {
                row.get::<_, bool>(0)
            })
        });
    match released {
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            ) =>
        {
            return Err(Error::Db(e));
        }
        // Not a usable database: nothing to fold, move it as it is.
        Err(e) => log::warn!("{}: {e}", path.display()),
        Ok(true) => {}
        Ok(false) => {
            for suffix in ["", "-wal", "-shm"] {
                remove_if_present(&with_suffix(path, suffix))?;
            }
            return Ok(true);
        }
    }
    let previous = with_suffix(path, ".previous");
    for suffix in ["-wal", "-shm"] {
        remove_if_present(&with_suffix(&previous, suffix))?;
    }
    std::fs::rename(path, &previous)?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = with_suffix(path, suffix);
        if sidecar.exists() {
            std::fs::rename(sidecar, with_suffix(&previous, suffix))?;
        }
    }
    Ok(true)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Set a journal aside unless it says which remote folder it describes. For a
/// folder that is being added: an unidentified journal is a leftover of some
/// earlier sync, with nothing to tell which one (#371). Read without the index:
/// a damaged journal that names its remote is for the engine to rebuild (#467).
pub fn set_aside_unidentified(path: &Path) -> Result<bool> {
    let identity =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).and_then(|conn| {
            conn.query_row(
                "SELECT value FROM meta NOT INDEXED WHERE key = ?1",
                params![IDENTITY],
                |row| row.get::<_, String>(0),
            )
        });
    if identity.is_ok() {
        return Ok(false);
    }
    set_aside(path)
}

/// Whether `rel` exists below `root`, looking at each directory on the way only
/// once. Only a definite "not there" counts as missing.
fn on_disk(root: &Path, rel: &str, directories: &mut HashMap<String, bool>) -> Result<bool> {
    if let Some((parent, _)) = rel.rsplit_once('/') {
        let known = directories.get(parent).copied();
        let exists = match known {
            Some(exists) => exists,
            None => {
                let exists = on_disk(root, parent, directories)?;
                directories.insert(parent.to_string(), exists);
                exists
            }
        };
        if !exists {
            return Ok(false);
        }
    }
    match std::fs::symlink_metadata(root.join(rel)) {
        Ok(meta) if meta.is_symlink() => Err(Error::Safety(format!(
            "/{rel} is a symbolic link now, the rescan cannot restore it"
        ))),
        Ok(_) => Ok(true),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> DbEntry {
        DbEntry {
            path: path.into(),
            is_dir: false,
            size: 3,
            mtime: 10,
            etag: "\"e\"".into(),
            fileid: Some("1".into()),
            inode: 42,
        }
    }

    #[test]
    fn a_removed_file_has_no_upload_left() {
        let dir = tempfile::tempdir().unwrap();
        let db = StateDb::open(&dir.path().join("s.db")).unwrap();
        for path in ["gone", "kept"] {
            db.record_upload(&entry(path), false).unwrap();
            db.note_sent(&Sent {
                path: path.into(),
                size: 3,
                mtime: 10,
                sha1: "f".into(),
            })
            .unwrap();
        }

        db.remove("gone").unwrap();

        assert_eq!(db.unconfirmed_uploads().unwrap(), ["kept"]);
        let sent: Vec<String> = db.sent().unwrap().into_iter().map(|s| s.path).collect();
        assert_eq!(sent, ["kept"]);
    }

    #[test]
    fn upgrading_forgets_files_that_never_reached_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let db = StateDb::open(&path).unwrap();
        db.upsert(&entry("kept")).unwrap();
        let mut ghost = entry("ghost");
        ghost.inode = 0;
        db.upsert(&ghost).unwrap();
        let mut folder = entry("folder");
        folder.is_dir = true;
        db.upsert(&folder).unwrap();
        db.set_meta("root_etag", "r").unwrap();
        db.conn.pragma_update(None, "user_version", 2).unwrap();
        drop(db);

        let db = StateDb::open(&path).unwrap();

        assert_eq!(db.etag("ghost").unwrap(), None);
        assert_eq!(db.etag("kept").unwrap().as_deref(), Some("\"e\""));
        assert_eq!(db.etag("folder").unwrap().as_deref(), Some(""));
        assert_eq!(db.get_meta("root_etag").unwrap(), None);
    }

    /// A journal exactly as version 0.44.22 left it on disk.
    fn journal_of_0_44_22(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE entries(
                path TEXT PRIMARY KEY, is_dir INTEGER NOT NULL, size INTEGER NOT NULL,
                mtime INTEGER NOT NULL, etag TEXT NOT NULL, fileid TEXT, inode INTEGER NOT NULL
            );
            CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE failures(
                path TEXT PRIMARY KEY, signature TEXT NOT NULL, attempts INTEGER NOT NULL,
                last_error TEXT NOT NULL, at INTEGER NOT NULL
            );
            INSERT INTO entries VALUES('docs', 1, 0, 1, 'd1', '1', 7);
            INSERT INTO entries VALUES('docs/a.txt', 0, 3, 1, 'a1', '2', 8);
            INSERT INTO meta VALUES('root_etag', 'r1');
            PRAGMA user_version = 3;",
        )
        .unwrap();
    }

    #[test]
    fn a_journal_from_before_the_identity_is_adopted_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        journal_of_0_44_22(&path);

        for _ in 0..2 {
            let db = StateDb::open_for(&path, "one", false).unwrap();
            assert_eq!(db.count().unwrap(), 2);
            assert_eq!(db.etag("docs").unwrap().as_deref(), Some("d1"));
            assert_eq!(db.get_meta("root_etag").unwrap().as_deref(), Some("r1"));
            assert_eq!(db.get_meta(IDENTITY).unwrap().as_deref(), Some("one"));
        }
        assert!(!with_suffix(&path, ".previous").exists());
    }

    #[test]
    fn a_journal_of_another_remote_is_renamed_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let previous = with_suffix(&path, ".previous");
        for (identity, rows) in [("one", 2), ("two", 1), ("three", 0)] {
            let db = StateDb::open_for(&path, identity, false).unwrap();
            assert_eq!(db.count().unwrap(), 0, "{identity}");
            for n in 0..rows {
                db.upsert(&entry(&format!("{identity}{n}"))).unwrap();
            }
        }

        let kept = StateDb::open(&previous).unwrap();
        assert_eq!(kept.get_meta(IDENTITY).unwrap().as_deref(), Some("two"));
        assert_eq!(kept.count().unwrap(), 1);
    }

    /// Issue #485: only the mark of this remote, until the journal is set
    /// aside, tells that an empty or missing one lost its history.
    #[test]
    fn an_empty_journal_counts_as_lost_only_with_its_own_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let mark = with_suffix(&path, SYNCED);
        let recovering = |identity: &str| {
            let db = StateDb::open_for(&path, identity, false).unwrap();
            db.recovering().unwrap()
        };
        assert!(!recovering("one"));
        StateDb::mark_synced(&path, "one").unwrap();
        assert_eq!(std::fs::read_to_string(&mark).unwrap(), "one");
        assert!(!recovering("one"), "it has its identity");

        std::fs::write(&path, "").unwrap();
        assert!(!recovering("two"));
        StateDb::mark_synced(&path, "two").unwrap();
        std::fs::write(&path, "").unwrap();
        assert!(!recovering("one"), "the folder went to another remote");
        std::fs::write(&path, "").unwrap();
        assert!(recovering("two"));
        StateDb::mark_synced(&path, "one").unwrap();
        std::fs::write(&path, "").unwrap();
        assert!(recovering("one"));
        assert!(recovering("one"), "until a run finishes");

        // Opened by the app before the engine sees it: tables, but no rows.
        std::fs::write(&path, "").unwrap();
        drop(StateDb::open_unchecked(&path).unwrap());
        assert!(recovering("one"));

        remove_database(&path).unwrap();
        assert!(recovering("one"), "missing");

        // With rows it lost nothing but the name of its remote.
        let db = StateDb::open(&path).unwrap();
        db.conn.execute("DELETE FROM meta", []).unwrap();
        db.upsert(&DbEntry {
            path: "a".into(),
            is_dir: false,
            size: 1,
            mtime: 1,
            etag: String::new(),
            fileid: None,
            inode: 1,
        })
        .unwrap();
        drop(db);
        assert!(!recovering("one"), "it has rows");

        for _ in 0..2 {
            set_aside(&path).unwrap();
            assert!(!mark.exists());
            assert!(!recovering("one"));
            // Also when the journal itself is already gone.
            StateDb::mark_synced(&path, "one").unwrap();
            remove_database(&path).unwrap();
        }
    }

    #[test]
    fn a_journal_in_use_is_not_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = StateDb::open_for(&path, "one", false).unwrap();
        db.upsert(&entry("a")).unwrap();

        assert!(set_aside(&path).is_err());
        assert!(StateDb::open_for(&path, "two", false).is_err());
        assert!(path.is_file());
        assert_eq!(db.count().unwrap(), 1);

        drop(db);
        assert!(set_aside(&path).unwrap());
        assert!(!path.exists());
        assert!(!set_aside(&path).unwrap(), "nothing left");
    }

    #[test]
    fn only_a_journal_that_names_its_remote_survives_adding_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        assert!(!set_aside_unidentified(&path).unwrap(), "no journal");
        drop(StateDb::open_for(&path, "one", false).unwrap());
        assert!(!set_aside_unidentified(&path).unwrap());
        assert!(path.is_file());

        std::fs::remove_file(&path).unwrap();
        journal_of_0_44_22(&path);
        assert!(set_aside_unidentified(&path).unwrap());
        assert!(!path.exists());

        std::fs::write(&path, "not a database").unwrap();
        assert!(set_aside_unidentified(&path).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn forgetting_missing_entries_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/kept"), "abc").unwrap();
        let db = StateDb::open(&dir.path().join("s.db")).unwrap();
        for path in ["sub", "gone"] {
            let mut folder = entry(path);
            folder.is_dir = true;
            db.upsert(&folder).unwrap();
        }
        for path in ["sub/kept", "sub/lost", "gone/a", "gone/deeper/b"] {
            db.upsert(&entry(path)).unwrap();
        }
        db.set_meta("root_etag", "r").unwrap();
        db.record_failure("sub/lost", "s", "boom").unwrap();

        assert_eq!(db.forget_missing(&root).unwrap(), 4);

        let left: Vec<_> = db
            .load_all()
            .unwrap()
            .into_iter()
            .map(|e| (e.path, e.etag))
            .collect();
        assert_eq!(
            left,
            [
                ("sub".to_string(), String::new()),
                ("sub/kept".to_string(), "\"e\"".to_string())
            ]
        );
        assert_eq!(db.get_meta("root_etag").unwrap(), None);
        assert_eq!(db.failure("sub/lost", "s").unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_in_the_way_leaves_the_journal_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::os::unix::fs::symlink(root.join("other"), root.join("sub")).unwrap();
        let db = StateDb::open(&dir.path().join("s.db")).unwrap();
        db.upsert(&entry("lost")).unwrap();
        db.upsert(&entry("sub/file")).unwrap();
        db.set_meta("root_etag", "r").unwrap();

        assert!(matches!(db.forget_missing(&root), Err(Error::Safety(_))));

        assert_eq!(db.count().unwrap(), 2);
        assert_eq!(db.get_meta("root_etag").unwrap().as_deref(), Some("r"));
    }

    #[test]
    fn forget_drops_the_failures_and_the_root_etag_too() {
        let dir = tempfile::tempdir().unwrap();
        let db = StateDb::open(&dir.path().join("state.db")).unwrap();
        db.record_failure("a", "sig", "boom").unwrap();
        db.record_failure("b", "sig", "boom").unwrap();
        db.set_meta("root_etag", "e1").unwrap();

        db.forget(&["a".to_string()]).unwrap();

        assert_eq!(db.failure("a", "sig").unwrap(), None);
        let kept = db.failure("b", "sig").unwrap();
        assert_eq!(kept.map(|(attempts, _)| attempts), Some(1));
        assert_eq!(db.get_meta("root_etag").unwrap(), None);
    }

    #[test]
    fn roundtrip_upsert_remove_rename() {
        let dir = tempfile::tempdir().unwrap();
        let db = StateDb::open(&dir.path().join("s.db")).unwrap();
        assert_eq!(db.count().unwrap(), 0);
        db.upsert(&entry("a")).unwrap();
        db.upsert(&entry("b")).unwrap();
        assert_eq!(db.count().unwrap(), 2);
        let mut e = entry("a");
        e.size = 99;
        db.upsert(&e).unwrap();
        let all = db.load_all().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].size, 99);
        db.rename("a", "c").unwrap();
        assert!(db.load_all().unwrap().iter().any(|x| x.path == "c"));
        db.remove("c").unwrap();
        assert_eq!(db.count().unwrap(), 1);
        db.set_meta("k", "v").unwrap();
        assert_eq!(db.get_meta("k").unwrap().as_deref(), Some("v"));
    }

    #[test]
    fn peeking_skips_what_an_old_version_never_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = StateDb::open(&path).unwrap();
        for (path, inode) in [("here", 7), ("never", 0)] {
            db.conn
                .execute(
                    "INSERT INTO entries VALUES(?1, 0, 1, 1, 'e', NULL, ?2)",
                    params![path, inode],
                )
                .unwrap();
        }
        for (version, seen) in [(SCHEMA_VERSION, 2), (2, 1)] {
            db.conn
                .pragma_update(None, "user_version", version)
                .unwrap();
            assert_eq!(peek(&path).unwrap().len(), seen);
        }
    }

    /// The temporary one is never readable by more people than the original.
    #[test]
    fn a_new_journal_starts_with_the_permissions_of_the_old_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        std::fs::write(&old, "").unwrap();
        for mode in [0o600, 0o640] {
            std::fs::set_permissions(&old, PermissionsExt::from_mode(mode)).unwrap();
            create_like(&new, &old).unwrap();
            let meta = std::fs::metadata(&new).unwrap();
            assert_eq!((meta.permissions().mode() & 0o777, meta.len()), (mode, 0));
            std::fs::remove_file(&new).unwrap();
        }
    }
}

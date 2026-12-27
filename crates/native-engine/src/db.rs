//! Persistent sync journal.

use crate::{Error, Result};
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;

const SCHEMA_VERSION: i64 = 3;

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

pub struct StateDb {
    conn: Connection,
}

impl StateDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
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
        Ok(Self { conn })
    }

    pub fn load_all(&self) -> Result<Vec<DbEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, is_dir, size, mtime, etag, fileid, inode FROM entries ORDER BY path",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DbEntry {
                path: r.get(0)?,
                is_dir: r.get::<_, i64>(1)? != 0,
                size: r.get::<_, i64>(2)? as u64,
                mtime: r.get(3)?,
                etag: r.get(4)?,
                fileid: r.get(5)?,
                inode: r.get::<_, i64>(6)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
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
        Ok(())
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE OR REPLACE entries SET path = ?2 WHERE path = ?1",
            params![from, to],
        )?;
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        self.conn.execute("DELETE FROM entries", [])?;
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
    /// Fails without changing anything when a symbolic link took the place of
    /// an entry: symbolic links are not synchronized.
    pub fn forget_missing(&self, root: &Path) -> Result<usize> {
        let mut directories = HashMap::new();
        let mut missing = Vec::new();
        for entry in self.load_all()? {
            if !on_disk(root, &entry.path, &mut directories)? {
                missing.push(entry.path);
            }
        }
        self.forget(&missing)?;
        Ok(missing.len())
    }

    /// Forget `paths`, all of them or none, so the next run takes whatever it
    /// finds there as new. Directories lose their ETags, as in
    /// [`Self::forget_missing`].
    pub fn forget(&self, paths: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for path in paths {
            tx.execute("DELETE FROM entries WHERE path = ?1", params![path])?;
            tx.execute("DELETE FROM failures WHERE path = ?1", params![path])?;
        }
        tx.execute("UPDATE entries SET etag = '' WHERE is_dir = 1", [])?;
        tx.execute("DELETE FROM meta WHERE key = 'root_etag'", [])?;
        tx.commit()?;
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

    /// A transfer that keeps failing is retried up to `attempts` runs and then
    /// left alone until its signature changes (`#266`-style blacklisting).
    pub fn failure_attempts(&self, path: &str, signature: &str) -> Result<u32> {
        let mut stmt = self
            .conn
            .prepare("SELECT attempts, signature FROM failures WHERE path = ?1")?;
        let mut rows = stmt.query(params![path])?;
        match rows.next()? {
            Some(row) => {
                let attempts: i64 = row.get(0)?;
                let stored: String = row.get(1)?;
                // A different version of the file gets a fresh chance.
                if stored != signature {
                    return Ok(0);
                }
                Ok(attempts.max(0) as u32)
            }
            None => Ok(0),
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

    pub fn clear_failure(&self, path: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM failures WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// Drop blacklist rows for a path and everything below it: a directory that
    /// disappeared must not keep its children blacklisted forever.
    pub fn clear_failures_under(&self, path: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM failures WHERE path = ?1 OR path LIKE ?2",
            params![path, format!("{path}/%")],
        )?;
        Ok(())
    }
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
        assert_eq!(db.failure_attempts("sub/lost", "s").unwrap(), 0);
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

        assert_eq!(db.failure_attempts("a", "sig").unwrap(), 0);
        assert_eq!(db.failure_attempts("b", "sig").unwrap(), 1);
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
}

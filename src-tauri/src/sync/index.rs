//! The per-device sync index, in SQLite (`<workspace>/.0g/sync/index.db`).
//!
//! What lives where:
//!   * the file system holds the workspace content — the only copy of the bytes;
//!   * `local_files` holds this device's knowledge of each path (version, hash,
//!     tombstones) — replicated state, announced to peers;
//!   * `remote_files` holds what each peer last announced — so a reconnect only
//!     exchanges what changed, and a pull that failed can be retried later;
//!   * `peers` holds, per peer device, which of its index we have already seen.
//!
//! Every multi-row change runs in one transaction, so a crash leaves either the
//! old state or the new one. If the database is lost, nothing is lost with it:
//! a rescan rebuilds `local_files` from disk and peers resend their indexes.

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::path::Path;

use super::model::{DeviceId, FileRecord, Version};

const SCHEMA_VERSION: i64 = 1;

/// A local record plus the fields that never leave this device.
#[derive(Debug, Clone)]
pub struct LocalEntry {
    pub rec: FileRecord,
    /// Disk mtime when last hashed: the cheap "did it change?" check.
    pub disk_mtime_ns: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerState {
    pub epoch: u64,
    pub max_seq: u64,
    pub name: String,
}

pub struct Index {
    conn: Connection,
    #[allow(dead_code)] // the device this index belongs to; checked in `open`
    pub device: DeviceId,
    pub epoch: u64,
}

fn version_json(v: &Version) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".into())
}
fn version_from(s: &str) -> Version {
    serde_json::from_str(s).unwrap_or_default()
}

const LOCAL_COLS: &str =
    "path, is_dir, deleted, version, hash, norm_hash, is_text, size, modified_ns, modified_by, seq, disk_mtime_ns";

fn local_from_row(r: &rusqlite::Row) -> rusqlite::Result<LocalEntry> {
    Ok(LocalEntry {
        rec: FileRecord {
            path: r.get(0)?,
            is_dir: r.get(1)?,
            deleted: r.get(2)?,
            version: version_from(&r.get::<_, String>(3)?),
            hash: r.get(4)?,
            norm_hash: r.get(5)?,
            is_text: r.get(6)?,
            size: r.get::<_, i64>(7)? as u64,
            modified_ns: r.get(8)?,
            modified_by: r.get(9)?,
            seq: r.get::<_, i64>(10)? as u64,
        },
        disk_mtime_ns: r.get(11)?,
    })
}

const REMOTE_COLS: &str =
    "path, is_dir, deleted, version, hash, norm_hash, is_text, size, modified_ns, modified_by, seq";

fn remote_from_row(r: &rusqlite::Row) -> rusqlite::Result<FileRecord> {
    Ok(FileRecord {
        path: r.get(0)?,
        is_dir: r.get(1)?,
        deleted: r.get(2)?,
        version: version_from(&r.get::<_, String>(3)?),
        hash: r.get(4)?,
        norm_hash: r.get(5)?,
        is_text: r.get(6)?,
        size: r.get::<_, i64>(7)? as u64,
        modified_ns: r.get(8)?,
        modified_by: r.get(9)?,
        seq: r.get::<_, i64>(10)? as u64,
    })
}

fn q_local(conn: &Connection, path: &str) -> Option<LocalEntry> {
    conn.query_row(
        &format!("SELECT {LOCAL_COLS} FROM local_files WHERE path = ?1"),
        [path],
        local_from_row,
    )
    .optional()
    .ok()
    .flatten()
}

/// Live local records strictly below a directory (`dir/...`). A range scan on
/// the primary key: '0' is the byte after '/', so no LIKE escaping is needed.
fn q_local_under(conn: &Connection, dir: &str) -> Vec<LocalEntry> {
    let lo = format!("{dir}/");
    let hi = format!("{dir}0");
    let mut st = match conn.prepare_cached(&format!(
        "SELECT {LOCAL_COLS} FROM local_files WHERE path >= ?1 AND path < ?2 AND deleted = 0"
    )) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    st.query_map(params![lo, hi], local_from_row)
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

impl Index {
    /// Open (or create) the index for `device`.
    ///
    /// If the database was written by a different device — the folder was
    /// copied from another machine, or two installs share it — its local
    /// records describe someone else's knowledge. Announcing them under our id
    /// would corrupt every peer's version vectors, so the index is reset and
    /// rebuilt from disk under a fresh epoch.
    pub fn open(db_path: &Path, device: &str) -> rusqlite::Result<Index> {
        if let Some(parent) = db_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(db_path)?;
        conn.set_prepared_statement_cache_capacity(64);
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS local_files (
                 path          TEXT PRIMARY KEY,
                 is_dir        INTEGER NOT NULL CHECK (is_dir IN (0, 1)),
                 deleted       INTEGER NOT NULL CHECK (deleted IN (0, 1)),
                 version       TEXT    NOT NULL,
                 hash          TEXT,
                 norm_hash     TEXT,
                 is_text       INTEGER NOT NULL DEFAULT 0,
                 size          INTEGER NOT NULL DEFAULT 0,
                 modified_ns   INTEGER NOT NULL,
                 modified_by   TEXT    NOT NULL,
                 seq           INTEGER NOT NULL UNIQUE,
                 disk_mtime_ns INTEGER,
                 CHECK (deleted = 1 OR is_dir = 1 OR hash IS NOT NULL)
             );
             CREATE INDEX IF NOT EXISTS local_files_by_hash
                 ON local_files(hash) WHERE deleted = 0;
             CREATE TABLE IF NOT EXISTS peers (
                 device    TEXT PRIMARY KEY,
                 epoch     INTEGER NOT NULL,
                 max_seq   INTEGER NOT NULL,
                 name      TEXT    NOT NULL DEFAULT '',
                 last_seen INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS remote_files (
                 device      TEXT NOT NULL REFERENCES peers(device) ON DELETE CASCADE,
                 path        TEXT NOT NULL,
                 is_dir      INTEGER NOT NULL CHECK (is_dir IN (0, 1)),
                 deleted     INTEGER NOT NULL CHECK (deleted IN (0, 1)),
                 version     TEXT    NOT NULL,
                 hash        TEXT,
                 norm_hash   TEXT,
                 is_text     INTEGER NOT NULL DEFAULT 0,
                 size        INTEGER NOT NULL DEFAULT 0,
                 modified_ns INTEGER NOT NULL,
                 modified_by TEXT    NOT NULL,
                 seq         INTEGER NOT NULL,
                 PRIMARY KEY (device, path)
             );
             CREATE INDEX IF NOT EXISTS remote_files_by_hash
                 ON remote_files(hash) WHERE deleted = 0;",
        )?;

        let stored_device: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'device'", [], |r| r.get(0))
            .optional()?;
        let stored_schema: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| r.get(0))
            .optional()?;
        let stored_epoch: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'epoch'", [], |r| r.get(0))
            .optional()?;

        let fresh = stored_device.as_deref() != Some(device)
            || stored_schema.as_deref() != Some(&SCHEMA_VERSION.to_string())
            || stored_epoch.is_none();
        let epoch = if fresh {
            let epoch = rand::random::<u64>() >> 1; // fits in SQLite's signed i64
            conn.execute_batch(
                "DELETE FROM remote_files; DELETE FROM peers; DELETE FROM local_files; DELETE FROM meta;",
            )?;
            for (k, v) in [
                ("device", device.to_string()),
                ("schema", SCHEMA_VERSION.to_string()),
                ("epoch", epoch.to_string()),
                ("next_seq", "1".to_string()),
            ] {
                conn.execute("INSERT INTO meta(key, value) VALUES (?1, ?2)", params![k, v])?;
            }
            epoch
        } else {
            stored_epoch.and_then(|e| e.parse().ok()).unwrap_or(0)
        };

        Ok(Index { conn, device: device.to_string(), epoch })
    }

    pub fn transaction(&mut self) -> rusqlite::Result<Tx<'_>> {
        Ok(Tx { tx: self.conn.transaction()? })
    }

    // ── Reads ────────────────────────────────────────────────────────────────

    pub fn local(&self, path: &str) -> Option<LocalEntry> {
        q_local(&self.conn, path)
    }

    pub fn all_local(&self) -> Vec<LocalEntry> {
        let mut st = match self.conn.prepare_cached(&format!("SELECT {LOCAL_COLS} FROM local_files")) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        st.query_map([], local_from_row)
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Local records changed after `seq`, oldest first (delta exchange).
    pub fn local_since(&self, seq: u64, limit: usize) -> Vec<FileRecord> {
        let mut st = match self.conn.prepare_cached(&format!(
            "SELECT {LOCAL_COLS} FROM local_files WHERE seq > ?1 ORDER BY seq LIMIT ?2"
        )) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        st.query_map(params![seq as i64, limit as i64], local_from_row)
            .map(|rows| rows.flatten().map(|e| e.rec).collect())
            .unwrap_or_default()
    }

    pub fn max_seq(&self) -> u64 {
        self.conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM local_files", [], |r| r.get::<_, i64>(0))
            .map(|s| s as u64)
            .unwrap_or(0)
    }

    /// Live local files with this content hash (for copy-instead-of-download).
    pub fn local_with_hash(&self, hash: &str) -> Vec<LocalEntry> {
        let mut st = match self.conn.prepare_cached(&format!(
            "SELECT {LOCAL_COLS} FROM local_files WHERE hash = ?1 AND deleted = 0 AND is_dir = 0"
        )) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        st.query_map([hash], local_from_row)
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub fn peer(&self, device: &str) -> Option<PeerState> {
        self.conn
            .query_row(
                "SELECT epoch, max_seq, name FROM peers WHERE device = ?1",
                [device],
                |r| {
                    Ok(PeerState {
                        epoch: r.get::<_, i64>(0)? as u64,
                        max_seq: r.get::<_, i64>(1)? as u64,
                        name: r.get(2)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn remote(&self, device: &str, path: &str) -> Option<FileRecord> {
        self.conn
            .query_row(
                &format!("SELECT {REMOTE_COLS} FROM remote_files WHERE device = ?1 AND path = ?2"),
                params![device, path],
                remote_from_row,
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Every peer's record for one path.
    pub fn remotes_for(&self, path: &str) -> Vec<(DeviceId, FileRecord)> {
        let mut st = match self.conn.prepare_cached(&format!(
            "SELECT device, {REMOTE_COLS} FROM remote_files WHERE path = ?1 ORDER BY device"
        )) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        st.query_map([path], |r| {
            let device: String = r.get(0)?;
            // remote_from_row expects the record columns at index 0; re-map.
            Ok((
                device,
                FileRecord {
                    path: r.get(1)?,
                    is_dir: r.get(2)?,
                    deleted: r.get(3)?,
                    version: version_from(&r.get::<_, String>(4)?),
                    hash: r.get(5)?,
                    norm_hash: r.get(6)?,
                    is_text: r.get(7)?,
                    size: r.get::<_, i64>(8)? as u64,
                    modified_ns: r.get(9)?,
                    modified_by: r.get(10)?,
                    seq: r.get::<_, i64>(11)? as u64,
                },
            ))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// All paths any peer has announced.
    pub fn remote_paths(&self) -> Vec<String> {
        let mut st = match self.conn.prepare_cached("SELECT DISTINCT path FROM remote_files") {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        st.query_map([], |r| r.get(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Peer devices that announced live content with this hash.
    pub fn devices_with_hash(&self, hash: &str) -> Vec<DeviceId> {
        let mut st = match self
            .conn
            .prepare_cached("SELECT DISTINCT device FROM remote_files WHERE hash = ?1 AND deleted = 0")
        {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        st.query_map([hash], |r| r.get(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Live local records strictly below a directory (`dir/…`). A range scan on
    /// the primary key — '0' is the byte after '/', so no LIKE escaping needed.
    /// Another live path differing only in letter case (fatal on Windows/macOS,
    /// where both would be the same file).
    pub fn case_twin(&self, path: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT path FROM local_files WHERE lower(path) = lower(?1) AND path != ?1 AND deleted = 0 LIMIT 1",
                [path],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Single-record write in its own transaction.
    pub fn put_local_now(&mut self, rec: &FileRecord, disk_mtime_ns: Option<i64>) -> rusqlite::Result<u64> {
        let tx = self.transaction()?;
        let seq = tx.put_local(rec, disk_mtime_ns)?;
        tx.commit()?;
        Ok(seq)
    }

    pub fn count_local(&self) -> (u64, u64) {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(deleted = 0), 0), COALESCE(SUM(deleted = 1), 0) FROM local_files",
                [],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .unwrap_or((0, 0))
    }
}

/// A write transaction. Dropped without `commit` = rolled back.
pub struct Tx<'a> {
    tx: Transaction<'a>,
}

impl Tx<'_> {
    pub fn local(&self, path: &str) -> Option<LocalEntry> {
        q_local(&self.tx, path)
    }

    pub fn local_under(&self, dir: &str) -> Vec<LocalEntry> {
        q_local_under(&self.tx, dir)
    }

    fn next_seq(&self) -> rusqlite::Result<u64> {
        let n: String =
            self.tx.query_row("SELECT value FROM meta WHERE key = 'next_seq'", [], |r| r.get(0))?;
        let n: u64 = n.parse().unwrap_or(1);
        self.tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'next_seq'",
            [(n + 1).to_string()],
        )?;
        Ok(n)
    }

    /// Insert or replace a local record, assigning it a fresh sequence number
    /// (which is what makes it part of the next delta sent to peers).
    pub fn put_local(&self, rec: &FileRecord, disk_mtime_ns: Option<i64>) -> rusqlite::Result<u64> {
        let seq = self.next_seq()?;
        self.tx.execute(
            &format!(
                "INSERT INTO local_files ({LOCAL_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT(path) DO UPDATE SET
                   is_dir=excluded.is_dir, deleted=excluded.deleted, version=excluded.version,
                   hash=excluded.hash, norm_hash=excluded.norm_hash, is_text=excluded.is_text,
                   size=excluded.size, modified_ns=excluded.modified_ns,
                   modified_by=excluded.modified_by, seq=excluded.seq,
                   disk_mtime_ns=excluded.disk_mtime_ns"
            ),
            params![
                rec.path,
                rec.is_dir,
                rec.deleted,
                version_json(&rec.version),
                rec.hash,
                rec.norm_hash,
                rec.is_text,
                rec.size as i64,
                rec.modified_ns,
                rec.modified_by,
                seq as i64,
                disk_mtime_ns,
            ],
        )?;
        Ok(seq)
    }

    /// Record a new disk mtime for an unchanged file. Not a change: no new seq.
    pub fn touch_local(&self, path: &str, disk_mtime_ns: i64) -> rusqlite::Result<()> {
        self.tx.execute(
            "UPDATE local_files SET disk_mtime_ns = ?2 WHERE path = ?1",
            params![path, disk_mtime_ns],
        )?;
        Ok(())
    }

    /// Store a batch of a peer's records and advance our watermark of its index.
    ///
    /// A different epoch means the peer rebuilt its index: everything we held
    /// for it is stale and is dropped first. The watermark only moves forward.
    pub fn put_remote(
        &self,
        device: &str,
        name: &str,
        epoch: u64,
        upto_seq: u64,
        records: &[FileRecord],
    ) -> rusqlite::Result<()> {
        let now = chrono::Utc::now().timestamp();
        let known: Option<(i64, i64)> = self
            .tx
            .query_row(
                "SELECT epoch, max_seq FROM peers WHERE device = ?1",
                [device],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match known {
            Some((e, _)) if e as u64 != epoch => {
                self.tx.execute("DELETE FROM remote_files WHERE device = ?1", [device])?;
                self.tx.execute(
                    "UPDATE peers SET epoch = ?2, max_seq = 0, name = ?3, last_seen = ?4 WHERE device = ?1",
                    params![device, epoch as i64, name, now],
                )?;
            }
            Some(_) => {
                self.tx.execute(
                    "UPDATE peers SET name = ?2, last_seen = ?3 WHERE device = ?1",
                    params![device, name, now],
                )?;
            }
            None => {
                self.tx.execute(
                    "INSERT INTO peers(device, epoch, max_seq, name, last_seen) VALUES (?1, ?2, 0, ?3, ?4)",
                    params![device, epoch as i64, name, now],
                )?;
            }
        }
        for rec in records {
            self.tx.execute(
                &format!(
                    "INSERT INTO remote_files (device, {REMOTE_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                     ON CONFLICT(device, path) DO UPDATE SET
                       is_dir=excluded.is_dir, deleted=excluded.deleted, version=excluded.version,
                       hash=excluded.hash, norm_hash=excluded.norm_hash, is_text=excluded.is_text,
                       size=excluded.size, modified_ns=excluded.modified_ns,
                       modified_by=excluded.modified_by, seq=excluded.seq"
                ),
                params![
                    device,
                    rec.path,
                    rec.is_dir,
                    rec.deleted,
                    version_json(&rec.version),
                    rec.hash,
                    rec.norm_hash,
                    rec.is_text,
                    rec.size as i64,
                    rec.modified_ns,
                    rec.modified_by,
                    rec.seq as i64,
                ],
            )?;
        }
        self.tx.execute(
            "UPDATE peers SET max_seq = MAX(max_seq, ?2) WHERE device = ?1",
            params![device, upto_seq as i64],
        )?;
        Ok(())
    }

    /// Forget tombstones (local and remote) older than the cutoff, and peers not
    /// seen since then. Bounds metadata growth; see docs/SYNC.md for the trade-off.
    pub fn gc(&self, tombstone_cutoff_ns: i64, peer_cutoff_secs: i64) -> rusqlite::Result<usize> {
        let mut n = self.tx.execute(
            "DELETE FROM local_files WHERE deleted = 1 AND modified_ns < ?1",
            [tombstone_cutoff_ns],
        )?;
        n += self.tx.execute(
            "DELETE FROM remote_files WHERE deleted = 1 AND modified_ns < ?1",
            [tombstone_cutoff_ns],
        )?;
        n += self.tx.execute("DELETE FROM peers WHERE last_seen < ?1", [peer_cutoff_secs])?;
        Ok(n)
    }

    pub fn commit(self) -> rusqlite::Result<()> {
        self.tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(path: &str, by: &str) -> FileRecord {
        FileRecord {
            path: path.into(),
            is_dir: false,
            deleted: false,
            version: Version::default().bumped(by),
            hash: Some("h".into()),
            norm_hash: None,
            is_text: true,
            size: 1,
            modified_ns: 1,
            modified_by: by.into(),
            seq: 0,
        }
    }
    fn db(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("0g-idx-{tag}-{}/index.db", uuid::Uuid::new_v4()))
    }

    #[test]
    fn sequences_are_monotonic_and_drive_deltas() {
        let p = db("seq");
        let mut ix = Index::open(&p, "dev-a").unwrap();
        let tx = ix.transaction().unwrap();
        let s1 = tx.put_local(&rec("a", "dev-a"), Some(1)).unwrap();
        let s2 = tx.put_local(&rec("b", "dev-a"), Some(1)).unwrap();
        let s3 = tx.put_local(&rec("a", "dev-a"), Some(2)).unwrap(); // update moves a to the end
        tx.commit().unwrap();
        assert!(s1 < s2 && s2 < s3);
        let since: Vec<String> = ix.local_since(s1, 100).into_iter().map(|r| r.path).collect();
        assert_eq!(since, vec!["b", "a"]);
        assert_eq!(ix.max_seq(), s3);
    }

    #[test]
    fn constraint_rejects_a_live_file_without_a_hash() {
        let p = db("chk");
        let mut ix = Index::open(&p, "dev-a").unwrap();
        let tx = ix.transaction().unwrap();
        let mut bad = rec("a", "dev-a");
        bad.hash = None;
        assert!(tx.put_local(&bad, None).is_err());
    }

    #[test]
    fn index_from_another_device_is_reset() {
        let p = db("dev");
        {
            let mut ix = Index::open(&p, "dev-a").unwrap();
            let tx = ix.transaction().unwrap();
            tx.put_local(&rec("a", "dev-a"), None).unwrap();
            tx.commit().unwrap();
        }
        let same = Index::open(&p, "dev-a").unwrap();
        assert!(same.local("a").is_some(), "same device keeps its index");
        let epoch_a = same.epoch;
        drop(same);
        let other = Index::open(&p, "dev-b").unwrap();
        assert!(other.local("a").is_none(), "another device must not inherit it");
        assert_ne!(other.epoch, epoch_a);
    }

    #[test]
    fn remote_epoch_change_drops_stale_records_and_watermark() {
        let p = db("ep");
        let mut ix = Index::open(&p, "me").unwrap();
        let tx = ix.transaction().unwrap();
        tx.put_remote("peer", "P", 7, 10, &[rec("old", "peer")]).unwrap();
        tx.commit().unwrap();
        assert_eq!(ix.peer("peer").unwrap().max_seq, 10);
        let tx = ix.transaction().unwrap();
        tx.put_remote("peer", "P", 8, 2, &[rec("new", "peer")]).unwrap();
        tx.commit().unwrap();
        assert!(ix.remote("peer", "old").is_none());
        assert!(ix.remote("peer", "new").is_some());
        assert_eq!(ix.peer("peer").unwrap(), PeerState { epoch: 8, max_seq: 2, name: "P".into() });
    }

    #[test]
    fn rollback_on_drop() {
        let p = db("rb");
        let mut ix = Index::open(&p, "me").unwrap();
        {
            let tx = ix.transaction().unwrap();
            tx.put_local(&rec("a", "me"), None).unwrap();
            // dropped without commit
        }
        assert!(ix.local("a").is_none());
    }
}

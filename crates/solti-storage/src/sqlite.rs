//! SQLite checkpoint with atomic record updates.

use std::{collections::BTreeMap, fs::File, io, path::Path, sync::Arc, time::Duration};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, limits::Limit,
};
use rustix::fs::OFlags;
use tokio::sync::Mutex;

use solti_agent::{Changes, CheckpointIndex, CheckpointRecord};

use crate::{
    CHECKPOINT, Checkpoint, DATABASE, Directory, LIMIT, Limited, Store, StoreError, decode,
    private_file,
};

/// An exclusive SQLite checkpoint in a dedicated directory.
///
/// A transaction commits the index and all affected records. The same 128 MiB
/// serialized limit applies as for [`crate::FileStore`]. Journal and database
/// contents are cleartext. Keep the directory under trusted local control.
#[derive(Debug)]
pub struct SqliteStore(Arc<Mutex<Database>>);

#[derive(Debug)]
struct Database {
    // Close SQLite before releasing the SDK's cross-process writer lock.
    conn: Connection,
    legacy: bool,
    _directory: Directory,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid SQLite checkpoint database",
    )
}

impl SqliteStore {
    /// Locks an existing directory owned by the effective user and opens
    /// `state.sqlite3`. Opening and SQLite journal recovery are synchronous.
    /// Opening or loading a v1 database preserves its format. The first
    /// successful save upgrades it atomically to v2, which older SDKs cannot
    /// open. Restoring an agent can trigger this save during startup.
    ///
    /// # Errors
    /// Refuses competing writers, JSON checkpoints, unsafe database or journal
    /// files, unsupported schemas, and filesystem or SQLite failures.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let directory = Directory::lock(path.as_ref(), CHECKPOINT)?;
        let path = directory.path.join(DATABASE);
        for suffix in ["-journal", "-wal", "-shm"] {
            let sidecar = directory.path.join(format!("{DATABASE}{suffix}"));
            match private_file(&sidecar, OFlags::RDWR) {
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        // Pre-create the database with 0600 before SQLite can open it under
        // a more permissive umask. Empty, pre-existing files fail closed.
        let fresh = match private_file(&path, OFlags::RDWR | OFlags::CREATE | OFlags::EXCL) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if private_file(&path, OFlags::RDWR)?.metadata()?.len() == 0 {
                    return Err(invalid().into());
                }
                false
            }
            Err(e) => return Err(e.into()),
        };
        let mut conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let legacy = initialize(&mut conn, fresh)?;
        if fresh {
            File::open(&directory.path)?.sync_all()?;
        }
        let database = Database {
            conn,
            legacy,
            _directory: directory,
        };
        Ok(Self(Arc::new(Mutex::new(database))))
    }
}

fn initialize(conn: &mut Connection, fresh: bool) -> Result<bool, StoreError> {
    conn.busy_timeout(Duration::ZERO)?;
    // SQLite applies this limit to complete rows, including encoding overhead.
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, LIMIT as i32 + 4096)?;
    conn.execute_batch(
        "PRAGMA trusted_schema = OFF;
             PRAGMA synchronous = EXTRA;
             PRAGMA fullfsync = ON;
             PRAGMA temp_store = MEMORY;",
    )?;
    let mut legacy = false;
    if !fresh {
        let id: u32 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
        let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if id != 0x534f_4c54 || !matches!(version, 1 | 2) {
            return Err(invalid().into());
        }
        legacy = version == 1;
    }
    let journal: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
    let locking: String = conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |r| r.get(0))?;
    if journal != "delete" || locking != "exclusive" {
        return Err(invalid().into());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Exclusive)?;
    if fresh {
        tx.execute_batch(
            "PRAGMA application_id = 0x534f4c54;
                 CREATE TABLE checkpoint (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    payload BLOB
                 ) STRICT;
                 INSERT INTO checkpoint (id, payload) VALUES (1, NULL);",
        )?;
        tx.execute_batch(CREATE_ROWS)?;
    }
    // Only a present row with a NULL payload represents a fresh database.
    // A missing row must never silently reset deduplication.
    let id: i64 = tx.query_row("SELECT id FROM checkpoint LIMIT 1", [], |r| r.get(0))?;
    if id != 1 {
        return Err(invalid().into());
    }
    tx.commit()?;
    Ok(legacy)
}

// Version 1 held the entire checkpoint in checkpoint.payload. Delay the upgrade
// until the agent has validated the snapshot and is committing its replacement.
const CREATE_ROWS: &str = "
    CREATE TABLE records (id TEXT PRIMARY KEY, payload BLOB NOT NULL) STRICT;
    ALTER TABLE checkpoint ADD COLUMN entries INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE checkpoint ADD COLUMN bytes INTEGER NOT NULL DEFAULT 0;
    PRAGMA user_version = 2;";

// Include the quoted ID, the colon and a trailing comma in each row's size.
fn row_bytes(id: &str, payload: u64) -> Result<u64, StoreError> {
    Ok(serde_json::to_vec(id)?.len() as u64 + 2 + payload)
}

fn check_size(index: u64, rows: u64) -> Result<(), StoreError> {
    // The complete JSON snapshot adds ,"records":{} and omits the last comma.
    let overhead = br#","records":{}"#.len() as u64;
    if rows.saturating_sub(1).saturating_add(index + overhead) > LIMIT {
        return Err(io::Error::from(io::ErrorKind::FileTooLarge).into());
    }
    Ok(())
}

struct Delta {
    updated: Vec<String>,
    evicted: Option<String>,
}

impl Database {
    fn load_legacy(&self) -> Result<Option<Checkpoint>, StoreError> {
        let kind: String = self.conn.query_row(
            "SELECT typeof(payload) FROM checkpoint WHERE id = 1",
            [],
            |r| r.get(0),
        )?;
        match kind.as_str() {
            "null" => return Ok(None),
            "blob" => (),
            _ => return Err(invalid().into()),
        }
        let mut blob = self
            .conn
            .blob_open("main", "checkpoint", "payload", 1, true)?;
        let len = blob.len() as u64;
        let state = decode(&mut blob, len)?;
        blob.close()?;
        Ok(Some(state))
    }

    fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        if self.legacy {
            return self.load_legacy();
        }
        let (count, bytes, index_len): (u32, u32, Option<u32>) = self.conn.query_row(
            "SELECT entries, bytes, length(payload) FROM checkpoint WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let (found, min_bytes): (u32, u32) = self.conn.query_row(
            "SELECT count(*), coalesce(sum(length(payload) + length(CAST(id AS BLOB)) + 4), 0) FROM records",
            [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if count != found || min_bytes > bytes {
            return Err(invalid().into());
        }
        let Some(index_len) = index_len else {
            return if count == 0 && bytes == 0 {
                Ok(None)
            } else {
                Err(invalid().into())
            };
        };
        check_size(index_len.into(), bytes.into())?;
        let payload: Vec<u8> =
            self.conn
                .query_row("SELECT payload FROM checkpoint WHERE id=1", [], |r| {
                    r.get(0)
                })?;
        let index: CheckpointIndex<'_> = serde_json::from_slice(&payload)?;
        let mut records = BTreeMap::new();
        let mut measured = 0;
        let mut stmt = self.conn.prepare("SELECT id, payload FROM records")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let value = row.get_ref(1)?.as_blob()?;
            measured += row_bytes(&id, value.len() as u64)?;
            records.insert(id, serde_json::from_slice(value)?);
        }
        if measured != u64::from(bytes) || records.len() != count as usize {
            return Err(invalid().into());
        }
        Ok(Some(index.with_records(records)))
    }

    fn save(&mut self, state: &Checkpoint, delta: Option<Delta>) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if self.legacy {
            tx.execute_batch(CREATE_ROWS)?;
        }
        let mut bytes: u64 = 0;
        let mut payload = Vec::new();
        let mut put = |id: &str, record: &CheckpointRecord, used: u64| -> Result<u64, StoreError> {
            payload.clear();
            serde_json::to_writer(
                Limited {
                    inner: &mut payload,
                    remaining: LIMIT,
                },
                record,
            )?;
            let total = used + row_bytes(id, payload.len() as u64)?;
            check_size(0, total)?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO records(id, payload) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET payload=excluded.payload",
            )?;
            if stmt.execute((id, &payload))? != 1 {
                return Err(invalid().into());
            }
            Ok(total)
        };
        if let Some(delta) = delta.filter(|_| !self.legacy) {
            bytes = tx
                .query_row("SELECT bytes FROM checkpoint WHERE id=1", [], |r| {
                    r.get::<_, u32>(0)
                })?
                .into();
            if let Some(old) = delta.evicted {
                let size = previous(&tx, &old)?.ok_or_else(invalid)?;
                if tx.execute("DELETE FROM records WHERE id=?1", [&old])? != 1 {
                    return Err(invalid().into());
                }
                bytes = bytes.checked_sub(size).ok_or_else(invalid)?;
            }
            // Subtract every replaced row first. A growing record may be
            // offset by a shrinking one later in the same transaction.
            for id in &delta.updated {
                let old = previous(&tx, id)?.unwrap_or(0);
                bytes = bytes.checked_sub(old).ok_or_else(invalid)?;
            }
            for id in delta.updated {
                let record = state.records().get(&id).ok_or_else(invalid)?;
                bytes = put(&id, record, bytes)?;
            }
        } else {
            tx.execute("DELETE FROM records", [])?;
            for (id, record) in state.records() {
                bytes = put(id, record, bytes)?;
            }
        }
        payload.clear();
        serde_json::to_writer(
            Limited {
                inner: &mut payload,
                remaining: LIMIT,
            },
            &state.index(),
        )?;
        check_size(payload.len() as u64, bytes)?;
        if tx.execute(
            "UPDATE checkpoint SET payload=?1, entries=?2, bytes=?3 WHERE id=1",
            (
                &payload,
                u32::try_from(state.records().len())?,
                u32::try_from(bytes)?,
            ),
        )? != 1
        {
            return Err(invalid().into());
        }
        tx.commit()?;
        self.legacy = false;
        Ok(())
    }
}

fn previous(tx: &Transaction<'_>, id: &str) -> Result<Option<u64>, StoreError> {
    let size: Option<u32> = tx
        .prepare_cached("SELECT length(payload) FROM records WHERE id=?1")?
        .query_row([id], |r| r.get(0))
        .optional()?;
    size.map(|n| row_bytes(id, n.into())).transpose()
}

impl SqliteStore {
    async fn commit(&self, state: &Checkpoint, delta: Option<Delta>) -> Result<(), StoreError> {
        let mut database = self.0.clone().lock_owned().await;
        let snapshot = state.clone();
        tokio::task::spawn_blocking(move || database.save(&snapshot, delta)).await?
    }
}

impl Store for SqliteStore {
    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        let database = self.0.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || database.load()).await?
    }

    async fn save(&self, state: &Checkpoint) -> Result<(), StoreError> {
        self.commit(state, None).await
    }

    async fn save_changes(
        &self,
        state: &Checkpoint,
        changes: Changes<'_>,
    ) -> Result<(), StoreError> {
        let delta = Delta {
            updated: changes.updated().map(str::to_owned).collect(),
            evicted: changes.evicted().map(str::to_owned),
        };
        self.commit(state, Some(delta)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_size_includes_escaped_keys_and_map_punctuation() {
        let key = "é\"\\";
        let rows = row_bytes(key, 4).unwrap() + row_bytes("b", 4).unwrap();
        let map = serde_json::json!({ "records": { (key): null, "b": null } });
        let extra = serde_json::to_vec(&map).unwrap().len() as u64 - 1;
        assert!(check_size(LIMIT - extra, rows).is_ok());
        assert!(check_size(LIMIT - extra + 1, rows).is_err());
    }
}

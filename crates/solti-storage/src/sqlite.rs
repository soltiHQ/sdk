//! Optional SQLite single-row checkpoint.

use std::{fs::File, io, path::Path, sync::Arc, time::Duration};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, limits::Limit};
use rustix::fs::OFlags;
use tokio::sync::Mutex;

use crate::{
    CHECKPOINT, Checkpoint, DATABASE, Directory, LIMIT, Store, StoreError, decode, encode,
    private_file,
};

/// An exclusive SQLite checkpoint in a dedicated directory.
///
/// Saves replace one versioned JSON blob in a transaction. The same 128 MiB
/// serialized limit applies as for [`crate::FileStore`]. Journal and database
/// contents are cleartext. Keep the directory under trusted local control.
#[derive(Debug)]
pub struct SqliteStore(Arc<Mutex<Database>>);

#[derive(Debug)]
struct Database {
    // Close SQLite before releasing the SDK's cross-process writer lock.
    conn: Connection,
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
    /// `state.sqlite3`. Call once at startup. Opening and recovery are synchronous.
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
        initialize(&mut conn, fresh)?;
        if fresh {
            File::open(&directory.path)?.sync_all()?;
        }
        let database = Database {
            conn,
            _directory: directory,
        };
        Ok(Self(Arc::new(Mutex::new(database))))
    }
}

fn initialize(conn: &mut Connection, fresh: bool) -> Result<(), StoreError> {
    conn.busy_timeout(Duration::ZERO)?;
    // SQLite applies this limit to complete rows, including encoding overhead.
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, LIMIT as i32 + 4096)?;
    conn.execute_batch(
        "PRAGMA trusted_schema = OFF;
             PRAGMA synchronous = EXTRA;
             PRAGMA fullfsync = ON;
             PRAGMA temp_store = MEMORY;",
    )?;
    if !fresh {
        let id: u32 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
        let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if id != 0x534f_4c54 || version != 1 {
            return Err(invalid().into());
        }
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
                 PRAGMA user_version = 1;
                 CREATE TABLE checkpoint (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    payload BLOB
                 ) STRICT;
                 INSERT INTO checkpoint (id, payload) VALUES (1, NULL);",
        )?;
    }
    // Only a present row with a NULL payload represents a fresh database.
    // A missing row must never silently reset deduplication.
    let id: i64 = tx.query_row("SELECT id FROM checkpoint LIMIT 1", [], |r| r.get(0))?;
    if id != 1 {
        return Err(invalid().into());
    }
    tx.commit()?;
    Ok(())
}

impl Database {
    fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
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

    fn save(&mut self, state: &Checkpoint) -> Result<(), StoreError> {
        // Measure against the same byte limit before reserving a zeroblob.
        // Both passes stream the opaque checkpoint without a full JSON buffer.
        let size = encode(io::sink(), state)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "UPDATE checkpoint SET payload = zeroblob(?1) WHERE id = 1",
            [i64::try_from(size)?],
        )? != 1
        {
            return Err(invalid().into());
        }
        let mut blob = tx.blob_open("main", "checkpoint", "payload", 1, false)?;
        if encode(&mut blob, state)? != size {
            return Err(invalid().into());
        }
        blob.close()?;
        tx.commit()?;
        Ok(())
    }
}

impl Store for SqliteStore {
    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        let database = self.0.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || database.load()).await?
    }

    async fn save(&self, state: &Checkpoint) -> Result<(), StoreError> {
        let mut database = self.0.clone().lock_owned().await;
        let snapshot = state.clone();
        tokio::task::spawn_blocking(move || database.save(&snapshot)).await?
    }
}

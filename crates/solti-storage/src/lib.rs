//! Single-writer filesystem and optional SQLite checkpoints for [`solti_agent::Agent`].
//!
//! Use a dedicated, trusted local directory with stable ownership and support
//! for file locking, atomic rename and fsync. State includes cleartext workload
//! inputs and outputs. Use references to local secrets. For encrypted or shared
//! storage supply an application implementation of [`Store`].

#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStore;

use rustix::{
    fs::{Mode, OFlags, open},
    process::geteuid,
};
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;

pub use solti_agent::{
    Changes, Checkpoint, CheckpointIndex, CheckpointRecord, Memory, Store, StoreError,
};

const CHECKPOINT: &str = "state.json";
const STAGING: &str = ".solti-state.json.tmp";
const DATABASE: &str = "state.sqlite3";
const LIMIT: u64 = 128 * 1024 * 1024;

/// A private checkpoint directory. The lock is held until the last in-flight
/// filesystem operation finishes, even if its waiting task was cancelled.
#[derive(Debug)]
pub struct FileStore(Arc<Mutex<Directory>>);

#[derive(Debug)]
struct Directory {
    path: PathBuf,
    _lock: File,
}

fn private_file(path: &Path, flags: OFlags) -> io::Result<File> {
    let file = File::from(open(
        path,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.permissions().mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.uid() != geteuid().as_raw()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a regular state file owned by the effective user with one link and no group or other permissions",
        ));
    }
    Ok(file)
}

impl FileStore {
    /// Locks a directory owned by the effective user at startup. Keep the directory
    /// and its ancestors under trusted control. Checkpoints are capped at 128 MiB.
    /// Reserves `.solti-state.json.tmp` and discards an interrupted write at
    /// that path after acquiring the lock. Older random temporary names remain.
    ///
    /// # Errors
    /// Refuses writable-by-group or world-writable directories, another writer,
    /// unsafe lock or staging files, existing SQLite state, and other filesystem errors.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let directory = Directory::lock(path.as_ref(), DATABASE)?;
        let staging = directory.path.join(STAGING);
        match private_file(&staging, OFlags::RDONLY) {
            Ok(_file) => {
                fs::remove_file(staging)?;
                File::open(&directory.path)?.sync_all()?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        Ok(Self(Arc::new(Mutex::new(directory))))
    }
}

impl Directory {
    fn lock(path: &Path, other_backend: &str) -> io::Result<Self> {
        let path = fs::canonicalize(path)?;
        let meta = fs::metadata(&path)?;
        if !meta.is_dir()
            || meta.permissions().mode() & 0o022 != 0
            || meta.uid() != geteuid().as_raw()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a state directory owned by the effective user without group or other write permission",
            ));
        }
        let lock = private_file(&path.join("state.lock"), OFlags::RDWR | OFlags::CREATE)?;
        lock.try_lock().map_err(|err| match err {
            fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "state directory is already locked by another writer",
            ),
            fs::TryLockError::Error(err) => err,
        })?;
        // Switching backends in place could silently reset deduplication.
        match fs::symlink_metadata(path.join(other_backend)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "directory contains state from another backend",
                ));
            }
        }
        Ok(Self { path, _lock: lock })
    }

    fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        let file = match private_file(&self.path.join(CHECKPOINT), OFlags::RDONLY) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let len = file.metadata()?.len();
        Ok(Some(decode(file, len)?))
    }

    fn save(&self, state: &Checkpoint) -> Result<(), StoreError> {
        let mut temp = tempfile::Builder::new()
            .prefix(STAGING)
            .rand_bytes(0)
            .tempfile_in(&self.path)?;
        encode(temp.as_file_mut(), state)?;
        temp.as_file().sync_all()?;
        temp.persist(self.path.join(CHECKPOINT))
            .map_err(|e| e.error)?;
        File::open(&self.path)?.sync_all()?;
        Ok(())
    }
}

fn decode(input: impl Read, len: u64) -> Result<Checkpoint, StoreError> {
    if len > LIMIT {
        return Err(io::Error::from(io::ErrorKind::FileTooLarge).into());
    }
    let mut reader = BufReader::new(input.take(len + 1));
    let state = serde_json::from_reader(&mut reader)?;
    if reader.get_ref().limit() != 1 {
        return Err(io::Error::from(io::ErrorKind::InvalidData).into());
    }
    Ok(state)
}

fn encode(inner: impl Write, state: &Checkpoint) -> Result<u64, StoreError> {
    let mut writer = BufWriter::new(Limited {
        inner,
        remaining: LIMIT,
    });
    serde_json::to_writer(&mut writer, state)?;
    writer.flush()?;
    Ok(LIMIT - writer.get_ref().remaining)
}

struct Limited<W> {
    inner: W,
    remaining: u64,
}

impl<W: Write> Write for Limited<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let written = self.inner.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Store for FileStore {
    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        let directory = self.0.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || directory.load()).await?
    }

    async fn save(&self, state: &Checkpoint) -> Result<(), StoreError> {
        let directory = self.0.clone().lock_owned().await;
        let snapshot = state.clone();
        tokio::task::spawn_blocking(move || directory.save(&snapshot)).await?
    }
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

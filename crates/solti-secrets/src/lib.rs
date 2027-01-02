//! Host-provisioned single-line secrets.
//!
//! Construct a [`File`] or [`Env`] from trusted startup configuration. Hand
//! workloads a [`Provider`] bound to one logical credential. Each call reads a
//! fresh value, so a host can rotate credentials without updating a task.
//!
//! ```
//! use solti_secrets::Secret;
//!
//! let token = Secret::new("example")?;
//! assert_eq!(token.expose(), "example");
//! assert_eq!(format!("{token:?}"), "Secret([REDACTED])");
//! # Ok::<_, std::io::Error>(())
//! ```

#![forbid(unsafe_code)]

use std::{
    ffi::OsString,
    fmt,
    fs::File as FsFile,
    io::{self, Read},
    os::unix::{ffi::OsStringExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};

use rustix::fs::{Mode, OFlags, open};
use zeroize::Zeroizing;

/// Maximum size of a secret or a secret file, including any line ending.
pub const MAX_SECRET_BYTES: usize = 64 * 1024;

/// A UTF-8 value omitted from debug formatting and zeroized on drop.
/// Other copies made by providers and consumers have independent lifetimes.
pub struct Secret(Zeroizing<String>);

impl Secret {
    /// Validates an owned or borrowed single-line value from a custom provider.
    /// Surrounding spaces are preserved. Only [`Secret::read`] strips a file terminator.
    ///
    /// # Errors
    /// Rejects blank values, LF, CR, NUL and values over [`MAX_SECRET_BYTES`].
    pub fn new(value: impl Into<String>) -> io::Result<Self> {
        Self::validate(Zeroizing::new(value.into()))
    }

    fn validate(value: Zeroizing<String>) -> io::Result<Self> {
        if value.len() > MAX_SECRET_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        if value.trim().is_empty() || value.contains(['\n', '\r', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected one nonempty secret",
            ));
        }
        Ok(Self(value))
    }

    /// Reads at most 64 KiB from a regular file. Refuses final symlinks,
    /// group writes, and all access by others. Accepts one optional LF or CRLF.
    /// The host must control the file's owner, group and parent directories.
    ///
    /// # Errors
    /// Returns an I/O error for unsafe permissions or malformed input.
    pub fn read(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = FsFile::from(open(
            path.as_ref(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o027 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a private secret file",
            ));
        }
        let mut raw = Zeroizing::new(String::with_capacity(MAX_SECRET_BYTES + 1));
        file.take((MAX_SECRET_BYTES + 1) as u64)
            .read_to_string(&mut raw)?;
        if raw.len() > MAX_SECRET_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        if raw.ends_with('\n') {
            raw.pop();
            if raw.ends_with('\r') {
                raw.pop();
            }
        }
        Self::validate(raw)
    }

    /// Borrows the sensitive text. Never log it or put it in request bodies.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

/// One locally selected credential source. Loading takes no caller-controlled
/// path, variable name or secret ID. Keep provider-specific errors free of values.
pub trait Provider: Send + Sync {
    /// Provider-specific failure.
    type Error: Send;

    /// Resolves the credential now, without caching.
    ///
    /// # Errors
    /// Returns a provider-specific failure for missing or invalid credentials.
    fn load(&self) -> impl Future<Output = Result<Secret, Self::Error>> + Send;
}

/// A fixed host file. Reads use the Tokio blocking pool.
#[derive(Clone)]
pub struct File(PathBuf);

impl File {
    /// Binds a host-configured path. The file is opened on each load.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }
}

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("File([REDACTED])")
    }
}

impl Provider for File {
    type Error = io::Error;

    async fn load(&self) -> io::Result<Secret> {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || Secret::read(path)).await?
    }
}

/// One process environment variable. The host owns the original value.
/// Loading a secret does not clear that variable or control child inheritance.
#[derive(Clone)]
pub struct Env(OsString);

impl Env {
    /// Binds a host-configured variable name. Validation occurs on load.
    pub fn new(variable: impl Into<OsString>) -> Self {
        Self(variable.into())
    }
}

impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Env([REDACTED])")
    }
}

impl Provider for Env {
    type Error = io::Error;

    async fn load(&self) -> io::Result<Secret> {
        let name = self.0.as_encoded_bytes();
        if name.is_empty() || name.contains(&b'=') || name.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let value = std::env::var_os(&self.0).ok_or(io::ErrorKind::NotFound)?;
        let bytes = Zeroizing::new(value.into_vec());
        if bytes.len() > MAX_SECRET_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
        Secret::new(text)
    }
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

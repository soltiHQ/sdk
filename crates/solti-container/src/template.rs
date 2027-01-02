use std::{ffi::OsString, fmt, time::Duration};

use zeroize::Zeroizing;

use crate::Error;

/// Resource and identity policy applied to every invocation of a template.
/// All fields must be positive. Use a dedicated non-root UID and GID.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// CPU quota in thousandths of a core. Default 1000.
    pub milli_cpus: u32,
    /// RAM and combined RAM + swap cap in bytes. Default 256 MiB.
    pub memory_bytes: u64,
    /// Maximum process count. Default 64.
    pub pids: u32,
    /// Numeric user identity in the container. Default 65534.
    pub uid: u32,
    /// Numeric primary group in the container. Default 65534.
    pub gid: u32,
    /// Deadline for the attached start command. Default 5 minutes.
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            milli_cpus: 1000,
            memory_bytes: 256 * 1024 * 1024,
            pids: 64,
            uid: 65534,
            gid: 65534,
            timeout: Duration::from_secs(300),
        }
    }
}

/// Host-owned template. The engine never accepts runtime arguments from a request.
pub struct Template {
    pub(crate) image: String,
    pub(crate) args: Vec<OsString>,
    pub(crate) limits: Limits,
    pub(crate) secrets: Vec<Zeroizing<Vec<u8>>>,
}

impl fmt::Debug for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Template")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl Template {
    /// Chooses an already-present image by `repository@sha256:<64 lowercase hex digits>`.
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            args: Vec::new(),
            limits: Limits::default(),
            secrets: Vec::new(),
        }
    }

    /// Appends literal workload arguments after the pinned image reference.
    #[must_use]
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Applies custom resource limits.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Hides entire captured lines containing this literal.
    #[must_use]
    pub fn redact(mut self, secret: impl AsRef<[u8]>) -> Self {
        self.secrets.push(Zeroizing::new(secret.as_ref().to_vec()));
        self
    }

    /// Checks the host template before admission. The engine validates
    /// registry and repository syntax when creating the container.
    ///
    /// # Errors
    /// Rejects non-digest image references, unsafe option-like paths,
    /// invalid limits, NUL arguments and invalid redaction patterns.
    pub fn validate(&self) -> Result<(), Error> {
        let (repository, digest) = self
            .image
            .split_once("@sha256:")
            .ok_or(Error::Invalid("image digest required"))?;
        if !repository
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !repository
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
            || !full_id(digest)
        {
            return Err(Error::Invalid("invalid pinned image"));
        }
        let l = self.limits;
        if l.milli_cpus == 0
            || l.memory_bytes == 0
            || l.memory_bytes > i64::MAX as u64
            || l.pids == 0
            || l.uid == 0
            || l.gid == 0
            || l.timeout.is_zero()
            || tokio::time::Instant::now().checked_add(l.timeout).is_none()
        {
            return Err(Error::Invalid("invalid limits"));
        }
        if self.args.iter().any(|a| a.as_encoded_bytes().contains(&0))
            || self
                .secrets
                .iter()
                .any(|s| s.is_empty() || s.contains(&b'\n'))
        {
            return Err(Error::Invalid("invalid argument or redaction"));
        }
        Ok(())
    }
}

pub(crate) fn full_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

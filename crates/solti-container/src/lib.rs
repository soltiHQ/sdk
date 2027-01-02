//! Host-authorized, digest-pinned containers via a local Docker-compatible CLI.
//!
//! Register trusted [`Template`]s on an [`Engine`]. A request selects only a
//! name. Invocation ownership extends through forced removal, including if
//! the caller drops its future. Keep Tokio running and await [`Engine::drain`]
//! during shutdown. Check [`Engine::unresolved`] on failures.
//!
//! Running a CLI grants access to its daemon. Use a dedicated restricted
//! daemon, trusted images and a host-controlled binary, environment and
//! working directory. A host crash or an unavailable daemon may leave
//! containers behind. Reconcile those separately by the generated names.

#![forbid(unsafe_code)]

mod lifecycle;
mod template;

use std::{
    collections::{BTreeMap, btree_map::Entry},
    ffi::OsString,
    fmt,
    future::{pending, ready},
    path::PathBuf,
    pin::pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use solti_process::{Cleanup, Command};
pub use solti_process::{Output, Stream};
pub use template::{Limits, Template};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

/// A failed admission, engine operation or cleanup. Command output is omitted.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The host did not register the requested operation.
    #[error("unregistered container operation")]
    Denied,
    /// The name is already registered.
    #[error("duplicate container operation")]
    Duplicate,
    /// A host setting failed validation.
    #[error("invalid container configuration: {0}")]
    Invalid(&'static str),
    /// All local slots are occupied, including those waiting for removal.
    #[error("container limit reached")]
    Busy,
    /// A previous cleanup could not be confirmed.
    #[error("unresolved container ownership, inspect Engine::unresolved")]
    Unresolved,
    /// Could not generate a unique instance name.
    #[error("container name generation failed")]
    Name,
    /// Cancellation was observed and any owned container was removed.
    #[error("container cancelled")]
    Cancelled,
    /// The application deadline elapsed.
    #[error("container timed out")]
    Timeout,
    /// An engine CLI invocation failed.
    #[error("engine invocation failed")]
    Process(#[source] solti_process::Error),
    /// The CLI did not return a verifiable container ID. Check the generated name.
    #[error("container creation not confirmed for {name}")]
    Create {
        /// Generated instance name, independent of the remote request.
        name: String,
        /// Underlying process error if present.
        #[source]
        source: Option<solti_process::Error>,
    },
    /// The engine did not confirm a finished container and valid exit code.
    #[error("container exit could not be verified")]
    Status,
    /// Failed to confirm removal. Inspect this name on the daemon.
    #[error("container removal not confirmed for {name}")]
    Cleanup {
        /// Generated instance name.
        name: String,
        /// CLI failure when removing the container.
        #[source]
        source: solti_process::Error,
    },
    /// The Tokio owner task failed unexpectedly.
    #[error("container owner lost")]
    Owner,
}

/// Local host policy and shared admission budget. Share via `Arc` after setup.
pub struct Engine {
    cli: Command,
    templates: BTreeMap<String, Arc<Template>>,
    slots: Arc<Semaphore>,
    limit: u32,
    unresolved: Arc<Mutex<Vec<String>>>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("templates", &self.templates.len())
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Selects an absolute Docker-compatible executable and a per-engine limit.
    ///
    /// # Errors
    /// Rejects invalid paths, zero or out-of-range capacity.
    pub fn new(program: impl Into<PathBuf>, max_containers: usize) -> Result<Self, Error> {
        let cli = Command::new(program)
            .timeout(Duration::from_secs(15))
            .grace(Duration::from_millis(250));
        cli.validate().map_err(Error::Process)?;
        if !(1..=Semaphore::MAX_PERMITS.min(u32::MAX as usize)).contains(&max_containers) {
            return Err(Error::Invalid("invalid container count"));
        }
        Ok(Self {
            cli,
            templates: BTreeMap::new(),
            slots: Arc::new(Semaphore::new(max_containers)),
            limit: max_containers as u32,
            unresolved: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Configures one trusted CLI variable, for example `DOCKER_HOST`.
    /// The environment starts empty. This does not set container variables.
    #[must_use]
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.cli = self.cli.env(key, value);
        self
    }

    /// Authorizes a complete immutable template under an exact operation name.
    ///
    /// # Errors
    /// Rejects malformed templates, empty names and duplicate bindings.
    pub fn allow(&mut self, name: impl Into<String>, template: Template) -> Result<(), Error> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(Error::Invalid("empty operation name"));
        }
        template.validate()?;
        match self.templates.entry(name) {
            Entry::Vacant(slot) => {
                slot.insert(Arc::new(template));
                Ok(())
            }
            Entry::Occupied(_) => Err(Error::Duplicate),
        }
    }

    /// Runs one authorized template. Inspect the returned exit status.
    ///
    /// # Errors
    /// See [`Self::run_until`].
    pub async fn run(&self, name: &str) -> Result<Output, Error> {
        self.run_until(name, pending()).await
    }

    /// Runs until completion or cancellation. Creation and removal have
    /// independent deadlines. Cancellation during creation waits for a verified
    /// ID before cleanup. Dropping this future requests asynchronous cleanup.
    ///
    /// # Errors
    /// Reports admission, execution and cleanup failures. An uncertain removal
    /// overrides any workload result and blocks new admission on this engine.
    pub async fn run_until(
        &self,
        name: &str,
        cancel: impl Future<Output = ()>,
    ) -> Result<Output, Error> {
        self.run_tracked(name, cancel, Cleanup::default()).await
    }

    #[doc(hidden)]
    pub async fn run_tracked(
        &self,
        name: &str,
        cancel: impl Future<Output = ()>,
        cleanup: Cleanup,
    ) -> Result<Output, Error> {
        let template = self.templates.get(name).ok_or(Error::Denied)?.clone();
        self.cli.validate().map_err(Error::Process)?;
        let mut cancel = pin!(cancel);
        tokio::select! {
            biased;
            () = &mut cancel => return Err(Error::Cancelled),
            () = ready(()) => (),
        }
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        if !self.unresolved().is_empty() {
            return Err(Error::Unresolved);
        }
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| Error::Name)?;
        let lease = Lease {
            name: format!("solti-{:032x}", u128::from_be_bytes(bytes)),
            unresolved: self.unresolved.clone(),
            _permit: permit,
            cleanup,
        };
        let (tx, stop) = oneshot::channel();
        let mut owner = tokio::spawn(lifecycle::run(self.cli.clone(), template, lease, stop));
        let result = tokio::select! {
            biased;
            result = &mut owner => result,
            () = &mut cancel => {
                drop(tx);
                owner.await
            },
        };
        result.map_err(|_| Error::Owner)?
    }

    /// Names of containers with a verified ID whose removal could not be
    /// confirmed. A failed create can leave a labelled object outside this list.
    pub fn unresolved(&self) -> Vec<String> {
        self.unresolved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Waits for all owners to finish cleanup. Stop dispatching before draining.
    ///
    /// # Errors
    /// Returns [`Error::Unresolved`] if removal of a known ID is unconfirmed.
    /// Success does not rule out objects left by failed create requests.
    pub async fn drain(&self) -> Result<(), Error> {
        let _all = self
            .slots
            .acquire_many(self.limit)
            .await
            .map_err(|_| Error::Owner)?;
        if self.unresolved().is_empty() {
            Ok(())
        } else {
            Err(Error::Unresolved)
        }
    }
}

struct Lease {
    name: String,
    unresolved: Arc<Mutex<Vec<String>>>,
    _permit: OwnedSemaphorePermit,
    cleanup: Cleanup,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.cleanup.armed {
            self.unresolved
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(std::mem::take(&mut self.name));
        }
    }
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

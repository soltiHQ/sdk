use std::sync::Arc;
use thiserror::Error;

/// Optional handler return error for a public reason or an acknowledged stop.
/// Return this exact type, directly or inside a `Box<dyn Error + Send + Sync>`.
/// Other domain errors stay opaque to the agent.
#[derive(Debug, Clone, Copy, Error)]
pub enum HandlerError {
    /// A requested stop ended the operation. Without a stop request this
    /// is an ordinary application failure.
    #[error("handler cancelled")]
    Cancelled,
    /// Explicitly publish a static, non-sensitive application code.
    /// Invalid codes are omitted. See [`crate::ApplicationCode`].
    #[error("application failure")]
    Code(&'static str),
}

#[derive(Debug)]
pub(super) enum JobError {
    Failure(crate::Failure),
    Cancelled,
    Code(crate::ApplicationCode),
}

impl From<crate::Failure> for JobError {
    fn from(reason: crate::Failure) -> Self {
        Self::Failure(reason)
    }
}

impl JobError {
    // Match only explicit types at the existing type-erasure boundary.
    // Never format an arbitrary application error or inspect its source chain.
    pub(super) fn handler<E: 'static>(error: E) -> Self {
        fn typed<T: std::error::Error + 'static>(error: &dyn std::any::Any) -> Option<&T> {
            error.downcast_ref().or_else(|| {
                error
                    .downcast_ref::<Box<dyn std::error::Error + Send + Sync>>()?
                    .downcast_ref()
            })
        }
        #[cfg(feature = "process")]
        if matches!(typed(&error), Some(solti_process::Error::Cancelled)) {
            return Self::Cancelled;
        }
        #[cfg(feature = "container")]
        if matches!(typed(&error), Some(solti_container::Error::Cancelled)) {
            return Self::Cancelled;
        }
        match typed(&error) {
            Some(HandlerError::Cancelled) => Self::Cancelled,
            Some(HandlerError::Code(code)) => crate::ApplicationCode::try_from(*code)
                .map(Self::Code)
                .unwrap_or(Self::Failure(crate::Failure::Application)),
            None => Self::Failure(crate::Failure::Application),
        }
    }
}

/// Local input diagnostics. Formatting only shows the registered operation and version.
#[derive(Error)]
#[error("invalid input for operation {operation} v{version}")]
pub struct InputError {
    pub(super) operation: String,
    pub(super) version: u32,
    pub(super) detail: String,
}

impl InputError {
    /// Decoder message or schema validation detail for trusted local inspection.
    /// This can contain arbitrary request values or field names. Keep it out of
    /// reports and logs. This text stays outside the error chain because
    /// error collectors may traverse sources automatically.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Debug for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// Controller, registration or admission error.
#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum AgentError {
    /// Invalid inbox, payload, capacity or timing settings.
    #[error("invalid agent configuration: {0}")]
    InvalidConfig(&'static str),
    /// Underlying supervisor configuration error.
    #[error("runtime configuration failed: {0}")]
    RuntimeConfig(#[from] solti_runtime::ConfigError),
    /// Name, version or revision failed validation.
    #[error("invalid name, version or revision")]
    InvalidRequest,
    /// Local policy denied this request.
    #[error("request denied by local policy")]
    Unauthorized,
    /// Generated input schema could not be compiled.
    #[error("invalid input schema")]
    InvalidSchema,
    /// The name and version are already registered.
    #[error("duplicate operation")]
    Duplicate,
    /// The name, version or invocation kind is unsupported.
    #[error("unknown operation or version")]
    Unsupported,
    /// The current catalog cannot run this saved resource. Its intent is retained.
    #[error("unsupported resource {id:?}, operation {operation:?} v{version}, revision {revision}")]
    UnsupportedResource {
        /// Stable resource identity.
        id: String,
        /// Saved operation name.
        operation: String,
        /// Saved operation version.
        version: u32,
        /// Last accepted revision.
        revision: u64,
    },
    /// The registered operation could not decode the supplied input.
    #[error(transparent)]
    InvalidInput(Arc<InputError>),
    /// The JSON input exceeds the configured byte or fixed nesting limit.
    #[error("input exceeds payload limit")]
    PayloadLimit,
    /// ID or revision reused for a different operation or payload.
    #[error("conflicting request")]
    Conflict,
    /// An older resource revision was submitted.
    #[error("stale resource revision")]
    Stale,
    /// No record exists for this ID.
    #[error("unknown ID")]
    NotFound,
    /// All command or resource slots are occupied.
    #[error("agent at capacity")]
    Capacity,
    /// Inbox is full.
    #[error("agent inbox is full")]
    Busy,
    /// Incompatible, corrupt or oversized checkpoint.
    #[error("incompatible agent checkpoint")]
    InvalidCheckpoint,
    /// The backend failed. The agent stops accepting new work.
    #[error("agent storage failed")]
    Storage(#[source] Arc<dyn std::error::Error + Send + Sync>),
    /// Runtime unexpectedly rejected or lost previously accepted work.
    #[error("agent runtime unavailable")]
    Runtime,
    /// An external owner could not confirm cleanup. This ID stays blocked.
    #[error("external cleanup was not confirmed")]
    Cleanup,
    /// Controller is no longer accepting requests.
    #[error("agent closed")]
    Closed,
}

impl AgentError {
    /// Stable machine-readable classification, safe for remote callers.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidConfig(_) => "invalid_config",
            Self::RuntimeConfig(_) => "runtime_config",
            Self::InvalidRequest => "invalid_request",
            Self::Unauthorized => "unauthorized",
            Self::InvalidSchema => "invalid_schema",
            Self::Duplicate => "duplicate",
            Self::Unsupported | Self::UnsupportedResource { .. } => "unsupported",
            Self::InvalidInput(_) => "invalid_input",
            Self::PayloadLimit => "payload_limit",
            Self::Conflict => "conflict",
            Self::Stale => "stale",
            Self::NotFound => "not_found",
            Self::Capacity => "capacity",
            Self::Busy => "busy",
            Self::InvalidCheckpoint => "invalid_checkpoint",
            Self::Storage(_) => "storage",
            Self::Runtime => "runtime",
            Self::Cleanup => "cleanup",
            Self::Closed => "closed",
        }
    }
}

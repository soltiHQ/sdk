use std::sync::Arc;
use thiserror::Error;

/// Controller, registration or admission error.
#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum AgentError {
    /// Invalid inbox, payload, capacity or timing settings.
    #[error("invalid agent limits")]
    InvalidConfig,
    /// Underlying supervisor configuration error.
    #[error("runtime configuration failed")]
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
    #[error("invalid input for operation")]
    InvalidInput,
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
            Self::InvalidConfig => "invalid_config",
            Self::RuntimeConfig(_) => "runtime_config",
            Self::InvalidRequest => "invalid_request",
            Self::Unauthorized => "unauthorized",
            Self::InvalidSchema => "invalid_schema",
            Self::Duplicate => "duplicate",
            Self::Unsupported | Self::UnsupportedResource { .. } => "unsupported",
            Self::InvalidInput => "invalid_input",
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

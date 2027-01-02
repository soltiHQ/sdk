//! Standalone JSON contracts for command and desired-state agents.
//!
//! ```
//! use solti_model::{Request, CommandId};
//! # fn main() -> Result<(), solti_model::ModelError> {
//! let key = CommandId::new("job-1")?;
//! let command = Request::run(&key, "count", 1, [1,2,3])?;
//! assert_eq!(command.id(), key.as_str());
//! let stop = Request::cancel(key)?;
//! assert_eq!(command.id(), stop.id());
//! # Ok(()) }
//! ```

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
mod identity;
use identity::valid_name;
pub use identity::{AgentId, CommandId, ModelError, Operation, ResourceId, Revision, Version};

/// Work supported by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A single execution.
    Command,
    /// An idempotent convergence check.
    Resource,
}

/// Public description of one local registration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    /// Host-assigned name.
    pub operation: String,
    /// Positive contract version.
    pub version: u32,
    /// Allowed invocation mode.
    pub kind: Kind,
    /// Optional JSON Schema generated from the registered input type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
}

/// Incoming operation. All IDs share one namespace. IDs and operation names
/// are case sensitive, nonempty, at most 256 bytes and contain no whitespace
/// or control characters. Contract versions and revisions start at one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Execute a command at most once per retained ID.
    Run {
        /// Deduplication key.
        id: String,
        /// Registered command.
        operation: String,
        /// Contract version.
        version: u32,
        /// Application-defined arguments.
        input: Value,
    },
    /// Create or replace the desired state of one resource.
    Apply {
        /// Stable resource identity.
        id: String,
        /// Registered resource.
        operation: String,
        /// Contract version.
        version: u32,
        /// Monotonically increasing desired state revision.
        revision: u64,
        /// Desired state.
        input: Value,
    },
    /// Stop managing the resource. External state is left in place.
    /// For destructive cleanup, converge to an explicit absent state first.
    Remove {
        /// Stable resource identity.
        id: String,
        /// Must supersede any previously applied revision.
        revision: u64,
    },
    /// Stop a retained command if it is still active.
    Cancel {
        /// Command identity.
        id: String,
    },
    /// Read the latest status of either kind.
    Status {
        /// Command or resource identity.
        id: String,
    },
}

impl Request {
    /// Returns the stable command or resource identity.
    pub fn id(&self) -> &str {
        match self {
            Self::Run { id, .. }
            | Self::Apply { id, .. }
            | Self::Remove { id, .. }
            | Self::Cancel { id }
            | Self::Status { id } => id,
        }
    }

    /// Validate a wire request's structural invariants before dispatch.
    /// Raw serde decoding intentionally preserves invalid envelopes for a
    /// controller to reject on a per-delivery basis.
    ///
    /// # Errors
    /// Rejects invalid identifiers, operation names or zero counters.
    pub fn validate(&self) -> Result<(), ModelError> {
        if !valid_name(self.id()) {
            return Err(ModelError::InvalidName);
        }
        if let Self::Apply { revision, .. } | Self::Remove { revision, .. } = self {
            Revision::new(*revision)?;
        }
        if let Self::Run {
            operation, version, ..
        }
        | Self::Apply {
            operation, version, ..
        } = self
        {
            if !valid_name(operation) {
                return Err(ModelError::InvalidName);
            }
            Version::new(*version)?;
        }
        Ok(())
    }

    /// Create a command with typed input, using names or validated IDs.
    ///
    /// # Errors
    /// Rejects invalid identifiers, versions, or input serialization.
    pub fn run(
        id: impl TryInto<CommandId>,
        operation: impl TryInto<Operation>,
        version: impl TryInto<Version>,
        input: impl Serialize,
    ) -> Result<Self, ModelError> {
        Ok(Self::Run {
            id: id
                .try_into()
                .map_err(|_| ModelError::InvalidName)?
                .into_inner(),
            operation: operation
                .try_into()
                .map_err(|_| ModelError::InvalidName)?
                .into_inner(),
            version: version
                .try_into()
                .map_err(|_| ModelError::InvalidVersion)?
                .get(),
            input: serde_json::to_value(input).map_err(|_| ModelError::Encoding)?,
        })
    }

    /// Set a resource's desired revision using a serializable Rust value.
    ///
    /// # Errors
    /// Rejects invalid identifiers, counters, or input serialization.
    pub fn apply(
        id: impl TryInto<ResourceId>,
        operation: impl TryInto<Operation>,
        version: impl TryInto<Version>,
        revision: impl TryInto<Revision>,
        input: impl Serialize,
    ) -> Result<Self, ModelError> {
        Ok(Self::Apply {
            id: id
                .try_into()
                .map_err(|_| ModelError::InvalidName)?
                .into_inner(),
            operation: operation
                .try_into()
                .map_err(|_| ModelError::InvalidName)?
                .into_inner(),
            version: version
                .try_into()
                .map_err(|_| ModelError::InvalidVersion)?
                .get(),
            revision: revision
                .try_into()
                .map_err(|_| ModelError::InvalidRevision)?
                .get(),
            input: serde_json::to_value(input).map_err(|_| ModelError::Encoding)?,
        })
    }

    /// Stop managing a resource and retain a revision watermark.
    ///
    /// # Errors
    /// Rejects invalid IDs and zero revisions.
    pub fn remove(
        id: impl TryInto<ResourceId>,
        revision: impl TryInto<Revision>,
    ) -> Result<Self, ModelError> {
        Ok(Self::Remove {
            id: id
                .try_into()
                .map_err(|_| ModelError::InvalidName)?
                .into_inner(),
            revision: revision
                .try_into()
                .map_err(|_| ModelError::InvalidRevision)?
                .get(),
        })
    }

    /// Request cancellation of a command.
    ///
    /// # Errors
    /// Rejects invalid command identifiers.
    pub fn cancel(id: impl TryInto<CommandId>) -> Result<Self, ModelError> {
        Ok(Self::Cancel {
            id: id
                .try_into()
                .map_err(|_| ModelError::InvalidName)?
                .into_inner(),
        })
    }

    /// Query a command or resource.
    ///
    /// # Errors
    /// Rejects invalid identifiers.
    pub fn status(id: impl AsRef<str>) -> Result<Self, ModelError> {
        let request = Self::Status {
            id: id.as_ref().into(),
        };
        request.validate()?;
        Ok(request)
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}

/// Latest known lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Admitted, waiting for admission to an attempt, or currently executing.
    Running,
    /// Cooperative stop requested. Cleanup may still be active.
    Stopping,
    /// The command returned a value.
    Succeeded,
    /// An execution failed. Desired state will be reconciled again.
    Failed,
    /// A command or convergence pass was stopped before completion.
    Cancelled,
    /// The last completed check of this revision succeeded. A recheck may be underway.
    Ready,
    /// No longer managed. A revision watermark remains.
    Removed,
    /// The command's result is unknown after interruption.
    Interrupted,
}

/// Sanitized error classification. Application errors and panic text remain local.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    /// Local policy denied a scheduled execution.
    Unauthorized,
    /// Workload returned an error.
    Application,
    /// Failed to serialize output.
    Encoding,
    /// Output exceeded the agent limit.
    OutputLimit,
    /// The attempt timed out. Managed cleanup may extend the wait for this result.
    Timeout,
    /// Handler panicked.
    Panicked,
    /// Supervisor or policy failure.
    Runtime,
}

/// Public, application-defined identifier for an application failure.
/// Accepts 1 to 64 ASCII lowercase letters, digits or underscores.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ApplicationCode(String);

impl ApplicationCode {
    /// The code selected by the handler.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ApplicationCode {
    type Error = ModelError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl TryFrom<&str> for ApplicationCode {
    type Error = ModelError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if (1..=64).contains(&value.len())
            && value
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        {
            Ok(Self(value.to_owned()))
        } else {
            Err(ModelError::InvalidName)
        }
    }
}

/// A receipt or a point-in-time result. Debug formatting omits output and application codes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    /// Stable request identity.
    pub id: String,
    /// Latest applied or removed resource revision. Absent for commands.
    pub revision: Option<u64>,
    /// Current execution state.
    pub phase: Phase,
    /// Whether the runtime accepted a stop request. Cooperative cleanup can
    /// still return success or an application error. Inspect both this flag
    /// and the phase when deciding whether to repeat a command.
    #[serde(default)]
    pub stop_requested: bool,
    /// Application result on success.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some_value"
    )]
    pub output: Option<Value>,
    /// Sanitized failure reason on error.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub failure: Option<Failure>,
    /// Optional public code on a failed application attempt.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub application_code: Option<ApplicationCode>,
}

// A successful unit result is JSON null, distinct from a missing output.
fn some_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl Status {
    /// Decode a result without cloning its JSON tree. A missing output is
    /// distinct from a successful unit value (`Some(())`).
    ///
    /// # Errors
    /// Returns [`ModelError::Decoding`] for an incompatible result type.
    pub fn decode_output<'a, T: Deserialize<'a>>(&'a self) -> Result<Option<T>, ModelError> {
        self.output
            .as_ref()
            .map(T::deserialize)
            .transpose()
            .map_err(|_| ModelError::Decoding)
    }

    /// Check whether this snapshot contains a settled observation.
    /// The same resource revision can be undergoing a periodic recheck.
    pub fn is_settled(&self) -> bool {
        !matches!(self.phase, Phase::Running | Phase::Stopping)
    }

    /// Construct an empty status for a validated command or resource.
    pub fn new(id: String, revision: Option<u64>, phase: Phase) -> Self {
        Self {
            id,
            revision,
            phase,
            stop_requested: false,
            output: None,
            failure: None,
            application_code: None,
        }
    }
}

impl fmt::Debug for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Status")
            .field("id", &self.id)
            .field("revision", &self.revision)
            .field("phase", &self.phase)
            .field("stop_requested", &self.stop_requested)
            .field("failure", &self.failure)
            .finish_non_exhaustive()
    }
}

//! Agent-side pull and report protocol for Podium.
//!
//! A [`Session`] owns a [`Transport`] and an [`Agent`](solti_agent::Agent)
//! handle. It admits one delivery at a time, then acknowledges it with an
//! immutable report. Work continues inside the agent while further deliveries
//! (including cancellation and status requests) are accepted.
//!
//! Implement [`Transport`] for an application-specific link or enable the
//! `http` feature for the HTTPS/JSON adapter. See the crate README for the
//! wire contract and restart semantics.

use std::fmt;

use serde::{Deserialize, Serialize};
use solti_agent::{Capability, Request, Status};

mod registration;
pub use registration::{Heartbeat, Readiness, Registration};
pub use solti_model::AgentId;
pub use solti_observe::{OutputError, OutputFeed, OutputRecord, OutputSender, output};
#[cfg(feature = "http")]
pub use solti_tls as tls;

mod session;
pub use session::{Config, ConfigError, Session, SessionError};

#[cfg(feature = "http")]
mod http;
#[cfg(feature = "http")]
pub use http::{ConnectionError, Http, HttpError};

/// One request leased to this agent by the control plane.
///
/// The delivery ID identifies this exchange. The ID in the request identifies
/// a job or resource and stays the same for later status requests.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    /// Unique per exchange, 1 to 128 printable ASCII bytes excluding spaces.
    pub delivery_id: String,
    /// A command, desired state change, cancellation or status query.
    pub request: Request,
}

fn valid_delivery_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_graphic())
}

impl fmt::Debug for Delivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Delivery").finish_non_exhaustive()
    }
}

/// A snapshot at dispatch time or a stable error code.
///
/// Success means the agent processed the request. An admitted job may
/// still be running. Obtain later snapshots with [`Request::Status`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// Current state, including a result if available.
    Status(Status),
    /// Rejection code from [`solti_agent::AgentError::code`].
    Rejected(String),
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(_) => f.write_str("Status(..)"),
            Self::Rejected(_) => f.write_str("Rejected(..)"),
        }
    }
}

/// Receipt for a single [`Delivery`]. Safe to resend with the same delivery ID.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// Copied verbatim from the delivery.
    pub delivery_id: String,
    /// Immutable receipt for this exchange.
    pub reply: Reply,
}

impl fmt::Debug for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Report")
            .field("reply", &self.reply)
            .finish_non_exhaustive()
    }
}

/// Link to a control plane, scoped to a single authenticated agent.
///
/// Both futures may be dropped at any await point due to shutdown or timeout.
/// The transport protocol defines whether the server redelivers unacknowledged
/// requests. The server must handle duplicate reports idempotently for each
/// authenticated agent and delivery ID. Implementations must bound payload sizes.
pub trait Transport: Send {
    /// Failure of the link or the remote protocol.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Advertises local capabilities and leases at most one request.
    /// Return `Ok(None)` for an idle server.
    fn pull(
        &mut self,
        capabilities: &[Capability],
    ) -> impl Future<Output = Result<Option<Delivery>, Self::Error>> + Send;

    /// Returns success once the server accepts the report or explicitly
    /// retires the delivery and requests no further reports for it.
    fn report(&mut self, report: &Report) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Acknowledge a registration heartbeat and its optional telemetry batch.
    /// Return `Ok(true)` only once the server accepts it. The default reports
    /// unsupported registration. Sessions opt in via [`Session::register`].
    fn heartbeat(
        &mut self,
        _data: &Heartbeat,
        _capabilities: &[Capability],
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        async { Ok(false) }
    }

    /// A complete delivery with an unambiguous ID but an invalid request
    /// can be rejected without dispatch. Only consulted on a pull error.
    fn rejection(&self, _error: &Self::Error) -> Option<Report> {
        None
    }

    /// Retry policy for [`Session::serve_until`]. An unhandled failure
    /// terminates the standalone agent, including independent work.
    fn retry_while_serving(&self, error: &Self::Error) -> bool {
        self.retryable(error)
    }

    /// Allows retries for transient failures. Defaults to fail closed.
    fn retryable(&self, _error: &Self::Error) -> bool {
        false
    }
}

#[cfg(all(doctest, feature = "http"))]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

//! # solti-control
//!
//! Agent-side pull client of the Podium control plane.
//!
//! The agent long-polls `solti.agent.v1.AgentService` and never listens on a port.
//!
//! ## Start Here
//!
//! 1. Build the settings with [`ControlConfig::builder`] and `build()`.
//! 2. Create [`Control::new`] with the config and a shared [`UptimeSource`], for example [`MonotonicUptime`].
//! 3. Pass [`Control::state_sink`] and [`Control::output_sink`] to the supervisor builder
//!    (`SupervisorApiBuilder::with_state_sink` and `with_output_sink`) before it starts.
//! 4. Call [`Control::start`] with the started supervisor; it creates the embedded tasks
//!    `solti-control-poll`, `solti-control-report` and `solti-control-logs`.
//!
//! Use [`managed_by_value`] and [`store_of`] to mark and recognize tasks owned by a Podium store.
//!
//! The example connects to an `https://` endpoint, which needs the `tls` feature.
//!
//! ```rust,no_run
//! use std::sync::Arc;
//!
//! use solti_control::{Control, ControlConfig, MonotonicUptime};
//! use solti_core::SupervisorApi;
//! use solti_model::AgentId;
//! use solti_runner::RunnerRouter;
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let router = RunnerRouter::new();
//! let config = ControlConfig::builder(
//!     AgentId::new("agent-1")?,
//!     "Agent 1",
//!     "https://podium.example.com",
//!     router.capabilities(),
//! )
//! .build()?;
//! let control = Control::new(config, Arc::new(MonotonicUptime::new()))?;
//! let api = Arc::new(
//!     SupervisorApi::builder(router)
//!         .with_state_sink(control.state_sink())
//!         .with_output_sink(control.output_sink())
//!         .start()
//!         .await?,
//! );
//! control.start(&api).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Behavior
//!
//! - The agent opens every connection and listens on no port.
//! - Poll holds up to 25 s on the server ([`POLL_WAIT_MS`]) and returns the desired task set.
//! - Tasks labeled [`MANAGED_BY_LABEL`] by the agent's Podium store are reconciled;
//!   tasks without the label are never touched.
//!   Tasks of another store are orphans, kept until Podium sends `purge_orphans`.
//! - Reports go out about every second when something changed. They are full every
//!   5 minutes, after start, after the first answered Poll that follows a failed one,
//!   after a failed Report, and after every applied desired state.
//! - Logs flush about every second or at 256 KiB. The buffer budget is 8 MiB of encoded
//!   records; the oldest records are dropped first and reported as lagged.
//!   Output the supervisor's output sink drops when its queue is full arrives as lagged
//!   too. One upload is at most 1 MiB.
//! - Every failed call is retried with backoff and honors `RetryInfo`.
//!
//! ## Credential Transport
//!
//! A configured bearer token requires an HTTPS endpoint by default.
//! [`ControlConfigBuilder::allow_insecure_token_transport`] is an explicit
//! development or loopback escape hatch.
//!
//! ## Features
//!
//! | Feature | Extension                                            |
//! |---------|------------------------------------------------------|
//! | `tls`   | HTTPS endpoints, with platform roots or custom roots |
//!
//! No feature is enabled by default. Any `https://` endpoint needs `tls`, with or
//! without custom roots; without it [`Control::new`] refuses the endpoint with
//! [`ControlError::InvalidConfig`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod client;
mod config;
mod control;
mod convert;
mod error;
mod logs;
mod reconcile;
mod report;
mod schemas;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod uptime;

pub use config::{
    ControlConfig, ControlConfigBuilder, MANAGED_BY_LABEL, POLL_WAIT_MS, managed_by_value, store_of,
};
pub use control::Control;
pub use error::ControlError;
pub use uptime::{MonotonicUptime, UptimeSource};

#[allow(dead_code, missing_docs, clippy::all)]
pub(crate) mod proto {
    pub(crate) use solti::agent::v1 as agent;
    pub(crate) use solti::task::v1 as task;

    pub(crate) mod solti {
        pub(crate) mod task {
            pub(crate) mod v1 {
                include!(concat!(env!("OUT_DIR"), "/solti.task.v1.rs"));
            }
        }

        pub(crate) mod agent {
            pub(crate) mod v1 {
                include!(concat!(env!("OUT_DIR"), "/solti.agent.v1.rs"));
            }
        }
    }
}

//! # solti-control
//!
//! Agent-side pull client of the Podium control plane.
//!
//! The agent long-polls `solti.agent.v1.AgentService` and never listens on a port.
//!
//! ## Start Here
//!
//! Use [`ControlConfig::builder`] to capture the validated client settings.
//! Use [`managed_by_value`] and [`store_of`] to mark and recognize tasks owned by a Podium store.
//!
//! ## Credential Transport
//!
//! A configured bearer token requires an HTTPS endpoint by default.
//! [`ControlConfigBuilder::allow_insecure_token_transport`] is an explicit
//! development or loopback escape hatch.
//!
//! ## Features
//!
//! | Feature | Extension                       |
//! |---------|---------------------------------|
//! | `tls`   | Custom TLS roots for the client |
//!
//! No feature is enabled by default.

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

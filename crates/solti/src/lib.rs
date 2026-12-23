//! Solti SDK for local workloads, workers and managed agents.
//!
//! Start with [`Runtime`] and an async function. Add `agent` for dispatch,
//! `process` for managed commands, or `podium` for pull-based delivery.
//! Adapters are opt-in. Applications own their Tokio runtime and exporters.
//!
//! ```
//! use solti::{Context, Runtime};
//!
//! async fn double(_: Context, n: u32) -> std::io::Result<u64> {
//!     Ok(2 * u64::from(n))
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let runtime = Runtime::new()?;
//! let job = runtime.submit("example", double, 21)?;
//! assert_eq!(job.await.result?, 42);
//! runtime.shutdown(std::time::Duration::ZERO).await;
//! # Ok(()) }
//! ```

#[doc(inline)]
pub use solti_runtime::tenure;
pub use solti_runtime::{self as runtime, Context, Runtime, Workload};

#[cfg(feature = "agent")]
pub use solti_agent as agent;
#[cfg(feature = "runner")]
pub use solti_runner as runner;
#[cfg(feature = "process")]
pub mod process;
#[cfg(feature = "agent")]
pub use solti_agent::{Agent, Catalog};
#[cfg(feature = "cli")]
pub use solti_cli as cli;
#[cfg(feature = "container")]
pub use solti_container as container;
#[cfg(feature = "cron")]
pub use solti_cron as cron;
#[cfg(feature = "model")]
pub use solti_model as model;
pub use solti_observe as observe;
#[cfg(feature = "opentelemetry")]
pub use solti_opentelemetry as opentelemetry;
#[cfg(feature = "podium")]
pub use solti_podium as podium;
#[cfg(feature = "prometheus")]
pub use solti_prometheus as prometheus;
#[cfg(feature = "secrets")]
pub use solti_secrets as secrets;
#[cfg(feature = "storage")]
pub use solti_storage as storage;
#[cfg(feature = "test-util")]
pub use solti_test as test_util;
#[cfg(feature = "tls")]
pub use solti_tls as tls;
#[cfg(feature = "tracing")]
pub use solti_tracing as logging;
#[cfg(feature = "workflow")]
pub use solti_workflow as workflow;
pub mod metrics;

//! Managed local commands for Linux and macOS workloads.
//!
//! A trusted workload can build a [`Command`] directly. When a remote request
//! chooses an operation, use an [`Allowlist`] of complete local commands. In
//! either case the application owns the filesystem and privilege boundary.
//!
//! ```
//! use solti_process::{Allowlist, Command, Stream};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut commands = Allowlist::new();
//! commands.allow("probe", Command::new("/bin/echo").arg("ready"))?;
//! let probe = commands.resolve("probe")?;
//! let mut ready = false;
//! let output = probe.stream(|stream, line| {
//!     if stream == Stream::Stdout && line == b"ready" {
//!         ready = true;
//!     }
//! }).await?;
//! output.check()?;
//! assert!(ready);
//! # Ok(())
//! # }
//! ```
//!
//! Each invocation starts a process group. Explicit cancellation, timeouts and
//! dropped futures request group termination with `SIGTERM`, then `SIGKILL`
//! after the configured grace. A normal leader exit ends the operation and
//! kills any residual group members immediately. Descendants leaving the group
//! escape this boundary. Never run a competing child reaper or ignore `SIGCHLD`.
//!
//! Use a Tokio runtime with I/O and time enabled. Keep it alive through cleanup.
//! Prefer awaiting cancellation over dropping the future, which hands pipe
//! draining and cleanup to the runtime. In an agent handler, use the
//! `solti::process` functions with the attempt context to track this cleanup.

#![forbid(unsafe_code)]

mod command;
mod error;
mod executor;
mod group;
mod output;

pub use command::{Allowlist, Command, MAX_STDIN_BYTES};
pub use error::Error;
pub use executor::{Executor, Local};
#[doc(hidden)]
pub use group::{Cleanup, run as inspect_tracked};
pub use output::{Output, Stream};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

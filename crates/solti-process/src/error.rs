use std::{io, process::ExitStatus};

/// Failure to authorize, start, supervise or check an invocation.
///
/// Errors omit command arguments, environment, raw output and remote names.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The requested operation is absent from the host allowlist.
    #[error("operation is not allowed")]
    Denied,
    /// Registration would shadow an existing operation.
    #[error("duplicate operation")]
    Duplicate,
    /// Local command configuration is invalid.
    #[error("invalid command configuration: {0}")]
    Invalid(&'static str),
    /// No host process slot is available, including those held for cleanup.
    #[error("process capacity reached")]
    Busy,
    /// The command closed its input pipe early or input delivery failed.
    #[error("stdin write failed: {source}")]
    Write {
        /// Failure reported by the pipe or an incomplete write at exit.
        #[source]
        source: io::Error,
        /// Leader status, unavailable if setting up the input pipe failed.
        status: Option<ExitStatus>,
    },
    /// The OS could not start the requested command.
    #[error("could not start command: {0}")]
    Spawn(#[source] io::Error),
    /// Monitoring the process group or reaping the leader failed.
    #[error("process supervision failed: {0}")]
    Supervision(#[source] io::Error),
    /// Reading the child's output failed.
    #[error("output read failed: {0}")]
    Read(#[source] io::Error),
    /// Output pipes remained open after the drain deadline.
    #[error("output drain timed out")]
    DrainTimeout,
    /// The caller requested cancellation.
    #[error("command cancelled")]
    Cancelled,
    /// The configured execution deadline elapsed.
    #[error("command timed out")]
    Timeout,
    /// [`crate::Output::check`] saw a signal or an unsuccessful exit code.
    #[error("command failed: {0}")]
    Exit(ExitStatus),
}

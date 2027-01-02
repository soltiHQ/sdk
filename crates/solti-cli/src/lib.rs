//! Unix shutdown signals and optional startup commands.
//! The default `commands` feature provides argument parsing and configuration.

#![forbid(unsafe_code)]

#[cfg(feature = "commands")]
mod commands;
#[cfg(feature = "commands")]
pub use commands::{Cli, MAX_CONFIG_BYTES, read_json};

#[cfg(unix)]
use std::io;

/// Installs interrupt and termination listeners before startup. Tokio keeps
/// signal handlers installed for the remainder of the process.
///
/// # Errors
/// Returns an error if the OS cannot register a listener.
#[cfg(unix)]
pub fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => (),
            _ = terminate.recv() => (),
        }
    })
}

#[cfg(all(doctest, feature = "commands"))]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

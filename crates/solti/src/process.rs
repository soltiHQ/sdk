//! Run a local command inline in any workload.
//!
//! With an agent context, the built-in process functions (including
//! [`Local`]) register group cleanup before starting a child. The agent waits
//! for it even if the handler is dropped. Custom [`Executor`] implementations
//! remain responsible for their own cancellation and cleanup.
//!
//! ```
//! use solti::{Context, process::{self, Command}};
//!
//! async fn check(ctx: Context, (): ()) -> Result<bool, process::Error> {
//!     let command = Command::new("/bin/echo").arg("ready");
//!     let result = process::run(&ctx, &command).await?;
//!     result.check()?;
//!     Ok(!result.truncated && result.stdout == b"ready\n")
//! }
//! ```

pub use solti_process::*;

use crate::{Context, runtime};

/// Runs a command under the current attempt, forwarding sanitized records to
/// the attempt sink and waiting for graceful termination on cancellation.
/// The caller can inspect nonzero exits or require success with [`Output::check`].
///
/// # Errors
/// Returns process configuration, execution, cancellation or I/O errors.
pub async fn run(ctx: &Context, command: &Command) -> Result<Output, Error> {
    inspect(ctx, command, |_, _| {}).await
}

/// Run an inline command through a specific executor, including a shared
/// [`Local`] budget or an application-defined test double.
///
/// # Errors
/// Returns the original execution error, including admission failure.
pub async fn run_with(
    ctx: &Context,
    executor: &impl Executor,
    command: &Command,
) -> Result<Output, Error> {
    executor
        .execute_tracked(command, ctx.cancelled(), forward(ctx), cleanup(ctx)?)
        .await
}

/// Runs as [`run`] with a trusted callback for raw lines before filtering.
/// These bytes may contain secrets. Only sanitized lines reach the context
/// and returned capture. See [`Command::inspect_until`] for line limits.
///
/// # Errors
/// Returns the same errors as [`run`].
pub async fn inspect(
    ctx: &Context,
    command: &Command,
    inspect: impl FnMut(Stream, &[u8]),
) -> Result<Output, Error> {
    inspect_tracked(
        command,
        None,
        ctx.cancelled(),
        inspect,
        forward(ctx),
        cleanup(ctx)?,
    )
    .await
}

/// Runs [`inspect`] under a shared local process budget. The callback sees
/// sensitive bytes and must keep them private.
///
/// # Errors
/// As [`inspect`], plus [`Error::Busy`] at capacity.
pub async fn inspect_with(
    ctx: &Context,
    local: &Local,
    command: &Command,
    inspect: impl FnMut(Stream, &[u8]),
) -> Result<Output, Error> {
    inspect_tracked(
        command,
        Some(local),
        ctx.cancelled(),
        inspect,
        forward(ctx),
        cleanup(ctx)?,
    )
    .await
}

fn cleanup(ctx: &Context) -> Result<Cleanup, Error> {
    ctx.register_cleanup(Error::Cancelled).map(Cleanup::new)
}

fn forward(ctx: &Context) -> impl FnMut(Stream, &[u8]) + Send + '_ {
    move |stream, bytes| {
        ctx.write(
            match stream {
                Stream::Stdout => runtime::Stream::Stdout,
                Stream::Stderr => runtime::Stream::Stderr,
            },
            bytes,
        )
    }
}

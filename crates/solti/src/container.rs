//! Run host-authorized containers under the current attempt.

pub use solti_container::*;

use crate::Context;
use solti_process::Cleanup;

/// Runs a template with the attempt's cancellation signal. An agent waits
/// for removal even if a timeout or forced cancellation drops the handler.
///
/// # Errors
/// Returns the same errors as [`Engine::run_until`]. A context from a
/// finished agent attempt returns [`Error::Cancelled`].
pub async fn run(ctx: &Context, engine: &Engine, name: &str) -> Result<Output, Error> {
    let cleanup = Cleanup::new(ctx.register_cleanup(Error::Cancelled)?);
    engine.run_tracked(name, ctx.cancelled(), cleanup).await
}

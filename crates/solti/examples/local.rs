//! Reuse a typed workload with a retry policy chosen by its caller.

use solti::{
    Context, Runtime,
    runtime::{Config, policy::Restart},
};
use std::{io, time::Duration};

async fn lookup(ctx: Context, input: String) -> io::Result<String> {
    if ctx.attempt() == 1 {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(input.to_uppercase())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::with_config(
        Config::default()
            .with_max_keys(32)
            .with_max_concurrent_attempts(4),
    )?;
    let job = runtime
        .task(lookup, "alpha".to_owned())
        .policy(
            Restart::on_failure()
                .max_retries(1)
                .retry_if(|e: &io::Error| e.kind() == io::ErrorKind::Interrupted),
        )
        .timeout(Duration::from_secs(1))
        .submit("lookup")?;
    let completed = job.await;
    runtime.shutdown(Duration::from_secs(1)).await;
    println!(
        "{} after {} attempts",
        completed.result?, completed.attempts
    );
    Ok(())
}

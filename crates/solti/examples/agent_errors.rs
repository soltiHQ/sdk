//! Log an explicit diagnostic locally and keep the agent receipt generic.

use solti::{
    Agent, Catalog, Context,
    agent::{Failure, Request},
    logging::Logger,
    runtime::{Record, Stream},
};
use std::io;

fn write_backup() -> io::Result<()> {
    // Simulate a full disk without touching the filesystem.
    Err(io::Error::new(
        io::ErrorKind::StorageFull,
        "private storage details",
    ))
}

async fn backup(ctx: Context, (): ()) -> io::Result<()> {
    write_backup().inspect_err(|error| {
        ctx.emit(match error.kind() {
            io::ErrorKind::StorageFull => "disk full on /var",
            _ => "backup failed",
        });
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    Logger::text().install()?;
    let mut catalog = Catalog::new();
    catalog.command("backup", 1, backup)?;
    let agent = Agent::builder(catalog)
        .output(|record: Record<'_>| {
            // This handler only emits sanitized error messages.
            if record.stream == Stream::Message {
                tracing::error!(
                    id = record.key.as_str(),
                    attempt = record.attempt,
                    "{}",
                    String::from_utf8_lossy(record.bytes)
                );
            }
        })
        .build()
        .await?;

    let result = agent
        .dispatch_and_wait(Request::run("job-1", "backup", 1, ())?)
        .await;
    agent.shutdown().await?;
    let status = result?;
    assert_eq!(status.failure, Some(Failure::Application));
    println!("{}", serde_json::to_string(&status)?);
    Ok(())
}

//! Log a diagnostic locally and publish only a stable code in the receipt.

use solti::{
    Agent, Catalog, Context,
    agent::{Failure, HandlerError, Request},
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

async fn backup(ctx: Context, (): ()) -> Result<(), HandlerError> {
    write_backup().map_err(|error| match error.kind() {
        io::ErrorKind::StorageFull => {
            ctx.emit("disk full on /var");
            HandlerError::Code("disk_full")
        }
        _ => HandlerError::Code("backup_failed"),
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
    assert_eq!(
        status.application_code.as_ref().unwrap().as_str(),
        "disk_full"
    );
    println!("{}", serde_json::to_string(&status)?);
    Ok(())
}

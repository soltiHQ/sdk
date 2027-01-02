//! A host-owned command, per-attempt output and an application verdict.
use solti::{
    Context, Runtime,
    process::{self, Allowlist, Command},
    runtime::Record,
};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut commands = Allowlist::new();
    commands.allow(
        "probe",
        Command::new("/bin/echo")
            .arg("changed=0")
            .timeout(Duration::from_secs(3))
            .grace(Duration::from_secs(1)),
    )?;
    let runtime = Runtime::new()?.with_output(|record: Record<'_>| {
        println!(
            "attempt {}  {}",
            record.attempt,
            String::from_utf8_lossy(record.bytes)
        );
    });
    let job = runtime.submit(
        "inventory",
        move |ctx: Context, name: String| {
            let command = commands.resolve(&name).cloned();
            async move {
                let output = process::run(&ctx, &command?).await?;
                output.check()?;
                Ok::<_, process::Error>(!output.truncated && output.stdout == b"changed=0\n")
            }
        },
        "probe".to_owned(),
    )?;
    let done = job.await;
    runtime.shutdown(Duration::from_secs(5)).await;
    println!("clean = {}", done.result?);
    Ok(())
}

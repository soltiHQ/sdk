//! Standalone consumer. One scheduled sample, one queue slot, two typed steps.
use solti::{
    Context,
    cron::Cron,
    process::{self, Command},
    runner::{Admission, Config, Runner},
    workflow::then,
};

async fn probe(ctx: Context, (): ()) -> Result<Vec<u8>, process::Error> {
    let output = process::run(&ctx, &Command::new("/bin/echo").arg("ready")).await?;
    output.check()?;
    Ok(output.stdout)
}

async fn verify(_: Context, bytes: Vec<u8>) -> std::io::Result<()> {
    if bytes == b"ready\n" {
        Ok(())
    } else {
        Err(std::io::ErrorKind::InvalidData.into())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut schedule: Cron = "* * * * * *".parse()?;
    let runner = Runner::new(then(probe, verify), Config::default())?;
    let at = schedule.tick().await?;
    let job = runner.submit("device", "probe", (), Admission::Reject)?;
    let result = job.wait().await;
    runner.shutdown().await;
    result?.result.as_ref().map_err(|error| error.to_string())?;
    println!("{at} ready");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use solti::{Workload, test_util::TestContext};

    #[tokio::test]
    async fn inspection_keeps_private_lines_local() {
        let mut test = TestContext::new("index");
        let cmd = Command::new("/bin/echo").arg("private").redact("private");
        let mut matched = false;
        let output = process::inspect(&test.next_attempt(), &cmd, |stream, line| {
            matched |= stream == process::Stream::Stdout && line == b"private";
        })
        .await
        .unwrap();
        assert!(matched);
        assert_eq!(output.stdout, b"[REDACTED]\n");
        assert_eq!(test.recorder().take()[0].bytes, b"[REDACTED]");
    }

    #[tokio::test]
    async fn cancellation_during_inspection_releases_the_slot() {
        use std::time::Duration;
        let mut test = TestContext::new("stream");
        let local = process::Local::new(1).unwrap();
        let cmd = Command::new("/bin/sh")
            .args(["-c", "echo private >&2; exec /bin/sleep 10"])
            .timeout(Duration::from_secs(3))
            .grace(Duration::from_millis(30))
            .redact("private");
        let result = process::inspect_with(&test.next_attempt(), &local, &cmd, |_, line| {
            assert_eq!(local.available(), 0);
            if line == b"private" {
                test.cancel();
            }
        })
        .await;
        assert!(matches!(result, Err(process::Error::Cancelled)));
        let records = test.recorder().take();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].stream, solti::runtime::Stream::Stderr);
        assert_eq!(records[0].bytes, b"[REDACTED]");
        assert_eq!(local.available(), 1);
    }

    #[tokio::test]
    async fn run_the_same_workload_without_a_daemon() {
        let mut test = TestContext::new("device");
        then(probe, verify)
            .run(test.next_attempt(), ())
            .await
            .unwrap();
        assert_eq!(test.recorder().take()[0].bytes, b"ready");
    }
}

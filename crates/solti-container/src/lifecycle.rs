//! Keep daemon cleanup independent of the caller's lifetime.

use std::{os::unix::process::ExitStatusExt, process::ExitStatus, sync::Arc};

use solti_process::{Command, Error as ProcessError, Output};
use tokio::sync::oneshot;

use crate::{Error, Lease, Template, template::full_id};

fn create(cli: &Command, template: &Template, name: &str) -> Command {
    let l = template.limits;
    cli.clone()
        .args(["container", "create", "--name", name])
        .args([
            "--pull=never",
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--restart=no",
            "--no-healthcheck",
            "--log-driver=none",
        ])
        .arg(format!("--user={}:{}", l.uid, l.gid))
        .arg(format!("--memory={}", l.memory_bytes))
        .arg(format!("--memory-swap={}", l.memory_bytes))
        .arg(format!("--pids-limit={}", l.pids))
        .arg(format!(
            "--cpus={}.{:03}",
            l.milli_cpus / 1000,
            l.milli_cpus % 1000
        ))
        .arg(&template.image)
        .args(&template.args)
}

async fn checked(command: Command) -> Result<Output, ProcessError> {
    let output = command.run().await?;
    output.check()?;
    Ok(output)
}

fn line(output: &Output) -> Option<&str> {
    if output.truncated {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    Some(text.strip_suffix('\n').unwrap_or(text))
}

async fn start(
    cli: &Command,
    template: &Template,
    id: &str,
    stop: impl Future<Output = ()>,
) -> Result<Output, Error> {
    let mut command = cli
        .clone()
        .args(["container", "start", "--attach", id])
        .timeout(template.limits.timeout);
    for secret in &template.secrets {
        command = command.redact(&**secret);
    }
    let mut output = command.run_until(stop).await.map_err(|e| match e {
        ProcessError::Cancelled => Error::Cancelled,
        ProcessError::Timeout => Error::Timeout,
        other => Error::Process(other),
    })?;
    // A failed CLI or a lost daemon connection must not masquerade as a
    // completed application. Confirm the state by immutable container ID.
    let report = checked(cli.clone().args([
        "container",
        "inspect",
        "--format",
        "{{.State.Status}}:{{.State.ExitCode}}",
        id,
    ]))
    .await
    .map_err(Error::Process)?;
    let code = line(&report)
        .and_then(|s| s.strip_prefix("exited:"))
        .and_then(|s| s.parse::<u8>().ok())
        .ok_or(Error::Status)?;
    if !output.status.success() && output.status.code() != Some(i32::from(code)) {
        return Err(Error::Status);
    }
    output.status = ExitStatus::from_raw(i32::from(code) << 8);
    Ok(output)
}

pub(super) async fn run(
    cli: Command,
    template: Arc<Template>,
    mut lease: Lease,
    mut stop: oneshot::Receiver<()>,
) -> Result<Output, Error> {
    if stop.try_recv() != Err(oneshot::error::TryRecvError::Empty) {
        return Err(Error::Cancelled);
    }
    // Never remove by a guessed name or parse a partial ID after failure.
    // Keep a recovery name from before create until explicit confirmation.
    lease.cleanup.armed = true;
    let response = match checked(create(&cli, &template, &lease.name)).await {
        Ok(output) => output,
        Err(e @ ProcessError::Spawn(_)) => {
            lease.cleanup.armed = false;
            return Err(Error::Process(e));
        }
        Err(e) => {
            return Err(Error::Create {
                name: lease.name.clone(),
                source: Some(e),
            });
        }
    };
    let id = line(&response)
        .filter(|s| full_id(s))
        .ok_or_else(|| Error::Create {
            name: lease.name.clone(),
            source: None,
        })?;
    let stop = lease.cleanup.until_stopped(stop);
    let result = start(&cli, &template, id, stop).await;
    if result.is_err() {
        // Try graceful daemon shutdown first. Always attempt forced removal,
        // even when the CLI can no longer confirm the stop.
        let _ = checked(cli.clone().args(["container", "stop", "--timeout=5", id])).await;
    }
    let remove = cli.args(["container", "rm", "--force", "--volumes", id]);
    if checked(remove.clone()).await.is_err() {
        checked(remove).await.map_err(|source| Error::Cleanup {
            name: lease.name.clone(),
            source,
        })?;
    }
    lease.cleanup.armed = false;
    result
}

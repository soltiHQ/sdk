//! Native executor, stdin and private analysis contracts.

use std::{future::pending, os::unix::process::ExitStatusExt, process::ExitStatus, time::Duration};

use solti_process::{Command, Error, Executor, Local, MAX_STDIN_BYTES, Stream};
use tokio::{sync::oneshot, time::timeout};

#[tokio::test]
async fn large_bidirectional_pipes_finish_without_interlocking() {
    let command = Command::new("/bin/sh")
        .args(["-c", "printf '%262144s\\n' x; /bin/cat"])
        .timeout(Duration::from_secs(4))
        .capture_limit(MAX_STDIN_BYTES)
        .stdin(b"one\n".repeat(MAX_STDIN_BYTES / 4))
        .unwrap();
    let output = command.run().await.unwrap();
    output.check().unwrap();
    assert_eq!(output.oversized_lines, 1);
    assert_eq!(output.stdout, command.expose_stdin().unwrap());
    assert!(
        Command::new("/bin/cat")
            .stdin(vec![0; MAX_STDIN_BYTES + 1])
            .is_err()
    );
}

#[tokio::test]
async fn early_stdin_close_preserves_late_output_and_exit_status() {
    for code in [0, 17] {
        let script = format!("exec 0<&-; /bin/sleep 0.05; echo done >&2; exit {code}");
        let command = Command::new("/bin/sh")
            .args(["-c", &script])
            .stdin(vec![42; MAX_STDIN_BYTES])
            .unwrap()
            .timeout(Duration::from_secs(4));
        let mut done = false;
        let result = command
            .stream(|stream, line| done |= stream == Stream::Stderr && line == b"done")
            .await;
        assert!(matches!(
            result,
            Err(Error::Write { source, status: Some(status) })
                if source.kind() == std::io::ErrorKind::BrokenPipe && status.code() == Some(code)
        ));
        assert!(done);
    }
}

#[tokio::test]
async fn timeout_still_stops_a_child_that_closed_stdin() {
    let command = Command::new("/bin/sh")
        .args(["-c", "exec 0<&-; exec /bin/sleep 20"])
        .secret_stdin(vec![42; MAX_STDIN_BYTES])
        .unwrap()
        .timeout(Duration::from_millis(200))
        .grace(Duration::ZERO);
    assert!(matches!(command.run().await, Err(Error::Timeout)));
}

#[tokio::test]
async fn binary_secret_stays_private_even_when_the_child_echoes_it() {
    let data = b"first\0line\nsecond\xff";
    let command = Command::new("/bin/cat").secret_stdin(data).unwrap();
    let mut raw = Vec::new();
    let output = command
        .inspect_until(
            pending(),
            |_, line| raw.push(line.to_vec()),
            |_, _| panic!("secret must not be published"),
        )
        .await
        .unwrap();
    output.check().unwrap();
    assert_eq!(raw, [b"first\0line".as_slice(), b"second\xff"]);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    assert!(!format!("{command:?}").contains("first"));
}

#[tokio::test]
async fn inspector_sees_raw_recap_but_only_sanitized_records_leave() {
    let command = Command::new("/bin/cat")
        .stdin(b"skip\nchanged=4 token=abc\n")
        .unwrap()
        .filter_lines(|_, line| line != b"skip")
        .redact("abc");
    let mut changed = false;
    let mut published = Vec::new();
    let result = command
        .inspect_until(
            pending(),
            |_, line| changed |= line.starts_with(b"changed=4"),
            |_, line| published.push(line.to_vec()),
        )
        .await
        .unwrap();
    assert!(changed);
    assert_eq!(published, [b"[REDACTED]"]);
    let replay = command
        .replay(
            ExitStatus::from_raw(0),
            command.expose_stdin().unwrap(),
            &[],
            |_, _| {},
        )
        .unwrap();
    assert_eq!(result.stdout, replay.stdout);
    assert_eq!(result.stdout, b"[REDACTED]\n");
}

#[tokio::test]
async fn dropping_caller_cannot_release_process_permit_during_cleanup() {
    assert!(Local::new(0).is_err());
    let local = Local::new(1).unwrap();
    let executor = local.clone();
    let (ready, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut ready = Some(ready);
        let cmd = Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; echo ready; exec /bin/sleep 20"])
            .grace(Duration::from_millis(250))
            .stdin(vec![42; MAX_STDIN_BYTES])
            .unwrap();
        executor
            .execute(&cmd, pending(), |stream, line| {
                if stream == Stream::Stdout && line == b"ready" {
                    ready.take().unwrap().send(()).unwrap();
                }
            })
            .await
    });
    timeout(Duration::from_secs(4), rx).await.unwrap().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(local.available(), 0);
    assert!(matches!(
        local.run(&Command::new("/bin/echo")).await,
        Err(Error::Busy)
    ));
    timeout(Duration::from_secs(4), local.drain())
        .await
        .unwrap();
    assert_eq!(local.available(), 1);
    local
        .run(&Command::new("/bin/echo"))
        .await
        .unwrap()
        .check()
        .unwrap();
}

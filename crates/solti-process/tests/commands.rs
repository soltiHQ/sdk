//! Public command API against native processes.

use std::{future::ready, time::Duration};

use solti_process::{Allowlist, Command, Error, Stream};

#[tokio::test]
async fn closed_templates_and_literal_arguments() {
    let mut policy = Allowlist::new();
    assert!(matches!(policy.resolve("unknown"), Err(Error::Denied)));
    let command = Command::new("/bin/echo").arg("$HOME ; echo bad");
    policy.allow("check", command).unwrap();
    assert!(matches!(
        policy.allow("check", Command::new("/bin/sh")),
        Err(Error::Duplicate)
    ));
    for input in ["check --force", "check\0", "CHECK", "/bin/echo", "../check"] {
        assert!(matches!(policy.resolve(input), Err(Error::Denied)));
    }
    let output = policy.resolve("check").unwrap().run().await.unwrap();
    output.check().unwrap();
    assert_eq!(output.stdout, b"$HOME ; echo bad\n");
}

#[tokio::test]
async fn child_inherits_no_agent_environment() {
    let output = Command::new("/usr/bin/env")
        .env("LOCAL", "old")
        .envs([("LOCAL", "new")])
        .run()
        .await
        .unwrap();
    output.check().unwrap();
    assert_eq!(output.stdout, b"LOCAL=new\n");
}

#[tokio::test]
async fn malformed_templates_fail_before_spawn() {
    for command in [
        Command::new("relative"),
        Command::new("/bin/echo").current_dir("relative"),
        Command::new("/bin/echo").arg("a\0b"),
        Command::new("/bin/echo").env("a=b", "c"),
        Command::new("/bin/echo").env("", "c"),
        Command::new("/bin/echo").env("a", "b\0c"),
        Command::new("/bin/echo").redact("a\nb"),
        Command::new("/bin/echo").redact(""),
    ] {
        assert!(matches!(command.run().await, Err(Error::Invalid(_))));
    }
}

#[tokio::test]
async fn visible_cancellation_and_zero_deadline_skip_spawn() {
    let command = Command::new("/no/such/executable");
    assert!(matches!(
        command.run_until(ready(())).await,
        Err(Error::Cancelled)
    ));
    assert!(matches!(command.run().await, Err(Error::Spawn(_))));
    assert!(matches!(
        command.timeout(Duration::ZERO).run().await,
        Err(Error::Timeout)
    ));
}

#[tokio::test]
async fn output_verdict_can_differ_from_exit_status() {
    let output = Command::new("/bin/echo")
        .arg("changed=1")
        .run()
        .await
        .unwrap();
    output.check().unwrap();
    let result = output.check_with(|out| match out.stdout.as_slice() {
        b"changed=0\n" if !out.truncated && out.status.success() => Ok(()),
        _ => Err("drift"),
    });
    assert_eq!(result, Err("drift"));

    let failure = Command::new("/bin/sh")
        .args(["-c", "echo failed >&2; exit 12"])
        .run()
        .await
        .unwrap();
    assert_eq!(failure.stderr, b"failed\n");
    assert!(matches!(failure.check(), Err(Error::Exit(status)) if status.code() == Some(12)));
}

#[tokio::test]
async fn redaction_runs_before_filters_streaming_and_capture() {
    let command = Command::new("/bin/sh")
        .args([
            "-c",
            "printf 'token=%s\\nskip\\nlast' \"$TOKEN\"; printf 'secret' >&2",
        ])
        .env("TOKEN", "secret")
        .redact("secret")
        .filter_lines(|_, line| {
            assert!(!String::from_utf8_lossy(line).contains("secret"));
            line != b"skip"
        });
    assert!(!format!("{command:?}").contains("secret"));
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = command
        .stream(|pipe, bytes| match pipe {
            Stream::Stdout => out.push(bytes.to_owned()),
            Stream::Stderr => err.push(bytes.to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(out, [b"[REDACTED]".as_slice(), b"last"]);
    assert_eq!(err, [b"[REDACTED]"]);
    assert_eq!(result.stdout, b"[REDACTED]\nlast");
    assert_eq!(result.stderr, b"[REDACTED]");
    assert!(!result.truncated);
    assert!(!format!("{result:?}").contains("last"));
}

#[tokio::test]
async fn bounded_capture_does_not_limit_streaming() {
    let mut seen = Vec::new();
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            "printf 'first\\nsecond\\nthird\\nmore-than-ten\\nlast'",
        ])
        .capture_limit(10)
        .line_limit(10)
        .stream(|_, bytes| seen.push(bytes.to_vec()))
        .await
        .unwrap();
    assert_eq!(output.stdout, b"first\n");
    assert!(output.truncated);
    assert_eq!(output.oversized_lines, 1);
    assert_eq!(seen, [b"first".as_slice(), b"second", b"third", b"last"]);
}

#[tokio::test]
async fn both_pipes_are_drained_under_backpressure() {
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%262144s' x >&2; printf '%262144s' y; printf '\\nend\\n'",
        ])
        .line_limit(32)
        .timeout(Duration::from_secs(5))
        .run()
        .await
        .unwrap();
    output.check().unwrap();
    assert_eq!(output.stdout, b"end\n");
    assert!(output.stderr.is_empty());
    assert_eq!(output.oversized_lines, 2);
    assert!(output.truncated);
}

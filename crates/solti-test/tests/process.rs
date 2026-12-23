//! Transcript replay without host processes.
#![cfg(feature = "process")]

use std::{
    future::{pending, ready},
    path::Path,
};

use solti_process::{Command, Error, Executor, Stream};
use solti_test::{MockExecutor, Transcript};

#[tokio::test]
async fn script_records_arguments_and_enforces_real_publication_policy() {
    let transcript = Transcript::new(12, "value\nskip\nsecret\n", "failure");
    assert!(!format!("{transcript:?}").contains("secret"));
    let mock = MockExecutor::new([Ok(transcript), Err(Error::Timeout)]);
    let clone = mock.clone();
    let cmd = Command::new("/no/such/executable")
        .arg("sensitive")
        .env("TOKEN", "secret")
        .current_dir("/working")
        .redact("secret")
        .filter_lines(|_, line| line != b"skip")
        .stdin("test")
        .unwrap();
    let mut records = Vec::new();
    let output = clone
        .execute(&cmd, pending(), |stream, line| {
            records.push((stream, line.to_vec()));
        })
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(12));
    assert_eq!(output.stdout, b"value\n[REDACTED]\n");
    assert_eq!(output.stderr, b"failure");
    assert_eq!(records.len(), 3);
    assert_eq!(records[2].0, Stream::Stderr);
    assert!(matches!(
        mock.execute(&cmd, pending(), |_, _| {}).await,
        Err(Error::Timeout)
    ));
    clone.assert_done();
    let calls = mock.take();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].program, Path::new("/no/such/executable"));
    assert_eq!(
        calls[0].working_directory.as_deref(),
        Some(Path::new("/working"))
    );
    assert_eq!(calls[0].environment_keys, ["TOKEN"]);
    assert_eq!(calls[0].arguments, ["sensitive"]);
    assert_eq!(calls[0].stdin_len, Some(4));
    assert!(!format!("{calls:?}").contains("sensitive"));
}

#[tokio::test]
async fn invalid_and_cancelled_commands_consume_no_transcript() {
    let mock = MockExecutor::new([Ok(Transcript::success(b"secret"))]);
    let cmd = Command::new("/absent").secret_stdin(b"secret").unwrap();
    assert!(matches!(
        mock.execute(&cmd, ready(()), |_, _| {}).await,
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        mock.execute(&Command::new("relative"), pending(), |_, _| {})
            .await,
        Err(Error::Invalid(_))
    ));
    assert!(mock.take().is_empty());
    assert_eq!(mock.remaining(), 1);
    let output = mock
        .execute(&cmd, pending(), |_, _| panic!("leak"))
        .await
        .unwrap();
    output.check().unwrap();
    assert!(output.stdout.is_empty());
    mock.assert_done();
}

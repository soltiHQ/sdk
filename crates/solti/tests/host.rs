//! Host-facing adapters exercised without a deployed control plane.

#[cfg(feature = "cli")]
#[tokio::test]
async fn check_config_prepares_but_never_starts_a_worker() {
    use solti::cli::Cli;
    for command in ["check-config", "agent"] {
        let args = Cli::try_parse_from(["worker", command, "--config", "config.file"]).unwrap();
        args.run(
            |p| Ok::<_, ()>(p.to_path_buf()),
            |p| {
                assert_eq!(command, "check-config");
                assert_eq!(p.to_str(), Some("config.file"));
                Ok(())
            },
            |p| async move {
                assert_eq!(command, "agent");
                assert_eq!(p.to_str(), Some("config.file"));
                Ok(())
            },
        )
        .await
        .unwrap();
    }
    assert!(Cli::try_parse_from(["worker", "agent"]).is_err());
}

#[cfg(feature = "secrets")]
#[test]
fn private_file_is_bounded_and_never_formatted() {
    use solti::secrets::Secret;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "secret-value\r\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let value = Secret::read(&path).unwrap();
    assert_eq!(value.expose(), "secret-value");
    assert!(!format!("{value:?}").contains("secret-value"));
    let link = dir.path().join("token-link");
    symlink(&path, &link).unwrap();
    assert!(Secret::read(&link).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Secret::read(&path).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    for bad in [
        "".to_owned(),
        "\n".into(),
        "two\nlines".into(),
        "x".repeat(65537),
    ] {
        fs::write(&path, bad).unwrap();
        assert!(Secret::read(&path).is_err());
    }
}

#[cfg(feature = "test-util")]
#[tokio::test]
async fn standalone_attempt_cancelled_after_start() {
    use solti::test_util::TestContext;
    let mut test = TestContext::new("example");
    let ctx = test.next_attempt();
    let job = async {
        ctx.emit("started");
        ctx.cancelled().await;
        ctx.emit("cleaned up");
    };
    tokio::join!(biased; job, async {
        assert_eq!(test.recorder().take()[0].bytes,b"started");
        test.cancel();
    });
    assert_eq!(test.recorder().take()[0].bytes, b"cleaned up");
}

#[cfg(all(feature = "process", feature = "test-util"))]
#[tokio::test]
async fn custom_verdict_and_sanitized_output_share_the_attempt() {
    use solti::{
        process::{self, Command},
        runtime::Stream,
        test_util::TestContext,
    };
    let mut test = TestContext::new("check");
    let command = Command::new("/bin/sh")
        .args(["-c", "echo skip; echo credential; echo drift >&2"])
        .redact("credential")
        .filter_lines(|_, bytes| bytes != b"skip");
    let result = process::run(&test.next_attempt().with_revision(17), &command)
        .await
        .unwrap();
    result.check().unwrap();
    assert_eq!(
        result.check_with(|o| {
            if o.truncated || o.stderr == b"drift\n" {
                Err("drift")
            } else {
                Ok(())
            }
        }),
        Err("drift")
    );
    let records = test.recorder().take();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|r| r.revision == Some(17) && r.attempt == 1)
    );
    assert!(
        records
            .iter()
            .any(|r| r.stream == Stream::Stdout && r.bytes == b"[REDACTED]")
    );
    assert!(
        records
            .iter()
            .any(|r| r.stream == Stream::Stderr && r.bytes == b"drift")
    );
}

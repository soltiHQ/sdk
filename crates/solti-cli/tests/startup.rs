//! Standalone CLI behavior without a live agent.

use std::{cell::Cell, fs, io::ErrorKind, path::Path};

use clap::error::ErrorKind as CliError;
use solti_cli::{Cli, MAX_CONFIG_BYTES, read_json};

#[tokio::test]
async fn one_preparation_per_action_and_no_start_for_inspection() {
    for (command, selected) in [
        ("check-config", "check"),
        ("capabilities", "list"),
        ("agent", "serve"),
        ("run", "serve"),
    ] {
        let calls = Cell::new(0);
        let cli =
            Cli::try_parse_from_with_version(["worker", command, "--config", "example"], "1.2.3")
                .unwrap();
        cli.run_with(
            |path| {
                assert_eq!(path, Path::new("example"));
                calls.set(calls.get() + 1);
                Ok::<_, ()>(selected)
            },
            |value| {
                assert_eq!(value, "check");
                Ok(())
            },
            |value| {
                assert_eq!(value, "list");
                Ok(())
            },
            |value| async move {
                assert_eq!(value, "serve");
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert!(Cli::try_parse_from(["worker", command]).is_err());
    }
}

#[tokio::test]
async fn legacy_check_handles_capabilities_and_prepare_failure_short_circuits() {
    let args = ["worker", "capabilities", "--config", "settings"];
    let cli = Cli::try_parse_from(args).unwrap();
    cli.run(
        |_| Ok::<_, ()>(7),
        |n| {
            assert_eq!(n, 7);
            Ok(())
        },
        |_| async { panic!("serve") },
    )
    .await
    .unwrap();
    let error = Cli::try_parse_from(args)
        .unwrap()
        .run_with(
            |_| Err::<(), _>("prepare"),
            |_| panic!("check"),
            |_| panic!("list"),
            |_| async { panic!("serve") },
        )
        .await
        .unwrap_err();
    assert_eq!(error, "prepare");
}

#[test]
fn version_uses_the_app_identity_without_requiring_config() {
    for option in ["--version", "-V", "version"] {
        let result =
            Cli::try_parse_from_with_version(["/custom/path/worker", option], "7.6.5").unwrap_err();
        assert_eq!(result.kind(), CliError::DisplayVersion);
        assert_eq!(result.exit_code(), 0);
        assert_eq!(result.to_string(), "worker 7.6.5\n");
    }
    assert!(Cli::try_parse_from(["worker", "--version"]).is_err());
    assert!(
        Cli::try_parse_from_with_version(["worker", "version", "--config", "unexpected"], "7.6.5")
            .is_err()
    );
}

#[test]
fn json_config_has_a_hard_byte_limit_and_sanitized_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    fs::write(&path, "42").unwrap();
    assert_eq!(read_json::<u32>(&path).unwrap(), 42);
    fs::write(&path, "\"private input\"").unwrap();
    let error = read_json::<u32>(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert!(!format!("{error:?}").contains("private input"));
    fs::write(&path, vec![b' '; MAX_CONFIG_BYTES as usize + 1]).unwrap();
    assert_eq!(
        read_json::<u32>(&path).unwrap_err().kind(),
        ErrorKind::FileTooLarge
    );
    assert!(read_json::<u32>(dir.path()).is_err());
}

//! Host-side CLI contract, with a disposable fake executable and no daemon.

use std::{fs, os::unix::fs::PermissionsExt, sync::Arc, time::Duration};

use solti_container::{Engine, Error, Limits, Template};
use tokio::time::{sleep, timeout};

const CLI: &str = r#"#!/bin/sh
set -eu
cd "$TEST_DIR"
printf '%s\n' "$*" >>calls
[ "$1" = container ] || exit 91
id=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
case "$2" in
    create)
        [ "$3" = --name ] || exit 92
        if [ ! -f attempted-create ]; then
            : >attempted-create
            if [ "$TEST_MODE" = invalid ]; then echo '--bad-id'; exit 0; fi
            if [ "$TEST_MODE" = refused ]; then exit 1; fi
        fi
        if [ "$TEST_MODE" = slow-create ]; then
            echo ready >ready
            /bin/sleep 0.3
        fi
        echo "$id" ;;
    start)
        [ "$3" = --attach ] && [ "$4" = "$id" ] || exit 93
        if [ "$TEST_MODE" = block ]; then
            trap 'echo caught >caught; exit 0' TERM
            /bin/sleep 20 &
            echo ready >ready
            wait
        fi
        echo normal
        echo "hide credential" >&2
        if [ "$TEST_MODE" = bad-status ]; then exit 45; fi
        ;;
    inspect)
        [ "$5" = "$id" ] || exit 94
        if [ "$TEST_MODE" = nonzero ]; then echo exited:24
        elif [ "$TEST_MODE" = bad-status ]; then echo running:0
        else echo exited:0; fi ;;
    stop)
        [ "$4" = "$id" ] || exit 95
        if [ "$TEST_MODE" = bad-status ]; then exit 1; fi
        ;;
    rm)
        [ "$3" = --force ] && [ "$4" = --volumes ] && [ "$5" = "$id" ] || exit 96
        if [ "$TEST_MODE" = leak ]; then exit 99; fi
        if [ "$TEST_MODE" = retry ] && [ ! -f attempted ]; then
            : >attempted
            exit 99
        fi
        echo yes >removed ;;
    *) exit 97 ;;
esac
"#;

fn template() -> Template {
    Template::new(format!("local/tool@sha256:{}", "a".repeat(64)))
        .args(["check", "--literal"])
        .redact("credential")
}

fn setup(mode: &str, limits: Limits) -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mock-cli");
    fs::write(&path, CLI).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let mut engine = Engine::new(path, 1)
        .unwrap()
        .env("TEST_DIR", dir.path())
        .env("TEST_MODE", mode);
    engine.allow("probe", template().limits(limits)).unwrap();
    (dir, engine)
}

fn calls(dir: &tempfile::TempDir) -> String {
    fs::read_to_string(dir.path().join("calls")).unwrap()
}

async fn ready(dir: &tempfile::TempDir) {
    timeout(Duration::from_secs(5), async {
        while !dir.path().join("ready").exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_registered_templates_can_start() {
    let (dir, mut engine) = setup("ok", Limits::default());
    assert!(Engine::new("relative", 1).is_err());
    assert!(Engine::new("/usr/bin/docker", 0).is_err());
    assert!(matches!(
        engine.allow("probe", template()),
        Err(Error::Duplicate)
    ));
    for image in ["local/app:latest", "--exec", "malformed@sha256:abc"] {
        assert!(matches!(
            engine.allow("bad", Template::new(image)),
            Err(Error::Invalid(_))
        ));
    }
    let option = format!("--privileged@sha256:{}", "0".repeat(64));
    assert!(engine.allow("bad", Template::new(option)).is_err());
    for limits in [
        Limits {
            pids: 0,
            ..Limits::default()
        },
        Limits {
            uid: 0,
            ..Limits::default()
        },
        Limits {
            memory_bytes: 0,
            ..Limits::default()
        },
        Limits {
            timeout: Duration::ZERO,
            ..Limits::default()
        },
    ] {
        assert!(engine.allow("bad", template().limits(limits)).is_err());
    }
    assert!(matches!(
        engine.run("probe --privileged").await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        engine.run_until("probe", async {}).await,
        Err(Error::Cancelled)
    ));
    assert!(!dir.path().join("calls").exists());
}

#[tokio::test]
async fn isolation_and_real_container_exit_are_visible() {
    let (dir, engine) = setup(
        "nonzero",
        Limits {
            milli_cpus: 750,
            ..Limits::default()
        },
    );
    let output = engine.run("probe").await.unwrap();
    assert_eq!(output.status.code(), Some(24));
    assert_eq!(output.stdout, b"normal\n");
    assert_eq!(output.stderr, b"[REDACTED]\n");
    let log = calls(&dir);
    let create = log.lines().next().unwrap();
    for flag in [
        "--label=io.solti.managed=true",
        "--pull=never",
        "--network=none",
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--pids-limit=64",
        "--cpus=0.750",
        "--memory=268435456",
        "--memory-swap=268435456",
        "--user=65534:65534",
    ] {
        assert!(create.split_whitespace().any(|arg| arg == flag), "{create}");
    }
    assert!(create.ends_with(" check --literal"));
    assert!(!log.contains("container stop"));
    assert!(log.contains("container inspect"));
    assert_eq!(log.matches("container rm ").count(), 1);
    assert!(dir.path().join("removed").exists());
    engine.drain().await.unwrap();
}

#[tokio::test]
async fn cancellation_stops_daemon_object_before_removing() {
    let (dir, engine) = setup("block", Limits::default());
    let result = engine.run_until("probe", ready(&dir)).await;
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    let log = calls(&dir);
    assert!(log.find("container stop").unwrap() < log.find("container rm").unwrap());
    assert!(dir.path().join("caught").exists());
    assert!(dir.path().join("removed").exists());
    engine.drain().await.unwrap();
}

#[tokio::test]
async fn caller_abort_keeps_owner_and_admission_through_cleanup() {
    for mode in ["block", "slow-create"] {
        let (dir, engine) = setup(mode, Limits::default());
        let engine = Arc::new(engine);
        let caller = engine.clone();
        let task = tokio::spawn(async move { caller.run("probe").await });
        ready(&dir).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(matches!(engine.run("probe").await, Err(Error::Busy)));
        timeout(Duration::from_secs(5), engine.drain())
            .await
            .unwrap()
            .unwrap();
        if mode == "slow-create" {
            assert!(!calls(&dir).contains("container start"));
        }
        assert!(dir.path().join("removed").exists());
    }
}

#[tokio::test]
async fn timeout_and_failed_stop_always_attempt_removal() {
    let (dir, engine) = setup(
        "block",
        Limits {
            timeout: Duration::from_millis(200),
            ..Limits::default()
        },
    );
    assert!(matches!(engine.run("probe").await, Err(Error::Timeout)));
    assert!(dir.path().join("removed").exists());

    let (dir, engine) = setup("bad-status", Limits::default());
    assert!(matches!(engine.run("probe").await, Err(Error::Status)));
    assert!(calls(&dir).contains("container stop"));
    assert!(dir.path().join("removed").exists());
}

#[tokio::test]
async fn transient_removal_failure_retries_once_and_preserves_output() {
    let (dir, engine) = setup("retry", Limits::default());
    let output = engine.run("probe").await.unwrap();
    assert_eq!(output.stdout, b"normal\n");
    assert_eq!(calls(&dir).matches("container rm ").count(), 2);
    assert!(dir.path().join("removed").exists());
    engine.drain().await.unwrap();
}

#[tokio::test]
async fn unconfirmed_create_never_starts_and_leaves_admission_open() {
    for mode in ["invalid", "refused"] {
        let (dir, engine) = setup(mode, Limits::default());
        let Err(Error::Create { name, .. }) = engine.run("probe").await else {
            panic!("expected an unconfirmed create");
        };
        assert!(name.starts_with("solti-"));
        assert!(calls(&dir).contains(&name));
        assert_eq!(calls(&dir).lines().count(), 1);
        assert!(engine.unresolved().is_empty());
        engine.drain().await.unwrap();
        engine.run("probe").await.unwrap().check().unwrap();
        assert_eq!(calls(&dir).matches(&name).count(), 1);
    }
}

#[tokio::test]
async fn unconfirmed_removal_closes_admission_and_retains_recovery_name() {
    let (dir, engine) = setup("leak", Limits::default());
    let Err(Error::Cleanup { name, .. }) = engine.run("probe").await else {
        panic!("expected an unconfirmed removal");
    };
    assert!(name.starts_with("solti-"));
    assert!(calls(&dir).contains(&name));
    assert_eq!(calls(&dir).matches("container rm ").count(), 2);
    assert_eq!(engine.unresolved(), [name]);
    assert!(matches!(engine.run("probe").await, Err(Error::Unresolved)));
    assert!(matches!(engine.drain().await, Err(Error::Unresolved)));
}

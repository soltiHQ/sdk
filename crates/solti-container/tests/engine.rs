//! Explicit local-engine acceptance. Requires a preloaded, digest-pinned
//! BusyBox-compatible image and an absolute path to the Docker CLI.
use solti_container::{Engine, Error, Limits, Template};
use std::{env, time::Duration};

#[tokio::test]
#[ignore = "requires SOLTI_DOCKER, DOCKER_HOST and SOLTI_BUSYBOX_IMAGE"]
async fn real_engine_runs_and_removes_after_timeout() {
    let image = env::var("SOLTI_BUSYBOX_IMAGE").unwrap();
    let mut engine = Engine::new(env::var("SOLTI_DOCKER").unwrap(), 1)
        .unwrap()
        .env("DOCKER_HOST", env::var("DOCKER_HOST").unwrap());
    engine
        .allow("uid", Template::new(&image).args(["id", "-u"]))
        .unwrap();
    engine
        .allow(
            "wait",
            Template::new(image).args(["sleep", "30"]).limits(Limits {
                timeout: Duration::from_millis(750),
                ..Limits::default()
            }),
        )
        .unwrap();
    let uid = engine.run("uid").await.unwrap();
    uid.check().unwrap();
    assert_eq!(uid.stdout, b"65534\n");
    assert!(matches!(engine.run("wait").await, Err(Error::Timeout)));
    engine.drain().await.unwrap();
    assert!(engine.unresolved().is_empty());
}

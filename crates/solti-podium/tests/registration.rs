//! Registration is opt-in and remains bounded during a network interruption.
use std::{future::pending, io, time::Duration};

use serde_json::json;
use solti_agent::{Agent, Capability, Catalog, Request};
use solti_podium::{
    AgentId, Delivery, Heartbeat, Readiness, Registration, Report, Session, SessionError,
    Transport, output,
};
use solti_runtime::Context;
use tokio::{sync::mpsc, time::sleep};

struct Peer {
    tx: mpsc::UnboundedSender<Heartbeat>,
    lose_ack: bool,
}

impl Transport for Peer {
    type Error = io::Error;
    async fn pull(&mut self, _: &[Capability]) -> io::Result<Option<Delivery>> {
        Ok(None)
    }

    async fn report(&mut self, _: &Report) -> io::Result<()> {
        unreachable!()
    }

    async fn heartbeat(&mut self, heartbeat: &Heartbeat, _: &[Capability]) -> io::Result<bool> {
        self.tx.send(heartbeat.clone()).unwrap();
        if std::mem::take(&mut self.lose_ack) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(true)
    }

    fn retryable(&self, _: &io::Error) -> bool {
        true
    }
}

#[tokio::test(start_paused = true)]
async fn bounded_and_sanitized_telemetry_survives_lost_ack_and_shutdown() {
    let (sink, feed) = output(2, |record| match record.bytes {
        b"omit" => None,
        b"oversize" => Some("x".repeat(16 * 1024 + 1)),
        _ => Some("safe".into()),
    })
    .unwrap();
    let mut catalog = Catalog::new();
    catalog
        .command("show", 1, |ctx: Context, (): ()| async move {
            ctx.emit("omit");
            ctx.emit("oversize");
            ctx.emit("secret");
            ctx.progress(3, Some(9));
            ctx.emit("overflow");
            Ok::<_, ()>(())
        })
        .unwrap();
    let agent = Agent::builder(catalog)
        .output(sink.clone())
        .build()
        .await
        .unwrap();
    agent
        .dispatch_and_wait(Request::Run {
            id: "job".into(),
            operation: "show".into(),
            version: 1,
            input: json!(null),
        })
        .await
        .unwrap();
    assert_eq!(sink.dropped(), 2);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let registration = Registration::new(AgentId::new("test-worker").unwrap()).with_output(feed);
    let session = Session::new(agent, Peer { tx, lose_ack: true }).register(registration);
    let state = session.readiness();
    let (result, ()) = tokio::join!(
        session.serve_until(sleep(Duration::from_millis(500))),
        async {
            sleep(Duration::from_millis(50)).await;
            assert_eq!(*state.borrow(), Readiness::Backoff);
            sleep(Duration::from_millis(300)).await;
            assert_eq!(*state.borrow(), Readiness::Ready);
        }
    );
    result.unwrap();
    assert_eq!(*state.borrow(), Readiness::Offline);
    let first = rx.recv().await.unwrap();
    assert_eq!(first.sequence, 1);
    assert_eq!(first.dropped, 2);
    assert_eq!(first.records.len(), 2);
    assert_eq!(first.records[0].text, "safe");
    assert_eq!(first.records[0].execution, first.records[1].execution);
    assert_eq!(first.records[1].completed, Some(3));
    assert_eq!(first.records[1].total, Some(9));
    assert!(!serde_json::to_string(&first).unwrap().contains("secret"));
    assert!(!format!("{first:?}").contains("safe"));
    assert_eq!(rx.recv().await.unwrap(), first);
    let offline = rx.recv().await.unwrap();
    assert_eq!(offline.readiness, Readiness::Offline);
    assert_eq!(offline.sequence, 2);
    assert!(offline.records.is_empty());
    assert!(rx.recv().await.is_none());
}

#[tokio::test]
async fn unimplemented_registration_never_leases_work() {
    struct Legacy;
    impl Transport for Legacy {
        type Error = io::Error;
        async fn pull(&mut self, _: &[Capability]) -> io::Result<Option<Delivery>> {
            unreachable!()
        }
        async fn report(&mut self, _: &Report) -> io::Result<()> {
            unreachable!()
        }
    }
    let agent = Agent::builder(Catalog::new()).build().await.unwrap();
    let id = AgentId::new("local").unwrap();
    let mut session = Session::new(agent.clone(), Legacy).register(Registration::new(id));
    assert!(matches!(
        session.run_until(pending()).await,
        Err(SessionError::RegistrationUnsupported)
    ));
    agent.shutdown().await.unwrap();
}

#[test]
fn invalid_channel_capacity_is_rejected_without_panicking() {
    assert!(output(0, |_| None).is_err());
    assert!(output(usize::MAX, |_| None).is_err());
}

#[tokio::test]
async fn already_stopped_standalone_agent_does_not_register() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let agent = Agent::builder(Catalog::new()).build().await.unwrap();
    Session::new(
        agent,
        Peer {
            tx,
            lose_ack: false,
        },
    )
    .register(Registration::new(AgentId::new("worker").unwrap()))
    .serve_until(async {})
    .await
    .unwrap();
    assert!(rx.recv().await.is_none());
}

//! Registration is opt-in and remains bounded during a network interruption.
use std::{future::pending, io, time::Duration};

use serde_json::json;
use solti_agent::{Agent, Capability, Catalog, Request};
use solti_podium::{
    AgentId, Config, Delivery, Heartbeat, OutputSender, Readiness, Registration, Report, Session,
    SessionError, Transport, output,
};
use solti_runtime::Context;
use tokio::{sync::mpsc, time::sleep};

struct Peer {
    tx: mpsc::UnboundedSender<Heartbeat>,
    lose_ack: bool,
    ack_delay: Duration,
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
        self.tx
            .send(heartbeat.clone())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        if std::mem::take(&mut self.lose_ack) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if !self.ack_delay.is_zero() {
            sleep(self.ack_delay).await;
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
    let session = Session::new(
        agent,
        Peer {
            tx,
            lose_ack: true,
            ack_delay: Duration::ZERO,
        },
    )
    .register(registration);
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

async fn queued_session(
    count: usize,
    ack_delay: Duration,
) -> (
    Session<Peer>,
    OutputSender,
    mpsc::UnboundedReceiver<Heartbeat>,
) {
    let (sink, feed) = output(count, |record| {
        Some(String::from_utf8_lossy(record.bytes).into_owned())
    })
    .unwrap();
    let mut catalog = Catalog::new();
    catalog
        .command("logs", 1, move |ctx: Context, (): ()| async move {
            for i in 0..count {
                ctx.emit(i.to_string());
            }
            Ok::<_, ()>(())
        })
        .unwrap();
    let agent = Agent::builder(catalog)
        .output(sink.clone())
        .build()
        .await
        .unwrap();
    agent
        .dispatch_and_wait(Request::run("job", "logs", 1, ()).unwrap())
        .await
        .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let registration = Registration::new(AgentId::new("test-worker").unwrap()).with_output(feed);
    let peer = Peer {
        tx,
        lose_ack: true,
        ack_delay,
    };
    let config = Config {
        timeout: Duration::from_millis(10),
        ..Config::default()
    };
    let session = Session::with_config(agent, peer, config)
        .unwrap()
        .register(registration);
    (session, sink, rx)
}

#[tokio::test(start_paused = true)]
async fn shutdown_replays_pending_and_marks_only_the_last_batch_offline() {
    for count in [24, 25] {
        let (session, sink, mut rx) = queued_session(count, Duration::ZERO).await;
        session
            .serve_until(sleep(Duration::from_millis(1)))
            .await
            .unwrap();
        let first = rx.recv().await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), first);
        let mut delivered = first.records;
        let mut sequence = first.sequence;
        while delivered.len() < count {
            let batch = rx.recv().await.unwrap();
            sequence += 1;
            assert_eq!(batch.sequence, sequence);
            assert_eq!(batch.dropped, 0);
            assert_eq!(batch.records.len(), 8.min(count - delivered.len()));
            delivered.extend(batch.records);
            let expected = if delivered.len() == count {
                Readiness::Offline
            } else {
                Readiness::Busy
            };
            assert_eq!(batch.readiness, expected);
        }
        assert!(rx.recv().await.is_none());
        assert_eq!(sink.dropped(), 0);
        for (i, record) in delivered.iter().enumerate() {
            assert_eq!(record.text, i.to_string());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_deadline_covers_replay_and_counts_unacknowledged_and_buffered_records() {
    // Each upload fits the 10 ms timeout separately. Only the replay fits the shared budget.
    let (session, sink, mut rx) = queued_session(25, Duration::from_millis(6)).await;
    let result = session.serve_until(sleep(Duration::from_millis(1))).await;
    assert!(matches!(result, Err(SessionError::Timeout)));
    let first = rx.recv().await.unwrap();
    assert_eq!(rx.recv().await.unwrap(), first);
    assert_eq!(rx.recv().await.unwrap().sequence, 2);
    assert!(rx.recv().await.is_none());
    assert_eq!(sink.dropped(), 17);
}

#[tokio::test(start_paused = true)]
async fn failed_replay_counts_the_pending_batch_once() {
    let (session, sink, mut rx) = queued_session(25, Duration::ZERO).await;
    let result = session
        .serve_until(async {
            assert_eq!(rx.recv().await.unwrap().sequence, 1);
            rx.close();
        })
        .await;
    assert!(
        matches!(result, Err(SessionError::Transport(e)) if e.kind() == io::ErrorKind::BrokenPipe)
    );
    assert_eq!(sink.dropped(), 25);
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
            ack_delay: Duration::ZERO,
        },
    )
    .register(Registration::new(AgentId::new("worker").unwrap()))
    .serve_until(async {})
    .await
    .unwrap();
    assert!(rx.recv().await.is_none());
}

//! Public pull loop against an in-memory, adversarial control plane.

use std::collections::VecDeque;
use std::future::pending;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};
use std::time::Duration;

use serde_json::json;
use solti_agent::{Agent, Capability, Catalog, Phase, Request};
use solti_podium::{
    AgentId, Config, ConfigError, Delivery, Heartbeat, Readiness, Registration, Reply, Report,
    Session, SessionError, Transport,
};
use thiserror::Error;
use tokio::time::{Instant, sleep};

#[derive(Debug, Error)]
enum LinkError {
    #[error("lost ack")]
    Transient,
    #[error("closed")]
    Closed,
}

#[derive(Default)]
struct Fake {
    deliveries: VecDeque<Delivery>,
    attempts: Vec<Report>,
    heartbeats: Vec<Heartbeat>,
    pulls: usize,
    fail_pulls: usize,
    lose: usize,
    hang: bool,
    hang_second_heartbeat: bool,
    idle: bool,
}

impl Transport for Fake {
    type Error = LinkError;

    async fn pull(&mut self, capabilities: &[Capability]) -> Result<Option<Delivery>, LinkError> {
        assert_eq!(capabilities.len(), 1);
        assert_eq!(capabilities[0].operation, "echo");
        self.pulls += 1;
        if self.pulls <= self.fail_pulls {
            return Err(LinkError::Transient);
        }
        if self.idle {
            return Ok(None);
        }
        self.deliveries
            .pop_front()
            .map(Some)
            .ok_or(LinkError::Closed)
    }

    async fn report(&mut self, report: &Report) -> Result<(), LinkError> {
        self.attempts.push(report.clone());
        if self.hang {
            return pending().await;
        }
        if self.attempts.len() <= self.lose {
            Err(LinkError::Transient)
        } else {
            Ok(())
        }
    }

    async fn heartbeat(&mut self, data: &Heartbeat, _: &[Capability]) -> Result<bool, LinkError> {
        self.heartbeats.push(data.clone());
        if self.hang_second_heartbeat && self.heartbeats.len() == 2 {
            return pending().await;
        }
        Ok(true)
    }

    fn retryable(&self, error: &LinkError) -> bool {
        matches!(error, LinkError::Transient)
    }
}

impl Fake {
    fn one() -> Self {
        Self {
            deliveries: [Delivery {
                delivery_id: "lease-01".into(),
                request: Request::Run {
                    id: "first".into(),
                    operation: "echo".into(),
                    version: 1,
                    input: json!("sensitive"),
                },
            }]
            .into(),
            ..Self::default()
        }
    }
}

async fn setup() -> (Agent, Arc<AtomicU32>) {
    let calls = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&calls);
    let mut catalog = Catalog::new();
    catalog
        .command("echo", 1, move |_, input: String| {
            counter.fetch_add(1, Ordering::Relaxed);
            async move { Ok::<_, ()>(input) }
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    (agent, calls)
}

#[tokio::test(start_paused = true)]
async fn lost_ack_retries_the_same_report_without_dispatching_again() {
    let (agent, calls) = setup().await;
    let mut fake = Fake::one();
    fake.lose = 7;
    fake.deliveries.push_back(Delivery {
        delivery_id: "lease-02".into(),
        request: Request::Status {
            id: "missing".into(),
        },
    });
    let mut session = Session::new(agent.clone(), fake);
    let start = Instant::now();
    let error = session.run_until(pending()).await.unwrap_err();
    assert!(matches!(error, SessionError::Transport(LinkError::Closed)));
    assert!(start.elapsed() >= Duration::from_secs(15));
    assert!(session.pending().is_none());
    let fake = session.transport_mut();
    assert_eq!(fake.pulls, 3);
    assert_eq!(fake.attempts.len(), 9);
    let first = &fake.attempts[0];
    assert!(matches!(first.reply, Reply::Status(_)));
    assert!(fake.attempts[..8].iter().all(|report| report == first));
    assert_eq!(fake.attempts[8].reply, Reply::Rejected("not_found".into()));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn saturated_registered_agent_still_pulls_cancellation() {
    let (started, mut running) = tokio::sync::mpsc::unbounded_channel();
    let mut catalog = Catalog::new();
    catalog
        .command("echo", 1, move |_, (): ()| {
            started.send(()).unwrap();
            pending::<Result<(), ()>>()
        })
        .unwrap();
    let agent = Agent::builder(catalog)
        .max_concurrent_attempts(1)
        .grace(Duration::ZERO)
        .build()
        .await
        .unwrap();
    agent
        .dispatch(Request::run("job", "echo", 1, ()).unwrap())
        .await
        .unwrap();
    running.recv().await.unwrap();
    assert!(agent.is_ready() && agent.is_saturated());

    let mut fake = Fake::default();
    fake.deliveries.push_back(Delivery {
        delivery_id: "stop".into(),
        request: Request::cancel("job").unwrap(),
    });
    let registration = Registration::new(AgentId::new("worker").unwrap());
    let mut session = Session::new(agent.clone(), fake).register(registration);
    let result = session.run_until(sleep(Duration::from_secs(2))).await;
    assert!(matches!(
        result,
        Err(SessionError::Transport(LinkError::Closed))
    ));

    let fake = session.transport_mut();
    let first = &fake.heartbeats[0];
    assert_eq!(first.readiness, Readiness::Ready);
    assert_eq!(first.active, 1);
    assert!(first.saturated);
    assert!(matches!(&fake.attempts[0].reply, Reply::Status(s) if s.phase == Phase::Stopping));
    assert_eq!(agent.wait_for("job").await.unwrap().phase, Phase::Cancelled);
    assert!(!agent.is_saturated());
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn standalone_agent_survives_a_long_outage_until_stopped() {
    let (agent, _) = setup().await;
    let fake = Fake {
        fail_pulls: 8,
        idle: true,
        ..Fake::default()
    };
    let session = Session::new(agent.clone(), fake);
    let mut state = session.readiness();
    let stop = async {
        state.wait_for(|s| *s == Readiness::Ready).await.unwrap();
        assert!(agent.is_ready());
    };
    tokio::time::timeout(Duration::from_secs(90), session.serve_until(stop))
        .await
        .unwrap()
        .unwrap();
    assert!(agent.snapshot().closed);
}

#[tokio::test(start_paused = true)]
async fn exhaustion_preserves_slot_for_reconnect() {
    let (agent, _) = setup().await;
    for limit in [0, 2] {
        let mut fake = Fake::one();
        fake.fail_pulls = limit;
        fake.lose = limit + 1;
        let config = Config {
            max_retries: Some(limit as u32),
            ..Config::default()
        };
        let mut session = Session::with_config(agent.clone(), fake, config).unwrap();
        assert!(matches!(
            session.run_until(pending()).await,
            Err(SessionError::Transport(LinkError::Transient))
        ));
        let pending_report = session.pending().unwrap().clone();
        assert_eq!(session.transport_mut().pulls, limit + 1);
        assert_eq!(session.transport_mut().attempts.len(), limit + 1);
        assert!(matches!(
            session.run_until(pending()).await,
            Err(SessionError::Transport(LinkError::Closed))
        ));
        assert_eq!(session.transport_mut().attempts[limit + 1], pending_report);
        assert!(session.pending().is_none());
    }
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stop_interrupts_report_and_flush_is_bounded() {
    let (agent, _) = setup().await;
    let mut fake = Fake::one();
    fake.hang = true;
    let mut session = Session::new(agent.clone(), fake);
    session
        .run_until(sleep(Duration::from_secs(1)))
        .await
        .unwrap();
    assert!(session.pending().is_some());
    assert_eq!(session.transport_mut().attempts.len(), 1);
    assert!(matches!(session.flush().await, Err(SessionError::Timeout)));
    assert!(session.pending().is_some());
    session.transport_mut().hang = false;
    session.flush().await.unwrap();
    assert!(session.pending().is_none());
    session.flush().await.unwrap();
    assert_eq!(session.transport_mut().attempts.len(), 3);
    assert_eq!(session.transport_mut().pulls, 1);
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_server_does_not_spin_and_pre_cancel_skips_first_pull() {
    let (agent, _) = setup().await;
    let mut session = Session::new(
        agent.clone(),
        Fake {
            idle: true,
            ..Fake::default()
        },
    );
    session.run_until(async {}).await.unwrap();
    assert_eq!(session.transport_mut().pulls, 0);
    session
        .run_until(sleep(Duration::from_millis(2500)))
        .await
        .unwrap();
    assert_eq!(session.transport_mut().pulls, 3);
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn validates_config_and_delivery_before_dispatch() {
    let (agent, calls) = setup().await;
    for (config, error) in [
        (
            Config {
                timeout: Duration::ZERO,
                ..Config::default()
            },
            ConfigError::Duration,
        ),
        (
            Config {
                idle_delay: Duration::MAX,
                ..Config::default()
            },
            ConfigError::Duration,
        ),
        (
            Config {
                max_backoff: Duration::from_millis(1),
                ..Config::default()
            },
            ConfigError::Backoff,
        ),
    ] {
        assert_eq!(
            Session::with_config(agent.clone(), Fake::one(), config).unwrap_err(),
            error
        );
    }
    for id in [String::new(), "two words".to_owned(), "x".repeat(129)] {
        let mut fake = Fake::one();
        fake.deliveries[0].delivery_id = id;
        assert!(!format!("{:?}", fake.deliveries[0]).contains("sensitive"));
        let mut session = Session::new(agent.clone(), fake);
        assert!(matches!(
            session.run_until(pending()).await,
            Err(SessionError::InvalidDeliveryId)
        ));
        assert!(session.pending().is_none());
    }
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn closed_agent_does_not_acknowledge_work() {
    let (agent, _) = setup().await;
    agent.shutdown().await.unwrap();
    let mut session = Session::new(agent, Fake::one());
    assert!(matches!(
        session.run_until(pending()).await,
        Err(SessionError::Agent("closed"))
    ));
    assert!(session.pending().is_none());
    assert!(session.transport_mut().attempts.is_empty());
}

#[tokio::test(start_paused = true)]
async fn controller_exit_interrupts_an_idle_session() {
    let (agent, _) = setup().await;
    let mut session = Session::new(
        agent.clone(),
        Fake {
            idle: true,
            ..Fake::default()
        },
    );
    let (result, ()) = tokio::join!(session.run_until(sleep(Duration::from_secs(1))), async {
        sleep(Duration::from_millis(10)).await;
        agent.shutdown().await.unwrap();
    });
    assert!(matches!(result, Err(SessionError::Agent("closed"))));
    assert_eq!(session.transport_mut().pulls, 1);
}

#[tokio::test]
async fn standalone_session_drains_on_stop_and_transport_failure() {
    let (agent, _) = setup().await;
    Session::new(agent.clone(), Fake::default())
        .serve_until(async {})
        .await
        .unwrap();
    assert!(agent.snapshot().closed);
    let (agent, _) = setup().await;
    assert!(matches!(
        Session::new(agent.clone(), Fake::default())
            .serve_until(pending())
            .await,
        Err(SessionError::Transport(LinkError::Closed))
    ));
    assert!(agent.snapshot().closed);
}

#[tokio::test(start_paused = true)]
async fn heartbeat_during_report_backoff_preserves_budget_and_receipt() {
    let (agent, calls) = setup().await;
    let mut fake = Fake::one();
    fake.lose = 3;
    fake.hang_second_heartbeat = true;
    let config = Config {
        max_retries: Some(2),
        ..Config::default()
    };
    let mut session = Session::with_config(agent.clone(), fake, config)
        .unwrap()
        .register(Registration::new(AgentId::new("worker").unwrap()));
    let start = Instant::now();
    assert!(matches!(
        session.run_until(pending()).await,
        Err(SessionError::Transport(LinkError::Transient))
    ));
    assert!((375..=760).contains(&start.elapsed().as_millis()));
    let pending_report = session.pending().unwrap().clone();
    let fake = session.transport_mut();
    assert_eq!(fake.pulls, 1);
    assert_eq!(fake.heartbeats.len(), 3);
    assert_eq!(fake.heartbeats[1].sequence, 2);
    assert_eq!(fake.heartbeats[1].readiness, Readiness::Backoff);
    assert_eq!(fake.heartbeats[2], fake.heartbeats[1]);
    assert_eq!(fake.attempts, vec![pending_report; 3]);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn standalone_invalid_ids_respect_retry_limit_before_shutdown() {
    let (agent, calls) = setup().await;
    let mut fake = Fake::one();
    fake.deliveries[0].delivery_id.clear();
    fake.deliveries.push_back(fake.deliveries[0].clone());
    let config = Config {
        max_retries: Some(1),
        ..Config::default()
    };
    let session = Session::with_config(agent.clone(), fake, config).unwrap();
    let start = Instant::now();
    assert!(matches!(
        session.serve_until(pending()).await,
        Err(SessionError::InvalidDeliveryId)
    ));
    assert!(start.elapsed() >= Duration::from_millis(125));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(agent.snapshot().closed);
}

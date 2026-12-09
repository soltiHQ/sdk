use std::time::{Duration, Instant};

use prost::Message;
use solti_model::{TaskPhase, Token};
use tracing::Level;

use super::{Capture, HOLD, Server, TOKEN, agent, agent_at, chatty, echo, eventually};
use crate::proto::agent::log_record::Kind;
use crate::proto::agent::{DesiredState, DesiredTask, ReportRequest, WorkloadSchema};
use crate::proto::task::TaskPhase as WirePhase;
use crate::test_support::{capabilities, desired, id, names, wait_for_phase};

fn applied_poll(server: &Server, store_id: &str, revision: u64) -> Option<()> {
    server.podium.inspect(|state| {
        state
            .polls
            .iter()
            .any(|call| {
                call.message.store_id == store_id && call.message.applied_revision == revision
            })
            .then_some(())
    })
}

fn accepted_report(
    server: &Server,
    matches: impl Fn(&ReportRequest) -> bool,
) -> Option<ReportRequest> {
    server.podium.inspect(|state| {
        state
            .reports
            .iter()
            .filter(|call| call.accepted)
            .find(|call| matches(&call.message))
            .map(|call| call.message.clone())
    })
}

#[tokio::test]
async fn agent_applies_reports_and_uploads() {
    let server = Server::start(HOLD, None).await;
    server
        .podium
        .set_desired("s1", 1, vec![echo("s1", "echo", "hello")], false);
    let api = agent(&server, |config| config).await;

    let report = eventually("a Report with echo SUCCEEDED", || {
        accepted_report(&server, |report| {
            report.tasks.iter().any(|task| {
                task.name == "echo"
                    && task
                        .status
                        .as_ref()
                        .is_some_and(|status| status.phase == WirePhase::Succeeded as i32)
            })
        })
    })
    .await;
    assert_eq!(report.agent_id, "agent-1");
    assert_eq!(report.store_id, "s1");
    assert_eq!(report.applied_revision, 1);

    eventually("a RunReport of echo", || {
        accepted_report(&server, |report| {
            report
                .runs
                .iter()
                .any(|run| run.task_name == "echo" && run.run.is_some())
        })
    })
    .await;

    eventually("echo output from RunStarted to RunFinished", || {
        let (agents, kinds) = server.podium.inspect(|state| {
            let uploads = state.uploads.iter().filter(|call| call.accepted);
            let agents: Vec<String> = uploads
                .clone()
                .map(|call| call.message.agent_id.clone())
                .collect();
            let kinds: Vec<Kind> = uploads
                .flat_map(|call| &call.message.records)
                .filter(|record| record.task_name == "echo")
                .filter_map(|record| record.kind.clone())
                .collect();
            (agents, kinds)
        });
        assert!(agents.iter().all(|agent| agent == "agent-1"), "{agents:?}");
        let started = kinds
            .iter()
            .position(|kind| matches!(kind, Kind::RunStarted(_)))?;
        let line = kinds
            .iter()
            .position(|kind| matches!(kind, Kind::Chunk(chunk) if &chunk.line[..] == b"hello"))?;
        let finished = kinds
            .iter()
            .position(|kind| matches!(kind, Kind::RunFinished(_)))?;
        (started < finished && line < finished).then_some(())
    })
    .await;

    eventually("a Poll carrying applied_revision 1", || {
        applied_poll(&server, "s1", 1)
    })
    .await;

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn poll_waits_until_revision_changes() {
    let server = Server::start(Duration::from_secs(20), None).await;
    server
        .podium
        .set_desired("s1", 1, vec![desired("s1", "echo", 60_000, true, 0)], false);
    let api = agent(&server, |config| config).await;
    wait_for_phase(&api, "echo", TaskPhase::Running).await;
    let held = eventually("a Poll carrying applied_revision 1", || {
        applied_poll(&server, "s1", 1).map(|()| server.podium.inspect(|state| state.polls.len()))
    })
    .await;

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        server.podium.inspect(|state| state.polls.len()),
        held,
        "the Poll with applied_revision 1 is still held"
    );

    let changed = Instant::now();
    server.podium.set_desired("s1", 2, vec![], false);
    eventually("echo deleted", || {
        api.get_task(&id("echo")).is_none().then_some(())
    })
    .await;
    let elapsed = changed.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "echo deleted after {elapsed:?}"
    );

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn new_store_keeps_orphans_until_purge() {
    let server = Server::start(HOLD, None).await;
    server
        .podium
        .set_desired("s1", 1, vec![desired("s1", "echo", 60_000, true, 0)], false);
    let api = agent(&server, |config| config).await;
    wait_for_phase(&api, "echo", TaskPhase::Running).await;

    server.podium.set_desired("s2", 1, vec![], false);
    let report = eventually("a full Report of s2 with echo orphaned", || {
        accepted_report(&server, |report| {
            report.store_id == "s2"
                && report.full
                && report
                    .orphans
                    .iter()
                    .any(|orphan| orphan.name == "echo" && orphan.store_id == "s1")
        })
    })
    .await;
    assert!(report.tasks.is_empty());
    assert_eq!(
        *api.get_task(&id("echo")).expect("echo alive").phase(),
        TaskPhase::Running
    );

    server.podium.set_desired("s2", 2, vec![], true);
    eventually("echo purged", || {
        api.get_task(&id("echo")).is_none().then_some(())
    })
    .await;
    eventually("a full Report of s2 without orphans", || {
        accepted_report(&server, |report| {
            report.store_id == "s2"
                && report.applied_revision == 2
                && report.full
                && report.orphans.is_empty()
        })
    })
    .await;

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn report_after_reconnect_is_full() {
    let server = Server::start(HOLD, None).await;
    server
        .podium
        .set_desired("s1", 1, vec![desired("s1", "echo", 60_000, true, 0)], false);
    let api = agent(&server, |config| config).await;
    wait_for_phase(&api, "echo", TaskPhase::Running).await;
    eventually("the first full Report", || {
        accepted_report(&server, |report| report.full)
    })
    .await;

    let first = server.podium.fail_next_reports(3);
    api.cancel_task(&id("echo")).await.expect("cancel echo");
    let reports = eventually("3 refused Reports and an accepted one", || {
        server.podium.inspect(|state| {
            let after: Vec<_> = state.reports.iter().skip(first).cloned().collect();
            (after.len() >= 4).then_some(after)
        })
    })
    .await;
    assert!(reports[..3].iter().all(|call| !call.accepted));
    assert!(
        !reports[0].message.full,
        "the first refused Report is a delta"
    );
    assert!(reports[3].accepted);
    assert!(
        reports[3].message.full,
        "the Report after reconnect is full"
    );

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn retry_info_delays_next_poll() {
    let server = Server::start(HOLD, None).await;
    server.podium.fail_next_poll(Duration::from_secs(2));
    server.podium.set_desired("s1", 1, vec![], false);
    let api = agent(&server, |config| config).await;

    let (refused, next) = eventually("a Poll after the refused one", || {
        server.podium.inspect(|state| {
            (state.polls.len() >= 2).then(|| (state.polls[0].clone(), state.polls[1].clone()))
        })
    })
    .await;
    assert!(!refused.accepted);
    assert!(next.accepted);
    let gap = next.at - refused.at;
    assert!(gap >= Duration::from_secs(2), "next Poll after {gap:?}");

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn token_is_sent_on_every_call() {
    let server = Server::start(HOLD, Some(TOKEN)).await;
    server
        .podium
        .set_desired("s1", 1, vec![echo("s1", "echo", "hello")], false);
    let api = agent(&server, |config| {
        config
            .with_token(Token::new(TOKEN).unwrap())
            .allow_insecure_token_transport()
    })
    .await;

    eventually("an authorized Poll, Report and UploadLogs", || {
        server.podium.inspect(|state| {
            (state.polls.iter().any(|call| call.accepted)
                && state.reports.iter().any(|call| call.accepted)
                && state.uploads.iter().any(|call| call.accepted))
            .then_some(())
        })
    })
    .await;
    let unauthorized = server.podium.inspect(|state| {
        state.polls.iter().filter(|call| !call.authorized).count()
            + state.reports.iter().filter(|call| !call.authorized).count()
            + state.uploads.iter().filter(|call| !call.authorized).count()
    });
    assert_eq!(unauthorized, 0);

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn schemas_follow_want_schemas() {
    let server = Server::start(HOLD, None).await;
    let capabilities = capabilities();
    let schema = capabilities.schemas()[0];
    let expected = WorkloadSchema {
        fingerprint: schema.fingerprint().as_str().to_owned(),
        schema: schema.canonical_json().to_vec(),
    };
    server
        .podium
        .want_schemas(vec![expected.fingerprint.clone()]);
    server.podium.set_desired("s1", 1, vec![], false);
    let api = agent(&server, |config| config).await;

    let schemas = eventually("three Polls", || {
        server.podium.inspect(|state| {
            (state.polls.len() >= 3).then(|| {
                state.polls[..3]
                    .iter()
                    .map(|call| call.message.schemas.clone())
                    .collect::<Vec<_>>()
            })
        })
    })
    .await;
    assert!(schemas[0].is_empty());
    assert_eq!(schemas[1], vec![expected]);
    assert!(
        schemas[2].is_empty(),
        "a schema Podium stored is not sent again"
    );

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn large_desired_state_is_received() {
    let server = Server::start(HOLD, None).await;
    let tasks: Vec<DesiredTask> = (0..100)
        .map(|index| {
            let mut task = desired("s1", &format!("bulk-{index:03}"), 60_000, false, 0);
            let meta = task
                .manifest
                .as_mut()
                .and_then(|manifest| manifest.metadata.as_mut())
                .expect("manifest metadata");
            meta.annotations
                .insert("example.io/padding".into(), "x".repeat(52 * 1024));
            task
        })
        .collect();
    let bytes = DesiredState {
        tasks: tasks.clone(),
        purge_orphans: false,
    }
    .encoded_len();
    assert!(bytes > 5 << 20, "desired state is {bytes} bytes");
    server.podium.set_desired("s1", 1, tasks, false);
    let api = agent(&server, |config| config).await;

    eventually("a Poll carrying applied_revision 1", || {
        applied_poll(&server, "s1", 1)
    })
    .await;
    let bulk = names(&api)
        .into_iter()
        .filter(|name| name.starts_with("bulk-"))
        .count();
    assert_eq!(bulk, 100);

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn store_change_forces_full_report() {
    let server = Server::start(HOLD, None).await;
    server
        .podium
        .set_desired("s1", 1, vec![desired("s1", "echo", 60_000, true, 0)], false);
    let api = agent(&server, |config| config).await;
    eventually("a full Report of s1", || {
        accepted_report(&server, |report| report.store_id == "s1" && report.full)
    })
    .await;

    server
        .podium
        .set_desired("s2", 1, vec![desired("s2", "echo", 60_000, true, 0)], false);
    let first = eventually("the first Report of s2", || {
        server.podium.inspect(|state| {
            state
                .reports
                .iter()
                .find(|call| call.message.store_id == "s2")
                .map(|call| call.message.clone())
        })
    })
    .await;
    assert!(first.full, "the first Report of a new store is full");

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn new_revision_is_reported_in_full() {
    let server = Server::start(HOLD, None).await;
    let tasks = || vec![desired("s1", "echo", 60_000, true, 0)];
    server.podium.set_desired("s1", 1, tasks(), false);
    let api = agent(&server, |config| config).await;
    wait_for_phase(&api, "echo", TaskPhase::Running).await;
    eventually("a Report of revision 1", || {
        accepted_report(&server, |report| report.applied_revision == 1)
    })
    .await;

    server.podium.set_desired("s1", 2, tasks(), false);
    let report = eventually("a Report of revision 2", || {
        accepted_report(&server, |report| report.applied_revision == 2)
    })
    .await;
    assert!(report.full, "the first Report of a new revision is full");
    assert!(report.tasks.iter().any(|task| task.name == "echo"));

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn report_after_a_failed_poll_is_full() {
    let server = Server::start(Duration::from_millis(200), None).await;
    server
        .podium
        .set_desired("s1", 1, vec![desired("s1", "echo", 60_000, true, 0)], false);
    let api = agent(&server, |config| config).await;
    wait_for_phase(&api, "echo", TaskPhase::Running).await;
    eventually("a full Report", || {
        accepted_report(&server, |report| report.full)
    })
    .await;

    server.podium.fail_next_poll(Duration::from_millis(100));
    let refused = eventually("the refused Poll", || {
        server.podium.inspect(|state| {
            state
                .polls
                .iter()
                .find(|call| !call.accepted)
                .map(|call| call.at)
        })
    })
    .await;
    eventually("a full Report after the refused Poll", || {
        server.podium.inspect(|state| {
            state
                .reports
                .iter()
                .any(|call| call.accepted && call.at > refused && call.message.full)
                .then_some(())
        })
    })
    .await;

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn uploads_stay_under_one_mebibyte() {
    let server = Server::start(HOLD, None).await;
    let line = "x".repeat(15_000);
    server
        .podium
        .set_desired("s1", 1, vec![chatty("s1", "chatty", &line, 100)], false);
    let api = agent(&server, |config| {
        config
            .log_flush_bytes(1_100_000)
            .log_flush_interval_ms(60_000)
    })
    .await;

    let first = eventually("the first upload", || {
        server.podium.inspect(|state| {
            state
                .uploads
                .iter()
                .find(|call| call.accepted)
                .map(|call| call.message.encoded_len())
        })
    })
    .await;
    assert!(first <= 1 << 20, "upload of {first} bytes");
    assert!(first > (1 << 20) - 16 * 1024, "upload of {first} bytes");

    api.shutdown().await.expect("shutdown");
}

const REGISTERED: &str = "registered with the control plane";

fn accepted_polls(server: &Server) -> usize {
    server
        .podium
        .inspect(|state| state.polls.iter().filter(|call| call.accepted).count())
}

#[tokio::test]
async fn registration_is_logged_once_and_again_after_a_failure() {
    let (capture, _guard) = Capture::install();
    let server = Server::start(Duration::from_millis(200), None).await;
    server.podium.set_desired("s1", 1, vec![], false);
    let api = agent(&server, |config| config).await;

    eventually("three accepted Polls", || {
        (accepted_polls(&server) >= 3).then_some(())
    })
    .await;
    let registered = capture.events(REGISTERED);
    assert_eq!(registered.len(), 1, "{registered:?}");
    assert_eq!(registered[0].level, Level::INFO);
    assert!(
        registered[0].fields.contains("store_id=s1"),
        "{registered:?}"
    );
    assert!(
        registered[0].fields.contains("revision=1"),
        "{registered:?}"
    );

    server.podium.fail_next_poll(Duration::from_millis(100));
    eventually("a second registration after the refused Poll", || {
        (capture.events(REGISTERED).len() == 2).then_some(())
    })
    .await;

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_held_attempt_is_not_a_registration() {
    let (capture, _guard) = Capture::install();
    let server = Server::start(HOLD, None).await;
    server.podium.fail_next_poll(Duration::from_secs(2));
    server.podium.set_desired("s1", 1, vec![], false);
    let api = agent(&server, |config| config).await;

    let held = eventually("a Poll attempt held by RetryInfo", || {
        capture.events("control.retry_hold").into_iter().next()
    })
    .await;
    let registered = eventually("the registration", || {
        capture.events(REGISTERED).into_iter().next()
    })
    .await;
    let answered = server
        .podium
        .inspect(|state| {
            state
                .polls
                .iter()
                .find(|call| call.accepted)
                .map(|call| call.at)
        })
        .expect("an accepted Poll");
    assert!(held.at < answered, "the held attempt sent no Poll");
    assert!(
        registered.at > answered,
        "registration waits for the answered Poll, not the held attempt"
    );
    let refusals = capture.events("control.call_failed");
    assert!(
        !refusals.is_empty() && refusals.iter().all(|event| event.level == Level::DEBUG),
        "a RetryInfo hold stays at debug: {refusals:?}"
    );

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_refused_token_is_logged_as_a_warning() {
    let (capture, _guard) = Capture::install();
    let server = Server::start(HOLD, Some(TOKEN)).await;
    server.podium.set_desired("s1", 1, vec![], false);
    let api = agent(&server, |config| {
        config
            .with_token(Token::new("not-the-token").unwrap())
            .allow_insecure_token_transport()
    })
    .await;

    let warning = eventually("a warning for the refused Poll", || {
        capture
            .events("call=\"poll\"")
            .into_iter()
            .find(|event| event.level == Level::WARN)
    })
    .await;
    assert!(
        warning.fields.contains("code=Unauthenticated"),
        "{warning:?}"
    );
    assert!(
        warning.fields.contains("invalid bearer token"),
        "{warning:?}"
    );
    assert!(capture.events(REGISTERED).is_empty());

    api.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_failed_connection_is_logged_as_a_warning() {
    let (capture, _guard) = Capture::install();
    let api = agent_at("http://127.0.0.1:9".to_owned(), |config| config).await;

    let warning = eventually("a warning for the failed connection", || {
        capture
            .events("call=\"poll\"")
            .into_iter()
            .find(|event| event.level == Level::WARN)
    })
    .await;
    assert!(warning.fields.contains("code=Unavailable"), "{warning:?}");
    assert!(capture.events(REGISTERED).is_empty());

    api.shutdown().await.expect("shutdown");
}

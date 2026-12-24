//! Observer tests through the facade.
use solti::{
    Context, Runtime,
    metrics::{Sample, observe},
    runtime::Config,
};
use std::{sync::Mutex, time::Duration};

async fn work(_: Context, (): ()) -> Result<(), ()> {
    Ok(())
}

#[tokio::test]
async fn lag_explicitly_resyncs_to_empty_even_after_shutdown() {
    let rt = Runtime::with_config(Config::default().with_event_capacity(1)).unwrap();
    let cursor = rt.supervisor().subscribe();
    rt.submit("one", work, ()).unwrap().await.result.unwrap();
    rt.shutdown(Duration::ZERO).await;
    let values = Mutex::new(Vec::new());
    observe(cursor, |sample| values.lock().unwrap().push(sample)).await;
    let all = values.into_inner().unwrap();
    assert_eq!(all, [Sample::Active(0), Sample::Gap, Sample::Active(0)]);
}

#[tokio::test]
async fn finish_and_attempt_recorded_once() {
    let rt = Runtime::new().unwrap();
    let cursor = rt.supervisor().subscribe();
    rt.submit("one", work, ()).unwrap().await.result.unwrap();
    rt.shutdown(Duration::ZERO).await;
    let values = Mutex::new(Vec::new());
    observe(cursor, |sample| values.lock().unwrap().push(sample)).await;
    let all = values.into_inner().unwrap();
    assert!(matches!(
        all.as_slice(),
        [
            Sample::Active(0),
            Sample::Active(1),
            Sample::Attempt { .. },
            Sample::Finished(_),
            Sample::Active(0)
        ]
    ));
}

#[cfg(feature = "prometheus")]
#[tokio::test]
async fn metrics_exclude_user_labels() {
    use solti::metrics::Prometheus;
    let rt = Runtime::new().unwrap();
    let metrics = Prometheus::new().unwrap();
    let cursor = rt.supervisor().subscribe();
    rt.submit("sensitive-id", work, ())
        .unwrap()
        .await
        .result
        .unwrap();
    rt.shutdown(Duration::ZERO).await;
    observe(cursor, metrics.clone()).await;
    let data = metrics.encode().unwrap();
    assert!(!data.contains("sensitive-id"));
    assert!(data.contains("solti_finished_total{result=\"success\"} 1"));
    assert!(data.contains("solti_attempt_seconds_count 1"));
    assert!(data.contains("solti_active_submissions 0"));
}

#[cfg(feature = "prometheus")]
#[test]
fn finished_counters_start_at_zero_and_track_each_outcome() {
    use solti::{
        metrics::{Observer, Prometheus},
        runtime::observe::{AttemptResult, FinishKind},
    };

    let metrics = Prometheus::new().unwrap();
    let initial = metrics.encode().unwrap();
    let outcomes = [
        (FinishKind::Completed(AttemptResult::Success), "success"),
        (FinishKind::Completed(AttemptResult::Failed), "failed"),
        (FinishKind::Completed(AttemptResult::TimedOut), "timeout"),
        (FinishKind::Completed(AttemptResult::Panicked), "panic"),
        (FinishKind::Cancelled, "cancelled"),
        (FinishKind::Superseded, "superseded"),
        (FinishKind::PolicyPanicked, "policy_panic"),
        (FinishKind::Interrupted, "interrupted"),
    ];
    let check = |text: &str, result: &str, count: usize| {
        let expected = format!("solti_finished_total{{result=\"{result}\"}} {count}");
        assert!(text.lines().any(|line| line == expected), "{expected}");
    };
    check(&initial, "other", 0);
    for (kind, result) in outcomes {
        check(&initial, result, 0);
        metrics.record(Sample::Finished(kind));
        check(&metrics.encode().unwrap(), result, 1);
    }
}

#[cfg(feature = "prometheus")]
#[test]
fn prometheus_observers_track_independent_active_counts() {
    use solti::metrics::{Observer, Prometheus};

    let metrics = Prometheus::new().unwrap();
    let a = metrics.observer();
    let b = metrics.observer();
    let check = |active| {
        let text = metrics.encode().unwrap();
        assert!(
            text.lines()
                .any(|s| s == format!("solti_active_submissions {active}"))
        );
    };
    a.record(Sample::Active(2));
    b.record(Sample::Active(3));
    check(5);
    a.record(Sample::Gap);
    a.record(Sample::Active(1));
    check(4);
    metrics.clone().record(Sample::Active(2));
    check(6);
    drop(b);
    check(3);
    drop(a);
    check(2);
    metrics.record(Sample::Active(0));
    check(0);
}

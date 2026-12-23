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

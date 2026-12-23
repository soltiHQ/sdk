//! Exercise the same real lifecycle stream through two application-owned exporters.
use std::{sync::Arc, time::Duration};

use opentelemetry::{KeyValue, metrics::MeterProvider};
use opentelemetry_sdk::metrics::{
    InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
    data::{
        AggregatedMetrics::{F64, U64},
        Metric,
        MetricData::{Gauge, Histogram, Sum},
        ResourceMetrics,
    },
};
use solti_observe::{Sample, observe};
use solti_opentelemetry::OpenTelemetry;
use solti_prometheus::Prometheus;
use solti_runtime::{Config, Context, Runtime};
use tokio::{
    sync::Notify,
    time::{sleep, timeout},
};

fn metric<'a>(batch: &'a ResourceMetrics, name: &str) -> &'a Metric {
    batch
        .scope_metrics()
        .flat_map(|s| s.metrics())
        .find(|m| m.name() == name)
        .unwrap()
}

fn active(batch: &ResourceMetrics) -> u64 {
    let U64(Gauge(gauge)) = metric(batch, "solti.active.submissions").data() else {
        panic!("expected an unsigned gauge")
    };
    let point = gauge.data_points().next().unwrap();
    assert_eq!(point.attributes().count(), 0);
    point.value()
}

#[tokio::test(start_paused = true)]
async fn exporters_track_running_work_and_recover_from_lag_without_private_labels() {
    let exporter = InMemoryMetricExporter::default();
    let reader = PeriodicReader::builder(exporter.clone())
        .with_interval(Duration::from_secs(3600))
        .build();
    let provider = SdkMeterProvider::builder().with_reader(reader).build();
    let snapshot = || {
        provider.force_flush().unwrap();
        exporter.get_finished_metrics().unwrap().pop().unwrap()
    };
    let otel = OpenTelemetry::new(&provider.meter("worker"));
    let prometheus = Prometheus::new().unwrap();
    let observers = (otel, prometheus.clone());

    let runtime = Runtime::new().unwrap();
    let started = Arc::new(Notify::new());
    let notify = started.clone();
    let monitor = tokio::spawn(observe(
        runtime.supervisor().subscribe(),
        (observers.clone(), move |sample| {
            if sample == Sample::Active(1) {
                notify.notify_one()
            }
        }),
    ));
    let job = runtime
        .submit(
            "private-key",
            |ctx: Context, input: &'static str| async move {
                ctx.emit(input);
                sleep(Duration::from_millis(125)).await;
                Err::<(), _>("private-error")
            },
            "private-input",
        )
        .unwrap();
    timeout(Duration::from_secs(1), started.notified())
        .await
        .unwrap();
    assert_eq!(active(&snapshot()), 1);
    assert!(
        prometheus
            .encode()
            .unwrap()
            .contains("solti_active_submissions 1")
    );
    assert!(job.await.result.is_err());
    runtime.shutdown(Duration::ZERO).await;
    monitor.await.unwrap();

    // A ring of size one must overflow before we start consuming it.
    let lagged = Runtime::with_config(Config::default().with_event_capacity(1)).unwrap();
    let lost = lagged
        .submit("private-lost", |_, ()| async { Ok::<_, ()>(()) }, ())
        .unwrap();
    let events = lagged.supervisor().subscribe();
    // Initial snapshot is deliberately nonzero. The resync must restore zero.
    assert_eq!(events.0.submissions.len(), 1);
    lost.await.result.unwrap();
    lagged.shutdown(Duration::ZERO).await;
    observe(events, observers).await;

    let batch = snapshot();
    assert_eq!(active(&batch), 0);
    let duration = metric(&batch, "solti.attempt.duration");
    assert_eq!(duration.unit(), "s");
    let F64(Histogram(histogram)) = duration.data() else {
        panic!("expected an f64 histogram")
    };
    let observation = histogram.data_points().next().unwrap();
    assert_eq!(observation.attributes().count(), 0);
    assert_eq!(observation.count(), 1);
    assert_eq!(observation.sum(), 0.125);
    assert_eq!(observation.bounds().next(), Some(0.005));
    for (name, labels) in [
        ("solti.finished", vec![KeyValue::new("result", "failed")]),
        ("solti.observer.resyncs", vec![]),
    ] {
        let U64(Sum(counter)) = metric(&batch, name).data() else {
            panic!("expected a counter")
        };
        assert!(counter.is_monotonic());
        assert_eq!(counter.data_points().count(), 1);
        let point = counter.data_points().next().unwrap();
        assert_eq!(point.value(), 1);
        assert!(point.attributes().eq(labels.iter()));
    }
    let text = prometheus.encode().unwrap();
    assert!(text.contains("solti_observer_resyncs_total 1"));
    assert!(text.contains("solti_active_submissions 0"));
    assert!(text.contains("solti_attempt_seconds_sum 0.125"));
    assert!(text.contains("solti_finished_total{result=\"failed\"} 1"));
    assert!(!text.contains("private-"));
    for scope in batch.scope_metrics() {
        assert!(!format!("{scope:?}").contains("private-"));
    }
    provider.shutdown().unwrap();
}

# solti-opentelemetry

Create `OpenTelemetry::new(&meter)` with an application-owned metrics
meter and pass it to `solti_observe::observe`. The application chooses the
provider, exporter and shutdown sequence. Counted outcomes exclude missed
events. The active gauge is restored after lag.

[Exporter test with Prometheus parity](tests/metrics.rs)

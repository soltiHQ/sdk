# solti-prometheus

Create one `Prometheus::new()?` per observed supervisor. Give a clone
to `solti_observe::observe`, then call `encode()` in the application's
metrics endpoint. Each instance owns its registry. Terminal result classes
are the only label values supplied by the SDK.

[Registry and privacy tests](../solti/tests/observation.rs)

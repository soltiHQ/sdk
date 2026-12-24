# solti-prometheus

Create one private registry with `Prometheus::new()?` and serve `encode()`
from the application's metrics endpoint. With a single supervisor you can
pass `metrics.clone()` directly to `observe`.

## Sharing a registry

For several runners, pass a fresh `metrics.observer()` to each subscription.
Subscribe once per supervisor. Two subscriptions to the same supervisor
count its work twice.

```rust
use solti::metrics::{Prometheus, observe};

let metrics = Prometheus::new()?;
let a = tokio::spawn(observe(runner_a.subscribe(), metrics.observer()));
let b = tokio::spawn(observe(runner_b.subscribe(), metrics.observer()));
```

`solti_active_submissions` sums each observer's latest absolute count.
For example, counts of 2 and 3 publish 5. If the second observer drops,
the gauge returns to 2. After calling `b.abort()`, await `b` to ensure
the task has dropped its observer before checking the gauge.

Direct recordings through `metrics` and all its clones share one additional
count. Each update replaces that count. Dropping a clone leaves it unchanged.

## Collection and recovery

Each active update and observer removal recomputes the sum under one mutex
and publishes it before unlocking. The registry reuses vacant slots and
trims trailing vacancies. Update cost grows with the highest occupied slot.
Scraping reads the published gauge without locking the list of sources.

If a subscription falls behind, `observe` restores its count from a fresh
snapshot and increments `solti_observer_resyncs_total`. Missed attempts and
completions cannot be reconstructed. Dropping an observer preserves the
attempt histogram and all counters.

All nine `result` series of `solti_finished_total` start at zero, including
the fallback `other`. The SDK omits queue names, keys and inputs.

[Registry and privacy tests](../solti/tests/observation.rs)

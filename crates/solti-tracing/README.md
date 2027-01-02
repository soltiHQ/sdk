# solti-tracing

Choose `Logger::text()`, `Logger::json()` (feature `json`) or
`Logger::journald()` (feature `journald`). Use `build()` for a scoped
dispatcher or `install()` once in the executable. `Events` maps supervisor
samples to tracing events. The facade feature `tracing` also instruments
runtime attempts and, when Podium is enabled, reports
[exchange failures and recovery](../solti-podium/README.md#local-diagnostics).

`Logger` defaults to INFO and filters by level across all targets. Dependencies
such as `hyper_util` can log network addresses at DEBUG or TRACE. To restrict
verbose events to SDK targets, install an application subscriber with a
target filter.

[Implementation and level-filter test](src/lib.rs)

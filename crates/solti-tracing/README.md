# solti-tracing

Choose `Logger::text()`, `Logger::json()` (feature `json`) or
`Logger::journald()` (feature `journald`). Use `build()` for a scoped
dispatcher or `install()` once in the executable. `Events` maps supervisor
samples to tracing events. The facade feature `tracing` also instruments
runtime attempts. Configure transport and subscriber lifetime in the application.

[Implementation and level-filter test](src/lib.rs)

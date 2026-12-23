# solti-cron

Parse a cron expression into `Cron`. Use `next_after` for a strict UTC
calendar query or `tick().await` for the next future occurrence. The caller
owns its loop, overlap policy and stop signal. Calling `tick` after finishing
a long job skips missed occurrences. No worker runs in the background.

[Scheduled consumer](../../examples/consumer/src/main.rs) · [Calendar tests](tests/schedule.rs)

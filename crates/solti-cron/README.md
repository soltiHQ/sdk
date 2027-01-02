# solti-cron

Use one mutable `Cron` per loop. The caller owns the loop, overlap policy
and stop signal. No worker runs in the background.

```rust
use solti_cron::Cron;

let mut schedule: Cron = "0 4 * * *".parse()?;
let planned = schedule.tick().await?;
```

`tick()` waits for the first occurrence strictly after both the current UTC
time and the last occurrence it returned. A backward clock change can make
the wait longer. If the clock jumps forward during the wait, `tick()` still
returns the planned time. The next call skips missed occurrences, including
those missed while a job was running.

Cancelling a wait leaves the last tick unchanged. A clone inherits that
value and then advances independently. Parsing a new schedule starts with
no history. `next_after(time)` always ignores tick history.

[Scheduled consumer](../../examples/consumer/src/main.rs) · [Calendar tests](tests/schedule.rs)

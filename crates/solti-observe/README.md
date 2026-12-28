# solti-observe

Pass the pair returned by `runtime.supervisor().subscribe()` to `observe`.
Each observer receives fixed classifications. A `Gap` signals lost events
and a fresh gauge. Use a separate cursor and `History::record` for bounded
terminal metadata with keys.

`output(capacity, sanitize)` returns a synchronous nonblocking sender and
an asynchronous feed. The sanitizer chooses the safe text or drops a message
with `None`. Filtered messages are excluded from `dropped()`. Keys are public
correlation fields limited to 256 UTF-8 bytes. Sanitized text is limited to
16 KiB. Exceeding either limit, a sanitizer panic, overflow or a closed
channel counts as a loss. Keep credentials out of keys and diagnostics.

`try_recv()` returns immediately. If the next record is still being published,
it returns `None` and preserves FIFO order. Use `recv().await` to wait for it.

Calling `discard()` or dropping the feed counts all unread records, including
reserved slots. Further reads return `None`. Once all writers finish and the
feed is drained, discarded or dropped, each unfiltered write has been read
once or counted as lost. `record_loss` separately accounts for delivery
failures reported by the consumer after reading.

[Local history and loss](tests/local.rs) · [Observer tests](../solti/tests/observation.rs)

## Live output

With the `solti` facade, give the sender to the agent and read the feed
from a separate task. A slow consumer can lose events when the queue fills.
Keep the sanitizer fast. It runs on the producer's thread.

```rust
let (sink, mut feed) = solti::observe::output(256, |record| {
    match record.bytes {
        b"backup started" => Some("backup started".to_owned()),
        b"backup finished" => Some("backup finished".to_owned()),
        _ => None,
    }
})?;
let agent = solti::Agent::builder(catalog).output(sink).build().await?;
let reader = tokio::spawn(async move {
    while let Some(event) = feed.recv().await {
        send_to_log_service(event).await;
    }
});
```

Here `send_to_log_service` is application code. Set a deadline on each
write. Stop the agent and drop all sender handles before awaiting the reader.
The feed has one consumer. To also attach a registration, give each consumer
a separate bounded queue using `Output::tee`.

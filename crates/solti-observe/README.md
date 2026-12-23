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

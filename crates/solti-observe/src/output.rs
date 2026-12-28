use solti_runtime::{OutputSink, Record, Stream};
use std::{
    fmt,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
};
use thiserror::Error;
use tokio::sync::{Semaphore, mpsc};

const RECORD_LIMIT: usize = 16 * 1024;

/// One sanitized UTF-8 log or progress event. Debug omits text and key.
#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct OutputRecord {
    /// Agent-local job or resource key.
    pub key: String,
    /// Execution number local to this process.
    pub execution: u64,
    /// One-based attempt within the execution.
    pub attempt: u32,
    /// Desired revision, if provided.
    pub revision: Option<u64>,
    /// Origin such as `stdout`, `stderr`, `message` or `progress`.
    pub stream: String,
    /// Text returned by the application's explicit sanitizer.
    pub text: String,
    /// Completed units for progress events.
    pub completed: Option<u64>,
    /// Expected units, when known.
    pub total: Option<u64>,
}

impl fmt::Debug for OutputRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputRecord")
            .field("execution", &self.execution)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

/// A telemetry channel could not be created.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[error("output capacity must be positive and fit a Tokio channel")]
pub struct OutputError;

type Sanitize = dyn Fn(Record<'_>) -> Option<String> + Send + Sync;

/// A nonblocking sink for a runtime or agent.
#[derive(Clone)]
pub struct OutputSender {
    tx: mpsc::Sender<OutputRecord>,
    dropped: Arc<AtomicU64>,
    sanitize: Arc<Sanitize>,
}

impl fmt::Debug for OutputSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputSender")
            .field("dropped", &self.dropped())
            .finish_non_exhaustive()
    }
}

impl OutputSender {
    /// Cumulative losses. Deliberately filtered messages are excluded.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl OutputSink for OutputSender {
    fn write(&self, record: Record<'_>) {
        let text = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.sanitize)(record)
        })) {
            Ok(Some(text)) => text,
            Ok(None) => return,
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let key = record.key.as_str();
        if text.len() > RECORD_LIMIT || key.len() > 256 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Ok(permit) = self.tx.try_reserve() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let stream = match record.stream {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
            Stream::Progress => "progress",
            Stream::Message => "message",
            _ => "other",
        };
        permit.send(OutputRecord {
            key: key.to_owned(),
            execution: record.execution.get(),
            attempt: record.attempt,
            revision: record.revision,
            stream: stream.into(),
            text: text.into_boxed_str().into_string(),
            completed: record.progress.map(|p| p.completed),
            total: record.progress.and_then(|p| p.total),
        });
    }
}

/// Receiving half of [`output`]. Use a dedicated consumer task.
pub struct OutputFeed {
    rx: Option<mpsc::Receiver<OutputRecord>>,
    dropped: Arc<AtomicU64>,
}

impl fmt::Debug for OutputFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputFeed")
            .field("queued", &self.rx.as_ref().map_or(0, mpsc::Receiver::len))
            .finish_non_exhaustive()
    }
}

impl OutputFeed {
    /// Wait for a sanitized message. Returns `None` after [`Self::discard`]
    /// or once the channel is closed and drained.
    pub async fn recv(&mut self) -> Option<OutputRecord> {
        self.rx.as_mut()?.recv().await
    }

    /// Take the next message without waiting. Returns `None` if the head
    /// is still being published, the queue is empty or delivery has stopped.
    pub fn try_recv(&mut self) -> Option<OutputRecord> {
        // Tokio's try_recv can park behind a writer publishing the FIFO head.
        // Poll once without spending task budget or mistaking a yield for an empty queue.
        let recv = tokio::task::coop::unconstrained(self.rx.as_mut()?.recv());
        match pin!(recv).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(record) => record,
            Poll::Pending => None,
        }
    }

    /// Read the shared loss count.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Account for a batch lost after dequeue, e.g. an unacknowledged upload.
    pub fn record_loss(&self, count: usize) {
        self.dropped.fetch_add(count as u64, Ordering::Relaxed);
    }

    /// Reject new writes while allowing the receiver to drain the channel.
    /// Returns the remaining number of buffered records and outstanding
    /// reservations. A writer that already holds a slot may still publish.
    pub fn close(&mut self) -> usize {
        let Some(rx) = &mut self.rx else { return 0 };
        rx.close();
        rx.max_capacity() - rx.capacity()
    }

    /// Permanently stop delivery. Like dropping the feed, this counts buffered
    /// records and outstanding reservations as lost exactly once.
    pub fn discard(&mut self) {
        let remaining = self.close();
        self.record_loss(remaining);
        self.rx = None;
    }
}

impl Drop for OutputFeed {
    fn drop(&mut self) {
        self.discard();
    }
}

/// Creates an explicitly sanitized, bounded, nonblocking forwarding channel.
///
/// The sanitizer runs synchronously and must return promptly. Return `None`
/// to filter, or a safe message to forward. The SDK only copies the returned
/// text and public correlation fields. Keys must never contain secrets.
/// A key over 256 UTF-8 bytes or sanitized text over 16 KiB counts as a
/// loss. So do sanitizer panics, a full channel and writes to a closed feed.
/// Deliberately filtered records do not count as losses.
///
/// # Errors
/// Returns [`OutputError`] for a zero or unsupported capacity.
pub fn output(
    capacity: usize,
    sanitize: impl Fn(Record<'_>) -> Option<String> + Send + Sync + 'static,
) -> Result<(OutputSender, OutputFeed), OutputError> {
    if capacity == 0 || capacity > Semaphore::MAX_PERMITS {
        return Err(OutputError);
    }
    let (tx, rx) = mpsc::channel(capacity);
    let dropped = Arc::new(AtomicU64::new(0));
    Ok((
        OutputSender {
            tx,
            dropped: dropped.clone(),
            sanitize: Arc::new(sanitize),
        },
        OutputFeed {
            rx: Some(rx),
            dropped,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use solti_runtime::test_util::TestContext;

    #[tokio::test]
    async fn closing_rejects_new_writes_but_keeps_buffered_and_reserved_records() {
        let (sink, mut feed) = output(3, |_| Some("line".into())).unwrap();
        let ctx = TestContext::new("job")
            .next_attempt()
            .with_output(sink.clone());
        ctx.emit("buffered");
        let permit = sink.tx.try_reserve().unwrap();
        assert_eq!(feed.close(), 2);
        ctx.emit("too late");
        assert_eq!(sink.dropped(), 1);
        let record = feed.try_recv().unwrap();
        assert_eq!(feed.close(), 1);
        permit.send(record);
        assert!(feed.recv().await.is_some());
        assert!(feed.recv().await.is_none());
        assert_eq!(feed.close(), 0);
        drop(feed);
        assert_eq!(sink.dropped(), 1);
    }

    #[tokio::test]
    async fn close_counts_buffered_and_reserved_slots_once() {
        for discard in [false, true] {
            let (sink, mut feed) = output(2, |_| Some("line".into())).unwrap();
            let ctx = TestContext::new("job")
                .next_attempt()
                .with_output(sink.clone());
            ctx.emit("read");
            let record = feed.recv().await.unwrap();
            ctx.emit("buffered");
            // Pause a writer between reservation and publication.
            let permit = sink.tx.try_reserve().unwrap();
            if discard {
                feed.discard();
                permit.send(record);
                assert!(feed.try_recv().is_none());
                assert!(feed.recv().await.is_none());
                feed.discard();
                assert_eq!(feed.dropped(), 2);
                drop(feed);
            } else {
                drop(feed);
                permit.send(record);
            }
            ctx.emit("closed");
            assert_eq!(sink.dropped(), 3);
        }
    }
}

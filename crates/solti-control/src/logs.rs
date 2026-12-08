//! # Log buffer
//!
//! [`LogBuffer`] receives task output from the core output sink and hands out
//! bounded batches of `LogRecord` for `UploadLogs`.
//! The sink side only takes short locks and never awaits.
//!
//! Output is kept for task incarnations the state sink tracks as managed.
//! The two core sinks run on separate workers, so the first output of a new
//! task can arrive before its `TaskChanged`; such an incarnation is decided
//! once from the supervisor's task state.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use solti_core::{TaskOutputEvent, TaskOutputSink, TaskState};
use solti_model::{OutputEvent, TaskId, Uid};
use tokio::sync::Notify;

use crate::config::store_of;
use crate::convert::output_to_record;
use crate::proto::agent::{LogRecord, log_record::Kind};
use crate::proto::task::Lagged;

/// Accounted size of a record that carries no output line.
const META_SIZE: usize = 64;

type Key = (String, String);

struct Entry {
    record: LogRecord,
    size: usize,
}

struct LogState {
    queue: VecDeque<Entry>,
    bytes: usize,
    lost: BTreeMap<Key, (u64, u64)>,
    managed: HashSet<Key>,
    unmanaged: HashSet<Key>,
}

/// Bounded buffer of task output waiting for upload.
pub(crate) struct LogBuffer {
    capacity: usize,
    state: Mutex<LogState>,
    notify: Notify,
    tasks: OnceLock<TaskState>,
}

fn key(task: &TaskId, uid: &Uid) -> Key {
    (task.as_str().to_owned(), uid.as_str().to_owned())
}

fn record_key(record: &LogRecord) -> Key {
    (record.task_name.clone(), record.task_uid.clone())
}

fn record_size(record: &LogRecord) -> usize {
    match &record.kind {
        Some(Kind::Chunk(chunk)) => chunk.line.len(),
        _ => META_SIZE,
    }
}

impl LogState {
    fn evict_front(&mut self) {
        let Some(entry) = self.queue.pop_front() else {
            return;
        };
        self.bytes -= entry.size;
        self.lose(&entry.record, entry.size);
    }

    fn lose(&mut self, record: &LogRecord, size: usize) {
        let (events, bytes) = match &record.kind {
            Some(Kind::Lagged(lagged)) => (lagged.skipped, lagged.skipped_bytes),
            _ => (1, size as u64),
        };
        let lost = self.lost.entry(record_key(record)).or_default();
        lost.0 = lost.0.saturating_add(events);
        lost.1 = lost.1.saturating_add(bytes);
    }

    fn trim(&mut self, capacity: usize) {
        while self.bytes > capacity && !self.queue.is_empty() {
            self.evict_front();
        }
    }
}

impl TaskOutputSink for LogBuffer {
    fn on_event(&self, event: &TaskOutputEvent) {
        self.push(event.task(), event.task_uid(), event.event().clone());
    }
}

impl LogBuffer {
    pub(crate) fn new(capacity_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity: capacity_bytes,
            state: Mutex::new(LogState {
                queue: VecDeque::new(),
                bytes: 0,
                lost: BTreeMap::new(),
                managed: HashSet::new(),
                unmanaged: HashSet::new(),
            }),
            notify: Notify::new(),
            tasks: OnceLock::new(),
        })
    }

    /// Decides incarnations the state sink has not tracked yet from `tasks`.
    pub(crate) fn resolve_with(&self, tasks: TaskState) {
        let _ = self.tasks.set(tasks);
    }

    pub(crate) fn track(&self, task: &TaskId, uid: &Uid, managed: bool) {
        let key = key(task, uid);
        let mut state = self.lock();
        state.unmanaged.remove(&key);
        if managed {
            state.managed.insert(key);
        } else {
            state.managed.remove(&key);
        }
    }

    pub(crate) fn take(&self, max_bytes: usize) -> Vec<LogRecord> {
        let mut state = self.lock();
        let mut out = Vec::new();
        let mut used = 0usize;
        while let Some(front) = state.queue.front() {
            let key = record_key(&front.record);
            let lagged = state.lost.get(&key).copied();
            let needed = front.size + lagged.map_or(0, |_| META_SIZE);
            if !out.is_empty() && used.saturating_add(needed) > max_bytes {
                break;
            }
            used = used.saturating_add(needed);
            if let Some((skipped, skipped_bytes)) = lagged {
                state.lost.remove(&key);
                out.push(LogRecord {
                    task_name: key.0,
                    task_uid: key.1,
                    kind: Some(Kind::Lagged(Lagged {
                        skipped,
                        skipped_bytes,
                    })),
                });
            }
            if let Some(entry) = state.queue.pop_front() {
                state.bytes -= entry.size;
                out.push(entry.record);
            }
        }
        let queued: HashSet<Key> = state.queue.iter().map(|e| record_key(&e.record)).collect();
        let orphans: Vec<Key> = state
            .lost
            .keys()
            .filter(|key| !queued.contains(*key))
            .cloned()
            .collect();
        for key in orphans {
            if !out.is_empty() && used.saturating_add(META_SIZE) > max_bytes {
                break;
            }
            used = used.saturating_add(META_SIZE);
            if let Some((skipped, skipped_bytes)) = state.lost.remove(&key) {
                out.push(LogRecord {
                    task_name: key.0,
                    task_uid: key.1,
                    kind: Some(Kind::Lagged(Lagged {
                        skipped,
                        skipped_bytes,
                    })),
                });
            }
        }
        out
    }

    pub(crate) fn put_back(&self, records: Vec<LogRecord>) {
        if records.is_empty() {
            return;
        }
        {
            let mut state = self.lock();
            for record in records.into_iter().rev() {
                let size = record_size(&record);
                state.bytes += size;
                state.queue.push_front(Entry { record, size });
            }
            state.trim(self.capacity);
        }
        self.notify.notify_waiters();
    }

    pub(crate) async fn wait_for(&self, bytes: usize) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock().bytes >= bytes {
                return;
            }
            notified.await;
        }
    }

    /// Whether the output of this incarnation is kept.
    ///
    /// An incarnation the state sink has not tracked is looked up in the task
    /// state; a refusal is remembered until the state sink tracks it.
    fn accepts(&self, task: &TaskId, uid: &Uid) -> bool {
        let key = key(task, uid);
        let mut state = self.lock();
        if state.managed.contains(&key) {
            return true;
        }
        if state.unmanaged.contains(&key) {
            return false;
        }
        let Some(current) = self.tasks.get().and_then(|tasks| tasks.get(task)) else {
            return false;
        };
        if current.uid() != uid {
            return false;
        }
        let managed = store_of(current.labels()).is_some();
        if managed {
            state.managed.insert(key);
        } else {
            state.unmanaged.insert(key);
        }
        managed
    }

    fn push(&self, task: &TaskId, uid: &Uid, event: OutputEvent) {
        if !self.accepts(task, uid) {
            return;
        }
        let record = match output_to_record(task, uid, event) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(%task, %error, "output event dropped");
                return;
            }
        };
        let size = record_size(&record);
        {
            let mut state = self.lock();
            if size > self.capacity {
                state.lose(&record, size);
            } else {
                while state.bytes + size > self.capacity && !state.queue.is_empty() {
                    state.evict_front();
                }
                state.bytes += size;
                state.queue.push_back(Entry { record, size });
            }
        }
        self.notify.notify_waiters();
    }

    fn lock(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use solti_model::{OutputChunk, StreamKind};

    use super::*;
    use crate::test_support::id;

    fn uid() -> Uid {
        Uid::new("u1").unwrap()
    }

    fn chunk(seq: u64, len: usize) -> OutputEvent {
        OutputEvent::Chunk(OutputChunk {
            generation: 1,
            attempt: 1,
            stream: StreamKind::Stdout,
            seq,
            ts: SystemTime::UNIX_EPOCH + Duration::from_millis(1),
            line: vec![b'x'; len].into(),
            truncated: false,
        })
    }

    fn tracked(capacity: usize) -> Arc<LogBuffer> {
        let buffer = LogBuffer::new(capacity);
        buffer.track(&id("a"), &uid(), true);
        buffer
    }

    fn feed(buffer: &LogBuffer, count: u64) {
        for seq in 0..count {
            buffer.push(&id("a"), &uid(), chunk(seq, 100));
        }
    }

    fn seqs(records: &[LogRecord]) -> Vec<u64> {
        records
            .iter()
            .map(|r| match &r.kind {
                Some(Kind::Chunk(c)) => c.seq,
                other => panic!("expected chunk, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn unmanaged_output_is_ignored() {
        let buffer = LogBuffer::new(1_000);
        buffer.push(&id("a"), &uid(), chunk(0, 100));
        buffer.track(&id("a"), &uid(), true);
        buffer.track(&id("a"), &uid(), false);
        buffer.push(&id("a"), &uid(), chunk(1, 100));
        buffer.track(&id("a"), &Uid::new("u2").unwrap(), true);
        buffer.push(&id("a"), &uid(), chunk(2, 100));
        assert!(buffer.take(usize::MAX).is_empty());
    }

    #[test]
    fn take_respects_max_bytes() {
        let buffer = tracked(10_000);
        feed(&buffer, 10);
        assert_eq!(seqs(&buffer.take(250)), [0, 1]);
        assert_eq!(seqs(&buffer.take(250)), [2, 3]);
    }

    #[test]
    fn take_returns_one_record_even_if_larger_than_max() {
        let buffer = tracked(10_000);
        feed(&buffer, 2);
        assert_eq!(seqs(&buffer.take(10)), [0]);
    }

    #[test]
    fn overflow_drops_oldest_and_reports_lagged() {
        let buffer = tracked(1_000);
        feed(&buffer, 15);
        let records = buffer.take(usize::MAX);
        assert_eq!(records.len(), 11);
        match &records[0].kind {
            Some(Kind::Lagged(l)) => {
                assert_eq!(l.skipped, 5);
                assert_eq!(l.skipped_bytes, 500);
            }
            other => panic!("expected lagged first, got {other:?}"),
        }
        assert_eq!(records[0].task_name, "a");
        assert_eq!(records[0].task_uid, "u1");
        assert_eq!(seqs(&records[1..]), (5..15).collect::<Vec<_>>());
        feed(&buffer, 1);
        assert_eq!(seqs(&buffer.take(usize::MAX)), [0]);
    }

    #[test]
    fn put_back_keeps_order() {
        let buffer = tracked(10_000);
        feed(&buffer, 5);
        let first = buffer.take(250);
        let again = first.clone();
        buffer.put_back(first);
        assert_eq!(buffer.take(250), again);
        assert_eq!(seqs(&buffer.take(usize::MAX)), [2, 3, 4]);
    }

    #[test]
    fn put_back_over_capacity_evicts_oldest() {
        let buffer = tracked(500);
        feed(&buffer, 5);
        let taken = buffer.take(300);
        feed(&buffer, 3);
        buffer.put_back(taken);
        let records = buffer.take(usize::MAX);
        match &records[0].kind {
            Some(Kind::Lagged(l)) => {
                assert_eq!(l.skipped, 3);
                assert_eq!(l.skipped_bytes, 300);
            }
            other => panic!("expected lagged first, got {other:?}"),
        }
        assert_eq!(seqs(&records[1..]), [3, 4, 0, 1, 2]);
    }

    #[test]
    fn lagged_is_emitted_once_per_loss() {
        let buffer = tracked(1_000);
        feed(&buffer, 12);
        let first = buffer.take(500);
        assert!(matches!(first[0].kind, Some(Kind::Lagged(_))));
        let rest = buffer.take(usize::MAX);
        assert!(rest.iter().all(|r| matches!(r.kind, Some(Kind::Chunk(_)))));
    }

    fn push_to(buffer: &LogBuffer, task: &str, uid: &str, seq: u64) {
        buffer.track(&id(task), &Uid::new(uid).unwrap(), true);
        buffer.push(&id(task), &Uid::new(uid).unwrap(), chunk(seq, 100));
    }

    fn tag(record: &LogRecord) -> String {
        match &record.kind {
            Some(Kind::Chunk(c)) => format!("{}/{}#{}", record.task_name, record.task_uid, c.seq),
            Some(Kind::Lagged(l)) => format!(
                "{}/{}!{}:{}",
                record.task_name, record.task_uid, l.skipped, l.skipped_bytes
            ),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn tags(records: &[LogRecord]) -> Vec<String> {
        records.iter().map(tag).collect()
    }

    #[test]
    fn loss_is_isolated_per_task_and_uid() {
        let buffer = LogBuffer::new(300);
        push_to(&buffer, "a", "u1", 0);
        push_to(&buffer, "a", "u1", 1);
        push_to(&buffer, "a", "u2", 0);
        push_to(&buffer, "b", "u1", 0);
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            ["a/u1!1:100", "a/u1#1", "a/u2#0", "b/u1#0"]
        );
    }

    #[test]
    fn loss_accumulates_across_eviction_episodes() {
        let buffer = tracked(300);
        feed(&buffer, 5);
        feed(&buffer, 2);
        let records = buffer.take(usize::MAX);
        assert_eq!(tag(&records[0]), "a/u1!4:400");
        assert_eq!(records.len(), 4);
    }

    #[test]
    fn evicted_lagged_record_keeps_its_counts() {
        let buffer = tracked(400);
        feed(&buffer, 6);
        let batch = buffer.take(usize::MAX);
        assert_eq!(tag(&batch[0]), "a/u1!2:200");
        buffer.put_back(batch);
        let records = buffer.take(usize::MAX);
        assert_eq!(tag(&records[0]), "a/u1!2:200");
        assert_eq!(records.len(), 5);
    }

    #[test]
    fn put_back_lagged_then_overflow_accumulates() {
        let buffer = tracked(400);
        feed(&buffer, 6);
        let batch = buffer.take(usize::MAX);
        buffer.put_back(batch);
        buffer.push(&id("a"), &uid(), chunk(6, 100));
        let records = buffer.take(usize::MAX);
        assert_eq!(tag(&records[0]), "a/u1!3:300");
        assert_eq!(records.len(), 5);
    }

    #[test]
    fn take_budget_counts_lagged_record_size() {
        let build = || {
            let buffer = LogBuffer::new(300);
            push_to(&buffer, "b", "u1", 0);
            push_to(&buffer, "a", "u1", 0);
            push_to(&buffer, "b", "u1", 1);
            push_to(&buffer, "b", "u1", 2);
            buffer
        };
        let buffer = build();
        assert_eq!(tags(&buffer.take(263)), ["a/u1#0"]);
        assert_eq!(tags(&buffer.take(263)), ["b/u1!1:100", "b/u1#1"]);
        let buffer = build();
        assert_eq!(tags(&buffer.take(264)), ["a/u1#0", "b/u1!1:100", "b/u1#1"]);
    }

    #[test]
    fn non_chunk_records_weigh_64_bytes() {
        let started = || OutputEvent::RunStarted {
            generation: 1,
            attempt: 1,
            started_at: SystemTime::UNIX_EPOCH + Duration::from_millis(1),
        };
        let buffer = tracked(128);
        for _ in 0..3 {
            buffer.push(&id("a"), &uid(), started());
        }
        let records = buffer.take(usize::MAX);
        assert_eq!(records.len(), 3);
        assert_eq!(tag(&records[0]), "a/u1!1:64");
    }

    #[test]
    fn interleaved_tasks_keep_order_across_put_back() {
        let buffer = LogBuffer::new(10_000);
        for seq in 0..3 {
            push_to(&buffer, "a", "u1", seq);
            push_to(&buffer, "b", "u1", seq);
        }
        let first = buffer.take(250);
        assert_eq!(tags(&first), ["a/u1#0", "b/u1#0"]);
        buffer.put_back(first);
        assert_eq!(tags(&buffer.take(250)), ["a/u1#0", "b/u1#0"]);
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            ["a/u1#1", "b/u1#1", "a/u1#2", "b/u1#2"]
        );
    }

    #[test]
    fn loss_of_a_silent_task_is_still_reported() {
        let buffer = LogBuffer::new(200);
        push_to(&buffer, "a", "u1", 0);
        push_to(&buffer, "a", "u1", 1);
        push_to(&buffer, "b", "u1", 0);
        push_to(&buffer, "b", "u1", 1);
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            ["b/u1#0", "b/u1#1", "a/u1!2:200"]
        );
        assert!(buffer.take(usize::MAX).is_empty());
    }

    #[test]
    fn oversized_record_is_reported_as_loss() {
        let buffer = tracked(100);
        buffer.push(&id("a"), &uid(), chunk(0, 150));
        assert_eq!(tags(&buffer.take(usize::MAX)), ["a/u1!1:150"]);
    }

    #[test]
    fn orphan_lagged_respects_budget() {
        let buffer = LogBuffer::new(200);
        push_to(&buffer, "a", "u1", 0);
        push_to(&buffer, "a", "u1", 1);
        push_to(&buffer, "b", "u1", 0);
        push_to(&buffer, "b", "u1", 1);
        assert_eq!(tags(&buffer.take(200)), ["b/u1#0", "b/u1#1"]);
        assert_eq!(tags(&buffer.take(200)), ["a/u1!2:200"]);
    }

    #[tokio::test]
    async fn wait_for_wakes_at_threshold() {
        let buffer = tracked(10_000);
        let waiter = tokio::spawn({
            let buffer = buffer.clone();
            async move { buffer.wait_for(250).await }
        });
        for seq in 0..2 {
            buffer.push(&id("a"), &uid(), chunk(seq, 100));
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(!waiter.is_finished());
        }
        buffer.push(&id("a"), &uid(), chunk(2, 100));
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter must wake")
            .unwrap();
    }

    #[tokio::test]
    async fn wait_for_returns_immediately_when_already_filled() {
        let buffer = tracked(10_000);
        feed(&buffer, 3);
        tokio::time::timeout(Duration::from_secs(5), buffer.wait_for(250))
            .await
            .expect("already satisfied");
    }

    #[tokio::test]
    async fn output_before_tracking_is_decided_from_task_state() {
        use crate::convert::manifest_from_proto;
        use crate::test_support::{manifest, supervisor};

        let api = supervisor().await;
        let apply = |store, name| {
            let manifest = manifest_from_proto(manifest(store, name, 60_000, true)).unwrap();
            api.apply_task(manifest)
        };
        let ours = apply(Some("s1"), "a").await.unwrap();
        let plain = apply(None, "b").await.unwrap();
        let buffer = LogBuffer::new(10_000);
        buffer.push(ours.name(), ours.uid(), chunk(0, 100));
        assert!(buffer.take(usize::MAX).is_empty(), "nothing to decide with");

        buffer.resolve_with(api.state());
        buffer.push(ours.name(), ours.uid(), chunk(1, 100));
        buffer.push(plain.name(), plain.uid(), chunk(1, 100));
        buffer.push(ours.name(), &Uid::new("old").unwrap(), chunk(1, 100));
        buffer.push(&id("gone"), &uid(), chunk(1, 100));
        buffer.push(ours.name(), ours.uid(), chunk(2, 100));
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            [format!("a/{}#1", ours.uid()), format!("a/{}#2", ours.uid())]
        );
        api.shutdown().await.unwrap();
    }
}

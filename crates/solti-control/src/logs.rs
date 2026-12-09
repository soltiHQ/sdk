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
//!
//! Capacity and batches count each record's encoded length, so empty lines and
//! per-record fields count too. A dropped record is reported in a `Lagged`
//! record by events and by the line bytes it carried. A `Lagged` event from the
//! core output sink, which marks copies its full queue dropped, is kept and
//! uploaded like any other record. [`split_upload`] keeps an `UploadLogs`
//! request within [`MAX_UPLOAD_BYTES`]; a record too large for a request alone
//! is dropped on arrival.
//!
//! The buffer counts its queued records per incarnation, so a batch finds the
//! losses of incarnations with nothing queued without scanning the queue.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use prost::Message;
use solti_core::{TaskOutputEvent, TaskOutputSink, TaskState};
use solti_model::{OutputEvent, TaskId, Uid};
use tokio::sync::Notify;

use crate::config::store_of;
use crate::convert::output_to_record;
use crate::proto::agent::{LogRecord, UploadLogsRequest, log_record::Kind};
use crate::proto::task::Lagged;

type Key = (String, String);

struct Entry {
    record: LogRecord,
    size: usize,
}

struct LogState {
    queue: VecDeque<Entry>,
    bytes: usize,
    queued: HashMap<Key, usize>,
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

/// Most bytes one encoded `UploadLogs` request may take: Podium's cap.
pub(crate) const MAX_UPLOAD_BYTES: usize = 1 << 20;

/// Largest record the buffer keeps: one that fits a request alone, beside the
/// agent id of at most 128 bytes and the framing of both fields.
const MAX_RECORD_BYTES: usize = MAX_UPLOAD_BYTES - 1024;

fn record_size(record: &LogRecord) -> usize {
    record.encoded_len()
}

/// The events and line bytes a dropped record stands for.
fn loss_of(record: &LogRecord) -> (u64, u64) {
    match &record.kind {
        Some(Kind::Lagged(lagged)) => (lagged.skipped, lagged.skipped_bytes),
        Some(Kind::Chunk(chunk)) => (1, chunk.line.len() as u64),
        _ => (1, 0),
    }
}

fn lagged_record(key: &Key, skipped: u64, skipped_bytes: u64) -> LogRecord {
    LogRecord {
        task_name: key.0.clone(),
        task_uid: key.1.clone(),
        kind: Some(Kind::Lagged(Lagged {
            skipped,
            skipped_bytes,
        })),
    }
}

/// Cuts `request` to the longest prefix of its records that keeps it within
/// [`MAX_UPLOAD_BYTES`] encoded, and returns the records cut off.
///
/// The buffer keeps no record too large for a request alone, so a request
/// built from its batch keeps at least one record.
pub(crate) fn split_upload(request: &mut UploadLogsRequest) -> Vec<LogRecord> {
    let mut bytes = UploadLogsRequest {
        agent_id: request.agent_id.clone(),
        records: Vec::new(),
    }
    .encoded_len();
    let keep = request
        .records
        .iter()
        .take_while(|record| {
            let body = record.encoded_len();
            bytes += 1 + prost::length_delimiter_len(body) + body;
            bytes <= MAX_UPLOAD_BYTES
        })
        .count();
    request.records.split_off(keep)
}

impl LogState {
    fn push_back(&mut self, entry: Entry) {
        self.bytes += entry.size;
        *self.queued.entry(record_key(&entry.record)).or_default() += 1;
        self.queue.push_back(entry);
    }

    fn push_front(&mut self, entry: Entry) {
        self.bytes += entry.size;
        *self.queued.entry(record_key(&entry.record)).or_default() += 1;
        self.queue.push_front(entry);
    }

    fn pop_front(&mut self) -> Option<Entry> {
        let entry = self.queue.pop_front()?;
        self.bytes -= entry.size;
        let key = record_key(&entry.record);
        if let Some(count) = self.queued.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                self.queued.remove(&key);
            }
        }
        Some(entry)
    }

    fn evict_front(&mut self) {
        if let Some(entry) = self.pop_front() {
            self.lose(&entry.record);
        }
    }

    fn lose(&mut self, record: &LogRecord) {
        let (events, bytes) = loss_of(record);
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
                queued: HashMap::new(),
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
            let lagged = state
                .lost
                .get(&key)
                .map(|&(skipped, bytes)| lagged_record(&key, skipped, bytes));
            let needed = front.size + lagged.as_ref().map_or(0, record_size);
            if !out.is_empty() && used.saturating_add(needed) > max_bytes {
                break;
            }
            used = used.saturating_add(needed);
            if let Some(lagged) = lagged {
                state.lost.remove(&key);
                out.push(lagged);
            }
            if let Some(entry) = state.pop_front() {
                out.push(entry.record);
            }
        }
        let orphans: Vec<Key> = state
            .lost
            .keys()
            .filter(|key| !state.queued.contains_key(*key))
            .cloned()
            .collect();
        for key in orphans {
            let Some(&(skipped, bytes)) = state.lost.get(&key) else {
                continue;
            };
            let lagged = lagged_record(&key, skipped, bytes);
            let needed = record_size(&lagged);
            if !out.is_empty() && used.saturating_add(needed) > max_bytes {
                break;
            }
            used = used.saturating_add(needed);
            state.lost.remove(&key);
            out.push(lagged);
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
                state.push_front(Entry { record, size });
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
            if size > self.capacity.min(MAX_RECORD_BYTES) {
                state.lose(&record);
            } else {
                while state.bytes + size > self.capacity && !state.queue.is_empty() {
                    state.evict_front();
                }
                state.push_back(Entry { record, size });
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
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    use solti_model::{OutputChunk, StreamKind};

    use super::*;
    use crate::test_support::id;

    /// Line bytes of the chunks these tests push.
    const LINE: usize = 100;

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

    /// Encoded size of a chunk record with `len` line bytes, a one-letter task,
    /// a two-letter uid and a seq in `1..128`: every chunk these tests size.
    fn chunk_size(len: usize) -> usize {
        output_to_record(&id("a"), &uid(), chunk(1, len))
            .unwrap()
            .encoded_len()
    }

    fn tracked(capacity: usize) -> Arc<LogBuffer> {
        let buffer = LogBuffer::new(capacity);
        buffer.track(&id("a"), &uid(), true);
        buffer
    }

    /// Pushes chunks `1..=count` of [`LINE`] bytes for task `a`.
    fn feed(buffer: &LogBuffer, count: u64) {
        for seq in 1..=count {
            buffer.push(&id("a"), &uid(), chunk(seq, LINE));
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
        let buffer = LogBuffer::new(10 * chunk_size(LINE));
        buffer.push(&id("a"), &uid(), chunk(1, LINE));
        buffer.track(&id("a"), &uid(), true);
        buffer.track(&id("a"), &uid(), false);
        buffer.push(&id("a"), &uid(), chunk(2, LINE));
        buffer.track(&id("a"), &Uid::new("u2").unwrap(), true);
        buffer.push(&id("a"), &uid(), chunk(3, LINE));
        assert!(buffer.take(usize::MAX).is_empty());
    }

    #[test]
    fn take_respects_max_bytes() {
        let unit = chunk_size(LINE);
        let buffer = tracked(100 * unit);
        feed(&buffer, 10);
        assert_eq!(seqs(&buffer.take(unit * 5 / 2)), [1, 2]);
        assert_eq!(seqs(&buffer.take(unit * 5 / 2)), [3, 4]);
    }

    #[test]
    fn take_returns_one_record_even_if_larger_than_max() {
        let buffer = tracked(100 * chunk_size(LINE));
        feed(&buffer, 2);
        assert_eq!(seqs(&buffer.take(10)), [1]);
    }

    #[test]
    fn overflow_drops_oldest_and_reports_lagged() {
        let buffer = tracked(10 * chunk_size(LINE));
        feed(&buffer, 15);
        let records = buffer.take(usize::MAX);
        assert_eq!(records.len(), 11);
        assert_eq!(tag(&records[0]), "a/u1!5:500");
        assert_eq!(seqs(&records[1..]), (6..=15).collect::<Vec<_>>());
        feed(&buffer, 1);
        assert_eq!(seqs(&buffer.take(usize::MAX)), [1]);
    }

    #[test]
    fn put_back_keeps_order() {
        let unit = chunk_size(LINE);
        let buffer = tracked(100 * unit);
        feed(&buffer, 5);
        let first = buffer.take(unit * 5 / 2);
        let again = first.clone();
        buffer.put_back(first);
        assert_eq!(buffer.take(unit * 5 / 2), again);
        assert_eq!(seqs(&buffer.take(usize::MAX)), [3, 4, 5]);
    }

    #[test]
    fn put_back_over_capacity_evicts_oldest() {
        let unit = chunk_size(LINE);
        let buffer = tracked(5 * unit);
        feed(&buffer, 5);
        let taken = buffer.take(3 * unit);
        feed(&buffer, 3);
        buffer.put_back(taken);
        let records = buffer.take(usize::MAX);
        assert_eq!(tag(&records[0]), "a/u1!3:300");
        assert_eq!(seqs(&records[1..]), [4, 5, 1, 2, 3]);
    }

    #[test]
    fn lagged_is_emitted_once_per_loss() {
        let unit = chunk_size(LINE);
        let buffer = tracked(10 * unit);
        feed(&buffer, 12);
        let first = buffer.take(5 * unit);
        assert!(matches!(first[0].kind, Some(Kind::Lagged(_))));
        let rest = buffer.take(usize::MAX);
        assert!(rest.iter().all(|r| matches!(r.kind, Some(Kind::Chunk(_)))));
    }

    fn push_to(buffer: &LogBuffer, task: &str, uid: &str, seq: u64) {
        buffer.track(&id(task), &Uid::new(uid).unwrap(), true);
        buffer.push(&id(task), &Uid::new(uid).unwrap(), chunk(seq, LINE));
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
        let buffer = LogBuffer::new(3 * chunk_size(LINE));
        push_to(&buffer, "a", "u1", 1);
        push_to(&buffer, "a", "u1", 2);
        push_to(&buffer, "a", "u2", 1);
        push_to(&buffer, "b", "u1", 1);
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            ["a/u1!1:100", "a/u1#2", "a/u2#1", "b/u1#1"]
        );
    }

    #[test]
    fn loss_accumulates_across_eviction_episodes() {
        let buffer = tracked(3 * chunk_size(LINE));
        feed(&buffer, 5);
        feed(&buffer, 2);
        let records = buffer.take(usize::MAX);
        assert_eq!(tag(&records[0]), "a/u1!4:400");
        assert_eq!(records.len(), 4);
    }

    #[test]
    fn evicted_lagged_record_keeps_its_counts() {
        let buffer = tracked(4 * chunk_size(LINE));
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
        let buffer = tracked(4 * chunk_size(LINE));
        feed(&buffer, 6);
        let batch = buffer.take(usize::MAX);
        buffer.put_back(batch);
        buffer.push(&id("a"), &uid(), chunk(7, LINE));
        let records = buffer.take(usize::MAX);
        assert_eq!(tag(&records[0]), "a/u1!3:300");
        assert_eq!(records.len(), 5);
    }

    #[test]
    fn take_budget_counts_lagged_record_size() {
        let unit = chunk_size(LINE);
        let lagged =
            lagged_record(&("b".to_owned(), "u1".to_owned()), 1, LINE as u64).encoded_len();
        let build = || {
            let buffer = LogBuffer::new(3 * unit);
            push_to(&buffer, "b", "u1", 1);
            push_to(&buffer, "a", "u1", 1);
            push_to(&buffer, "b", "u1", 2);
            push_to(&buffer, "b", "u1", 3);
            buffer
        };
        let budget = 2 * unit + lagged;
        let buffer = build();
        assert_eq!(tags(&buffer.take(budget - 1)), ["a/u1#1"]);
        assert_eq!(tags(&buffer.take(budget - 1)), ["b/u1!1:100", "b/u1#2"]);
        let buffer = build();
        assert_eq!(
            tags(&buffer.take(budget)),
            ["a/u1#1", "b/u1!1:100", "b/u1#2"]
        );
    }

    #[test]
    fn non_chunk_records_weigh_their_encoded_size() {
        let started = || OutputEvent::RunStarted {
            generation: 1,
            attempt: 1,
            started_at: SystemTime::UNIX_EPOCH + Duration::from_millis(1),
        };
        let size = output_to_record(&id("a"), &uid(), started())
            .unwrap()
            .encoded_len();
        let buffer = tracked(2 * size);
        for _ in 0..3 {
            buffer.push(&id("a"), &uid(), started());
        }
        let records = buffer.take(usize::MAX);
        assert_eq!(records.len(), 3);
        assert_eq!(tag(&records[0]), "a/u1!1:0");
    }

    #[test]
    fn empty_lines_count_toward_capacity_and_budget() {
        let unit = chunk_size(0);
        let buffer = tracked(10 * unit);
        for seq in 1..=15 {
            buffer.push(&id("a"), &uid(), chunk(seq, 0));
        }
        let records = buffer.take(usize::MAX);
        assert_eq!(tag(&records[0]), "a/u1!5:0");
        assert_eq!(seqs(&records[1..]), (6..=15).collect::<Vec<_>>());

        let buffer = tracked(100 * unit);
        for seq in 1..=10 {
            buffer.push(&id("a"), &uid(), chunk(seq, 0));
        }
        assert_eq!(seqs(&buffer.take(3 * unit)), [1, 2, 3]);
    }

    #[test]
    fn interleaved_tasks_keep_order_across_put_back() {
        let unit = chunk_size(LINE);
        let buffer = LogBuffer::new(100 * unit);
        for seq in 1..=3 {
            push_to(&buffer, "a", "u1", seq);
            push_to(&buffer, "b", "u1", seq);
        }
        let first = buffer.take(unit * 5 / 2);
        assert_eq!(tags(&first), ["a/u1#1", "b/u1#1"]);
        buffer.put_back(first);
        assert_eq!(tags(&buffer.take(unit * 5 / 2)), ["a/u1#1", "b/u1#1"]);
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            ["a/u1#2", "b/u1#2", "a/u1#3", "b/u1#3"]
        );
    }

    #[test]
    fn loss_of_a_silent_task_is_still_reported() {
        let buffer = LogBuffer::new(2 * chunk_size(LINE));
        push_to(&buffer, "a", "u1", 1);
        push_to(&buffer, "a", "u1", 2);
        push_to(&buffer, "b", "u1", 1);
        push_to(&buffer, "b", "u1", 2);
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            ["b/u1#1", "b/u1#2", "a/u1!2:200"]
        );
        assert!(buffer.take(usize::MAX).is_empty());
    }

    #[test]
    fn oversized_record_is_reported_as_loss() {
        let buffer = tracked(chunk_size(LINE));
        buffer.push(&id("a"), &uid(), chunk(1, LINE + 50));
        assert_eq!(tags(&buffer.take(usize::MAX)), ["a/u1!1:150"]);
    }

    #[test]
    fn record_too_large_for_one_upload_is_reported_as_loss() {
        let buffer = tracked(4 * MAX_UPLOAD_BYTES);
        buffer.push(&id("a"), &uid(), chunk(1, MAX_UPLOAD_BYTES));
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            [format!("a/u1!1:{MAX_UPLOAD_BYTES}")]
        );
    }

    fn assert_counts_match_queue(buffer: &LogBuffer) {
        let state = buffer.lock();
        let mut expected: HashMap<Key, usize> = HashMap::new();
        for entry in &state.queue {
            *expected.entry(record_key(&entry.record)).or_default() += 1;
        }
        assert_eq!(state.queued, expected);
    }

    #[test]
    fn queued_counts_follow_the_queue() {
        let unit = chunk_size(LINE);
        let buffer = LogBuffer::new(4 * unit);
        push_to(&buffer, "a", "u1", 1);
        push_to(&buffer, "b", "u1", 1);
        push_to(&buffer, "a", "u2", 1);
        assert_counts_match_queue(&buffer);
        let taken = buffer.take(unit);
        assert_eq!(tags(&taken), ["a/u1#1"]);
        assert_counts_match_queue(&buffer);
        push_to(&buffer, "b", "u1", 2);
        push_to(&buffer, "b", "u1", 3);
        assert_counts_match_queue(&buffer);
        push_to(&buffer, "b", "u1", 4);
        assert_counts_match_queue(&buffer);
        buffer.put_back(taken);
        assert_counts_match_queue(&buffer);
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            [
                "a/u2#1",
                "b/u1!1:100",
                "b/u1#2",
                "b/u1#3",
                "b/u1#4",
                "a/u1!1:100"
            ]
        );
        assert!(buffer.lock().queued.is_empty());
    }

    #[test]
    fn core_lagged_is_uploaded_as_a_lagged_record() {
        let buffer = tracked(10 * chunk_size(LINE));
        buffer.push(
            &id("a"),
            &uid(),
            OutputEvent::Lagged {
                skipped: 3,
                skipped_bytes: 30,
            },
        );
        feed(&buffer, 1);
        assert_eq!(tags(&buffer.take(usize::MAX)), ["a/u1!3:30", "a/u1#1"]);
    }

    #[test]
    fn orphan_lagged_respects_budget() {
        let unit = chunk_size(LINE);
        let buffer = LogBuffer::new(2 * unit);
        push_to(&buffer, "a", "u1", 1);
        push_to(&buffer, "a", "u1", 2);
        push_to(&buffer, "b", "u1", 1);
        push_to(&buffer, "b", "u1", 2);
        assert_eq!(tags(&buffer.take(2 * unit)), ["b/u1#1", "b/u1#2"]);
        assert_eq!(tags(&buffer.take(2 * unit)), ["a/u1!2:200"]);
    }

    #[test]
    fn upload_batches_stay_under_one_mebibyte() {
        let lines = 60_000;
        let buffer = tracked(16 * MAX_UPLOAD_BYTES);
        for seq in 1..=lines {
            buffer.push(&id("a"), &uid(), chunk(seq, (seq % 3) as usize));
        }
        let agent_id = "a".repeat(solti_model::AGENT_ID_MAX_LEN);
        let mut delivered = Vec::new();
        let mut requests = 0;
        loop {
            let records = buffer.take(16 * MAX_UPLOAD_BYTES);
            if records.is_empty() {
                break;
            }
            let mut request = UploadLogsRequest {
                agent_id: agent_id.clone(),
                records,
            };
            let rest = split_upload(&mut request);
            let bytes = request.encoded_len();
            assert!(bytes <= MAX_UPLOAD_BYTES, "request of {bytes} bytes");
            if let Some(next) = rest.first() {
                let framed =
                    1 + prost::length_delimiter_len(next.encoded_len()) + next.encoded_len();
                assert!(
                    bytes + framed > MAX_UPLOAD_BYTES,
                    "cut too early at {bytes} bytes"
                );
            }
            buffer.put_back(rest);
            requests += 1;
            delivered.extend(seqs(&request.records));
        }
        assert!(requests > 1, "{requests} request(s)");
        assert_eq!(delivered, (1..=lines).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn wait_for_wakes_at_threshold() {
        let unit = chunk_size(LINE);
        let buffer = tracked(100 * unit);
        let waiter = tokio::spawn({
            let buffer = buffer.clone();
            async move { buffer.wait_for(unit * 5 / 2).await }
        });
        for seq in 1..=2 {
            buffer.push(&id("a"), &uid(), chunk(seq, LINE));
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(!waiter.is_finished());
        }
        buffer.push(&id("a"), &uid(), chunk(3, LINE));
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter must wake")
            .unwrap();
    }

    #[tokio::test]
    async fn wait_for_returns_immediately_when_already_filled() {
        let unit = chunk_size(LINE);
        let buffer = tracked(100 * unit);
        feed(&buffer, 3);
        tokio::time::timeout(Duration::from_secs(5), buffer.wait_for(unit * 5 / 2))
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
        buffer.push(ours.name(), ours.uid(), chunk(0, LINE));
        assert!(buffer.take(usize::MAX).is_empty(), "nothing to decide with");

        buffer.resolve_with(api.state());
        buffer.push(ours.name(), ours.uid(), chunk(1, LINE));
        buffer.push(plain.name(), plain.uid(), chunk(1, LINE));
        buffer.push(ours.name(), &Uid::new("old").unwrap(), chunk(1, LINE));
        buffer.push(&id("gone"), &uid(), chunk(1, LINE));
        buffer.push(ours.name(), ours.uid(), chunk(2, LINE));
        assert_eq!(
            tags(&buffer.take(usize::MAX)),
            [format!("a/{}#1", ours.uid()), format!("a/{}#2", ours.uid())]
        );
        api.shutdown().await.unwrap();
    }
}

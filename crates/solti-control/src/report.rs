//! # Report buffer
//!
//! [`ReportBuffer`] collects task state changes from the core state sink and
//! builds `ReportRequest` batches and full snapshots for the control plane.
//! The sink side only takes a short lock; snapshots are read by [`ReportBuffer::build`].
//!
//! A desired task the agent refused is reported as its apply error, never as
//! the status of an older incarnation still running under its name: every
//! report that names it carries the apply error. The whole set of refusals goes
//! out when it changed and in every full report.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use solti_core::{SupervisorApi, TaskStateEvent, TaskStateSink};
use solti_model::{LabelSelector, SelectorRequirement, Task, TaskId, TaskQuery, TaskRun, Uid};

use crate::config::{MANAGED_BY_LABEL, store_of};
use crate::convert::{run_to_proto, status_to_proto};
use crate::proto::agent::{OrphanTask, ReportRequest, RunReport, TaskReport};
use crate::reconcile::Applied;

/// Default capacity of the finished-run queue.
pub(crate) const MAX_RUNS: usize = 1_000;

enum Change {
    Upsert(Arc<Task>),
    Deleted(Arc<Task>),
}

type RunEntry = (TaskId, Uid, TaskRun);

struct ReportState {
    changed: BTreeMap<TaskId, Change>,
    runs: VecDeque<RunEntry>,
    known: HashSet<TaskId>,
    reported_failures: BTreeMap<String, String>,
    last_full: Option<Instant>,
    need_full: bool,
}

/// What one [`ReportBuffer::build`] took out of the buffer.
///
/// Unless [`ReportBuffer::sent`] consumes it, dropping it puts everything back
/// and makes the next report full, so an abandoned attempt loses nothing.
pub(crate) struct Pending {
    buffer: Arc<ReportBuffer>,
    taken: Option<Taken>,
}

/// The changes, runs and failures one report carries.
struct Taken {
    changed: BTreeMap<TaskId, Change>,
    runs: Vec<RunEntry>,
    failures: Option<BTreeMap<String, String>>,
    full_at: Option<Instant>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(taken) = self.taken.take() {
            self.buffer.restore(taken);
        }
    }
}

/// Buffer of task changes waiting to be reported.
pub(crate) struct ReportBuffer {
    max_runs: usize,
    state: Mutex<ReportState>,
}

fn has_label(task: &Task) -> bool {
    task.labels().get(MANAGED_BY_LABEL).is_some()
}

impl TaskStateSink for ReportBuffer {
    fn on_event(&self, event: &TaskStateEvent) {
        let mut state = self.lock();
        match event {
            TaskStateEvent::TaskChanged {
                previous, current, ..
            } => {
                if let Some(task) = current.as_ref().filter(|task| has_label(task)) {
                    if store_of(task.labels()).is_some() {
                        state.known.insert(task.name().clone());
                    } else {
                        state.known.remove(task.name());
                    }
                    state
                        .changed
                        .insert(task.name().clone(), Change::Upsert(task.clone()));
                } else if let Some(task) = previous.as_ref().filter(|task| has_label(task)) {
                    state.known.remove(task.name());
                    state
                        .changed
                        .insert(task.name().clone(), Change::Deleted(task.clone()));
                }
            }
            TaskStateEvent::RunChanged {
                task,
                task_uid,
                run,
            } => {
                if run.finished_at().is_some() && state.known.contains(task) {
                    state
                        .runs
                        .push_back((task.clone(), task_uid.clone(), run.clone()));
                    if state.runs.len() > self.max_runs {
                        state.runs.pop_front();
                        state.need_full = true;
                    }
                }
            }
            _ => {}
        }
    }
}

impl ReportBuffer {
    pub(crate) fn new(max_runs: usize) -> Arc<Self> {
        Arc::new(Self {
            max_runs,
            state: Mutex::new(ReportState {
                changed: BTreeMap::new(),
                runs: VecDeque::new(),
                known: HashSet::new(),
                reported_failures: BTreeMap::new(),
                last_full: None,
                need_full: true,
            }),
        })
    }

    /// Makes the next [`Self::build`] a full report.
    pub(crate) fn mark_full(&self) {
        self.lock().need_full = true;
    }

    pub(crate) fn build(
        self: &Arc<Self>,
        api: &SupervisorApi,
        applied: &Applied,
        failures: &BTreeMap<String, String>,
        now: Instant,
        full_every: Duration,
    ) -> Option<(ReportRequest, Pending)> {
        let taken = {
            let mut state = self.lock();
            let full = state.need_full
                || state
                    .last_full
                    .is_none_or(|at| now.saturating_duration_since(at) >= full_every);
            let report_failures =
                !failures.is_empty() && (full || *failures != state.reported_failures);
            if failures.is_empty() {
                state.reported_failures.clear();
            }
            state.need_full = false;
            Taken {
                changed: std::mem::take(&mut state.changed),
                runs: state.runs.drain(..).collect(),
                failures: report_failures.then(|| failures.clone()),
                full_at: full.then_some(now),
            }
        };

        let store = applied.store_id.as_str();
        let mut tasks = Vec::new();
        let mut orphans = Vec::new();
        if taken.full_at.is_some() {
            let Some(snapshot) = snapshot(api) else {
                self.restore(taken);
                return None;
            };
            for task in &snapshot {
                match store_of(task.labels()) {
                    Some(owner) if owner == store => tasks.extend(task_report(task)),
                    Some(owner) => orphans.extend(orphan(task, owner)),
                    None => {}
                }
            }
        } else {
            for change in taken.changed.values() {
                match change {
                    Change::Upsert(task) if store_of(task.labels()) == Some(store) => {
                        tasks.extend(task_report(task));
                    }
                    Change::Deleted(task) if store_of(task.labels()) == Some(store) => {
                        tasks.push(TaskReport {
                            name: task.name().to_string(),
                            uid: task.uid().to_string(),
                            generation: task.metadata().generation(),
                            status: None,
                            deleted: true,
                            apply_error: String::new(),
                        });
                    }
                    _ => {}
                }
            }
        }
        for task in &mut tasks {
            if let Some(message) = failures.get(&task.name) {
                *task = apply_error_report(std::mem::take(&mut task.name), message);
            }
        }
        if let Some(failures) = &taken.failures {
            for (name, message) in failures {
                if !tasks.iter().any(|task| task.name == *name) {
                    tasks.push(apply_error_report(name.clone(), message));
                }
            }
        }
        let runs: Vec<RunReport> = taken
            .runs
            .iter()
            .filter_map(|(task, uid, run)| match run_to_proto(run.clone()) {
                Ok(run) => Some(RunReport {
                    task_name: task.to_string(),
                    task_uid: uid.to_string(),
                    run: Some(run),
                }),
                Err(error) => {
                    tracing::warn!(%task, %error, "run not reported");
                    None
                }
            })
            .collect();

        let full = taken.full_at.is_some();
        if !full && tasks.is_empty() && runs.is_empty() {
            return None;
        }
        let request = ReportRequest {
            agent_id: String::new(),
            store_id: applied.store_id.clone(),
            applied_revision: applied.revision,
            full,
            tasks,
            runs,
            orphans,
        };
        let pending = Pending {
            buffer: Arc::clone(self),
            taken: Some(taken),
        };
        Some((request, pending))
    }

    pub(crate) fn sent(&self, mut pending: Pending) {
        let Some(taken) = pending.taken.take() else {
            return;
        };
        let mut state = self.lock();
        if let Some(at) = taken.full_at {
            state.last_full = Some(at);
        }
        if let Some(failures) = taken.failures {
            state.reported_failures = failures;
        }
    }

    /// Puts back what `pending` took; the next report is full.
    pub(crate) fn failed(&self, pending: Pending) {
        drop(pending);
    }

    fn restore(&self, taken: Taken) {
        let mut state = self.lock();
        for (name, change) in taken.changed {
            state.changed.entry(name).or_insert(change);
        }
        let newer = std::mem::take(&mut state.runs);
        state.runs = taken.runs.into_iter().chain(newer).collect();
        while state.runs.len() > self.max_runs {
            state.runs.pop_front();
        }
        state.need_full = true;
    }

    fn lock(&self) -> MutexGuard<'_, ReportState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn task_report(task: &Task) -> Option<TaskReport> {
    match status_to_proto(task.status()) {
        Ok(status) => Some(TaskReport {
            name: task.name().to_string(),
            uid: task.uid().to_string(),
            generation: task.metadata().generation(),
            status: Some(status),
            deleted: false,
            apply_error: String::new(),
        }),
        Err(error) => {
            tracing::warn!(task = %task.name(), %error, "task status not reported");
            None
        }
    }
}

fn apply_error_report(name: String, message: &str) -> TaskReport {
    TaskReport {
        name,
        apply_error: message.to_owned(),
        ..TaskReport::default()
    }
}

fn orphan(task: &Task, store_id: &str) -> Option<OrphanTask> {
    match status_to_proto(task.status()) {
        Ok(status) => Some(OrphanTask {
            name: task.name().to_string(),
            uid: task.uid().to_string(),
            store_id: store_id.to_owned(),
            status: Some(status),
        }),
        Err(error) => {
            tracing::warn!(task = %task.name(), %error, "orphan status not reported");
            None
        }
    }
}

fn snapshot(api: &SupervisorApi) -> Option<Vec<Task>> {
    let selector =
        LabelSelector::from_expressions(vec![SelectorRequirement::exists(MANAGED_BY_LABEL)]);
    let mut query = match TaskQuery::new()
        .with_limit(1000)
        .with_label_selector(selector)
    {
        Ok(query) => query,
        Err(error) => {
            tracing::warn!(%error, "report snapshot query invalid");
            return None;
        }
    };
    let mut tasks = Vec::new();
    loop {
        let page = match api.query_tasks(&query) {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(%error, "report snapshot failed");
                return None;
            }
        };
        tasks.extend(page.items);
        match page.continuation {
            Some(continuation) => query = query.with_continuation(continuation),
            None => return Some(tasks),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use solti_model::TaskPhase;

    use super::*;
    use crate::convert::manifest_from_proto;
    use crate::test_support::{
        id, manifest, manifest_of_kind, supervisor, supervisor_with_sink, wait_for_phase,
    };

    const FULL_EVERY: Duration = Duration::from_secs(300);

    fn applied() -> Applied {
        Applied {
            store_id: "s1".into(),
            revision: 7,
            purged_orphans: false,
        }
    }

    async fn seed(
        api: &SupervisorApi,
        store: Option<&str>,
        name: &str,
        timeout_ms: u64,
    ) -> Arc<Task> {
        let manifest = manifest_from_proto(manifest(store, name, timeout_ms, true)).unwrap();
        Arc::new(api.apply_task(manifest).await.unwrap())
    }

    fn created(task: &Arc<Task>) -> TaskStateEvent {
        TaskStateEvent::TaskChanged {
            resource_version: "1".into(),
            previous: None,
            current: Some(task.clone()),
        }
    }

    fn deleted(task: &Arc<Task>) -> TaskStateEvent {
        TaskStateEvent::TaskChanged {
            resource_version: "2".into(),
            previous: Some(task.clone()),
            current: None,
        }
    }

    fn build(
        buffer: &Arc<ReportBuffer>,
        api: &SupervisorApi,
        now: Instant,
    ) -> Option<(ReportRequest, Pending)> {
        buffer.build(api, &applied(), &BTreeMap::new(), now, FULL_EVERY)
    }

    fn primed(api: &SupervisorApi, now: Instant) -> Arc<ReportBuffer> {
        let buffer = ReportBuffer::new(1_000);
        let (_, pending) = build(&buffer, api, now).unwrap();
        buffer.sent(pending);
        buffer
    }

    async fn drain(api: &SupervisorApi) {
        let settle = async {
            let mut stable = 0;
            let mut last = u64::MAX;
            while stable < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let status = api.state_persistence_status().unwrap();
                if status.queued() == 0 && status.delivered() == last {
                    stable += 1;
                } else {
                    stable = 0;
                    last = status.delivered();
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), settle)
            .await
            .expect("sink did not drain");
    }

    #[tokio::test]
    async fn sink_ignores_unlabeled_tasks() {
        let api = supervisor().await;
        let now = Instant::now();
        let buffer = primed(&api, now);
        let task = seed(&api, None, "plain", 60_000).await;
        buffer.on_event(&created(&task));
        buffer.on_event(&deleted(&task));
        assert!(build(&buffer, &api, now).is_none());
    }

    #[tokio::test]
    async fn changes_coalesce_to_latest_per_task() {
        let api = supervisor().await;
        let now = Instant::now();
        let buffer = primed(&api, now);
        let first = seed(&api, Some("s1"), "a", 60_000).await;
        let second = seed(&api, Some("s1"), "a", 61_000).await;
        let third = seed(&api, Some("s1"), "a", 62_000).await;
        for task in [&first, &second, &third] {
            buffer.on_event(&created(task));
        }
        let (request, _) = build(&buffer, &api, now).unwrap();
        assert!(!request.full);
        assert_eq!(request.tasks.len(), 1);
        assert_eq!(request.tasks[0].name, "a");
        assert_eq!(request.tasks[0].generation, 3);
        assert_eq!(request.store_id, "s1");
        assert_eq!(request.applied_revision, 7);
        assert!(request.agent_id.is_empty());
    }

    #[tokio::test]
    async fn deleted_task_is_reported_once() {
        let api = supervisor().await;
        let now = Instant::now();
        let buffer = primed(&api, now);
        let task = seed(&api, Some("s1"), "a", 60_000).await;
        buffer.on_event(&created(&task));
        buffer.on_event(&deleted(&task));
        let (request, pending) = build(&buffer, &api, now).unwrap();
        assert_eq!(request.tasks.len(), 1);
        assert_eq!(request.tasks[0].name, "a");
        assert!(request.tasks[0].deleted);
        buffer.sent(pending);
        assert!(build(&buffer, &api, now).is_none());
    }

    #[tokio::test]
    async fn only_finished_runs_are_reported() {
        let buffer_slot = Arc::new(std::sync::OnceLock::<Arc<ReportBuffer>>::new());
        struct Forward(Arc<std::sync::OnceLock<Arc<ReportBuffer>>>);
        impl TaskStateSink for Forward {
            fn on_event(&self, event: &TaskStateEvent) {
                if let Some(buffer) = self.0.get() {
                    buffer.on_event(event);
                }
            }
        }
        let buffer = ReportBuffer::new(1_000);
        buffer_slot.set(buffer.clone()).ok();
        let api = supervisor_with_sink(Arc::new(Forward(buffer_slot))).await;
        let now = Instant::now();
        let (_, pending) = build(&buffer, &api, now).unwrap();
        buffer.sent(pending);

        let manifest = manifest_from_proto(manifest(Some("s1"), "a", 60_000, true)).unwrap();
        api.apply_task(manifest).await.unwrap();
        wait_for_phase(&api, "a", TaskPhase::Running).await;
        drain(&api).await;
        let (request, pending) = build(&buffer, &api, now).unwrap();
        assert_eq!(request.tasks.len(), 1);
        assert!(request.runs.is_empty());
        buffer.sent(pending);

        api.cancel_task(&id("a")).await.unwrap();
        wait_for_phase(&api, "a", TaskPhase::Canceled).await;
        drain(&api).await;
        let (request, _) = build(&buffer, &api, now).unwrap();
        assert_eq!(request.runs.len(), 1);
        assert_eq!(request.runs[0].task_name, "a");
        assert!(request.runs[0].run.is_some());
    }

    #[tokio::test]
    async fn first_report_is_full() {
        let api = supervisor().await;
        seed(&api, Some("s1"), "mine", 60_000).await;
        seed(&api, Some("s2"), "theirs", 60_000).await;
        seed(&api, None, "plain", 60_000).await;
        let foreign = manifest_of_kind(None, "weird", 60_000, true, "ExampleJob");
        let mut foreign = manifest_from_proto(foreign).unwrap();
        let mut labels = foreign.metadata().labels().clone();
        labels.insert(
            crate::MANAGED_BY_LABEL.to_owned(),
            "someone-else".to_owned(),
        );
        foreign = foreign.with_labels(labels).unwrap();
        api.apply_task(foreign).await.unwrap();

        let buffer = ReportBuffer::new(1_000);
        let (request, _) = build(&buffer, &api, Instant::now()).unwrap();
        assert!(request.full);
        let names: Vec<&str> = request.tasks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["mine"]);
        assert_eq!(request.orphans.len(), 1);
        assert_eq!(request.orphans[0].name, "theirs");
        assert_eq!(request.orphans[0].store_id, "s2");
        assert!(request.orphans[0].status.is_some());
    }

    #[tokio::test]
    async fn failed_send_forces_full_and_keeps_changes() {
        let api = supervisor().await;
        let now = Instant::now();
        let buffer = primed(&api, now);
        let task = seed(&api, Some("s1"), "a", 60_000).await;
        buffer.on_event(&created(&task));
        let (request, pending) = build(&buffer, &api, now).unwrap();
        assert!(!request.full);
        buffer.failed(pending);
        let (request, _) = build(&buffer, &api, now).unwrap();
        assert!(request.full);
        assert!(request.tasks.iter().any(|t| t.name == "a"));
    }

    #[tokio::test]
    async fn dropped_pending_puts_changes_back() {
        let api = supervisor().await;
        let now = Instant::now();
        let buffer = primed(&api, now);
        let task = seed(&api, Some("s1"), "a", 60_000).await;
        buffer.on_event(&created(&task));
        let (request, pending) = build(&buffer, &api, now).unwrap();
        assert!(!request.full);
        assert!(buffer.state.lock().unwrap().changed.is_empty());

        drop(pending);
        {
            let state = buffer.state.lock().unwrap();
            assert!(matches!(
                state.changed.get(&id("a")),
                Some(Change::Upsert(_))
            ));
            assert!(state.need_full);
        }
        let (request, _) = build(&buffer, &api, now).unwrap();
        assert!(request.full);
        assert!(request.tasks.iter().any(|task| task.name == "a"));
    }

    #[tokio::test]
    async fn failed_send_keeps_deletions_and_newer_changes_win() {
        let api = supervisor().await;
        let now = Instant::now();
        let buffer = primed(&api, now);
        let gone = seed(&api, Some("s1"), "gone", 60_000).await;
        let old = seed(&api, Some("s1"), "b", 60_000).await;
        buffer.on_event(&deleted(&gone));
        buffer.on_event(&created(&old));
        let (_, pending) = build(&buffer, &api, now).unwrap();
        let newer = seed(&api, Some("s1"), "b", 61_000).await;
        buffer.on_event(&created(&newer));
        buffer.failed(pending);
        let state = buffer.state.lock().unwrap();
        assert!(matches!(
            state.changed.get(&id("gone")),
            Some(Change::Deleted(_))
        ));
        match state.changed.get(&id("b")) {
            Some(Change::Upsert(task)) => assert_eq!(task.metadata().generation(), 2),
            _ => panic!("b must stay pending"),
        }
        assert!(state.need_full);
    }

    #[tokio::test]
    async fn full_report_every_interval() {
        let api = supervisor().await;
        let now = Instant::now();
        let buffer = primed(&api, now);
        assert!(build(&buffer, &api, now + Duration::from_secs(299)).is_none());
        let (request, pending) = build(&buffer, &api, now + FULL_EVERY).unwrap();
        assert!(request.full);
        buffer.sent(pending);
        assert!(build(&buffer, &api, now + FULL_EVERY + Duration::from_secs(1)).is_none());
    }

    #[tokio::test]
    async fn marked_full_report_is_sent_without_changes() {
        let api = supervisor().await;
        seed(&api, Some("s1"), "a", 60_000).await;
        let now = Instant::now();
        let buffer = primed(&api, now);
        assert!(build(&buffer, &api, now).is_none());

        buffer.mark_full();
        let (request, pending) = build(&buffer, &api, now).unwrap();
        assert!(request.full);
        assert_eq!(request.applied_revision, 7);
        assert!(request.tasks.iter().any(|task| task.name == "a"));
        buffer.sent(pending);
        assert!(build(&buffer, &api, now).is_none());
    }

    #[tokio::test]
    async fn apply_errors_are_reported_as_tasks() {
        let api = supervisor().await;
        let buffer = ReportBuffer::new(1_000);
        let failures: BTreeMap<String, String> =
            [("bad".to_owned(), "no runner".to_owned())].into();
        let now = Instant::now();
        let (request, pending) = buffer
            .build(&api, &applied(), &failures, now, FULL_EVERY)
            .unwrap();
        let bad = request.tasks.iter().find(|t| t.name == "bad").unwrap();
        assert_eq!(bad.apply_error, "no runner");
        assert!(bad.status.is_none());
        buffer.sent(pending);
        assert!(
            buffer
                .build(&api, &applied(), &failures, now, FULL_EVERY)
                .is_none()
        );
        let changed: BTreeMap<String, String> = [("bad".to_owned(), "other".to_owned())].into();
        let (request, _) = buffer
            .build(&api, &applied(), &changed, now, FULL_EVERY)
            .unwrap();
        assert!(!request.full);
        assert_eq!(request.tasks[0].apply_error, "other");
    }

    #[tokio::test]
    async fn refused_update_is_reported_as_its_apply_error_in_every_report() {
        let api = supervisor().await;
        let running = seed(&api, Some("s1"), "a", 60_000).await;
        let buffer = ReportBuffer::new(1_000);
        let failures: BTreeMap<String, String> = [("a".to_owned(), "no runner".to_owned())].into();
        let now = Instant::now();
        let (request, pending) = buffer
            .build(&api, &applied(), &failures, now, FULL_EVERY)
            .unwrap();
        assert!(request.full);
        assert_eq!(
            request
                .tasks
                .iter()
                .find(|t| t.name == "a")
                .unwrap()
                .apply_error,
            "no runner"
        );
        buffer.sent(pending);

        for change in [created(&running), deleted(&running)] {
            buffer.on_event(&change);
            let (request, pending) = buffer
                .build(&api, &applied(), &failures, now, FULL_EVERY)
                .unwrap();
            assert!(!request.full);
            assert_eq!(request.tasks.len(), 1);
            let a = &request.tasks[0];
            assert_eq!(a.name, "a");
            assert_eq!(a.apply_error, "no runner");
            assert!(a.status.is_none());
            assert!(!a.deleted);
            buffer.sent(pending);
        }
    }

    #[tokio::test]
    async fn run_overflow_drops_oldest_and_forces_full() {
        let api = supervisor().await;
        let now = Instant::now();
        let buffer = ReportBuffer::new(1);
        let (_, pending) = build(&buffer, &api, now).unwrap();
        buffer.sent(pending);
        let task = seed(&api, Some("s1"), "a", 60_000).await;
        buffer.on_event(&created(&task));
        let finished = |attempt| {
            let workload = solti_model::WorkloadTypeMeta::new("example.io/v1", "Example").unwrap();
            let mut run = solti_model::TaskRun::starting(1, attempt, workload).unwrap();
            run.finish(TaskPhase::Succeeded, None, None).unwrap();
            run
        };
        for attempt in 1..=2 {
            buffer.on_event(&TaskStateEvent::RunChanged {
                task: id("a"),
                task_uid: task.uid().clone(),
                run: finished(attempt),
            });
        }
        let (request, _) = build(&buffer, &api, now).unwrap();
        assert!(request.full);
        assert_eq!(request.runs.len(), 1);
        assert_eq!(request.runs[0].run.as_ref().unwrap().attempt, 2);
    }
}

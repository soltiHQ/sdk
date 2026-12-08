//! # Desired-state reconciliation
//!
//! [`Reconciler`] applies the control plane's desired state to the local supervisor.
//! It only touches tasks that carry the managed-by label.

use std::collections::{BTreeMap, HashMap, HashSet};

use solti_core::SupervisorApi;
use solti_model::{Task, TaskId, TaskQuery};

use crate::config::{MANAGED_BY_LABEL, managed_by_value, store_of};
use crate::convert::manifest_from_proto;
use crate::proto::agent::DesiredState;

/// Outcome of one reconciliation pass.
#[allow(dead_code, reason = "consumed by the sync loop in a later task")]
pub(crate) struct Applied {
    pub store_id: String,
    pub revision: u64,
    pub purged_orphans: bool,
}

/// Applies desired state and remembers cancel epochs between passes.
#[allow(dead_code, reason = "consumed by the sync loop in a later task")]
pub(crate) struct Reconciler {
    cancel_epochs: HashMap<TaskId, u64>,
    failures: BTreeMap<String, String>,
}

#[allow(dead_code, reason = "consumed by the sync loop in a later task")]
impl Reconciler {
    pub(crate) fn new() -> Self {
        Self {
            cancel_epochs: HashMap::new(),
            failures: BTreeMap::new(),
        }
    }

    pub(crate) async fn apply(
        &mut self,
        api: &SupervisorApi,
        store_id: &str,
        revision: u64,
        desired: DesiredState,
    ) -> Applied {
        self.failures.clear();
        let purge_orphans = desired.purge_orphans;
        let ours = managed_by_value(store_id);

        let mut in_set: HashSet<TaskId> = HashSet::new();
        let mut applied: Vec<(TaskId, u64)> = Vec::new();
        for task in desired.tasks {
            let Some(proto_manifest) = task.manifest else {
                tracing::warn!("desired task without a manifest skipped");
                continue;
            };
            let name = proto_manifest
                .metadata
                .as_ref()
                .map(|meta| meta.name.clone())
                .unwrap_or_default();
            if let Ok(id) = TaskId::new(&name) {
                in_set.insert(id);
            }
            let manifest = match manifest_from_proto(proto_manifest) {
                Ok(manifest) => manifest,
                Err(error) => {
                    self.fail(&name, error.to_string());
                    continue;
                }
            };
            if manifest.metadata().labels().get(MANAGED_BY_LABEL) != Some(ours.as_str()) {
                self.fail(
                    &name,
                    format!("manifest must carry {MANAGED_BY_LABEL}={ours}"),
                );
                continue;
            }
            let id = manifest.name().clone();
            if let Some(existing) = api.get_task(&id)
                && store_of(existing.labels()).is_none()
            {
                self.fail(
                    &name,
                    "an existing task of that name is not managed by Podium".into(),
                );
                continue;
            }
            match api.apply_task(manifest).await {
                Ok(_) => applied.push((id, task.cancel_epoch)),
                Err(error) => self.fail(&name, error.to_string()),
            }
        }

        for (id, epoch) in applied {
            match self.cancel_epochs.insert(id.clone(), epoch) {
                Some(previous) if epoch > previous => {
                    if let Err(error) = api.cancel_task(&id).await {
                        tracing::warn!(task = %id, %error, "cancel failed");
                    }
                }
                _ => {}
            }
        }
        self.cancel_epochs.retain(|id, _| in_set.contains(id));

        for task in all_tasks(api) {
            let owner = store_of(task.labels());
            let ours_orphan = owner == Some(store_id) && !in_set.contains(task.name());
            let foreign = purge_orphans && matches!(owner, Some(other) if other != store_id);
            if (ours_orphan || foreign)
                && let Err(error) = api.delete_task(task.name()).await
            {
                tracing::warn!(task = %task.name(), %error, "delete failed");
            }
        }

        Applied {
            store_id: store_id.to_owned(),
            revision,
            purged_orphans: purge_orphans,
        }
    }

    pub(crate) fn failures(&self) -> &BTreeMap<String, String> {
        &self.failures
    }

    fn fail(&mut self, name: &str, message: String) {
        tracing::warn!(task = name, error = %message, "desired task not applied");
        self.failures.insert(name.to_owned(), message);
    }
}

fn all_tasks(api: &SupervisorApi) -> Vec<Task> {
    let mut tasks = Vec::new();
    let mut query = TaskQuery::new().with_limit(1000);
    loop {
        let page = match api.query_tasks(&query) {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(%error, "task listing failed");
                return tasks;
            }
        };
        tasks.extend(page.items);
        match page.continuation {
            Some(continuation) => query = query.with_continuation(continuation),
            None => return tasks,
        }
    }
}

#[cfg(test)]
mod tests {
    use solti_model::TaskPhase;

    use super::*;
    use crate::convert::manifest_from_proto;
    use crate::managed_by_value;
    use crate::proto::agent::DesiredState;
    use crate::test_support::{
        desired, id, manifest, manifest_of_kind, names, supervisor, wait_for_phase,
    };

    fn state(tasks: Vec<crate::proto::agent::DesiredTask>, purge: bool) -> DesiredState {
        DesiredState {
            tasks,
            purge_orphans: purge,
        }
    }

    async fn seed(api: &SupervisorApi, store: Option<&str>, name: &str) {
        let manifest = manifest_from_proto(manifest(store, name, 60_000, false)).unwrap();
        api.apply_task(manifest).await.unwrap();
    }

    #[tokio::test]
    async fn creates_and_updates_labeled_tasks() {
        let api = supervisor().await;
        let mut reconciler = Reconciler::new();

        let applied = reconciler
            .apply(
                &api,
                "s1",
                1,
                state(vec![desired("s1", "a", 60_000, false, 0)], false),
            )
            .await;
        assert_eq!((applied.store_id.as_str(), applied.revision), ("s1", 1));
        assert!(!applied.purged_orphans);
        let task = api.get_task(&id("a")).expect("task a exists");
        assert_eq!(task.labels().get("solti.io/managed-by"), Some("podium.s1"));
        assert_eq!(task.metadata().generation(), 1);

        reconciler
            .apply(
                &api,
                "s1",
                2,
                state(vec![desired("s1", "a", 61_000, false, 0)], false),
            )
            .await;
        assert_eq!(api.get_task(&id("a")).unwrap().metadata().generation(), 2);
        assert!(reconciler.failures().is_empty());
    }

    #[tokio::test]
    async fn deletes_only_tasks_of_this_store() {
        let api = supervisor().await;
        seed(&api, Some("s1"), "a").await;
        seed(&api, None, "b").await;
        seed(&api, Some("s2"), "c").await;

        Reconciler::new()
            .apply(&api, "s1", 1, state(vec![], false))
            .await;

        assert_eq!(names(&api), ["b", "c"]);
    }

    #[tokio::test]
    async fn manifest_without_our_label_is_refused() {
        let api = supervisor().await;
        let mut reconciler = Reconciler::new();
        let foreign = crate::proto::agent::DesiredTask {
            manifest: Some(manifest(Some("s2"), "x", 60_000, false)),
            cancel_epoch: 0,
        };

        reconciler
            .apply(&api, "s1", 1, state(vec![foreign], false))
            .await;

        assert!(!reconciler.failures()["x"].is_empty());
        assert!(api.get_task(&id("x")).is_none());
    }

    #[tokio::test]
    async fn cancel_epoch_increase_cancels() {
        let api = supervisor().await;
        let mut reconciler = Reconciler::new();

        reconciler
            .apply(
                &api,
                "s1",
                1,
                state(
                    vec![
                        desired("s1", "a", 60_000, true, 0),
                        desired("s1", "n", 60_000, true, 5),
                    ],
                    false,
                ),
            )
            .await;
        wait_for_phase(&api, "a", TaskPhase::Running).await;
        wait_for_phase(&api, "n", TaskPhase::Running).await;

        reconciler
            .apply(
                &api,
                "s1",
                2,
                state(
                    vec![
                        desired("s1", "a", 60_000, true, 0),
                        desired("s1", "n", 60_000, true, 5),
                    ],
                    false,
                ),
            )
            .await;
        assert_eq!(*api.get_task(&id("a")).unwrap().phase(), TaskPhase::Running);
        assert_eq!(*api.get_task(&id("n")).unwrap().phase(), TaskPhase::Running);

        reconciler
            .apply(
                &api,
                "s1",
                3,
                state(
                    vec![
                        desired("s1", "a", 60_000, true, 1),
                        desired("s1", "n", 60_000, true, 5),
                    ],
                    false,
                ),
            )
            .await;
        wait_for_phase(&api, "a", TaskPhase::Canceled).await;
        assert_eq!(*api.get_task(&id("n")).unwrap().phase(), TaskPhase::Running);
    }

    #[tokio::test]
    async fn purge_deletes_orphans_only_on_command() {
        let api = supervisor().await;
        seed(&api, Some("s2"), "c").await;
        seed(&api, None, "b").await;
        let mut reconciler = Reconciler::new();

        reconciler.apply(&api, "s1", 1, state(vec![], false)).await;
        assert_eq!(names(&api), ["b", "c"]);

        let applied = reconciler.apply(&api, "s1", 2, state(vec![], true)).await;
        assert!(applied.purged_orphans);
        assert_eq!(names(&api), ["b"]);
    }

    #[tokio::test]
    async fn same_name_from_new_store_is_adopted() {
        let api = supervisor().await;
        seed(&api, Some("s2"), "a").await;
        let before = api.get_task(&id("a")).unwrap().metadata().generation();

        Reconciler::new()
            .apply(
                &api,
                "s1",
                1,
                state(vec![desired("s1", "a", 60_000, false, 0)], false),
            )
            .await;

        let task = api.get_task(&id("a")).unwrap();
        assert_eq!(
            task.labels().get("solti.io/managed-by"),
            Some(managed_by_value("s1").as_str())
        );
        assert_eq!(task.metadata().generation(), before);
    }

    #[tokio::test]
    async fn apply_error_does_not_stop_the_pass() {
        let api = supervisor().await;
        let mut reconciler = Reconciler::new();
        let bad = crate::proto::agent::DesiredTask {
            manifest: Some(manifest_of_kind(
                Some("s1"),
                "bad",
                60_000,
                false,
                "NoRunner",
            )),
            cancel_epoch: 0,
        };

        reconciler
            .apply(
                &api,
                "s1",
                1,
                state(vec![bad, desired("s1", "good", 60_000, false, 0)], false),
            )
            .await;

        assert!(api.get_task(&id("good")).is_some());
        assert!(!reconciler.failures()["bad"].is_empty());
    }

    async fn seed_with_label(api: &SupervisorApi, value: Option<&str>, name: &str) {
        let mut labels = solti_model::Labels::new();
        if let Some(value) = value {
            labels.insert(MANAGED_BY_LABEL, value);
        }
        let manifest = manifest_from_proto(manifest(None, name, 60_000, false))
            .unwrap()
            .with_labels(labels)
            .unwrap();
        api.apply_task(manifest).await.unwrap();
    }

    #[tokio::test]
    async fn purge_keeps_tasks_of_foreign_tooling() {
        let api = supervisor().await;
        seed_with_label(&api, Some("other-tool"), "t").await;

        Reconciler::new()
            .apply(&api, "s1", 1, state(vec![], true))
            .await;

        assert_eq!(names(&api), ["t"]);
    }

    #[tokio::test]
    async fn unmanaged_same_name_task_is_not_taken_over() {
        for value in [None, Some("other-tool")] {
            let api = supervisor().await;
            seed_with_label(&api, value, "a").await;
            let mut reconciler = Reconciler::new();

            reconciler
                .apply(
                    &api,
                    "s1",
                    1,
                    state(vec![desired("s1", "a", 99_000, false, 0)], false),
                )
                .await;

            assert!(!reconciler.failures()["a"].is_empty());
            let task = api.get_task(&id("a")).unwrap();
            assert_eq!(task.metadata().generation(), 1);
            assert_eq!(task.labels().get(MANAGED_BY_LABEL), value);
            assert_eq!(task.spec().timeout().as_millis(), 60_000);
        }
    }
}

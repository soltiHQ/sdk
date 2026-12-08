//! # Task Conversion
//!
//! Converts desired manifests from the control plane into domain values.
//! Converts observed task status into protobuf for Report.

use solti_model::{Annotations, TASK_API_VERSION, TASK_KIND, TaskManifest, TaskStatus};

use super::selector::convert_labels;
use super::spec::convert_task_spec;
#[cfg(test)]
use super::spec::spec_to_proto;
use crate::error::ControlError;
use crate::proto::task as proto_task;

/// Converts a desired manifest from the control plane into domain desired state.
///
/// ## Errors
///
/// Returns [`ControlError::InvalidManifest`] when the GVK, metadata or spec is invalid.
#[allow(dead_code, reason = "consumed by the sync loop in a later task")]
pub(crate) fn manifest_from_proto(
    manifest: proto_task::TaskManifest,
) -> Result<TaskManifest, ControlError> {
    if manifest.api_version != TASK_API_VERSION {
        return Err(ControlError::InvalidManifest(format!(
            "Task apiVersion must be `{TASK_API_VERSION}`",
        )));
    }
    if manifest.kind != TASK_KIND {
        return Err(ControlError::InvalidManifest(format!(
            "Task kind must be `{TASK_KIND}`",
        )));
    }
    let metadata = manifest
        .metadata
        .ok_or_else(|| ControlError::InvalidManifest("missing metadata".into()))?;
    let spec = manifest
        .spec
        .ok_or_else(|| ControlError::InvalidManifest("missing spec".into()))?;

    let mut annotations = Annotations::new();
    for (key, value) in metadata.annotations {
        annotations.insert(key, value);
    }
    let manifest = TaskManifest::new(metadata.name, convert_task_spec(spec)?)
        .and_then(|manifest| manifest.with_labels(convert_labels(metadata.labels)))
        .and_then(|manifest| manifest.with_annotations(annotations))
        .map_err(|error| ControlError::InvalidManifest(error.to_string()))?;
    manifest
        .validate()
        .map_err(|error| ControlError::InvalidManifest(error.to_string()))?;
    Ok(manifest)
}

/// Converts observed task status into protobuf for Report.
///
/// ## Errors
///
/// Returns [`ControlError::InvalidManifest`] when a phase, condition status or
/// timestamp has no v1 wire representation.
#[allow(dead_code, reason = "consumed by the sync loop in a later task")]
pub(crate) fn status_to_proto(status: &TaskStatus) -> Result<proto_task::TaskStatus, ControlError> {
    Ok(proto_task::TaskStatus {
        observed_generation: status.observed_generation(),
        phase: proto_task::TaskPhase::try_from(status.phase())? as i32,
        attempt: status.attempt(),
        error: status.error().map(str::to_owned),
        exit_code: status.exit_code(),
        conditions: status
            .conditions()
            .iter()
            .cloned()
            .map(proto_task::TaskCondition::try_from)
            .collect::<Result<_, _>>()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MANAGED_BY_LABEL, managed_by_value};
    use solti_model::{
        ConditionStatus, MAX_TASK_DIAGNOSTIC_BYTES, Task, TaskCondition, TaskConditionType,
        TaskPhase, TaskSpec, TaskWorkload, Workload,
    };
    use std::time::{Duration, UNIX_EPOCH};

    fn subprocess_workload() -> TaskWorkload {
        TaskWorkload::Routed(
            Workload::new(
                "tasks.example.io/v1",
                "Echo",
                serde_json::json!({ "command": "ls" }),
            )
            .unwrap(),
        )
    }

    fn running_task(id: &str) -> Task {
        let spec = TaskSpec::builder("slot", subprocess_workload(), 5_000_u64)
            .build()
            .unwrap();
        Task::new(id, spec).unwrap()
    }

    #[test]
    fn status_converts_attempts_error_and_condition() {
        let spec = TaskSpec::builder("my-slot", subprocess_workload(), 5_000_u64)
            .build()
            .unwrap();
        let mut task = Task::new("task-42", spec).unwrap();
        task.set_resource_version("1").unwrap();

        task.transition_starting(1, 1, "2").unwrap();
        task.transition_finished(1, 1, TaskPhase::Failed, Some("first".into()), None, "3")
            .unwrap();
        task.transition_starting(1, 2, "4").unwrap();
        task.transition_finished(1, 2, TaskPhase::Failed, Some("boom".into()), None, "5")
            .unwrap();
        task.transition_starting(1, 3, "6").unwrap();
        task.transition_finished(1, 3, TaskPhase::Failed, Some("boom".into()), None, "7")
            .unwrap();

        let status = status_to_proto(task.status()).expect("conversion must succeed");
        assert_eq!(status.phase, proto_task::TaskPhase::Failed as i32);
        assert_eq!(status.attempt, 3);
        assert_eq!(status.error, Some("boom".to_string()));
        assert_eq!(status.conditions.len(), 1);
        let condition = &status.conditions[0];
        assert_eq!(condition.r#type, "Reconciled");
        assert_eq!(condition.status, proto_task::ConditionStatus::True as i32);
        assert_eq!(condition.observed_generation, 1);
        assert_eq!(condition.reason, "RuntimeAccepted");
        assert!(!condition.message.is_empty());
        assert!(condition.last_transition_time > 0);
    }

    #[test]
    fn status_no_error() {
        let mut task = running_task("task-1");
        task.transition_starting(1, 1, "1").unwrap();
        task.transition_finished(1, 1, TaskPhase::Succeeded, None, Some(0), "2")
            .unwrap();

        let status = status_to_proto(task.status()).expect("conversion must succeed");
        assert_eq!(status.error, None);
        assert_eq!(status.exit_code, Some(0));
    }

    #[test]
    fn taskvisor_intake_pending_condition_converts_exactly() {
        let mut task = running_task("task-intake-pending");
        task.update_reconciliation_pending_diagnostic(
            "TaskvisorOwnershipAndControllerIntakePending",
            "waiting for Taskvisor ownership and controller intake capacity",
            "2",
        )
        .unwrap();

        let status = status_to_proto(task.status()).unwrap();
        let condition = &status.conditions[0];
        assert_eq!(
            condition.status,
            proto_task::ConditionStatus::Unknown as i32
        );
        assert_eq!(condition.observed_generation, 1);
        assert_eq!(
            condition.reason,
            "TaskvisorOwnershipAndControllerIntakePending"
        );
        assert_eq!(
            condition.message,
            "waiting for Taskvisor ownership and controller intake capacity"
        );
    }

    #[test]
    fn status_conversion_keeps_conditions_and_error() {
        let transition = UNIX_EPOCH + Duration::from_millis(1_700_000_000_000);
        let condition = |status, reason: &str, message: &str| {
            TaskCondition::new(
                TaskConditionType::reconciled(),
                status,
                2,
                transition,
                reason,
                message,
            )
            .unwrap()
        };

        let rejected = TaskStatus::from_parts(
            2,
            TaskPhase::Pending,
            0,
            None,
            None,
            vec![condition(
                ConditionStatus::False,
                "RuntimeRejected",
                "runner refused the workload",
            )],
        )
        .unwrap();
        let proto = status_to_proto(&rejected).unwrap();
        assert_eq!(proto.observed_generation, 2);
        assert_eq!(proto.phase, proto_task::TaskPhase::Pending as i32);
        assert_eq!(proto.conditions.len(), 1);
        let condition_proto = &proto.conditions[0];
        assert_eq!(condition_proto.r#type, "Reconciled");
        assert_eq!(
            condition_proto.status,
            proto_task::ConditionStatus::False as i32
        );
        assert_eq!(condition_proto.observed_generation, 2);
        assert_eq!(condition_proto.last_transition_time, 1_700_000_000_000);
        assert_eq!(condition_proto.reason, "RuntimeRejected");
        assert_eq!(condition_proto.message, "runner refused the workload");

        let error = "e".repeat(MAX_TASK_DIAGNOSTIC_BYTES);
        let failed = TaskStatus::from_parts(
            2,
            TaskPhase::Failed,
            4,
            Some(137),
            Some(error.clone()),
            vec![condition(
                ConditionStatus::True,
                "RuntimeAccepted",
                "runtime accepted the desired state",
            )],
        )
        .unwrap();
        let proto = status_to_proto(&failed).unwrap();
        assert_eq!(proto.phase, proto_task::TaskPhase::Failed as i32);
        assert_eq!(proto.attempt, 4);
        assert_eq!(proto.exit_code, Some(137));
        assert_eq!(proto.error.as_deref(), Some(error.as_str()));
        assert_eq!(proto.error.as_deref().map(str::len), Some(32 * 1024));
    }

    #[test]
    fn request_rejects_wrong_task_gvk() {
        let proto = proto_task::TaskManifest {
            api_version: "other.io/v1".into(),
            kind: TASK_KIND.into(),
            metadata: Some(proto_task::TaskManifestMeta {
                name: "task-1".into(),
                ..Default::default()
            }),
            spec: None,
        };

        let err = manifest_from_proto(proto).unwrap_err();
        assert!(matches!(err, ControlError::InvalidManifest(msg) if msg.contains("apiVersion")));
    }

    #[test]
    fn request_rejects_invalid_user_metadata() {
        let spec = TaskSpec::builder("slot", subprocess_workload(), 5_000_u64)
            .build()
            .unwrap();
        let mut labels = std::collections::HashMap::new();
        labels.insert("bad key".to_owned(), "value".to_owned());
        let proto = proto_task::TaskManifest {
            api_version: TASK_API_VERSION.into(),
            kind: TASK_KIND.into(),
            metadata: Some(proto_task::TaskManifestMeta {
                name: "task-1".into(),
                labels,
                ..Default::default()
            }),
            spec: Some(spec_to_proto(&spec).unwrap()),
        };

        let err = manifest_from_proto(proto).unwrap_err();
        assert!(matches!(err, ControlError::InvalidManifest(msg) if msg.contains("label key")));
    }

    #[test]
    fn request_manifest_converts_only_desired_state() {
        let spec = TaskSpec::builder("slot", subprocess_workload(), 5_000_u64)
            .build()
            .unwrap();
        let proto = proto_task::TaskManifest {
            api_version: TASK_API_VERSION.into(),
            kind: TASK_KIND.into(),
            metadata: Some(proto_task::TaskManifestMeta {
                name: "task-1".into(),
                labels: [("app.kubernetes.io/name".into(), "worker".into())]
                    .into_iter()
                    .collect(),
                annotations: [("example.io/note".into(), "desired".into())]
                    .into_iter()
                    .collect(),
            }),
            spec: Some(spec_to_proto(&spec).unwrap()),
        };

        let manifest = manifest_from_proto(proto).unwrap();

        assert_eq!(manifest.name(), "task-1");
        assert_eq!(
            manifest.metadata().labels().get("app.kubernetes.io/name"),
            Some("worker")
        );
        assert_eq!(
            manifest.metadata().annotations().get("example.io/note"),
            Some("desired")
        );
    }

    #[test]
    fn podium_shaped_manifest_converts() {
        let name = format!("podium-{}", "ab".repeat(32));
        let workload = proto_task::TaskWorkload {
            api_version: "tasks.example.io/v1".into(),
            kind: "Echo".into(),
            spec: Some(proto_task::task_workload::Spec::Extension(
                proto_task::ExtensionTask {
                    spec: Some(proto_task::RawExtension {
                        raw: serde_json::to_vec(&serde_json::json!({ "command": "echo hi" }))
                            .unwrap(),
                    }),
                },
            )),
        };
        let proto = proto_task::TaskManifest {
            api_version: TASK_API_VERSION.into(),
            kind: TASK_KIND.into(),
            metadata: Some(proto_task::TaskManifestMeta {
                name: name.clone(),
                labels: [(MANAGED_BY_LABEL.into(), managed_by_value("store-1"))]
                    .into_iter()
                    .collect(),
                annotations: [("podium.solti.io/spec-id".into(), "spec-7".into())]
                    .into_iter()
                    .collect(),
            }),
            spec: Some(proto_task::TaskSpec {
                slot: "echo-slot".into(),
                workload: Some(workload),
                timeout_ms: 30_000,
                restart: proto_task::RestartPolicy::OnFailure as i32,
                restart_interval_ms: None,
                backoff: Some(proto_task::BackoffPolicy {
                    jitter: proto_task::JitterPolicy::Full as i32,
                    first_ms: 100,
                    max_ms: 10_000,
                    factor: 2.0,
                }),
                admission: proto_task::AdmissionPolicy::Replace as i32,
                max_retries: None,
                runner_selector: Some(proto_task::LabelSelector {
                    match_labels: [("zone".into(), "eu".into())].into_iter().collect(),
                    match_expressions: Vec::new(),
                }),
            }),
        };

        let manifest = manifest_from_proto(proto).unwrap();

        assert_eq!(manifest.name().as_str(), name);
        assert_eq!(
            manifest.metadata().labels().get(MANAGED_BY_LABEL),
            Some("podium.store-1")
        );
        assert_eq!(
            manifest
                .metadata()
                .annotations()
                .get("podium.solti.io/spec-id"),
            Some("spec-7")
        );
        let spec = manifest.spec();
        assert_eq!(spec.slot().to_string(), "echo-slot");
        assert_eq!(spec.timeout().as_millis(), 30_000);
        let TaskWorkload::Routed(workload) = spec.workload() else {
            panic!("expected an extension workload");
        };
        assert_eq!(workload.api_version(), "tasks.example.io/v1");
        assert_eq!(workload.kind(), "Echo");
        assert_eq!(
            workload.body(),
            &serde_json::json!({ "command": "echo hi" })
        );
        let selector = spec.runner_selector().expect("selector must survive");
        assert_eq!(
            selector.match_labels.get("zone").map(|v| v.to_string()),
            Some("eu".to_string())
        );
        assert!(selector.match_expressions.is_empty());
    }
}

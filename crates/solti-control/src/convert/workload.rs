//! # Workload Conversion
//!
//! Every workload travels as its JSON body in `TaskWorkload.extension.spec.raw`.
//! Embedded workloads have no public protobuf representation.

use solti_model::{TaskWorkload, Workload};

use crate::error::ControlError;
use crate::proto::task as proto_task;

/// Also what an old client gets for a typed workload: its field is unknown here, so the
/// workload arrives without a body.
const MISSING_BODY: &str = concat!(
    "missing workload body: set TaskWorkload.extension.spec.raw (the typed subprocess, ",
    "wasm and container fields were removed in Task API contract 0.2)"
);

#[cfg(test)]
pub(super) fn workload_to_proto(
    workload: &TaskWorkload,
) -> Result<proto_task::TaskWorkload, ControlError> {
    let routed = match workload {
        TaskWorkload::Routed(routed) => routed,
        TaskWorkload::Embedded(_) => {
            return Err(ControlError::InvalidManifest(
                "Embedded workload has no wire representation".into(),
            ));
        }
        _ => {
            return Err(ControlError::InvalidManifest(
                "workload kind has no public wire representation".into(),
            ));
        }
    };
    let raw = serde_json::to_vec(routed.body()).map_err(|error| {
        ControlError::InvalidManifest(format!("failed to encode workload body: {error}"))
    })?;
    Ok(proto_task::TaskWorkload {
        api_version: routed.api_version().to_owned(),
        kind: routed.kind().to_owned(),
        spec: Some(proto_task::task_workload::Spec::Extension(
            proto_task::ExtensionTask {
                spec: Some(proto_task::RawExtension { raw }),
            },
        )),
    })
}

pub(super) fn convert_task_workload(
    workload: proto_task::TaskWorkload,
) -> Result<TaskWorkload, ControlError> {
    let api_version = workload.api_version;
    let kind = workload.kind;

    let extension = match workload.spec {
        Some(proto_task::task_workload::Spec::Extension(extension)) => extension,
        None => return Err(ControlError::InvalidManifest(MISSING_BODY.into())),
    };
    let raw = extension
        .spec
        .ok_or_else(|| ControlError::InvalidManifest(MISSING_BODY.into()))?
        .raw;
    let body = serde_json::from_slice(&raw).map_err(|error| {
        ControlError::InvalidManifest(format!(
            "workload body in extension.spec.raw is not valid UTF-8 JSON: {error}"
        ))
    })?;
    Workload::new(api_version, kind, body)
        .map(TaskWorkload::Routed)
        .map_err(|error| ControlError::InvalidManifest(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use solti_model::EmbeddedSpec;

    #[test]
    fn embedded_workload_has_no_wire_representation() {
        let workload = TaskWorkload::Embedded(EmbeddedSpec::new("test-v1").unwrap());
        let error = workload_to_proto(&workload).unwrap_err();
        assert!(
            matches!(error, ControlError::InvalidManifest(message) if message.contains("Embedded"))
        );
    }
}

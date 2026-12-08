//! # Policy Conversion
//!
//! Converts restart, backoff, jitter, and admission policies.

use solti_model::{AdmissionPolicy, BackoffPolicy, JitterPolicy, RestartPolicy};

use crate::error::ControlError;
use crate::proto::task as proto_task;

#[cfg(test)]
pub(super) fn restart_to_proto(
    policy: RestartPolicy,
) -> Result<(proto_task::RestartPolicy, Option<u64>), ControlError> {
    Ok(match policy {
        RestartPolicy::Never => (proto_task::RestartPolicy::Never, None),
        RestartPolicy::OnFailure => (proto_task::RestartPolicy::OnFailure, None),
        RestartPolicy::Always { interval_ms } => (proto_task::RestartPolicy::Always, interval_ms),
        _ => {
            return Err(ControlError::InvalidManifest(
                "unsupported restart policy".into(),
            ));
        }
    })
}

#[cfg(test)]
pub(super) fn backoff_to_proto(
    backoff: &BackoffPolicy,
) -> Result<proto_task::BackoffPolicy, ControlError> {
    let jitter = match backoff.jitter {
        JitterPolicy::None => proto_task::JitterPolicy::None,
        JitterPolicy::Full => proto_task::JitterPolicy::Full,
        JitterPolicy::Equal => proto_task::JitterPolicy::Equal,
        JitterPolicy::Decorrelated => proto_task::JitterPolicy::Decorrelated,
        _ => {
            return Err(ControlError::InvalidManifest(
                "unsupported jitter policy".into(),
            ));
        }
    };
    Ok(proto_task::BackoffPolicy {
        jitter: jitter as i32,
        first_ms: backoff.first_ms,
        max_ms: backoff.max_ms,
        factor: backoff.factor,
    })
}

#[cfg(test)]
pub(super) fn admission_to_proto(
    policy: AdmissionPolicy,
) -> Result<proto_task::AdmissionPolicy, ControlError> {
    Ok(match policy {
        AdmissionPolicy::DropIfRunning => proto_task::AdmissionPolicy::DropIfRunning,
        AdmissionPolicy::Replace => proto_task::AdmissionPolicy::Replace,
        AdmissionPolicy::Queue => proto_task::AdmissionPolicy::Queue,
        _ => {
            return Err(ControlError::InvalidManifest(
                "unsupported admission policy".into(),
            ));
        }
    })
}

pub(super) fn convert_restart_policy(
    strategy: proto_task::RestartPolicy,
    interval_ms: Option<u64>,
) -> Result<RestartPolicy, ControlError> {
    match strategy {
        proto_task::RestartPolicy::Never => Ok(RestartPolicy::Never),
        proto_task::RestartPolicy::OnFailure => Ok(RestartPolicy::OnFailure),
        proto_task::RestartPolicy::Always => Ok(RestartPolicy::Always { interval_ms }),
        proto_task::RestartPolicy::Unspecified => Err(ControlError::InvalidManifest(
            "restart strategy not specified".into(),
        )),
    }
}

pub(super) fn convert_backoff_policy(
    backoff: proto_task::BackoffPolicy,
) -> Result<BackoffPolicy, ControlError> {
    let jitter = proto_task::JitterPolicy::try_from(backoff.jitter)
        .map_err(|_| ControlError::InvalidManifest("invalid jitter strategy".into()))?;
    let jitter = match jitter {
        proto_task::JitterPolicy::Decorrelated => JitterPolicy::Decorrelated,
        proto_task::JitterPolicy::Equal => JitterPolicy::Equal,
        proto_task::JitterPolicy::None => JitterPolicy::None,
        proto_task::JitterPolicy::Full => JitterPolicy::Full,
        proto_task::JitterPolicy::Unspecified => {
            return Err(ControlError::InvalidManifest(
                "jitter strategy not specified".into(),
            ));
        }
    };
    Ok(BackoffPolicy {
        jitter,
        first_ms: backoff.first_ms,
        max_ms: backoff.max_ms,
        factor: backoff.factor,
    })
}

pub(super) fn convert_admission_policy(
    strategy: proto_task::AdmissionPolicy,
) -> Result<AdmissionPolicy, ControlError> {
    match strategy {
        proto_task::AdmissionPolicy::DropIfRunning => Ok(AdmissionPolicy::DropIfRunning),
        proto_task::AdmissionPolicy::Replace => Ok(AdmissionPolicy::Replace),
        proto_task::AdmissionPolicy::Queue => Ok(AdmissionPolicy::Queue),
        proto_task::AdmissionPolicy::Unspecified => Err(ControlError::InvalidManifest(
            "admission strategy not specified".into(),
        )),
    }
}

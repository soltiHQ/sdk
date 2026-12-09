//! # Phase Conversion
//!
//! Converts task phases into protobuf.
//! Unknown domain variants have no v1 wire representation.

use solti_model::TaskPhase;

use crate::error::ControlError;
use crate::proto::task as proto_task;

impl TryFrom<TaskPhase> for proto_task::TaskPhase {
    type Error = ControlError;

    fn try_from(phase: TaskPhase) -> Result<Self, Self::Error> {
        Ok(match phase {
            TaskPhase::Succeeded => Self::Succeeded,
            TaskPhase::Exhausted => Self::Exhausted,
            TaskPhase::Canceled => Self::Canceled,
            TaskPhase::Pending => Self::Pending,
            TaskPhase::Running => Self::Running,
            TaskPhase::Timeout => Self::Timeout,
            TaskPhase::Failed => Self::Failed,
            _ => {
                return Err(ControlError::InvalidManifest(
                    "unsupported task phase".into(),
                ));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_phase_maps_all_known_variants() {
        let cases = [
            (TaskPhase::Pending, proto_task::TaskPhase::Pending),
            (TaskPhase::Running, proto_task::TaskPhase::Running),
            (TaskPhase::Succeeded, proto_task::TaskPhase::Succeeded),
            (TaskPhase::Failed, proto_task::TaskPhase::Failed),
            (TaskPhase::Timeout, proto_task::TaskPhase::Timeout),
            (TaskPhase::Canceled, proto_task::TaskPhase::Canceled),
            (TaskPhase::Exhausted, proto_task::TaskPhase::Exhausted),
        ];

        for (domain, expected_proto) in cases {
            let proto = proto_task::TaskPhase::try_from(domain).unwrap();
            assert_eq!(proto, expected_proto, "mismatch for {:?}", domain);
        }
    }
}

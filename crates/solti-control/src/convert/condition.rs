//! # Condition Conversion
//!
//! Converts domain task conditions into protobuf response values.

use solti_model::{ConditionStatus, TaskCondition};

use super::time::system_time_to_ms;
use crate::error::ControlError;
use crate::proto::task as proto_task;

impl TryFrom<ConditionStatus> for proto_task::ConditionStatus {
    type Error = ControlError;

    fn try_from(status: ConditionStatus) -> Result<Self, Self::Error> {
        Ok(match status {
            ConditionStatus::Unknown => Self::Unknown,
            ConditionStatus::True => Self::True,
            ConditionStatus::False => Self::False,
            _ => {
                return Err(ControlError::InvalidManifest(
                    "unsupported condition status".into(),
                ));
            }
        })
    }
}

impl TryFrom<TaskCondition> for proto_task::TaskCondition {
    type Error = ControlError;

    fn try_from(condition: TaskCondition) -> Result<Self, Self::Error> {
        let (condition_type, status, observed_generation, transition_time, reason, message) =
            condition.into_parts();
        Ok(Self {
            r#type: condition_type.to_string(),
            status: proto_task::ConditionStatus::try_from(status)? as i32,
            observed_generation,
            last_transition_time: system_time_to_ms(transition_time)?,
            reason,
            message,
        })
    }
}

//! # Selector Conversion
//!
//! Converts task labels and runner selectors in both directions.

use std::collections::HashMap;

use solti_model::{LabelSelector, Labels, SelectorOperator, SelectorRequirement};

use crate::error::ControlError;
use crate::proto::task as proto_task;

#[cfg(test)]
pub(super) fn selector_to_proto(
    selector: &LabelSelector,
) -> Result<proto_task::LabelSelector, ControlError> {
    Ok(proto_task::LabelSelector {
        match_labels: selector
            .match_labels
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        match_expressions: selector
            .match_expressions
            .iter()
            .map(|requirement| {
                Ok(proto_task::SelectorRequirement {
                    key: requirement.key.clone(),
                    operator: operator_to_proto(requirement.operator)? as i32,
                    values: requirement.values.clone(),
                })
            })
            .collect::<Result<_, ControlError>>()?,
    })
}

pub(super) fn convert_label_selector(
    selector: proto_task::LabelSelector,
) -> Result<LabelSelector, ControlError> {
    let match_expressions = selector
        .match_expressions
        .into_iter()
        .map(|requirement| {
            let operator = match proto_task::SelectorOperator::try_from(requirement.operator) {
                Ok(proto_task::SelectorOperator::In) => SelectorOperator::In,
                Ok(proto_task::SelectorOperator::NotIn) => SelectorOperator::NotIn,
                Ok(proto_task::SelectorOperator::Exists) => SelectorOperator::Exists,
                Ok(proto_task::SelectorOperator::DoesNotExist) => SelectorOperator::DoesNotExist,
                _ => {
                    return Err(ControlError::InvalidManifest(format!(
                        "invalid selector operator for key '{}'",
                        requirement.key
                    )));
                }
            };
            Ok(SelectorRequirement {
                key: requirement.key,
                operator,
                values: requirement.values,
            })
        })
        .collect::<Result<Vec<_>, ControlError>>()?;

    let selector = LabelSelector {
        match_labels: convert_labels(selector.match_labels),
        match_expressions,
    };
    selector
        .validate()
        .map_err(|error| ControlError::InvalidManifest(error.to_string()))?;
    Ok(selector)
}

pub(super) fn convert_labels(values: HashMap<String, String>) -> Labels {
    let mut labels = Labels::new();
    for (key, value) in values {
        labels.insert(key, value);
    }
    labels
}

#[cfg(test)]
fn operator_to_proto(
    operator: SelectorOperator,
) -> Result<proto_task::SelectorOperator, ControlError> {
    Ok(match operator {
        SelectorOperator::In => proto_task::SelectorOperator::In,
        SelectorOperator::NotIn => proto_task::SelectorOperator::NotIn,
        SelectorOperator::Exists => proto_task::SelectorOperator::Exists,
        SelectorOperator::DoesNotExist => proto_task::SelectorOperator::DoesNotExist,
        _ => {
            return Err(ControlError::InvalidManifest(
                "unsupported selector operator".into(),
            ));
        }
    })
}

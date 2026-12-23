use crate::AgentError;
use jsonschema::{Retrieve, Uri, Validator};
use schemars::JsonSchema;
use serde_json::Value;

// Never fetch external schema references, even if Cargo features are unified
// with a downstream application that enables file/HTTP support.
struct LocalOnly;
impl Retrieve for LocalOnly {
    fn retrieve(&self, _: &Uri<String>) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("external schema references are disabled".into())
    }
}

pub(super) struct Schema {
    pub(super) document: Value,
    validator: Validator,
}

impl Schema {
    pub(super) fn generate<I: JsonSchema>() -> Result<Self, AgentError> {
        let document = schemars::schema_for!(I).to_value();
        let validator = jsonschema::options()
            .with_retriever(LocalOnly)
            .build(&document)
            .map_err(|_| AgentError::InvalidSchema)?;
        Ok(Self {
            document,
            validator,
        })
    }

    pub(super) fn accepts(&self, input: &Value) -> bool {
        self.validator.is_valid(input)
    }
}

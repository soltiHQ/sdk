use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use thiserror::Error;

/// Invalid identity, version, revision or local input serialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ModelError {
    /// Names must fit within 256 bytes, with no controls or whitespace.
    #[error("invalid identifier")]
    InvalidName,
    /// Contract version must be positive.
    #[error("invalid contract version")]
    InvalidVersion,
    /// Resource revision must be positive.
    #[error("invalid resource revision")]
    InvalidRevision,
    /// Could not serialize a typed input as JSON.
    #[error("invalid JSON input")]
    Encoding,
    /// The stored output did not match the requested Rust type.
    #[error("incompatible output type")]
    Decoding,
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

macro_rules! name {
    ($name:ident,$doc:literal) => {
        #[doc=$doc]
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl $name {
            /// Validate a name and preserve its exact spelling.
            ///
            /// # Errors
            /// Rejects empty strings, more than 256 bytes, whitespace or controls.
            pub fn new(name: impl Into<String>) -> Result<Self, ModelError> {
                let name = name.into();
                if valid_name(&name) {
                    Ok(Self(name))
                } else {
                    Err(ModelError::InvalidName)
                }
            }

            /// Borrow the original case-sensitive name.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Consume this name and return the owned string.
            pub fn into_inner(self) -> String {
                self.0
            }
        }
        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl FromStr for $name {
            type Err = ModelError;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }
        impl TryFrom<String> for $name {
            type Error = ModelError;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
        impl TryFrom<&str> for $name {
            type Error = ModelError;
            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
        impl TryFrom<&String> for $name {
            type Error = ModelError;
            fn try_from(value: &String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
        impl From<&$name> for $name {
            fn from(value: &$name) -> Self {
                value.clone()
            }
        }
    };
}
name!(AgentId, "Stable agent identity across sessions.");
name!(CommandId, "Deduplication key of one command.");
name!(ResourceId, "Stable identity of one managed resource.");
name!(Operation, "Case-sensitive capability name.");

macro_rules! counter {
    ($name:ident,$repr:ty,$wire:literal,$error:ident,$doc:literal) => {
        #[doc=$doc]
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(try_from=$wire)]
        pub struct $name($repr);

        impl $name {
            /// Validate the wire value.
            ///
            /// # Errors
            /// Zero is reserved.
            pub fn new(value: $repr) -> Result<Self, ModelError> {
                if value == 0 {
                    Err(ModelError::$error)
                } else {
                    Ok(Self(value))
                }
            }

            /// Read the positive wire value.
            pub fn get(self) -> $repr {
                self.0
            }
        }
        impl TryFrom<$repr> for $name {
            type Error = ModelError;
            fn try_from(value: $repr) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}
counter!(
    Version,
    u32,
    "u32",
    InvalidVersion,
    "Version of a registered operation contract."
);
counter!(
    Revision,
    u64,
    "u64",
    InvalidRevision,
    "Monotone revision scoped to one resource."
);

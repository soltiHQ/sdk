//! # Control errors
//!
//! [`ControlError`] describes configuration, transport, and protocol failures.

use thiserror::Error;

/// Error from configuration or the control-plane client.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ControlError {
    /// Configuration is incomplete or cannot be used.
    #[error("invalid config: {0}")]
    InvalidConfig(String),

    /// A task manifest received from the control plane is invalid.
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),

    /// The gRPC channel could not connect.
    #[error("failed to connect to control plane: {0}")]
    Transport(#[from] tonic::transport::Error),

    /// The control plane returned a non-OK gRPC status.
    #[error("grpc call failed: {0}")]
    Status(Box<tonic::Status>),

    /// The local supervisor failed.
    #[error("core error: {0}")]
    Core(#[from] solti_core::CoreError),

    /// The client was stopped.
    #[error("control client stopped")]
    Stopped,
}

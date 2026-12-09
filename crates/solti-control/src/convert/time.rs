//! # Timestamp Conversion
//!
//! Protobuf v1 represents timestamps as Unix milliseconds.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::ControlError;

/// Converts a system timestamp into Unix milliseconds.
///
/// ## Errors
///
/// Returns [`ControlError::InvalidManifest`] when a timestamp is before
/// the Unix epoch or outside the protobuf `int64` range.
pub(super) fn system_time_to_ms(t: SystemTime) -> Result<i64, ControlError> {
    let duration = t
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ControlError::InvalidManifest("timestamp is before the Unix epoch".into()))?;
    i64::try_from(duration.as_millis()).map_err(|_| {
        ControlError::InvalidManifest("timestamp is outside the protobuf range".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn converts_supported_timestamp() {
        assert_eq!(
            system_time_to_ms(UNIX_EPOCH + Duration::from_millis(42)).unwrap(),
            42
        );
    }

    #[test]
    fn rejects_unsupported_timestamps() {
        for (timestamp, expected_message) in [
            (
                UNIX_EPOCH - Duration::from_millis(1),
                "before the Unix epoch",
            ),
            (
                UNIX_EPOCH + Duration::from_millis(i64::MAX as u64 + 1),
                "outside the protobuf range",
            ),
        ] {
            let error = system_time_to_ms(timestamp).unwrap_err();
            assert!(
                matches!(error, ControlError::InvalidManifest(message) if message.contains(expected_message))
            );
        }
    }
}

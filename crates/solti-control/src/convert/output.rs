//! # Output Conversion
//!
//! Converts live domain output into `solti.agent.v1.LogRecord`.

use solti_model::{OutputChunk, OutputEvent, StreamKind, TaskId, Uid};

use super::time::system_time_to_ms;

use crate::error::ControlError;
use crate::proto::agent as proto_agent;
use crate::proto::task as proto_task;

/// Converts one captured output event into an UploadLogs record.
///
/// ## Errors
///
/// Returns [`ControlError::InvalidManifest`] for an unsupported event or timestamp.
#[allow(dead_code, reason = "consumed by the sync loop in a later task")]
pub(crate) fn output_to_record(
    task: &TaskId,
    uid: &Uid,
    event: OutputEvent,
) -> Result<proto_agent::LogRecord, ControlError> {
    use proto_agent::log_record::Kind;

    let kind = match event {
        OutputEvent::Chunk(c) => Kind::Chunk(output_chunk_to_proto(c)?),
        OutputEvent::RunStarted {
            generation,
            attempt,
            started_at,
        } => Kind::RunStarted(proto_task::RunStarted {
            generation,
            attempt,
            started_at: system_time_to_ms(started_at)?,
        }),
        OutputEvent::RunFinished {
            generation,
            attempt,
            exit_code,
            finished_at,
        } => Kind::RunFinished(proto_task::RunFinished {
            generation,
            attempt,
            exit_code,
            finished_at: system_time_to_ms(finished_at)?,
        }),
        OutputEvent::Lagged {
            skipped,
            skipped_bytes,
        } => Kind::Lagged(proto_task::Lagged {
            skipped,
            skipped_bytes,
        }),
        _ => {
            return Err(ControlError::InvalidManifest(
                "unsupported output event".into(),
            ));
        }
    };

    Ok(proto_agent::LogRecord {
        task_name: task.as_str().to_owned(),
        task_uid: uid.as_str().to_owned(),
        kind: Some(kind),
    })
}

fn output_chunk_to_proto(c: OutputChunk) -> Result<proto_task::OutputChunk, ControlError> {
    Ok(proto_task::OutputChunk {
        generation: c.generation,
        stream: stream_kind_to_proto(c.stream) as i32,
        ts: system_time_to_ms(c.ts)?,
        attempt: c.attempt,
        line: c.line,
        seq: c.seq,
        truncated: c.truncated,
    })
}

fn stream_kind_to_proto(k: StreamKind) -> proto_task::OutputStreamKind {
    match k {
        StreamKind::Stdout => proto_task::OutputStreamKind::Stdout,
        StreamKind::Stderr => proto_task::OutputStreamKind::Stderr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::{Duration, UNIX_EPOCH};

    use prost::bytes::Bytes;
    use proto_agent::log_record::Kind;

    fn convert(event: OutputEvent) -> proto_agent::LogRecord {
        let task = TaskId::new("echo-task").unwrap();
        let uid = Uid::new("echo-task-uid").unwrap();
        let record = output_to_record(&task, &uid, event).unwrap();
        assert_eq!(record.task_name, "echo-task");
        assert_eq!(record.task_uid, "echo-task-uid");
        record
    }

    #[test]
    fn chunk_maps_all_fields() {
        let line = Bytes::from_static(&[b'e', b'r', b'r', 0xff, 0xfe]);
        let line_ptr = line.as_ptr();
        let ev = OutputEvent::Chunk(OutputChunk {
            generation: 2,
            attempt: 7,
            stream: StreamKind::Stderr,
            seq: 42,
            ts: UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
            line,
            truncated: true,
        });

        let chunk = match convert(ev).kind.expect("kind must be set") {
            Kind::Chunk(c) => c,
            other => panic!("expected Chunk, got {other:?}"),
        };
        assert_eq!(chunk.attempt, 7);
        assert_eq!(chunk.generation, 2);
        assert_eq!(chunk.stream, proto_task::OutputStreamKind::Stderr as i32);
        assert_eq!(chunk.seq, 42);
        assert_eq!(chunk.ts, 1_700_000_000_000);
        assert_eq!(&chunk.line[..], &[b'e', b'r', b'r', 0xff, 0xfe]);
        assert!(chunk.truncated);
        assert_eq!(
            chunk.line.as_ptr(),
            line_ptr,
            "line bytes must be forwarded zero-copy"
        );
    }

    #[test]
    fn lifecycle_events_map_all_fields() {
        match convert(OutputEvent::RunStarted {
            generation: 4,
            attempt: 3,
            started_at: UNIX_EPOCH + Duration::from_millis(1234),
        })
        .kind
        .unwrap()
        {
            Kind::RunStarted(r) => {
                assert_eq!(r.attempt, 3);
                assert_eq!(r.generation, 4);
                assert_eq!(r.started_at, 1234);
            }
            other => panic!("expected RunStarted, got {other:?}"),
        }

        match convert(OutputEvent::RunFinished {
            generation: 5,
            attempt: 2,
            exit_code: Some(0),
            finished_at: UNIX_EPOCH + Duration::from_millis(2222),
        })
        .kind
        .unwrap()
        {
            Kind::RunFinished(r) => {
                assert_eq!(r.attempt, 2);
                assert_eq!(r.generation, 5);
                assert_eq!(r.exit_code, Some(0));
                assert_eq!(r.finished_at, 2222);
            }
            other => panic!("expected RunFinished, got {other:?}"),
        }
    }

    #[test]
    fn lagged_maps_to_lagged_record() {
        match convert(OutputEvent::Lagged {
            skipped: 3,
            skipped_bytes: 10,
        })
        .kind
        .unwrap()
        {
            Kind::Lagged(l) => {
                assert_eq!(l.skipped, 3);
                assert_eq!(l.skipped_bytes, 10);
            }
            other => panic!("expected Lagged, got {other:?}"),
        }
    }
}

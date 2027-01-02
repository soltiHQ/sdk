use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{AgentError, Limits, Phase, Request, Status};

/// A backend-specific error, preserved as the source of [`AgentError::Storage`].
pub type StoreError = Box<dyn std::error::Error + Send + Sync>;

/// Single-writer checkpoint interface. Implement [`Store::save_changes`] only
/// if the backend can replace individual records atomically.
///
/// Operations are serialized. Save atomically and durably before returning
/// success. Reject corruption on read. Ensure exclusive ownership across
/// processes if the backend is shared. A storage failure closes admission.
/// An unwinding panic from a backend operation is reported as a storage failure;
/// the agent drains execution without flushing unconfirmed mutations.
/// Slow saves delay receipts, status queries and cancellations.
///
/// The agent drops the pending future on [timeout](crate::AgentBuilder::storage_timeout).
/// Yield to Tokio and set backend I/O deadlines. If work can outlive its future,
/// keep exclusive ownership until it finishes, including after a timeout.
///
/// Checkpoints can contain arbitrary application inputs and outputs. Protect
/// access to storage and apply an appropriate size limit before decoding.
pub trait Store: Send + Sync + 'static {
    /// Retrieves the last saved checkpoint, or `None` for a fresh store.
    ///
    /// # Errors
    ///
    /// Return an error for I/O, decoding or integrity failures.
    fn load(&self) -> impl Future<Output = Result<Option<Checkpoint>, StoreError>> + Send;

    /// Atomically replaces the previous snapshot.
    ///
    /// # Errors
    ///
    /// Return an error if persistence cannot be confirmed.
    fn save(&self, state: &Checkpoint) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// Commit the next snapshot. The default calls [`Self::save`].
    ///
    /// An incremental backend must atomically replace the index and the
    /// updated records, and delete the evicted command, if present. Changes
    /// are relative to the last successful load or save by this controller.
    /// A wrapper can forward this method to preserve incremental writes.
    ///
    /// # Errors
    /// Return an error if persistence cannot be confirmed.
    fn save_changes(
        &self,
        state: &Checkpoint,
        _changes: Changes<'_>,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.save(state)
    }
}

/// Volatile default. State only lives inside the active controller.
#[derive(Debug, Default)]
pub struct Memory;

impl Store for Memory {
    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        Ok(None)
    }
    async fn save(&self, _: &Checkpoint) -> Result<(), StoreError> {
        Ok(())
    }
}

/// IDs touched since the last commit. An updated ID may have the same value.
#[derive(Debug, Clone, Copy)]
pub struct Changes<'a> {
    pub(super) id: &'a str,
    pub(super) observed: &'a BTreeSet<String>,
    pub(super) evicted: Option<&'a str>,
}

impl Changes<'_> {
    /// IDs to insert or replace from [`Checkpoint::records`], including
    /// resource observations made since the previous save.
    pub fn updated(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.id).chain(
            self.observed
                .iter()
                .map(String::as_str)
                .filter(|id| *id != self.id),
        )
    }

    /// The completed command to delete. Removed resources remain records.
    pub fn evicted(&self) -> Option<&str> {
        self.evicted
    }
}

/// Opaque schema and command completion order, stored alongside the records.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointIndex<'a> {
    schema: u32,
    completed: Cow<'a, VecDeque<String>>,
}

impl CheckpointIndex<'_> {
    /// Restore the index with the full set of records from the same commit.
    /// The agent validates the resulting checkpoint before execution.
    pub fn with_records(self, records: BTreeMap<String, Record>) -> Checkpoint {
        Checkpoint(Arc::new(State {
            schema: self.schema,
            records,
            completed: self.completed.into_owned(),
        }))
    }
}

/// One opaque serializable record. It may contain sensitive inputs and outputs.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub(super) request: Request,
    pub(super) status: Status,
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckpointRecord").finish_non_exhaustive()
    }
}

/// Versioned snapshot for a [Store]. Persist atomically as a unit or by record.
/// Contains desired inputs, command receipts, deduplication order and tombstones.
/// Active execution handles are process-local and excluded.
/// Clones share the snapshot. Keeping a clone across a later mutation
/// makes the agent copy the state to preserve the earlier snapshot.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Checkpoint(pub(super) Arc<State>);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename = "Checkpoint")]
pub(super) struct State {
    schema: u32,
    pub(super) records: BTreeMap<String, Record>,
    pub(super) completed: VecDeque<String>,
}

impl fmt::Debug for Checkpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Checkpoint")
            .field("schema", &self.0.schema)
            .field("records", &self.0.records.len())
            .field("completed", &self.0.completed.len())
            .finish()
    }
}

impl Checkpoint {
    /// Schema and completion order matching [`Self::records`].
    pub fn index(&self) -> CheckpointIndex<'_> {
        CheckpointIndex {
            schema: self.0.schema,
            completed: Cow::Borrowed(&self.0.completed),
        }
    }

    /// Stored records, keyed by command or resource ID.
    pub fn records(&self) -> &BTreeMap<String, Record> {
        &self.0.records
    }

    pub(super) fn empty() -> Self {
        Self(Arc::new(State {
            schema: 1,
            records: BTreeMap::new(),
            completed: VecDeque::new(),
        }))
    }

    pub(super) fn make_mut(&mut self) -> &mut State {
        Arc::make_mut(&mut self.0)
    }
}

impl State {
    /// Validate all records before running any application code.
    pub(super) fn restore(&mut self, limits: &Limits) -> Result<usize, AgentError> {
        let invalid = AgentError::InvalidCheckpoint;
        let mut completed: BTreeSet<_> = self.completed.iter().cloned().collect();
        if self.schema != 1 || completed.len() != self.completed.len() {
            return Err(invalid);
        }

        let mut commands = 0;
        for (id, record) in &mut self.records {
            let status = &mut record.status;
            if record.request.id() != id
                || status.id != *id
                || crate::payload::validate(&record.request, limits.payload).is_err()
                || status.output.is_some()
                    != matches!(status.phase, Phase::Succeeded | Phase::Ready)
                || status.failure.is_some() != (status.phase == Phase::Failed)
                || (status.application_code.is_some()
                    && status.failure != Some(crate::Failure::Application))
                || status
                    .output
                    .as_ref()
                    .is_some_and(|output| !crate::payload::fits(output, limits.payload))
            {
                return Err(invalid);
            }
            match &record.request {
                Request::Run { .. } if status.revision.is_none() => {
                    commands += 1;
                    match status.phase {
                        Phase::Running | Phase::Stopping => {
                            status.phase = Phase::Interrupted;
                            self.completed.push_back(id.clone());
                        }
                        Phase::Succeeded
                        | Phase::Cancelled
                        | Phase::Failed
                        | Phase::Interrupted
                            if completed.remove(id) => {}
                        _ => return Err(invalid),
                    }
                }
                // Only the controller knows which saved targets can resume.
                Request::Apply { revision, .. }
                    if status.revision == Some(*revision)
                        && matches!(
                            status.phase,
                            Phase::Running
                                | Phase::Ready
                                | Phase::Failed
                                | Phase::Cancelled
                                | Phase::Interrupted
                        ) => {}
                Request::Remove { revision, .. }
                    if status.revision == Some(*revision)
                        && matches!(status.phase, Phase::Stopping | Phase::Removed) =>
                {
                    *status = Status::new(id.clone(), Some(*revision), Phase::Removed);
                }
                _ => return Err(invalid),
            }
        }
        if !completed.is_empty()
            || commands > limits.commands
            || self.records.len() - commands > limits.resources
        {
            return Err(invalid);
        }
        Ok(commands)
    }
}

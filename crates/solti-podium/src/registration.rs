//! Optional authenticated registration and bounded telemetry.
use crate::{AgentId, OutputFeed, OutputRecord};
use serde::{Deserialize, Serialize};
use solti_agent::Agent;

const BATCH: usize = 8;

/// Latest local view of the agent and control plane connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    /// The session is stopped or has never run.
    #[default]
    Offline,
    /// No exchange has completed yet.
    Connecting,
    /// Last exchange succeeded and local admission was open.
    Ready,
    /// Local admission was unavailable, including during the final output drain.
    Busy,
    /// An exchange failed and is scheduled for retry.
    Backoff,
}

/// A stable registration or heartbeat, replayable by session and sequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    /// Deployment-assigned agent identity. The server must bind it to credentials.
    pub agent_id: AgentId,
    /// Random correlation value for this session. Never an authentication secret.
    pub session: String,
    /// One-based sequence within the session.
    pub sequence: u64,
    /// Admission at sampling time, or `offline` on the last heartbeat.
    pub readiness: Readiness,
    /// Local submissions at sampling time, including those waiting for a slot.
    pub active: usize,
    /// All attempt slots were occupied at sampling time. Pulls can continue.
    #[serde(default)]
    pub saturated: bool,
    /// Cumulative queue overflow, oversize and discarded records.
    pub dropped: u64,
    /// Bounded output batch. Retries reuse the original batch.
    pub records: Vec<OutputRecord>,
}

/// Optional session identity and telemetry. Register before the first pull.
#[derive(Debug)]
pub struct Registration {
    agent_id: AgentId,
    session: String,
    sequence: u64,
    output: Option<OutputFeed>,
    pending: Option<Heartbeat>,
}

impl Registration {
    /// Starts a new sequence for the deployment's agent ID.
    pub fn new(agent_id: AgentId) -> Self {
        Self {
            agent_id,
            session: format!("{:032x}", fastrand::u128(..)),
            sequence: 0,
            output: None,
            pending: None,
        }
    }

    /// Attaches the sole receiver of an explicitly sanitized output channel.
    #[must_use]
    pub fn with_output(mut self, output: OutputFeed) -> Self {
        self.output = Some(output);
        self
    }

    pub(super) fn prepare(&mut self, agent: &Agent, mut readiness: Readiness) -> &Heartbeat {
        let closing = readiness == Readiness::Offline;
        // Close before replaying a pending packet, without changing its contents.
        let remaining = if closing {
            self.output.as_mut().map_or(0, OutputFeed::close)
        } else {
            0
        };
        self.pending.get_or_insert_with(|| {
            self.sequence = self.sequence.saturating_add(1);
            let mut records = Vec::new();
            let mut dropped = 0;
            if let Some(feed) = &mut self.output {
                for _ in 0..BATCH {
                    let Some(record) = feed.try_recv() else { break };
                    records.push(record);
                }
                if remaining > BATCH && records.len() == BATCH {
                    readiness = Readiness::Busy;
                } else if closing {
                    // Count any unpublished FIFO head and its tail without waiting.
                    feed.discard();
                }
                dropped = feed.dropped();
            }
            let (active, saturated) = agent.submission_load();
            Heartbeat {
                agent_id: self.agent_id.clone(),
                session: self.session.clone(),
                sequence: self.sequence,
                readiness,
                active,
                saturated,
                dropped,
                records,
            }
        })
    }

    pub(super) fn acknowledge(&mut self) -> Readiness {
        self.pending.take().map(|h| h.readiness).unwrap_or_default()
    }

    pub(super) fn started(&self) -> bool {
        self.sequence > 0
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let (Some(feed), Some(pending)) = (&self.output, &self.pending) {
            feed.record_loss(pending.records.len());
        }
    }
}

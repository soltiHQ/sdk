//! # Workload schema exchange
//!
//! Podium names each declared schema by its fingerprint and asks, in
//! `PollResponse.want_schemas`, for the ones it lacks. [`SchemaExchange`]
//! decides which schemas the next `PollRequest.schemas` carries and reads what
//! each answered Poll asks for. The exchange does no I/O.
//!
//! ```text
//! answered Poll ── want_schemas ──► observe ──► wanted
//!                                                 │
//! next Poll ◄── schemas, sorted, within the budget ── attach
//! ```
//!
//! The exchange records a send when an answered Poll carried a schema, and
//! forgets it when an answer no longer requests the schema: Podium stored it,
//! or refused it. A wanted schema is *due* when it has no recorded send, or
//! its recorded send is at least [`SCHEMA_RESEND_INTERVAL`] old. So a schema
//! that Podium requests again after it stopped, because it lost the schema,
//! goes out at once. Only a schema still requested right after it was sent, a
//! store error or a fingerprint mismatch, waits for the interval.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use prost::Message;
use solti_model::{AgentCapabilities, SchemaFingerprint, WorkloadSchema, WorkloadTypeMeta};

use crate::proto::agent::{PollRequest, WorkloadSchema as ProtoWorkloadSchema};

/// Most bytes one encoded Poll request may take: Podium's cap on it.
pub(crate) const MAX_POLL_REQUEST_BYTES: usize = 256 * 1024;

/// Bytes the packing of schemas leaves free below [`MAX_POLL_REQUEST_BYTES`].
pub(crate) const POLL_REQUEST_HEADROOM_BYTES: usize = 1024;

/// Most encoded bytes a Poll request may take once its schemas are attached.
pub(crate) const POLL_REQUEST_BUDGET: usize = MAX_POLL_REQUEST_BYTES - POLL_REQUEST_HEADROOM_BYTES;

/// Least time between two sends of one schema that Podium still wants.
pub(crate) const SCHEMA_RESEND_INTERVAL: Duration = Duration::from_secs(300);

/// What one answered Poll asks for.
#[derive(Debug)]
pub(crate) struct Observation {
    /// Fingerprints the answer wants although the same request carried them:
    /// a store error or a fingerprint mismatch on Podium's side. Each is
    /// reported once, and again only after an answer stopped requesting it.
    pub(crate) still_requested: Vec<SchemaFingerprint>,
    /// Wanted entries the agent does not declare, as received; they are
    /// ignored.
    pub(crate) unknown: Vec<String>,
}

/// One declared schema and the workload types that declare it.
struct DeclaredSchema {
    schema: WorkloadSchema,
    /// Each GVK once, in first-declaration order.
    types: Vec<WorkloadTypeMeta>,
}

impl DeclaredSchema {
    fn to_proto(&self) -> ProtoWorkloadSchema {
        ProtoWorkloadSchema {
            fingerprint: self.schema.fingerprint().as_str().to_owned(),
            schema: self.schema.canonical_json().to_vec(),
        }
    }
}

/// The agent's side of the schema exchange, kept across Polls.
pub(crate) struct SchemaExchange {
    /// Declared schemas by fingerprint.
    schemas: BTreeMap<SchemaFingerprint, DeclaredSchema>,
    /// Declared fingerprints the last answer wanted, sorted as Podium sorts them.
    wanted: BTreeSet<SchemaFingerprint>,
    /// When each schema was last carried by an answered Poll, kept while every
    /// answer since then still requests it.
    last_sent: HashMap<SchemaFingerprint, Instant>,
    /// Fingerprints reported as still requested, kept while every answer since
    /// then still requests them.
    warned: HashSet<SchemaFingerprint>,
}

impl SchemaExchange {
    /// Starts an exchange for the schemas of `capabilities`; nothing is wanted
    /// until an answer asks.
    pub(crate) fn new(capabilities: &AgentCapabilities) -> Self {
        let schemas = capabilities
            .schemas()
            .into_iter()
            .map(|schema| {
                let mut seen = HashSet::new();
                let types = capabilities
                    .types_for(schema.fingerprint())
                    .into_iter()
                    .filter(|meta| seen.insert(*meta))
                    .cloned()
                    .collect();
                (
                    schema.fingerprint().clone(),
                    DeclaredSchema {
                        schema: schema.clone(),
                        types,
                    },
                )
            })
            .collect();
        Self {
            schemas,
            wanted: BTreeSet::new(),
            last_sent: HashMap::new(),
            warned: HashSet::new(),
        }
    }

    /// Adds due wanted schemas to `request`, in sorted order, while the
    /// encoded request stays within [`POLL_REQUEST_BUDGET`], and returns their
    /// fingerprints.
    ///
    /// The first schema that does not fit ends the packing; the rest go in a
    /// later Poll. A schema that does not fit even beside the bare request can
    /// never be sent, so it is skipped rather than allowed to hold back the
    /// others.
    pub(crate) fn attach(&self, request: &mut PollRequest, now: Instant) -> Vec<SchemaFingerprint> {
        let mut attached = Vec::new();
        for (fingerprint, declared) in self.due(now) {
            request.schemas.push(declared.to_proto());
            if request.encoded_len() <= POLL_REQUEST_BUDGET {
                attached.push(fingerprint.clone());
                continue;
            }
            request.schemas.pop();
            if !request.schemas.is_empty() {
                break;
            }
        }
        attached
    }

    /// Takes in the answer to a Poll that carried `sent`.
    ///
    /// It records `sent` as sent at `now`, replaces the wanted set with the
    /// declared fingerprints of `want`, forgets the recorded send and the
    /// report of every schema `want` does not request, and reports what
    /// [`Observation`] describes.
    pub(crate) fn observe(
        &mut self,
        sent: &[SchemaFingerprint],
        want: &[String],
        now: Instant,
    ) -> Observation {
        for fingerprint in sent {
            self.last_sent.insert(fingerprint.clone(), now);
        }

        self.wanted.clear();
        let mut unknown = Vec::new();
        for entry in want {
            match SchemaFingerprint::parse(entry) {
                Ok(fingerprint) if self.schemas.contains_key(&fingerprint) => {
                    self.wanted.insert(fingerprint);
                }
                _ => unknown.push(entry.clone()),
            }
        }
        self.last_sent
            .retain(|fingerprint, _| self.wanted.contains(fingerprint));
        self.warned
            .retain(|fingerprint| self.wanted.contains(fingerprint));

        let still_requested = sent
            .iter()
            .filter(|fingerprint| self.wanted.contains(*fingerprint))
            .filter(|fingerprint| self.warned.insert((*fingerprint).clone()))
            .cloned()
            .collect();
        Observation {
            still_requested,
            unknown,
        }
    }

    /// Declared schemas that do not fit beside `bare` within the budget, in
    /// sorted order: they can never be sent.
    pub(crate) fn unsendable(&self, bare: &PollRequest) -> Vec<SchemaFingerprint> {
        let mut request = bare.clone();
        let mut unsendable = Vec::new();
        for (fingerprint, declared) in &self.schemas {
            request.schemas.push(declared.to_proto());
            if request.encoded_len() > POLL_REQUEST_BUDGET {
                unsendable.push(fingerprint.clone());
            }
            request.schemas.pop();
        }
        unsendable
    }

    /// The `apiVersion/kind` of each workload type with this schema, joined by
    /// commas; empty for an undeclared fingerprint.
    pub(crate) fn gvks(&self, fingerprint: &SchemaFingerprint) -> String {
        self.schemas
            .get(fingerprint)
            .map(|declared| {
                declared
                    .types
                    .iter()
                    .map(|meta| format!("{}/{}", meta.api_version(), meta.kind()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    }

    /// The canonical size of this schema; zero for an undeclared fingerprint.
    pub(crate) fn schema_bytes(&self, fingerprint: &SchemaFingerprint) -> usize {
        self.schemas
            .get(fingerprint)
            .map_or(0, |declared| declared.schema.canonical_json().len())
    }

    /// Wanted schemas that are due at `now`, in sorted order.
    fn due(&self, now: Instant) -> impl Iterator<Item = (&SchemaFingerprint, &DeclaredSchema)> {
        self.wanted
            .iter()
            .filter(move |fingerprint| {
                self.last_sent.get(*fingerprint).is_none_or(|sent| {
                    now.saturating_duration_since(*sent) >= SCHEMA_RESEND_INTERVAL
                })
            })
            .filter_map(|fingerprint| {
                self.schemas
                    .get(fingerprint)
                    .map(|declared| (fingerprint, declared))
            })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use solti_model::{Labels, RunnerCapability, WorkloadType};

    use super::*;

    fn schema(tag: &str, padding: usize) -> WorkloadSchema {
        WorkloadSchema::from_value(&json!({
            "type": "object",
            "description": format!("{tag}{}", "x".repeat(padding)),
        }))
        .unwrap()
    }

    fn capabilities(schemas: Vec<WorkloadSchema>) -> AgentCapabilities {
        let types = schemas
            .into_iter()
            .enumerate()
            .map(|(index, schema)| {
                WorkloadType::new(
                    WorkloadTypeMeta::new("tasks.example.io/v1", format!("Kind{index}")).unwrap(),
                    schema,
                )
            })
            .collect();
        AgentCapabilities::new(vec![
            RunnerCapability::new("runner", Labels::new(), types).unwrap(),
        ])
        .unwrap()
    }

    fn fingerprints(capabilities: &AgentCapabilities) -> Vec<String> {
        let mut fingerprints: Vec<String> = capabilities
            .schemas()
            .iter()
            .map(|schema| schema.fingerprint().as_str().to_owned())
            .collect();
        fingerprints.sort();
        fingerprints
    }

    #[test]
    fn attach_packs_sorted_schemas_within_the_budget() {
        let capabilities = capabilities(
            (0..5)
                .map(|index| schema(&index.to_string(), 60 * 1024))
                .collect(),
        );
        let wanted = fingerprints(&capabilities);
        let mut exchange = SchemaExchange::new(&capabilities);
        let now = Instant::now();
        exchange.observe(&[], &wanted, now);

        let mut request = PollRequest::default();
        let attached = exchange.attach(&mut request, now);
        let attached: Vec<&str> = attached.iter().map(SchemaFingerprint::as_str).collect();
        assert_eq!(
            attached,
            wanted[..4].iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(request.encoded_len() <= POLL_REQUEST_BUDGET);
    }

    #[test]
    fn schema_still_wanted_after_a_send_waits_for_the_interval() {
        let capabilities = capabilities(vec![schema("a", 0)]);
        let wanted = fingerprints(&capabilities);
        let mut exchange = SchemaExchange::new(&capabilities);
        let now = Instant::now();
        exchange.observe(&[], &wanted, now);
        let sent = exchange.attach(&mut PollRequest::default(), now);
        assert_eq!(sent.len(), 1);

        let observation = exchange.observe(&sent, &wanted, now);
        assert_eq!(observation.still_requested, sent);
        assert!(exchange.attach(&mut PollRequest::default(), now).is_empty());
        let later = now + SCHEMA_RESEND_INTERVAL;
        assert_eq!(exchange.attach(&mut PollRequest::default(), later), sent);
    }

    #[test]
    fn schema_wanted_again_after_it_was_stored_goes_out_at_once() {
        let capabilities = capabilities(vec![schema("a", 0)]);
        let wanted = fingerprints(&capabilities);
        let mut exchange = SchemaExchange::new(&capabilities);
        let now = Instant::now();
        exchange.observe(&[], &wanted, now);
        let sent = exchange.attach(&mut PollRequest::default(), now);
        exchange.observe(&sent, &[], now);
        assert!(exchange.attach(&mut PollRequest::default(), now).is_empty());

        let observation = exchange.observe(&[], &[wanted[0].clone(), "zz".into()], now);
        assert_eq!(observation.unknown, ["zz"]);
        assert_eq!(exchange.attach(&mut PollRequest::default(), now), sent);
    }
}

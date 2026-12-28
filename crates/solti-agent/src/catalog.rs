use std::collections::{
    BTreeMap,
    btree_map::{Entry, OccupiedEntry},
};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use solti_runtime::{Context, Workload};

use crate::error::JobError;
#[cfg(feature = "schema")]
use crate::schema::Schema;
use crate::{Access, Operation, Version};
use crate::{AgentError, Capability, Failure, Kind, Request};

type ResultFuture = Pin<Box<dyn Future<Output = Result<Value, JobError>> + Send>>;
type Launch = dyn Fn(Context) -> ResultFuture + Send + Sync;
type Prepare = dyn Fn(&Value, usize) -> Result<Arc<Launch>, AgentError> + Send + Sync;

/// The only erased boundary. Decode before admission, retain typed inputs
/// across convergence passes and construct a fresh future on each attempt.
#[derive(Clone)]
pub(super) struct Job {
    launch: Arc<Launch>,
    timeout: Option<Duration>,
}

impl Job {
    pub(super) async fn execute(&self, ctx: Context) -> Result<Value, JobError> {
        let run = async { (self.launch)(ctx).await };
        match self.timeout {
            Some(limit) => tokio::time::timeout(limit, run)
                .await
                .map_err(|_| Failure::Timeout)?,
            None => run.await,
        }
    }
}

struct Handler {
    kind: Kind,
    prepare: Box<Prepare>,
    timeout: Option<Duration>,
    #[cfg(feature = "schema")]
    schema: Option<Schema>,
}

/// A newly registered operation. Dropping the handle keeps the operation
/// in the [catalog](Catalog) without an attempt timeout.
pub struct RegisteredOperation<'a>(OccupiedEntry<'a, (String, u32), Handler>);

impl fmt::Debug for RegisteredOperation<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RegisteredOperation")
            .field(self.0.key())
            .finish()
    }
}

impl RegisteredOperation<'_> {
    /// Limit each attempt of this operation and version, excluding queue time.
    /// The timer starts after acquiring an agent slot and requires the handler
    /// to yield. Expiration drops the future. Waiting for process or container
    /// cleanup can extend the time until the agent reports the result.
    ///
    /// # Errors
    ///
    /// A zero duration removes this registration and returns [`AgentError::InvalidConfig`].
    pub fn attempt_timeout(mut self, duration: Duration) -> Result<(), AgentError> {
        if duration.is_zero() {
            self.0.remove();
            return Err(AgentError::InvalidConfig);
        }
        self.0.get_mut().timeout = Some(duration);
        Ok(())
    }
}

/// Explicit host-owned registry of versioned workloads.
///
/// A given (name, version) pair has exactly one [kind](Kind). Only registered
/// pairs are addressable. For a strict schema, place
/// `#[serde(deny_unknown_fields)]` on application input structs.
#[derive(Default)]
pub struct Catalog {
    entries: BTreeMap<(String, u32), Handler>,
}

impl fmt::Debug for Catalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.capabilities()).finish()
    }
}

impl Catalog {
    /// Empty registry. All operations denied until registered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a typed one-shot command.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed or duplicate operation/version pairs.
    pub fn command<I, W>(
        &mut self,
        operation: impl TryInto<Operation>,
        version: impl TryInto<Version>,
        handler: W,
    ) -> Result<RegisteredOperation<'_>, AgentError>
    where
        I: DeserializeOwned + Clone + Send + Sync + 'static,
        W: Workload<I>,
        W::Output: Serialize,
    {
        self.register(
            operation,
            version,
            Kind::Command,
            handler,
            #[cfg(feature = "schema")]
            None,
        )
    }

    /// Registers an idempotent resource converger. Success means the state
    /// was verified. Errors are retried on the next scheduled pass.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed or duplicate operation/version pairs.
    pub fn resource<I, W>(
        &mut self,
        operation: impl TryInto<Operation>,
        version: impl TryInto<Version>,
        handler: W,
    ) -> Result<RegisteredOperation<'_>, AgentError>
    where
        I: DeserializeOwned + Clone + Send + Sync + 'static,
        W: Workload<I>,
        W::Output: Serialize,
    {
        self.register(
            operation,
            version,
            Kind::Resource,
            handler,
            #[cfg(feature = "schema")]
            None,
        )
    }

    /// Register a command whose generated input schema is advertised and
    /// checked before deserialization. Schema references must be self-contained.
    ///
    /// # Errors
    /// Returns an error for invalid registrations or unbuildable schemas.
    #[cfg(feature = "schema")]
    pub fn command_with_schema<I, W>(
        &mut self,
        operation: impl TryInto<Operation>,
        version: impl TryInto<Version>,
        handler: W,
    ) -> Result<RegisteredOperation<'_>, AgentError>
    where
        I: DeserializeOwned + Clone + Send + Sync + schemars::JsonSchema + 'static,
        W: Workload<I>,
        W::Output: Serialize,
    {
        self.register(
            operation,
            version,
            Kind::Command,
            handler,
            Some(Schema::generate::<I>()?),
        )
    }

    /// Register a resource whose generated input schema is advertised and
    /// checked before deserialization. Schema references must be self-contained.
    ///
    /// # Errors
    /// Returns an error for invalid registrations or unbuildable schemas.
    #[cfg(feature = "schema")]
    pub fn resource_with_schema<I, W>(
        &mut self,
        operation: impl TryInto<Operation>,
        version: impl TryInto<Version>,
        handler: W,
    ) -> Result<RegisteredOperation<'_>, AgentError>
    where
        I: DeserializeOwned + Clone + Send + Sync + schemars::JsonSchema + 'static,
        W: Workload<I>,
        W::Output: Serialize,
    {
        self.register(
            operation,
            version,
            Kind::Resource,
            handler,
            Some(Schema::generate::<I>()?),
        )
    }

    /// Registered operations in stable order by name and version.
    pub fn capabilities(&self) -> Vec<Capability> {
        self.entries
            .iter()
            .map(|((operation, version), handler)| Capability {
                operation: operation.clone(),
                version: *version,
                kind: handler.kind,
                #[cfg(feature = "schema")]
                input_schema: handler
                    .schema
                    .as_ref()
                    .map(|schema| schema.document.clone()),
                #[cfg(not(feature = "schema"))]
                input_schema: None,
            })
            .collect()
    }

    fn register<I, W>(
        &mut self,
        name: impl TryInto<Operation>,
        version: impl TryInto<Version>,
        kind: Kind,
        handler: W,
        #[cfg(feature = "schema")] schema: Option<Schema>,
    ) -> Result<RegisteredOperation<'_>, AgentError>
    where
        I: DeserializeOwned + Clone + Send + Sync + 'static,
        W: Workload<I>,
        W::Output: Serialize,
    {
        let name = name
            .try_into()
            .map_err(|_| AgentError::InvalidRequest)?
            .into_inner();
        let version = version
            .try_into()
            .map_err(|_| AgentError::InvalidRequest)?
            .get();
        let Entry::Vacant(entry) = self.entries.entry((name, version)) else {
            return Err(AgentError::Duplicate);
        };
        let handler = Arc::new(handler);
        let prepare = move |raw: &Value, limit| -> Result<Arc<Launch>, AgentError> {
            let input: I = I::deserialize(raw).map_err(|_| AgentError::InvalidInput)?;
            let handler = handler.clone();
            Ok(Arc::new(move |ctx| {
                let handler = handler.clone();
                let input = input.clone();
                Box::pin(async move {
                    let output = handler.run(ctx, input).await.map_err(JobError::handler)?;
                    crate::payload::encode(output, limit).map_err(Into::into)
                })
            }))
        };
        Ok(RegisteredOperation(entry.insert_entry(Handler {
            kind,
            prepare: Box::new(prepare),
            timeout: None,
            #[cfg(feature = "schema")]
            schema,
        })))
    }

    pub(super) fn prepare(
        &self,
        request: &Request,
        limit: usize,
        access: &Access,
    ) -> Result<Job, AgentError> {
        let (kind, operation, version, input, revision) = match request {
            Request::Run {
                operation,
                version,
                input,
                ..
            } => (Kind::Command, operation, version, input, None),
            Request::Apply {
                operation,
                version,
                input,
                revision,
                ..
            } => (Kind::Resource, operation, version, input, Some(*revision)),
            _ => return Err(AgentError::InvalidRequest),
        };
        let handler = self
            .entries
            .get(&(operation.clone(), *version))
            .filter(|entry| entry.kind == kind)
            .ok_or(AgentError::Unsupported)?;
        #[cfg(feature = "schema")]
        if handler
            .schema
            .as_ref()
            .is_some_and(|schema| !schema.accepts(input))
        {
            return Err(AgentError::InvalidInput);
        }
        // Deserialize can call user code. Contain an unwinding decoder like
        // an invalid payload, before touching the previous desired state.
        let mut launch = catch_unwind(AssertUnwindSafe(|| (handler.prepare)(input, limit)))
            .map_err(|_| AgentError::InvalidInput)??;
        if access.0.is_some() {
            let policy = access.clone();
            let request = request.clone();
            launch = Arc::new(move |ctx| {
                if policy.check(&request).is_err() {
                    Box::pin(std::future::ready(Err(Failure::Unauthorized.into())))
                } else {
                    launch(ctx)
                }
            });
        }
        if let Some(rev) = revision {
            launch = Arc::new(move |ctx| launch(ctx.with_revision(rev)));
        }
        Ok(Job {
            launch,
            timeout: handler.timeout,
        })
    }
}

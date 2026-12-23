use std::collections::{BTreeMap, btree_map::Entry};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use solti_runtime::{Context, Workload};

#[cfg(feature = "schema")]
use crate::schema::Schema;
use crate::{Access, Operation, Version};
use crate::{AgentError, Capability, Failure, Kind, Request};

type ResultFuture = Pin<Box<dyn Future<Output = Result<Value, Failure>> + Send>>;
type Launch = dyn Fn(Context) -> ResultFuture + Send + Sync;
type Prepare = dyn Fn(&Value, usize) -> Result<Job, AgentError> + Send + Sync;

/// The only erased boundary. Decode before admission, retain typed inputs
/// across convergence passes and construct a fresh future on each attempt.
#[derive(Clone)]
pub(super) struct Job(Arc<Launch>);

impl Job {
    fn authorized(self, access: &Access, request: &Request) -> Self {
        if access.0.is_none() {
            return self;
        }
        let policy = access.clone();
        let request = request.clone();
        Self(Arc::new(move |ctx| {
            if policy.check(&request).is_err() {
                Box::pin(std::future::ready(Err(Failure::Unauthorized)))
            } else {
                (self.0)(ctx)
            }
        }))
    }
}

impl Workload<()> for Job {
    type Output = Value;
    type Error = Failure;
    fn run(&self, ctx: Context, (): ()) -> impl Future<Output = Result<Value, Failure>> + Send {
        (self.0)(ctx)
    }
}

struct Handler {
    kind: Kind,
    prepare: Box<Prepare>,
    #[cfg(feature = "schema")]
    schema: Option<Schema>,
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
    ) -> Result<(), AgentError>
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
    ) -> Result<(), AgentError>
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
    ) -> Result<(), AgentError>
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
    ) -> Result<(), AgentError>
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
    ) -> Result<(), AgentError>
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
        let prepare = move |raw: &Value, limit| {
            let input: I = I::deserialize(raw).map_err(|_| AgentError::InvalidInput)?;
            let handler = handler.clone();
            Ok(Job(Arc::new(move |ctx| {
                let handler = handler.clone();
                let input = input.clone();
                Box::pin(async move {
                    let output = handler
                        .run(ctx, input)
                        .await
                        .map_err(|_| Failure::Application)?;
                    crate::payload::encode(output, limit)
                })
            })))
        };
        entry.insert(Handler {
            kind,
            prepare: Box::new(prepare),
            #[cfg(feature = "schema")]
            schema,
        });
        Ok(())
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
        let job = catch_unwind(AssertUnwindSafe(|| (handler.prepare)(input, limit)))
            .map_err(|_| AgentError::InvalidInput)??;
        let job = job.authorized(access, request);
        Ok(match revision {
            Some(rev) => Job(Arc::new(move |ctx| (job.0)(ctx.with_revision(rev)))),
            None => job,
        })
    }
}

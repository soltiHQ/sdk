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

use crate::error::{InputError, JobError};
#[cfg(feature = "schema")]
use crate::schema::Schema;
use crate::{Access, Operation, Version};
use crate::{AgentError, Capability, Failure, Kind, Request};

type ResultFuture = Pin<Box<dyn Future<Output = Result<Value, JobError>> + Send>>;
type Command = Box<dyn FnOnce(Context) -> ResultFuture + Send>;
type Repeat = Arc<dyn Fn(Context) -> ResultFuture + Send + Sync>;
type Prepare = dyn Fn(&Value, usize) -> serde_json::Result<Launch> + Send + Sync;

pub(super) enum Launch {
    Command(Command),
    Resource(Repeat),
}

/// Only reusable resource jobs are retained by the controller.
pub(super) struct Job<L = Launch> {
    launch: L,
    settings: Settings,
}

#[derive(Clone)]
struct Settings {
    timeout: Option<Duration>,
    revision: Option<u64>,
    policy: Option<Arc<(Access, Request)>>,
}

pub(super) type Resource = Job<Repeat>;

impl Resource {
    pub(super) fn attempt(&self) -> Job {
        Job {
            launch: Launch::Resource(self.launch.clone()),
            settings: self.settings.clone(),
        }
    }
}

impl Job {
    pub(super) async fn execute(self, ctx: Context) -> Result<Value, JobError> {
        let run = async move {
            if let Some(policy) = self.settings.policy {
                let (access, request) = policy.as_ref();
                access.check(request).map_err(|_| Failure::Unauthorized)?;
            }
            let ctx = match self.settings.revision {
                Some(rev) => ctx.with_revision(rev),
                None => ctx,
            };
            match self.launch {
                Launch::Command(start) => start(ctx).await,
                Launch::Resource(start) => start(ctx).await,
            }
        };
        match self.settings.timeout {
            Some(limit) => tokio::time::timeout(limit, run)
                .await
                .map_err(|_| Failure::Timeout)?,
            None => run.await,
        }
    }
}

fn run<I: Send + 'static, W: Workload<I>>(
    handler: Arc<W>,
    ctx: Context,
    input: I,
    limit: usize,
) -> ResultFuture
where
    W::Output: Serialize,
{
    Box::pin(async move {
        let output = handler.run(ctx, input).await.map_err(JobError::handler)?;
        crate::payload::encode(output, limit).map_err(Into::into)
    })
}

fn command<I: Send + 'static, W: Workload<I>>(handler: Arc<W>, input: I, limit: usize) -> Launch
where
    W::Output: Serialize,
{
    Launch::Command(Box::new(move |ctx| run(handler, ctx, input, limit)))
}

fn resource<I: Clone + Send + Sync + 'static, W: Workload<I>>(
    handler: Arc<W>,
    input: I,
    limit: usize,
) -> Launch
where
    W::Output: Serialize,
{
    Launch::Resource(Arc::new(move |ctx| {
        run(handler.clone(), ctx, input.clone(), limit)
    }))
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
            return Err(AgentError::InvalidConfig(
                "attempt_timeout must be positive",
            ));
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

    /// Registers a typed one-shot command. The decoded input moves into the
    /// handler and need not implement `Clone` or `Sync`.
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
        I: DeserializeOwned + Send + 'static,
        W: Workload<I>,
        W::Output: Serialize,
    {
        self.register(
            operation,
            version,
            Kind::Command,
            handler,
            command,
            #[cfg(feature = "schema")]
            None,
        )
    }

    /// Registers an idempotent resource converger. Success means the state
    /// was verified. Errors are retried on the next scheduled pass.
    /// Each pass receives a clone of the retained input.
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
            resource,
            #[cfg(feature = "schema")]
            None,
        )
    }

    /// Like [`Self::command`], moves the decoded input into the handler.
    /// The agent advertises the generated input schema and checks it before
    /// deserialization. Schema references must be self-contained.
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
        I: DeserializeOwned + Send + schemars::JsonSchema + 'static,
        W: Workload<I>,
        W::Output: Serialize,
    {
        self.register(
            operation,
            version,
            Kind::Command,
            handler,
            command,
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
            resource,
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
        bind: fn(Arc<W>, I, usize) -> Launch,
        #[cfg(feature = "schema")] schema: Option<Schema>,
    ) -> Result<RegisteredOperation<'_>, AgentError>
    where
        I: DeserializeOwned + Send + 'static,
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
            let input = I::deserialize(raw)?;
            Ok(bind(handler.clone(), input, limit))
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
        let invalid = |detail| {
            AgentError::InvalidInput(Arc::new(InputError {
                operation: operation.clone(),
                version: *version,
                detail,
            }))
        };
        #[cfg(feature = "schema")]
        if let Some(schema) = &handler.schema {
            schema.validate(input).map_err(invalid)?;
        }
        // A decoder panic can contain arbitrary payload data.
        let launch = catch_unwind(AssertUnwindSafe(|| (handler.prepare)(input, limit)))
            .map_err(|_| invalid("input decoder panicked".into()))?
            .map_err(|e| invalid(e.to_string()))?;
        Ok(Job {
            launch,
            settings: Settings {
                timeout: handler.timeout,
                revision,
                policy: access
                    .0
                    .as_ref()
                    .map(|_| Arc::new((access.clone(), request.clone()))),
            },
        })
    }

    pub(super) fn prepare_resource(
        &self,
        request: &Request,
        limit: usize,
        access: &Access,
    ) -> Result<Resource, AgentError> {
        let job = self.prepare(request, limit, access)?;
        let Launch::Resource(launch) = job.launch else {
            return Err(AgentError::Unsupported);
        };
        Ok(Resource {
            launch,
            settings: job.settings,
        })
    }
}

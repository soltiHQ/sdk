use crate::{AgentError, Request};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

/// Local authorization applied to every request, including repeated deliveries,
/// status reads and cancellation. Execution is checked again after queueing and
/// before every reconciliation. Keep this synchronous hook fast and nonblocking.
///
/// The policy is additional to the host-owned [catalog](crate::Catalog). It
/// cannot register new code or bypass input validation. Authenticate callers
/// in the transport before passing work to an agent.
pub trait Authorizer: Send + Sync + 'static {
    /// Permit this request and its response. Return false to deny.
    fn allows(&self, request: &Request) -> bool;
}

impl<F: Fn(&Request) -> bool + Send + Sync + 'static> Authorizer for F {
    fn allows(&self, request: &Request) -> bool {
        self(request)
    }
}

#[derive(Clone, Default)]
pub(super) struct Access(pub(super) Option<Arc<dyn Authorizer>>);

impl Access {
    pub(super) fn check(&self, request: &Request) -> Result<(), AgentError> {
        if self.0.as_ref().is_some_and(|authorizer| {
            !catch_unwind(AssertUnwindSafe(|| authorizer.allows(request))).unwrap_or(false)
        }) {
            return Err(AgentError::Unauthorized);
        }
        Ok(())
    }
}

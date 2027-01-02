use std::{fmt, sync::Arc};

use crate::{ExecutionId, Key, Progress};

/// Origin of a record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Stream {
    /// A message from application code.
    Message,
    /// Structured progress, independent of stdout and stderr.
    Progress,
    /// Standard output of a command.
    Stdout,
    /// Standard error of a command.
    Stderr,
}

/// A borrowed record. The payload is omitted from debug formatting.
#[derive(Clone, Copy)]
pub struct Record<'a> {
    /// Execution producing the record.
    pub execution: ExecutionId,
    /// Structured progress on a progress record.
    pub progress: Option<Progress>,
    /// Submission key.
    pub key: &'a Key,
    /// One-based attempt number.
    pub attempt: u32,
    /// Desired revision for a resource.
    pub revision: Option<u64>,
    /// Record origin.
    pub stream: Stream,
    /// Uninterpreted payload. No newline is added.
    pub bytes: &'a [u8],
}

impl fmt::Debug for Record<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("attempt", &self.attempt)
            .field("revision", &self.revision)
            .field("stream", &self.stream)
            .field("length", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// Synchronous hook for application output. Keep it fast and nonblocking.
/// To hand off to an async writer, use a bounded queue with a loss policy.
pub trait OutputSink: Send + Sync + 'static {
    /// Receives one record inline in the attempt.
    fn write(&self, record: Record<'_>);
}

impl<F: Fn(Record<'_>) + Send + Sync + 'static> OutputSink for F {
    fn write(&self, record: Record<'_>) {
        self(record);
    }
}

/// Cloneable output route. The default drops all records without allocating.
#[derive(Clone, Default)]
pub struct Output(Option<Arc<dyn OutputSink>>);

impl Output {
    /// Shares one sink across submissions.
    pub fn new(mut sink: impl OutputSink) -> Self {
        // An existing route already owns its shared sink, including the empty route.
        if let Some(route) = (&mut sink as &mut dyn std::any::Any).downcast_mut::<Self>() {
            return std::mem::take(route);
        }
        Self(Some(Arc::new(sink)))
    }

    /// Delivers to both sinks in order, using the same borrowed payload.
    #[must_use]
    pub fn tee(self, other: impl OutputSink) -> Self {
        if self.0.is_none() {
            return Self::new(other);
        }
        Self::new(move |record: Record<'_>| {
            self.write(record);
            other.write(record);
        })
    }
}

impl OutputSink for Output {
    fn write(&self, record: Record<'_>) {
        if let Some(sink) = &self.0 {
            sink.write(record);
        }
    }
}

impl fmt::Debug for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Output")
            .field("enabled", &self.0.is_some())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passing_a_route_reuses_its_sink() {
        assert!(Output::new(Output::default()).0.is_none());
        let route = Output::new(|_: Record<'_>| {});
        let other = Output::new(route.clone());
        assert!(Arc::ptr_eq(
            route.0.as_ref().unwrap(),
            other.0.as_ref().unwrap()
        ));
    }
}

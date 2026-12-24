//! Compose workloads in the caller's attempt. No additional admission,
//! serialization or independent retry policy. Retrying the composite repeats
//! the first step, so use replay-safe operations when enabling retries.
//!
//! ```
//! use solti_runtime::{Context, Runtime, workflow::then};
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let parse = |_: Context, s: String| async move { s.parse::<u32>() };
//! let double = |_: Context, n: u32| async move { Ok::<_, ()>(2 * u64::from(n)) };
//! let runtime = Runtime::new().unwrap();
//! let task = runtime.submit("demo", then(parse, double), "21".to_owned()).unwrap();
//! assert_eq!(task.await.result.unwrap(), 42);
//! runtime.shutdown(std::time::Duration::ZERO).await;
//! # }
//! ```

use crate::{Context, Workload};

/// A failure at a specific boundary. The original error is preserved.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error<A, B> {
    /// The first step failed. The next step was skipped.
    #[error("first step: {0}")]
    First(#[source] A),
    /// The second step failed.
    #[error("second step: {0}")]
    Second(#[source] B),
    /// Cancellation was observed before entering a step.
    #[error("workflow cancelled")]
    Cancelled,
}

/// Pipe the first workload's output into the next, sharing key, output,
/// attempt and cancellation. The result is itself an ordinary workload.
pub fn then<I, A, B>(
    first: A,
    second: B,
) -> impl Workload<I, Output = B::Output, Error = Error<A::Error, B::Error>>
where
    I: Send + 'static,
    A: Workload<I>,
    B: Workload<A::Output>,
{
    Sequence(first, second)
}

struct Sequence<A, B>(A, B);

impl<I, A, B> Workload<I> for Sequence<A, B>
where
    I: Send + 'static,
    A: Workload<I>,
    B: Workload<A::Output>,
{
    type Output = B::Output;
    type Error = Error<A::Error, B::Error>;

    async fn run(&self, ctx: Context, input: I) -> Result<Self::Output, Self::Error> {
        if ctx.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let value = self.0.run(ctx.clone(), input).await.map_err(Error::First)?;
        if ctx.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.1.run(ctx, value).await.map_err(Error::Second)
    }
}

#[cfg(test)]
mod tests;

//! A move-only input and a typed application error. No serialization.
use solti_runtime::{AttemptError, Context, Runtime, TaskError};
use std::time::Duration;

struct Document(String);
#[derive(Debug)]
struct EmptyDocument;

async fn count(_: Context, doc: Document) -> Result<usize, EmptyDocument> {
    match doc.0.split_whitespace().count() {
        0 => Err(EmptyDocument),
        n => Ok(n),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::new()?;
    let done = runtime
        .submit_with_timeout(
            "draft",
            count,
            Document("two words".into()),
            Duration::from_secs(1),
        )?
        .await;
    assert_eq!(done.result.unwrap(), 2);
    let empty = runtime
        .submit("blank", count, Document(String::new()))?
        .await;
    assert!(matches!(
        empty.result,
        Err(TaskError::Failed {
            error: AttemptError::Task {
                error: EmptyDocument,
                ..
            },
            ..
        })
    ));
    let stalled = runtime
        .submit_with_timeout(
            "stalled",
            |_: Context, doc: Document| async move {
                std::future::pending::<()>().await;
                Ok::<_, EmptyDocument>(doc)
            },
            Document("draft".into()),
            Duration::ZERO,
        )?
        .await;
    assert!(matches!(
        stalled.result,
        Err(TaskError::Failed {
            error: AttemptError::Timeout { timeout, .. },
            attempts: 1,
            ..
        }) if timeout.is_zero()
    ));
    runtime.shutdown(Duration::ZERO).await;
    Ok(())
}

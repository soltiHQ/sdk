//! A one-shot command and a resource whose value drifts after the first pass.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::SeqCst},
    },
    time::Duration,
};

use solti::{
    Agent, Catalog, Context,
    agent::{Phase, Request},
};
use tokio::sync::mpsc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let actual = Arc::new(AtomicU32::new(0));
    let device = actual.clone();
    let (tx, mut changed) = mpsc::channel(2);
    let mut operations = Catalog::new();
    operations.command("double", 1, |_: Context, n: u32| async move {
        Ok::<_, ()>(2 * u64::from(n))
    })?;
    operations.resource("set-level", 1, move |_: Context, desired: u32| {
        let (device, tx) = (device.clone(), tx.clone());
        async move {
            if device.swap(desired, SeqCst) != desired {
                tx.send(desired).await?;
            }
            Ok::<_, mpsc::error::SendError<u32>>(device.load(SeqCst))
        }
    })?;
    let agent = Agent::builder(operations)
        .reconcile_interval(Duration::from_millis(100))
        .build()
        .await?;
    let job = Request::run("sum", "double", 1, 21)?;
    let resource = Request::apply("device", "set-level", 1, 1, 7)?;
    let demo = async {
        let result = agent.dispatch_and_wait(job.clone()).await?;
        assert_eq!(result.phase, Phase::Succeeded);
        agent.dispatch_and_wait(resource).await?;
        assert_eq!(changed.recv().await, Some(7));
        actual.store(2, SeqCst);
        assert_eq!(changed.recv().await, Some(7));
        // Reusing the same command ID returns the retained receipt.
        let receipt = agent.dispatch(job).await?;
        assert_eq!(receipt.phase, Phase::Succeeded);
        println!(
            "command = {:?}, restored level = {}",
            receipt.decode_output::<u64>()?,
            actual.load(SeqCst)
        );
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(3), demo).await;
    agent.shutdown().await?;
    result??;
    Ok(())
}

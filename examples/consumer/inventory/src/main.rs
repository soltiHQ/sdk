//! Typed reservation commands. Only the application knows what can be reserved.
use solti::{
    Agent, Catalog, Context,
    agent::{Phase, Request},
};
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering::SeqCst},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stock = Arc::new(AtomicU32::new(12));
    let items = stock.clone();
    let mut catalog = Catalog::new();
    catalog.command("reserve", 1, move |_: Context, units: u32| {
        let items = items.clone();
        async move {
            let old = items.try_update(SeqCst, SeqCst, |n| n.checked_sub(units))?;
            Ok::<_, u32>(old - units)
        }
    })?;

    let agent = Agent::builder(catalog).build().await?;
    let order = Request::run("order-15", "reserve", 1, 5)?;
    for _ in 0..2 {
        let receipt = agent.dispatch_and_wait(order.clone()).await?;
        assert_eq!(receipt.phase, Phase::Succeeded);
        assert_eq!(receipt.decode_output::<u32>()?, Some(7));
    }
    assert_eq!(stock.load(SeqCst), 7);
    agent.shutdown().await?;
    Ok(())
}

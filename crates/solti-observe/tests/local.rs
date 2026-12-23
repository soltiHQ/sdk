//! Local output loss and bounded completion history.
use solti_observe::{History, output};
use solti_runtime::{Context, Runtime, observe::Change, test_util::TestContext};
use std::time::Duration;

#[tokio::test]
async fn lost_logs_cannot_change_results() {
    let (sink, mut feed) = output(1, |record| {
        if record.bytes == b"broken" {
            panic!("failed sanitizer")
        }
        Some("redacted".into())
    })
    .unwrap();
    let rt = Runtime::new().unwrap().with_output(sink.clone());
    let (_, mut events) = rt.supervisor().subscribe();
    for name in ["one", "two"] {
        let handle = rt
            .submit(
                name,
                |ctx: Context, (): ()| async move {
                    ctx.emit("broken");
                    ctx.progress(2, Some(3));
                    ctx.emit("secret");
                    Ok::<_, ()>(ctx.id())
                },
                (),
            )
            .unwrap();
        let id = handle.await.result.unwrap();
        let message = feed.recv().await.unwrap();
        assert_eq!(message.text, "redacted");
        assert_eq!(message.execution, id.get());
        assert_eq!(message.completed, Some(2));
    }
    assert_eq!(sink.dropped(), 4);
    rt.shutdown(Duration::ZERO).await;
    let mut recent = History::new(1.try_into().unwrap());
    while let Ok(event) = events.recv().await {
        recent.record(&event);
    }
    assert_eq!(recent.entries().len(), 1);
    assert!(
        matches!(recent.entries().next(),Some(Change::Finished{key,..}) if key.as_str()=="two")
    );
    assert_eq!(recent.gaps(), 0);
}

#[test]
fn key_limit_counts_utf8_bytes() {
    let (sink, mut feed) = output(2, |_| Some(String::new())).unwrap();
    for n in [128, 129] {
        TestContext::new("я".repeat(n))
            .next_attempt()
            .with_output(sink.clone())
            .emit("sample");
    }
    assert_eq!(feed.try_recv().unwrap().key.len(), 256);
    assert!(feed.try_recv().is_none());
    assert_eq!(sink.dropped(), 1);
}

#[tokio::test]
async fn try_recv_preserves_fifo_during_publication_and_drain() {
    const COUNT: usize = 512;
    let (sink, mut feed) = output(COUNT, |_| Some(String::new())).unwrap();
    let ctx = TestContext::new("job").next_attempt().with_output(sink);
    let writer = std::thread::spawn(move || {
        for i in 0..COUNT {
            ctx.progress(i as u64, None);
        }
    });

    // Read across multiple channel blocks without yielding to Tokio.
    let mut next = 0;
    let mut drain = || {
        while let Some(record) = feed.try_recv() {
            assert_eq!(record.completed, Some(next));
            next += 1;
        }
    };
    while !writer.is_finished() {
        drain();
        std::thread::yield_now();
    }
    writer.join().unwrap();
    drain();
    assert_eq!(next, COUNT as u64);
    assert_eq!(feed.dropped(), 0);
}

#[tokio::test]
async fn cancelled_read_and_empty_try_recv_preserve_the_next_wakeup() {
    let (sink, mut feed) = output(1, |_| Some("ready".into())).unwrap();
    let ctx = TestContext::new("job")
        .next_attempt()
        .with_output(sink.clone());
    tokio::select! {
        biased;
        _ = feed.recv() => panic!("unexpected record"),
        () = async {} => {}
    }
    assert!(feed.try_recv().is_none());

    // On a current-thread runtime the reader registers before the writer runs.
    let writer = tokio::spawn(async move { ctx.emit("line") });
    tokio::select! {
        biased;
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("missed wakeup"),
        record = feed.recv() => assert_eq!(record.unwrap().text, "ready"),
    }
    writer.await.unwrap();
    drop(sink);
    assert!(feed.recv().await.is_none());
    assert_eq!(feed.dropped(), 0);
}

//! Process-group lifecycle tests. Each process signals readiness itself.

use std::{fs, future::pending, str, time::Duration};

use rustix::{
    io::Errno,
    process::{Pid, test_kill_process},
};
use solti_process::{Command, Error};
use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
};

const LIMIT: Duration = Duration::from_secs(5);
const GRACE: Duration = Duration::from_millis(250);

fn shell(script: &str) -> Command {
    Command::new("/bin/sh").args(["-c", script]).grace(GRACE)
}

fn pid(line: &[u8]) -> Pid {
    let raw = str::from_utf8(line).unwrap().trim().parse::<i32>().unwrap();
    assert!(raw > 1);
    Pid::from_raw(raw).unwrap()
}

async fn assert_gone(pid: Pid) {
    timeout(LIMIT, async {
        while test_kill_process(pid) != Err(Errno::SRCH) {
            // Linux container PID 1 may never reap an orphaned grandchild.
            #[cfg(target_os = "linux")]
            if let Ok(status) = fs::read_to_string(format!("/proc/{}/status", pid.as_raw_nonzero()))
                && status.lines().any(|line| line.starts_with("State:\tZ"))
            {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("process still alive");
}

#[tokio::test]
async fn cancel_allows_trap_to_release_a_lock_and_deliver_output() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = shell(
        r#"
        trap '/bin/sleep 0.05; echo cleaned > lock; echo final; exit 0' TERM
        echo locked > lock
        /bin/sleep 20 &
        echo ready
        wait
    "#,
    )
    .current_dir(dir.path());
    let (tx, rx) = oneshot::channel();
    let mut tx = Some(tx);
    let mut cleanup = false;
    let result = timeout(
        LIMIT,
        cmd.stream_until(async { rx.await.unwrap() }, |_, bytes| match bytes {
            b"ready" => tx.take().unwrap().send(()).unwrap(),
            b"final" => cleanup = true,
            _ => (),
        }),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert!(cleanup);
    assert_eq!(fs::read(dir.path().join("lock")).unwrap(), b"cleaned\n");
}

#[tokio::test]
async fn escalation_reaches_descendants_after_a_cooperative_leader_exits() {
    let cmd = shell(
        r#"
        trap 'exit 0' TERM
        /bin/sh -c 'trap "" TERM; echo $$; exec /bin/sleep 20' &
        wait
    "#,
    );
    let (tx, rx) = oneshot::channel();
    let mut tx = Some(tx);
    let mut child = None;
    let result = timeout(
        LIMIT,
        cmd.stream_until(async { rx.await.unwrap() }, |_, bytes| {
            child = Some(pid(bytes));
            tx.take().unwrap().send(()).unwrap();
        }),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert_gone(child.unwrap()).await;
}

#[tokio::test]
async fn deadline_reaps_the_group_leader() {
    let cmd =
        shell(r#"trap "" TERM; echo $$; exec /bin/sleep 20"#).timeout(Duration::from_millis(500));
    let mut leader = None;
    let result = timeout(
        LIMIT,
        cmd.stream_until(pending(), |_, bytes| {
            leader = Some(pid(bytes));
        }),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
    assert_eq!(test_kill_process(leader.unwrap()), Err(Errno::SRCH));
}

#[tokio::test]
async fn dropping_the_future_still_runs_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = shell(
        r#"
        trap 'printf "%262144s" x; echo closing >&2; echo cleaned > lock; exit 0' TERM
        /bin/sleep 20 &
        echo $$
        wait
    "#,
    )
    .current_dir(dir.path());
    let (tx, rx) = oneshot::channel();
    let mut tx = Some(tx);
    let task = tokio::spawn(async move {
        cmd.stream_until(pending(), |_, bytes| {
            tx.take().unwrap().send(pid(bytes)).unwrap();
        })
        .await
    });
    let leader = timeout(LIMIT, rx).await.unwrap().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_gone(leader).await;
    assert_eq!(fs::read(dir.path().join("lock")).unwrap(), b"cleaned\n");
}

#[tokio::test]
async fn normal_leader_exit_kills_remaining_group_members() {
    let cmd = shell("/bin/sleep 20 & echo $!; exit 0");
    let output = timeout(LIMIT, cmd.run()).await.unwrap().unwrap();
    output.check().unwrap();
    assert_gone(pid(&output.stdout)).await;
}

#[tokio::test]
async fn simultaneous_child_exits_do_not_lose_notifications() {
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..24 {
        tasks.spawn(async move {
            let cmd = Command::new("/bin/echo").arg(i.to_string());
            let output = cmd.run().await.unwrap();
            assert_eq!(output.stdout, format!("{i}\n").as_bytes());
        });
    }
    timeout(LIMIT, tasks.join_all()).await.unwrap();
}

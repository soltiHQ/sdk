use std::{
    future::{Future, pending, ready},
    io,
    pin::pin,
    process::{Child, ExitStatus},
    time::Duration,
};

use rustix::{
    io::Errno,
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, kill_process_group, waitid},
};
use tokio::{
    io::AsyncWriteExt,
    process::{ChildStderr, ChildStdin, ChildStdout},
    signal::unix::{self, SignalKind},
    sync::{OwnedSemaphorePermit, oneshot},
    time::{sleep, timeout},
};

use crate::{Command, Error, Local, Output, Stream, output};

type Report = Box<dyn FnOnce(bool) + Send + Sync>;
type Stop = std::pin::Pin<Box<dyn Future<Output = ()> + Send + Sync>>;

/// Kept by the native owner after its caller disappears. Arm only when a
/// resource may exist, and disarm only after confirming cleanup.
#[doc(hidden)]
#[derive(Default)]
pub struct Cleanup {
    pub armed: bool,
    notify: Option<Report>,
    stop: Option<Stop>,
}

impl Cleanup {
    pub fn new(owner: Option<(Report, Stop)>) -> Self {
        let (notify, stop) = owner.unzip();
        Self {
            armed: false,
            notify,
            stop,
        }
    }

    pub fn until_stopped(
        &mut self,
        caller: oneshot::Receiver<()>,
    ) -> impl Future<Output = ()> + use<> {
        let stop = self.stop.take();
        async move {
            if let Some(stop) = stop {
                tokio::select! { _ = caller => (), () = stop => () }
            } else {
                let _ = caller.await;
            }
        }
    }
}

impl std::fmt::Debug for Cleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cleanup")
            .field("armed", &self.armed)
            .finish_non_exhaustive()
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(notify) = self.notify.take() {
            notify(!self.armed);
        }
    }
}

/// Hold the leader unreaped until the last group signal. A reaped PID
/// could already identify an unrelated process group.
struct Group {
    child: Option<Child>,
    pgid: Pid,
    permit: Option<OwnedSemaphorePermit>,
    // Drop after releasing the local slot.
    cleanup: Cleanup,
}

impl Group {
    fn spawn(
        command: &Command,
        permit: Option<OwnedSemaphorePermit>,
        mut cleanup: Cleanup,
    ) -> Result<(Self, ChildStdout, ChildStderr, Option<ChildStdin>), Error> {
        // Guard a std Child before any fallible pipe / reactor registration.
        let mut child = command.prepare().spawn().map_err(Error::Spawn)?;
        cleanup.armed = true;
        // A group signal to -1 would target every permitted process.
        let Some(pgid) = i32::try_from(child.id())
            .ok()
            .filter(|id| *id > 1)
            .and_then(Pid::from_raw)
        else {
            let _ = child.kill();
            reap_in_background(child, permit, cleanup, false);
            return Err(Error::Supervision(io::Error::other("invalid group id")));
        };
        let pipes = (child.stdout.take(), child.stderr.take());
        let input = child.stdin.take();
        let group = Self {
            child: Some(child),
            pgid,
            permit,
            cleanup,
        };
        let (Some(stdout), Some(stderr)) = pipes else {
            return Err(Error::Read(io::Error::other("child output pipe missing")));
        };
        let stdout = ChildStdout::from_std(stdout).map_err(Error::Read)?;
        let stderr = ChildStderr::from_std(stderr).map_err(Error::Read)?;
        let stdin = input
            .map(ChildStdin::from_std)
            .transpose()
            .map_err(|source| Error::Write {
                source,
                status: None,
            })?;
        Ok((group, stdout, stderr, stdin))
    }

    fn signal(&self, signal: Signal) -> io::Result<()> {
        fn delivered(result: Result<(), Errno>) -> io::Result<()> {
            match result {
                Ok(()) | Err(Errno::SRCH) => Ok(()),
                Err(e) => Err(e.into()),
            }
        }
        let group = delivered(kill_process_group(self.pgid, signal));
        if signal == Signal::KILL {
            // The direct child can move into another group. Signal its
            // still-owned PID even if the original group already disappeared.
            let leader = delivered(kill_process(self.pgid, signal));
            return group.and(leader);
        }
        group
    }

    async fn reap(&mut self, events: &mut unix::Signal) -> io::Result<ExitStatus> {
        loop {
            let child = self
                .child
                .as_mut()
                .ok_or_else(|| io::Error::other("lost child"))?;
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.child.take();
                    return Ok(status);
                }
                Err(e) if e.raw_os_error() == Some(Errno::CHILD.raw_os_error()) => {
                    self.child.take();
                    return Err(e);
                }
                Err(e) => return Err(e),
                Ok(None) => {
                    if events.recv().await.is_none() {
                        return Err(io::Error::other("child notifications closed"));
                    }
                }
            }
        }
    }

    async fn exited(&self, events: &mut unix::Signal) -> io::Result<()> {
        // Listen before spawn and always probe first. Multiple child exits
        // can collapse into one SIGCHLD.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        loop {
            match waitid(WaitId::Pid(self.pgid), options) {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => (),
                Err(Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
            if events.recv().await.is_none() {
                return Err(io::Error::other("child notifications closed"));
            }
        }
    }

    async fn supervise(
        mut self,
        mut events: unix::Signal,
        stop: oneshot::Receiver<()>,
        grace: Duration,
    ) -> io::Result<ExitStatus> {
        let stop = self.cleanup.until_stopped(stop);
        let observed = tokio::select! {
            biased;
            _ = stop => {
                let result = self.signal(Signal::TERM);
                // A child may still be cleaning up when the leader exits.
                if result.is_ok() && !grace.is_zero() {
                    sleep(grace).await;
                }
                result
            }
            result = self.exited(&mut events) => result,
        };
        // ECHILD means another reaper may have consumed this PID.
        if let Err(error) = &observed
            && error.raw_os_error() == Some(Errno::CHILD.raw_os_error())
        {
            self.child.take();
            return Err(Errno::CHILD.into());
        }
        let killed = self.signal(Signal::KILL);
        let status = self.reap(&mut events).await?;
        let signals = observed.and(killed);
        // Darwin reports EPERM for a group containing only zombies.
        // Confirm disappearance with signal 0 after reaping the leader.
        // Never send a real signal to an id that could now be recycled.
        #[cfg(target_os = "macos")]
        if let Err(error) = &signals
            && error.raw_os_error() == Some(Errno::PERM.raw_os_error())
            && group_gone(self.pgid).await
        {
            self.cleanup.armed = false;
            return Ok(status);
        }
        signals?;
        self.cleanup.armed = false;
        Ok(status)
    }
}

#[cfg(target_os = "macos")]
async fn group_gone(pgid: Pid) -> bool {
    // Orphaned descendants can remain zombies briefly after leader reap.
    for attempt in 0..=10 {
        match rustix::process::test_kill_process_group(pgid) {
            Err(Errno::SRCH) => return true,
            Err(Errno::PERM) if attempt < 10 => sleep(Duration::from_millis(10)).await,
            _ => return false,
        }
    }
    false
}

impl Drop for Group {
    fn drop(&mut self) {
        // Covers setup failures, owner abort and runtime teardown.
        if let Some(child) = self.child.take() {
            let killed = self.signal(Signal::KILL).is_ok();
            reap_in_background(
                child,
                self.permit.take(),
                std::mem::take(&mut self.cleanup),
                killed,
            );
        }
    }
}

/// Emergency path only. The runtime may already be shutting down. Keep
/// blocking waits off the executor, including on a failed pipe registration.
fn reap_in_background(
    mut child: Child,
    permit: Option<OwnedSemaphorePermit>,
    mut cleanup: Cleanup,
    killed: bool,
) {
    match child.try_wait() {
        Ok(None) => {
            let _ = std::thread::Builder::new()
                .name("solti-reap".into())
                .spawn(move || {
                    let reaped = child.wait().is_ok();
                    drop(permit);
                    cleanup.armed = !(killed && reaped);
                    drop(cleanup);
                });
        }
        result => {
            drop(permit);
            cleanup.armed = !(killed && result.is_ok());
        }
    }
}

type Pipes = (ChildStdout, ChildStderr);

/// If a caller disappears while the child is still running, pass the pipes
/// back to the owner. Its TERM handler may log before it releases a lock.
struct Handoff(Option<(Pipes, oneshot::Sender<Pipes>)>);

impl Drop for Handoff {
    fn drop(&mut self) {
        if let Some((pipes, sender)) = self.0.take() {
            let _ = sender.send(pipes);
        }
    }
}

async fn discard(receiver: oneshot::Receiver<Pipes>) {
    if let Ok((mut stdout, mut stderr)) = receiver.await {
        let mut out = tokio::io::sink();
        let mut err = tokio::io::sink();
        let _ = tokio::join!(
            tokio::io::copy(&mut stdout, &mut out),
            tokio::io::copy(&mut stderr, &mut err),
        );
    }
}

async fn feed(pipe: Option<ChildStdin>, input: Option<&[u8]>) -> io::Result<()> {
    if let (Some(mut pipe), Some(data)) = (pipe, input) {
        pipe.write_all(data).await?;
    }
    Ok(())
}

async fn deadline(limit: Option<Duration>) {
    match limit {
        Some(limit) if limit.is_zero() => (),
        Some(limit) => sleep(limit).await,
        None => pending().await,
    }
}

#[doc(hidden)]
pub async fn run(
    command: &Command,
    executor: Option<&Local>,
    cancel: impl Future<Output = ()>,
    inspect: impl FnMut(Stream, &[u8]),
    emit: impl FnMut(Stream, &[u8]),
    cleanup: Cleanup,
) -> Result<Output, Error> {
    command.validate()?;
    let mut interrupt = pin!(async {
        tokio::select! {
            biased;
            () = cancel => Error::Cancelled,
            () = deadline(command.timeout) => Error::Timeout,
        }
    });
    // Cancellation that is already visible must cause no host side effects.
    tokio::select! {
        biased;
        reason = &mut interrupt => return Err(reason),
        () = ready(()) => (),
    }
    let permit = executor.map(Local::admit).transpose()?;
    let events = unix::signal(SignalKind::child()).map_err(Error::Supervision)?;
    let (group, stdout, stderr, stdin) = Group::spawn(command, permit, cleanup)?;

    // The owner survives dropping this future or a panic in a user callback.
    // Closing the channel is the stop request, even before the first poll.
    let (sender, stop) = oneshot::channel();
    let mut request = Some(sender);
    let (transfer, abandoned) = oneshot::channel();
    let mut handoff = Handoff(Some(((stdout, stderr), transfer)));
    let supervise = group.supervise(events, stop, command.grace);
    let mut owner = tokio::spawn(async move {
        tokio::pin!(supervise);
        tokio::select! {
            biased;
            status = &mut supervise => status,
            () = discard(abandoned) => supervise.await,
        }
    });
    let Some(((stdout, stderr), _)) = &mut handoff.0 else {
        return Err(Error::Read(io::Error::other("missing output handoff")));
    };
    let mut pipes = pin!(output::drain(
        stdout,
        stderr,
        &command.output,
        inspect,
        emit
    ));
    // A blocked write must not prevent draining the child's output or
    // signalling cancellation. Drop the writer on stop to deliver EOF.
    let mut input = pin!(feed(stdin, command.expose_stdin()));
    let mut writing = true;
    let mut input_error = None;
    let mut interrupted = None;
    let mut drained = None;
    let status = loop {
        tokio::select! {
            biased;
            error = &mut interrupt, if interrupted.is_none() => {
                interrupted = Some(error);
                input.set(feed(None, None));
                writing = false;
                request.take();
            }
            write = &mut input, if writing => {
                writing = false;
                if let Err(error) = write {
                    // A child may close stdin before reporting its own exit status.
                    if error.kind() != io::ErrorKind::BrokenPipe {
                        request.take();
                    }
                    input_error = Some(error);
                }
            }
            status = &mut owner => {
                break status.map_err(|e| Error::Supervision(io::Error::other(e)))?
                    .map_err(Error::Supervision)?;
            }
            result = &mut pipes, if drained.is_none() => {
                if result.is_err() {
                    request.take();
                }
                drained = Some(result);
            }
        }
    };
    if writing {
        // The leader exited before acknowledging all input. Never wait on
        // a stray descendant holding a copy of the read end.
        input_error = Some(io::ErrorKind::BrokenPipe.into());
    }
    input.set(feed(None, None));
    let capture = match drained {
        Some(result) => result,
        None => timeout(command.drain, pipes)
            .await
            .map_err(|_| Error::DrainTimeout)?,
    }
    .map_err(Error::Read)?;
    if let Some(error) = interrupted {
        return Err(error);
    }
    if let Some(source) = input_error {
        return Err(Error::Write {
            source,
            status: Some(status),
        });
    }
    Ok(capture.finish(status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::test_kill_process;

    #[tokio::test]
    async fn abort_between_spawn_and_owner_start_kills_and_reaps() {
        let cmd = Command::new("/bin/sleep").arg("20");
        let (group, _, _, _) = Group::spawn(&cmd, None, Cleanup::default()).unwrap();
        let leader = group.pgid;
        drop(group);
        timeout(Duration::from_secs(3), async {
            while test_kill_process(leader) != Err(Errno::SRCH) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropped owner did not reap its child");
    }

    #[tokio::test]
    async fn kill_also_reaches_child_outside_original_group() {
        // Simulate a leader that moved to our group. Only its individual
        // PID is usable. No signal may be sent to our own group.
        let child = std::process::Command::new("/bin/sleep")
            .arg("20")
            .spawn()
            .unwrap();
        let pid = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        assert!(pid.as_raw_nonzero().get() > 1);
        let group = Group {
            child: Some(child),
            pgid: pid,
            permit: None,
            cleanup: Cleanup::default(),
        };
        let events = unix::signal(SignalKind::child()).unwrap();
        let (tx, rx) = oneshot::channel();
        drop(tx);
        let status = timeout(
            Duration::from_secs(3),
            group.supervise(events, rx, Duration::ZERO),
        )
        .await
        .expect("direct child was not terminated")
        .unwrap();
        assert!(!status.success());
        assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
    }
}

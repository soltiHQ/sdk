use std::{
    ffi::OsString, fmt, future::ready, os::unix::process::ExitStatusExt, path::PathBuf,
    process::ExitStatus,
};

use solti_process::{Command, Error, Executor, Output, Stream};

use crate::script::Script;

/// Recorded command invocation. Stdin contents and environment values are
/// omitted. Arguments may contain sensitive data. Use synthetic fixtures.
#[derive(Clone)]
pub struct ProcessCall {
    /// Requested executable.
    pub program: PathBuf,
    /// Ordered, literal argument list.
    pub arguments: Vec<OsString>,
    /// Names of variables set in the child environment.
    pub environment_keys: Vec<OsString>,
    /// Optional working directory.
    pub working_directory: Option<PathBuf>,
    /// Size of the supplied input, if present.
    pub stdin_len: Option<usize>,
}

impl fmt::Debug for ProcessCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessCall")
            .field("arguments", &self.arguments.len())
            .field("environment_keys", &self.environment_keys.len())
            .finish_non_exhaustive()
    }
}

/// One simulated exit with raw stdout and stderr.
/// The command's output policy runs when the transcript is consumed.
#[derive(Clone)]
pub struct Transcript {
    code: u8,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl fmt::Debug for Transcript {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transcript")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

impl Transcript {
    /// Simulates a normal exit with explicit byte streams and exit code.
    pub fn new(code: u8, stdout: impl AsRef<[u8]>, stderr: impl AsRef<[u8]>) -> Self {
        Self {
            code,
            stdout: stdout.as_ref().to_vec(),
            stderr: stderr.as_ref().to_vec(),
        }
    }

    /// Simulates a successful process with empty stderr.
    pub fn success(stdout: impl AsRef<[u8]>) -> Self {
        Self::new(0, stdout, [])
    }
}

/// A process executor replaying scripted exits or errors without spawning.
///
/// Each accepted invocation consumes one response. Invalid commands and
/// cancellation visible on the first poll leave the sequence untouched.
/// Replay is synchronous, stdout first. Use native tests for timing, concurrent
/// streams and signals. Use `Err(Error::Timeout)` to simulate a deadline.
///
/// ```
/// use solti_process::{Command, Executor};
/// use solti_test::{MockExecutor, Transcript};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let mock = MockExecutor::new([Ok(Transcript::success("ready\n"))]);
/// let cmd = Command::new("/local/check").arg("--short");
/// let output = mock.execute(&cmd, std::future::pending(), |_, _| {}).await?;
/// assert_eq!(output.stdout, b"ready\n");
/// assert_eq!(mock.take()[0].arguments, ["--short"]);
/// mock.assert_done();
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct MockExecutor {
    script: Script<ProcessCall, Result<Transcript, Error>>,
}

impl fmt::Debug for MockExecutor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockExecutor")
            .field("remaining", &self.remaining())
            .finish_non_exhaustive()
    }
}

impl MockExecutor {
    /// Queues process outcomes. Clones share one ordered script.
    /// Invocations beyond the supplied responses panic.
    pub fn new(replies: impl IntoIterator<Item = Result<Transcript, Error>>) -> Self {
        Self {
            script: Script::new(replies),
        }
    }

    /// Takes the command history since the previous call.
    pub fn take(&self) -> Vec<ProcessCall> {
        self.script.take()
    }

    /// Number of unconsumed outcomes.
    pub fn remaining(&self) -> usize {
        self.script.remaining()
    }

    /// Checks that every scripted outcome was used exactly once.
    ///
    /// # Panics
    /// Panics if calls were missing or the mock was invoked too many times.
    #[track_caller]
    pub fn assert_done(&self) {
        self.script.assert_done();
    }
}

impl Executor for MockExecutor {
    async fn execute(
        &self,
        command: &Command,
        cancel: impl Future<Output = ()> + Send,
        emit: impl FnMut(Stream, &[u8]) + Send,
    ) -> Result<Output, Error> {
        command.validate()?;
        tokio::select! {
            biased;
            () = cancel => return Err(Error::Cancelled),
            () = ready(()) => (),
        }
        let transcript = self.script.next(ProcessCall {
            program: command.program().to_owned(),
            arguments: command.arguments().to_owned(),
            environment_keys: command.environment().keys().cloned().collect(),
            working_directory: command.working_directory().map(ToOwned::to_owned),
            stdin_len: command.expose_stdin().map(<[u8]>::len),
        })?;
        command.replay(
            ExitStatus::from_raw(i32::from(transcript.code) << 8),
            &transcript.stdout,
            &transcript.stderr,
            emit,
        )
    }
}

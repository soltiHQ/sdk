use std::{
    collections::{BTreeMap, btree_map::Entry},
    ffi::OsString,
    fmt,
    future::{Future, pending},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{self, Stdio},
    sync::Arc,
    time::Duration,
};

use zeroize::Zeroizing;

use crate::{
    Error, Output, Stream, group,
    output::{self, Policy},
};

/// Maximum number of bytes accepted by [`Command::stdin`] or [`Command::secret_stdin`].
pub const MAX_STDIN_BYTES: usize = 1024 * 1024;

/// Host-owned command templates indexed by exact operation name.
///
/// The request can select an entry. It cannot override the program, arguments,
/// environment, working directory or output policy. Store executables and their
/// configuration in trusted, access-controlled locations. The allowlist does
/// not sandbox the command or pin paths against filesystem changes.
#[derive(Debug, Default)]
pub struct Allowlist(BTreeMap<String, Command>);

impl Allowlist {
    /// Starts with no authorized commands.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a complete command. Duplicate names leave the original intact.
    ///
    /// # Errors
    /// Rejects blank names, invalid configurations and duplicate registrations.
    pub fn allow(&mut self, name: impl Into<String>, command: Command) -> Result<(), Error> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(Error::Invalid("empty operation name"));
        }
        command.validate()?;
        match self.0.entry(name) {
            Entry::Vacant(slot) => {
                slot.insert(command);
                Ok(())
            }
            Entry::Occupied(_) => Err(Error::Duplicate),
        }
    }

    /// Selects a local command by exact name.
    ///
    /// # Errors
    /// Returns [`Error::Denied`] for any unknown operation.
    pub fn resolve(&self, name: &str) -> Result<&Command, Error> {
        self.0.get(name).ok_or(Error::Denied)
    }
}

/// Reusable trusted command with a fresh process group on each run.
///
/// The environment starts empty. Stdin defaults to EOF. Stdout and stderr are
/// drained concurrently. Arguments are passed directly without shell expansion.
/// Paths are resolved by the OS at spawn time.
#[derive(Clone)]
#[must_use]
pub struct Command {
    program: PathBuf,
    args: Vec<OsString>,
    env: BTreeMap<OsString, OsString>,
    cwd: Option<PathBuf>,
    input: Option<Arc<Zeroizing<Vec<u8>>>>,
    pub(super) timeout: Option<Duration>,
    pub(super) grace: Duration,
    pub(super) drain: Duration,
    pub(super) output: Policy,
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command")
            .field("timeout", &self.timeout)
            .field("grace", &self.grace)
            .field("drain", &self.drain)
            .finish_non_exhaustive()
    }
}

impl Command {
    /// Selects an absolute executable path. Only use trusted local input here.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            input: None,
            timeout: None,
            grace: Duration::from_secs(2),
            drain: Duration::from_secs(2),
            output: Policy::default(),
        }
    }

    /// Absolute executable requested by the trusted application.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Literal arguments in invocation order. These may contain sensitive values.
    pub fn arguments(&self) -> &[OsString] {
        &self.args
    }

    /// Child environment. Values may be sensitive.
    pub fn environment(&self) -> &BTreeMap<OsString, OsString> {
        &self.env
    }

    /// Requested working directory, or `None` to inherit the host's.
    pub fn working_directory(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    /// Replaces stdin with a bounded byte sequence, including embedded NUL.
    /// Writes run concurrently with pipe reads and close the pipe at EOF.
    ///
    /// If the child closes stdin early, execution continues until exit,
    /// cancellation or the configured [timeout](Self::timeout). There is no
    /// default deadline. An incomplete write returns [`Error::Write`] with the
    /// child's status even if it exited successfully.
    ///
    /// # Errors
    /// Rejects inputs longer than [`MAX_STDIN_BYTES`] before copying.
    pub fn stdin(mut self, bytes: impl AsRef<[u8]>) -> Result<Self, Error> {
        let bytes = bytes.as_ref();
        if bytes.len() > MAX_STDIN_BYTES {
            return Err(Error::Invalid("stdin exceeds size limit"));
        }
        self.input = Some(Arc::new(Zeroizing::new(bytes.to_vec())));
        Ok(self)
    }

    /// Writes sensitive input with the same delivery rules as [`Self::stdin`].
    /// Disables all output publication and capture.
    /// This remains in force if stdin is later replaced. A trusted local
    /// [inspector](Self::inspect_until) can still see raw bytes. Command clones
    /// share one input buffer, zeroized on final drop. The caller owns its source.
    ///
    /// # Errors
    /// Rejects inputs longer than [`MAX_STDIN_BYTES`].
    pub fn secret_stdin(mut self, bytes: impl AsRef<[u8]>) -> Result<Self, Error> {
        self.output.private = true;
        self.stdin(bytes)
    }

    /// Exposes stdin, including secrets, to a trusted executor. Never log these bytes.
    pub fn expose_stdin(&self) -> Option<&[u8]> {
        self.input.as_ref().map(|input| input.as_slice())
    }

    /// Appends one literal argument.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends literal arguments in order.
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets one child environment variable, replacing any prior value.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Sets child environment variables. The last value for a key wins.
    pub fn envs<K, V>(mut self, env: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        for (key, value) in env {
            self.env.insert(key.into(), value.into());
        }
        self
    }

    /// Sets an absolute working directory. Defaults to the agent directory.
    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Sets a deadline for execution. Cleanup has its own grace and drain limits.
    /// The default has no deadline. A zero duration prevents spawning.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the interval between group `SIGTERM` and `SIGKILL`. Defaults to 2 s.
    pub fn grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// Bounds the final pipe drain after the leader is reaped. Defaults to 2 s.
    pub fn drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain = timeout;
        self
    }

    /// Sets the capture budget per pipe, in bytes. Defaults to 64 KiB.
    /// Zero disables retention. Streaming continues after the budget is spent.
    pub fn capture_limit(mut self, bytes: usize) -> Self {
        self.output.capture_limit = bytes;
        self
    }

    /// Sets the raw line limit in bytes, excluding LF. Defaults to 16 KiB.
    /// Overlong lines are drained and discarded whole, including the prefix.
    pub fn line_limit(mut self, bytes: usize) -> Self {
        self.output.line_limit = bytes;
        self
    }

    /// Replaces each line containing this literal byte sequence with
    /// `[REDACTED]` before filtering, capture and streaming. Calls accumulate.
    /// Empty and multiline literals fail validation. Encoded, fragmented or
    /// transformed secrets need application-specific output handling.
    pub fn redact(mut self, secret: impl AsRef<[u8]>) -> Self {
        self.output
            .secrets
            .push(Zeroizing::new(secret.as_ref().to_vec()));
        self
    }

    /// Retains only sanitized lines that pass the predicate. Calls accumulate.
    /// Predicates run synchronously on the I/O path and must not block.
    pub fn filter_lines(
        mut self,
        keep: impl Fn(Stream, &[u8]) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.output.filters.push(Arc::new(keep));
        self
    }

    /// Checks local policy before spawning or registering the command.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for relative paths, malformed arguments,
    /// environment variables or redaction literals.
    pub fn validate(&self) -> Result<(), Error> {
        if !self.program.is_absolute() || self.cwd.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err(Error::Invalid("paths must be absolute"));
        }
        if self.program.as_os_str().as_encoded_bytes().contains(&0)
            || self
                .cwd
                .as_ref()
                .is_some_and(|p| p.as_os_str().as_encoded_bytes().contains(&0))
            || self
                .args
                .iter()
                .any(|arg| arg.as_encoded_bytes().contains(&0))
        {
            return Err(Error::Invalid("NUL in path or argument"));
        }
        if self.env.iter().any(|(k, v)| {
            k.is_empty()
                || k.as_encoded_bytes().contains(&b'=')
                || k.as_encoded_bytes().contains(&0)
                || v.as_encoded_bytes().contains(&0)
        }) {
            return Err(Error::Invalid("invalid environment variable"));
        }
        if self
            .output
            .secrets
            .iter()
            .any(|s| s.is_empty() || s.contains(&b'\n'))
        {
            return Err(Error::Invalid("expected nonempty single-line secret"));
        }
        Ok(())
    }

    /// Executes a fresh process, preserving nonzero status for inspection.
    ///
    /// In an Agent handler, use `solti::process::run(&ctx, &command)` to
    /// register cleanup with the agent if the attempt times out.
    ///
    /// # Errors
    /// Returns configuration, spawn, supervision, deadline or pipe failures.
    pub async fn run(&self) -> Result<Output, Error> {
        self.run_until(pending()).await
    }

    /// Executes until completion or a caller-provided cancellation signal.
    /// Passing `ctx.cancelled()` alone does not register cleanup with the agent.
    ///
    /// # Errors
    /// As [`Self::run`], plus [`Error::Cancelled`] on cancellation.
    pub async fn run_until(&self, cancel: impl Future<Output = ()>) -> Result<Output, Error> {
        self.stream_until(cancel, |_, _| {}).await
    }

    /// Streams sanitized lines until the process finishes.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::run`].
    pub async fn stream(&self, emit: impl FnMut(Stream, &[u8])) -> Result<Output, Error> {
        self.stream_until(pending(), emit).await
    }

    /// Streams complete sanitized lines without LF, including a partial last line.
    ///
    /// The callback can borrow local state. It runs synchronously, must return
    /// promptly, and continues receiving lines throughout graceful cancellation.
    /// The collected [`Output`] preserves line endings up to the capture limit.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::run_until`]. Cancellation and
    /// timeouts wait for process cleanup before returning.
    pub async fn stream_until(
        &self,
        cancel: impl Future<Output = ()>,
        emit: impl FnMut(Stream, &[u8]),
    ) -> Result<Output, Error> {
        self.inspect_until(cancel, |_, _| {}, emit).await
    }

    /// Separates trusted, stateful analysis from public output.
    ///
    /// `inspect` receives raw, bounded lines **before** redaction and filtering,
    /// including possible secrets. Keep these bytes local. Only sanitized lines
    /// reach `emit` and the returned capture. Oversized lines are never exposed.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::run_until`].
    pub async fn inspect_until(
        &self,
        cancel: impl Future<Output = ()>,
        inspect: impl FnMut(Stream, &[u8]),
        emit: impl FnMut(Stream, &[u8]),
    ) -> Result<Output, Error> {
        group::run(self, None, cancel, inspect, emit, group::Cleanup::default()).await
    }

    /// Applies this command's real publication policy to mock stdout followed
    /// by mock stderr without spawning a process.
    ///
    /// # Errors
    /// Rejects invalid commands with [`Error::Invalid`].
    pub fn replay(
        &self,
        status: process::ExitStatus,
        stdout: &[u8],
        stderr: &[u8],
        emit: impl FnMut(Stream, &[u8]),
    ) -> Result<Output, Error> {
        self.validate()?;
        Ok(output::replay(&self.output, status, stdout, stderr, emit))
    }

    pub(super) fn prepare(&self) -> process::Command {
        let mut command = process::Command::new(&self.program);
        command
            .args(&self.args)
            .env_clear()
            .envs(&self.env)
            .stdin(if self.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        command
    }
}

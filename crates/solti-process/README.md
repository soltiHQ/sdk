# solti-process

Run local commands from an async Rust workload on macOS or Linux. The crate depends on Tokio and has no dependency on Tenure, a task catalog or a network protocol.

## Inside an Agent handler

Use `solti::process::run(&ctx, &command)`, `run_with`, `inspect` or
`inspect_with` with the built-in executor. These calls register cleanup
with the agent. If an attempt times out, the next pass for the same ID
waits for cleanup. Direct `command.run()` and `command.run_until(ctx.cancelled())`
do not register it. A process can still be stopping as a new pass begins.

To catch accidental direct calls, put this optional `clippy.toml` in the
application that uses the `solti` facade with the `process` feature.

```toml
disallowed-methods = [
    "solti::process::Command::run",
    "solti::process::Command::run_until",
    "solti::process::Command::stream",
    "solti::process::Command::stream_until",
    "solti::process::Command::inspect_until",
    "solti::process::Local::run",
    "solti::process::Local::inspect_until",
    "solti::process::Executor::execute",
]
```

Run `cargo clippy --locked --all-targets -- -D clippy::disallowed_methods`
in the application's CI. This checks the listed methods wherever the lint is
enabled, including standalone code. For an intentional standalone call,
use a narrow exception such as `#[expect(clippy::disallowed_methods, reason = "startup check")]`
on the startup function. Ordinary `cargo build` and unlisted APIs such as
`std::process::Command` are outside this check.

## Choose who controls execution

For a request from another system, authorize a name against locally constructed commands. Unknown names fail closed. The request has no field for arguments, shell text, environment variables, paths or output settings.

```rust
use std::time::Duration;
use solti_process::{Allowlist, Command, Error};

fn policy() -> Result<Allowlist, Error> {
    let mut local = Allowlist::new();
    local.allow(
        "check",
        Command::new("/opt/tools/check")
            .args(["--format", "summary"])
            .env("LANG", "C")
            .current_dir("/var/empty")
            .timeout(Duration::from_secs(30))
            .grace(Duration::from_secs(3)),
    )?;
    Ok(local)
}

async fn run(name: &str, stop: impl Future<Output = ()>) -> Result<bool, Error> {
    let local = policy()?;
    let output = local.resolve(name)?.run_until(stop).await?;
    output.check()?;
    Ok(!output.truncated && output.stdout == b"clean\n")
}
```

Trusted application code can also construct a command per invocation. Validate domain input before selecting arguments, especially for interpreters, tools with plugin or config discovery, and programs accepting user-controlled flags. Giving a remote author full command construction delegates execution with the agent's privileges.

Use absolute paths and host-controlled executables and directories. The process inherits the agent's OS credentials and filesystem access. This crate creates a process group and clears the environment. It does not confine file access, isolate credentials, police inherited file descriptors, pin files against replacement, or prevent descendants leaving the group. Use a separate OS trust boundary for untrusted code.

## Inspect streaming output

Inside a Solti workload, use `solti::process::inspect(&ctx, &cmd, callback)`
or `inspect_with(&ctx, &local, &cmd, callback)` to share a `Local` budget.
The inspector sees raw lines that may contain secrets. Both calls use the
context for cancellation and forward sanitized lines to its output sink.
See the [external consumer](../../examples/consumer/src/main.rs).

Each pipe has its own line buffer. For `stream`, redaction replaces the entire matching line before all filters, the callback and capture. The callback sees each retained line without its LF and can borrow local state. It should return promptly. Records have per-pipe ordering with no guaranteed order across pipes.

```rust
use solti_process::{Command, Stream};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut summaries = 0;
    let result = Command::new("/bin/echo")
        .arg("changed=0")
        .line_limit(4096)
        .capture_limit(0)
        .filter_lines(|stream, bytes| stream == Stream::Stdout && bytes.starts_with(b"changed="))
        .stream(|_, line| {
            if line == b"changed=0" {
                summaries += 1;
            }
        })
        .await?;

    result.check_with(|out| {
        if out.status.success() && out.oversized_lines == 0 && summaries == 1 {
            Ok(())
        } else {
            Err("summary check failed")
        }
    })?;
    Ok(())
}
```

Oversized lines are discarded whole, including unterminated lines. Capture stops for a pipe when another complete line would exceed its budget. Streaming continues. Check `truncated` before interpreting a captured summary, or `oversized_lines` when using only streaming. For secrets spanning multiple lines or transformed by a tool, prefer a positive output filter and emit only known-safe facts. Arguments and environment variables may be visible to other local processes.

## Stop and drain

- `run_until` and `stream_until` accept any future resolving to `()`. A ready signal skips process creation.
- Cancellation and the command timeout request group `SIGTERM`. The full grace interval protects descendants even when the leader exits early. The owner then sends `SIGKILL` to the group and the direct child, and reaps the leader.
- On natural exit, the owner observes the unreaped leader with `waitid(WNOWAIT)`, kills residual group members and reaps the leader. This prevents a recycled group ID receiving a real signal.
- The final output drain has a separate timeout. A signal, monitoring or pipe failure can override cancellation. An unsuccessful exit is available for inspection until the caller applies `check()` or a custom verdict.
- Keep a Tokio runtime with I/O, time and child notifications alive. A dropped caller hands its pipes to the owner task, which discards further output during cleanup. The caller no longer waits for completion. Runtime teardown allows only best-effort cleanup.
- Set the process timeout shorter than any outer timeout and allow room for grace and drain. Blocking callbacks, uninterruptible OS operations and losing permission to signal a child can delay cleanup. Avoid competing child reapers or automatic `SIGCHLD` reaping.

## Budget and substitute process execution

`Local::new(n)` bounds process groups across clones. Admission returns `Error::Busy` immediately when all slots are occupied. A caller dropping its future leaves a slot charged to the asynchronous cancellation path. After stopping submissions, `Local::drain` waits for owners, including detached cleanup. A caller can still be draining its final output. Direct command methods bypass this optional execution budget.

```rust
use solti_process::{Command, Error, Executor, Local};

async fn check(backend: &impl Executor) -> Result<bool, Error> {
    let command = Command::new("/bin/cat").stdin("ready\n")?;
    let output = backend
        .execute(&command, std::future::pending(), |_, _| {})
        .await?;
    Ok(output.status.success() && output.stdout == b"ready\n")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let backend = Local::new(4)?;
    assert!(check(&backend).await?);
    backend.drain().await;
    Ok(())
}
```

A mock can inspect the local program, literal arguments, child environment and working directory. `Command::replay` runs the same bounded publication pipeline over supplied stdout followed by stderr. Use `Command::expose_stdin` only inside trusted executors.

## Private analysis and stdin

Both `stdin` and `secret_stdin` accept up to 1 MiB. The executor writes input while draining output and closes the pipe when the write finishes. A successful write means the pipe accepted the bytes. The child may have read only some of them. Command clones share a buffer zeroized on final drop. The caller owns the original bytes.

If the child closes stdin early (`BrokenPipe`), the executor keeps draining output and waits for the child to exit. An incomplete write returns `Error::Write { source, status }` even on exit code 0. The status includes the exit code or terminating signal. It is `None` if setting up the input pipe failed.

By default, a child that closes stdin and keeps running can hold a `Local` slot indefinitely. Set `Command::timeout` or use `run_until` to bound the wait. Timeout and cancellation still request group termination and take precedence over an incomplete write. Other write errors request termination immediately.

`secret_stdin` disables capture and publication, including on mock replay. `inspect_until` on a command or local executor gives a trusted in-process analyzer bounded raw lines before publication policy. Restrict this callback to local processing. It can see sensitive content even when the output is completely suppressed.

```rust
use solti_process::{Command, Error, Local};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let backend = Local::new(1)?;
    let cmd = Command::new("/bin/cat").secret_stdin(b"sample")?;
    let mut verified = false;
    let output = backend.inspect_until(
        &cmd,
        std::future::pending(),
        |_, line| verified |= line == b"sample",
        |_, _| panic!("suppressed data reached publication"),
    ).await?;
    output.check()?;
    assert!(verified && output.stdout.is_empty());
    Ok(())
}
```

//! # Podium-connected agent
//!
//! Podium desired spec -> `Control` long-poll -> core -> subprocess runner -> this binary.
//! The agent opens the gRPC connection to Podium and listens on no port.
//! It declares its runner's workload types; Podium displays its status, runs and live output.
//! The demo child prints for 30 seconds and exits successfully, without a shell,
//! files, network connections or external services.
//!
//! Run from the SDK root:
//! `cargo run --locked -p solti --example agent_podium --features control,exec-subprocess`.
//! See `examples/podium/README.md` next to this file for the complete walkthrough.
//! `--print-podium-spec` emits the exact Podium REST request for this executable:
//! an `exec.solti.io/v1` `Subprocess` workload bound to the schema fingerprint the agent declares.
//! `--demo-task` is the child mode; it does not start an agent.
//! The agent logs to stderr, INFO and above by default; `RUST_LOG` takes an `EnvFilter` expression.

use std::{env, io, io::Write, sync::Arc, time::Duration};

use solti::{
    control::{Control, ControlConfig, MonotonicUptime},
    core::SupervisorApi,
    exec::subprocess::{
        SubprocessMode, SubprocessRunner, SubprocessSpec, register_subprocess_runner,
    },
    model::{AgentCapabilities, AgentId, Flag, TaskEnv, Token, Workload},
    runner::RunnerRouter,
};
use tracing_subscriber::EnvFilter;

type ExampleResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const DEFAULT_AGENT_ID: &str = "podium-example-agent";
const DEFAULT_AGENT_NAME: &str = "Podium example agent";
const DEFAULT_PODIUM: &str = "http://127.0.0.1:50061";

const DEMO_MODE: &str = "--demo-task";

fn value(name: &str, default: &str) -> ExampleResult<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.into()),
        Err(error) => Err(error.into()),
    }
}

fn agent_id() -> ExampleResult<AgentId> {
    Ok(AgentId::new(value("SOLTI_AGENT_ID", DEFAULT_AGENT_ID)?)?)
}

/// Prints the agent's `tracing` events as text on stderr.
///
/// `RUST_LOG` sets the filter, an `EnvFilter` expression such as `debug` or
/// `info,solti_control=debug`. Without it, INFO and above are printed.
fn init_logging() -> ExampleResult {
    let filter = match env::var("RUST_LOG") {
        Ok(directives) => EnvFilter::try_new(directives)?,
        Err(env::VarError::NotPresent) => EnvFilter::new("info"),
        Err(error) => return Err(error.into()),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(false)
        .try_init()
        .map_err(io::Error::other)?;
    Ok(())
}

/// Registers the runners this agent serves; Podium sees exactly their declared types.
fn register_runners(router: &mut RunnerRouter) -> ExampleResult<Arc<SubprocessRunner>> {
    Ok(register_subprocess_runner(router, "default")?)
}

fn executable() -> ExampleResult<String> {
    env::current_exe()?
        .into_os_string()
        .into_string()
        .map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "example path must be UTF-8").into()
        })
}

/// The Podium create request: the spec envelope and its workload, bound to the schema
/// fingerprint of the first registered runner that declares the body's type.
/// Podium's placement evaluates that same runner.
fn podium_spec(
    agent_id: &AgentId,
    capabilities: &AgentCapabilities,
) -> ExampleResult<serde_json::Value> {
    let workload = Workload::from_body(&SubprocessSpec::new(
        SubprocessMode::Command {
            command: executable()?,
            args: vec![DEMO_MODE.into()],
        },
        TaskEnv::new(),
        None,
        Flag::enabled(),
    ))?;
    let fingerprint = capabilities
        .runners()
        .iter()
        .flat_map(|runner| runner.workload_types())
        .find(|declared| {
            declared.api_version() == workload.api_version() && declared.kind() == workload.kind()
        })
        .map(|declared| declared.fingerprint().clone())
        .ok_or_else(|| {
            io::Error::other(format!(
                "no registered runner declares {}/{}",
                workload.api_version(),
                workload.kind(),
            ))
        })?;
    Ok(serde_json::json!({
        "name": "SDK Podium demo",
        "slot": "podium-example",
        "workload": {
            "api_version": workload.api_version(),
            "kind": workload.kind(),
            "schema_fingerprint": fingerprint,
            "body": workload.body()
        },
        "timeout_ms": 60000,
        "restart_type": "never",
        "interval_ms": 0,
        "jitter": "none",
        "backoff_first_ms": 1000,
        "backoff_max_ms": 5000,
        "backoff_factor": 2,
        "targets": [agent_id.as_str()],
        "target_labels": {},
        "runner_labels": {}
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExampleResult {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [mode] if mode == DEMO_MODE => return demo_task().await,
        [mode] if mode == "--print-podium-spec" => return print_podium_spec().await,
        [mode] if mode == "--help" || mode == "-h" => {
            println!(
                "agent_podium [--print-podium-spec | --demo-task]\n\
                 No arguments: connect to Podium over gRPC and reconcile its desired state.\n\
                 The agent listens on no port.\n\
                 Environment: SOLTI_PODIUM (gRPC endpoint), SOLTI_AGENT_ID, SOLTI_AGENT_NAME,\n\
                 SOLTI_AGENT_TOKEN (optional bearer token); RUST_LOG for the stderr log.\n\
                 Walkthrough: crates/solti/examples/podium/README.md"
            );
            return Ok(());
        }
        [] => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use --help for supported arguments",
            )
            .into());
        }
    }
    init_logging()?;
    println!(
        "solti: Podium-connected agent\n\
         Podium <- Control long-poll -> core -> subprocess runner\n\
         Demo command: {}\n\
         Demo arguments (JSON): [\"--demo-task\"]\n\
         Demo timeout: 60000ms; restart: never\n\
         Use --print-podium-spec for the exact create request and the README for Deploy/logs.",
        serde_json::to_string(&executable()?)?,
    );
    run().await
}

async fn print_podium_spec() -> ExampleResult {
    let agent_id = agent_id()?;
    let mut router = RunnerRouter::new();
    let runner = register_runners(&mut router)?;
    let spec = podium_spec(&agent_id, &router.capabilities());
    // Registration starts runner-owned workers; stop them before the process exits.
    let finalizer = runner.shutdown(Duration::from_secs(5)).await;
    println!("{}", serde_json::to_string_pretty(&spec?)?);
    finalizer?;
    Ok(())
}

async fn run() -> ExampleResult {
    let agent_id = agent_id()?;
    let name = value("SOLTI_AGENT_NAME", DEFAULT_AGENT_NAME)?;
    let endpoint = value("SOLTI_PODIUM", DEFAULT_PODIUM)?;
    let token = match env::var("SOLTI_AGENT_TOKEN") {
        Ok(token) => Some(Token::new(token)?),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };

    let mut router = RunnerRouter::new();
    let subprocess_runner = register_runners(&mut router)?;
    let run_result = async {
        let capabilities = router.capabilities();
        for runner in capabilities.runners() {
            for declared in runner.workload_types() {
                println!(
                    "[runner] runner={} declares {}/{} schemaFingerprint={}",
                    runner.name(),
                    declared.api_version(),
                    declared.kind(),
                    declared.fingerprint(),
                );
            }
        }
        let mut builder = ControlConfig::builder(agent_id.clone(), name, &endpoint, capabilities);
        if let Some(token) = token {
            // The example endpoint is plaintext loopback; production uses HTTPS.
            builder = builder.with_token(token).allow_insecure_token_transport();
        }
        let control = Control::new(builder.build()?, Arc::new(MonotonicUptime::new()))?;
        let supervisor = Arc::new(
            SupervisorApi::builder(router)
                .with_state_sink(control.state_sink())
                .with_output_sink(control.output_sink())
                .start()
                .await?,
        );

        let serve_result = async {
            control.start(&supervisor).await?;
            println!("[agent] id={agent_id}");
            println!("[podium] Long-polling {endpoint}; no port is opened.");
            println!("[shutdown] Ctrl-C or SIGTERM stops supervised tasks.");
            shutdown_signal().await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        }
        .await;
        let shutdown_result = supervisor
            .shutdown_with_timeout(Duration::from_secs(10))
            .await;
        serve_result?;
        shutdown_result?;
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    // Registering the runner starts owned workers; join them on setup failures too.
    let finalizer_result = subprocess_runner.shutdown(Duration::from_secs(5)).await;
    run_result?;
    finalizer_result?;
    println!("[shutdown] Control, core and subprocess runner stopped.");
    Ok(())
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn demo_task() -> ExampleResult {
    writeln!(io::stderr(), "podium-demo stderr: started")?;
    for tick in 1..=30 {
        writeln!(io::stdout(), "podium-demo stdout tick={tick:02}/30")?;
        io::stdout().flush()?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    writeln!(io::stderr(), "podium-demo stderr: finished successfully")?;
    Ok(())
}

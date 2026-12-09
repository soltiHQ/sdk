# SDK agent with Podium

Run a real SDK agent, deploy a task from Podium, and inspect its execution and
live output. Podium owns the saved specification and desired-state deployment;
the agent's core, runner, and Taskvisor own execution.

The agent declares its workload types: `exec.solti.io/v1` `Subprocess`, with a
JSON Schema of its body. It sends the schema's fingerprint with every Poll and
sends the schema when Podium asks. Podium validates a spec's body
against that schema before it deploys it.

The agent is a gRPC client: it long-polls Podium for its desired tasks, reports
their state, and uploads their output. It opens every connection and listens on
no port.

The demo runs this same executable in `--demo-task` mode. It writes 30 small
stdout ticks, writes start/finish messages to stderr, and exits successfully
after about 30 seconds. It uses no shell or external services.

## Start Podium

These commands assume sibling `podium/` and `sdk/` checkouts. Start both
terminals in their parent directory. Use the Go toolchain that Podium's `go.mod`
requires and the Rust toolchain required by the SDK workspace.

In the first terminal:

```sh
cd podium
task prepare
GIT_OPTIONAL_LOCKS=0 GOMAXPROCS=2 go build -buildvcs=false -p=2 \
  -o /tmp/solti-podium-example ./cmd
export SOLTI_AUTH_JWT_SECRET="$(openssl rand -hex 32)"
/tmp/solti-podium-example \
  --config ../sdk/crates/solti/examples/podium/podium.yaml
```

`task prepare` generates Podium's Go bindings and UI templates and fetches its
UI assets, which a fresh checkout lacks; it needs Task and Docker, as Podium's
README describes.

Open <http://127.0.0.1:9080>. Sign in as `admin` with the password that Podium
logs once, at WARN with the prefix `ephemeral mode:`, at every start: the memory
backend keeps no data directory, so each start seeds a new administrator
password. The configuration contains no secret. `SOLTI_*` environment overrides
take precedence over the YAML; use the example values below for this local
instance.

| Boundary | Address |
|---|---|
| Podium UI and JSON API | `127.0.0.1:9080` |
| Podium gRPC, where agents connect | `127.0.0.1:50061` |

This configuration uses `cluster.backend: memory`: Podium keeps its state in
memory and loses it, specifications, history and stored output included, when it
stops. It binds to loopback and turns agent authentication off
(`agent_auth.require: false`), so the agent connects over plaintext without a
token. Podium warns at every start that any host that reaches its gRPC listener
can register agents; on loopback that is only this machine. It is a local
example, not a network deployment configuration.

## Start the SDK agent

In the second terminal:

```sh
cd sdk
cargo build --locked -j2 -p solti --example agent_podium \
  --features control,exec-subprocess
export SOLTI_PODIUM=http://127.0.0.1:50061
./target/debug/examples/agent_podium --print-podium-spec
./target/debug/examples/agent_podium
```

If `CARGO_TARGET_DIR` is set, use its example-binary path instead. The print mode
exits after producing JSON; the normal mode runs the agent until Ctrl-C.
It connects as `Podium example agent` with ID `podium-example-agent` and declares
the registered `default` subprocess runner with its `exec.solti.io/v1` `Subprocess`
type. In Podium, open **Agents** and select this agent.

`--print-podium-spec` prints the exact Podium create-spec request, including the
absolute executable path and the schema fingerprint of the type the agent
declares. The command runs on the agent host, so keep that binary available while
its specification is deployed.

The agent prints each declared type with its schema fingerprint at start and
writes its log to stderr, INFO and above by default. `RUST_LOG` takes an
`EnvFilter` expression to change the level: `RUST_LOG=info,solti_control=debug`
adds the control client's DEBUG events, and `RUST_LOG=debug` raises every crate:

```sh
RUST_LOG=info,solti_control=debug ./target/debug/examples/agent_podium
```

## The schema exchange

Each Poll carries only the type's GVK and the schema's fingerprint, the
SHA-256 of the schema's canonical JSON. Podium answers with the fingerprints it
lacks, and the agent sends those schemas in follow-up Polls. Podium refuses a
schema it cannot compile; look for it in Podium's workload catalog, where it
shows as `refused`, and in a spec's placement detail, which reports
`schema_incompatible`. If the type does not appear in Podium's **Workload type**
list after a few Polls, check the agent's stderr log, and run it with
`RUST_LOG=info,solti_control=debug`.

## Deploy from the browser

Open **Tasks → Add**. The builder is type-first: choose the workload type, then
one of the schemas Podium received for it, and write the body as JSON.

| Field | Value |
|---|---|
| Name | `SDK Podium demo` |
| Slot | `podium-example` |
| Workload type | `exec.solti.io/v1` `Subprocess` |
| Schema | The fingerprint of the agent's schema, the only one in this walkthrough |
| Body (JSON object) | The `workload.body` object from `--print-podium-spec`, with its absolute command path |
| Timeout (ms) | `60000` |
| Restart | `Never` |
| Target agent | `podium-example-agent` (the selector shows agent IDs) |

For the body, copy the printed `workload.body`. It has this shape, with the path
of your executable:

```json
{"mode": {"command": {"command": "/path/to/agent_podium", "args": ["--demo-task"]}}, "failOnNonZero": true}
```

Leave label selectors empty. Keep the remaining defaults. If the body
fails validation, Podium refuses it and lists the problems. Click
**Create Spec**, open the saved task, review its
placement preview, then click **Deploy** and confirm. Placement should select
this agent's `default` runner. The agent receives the deployed task on its next Poll.

Open the agent page, find slot `podium-example`, and expand **Task details and
run history**. Open **Live logs**: the drawer shows the output Podium stored for
the task, which the agent uploads about every second, and follows new lines
while the demo runs. After completion, inspect the terminal phase, run history,
and exit code. An exit code may be unreported even for a successful attempt;
absence alone does not indicate failure. A synced rollout confirms delivery of
desired state, not successful execution.

**History** keeps the finished attempts the agent reports, within Podium's
history limits; it is not a complete durable log of every run. Podium keeps the
uploaded output separately, within its log limits.

To run the demo again, edit its runtime timeout from `60000` to `61000`, save,
and deploy. This changes the desired runtime generation. Deploying an unchanged,
already-synced specification or only renaming it does not rerun the task.
Alternatively, create another demo specification with a different slot.

To save the exact JSON for an API client, run the print mode in a terminal
inside the SDK checkout:

```sh
PODIUM_SPEC="$(mktemp /tmp/solti-podium-spec.XXXXXX)"
./target/debug/examples/agent_podium --print-podium-spec > "$PODIUM_SPEC"
printf '%s\n' "$PODIUM_SPEC"
```

Use this JSON as the body for Podium's `POST /api/v1/specs` with an authenticated
session. Its `workload` object is `{api_version, kind, schema_fingerprint, body}`.
That call saves the spec and returns `204`; obtain its ID from
`GET /api/v1/specs`, then deploy with `POST /api/v1/specs/{id}/deploy`. The body
is a Podium request, not an SDK Task manifest. The agent runs the
task as a routed `exec.solti.io/v1` `Subprocess` workload and refuses a body that
its declared check rejects.

## Options and shutdown

| Environment variable | Default | Purpose |
|---|---|---|
| `SOLTI_PODIUM` | `http://127.0.0.1:50061` | Podium gRPC endpoint, `http://` or `https://`, without a path |
| `SOLTI_AGENT_ID` | `podium-example-agent` | Agent identity and printed spec's explicit target |
| `SOLTI_AGENT_NAME` | `Podium example agent` | Name displayed in Podium |
| `SOLTI_AGENT_TOKEN` | unset | Optional bearer token. This walkthrough's Podium checks no token; one with `agent_auth.require: true` enrolls the token on first use. Sent over plaintext only because the example allows it for loopback |
| `RUST_LOG` | `info` | Filter of the agent's stderr log, an `EnvFilter` expression such as `debug` or `info,solti_control=debug` |

Apply the same custom `SOLTI_AGENT_ID` when printing the request and running the
agent. The example is built without `control-tls`, so it connects to plaintext
`http://` endpoints only; a deployment over `https://` enables `control-tls` and
uses [custom roots](../../../../docs/control-plane.md#use-custom-tls-roots) when
needed.

When finished, keep the agent running, use Podium's **Delete** action for the
demo specification, and wait for the agent to poll and remove its task.
Then stop the agent and Podium with Ctrl-C. Agent shutdown stops supervised
tasks; Podium's memory state is gone with its process, so the next
start begins empty with a new administrator password.

## Troubleshooting

- **Agent missing:** use the gRPC endpoint `http://127.0.0.1:50061`, while
  `9080` serves the browser UI. Failed calls are retried with backoff, and each
  one logs a warning with its gRPC code on the agent's stderr, such as
  `Unauthenticated` when Podium refuses the agent or `Unavailable` when the
  agent cannot connect. A refusal that carries a retry delay logs at debug only;
  `RUST_LOG=info,solti_control=debug` shows it. The first answered Poll logs
  `registered with the control plane`.
- **`Unauthenticated` on every Poll:** this Podium checks agent tokens. Start it
  with the example `podium.yaml`, which sets `agent_auth.require: false`, or set
  `SOLTI_AGENT_TOKEN` for the agent.
- **Address already in use:** choose unused ports in the YAML and a matching
  `SOLTI_PODIUM`. Leave unrelated services running.
- **Logs are empty:** the agent uploads output about every second, and Podium
  keeps it within its log limits. Check the agent's stderr for warnings about
  `upload_logs`. A Podium restart loses the output stored before it, with the
  rest of its memory state.
- **No admin password in the log:** the password is logged at WARN with the
  prefix `ephemeral mode:` at each start. Search the log of the current run.
- **The workload type is missing or has no schema:** the schema arrives in a
  follow-up Poll. Wait a few Polls, then check the agent's stderr log and
  Podium's catalog for a `refused` fingerprint.
- **Podium refuses the body:** the body must match the agent's schema. Copy
  `workload.body` from `--print-podium-spec` and edit only the command path.
- **Old or missing demo executable:** rebuild the example with the listed
  features, check `CARGO_TARGET_DIR`, and print the request again. Update the
  saved command if its absolute executable path changed.
- **Token refused over plaintext:** a token needs HTTPS unless the agent allows
  insecure token transport; this example allows it only on its loopback endpoint.

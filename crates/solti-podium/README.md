# solti-podium

An agent-side adapter for the proposed Podium protocol. The agent owns its
catalog and job lifetimes. A `Session<T>` drives a single pull stream over a
`Transport` supplied by the application. Enable the optional `http` feature
for the HTTPS client.

## Connect an agent

Pass an existing agent and a stop future. The application retains the agent
handle and chooses when to call `agent.shutdown().await`.

```rust,no_run
use solti_agent::Agent;
use solti_podium::{Http, Session};

async fn serve(
    agent: Agent,
    token: &str,
    stop: impl Future<Output = ()>,
) -> Result<(), Box<dyn std::error::Error>> {
    let http = Http::new("https://podium.example/agents", token)?;
    let mut session = Session::new(agent, http);
    session.run_until(stop).await?;
    session.flush().await?;
    Ok(())
}
```

To recover in-process, keep the same session. Reconfigure its transport through
`transport_mut()` and call `run_until` again. The first exchange retries
any report in `pending()`. Only reconnect to the same agent identity and
destination.

## HTTPS contract, v1alpha

This is a local alpha proposal. The SDK does not ship a Podium server.
Each HTTPS POST uses an agent-scoped bearer token and JSON. Treat both the
base URL and token as trusted local configuration. The server authenticates
the agent and authorizes each operation. The host enforces its catalog and
validates inputs independently.

1. POST `{base}/v1alpha/pull` advertises the current capabilities.
2. HTTP 204 means idle. HTTP 200 returns one JSON delivery.
3. The agent dispatches the request and captures a snapshot or rejection.
4. POST `{base}/v1alpha/report` sends that receipt. HTTP 204 acknowledges it.
5. A new pull can start. To observe completion the server sends a `status`
   request with its own delivery ID.

Sample pull body

```json
{"capabilities":[{"operation":"echo","kind":"command","version":1}]}
```

Sample delivery

```json
{"delivery_id":"lease-1","request":{"type":"run","id":"job-1","operation":"echo","version":1,"input":"hello"}}
```

Sample report

```json
{"delivery_id":"lease-1","reply":{"status":{"id":"job-1","revision":null,"phase":"running","stop_requested":false}}}
```

A rejected delivery has a reply such as `{"rejected":"invalid_input"}`.
Application errors remain local. Successful output is sent as JSON. Use
secret references and redact any sensitive output in the workload itself.

| Request type | Fields besides `type` | Meaning |
| --- | --- | --- |
| `run` | `id`, `operation`, `version`, `input` | One command per retained ID |
| `apply` | The same fields plus `revision` | Maintain desired state |
| `remove` | `id`, `revision` | Stop managing a resource, preserving external state |
| `cancel` | `id` | Request a command stop |
| `status` | `id` | Read current state and any available result |

`solti_agent::Request` and `solti_agent::Status` define the payloads.
`Delivery` and `Report` define the envelopes. Every delivery ID must contain
1–128 visible ASCII bytes without spaces. In HTTPS v1alpha, the server must
reissue unacknowledged requests with the same delivery ID.
A logical command ID or resource revision must stay bound to one payload.

## Reliability and limits

- Request redelivery depends on the transport protocol. Every server must
  handle duplicate reports idempotently by agent and delivery ID. A session
  stores one unacknowledged report in memory. This bounds buffering and blocks
  further pulls, including cancellation, while a report is outstanding.
- Agent dispatch continues after the receipt. A lost acknowledgement retries
  the exact report. Restart loses the session slot. After recovery a redelivered
  request may return a newer snapshot. Command deduplication lasts only while
  the agent retains the record. For irreversible effects, implement durable
  application-level idempotency and resolve interrupted commands explicitly.
- By default, each network attempt has a 30-second deadline. The session
  retries timeouts and transient errors indefinitely with exponential backoff
  and jitter. The delay is capped at 30 seconds. HTTPS connection failures
  and HTTP 408, 429 and 5xx are retryable. Idle polls wait one second.
- Set `Config::max_retries` via `Session::with_config` to limit retries per
  exchange. `None` is unlimited, `Some(5)` allows five retries after the first
  attempt and `Some(0)` disables retries. A successful exchange resets the
  budget. Exhaustion, permanent errors, invalid protocol input, agent exit,
  storage failure or runtime failure stop the session.
- Signal shutdown through `run_until`. This interrupts network waits and
  backoff. It lets an in-progress local dispatch finish, so storage backends
  need their own operation deadlines. `flush` makes one final bounded attempt.
- HTTPS uses platform roots by default. `Http::with_ca` replaces them with
  one DER trust anchor. Redirects, proxies and transparent decompression are
  disabled. The adapter caps connect time at 5 seconds, total request time
  at 30 seconds and serialized messages at 1 MiB in each direction. Use
  `Http::max_bytes` to adjust the wire budget, allowing room for envelopes.
  Agent payload limits apply separately.
- The local tests use an in-memory transport and a loopback HTTPS server with
  a temporary certificate. Test the complete protocol against the future
  control plane before deployment.

## Registered agents and telemetry

Opt into registration when the server can acknowledge heartbeats. Use
`Http::with_tls` and `solti_tls::ClientTls` for private trust roots or an
optional client certificate. The bearer token still authenticates every POST.

```rust,no_run
use solti_agent::{Agent, Catalog};
use solti_podium::{AgentId, Http, Registration, Session, output};

async fn registered(
    catalog: Catalog,
    token: &str,
    stop: impl Future<Output = ()>,
) -> Result<(), Box<dyn std::error::Error>> {
    let http = Http::new("https://podium.example", token)?;
    let (sink, feed) = output(256, |record| {
        record.progress.map(|_| "progress".to_owned())
    })?;
    let agent = Agent::builder(catalog).output(sink).build().await?;
    let registration = Registration::new(AgentId::new("worker-1")?).with_output(feed);
    let session = Session::new(agent, http).register(registration);
    let _health = session.readiness();
    session.serve_until(stop).await?;
    Ok(())
}
```

The first POST to `{base}/v1alpha/heartbeat` registers the agent. Subsequent
heartbeats refresh its state before each pull. HTTP 204 confirms acceptance.
A busy agent skips the pull and waits for the idle delay. The server must
bind the claimed ID to the authenticated principal, deduplicate heartbeats
by agent ID, session and sequence, and expire stale registrations. Session
identifiers are correlation values. Pulls and reports use the existing
agent-scoped credentials. Outstanding reports and transport backoff delay
heartbeats. This protocol does not promise a fixed heartbeat interval.

```json
{"agent_id":"worker-1","session":"11735f08d4974044bfac12934e831a27","sequence":1,"readiness":"ready","active":0,"saturated":false,"dropped":0,"records":[],"capabilities":[]}
```

- `Session::readiness()` returns a watch receiver showing the latest local
  connection state. `ready` samples local admission after a successful exchange.
  Query job state independently using `status`. During a periodic recheck
  this returns the last completed result for the same resource revision.
- `active` counts local submissions, including those waiting for a slot.
  `saturated` reports whether running attempts fill the configured limit
  in the same snapshot. A ready, saturated agent keeps pulling deliveries,
  including `status` and `cancel`. New work can queue until a slot opens.
  Older heartbeats without `saturated` decode with a default of `false`.
- Output forwarding is disabled until explicitly connected. The synchronous
  sanitizer chooses safe UTF-8 text or returns `None` to omit a record.
  Keep it fast and nonblocking. Job keys, attempt, execution number, revision,
  stream and progress counts are forwarded as metadata. Use nonsensitive keys.
  The sanitizer applies only to telemetry. Workload result values still
  cross the status boundary and must be safe to send.
- On overflow the newest record is dropped. Text over 16 KiB or keys over
  256 bytes are also dropped. `OutputSender::dropped()` tracks local losses.
  Each heartbeat carries a cumulative counter and at most eight records
  beyond the bounded queue. Retries replay the identical pending heartbeat.
  Queues and receipts live in memory. Persist audit data separately.
- `serve_until` closes the agent on exit. After a clean stop it retries a
  pending heartbeat once and sends one offline heartbeat. Any excess queue
  entries count as losses. Each send has a separate deadline. The shared
  `run_until` loop keeps the session reusable and sends no offline heartbeat.

# solti-podium

An agent-side adapter for the proposed Podium protocol. The agent owns its
catalog and job lifetimes. A `Session<T>` drives a single pull stream over a
`Transport` supplied by the application. Enable the optional `http` feature
for the HTTPS client.

## Connect an agent

Create the session with `Session::new(agent.clone(), http)`. Keep both handles
in the application and choose when to call `agent.shutdown().await`.

```rust,no_run
use solti_podium::{Http, Session};

async fn serve(
    session: &mut Session<Http>,
    stop: impl Future<Output = ()>,
) -> Result<(), Box<dyn std::error::Error>> {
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
2. HTTP 204 means idle. HTTP 200 returns one delivery with
   `Content-Type: application/json`.
3. The agent dispatches the request and captures a snapshot or rejection.
4. POST `{base}/v1alpha/report` sends that receipt. HTTP 204 acknowledges it.
   HTTP 410 on this endpoint explicitly retires the delivery. It permits the
   client to forget the receipt without implying that the job succeeded.
   Reserve this status for that decision, including at any proxy.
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
An unrecognized request in a readable envelope with a valid delivery ID
receives `invalid_request` without dispatch. The client sends no report if
the response exceeds `Http::max_bytes`, the JSON cannot be decoded, the ID
is missing or invalid, or the envelope repeats `delivery_id` or `request`.
After decoding, the agent enforces its own input limit and can reject a
request with `payload_limit`.
Successful output and explicit `application_code` values are public. Use
secret references and redact any sensitive output in the workload itself.

| Request type | Fields besides `type` | Meaning |
| --- | --- | --- |
| `run` | `id`, `operation`, `version`, `input` | At most one execution per retained ID |
| `apply` | The same fields plus `revision` | Maintain desired state |
| `remove` | `id`, `revision` | Stop managing a resource, preserving external state |
| `cancel` | `id` | Request a command stop |
| `status` | `id` | Read current state and any available result |

`solti_agent::Request` and `solti_agent::Status` define the payloads.
`Delivery` and `Report` define the envelopes. Every delivery ID must contain
1–128 visible ASCII bytes without spaces. In HTTPS v1alpha, the server must
reissue unacknowledged requests with the same delivery ID.
A logical command ID or resource revision must stay bound to one payload.

## Local diagnostics

Match `HttpError::Connection(reason)` to inspect `ConnectionError`. DNS,
timeouts, connection refusal, TLS errors and interrupted reads are classified
when the underlying client exposes the cause. Otherwise the reason is
`Other`. The SDK discards the original HTTP error because it may contain the
URL. All connection errors retain the same retry policy. Update matches on
`HttpError::Connection` to `HttpError::Connection(_)` if the reason is
irrelevant. A client timeout yields `ConnectionError::Timeout`. Expiry of
the session's own deadline yields `SessionError::Timeout`.

Enable `tracing` and install a subscriber to observe `run_until` and
`serve_until`. Each run emits a warning on the first failed exchange and
when the reason or HTTP status changes, then an info event on recovery.
The target is `solti_podium`. Events contain only a local reason and optional
HTTP status. An extra heartbeat during report backoff cannot signal recovery.
Custom transport errors are classified as `transport` without formatting.
These diagnostics do not enter reports or heartbeats. Filter the subscriber
to SDK targets when addresses must stay private. Other crates can log host
names and ports at debug or trace level.

## Reliability and limits

- Request redelivery depends on the transport protocol. Every server must
  handle duplicate reports idempotently by agent and delivery ID. A session
  stores one unacknowledged report in memory. This bounds buffering and blocks
  further pulls, including cancellation, while a report is outstanding.
  HTTP 404 and 409 keep that report pending. The server must acknowledge or
  retire the delivery to resume pulls. A separate heartbeat can be sent
  during a retry delay with `backoff` readiness. It cannot release the slot.
- Agent dispatch continues after the receipt. A lost acknowledgement retries
  the exact report. Restart loses the session slot. After recovery a redelivered
  request may return a newer snapshot. Command deduplication lasts only while
  the agent retains the record. For irreversible effects, implement durable
  application-level idempotency and resolve interrupted commands explicitly.
- By default, each network attempt has a 30-second deadline. The session
  uses exponential backoff with jitter capped at 30 seconds. Both loops
  retry timeouts, connection failures and HTTP 408, 429 and 5xx. Idle polls
  wait one second. The reusable `run_until` returns other HTTP errors to its
  owner, keeping the agent alive and any pending report in the session.
- Standalone `serve_until` also backs off on malformed deliveries, size
  errors and other unexpected HTTP statuses including 401 and 403.
  Accepted work continues. Monitor `readiness()` for sustained `backoff`.
  A bad credential or insufficient wire budget can prevent progress
  indefinitely. Custom transports choose this policy via `retry_while_serving`
  and can supply rejections for invalid deliveries via `rejection`.
- Set `Config::max_retries` via `Session::with_config` to limit retries per
  exchange. `None` is unlimited, `Some(5)` allows five retries after the first
  attempt and `Some(0)` disables retries. A successful exchange resets the
  budget. Exhaustion, non-retryable transport errors, unsupported registration
  or agent exit stop the session. Standalone exit also shuts down the agent.
- Signal shutdown through `run_until`. This interrupts network waits and
  backoff. It lets an in-progress local dispatch finish. Storage backends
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
  `saturated` samples the agent limit separately, including managed cleanup
  that can outlive a submission. A ready, saturated agent keeps pulling deliveries,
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
- On normal stop, `serve_until` tries one report flush alongside agent
  shutdown. If shutdown succeeds and registration has prepared at least
  one heartbeat, the session closes the telemetry queue and retries any
  pending heartbeat, even if the report flush failed. That retry and the
  remaining batches share one additional `Config::timeout`. New intermediate
  batches use `busy`. The last uses `offline`. An upload error or the shared
  deadline can prevent delivery of `offline`. Shutdown errors take precedence
  over report errors, then telemetry errors. Shared `run_until` leaves the
  session reusable and sends no offline heartbeat.
- An unpublished record at the head of the queue can cause the remaining
  tail to be discarded during shutdown. Dropping the registration counts
  unread and unacknowledged records as local losses. The server may have
  received a batch whose acknowledgement was lost.

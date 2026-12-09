---
title: Common mistakes
description: Recognize mismatched identities, acknowledgement boundaries, feature gates, retention assumptions, and ownership decisions in SDK integrations.
---

# Common mistakes

These are integration traps implied by the public contracts, not a diagnosis
of your application. Use the linked process guide to check the relevant boundary.

## Waiting for the wrong acknowledgement

| Mistake | What the contract says | Use instead |
|---|---|---|
| Treating `create_task` or apply as successful execution | The reply acknowledges desired-state commit. Build and admission can fail later. | Observe the committed UID/generation through Task state. |
| Opening a watch after a fast task finished and expecting a live completion event | A live watch does not manufacture an event that happened before its start point. | Open the watch before submission, or use a defined initial snapshot/list-watch flow. |
| Waiting by resource name alone | A deleted name can be reused by a new UID. | Match UID and the intended generation; use write guards for later mutations. |
| Treating `Succeeded`, `Failed`, or `Canceled` as an idle-slot signal | Logical status and physical ownership have different boundaries. | Follow the documented admission and cleanup contract. |
| Treating `DropIfRunning` as a queue | It can reject work behind a busy owner. | Choose `Queue` or `Replace` only when that is the desired task policy. |

Read [quick start](quick-start.md), [management](managing-tasks.md),
[lifecycle and admission](lifecycle-and-admission.md), and
[cancellation and shutdown](cancellation-and-shutdown.md).

## Confusing identities and revisions

Task name, slot, UID, generation, resource version, run ID, and attempt number
are not interchangeable. A resource version is an opaque concurrency or
observation token, not a generation counter. Task and TaskRun collection tokens
are not interchangeable either.

Applying the same desired spec does not request a new generation. It is
normally a no-op, but can retry failed reconciliation within the same generation.
Replacing the implementation behind an Embedded TaskRef without changing its
desired revision does not declare a new implementation generation.

See [task resources](task-resources.md), [management](managing-tasks.md), and
[reconciliation](reconciliation.md).

## Expecting features to start services

- The facade's default feature set is empty.
- `model` does not enable facade JSON Schema support; use `model-schema` when needed.
- `exec` alone does not select the subprocess or native containerd implementation.
- The `control` feature does not start the client; call `Control::start` with the built supervisor.
- `control` supports plaintext endpoints only; HTTPS needs `control-tls`.
- Logging, metrics adapters, and maintenance-task features do not connect every producer or submit their tasks.

Start from [installation](installation.md), then follow [agent assembly](building-an-agent.md).

## Assuming router registration validates every future workload

Capabilities are declarations captured at registration. Routing chooses the
first matching registration by workload GVK and optional runner labels: the
first runner, in registration order, whose exact GVK and labels match. Podium
evaluates that runner; there is no schema-aware routing. Two matching runners
do not produce an automatic ambiguity error, and the second never sees the
GVK unless a selector picks it.

Model validation does not check runner availability or platform authority.
Custom runner build and runtime validation remain separate steps. There is no
`Wasm` workload type; an application that embeds an engine declares its own.

## Writing a slow declaration check

A declared check runs synchronously at admission, under the Task's write lock
and a state-write admission permit. A check that does I/O or waits stalls every
write to that Task. Decode and compare only.

## Renaming a body type

Renaming a body type changes its schema fingerprint, and Podium groups agents
by that fingerprint. See [declare workload types](routing-and-custom-runners.md#declare-workload-types).

See [routing and custom runners](routing-and-custom-runners.md) and
[containers and isolation](containers-and-isolation.md).

## Treating a chain as several independently managed Tasks

A chain is one outer resource and attempt. Its nested steps do not acquire
independent core Task identities, slot policies, retained run histories, or
automatic per-step retries. Conditional paths still have build-time requirements.
An outer retry can repeat earlier steps.

See [chains](chains.md) before relying on a conditional step to hide an invalid
or unavailable nested workload.

## Treating bounded observation as durable history

| Observation path | Recovery or limit to account for |
|---|---|
| Task list continuation or watch | Its journal position can expire; restart from a fresh snapshot instead of parsing the token. |
| TaskRun history | TTL, count, and byte budgets can remove values independently of Task retention. |
| Live output | Slow readers and aggregate payload pressure can produce `Lagged`; oversized chunks can be truncated. |
| Taskvisor subscriber events | Delivery is best-effort; queue size is not an authoritative lifecycle history. |
| State persistence hook | Ordered callback delivery does not implement a durable database or restart restore. |
| Output persistence hook | The external copy can be dropped independently of the live stream. Copies a full queue drops reach the sink as `Lagged`; a closed or failed dispatcher drops without a marker. |

An output subscription needs the current Task UID as well as the name.
Do not reuse a subscription across resource recreation without resolving that UID.
See [collections](collections-and-watches.md), [output and history](output-and-history.md),
and [persistence](persistence.md).

## Losing an owner during shutdown

Do not return early from run error handling before attempting owned cleanup.
Core shutdown, backend finalization, server connection drain, and database
shutdown are separate operations. Preserve their results independently.

Do not call and await core shutdown from a persistence callback. Direct polling
on that worker is rejected; making it wait for a different thread performing
the shutdown can still deadlock. A callback must be able to return for its
dispatcher to drain.

Stopping new intake of an application-owned server does not complete an already-open watch or output stream.
Coordinate connection drain with the stream owners and the application's outer
shutdown policy. See [agent assembly](building-an-agent.md) and
[cancellation and shutdown](cancellation-and-shutdown.md).

## Conflating transport security and the control plane

TLS protects the connection to Podium; it does not choose who may deploy tasks.
A control token proves the agent to Podium, not Podium to the agent.
The agent listens on no control port. A task labeled by an unrelated Podium
store is an orphan, kept until Podium sends `purge_orphans`.
The metrics exporter is a separate endpoint with separate access controls.

See [TLS and authentication](tls-and-authentication.md), [control plane](control-plane.md),
and [observability](observability.md).

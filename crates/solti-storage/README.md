# solti-storage

A local agent can persist command receipts, desired state and revision watermarks
through the public `Store` contract. Choose the backend at startup. Without a
store the agent uses `Memory`.

```rust,no_run
use solti_agent::{Agent, Catalog};
use solti_storage::{FileStore, StoreError};

async fn start(catalog: Catalog) -> Result<Agent, StoreError> {
    let state = FileStore::open("/var/lib/solti/worker")?;
    Ok(Agent::builder(catalog)
        .store(state)
        .storage_timeout(std::time::Duration::from_secs(30))
        .build().await?)
}
```

Enable the optional `sqlite` feature and use `SqliteStore::open(directory)`
for bundled SQLite. Both open functions are synchronous startup operations.
Loads and saves serialize filesystem work through Tokio's blocking pool.

| Backend | On-disk format | Commit |
| --- | --- | --- |
| `FileStore` | `state.json` | Sync temporary file, atomic rename, sync directory |
| `SqliteStore` | `state.sqlite3` | Single-row transaction, rollback journal and extra synchronization |

Both enforce a 128 MiB limit on serialized JSON. Reads check the length before
decoding. SQLite measures the serialized size before reserving a blob, then
streams the replacement inside one transaction. Both backends share an
immutable snapshot with the agent and serialize the entire checkpoint on
every save. A custom `Store` also receives the full checkpoint.

## Storage timeouts

The agent waits up to 30 seconds by default for each load or save.
[Configure the timeout](../solti-agent/README.md#storage-timeout) on the agent.
It excludes synchronous `open()` and direct calls to the store.

A timed-out write can still reach disk, even after the agent stops. The
directory stays locked while the blocking task is queued or running. Wait
for it to finish before reopening the store. A stuck system call can also
delay Tokio runtime shutdown.

## Directory and recovery

Use a dedicated existing directory owned by the effective user. Keep it and
its ancestors under trusted control. Group and world writes are refused.
The process holds `state.lock` exclusively. Keep that lock file in place.
Use separate directories for different backends. To migrate offline, stop
the agent, load the source checkpoint, save it through the new backend and
verify recovery before handing over the workload.

Use a private subdirectory such as mode `0700` with files at `0600`.
State files must be regular, owned by the effective user, have exactly one
link and grant no group or other permissions. Check the mounted directory
after a restart. A Kubernetes volume policy that reapplies `fsGroup` may
change a directory to `2770` and files to `0660`. Both are refused. Arrange
ownership at deployment time and verify it across remounts. The SDK leaves
existing permissions unchanged.

FileStore reserves `.solti-state.json.tmp` for writes. After acquiring the
lock, it removes an interrupted write at that path and reads only `state.json`
for recovery. An unsafe staging file prevents opening the store. Older random
`.tmp*` files are left untouched because their origin is unknown.

Inputs and outputs remain in cleartext, including database journals. Store
secret references in payloads. Storage failures close admission. On recovery
incomplete commands can have external side effects and require a decision
from the application. [Supported resources resume automatically](../solti-agent/README.md#recovery).
Other saved targets retain their revisions until a matching handler returns
or a newer revision replaces them.

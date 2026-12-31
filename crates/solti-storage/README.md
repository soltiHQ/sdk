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
| `SqliteStore` | `state.sqlite3` | One row per record, atomic transaction, rollback journal and extra synchronization |

Both enforce a 128 MiB limit on the equivalent JSON checkpoint. The SQLite
database and rollback journal can occupy more space. The agent keeps the
full state in memory. FileStore writes the entire snapshot on every save.

## Incremental writes

SQLite commits changed command and resource records, any command eviction
and the checkpoint index in one transaction. The index includes the complete
list of finished command IDs in completion order. Its size grows with
retained history. Resource observations join the next save. Restoring a
checkpoint, clean shutdown and direct `Store::save` calls rewrite all records.

Existing stores only need `load` and `save`. The default `Store::save_changes`
calls `save`. Wrappers should forward `save_changes` to preserve incremental
writes. An incremental store must commit `Checkpoint::index()`, the records
from `Checkpoint::records()` named by `Changes::updated()` and the deletion
from `Changes::evicted()` atomically. Removed resources retain their revision
as a record. Reassemble the same commit with `CheckpointIndex::with_records`.

## SQLite upgrades

New databases use v2. Opening or loading a v1 database preserves its format.
The first committed save upgrades the schema and data together. Restoring
a saved checkpoint triggers this save during `AgentBuilder::build()`, before
the first request. A rolled-back migration leaves v1 intact. A timeout can
still be followed by a successful commit.

Older SDKs cannot open v2. Stop the agent and take an offline backup before
upgrading. Restoring that backup loses later receipts and revisions. A command
accepted since the backup could run again. To keep current state, stop the
agent and use the newer SDK to load the SQLite checkpoint and save it to
FileStore in a separate empty directory. Verify compatibility with the older
SDK before resuming work. The FileStore JSON format is unchanged.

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
The process holds `state.lock` exclusively. Keep the lock file in place.
If another writer holds the lock, the diagnostic identifies the conflict
without including the directory path. Check `io::ErrorKind::WouldBlock`
on the error from `FileStore::open`. For `SqliteStore::open`, use
`error.downcast_ref::<std::io::Error>()` on the boxed `StoreError` first.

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

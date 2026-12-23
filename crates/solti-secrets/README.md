# solti-secrets

Bind a credential provider to trusted local configuration once, then pass it to a workload. A request cannot supply a path, variable name or vault key to `load()`. Implement `Provider` for an application-owned source such as a credential broker. Keep custom error messages free of sensitive values.

```rust
use solti_secrets::{File, Provider, Secret};

async fn credential<P: Provider>(source: &P) -> Result<Secret, P::Error> {
    source.load().await
}

async fn from_file() -> std::io::Result<Secret> {
    let local = File::new("/run/credentials/worker/token");
    credential(&local).await
}
```

- `Secret::read` supports synchronous startup. `File::load` uses Tokio's blocking pool and reopens the configured file on each call. Rotation via atomic replacement is visible on the next load. Dropping the caller cannot interrupt an ongoing OS read.
- Both file paths require a regular file with no final symlink, no group write access and no permissions for others. Group-readable secrets are supported. Protect parent directories and verify ownership when provisioning files.
- `Env::new("WORKER_TOKEN").load().await` reads a UTF-8 process variable on demand. The environment remains visible to the process. Explicitly control what children inherit.
- `Secret::new` validates a single nonblank UTF-8 line. The limit is 64 KiB. Files accept one optional trailing LF or CRLF within this limit. All other whitespace is preserved.

`Debug` hides values and source identifiers. `Secret::expose` explicitly borrows sensitive text. The owned secret is zeroized on drop. Copies held by the OS, environment, network clients or application code have their own lifetimes.

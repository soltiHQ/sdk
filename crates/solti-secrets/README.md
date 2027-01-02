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

## Kubernetes Secret volumes

For a trusted, read-only Secret volume on Linux, put the key under a directory
and mount the whole volume. The kubelet tested here makes the first component
a symlink. With this layout the final component is a regular file. A key
mounted directly as `token` is a symlink and the default mode `0644` also
fails the file checks.

```yaml
# Pod spec, with a Secret named worker-token and a key named token
securityContext:
  runAsNonRoot: true
  runAsUser: 10001
  runAsGroup: 10001
  fsGroup: 12000
volumes:
  - name: private
    secret:
      secretName: worker-token
      defaultMode: 0440
      items:
        - key: token
          path: credentials/token
containers:
  - name: worker
    image: your-worker-image
    volumeMounts:
      - name: private
        mountPath: /run/demo
        readOnly: true
```

Set `token_file` to `/run/demo/credentials/token`. Choose IDs that let the
worker read the file. Use a volume and parent directories controlled by
the host. The reader follows links in the parent path.

For rotation, avoid `subPath`. After the kubelet projects an update, a
fresh `Secret::read` or the next `File::load` reads the new value. Previously
loaded values stay unchanged. The [worker example](../solti/examples/worker.rs)
builds its HTTP client once at startup. Restart it to adopt a new token.

# solti-tls

Construct a client TLS policy independently of agents, HTTP, and Podium.
Use `ClientTls::system()` for platform verification, or `private_der` and
`private_pem` for an exclusive trust store. Hostname checks remain active.
The client uses an explicit AWS-LC provider without installing a global one.

```rust
use solti_tls::{ClientTls, Error, Identity};

fn client(ca: &[u8], chain: &[u8], key: &[u8]) -> Result<rustls::ClientConfig, Error> {
    ClientTls::private_pem(ca)?
        .identity(Identity::from_pem(chain, key)?)
        .build()
}
```

Supply a PEM chain with the leaf first and one unencrypted private key.
Use `Identity::from_der` for a single certificate and a DER key. An identity
allows the client to respond when the server requests client authentication.
Configure the server to require and verify that certificate for mutual TLS.
The application owns input buffers, file permissions and credential rotation.
Build a fresh client on rotation. Configuration errors and debug output omit
certificate and key data.

The optional Podium HTTPS adapter accepts a `ClientTls` through
`Http::with_tls` and builds the underlying rustls configuration itself.

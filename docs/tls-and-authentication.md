---
title: TLS and authentication
description: Configure transport trust and the control-plane credential at their separate ownership boundaries.
---

# TLS and authentication

TLS protects a connection. Authentication identifies the caller.
The SDK exposes separate components for these jobs; enabling one does not configure the other.
The SDK agent opens every connection and listens on no control port, so this guide covers the outbound connection to Podium.

## Choose the boundary

| Concern | SDK participant | Application responsibility |
|---------|-----------------|----------------------------|
| TLS material | `solti-tls`: identities and trust roots | Provide certificates and keys; choose trusted peers and handle material updates. |
| TLS transport | The control client | Own the endpoint, server name and the application protocol (gRPC over HTTP/2). |
| Control-plane authentication | `ControlConfigBuilder::with_token` | Choose and distribute the bearer token Podium issues for the agent. |

`solti_tls::TlsIdentity` contains a certificate chain and key.
The control client authenticates by token only, so it does not accept a client identity.
Any mapping from a peer certificate to application permissions belongs to the application.

## Select features

| Need | Direct crate feature | `solti` facade feature |
|------|----------------------|------------------------|
| TLS configuration values | `solti-tls` has no optional features | `tls` |
| Control client over HTTPS (platform or custom roots) | `solti-control/tls` | `control-tls` |

Without the `tls` feature the control client connects to plaintext `http://` endpoints only.

## Load trust roots

A client verifies the server with trust roots:

```rust
use solti_tls::{ClientTlsConfig, TrustRoots};

fn client_material() -> ClientTlsConfig {
    ClientTlsConfig::new(TrustRoots::from_pem_file(
        "/etc/solti/tls/podium-ca.crt",
    ))
}
```

`solti-tls` also defines `ServerTlsConfig` and mutual TLS (`require_client_auth`) for servers the application hosts itself; the SDK provides no inbound listener.
See the mutual TLS example below.

Constructors only store the sources. They do not read the files.
Use `load()` to receive validated PEM for an adapter, or `into_rustls_config()` to receive a Rustls configuration.
Both read and validate the sources at that call.

File, PEM, missing-certificate/key, trust-root, and identity failures are reported through `TlsError`.
A successful configuration build does not validate a remote server name; the client checks that name during its handshake.

`ClientTlsConfig` trusts only its configured roots. It does not add operating-system roots.
This differs from the control client's default HTTPS connection, which uses platform roots when no custom TLS is configured.

## Pass the roots to the control client

```rust
use solti_control::{ControlConfig, ControlConfigBuilder};
use solti_model::{AgentCapabilities, AgentId};
use solti_tls::{ClientTlsConfig, TrustRoots};

fn podium_connection(
    capabilities: AgentCapabilities,
) -> Result<ControlConfigBuilder, Box<dyn std::error::Error>> {
    let tls = ClientTlsConfig::new(TrustRoots::from_pem_file(
        "/etc/solti/tls/podium-ca.crt",
    ));
    Ok(ControlConfig::builder(
        AgentId::new("agent-1")?,
        "Agent 1",
        "https://podium.internal.example",
        capabilities,
    )
    .with_tls(tls))
}
```

Custom TLS requires an `https` endpoint.
A `ClientTlsConfig` that carries a client identity makes `build` fail: the agent authenticates by token only.
The client sets its own ALPN and reuses its connection across calls.
See [Connect an agent to Podium](control-plane.md).

## Authenticate with a bearer token

Set the token with `with_token`:

```rust
use solti_control::{ControlConfig, ControlConfigBuilder};
use solti_model::{AgentCapabilities, AgentId, Token};

fn authenticated(
    capabilities: AgentCapabilities,
    token: Token,
) -> Result<ControlConfigBuilder, Box<dyn std::error::Error>> {
    Ok(ControlConfig::builder(
        AgentId::new("agent-1")?,
        "Agent 1",
        "https://podium.example.com",
        capabilities,
    )
    .with_token(token))
}
```

The binary supplies the token; this function does not choose or load a secret.
The client sends it with every request.
A token requires an HTTPS endpoint by default, and `build` refuses a token over plaintext.
`allow_insecure_token_transport()` explicitly permits plaintext for controlled development or loopback; the client logs a warning when it is used.
Plaintext without a token remains supported.

A token proves the agent to Podium.
It does not prove Podium to the agent: use TLS roots you trust for that.
Authorization of what Podium may deploy is Podium's and the host's concern; the SDK defines no user storage, roles or tenants.
Subprocess and container isolation are separate; see [containers and isolation](containers-and-isolation.md).

The [metrics endpoint](observability.md#serve-the-registry) is another independent boundary.
It is plaintext and unauthenticated.

## Own material lifetime

- File sources are loaded when a configuration is built. Replacing a PEM file does not update an already-built client configuration.
- Rebuild the control client with new TLS settings when captured material changes.
- In-memory private-key sources and loaded PEM redact private-key bytes in `Debug` and zeroize their final crate-owned buffers on drop.
- A transport or TLS library can retain its own private-key copy. Zeroization here does not erase those copies.
- The first configuration build installs the Ring Rustls provider only if no process default exists. An existing default is preserved.
- The crate configures neither OCSP nor CRL validation. Its current dependency configuration enables TLS 1.2 and TLS 1.3; it has no public protocol-version setting.

The application owns certificate issuance, file access, replacement policy, and connection shutdown.

Source: [TLS client](../crates/solti-tls/src/client.rs), [TLS server](../crates/solti-tls/src/server.rs), [identity material](../crates/solti-tls/src/identity.rs), and [control config](../crates/solti-control/src/config.rs).

## Run the material and handshake examples

These examples generate development certificates or use temporary local files. They do not require a deployed PKI:

```sh
cargo run -p solti-tls --example pem_sources
cargo run -p solti-tls --example tls_round_trip
cargo run -p solti-tls --example mtls_round_trip
```

See [PEM sources](../crates/solti-tls/examples/pem_sources.rs), [TLS](../crates/solti-tls/examples/tls_round_trip.rs), and [mutual TLS](../crates/solti-tls/examples/mtls_round_trip.rs).
The handshake examples use loopback sockets and finish after an encrypted exchange.

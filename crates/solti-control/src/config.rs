//! # Control configuration
//!
//! [`ControlConfig`] captures the validated settings of the pull client.
//! [`ControlConfigBuilder`] validates them when [`ControlConfigBuilder::build`] runs.
//! The managed-by label helpers mark tasks owned by a Podium store.

use std::collections::HashMap;

use solti_model::{AgentCapabilities, AgentId, Labels, Token};

use crate::error::ControlError;

/// Label that records which control plane owns a task.
pub const MANAGED_BY_LABEL: &str = "solti.io/managed-by";

/// Server-side hold of one Poll request in milliseconds.
///
/// The Poll deadline is `POLL_WAIT_MS + 15_000`.
pub const POLL_WAIT_MS: u64 = 25_000;

/// Timeout of one attempt of the embedded control tasks in milliseconds.
pub(crate) const ATTEMPT_TIMEOUT_MS: u64 = 120_000;

/// Longest wait of one attempt before its call, in milliseconds: half the
/// attempt timeout, so the call still fits after it.
pub(crate) const MAX_ATTEMPT_WAIT_MS: u64 = ATTEMPT_TIMEOUT_MS / 2;

const MANAGED_BY_PREFIX: &str = "podium.";

const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_REPORT_INTERVAL_MS: u64 = 1_000;
const DEFAULT_FULL_REPORT_INTERVAL_MS: u64 = 300_000;
const DEFAULT_LOG_FLUSH_INTERVAL_MS: u64 = 1_000;
const DEFAULT_LOG_FLUSH_BYTES: usize = 262_144;
const DEFAULT_LOG_BUFFER_BYTES: usize = 8_388_608;

/// Returns the managed-by label value for a Podium store: `podium.<store_id>`.
pub fn managed_by_value(store_id: &str) -> String {
    format!("{MANAGED_BY_PREFIX}{store_id}")
}

/// Returns the Podium store that owns the labeled task.
///
/// Returns `None` when the label is absent or does not have the `podium.<store>` form.
pub fn store_of(labels: &Labels) -> Option<&str> {
    labels
        .get(MANAGED_BY_LABEL)?
        .strip_prefix(MANAGED_BY_PREFIX)
        .filter(|store| !store.is_empty())
}

/// Validated settings of the control-plane pull client.
///
/// Build this value through [`Self::builder`].
#[derive(Debug, Clone)]
pub struct ControlConfig {
    pub(crate) agent_id: AgentId,
    pub(crate) name: String,
    pub(crate) endpoint: String,
    pub(crate) capabilities: AgentCapabilities,
    pub(crate) metadata: HashMap<String, String>,
    pub(crate) token: Option<Token>,
    pub(crate) connect_timeout_ms: u64,
    pub(crate) report_interval_ms: u64,
    pub(crate) full_report_interval_ms: u64,
    pub(crate) log_flush_interval_ms: u64,
    pub(crate) log_flush_bytes: usize,
    pub(crate) log_buffer_bytes: usize,
    #[cfg(feature = "tls")]
    pub(crate) tls: Option<solti_tls::ClientTlsConfig>,
}

impl ControlConfig {
    /// Starts a config builder.
    ///
    /// `endpoint` is the Podium gRPC endpoint, `http://` or `https://`.
    /// `capabilities` is an explicit snapshot of the runners served by the agent.
    pub fn builder(
        agent_id: AgentId,
        name: impl Into<String>,
        endpoint: impl Into<String>,
        capabilities: AgentCapabilities,
    ) -> ControlConfigBuilder {
        ControlConfigBuilder {
            agent_id,
            name: name.into(),
            endpoint: endpoint.into(),
            capabilities,
            metadata: HashMap::new(),
            token: None,
            allow_insecure_token_transport: false,
            connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
            report_interval_ms: DEFAULT_REPORT_INTERVAL_MS,
            full_report_interval_ms: DEFAULT_FULL_REPORT_INTERVAL_MS,
            log_flush_interval_ms: DEFAULT_LOG_FLUSH_INTERVAL_MS,
            log_flush_bytes: DEFAULT_LOG_FLUSH_BYTES,
            log_buffer_bytes: DEFAULT_LOG_BUFFER_BYTES,
            #[cfg(feature = "tls")]
            tls: None,
        }
    }
}

/// Builder for [`ControlConfig`].
///
/// | Setting                  | Default       |
/// |--------------------------|---------------|
/// | Metadata                 | Empty         |
/// | Bearer token             | None          |
/// | Insecure token transport | Disabled      |
/// | Custom TLS               | None          |
/// | Connect timeout          | 5 s           |
/// | Report interval          | 1 s           |
/// | Full report interval     | 300 s         |
/// | Log flush interval       | 1 s           |
/// | Log flush size           | 256 KiB       |
/// | Log buffer size          | 8 MiB         |
///
/// The report and log flush intervals are at most 60 s: each attempt of the
/// embedded tasks waits its interval within a 120 s attempt timeout.
#[derive(Debug, Clone)]
pub struct ControlConfigBuilder {
    agent_id: AgentId,
    name: String,
    endpoint: String,
    capabilities: AgentCapabilities,
    metadata: HashMap<String, String>,
    token: Option<Token>,
    allow_insecure_token_transport: bool,
    connect_timeout_ms: u64,
    report_interval_ms: u64,
    full_report_interval_ms: u64,
    log_flush_interval_ms: u64,
    log_flush_bytes: usize,
    log_buffer_bytes: usize,
    #[cfg(feature = "tls")]
    tls: Option<solti_tls::ClientTlsConfig>,
}

impl ControlConfigBuilder {
    /// Sets metadata sent with the agent identity.
    pub fn metadata(mut self, metadata: HashMap<String, String>) -> Self {
        self.metadata = metadata;
        self
    }

    /// Sets the bearer token sent with every request.
    ///
    /// The endpoint must use HTTPS unless
    /// [`Self::allow_insecure_token_transport`] is set.
    pub fn with_token(mut self, token: Token) -> Self {
        self.token = Some(token);
        self
    }

    /// Allows a bearer token over a plaintext connection.
    ///
    /// Use it only for an explicitly controlled development or loopback endpoint.
    pub fn allow_insecure_token_transport(mut self) -> Self {
        self.allow_insecure_token_transport = true;
        self
    }

    /// Sets custom server roots.
    ///
    /// The endpoint must use `https`.
    /// The agent authenticates by token only, so a config that carries a
    /// client identity is refused by [`Self::build`].
    #[cfg(feature = "tls")]
    pub fn with_tls(mut self, tls: solti_tls::ClientTlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Sets the transport connect timeout in milliseconds.
    pub fn connect_timeout_ms(mut self, ms: u64) -> Self {
        self.connect_timeout_ms = ms;
        self
    }

    /// Sets the interval between delta reports in milliseconds, at most 60 s.
    pub fn report_interval_ms(mut self, ms: u64) -> Self {
        self.report_interval_ms = ms;
        self
    }

    /// Sets the interval between full reports in milliseconds.
    pub fn full_report_interval_ms(mut self, ms: u64) -> Self {
        self.full_report_interval_ms = ms;
        self
    }

    /// Sets the interval between log uploads in milliseconds, at most 60 s.
    pub fn log_flush_interval_ms(mut self, ms: u64) -> Self {
        self.log_flush_interval_ms = ms;
        self
    }

    /// Sets the buffered log size that triggers an upload, in encoded record bytes.
    ///
    /// It also bounds one upload batch; a request is cut at 1 MiB regardless.
    pub fn log_flush_bytes(mut self, bytes: usize) -> Self {
        self.log_flush_bytes = bytes;
        self
    }

    /// Sets the maximum buffered log size in encoded record bytes.
    pub fn log_buffer_bytes(mut self, bytes: usize) -> Self {
        self.log_buffer_bytes = bytes;
        self
    }

    /// Validates and builds the config.
    ///
    /// # Errors
    ///
    /// Returns [`ControlError::InvalidConfig`] when `name` or `endpoint` is blank,
    /// the endpoint scheme is not `http` or `https`, or a token would travel over
    /// plaintext without the explicit opt-in.
    /// Returns it when an interval or size is zero, when the report or log
    /// flush interval exceeds 60 s, or when the log flush size exceeds the log
    /// buffer size.
    /// Returns it when custom TLS is set for a plaintext endpoint or carries a
    /// client identity.
    pub fn build(self) -> Result<ControlConfig, ControlError> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err(invalid("name must not be empty"));
        }
        let endpoint = self.endpoint.trim().trim_end_matches('/').to_string();
        if endpoint.is_empty() {
            return Err(invalid("endpoint must not be empty"));
        }
        let plaintext = if endpoint.starts_with("http://") {
            true
        } else if endpoint.starts_with("https://") {
            false
        } else {
            return Err(invalid("endpoint must use the http or https scheme"));
        };
        if plaintext && self.token.is_some() && !self.allow_insecure_token_transport {
            return Err(invalid(
                "a bearer token over plaintext http requires allow_insecure_token_transport",
            ));
        }
        #[cfg(feature = "tls")]
        if let Some(tls) = &self.tls {
            if plaintext {
                return Err(invalid("custom TLS requires an https endpoint"));
            }
            if tls.identity().is_some() {
                return Err(invalid(
                    "client identity is not supported: the agent authenticates by token only",
                ));
            }
        }
        for (field, ms) in [
            ("connect_timeout_ms", self.connect_timeout_ms),
            ("report_interval_ms", self.report_interval_ms),
            ("full_report_interval_ms", self.full_report_interval_ms),
            ("log_flush_interval_ms", self.log_flush_interval_ms),
        ] {
            if ms == 0 {
                return Err(invalid(format!("{field} must be greater than zero")));
            }
        }
        for (field, ms) in [
            ("report_interval_ms", self.report_interval_ms),
            ("log_flush_interval_ms", self.log_flush_interval_ms),
        ] {
            if ms > MAX_ATTEMPT_WAIT_MS {
                return Err(invalid(format!(
                    "{field} must not exceed {MAX_ATTEMPT_WAIT_MS}: each attempt waits its \
                     interval within the {} s attempt timeout",
                    ATTEMPT_TIMEOUT_MS / 1_000
                )));
            }
        }
        if self.log_flush_bytes == 0 {
            return Err(invalid("log_flush_bytes must be greater than zero"));
        }
        if self.log_flush_bytes > self.log_buffer_bytes {
            return Err(invalid("log_flush_bytes must not exceed log_buffer_bytes"));
        }

        Ok(ControlConfig {
            agent_id: self.agent_id,
            name,
            endpoint,
            capabilities: self.capabilities,
            metadata: self.metadata,
            token: self.token,
            connect_timeout_ms: self.connect_timeout_ms,
            report_interval_ms: self.report_interval_ms,
            full_report_interval_ms: self.full_report_interval_ms,
            log_flush_interval_ms: self.log_flush_interval_ms,
            log_flush_bytes: self.log_flush_bytes,
            log_buffer_bytes: self.log_buffer_bytes,
            #[cfg(feature = "tls")]
            tls: self.tls,
        })
    }
}

fn invalid(message: impl Into<String>) -> ControlError {
    ControlError::InvalidConfig(message.into())
}

#[cfg(test)]
mod tests {
    use solti_model::{AgentCapabilities, AgentId, Labels, Token};

    use super::*;
    use crate::ControlError;

    fn builder(endpoint: &str) -> ControlConfigBuilder {
        ControlConfig::builder(
            AgentId::new("agent-1").unwrap(),
            "agent-1",
            endpoint,
            AgentCapabilities::default(),
        )
    }

    #[test]
    fn builder_rejects_empty_name_and_endpoint() {
        for blank in ["", "   "] {
            let result = ControlConfig::builder(
                AgentId::new("agent-1").unwrap(),
                blank,
                "http://127.0.0.1:9000",
                AgentCapabilities::default(),
            )
            .build();
            assert!(matches!(result, Err(ControlError::InvalidConfig(_))));
            assert!(matches!(
                builder(blank).build(),
                Err(ControlError::InvalidConfig(_))
            ));
        }
    }

    #[test]
    fn builder_rejects_non_http_scheme() {
        assert!(matches!(
            builder("ftp://x").build(),
            Err(ControlError::InvalidConfig(_))
        ));
    }

    #[test]
    fn token_over_plaintext_requires_opt_in() {
        let token = Token::new("secret").unwrap();
        assert!(matches!(
            builder("http://127.0.0.1:9000")
                .with_token(token.clone())
                .build(),
            Err(ControlError::InvalidConfig(_))
        ));
        assert!(
            builder("http://127.0.0.1:9000")
                .with_token(token.clone())
                .allow_insecure_token_transport()
                .build()
                .is_ok()
        );
        assert!(
            builder("https://podium.example.com")
                .with_token(token)
                .build()
                .is_ok()
        );
    }

    #[test]
    fn defaults_match_spec() {
        let config = builder("http://127.0.0.1:9000").build().unwrap();
        assert_eq!(config.report_interval_ms, 1_000);
        assert_eq!(config.full_report_interval_ms, 300_000);
        assert_eq!(config.log_flush_interval_ms, 1_000);
        assert_eq!(config.log_flush_bytes, 262_144);
        assert_eq!(config.log_buffer_bytes, 8_388_608);
        assert_eq!(config.connect_timeout_ms, 5_000);
    }

    #[test]
    fn intervals_must_fit_the_attempt_timeout() {
        assert!(
            builder("http://127.0.0.1:9000")
                .report_interval_ms(60_000)
                .log_flush_interval_ms(60_000)
                .build()
                .is_ok()
        );
        for config in [
            builder("http://127.0.0.1:9000").report_interval_ms(60_001),
            builder("http://127.0.0.1:9000").log_flush_interval_ms(60_001),
        ] {
            let Err(ControlError::InvalidConfig(message)) = config.build() else {
                panic!("an interval over 60 s must be refused");
            };
            assert!(message.contains("120 s attempt timeout"), "{message}");
        }
    }

    #[test]
    fn log_flush_bytes_must_not_exceed_buffer() {
        let result = builder("http://127.0.0.1:9000")
            .log_flush_bytes(9 * 1024 * 1024)
            .log_buffer_bytes(8 * 1024 * 1024)
            .build();
        assert!(matches!(result, Err(ControlError::InvalidConfig(_))));
    }

    #[test]
    fn managed_by_round_trips() {
        let mut labels = Labels::new();
        labels.insert(MANAGED_BY_LABEL, managed_by_value("ab"));
        assert_eq!(store_of(&labels), Some("ab"));

        let mut other = Labels::new();
        other.insert(MANAGED_BY_LABEL, "other");
        assert_eq!(store_of(&other), None);
        assert_eq!(store_of(&Labels::new()), None);
    }

    #[cfg(feature = "tls")]
    #[test]
    fn tls_with_client_identity_is_refused() {
        use solti_tls::{ClientTlsConfig, TlsIdentity, TrustRoots};

        let tls = ClientTlsConfig::new(TrustRoots::from_pem_bytes(b"roots"))
            .with_identity(TlsIdentity::from_pem_bytes(b"cert", b"key"));
        let result = builder("https://podium.example.com").with_tls(tls).build();
        assert!(matches!(result, Err(ControlError::InvalidConfig(_))));
    }
}

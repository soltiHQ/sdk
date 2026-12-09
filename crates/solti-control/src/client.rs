//! # Podium client
//!
//! [`Client`] sends the three `AgentService` calls over one tonic channel.
//!
//! ```text
//! ControlConfig ──► Endpoint (connect timeout, TLS) ──► lazy Channel
//!                                                           │ Poll / Report / UploadLogs
//!                                                           ▼    + authorization: Bearer …
//!                                             response or tonic::Status
//! ```
//!
//! The channel connects on the first call and reconnects after a failure.
//! A Poll may take [`POLL_TIMEOUT`]: the server hold plus 15 s.
//! Report and UploadLogs take at most [`CALL_TIMEOUT`].
//! Responses up to 64 MiB are decoded.
//! HTTPS requires the `tls` feature: native roots by default, custom roots
//! from the config.
//!
//! [`Hold`] keeps the `google.rpc.RetryInfo` delay a refused call carried.

use std::future::Future;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use tonic_types::StatusExt;

use crate::config::{ControlConfig, POLL_WAIT_MS};
use crate::error::ControlError;
use crate::proto::agent::agent_service_client::AgentServiceClient;
use crate::proto::agent::{PollRequest, PollResponse, ReportRequest, UploadLogsRequest};

/// Largest response the agent decodes.
const MAX_RESPONSE_BYTES: usize = 64 << 20;

/// Deadline of one Poll.
const POLL_TIMEOUT: Duration = Duration::from_millis(POLL_WAIT_MS + 15_000);

/// Deadline of one Report or UploadLogs call.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest server-advised hold the agent honors.
const MAX_HOLD: Duration = Duration::from_secs(3_600);

/// Client of `solti.agent.v1.AgentService`.
pub(crate) struct Client {
    endpoint: Endpoint,
    authorization: Option<MetadataValue<Ascii>>,
    grpc: OnceLock<AgentServiceClient<Channel>>,
    secure: bool,
}

impl Client {
    /// Validates the endpoint, TLS, and token of `config`; connects nothing.
    pub(crate) fn new(config: &ControlConfig) -> Result<Self, ControlError> {
        #[cfg_attr(not(feature = "tls"), allow(unused_mut))]
        let mut endpoint = Endpoint::from_shared(config.endpoint.clone())
            .map_err(|error| {
                ControlError::InvalidConfig(format!("invalid control-plane endpoint: {error}"))
            })?
            .connect_timeout(Duration::from_millis(config.connect_timeout_ms));
        let secure = endpoint.uri().scheme_str() == Some("https");

        #[cfg(feature = "tls")]
        if secure {
            endpoint = endpoint
                .tls_config(client_tls(config.tls.as_ref())?)
                .map_err(|error| {
                    ControlError::InvalidConfig(format!("configure TLS: {}", error_chain(&error)))
                })?;
        }

        #[cfg(not(feature = "tls"))]
        if secure {
            return Err(ControlError::InvalidConfig(
                "an https control-plane endpoint requires the tls feature".into(),
            ));
        }

        let authorization = config
            .token
            .as_ref()
            .map(|token| {
                format!("Bearer {}", token.expose()).parse().map_err(|_| {
                    ControlError::InvalidConfig(
                        "token contains characters invalid for an Authorization header".into(),
                    )
                })
            })
            .transpose()?;

        Ok(Self {
            endpoint,
            authorization,
            grpc: OnceLock::new(),
            secure,
        })
    }

    /// Returns whether the endpoint uses HTTPS.
    pub(crate) fn is_secure(&self) -> bool {
        self.secure
    }

    pub(crate) async fn poll(&self, request: PollRequest) -> Result<PollResponse, tonic::Status> {
        self.call(request, POLL_TIMEOUT, |mut grpc, request| async move {
            grpc.poll(request).await
        })
        .await
    }

    pub(crate) async fn report(&self, request: ReportRequest) -> Result<(), tonic::Status> {
        self.call(request, CALL_TIMEOUT, |mut grpc, request| async move {
            grpc.report(request).await
        })
        .await
        .map(|_| ())
    }

    pub(crate) async fn upload_logs(
        &self,
        request: UploadLogsRequest,
    ) -> Result<(), tonic::Status> {
        self.call(request, CALL_TIMEOUT, |mut grpc, request| async move {
            grpc.upload_logs(request).await
        })
        .await
        .map(|_| ())
    }

    async fn call<Req, Resp, F, Fut>(
        &self,
        message: Req,
        timeout: Duration,
        send: F,
    ) -> Result<Resp, tonic::Status>
    where
        F: FnOnce(AgentServiceClient<Channel>, tonic::Request<Req>) -> Fut,
        Fut: Future<Output = Result<tonic::Response<Resp>, tonic::Status>>,
    {
        let mut request = tonic::Request::new(message);
        if let Some(value) = &self.authorization {
            request
                .metadata_mut()
                .insert("authorization", value.clone());
        }
        request.set_timeout(timeout);
        let response = tokio::time::timeout(timeout, send(self.grpc(), request))
            .await
            .map_err(|_| {
                tonic::Status::deadline_exceeded("control-plane response deadline elapsed")
            })??;
        Ok(response.into_inner())
    }

    fn grpc(&self) -> AgentServiceClient<Channel> {
        self.grpc
            .get_or_init(|| {
                AgentServiceClient::new(self.endpoint.connect_lazy())
                    .max_decoding_message_size(MAX_RESPONSE_BYTES)
            })
            .clone()
    }
}

/// Server-advised pause before the next call of one kind.
#[derive(Default)]
pub(crate) struct Hold(Mutex<Option<Instant>>);

impl Hold {
    /// Holds the next call for the `RetryInfo` delay of `status`, at most one
    /// hour; returns whether `status` carried a delay.
    pub(crate) fn advise(&self, status: &tonic::Status) -> bool {
        let Some(delay) = status
            .get_details_retry_info()
            .and_then(|info| info.retry_delay)
        else {
            return false;
        };
        if delay > MAX_HOLD {
            tracing::warn!(
                event = "control.retry_hold_capped",
                advised_s = delay.as_secs(),
                capped_s = MAX_HOLD.as_secs(),
                "control-plane retry hold capped"
            );
        }
        *self.lock() = Instant::now().checked_add(delay.min(MAX_HOLD));
        true
    }

    /// Drops the hold after a successful call.
    pub(crate) fn clear(&self) {
        *self.lock() = None;
    }

    /// Returns what is left of the hold.
    pub(crate) fn remaining(&self) -> Option<Duration> {
        let mut until = self.lock();
        let remaining = until
            .and_then(|until| until.checked_duration_since(Instant::now()))
            .filter(|remaining| !remaining.is_zero());
        if remaining.is_none() {
            *until = None;
        }
        remaining
    }

    fn lock(&self) -> MutexGuard<'_, Option<Instant>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Builds tonic TLS settings: native roots, or the custom server roots.
#[cfg(feature = "tls")]
fn client_tls(
    custom: Option<&solti_tls::ClientTlsConfig>,
) -> Result<tonic::transport::ClientTlsConfig, ControlError> {
    let tls = tonic::transport::ClientTlsConfig::new();
    let Some(custom) = custom else {
        return Ok(tls.with_native_roots());
    };
    let loaded = custom
        .clone()
        .load()
        .map_err(|error| ControlError::InvalidConfig(format!("load TLS config: {error}")))?;
    Ok(tls.ca_certificate(tonic::transport::Certificate::from_pem(
        loaded.server_roots_pem(),
    )))
}

/// Formats an error and every source in its chain.
#[cfg(feature = "tls")]
fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut messages = Vec::new();
    let mut current = Some(error);
    while let Some(error) = current {
        messages.push(error.to_string());
        current = error.source();
    }
    messages.join(": ")
}

#[cfg(test)]
mod tests {
    use solti_model::{AgentCapabilities, AgentId, Token};
    use tonic::Code;
    use tonic_types::ErrorDetails;

    use super::*;

    fn config(endpoint: &str) -> crate::ControlConfigBuilder {
        ControlConfig::builder(
            AgentId::new("agent-1").unwrap(),
            "agent-1",
            endpoint,
            AgentCapabilities::default(),
        )
    }

    #[test]
    fn plaintext_endpoint_builds_without_connecting() {
        let client = Client::new(&config("http://127.0.0.1:1").build().unwrap()).unwrap();
        assert!(!client.is_secure());
    }

    #[cfg(not(feature = "tls"))]
    #[test]
    fn https_requires_tls_feature() {
        let config = config("https://podium.example.com").build().unwrap();
        assert!(matches!(
            Client::new(&config),
            Err(ControlError::InvalidConfig(_))
        ));
    }

    #[cfg(feature = "tls")]
    #[test]
    fn https_uses_tls() {
        let config = config("https://podium.example.com").build().unwrap();
        assert!(Client::new(&config).unwrap().is_secure());
    }

    #[test]
    fn token_must_fit_an_authorization_header() {
        let config = config("http://127.0.0.1:1")
            .with_token(Token::new("first\nsecond").unwrap())
            .allow_insecure_token_transport()
            .build()
            .unwrap();
        assert!(matches!(
            Client::new(&config),
            Err(ControlError::InvalidConfig(_))
        ));
    }

    fn unavailable(delay: Duration) -> tonic::Status {
        tonic::Status::with_error_details(
            Code::Unavailable,
            "later",
            ErrorDetails::with_retry_info(Some(delay)),
        )
    }

    #[test]
    fn retry_info_sets_a_capped_hold() {
        let hold = Hold::default();
        assert!(!hold.advise(&tonic::Status::unavailable("no retry info")));
        assert_eq!(hold.remaining(), None);

        assert!(hold.advise(&unavailable(Duration::from_secs(2))));
        let remaining = hold.remaining().expect("hold set");
        assert!(remaining <= Duration::from_secs(2) && remaining > Duration::from_secs(1));

        assert!(hold.advise(&unavailable(Duration::from_secs(7_200))));
        let remaining = hold.remaining().expect("hold set");
        assert!(remaining <= MAX_HOLD && remaining > MAX_HOLD - Duration::from_secs(60));

        hold.clear();
        assert_eq!(hold.remaining(), None);
    }
}

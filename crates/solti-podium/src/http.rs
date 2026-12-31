//! HTTPS/JSON implementation of the pull contract.

use std::{fmt, io, num::NonZeroUsize, time::Duration};

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use solti_agent::Capability;
use solti_tls::ClientTls;
use thiserror::Error;

use crate::{Delivery, Heartbeat, Reply, Report, Transport, valid_delivery_id};

/// HTTPS transport failures. Diagnostics omit URLs, credentials and payloads.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum HttpError {
    /// Expected an HTTPS base URL without credentials, query or fragment.
    #[error("invalid Podium HTTPS base URL")]
    Endpoint,
    /// Empty or invalid bearer token.
    #[error("invalid Podium bearer token")]
    Token,
    /// Failed to configure the trust store or HTTP client.
    #[error("cannot initialize HTTPS client")]
    Configuration,
    /// Serialized request or response exceeded the configured limit.
    #[error("Podium message too large")]
    TooLarge,
    /// JSON request could not be encoded.
    #[error("cannot encode Podium request")]
    Encode,
    /// Unexpected content type or malformed payload.
    #[error("invalid Podium JSON response")]
    Decode,
    /// The delivery can be identified but its request cannot be processed.
    #[error("invalid Podium request")]
    InvalidRequest(Box<Report>),
    /// Transport interrupted before completing the message.
    #[error("Podium {0}")]
    Connection(#[source] ConnectionError),
    /// Unsuccessful or unexpected response status.
    #[error("unexpected Podium HTTP status {0}")]
    Status(u16),
}

/// Local network diagnostics. The original HTTP error can contain a private URL.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionError {
    /// The host name could not be resolved.
    #[error("DNS resolution failed")]
    Dns,
    /// The HTTP client reached its deadline.
    #[error("connection timed out")]
    Timeout,
    /// The peer rejected the connection.
    #[error("connection refused")]
    Refused,
    /// The TLS provider reported a protocol or verification error.
    #[error("TLS negotiation failed")]
    Tls,
    /// The connection broke or reading the response failed.
    #[error("connection interrupted")]
    Interrupted,
    /// No more specific cause was available.
    #[error("connection failed")]
    Other,
}

fn connection(error: &reqwest::Error) -> ConnectionError {
    use ConnectionError::*;
    if error.is_timeout() {
        return Timeout;
    }
    if error.is_dns() {
        return Dns;
    }
    let mut cause: &(dyn std::error::Error + 'static) = error;
    loop {
        if cause.is::<rustls::Error>() {
            return Tls;
        }
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            match io.kind() {
                io::ErrorKind::ConnectionRefused => return Refused,
                io::ErrorKind::TimedOut => return Timeout,
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof => return Interrupted,
                _ => {}
            }
            // io::Error::source can skip the wrapped TLS error itself.
            if let Some(inner) = io.get_ref() {
                cause = inner;
                continue;
            }
        }
        let Some(next) = cause.source() else {
            return Other;
        };
        cause = next;
    }
}

/// Agent-scoped HTTPS client. Bearer tokens identify the agent.
///
/// Every request has a 30-second deadline, including the response body.
/// A shorter [`crate::Config::timeout`] takes precedence. Proxies, redirects
/// and implicit retries are disabled. The session controls retry scheduling.
pub struct Http {
    client: Client,
    pull: Url,
    heartbeat: Url,
    report: Url,
    token: HeaderValue,
    max_bytes: usize,
}

impl fmt::Debug for Http {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Http")
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl Http {
    /// Connect via HTTPS using the system trust store. A base path is preserved.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError`] for invalid credentials, URL or TLS configuration.
    pub fn new(base: &str, token: &str) -> Result<Self, HttpError> {
        Self::with_tls(
            base,
            token,
            ClientTls::system().map_err(|_| HttpError::Configuration)?,
        )
    }

    /// Connect using a single private trust anchor in DER format.
    /// Hostname verification remains enabled. System roots are excluded.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError`] for invalid credentials, URL or TLS configuration.
    pub fn with_ca(base: &str, token: &str, certificate_der: &[u8]) -> Result<Self, HttpError> {
        Self::with_tls(
            base,
            token,
            ClientTls::private_der(certificate_der).map_err(|_| HttpError::Configuration)?,
        )
    }

    /// Sets the maximum serialized request and response size. Default 1 MiB.
    pub fn max_bytes(mut self, limit: NonZeroUsize) -> Self {
        self.max_bytes = limit.get();
        self
    }

    /// Connects with a reusable trust policy and optional client identity.
    ///
    /// # Errors
    /// Returns [`HttpError`] for an invalid URL, token or TLS configuration.
    pub fn with_tls(base: &str, token: &str, tls: ClientTls) -> Result<Self, HttpError> {
        let mut base = Url::parse(base).map_err(|_| HttpError::Endpoint)?;
        if base.scheme() != "https"
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(HttpError::Endpoint);
        }
        if !base.path().ends_with('/') {
            base.path_segments_mut()
                .map_err(|_| HttpError::Endpoint)?
                .push("");
        }
        let token = bearer(token)?;
        let client = Client::builder()
            .tls_backend_preconfigured(tls.build().map_err(|_| HttpError::Configuration)?)
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| HttpError::Configuration)?;

        Ok(Self {
            client,
            token,
            heartbeat: base
                .join("v1alpha/heartbeat")
                .map_err(|_| HttpError::Endpoint)?,
            pull: base.join("v1alpha/pull").map_err(|_| HttpError::Endpoint)?,
            report: base
                .join("v1alpha/report")
                .map_err(|_| HttpError::Endpoint)?,
            max_bytes: 1024 * 1024,
        })
    }

    async fn post(&self, url: &Url, value: impl Serialize) -> Result<Response, HttpError> {
        let mut body = Body {
            data: Vec::new(),
            limit: self.max_bytes,
        };
        serde_json::to_writer(&mut body, &value).map_err(|e| {
            if e.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
                HttpError::TooLarge
            } else {
                HttpError::Encode
            }
        })?;
        self.client
            .post(url.clone())
            .header(AUTHORIZATION, self.token.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body.data)
            .send()
            .await
            .map_err(|e| HttpError::Connection(connection(&e)))
    }

    async fn read_delivery(&self, mut response: Response) -> Result<Delivery, HttpError> {
        let json = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
        if !json {
            return Err(HttpError::Decode);
        }
        if response
            .content_length()
            .is_some_and(|n| n > self.max_bytes as u64)
        {
            return Err(HttpError::TooLarge);
        }
        let mut body = Body {
            data: Vec::new(),
            limit: self.max_bytes,
        };
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            HttpError::Connection(if e.is_timeout() {
                ConnectionError::Timeout
            } else {
                ConnectionError::Interrupted
            })
        })? {
            io::Write::write_all(&mut body, &chunk).map_err(|_| HttpError::TooLarge)?;
        }
        let json = std::str::from_utf8(&body.data).map_err(|_| HttpError::Decode)?;
        if !json.trim_start().starts_with('{') {
            return Err(HttpError::Decode);
        }
        serde_json::from_str(json).map_err(|_| {
            // Re-read the entire envelope. A map would silently keep the
            // last of two delivery IDs. A derived struct rejects duplicates.
            #[derive(Deserialize)]
            struct Envelope {
                delivery_id: String,
                // Parse even unknown requests as JSON, including their strings.
                #[serde(default, rename = "request")]
                _request: serde_json::Value,
            }
            match serde_json::from_str::<Envelope>(json) {
                Ok(envelope) if valid_delivery_id(&envelope.delivery_id) => {
                    HttpError::InvalidRequest(Box::new(Report {
                        delivery_id: envelope.delivery_id,
                        reply: Reply::Rejected("invalid_request".into()),
                    }))
                }
                _ => HttpError::Decode,
            }
        })
    }
}

impl Transport for Http {
    type Error = HttpError;

    async fn pull(&mut self, capabilities: &[Capability]) -> Result<Option<Delivery>, HttpError> {
        #[derive(Serialize)]
        struct Pull<'a> {
            capabilities: &'a [Capability],
        }

        let response = self.post(&self.pull, Pull { capabilities }).await?;
        match response.status() {
            StatusCode::NO_CONTENT => Ok(None),
            StatusCode::OK => self.read_delivery(response).await.map(Some),
            status => Err(HttpError::Status(status.as_u16())),
        }
    }

    async fn report(&mut self, report: &Report) -> Result<(), HttpError> {
        let response = self.post(&self.report, report).await?;
        match response.status() {
            StatusCode::NO_CONTENT | StatusCode::GONE => Ok(()),
            status => Err(HttpError::Status(status.as_u16())),
        }
    }

    async fn heartbeat(
        &mut self,
        data: &Heartbeat,
        capabilities: &[Capability],
    ) -> Result<bool, HttpError> {
        #[derive(Serialize)]
        struct Registration<'a> {
            #[serde(flatten)]
            state: &'a Heartbeat,
            capabilities: &'a [Capability],
        }
        let response = self
            .post(
                &self.heartbeat,
                Registration {
                    state: data,
                    capabilities,
                },
            )
            .await?;
        match response.status() {
            StatusCode::NO_CONTENT => Ok(true),
            status => Err(HttpError::Status(status.as_u16())),
        }
    }

    fn rejection(&self, error: &HttpError) -> Option<Report> {
        match error {
            HttpError::InvalidRequest(report) => Some(report.as_ref().clone()),
            _ => None,
        }
    }

    fn retry_while_serving(&self, error: &HttpError) -> bool {
        matches!(
            error,
            HttpError::Connection(_)
                | HttpError::Status(_)
                | HttpError::Decode
                | HttpError::TooLarge
        )
    }

    fn retryable(&self, error: &HttpError) -> bool {
        matches!(
            error,
            HttpError::Connection(_) | HttpError::Status(408 | 429 | 500..=599)
        )
    }
}

// RFC 6750 section 2.1. Never include the token in a parsing error.
fn bearer(token: &str) -> Result<HeaderValue, HttpError> {
    let value = token.trim_end_matches('=');
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
    {
        return Err(HttpError::Token);
    }
    let mut header =
        HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| HttpError::Token)?;
    header.set_sensitive(true);
    Ok(header)
}

struct Body {
    data: Vec<u8>,
    limit: usize,
}

impl io::Write for Body {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        if chunk.len() > self.limit - self.data.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.data.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

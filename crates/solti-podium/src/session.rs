use std::{fmt, time::Duration};

use solti_agent::{Agent, AgentError};
use thiserror::Error;
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout},
};

use crate::{Delivery, Readiness, Registration, Reply, Report, Transport, valid_delivery_id};

/// Settings for a single agent's pull loop.
///
/// Delays and timeouts must be positive, representable by the Tokio timer,
/// and the initial backoff must fit within the maximum.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Deadline for one pull, report or heartbeat attempt. Default 30 seconds.
    pub timeout: Duration,
    /// Delay after an empty pull. Default one second.
    pub idle_delay: Duration,
    /// Retries per failed exchange, excluding the first attempt.
    /// Defaults to unlimited (`None`). Use `Some(0)` to disable retries.
    pub max_retries: Option<u32>,
    /// First retry delay before jitter. Default 250 milliseconds.
    pub initial_backoff: Duration,
    /// Upper bound on exponential backoff. Default 30 seconds.
    pub max_backoff: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            idle_delay: Duration::from_secs(1),
            max_retries: None,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(30),
        }
    }
}

/// The pull loop could not be configured.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// Zero or unrepresentable duration.
    #[error("session durations must be positive and fit the timer")]
    Duration,
    /// Initial backoff exceeds its cap.
    #[error("initial backoff must not exceed maximum backoff")]
    Backoff,
}

/// Failure to exchange a delivery or report with the control plane.
///
/// Request rejections are sent as [`Reply::Rejected`] and leave the loop running.
#[derive(Debug, Error)]
pub enum SessionError<E> {
    /// Transport-specific error.
    #[error("control plane exchange failed: {0}")]
    Transport(#[source] E),
    /// Transport failed to finish before its deadline.
    #[error("control plane exchange timed out")]
    Timeout,
    /// A delivery cannot be acknowledged reliably without a valid ID.
    #[error("invalid delivery ID")]
    InvalidDeliveryId,
    /// Admission is unavailable or ambiguous. The delivery remains unacknowledged.
    #[error("agent unavailable: {0}")]
    Agent(&'static str),
    /// A registered session requires explicit heartbeat support.
    #[error("transport does not support registration")]
    RegistrationUnsupported,
}

/// Pull loop with one in-memory slot for an unacknowledged report.
///
/// A lost acknowledgement triggers a retry of the same report. No further
/// requests are pulled until that report succeeds. Keep the session across
/// reconnects to preserve the slot. Dropping the session loses its contents.
pub struct Session<T> {
    agent: Agent,
    transport: T,
    config: Config,
    pending: Option<Report>,
    registration: Option<Registration>,
    readiness: watch::Sender<Readiness>,
}

impl<T> fmt::Debug for Session<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("config", &self.config)
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

struct RunGuard(watch::Sender<Readiness>);

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.0.send_replace(Readiness::Offline);
    }
}

enum Exchange {
    Pulled(Delivery),
    Idle,
    Progress,
}

impl<T: Transport> Session<T> {
    /// Starts a session with default deadlines and backoff.
    pub fn new(agent: Agent, transport: T) -> Self {
        Self {
            agent,
            transport,
            config: Config::default(),
            pending: None,
            registration: None,
            readiness: watch::Sender::new(Readiness::Offline),
        }
    }

    /// Starts a session with custom deadlines and backoff.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] for invalid durations or backoff bounds.
    pub fn with_config(agent: Agent, transport: T, config: Config) -> Result<Self, ConfigError> {
        let now = Instant::now();
        for duration in [
            config.timeout,
            config.idle_delay,
            config.initial_backoff,
            config.max_backoff,
        ] {
            if duration.is_zero() || now.checked_add(duration).is_none() {
                return Err(ConfigError::Duration);
            }
        }
        if config.initial_backoff > config.max_backoff {
            return Err(ConfigError::Backoff);
        }
        Ok(Self {
            config,
            ..Self::new(agent, transport)
        })
    }

    /// Attach an identity and opt into acknowledged heartbeats before pulls.
    /// Configure before the first exchange. Replacing a registration discards
    /// the preceding telemetry queue and starts a new sequence.
    #[must_use]
    pub fn register(mut self, registration: Registration) -> Self {
        self.registration = Some(registration);
        self
    }

    /// Watch local connection state, including retry pauses and shutdown.
    pub fn readiness(&self) -> watch::Receiver<Readiness> {
        self.readiness.subscribe()
    }

    fn transition(&self, status: Readiness) {
        self.readiness.send_if_modified(|old| {
            let changed = *old != status;
            *old = status;
            changed
        });
    }

    /// Inspect the report awaiting acknowledgement, if any.
    pub fn pending(&self) -> Option<&Report> {
        self.pending.as_ref()
    }

    /// Reconfigure or reconnect the link without losing a pending report.
    /// Keep the agent identity and destination unchanged.
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Makes one bounded attempt to send a pending report, if present.
    ///
    /// # Errors
    ///
    /// Returns a transport failure or timeout and preserves the report.
    pub async fn flush(&mut self) -> Result<(), SessionError<T::Error>> {
        if let Some(report) = self.pending.as_ref() {
            timeout(self.config.timeout, self.transport.report(report))
                .await
                .map_err(|_| SessionError::Timeout)?
                .map_err(SessionError::Transport)?;
            self.pending = None;
        }
        Ok(())
    }

    /// Runs a standalone agent to shutdown. Invalid delivery IDs and exchange
    /// errors selected by [`Transport::retry_while_serving`] use the same backoff and
    /// retry limit as transient failures. A normal stop tries to flush
    /// the last receipt while the agent drains. A fatal session error still
    /// triggers agent shutdown. After a clean, registered stop, all remaining
    /// heartbeats including the final offline notification share one
    /// [deadline](Config::timeout). Prefer [`Self::run_until`] for shared
    /// agents or when retaining the session across reconnects.
    ///
    /// # Errors
    ///
    /// Returns the shutdown error if the final save fails. Otherwise returns
    /// the exchange or final flush error, if any.
    pub async fn serve_until(
        mut self,
        stop: impl Future<Output = ()>,
    ) -> Result<(), SessionError<T::Error>> {
        let result = self.drive(stop, true).await;
        let stopped = result.is_ok();
        let agent = self.agent.clone();
        let (shutdown, report) = tokio::join!(agent.shutdown(), async {
            result?;
            self.flush().await
        });
        shutdown.map_err(|e| SessionError::Agent(e.code()))?;
        if stopped
            && self
                .registration
                .as_ref()
                .is_some_and(Registration::started)
        {
            // The report and the last heartbeat have independent acknowledgements.
            // Preserve a report error even if the telemetry upload also fails.
            let telemetry = timeout(self.config.timeout, async {
                while self.heartbeat(true).await? != Readiness::Offline {
                    tokio::task::yield_now().await;
                }
                Ok(())
            })
            .await
            .unwrap_or(Err(SessionError::Timeout));
            return report.and(telemetry);
        }
        report
    }

    /// Serves until `stop` resolves. Retries transient failures and timeouts
    /// indefinitely by default, with exponential backoff and jitter between
    /// half and full delay. A successful exchange resets the backoff and
    /// any configured [retry limit](Config::max_retries).
    ///
    /// Shutdown interrupts network waits and delays. Once a delivery is
    /// accepted, local dispatch runs to completion before checking `stop`
    /// again. A pending report remains available via [`Self::flush`] or on the
    /// next run. The caller decides when to shut down the underlying agent.
    /// Signal `stop` instead of dropping this future during dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError`] on agent exit, invalid delivery, permanent failure,
    /// or when an exchange has exhausted its retry budget.
    pub async fn run_until(
        &mut self,
        stop: impl Future<Output = ()>,
    ) -> Result<(), SessionError<T::Error>> {
        self.drive(stop, false).await
    }

    fn retryable(&self, error: &SessionError<T::Error>, standalone: bool) -> bool {
        match error {
            SessionError::Transport(e) if standalone => self.transport.retry_while_serving(e),
            SessionError::Transport(e) => self.transport.retryable(e),
            SessionError::Timeout => true,
            SessionError::InvalidDeliveryId => standalone,
            SessionError::Agent(_) | SessionError::RegistrationUnsupported => false,
        }
    }

    async fn drive(
        &mut self,
        stop: impl Future<Output = ()>,
        standalone: bool,
    ) -> Result<(), SessionError<T::Error>> {
        let agent = self.agent.clone();
        let _guard = RunGuard(self.readiness.clone());
        self.transition(Readiness::Connecting);
        let shutdown = async {
            tokio::select! {
                biased;
                () = stop => Ok(()),
                exit = agent.wait() => {
                    let error = exit.err().unwrap_or(AgentError::Closed);
                    Err(SessionError::Agent(error.code()))
                }
            }
        };
        tokio::pin!(shutdown);
        #[cfg(feature = "tracing")]
        let mut last_failure = None;
        let mut retries_left = self.config.max_retries;
        let mut backoff = self.config.initial_backoff;
        loop {
            let exchange = tokio::select! {
                biased;
                result = &mut shutdown => return result,
                exchange = self.exchange() => exchange,
            };

            // Only the main exchange can clear a failure. An optional heartbeat
            // during report backoff says nothing about report delivery.
            #[cfg(feature = "tracing")]
            match &exchange {
                Err(error) => {
                    let (reason, status) = diagnostic(error);
                    if last_failure.replace((reason, status)) != Some((reason, status)) {
                        tracing::warn!(target: "solti_podium", reason, status, "Podium exchange failed");
                    }
                }
                Ok(_) if last_failure.take().is_some() => {
                    tracing::info!(target: "solti_podium", "Podium exchange recovered");
                }
                Ok(_) => {}
            }

            let delay = match exchange {
                Ok(progress) => {
                    retries_left = self.config.max_retries;
                    backoff = self.config.initial_backoff;
                    self.transition(if self.agent.is_ready() {
                        Readiness::Ready
                    } else {
                        Readiness::Busy
                    });
                    match progress {
                        Exchange::Pulled(delivery) => {
                            self.dispatch(delivery).await?;
                            continue;
                        }
                        Exchange::Progress => {
                            // Custom in-memory transports may never yield.
                            tokio::task::yield_now().await;
                            continue;
                        }
                        Exchange::Idle => self.config.idle_delay,
                    }
                }
                Err(error) => {
                    if !self.retryable(&error, standalone) || retries_left == Some(0) {
                        return Err(error);
                    }
                    self.transition(Readiness::Backoff);
                    retries_left = retries_left.map(|n| n - 1);
                    let jitter = backoff / 2000 * fastrand::u32(0..=1000);
                    let delay = backoff - jitter;
                    backoff = backoff.saturating_mul(2).min(self.config.max_backoff);
                    delay
                }
            };

            // Use the retry pause for one optional heartbeat. It cannot
            // shorten the backoff, reset its budget or delay the report.
            // Registration retains the batch if the timer interrupts it.
            let send_heartbeat = self.pending.is_some() && self.registration.is_some();
            tokio::select! {
                biased;
                result = &mut shutdown => return result,
                () = sleep(delay) => {}
                Err(error) = async {
                    match self.heartbeat(false).await {
                        Err(e) if !self.retryable(&e, standalone) => Err(e),
                        _ => Ok(()),
                    }
                }, if send_heartbeat => return Err(error),
            }
        }
    }

    async fn heartbeat(&mut self, offline: bool) -> Result<Readiness, SessionError<T::Error>> {
        let Some(registration) = &mut self.registration else {
            return Ok(Readiness::Ready);
        };
        let readiness = if offline {
            Readiness::Offline
        } else if self.pending.is_some() {
            Readiness::Backoff
        } else if self.agent.is_ready() {
            Readiness::Ready
        } else {
            Readiness::Busy
        };
        let payload = registration.prepare(&self.agent, readiness);
        let send = self.transport.heartbeat(payload, self.agent.capabilities());
        if !timeout(self.config.timeout, send)
            .await
            .map_err(|_| SessionError::Timeout)?
            .map_err(SessionError::Transport)?
        {
            return Err(SessionError::RegistrationUnsupported);
        }
        Ok(registration.acknowledge())
    }

    async fn exchange(&mut self) -> Result<Exchange, SessionError<T::Error>> {
        if self.pending.is_some() {
            self.flush().await?;
            return Ok(Exchange::Progress);
        }
        if self.registration.is_some() {
            let readiness = self.heartbeat(false).await?;
            self.transition(readiness);
            if readiness != Readiness::Ready || !self.agent.is_ready() {
                return Ok(Exchange::Idle);
            }
        }
        let pull = self.transport.pull(self.agent.capabilities());
        match timeout(self.config.timeout, pull)
            .await
            .map_err(|_| SessionError::Timeout)?
        {
            Ok(None) => Ok(Exchange::Idle),
            Ok(Some(delivery)) if valid_delivery_id(&delivery.delivery_id) => {
                Ok(Exchange::Pulled(delivery))
            }
            Ok(Some(_)) => Err(SessionError::InvalidDeliveryId),
            Err(error) => {
                let Some(report) = self.transport.rejection(&error) else {
                    return Err(SessionError::Transport(error));
                };
                if !valid_delivery_id(&report.delivery_id) {
                    return Err(SessionError::InvalidDeliveryId);
                }
                self.pending = Some(report);
                Ok(Exchange::Progress)
            }
        }
    }

    async fn dispatch(&mut self, delivery: Delivery) -> Result<(), SessionError<T::Error>> {
        let Delivery {
            delivery_id,
            request,
        } = delivery;
        let reply = match self.agent.dispatch(request).await {
            Ok(status) => Reply::Status(status),
            Err(error @ (AgentError::Storage(_) | AgentError::Runtime | AgentError::Closed)) => {
                return Err(SessionError::Agent(error.code()));
            }
            Err(error) => Reply::Rejected(error.code().to_owned()),
        };
        self.pending = Some(Report { delivery_id, reply });
        Ok(())
    }
}

// Never format an application transport error or inspect its source chain.
#[cfg(feature = "tracing")]
fn diagnostic<E: 'static>(error: &SessionError<E>) -> (&'static str, Option<u16>) {
    let reason = match error {
        #[cfg(feature = "http")]
        SessionError::Transport(e) => {
            use crate::{ConnectionError::*, HttpError};
            match (e as &dyn std::any::Any).downcast_ref::<HttpError>() {
                Some(HttpError::Connection(cause)) => match cause {
                    Dns => "dns",
                    Timeout => "timeout",
                    Refused => "refused",
                    Tls => "tls",
                    Interrupted => "interrupted",
                    Other => "connection",
                },
                Some(HttpError::Status(status)) => return ("status", Some(*status)),
                Some(HttpError::Decode) => "decode",
                Some(HttpError::TooLarge) => "too_large",
                _ => "transport",
            }
        }
        #[cfg(not(feature = "http"))]
        SessionError::Transport(_) => "transport",
        SessionError::Timeout => "timeout",
        SessionError::InvalidDeliveryId => "invalid_delivery_id",
        SessionError::RegistrationUnsupported => "registration_unsupported",
        SessionError::Agent(_) => "agent",
    };
    (reason, None)
}

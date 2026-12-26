//! Runs client mode. The client watches a server for shutdown orders, and powers this host off
//! when it receives an order or when the server stays unreachable during an outage.

use std::future;
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use thiserror::Error;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::{Instant, sleep_until, timeout_at};
use tonic::transport::Endpoint;
use tonic::{Code, Status, Streaming};
use tracing::{error, info, warn};

use crate::config::ClientConfig;
use crate::grpc::client::{ClientTls, ReadTlsError, network_endpoint};
use crate::grpc::proto::ups_client::UpsClient;
use crate::grpc::proto::watch_event::Event;
use crate::grpc::proto::{PolicyState, WatchEvent, WatchRequest};
use crate::shutdown::{self, Host};

/// The wait before the first attempt to reconnect.
const MIN_RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// The longest wait between two attempts to connect.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(10);

/// The settings of [`run`] that don't come from the config file.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Whether [`run`] returns after it powers the host off. A dry run sets this, because the
    /// host stays up and `run` would otherwise wait forever.
    pub stop_after_power_off: bool,
}

/// The reason client mode stopped.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error(transparent)]
    ReadTls(#[from] ReadTlsError),
    #[error("the TLS files are invalid")]
    InvalidTls(#[source] tonic::transport::Error),
    #[error("can't listen for SIGHUP")]
    Signal(#[source] std::io::Error),
    #[error("the server won't send shutdown orders to this client: {0}")]
    Denied(String),
}

/// The server's last policy state and the time the client lost the server. [`Link::power_off_at`]
/// computes from them when the client powers off without a shutdown order.
#[derive(Debug)]
struct Link {
    server_lost_grace: Duration,
    /// Whether the last policy state from the server was `OnBattery`, `ShuttingDown`, or
    /// `PoweringOff`.
    outage: bool,
    /// When the client lost the server. It's `None` from the time the server reports a policy
    /// state until the client loses the server again.
    lost_since: Option<Instant>,
}

impl Link {
    fn new(server_lost_grace: Duration) -> Self {
        Self {
            server_lost_grace,
            outage: false,
            lost_since: None,
        }
    }

    /// Records that a `Watch` call failed or ended at `now`. Only the first loss sets `lost_since`,
    /// and a failed attempt to reconnect leaves it unchanged.
    fn lost(&mut self, now: Instant) {
        self.lost_since.get_or_insert(now);
    }

    /// Records a policy state from the server and clears `lost_since`, because a policy state
    /// shows that the server is reachable.
    ///
    /// An accepted `Watch` call doesn't clear `lost_since`. A server that restarts in a loop
    /// accepts the call and then drops it, and it would otherwise restart the grace period each
    /// time.
    fn policy_state(&mut self, state: PolicyState) {
        self.lost_since = None;
        match state {
            PolicyState::Online => self.outage = false,
            PolicyState::OnBattery | PolicyState::ShuttingDown | PolicyState::PoweringOff => {
                self.outage = true;
            }
            PolicyState::Unspecified => {}
        }
    }

    /// Returns the time at which the client powers off on its own, which is `server_lost_grace`
    /// after it lost the server during an outage. Returns `None` while the server is reachable, or
    /// if the UPS was on mains at the server's last report.
    fn power_off_at(&self) -> Option<Instant> {
        self.lost_since
            .filter(|_| self.outage)
            .map(|since| since + self.server_lost_grace)
    }
}

/// How a `Watch` stream ended.
enum StreamEnd {
    /// The server sent a shutdown order.
    Ordered,
    /// The stream closed or failed.
    Lost(Option<Status>),
}

/// Runs client mode. If `options.stop_after_power_off` is set, it returns `Ok` after it powers
/// the host off.
///
/// # Errors
///
/// Returns [`ClientError`] if a TLS file can't be read or is invalid, or if the server rejects the
/// client's request for shutdown orders.
pub async fn run(
    config: ClientConfig,
    options: Options,
    mut host: impl Host,
) -> Result<(), ClientError> {
    let mut hangups = signal(SignalKind::hangup()).map_err(ClientError::Signal)?;
    // `run` returns an error here if the client starts with unreadable or invalid TLS files.
    endpoint(&config)?;
    let mut link = Link::new(config.server_lost_grace);
    let mut delays = reconnect_delays();
    info!(server = %config.server, "watching the server for shutdown orders");

    loop {
        let deadline = link.power_off_at();
        if deadline.is_some_and(|at| at <= Instant::now()) {
            warn!(
                server_lost_grace = ?config.server_lost_grace,
                "the server is unreachable during an outage, so the client powers off"
            );
            return power_off(&mut host, options).await;
        }

        let opening = open(&config);
        let opened = match deadline {
            // If the deadline passes first, the next iteration powers the host off.
            Some(at) => match timeout_at(at, opening).await {
                Ok(opened) => opened,
                Err(_) => continue,
            },
            None => opening.await,
        };

        match opened {
            Ok(mut stream) => {
                info!("connected to the server");

                match watch(&mut stream, &mut link, &mut hangups, &config).await {
                    StreamEnd::Ordered => {
                        info!("the server ordered a shutdown");
                        // `stream` stays open here, so the client disconnects from the server
                        // only when `power_off` returns.
                        return power_off(&mut host, options).await;
                    }
                    StreamEnd::Lost(status) => {
                        warn!(error = ?status, "lost the connection to the server");
                        // The server reported a state on this connection, so reconnecting
                        // starts again from `MIN_RECONNECT_DELAY`.
                        if link.lost_since.is_none() {
                            delays = reconnect_delays();
                        }
                    }
                }
            }
            Err(OpenError::Denied(message)) => return Err(ClientError::Denied(message)),
            Err(OpenError::Unreachable(error)) => {
                warn!(error, "can't connect to the server");
            }
        }
        link.lost(Instant::now());

        let retry_at = Instant::now() + delays.next().unwrap_or(MAX_RECONNECT_DELAY);
        let wake_at = link.power_off_at().map_or(retry_at, |at| at.min(retry_at));
        sleep_until(wake_at).await;
    }
}

/// Powers the host off. Returns immediately if `options.stop_after_power_off` is set. Otherwise,
/// returns after systemd has asked brownout to stop and the host's other units have stopped.
async fn power_off(host: &mut impl Host, options: Options) -> Result<(), ClientError> {
    if options.stop_after_power_off {
        host.power_off();
        return Ok(());
    }

    // The handler must exist before the shutdown starts, because an unhandled SIGTERM ends the
    // process.
    let terminate = signal(SignalKind::terminate());
    host.power_off();
    match terminate {
        Ok(mut terminate) => {
            terminate.recv().await;
            shutdown::wait_for_other_units().await;
        }
        Err(error) => {
            warn!(%error, "can't listen for SIGTERM, so brownout won't wait for the host's other units to stop");
            future::pending::<()>().await;
        }
    }

    Ok(())
}

/// The reason a `Watch` call failed.
enum OpenError {
    /// The client's certificate lacks a permission. Retrying can't succeed.
    Denied(String),
    Unreachable(String),
}

/// Reads the TLS files and builds an endpoint for the server URL in `config`.
fn endpoint(config: &ClientConfig) -> Result<Endpoint, ClientError> {
    let tls = ClientTls::read(&config.cert, &config.key, &config.ca)?;

    network_endpoint(&config.server, tls).map_err(ClientError::InvalidTls)
}

/// Connects to the server and calls `Watch` with `receive_shutdown_orders` set.
///
/// Each call reads the TLS files, so a connection that starts after a certificate is replaced
/// uses the new certificate.
async fn open(config: &ClientConfig) -> Result<Streaming<WatchEvent>, OpenError> {
    let channel = endpoint(config)
        .map_err(|error| OpenError::Unreachable(format!("{error:?}")))?
        .connect()
        .await
        .map_err(|error| OpenError::Unreachable(format!("{error:?}")))?;
    let mut client = UpsClient::new(channel);
    let request = WatchRequest {
        receive_shutdown_orders: true,
    };

    match client.watch(request).await {
        Ok(response) => Ok(response.into_inner()),
        Err(status) if status.code() == Code::PermissionDenied => {
            Err(OpenError::Denied(status.message().to_owned()))
        }
        Err(status) => Err(OpenError::Unreachable(status.to_string())),
    }
}

/// Reads events from `stream` until the server orders a shutdown or the stream ends.
///
/// On SIGHUP, `watch` reads the TLS files from disk again and opens a second connection with
/// them. If the server accepts the second connection, `watch` replaces `stream` with it.
/// Otherwise `watch` logs an error and keeps reading from `stream`, so installing a bad
/// certificate doesn't disconnect the client.
async fn watch(
    stream: &mut Streaming<WatchEvent>,
    link: &mut Link,
    hangups: &mut Signal,
    config: &ClientConfig,
) -> StreamEnd {
    // The future that opens the second connection, or `None` when no attempt is in progress.
    let mut replacement = None;

    loop {
        let replaced = async {
            match replacement.as_mut() {
                Some(opening) => opening.await,
                None => future::pending().await,
            }
        };

        tokio::select! {
            end = read(stream, link) => return end,
            Some(()) = hangups.recv() => {
                info!("received SIGHUP, so opening a second connection with the TLS files on disk");
                replacement = Some(Box::pin(open(config)));
            }
            opened = replaced => {
                replacement = None;
                match opened {
                    Ok(opened) => {
                        info!("connected to the server with the new TLS files");
                        *stream = opened;
                    }
                    Err(OpenError::Denied(error) | OpenError::Unreachable(error)) => error!(
                        error,
                        "can't connect with the new TLS files, so the first connection stays in use"
                    ),
                }
            }
        }
    }
}

/// Reads events until the server orders a shutdown or the stream ends, and records each policy
/// state in `link`.
///
/// Dropping this future between events is safe, because `stream` buffers the bytes that it has
/// already read.
async fn read(stream: &mut Streaming<WatchEvent>, link: &mut Link) -> StreamEnd {
    loop {
        match stream.message().await {
            Ok(Some(event)) => match event.event {
                Some(Event::Shutdown(_)) => return StreamEnd::Ordered,
                Some(Event::Policy(policy)) => link.policy_state(policy.state()),
                Some(Event::Snapshot(_) | Event::Lost(_)) | None => {}
            },
            Ok(None) => return StreamEnd::Lost(None),
            Err(status) => return StreamEnd::Lost(Some(status)),
        }
    }
}

/// Returns the waits between attempts to connect. They double from [`MIN_RECONNECT_DELAY`] to
/// [`MAX_RECONNECT_DELAY`].
fn reconnect_delays() -> impl Iterator<Item = Duration> {
    ExponentialBuilder::new()
        .with_min_delay(MIN_RECONNECT_DELAY)
        .with_max_delay(MAX_RECONNECT_DELAY)
        .without_max_times()
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRACE: Duration = Duration::from_secs(60);

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn a_client_that_loses_the_server_during_an_outage_powers_off_after_the_grace_period() {
        let start = Instant::now();
        let mut link = Link::new(GRACE);
        link.policy_state(PolicyState::OnBattery);

        link.lost(start);

        assert_eq!(link.power_off_at(), Some(start + GRACE));
    }

    #[test]
    fn a_client_that_loses_the_server_while_the_ups_is_on_mains_keeps_running() {
        let mut link = Link::new(GRACE);
        link.policy_state(PolicyState::OnBattery);
        link.policy_state(PolicyState::Online);

        link.lost(Instant::now());

        assert_eq!(link.power_off_at(), None);
    }

    #[test]
    fn a_client_that_has_never_reached_the_server_keeps_running() {
        let mut link = Link::new(GRACE);

        link.lost(Instant::now());

        assert_eq!(link.power_off_at(), None);
    }

    #[test]
    fn failed_reconnects_do_not_restart_the_grace_period() {
        let start = Instant::now();
        let mut link = Link::new(GRACE);
        link.policy_state(PolicyState::ShuttingDown);
        link.lost(start);

        link.lost(start + secs(20));

        assert_eq!(link.power_off_at(), Some(start + GRACE));
    }

    #[test]
    fn a_policy_state_from_the_server_cancels_the_power_off() {
        let start = Instant::now();
        let mut link = Link::new(GRACE);
        link.policy_state(PolicyState::OnBattery);
        link.lost(start);

        link.policy_state(PolicyState::OnBattery);

        assert_eq!(link.power_off_at(), None);
        link.lost(start + secs(30));
        assert_eq!(link.power_off_at(), Some(start + secs(90)));
    }
}

//! Connects a [`Session`] to the broker. The task runs separately from the shutdown policy, so a
//! broker that is down or slow can't delay a shutdown.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};
use std::{fs, io};

use backon::{BackoffBuilder, ExponentialBuilder};
use rumqttc::{
    AsyncClient, Event, EventLoop, LastWill, MqttOptions, Packet, PublishOptions, QoS,
    TlsConfiguration, Transport,
};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ClientConfig, RootCertStore};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

use super::session::{Input, Output, Session};
use super::{OFFLINE, Topics};
use crate::config::{ClientCertificate, Mqtt, UpsKey};
use crate::driver::thread;
use crate::model::{Command, Reading};
use crate::policy::{State, Trigger};
use crate::telemetry;

/// How often the client pings an idle broker. The broker publishes the last-will message after one
/// and a half times this long without a packet from the client.
const KEEP_ALIVE_SECONDS: u16 = 30;
/// How many outgoing messages the client queues while it waits for the connection.
const QUEUE_CAPACITY: usize = 64;
/// The wait before the first attempt to reconnect.
const MIN_RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// The longest wait between two attempts to connect.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);

/// The reason the MQTT task couldn't start.
#[derive(Debug, Error)]
pub enum MqttError {
    #[error("can't read the MQTT file {}", path.display())]
    ReadFile { path: PathBuf, source: io::Error },
    #[error("the password file {} isn't UTF-8", .0.display())]
    PasswordNotUtf8(PathBuf),
    #[error("the MQTT file {} has no valid PEM {kind}", path.display())]
    InvalidPem { path: PathBuf, kind: &'static str },
    #[error("can't load any of the system's root certificates, so set `ca` in `[mqtt]`")]
    NoSystemRoots,
    #[error("the MQTT client certificate and its key are invalid")]
    ClientCertificate(#[source] rustls::Error),
}

/// The channels that connect the task to the server and the driver thread.
#[derive(Debug)]
pub struct Channels {
    pub readings: watch::Receiver<Reading>,
    pub policy: watch::Receiver<(State, Option<Trigger>)>,
    pub commands: std_mpsc::Sender<thread::Request>,
}

/// Reads the files whose paths are in `config`, and starts a task that publishes the state of the
/// UPS with the config key `key` and the display name `name`.
///
/// # Errors
///
/// Returns [`MqttError`] if a file can't be read or is invalid.
pub fn start(config: &Mqtt, key: &UpsKey, name: &str, channels: Channels) -> Result<(), MqttError> {
    let topics = Topics::new(config, key);
    let options = options(config, key, &topics)?;
    let (client, event_loop) = AsyncClient::builder(options)
        .capacity(QUEUE_CAPACITY)
        .build();
    let policy = channels.policy.borrow().0;
    let session = Session::new(topics, key.clone(), name.to_owned(), policy);
    let (events, broker) = mpsc::channel(QUEUE_CAPACITY);

    info!(broker = %config.url, "publishing the UPS over MQTT");
    tokio::spawn(connect(event_loop, events));
    tokio::spawn(run(session, client, broker, channels));

    Ok(())
}

fn read(path: &Path) -> Result<Vec<u8>, MqttError> {
    fs::read(path).map_err(|source| MqttError::ReadFile {
        path: path.to_owned(),
        source,
    })
}

/// Builds the connection options, with a last-will message that marks the UPS as offline.
fn options(config: &Mqtt, key: &UpsKey, topics: &Topics) -> Result<MqttOptions, MqttError> {
    let mut options = MqttOptions::new(
        format!("brownout-{key}"),
        (config.url.host.clone(), config.url.port),
    );
    options.set_keep_alive(KEEP_ALIVE_SECONDS);
    options.set_last_will(LastWill::new(
        topics.availability.clone(),
        OFFLINE,
        QoS::AtLeastOnce,
        true,
    ));

    if let Some(login) = &config.login {
        let password = match &login.password_file {
            Some(path) => {
                let contents = String::from_utf8(read(path)?)
                    .map_err(|_| MqttError::PasswordNotUtf8(path.clone()))?;
                // An editor ends the file with a newline, which isn't part of the password.
                contents.trim_end_matches(['\r', '\n']).to_owned()
            }
            None => String::new(),
        };
        options.set_credentials(login.username.clone(), password);
    }
    if config.url.tls {
        let tls = TlsConfiguration::Rustls(Arc::new(tls(config)?));
        options.set_transport(Transport::Tls(tls));
    }

    Ok(options)
}

/// Builds the TLS settings from the files in `config`. It parses the files at startup, so that a
/// bad file stops brownout then instead of failing every connection attempt.
fn tls(config: &Mqtt) -> Result<ClientConfig, MqttError> {
    let certificates = |path: &Path| {
        let invalid = || MqttError::InvalidPem {
            path: path.to_owned(),
            kind: "certificate",
        };
        let certificates = CertificateDer::pem_slice_iter(&read(path)?)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid())?;

        if certificates.is_empty() {
            Err(invalid())
        } else {
            Ok(certificates)
        }
    };

    let mut roots = RootCertStore::empty();
    if let Some(ca) = &config.ca {
        for certificate in certificates(ca)? {
            roots.add(certificate).map_err(|_| MqttError::InvalidPem {
                path: ca.clone(),
                kind: "certificate",
            })?;
        }
    } else {
        // `add_parsable_certificates` skips any system root certificate that rustls can't parse.
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        if roots.is_empty() {
            return Err(MqttError::NoSystemRoots);
        }
    }

    let builder = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default TLS versions")
        .with_root_certificates(roots);
    match &config.client_certificate {
        Some(ClientCertificate { cert, key }) => {
            let key_der =
                PrivateKeyDer::from_pem_slice(&read(key)?).map_err(|_| MqttError::InvalidPem {
                    path: key.clone(),
                    kind: "private key",
                })?;
            builder
                .with_client_auth_cert(certificates(cert)?, key_der)
                .map_err(MqttError::ClientCertificate)
        }
        None => Ok(builder.with_no_client_auth()),
    }
}

/// Something that happened on the connection to the broker.
#[derive(Debug)]
enum BrokerEvent {
    Connected,
    Disconnected,
    Message { topic: String, payload: Vec<u8> },
}

/// Keeps the connection to the broker open, and sends what happens on it to `events`.
///
/// This runs in its own task because `EventLoop::poll` must run to completion. A `select!` that
/// also waits for readings would cancel a connection attempt each time a reading arrives.
async fn connect(mut event_loop: EventLoop, events: mpsc::Sender<BrokerEvent>) {
    let mut delays = reconnect_delays();
    let mut connected = false;

    loop {
        let event = match event_loop.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                info!("connected to the MQTT broker");
                connected = true;
                delays = reconnect_delays();
                BrokerEvent::Connected
            }
            Ok(Event::Incoming(Packet::Publish(message))) => BrokerEvent::Message {
                // Invalid UTF-8 bytes in a topic become U+FFFD, so the topic differs from every
                // command topic and the session ignores it.
                topic: String::from_utf8_lossy(&message.topic).into_owned(),
                payload: message.payload.to_vec(),
            },
            Ok(_) => continue,
            Err(error) => {
                if connected {
                    warn!(%error, "lost the connection to the MQTT broker");
                } else {
                    warn!(%error, "can't connect to the MQTT broker");
                }
                connected = false;
                if events.send(BrokerEvent::Disconnected).await.is_err() {
                    return;
                }
                // The next `poll` reconnects.
                tokio::time::sleep(delays.next().unwrap_or(MAX_RECONNECT_DELAY)).await;
                continue;
            }
        };
        if events.send(event).await.is_err() {
            return;
        }
    }
}

/// Passes events from the broker, readings, and policy states to `session`, and performs each
/// `Output` that `session` returns. Stops when the driver thread stops.
async fn run(
    mut session: Session,
    client: AsyncClient,
    mut broker: mpsc::Receiver<BrokerEvent>,
    mut channels: Channels,
) {
    // A `watch` channel reports only the changes after this point, so the session needs the
    // reading that the channel holds now.
    let reading = channels.readings.borrow_and_update().clone();
    session.handle(Input::Reading(Box::new(reading)), Instant::now());

    loop {
        let input = tokio::select! {
            event = broker.recv() => match event {
                Some(BrokerEvent::Connected) => Input::Connected,
                Some(BrokerEvent::Disconnected) => Input::Disconnected,
                Some(BrokerEvent::Message { topic, payload }) => Input::Message { topic, payload },
                None => return,
            },
            changed = channels.readings.changed() => {
                if changed.is_err() {
                    return;
                }
                Input::Reading(Box::new(channels.readings.borrow_and_update().clone()))
            }
            changed = channels.policy.changed() => {
                if changed.is_err() {
                    return;
                }
                Input::Policy(channels.policy.borrow_and_update().0)
            }
        };

        for output in session.handle(input, Instant::now()) {
            // The `try_` calls return at once, and fail if the queue is full.
            let queued = match output {
                Output::Subscribe(topic) => client.try_subscribe(topic, QoS::AtLeastOnce),
                Output::Publish { topic, payload } => {
                    client.try_publish(topic, payload, PublishOptions::at_least_once().retained())
                }
                Output::Command(command) => {
                    send(&channels.commands, command);
                    Ok(())
                }
            };
            if let Err(error) = queued {
                warn!(%error, "can't queue a message for the MQTT broker");
                telemetry::counters().mqtt_queue_failures.add(1, &[]);
                // The session publishes the message again at the next reading.
                session.forget_published();
            }
        }
    }
}

/// Sends `command` to the driver thread, and logs the result that the UPS returns.
fn send(commands: &std_mpsc::Sender<thread::Request>, command: Command) {
    let (reply, result) = oneshot::channel();
    if commands
        .send(thread::Request::Command { command, reply })
        .is_err()
    {
        warn!(
            ?command,
            "the driver thread stopped, so the command from MQTT is lost"
        );
        return;
    }

    tokio::spawn(async move {
        match result.await {
            Ok(Ok(())) => info!(?command, "the UPS accepted a command from MQTT"),
            Ok(Err(error)) => warn!(?command, %error, "the UPS rejected a command from MQTT"),
            Err(_) => warn!(
                ?command,
                "the driver thread stopped before the UPS responded"
            ),
        }
    });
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
    use crate::mqtt::testing;

    fn config(toml: &str) -> Mqtt {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn the_password_comes_from_the_file_without_its_last_newline() {
        let directory = tempfile::tempdir().unwrap();
        let password_file = directory.path().join("password");
        fs::write(&password_file, "hunter2\n").unwrap();
        let config = config(&format!(
            r#"
            url = "mqtt://broker.example"
            username = "brownout"
            password_file = "{}"
            "#,
            password_file.display()
        ));

        let options = options(&config, &testing::key(), &testing::topics()).unwrap();

        assert_eq!(
            options.auth(),
            &rumqttc::ConnectAuth::UsernamePassword {
                username: "brownout".to_owned(),
                password: "hunter2".into(),
            }
        );
        assert_eq!(
            options.broker().tcp_address(),
            Some(("broker.example", 1883))
        );
    }

    #[test]
    fn an_mqtts_url_without_a_ca_trusts_the_system_roots() {
        let config = config(r#"url = "mqtts://broker.example""#);

        let options = options(&config, &testing::key(), &testing::topics()).unwrap();

        assert!(matches!(options.transport(), Transport::Tls(_)));
    }

    #[test]
    fn start_fails_for_a_ca_file_without_a_certificate() {
        let directory = tempfile::tempdir().unwrap();
        let ca = directory.path().join("ca.crt");
        fs::write(&ca, "not PEM").unwrap();
        let config = config(&format!(
            r#"
            url = "mqtts://broker.example"
            ca = "{}"
            "#,
            ca.display()
        ));

        let error = options(&config, &testing::key(), &testing::topics()).unwrap_err();

        assert!(matches!(
            error,
            MqttError::InvalidPem {
                kind: "certificate",
                ..
            }
        ));
    }

    #[test]
    fn start_fails_for_a_missing_file() {
        let config = config(
            r#"
            url = "mqtts://broker.example"
            ca = "/nonexistent/ca.crt"
            "#,
        );

        let error = options(&config, &testing::key(), &testing::topics()).unwrap_err();

        assert_eq!(
            error.to_string(),
            "can't read the MQTT file /nonexistent/ca.crt"
        );
    }
}

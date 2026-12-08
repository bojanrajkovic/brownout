//! Runs client mode against a server over mTLS.

#[path = "common/host.rs"]
mod host;
#[path = "common/mtls_server.rs"]
mod mtls_server;
#[path = "common/tls.rs"]
mod tls;

use std::fs;
use std::time::Duration;

use brownout::client::{self, ClientError, Options};
use brownout::config::ClientConfig;
use host::{RecordingHost, Step};
use mtls_server::Server;

const OPTIONS: Options = Options {
    stop_after_power_off: true,
};

/// Writes a client certificate for `dns_name` to the server's directory, and returns the client's
/// config.
fn config(server: &Server, dns_name: &str, server_lost_grace: &str) -> ClientConfig {
    let tls = server.ca.client(dns_name);
    let directory = server.directory.path();
    fs::write(directory.join("client.crt"), tls.cert).unwrap();
    fs::write(directory.join("client.key"), tls.key).unwrap();

    toml::from_str(&format!(
        r#"
        server = "{url}"
        cert = "{directory}/client.crt"
        key = "{directory}/client.key"
        ca = "{directory}/ca.crt"
        server_lost_grace = "{server_lost_grace}"
        "#,
        url = server.url,
        directory = directory.display(),
    ))
    .unwrap()
}

/// Runs the client, and fails the test if the client is still running after ten seconds.
async fn run(config: ClientConfig, host: RecordingHost) -> Result<(), ClientError> {
    tokio::time::timeout(Duration::from_secs(10), client::run(config, OPTIONS, host))
        .await
        .expect("the client didn't stop")
}

#[tokio::test]
async fn the_client_powers_off_when_the_server_orders_a_shutdown() {
    let mut server = Server::start("long-outage", "1s");
    server.wait_until_listening().await;
    let host = RecordingHost::default();

    run(config(&server, "client.test", "1h"), host.clone())
        .await
        .unwrap();

    assert_eq!(*host.steps.lock().unwrap(), [Step::PoweredOff]);
    // The client's stream closed when `run` returned, so the server powers off too.
    tokio::time::timeout(Duration::from_secs(5), &mut server.task)
        .await
        .expect("the server didn't stop")
        .unwrap()
        .unwrap();
    assert!(
        server
            .host
            .steps
            .lock()
            .unwrap()
            .contains(&Step::PoweredOff)
    );
}

#[tokio::test]
async fn the_client_powers_off_when_it_loses_the_server_during_an_outage() {
    // `on_battery_for` is an hour, so the server never orders a shutdown.
    let server = Server::start("long-outage", "1h");
    server.wait_until_listening().await;
    let host = RecordingHost::default();
    let client = tokio::spawn(run(config(&server, "client.test", "200ms"), host.clone()));
    // Give the client time to connect and to receive the on-battery state.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!client.is_finished());

    server.stop();

    client.await.unwrap().unwrap();
    assert_eq!(*host.steps.lock().unwrap(), [Step::PoweredOff]);
}

#[tokio::test]
async fn the_client_stops_when_its_certificate_lacks_the_shutdown_permission() {
    let server = Server::start("on-mains", "1h");
    server.wait_until_listening().await;
    let host = RecordingHost::default();

    let error = run(config(&server, "reader.test", "1h"), host.clone())
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "the server won't send shutdown orders to this client: the caller needs the `shutdown` \
         permission"
    );
    assert!(host.steps.lock().unwrap().is_empty());
}

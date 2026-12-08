//! Calls a running server over mTLS.

#[path = "common/host.rs"]
mod host;
#[path = "common/tls.rs"]
mod tls;

use std::net::TcpListener;
use std::time::Duration;

use brownout::config::ServerConfig;
use brownout::grpc::client::connect_network;
use brownout::grpc::proto::run_command_request::Command;
use brownout::grpc::proto::ups_client::UpsClient;
use brownout::grpc::proto::watch_event::Event;
use brownout::grpc::proto::{RunCommandRequest, WatchRequest};
use brownout::server::{self, Options, ServerError};
use host::{RecordingHost, Step};
use tempfile::TempDir;
use tls::Ca;
use tokio::task::JoinHandle;
use tonic::Code;
use tonic::transport::Channel;

/// A server that listens on a loopback port, and the CA that signs its clients' certificates.
struct Server {
    port: u16,
    ca: Ca,
    host: RecordingHost,
    task: JoinHandle<Result<(), ServerError>>,
    _directory: TempDir,
}

impl Server {
    /// Starts a server that reads `scenario` and has these `[grpc.clients]`:
    ///
    /// - `client.test` has `read` and `shutdown`
    /// - `reader.test` has `read`
    fn start(scenario: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let ca = Ca::new();
        let files = ca.write_server_files(directory.path());
        let port = free_port();
        let config: ServerConfig = format!(
            r#"
            [ups.rack]
            name = "Rack UPS"
            driver = "sim"
            scenario = "{manifest}/tests/scenarios/{scenario}.toml"

            [shutdown]
            on_battery_for = "1s"
            client_grace = "1h"
            outlet_off_after = "60s"

            [grpc]
            listen = "127.0.0.1:{port}"
            cert = "{cert}"
            key = "{key}"
            ca = "{ca}"

            [grpc.clients]
            "client.test" = ["read", "shutdown"]
            "reader.test" = ["read"]
            "#,
            manifest = env!("CARGO_MANIFEST_DIR"),
            cert = files.cert.display(),
            key = files.key.display(),
            ca = files.ca.display(),
        )
        .parse()
        .unwrap();
        let options = Options {
            poll_interval: Duration::from_millis(5),
            stop_after_power_off: true,
            socket: None,
        };
        let host = RecordingHost::default();
        let task = tokio::spawn(server::run(config, options, host.clone()));

        Self {
            port,
            ca,
            host,
            task,
            _directory: directory,
        }
    }

    /// Connects with a certificate that has `dns_name` as its DNS name.
    async fn connect(&self, dns_name: &str) -> UpsClient<Channel> {
        let tls = self.ca.client(dns_name);
        let url = format!("https://localhost:{}", self.port);
        for _ in 0..500 {
            if let Ok(client) = connect_network(url.clone(), tls.clone()).await {
                return client;
            }
            assert!(!self.task.is_finished(), "the server stopped at startup");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the server didn't accept the connection");
    }
}

/// Returns a port that was free a moment ago.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn the_server_powers_off_when_its_only_client_disconnects_after_a_shutdown_order() {
    let server = Server::start("long-outage");
    let mut client = server.connect("client.test").await;
    let mut stream = client
        .watch(WatchRequest {
            receive_shutdown_orders: true,
        })
        .await
        .unwrap()
        .into_inner();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = stream.message().await.unwrap().expect("the stream ended");
            if matches!(event.event, Some(Event::Shutdown(_))) {
                break;
            }
        }
    })
    .await
    .expect("the shutdown order didn't arrive");
    drop(stream);
    drop(client);

    // `client_grace` is an hour, so the server stops this soon only because the client
    // disconnected.
    tokio::time::timeout(Duration::from_secs(5), server.task)
        .await
        .expect("the server didn't stop")
        .unwrap()
        .unwrap();
    let steps = server.host.steps.lock().unwrap();
    assert!(matches!(
        steps.as_slice(),
        [Step::WroteFlag(_), Step::PoweredOff]
    ));
}

#[tokio::test]
async fn the_server_denies_a_certificate_that_the_config_does_not_list() {
    let server = Server::start("on-mains");
    let mut client = server.connect("stranger.test").await;

    let status = client.watch(WatchRequest::default()).await.unwrap_err();

    assert_eq!(status.code(), Code::PermissionDenied);
}

#[tokio::test]
async fn a_certificate_has_only_the_permissions_that_the_config_lists_for_it() {
    let server = Server::start("on-mains");
    let mut client = server.connect("reader.test").await;

    client.watch(WatchRequest::default()).await.unwrap();
    let shutdown = client
        .watch(WatchRequest {
            receive_shutdown_orders: true,
        })
        .await
        .unwrap_err();
    let command = client
        .run_command(RunCommandRequest {
            command: Some(Command::Beeper(false)),
        })
        .await
        .unwrap_err();

    assert_eq!(shutdown.code(), Code::PermissionDenied);
    assert_eq!(command.code(), Code::PermissionDenied);
}

#[tokio::test]
async fn the_server_rejects_a_certificate_that_another_ca_signed() {
    let server = Server::start("on-mains");
    // Wait until the server accepts connections.
    server.connect("reader.test").await;
    let mut tls = Ca::new().client("client.test");
    tls.ca = server.ca.client("unused.test").ca;

    // The handshake can fail in `connect` or in the first call, so the test accepts either.
    let url = format!("https://localhost:{}", server.port);
    let refused = match connect_network(url, tls).await {
        Ok(mut client) => client.watch(WatchRequest::default()).await.is_err(),
        Err(_) => true,
    };

    assert!(refused);
}

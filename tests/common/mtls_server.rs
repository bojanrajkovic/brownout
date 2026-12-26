//! Starts a server that clients connect to over mTLS.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of this module"
)]

use std::net::TcpListener;
use std::time::Duration;

use brownout::config::ServerConfig;
use brownout::grpc::client::{ServerUrl, connect_network};
use brownout::grpc::proto::ups_client::UpsClient;
use brownout::server::{self, Options, ServerError};
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use tonic::transport::Channel;

use crate::host::RecordingHost;
use crate::tls::{Ca, ServerFiles};

/// A server that listens on a loopback port, and the CA that signs its clients' certificates.
///
/// The server has its own runtime, so that stopping the runtime also stops the listener.
pub struct Server {
    pub url: ServerUrl,
    /// The loopback port that the server listens on.
    pub port: u16,
    pub ca: Ca,
    pub host: RecordingHost,
    /// The result of `server::run`.
    pub task: JoinHandle<Result<(), ServerError>>,
    pub directory: TempDir,
    /// `None` only while the server is being dropped.
    runtime: Option<Runtime>,
}

impl Server {
    /// Starts a server that reads `scenario`, triggers a shutdown after `on_battery_for` on
    /// battery, and has these `[grpc.clients]`:
    ///
    /// - `client.test` has `read` and `shutdown`, and shuts down first
    /// - `database.test` has `read` and `shutdown`, and shuts down last
    /// - `reader.test` has `read`
    /// - `admin.test` has `read` and `command`
    pub fn start(scenario: &str, on_battery_for: &str) -> Self {
        Self::start_with_ca(scenario, on_battery_for, Ca::new())
    }

    /// Starts a server as [`Server::start`] does, with certificates that `ca` signs.
    pub fn start_with_ca(scenario: &str, on_battery_for: &str, ca: Ca) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let ServerFiles {
            cert,
            key,
            ca: ca_file,
        } = ca.write_server_files(directory.path());
        let port = free_port();
        let config: ServerConfig = format!(
            r#"
            [ups.rack]
            name = "Rack UPS"
            driver = "sim"
            scenario = "{manifest}/tests/scenarios/{scenario}.toml"

            [shutdown]
            on_battery_for = "{on_battery_for}"
            client_grace = "1h"
            outlet_off_after = "60s"
            order = ["apps", "databases"]

            [shutdown.groups.apps]
            clients = ["client.test"]

            [shutdown.groups.databases]
            clients = ["database.test"]

            [grpc]
            listen = "127.0.0.1:{port}"
            cert = "{cert}"
            key = "{key}"
            ca = "{ca}"

            [grpc.clients]
            "client.test" = ["read", "shutdown"]
            "database.test" = ["read", "shutdown"]
            "reader.test" = ["read"]
            "admin.test" = ["read", "command"]
            "#,
            manifest = env!("CARGO_MANIFEST_DIR"),
            cert = cert.display(),
            key = key.display(),
            ca = ca_file.display(),
        )
        .parse()
        .unwrap();
        let options = Options {
            poll_interval: Duration::from_millis(5),
            stop_after_power_off: true,
            socket: None,
        };
        let host = RecordingHost::default();
        let runtime = Runtime::new().unwrap();
        let task = runtime.spawn(server::run(config, options, host.clone()));

        Self {
            url: format!("https://localhost:{port}").parse().unwrap(),
            port,
            ca,
            host,
            task,
            directory,
            runtime: Some(runtime),
        }
    }

    /// Connects with a certificate that has `dns_name` as its DNS name.
    pub async fn connect(&self, dns_name: &str) -> UpsClient<Channel> {
        let tls = self.ca.client(dns_name);
        for _ in 0..500 {
            if let Ok(client) = connect_network(&self.url, tls.clone()).await {
                return client;
            }
            assert!(!self.task.is_finished(), "the server stopped at startup");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the server didn't accept the connection");
    }

    /// Waits until the server accepts connections. A client that connects earlier fails its first
    /// attempt and waits a second before it tries again.
    pub async fn wait_until_listening(&self) {
        self.connect("reader.test").await;
    }

    /// Stops the server and closes its connections, as if its host lost power.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // A test drops the server in async code, where dropping a runtime directly panics.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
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

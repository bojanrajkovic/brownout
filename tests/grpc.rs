//! Calls a running server through its local socket.

use std::path::PathBuf;
use std::time::Duration;

use brownout::config::ServerConfig;
use brownout::grpc::client::connect_local;
use brownout::grpc::proto::run_command_request::Command;
use brownout::grpc::proto::ups_client::UpsClient;
use brownout::grpc::proto::watch_event::Event;
use brownout::grpc::proto::{PolicyState, RunCommandRequest, WatchRequest};
use brownout::server::{self, Options};
use brownout::shutdown::DryRunHost;
use tempfile::TempDir;
use tonic::transport::Channel;
use tonic::{Code, Streaming};

/// A server that reads the on-mains scenario, and the directory that contains its socket.
struct Server {
    socket: PathBuf,
    _directory: TempDir,
}

impl Server {
    fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("brownout.sock");
        let config: ServerConfig = format!(
            r#"
            [ups.rack]
            name = "Rack UPS"
            driver = "sim"
            scenario = "{}/tests/scenarios/on-mains.toml"

            [shutdown]
            on_battery_for = "2m"
            client_grace = "90s"
            outlet_off_after = "60s"
            "#,
            env!("CARGO_MANIFEST_DIR")
        )
        .parse()
        .unwrap();
        let options = Options {
            poll_interval: Duration::from_millis(5),
            stop_after_power_off: true,
            socket: Some(socket.clone()),
        };
        tokio::spawn(server::run(config, options, DryRunHost));

        Self {
            socket,
            _directory: directory,
        }
    }

    /// Waits for the server to create the socket, then connects to it.
    async fn connect(&self) -> UpsClient<Channel> {
        for _ in 0..500 {
            if let Ok(client) = connect_local(self.socket.clone()).await {
                return client;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the server didn't create its socket");
    }
}

/// Reads events until `wanted` returns a value, and returns that value. Panics if that takes more
/// than five seconds.
async fn next_matching<T>(
    stream: &mut Streaming<brownout::grpc::proto::WatchEvent>,
    mut wanted: impl FnMut(Event) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = stream.message().await.unwrap().expect("the stream ended");
            if let Some(value) = wanted(event.event.unwrap()) {
                return value;
            }
        }
    })
    .await
    .expect("the event didn't arrive")
}

#[tokio::test]
async fn watch_streams_snapshots_and_the_policy_state() {
    let server = Server::start();
    let mut client = server.connect().await;

    let mut stream = client
        .watch(WatchRequest::default())
        .await
        .unwrap()
        .into_inner();
    let state = next_matching(&mut stream, |event| match event {
        Event::Policy(policy) => Some(policy.state),
        _ => None,
    })
    .await;
    let model = next_matching(&mut stream, |event| match event {
        Event::Snapshot(snapshot) => Some(snapshot.identity.unwrap().model),
        _ => None,
    })
    .await;

    assert_eq!(state, i32::from(PolicyState::Online));
    assert_eq!(model, "Simulated UPS");
}

#[tokio::test]
async fn a_caller_on_the_local_socket_cannot_ask_for_shutdown_orders() {
    let server = Server::start();
    let mut client = server.connect().await;

    let status = client
        .watch(WatchRequest {
            receive_shutdown_orders: true,
        })
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::PermissionDenied);
    assert_eq!(
        status.message(),
        "the caller needs the `shutdown` permission"
    );
}

#[tokio::test]
async fn run_command_sends_the_command_to_the_ups() {
    let server = Server::start();
    let mut client = server.connect().await;
    let mut stream = client
        .watch(WatchRequest::default())
        .await
        .unwrap()
        .into_inner();
    next_matching(&mut stream, |event| {
        matches!(event, Event::Snapshot(_)).then_some(())
    })
    .await;

    client
        .run_command(RunCommandRequest {
            command: Some(Command::Beeper(false)),
        })
        .await
        .unwrap();

    next_matching(&mut stream, |event| match event {
        Event::Snapshot(snapshot) => {
            (snapshot.state.unwrap().beeper_enabled == Some(false)).then_some(())
        }
        _ => None,
    })
    .await;
}

#[tokio::test]
async fn run_command_rejects_a_request_without_a_command() {
    let server = Server::start();
    let mut client = server.connect().await;

    let status = client
        .run_command(RunCommandRequest { command: None })
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::InvalidArgument);
}

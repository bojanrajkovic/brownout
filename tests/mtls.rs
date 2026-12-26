//! Calls a running server over mTLS.

#[path = "common/host.rs"]
mod host;
#[path = "common/mtls_server.rs"]
mod mtls_server;
#[path = "common/tls.rs"]
mod tls;

use std::time::Duration;

use brownout::grpc::client::connect_network;
use brownout::grpc::proto::run_command_request::Command;
use brownout::grpc::proto::watch_event::Event;
use brownout::grpc::proto::{RunCommandRequest, WatchEvent, WatchRequest};
use host::Step;
use mtls_server::Server;
use tls::Ca;
use tonic::{Code, Streaming};

/// Connects as `dns_name` and asks for shutdown orders.
async fn ask_for_orders(server: &Server, dns_name: &str) -> Streaming<WatchEvent> {
    let mut client = server.connect(dns_name).await;

    client
        .watch(WatchRequest {
            receive_shutdown_orders: true,
        })
        .await
        .unwrap()
        .into_inner()
}

/// Reads `stream`, and returns whether a shutdown order arrives within `limit`.
async fn receives_order(stream: &mut Streaming<WatchEvent>, limit: Duration) -> bool {
    tokio::time::timeout(limit, async {
        loop {
            let event = stream.message().await.unwrap().expect("the stream ended");
            if matches!(event.event, Some(Event::Shutdown(_))) {
                break;
            }
        }
    })
    .await
    .is_ok()
}

#[tokio::test]
async fn the_server_orders_a_group_only_after_the_group_before_it_disconnects() {
    let server = Server::start("long-outage", "1s");
    let mut database = ask_for_orders(&server, "database.test").await;
    let mut app = ask_for_orders(&server, "client.test").await;

    assert!(receives_order(&mut app, Duration::from_secs(5)).await);
    assert!(!receives_order(&mut database, Duration::from_millis(500)).await);
    drop(app);
    assert!(receives_order(&mut database, Duration::from_secs(5)).await);

    let steps = server.host.steps.lock().unwrap();
    let groups: Vec<_> = steps
        .iter()
        .map(|step| match step {
            Step::WroteFlag(flag) => flag.group.as_deref(),
            Step::PoweredOff => panic!("the server powered off before the last group"),
        })
        .collect();
    assert_eq!(groups, [Some("apps"), Some("databases")]);
}

#[tokio::test]
async fn the_server_powers_off_when_its_only_client_disconnects_after_a_shutdown_order() {
    let mut server = Server::start("long-outage", "1s");
    let mut stream = ask_for_orders(&server, "client.test").await;

    assert!(receives_order(&mut stream, Duration::from_secs(5)).await);
    drop(stream);

    // `client_grace` is an hour, so the server stops this soon only because the client
    // disconnected.
    tokio::time::timeout(Duration::from_secs(5), &mut server.task)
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
    let server = Server::start("on-mains", "1s");
    let mut client = server.connect("stranger.test").await;

    let status = client.watch(WatchRequest::default()).await.unwrap_err();

    assert_eq!(status.code(), Code::PermissionDenied);
}

#[tokio::test]
async fn a_certificate_has_only_the_permissions_that_the_config_lists_for_it() {
    let server = Server::start("on-mains", "1s");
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
    let server = Server::start("on-mains", "1s");
    // Wait until the server accepts connections.
    server.connect("reader.test").await;
    let mut tls = Ca::new().client("client.test");
    tls.ca = server.ca.client("unused.test").ca;

    // The handshake can fail in `connect` or in the first call, so the test accepts either.
    let refused = match connect_network(&server.url, tls).await {
        Ok(mut client) => client.watch(WatchRequest::default()).await.is_err(),
        Err(_) => true,
    };

    assert!(refused);
}

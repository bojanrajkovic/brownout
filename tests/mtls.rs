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
use brownout::grpc::proto::{RunCommandRequest, WatchRequest};
use host::Step;
use mtls_server::Server;
use tls::Ca;
use tonic::Code;

#[tokio::test]
async fn the_server_powers_off_when_its_only_client_disconnects_after_a_shutdown_order() {
    let mut server = Server::start("long-outage", "1s");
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

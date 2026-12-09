//! Checks that the server reloads its gRPC TLS files on SIGHUP.
//!
//! The test sends SIGHUP to its own process, so it has its own test binary.

#[path = "common/host.rs"]
mod host;
#[path = "common/mtls_server.rs"]
mod mtls_server;
#[path = "common/tls.rs"]
mod tls;

use std::process::Command;
use std::time::Duration;

use brownout::grpc::client::connect_network;
use mtls_server::Server;
use tls::Ca;

#[tokio::test]
async fn the_server_uses_replaced_tls_files_after_sighup() {
    let server = Server::start("long-outage", "1h");
    server.wait_until_listening().await;
    // The client trusts only the new CA, and the new CA signed its certificate. It can connect once
    // the server has loaded both the new certificate and the new CA.
    let replacement = Ca::new();
    let tls = replacement.client("reader.test");
    assert!(connect_network(&server.url, tls.clone()).await.is_err());

    replacement.write_server_files(server.directory.path());
    let pid = std::process::id().to_string();
    assert!(
        Command::new("kill")
            .args(["-HUP", &pid])
            .status()
            .unwrap()
            .success()
    );

    for _ in 0..500 {
        if connect_network(&server.url, tls.clone()).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the server didn't use the replaced TLS files");
}

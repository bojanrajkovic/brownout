//! Checks that both ends of the mTLS connection use hybrid post-quantum key exchange, and that
//! they accept ML-DSA certificates.

#[path = "common/host.rs"]
mod host;
#[path = "common/mtls_server.rs"]
mod mtls_server;
#[path = "common/tls.rs"]
mod tls;

use std::sync::Arc;
use std::time::Duration;

use brownout::grpc::client::{ServerUrl, connect_network};
use brownout::grpc::proto::WatchRequest;
use mtls_server::Server;
use rcgen::PKCS_ML_DSA_65;
use rustls::crypto::CryptoProvider;
use rustls::crypto::aws_lc_rs::{
    self,
    kx_group::{X25519, X25519MLKEM768},
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::Acceptor;
use rustls::{ClientConfig, NamedGroup, RootCertStore, ServerConfig};
use tls::{Ca, Signed};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};

/// Returns a crypto provider that prefers X25519 to `X25519MLKEM768`.
fn prefers_x25519() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        kx_groups: vec![X25519, X25519MLKEM768],
        ..aws_lc_rs::default_provider()
    })
}

/// Returns a crypto provider whose only key exchange group is `X25519MLKEM768`.
fn hybrid_only() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        kx_groups: vec![X25519MLKEM768],
        ..aws_lc_rs::default_provider()
    })
}

fn certificate(pem: &str) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()
}

fn key(pem: &str) -> PrivateKeyDer<'static> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).unwrap()
}

#[tokio::test]
async fn the_server_accepts_a_client_that_offers_only_the_hybrid_group() {
    let server = Server::start("long-outage", "1h");
    server.wait_until_listening().await;
    let Signed {
        cert,
        key: client_key,
    } = server.ca.sign("reader.test");
    let mut roots = RootCertStore::empty();
    roots.add(certificate(server.ca.pem())).unwrap();
    let config = ClientConfig::builder_with_provider(hybrid_only())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(vec![certificate(&cert)], key(&client_key))
        .unwrap();

    let tcp = TcpStream::connect(("127.0.0.1", server.port))
        .await
        .unwrap();
    let stream = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .expect("the server rejected the hybrid group");

    let (_, connection) = stream.get_ref();
    let group = connection.negotiated_key_exchange_group().unwrap();
    assert_eq!(group.name(), NamedGroup::X25519MLKEM768);
}

#[tokio::test]
async fn the_client_offers_the_hybrid_group_first_to_a_server_that_prefers_x25519() {
    let ca = Ca::new();
    let Signed {
        cert,
        key: server_key,
    } = ca.sign("localhost");
    let config = ServerConfig::builder_with_provider(prefers_x25519())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate(&cert)], key(&server_key))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url: ServerUrl = format!("https://localhost:{port}").parse().unwrap();

    // This listener completes the TLS handshake but doesn't serve gRPC, so the client's call fails
    // after the handshake. The test reads the ClientHello and the negotiated group from the
    // listener's end of the connection.
    let tls = ca.client("reader.test");
    let client = tokio::spawn(async move { connect_network(&url, tls).await });
    let stream = tokio::time::timeout(Duration::from_secs(5), async {
        let (tcp, _) = listener.accept().await.unwrap();
        let start = LazyConfigAcceptor::new(Acceptor::default(), tcp)
            .await
            .unwrap();
        let offered = start.client_hello().named_groups().unwrap().to_vec();
        assert_eq!(offered.first(), Some(&NamedGroup::X25519MLKEM768));
        start.into_stream(Arc::new(config)).await.unwrap()
    })
    .await
    .expect("the handshake timed out");

    let (_, connection) = stream.get_ref();
    let group = connection.negotiated_key_exchange_group().unwrap();
    assert_eq!(group.name(), NamedGroup::X25519MLKEM768);
    client.abort();
}

#[tokio::test]
async fn the_server_and_the_client_accept_ml_dsa_certificates() {
    // The CA and both certificates use ML-DSA-65 keys, so the handshake succeeds only if both ends
    // sign and verify with ML-DSA.
    let server = Server::start_with_ca("long-outage", "1h", Ca::with_algorithm(&PKCS_ML_DSA_65));
    let mut client = server.connect("reader.test").await;

    let result = client
        .watch(WatchRequest {
            receive_shutdown_orders: false,
        })
        .await;

    assert!(result.is_ok(), "the call failed: {result:?}");
}

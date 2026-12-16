//! Serves the gRPC API on the local Unix socket and, over mTLS, on the network.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{VerifierBuilderError, WebPkiClientVerifier};
use rustls::{RootCertStore, ServerConfig};
use thiserror::Error;
use tokio::net::UnixListener;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tracing::{debug, warn};

use super::proto::ups_server::UpsServer;
use super::service::UpsService;
use crate::config::Grpc;

/// How often each side sends an HTTP/2 keepalive ping.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// How long each side waits for a ping's reply before it drops the connection.
pub const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a client has to finish its TLS handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The socket's file mode. The owner and the group can connect.
const SOCKET_MODE: u32 = 0o660;

/// Creates the local socket at `path`, and replaces a socket that an earlier process left there.
///
/// The socket's group is the process's group. The packaged service runs as the `brownout` user
/// and group, so members of that group can connect.
///
/// # Errors
///
/// Returns `AddrInUse` if another server is listening on the socket. Otherwise, returns the I/O
/// error if the socket can't be created or its mode can't be set.
pub fn bind_local(path: &Path) -> io::Result<UnixListener> {
    if StdUnixStream::connect(path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another brownout server is listening on the socket",
        ));
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(SOCKET_MODE))?;

    Ok(listener)
}

/// Serves `service` to callers on the local socket until the transport fails.
///
/// # Errors
///
/// Returns the transport's error.
pub async fn serve_local(
    listener: UnixListener,
    service: UpsService,
) -> Result<(), tonic::transport::Error> {
    Server::builder()
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
        .add_service(UpsServer::new(service))
        .serve_with_incoming(UnixListenerStream::new(listener))
        .await
}

/// The reason the network listener couldn't start, or couldn't reload its TLS files.
#[derive(Debug, Error)]
pub enum ListenError {
    #[error("can't read the TLS file {}", path.display())]
    ReadTlsFile { path: PathBuf, source: io::Error },
    #[error("the TLS file {} has no valid PEM {kind}", path.display())]
    InvalidPem { path: PathBuf, kind: &'static str },
    #[error("can't use the CA file to verify client certificates")]
    ClientCa(#[source] VerifierBuilderError),
    #[error("can't use the certificate with the private key")]
    Identity(#[source] rustls::Error),
    #[error("can't listen on {address}")]
    Bind {
        address: SocketAddr,
        source: io::Error,
    },
}

/// The paths of the server's certificate, its key, and the CA that signs client certificates.
#[derive(Debug, Clone)]
struct TlsFiles {
    cert: PathBuf,
    key: PathBuf,
    ca: PathBuf,
}

impl TlsFiles {
    /// Reads the files and builds the TLS settings for new connections.
    fn load(&self) -> Result<Arc<ServerConfig>, ListenError> {
        let read = |path: &PathBuf| {
            fs::read(path).map_err(|source| ListenError::ReadTlsFile {
                path: path.clone(),
                source,
            })
        };
        let certificates = |path: &PathBuf| {
            let invalid = || ListenError::InvalidPem {
                path: path.clone(),
                kind: "certificate",
            };
            let certificates = CertificateDer::pem_slice_iter(&read(path)?)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| invalid())?;
            if certificates.is_empty() {
                return Err(invalid());
            }

            Ok(certificates)
        };

        let mut roots = RootCertStore::empty();
        for certificate in certificates(&self.ca)? {
            roots
                .add(certificate)
                .map_err(|_| ListenError::InvalidPem {
                    path: self.ca.clone(),
                    kind: "certificate",
                })?;
        }
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
                .build()
                .map_err(ListenError::ClientCa)?;
        let key = PrivateKeyDer::from_pem_slice(&read(&self.key)?).map_err(|_| {
            ListenError::InvalidPem {
                path: self.key.clone(),
                kind: "private key",
            }
        })?;
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports the default TLS versions")
            .with_client_cert_verifier(verifier)
            .with_single_cert(certificates(&self.cert)?, key)
            .map_err(ListenError::Identity)?;
        config.alpn_protocols = vec![b"h2".to_vec()];

        Ok(Arc::new(config))
    }
}

/// A network listener that has bound its address and loaded its TLS files. [`serve_network`]
/// starts serving on it.
pub struct NetworkListener {
    incoming: TcpIncoming,
    tls: watch::Receiver<Arc<ServerConfig>>,
}

/// Replaces the TLS settings that a [`NetworkListener`] uses for new connections.
pub struct TlsReloader {
    files: TlsFiles,
    tls: watch::Sender<Arc<ServerConfig>>,
}

impl TlsReloader {
    /// Reads the TLS files again. Connections that start after this call use the new files, and
    /// open connections continue with the files they started with.
    ///
    /// # Errors
    ///
    /// Returns [`ListenError`] if a file can't be read or is invalid. The listener then continues
    /// to use the TLS settings from the last successful read.
    pub fn reload(&self) -> Result<(), ListenError> {
        self.tls.send_replace(self.files.load()?);

        Ok(())
    }
}

/// Binds the address in `config` and reads the server's certificate, its key, and the CA that
/// signs client certificates.
///
/// # Errors
///
/// Returns [`ListenError`] if a TLS file can't be read or is invalid, or if the address can't be
/// bound.
pub fn bind_network(config: &Grpc) -> Result<(NetworkListener, TlsReloader), ListenError> {
    let files = TlsFiles {
        cert: config.cert.clone(),
        key: config.key.clone(),
        ca: config.ca.clone(),
    };
    let (sender, receiver) = watch::channel(files.load()?);
    // Each event is a small write, so the listener sets `TCP_NODELAY` to send it immediately.
    let incoming = TcpIncoming::bind(config.listen)
        .map_err(|source| ListenError::Bind {
            address: config.listen,
            source,
        })?
        .with_nodelay(Some(true));

    Ok((
        NetworkListener {
            incoming,
            tls: receiver,
        },
        TlsReloader { files, tls: sender },
    ))
}

/// Serves `service` to callers that present a certificate signed by the CA, until the transport
/// fails.
///
/// Each connection's TLS handshake runs in its own task, so a slow client doesn't delay the
/// others. The handshake uses the TLS settings that are current when the connection arrives.
///
/// # Errors
///
/// Returns the transport's error.
pub async fn serve_network(
    listener: NetworkListener,
    service: UpsService,
) -> Result<(), tonic::transport::Error> {
    let NetworkListener { mut incoming, tls } = listener;
    let (secured, connections) = mpsc::channel(1);
    tokio::spawn(async move {
        while let Some(connection) = incoming.next().await {
            // The server below closes the receiver when it stops. This task then stops accepting
            // connections.
            if secured.is_closed() {
                return;
            }
            let tcp = match connection {
                Ok(tcp) => tcp,
                Err(error) => {
                    warn!(%error, "can't accept a connection");
                    continue;
                }
            };
            let acceptor = TlsAcceptor::from(tls.borrow().clone());
            let secured = secured.clone();
            tokio::spawn(async move {
                match timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                    Ok(Ok(stream)) => {
                        // Sending fails only after the server stops.
                        let _ = secured.send(Ok::<_, io::Error>(stream)).await;
                    }
                    Ok(Err(error)) => debug!(%error, "a client's TLS handshake failed"),
                    Err(_) => debug!("a client's TLS handshake timed out"),
                }
            });
        }
    });

    Server::builder()
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
        .add_service(UpsServer::new(service))
        .serve_with_incoming(ReceiverStream::new(connections))
        .await
}

#[cfg(test)]
mod tests {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

    use super::*;
    use crate::grpc::permissions::PermissionMap;

    #[tokio::test]
    async fn binding_replaces_a_socket_that_nothing_listens_on() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("brownout.sock");
        drop(bind_local(&path).unwrap());

        let listener = bind_local(&path);

        assert!(listener.is_ok());
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, SOCKET_MODE);
    }

    #[tokio::test]
    async fn binding_fails_while_another_server_listens_on_the_socket() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("brownout.sock");
        let _running = bind_local(&path).unwrap();

        let error = bind_local(&path).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
    }

    #[tokio::test]
    async fn binding_the_network_listener_fails_when_a_tls_file_is_not_pem() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("not-pem");
        fs::write(&file, "not PEM").unwrap();
        let config = Grpc {
            listen: "127.0.0.1:0".parse().unwrap(),
            cert: file.clone(),
            key: file.clone(),
            ca: file,
            clients: PermissionMap::default(),
        };

        let result = bind_network(&config);

        assert!(matches!(result, Err(ListenError::InvalidPem { .. })));
    }

    #[tokio::test]
    async fn a_failed_reload_leaves_the_earlier_tls_settings_in_use() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new([]).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        fs::write(path("ca.crt"), ca.self_signed(&ca_key).unwrap().pem()).unwrap();
        let key = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new(["localhost".to_owned()])
            .unwrap()
            .signed_by(&key, &Issuer::new(ca, ca_key))
            .unwrap();
        fs::write(path("server.crt"), certificate.pem()).unwrap();
        fs::write(path("server.key"), key.serialize_pem()).unwrap();
        let config = Grpc {
            listen: "127.0.0.1:0".parse().unwrap(),
            cert: path("server.crt"),
            key: path("server.key"),
            ca: path("ca.crt"),
            clients: PermissionMap::default(),
        };
        let (listener, reloader) = bind_network(&config).unwrap();
        let before = listener.tls.borrow().clone();

        fs::write(path("server.crt"), "not PEM").unwrap();
        let result = reloader.reload();

        assert!(matches!(result, Err(ListenError::InvalidPem { .. })));
        assert!(Arc::ptr_eq(&before, &listener.tls.borrow()));
    }
}

//! Serves the gRPC API on the local Unix socket and, over mTLS, on the network.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};

use super::proto::ups_server::UpsServer;
use super::service::UpsService;
use crate::config::Grpc;

/// How often each side sends an HTTP/2 keepalive ping.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// How long each side waits for a ping's reply before it drops the connection.
pub const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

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

/// The reason the network listener couldn't start.
#[derive(Debug, Error)]
pub enum ListenError {
    #[error("can't read the TLS file {}", path.display())]
    ReadTlsFile { path: PathBuf, source: io::Error },
    #[error("the TLS files are invalid")]
    Tls(#[source] tonic::transport::Error),
    #[error("can't listen on {address}")]
    Bind {
        address: SocketAddr,
        source: io::Error,
    },
}

/// A network listener that has bound its address and loaded its TLS files. [`serve_network`]
/// starts serving on it.
pub struct NetworkListener {
    incoming: TcpIncoming,
    server: Server,
}

/// Binds the address in `config` and reads the server's certificate, its key, and the CA that
/// signs client certificates.
///
/// # Errors
///
/// Returns [`ListenError`] if a TLS file can't be read or is invalid, or if the address can't be
/// bound.
pub fn bind_network(config: &Grpc) -> Result<NetworkListener, ListenError> {
    let read = |path: &PathBuf| {
        fs::read(path).map_err(|source| ListenError::ReadTlsFile {
            path: path.clone(),
            source,
        })
    };
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(read(&config.cert)?, read(&config.key)?))
        .client_ca_root(Certificate::from_pem(read(&config.ca)?));
    let server = Server::builder()
        .tls_config(tls)
        .map_err(ListenError::Tls)?
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT));
    // Each event is a small write, so the listener sets `TCP_NODELAY` to send it immediately.
    let incoming = TcpIncoming::bind(config.listen)
        .map_err(|source| ListenError::Bind {
            address: config.listen,
            source,
        })?
        .with_nodelay(Some(true));

    Ok(NetworkListener { incoming, server })
}

/// Serves `service` to callers that present a certificate signed by the CA, until the transport
/// fails.
///
/// # Errors
///
/// Returns the transport's error.
pub async fn serve_network(
    mut listener: NetworkListener,
    service: UpsService,
) -> Result<(), tonic::transport::Error> {
    listener
        .server
        .add_service(UpsServer::new(service))
        .serve_with_incoming(listener.incoming)
        .await
}

#[cfg(test)]
mod tests {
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

        assert!(matches!(result, Err(ListenError::Tls(_))));
    }
}

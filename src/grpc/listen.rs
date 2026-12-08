//! Serves the gRPC API on the local Unix socket.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::time::Duration;

use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;

use super::proto::ups_server::UpsServer;
use super::service::UpsService;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}

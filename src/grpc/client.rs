//! Connects to a brownout server.

use std::path::PathBuf;

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

use super::listen::{KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT};
use super::proto::ups_client::UpsClient;

/// Connects to the server on this host through its local socket at `path`.
///
/// # Errors
///
/// Returns the transport's error if the socket doesn't accept the connection.
pub async fn connect_local(path: PathBuf) -> Result<UpsClient<Channel>, tonic::transport::Error> {
    // The endpoint needs a URI, but the connector ignores it and opens the socket.
    let channel = Endpoint::from_static("http://localhost")
        .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true)
        .connect_with_connector(service_fn(move |_: Uri| {
            let path = path.clone();
            async move { UnixStream::connect(path).await.map(TokioIo::new) }
        }))
        .await?;

    Ok(UpsClient::new(channel))
}

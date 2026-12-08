//! Connects to a brownout server.

use std::path::PathBuf;

use hyper_util::rt::TokioIo;
use thiserror::Error;
use tokio::net::UnixStream;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity, Uri};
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

/// The PEM contents of the files that a client needs for mTLS.
#[derive(Debug, Clone)]
pub struct ClientTls {
    /// The client's certificate.
    pub cert: Vec<u8>,
    /// The private key of `cert`.
    pub key: Vec<u8>,
    /// The CA that signed the server's certificate.
    pub ca: Vec<u8>,
}

/// The reason a client couldn't connect over mTLS.
#[derive(Debug, Error)]
pub enum ConnectError {
    #[error("the server URL `{0}` must start with `https://`")]
    NotHttps(String),
    #[error("can't connect to the server")]
    Transport(#[from] tonic::transport::Error),
}

/// Connects to the server at `url` over mTLS. The URL has the form `https://host:port`, and the
/// server's certificate must have `host` as a DNS name.
///
/// # Errors
///
/// Returns [`ConnectError`] if the URL or the TLS files are invalid, or if the server doesn't
/// accept the connection.
pub async fn connect_network(
    url: String,
    tls: ClientTls,
) -> Result<UpsClient<Channel>, ConnectError> {
    // The transport uses TLS only for an `https` URL, and sends plaintext for any other scheme.
    if !url.starts_with("https://") {
        return Err(ConnectError::NotHttps(url));
    }

    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(tls.ca))
        .identity(Identity::from_pem(tls.cert, tls.key));
    let channel = Endpoint::from_shared(url)?
        .tls_config(tls)?
        .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true)
        .connect()
        .await?;

    Ok(UpsClient::new(channel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connecting_over_the_network_rejects_a_url_that_is_not_https() {
        let tls = ClientTls {
            cert: Vec::new(),
            key: Vec::new(),
            ca: Vec::new(),
        };

        let result = connect_network("http://localhost:7000".to_owned(), tls).await;

        assert!(matches!(result, Err(ConnectError::NotHttps(_))));
    }
}

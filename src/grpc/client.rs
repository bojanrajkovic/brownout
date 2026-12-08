//! Connects to a brownout server.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use std::{fmt, fs, io};

use hyper_util::rt::TokioIo;
use serde::Deserialize;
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

/// How long a client waits for the server to accept a connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The URL of a server's network listener, such as `https://ups.example.internal:7000`.
///
/// The scheme is always `https`, because the transport sends plaintext for any other scheme.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ServerUrl(String);

/// The error for a string that isn't a valid [`ServerUrl`].
#[derive(Debug, Error, PartialEq, Eq)]
#[error("`{0}` isn't a valid server URL: a URL has the form `https://host:port`")]
pub struct InvalidServerUrl(String);

impl ServerUrl {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ServerUrl {
    type Error = InvalidServerUrl;

    fn try_from(url: String) -> Result<Self, InvalidServerUrl> {
        // The URL can't have a path, because the transport would prepend it to the path of each
        // call and the server would reject the call.
        let valid = Uri::from_str(&url).is_ok_and(|uri| {
            uri.scheme_str() == Some("https")
                && uri.host().is_some()
                && uri.path() == "/"
                && uri.query().is_none()
        });
        if valid {
            Ok(Self(url))
        } else {
            Err(InvalidServerUrl(url))
        }
    }
}

impl FromStr for ServerUrl {
    type Err = InvalidServerUrl;

    fn from_str(url: &str) -> Result<Self, InvalidServerUrl> {
        url.to_owned().try_into()
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The error for a TLS file that brownout can't read.
#[derive(Debug, Error)]
#[error("can't read the TLS file {}", path.display())]
pub struct ReadTlsError {
    path: PathBuf,
    source: io::Error,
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

impl ClientTls {
    /// Reads the three PEM files.
    ///
    /// # Errors
    ///
    /// Returns [`ReadTlsError`] for the first file that it can't read.
    pub fn read(cert: &Path, key: &Path, ca: &Path) -> Result<Self, ReadTlsError> {
        let read = |path: &Path| {
            fs::read(path).map_err(|source| ReadTlsError {
                path: path.to_owned(),
                source,
            })
        };

        Ok(Self {
            cert: read(cert)?,
            key: read(key)?,
            ca: read(ca)?,
        })
    }
}

/// Builds an endpoint that connects to the server at `url` over mTLS. The server's certificate
/// must have the URL's host as a DNS name.
///
/// # Errors
///
/// Returns the transport's error if a TLS file is invalid.
pub fn network_endpoint(
    url: &ServerUrl,
    tls: ClientTls,
) -> Result<Endpoint, tonic::transport::Error> {
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(tls.ca))
        .identity(Identity::from_pem(tls.cert, tls.key));

    Ok(Endpoint::from_shared(url.0.clone())?
        .tls_config(tls)?
        .connect_timeout(CONNECT_TIMEOUT)
        .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true))
}

/// Connects to the server at `url` over mTLS.
///
/// # Errors
///
/// Returns the transport's error if a TLS file is invalid, or if the server doesn't accept the
/// connection within [`CONNECT_TIMEOUT`].
pub async fn connect_network(
    url: &ServerUrl,
    tls: ClientTls,
) -> Result<UpsClient<Channel>, tonic::transport::Error> {
    let channel = network_endpoint(url, tls)?.connect().await?;

    Ok(UpsClient::new(channel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_url_is_https_and_has_a_host_and_no_path() {
        let valid = |url: &str| ServerUrl::try_from(url.to_owned()).is_ok();

        assert!(valid("https://ups.example.internal:7000"));
        assert!(valid("https://ups.example.internal"));
        assert!(!valid("http://ups.example.internal:7000"));
        assert!(!valid("ups.example.internal:7000"));
        assert!(valid("https://ups.example.internal:7000/"));
        assert!(!valid("https://ups.example.internal:7000/brownout"));
        assert!(!valid("https://ups.example.internal:7000/?a=b"));
        assert!(!valid("https://"));
        assert!(!valid(""));
    }
}

//! Connects a CLI command to the server.

use std::io;
use std::path::PathBuf;

use anyhow::Context;
use brownout::config::{Config, ConfigError};
use brownout::grpc::client::{ClientTls, ServerUrl, connect_local, connect_network};
use brownout::grpc::proto::ups_client::UpsClient;
use thiserror::Error;
use tonic::transport::Channel;

use super::ConnectArgs;

/// Where a command connects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The local socket of the server on this host.
    Local(PathBuf),
    /// A server on another host, over mTLS.
    Network {
        server: ServerUrl,
        cert: PathBuf,
        key: PathBuf,
        ca: PathBuf,
    },
}

/// The reason that the flags and the config file don't specify a server and its TLS files.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum TargetError {
    #[error("there is no config file at {}, so pass `--server`", .0.display())]
    NoServer(PathBuf),
    #[error("`--server` also needs `{0}`")]
    Missing(&'static str),
    #[error(
        "`--cert`, `--key`, and `--ca` apply only to a connection over the network, so pass \
         `--server` too"
    )]
    TlsFlagsWithoutServer,
}

/// Chooses where a command connects. Each flag overrides the `[client]` setting of the
/// same name. `config` is `None` if the host has no config file.
///
/// # Errors
///
/// Returns [`TargetError`] if the flags and the config file together don't specify a server and
/// its TLS files.
pub fn target(
    args: ConnectArgs,
    config: Option<Config>,
    local_socket: PathBuf,
) -> Result<Target, TargetError> {
    let client = match config {
        Some(Config::Client(client)) => Some(client),
        Some(Config::Server(_)) if args.server.is_none() => {
            // The socket ignores certificates, so a command that passes one would run with the
            // socket's permissions instead of the certificate's.
            let has_tls_flag = args.cert.is_some() || args.key.is_some() || args.ca.is_some();
            return if has_tls_flag {
                Err(TargetError::TlsFlagsWithoutServer)
            } else {
                Ok(Target::Local(local_socket))
            };
        }
        Some(Config::Server(_)) | None => None,
    };
    let (server, cert, key, ca) = match client {
        Some(client) => (
            Some(client.server),
            Some(client.cert),
            Some(client.key),
            Some(client.ca),
        ),
        None => (None, None, None, None),
    };

    Ok(Target::Network {
        server: args
            .server
            .or(server)
            .ok_or(TargetError::NoServer(args.config))?,
        cert: args.cert.or(cert).ok_or(TargetError::Missing("--cert"))?,
        key: args.key.or(key).ok_or(TargetError::Missing("--key"))?,
        ca: args.ca.or(ca).ok_or(TargetError::Missing("--ca"))?,
    })
}

/// Connects to the server that the flags and the config file specify.
///
/// # Errors
///
/// Returns an error if the config file is invalid, if the flags and the config file don't specify
/// a server, or if the server doesn't accept the connection.
pub async fn connect(
    args: ConnectArgs,
    local_socket: PathBuf,
) -> anyhow::Result<UpsClient<Channel>> {
    let flags_are_complete =
        args.server.is_some() && args.cert.is_some() && args.key.is_some() && args.ca.is_some();
    let config = if flags_are_complete {
        // The flags override every setting, so the command works without a readable config file.
        None
    } else {
        match Config::load(&args.config) {
            Ok(config) => Some(config),
            Err(ConfigError::Read { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                None
            }
            Err(error) => return Err(error.into()),
        }
    };

    match target(args, config, local_socket)? {
        Target::Local(path) => connect_local(path.clone())
            .await
            .with_context(|| format!("can't connect to the server at {}", path.display())),
        Target::Network {
            server,
            cert,
            key,
            ca,
        } => {
            let tls = ClientTls::read(&cert, &key, &ca)?;
            connect_network(&server, tls)
                .await
                .with_context(|| format!("can't connect to the server at {server}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOCKET: &str = "/run/brownout/brownout.sock";

    fn args() -> ConnectArgs {
        ConnectArgs {
            config: PathBuf::from("/etc/brownout/brownout.toml"),
            server: None,
            cert: None,
            key: None,
            ca: None,
        }
    }

    fn server_config() -> Config {
        let config = r#"
            [ups.rack]
            name = "Rack UPS"
            driver = "hid"

            [shutdown]
            on_battery_for = "2m"
            client_grace = "90s"
            outlet_off_after = "60s"
        "#;

        toml::from_str(config).unwrap()
    }

    fn client_config() -> Config {
        let config = r#"
            [client]
            server = "https://ups.example.internal:7000"
            cert = "/tls/client.crt"
            key = "/tls/client.key"
            ca = "/tls/ca.crt"
        "#;

        toml::from_str(config).unwrap()
    }

    fn target_of(args: ConnectArgs, config: Option<Config>) -> Result<Target, TargetError> {
        target(args, config, PathBuf::from(SOCKET))
    }

    #[test]
    fn a_command_on_the_servers_host_connects_to_the_local_socket() {
        assert_eq!(
            target_of(args(), Some(server_config())),
            Ok(Target::Local(PathBuf::from(SOCKET)))
        );
    }

    #[test]
    fn a_command_on_a_client_connects_with_the_client_table() {
        assert_eq!(
            target_of(args(), Some(client_config())),
            Ok(Target::Network {
                server: "https://ups.example.internal:7000".parse().unwrap(),
                cert: PathBuf::from("/tls/client.crt"),
                key: PathBuf::from("/tls/client.key"),
                ca: PathBuf::from("/tls/ca.crt"),
            })
        );
    }

    #[test]
    fn a_flag_overrides_the_same_setting_in_the_client_table() {
        let args = ConnectArgs {
            server: Some("https://other.example.internal:7000".parse().unwrap()),
            cert: Some(PathBuf::from("/tmp/admin.crt")),
            ..args()
        };

        assert_eq!(
            target_of(args, Some(client_config())),
            Ok(Target::Network {
                server: "https://other.example.internal:7000".parse().unwrap(),
                cert: PathBuf::from("/tmp/admin.crt"),
                key: PathBuf::from("/tls/client.key"),
                ca: PathBuf::from("/tls/ca.crt"),
            })
        );
    }

    #[test]
    fn a_tls_flag_on_the_servers_host_needs_the_server_flag() {
        let args = ConnectArgs {
            cert: Some(PathBuf::from("/tmp/reader.crt")),
            ..args()
        };

        assert_eq!(
            target_of(args, Some(server_config())),
            Err(TargetError::TlsFlagsWithoutServer)
        );
    }

    #[test]
    fn a_host_without_a_config_file_needs_the_server_flag() {
        assert_eq!(
            target_of(args(), None),
            Err(TargetError::NoServer(PathBuf::from(
                "/etc/brownout/brownout.toml"
            )))
        );
    }

    #[test]
    fn the_server_flag_without_a_client_table_needs_the_tls_flags() {
        let args = ConnectArgs {
            server: Some("https://ups.example.internal:7000".parse().unwrap()),
            cert: Some(PathBuf::from("/tmp/admin.crt")),
            ..args()
        };

        assert_eq!(
            target_of(args, Some(server_config())),
            Err(TargetError::Missing("--key"))
        );
    }
}

//! Parses and validates the TOML config file.
//!
//! Each public type deserializes through a private type that has the same keys as its TOML table.
//! The conversion from the private type to the public type validates what deserializing can't
//! check, such as a `[shutdown]` table that has neither trigger.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use std::{fs, io};

use serde::Deserialize;
use thiserror::Error;

use crate::driver::hid::quirk::Quirk;
use crate::grpc::client::ServerUrl;
use crate::grpc::permissions::{PermissionMap, Permissions, normalize};
use crate::mqtt::BrokerUrl;
use crate::policy::{Group, ShutdownPolicy, Triggers};

/// Why brownout couldn't load its config file.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("can't read {}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("{} is invalid", path.display())]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
}

/// A host's config. The tables in the file select the mode.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawConfig")]
pub enum Config {
    /// The file has a `[ups.<key>]` table.
    Server(Box<ServerConfig>),
    /// The file has a `[client]` table.
    Client(ClientConfig),
}

impl Config {
    /// Reads and validates the config file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if brownout can't read the file, or if the file is invalid.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;

        toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source: Box::new(source),
        })
    }
}

/// The config of a host in server mode.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawConfig")]
pub struct ServerConfig {
    pub ups_key: UpsKey,
    pub ups: Ups,
    pub shutdown: Shutdown,
    /// The network listener for clients. Without it, the server listens only on the local socket.
    pub grpc: Option<Grpc>,
    /// The MQTT broker. The server publishes over MQTT only when the file has an `[mqtt]` table.
    pub mqtt: Option<Mqtt>,
    /// The `[[quirk]]` entries, which brownout adds to its built-in quirks.
    pub quirks: Vec<Quirk>,
}

impl FromStr for ServerConfig {
    type Err = toml::de::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        toml::from_str(text)
    }
}

/// Why brownout rejects a config file whose TOML syntax is valid.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Invalid {
    #[error(
        "the file needs a `[ups.<key>]` table for server mode or a `[client]` table for client mode"
    )]
    NoMode,
    #[error(
        "the file has a `[ups.<key>]` table and a `[client]` table, but a host runs in only one mode"
    )]
    BothModes,
    #[error("the `[{0}]` table applies only to server mode")]
    ServerTable(&'static str),
    #[error("`[[quirk]]` entries apply only to server mode")]
    ServerQuirk,
    #[error("expected a server's config, but the file has a `[client]` table")]
    NotServer,
    #[error("the file needs a `[shutdown]` table")]
    NoShutdown,
    #[error("brownout reads one UPS, but the file has {0} `[ups.<key>]` tables")]
    ManyUpses(usize),
    #[error(
        "`{0}` isn't a valid UPS key: a key is one or more lowercase letters, digits, `-`, or `_`"
    )]
    UpsKey(String),
    #[error("a UPS's `name` must not be blank")]
    EmptyUpsName,
    #[error("`driver = \"sim\"` needs a `scenario` key")]
    SimWithoutScenario,
    #[error("the `scenario` key applies only to `driver = \"sim\"`")]
    ScenarioWithoutSim,
    #[error("`[shutdown]` needs `on_battery_for`, `runtime_below`, or both")]
    NoTrigger,
    #[error("`{0}` must be longer than zero")]
    Zero(&'static str),
    #[error("`order` in `[shutdown]` lists the group `{0}` more than once")]
    RepeatedGroup(String),
    #[error(
        "`order` in `[shutdown]` lists `{0}`, but the file has no `[shutdown.groups.{0}]` table"
    )]
    UnknownGroup(String),
    #[error("`order` in `[shutdown]` doesn't list the group `{0}`")]
    UnorderedGroup(String),
    #[error("the client `{0}` is in more than one shutdown group")]
    ClientInTwoGroups(String),
    #[error(
        "the client `{0}` is in a shutdown group, but `[grpc.clients]` doesn't grant it both the `read` and `shutdown` permissions"
    )]
    GroupedClientWithoutPermission(String),
    #[error("`[mqtt]` has `password_file` but no `username`")]
    PasswordWithoutUsername,
    #[error("`{0}` in `[mqtt]` applies only to an `mqtts://` URL")]
    TlsFileWithoutTls(&'static str),
    #[error("`[mqtt]` needs both `cert` and `key`, or neither")]
    HalfClientCertificate,
    #[error("`{0}` in `[mqtt]` must be a topic without `#`, `+`, or a `/` at either end")]
    TopicPrefix(&'static str),
    #[error("`discovery_prefix` in `[mqtt]` must be unset when `discovery` is `false`")]
    DiscoveryPrefixWithoutDiscovery,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    ups: BTreeMap<UpsKey, Ups>,
    shutdown: Option<Shutdown>,
    grpc: Option<Grpc>,
    mqtt: Option<Mqtt>,
    #[serde(default)]
    quirk: Vec<Quirk>,
    client: Option<ClientConfig>,
}

impl TryFrom<RawConfig> for Config {
    type Error = Invalid;

    fn try_from(raw: RawConfig) -> Result<Self, Invalid> {
        let Some(client) = raw.client else {
            return server(raw).map(|config| Self::Server(Box::new(config)));
        };

        if !raw.ups.is_empty() {
            Err(Invalid::BothModes)
        } else if raw.shutdown.is_some() {
            Err(Invalid::ServerTable("shutdown"))
        } else if raw.grpc.is_some() {
            Err(Invalid::ServerTable("grpc"))
        } else if raw.mqtt.is_some() {
            Err(Invalid::ServerTable("mqtt"))
        } else if !raw.quirk.is_empty() {
            Err(Invalid::ServerQuirk)
        } else {
            Ok(Self::Client(client))
        }
    }
}

impl TryFrom<RawConfig> for ServerConfig {
    type Error = Invalid;

    fn try_from(raw: RawConfig) -> Result<Self, Invalid> {
        match Config::try_from(raw)? {
            Config::Server(config) => Ok(*config),
            Config::Client(_) => Err(Invalid::NotServer),
        }
    }
}

/// Builds a server's config from a file that has no `[client]` table.
fn server(raw: RawConfig) -> Result<ServerConfig, Invalid> {
    let count = raw.ups.len();
    let mut upses = raw.ups.into_iter();
    match (upses.next(), count) {
        (Some((ups_key, ups)), 1) => {
            let shutdown = raw.shutdown.ok_or(Invalid::NoShutdown)?;
            shutdown
                .order
                .check_permissions(raw.grpc.as_ref().map(|grpc| &grpc.clients))?;

            Ok(ServerConfig {
                ups_key,
                ups,
                shutdown,
                grpc: raw.grpc,
                mqtt: raw.mqtt,
                quirks: raw.quirk,
            })
        }
        (None, _) => Err(Invalid::NoMode),
        (Some(_), count) => Err(Invalid::ManyUpses(count)),
    }
}

/// The `[client]` table, which is the whole config of a host in client mode.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawClient")]
pub struct ClientConfig {
    pub server: ServerUrl,
    /// The client's certificate, as a PEM file.
    pub cert: PathBuf,
    /// The private key of `cert`, as a PEM file.
    pub key: PathBuf,
    /// The CA that signed the server's certificate, as a PEM file.
    pub ca: PathBuf,
    /// How long the client tries to reconnect before it powers off on its own.
    pub server_lost_grace: Duration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClient {
    server: ServerUrl,
    cert: PathBuf,
    key: PathBuf,
    ca: PathBuf,
    #[serde(default = "default_server_lost_grace", with = "humantime_serde")]
    server_lost_grace: Duration,
}

fn default_server_lost_grace() -> Duration {
    Duration::from_secs(60)
}

impl TryFrom<RawClient> for ClientConfig {
    type Error = Invalid;

    fn try_from(raw: RawClient) -> Result<Self, Invalid> {
        // With a grace period of zero, the client would power off each time the server restarts
        // during an outage.
        if raw.server_lost_grace.is_zero() {
            return Err(Invalid::Zero("server_lost_grace"));
        }

        Ok(Self {
            server: raw.server,
            cert: raw.cert,
            key: raw.key,
            ca: raw.ca,
            server_lost_grace: raw.server_lost_grace,
        })
    }
}

/// The `<key>` of a `[ups.<key>]` table. It identifies the UPS in MQTT topics and Home Assistant
/// unique IDs, so it's limited to characters that are safe in both.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct UpsKey(String);

impl UpsKey {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for UpsKey {
    type Error = Invalid;

    fn try_from(key: String) -> Result<Self, Invalid> {
        let valid = !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if valid {
            Ok(Self(key))
        } else {
            Err(Invalid::UpsKey(key))
        }
    }
}

impl fmt::Display for UpsKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One `[ups.<key>]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawUps")]
pub struct Ups {
    /// The name that people see, for example in Home Assistant.
    pub name: String,
    pub driver: DriverConfig,
}

/// Which driver reads a UPS, and that driver's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverConfig {
    Hid,
    Sim { scenario: PathBuf },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DriverName {
    Hid,
    Sim,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUps {
    name: String,
    driver: DriverName,
    scenario: Option<PathBuf>,
}

impl TryFrom<RawUps> for Ups {
    type Error = Invalid;

    fn try_from(raw: RawUps) -> Result<Self, Invalid> {
        if raw.name.trim().is_empty() {
            return Err(Invalid::EmptyUpsName);
        }
        let driver = match (raw.driver, raw.scenario) {
            (DriverName::Hid, None) => DriverConfig::Hid,
            (DriverName::Sim, Some(scenario)) => DriverConfig::Sim { scenario },
            (DriverName::Hid, Some(_)) => return Err(Invalid::ScenarioWithoutSim),
            (DriverName::Sim, None) => return Err(Invalid::SimWithoutScenario),
        };

        Ok(Self {
            name: raw.name,
            driver,
        })
    }
}

/// The `[grpc]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grpc {
    pub listen: SocketAddr,
    /// The server's certificate, as a PEM file.
    pub cert: PathBuf,
    /// The private key of `cert`, as a PEM file.
    pub key: PathBuf,
    /// The CA that signs client certificates, as a PEM file.
    pub ca: PathBuf,
    /// The `[grpc.clients]` table.
    #[serde(default)]
    pub clients: PermissionMap,
}

/// The `[mqtt]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawMqtt")]
pub struct Mqtt {
    pub url: BrokerUrl,
    /// The CA that signed the broker's certificate, as a PEM file. Without it, brownout trusts
    /// the system's root certificates.
    pub ca: Option<PathBuf>,
    pub login: Option<Login>,
    /// The certificate and key that brownout presents to the broker.
    pub client_certificate: Option<ClientCertificate>,
    pub topic_prefix: String,
    /// The prefix of Home Assistant's discovery topics, or `None` if `discovery` is `false`.
    pub discovery_prefix: Option<String>,
}

/// The username and password that brownout sends to the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub username: String,
    /// The file that contains the password. Without it, brownout sends an empty password.
    pub password_file: Option<PathBuf>,
}

/// A certificate and its private key, both as PEM files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCertificate {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMqtt {
    url: BrokerUrl,
    ca: Option<PathBuf>,
    username: Option<String>,
    password_file: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    #[serde(default = "default_topic_prefix")]
    topic_prefix: String,
    #[serde(default = "default_discovery")]
    discovery: bool,
    discovery_prefix: Option<String>,
}

fn default_topic_prefix() -> String {
    "brownout".to_owned()
}

fn default_discovery() -> bool {
    true
}

const DEFAULT_DISCOVERY_PREFIX: &str = "homeassistant";

impl TryFrom<RawMqtt> for Mqtt {
    type Error = Invalid;

    fn try_from(raw: RawMqtt) -> Result<Self, Invalid> {
        let login = match (raw.username, raw.password_file) {
            (Some(username), password_file) => Some(Login {
                username,
                password_file,
            }),
            (None, Some(_)) => return Err(Invalid::PasswordWithoutUsername),
            (None, None) => None,
        };
        // brownout reads these files only for a TLS connection. When a file is set with an
        // `mqtt://` URL, the scheme is wrong, and brownout would connect in plaintext.
        for (key, file) in [("ca", &raw.ca), ("cert", &raw.cert), ("key", &raw.key)] {
            if file.is_some() && !raw.url.tls {
                return Err(Invalid::TlsFileWithoutTls(key));
            }
        }
        let client_certificate = match (raw.cert, raw.key) {
            (Some(cert), Some(key)) => Some(ClientCertificate { cert, key }),
            (None, None) => None,
            _ => return Err(Invalid::HalfClientCertificate),
        };
        let discovery_prefix = match (raw.discovery, raw.discovery_prefix) {
            (true, prefix) => Some(prefix.unwrap_or_else(|| DEFAULT_DISCOVERY_PREFIX.to_owned())),
            (false, None) => None,
            (false, Some(_)) => return Err(Invalid::DiscoveryPrefixWithoutDiscovery),
        };
        // brownout builds topics from the prefixes. A broker rejects a topic that has a wildcard or
        // an empty level, so a prefix with either is invalid.
        let prefixes = [
            Some(("topic_prefix", &raw.topic_prefix)),
            discovery_prefix
                .as_ref()
                .map(|prefix| ("discovery_prefix", prefix)),
        ];
        for (key, prefix) in prefixes.into_iter().flatten() {
            let valid = !prefix.is_empty()
                && !prefix.contains(['#', '+'])
                && !prefix.starts_with('/')
                && !prefix.ends_with('/');
            if !valid {
                return Err(Invalid::TopicPrefix(key));
            }
        }

        Ok(Self {
            url: raw.url,
            ca: raw.ca,
            login,
            client_certificate,
            topic_prefix: raw.topic_prefix,
            discovery_prefix,
        })
    }
}

/// The `[shutdown]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawShutdown")]
pub struct Shutdown {
    pub policy: ShutdownPolicy,
    /// The time from the outlet command until the UPS cuts power to its outlets.
    pub outlet_off_after: Duration,
    pub order: ShutdownOrder,
}

/// The shutdown groups, in the order they shut down. The list is empty if the config has no groups.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShutdownOrder(Vec<ShutdownGroup>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShutdownGroup {
    name: String,
    /// The normalized DNS names of the group's clients.
    clients: BTreeSet<String>,
    /// The time on battery after which the group shuts down early.
    on_battery_for: Option<Duration>,
}

impl ShutdownOrder {
    fn new(order: Vec<String>, mut groups: BTreeMap<String, RawGroup>) -> Result<Self, Invalid> {
        let mut ordered: Vec<ShutdownGroup> = Vec::new();
        let mut grouped = BTreeSet::new();
        for name in order {
            if ordered.iter().any(|group| group.name == name) {
                return Err(Invalid::RepeatedGroup(name));
            }
            let Some(group) = groups.remove(&name) else {
                return Err(Invalid::UnknownGroup(name));
            };
            let clients: BTreeSet<String> =
                group.clients.iter().map(|name| normalize(name)).collect();
            for client in &clients {
                if !grouped.insert(client.clone()) {
                    return Err(Invalid::ClientInTwoGroups(client.clone()));
                }
            }
            let on_battery_for = group.on_battery_for;
            if on_battery_for.is_some_and(|limit| limit.is_zero()) {
                return Err(Invalid::Zero("on_battery_for"));
            }
            ordered.push(ShutdownGroup {
                name,
                clients,
                on_battery_for,
            });
        }

        match groups.into_keys().next() {
            Some(name) => Err(Invalid::UnorderedGroup(name)),
            None => Ok(Self(ordered)),
        }
    }

    /// Checks that every client in a group may ask for shutdown orders.
    fn check_permissions(&self, permissions: Option<&PermissionMap>) -> Result<(), Invalid> {
        for client in self.0.iter().flat_map(|group| &group.clients) {
            let granted = permissions.map_or(Permissions::empty(), |permissions| {
                permissions.granted_to([client.as_str()])
            });
            if !granted.contains(Permissions::READ | Permissions::SHUTDOWN) {
                return Err(Invalid::GroupedClientWithoutPermission(client.clone()));
            }
        }

        Ok(())
    }

    /// Returns the group of a client whose certificate has these DNS names. If the names are in
    /// several groups, returns the group that shuts down last, because a host that shuts down too
    /// early can break the hosts that depend on it. Treats a group without `on_battery_for` as
    /// shutting down after every group that has it. Returns `None` for a client in no group.
    #[must_use]
    pub fn group_of(&self, dns_names: &[String]) -> Option<Group> {
        let names: Vec<String> = dns_names.iter().map(|name| normalize(name)).collect();

        self.0
            .iter()
            .enumerate()
            .filter(|(_, group)| group.clients.iter().any(|client| names.contains(client)))
            .max_by_key(|&(index, group)| {
                (group.on_battery_for.is_none(), group.on_battery_for, index)
            })
            .map(|(index, _)| Group(index))
    }

    /// Returns the `on_battery_for` time of each group that shuts down early.
    fn early(&self) -> BTreeMap<Group, Duration> {
        self.0
            .iter()
            .enumerate()
            .filter_map(|(index, group)| Some((Group(index), group.on_battery_for?)))
            .collect()
    }

    /// Returns the name of `group`, or `None` if `group` is after the last group. If the
    /// config has no groups, `name` always returns `None`.
    #[must_use]
    pub fn name(&self, group: Group) -> Option<&str> {
        self.0.get(group.0).map(|group| group.name.as_str())
    }

    /// Returns the name of each group in `groups`. Skips the position after the last group, which
    /// has no name.
    pub fn names(&self, groups: impl Iterator<Item = Group>) -> Vec<String> {
        groups
            .filter_map(|group| self.name(group))
            .map(str::to_owned)
            .collect()
    }

    /// Returns the position after the last group.
    #[must_use]
    pub fn after_last_group(&self) -> Group {
        Group(self.0.len())
    }

    /// Returns the group called `name`.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<Group> {
        self.0
            .iter()
            .position(|group| group.name == name)
            .map(Group)
    }
}

/// One `[shutdown.groups.<name>]` table.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGroup {
    clients: Vec<String>,
    #[serde(default, with = "humantime_serde")]
    on_battery_for: Option<Duration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawShutdown {
    #[serde(default, with = "humantime_serde")]
    on_battery_for: Option<Duration>,
    #[serde(default, with = "humantime_serde")]
    runtime_below: Option<Duration>,
    #[serde(default = "default_lost_on_battery_for", with = "humantime_serde")]
    lost_on_battery_for: Duration,
    #[serde(with = "humantime_serde")]
    client_grace: Duration,
    #[serde(with = "humantime_serde")]
    outlet_off_after: Duration,
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    groups: BTreeMap<String, RawGroup>,
}

fn default_lost_on_battery_for() -> Duration {
    Duration::from_secs(30)
}

impl TryFrom<RawShutdown> for Shutdown {
    type Error = Invalid;

    fn try_from(raw: RawShutdown) -> Result<Self, Invalid> {
        // A zero `runtime_below` never fires, and a zero for any of the others acts with no
        // delay at all. `client_grace` may be zero: the server then doesn't wait for clients.
        let must_be_longer_than_zero = [
            ("on_battery_for", raw.on_battery_for),
            ("runtime_below", raw.runtime_below),
            ("lost_on_battery_for", Some(raw.lost_on_battery_for)),
            ("outlet_off_after", Some(raw.outlet_off_after)),
        ];
        for (key, value) in must_be_longer_than_zero {
            if value.is_some_and(|value| value.is_zero()) {
                return Err(Invalid::Zero(key));
            }
        }

        let triggers = match (raw.on_battery_for, raw.runtime_below) {
            (Some(on_battery_for), Some(runtime_below)) => Triggers::Both {
                on_battery_for,
                runtime_below,
            },
            (Some(on_battery_for), None) => Triggers::OnBatteryFor(on_battery_for),
            (None, Some(runtime_below)) => Triggers::RuntimeBelow(runtime_below),
            (None, None) => return Err(Invalid::NoTrigger),
        };

        let order = ShutdownOrder::new(raw.order, raw.groups)?;

        Ok(Self {
            policy: ShutdownPolicy {
                triggers,
                lost_on_battery_for: raw.lost_on_battery_for,
                client_grace: raw.client_grace,
                early: order.early(),
            },
            outlet_off_after: raw.outlet_off_after,
            order,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::hid::quirk::{Factor, Fix, Voltage};
    use crate::grpc::permissions::Permissions;

    const UPS: &str = r#"
        [ups.rack]
        name = "Rack UPS"
        driver = "hid"
    "#;

    const SHUTDOWN: &str = r#"
        [shutdown]
        on_battery_for = "120s"
        runtime_below = "300s"
        client_grace = "90s"
        outlet_off_after = "60s"
    "#;

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn parse(parts: &[&str]) -> Result<ServerConfig, toml::de::Error> {
        parts.concat().parse()
    }

    /// Parses a file that must be invalid, and returns the error's message.
    fn error(parts: &[&str]) -> String {
        parse(parts).unwrap_err().message().to_owned()
    }

    #[test]
    fn a_complete_file_parses() {
        let config = parse(&[UPS, SHUTDOWN]).unwrap();

        assert_eq!(
            config,
            ServerConfig {
                ups_key: UpsKey("rack".to_owned()),
                ups: Ups {
                    name: "Rack UPS".to_owned(),
                    driver: DriverConfig::Hid,
                },
                shutdown: Shutdown {
                    policy: ShutdownPolicy {
                        triggers: Triggers::Both {
                            on_battery_for: secs(120),
                            runtime_below: secs(300),
                        },
                        lost_on_battery_for: secs(30),
                        client_grace: secs(90),
                        early: BTreeMap::new(),
                    },
                    outlet_off_after: secs(60),
                    order: ShutdownOrder::default(),
                },
                grpc: None,
                mqtt: None,
                quirks: Vec::new(),
            }
        );
    }

    #[test]
    fn a_grpc_table_parses() {
        let grpc = r#"
            [grpc]
            listen = "[::]:7000"
            cert = "/etc/brownout/tls/server.crt"
            key = "/etc/brownout/tls/server.key"
            ca = "/etc/brownout/tls/ca.crt"

            [grpc.clients]
            "client.example.internal" = ["read", "shutdown"]
        "#;

        let grpc = parse(&[UPS, SHUTDOWN, grpc]).unwrap().grpc.unwrap();

        assert_eq!(grpc.listen, "[::]:7000".parse().unwrap());
        assert_eq!(
            grpc.clients.granted_to(["client.example.internal"]),
            Permissions::READ | Permissions::SHUTDOWN
        );
    }

    #[test]
    fn one_trigger_is_enough() {
        let only = |trigger: &str| {
            let shutdown = format!(
                "[shutdown]\n{trigger}\nclient_grace = \"90s\"\noutlet_off_after = \"60s\"\n"
            );
            parse(&[UPS, &shutdown]).unwrap().shutdown.policy.triggers
        };

        assert_eq!(
            only(r#"on_battery_for = "2m""#),
            Triggers::OnBatteryFor(secs(120))
        );
        assert_eq!(
            only(r#"runtime_below = "5m""#),
            Triggers::RuntimeBelow(secs(300))
        );
    }

    #[test]
    fn a_shutdown_table_without_a_trigger_is_invalid() {
        let shutdown = r#"
            [shutdown]
            client_grace = "90s"
            outlet_off_after = "60s"
        "#;

        assert_eq!(
            error(&[UPS, shutdown]),
            "`[shutdown]` needs `on_battery_for`, `runtime_below`, or both"
        );
    }

    /// Parses a file with this `order`, a `lab` group with `lab_clients`, and a `databases` group
    /// with `db.example.internal`.
    fn parse_groups(order: &str, lab_clients: &str) -> Result<ShutdownOrder, String> {
        let groups = format!(
            r#"
            order = {order}

            [shutdown.groups.lab]
            clients = {lab_clients}

            [shutdown.groups.databases]
            clients = ["db.example.internal"]

            [grpc]
            listen = "[::]:7000"
            cert = "server.crt"
            key = "server.key"
            ca = "ca.crt"

            [grpc.clients]
            "lab-1.example.internal" = ["read", "shutdown"]
            "lab-2.example.internal" = ["read", "shutdown"]
            "db.example.internal" = ["read", "shutdown"]
            "reader.example.internal" = ["read"]
            "#
        );

        parse(&[UPS, SHUTDOWN, &groups])
            .map(|config| config.shutdown.order)
            .map_err(|error| error.message().to_owned())
    }

    const LAB: &str = r#"["Lab-1.example.internal.", "lab-2.example.internal"]"#;

    #[test]
    fn a_client_belongs_to_the_group_that_lists_one_of_its_names() {
        let order = parse_groups(r#"["lab", "databases"]"#, LAB).unwrap();
        let group_of = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|&name| name.to_owned()).collect();
            order.group_of(&names).and_then(|group| order.name(group))
        };

        assert_eq!(group_of(&["lab-1.example.internal"]), Some("lab"));
        assert_eq!(group_of(&["DB.example.internal"]), Some("databases"));
        assert_eq!(group_of(&["other.example.internal"]), None);
        // A client whose names are in two groups shuts down with the later one.
        assert_eq!(
            group_of(&["db.example.internal", "lab-1.example.internal"]),
            Some("databases")
        );
    }

    #[test]
    fn an_order_that_does_not_match_the_groups_is_invalid() {
        assert_eq!(
            parse_groups(r#"["lab"]"#, LAB).unwrap_err(),
            "`order` in `[shutdown]` doesn't list the group `databases`"
        );
        assert_eq!(
            parse_groups(r#"["lab", "apps", "databases"]"#, LAB).unwrap_err(),
            "`order` in `[shutdown]` lists `apps`, but the file has no `[shutdown.groups.apps]` \
             table"
        );
        assert_eq!(
            parse_groups(r#"["lab", "databases", "lab"]"#, LAB).unwrap_err(),
            "`order` in `[shutdown]` lists the group `lab` more than once"
        );
    }

    #[test]
    fn a_client_in_two_groups_is_invalid() {
        assert_eq!(
            parse_groups(r#"["lab", "databases"]"#, r#"["DB.example.internal"]"#).unwrap_err(),
            "the client `db.example.internal` is in more than one shutdown group"
        );
    }

    #[test]
    fn a_grouped_client_without_the_shutdown_permission_is_invalid() {
        for client in ["reader.example.internal", "unlisted.example.internal"] {
            let error =
                parse_groups(r#"["lab", "databases"]"#, &format!("[\"{client}\"]")).unwrap_err();

            assert_eq!(
                error,
                format!(
                    "the client `{client}` is in a shutdown group, but `[grpc.clients]` doesn't \
                     grant it both the `read` and `shutdown` permissions"
                )
            );
        }
    }

    /// Parses a file whose groups have these `on_battery_for` lines, and returns the policy's early
    /// timers.
    fn parse_early(lab: &str, databases: &str) -> Result<BTreeMap<Group, Duration>, String> {
        let groups = format!(
            r#"
            order = ["lab", "databases"]

            [shutdown.groups.lab]
            clients = []
            {lab}

            [shutdown.groups.databases]
            clients = []
            {databases}
            "#
        );

        parse(&[UPS, SHUTDOWN, &groups])
            .map(|config| config.shutdown.policy.early)
            .map_err(|error| error.message().to_owned())
    }

    #[test]
    fn any_group_can_shut_down_early() {
        let thirty = r#"on_battery_for = "30s""#;
        let sixty = r#"on_battery_for = "60s""#;

        assert_eq!(
            parse_early("", thirty),
            Ok(BTreeMap::from([(Group(1), secs(30))]))
        );
        assert_eq!(
            parse_early(sixty, thirty),
            Ok(BTreeMap::from([(Group(0), secs(60)), (Group(1), secs(30))]))
        );
    }

    #[test]
    fn a_client_with_names_in_several_groups_belongs_to_the_group_that_shuts_down_last() {
        let group_of = |apps: Option<Duration>, lab: Option<Duration>| {
            let group = |name: &str, on_battery_for| ShutdownGroup {
                name: name.to_owned(),
                clients: BTreeSet::from([name.to_owned()]),
                on_battery_for,
            };
            let order = ShutdownOrder(vec![group("apps", apps), group("lab", lab)]);
            order.group_of(&["apps".to_owned(), "lab".to_owned()])
        };

        assert_eq!(group_of(None, None), Some(Group(1)));
        assert_eq!(group_of(None, Some(secs(30))), Some(Group(0)));
        assert_eq!(group_of(Some(secs(60)), Some(secs(30))), Some(Group(0)));
        assert_eq!(group_of(Some(secs(30)), Some(secs(30))), Some(Group(1)));
    }

    #[test]
    fn a_misspelled_key_is_invalid() {
        let shutdown = SHUTDOWN.replace("on_battery_for", "on_batery_for");

        let message = error(&[UPS, &shutdown]);

        assert!(
            message.contains("unknown field `on_batery_for`"),
            "{message}"
        );
    }

    #[test]
    fn a_file_without_a_ups_is_invalid() {
        assert_eq!(
            error(&[SHUTDOWN]),
            "the file needs a `[ups.<key>]` table for server mode or a `[client]` table for client \
             mode"
        );
    }

    #[test]
    fn a_file_without_a_shutdown_table_is_invalid() {
        assert_eq!(error(&[UPS]), "the file needs a `[shutdown]` table");
    }

    #[test]
    fn a_zero_duration_is_invalid_except_for_client_grace() {
        for key in ["on_battery_for", "runtime_below", "outlet_off_after"] {
            let value = SHUTDOWN
                .lines()
                .find(|line| line.contains(key))
                .unwrap()
                .to_owned();
            let shutdown = SHUTDOWN.replace(&value, &format!("{key} = \"0s\""));

            assert_eq!(
                error(&[UPS, &shutdown]),
                format!("`{key}` must be longer than zero")
            );
        }
        let lost = format!("{SHUTDOWN}lost_on_battery_for = \"0s\"\n");
        assert_eq!(
            error(&[UPS, &lost]),
            "`lost_on_battery_for` must be longer than zero"
        );

        let no_grace = SHUTDOWN.replace(r#"client_grace = "90s""#, r#"client_grace = "0s""#);
        assert!(parse(&[UPS, &no_grace]).is_ok());
    }

    #[test]
    fn a_ups_with_a_blank_name_is_invalid() {
        for name in ["", " "] {
            let blank = UPS.replace("Rack UPS", name);

            assert_eq!(
                error(&[&blank, SHUTDOWN]),
                "a UPS's `name` must not be blank"
            );
        }
    }

    #[test]
    fn a_file_with_a_quirk_entry_parses_into_a_quirk() {
        let quirk = r#"
            [[quirk]]
            vendor_id = 0x0764
            product_id = 0x0501
            model = "CP1000PFCLCD"
            fixes = [{ fix = "scale", value = "battery_voltage", factor = 1.5 }]
        "#;

        let config = parse(&[UPS, SHUTDOWN, quirk]).unwrap();

        assert_eq!(
            config.quirks,
            [Quirk {
                vendor_id: 0x0764,
                product_id: Some(0x0501),
                model: Some("CP1000PFCLCD".to_owned()),
                fixes: vec![Fix::Scale {
                    value: Voltage::BatteryVoltage,
                    factor: Factor::try_from(1.5).unwrap(),
                }],
            }]
        );
    }

    #[test]
    fn a_quirk_with_a_factor_of_zero_is_invalid() {
        let quirk = r#"
            [[quirk]]
            vendor_id = 0x0764
            fixes = [{ fix = "scale", value = "battery_voltage", factor = 0 }]
        "#;

        assert_eq!(
            error(&[UPS, SHUTDOWN, quirk]),
            "a factor must be a finite number above zero, but it is 0"
        );
    }

    #[test]
    fn a_file_with_two_upses_is_invalid() {
        let second = r#"
            [ups.desk]
            name = "Desk UPS"
            driver = "hid"
        "#;

        assert_eq!(
            error(&[UPS, second, SHUTDOWN]),
            "brownout reads one UPS, but the file has 2 `[ups.<key>]` tables"
        );
    }

    #[test]
    fn a_ups_key_with_an_uppercase_letter_or_a_slash_is_invalid() {
        for key in ["Rack", "\"rack/1\""] {
            let ups = UPS.replace("rack", key);

            let message = error(&[&ups, SHUTDOWN]);

            assert!(message.contains("isn't a valid UPS key"), "{message}");
        }
    }

    #[test]
    fn the_sim_driver_needs_a_scenario() {
        let ups = UPS.replace("hid", "sim");

        assert_eq!(
            error(&[&ups, SHUTDOWN]),
            "`driver = \"sim\"` needs a `scenario` key"
        );
    }

    #[test]
    fn a_sim_ups_with_a_scenario_parses() {
        let ups = format!("{}scenario = \"outage.toml\"\n", UPS.replace("hid", "sim"));

        let config = parse(&[&ups, SHUTDOWN]).unwrap();

        assert_eq!(
            config.ups.driver,
            DriverConfig::Sim {
                scenario: PathBuf::from("outage.toml")
            }
        );
    }

    #[test]
    fn the_hid_driver_rejects_a_scenario() {
        let ups = format!("{UPS}scenario = \"outage.toml\"\n");

        assert_eq!(
            error(&[&ups, SHUTDOWN]),
            "the `scenario` key applies only to `driver = \"sim\"`"
        );
    }

    const CLIENT: &str = r#"
        [client]
        server = "https://ups.example.internal:7000"
        cert = "/etc/brownout/tls/client.crt"
        key = "/etc/brownout/tls/client.key"
        ca = "/etc/brownout/tls/ca.crt"
    "#;

    /// Parses a file in either mode, and returns the error's message if the file is invalid.
    fn parse_any(parts: &[&str]) -> Result<Config, String> {
        toml::from_str(&parts.concat()).map_err(|error: toml::de::Error| error.message().to_owned())
    }

    #[test]
    fn a_client_table_selects_client_mode() {
        let Config::Client(client) = parse_any(&[CLIENT]).unwrap() else {
            panic!("the file didn't select client mode");
        };

        assert_eq!(client.server.as_str(), "https://ups.example.internal:7000");
        assert_eq!(client.cert, Path::new("/etc/brownout/tls/client.crt"));
        assert_eq!(client.server_lost_grace, secs(60));
    }

    #[test]
    fn a_ups_table_selects_server_mode() {
        let config = parse_any(&[UPS, SHUTDOWN]).unwrap();

        assert!(matches!(config, Config::Server(_)));
    }

    #[test]
    fn a_file_with_both_modes_is_invalid() {
        assert_eq!(
            parse_any(&[UPS, SHUTDOWN, CLIENT]).unwrap_err(),
            "the file has a `[ups.<key>]` table and a `[client]` table, but a host runs in only one mode"
        );
    }

    #[test]
    fn a_client_file_with_a_server_table_is_invalid() {
        assert_eq!(
            parse_any(&[SHUTDOWN, CLIENT]).unwrap_err(),
            "the `[shutdown]` table applies only to server mode"
        );
    }

    #[test]
    fn a_server_url_that_is_not_https_is_invalid() {
        let file = CLIENT.replace("https://", "http://");

        assert_eq!(
            parse_any(&[&file]).unwrap_err(),
            "`http://ups.example.internal:7000` isn't a valid server URL: a URL has the form \
             `https://host:port`"
        );
    }

    #[test]
    fn a_zero_server_lost_grace_is_invalid() {
        assert_eq!(
            parse_any(&[CLIENT, r#"server_lost_grace = "0s""#]).unwrap_err(),
            "`server_lost_grace` must be longer than zero"
        );
    }

    const MQTT: &str = r#"
        [mqtt]
        url = "mqtts://broker.example:8883"
    "#;

    #[test]
    fn an_mqtt_table_has_default_prefixes() {
        let mqtt = parse(&[UPS, SHUTDOWN, MQTT]).unwrap().mqtt.unwrap();

        assert_eq!(mqtt.url.to_string(), "mqtts://broker.example:8883");
        assert_eq!(mqtt.topic_prefix, "brownout");
        assert_eq!(mqtt.discovery_prefix.as_deref(), Some("homeassistant"));
        assert_eq!(mqtt.login, None);
    }

    #[test]
    fn an_mqtt_table_with_discovery_off_has_no_discovery_prefix() {
        let mqtt = parse(&[UPS, SHUTDOWN, MQTT, "discovery = false"])
            .unwrap()
            .mqtt
            .unwrap();

        assert_eq!(mqtt.discovery_prefix, None);
    }

    #[test]
    fn a_discovery_prefix_is_invalid_when_discovery_is_off() {
        let message = error(&[
            UPS,
            SHUTDOWN,
            MQTT,
            "discovery = false\n",
            r#"discovery_prefix = "ha""#,
        ]);

        assert_eq!(
            message,
            "`discovery_prefix` in `[mqtt]` must be unset when `discovery` is `false`"
        );
    }

    #[test]
    fn an_mqtt_table_with_a_username_and_a_password_file_has_a_login() {
        let login = r#"
            username = "brownout"
            password_file = "/etc/brownout/mqtt-password"
        "#;

        let mqtt = parse(&[UPS, SHUTDOWN, MQTT, login]).unwrap().mqtt.unwrap();

        assert_eq!(
            mqtt.login,
            Some(Login {
                username: "brownout".to_owned(),
                password_file: Some(PathBuf::from("/etc/brownout/mqtt-password")),
            })
        );
    }

    #[test]
    fn an_mqtt_tls_file_with_a_plaintext_url_is_invalid() {
        let plaintext = MQTT.replace("mqtts://", "mqtt://");

        for key in ["ca", "cert", "key"] {
            assert_eq!(
                error(&[UPS, SHUTDOWN, &plaintext, &format!(r#"{key} = "/file""#)]),
                format!("`{key}` in `[mqtt]` applies only to an `mqtts://` URL")
            );
        }
    }

    #[test]
    fn an_mqtt_password_without_a_username_is_invalid() {
        assert_eq!(
            error(&[UPS, SHUTDOWN, MQTT, r#"password_file = "/p""#]),
            "`[mqtt]` has `password_file` but no `username`"
        );
    }

    #[test]
    fn an_mqtt_certificate_without_its_key_is_invalid() {
        assert_eq!(
            error(&[UPS, SHUTDOWN, MQTT, r#"cert = "/c""#]),
            "`[mqtt]` needs both `cert` and `key`, or neither"
        );
    }

    #[test]
    fn a_topic_prefix_with_a_wildcard_or_a_slash_at_either_end_is_invalid() {
        for prefix in ["", "home/#", "+", "/brownout", "brownout/"] {
            assert_eq!(
                error(&[
                    UPS,
                    SHUTDOWN,
                    MQTT,
                    &format!(r#"topic_prefix = "{prefix}""#)
                ]),
                "`topic_prefix` in `[mqtt]` must be a topic without `#`, `+`, or a `/` at either \
                 end"
            );
        }
    }
}

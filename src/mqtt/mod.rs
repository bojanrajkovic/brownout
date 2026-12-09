//! Publishes the UPS's state to an MQTT broker, with a discovery message for Home Assistant.

use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use thiserror::Error;
use tonic::transport::Uri;

use crate::config::{Mqtt, UpsKey};

pub mod discovery;
pub mod session;
pub mod state;
pub mod task;

/// The address of an MQTT broker, such as `mqtts://broker.example:8883`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct BrokerUrl {
    /// Whether the scheme is `mqtts`. brownout connects to an `mqtts` broker over TLS.
    pub tls: bool,
    /// A DNS name or an IP address. An IPv6 address is stored without its brackets.
    pub host: String,
    pub port: u16,
}

/// The error for a string that isn't a valid [`BrokerUrl`].
#[derive(Debug, Error, PartialEq, Eq)]
#[error(
    "`{0}` isn't a valid broker URL: a URL has the form `mqtt://host` or `mqtts://host`, with an \
     optional `:port`"
)]
pub struct InvalidBrokerUrl(String);

impl TryFrom<String> for BrokerUrl {
    type Error = InvalidBrokerUrl;

    fn try_from(url: String) -> Result<Self, InvalidBrokerUrl> {
        let parsed = Uri::from_str(&url).ok().and_then(|uri| {
            let tls = match uri.scheme_str()? {
                "mqtt" => false,
                "mqtts" => true,
                _ => return None,
            };
            let default_port = if tls { 8883 } else { 1883 };

            // brownout reads credentials from `username` and `password_file`, so it rejects a URL
            // that contains credentials.
            let has_credentials = uri.authority()?.as_str().contains('@');
            let host = uri.host()?;
            let host = host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(host);

            (uri.path() == "/" && uri.query().is_none() && !has_credentials).then_some(Self {
                tls,
                host: host.to_owned(),
                port: uri.port_u16().unwrap_or(default_port),
            })
        });

        parsed.ok_or(InvalidBrokerUrl(url))
    }
}

impl fmt::Display for BrokerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.tls { "mqtts" } else { "mqtt" };
        if self.host.contains(':') {
            write!(f, "{scheme}://[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{scheme}://{}:{}", self.host, self.port)
        }
    }
}

/// The topics that brownout publishes and subscribes to for one UPS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topics {
    /// One retained JSON object with every reading.
    pub state: String,
    /// `online` while brownout is reading the UPS, otherwise `offline`.
    pub availability: String,
    /// Where brownout receives commands for the UPS.
    pub command: String,
    /// The Home Assistant discovery topics, or `None` if discovery is off.
    pub discovery: Option<DiscoveryTopics>,
}

/// The topics that brownout uses for Home Assistant discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryTopics {
    /// Where brownout publishes the retained discovery message.
    pub config: String,
    /// Where Home Assistant announces `online` when it starts.
    pub home_assistant_status: String,
}

impl Topics {
    #[must_use]
    pub fn new(mqtt: &Mqtt, ups: &UpsKey) -> Self {
        let Mqtt {
            topic_prefix,
            discovery_prefix,
            ..
        } = mqtt;

        Self {
            state: format!("{topic_prefix}/{ups}/state"),
            availability: format!("{topic_prefix}/{ups}/availability"),
            command: format!("{topic_prefix}/{ups}/command"),
            discovery: discovery_prefix.as_ref().map(|prefix| DiscoveryTopics {
                config: format!("{prefix}/device/brownout_{ups}/config"),
                home_assistant_status: format!("{prefix}/status"),
            }),
        }
    }
}

/// The payload on the availability topic while brownout is reading the UPS.
pub const ONLINE: &str = "online";
/// The payload on the availability topic while the UPS is lost or brownout is disconnected.
pub const OFFLINE: &str = "offline";

/// Values that the tests in this module's submodules share.
#[cfg(test)]
pub(crate) mod testing {
    use std::time::{Duration, SystemTime};

    use super::{DiscoveryTopics, Topics};
    use crate::config::UpsKey;
    use crate::model::{
        Alarms, ChargeState, DeviceIdentity, Load, Percent, PowerSource, RealPower, SelfTestResult,
        Snapshot, UpsState, Volts, Watts,
    };

    pub fn key() -> UpsKey {
        "rack".to_owned().try_into().unwrap()
    }

    pub fn topics() -> Topics {
        Topics {
            state: "brownout/rack/state".to_owned(),
            availability: "brownout/rack/availability".to_owned(),
            command: "brownout/rack/command".to_owned(),
            discovery: Some(DiscoveryTopics {
                config: "homeassistant/device/brownout_rack/config".to_owned(),
                home_assistant_status: "homeassistant/status".to_owned(),
            }),
        }
    }

    /// Returns a snapshot of a UPS that is on mains and reports every value.
    pub fn snapshot() -> Snapshot {
        let volts = |value| Some(Volts::new(value).unwrap());
        let load = Load::new(35.0).unwrap();
        let nominal = Watts::new(900.0).unwrap();

        Snapshot {
            at: SystemTime::UNIX_EPOCH,
            identity: DeviceIdentity {
                vendor_id: 0x0764,
                product_id: 0x0501,
                model: "CP1500PFCLCD".to_owned(),
                serial: Some("ABC123".to_owned()),
            },
            state: UpsState {
                power_source: PowerSource::Mains,
                charge_state: ChargeState::Charging,
                ups_low_battery: false,
                alarms: Alarms::empty(),
                battery_charge: Some(Percent::new(100.0).unwrap()),
                runtime: Some(Duration::from_secs(600)),
                battery_voltage: volts(24.0),
                load: Some(load),
                real_power: Some(RealPower::estimate(load, nominal)),
                nominal_real_power: Some(nominal),
                input_voltage: volts(120.0),
                output_voltage: volts(120.0),
                low_transfer_voltage: volts(88.0),
                high_transfer_voltage: volts(139.0),
                self_test_result: Some(SelfTestResult::Passed),
                beeper_enabled: Some(true),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(url: &str) -> Result<BrokerUrl, InvalidBrokerUrl> {
        url.to_owned().try_into()
    }

    #[test]
    fn a_broker_url_has_a_default_port_for_each_scheme() {
        assert_eq!(parse("mqtt://broker.example").unwrap().port, 1883);
        assert_eq!(parse("mqtts://broker.example").unwrap().port, 8883);
    }

    #[test]
    fn a_broker_url_parses_into_its_parts() {
        assert_eq!(
            parse("mqtts://broker.example:8884"),
            Ok(BrokerUrl {
                tls: true,
                host: "broker.example".to_owned(),
                port: 8884,
            })
        );
    }

    #[test]
    fn a_broker_url_with_another_scheme_or_a_path_is_invalid() {
        assert!(parse("https://broker.example").is_err());
        assert!(parse("broker.example:1883").is_err());
        assert!(parse("mqtt://broker.example/topic").is_err());
    }

    #[test]
    fn a_broker_url_with_credentials_is_invalid() {
        assert!(parse("mqtt://brownout:hunter2@broker.example").is_err());
    }

    #[test]
    fn a_broker_url_with_an_ipv6_address_loses_its_brackets() {
        let url = parse("mqtts://[fd00::10]:8883").unwrap();

        assert_eq!(url.host, "fd00::10");
        assert_eq!(url.to_string(), "mqtts://[fd00::10]:8883");
    }
}

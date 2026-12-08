//! Builds the discovery message that makes Home Assistant create the UPS's device and entities.
//!
//! The message uses Home Assistant's device discovery, which describes every entity of a device
//! in one retained message.

use serde_json::{Map, Value, json};

use super::state::{POLICY_STATES, SELF_TEST_RESULTS, STATUSES};
use super::{OFFLINE, ONLINE, Topics};
use crate::config::UpsKey;
use crate::model::{Snapshot, UpsState};

/// A sensor for one number in the state message.
struct Number {
    key: &'static str,
    name: &'static str,
    device_class: Option<&'static str>,
    unit: &'static str,
    /// Whether Home Assistant lists the sensor under "Diagnostic" instead of with the main
    /// sensors.
    diagnostic: bool,
    /// Whether the UPS reports the value. A sensor for a value that the UPS never reports would
    /// stay "Unknown", so the message leaves it out.
    reported: bool,
}

fn numbers(ups: &UpsState) -> [Number; 10] {
    let number = |key, name, device_class, unit, diagnostic, reported| Number {
        key,
        name,
        device_class,
        unit,
        diagnostic,
        reported,
    };
    let voltage = Some("voltage");
    let power = Some("power");

    [
        number(
            "battery_charge",
            "Battery charge",
            Some("battery"),
            "%",
            false,
            ups.battery_charge.is_some(),
        ),
        number(
            "battery_voltage",
            "Battery voltage",
            voltage,
            "V",
            true,
            ups.battery_voltage.is_some(),
        ),
        number(
            "runtime",
            "Runtime",
            Some("duration"),
            "s",
            false,
            ups.runtime.is_some(),
        ),
        number("load", "Load", None, "%", false, ups.load.is_some()),
        number(
            "real_power",
            "Real power",
            power,
            "W",
            false,
            ups.real_power.is_some(),
        ),
        number(
            "nominal_real_power",
            "Nominal real power",
            power,
            "W",
            true,
            ups.nominal_real_power.is_some(),
        ),
        number(
            "input_voltage",
            "Input voltage",
            voltage,
            "V",
            false,
            ups.input_voltage.is_some(),
        ),
        number(
            "output_voltage",
            "Output voltage",
            voltage,
            "V",
            false,
            ups.output_voltage.is_some(),
        ),
        number(
            "low_transfer_voltage",
            "Low transfer voltage",
            voltage,
            "V",
            true,
            ups.low_transfer_voltage.is_some(),
        ),
        number(
            "high_transfer_voltage",
            "High transfer voltage",
            voltage,
            "V",
            true,
            ups.high_transfer_voltage.is_some(),
        ),
    ]
}

/// Builds the discovery message for the UPS with the config key `key` and the display name
/// `name`. `snapshot` supplies the model and serial number, and shows which values the UPS
/// reports.
///
/// Each unique ID combines `key` with the entity's key, so Home Assistant keeps the same entities
/// when `name` changes.
#[must_use]
pub fn message(topics: &Topics, key: &UpsKey, name: &str, snapshot: &Snapshot) -> Value {
    let mut components = Map::new();
    sensors(topics, key, &snapshot.state, &mut components);
    controls(topics, key, &snapshot.state, &mut components);

    let mut device = json!({
        "identifiers": [format!("brownout_{key}")],
        "name": name,
        "model": snapshot.identity.model,
    });
    if let Some(serial) = &snapshot.identity.serial {
        device["serial_number"] = json!(serial);
    }

    json!({
        "device": device,
        "origin": {
            "name": "brownout",
            "sw_version": env!("CARGO_PKG_VERSION"),
            "support_url": env!("CARGO_PKG_REPOSITORY"),
        },
        "availability_topic": topics.availability,
        "payload_available": ONLINE,
        "payload_not_available": OFFLINE,
        "components": components,
    })
}

fn unique_id(key: &UpsKey, entity: &str) -> String {
    format!("brownout_{key}_{entity}")
}

/// Returns the template that reads `entity` from the state message.
fn value_template(entity: &str) -> String {
    format!("{{{{ value_json.{entity} }}}}")
}

/// Adds the read-only entities to `components`: the sensors and the binary sensor.
/// Each of these entities sets its own `state_topic`. The top level of the message can't set it,
/// because every entity inherits the top-level keys and a button has no state.
fn sensors(topics: &Topics, key: &UpsKey, ups: &UpsState, components: &mut Map<String, Value>) {
    for number in numbers(ups).into_iter().filter(|number| number.reported) {
        let mut sensor = json!({
            "platform": "sensor",
            "unique_id": unique_id(key, number.key),
            "name": number.name,
            "unit_of_measurement": number.unit,
            "state_class": "measurement",
            "state_topic": topics.state,
            "value_template": value_template(number.key),
        });
        if let Some(device_class) = number.device_class {
            sensor["device_class"] = json!(device_class);
        }
        if number.diagnostic {
            sensor["entity_category"] = json!("diagnostic");
        }
        components.insert(number.key.to_owned(), sensor);
    }

    let mut enum_sensor = |entity: &str, name: &str, options: &[&str], diagnostic: bool| {
        let mut sensor = json!({
            "platform": "sensor",
            "unique_id": unique_id(key, entity),
            "name": name,
            "device_class": "enum",
            "options": options,
            "state_topic": topics.state,
            "value_template": value_template(entity),
        });
        if diagnostic {
            sensor["entity_category"] = json!("diagnostic");
        }
        components.insert(entity.to_owned(), sensor);
    };
    enum_sensor("status", "Status", &STATUSES, false);
    enum_sensor("policy_state", "Policy state", &POLICY_STATES, false);
    if ups.self_test_result.is_some() {
        enum_sensor(
            "self_test_result",
            "Self-test result",
            &SELF_TEST_RESULTS,
            true,
        );
    }

    components.insert(
        "on_battery".to_owned(),
        json!({
            "platform": "binary_sensor",
            "unique_id": unique_id(key, "on_battery"),
            "name": "On battery",
            "state_topic": topics.state,
            "value_template": "{{ 'ON' if value_json.on_battery else 'OFF' }}",
        }),
    );
}

/// Adds the entities that send a command to `components`: the battery test buttons, and the beeper
/// switch if the UPS reports its beeper.
fn controls(topics: &Topics, key: &UpsKey, ups: &UpsState, components: &mut Map<String, Value>) {
    for (command, name) in [
        ("battery_test_quick", "Quick battery test"),
        ("battery_test_deep", "Deep battery test"),
    ] {
        components.insert(
            command.to_owned(),
            json!({
                "platform": "button",
                "unique_id": unique_id(key, command),
                "name": name,
                "command_topic": topics.command,
                "payload_press": command,
                "entity_category": "config",
            }),
        );
    }
    if ups.beeper_enabled.is_some() {
        components.insert(
            "beeper".to_owned(),
            json!({
                "platform": "switch",
                "unique_id": unique_id(key, "beeper"),
                "name": "Beeper",
                "command_topic": topics.command,
                "payload_on": "beeper_on",
                "payload_off": "beeper_off",
                "state_topic": topics.state,
                "value_template": "{{ 'ON' if value_json.beeper_enabled else 'OFF' }}",
                "state_on": "ON",
                "state_off": "OFF",
                "entity_category": "config",
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mqtt::testing;

    #[test]
    fn the_message_describes_every_entity_of_a_ups_that_reports_every_value() {
        let mut message = message(
            &testing::topics(),
            &testing::key(),
            "Rack UPS",
            &testing::snapshot(),
        );
        // The version changes with each release, so the test replaces it to keep the snapshot the
        // same.
        message["origin"]["sw_version"] = json!("[version]");

        insta::assert_json_snapshot!(message);
    }

    #[test]
    fn the_message_leaves_out_the_entities_for_values_that_the_ups_does_not_report() {
        let mut snapshot = testing::snapshot();
        snapshot.state.battery_voltage = None;
        snapshot.state.self_test_result = None;
        snapshot.state.beeper_enabled = None;
        snapshot.identity.serial = None;

        let message = message(&testing::topics(), &testing::key(), "Rack UPS", &snapshot);

        let components = message["components"].as_object().unwrap();
        assert!(components.contains_key("battery_charge"));
        assert!(!components.contains_key("battery_voltage"));
        assert!(!components.contains_key("self_test_result"));
        assert!(!components.contains_key("beeper"));
        assert!(message["device"].get("serial_number").is_none());
    }
}

//! Builds the JSON object that brownout publishes on the state topic.

use serde::Serialize;

use crate::model::{
    Alarms, ChargeState, Load, Percent, PowerSource, SelfTestResult, UpsState, Volts, Watts,
};
use crate::policy::State;

/// The values that the `status` key can have. Home Assistant needs the whole list for an enum
/// sensor.
pub const STATUSES: [&str; 3] = ["online", "on_battery", "bypass"];
/// The values that the `policy_state` key can have.
pub const POLICY_STATES: [&str; 4] = ["online", "on_battery", "shutting_down", "powering_off"];
/// The values that the `self_test_result` key can have.
pub const SELF_TEST_RESULTS: [&str; 6] = [
    "passed",
    "warning",
    "failed",
    "aborted",
    "in_progress",
    "not_run",
];

/// The JSON object on the state topic. A value that the UPS doesn't report is `null`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each field is a key of the JSON object"
)]
pub struct StateMessage {
    status: &'static str,
    policy_state: &'static str,
    on_battery: bool,
    charge_state: &'static str,
    battery_charge: Option<f64>,
    battery_voltage: Option<f64>,
    /// In seconds.
    runtime: Option<u64>,
    load: Option<f64>,
    real_power: Option<f64>,
    /// `measured` or `estimated`.
    real_power_source: Option<&'static str>,
    nominal_real_power: Option<f64>,
    input_voltage: Option<f64>,
    output_voltage: Option<f64>,
    low_transfer_voltage: Option<f64>,
    high_transfer_voltage: Option<f64>,
    self_test_result: Option<&'static str>,
    beeper_enabled: Option<bool>,
    replace_battery: bool,
    overload: bool,
    ups_low_battery: bool,
}

impl StateMessage {
    #[must_use]
    pub fn new(ups: &UpsState, policy: State) -> Self {
        Self {
            status: match ups.power_source {
                PowerSource::Mains => "online",
                PowerSource::Battery => "on_battery",
                PowerSource::Bypass => "bypass",
            },
            policy_state: match policy {
                State::Online => "online",
                State::OnBattery => "on_battery",
                State::ShuttingDown => "shutting_down",
                State::PoweringOff => "powering_off",
            },
            on_battery: ups.power_source == PowerSource::Battery,
            charge_state: match ups.charge_state {
                ChargeState::Charging => "charging",
                ChargeState::Discharging => "discharging",
                ChargeState::Resting => "resting",
            },
            battery_charge: ups.battery_charge.map(Percent::get),
            battery_voltage: ups.battery_voltage.map(Volts::get),
            runtime: ups.runtime.map(|runtime| runtime.as_secs()),
            load: ups.load.map(Load::get),
            real_power: ups.real_power.map(|power| power.watts.get()),
            real_power_source: ups.real_power.map(|power| power.source.as_str()),
            nominal_real_power: ups.nominal_real_power.map(Watts::get),
            input_voltage: ups.input_voltage.map(Volts::get),
            output_voltage: ups.output_voltage.map(Volts::get),
            low_transfer_voltage: ups.low_transfer_voltage.map(Volts::get),
            high_transfer_voltage: ups.high_transfer_voltage.map(Volts::get),
            self_test_result: ups.self_test_result.map(|result| match result {
                SelfTestResult::Passed => "passed",
                SelfTestResult::Warning => "warning",
                SelfTestResult::Failed => "failed",
                SelfTestResult::Aborted => "aborted",
                SelfTestResult::InProgress => "in_progress",
                SelfTestResult::NotRun => "not_run",
            }),
            beeper_enabled: ups.beeper_enabled,
            replace_battery: ups.alarms.contains(Alarms::REPLACE_BATTERY),
            overload: ups.alarms.contains(Alarms::OVERLOAD),
            ups_low_battery: ups.ups_low_battery,
        }
    }

    /// Returns whether a value other than a measurement differs from `earlier`. The
    /// measurements are the charge, the runtime, the load, the real power, and the voltages.
    #[must_use]
    pub fn differs_beyond_measurements(&self, earlier: &Self) -> bool {
        self.without_measurements() != earlier.without_measurements()
    }

    fn without_measurements(&self) -> Self {
        Self {
            battery_charge: None,
            battery_voltage: None,
            runtime: None,
            load: None,
            real_power: None,
            // The source changes when the real power appears or disappears.
            real_power_source: None,
            input_voltage: None,
            output_voltage: None,
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mqtt::testing;

    #[test]
    fn the_message_has_every_reading() {
        let message = StateMessage::new(&testing::snapshot().state, State::Online);

        insta::assert_json_snapshot!(message);
    }

    #[test]
    fn a_value_that_the_ups_does_not_report_is_null() {
        let mut ups = testing::snapshot().state;
        ups.runtime = None;

        let message = serde_json::to_value(StateMessage::new(&ups, State::Online)).unwrap();

        assert!(message["runtime"].is_null());
    }

    #[test]
    fn a_change_to_a_measurement_alone_does_not_differ_beyond_measurements() {
        let ups = testing::snapshot().state;
        let before = StateMessage::new(&ups, State::Online);
        let differs = |change: fn(&mut UpsState), policy| {
            let mut changed = ups.clone();
            change(&mut changed);
            StateMessage::new(&changed, policy).differs_beyond_measurements(&before)
        };

        assert!(differs(
            |ups| ups.power_source = PowerSource::Battery,
            State::Online
        ));
        assert!(differs(|_| {}, State::ShuttingDown));
        assert!(differs(
            |ups| ups.beeper_enabled = Some(false),
            State::Online
        ));
        assert!(!differs(|ups| ups.runtime = None, State::Online));
        assert!(!differs(|ups| ups.input_voltage = None, State::Online));
        assert!(!differs(|ups| ups.real_power = None, State::Online));
    }
}

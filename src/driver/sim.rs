//! A driver that replays a scenario instead of reading a UPS.
//!
//! A scenario is a TOML file with one `[[step]]` table for each change:
//!
//! ```toml
//! [[step]]
//! at = "0s"
//! power_source = "battery"
//! runtime = "10m"
//!
//! [[step]]
//! at = "30s"
//! runtime = "280s"
//! ```
//!
//! A step changes only the readings that it sets. Before the first step, the simulated UPS is on
//! mains and every optional reading is `None`.

use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;

use super::{Driver, DriverError};
use crate::model::{
    Alarms, Capabilities, ChargeState, Command, DeviceIdentity, Load, Percent, PowerSource,
    UpsState, Volts,
};

/// A timeline of changes to a simulated UPS.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    #[serde(rename = "step")]
    steps: Vec<Step>,
}

impl FromStr for Scenario {
    type Err = toml::de::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        toml::from_str(text)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    /// When the step applies, measured from the start of the scenario.
    #[serde(with = "humantime_serde")]
    at: Duration,
    /// `true` makes the UPS stop responding, and `false` makes it respond again.
    lost: Option<bool>,
    power_source: Option<PowerSource>,
    charge_state: Option<ChargeState>,
    ups_low_battery: Option<bool>,
    battery_charge: Option<Percent>,
    #[serde(default, with = "humantime_serde")]
    runtime: Option<Duration>,
    battery_voltage: Option<Volts>,
    load: Option<Load>,
    input_voltage: Option<Volts>,
    output_voltage: Option<Volts>,
}

/// A driver that replays a [`Scenario`].
pub struct SimDriver<C> {
    identity: DeviceIdentity,
    steps: std::vec::IntoIter<Step>,
    next: Option<Step>,
    state: UpsState,
    lost: bool,
    /// Whether a step of the scenario sets the runtime.
    reports_runtime: bool,
    clock: C,
}

impl<C: FnMut() -> Duration + Send> SimDriver<C> {
    /// Builds a driver that replays `scenario`. `clock` returns the time since the scenario
    /// started.
    ///
    /// The driver thread opens a new driver after a failed read. Give every driver for one
    /// scenario a clock with the same start, so that a new driver continues the scenario.
    pub fn new(scenario: Scenario, clock: C) -> Self {
        let mut steps = scenario.steps;
        steps.sort_by_key(|step| step.at);
        let reports_runtime = steps.iter().any(|step| step.runtime.is_some());
        let mut steps = steps.into_iter();
        Self {
            identity: DeviceIdentity {
                vendor_id: 0,
                product_id: 0,
                model: "Simulated UPS".to_owned(),
                serial: None,
            },
            next: steps.next(),
            steps,
            state: UpsState {
                power_source: PowerSource::Mains,
                charge_state: ChargeState::Resting,
                ups_low_battery: false,
                alarms: Alarms::empty(),
                battery_charge: None,
                runtime: None,
                battery_voltage: None,
                load: None,
                real_power: None,
                nominal_real_power: None,
                input_voltage: None,
                output_voltage: None,
                low_transfer_voltage: None,
                high_transfer_voltage: None,
                self_test_result: None,
                beeper_enabled: None,
            },
            lost: false,
            reports_runtime,
            clock,
        }
    }

    /// Applies every step that is due, then returns `Disconnected` if the simulated UPS is lost.
    fn advance(&mut self) -> Result<(), DriverError> {
        let now = (self.clock)();
        while let Some(step) = self.next.take_if(|step| step.at <= now) {
            self.apply(&step);
            self.next = self.steps.next();
        }
        if self.lost {
            Err(DriverError::Disconnected)
        } else {
            Ok(())
        }
    }

    fn apply(&mut self, step: &Step) {
        let state = &mut self.state;
        self.lost = step.lost.unwrap_or(self.lost);
        state.power_source = step.power_source.unwrap_or(state.power_source);
        state.charge_state = step.charge_state.unwrap_or(state.charge_state);
        state.ups_low_battery = step.ups_low_battery.unwrap_or(state.ups_low_battery);
        state.battery_charge = step.battery_charge.or(state.battery_charge);
        state.runtime = step.runtime.or(state.runtime);
        state.battery_voltage = step.battery_voltage.or(state.battery_voltage);
        state.load = step.load.or(state.load);
        state.input_voltage = step.input_voltage.or(state.input_voltage);
        state.output_voltage = step.output_voltage.or(state.output_voltage);
    }
}

impl<C: FnMut() -> Duration + Send> Driver for SimDriver<C> {
    fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    fn read(&mut self) -> Result<UpsState, DriverError> {
        self.advance()?;
        Ok(self.state.clone())
    }

    /// Accepts every command. A beeper command changes the simulated UPS's beeper reading until
    /// the driver thread reopens the driver.
    fn command(&mut self, command: Command) -> Result<(), DriverError> {
        self.advance()?;
        if let Command::Beeper(enabled) = command {
            self.state.beeper_enabled = Some(enabled);
        }
        Ok(())
    }

    /// Returns the capabilities of a simulated UPS, which accepts the outlet command and reports
    /// its runtime if a step of the scenario sets one.
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_cut_outlets: true,
            reports_runtime: self.reports_runtime,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    const OUTAGE: &str = r#"
        [[step]]
        at = "0s"
        power_source = "battery"
        charge_state = "discharging"
        battery_charge = 100
        runtime = "10m"

        [[step]]
        at = "30s"
        runtime = "280s"
    "#;

    /// Builds a driver for `scenario`, and a handle that sets the scenario time in seconds.
    fn driver(scenario: &str) -> (impl Driver, Arc<AtomicU64>) {
        let seconds = Arc::new(AtomicU64::new(0));
        let clock = {
            let seconds = Arc::clone(&seconds);
            move || Duration::from_secs(seconds.load(Ordering::Relaxed))
        };
        (SimDriver::new(scenario.parse().unwrap(), clock), seconds)
    }

    #[test]
    fn a_step_applies_once_the_clock_reaches_its_time() {
        let (mut driver, seconds) = driver(OUTAGE);

        seconds.store(29, Ordering::Relaxed);
        let before = driver.read().unwrap();
        seconds.store(30, Ordering::Relaxed);
        let after = driver.read().unwrap();

        assert_eq!(before.runtime, Some(Duration::from_secs(600)));
        assert_eq!(after.runtime, Some(Duration::from_secs(280)));
    }

    #[test]
    fn a_step_changes_only_the_readings_that_it_sets() {
        let (mut driver, seconds) = driver(OUTAGE);

        seconds.store(30, Ordering::Relaxed);
        let state = driver.read().unwrap();

        assert_eq!(state.power_source, PowerSource::Battery);
        assert_eq!(state.battery_charge, Some(Percent::new(100.0).unwrap()));
        assert_eq!(state.load, None);
    }

    #[test]
    fn the_driver_sorts_steps_by_time() {
        let (mut driver, seconds) = driver(
            r#"
            [[step]]
            at = "30s"
            power_source = "mains"

            [[step]]
            at = "0s"
            power_source = "battery"
            "#,
        );

        let first = driver.read().unwrap();
        seconds.store(30, Ordering::Relaxed);
        let second = driver.read().unwrap();

        assert_eq!(first.power_source, PowerSource::Battery);
        assert_eq!(second.power_source, PowerSource::Mains);
    }

    #[test]
    fn reads_fail_while_the_ups_is_lost() {
        let (mut driver, seconds) = driver(
            r#"
            [[step]]
            at = "10s"
            lost = true

            [[step]]
            at = "20s"
            lost = false
            "#,
        );

        assert!(driver.read().is_ok());
        seconds.store(10, Ordering::Relaxed);
        assert!(matches!(driver.read(), Err(DriverError::Disconnected)));
        seconds.store(20, Ordering::Relaxed);
        assert!(driver.read().is_ok());
    }

    #[test]
    fn a_beeper_command_changes_the_beeper_reading() {
        let (mut driver, _) = driver(OUTAGE);

        driver.command(Command::Beeper(false)).unwrap();

        assert_eq!(driver.read().unwrap().beeper_enabled, Some(false));
    }

    #[test]
    fn parsing_rejects_a_scenario_with_an_out_of_range_reading() {
        let error = r#"
            [[step]]
            at = "0s"
            battery_charge = 140
        "#
        .parse::<Scenario>()
        .unwrap_err();

        assert!(
            error.message().contains("140 is not a valid percentage"),
            "{error}"
        );
    }
}

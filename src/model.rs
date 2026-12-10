//! The typed description of a UPS that every other part of brownout shares.
//!
//! Drivers produce these types, and the policy, gRPC, MQTT, and metrics consume them.

use std::fmt;
use std::time::{Duration, SystemTime};

use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The error that a unit type returns when a value is outside the unit's range.
#[derive(Debug, Clone, Copy, PartialEq, Error)]
#[error("{value} is not a valid {unit}: expected {expected}")]
pub struct OutOfRange {
    value: f64,
    unit: &'static str,
    expected: &'static str,
}

/// A share of a whole, from 0 to 100. Battery charge is a `Percent`.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Deserialize)]
#[serde(try_from = "f64")]
pub struct Percent(f64);

impl Percent {
    /// Builds a percentage.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfRange`] unless `value` is between 0 and 100 inclusive. NaN is out of range.
    pub fn new(value: f64) -> Result<Self, OutOfRange> {
        if (0.0..=100.0).contains(&value) {
            Ok(Self(value))
        } else {
            Err(OutOfRange {
                value,
                unit: "percentage",
                expected: "0 to 100",
            })
        }
    }

    #[must_use]
    pub fn get(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for Percent {
    type Error = OutOfRange;

    fn try_from(value: f64) -> Result<Self, OutOfRange> {
        Self::new(value)
    }
}

/// Defines a unit whose values are finite and zero or greater.
macro_rules! non_negative_unit {
    ($(#[$doc:meta])* $name:ident, $unit:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Deserialize)]
        #[serde(try_from = "f64")]
        pub struct $name(f64);

        impl $name {
            /// Builds a value of this unit.
            ///
            /// # Errors
            ///
            /// Returns [`OutOfRange`] if `value` is negative, infinite, or NaN.
            pub fn new(value: f64) -> Result<Self, OutOfRange> {
                if value.is_finite() && value >= 0.0 {
                    Ok(Self(value))
                } else {
                    Err(OutOfRange {
                        value,
                        unit: $unit,
                        expected: "a finite number, zero or greater",
                    })
                }
            }

            #[must_use]
            pub fn get(self) -> f64 {
                self.0
            }
        }

        impl TryFrom<f64> for $name {
            type Error = OutOfRange;

            fn try_from(value: f64) -> Result<Self, OutOfRange> {
                Self::new(value)
            }
        }
    };
}

non_negative_unit!(
    /// Output load as a percentage of the UPS's rated capacity. An overloaded UPS reports more
    /// than 100, so this type accepts any value of zero or greater.
    Load,
    "load"
);
non_negative_unit!(
    /// An electric potential in volts.
    Volts,
    "voltage"
);
non_negative_unit!(
    /// Real power in watts.
    Watts,
    "power"
);

/// Where the UPS's output power comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerSource {
    Mains,
    Battery,
    Bypass,
}

/// What the battery is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeState {
    Charging,
    Discharging,
    Resting,
}

bitflags! {
    /// Alarm conditions that the UPS reports.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Alarms: u8 {
        const REPLACE_BATTERY = 1;
        const OVERLOAD = 1 << 1;
    }
}

/// The outcome of the UPS's most recent battery self-test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfTestResult {
    Passed,
    Warning,
    Failed,
    Aborted,
    InProgress,
    NotRun,
}

/// How brownout learned a real power value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealPowerSource {
    /// The UPS reported it.
    Measured,
    /// brownout computed it from the load and the UPS's nominal real power.
    Estimated,
}

impl RealPowerSource {
    /// Returns `measured` or `estimated`, which is how every output spells the source.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Estimated => "estimated",
        }
    }
}

/// The real power that the UPS delivers, and whether the UPS measured it or brownout estimated it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RealPower {
    pub watts: Watts,
    pub source: RealPowerSource,
}

impl RealPower {
    /// Estimates real power for a UPS that doesn't report it.
    #[must_use]
    pub fn estimate(load: Load, nominal: Watts) -> Self {
        Self {
            // A huge load can overflow the product to infinity, which `Watts` doesn't allow.
            // Multiply before dividing so that a whole-number result is exact. 55 * 900 / 100 is
            // 495, but 0.55 * 900 is 495.00000000000006.
            watts: Watts((load.get() * nominal.get() / 100.0).min(f64::MAX)),
            source: RealPowerSource::Estimated,
        }
    }
}

/// One set of readings from a UPS.
///
/// A reading is `None` when the UPS doesn't report it. UPS models differ in what they report.
#[derive(Debug, Clone, PartialEq)]
pub struct UpsState {
    pub power_source: PowerSource,
    pub charge_state: ChargeState,
    /// The UPS's own low-battery flag. The shutdown policy ignores it, because some UPSes
    /// set it wrongly.
    pub ups_low_battery: bool,
    pub alarms: Alarms,
    pub battery_charge: Option<Percent>,
    /// How long the UPS estimates it can power the present load on battery.
    pub runtime: Option<Duration>,
    pub battery_voltage: Option<Volts>,
    pub load: Option<Load>,
    pub real_power: Option<RealPower>,
    pub nominal_real_power: Option<Watts>,
    pub input_voltage: Option<Volts>,
    pub output_voltage: Option<Volts>,
    /// Input voltage below which the UPS switches to battery.
    pub low_transfer_voltage: Option<Volts>,
    /// Input voltage above which the UPS switches to battery.
    pub high_transfer_voltage: Option<Volts>,
    pub self_test_result: Option<SelfTestResult>,
    pub beeper_enabled: Option<bool>,
}

/// What a UPS reports and what it can do. The server checks these instead of a reading, because a
/// UPS that reports its runtime can still omit it from one reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Whether the UPS accepts the outlet command, [`Command::ShutdownReturn`]. When it's
    /// `false`, the UPS keeps powering the hosts after they shut down, until mains returns or the
    /// battery runs out.
    pub can_cut_outlets: bool,
    /// Whether the UPS reports its runtime on battery.
    pub reports_runtime: bool,
}

/// The USB IDs, model, and serial number that identify one physical UPS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceIdentity {
    pub vendor_id: u16,
    pub product_id: u16,
    pub model: String,
    /// `None` when the UPS doesn't report a serial number.
    pub serial: Option<String>,
}

impl fmt::Display for DeviceIdentity {
    /// Writes the identity as, for example, `0764:0501 CP1500PFCLCD (serial ABC123)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04x}:{:04x} {}",
            self.vendor_id, self.product_id, self.model
        )?;
        match &self.serial {
            Some(serial) => write!(f, " (serial {serial})"),
            None => write!(f, " (no serial)"),
        }
    }
}

/// A UPS's state at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub at: SystemTime,
    pub identity: DeviceIdentity,
    pub state: UpsState,
}

/// What a driver last learned about its UPS.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    /// The driver read the UPS, and this is its state.
    Live(Snapshot),
    /// The UPS stopped responding at `since`. `last` is the last snapshot that the driver read
    /// before `since`, or `None` if the driver has never read the UPS.
    Lost {
        since: SystemTime,
        last: Option<Snapshot>,
    },
}

impl Reading {
    /// Returns the latest snapshot that the driver read, or `None` if the driver has never read
    /// the UPS.
    #[must_use]
    pub fn snapshot(&self) -> Option<&Snapshot> {
        match self {
            Self::Live(snapshot) => Some(snapshot),
            Self::Lost { last, .. } => last.as_ref(),
        }
    }
}

/// Which battery self-test to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryTest {
    Quick,
    Deep,
}

/// A command that a driver can send to a UPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    BatteryTest(BatteryTest),
    /// Cut power to the outlets after `delay`, and restore it when mains power returns.
    ShutdownReturn {
        delay: Duration,
    },
    Beeper(bool),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_accepts_its_bounds() {
        assert_eq!(Percent::new(0.0).unwrap().get(), 0.0);
        assert_eq!(Percent::new(100.0).unwrap().get(), 100.0);
    }

    #[test]
    fn percent_rejects_values_outside_0_to_100() {
        for value in [-0.1, 100.1, f64::NAN, f64::INFINITY] {
            assert!(Percent::new(value).is_err(), "{value} was accepted");
        }
    }

    #[test]
    fn load_accepts_an_overloaded_ups() {
        assert_eq!(Load::new(112.0).unwrap().get(), 112.0);
    }

    #[test]
    fn non_negative_units_reject_negative_and_non_finite_values() {
        for value in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(Volts::new(value).is_err(), "{value} was accepted");
        }
    }

    #[test]
    fn out_of_range_error_says_what_was_expected() {
        let error = Percent::new(140.0).unwrap_err();
        assert_eq!(
            error.to_string(),
            "140 is not a valid percentage: expected 0 to 100"
        );
    }

    #[test]
    fn estimated_real_power_is_load_times_nominal() {
        let power = RealPower::estimate(Load::new(50.0).unwrap(), Watts::new(900.0).unwrap());
        assert_eq!(power.watts.get(), 450.0);
        assert_eq!(power.source, RealPowerSource::Estimated);
    }

    #[test]
    fn estimated_real_power_is_exact_when_it_is_a_whole_number_of_watts() {
        let power = RealPower::estimate(Load::new(55.0).unwrap(), Watts::new(900.0).unwrap());
        assert_eq!(power.watts.get(), 495.0);
    }
}

//! Parses a HID report descriptor to find the fields that brownout reads, and converts between
//! report bytes and values.
//!
//! A UPS describes its feature reports in a report descriptor. Each field in a report has a
//! usage, such as `RemainingCapacity`, and is nested inside collections, such as `PowerSummary`.
//! The USB HID Power Device Class defines the usages.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hidreport::{Field, Report, ReportDescriptor, VariableField};
use hut::{AsUsage, BatterySystem, Power};
use thiserror::Error;

use super::quirk::Fix;

use crate::model::{
    Alarms, ChargeState, Load, Percent, PowerSource, RealPower, RealPowerSource, SelfTestResult,
    UpsState, Volts, Watts,
};

/// The HID unit code for volts.
const VOLT: u32 = 0x00F0_D121;
/// The HID unit code for watts.
const WATT: u32 = 0x0000_D121;

/// The feature reports that a driver read in one poll. The key is the report ID, and the first
/// byte of each report is also its ID.
pub type Reports = BTreeMap<u8, Vec<u8>>;

/// A value that brownout reads from a UPS or writes to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    AcPresent,
    Charging,
    Discharging,
    BelowRemainingCapacityLimit,
    RemainingTimeLimitExpired,
    NeedReplacement,
    Overload,
    RemainingCapacity,
    RunTimeToEmpty,
    BatteryVoltage,
    InputVoltage,
    OutputVoltage,
    PercentLoad,
    ActivePower,
    ConfigActivePower,
    LowVoltageTransfer,
    HighVoltageTransfer,
    Test,
    AudibleAlarmControl,
    DelayBeforeShutdown,
}

impl Key {
    const ALL: [Self; 20] = [
        Self::AcPresent,
        Self::Charging,
        Self::Discharging,
        Self::BelowRemainingCapacityLimit,
        Self::RemainingTimeLimitExpired,
        Self::NeedReplacement,
        Self::Overload,
        Self::RemainingCapacity,
        Self::RunTimeToEmpty,
        Self::BatteryVoltage,
        Self::InputVoltage,
        Self::OutputVoltage,
        Self::PercentLoad,
        Self::ActivePower,
        Self::ConfigActivePower,
        Self::LowVoltageTransfer,
        Self::HighVoltageTransfer,
        Self::Test,
        Self::AudibleAlarmControl,
        Self::DelayBeforeShutdown,
    ];

    /// Returns the usage of this value's field, and the collections that brownout prefers for the
    /// field, with the most preferred collection first.
    ///
    /// A `Voltage` field must be in one of the listed collections, because a UPS uses that one
    /// usage for its input, its output, and its battery. Any other field may be in an unlisted
    /// collection. For those fields, the list only decides which field brownout uses when several
    /// fields have the usage, such as the shutdown delay of the whole UPS and the shutdown delay
    /// of one outlet.
    fn usage(self) -> (u32, &'static [Power]) {
        match self {
            Self::AcPresent => (BatterySystem::ACPresent.usage_value(), &[]),
            Self::Charging => (BatterySystem::Charging.usage_value(), &[]),
            Self::Discharging => (BatterySystem::Discharging.usage_value(), &[]),
            Self::BelowRemainingCapacityLimit => (
                BatterySystem::BelowRemainingCapacityLimit.usage_value(),
                &[],
            ),
            Self::RemainingTimeLimitExpired => {
                (BatterySystem::RemainingTimeLimitExpired.usage_value(), &[])
            }
            Self::NeedReplacement => (BatterySystem::NeedReplacement.usage_value(), &[]),
            Self::Overload => (Power::Overload.usage_value(), &[]),
            Self::RemainingCapacity => (BatterySystem::RemainingCapacity.usage_value(), &[]),
            Self::RunTimeToEmpty => (BatterySystem::RunTimeToEmpty.usage_value(), &[]),
            Self::BatteryVoltage => (
                Power::Voltage.usage_value(),
                &[Power::PowerSummary, Power::Battery, Power::BatterySystem],
            ),
            Self::InputVoltage => (Power::Voltage.usage_value(), &[Power::Input]),
            Self::OutputVoltage => (Power::Voltage.usage_value(), &[Power::Output]),
            Self::PercentLoad => (Power::PercentLoad.usage_value(), &[]),
            Self::ActivePower => (Power::ActivePower.usage_value(), &[]),
            Self::ConfigActivePower => (Power::ConfigActivePower.usage_value(), &[]),
            Self::LowVoltageTransfer => (Power::LowVoltageTransfer.usage_value(), &[]),
            Self::HighVoltageTransfer => (Power::HighVoltageTransfer.usage_value(), &[]),
            Self::Test => (
                Power::Test.usage_value(),
                &[Power::PowerSummary, Power::Output],
            ),
            Self::AudibleAlarmControl => (Power::AudibleAlarmControl.usage_value(), &[]),
            Self::DelayBeforeShutdown => (
                Power::DelayBeforeShutdown.usage_value(),
                &[Power::PowerSummary, Power::Output],
            ),
        }
    }

    /// Returns whether a poll reads this value. A poll skips the values that brownout only writes.
    fn is_polled(self) -> bool {
        self != Self::DelayBeforeShutdown
    }

    /// Returns whether the value is a quantity with a unit. The other values are flags and
    /// codes. The driver reads and writes them as the report stores them, because a descriptor
    /// often leaves the physical range or the exponent of an earlier field in effect for them.
    fn is_quantity(self) -> bool {
        !matches!(
            self,
            Self::AcPresent
                | Self::Charging
                | Self::Discharging
                | Self::BelowRemainingCapacityLimit
                | Self::RemainingTimeLimitExpired
                | Self::NeedReplacement
                | Self::Overload
                | Self::Test
                | Self::AudibleAlarmControl
        )
    }
}

/// Why brownout can't use a report descriptor.
#[derive(Debug, Error)]
pub enum LayoutError {
    #[error("can't parse the report descriptor")]
    Descriptor(#[source] hidreport::ParserError),
    #[error(
        "the device has no numbered feature report with `ACPresent` or `Discharging`, so brownout \
         can't read it as a UPS"
    )]
    NotAUps,
}

/// The reports of one poll don't have the flag that decides the power source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the UPS didn't report whether it has mains power")]
pub struct NoPowerStatus;

/// Why brownout can't write a value into a report.
#[derive(Debug, Clone, Copy, PartialEq, Error)]
pub enum WriteError {
    #[error(
        "{value} is {logical} in the field's units, but the field accepts only {minimum} to \
         {maximum}"
    )]
    OutOfRange {
        value: f64,
        logical: f64,
        minimum: i32,
        maximum: i32,
    },
    #[error("the report is shorter than the report descriptor says")]
    ShortReport,
}

/// One field of a feature report.
#[derive(Debug, Clone)]
pub struct Item {
    /// The ID of the report that has the field.
    pub report: u8,
    field: VariableField,
    /// Whether the field is a quantity with a unit, or a flag or code.
    is_quantity: bool,
    /// Whether the descriptor lets the host write the field.
    is_writable: bool,
}

impl Item {
    /// Returns the factor that converts the field's physical value to volts, watts, seconds, or
    /// percent.
    ///
    /// A HID descriptor expresses a volt or a watt in centimeters, grams, seconds, and amperes.
    /// The HID unit of voltage is cm²·g·s⁻³·A⁻¹, and the HID unit of power is cm²·g·s⁻³. The
    /// SI volt is m²·kg·s⁻³·A⁻¹ and the SI watt is m²·kg·s⁻³, so each is 10⁷ times larger than
    /// its HID unit. A unit exponent of 7 means whole volts or watts.
    fn unit_factor(&self) -> f64 {
        let exponent = self
            .field
            .unit_exponent
            .map_or(0, |exponent| i32::from(exponent.exponent()));
        let base = match self.field.unit.map(u32::from) {
            Some(VOLT | WATT) => 7,
            _ => 0,
        };

        10f64.powi(exponent - base)
    }

    /// Returns the logical range and the physical range of the field. When a descriptor omits the
    /// physical range, or sets both ends to zero, the physical range equals the logical range.
    fn ranges(&self) -> ((f64, f64), (f64, f64)) {
        let logical = (
            f64::from(i32::from(self.field.logical_minimum)),
            f64::from(i32::from(self.field.logical_maximum)),
        );
        let physical = match (self.field.physical_minimum, self.field.physical_maximum) {
            (Some(minimum), Some(maximum))
                if (i32::from(minimum), i32::from(maximum)) != (0, 0) =>
            {
                (f64::from(i32::from(minimum)), f64::from(i32::from(maximum)))
            }
            _ => logical,
        };

        (logical, physical)
    }

    /// Reads the field from `report`, in volts, watts, seconds, or percent. Returns `None` if the
    /// report is too short or has a different report ID.
    fn read(&self, report: &[u8]) -> Option<f64> {
        if !self.fits(report) {
            return None;
        }
        let value = self.field.extract(report).ok()?;
        let raw = if value.is_signed() {
            f64::from(i32::from(value))
        } else {
            f64::from(u32::from(value))
        };

        if !self.is_quantity {
            return Some(raw);
        }

        let ((logical_minimum, logical_maximum), (physical_minimum, physical_maximum)) =
            self.ranges();
        let span = logical_maximum - logical_minimum;
        let physical = if span == 0.0 {
            raw
        } else {
            (raw - logical_minimum) * (physical_maximum - physical_minimum) / span
                + physical_minimum
        };

        Some(physical * self.unit_factor())
    }

    /// Writes `value`, in the same units that [`Item::read`] returns, into the field's bits of
    /// `report`.
    fn write(&self, value: f64, report: &mut [u8]) -> Result<(), WriteError> {
        if !self.fits(report) {
            return Err(WriteError::ShortReport);
        }
        let ((logical_minimum, logical_maximum), (physical_minimum, physical_maximum)) =
            self.ranges();
        let physical = value / self.unit_factor();
        let span = physical_maximum - physical_minimum;
        let logical = if self.is_quantity {
            let logical = if span == 0.0 {
                physical
            } else {
                (physical - physical_minimum) * (logical_maximum - logical_minimum) / span
                    + logical_minimum
            };
            // The only quantity that brownout writes is a delay, and one step of the field can
            // be a whole minute. Because the driver rounds up, the UPS waits at least the
            // requested delay. Subtracting 1e-6 first stops floating-point error in the division
            // from rounding an exact step up to the next one. Adding zero turns a negative zero
            // into zero.
            (logical - 1e-6).ceil() + 0.0
        } else {
            value.round()
        };
        if !(logical_minimum..=logical_maximum).contains(&logical) {
            return Err(WriteError::OutOfRange {
                value,
                logical,
                minimum: i32::from(self.field.logical_minimum),
                maximum: i32::from(self.field.logical_maximum),
            });
        }

        #[expect(
            clippy::cast_possible_truncation,
            reason = "the value is inside the field's logical range, which is an `i32` range"
        )]
        let logical = logical as i32;
        // A report stores a negative value in two's complement, with the least significant bit
        // first.
        for (index, bit) in self.field.bits.clone().enumerate() {
            let mask = 1 << (bit % 8);
            if (logical >> index) & 1 == 1 {
                report[bit / 8] |= mask;
            } else {
                report[bit / 8] &= !mask;
            }
        }

        Ok(())
    }

    /// Returns whether `report` has every bit of the field. `hidreport` panics on a report that
    /// is too short.
    fn fits(&self, report: &[u8]) -> bool {
        self.field.bits.end <= report.len() * 8
    }
}

/// Where each value is in a UPS's feature reports.
#[derive(Debug, Clone)]
pub struct Layout {
    items: BTreeMap<Key, Item>,
    /// The length of each feature report in bytes, including its ID byte.
    lengths: BTreeMap<u8, usize>,
    /// The factor that a quirk multiplies each reading by.
    factors: BTreeMap<Key, f64>,
}

impl Layout {
    /// Finds the values in a report descriptor. A UPS reports only some values, so the layout
    /// contains only the values that its descriptor describes.
    ///
    /// # Errors
    ///
    /// Returns [`LayoutError`] if `descriptor` isn't a valid report descriptor, or if it describes
    /// a device that isn't a UPS.
    pub fn parse(descriptor: &[u8]) -> Result<Self, LayoutError> {
        let parse = |descriptor: &[u8]| {
            ReportDescriptor::try_from(descriptor).map_err(LayoutError::Descriptor)
        };
        // `hidreport` drops the usage of a constant field, so parsing the descriptor unchanged
        // returns only the fields that the host can write.
        let writable = parse(descriptor)?;
        let readable = parse(&constants_as_data(descriptor))?;

        let lengths = report_lengths(&readable);
        let writable_fields = variable_fields(&writable);
        let readable_fields = variable_fields(&readable);
        let items: BTreeMap<Key, Item> = Key::ALL
            .into_iter()
            .filter_map(|key| {
                // A UPS can have two fields with the same usage, such as a writable delay and a
                // read-only countdown. The driver sends commands to the writable field, so that
                // field comes first.
                let writable = find(&writable_fields, key);
                let (report, field) = writable.or_else(|| find(&readable_fields, key))?;
                Some((
                    key,
                    Item {
                        report,
                        field: field.clone(),
                        is_quantity: key.is_quantity(),
                        is_writable: writable.is_some(),
                    },
                ))
            })
            .collect();
        if !items.contains_key(&Key::AcPresent) && !items.contains_key(&Key::Discharging) {
            return Err(LayoutError::NotAUps);
        }

        Ok(Self {
            items,
            lengths,
            factors: BTreeMap::new(),
        })
    }

    /// Returns a layout that applies a quirk's `fixes` to the values it reads.
    #[must_use]
    pub fn with_fixes(mut self, fixes: &[Fix]) -> Self {
        for fix in fixes {
            match *fix {
                Fix::Scale { factor, .. } => {
                    self.factors.insert(fix.key(), factor.get());
                }
            }
        }

        self
    }

    /// Returns the ID and the length in bytes of each report that a poll reads.
    pub fn polled_reports(&self) -> impl Iterator<Item = (u8, usize)> {
        let ids: BTreeSet<u8> = self
            .items
            .iter()
            .filter(|(key, _)| key.is_polled())
            .map(|(_, item)| item.report)
            .collect();

        ids.into_iter().map(|id| (id, self.lengths[&id]))
    }

    /// Returns the ID and the length in bytes of the report that has `key`, or `None` if the UPS
    /// has no writable field for `key`.
    #[must_use]
    pub fn writable_report(&self, key: Key) -> Option<(u8, usize)> {
        let id = self.items.get(&key).filter(|item| item.is_writable)?.report;

        Some((id, self.lengths[&id]))
    }

    /// Writes `value` into `report`, which must be the report that [`Layout::writable_report`]
    /// returns for `key`.
    ///
    /// # Errors
    ///
    /// Returns [`WriteError`] if the field doesn't accept `value`, or if `report` is too short.
    ///
    /// # Panics
    ///
    /// Panics if the UPS doesn't have `key`.
    pub fn write(&self, key: Key, value: f64, report: &mut [u8]) -> Result<(), WriteError> {
        self.items[&key].write(value, report)
    }

    /// Reads one value from the reports of a poll.
    fn value(&self, key: Key, reports: &Reports) -> Option<f64> {
        let item = self.items.get(&key)?;

        let value = item.read(reports.get(&item.report)?)?;

        Some(match self.factors.get(&key) {
            // Rounding to a millivolt removes the error of the multiplication, so that 13.6 V
            // times 1.5 is 20.4 V.
            Some(factor) => (value * factor * 1000.0).round() / 1000.0,
            None => value,
        })
    }

    /// Builds the UPS's state from the reports of one poll.
    ///
    /// # Errors
    ///
    /// Returns [`NoPowerStatus`] if `reports` doesn't have the flag that decides the power source.
    /// That flag is `ACPresent`, or `Discharging` for a UPS without `ACPresent`.
    pub fn decode(&self, reports: &Reports) -> Result<UpsState, NoPowerStatus> {
        let value = |key| self.value(key, reports);
        let flag = |key| value(key).map(|value| value != 0.0);
        let is_set = |key| flag(key) == Some(true);
        let volts = |key| value(key).and_then(|volts| Volts::new(volts).ok());

        // A UPS that boosts a low input voltage reports both flags, and is still on mains. So
        // brownout reads the power source from `Discharging` only when the UPS has no `ACPresent`.
        let decides = if self.items.contains_key(&Key::AcPresent) {
            Key::AcPresent
        } else {
            Key::Discharging
        };
        let on_mains = flag(decides).ok_or(NoPowerStatus)? == (decides == Key::AcPresent);
        let power_source = if on_mains {
            PowerSource::Mains
        } else {
            PowerSource::Battery
        };
        let charge_state = if is_set(Key::Charging) {
            ChargeState::Charging
        } else if is_set(Key::Discharging) {
            ChargeState::Discharging
        } else {
            ChargeState::Resting
        };
        let mut alarms = Alarms::empty();
        alarms.set(Alarms::REPLACE_BATTERY, is_set(Key::NeedReplacement));
        alarms.set(Alarms::OVERLOAD, is_set(Key::Overload));

        let load = value(Key::PercentLoad).and_then(|load| Load::new(load).ok());
        let nominal_real_power =
            value(Key::ConfigActivePower).and_then(|watts| Watts::new(watts).ok());
        let measured = value(Key::ActivePower)
            .and_then(|watts| Watts::new(watts).ok())
            .map(|watts| RealPower {
                watts,
                source: RealPowerSource::Measured,
            });
        let estimated = || Some(RealPower::estimate(load?, nominal_real_power?));

        Ok(UpsState {
            power_source,
            charge_state,
            ups_low_battery: is_set(Key::BelowRemainingCapacityLimit)
                || is_set(Key::RemainingTimeLimitExpired),
            alarms,
            battery_charge: value(Key::RemainingCapacity)
                .and_then(|charge| Percent::new(charge).ok()),
            runtime: value(Key::RunTimeToEmpty)
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
            battery_voltage: volts(Key::BatteryVoltage),
            load,
            real_power: measured.or_else(estimated),
            nominal_real_power,
            input_voltage: volts(Key::InputVoltage),
            output_voltage: volts(Key::OutputVoltage),
            low_transfer_voltage: volts(Key::LowVoltageTransfer),
            high_transfer_voltage: volts(Key::HighVoltageTransfer),
            self_test_result: value(Key::Test).and_then(self_test_result),
            beeper_enabled: value(Key::AudibleAlarmControl)
                .map(|control| control == BEEPER_ENABLED),
        })
    }
}

/// Returns `descriptor` with the constant flag cleared on each feature field that has a usage.
///
/// Some UPSes set the constant flag on the fields that the host can only read, such as the
/// status flags and the voltages. `hidreport` treats a constant field as padding and drops its
/// usage. This function leaves the flag set on padding, which has no usage.
fn constants_as_data(descriptor: &[u8]) -> Vec<u8> {
    /// The prefix byte of a long item, which has its data size in the next byte.
    const LONG_ITEM: u8 = 0xFE;
    /// The tag of a feature item, in the high four bits of the prefix byte.
    const FEATURE: u8 = 0xB;
    const MAIN: u8 = 0;
    const LOCAL: u8 = 2;
    /// The flag that makes a main item a constant.
    const CONSTANT: u8 = 1;

    let mut descriptor = descriptor.to_vec();
    let mut has_usage = false;
    let mut index = 0;
    while index < descriptor.len() {
        let prefix = descriptor[index];
        if prefix == LONG_ITEM {
            let size = descriptor.get(index + 1).copied().unwrap_or(0);
            index += 3 + usize::from(size);
            continue;
        }
        let size = match prefix & 0b11 {
            3 => 4,
            size => usize::from(size),
        };
        let (tag, kind) = (prefix >> 4, (prefix >> 2) & 0b11);

        match kind {
            // Tags 0 to 2 are usage, usage minimum, and usage maximum.
            LOCAL if tag <= 2 => has_usage = true,
            MAIN => {
                if tag == FEATURE
                    && has_usage
                    && let Some(flags) = descriptor.get_mut(index + 1).filter(|_| size > 0)
                {
                    *flags &= !CONSTANT;
                }
                // A usage applies only to the next main item.
                has_usage = false;
            }
            _ => {}
        }
        index += 1 + size;
    }

    descriptor
}

/// Maps the ID of each feature report that `descriptor` describes to the report's length in
/// bytes. The length includes the ID byte.
///
/// # Errors
///
/// Returns [`LayoutError::Descriptor`] if `descriptor` isn't a valid report descriptor.
pub fn feature_report_lengths(descriptor: &[u8]) -> Result<BTreeMap<u8, usize>, LayoutError> {
    let descriptor = ReportDescriptor::try_from(descriptor).map_err(LayoutError::Descriptor)?;

    Ok(report_lengths(&descriptor))
}

fn report_lengths(descriptor: &ReportDescriptor) -> BTreeMap<u8, usize> {
    descriptor
        .feature_reports()
        .iter()
        // Skips a report without an ID. A UPS has many reports, so it gives each one an ID.
        .filter_map(|report| {
            Some((
                u8::from(report.report_id().as_ref()?),
                report.size_in_bytes(),
            ))
        })
        .collect()
}

/// The `AudibleAlarmControl` value that turns the beeper off.
pub const BEEPER_DISABLED: f64 = 1.0;
/// The `AudibleAlarmControl` value that turns the beeper on.
pub const BEEPER_ENABLED: f64 = 2.0;
/// The `Test` value that starts a quick battery test.
pub const TEST_QUICK: f64 = 1.0;
/// The `Test` value that starts a deep battery test.
pub const TEST_DEEP: f64 = 2.0;

/// Converts the value that a UPS returns for `Test` to the result of its last battery test.
fn self_test_result(value: f64) -> Option<SelfTestResult> {
    [
        (1.0, SelfTestResult::Passed),
        (2.0, SelfTestResult::Warning),
        (3.0, SelfTestResult::Failed),
        (4.0, SelfTestResult::Aborted),
        (5.0, SelfTestResult::InProgress),
        (6.0, SelfTestResult::NotRun),
    ]
    .into_iter()
    // The codes are whole numbers.
    .find(|(code, _)| (code - value).abs() < 0.5)
    .map(|(_, result)| result)
}

/// Returns every feature-report field that has a usage and that `hidreport` can read, paired
/// with the ID of its report. Skips reports without an ID.
fn variable_fields(descriptor: &ReportDescriptor) -> Vec<(u8, &VariableField)> {
    let mut fields = Vec::new();
    for report in descriptor.feature_reports() {
        let Some(id) = report.report_id() else {
            continue;
        };
        let id = u8::from(id);
        for field in report.fields() {
            // `hidreport` reads a field of at most 32 bits.
            if let Field::Variable(field) = field
                && (1..=32).contains(&field.bits.len())
            {
                fields.push((id, field));
            }
        }
    }

    fields
}

/// Finds the field for `key` among the fields of every feature report.
fn find<'a>(fields: &[(u8, &'a VariableField)], key: Key) -> Option<(u8, &'a VariableField)> {
    let (usage, collections) = key.usage();
    let has_usage = |field: &VariableField| u32::from(&field.usage) == usage;
    let is_inside = |field: &VariableField, collection: Power| {
        field
            .collections
            .iter()
            .flat_map(hidreport::Collection::usages)
            .any(|usage| u32::from(usage) == collection.usage_value())
    };

    let preferred = collections.iter().find_map(|collection| {
        fields
            .iter()
            .copied()
            .find(|(_, field)| has_usage(field) && is_inside(field, *collection))
    });
    if usage == Power::Voltage.usage_value() {
        return preferred;
    }

    preferred.or_else(|| fields.iter().copied().find(|(_, field)| has_usage(field)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::hid::testing;

    fn layout() -> Layout {
        Layout::parse(&testing::descriptor()).unwrap()
    }

    #[test]
    fn a_poll_reads_every_report_except_the_shutdown_delay_report() {
        let polled: Vec<(u8, usize)> = layout().polled_reports().collect();

        assert_eq!(
            polled,
            [
                (testing::CHARGE, 2),
                (testing::RUNTIME, 3),
                (testing::BATTERY_VOLTAGE, 3),
                (testing::STATUS, 2),
                (testing::INPUT_VOLTAGE, 3),
                (testing::OUTPUT_VOLTAGE, 3),
                (testing::LOAD, 2),
                (testing::NOMINAL_POWER, 3),
                (testing::TEST, 2),
                (testing::BEEPER, 2),
            ]
        );
    }

    #[test]
    fn decode_scales_each_value_to_its_unit() {
        let state = layout().decode(&testing::on_mains()).unwrap();

        assert_eq!(state.power_source, PowerSource::Mains);
        assert_eq!(state.charge_state, ChargeState::Charging);
        assert!(!state.ups_low_battery);
        assert_eq!(state.alarms, Alarms::empty());
        assert_eq!(state.battery_charge, Some(Percent::new(87.0).unwrap()));
        assert_eq!(state.runtime, Some(Duration::from_mins(25)));
        // The descriptor declares the battery voltage in units of 0.1 V.
        assert_eq!(state.battery_voltage, Some(Volts::new(27.3).unwrap()));
        assert_eq!(state.input_voltage, Some(Volts::new(121.0).unwrap()));
        assert_eq!(state.output_voltage, Some(Volts::new(120.0).unwrap()));
        assert_eq!(state.load, Some(Load::new(35.0).unwrap()));
        assert_eq!(state.nominal_real_power, Some(Watts::new(900.0).unwrap()));
        assert_eq!(state.self_test_result, Some(SelfTestResult::Passed));
        assert_eq!(state.beeper_enabled, Some(true));
    }

    #[test]
    fn decode_estimates_real_power_when_the_ups_reports_only_the_load() {
        let state = layout().decode(&testing::on_mains()).unwrap();

        assert_eq!(
            state.real_power,
            Some(RealPower::estimate(
                Load::new(35.0).unwrap(),
                Watts::new(900.0).unwrap()
            ))
        );
    }

    #[test]
    fn the_ups_is_on_battery_when_ac_is_absent() {
        let mut reports = testing::on_mains();
        reports.insert(
            testing::STATUS,
            vec![
                testing::STATUS,
                testing::DISCHARGING | testing::BELOW_CAPACITY_LIMIT | testing::NEED_REPLACEMENT,
            ],
        );

        let state = layout().decode(&reports).unwrap();

        assert_eq!(state.power_source, PowerSource::Battery);
        assert_eq!(state.charge_state, ChargeState::Discharging);
        assert!(state.ups_low_battery);
        assert_eq!(state.alarms, Alarms::REPLACE_BATTERY);
    }

    #[test]
    fn a_ups_that_discharges_with_ac_present_is_on_mains() {
        let mut reports = testing::on_mains();
        reports.insert(
            testing::STATUS,
            vec![testing::STATUS, testing::AC_PRESENT | testing::DISCHARGING],
        );

        let state = layout().decode(&reports).unwrap();

        assert_eq!(state.power_source, PowerSource::Mains);
    }

    #[test]
    fn a_ups_without_ac_present_is_on_battery_when_it_discharges() {
        let layout = Layout::parse(&testing::status_descriptor(0x45)).unwrap();
        let discharging = Reports::from([(1, vec![1, 1])]);
        let resting = Reports::from([(1, vec![1, 0])]);

        assert_eq!(
            layout.decode(&discharging).unwrap().power_source,
            PowerSource::Battery
        );
        assert_eq!(
            layout.decode(&resting).unwrap().power_source,
            PowerSource::Mains
        );
    }

    #[test]
    fn decode_ignores_an_earlier_field_s_physical_range_for_a_code() {
        let layout = Layout::parse(&testing::leaked_range_descriptor()).unwrap();
        let reports = Reports::from([(1, vec![1, 1]), (2, vec![2, 2])]);

        let state = layout.decode(&reports).unwrap();

        assert_eq!(state.beeper_enabled, Some(true));
    }

    #[test]
    fn decode_fails_without_the_status_report() {
        let mut reports = testing::on_mains();
        reports.remove(&testing::STATUS);

        assert_eq!(layout().decode(&reports), Err(NoPowerStatus));
    }

    #[test]
    fn a_missing_or_short_report_leaves_its_value_empty() {
        let mut reports = testing::on_mains();
        reports.remove(&testing::CHARGE);
        reports.insert(testing::RUNTIME, vec![testing::RUNTIME, 0xDC]);

        let state = layout().decode(&reports).unwrap();

        assert_eq!(state.battery_charge, None);
        assert_eq!(state.runtime, None);
    }

    #[test]
    fn a_value_outside_its_type_s_range_becomes_none() {
        let mut reports = testing::on_mains();
        reports.insert(testing::CHARGE, vec![testing::CHARGE, 101]);

        let state = layout().decode(&reports).unwrap();

        assert_eq!(state.battery_charge, None);
    }

    #[test]
    fn write_stores_a_value_in_the_field_s_bits() {
        let layout = layout();
        let (id, length) = layout.writable_report(Key::DelayBeforeShutdown).unwrap();
        let mut report = vec![id, 0xFF, 0xFF];

        layout
            .write(Key::DelayBeforeShutdown, 60.0, &mut report)
            .unwrap();

        assert_eq!(length, 3);
        assert_eq!(report, [testing::SHUTDOWN_DELAY, 60, 0]);
    }

    #[test]
    fn write_stores_a_negative_value_in_two_s_complement() {
        let layout = layout();
        let mut report = vec![testing::SHUTDOWN_DELAY, 0, 0];

        layout
            .write(Key::DelayBeforeShutdown, -1.0, &mut report)
            .unwrap();

        assert_eq!(report, [testing::SHUTDOWN_DELAY, 0xFF, 0xFF]);
    }

    #[test]
    fn write_rejects_a_value_outside_the_field_s_range() {
        let layout = layout();
        let mut report = vec![testing::SHUTDOWN_DELAY, 0, 0];

        let error = layout
            .write(Key::DelayBeforeShutdown, 40_000.0, &mut report)
            .unwrap_err();

        assert_eq!(
            error,
            WriteError::OutOfRange {
                value: 40_000.0,
                logical: 40_000.0,
                minimum: -32768,
                maximum: 32767,
            }
        );
    }

    #[test]
    fn write_changes_only_its_own_bits() {
        // The status report packs several one-bit fields into one byte.
        let item = &layout().items[&Key::Charging];
        let mut report = vec![testing::STATUS, testing::AC_PRESENT];

        item.write(1.0, &mut report).unwrap();

        assert_eq!(
            report,
            [testing::STATUS, testing::AC_PRESENT | testing::CHARGING]
        );
    }

    #[test]
    fn parse_reads_a_constant_field_that_has_a_usage() {
        // The flags byte follows the feature item's prefix. 0x03 sets the constant flag and
        // the variable flag.
        let mut descriptor = testing::status_descriptor(0xD0);
        let flags = descriptor.len() - 2;
        assert_eq!(descriptor[flags - 1..=flags], [0xB1, 0x02]);
        descriptor[flags] = 0x03;

        let layout = Layout::parse(&descriptor).unwrap();

        let state = layout.decode(&Reports::from([(1, vec![1, 1])])).unwrap();
        assert_eq!(state.power_source, PowerSource::Mains);
    }

    #[test]
    fn writable_report_returns_none_for_a_constant_field() {
        let mut descriptor = testing::status_descriptor(0xD0);
        let writable = Layout::parse(&descriptor).unwrap();
        let flags = descriptor.len() - 2;
        descriptor[flags] = 0x03;
        let constant = Layout::parse(&descriptor).unwrap();

        assert_eq!(writable.writable_report(Key::AcPresent), Some((1, 2)));
        assert_eq!(constant.writable_report(Key::AcPresent), None);
    }

    #[test]
    fn constants_as_data_leaves_padding_unchanged() {
        // The made-up UPS pads its status report with a three-bit constant that has no usage.
        let descriptor = testing::descriptor();

        assert_eq!(constants_as_data(&descriptor), descriptor);
    }

    #[test]
    fn parse_rejects_a_device_that_is_not_a_ups() {
        let error = Layout::parse(&testing::keyboard_descriptor()).unwrap_err();

        assert!(matches!(error, LayoutError::NotAUps));
    }

    #[test]
    fn parse_rejects_bytes_that_are_not_a_descriptor() {
        // An item that declares two bytes of data but has one.
        let error = Layout::parse(&[0x26, 0xFF]).unwrap_err();

        assert!(matches!(error, LayoutError::Descriptor(_)));
    }
}

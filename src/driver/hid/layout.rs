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
    Alarms, Capabilities, ChargeState, Load, Percent, PowerSource, RealPower, RealPowerSource,
    SelfTestResult, UpsState, Volts, Watts,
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
    DelayBeforeStartup,
}

impl Key {
    const ALL: [Self; 21] = [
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
        Self::DelayBeforeStartup,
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
            Self::DelayBeforeStartup => (
                Power::DelayBeforeStartup.usage_value(),
                &[Power::PowerSummary, Power::Output],
            ),
        }
    }

    /// Returns whether a poll reads this value. A poll skips the values that brownout only writes.
    fn is_polled(self) -> bool {
        !matches!(self, Self::DelayBeforeShutdown | Self::DelayBeforeStartup)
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
    #[error("the parser panicked on a malformed report descriptor: {0}")]
    ParserPanicked(String),
    #[error(
        "the report descriptor declares {count} fields of {size} bits, which is more bits than a \
         HID report has"
    )]
    FieldTooLarge { size: u64, count: u64 },
    #[error(
        "the report descriptor declares a range of {0} usages, which is more than a HID report \
         has bits"
    )]
    TooManyUsages(u64),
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
    /// Returns the base-10 exponent that converts the field's physical value to volts, watts,
    /// seconds, or percent.
    ///
    /// A HID descriptor expresses a volt or a watt in centimeters, grams, seconds, and amperes.
    /// The HID unit of voltage is cm²·g·s⁻³·A⁻¹, and the HID unit of power is cm²·g·s⁻³. The
    /// SI volt is m²·kg·s⁻³·A⁻¹ and the SI watt is m²·kg·s⁻³, so each is 10⁷ times larger than
    /// its HID unit. A unit exponent of 7 means whole volts or watts.
    fn unit_exponent(&self) -> i32 {
        let exponent = self
            .field
            .unit_exponent
            .map_or(0, |exponent| i32::from(exponent.exponent()));
        let base = match self.field.unit.map(u32::from) {
            Some(VOLT | WATT) => 7,
            _ => 0,
        };

        exponent - base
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

        Some(times_power_of_ten(physical, self.unit_exponent()))
    }

    /// Writes `value`, in the same units that [`Item::read`] returns, into the field's bits of
    /// `report`. Returns the value that the field stores after the write.
    fn write(&self, value: f64, report: &mut [u8]) -> Result<f64, WriteError> {
        if !self.fits(report) {
            return Err(WriteError::ShortReport);
        }
        let ((logical_minimum, logical_maximum), (physical_minimum, physical_maximum)) =
            self.ranges();
        let physical = times_power_of_ten(value, -self.unit_exponent());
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

        // `read` returns a value here, because the report has every bit of the field.
        self.read(report).ok_or(WriteError::ShortReport)
    }

    /// Returns whether `report` has every bit of the field. `hidreport` panics on a report that
    /// is too short.
    fn fits(&self, report: &[u8]) -> bool {
        self.field.bits.end <= report.len() * 8
    }
}

/// Returns `value` × 10^`exponent`. For a negative exponent, the function divides by a power of
/// ten instead of multiplying by its inverse, because binary floating point can't represent the
/// inverse exactly: 1320 times 0.01 is 13.200000000000001, but 1320 divided by 100 is 13.2.
fn times_power_of_ten(value: f64, exponent: i32) -> f64 {
    if exponent < 0 {
        value / 10f64.powi(-exponent)
    } else {
        value * 10f64.powi(exponent)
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
    /// The values that a quirk turns into a missing reading when they're zero.
    zero_is_unknown: BTreeSet<Key>,
    /// Whether a quirk sets the startup delay to zero.
    pub(super) zero_startup_delay: bool,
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
        // `hidreport` drops the usage of a constant field, so parsing the descriptor unchanged
        // returns only the fields that the host can write.
        let writable = parse_descriptor(descriptor)?;
        let readable = parse_descriptor(&constants_as_data(descriptor))?;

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
            zero_is_unknown: BTreeSet::new(),
            zero_startup_delay: false,
        })
    }

    /// Returns a layout that applies `fixes` to the values it reads and writes.
    #[must_use]
    pub fn with_fixes(mut self, fixes: &[Fix]) -> Self {
        for fix in fixes {
            match *fix {
                Fix::Scale { factor, .. } => {
                    self.factors.insert(fix.key(), factor.get());
                }
                Fix::ZeroRuntimeIsUnknown => {
                    self.zero_is_unknown.insert(fix.key());
                }
                Fix::NoOutletControl => {
                    self.items.remove(&Key::DelayBeforeShutdown);
                    self.items.remove(&Key::DelayBeforeStartup);
                }
                Fix::ZeroStartupDelay => self.zero_startup_delay = true,
            }
        }

        self
    }

    /// Returns what the UPS can do, based on the reports from one poll. The UPS can cut its
    /// outlets if the layout has a writable shutdown delay, which the outlet command sets. The
    /// UPS reports its runtime if `reports` contains the runtime's field, even when a quirk
    /// treats the value as missing. The check uses a polled report instead of the descriptor,
    /// because some UPSes describe a report and then never return it.
    #[must_use]
    pub fn capabilities(&self, reports: &Reports) -> Capabilities {
        let reports_runtime = self.items.get(&Key::RunTimeToEmpty).is_some_and(|item| {
            reports
                .get(&item.report)
                .is_some_and(|report| item.read(report).is_some())
        });

        Capabilities {
            can_cut_outlets: self.writable_report(Key::DelayBeforeShutdown).is_some(),
            reports_runtime,
        }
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
    /// returns for `key`. Returns the value that the field stores after the write, which differs
    /// from `value` when the field rounds `value`.
    ///
    /// # Errors
    ///
    /// Returns [`WriteError`] if the field doesn't accept `value`, or if `report` is too short.
    ///
    /// # Panics
    ///
    /// Panics if the UPS doesn't have `key`.
    pub fn write(&self, key: Key, value: f64, report: &mut [u8]) -> Result<f64, WriteError> {
        self.items[&key].write(value, report)
    }

    /// Reads one value from the reports of a poll.
    fn value(&self, key: Key, reports: &Reports) -> Option<f64> {
        let item = self.items.get(&key)?;

        let value = item.read(reports.get(&item.report)?)?;
        if value == 0.0 && self.zero_is_unknown.contains(&key) {
            return None;
        }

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

/// Parses a report descriptor. Returns an error for a descriptor that would make `hidreport`
/// panic, or allocate far more memory than a report can use.
fn parse_descriptor(descriptor: &[u8]) -> Result<ReportDescriptor, LayoutError> {
    check_field_sizes(descriptor)?;

    // `hidreport` panics on some malformed descriptors, such as one whose first field has no
    // usage page. `catch_unwind` converts the panic to an error.
    std::panic::catch_unwind(|| ReportDescriptor::try_from(descriptor))
        .map_err(|panic| {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("no message");
            LayoutError::ParserPanicked(message.to_owned())
        })?
        .map_err(LayoutError::Descriptor)
}

/// Returns `descriptor` with the constant flag cleared on each feature field that has a usage.
///
/// Some UPSes set the constant flag on the fields that the host can only read, such as the
/// status flags and the voltages. `hidreport` treats a constant field as padding and drops its
/// usage. This function leaves the flag set on padding, which has no usage.
fn constants_as_data(descriptor: &[u8]) -> Vec<u8> {
    /// The tag of a feature item.
    const FEATURE: u8 = 0xB;
    /// The flag that makes a main item a constant.
    const CONSTANT: u8 = 1;

    let mut fixed = descriptor.to_vec();
    let mut has_usage = false;
    for item in short_items(descriptor) {
        match item.kind {
            // Tags 0 to 2 are usage, usage minimum, and usage maximum.
            LOCAL if item.tag <= 2 => has_usage = true,
            MAIN => {
                if item.tag == FEATURE
                    && has_usage
                    && let Some(flags) = fixed.get_mut(item.index + 1).filter(|_| item.size > 0)
                {
                    *flags &= !CONSTANT;
                }
                // A usage applies only to the next main item.
                has_usage = false;
            }
            _ => {}
        }
    }

    fixed
}

/// The kinds of short item, from bits 2 and 3 of the prefix byte.
const MAIN: u8 = 0;
const GLOBAL: u8 = 1;
const LOCAL: u8 = 2;

/// One short item of a report descriptor.
struct ShortItem {
    /// The offset of the item's prefix byte in the descriptor.
    index: usize,
    /// The high four bits of the prefix byte.
    tag: u8,
    kind: u8,
    /// The number of data bytes.
    size: usize,
    /// The data as an unsigned number. A data byte past the end of a truncated descriptor is read
    /// as zero.
    value: u32,
}

/// Returns the items of a report descriptor.
///
/// The HID spec also has long items, which no device uses. `hidreport` reads the prefix byte of
/// a long item as a short item with two data bytes, and this function does the same, so that
/// both see the same items.
fn short_items(descriptor: &[u8]) -> Vec<ShortItem> {
    let mut items = Vec::new();
    let mut index = 0;
    while index < descriptor.len() {
        let prefix = descriptor[index];
        let size = match prefix & 0b11 {
            3 => 4,
            size => usize::from(size),
        };
        let mut data = [0; 4];
        for (byte, source) in data
            .iter_mut()
            .zip(descriptor.iter().skip(index + 1).take(size))
        {
            *byte = *source;
        }
        items.push(ShortItem {
            index,
            tag: prefix >> 4,
            kind: (prefix >> 2) & 0b11,
            size,
            value: u32::from_le_bytes(data),
        });
        index += 1 + size;
    }

    items
}

/// Returns an error if a field of the descriptor is larger than a HID report can be, or has more
/// usages than a report has bits.
///
/// `hidreport` allocates memory for every bit and every usage that a field declares. With one
/// wrong byte, a descriptor can make it request gigabytes, and a failed allocation aborts the
/// process.
///
/// shortcut: the limits apply to each field alone, which stops a damaged descriptor. A descriptor
/// built to exhaust memory can stay under them, so add a limit on the whole descriptor if
/// brownout must survive a hostile USB device.
fn check_field_sizes(descriptor: &[u8]) -> Result<(), LayoutError> {
    /// A device sends the length of a report as a 16-bit count of bytes.
    const MAX_REPORT_BITS: u64 = 65_535 * 8;
    /// The global items for the size of a field in bits and the number of fields.
    const REPORT_SIZE: u8 = 7;
    const REPORT_COUNT: u8 = 9;
    /// The global items that save and restore the global state.
    const PUSH: u8 = 0xA;
    const POP: u8 = 0xB;
    /// The local items for the first and the last usage of a range.
    const USAGE_MINIMUM: u8 = 1;
    const USAGE_MAXIMUM: u8 = 2;
    /// The main items that declare fields.
    const FIELDS: [u8; 3] = [0x8, 0x9, 0xB];

    #[derive(Clone, Copy, Default)]
    struct State {
        size: u64,
        count: u64,
        first_usage: u64,
        last_usage: u64,
    }

    let mut state = State::default();
    // `hidreport` saves the usage range with the global state, so this function does too.
    let mut saved = Vec::new();
    for item in short_items(descriptor) {
        let value = u64::from(item.value);
        match (item.kind, item.tag) {
            (GLOBAL, REPORT_SIZE) => state.size = value,
            (GLOBAL, REPORT_COUNT) => state.count = value,
            (GLOBAL, PUSH) => saved.push(state),
            (GLOBAL, POP) => state = saved.pop().unwrap_or(state),
            (LOCAL, USAGE_MINIMUM) => state.first_usage = value,
            (LOCAL, USAGE_MAXIMUM) => state.last_usage = value,
            (MAIN, tag) => {
                let State { size, count, .. } = state;
                if FIELDS.contains(&tag) && size * count > MAX_REPORT_BITS {
                    return Err(LayoutError::FieldTooLarge { size, count });
                }
                // The range includes its last usage.
                let usages = (state.last_usage + 1).saturating_sub(state.first_usage);
                if usages > MAX_REPORT_BITS {
                    return Err(LayoutError::TooManyUsages(usages));
                }
                // A usage range applies only to the next main item.
                (state.first_usage, state.last_usage) = (0, 0);
            }
            _ => {}
        }
    }

    Ok(())
}

/// Maps the ID of each feature report that `descriptor` describes to the report's length in
/// bytes. The length includes the ID byte.
///
/// # Errors
///
/// Returns [`LayoutError`] if `descriptor` isn't a valid report descriptor.
pub fn feature_report_lengths(descriptor: &[u8]) -> Result<BTreeMap<u8, usize>, LayoutError> {
    Ok(report_lengths(&parse_descriptor(descriptor)?))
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
    fn a_negative_exponent_scales_without_floating_point_error() {
        assert_eq!(times_power_of_ten(1320.0, -2), 13.2);
        assert_eq!(times_power_of_ten(13.2, 2), 1320.0);
    }

    #[test]
    fn a_zero_runtime_is_missing_only_with_its_fix() {
        let mut reports = testing::on_mains();
        reports.insert(testing::RUNTIME, vec![testing::RUNTIME, 0, 0]);

        let without_fix = layout().decode(&reports).unwrap();
        let with_fix = layout()
            .with_fixes(&[Fix::ZeroRuntimeIsUnknown])
            .decode(&reports)
            .unwrap();

        assert_eq!(without_fix.runtime, Some(Duration::ZERO));
        assert_eq!(with_fix.runtime, None);
    }

    #[test]
    fn a_ups_reports_its_runtime_only_when_a_poll_returns_the_runtime_report() {
        let mut zero = testing::on_mains();
        zero.insert(testing::RUNTIME, vec![testing::RUNTIME, 0, 0]);
        let mut missing = testing::on_mains();
        missing.remove(&testing::RUNTIME);
        let fixed = layout().with_fixes(&[Fix::ZeroRuntimeIsUnknown]);

        // A zero that the fix reads as missing still shows that the UPS reports a runtime.
        assert!(fixed.capabilities(&zero).reports_runtime);
        assert!(!fixed.capabilities(&missing).reports_runtime);
    }

    #[test]
    fn a_nonzero_runtime_is_unchanged_by_its_fix() {
        let state = layout()
            .with_fixes(&[Fix::ZeroRuntimeIsUnknown])
            .decode(&testing::on_mains())
            .unwrap();

        assert_eq!(state.runtime, Some(Duration::from_mins(25)));
    }

    #[test]
    fn the_no_outlet_control_fix_removes_the_shutdown_delay() {
        let fixed = layout().with_fixes(&[Fix::NoOutletControl]);

        let reports = testing::on_mains();

        assert!(layout().capabilities(&reports).can_cut_outlets);
        assert!(!fixed.capabilities(&reports).can_cut_outlets);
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

    /// Replaces the one occurrence of `item` in `descriptor` with `replacement`.
    fn replace_item(descriptor: &[u8], item: &[u8], replacement: &[u8]) -> Vec<u8> {
        let positions: Vec<usize> = descriptor
            .windows(item.len())
            .enumerate()
            .filter(|(_, window)| *window == item)
            .map(|(position, _)| position)
            .collect();
        let [position] = positions[..] else {
            panic!("the descriptor has {} copies of the item", positions.len());
        };
        let mut damaged = descriptor[..position].to_vec();
        damaged.extend_from_slice(replacement);
        damaged.extend_from_slice(&descriptor[position + item.len()..]);

        damaged
    }

    #[test]
    fn parse_rejects_a_field_larger_than_a_report() {
        // Replaces the report count of 1 with 2³¹ − 1.
        let descriptor = replace_item(
            &testing::status_descriptor(0xD0),
            &[0x95, 0x01],
            &[0x97, 0xFF, 0xFF, 0xFF, 0x7F],
        );

        let error = Layout::parse(&descriptor).unwrap_err();

        assert!(matches!(
            error,
            LayoutError::FieldTooLarge {
                size: 8,
                count: 0x7FFF_FFFF
            }
        ));
    }

    #[test]
    fn parse_rejects_a_usage_range_larger_than_a_report() {
        // Replaces the one usage with a usage range of 1 to 2³² − 1.
        let descriptor = replace_item(
            &testing::status_descriptor(0xD0),
            &[0x09, 0xD0],
            &[0x19, 0x01, 0x2B, 0xFF, 0xFF, 0xFF, 0xFF],
        );

        let error = Layout::parse(&descriptor).unwrap_err();

        assert!(matches!(error, LayoutError::TooManyUsages(0xFFFF_FFFF)));
    }

    #[test]
    fn parse_rejects_a_descriptor_that_the_parser_panics_on() {
        // A physical minimum in place of the first usage page leaves the first field without a
        // usage page.
        let mut descriptor = testing::status_descriptor(0xD0);
        descriptor[0] = 0x35;

        let error = Layout::parse(&descriptor).unwrap_err();

        assert_eq!(
            error.to_string(),
            "the parser panicked on a malformed report descriptor: Missing UsagePage in globals"
        );
    }

    mod properties {
        use std::path::Path;

        use proptest::prelude::*;

        use super::*;
        use crate::driver::hid::fixture;

        /// Returns the report descriptor and the reports of a real UPS.
        fn recorded() -> (Vec<u8>, Reports) {
            fixture::load(
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/cyberpower-cp1500pfclcd"),
            )
        }

        proptest! {
            // A UPS can send any bytes as its descriptor, so `parse` must return for all of them.
            #[test]
            fn parse_returns_for_any_bytes(bytes in prop::collection::vec(any::<u8>(), 0..300)) {
                let _ = Layout::parse(&bytes);
                let _ = feature_report_lengths(&bytes);
            }

            #[test]
            fn parse_returns_for_a_damaged_descriptor(
                damage in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..4),
            ) {
                let (mut descriptor, _) = recorded();
                for (index, byte) in damage {
                    let index = index.index(descriptor.len());
                    descriptor[index] = byte;
                }

                let _ = Layout::parse(&descriptor);
                let _ = feature_report_lengths(&descriptor);
            }

            #[test]
            fn decode_returns_for_any_report_bytes(
                reports in prop::collection::btree_map(
                    0u8..0x20,
                    prop::collection::vec(any::<u8>(), 0..8),
                    0..24,
                ),
            ) {
                let (descriptor, _) = recorded();
                let layout = Layout::parse(&descriptor).unwrap();

                let _ = layout.decode(&reports);
            }

            #[test]
            fn a_written_delay_reads_back_as_the_next_step_at_or_after_the_delay(
                (bits, logical_maximum) in prop_oneof![Just((8, 255)), Just((16, 32767))],
                step in 1..=120i32,
                fraction in 0.0..=1.0f64,
            ) {
                let physical_maximum = logical_maximum * step;
                let descriptor = testing::delay_descriptor(bits, logical_maximum, physical_maximum);
                let layout = Layout::parse(&descriptor).unwrap();
                let (id, length) = layout.writable_report(Key::DelayBeforeShutdown).unwrap();
                let delay = (fraction * f64::from(physical_maximum)).floor();
                let mut report = vec![0; length];
                report[0] = id;

                layout.write(Key::DelayBeforeShutdown, delay, &mut report).unwrap();

                let read = layout.items[&Key::DelayBeforeShutdown].read(&report).unwrap();
                prop_assert!(read >= delay, "{read} s is shorter than {delay} s");
                prop_assert!(
                    read < delay + f64::from(step),
                    "{read} s is a step or more longer than {delay} s"
                );
            }
        }
    }
}

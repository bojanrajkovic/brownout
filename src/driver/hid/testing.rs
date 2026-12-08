//! A report descriptor and reports for a made-up UPS, for tests.

use std::collections::VecDeque;
use std::io;

use super::Transport;
use super::layout::Reports;

pub const CHARGE: u8 = 1;
pub const RUNTIME: u8 = 2;
pub const BATTERY_VOLTAGE: u8 = 3;
pub const STATUS: u8 = 4;
pub const INPUT_VOLTAGE: u8 = 5;
pub const OUTPUT_VOLTAGE: u8 = 6;
pub const LOAD: u8 = 7;
pub const NOMINAL_POWER: u8 = 8;
pub const SHUTDOWN_DELAY: u8 = 9;
pub const TEST: u8 = 10;
pub const BEEPER: u8 = 11;

/// The bits of the status report.
pub const AC_PRESENT: u8 = 1;
pub const CHARGING: u8 = 1 << 1;
pub const DISCHARGING: u8 = 1 << 2;
pub const BELOW_CAPACITY_LIMIT: u8 = 1 << 3;
pub const NEED_REPLACEMENT: u8 = 1 << 4;

const POWER_PAGE: u8 = 0x84;
const BATTERY_PAGE: u8 = 0x85;
const VOLT: u32 = 0x00F0_D121;
const WATT: u32 = 0x0000_D121;
const SECOND: u32 = 0x1001;

/// Builds a report descriptor one item at a time.
#[derive(Default)]
struct Builder(Vec<u8>);

impl Builder {
    /// Appends a short item. `tag` is the item's prefix byte with a size of zero.
    fn item(&mut self, tag: u8, data: &[u8]) {
        let size = match data.len() {
            0 => 0,
            1 => 1,
            2 => 2,
            4 => 3,
            length => panic!("a short item can't have {length} bytes"),
        };
        self.0.push(tag | size);
        self.0.extend_from_slice(data);
    }

    fn usage_page(&mut self, page: u8) {
        self.item(0x04, &[page]);
    }

    fn usage(&mut self, usage: u8) {
        self.item(0x08, &[usage]);
    }

    /// Opens a collection with a usage from the Power Device page.
    fn collection(&mut self, kind: u8, usage: u8) {
        self.usage_page(POWER_PAGE);
        self.usage(usage);
        self.item(0xA0, &[kind]);
    }

    fn end_collection(&mut self) {
        self.item(0xC0, &[]);
    }

    /// Appends a feature report with one field of `bits` bits.
    fn value(&mut self, report: u8, page: u8, usage: u8, bits: u8, range: (i32, i32), unit: Unit) {
        self.item(0x84, &[report]);
        self.usage_page(page);
        self.usage(usage);
        self.item(0x14, &range.0.to_le_bytes());
        self.item(0x24, &range.1.to_le_bytes());
        self.item(0x64, &unit.code.to_le_bytes());
        self.item(0x54, &[unit.exponent]);
        self.item(0x74, &[bits]);
        self.item(0x94, &[1]);
        // A data field with a variable value.
        self.item(0xB0, &[0x02]);
    }
}

/// A HID unit code and the power of ten that scales it.
#[derive(Clone, Copy)]
struct Unit {
    code: u32,
    exponent: u8,
}

const NO_UNIT: Unit = Unit {
    code: 0,
    exponent: 0,
};
const SECONDS: Unit = Unit {
    code: SECOND,
    exponent: 0,
};
/// One volt is 10⁷ HID base units.
const VOLTS: Unit = Unit {
    code: VOLT,
    exponent: 7,
};
const TENTHS_OF_A_VOLT: Unit = Unit {
    code: VOLT,
    exponent: 6,
};
const WATTS: Unit = Unit {
    code: WATT,
    exponent: 7,
};

/// Returns the report descriptor of the made-up UPS.
pub fn descriptor() -> Vec<u8> {
    const APPLICATION: u8 = 1;
    const PHYSICAL: u8 = 0;
    const LOGICAL: u8 = 2;
    const SIXTEEN_BITS: (i32, i32) = (0, 0xFFFF);

    let mut ups = Builder::default();
    ups.collection(APPLICATION, 0x04);

    // The PowerSummary collection.
    ups.collection(PHYSICAL, 0x24);
    ups.value(CHARGE, BATTERY_PAGE, 0x66, 8, (0, 100), NO_UNIT);
    ups.value(RUNTIME, BATTERY_PAGE, 0x68, 16, SIXTEEN_BITS, SECONDS);
    ups.value(
        BATTERY_VOLTAGE,
        POWER_PAGE,
        0x30,
        16,
        SIXTEEN_BITS,
        TENTHS_OF_A_VOLT,
    );
    // The PresentStatus collection, with five one-bit flags and three bits of padding.
    ups.collection(LOGICAL, 0x02);
    ups.item(0x84, &[STATUS]);
    ups.usage_page(BATTERY_PAGE);
    for flag in [0xD0, 0x44, 0x45, 0x42, 0x4B] {
        ups.usage(flag);
    }
    ups.item(0x14, &[0]);
    ups.item(0x24, &[1]);
    ups.item(0x64, &[0]);
    ups.item(0x54, &[0]);
    ups.item(0x74, &[1]);
    ups.item(0x94, &[5]);
    ups.item(0xB0, &[0x02]);
    ups.item(0x74, &[3]);
    ups.item(0x94, &[1]);
    ups.item(0xB0, &[0x01]);
    ups.end_collection();
    ups.end_collection();

    // The Input collection.
    ups.collection(PHYSICAL, 0x1A);
    ups.value(INPUT_VOLTAGE, POWER_PAGE, 0x30, 16, SIXTEEN_BITS, VOLTS);
    ups.end_collection();

    // The Output collection.
    ups.collection(PHYSICAL, 0x1C);
    ups.value(OUTPUT_VOLTAGE, POWER_PAGE, 0x30, 16, SIXTEEN_BITS, VOLTS);
    ups.value(LOAD, POWER_PAGE, 0x35, 8, (0, 255), NO_UNIT);
    ups.value(NOMINAL_POWER, POWER_PAGE, 0x44, 16, SIXTEEN_BITS, WATTS);
    let signed = (i32::from(i16::MIN), i32::from(i16::MAX));
    ups.value(SHUTDOWN_DELAY, POWER_PAGE, 0x57, 16, signed, SECONDS);
    ups.value(TEST, POWER_PAGE, 0x58, 8, (0, 6), NO_UNIT);
    ups.end_collection();

    ups.value(BEEPER, POWER_PAGE, 0x5A, 8, (1, 3), NO_UNIT);
    ups.end_collection();

    ups.0
}

/// Returns the report descriptor of a UPS whose only value is the flag `usage` from the Battery
/// System page, in report 1.
pub fn status_descriptor(usage: u8) -> Vec<u8> {
    let mut ups = Builder::default();
    ups.collection(1, 0x04);
    ups.value(1, BATTERY_PAGE, usage, 8, (0, 1), NO_UNIT);
    ups.end_collection();

    ups.0
}

/// Returns the report descriptor of a UPS that sets a physical range for `ACPresent` in report 1,
/// and leaves that range in effect for `AudibleAlarmControl` in report 2.
pub fn leaked_range_descriptor() -> Vec<u8> {
    let mut ups = Builder::default();
    ups.collection(1, 0x04);
    // The physical minimum and maximum.
    ups.item(0x34, &0i32.to_le_bytes());
    ups.item(0x44, &0xFFFFi32.to_le_bytes());
    ups.value(1, BATTERY_PAGE, 0xD0, 8, (0, 1), NO_UNIT);
    ups.value(2, POWER_PAGE, 0x5A, 8, (1, 3), NO_UNIT);
    ups.end_collection();

    ups.0
}

/// Returns the report descriptor of a UPS with the `ACPresent` flag in report 1 and a
/// `DelayBeforeShutdown` field of `bits` bits in report 2. The field's logical range is zero to
/// `logical_maximum`, and its physical range is zero to `physical_maximum` seconds.
pub fn delay_descriptor(bits: u8, logical_maximum: i32, physical_maximum: i32) -> Vec<u8> {
    let mut ups = Builder::default();
    ups.collection(1, 0x04);
    ups.value(1, BATTERY_PAGE, 0xD0, 8, (0, 1), NO_UNIT);
    // The physical minimum and maximum.
    ups.item(0x34, &0i32.to_le_bytes());
    ups.item(0x44, &physical_maximum.to_le_bytes());
    ups.value(2, POWER_PAGE, 0x57, bits, (0, logical_maximum), SECONDS);
    ups.end_collection();

    ups.0
}

/// Returns the report descriptor of a UPS with the `ACPresent` flag in report 1, and with
/// `DelayBeforeShutdown` and then `DelayBeforeStartup` in report 2. Each delay has 16 bits. One
/// step of the shutdown delay is 60 seconds, and one step of the startup delay is one second.
pub fn shared_delay_descriptor() -> Vec<u8> {
    let mut ups = Builder::default();
    ups.collection(1, 0x04);
    ups.value(1, BATTERY_PAGE, 0xD0, 8, (0, 1), NO_UNIT);
    // The physical minimum and maximum.
    ups.item(0x34, &0i32.to_le_bytes());
    ups.item(0x44, &(32_767i32 * 60).to_le_bytes());
    ups.value(2, POWER_PAGE, 0x57, 16, (0, 32_767), SECONDS);
    // A physical range of zero to zero makes the physical range equal the logical range.
    ups.item(0x44, &0i32.to_le_bytes());
    ups.value(2, POWER_PAGE, 0x56, 16, (0, 32_767), SECONDS);
    ups.end_collection();

    ups.0
}

/// Returns the report descriptor of a keyboard, which has no UPS values.
pub fn keyboard_descriptor() -> Vec<u8> {
    vec![
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x85, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15,
        0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0,
    ]
}

/// Returns the reports of the made-up UPS while it charges on mains power.
pub fn on_mains() -> Reports {
    let [runtime_low, runtime_high] = 1500u16.to_le_bytes();
    let [battery_low, battery_high] = 273u16.to_le_bytes();
    let [nominal_low, nominal_high] = 900u16.to_le_bytes();

    [
        vec![CHARGE, 87],
        vec![RUNTIME, runtime_low, runtime_high],
        vec![BATTERY_VOLTAGE, battery_low, battery_high],
        vec![STATUS, AC_PRESENT | CHARGING],
        vec![INPUT_VOLTAGE, 121, 0],
        vec![OUTPUT_VOLTAGE, 120, 0],
        vec![LOAD, 35],
        vec![NOMINAL_POWER, nominal_low, nominal_high],
        vec![SHUTDOWN_DELAY, 0xFF, 0xFF],
        vec![TEST, 1],
        vec![BEEPER, 2],
    ]
    .into_iter()
    .map(|report| (report[0], report))
    .collect()
}

/// A transport that returns fixed reports and records the reports that a driver sends.
pub struct FakeTransport {
    pub reports: Reports,
    pub sent: VecDeque<Vec<u8>>,
}

impl FakeTransport {
    pub fn new(reports: Reports) -> Self {
        Self {
            reports,
            sent: VecDeque::new(),
        }
    }
}

impl Transport for FakeTransport {
    fn feature_report(&mut self, id: u8, length: usize) -> io::Result<Vec<u8>> {
        let report = self
            .reports
            .get(&id)
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        assert_eq!(length, report.len(), "the length of report {id}");

        Ok(report.clone())
    }

    fn send_feature_report(&mut self, report: &[u8]) -> io::Result<()> {
        self.sent.push_back(report.to_vec());
        Ok(())
    }
}

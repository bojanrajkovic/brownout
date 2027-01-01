//! A driver for UPSes that implement the USB HID Power Device Class.

use std::io;
use std::time::Duration;

use tracing::{debug, info, warn};

use self::layout::{Key, Layout, Reports};
use self::quirk::Quirk;
use super::{Driver, DriverError};
use crate::model::{BatteryTest, Capabilities, Command, DeviceIdentity, UpsState};

pub mod fixture;
pub mod hotplug;
pub mod layout;
pub mod quirk;
#[cfg(test)]
mod testing;
pub mod usb;

/// The shortest time that a UPS with mains power keeps the outlets off before it restores them,
/// unless a quirk sets the startup delay to zero.
///
/// The outlets must stay off for long enough that each host's power supply drains. A host then
/// detects that power was lost and restored, and it starts if its firmware is set to power on
/// after a power loss.
const OUTLETS_OFF_FOR: Duration = Duration::from_mins(1);

/// Exchanges feature reports with one HID device.
pub trait Transport: Send {
    /// Reads feature report `id`, which is `length` bytes long including its ID byte. The first
    /// byte of the result is the ID.
    ///
    /// # Errors
    ///
    /// Returns the I/O error if the device doesn't return the report.
    fn feature_report(&mut self, id: u8, length: usize) -> io::Result<Vec<u8>>;

    /// Sends a feature report. The first byte of `report` is its ID.
    ///
    /// # Errors
    ///
    /// Returns the I/O error if the device doesn't accept the report.
    fn send_feature_report(&mut self, report: &[u8]) -> io::Result<()>;
}

/// Reads a UPS through its HID feature reports.
#[derive(Debug)]
pub struct HidDriver<T> {
    identity: DeviceIdentity,
    layout: Layout,
    transport: T,
    /// What the UPS can do, as of the last successful read.
    capabilities: Capabilities,
}

impl<T: Transport> HidDriver<T> {
    /// Builds a driver for the device that `transport` exchanges reports with. `descriptor` is the
    /// device's report descriptor. The driver applies the fixes of the entries in `quirks`
    /// that match the device.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::Descriptor`] if the descriptor is invalid or doesn't describe a
    /// UPS.
    pub fn new(
        identity: DeviceIdentity,
        descriptor: &[u8],
        transport: T,
        quirks: &[Quirk],
    ) -> Result<Self, DriverError> {
        let fixes = quirk::select(quirks, &identity);
        if !fixes.is_empty() {
            info!(ups = %identity, ?fixes, "applying quirk fixes to the UPS");
        }

        let layout = Layout::parse(descriptor)?.with_fixes(&fixes);

        Ok(Self {
            capabilities: layout.capabilities(&Reports::new()),
            layout,
            identity,
            transport,
        })
    }

    /// Reads each report that a poll needs. Some UPSes describe a report and then return an error
    /// for it, so the poll skips a report that it can't read.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::Io`] if every read fails.
    pub fn poll(&mut self) -> Result<Reports, DriverError> {
        let mut reports = Reports::new();
        let mut last_error = None;
        for (id, length) in self.layout.polled_reports() {
            match self.transport.feature_report(id, length) {
                Ok(report) => {
                    reports.insert(id, report);
                }
                Err(error) => {
                    debug!(report = id, %error, "the UPS didn't return a feature report");
                    last_error = Some(error);
                }
            }
        }

        match last_error {
            Some(error) if reports.is_empty() => Err(error.into()),
            _ => Ok(reports),
        }
    }
}

impl<T: Transport> Driver for HidDriver<T> {
    fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    fn read(&mut self) -> Result<UpsState, DriverError> {
        let reports = self.poll()?;
        let state = self.layout.decode(&reports)?;
        self.capabilities = self.layout.capabilities(&reports);

        Ok(state)
    }

    fn command(&mut self, command: Command) -> Result<(), DriverError> {
        let (key, value) = match command {
            Command::BatteryTest(BatteryTest::Quick) => (Key::Test, layout::TEST_QUICK),
            Command::BatteryTest(BatteryTest::Deep) => (Key::Test, layout::TEST_DEEP),
            Command::ShutdownReturn { delay } => (Key::DelayBeforeShutdown, delay.as_secs_f64()),
            Command::Beeper(true) => (Key::AudibleAlarmControl, layout::BEEPER_ENABLED),
            Command::Beeper(false) => (Key::AudibleAlarmControl, layout::BEEPER_DISABLED),
        };
        let (id, length) = self
            .layout
            .writable_report(key)
            .ok_or(DriverError::Unsupported(command))?;

        // The report may have other fields, so the driver reads the current report and changes
        // only this field.
        let mut report = self.transport.feature_report(id, length)?;
        let written = self.layout.write(key, value, &mut report)?;

        if key == Key::DelayBeforeShutdown {
            // The driver sets the startup delay first, because the shutdown delay starts the
            // countdown as soon as the UPS receives it.
            let startup_delay = if self.layout.zero_startup_delay {
                0.0
            } else {
                written + OUTLETS_OFF_FOR.as_secs_f64()
            };
            self.set_startup_delay(startup_delay, &mut report)?;
        }

        self.transport.send_feature_report(&report)?;

        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }
}

impl<T: Transport> HidDriver<T> {
    /// Sets the delay after which the UPS restores its outlets, if the UPS has a writable field
    /// for it. `shutdown` is the report that the caller sends next to start the shutdown delay.
    ///
    /// Some UPSes leave the outlets off when mains power returns before the UPS cuts them. With
    /// the startup delay that this method sets, the UPS restores them in that case too.
    ///
    /// # Errors
    ///
    /// Returns the error if it's transient, so that the caller can retry. For any other error the method logs a warning
    /// and returns `Ok`, because the caller must still cut the outlets to protect the battery.
    fn set_startup_delay(&mut self, delay: f64, shutdown: &mut [u8]) -> Result<(), DriverError> {
        match self.write_startup_delay(delay, shutdown) {
            Err(error) if !error.is_transient() => {
                let error = error.chain();
                warn!(
                    ups = %self.identity,
                    %error,
                    "can't set the UPS's startup delay, so the outlets may come back on while the \
                     UPS is on battery, or stay off after mains power returns"
                );
                Ok(())
            }
            result => result,
        }
    }

    fn write_startup_delay(&mut self, delay: f64, shutdown: &mut [u8]) -> Result<(), DriverError> {
        let Some((id, length)) = self.layout.writable_report(Key::DelayBeforeStartup) else {
            return Ok(());
        };

        if shutdown.first() == Some(&id) {
            // Both delays are in one report, so the driver writes the startup delay into the
            // caller's report.
            self.layout
                .write(Key::DelayBeforeStartup, delay, shutdown)?;
        } else {
            let mut report = self.transport.feature_report(id, length)?;
            self.layout
                .write(Key::DelayBeforeStartup, delay, &mut report)?;
            self.transport.send_feature_report(&report)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::testing::FakeTransport;
    use super::*;
    use crate::model::{
        Alarms, ChargeState, Load, Percent, PowerSource, RealPower, RealPowerSource,
        SelfTestResult, Volts, Watts,
    };

    fn identity() -> DeviceIdentity {
        DeviceIdentity {
            vendor_id: 0x1234,
            product_id: 0x5678,
            model: "Made-up UPS".to_owned(),
            serial: None,
        }
    }

    fn driver(transport: FakeTransport) -> HidDriver<FakeTransport> {
        HidDriver::new(identity(), &testing::descriptor(), transport, &[]).unwrap()
    }

    #[test]
    fn read_decodes_the_polled_reports() {
        let mut driver = driver(FakeTransport::new(testing::on_mains()));

        let state = driver.read().unwrap();

        assert_eq!(state.power_source, PowerSource::Mains);
        assert_eq!(state.battery_charge, Some(Percent::new(87.0).unwrap()));
    }

    #[test]
    fn read_skips_a_report_that_the_ups_does_not_return() {
        let mut reports = testing::on_mains();
        reports.remove(&testing::LOAD);
        let mut driver = driver(FakeTransport::new(reports));

        let state = driver.read().unwrap();

        assert_eq!(state.load, None);
        assert_eq!(state.battery_charge, Some(Percent::new(87.0).unwrap()));
    }

    #[test]
    fn read_fails_when_the_ups_returns_no_report() {
        let mut driver = driver(FakeTransport::new(Reports::new()));

        assert!(matches!(driver.read(), Err(DriverError::Io(_))));
    }

    #[test]
    fn read_fails_when_the_ups_does_not_return_the_status_report() {
        let mut reports = testing::on_mains();
        reports.remove(&testing::STATUS);
        let mut driver = driver(FakeTransport::new(reports));

        assert!(matches!(driver.read(), Err(DriverError::NoPowerStatus(_))));
    }

    #[test]
    fn a_shutdown_command_sends_the_delay_in_seconds() {
        let mut driver = driver(FakeTransport::new(testing::on_mains()));

        driver
            .command(Command::ShutdownReturn {
                delay: Duration::from_secs(60),
            })
            .unwrap();

        assert_eq!(driver.transport.sent, [[testing::SHUTDOWN_DELAY, 60, 0]]);
    }

    #[test]
    fn the_beeper_and_test_commands_send_their_codes() {
        let mut driver = driver(FakeTransport::new(testing::on_mains()));

        driver.command(Command::Beeper(false)).unwrap();
        driver
            .command(Command::BatteryTest(BatteryTest::Deep))
            .unwrap();

        assert_eq!(
            driver.transport.sent,
            [[testing::BEEPER, 1], [testing::TEST, 2]]
        );
    }

    /// Builds a driver from the files that `brownout probe --dump` wrote for a real UPS.
    /// `identity` must be the identity of that UPS, because the driver applies only the quirks
    /// that match `identity`.
    fn recorded(
        identity: DeviceIdentity,
        directory: &str,
        quirks: &[Quirk],
    ) -> HidDriver<FakeTransport> {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(directory);
        let (descriptor, reports) = fixture::load(&directory);

        HidDriver::new(identity, &descriptor, FakeTransport::new(reports), quirks).unwrap()
    }

    /// Builds a driver for the CP1500PFCLCD fixture with the built-in quirks and `configured`,
    /// as the server does.
    fn cp1500pfclcd(configured: &[Quirk]) -> HidDriver<FakeTransport> {
        let identity = DeviceIdentity {
            vendor_id: 0x0764,
            product_id: 0x0501,
            model: "CP1500PFCLCD".to_owned(),
            serial: Some("000000000000".to_owned()),
        };

        recorded(
            identity,
            "cyberpower-cp1500pfclcd",
            &quirk::table(configured),
        )
    }

    #[test]
    fn the_driver_reads_a_cyberpower_cp1500pfclcd() {
        let mut driver = cp1500pfclcd(&[]);

        let state = driver.read().unwrap();

        let volts = |volts| Some(Volts::new(volts).unwrap());
        let load = Load::new(48.0).unwrap();
        let nominal = Watts::new(900.0).unwrap();
        assert_eq!(
            state,
            UpsState {
                power_source: PowerSource::Mains,
                charge_state: ChargeState::Resting,
                ups_low_battery: false,
                alarms: Alarms::empty(),
                battery_charge: Some(Percent::new(100.0).unwrap()),
                runtime: Some(Duration::from_mins(11)),
                battery_voltage: volts(24.0),
                load: Some(load),
                real_power: Some(RealPower::estimate(load, nominal)),
                nominal_real_power: Some(nominal),
                input_voltage: volts(119.0),
                output_voltage: volts(119.0),
                low_transfer_voltage: volts(88.0),
                high_transfer_voltage: volts(139.0),
                self_test_result: Some(SelfTestResult::NotRun),
                beeper_enabled: Some(true),
            }
        );
    }

    #[test]
    fn the_driver_sends_a_cyberpower_cp1500pfclcd_its_shutdown_delay_in_minutes() {
        let mut driver = cp1500pfclcd(&[]);

        driver
            .command(Command::ShutdownReturn {
                delay: Duration::from_mins(2),
            })
            .unwrap();

        // The descriptor's physical range makes one step of each field 60 seconds. Report 0x16
        // contains the startup delay, and report 0x15 contains the shutdown delay.
        assert_eq!(driver.transport.sent, [[0x16, 0, 0], [0x15, 2, 0]]);
    }

    /// Builds a driver that reads the CP1500PFCRM2U reports recorded in
    /// `tests/fixtures/<directory>` and applies only the built-in quirks.
    fn cp1500pfcrm2u(directory: &str) -> HidDriver<FakeTransport> {
        let identity = DeviceIdentity {
            vendor_id: 0x0764,
            product_id: 0x0601,
            model: "CP1500PFCRM2U".to_owned(),
            serial: Some("000000000000".to_owned()),
        };

        recorded(identity, directory, &quirk::table(&[]))
    }

    #[test]
    fn the_driver_reads_a_cyberpower_cp1500pfcrm2u() {
        let mut driver = cp1500pfcrm2u("cyberpower-cp1500pfcrm2u");

        let state = driver.read().unwrap();

        let volts = |volts| Some(Volts::new(volts).unwrap());
        assert_eq!(
            state,
            UpsState {
                power_source: PowerSource::Mains,
                charge_state: ChargeState::Resting,
                ups_low_battery: false,
                alarms: Alarms::empty(),
                battery_charge: Some(Percent::new(100.0).unwrap()),
                runtime: Some(Duration::from_secs(11_300)),
                // Two 12 V batteries in series read 26.8 V on float charge.
                battery_voltage: volts(26.8),
                load: Some(Load::new(3.0).unwrap()),
                // Unlike the CP1500PFCLCD, this UPS reports its real power.
                real_power: Some(RealPower {
                    watts: Watts::new(35.0).unwrap(),
                    source: RealPowerSource::Measured,
                }),
                nominal_real_power: Some(Watts::new(1000.0).unwrap()),
                input_voltage: volts(116.0),
                output_voltage: volts(116.0),
                low_transfer_voltage: volts(98.0),
                high_transfer_voltage: volts(140.0),
                self_test_result: Some(SelfTestResult::NotRun),
                beeper_enabled: Some(true),
            }
        );
    }

    #[test]
    fn the_driver_reads_a_cyberpower_cp1500pfcrm2u_on_battery() {
        let mut driver = cp1500pfcrm2u("cyberpower-cp1500pfcrm2u-on-battery");

        let state = driver.read().unwrap();

        let volts = |volts| Some(Volts::new(volts).unwrap());
        assert_eq!(
            state,
            UpsState {
                power_source: PowerSource::Battery,
                charge_state: ChargeState::Discharging,
                ups_low_battery: false,
                alarms: Alarms::empty(),
                battery_charge: Some(Percent::new(100.0).unwrap()),
                runtime: Some(Duration::from_secs(9592)),
                battery_voltage: volts(25.5),
                load: Some(Load::new(4.0).unwrap()),
                real_power: Some(RealPower {
                    watts: Watts::new(41.0).unwrap(),
                    source: RealPowerSource::Measured,
                }),
                nominal_real_power: Some(Watts::new(1000.0).unwrap()),
                input_voltage: volts(0.0),
                // On battery, the inverter generates the output, so it reads 120 V while the input
                // reads 0 V.
                output_voltage: volts(120.0),
                low_transfer_voltage: volts(98.0),
                high_transfer_voltage: volts(140.0),
                self_test_result: Some(SelfTestResult::NotRun),
                beeper_enabled: Some(true),
            }
        );
    }

    #[test]
    fn the_driver_sends_a_cyberpower_cp1500pfcrm2u_its_shutdown_delay_in_minutes() {
        let mut driver = cp1500pfcrm2u("cyberpower-cp1500pfcrm2u");

        driver
            .command(Command::ShutdownReturn {
                delay: Duration::from_mins(1),
            })
            .unwrap();

        // Like the CP1500PFCLCD, this UPS counts each delay in steps of 60 seconds.
        assert_eq!(driver.transport.sent, [[0x16, 0, 0], [0x15, 1, 0]]);
    }

    #[test]
    fn a_scale_fix_multiplies_only_the_voltage_that_value_selects() {
        let quirk: Quirk = toml::from_str(
            r#"
            vendor_id = 0x0764
            model = "CP1500PFCLCD"
            fixes = [{ fix = "scale", value = "battery_voltage", factor = 1.5 }]
            "#,
        )
        .unwrap();
        let mut driver = cp1500pfclcd(&[quirk]);

        let state = driver.read().unwrap();

        assert_eq!(state.battery_voltage, Some(Volts::new(36.0).unwrap()));
        assert_eq!(state.input_voltage, Some(Volts::new(119.0).unwrap()));
    }

    #[test]
    fn a_shutdown_delay_rounds_up_to_the_next_step_of_the_field() {
        let mut driver = cp1500pfclcd(&[]);

        driver
            .command(Command::ShutdownReturn {
                delay: Duration::from_secs(20),
            })
            .unwrap();

        // Rounding to the nearest step would send zero, and a delay of zero cuts the power at
        // once.
        assert_eq!(driver.transport.sent, [[0x16, 0, 0], [0x15, 1, 0]]);
    }

    #[test]
    fn a_shutdown_command_sends_the_shutdown_delay_when_the_ups_rejects_the_startup_delay() {
        // This entry turns off the built-in CyberPower quirk, so the startup delay is a minute
        // longer than the shutdown delay.
        let no_fixes = Quirk {
            vendor_id: 0x0764,
            product_id: None,
            model: None,
            fixes: Vec::new(),
        };
        let mut driver = cp1500pfclcd(&[no_fixes]);

        // Each field's maximum is 32,767 minutes, so the startup delay of 32,768 minutes is out
        // of range.
        driver
            .command(Command::ShutdownReturn {
                delay: Duration::from_mins(32_767),
            })
            .unwrap();

        assert_eq!(driver.transport.sent, [[0x15, 0xFF, 0x7F]]);
    }

    #[test]
    fn a_shutdown_command_returns_a_transient_error_from_the_startup_delay_write() {
        let mut driver = cp1500pfclcd(&[]);
        // The fake transport returns an I/O error for a report that it doesn't have.
        driver.transport.reports.remove(&0x16);

        let result = driver.command(Command::ShutdownReturn {
            delay: Duration::from_mins(1),
        });

        assert!(matches!(result, Err(DriverError::Io(_))));
        assert!(driver.transport.sent.is_empty());
    }

    #[test]
    fn a_shutdown_command_sends_one_report_when_both_delays_are_in_one_report() {
        let reports = [vec![1, 1], vec![2, 0, 0, 0, 0]]
            .into_iter()
            .map(|report| (report[0], report))
            .collect();
        let mut driver = HidDriver::new(
            identity(),
            &testing::shared_delay_descriptor(),
            FakeTransport::new(reports),
            &[],
        )
        .unwrap();

        driver
            .command(Command::ShutdownReturn {
                delay: Duration::from_secs(30),
            })
            .unwrap();

        // The shutdown field rounds 30 seconds up to one step of 60 seconds. The driver adds the
        // minute to those 60 seconds, not to the requested 30 seconds.
        assert_eq!(driver.transport.sent, [[2, 1, 0, 120, 0]]);
    }

    /// Builds a driver that reads the recorded Goldenmate UPS-1500VA-10BKW01-UG reports and
    /// applies the built-in quirks with no `[[quirk]]` entries.
    fn goldenmate_ups_1500va() -> HidDriver<FakeTransport> {
        let identity = DeviceIdentity {
            vendor_id: 0x06da,
            product_id: 0xffff,
            model: "Smart-Battery".to_owned(),
            serial: Some("000000000000".to_owned()),
        };

        recorded(
            identity,
            "goldenmate-ups-1500va-10bkw01-ug",
            &quirk::table(&[]),
        )
    }

    #[test]
    fn the_driver_reads_a_goldenmate_ups_1500va_10bkw01_ug() {
        let mut driver = goldenmate_ups_1500va();

        let state = driver.read().unwrap();

        assert_eq!(
            state,
            UpsState {
                power_source: PowerSource::Mains,
                charge_state: ChargeState::Charging,
                ups_low_battery: false,
                alarms: Alarms::empty(),
                battery_charge: Some(Percent::new(87.0).unwrap()),
                // On mains the UPS reports 9999 minutes. On battery it reports an estimate.
                runtime: Some(Duration::from_mins(9999)),
                battery_voltage: Some(Volts::new(13.2).unwrap()),
                load: None,
                real_power: None,
                nominal_real_power: None,
                input_voltage: None,
                output_voltage: None,
                low_transfer_voltage: None,
                high_transfer_voltage: None,
                self_test_result: None,
                beeper_enabled: None,
            }
        );
        assert!(!driver.capabilities().can_cut_outlets);
    }

    #[test]
    fn the_driver_reads_a_zero_runtime_from_a_goldenmate_ups_1500va_10bkw01_ug_as_unknown() {
        let mut driver = goldenmate_ups_1500va();
        // Bytes 12 to 15 of report 1 contain the runtime in seconds.
        let status = driver.transport.reports.get_mut(&1).unwrap();
        status[12..16].fill(0);

        let state = driver.read().unwrap();

        assert_eq!(state.runtime, None);
    }

    #[test]
    fn for_a_goldenmate_ups_1500va_10bkw01_ug_the_outlet_command_fails_before_it_writes_a_report() {
        let mut driver = goldenmate_ups_1500va();

        let error = driver
            .command(Command::ShutdownReturn {
                delay: Duration::from_mins(1),
            })
            .unwrap_err();

        assert!(matches!(error, DriverError::Unsupported(_)));
        assert!(driver.transport.sent.is_empty());
    }

    #[test]
    fn with_the_no_outlet_control_fix_the_outlet_command_fails_before_it_writes_a_report() {
        let quirk = Quirk {
            vendor_id: identity().vendor_id,
            product_id: None,
            model: None,
            fixes: vec![quirk::Fix::NoOutletControl],
        };
        let mut driver = HidDriver::new(
            identity(),
            &testing::descriptor(),
            FakeTransport::new(testing::on_mains()),
            &[quirk],
        )
        .unwrap();

        let error = driver
            .command(Command::ShutdownReturn {
                delay: Duration::from_mins(1),
            })
            .unwrap_err();

        assert!(matches!(error, DriverError::Unsupported(_)));
        assert!(driver.transport.sent.is_empty());
        assert!(!driver.capabilities().can_cut_outlets);
    }

    #[test]
    fn a_command_fails_when_the_ups_lacks_its_field() {
        // This UPS has only the `ACPresent` flag.
        let mut driver = HidDriver::new(
            identity(),
            &testing::status_descriptor(0xD0),
            FakeTransport::new(testing::on_mains()),
            &[],
        )
        .unwrap();

        let error = driver.command(Command::Beeper(true)).unwrap_err();

        assert!(matches!(
            error,
            DriverError::Unsupported(Command::Beeper(true))
        ));
    }
}

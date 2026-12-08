//! A driver for UPSes that implement the USB HID Power Device Class.

use std::io;

use tracing::debug;

use self::layout::{Key, Layout, Reports};
use super::{Driver, DriverError};
use crate::model::{BatteryTest, Command, DeviceIdentity, UpsState};

pub mod fixture;
pub mod layout;
#[cfg(test)]
mod testing;
pub mod usb;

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
}

impl<T: Transport> HidDriver<T> {
    /// Builds a driver for the device that `transport` exchanges reports with. `descriptor` is the
    /// device's report descriptor.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::Descriptor`] if the descriptor is invalid or doesn't describe a
    /// UPS.
    pub fn new(
        identity: DeviceIdentity,
        descriptor: &[u8],
        transport: T,
    ) -> Result<Self, DriverError> {
        Ok(Self {
            identity,
            layout: Layout::parse(descriptor)?,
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

        Ok(self.layout.decode(&reports)?)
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
            .report(key)
            .ok_or(DriverError::Unsupported(command))?;

        // The report may have other fields, so the driver reads the current report and changes
        // only this field.
        let mut report = self.transport.feature_report(id, length)?;
        self.layout.write(key, value, &mut report)?;
        self.transport.send_feature_report(&report)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::testing::FakeTransport;
    use super::*;
    use crate::model::{Percent, PowerSource};

    fn identity() -> DeviceIdentity {
        DeviceIdentity {
            vendor_id: 0x1234,
            product_id: 0x5678,
            model: "Made-up UPS".to_owned(),
            serial: None,
        }
    }

    fn driver(transport: FakeTransport) -> HidDriver<FakeTransport> {
        HidDriver::new(identity(), &testing::descriptor(), transport).unwrap()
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

    #[test]
    fn a_command_fails_when_the_ups_lacks_its_field() {
        // This UPS has only the `ACPresent` flag.
        let mut driver = HidDriver::new(
            identity(),
            &testing::status_descriptor(0xD0),
            FakeTransport::new(testing::on_mains()),
        )
        .unwrap();

        let error = driver.command(Command::Beeper(true)).unwrap_err();

        assert!(matches!(
            error,
            DriverError::Unsupported(Command::Beeper(true))
        ));
    }
}

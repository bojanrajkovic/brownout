//! Finds the UPS among the host's HID devices, and exchanges reports with it through the kernel's
//! hidraw device.

use std::io;

use hidapi::{HidApi, HidDevice, MAX_REPORT_DESCRIPTOR_SIZE};
use hut::{AsUsagePage, Power};

use super::quirk::Quirk;
use super::{HidDriver, Transport};
use crate::driver::DriverError;
use crate::model::DeviceIdentity;

/// Exchanges feature reports with a hidraw device.
pub struct UsbTransport(HidDevice);

impl Transport for UsbTransport {
    fn feature_report(&mut self, id: u8, length: usize) -> io::Result<Vec<u8>> {
        // hidapi reads the report ID from the first byte of the buffer.
        let mut report = vec![0; length.max(1)];
        report[0] = id;
        let read = self
            .0
            .get_feature_report(&mut report)
            .map_err(io::Error::other)?;
        report.truncate(read);

        Ok(report)
    }

    fn send_feature_report(&mut self, report: &[u8]) -> io::Result<()> {
        self.0.send_feature_report(report).map_err(io::Error::other)
    }
}

/// An open UPS, before brownout has parsed its report descriptor.
pub struct Device {
    pub identity: DeviceIdentity,
    pub descriptor: Vec<u8>,
    pub transport: UsbTransport,
}

impl Device {
    /// Builds the driver that reads this UPS, with the fixes of the entry in `quirks` that
    /// matches it.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::Descriptor`] if brownout can't use the UPS's report descriptor.
    pub fn into_driver(self, quirks: &[Quirk]) -> Result<HidDriver<UsbTransport>, DriverError> {
        HidDriver::new(self.identity, &self.descriptor, self.transport, quirks)
    }
}

/// Opens the host's UPS. A UPS is a HID device that has a collection with a usage from the Power
/// Device page.
///
/// # Errors
///
/// Returns:
///
/// - [`DriverError::Enumerate`] if brownout can't list the host's HID devices.
/// - [`DriverError::Disconnected`] if no UPS is connected to the host.
/// - [`DriverError::SeveralUpses`] if more than one UPS is connected.
/// - [`DriverError::Open`] if brownout can't open the UPS or read its report descriptor.
pub fn find() -> Result<Device, DriverError> {
    let api = HidApi::new().map_err(DriverError::Enumerate)?;
    // hidapi lists a device once for each of its collections.
    let mut upses: Vec<_> = api
        .device_list()
        .filter(|device| device.usage_page() == Power::UPS.usage_page_value())
        .collect();
    upses.sort_by_key(|device| device.path());
    upses.dedup_by_key(|device| device.path());
    let info = match upses.as_slice() {
        [] => return Err(DriverError::Disconnected),
        [info] => info,
        several => return Err(DriverError::SeveralUpses(several.len())),
    };

    let open_error = |source| DriverError::Open {
        path: info.path().to_string_lossy().into_owned(),
        source,
    };
    let device = api.open_path(info.path()).map_err(open_error)?;
    let mut descriptor = vec![0; MAX_REPORT_DESCRIPTOR_SIZE];
    let length = device
        .get_report_descriptor(&mut descriptor)
        .map_err(open_error)?;
    descriptor.truncate(length);

    Ok(Device {
        identity: DeviceIdentity {
            vendor_id: info.vendor_id(),
            product_id: info.product_id(),
            model: info.product_string().unwrap_or_default().trim().to_owned(),
            serial: info
                .serial_number()
                .map(str::trim)
                .filter(|serial| !serial.is_empty())
                .map(str::to_owned),
        },
        descriptor,
        transport: UsbTransport(device),
    })
}

//! Drivers read a UPS and send it commands.

use thiserror::Error;

use crate::model::{Command, DeviceIdentity, UpsState};

pub mod sim;
pub mod thread;

/// Why a driver couldn't read a UPS or send it a command.
#[derive(Debug, Error)]
pub enum DriverError {
    #[error("the UPS is disconnected")]
    Disconnected,
    #[error("found {found}, but this driver reads {expected}")]
    WrongDevice {
        expected: Box<DeviceIdentity>,
        found: Box<DeviceIdentity>,
    },
}

/// Reads one UPS and sends it commands.
///
/// The methods block, because USB HID calls block. Each driver runs on its own thread.
pub trait Driver: Send {
    fn identity(&self) -> &DeviceIdentity;

    /// Reads the UPS's current state.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if the UPS doesn't respond.
    fn read(&mut self) -> Result<UpsState, DriverError>;

    /// Sends `command` to the UPS.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if the UPS doesn't respond.
    fn command(&mut self, command: Command) -> Result<(), DriverError>;
}

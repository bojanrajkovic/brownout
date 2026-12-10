//! Drivers read a UPS and send it commands.

use std::error::Error as _;

use thiserror::Error;

use crate::model::{Capabilities, Command, DeviceIdentity, UpsState};

pub mod hid;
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
    #[error("found {0} UPSes, but brownout can read only one")]
    SeveralUpses(usize),
    #[error("can't list the host's HID devices")]
    Enumerate(#[source] hidapi::HidError),
    #[error("can't open the UPS at {path}")]
    Open {
        path: String,
        source: hidapi::HidError,
    },
    #[error("can't exchange a report with the UPS")]
    Io(#[from] std::io::Error),
    #[error("can't use the UPS's report descriptor")]
    Descriptor(#[from] hid::layout::LayoutError),
    #[error(transparent)]
    NoPowerStatus(#[from] hid::layout::NoPowerStatus),
    #[error("the UPS doesn't support {0:?}")]
    Unsupported(Command),
    #[error("can't write the command's value into the UPS's report")]
    Write(#[from] hid::layout::WriteError),
}

impl DriverError {
    /// Returns the message of this error, followed by the message of each error in its `source`
    /// chain. The last message is usually the most specific, such as "Permission denied".
    #[must_use]
    pub fn chain(&self) -> String {
        let mut text = self.to_string();
        let mut source = self.source();
        while let Some(cause) = source {
            text.push_str(": ");
            text.push_str(&cause.to_string());
            source = cause.source();
        }

        text
    }

    /// Returns whether another attempt can succeed. A disconnected UPS can reconnect, but an error
    /// such as an unsupported command recurs on every attempt.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Disconnected | Self::Enumerate(_) | Self::Open { .. } | Self::Io(_)
        )
    }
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

    /// Returns what the UPS reports and what it can do, as of the last successful read. The
    /// driver thread calls this once, after the first read.
    fn capabilities(&self) -> Capabilities;
}

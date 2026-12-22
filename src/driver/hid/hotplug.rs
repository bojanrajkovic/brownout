//! Listens for udev events and requests a poll for each one, so that the driver thread detects an
//! unplugged or reconnected UPS at once.

use std::io;
use std::sync::mpsc;

use tokio_stream::StreamExt;
use tokio_udev::{AsyncMonitorSocket, MonitorBuilder};
use tracing::{info, warn};

use crate::driver::thread::Request;

/// Starts a task that sends a poll request to the driver thread each time the socket from
/// [`listen`] receives an event.
///
/// An event for another HID device also causes a poll. If listening fails, brownout logs a warning,
/// and the driver thread detects changes at the next regular poll.
///
/// # Panics
///
/// Panics if it's called outside a Tokio runtime.
pub fn start(events: io::Result<AsyncMonitorSocket>, requests: mpsc::Sender<Request>) {
    let events = match events {
        Ok(events) => events,
        Err(error) => {
            warn!(%error, "can't listen for udev events");
            return;
        }
    };
    tokio::spawn(forward(events, requests));
}

/// Subscribes to udevd's events instead of the kernel's, because the kernel sends its event before
/// udevd applies the rule that gives brownout access to the device.
///
/// # Errors
///
/// Returns an error if brownout can't open the socket that receives the events.
///
/// # Panics
///
/// Panics if it's called outside a Tokio runtime.
pub fn listen() -> io::Result<AsyncMonitorSocket> {
    MonitorBuilder::new()?
        .match_subsystem("hidraw")?
        .listen()?
        .try_into()
}

async fn forward(mut events: AsyncMonitorSocket, requests: mpsc::Sender<Request>) {
    while let Some(event) = events.next().await {
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                warn!(%error, "stopped listening for udev events");
                return;
            }
        };
        info!(
            action = %event.event_type(),
            device = %event.sysname().display(),
            "udev reported an event for a hidraw device"
        );
        if requests.send(Request::Poll).is_err() {
            return;
        }
    }
}

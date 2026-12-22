//! The thread that polls one driver and publishes its readings.

use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{oneshot, watch};
use tracing::{info, warn};

use super::{Driver, DriverError};
use crate::model::{Capabilities, Command, DeviceIdentity, Reading, Snapshot};
use crate::telemetry;

/// A request that the driver thread handles between regular polls.
#[derive(Debug)]
pub enum Request {
    /// Send `command` to the UPS, and send the command's result to `reply`.
    Command {
        command: Command,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    /// Poll the UPS now. The next regular poll is due one interval later.
    Poll,
}

/// The channels that connect a driver thread to the rest of brownout.
#[derive(Debug)]
pub struct Handle {
    /// The latest reading. It's `Lost` until the first read succeeds.
    pub readings: watch::Receiver<Reading>,
    pub commands: mpsc::Sender<Request>,
    /// What the UPS reports and what it can do. The poller sets it once, after the first
    /// successful read and before it publishes the first `Live` reading.
    pub capabilities: Arc<OnceLock<Capabilities>>,
}

/// Starts a thread that reads a UPS every `interval` and publishes each reading.
///
/// `open` opens the UPS. The thread calls it at the start, and again at the next poll after a
/// read fails. The thread retries at every poll without backing off, because the shutdown policy
/// counts the time that the UPS is lost. The thread stops when every receiver of the readings
/// has been dropped.
///
/// # Errors
///
/// Returns an error if the OS can't start the thread.
pub fn spawn<D, O>(open: O, interval: Duration) -> io::Result<Handle>
where
    D: Driver + 'static,
    O: FnMut() -> Result<D, DriverError> + Send + 'static,
{
    let (publish, readings) = watch::channel(Reading::Lost {
        since: SystemTime::now(),
        last: None,
    });
    let (commands, requests) = mpsc::channel::<Request>();
    let mut poller = Poller::new(open);
    let capabilities = Arc::clone(&poller.capabilities);

    std::thread::Builder::new()
        .name("driver".to_owned())
        .spawn(move || {
            // The commands that were queued behind a poll request. The thread runs them after the
            // poll, because the poll can reopen a lost UPS.
            let mut waiting: Vec<(Command, oneshot::Sender<_>)> = Vec::new();
            while publish.send(poller.poll(SystemTime::now())).is_ok() {
                for (command, reply) in waiting.drain(..) {
                    // The caller may have stopped waiting for the result.
                    let _ = reply.send(poller.command(command));
                }
                let next_poll = Instant::now() + interval;
                // The thread handles requests between polls. The loop ends when the next poll is
                // due, even if more requests are waiting.
                loop {
                    let wait = next_poll.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        break;
                    }
                    match requests.recv_timeout(wait) {
                        Ok(Request::Command { command, reply }) => {
                            let _ = reply.send(poller.command(command));
                        }
                        Ok(Request::Poll) => {
                            // The thread polls once for all of the queued poll requests, so it
                            // collects only the commands.
                            waiting.extend(requests.try_iter().filter_map(
                                |request| match request {
                                    Request::Command { command, reply } => Some((command, reply)),
                                    Request::Poll => None,
                                },
                            ));
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => {
                            std::thread::sleep(wait);
                            break;
                        }
                    }
                }
            }
        })?;

    Ok(Handle {
        readings,
        commands,
        capabilities,
    })
}

/// Reads a driver and turns each result into a [`Reading`]. It reopens the UPS after a failure.
struct Poller<D, O> {
    open: O,
    device: Option<D>,
    /// The identity of the first UPS that the poller read. A reopened UPS must match it.
    identity: Option<DeviceIdentity>,
    last: Option<Snapshot>,
    lost_since: Option<SystemTime>,
    /// Consecutive failed polls.
    failures: u32,
    /// The capabilities of the first UPS that the poller read.
    capabilities: Arc<OnceLock<Capabilities>>,
}

impl<D, O> Poller<D, O>
where
    D: Driver,
    O: FnMut() -> Result<D, DriverError>,
{
    fn new(open: O) -> Self {
        Self {
            open,
            device: None,
            identity: None,
            last: None,
            lost_since: None,
            failures: 0,
            capabilities: Arc::default(),
        }
    }

    fn poll(&mut self, now: SystemTime) -> Reading {
        match self.read(now) {
            Ok(snapshot) => {
                if self.failures > 0 {
                    telemetry::counters().driver_reconnects.add(1, &[]);
                    info!(
                        ups = %snapshot.identity,
                        failures = self.failures,
                        "the UPS responds again"
                    );
                }
                self.failures = 0;
                self.lost_since = None;
                self.last = Some(snapshot.clone());

                Reading::Live(snapshot)
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                telemetry::counters().driver_errors.add(1, &[]);
                let since = *self.lost_since.get_or_insert(now);
                let ups = self.identity.as_ref().map(tracing::field::display);
                let error = error.chain();
                warn!(
                    ups,
                    error,
                    failures = self.failures,
                    "reading the UPS failed"
                );

                Reading::Lost {
                    since,
                    last: self.last.clone(),
                }
            }
        }
    }

    /// Reads the UPS, and opens it first if it's closed. A failed read leaves the UPS closed.
    fn read(&mut self, now: SystemTime) -> Result<Snapshot, DriverError> {
        let mut device = if let Some(device) = self.device.take() {
            device
        } else {
            self.open()?
        };
        let snapshot = Snapshot {
            at: now,
            state: device.read()?,
            identity: device.identity().clone(),
        };
        if self.identity.is_none() {
            self.identity = Some(snapshot.identity.clone());
            // The poller sets the capabilities once, before the thread publishes its first
            // snapshot, so a reader that receives a snapshot can also read the capabilities.
            let _ = self.capabilities.set(device.capabilities());
        }
        self.device = Some(device);

        Ok(snapshot)
    }

    /// Opens the UPS and checks that it's the one that the poller read first.
    fn open(&mut self) -> Result<D, DriverError> {
        let device = (self.open)()?;
        match &self.identity {
            Some(expected) if device.identity() != expected => Err(DriverError::WrongDevice {
                expected: Box::new(expected.clone()),
                found: Box::new(device.identity().clone()),
            }),
            _ => Ok(device),
        }
    }

    fn command(&mut self, command: Command) -> Result<(), DriverError> {
        self.device
            .as_mut()
            .ok_or(DriverError::Disconnected)?
            .command(command)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::driver::sim::{Scenario, SimDriver};
    use crate::model::UpsState;

    /// The UPS is lost from 10 s to 20 s.
    const LOST_FOR_10S: &str = r#"
        [[step]]
        at = "10s"
        lost = true

        [[step]]
        at = "20s"
        lost = false
    "#;

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    type Sim = SimDriver<Box<dyn FnMut() -> Duration + Send>>;

    /// Builds a poller for a simulated UPS, and a handle that sets the scenario time in seconds.
    fn poller(
        scenario: &str,
    ) -> (
        Poller<Sim, impl FnMut() -> Result<Sim, DriverError>>,
        Arc<AtomicU64>,
    ) {
        let scenario: Scenario = scenario.parse().unwrap();
        let seconds = Arc::new(AtomicU64::new(0));
        let open = {
            let seconds = Arc::clone(&seconds);
            move || {
                let seconds = Arc::clone(&seconds);
                let clock = move || Duration::from_secs(seconds.load(Ordering::Relaxed));
                Ok(SimDriver::new(scenario.clone(), Box::new(clock) as _))
            }
        };
        (Poller::new(open), seconds)
    }

    /// A UPS with another identity. The poller must reject it without reading it.
    struct OtherUps(DeviceIdentity);

    impl Driver for OtherUps {
        fn identity(&self) -> &DeviceIdentity {
            &self.0
        }

        fn read(&mut self) -> Result<UpsState, DriverError> {
            unreachable!("the poller read a UPS with the wrong identity")
        }

        fn command(&mut self, _: Command) -> Result<(), DriverError> {
            unreachable!("the poller sent a command to a UPS with the wrong identity")
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                can_cut_outlets: true,
                reports_runtime: true,
            }
        }
    }

    #[test]
    fn a_successful_read_publishes_a_live_snapshot() {
        let (mut poller, _) = poller(LOST_FOR_10S);

        let Reading::Live(snapshot) = poller.poll(at(5)) else {
            panic!("the reading wasn't live");
        };

        assert_eq!(snapshot.at, at(5));
        assert_eq!(snapshot.identity.model, "Simulated UPS");
    }

    #[test]
    fn a_failed_read_publishes_lost_with_the_last_snapshot_and_the_time_of_the_first_failure() {
        let (mut poller, seconds) = poller(LOST_FOR_10S);
        let Reading::Live(last) = poller.poll(at(8)) else {
            panic!("the reading wasn't live");
        };

        seconds.store(10, Ordering::Relaxed);
        poller.poll(at(10));
        let reading = poller.poll(at(12));

        assert_eq!(
            reading,
            Reading::Lost {
                since: at(10),
                last: Some(last)
            }
        );
    }

    #[test]
    fn the_poller_reopens_the_ups_after_a_failed_read() {
        let (mut poller, seconds) = poller(LOST_FOR_10S);
        seconds.store(10, Ordering::Relaxed);
        poller.poll(at(10));

        seconds.store(20, Ordering::Relaxed);
        let reading = poller.poll(at(20));

        assert!(matches!(reading, Reading::Live(_)), "{reading:?}");
        assert_eq!(poller.failures, 0);
    }

    #[test]
    fn a_reopened_ups_with_another_identity_stays_lost() {
        let mut opens = 0;
        let mut poller = Poller::new(|| {
            opens += 1;
            Ok(OtherUps(DeviceIdentity {
                vendor_id: 0x0764,
                product_id: 0x0501,
                model: "A UPS".to_owned(),
                serial: Some(format!("serial-{opens}")),
            }))
        });
        // Sets the expected identity, as if the poller had read a first UPS and then lost it.
        poller.identity = Some(DeviceIdentity {
            vendor_id: 0x0764,
            product_id: 0x0501,
            model: "A UPS".to_owned(),
            serial: Some("serial-0".to_owned()),
        });

        let reading = poller.poll(at(0));

        assert!(matches!(reading, Reading::Lost { .. }), "{reading:?}");
    }

    #[test]
    fn a_command_fails_while_the_ups_is_lost() {
        let (mut poller, seconds) = poller(LOST_FOR_10S);
        seconds.store(10, Ordering::Relaxed);
        poller.poll(at(10));

        let result = poller.command(Command::Beeper(true));

        assert!(matches!(result, Err(DriverError::Disconnected)));
    }

    #[test]
    fn the_first_successful_read_sets_the_expected_identity() {
        let (mut poller, seconds) = poller(
            r#"
            [[step]]
            at = "0s"
            lost = true

            [[step]]
            at = "10s"
            lost = false
            "#,
        );
        poller.poll(at(0));
        assert_eq!(poller.identity, None);

        seconds.store(10, Ordering::Relaxed);
        poller.poll(at(10));

        assert!(poller.identity.is_some());
    }

    #[tokio::test]
    async fn the_thread_publishes_readings_and_runs_commands() {
        let scenario: Scenario = LOST_FOR_10S.parse().unwrap();
        let mut handle = spawn(
            move || Ok(SimDriver::new(scenario.clone(), || Duration::ZERO)),
            Duration::from_millis(1),
        )
        .unwrap();

        let (reply, result) = oneshot::channel();
        handle
            .readings
            .wait_for(|reading| matches!(reading, Reading::Live(_)))
            .await
            .unwrap();
        handle
            .commands
            .send(Request::Command {
                command: Command::Beeper(false),
                reply,
            })
            .unwrap();
        result.await.unwrap().unwrap();
        let reading = handle
            .readings
            .wait_for(|reading| {
                matches!(reading, Reading::Live(s) if s.state.beeper_enabled == Some(false))
            })
            .await
            .unwrap()
            .clone();

        assert!(matches!(reading, Reading::Live(_)));
    }

    #[tokio::test]
    async fn a_poll_request_publishes_a_reading_before_the_next_regular_poll() {
        let scenario: Scenario = LOST_FOR_10S.parse().unwrap();
        let mut handle = spawn(
            move || Ok(SimDriver::new(scenario.clone(), || Duration::ZERO)),
            Duration::from_hours(1),
        )
        .unwrap();
        handle
            .readings
            .wait_for(|reading| matches!(reading, Reading::Live(_)))
            .await
            .unwrap();

        handle.commands.send(Request::Poll).unwrap();

        tokio::time::timeout(Duration::from_secs(10), handle.readings.changed())
            .await
            .expect("the thread didn't poll early")
            .unwrap();
    }

    /// A simulated UPS that counts its reads. Each read waits until the test drops the sender of
    /// `gate`.
    struct GatedUps {
        ups: Sim,
        gate: mpsc::Receiver<()>,
        reads: Arc<AtomicU64>,
    }

    impl Driver for GatedUps {
        fn identity(&self) -> &DeviceIdentity {
            self.ups.identity()
        }

        fn read(&mut self) -> Result<UpsState, DriverError> {
            let _ = self.gate.recv();
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.ups.read()
        }

        fn command(&mut self, command: Command) -> Result<(), DriverError> {
            self.ups.command(command)
        }

        fn capabilities(&self) -> Capabilities {
            self.ups.capabilities()
        }
    }

    #[tokio::test]
    async fn a_command_waits_for_one_poll_when_several_poll_requests_are_queued() {
        let (open_gate, gate) = mpsc::channel();
        let reads = Arc::new(AtomicU64::new(0));
        let mut ups = Some(GatedUps {
            ups: SimDriver::new(LOST_FOR_10S.parse().unwrap(), Box::new(|| Duration::ZERO)),
            gate,
            reads: Arc::clone(&reads),
        });
        let handle = spawn(move || Ok(ups.take().unwrap()), Duration::from_hours(1)).unwrap();

        // The first read is still waiting, so all of these requests are queued behind it.
        for _ in 0..8 {
            handle.commands.send(Request::Poll).unwrap();
        }
        let (reply, result) = oneshot::channel();
        handle
            .commands
            .send(Request::Command {
                command: Command::Beeper(false),
                reply,
            })
            .unwrap();
        drop(open_gate);
        result.await.unwrap().unwrap();

        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }
}

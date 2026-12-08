//! Server mode reads the UPS, runs the shutdown policy, and carries out the policy's actions.

use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{fs, io};

use thiserror::Error;
use tracing::{error, info, warn};

use crate::config::{DriverConfig, ServerConfig};
use crate::driver::sim::{Scenario, SimDriver};
use crate::driver::thread::{self, Handle};
use crate::model::UpsState;
use crate::policy::{Action, Event, Machine, MissingReading, ShutdownPolicy, State};
use crate::shutdown::{Host, KillPowerFlag};

/// The longest time between two checks of the policy's timers.
const MAX_TICK: Duration = Duration::from_secs(1);

/// Settings for [`run`] that don't come from the config file.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// How often the driver reads the UPS.
    pub poll_interval: Duration,
    /// Whether [`run`] returns after the policy powers the host off. A dry run sets this, because
    /// the host stays up and `run` would otherwise loop forever.
    pub stop_after_power_off: bool,
}

/// Why server mode stopped.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("can't read the scenario file {}", path.display())]
    ReadScenario { path: PathBuf, source: io::Error },
    #[error("the scenario file {} is invalid", path.display())]
    ParseScenario {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("this version of brownout can't read a USB HID UPS")]
    NoHidDriver,
    #[error("can't start the driver thread")]
    StartThread(#[source] io::Error),
    #[error(transparent)]
    MissingReading(#[from] MissingReading),
    #[error("the driver thread stopped")]
    DriverStopped,
}

/// Runs server mode. If `options.stop_after_power_off` is set, it returns `Ok` after the policy
/// powers the host off.
///
/// # Errors
///
/// Returns [`ServerError`] if the driver can't start or stops, or if the UPS doesn't report a
/// reading that a configured trigger needs.
pub async fn run(
    config: ServerConfig,
    options: Options,
    mut host: impl Host,
) -> Result<(), ServerError> {
    let policy = config.shutdown.policy;
    let Handle {
        mut readings,
        commands: _commands,
    } = start_driver(&config.ups.driver, options.poll_interval)?;

    let mut machine = if host.shutdown_in_progress() {
        warn!("resuming the shutdown that an earlier brownout process started");
        Machine::resume_shutdown(policy.clone(), Instant::now())
    } else {
        Machine::new(policy.clone())
    };
    let mut tick = tokio::time::interval(options.poll_interval.min(MAX_TICK));
    let mut identity = None;

    loop {
        let event = tokio::select! {
            changed = readings.changed() => {
                changed.map_err(|_| ServerError::DriverStopped)?;
                let reading = readings.borrow_and_update().clone();
                // A `Lost` reading can be the first reading with a snapshot, because the channel
                // stores only the latest reading.
                if let Some(snapshot) = reading.snapshot()
                    && identity.is_none()
                {
                    info!(ups = %snapshot.identity, "reading the UPS");
                    identity = Some(snapshot.identity.clone());
                    check_readings(&policy, &snapshot.state, machine.state())?;
                }
                Event::Reading(Box::new(reading))
            }
            _ = tick.tick() => Event::Tick,
        };

        for action in machine.handle(event, Instant::now()) {
            match action {
                Action::StateChanged { state, trigger } => {
                    info!(?state, ?trigger, "the policy changed state");
                }
                Action::WriteKillPowerFlag => {
                    if let Some(identity) = &identity {
                        host.write_kill_power_flag(&KillPowerFlag {
                            outlet_off_after: config.shutdown.outlet_off_after,
                            identity: identity.clone(),
                        });
                    } else {
                        // The policy starts a shutdown only after a reading with a snapshot.
                        error!(
                            "can't write the kill-power flag, because no reading has identified the \
                             UPS"
                        );
                    }
                }
                Action::OrderShutdown(client) => {
                    error!(
                        ?client,
                        "this version of brownout can't order a client to shut down"
                    );
                }
                Action::PowerOffSelf => {
                    host.power_off();
                    if options.stop_after_power_off {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Checks that the UPS reports every reading that a configured trigger needs. Once a shutdown has
/// started, it logs a missing reading and returns `Ok`, because the host must still power off.
fn check_readings(
    policy: &ShutdownPolicy,
    ups: &UpsState,
    state: State,
) -> Result<(), MissingReading> {
    match (policy.check_readings(ups), state) {
        (Err(error), State::ShuttingDown | State::PoweringOff) => {
            error!(%error, "continuing the shutdown");
            Ok(())
        }
        (result, _) => result,
    }
}

fn start_driver(driver: &DriverConfig, poll_interval: Duration) -> Result<Handle, ServerError> {
    match driver {
        DriverConfig::Hid => Err(ServerError::NoHidDriver),
        DriverConfig::Sim { scenario: path } => {
            let text = fs::read_to_string(path).map_err(|source| ServerError::ReadScenario {
                path: path.clone(),
                source,
            })?;
            let scenario: Scenario = text.parse().map_err(|source| ServerError::ParseScenario {
                path: path.clone(),
                source: Box::new(source),
            })?;
            // Every driver that the thread opens measures time from `start`, so a reopened driver
            // continues the scenario instead of restarting it.
            let start = Instant::now();
            let open = move || Ok(SimDriver::new(scenario.clone(), move || start.elapsed()));

            thread::spawn(open, poll_interval).map_err(ServerError::StartThread)
        }
    }
}

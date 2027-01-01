//! Carries out the shutdown policy's actions on the host that brownout runs on.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{error, info, warn};
use zbus::OwnedObjectPath;

use crate::driver::hid::quirk::Quirk;
use crate::driver::{Driver, DriverError};
use crate::model::{Command, DeviceIdentity};

/// How long to wait before asking logind again to power off.
const POWER_OFF_RETRY: Duration = Duration::from_secs(5);

/// How often a stopping client checks whether other units are still stopping.
const STOP_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// logind's `SD_LOGIND_SKIP_INHIBITORS` flag, which makes a power-off ignore block inhibitors.
const SKIP_INHIBITORS: u64 = 1 << 4;

/// The record that a shutdown has started. The shutdown hook reads it to send the outlet command
/// to the right UPS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KillPowerFlag {
    /// The time from the outlet command until the UPS cuts power to its outlets.
    #[serde(with = "humantime_serde")]
    pub outlet_off_after: Duration,
    pub identity: DeviceIdentity,
    /// Whether the UPS accepts the outlet command once the server has applied the UPS's quirks.
    /// `kill-power` skips the command when it's `false`. Flags from older servers lack this
    /// field, so a missing field reads as `true`.
    #[serde(default = "can_cut_outlets_by_default")]
    pub can_cut_outlets: bool,
    /// The name of the shutdown group that the shutdown has reached. It's `None` in these
    /// cases:
    ///
    /// - The config has no groups.
    /// - An older server wrote the flag.
    /// - Every group has shut down early, and the remaining clients are in no group.
    ///
    /// In each case, the server has already ordered every group to shut down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The names of the groups that the server ordered to shut down early.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ordered_early: Vec<String>,
    /// The `[[quirk]]` entries of the server's config file. `kill-power` adds them to the built-in
    /// quirks, so it applies the same fixes as the server without reading the config file.
    #[serde(default, rename = "quirk", skip_serializing_if = "Vec::is_empty")]
    pub quirks: Vec<Quirk>,
}

fn can_cut_outlets_by_default() -> bool {
    true
}

impl KillPowerFlag {
    /// Writes the flag to `path`. A reader sees the whole file or no file, because `write` writes
    /// the flag to a temporary file and then renames that file to `path`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error if the file can't be written or renamed.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let text = toml::to_string(self).map_err(io::Error::other)?;
        let temporary = path.with_extension("tmp");

        let mut file = fs::File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    }

    /// Reads the flag that [`KillPowerFlag::write`] wrote to `path`.
    ///
    /// # Errors
    ///
    /// Returns [`ReadFlagError`] if the file can't be read, or if it isn't a flag file.
    pub fn read(path: &Path) -> Result<Self, ReadFlagError> {
        let text = fs::read_to_string(path).map_err(|source| ReadFlagError::Read {
            path: path.to_owned(),
            source,
        })?;

        toml::from_str(&text).map_err(|source| ReadFlagError::Parse {
            path: path.to_owned(),
            source: Box::new(source),
        })
    }
}

/// Why brownout couldn't read the kill-power flag.
#[derive(Debug, Error)]
pub enum ReadFlagError {
    #[error("can't read the kill-power flag {}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("the kill-power flag {} is invalid", path.display())]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
}

/// Tells the UPS that `flag` identifies to cut power to its outlets after the flag's delay, and to
/// restore power when mains power returns.
///
/// `open` opens the host's UPS. If the UPS is disconnected, or a USB read or write fails, this
/// function waits for `retry` and tries again, until `give_up_after` has passed. It sends the
/// command only to the UPS that `flag` identifies.
///
/// # Errors
///
/// Returns [`KillPowerError::WrongUps`] if the host's UPS isn't the one in the flag. Returns
/// [`KillPowerError::Driver`] at once for an error that another attempt can't fix, and after
/// `give_up_after` for any other error.
pub fn kill_power<D: Driver>(
    flag: &KillPowerFlag,
    mut open: impl FnMut() -> Result<D, DriverError>,
    retry: Duration,
    give_up_after: Duration,
) -> Result<(), KillPowerError> {
    let command = Command::ShutdownReturn {
        delay: flag.outlet_off_after,
    };

    let start = Instant::now();
    loop {
        let error = match open() {
            Ok(mut ups) if ups.identity() == &flag.identity => match ups.command(command) {
                Ok(()) => return Ok(()),
                Err(error) => error,
            },
            Ok(ups) => {
                return Err(KillPowerError::WrongUps {
                    expected: Box::new(flag.identity.clone()),
                    found: Box::new(ups.identity().clone()),
                });
            }
            Err(error) => error,
        };
        if !error.is_transient() || start.elapsed() >= give_up_after {
            return Err(error.into());
        }

        let error = error.chain();
        warn!(
            error,
            "the outlet command failed, and brownout will try again"
        );
        thread::sleep(retry);
    }
}

/// Why brownout couldn't send the outlet command.
#[derive(Debug, Error)]
pub enum KillPowerError {
    #[error("the host's UPS is {found}, but the flag file identifies {expected}")]
    WrongUps {
        expected: Box<DeviceIdentity>,
        found: Box<DeviceIdentity>,
    },
    #[error(transparent)]
    Driver(#[from] DriverError),
}

/// A shutdown that an earlier brownout process started and that hasn't finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartedShutdown {
    InGroup {
        /// The name of the group that the shutdown had reached.
        group: String,
        /// The names of the groups that the earlier process had ordered to shut down early.
        ordered_early: Vec<String>,
    },
    /// The earlier process had already ordered every group to shut down.
    AfterLastGroup,
    /// brownout can't read the kill-power flag.
    Unknown,
}

/// What the shutdown policy does to the host that brownout runs on.
///
/// Each method logs a failure instead of returning it, because a failed action must not stop the
/// shutdown.
pub trait Host: Send {
    fn started_shutdown(&self) -> Option<StartedShutdown>;

    fn write_kill_power_flag(&mut self, flag: &KillPowerFlag);

    /// Starts powering the host off, and returns before the host powers off.
    fn power_off(&mut self);
}

/// The host that brownout runs on. It writes the flag file and powers the host off through logind.
#[derive(Debug)]
pub struct LocalHost {
    pub kill_power_flag: PathBuf,
}

impl Host for LocalHost {
    fn started_shutdown(&self) -> Option<StartedShutdown> {
        let path = &self.kill_power_flag;
        let exists = path.try_exists().unwrap_or_else(|error| {
            error!(path = %path.display(), %error, "can't check for the kill-power flag");
            false
        });

        exists.then(|| match KillPowerFlag::read(path) {
            Ok(flag) => match flag.group {
                Some(group) => StartedShutdown::InGroup {
                    group,
                    ordered_early: flag.ordered_early,
                },
                None => StartedShutdown::AfterLastGroup,
            },
            Err(error) => {
                // The file shows that a shutdown started, even if its contents are damaged.
                error!(
                    error = &error as &dyn std::error::Error,
                    "can't read the group from the kill-power flag"
                );
                StartedShutdown::Unknown
            }
        })
    }

    fn write_kill_power_flag(&mut self, flag: &KillPowerFlag) {
        let path = &self.kill_power_flag;
        match flag.write(path) {
            Ok(()) => info!(path = %path.display(), "wrote the kill-power flag"),
            Err(error) => error!(
                path = %path.display(),
                %error,
                "writing the kill-power flag failed, so the UPS will keep its outlets on"
            ),
        }
    }

    /// Asks logind to power off, and asks again every few seconds until logind accepts.
    fn power_off(&mut self) {
        tokio::spawn(async {
            let mut attempts = 0_u32;
            loop {
                attempts += 1;
                match logind_power_off().await {
                    Ok(()) => {
                        info!(attempts, "logind accepted the power-off request");
                        return;
                    }
                    Err(error) => error!(attempts, %error, "the power-off request failed"),
                }
                tokio::time::sleep(POWER_OFF_RETRY).await;
            }
        });
    }
}

/// Powers the host off through logind. logind ignores block inhibitors but waits for delay
/// inhibitors, such as kubelet's.
async fn logind_power_off() -> zbus::Result<()> {
    let connection = zbus::Connection::system().await?;
    let logind = zbus_systemd::login1::ManagerProxy::new(&connection).await?;

    match logind.power_off_with_flags(SKIP_INHIBITORS).await {
        Err(error) if rejects_skip_inhibitors(&error) => {
            // On a logind before systemd 257, the polkit rule lets `PowerOff` ignore block
            // inhibitors.
            warn!(
                %error,
                "logind rejected the skip-inhibitors flag, so brownout calls PowerOff without it"
            );
            // `false` means logind doesn't ask a person to authenticate.
            logind.power_off(false).await
        }
        result => result,
    }
}

/// Returns whether `error` is one that a logind before systemd 257 returns when it rejects the
/// skip-inhibitors flag. An old logind returns `InvalidArgs` for a flag that it doesn't know, or
/// `UnknownMethod` if it doesn't have `PowerOffWithFlags`.
fn rejects_skip_inhibitors(error: &zbus::Error) -> bool {
    // zbus reports an error reply with a standard D-Bus name as `Error::FDO`.
    let zbus::Error::FDO(error) = error else {
        return false;
    };

    matches!(
        **error,
        zbus::fdo::Error::InvalidArgs(_) | zbus::fdo::Error::UnknownMethod(_)
    )
}

/// Waits until systemd has stopped every unit except brownout and the units that stop after
/// brownout. The client keeps its stream to the server open until this function returns.
///
/// If a call to systemd fails, this function logs the error and returns. The client then
/// disconnects early, and the shutdown continues.
pub async fn wait_for_other_units() {
    if let Err(error) = other_units_stopped().await {
        warn!(%error, "can't check whether other units are still stopping, so brownout stops now");
    }
}

async fn other_units_stopped() -> zbus::Result<()> {
    let connection = zbus::Connection::system().await?;
    let systemd = zbus_systemd::systemd1::ManagerProxy::new(&connection).await?;
    let own_unit = systemd.get_unit_by_pid(std::process::id()).await?;

    let mut last = Vec::new();
    let mut checks_without_jobs = 0;
    loop {
        let stopping = still_stopping(systemd.list_jobs().await?, &own_unit);
        if stopping.is_empty() {
            // After a unit stops, there's a short delay before systemd starts the stop jobs that
            // were waiting for that unit. `stopping` can be empty during the delay, so brownout
            // stops only when `stopping` is empty twice in a row.
            checks_without_jobs += 1;
            if checks_without_jobs == 2 {
                info!("the host's other units have stopped");
                return Ok(());
            }
        } else {
            checks_without_jobs = 0;
            if stopping != last {
                info!(units = ?stopping, "waiting for other units to stop");
            }
        }
        last = stopping;
        tokio::time::sleep(STOP_CHECK_INTERVAL).await;
    }
}

/// A job from systemd's `ListJobs` method. The fields are, in order:
///
/// 1. The job's ID.
/// 2. The unit's name.
/// 3. The job's type.
/// 4. The job's state.
/// 5. The job's path.
/// 6. The unit's path.
type Job = (
    u32,
    String,
    String,
    String,
    OwnedObjectPath,
    OwnedObjectPath,
);

/// Returns the names of the units that systemd is stopping now, except `own_unit`.
///
/// The result includes only running jobs. A waiting job waits for another job to finish, so when
/// no other job is running, the remaining jobs are waiting for `own_unit` to stop.
fn still_stopping(jobs: Vec<Job>, own_unit: &OwnedObjectPath) -> Vec<String> {
    jobs.into_iter()
        .filter(|(_, _, kind, state, _, unit)| {
            kind == "stop" && state == "running" && unit != own_unit
        })
        .map(|(_, name, ..)| name)
        .collect()
}

/// The host for a dry run. It logs each action instead of performing it.
#[derive(Debug)]
pub struct DryRunHost;

impl Host for DryRunHost {
    fn started_shutdown(&self) -> Option<StartedShutdown> {
        None
    }

    fn write_kill_power_flag(&mut self, flag: &KillPowerFlag) {
        info!(
            ups = %flag.identity,
            outlet_off_after = ?flag.outlet_off_after,
            "dry run: would write the kill-power flag"
        );
    }

    fn power_off(&mut self) {
        info!("dry run: would power the host off through logind");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::model::{Capabilities, UpsState};

    #[test]
    fn the_flag_file_has_the_outlet_delay_and_the_ups_identity() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("killpower");
        let flag = KillPowerFlag {
            outlet_off_after: Duration::from_secs(60),
            identity: DeviceIdentity {
                vendor_id: 0x0764,
                product_id: 0x0501,
                model: "CP1500PFCLCD".to_owned(),
                serial: None,
            },
            can_cut_outlets: true,
            group: None,
            ordered_early: Vec::new(),
            quirks: Vec::new(),
        };

        flag.write(&path).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "outlet_off_after = \"1m\"\ncan_cut_outlets = true\n\n[identity]\nvendor_id = 1892\nproduct_id = 1281\nmodel = \"CP1500PFCLCD\"\n"
        );
        assert!(!path.with_extension("tmp").exists());
    }

    #[test]
    fn a_client_waits_only_for_other_units_that_are_stopping_now() {
        let job = |name: &str, kind: &str, state: &str| {
            let unit = format!("/org/freedesktop/systemd1/unit/{name}");
            (
                1,
                name.to_owned(),
                kind.to_owned(),
                state.to_owned(),
                OwnedObjectPath::try_from("/org/freedesktop/systemd1/job/1").unwrap(),
                OwnedObjectPath::try_from(unit).unwrap(),
            )
        };
        let own_unit = job("brownout", "stop", "running").5;

        let units = still_stopping(
            vec![
                job("brownout", "stop", "running"),
                job("app", "stop", "running"),
                job("network", "stop", "waiting"),
                job("poweroff", "start", "running"),
            ],
            &own_unit,
        );

        assert_eq!(units, ["app"]);
    }

    #[test]
    fn a_started_shutdown_has_the_group_from_the_flag() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = LocalHost {
            kill_power_flag: directory.path().join("killpower"),
        };
        assert_eq!(host.started_shutdown(), None);

        host.write_kill_power_flag(&KillPowerFlag {
            group: Some("databases".to_owned()),
            ordered_early: vec!["lab".to_owned()],
            ..flag()
        });
        assert_eq!(
            host.started_shutdown(),
            Some(StartedShutdown::InGroup {
                group: "databases".to_owned(),
                ordered_early: vec!["lab".to_owned()],
            })
        );

        host.write_kill_power_flag(&KillPowerFlag {
            group: None,
            ..flag()
        });
        assert_eq!(
            host.started_shutdown(),
            Some(StartedShutdown::AfterLastGroup)
        );

        // A flag that brownout can't read still means that a shutdown started.
        fs::write(&host.kill_power_flag, "damaged").unwrap();
        assert_eq!(host.started_shutdown(), Some(StartedShutdown::Unknown));
    }

    fn flag() -> KillPowerFlag {
        KillPowerFlag {
            outlet_off_after: Duration::from_mins(1),
            identity: identity("CP1500PFCLCD"),
            can_cut_outlets: true,
            group: None,
            ordered_early: Vec::new(),
            quirks: Vec::new(),
        }
    }

    #[test]
    fn a_flag_without_can_cut_outlets_says_the_ups_can_cut_its_outlets() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("killpower");
        fs::write(
            &path,
            "outlet_off_after = \"1m\"\n\n[identity]\nvendor_id = 1892\nproduct_id = 1281\nmodel = \"CP1500PFCLCD\"\n",
        )
        .unwrap();

        assert_eq!(KillPowerFlag::read(&path).unwrap(), flag());
    }

    fn identity(model: &str) -> DeviceIdentity {
        DeviceIdentity {
            vendor_id: 0x0764,
            product_id: 0x0501,
            model: model.to_owned(),
            serial: None,
        }
    }

    #[test]
    fn read_returns_the_flag_that_write_wrote() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("killpower");

        let quirks = [
            r#"
            vendor_id = 0x0764
            model = "CP1500PFCLCD"
            fixes = [
                { fix = "scale", value = "battery_voltage", factor = 1.5 },
                { fix = "zero_startup_delay" },
            ]
            "#,
            "vendor_id = 0x0764
            fixes = []",
        ]
        .map(|quirk| toml::from_str(quirk).unwrap());
        let flag = KillPowerFlag {
            quirks: quirks.to_vec(),
            ..flag()
        };

        flag.write(&path).unwrap();

        assert_eq!(KillPowerFlag::read(&path).unwrap(), flag);
    }

    #[test]
    fn read_rejects_a_file_that_is_not_a_flag() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("killpower");
        fs::write(&path, "outlet_off_after = \"soon\"\n").unwrap();

        let error = KillPowerFlag::read(&path).unwrap_err();

        assert!(matches!(error, ReadFlagError::Parse { .. }));
    }

    /// A UPS that records each command in `sent`.
    struct FakeUps<'a> {
        identity: DeviceIdentity,
        sent: &'a Mutex<Vec<Command>>,
    }

    impl Driver for FakeUps<'_> {
        fn identity(&self) -> &DeviceIdentity {
            &self.identity
        }

        fn read(&mut self) -> Result<UpsState, DriverError> {
            unreachable!("`kill_power` never calls `read`")
        }

        fn command(&mut self, command: Command) -> Result<(), DriverError> {
            self.sent.lock().unwrap().push(command);
            Ok(())
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                can_cut_outlets: true,
                reports_runtime: true,
            }
        }
    }

    const RETRY: Duration = Duration::from_millis(1);
    const GIVE_UP_AFTER: Duration = Duration::from_millis(50);

    #[test]
    fn kill_power_sends_the_outlet_command_with_the_delay_from_the_flag() {
        let sent = Mutex::new(Vec::new());
        let open = || {
            Ok(FakeUps {
                identity: identity("CP1500PFCLCD"),
                sent: &sent,
            })
        };

        kill_power(&flag(), open, RETRY, GIVE_UP_AFTER).unwrap();

        assert_eq!(
            *sent.lock().unwrap(),
            [Command::ShutdownReturn {
                delay: Duration::from_mins(1)
            }]
        );
    }

    #[test]
    fn kill_power_tries_again_while_the_ups_is_disconnected() {
        let sent = Mutex::new(Vec::new());
        let mut attempts = 0;
        let open = || {
            attempts += 1;
            if attempts < 3 {
                return Err(DriverError::Disconnected);
            }
            Ok(FakeUps {
                identity: identity("CP1500PFCLCD"),
                sent: &sent,
            })
        };

        kill_power(&flag(), open, RETRY, GIVE_UP_AFTER).unwrap();

        assert_eq!(attempts, 3);
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn kill_power_gives_up_and_returns_the_last_error() {
        let open = || Err::<FakeUps<'_>, _>(DriverError::Disconnected);

        let error = kill_power(&flag(), open, RETRY, GIVE_UP_AFTER).unwrap_err();

        assert!(matches!(
            error,
            KillPowerError::Driver(DriverError::Disconnected)
        ));
    }

    #[test]
    fn kill_power_stops_at_an_error_that_another_attempt_cannot_fix() {
        let mut attempts = 0;
        let open = || {
            attempts += 1;
            Err::<FakeUps<'_>, _>(DriverError::SeveralUpses(2))
        };

        let error = kill_power(&flag(), open, RETRY, GIVE_UP_AFTER).unwrap_err();

        assert!(matches!(
            error,
            KillPowerError::Driver(DriverError::SeveralUpses(2))
        ));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn kill_power_rejects_a_ups_that_differs_from_the_flag() {
        let sent = Mutex::new(Vec::new());
        let open = || {
            Ok(FakeUps {
                identity: identity("OR500LCDRM1U"),
                sent: &sent,
            })
        };

        let error = kill_power(&flag(), open, RETRY, GIVE_UP_AFTER).unwrap_err();

        assert!(matches!(error, KillPowerError::WrongUps { .. }));
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn only_invalid_args_and_unknown_method_mean_logind_rejected_the_flag() {
        let reply = |error: zbus::fdo::Error| zbus::Error::from(error);

        assert!(rejects_skip_inhibitors(&reply(
            zbus::fdo::Error::InvalidArgs("Invalid flags parameter".to_owned())
        )));
        assert!(rejects_skip_inhibitors(&reply(
            zbus::fdo::Error::UnknownMethod("PowerOffWithFlags".to_owned())
        )));
        // logind returns this error when polkit denies the power-off, and `PowerOff` fails the
        // same way.
        assert!(!rejects_skip_inhibitors(&reply(
            zbus::fdo::Error::AccessDenied("Permission denied".to_owned())
        )));
        assert!(!rejects_skip_inhibitors(&zbus::Error::InvalidReply));
    }
}

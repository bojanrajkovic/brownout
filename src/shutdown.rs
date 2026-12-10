//! Carries out the shutdown policy's actions on the host that brownout runs on.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{error, info, warn};

use crate::driver::{Driver, DriverError};
use crate::model::{Command, DeviceIdentity};

/// How long to wait before asking logind again to power off.
const POWER_OFF_RETRY: Duration = Duration::from_secs(5);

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

/// What the shutdown policy does to the host that brownout runs on.
///
/// Each method logs a failure instead of returning it, because a failed action must not stop the
/// shutdown.
pub trait Host: Send {
    /// Returns `true` if an earlier brownout process started a shutdown that hasn't finished.
    fn shutdown_in_progress(&self) -> bool;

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
    fn shutdown_in_progress(&self) -> bool {
        let path = &self.kill_power_flag;
        path.try_exists().unwrap_or_else(|error| {
            error!(path = %path.display(), %error, "can't check for the kill-power flag");
            false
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

/// The host for a dry run. It logs each action instead of performing it.
#[derive(Debug)]
pub struct DryRunHost;

impl Host for DryRunHost {
    fn shutdown_in_progress(&self) -> bool {
        false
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
        };

        flag.write(&path).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "outlet_off_after = \"1m\"\ncan_cut_outlets = true\n\n[identity]\nvendor_id = 1892\nproduct_id = 1281\nmodel = \"CP1500PFCLCD\"\n"
        );
        assert!(!path.with_extension("tmp").exists());
    }

    fn flag() -> KillPowerFlag {
        KillPowerFlag {
            outlet_off_after: Duration::from_mins(1),
            identity: identity("CP1500PFCLCD"),
            can_cut_outlets: true,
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

        flag().write(&path).unwrap();

        assert_eq!(KillPowerFlag::read(&path).unwrap(), flag());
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

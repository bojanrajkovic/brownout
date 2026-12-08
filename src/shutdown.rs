//! Carries out the shutdown policy's actions on the host that brownout runs on.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tracing::{error, info, warn};

use crate::model::DeviceIdentity;

/// How long to wait before asking logind again to power off.
const POWER_OFF_RETRY: Duration = Duration::from_secs(5);

/// logind's `SD_LOGIND_SKIP_INHIBITORS` flag, which makes a power-off ignore block inhibitors.
const SKIP_INHIBITORS: u64 = 1 << 4;

/// The record that a shutdown has started. The shutdown hook reads it to send the outlet command
/// to the right UPS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KillPowerFlag {
    /// The time from the outlet command until the UPS cuts power to its outlets.
    #[serde(with = "humantime_serde")]
    pub outlet_off_after: Duration,
    pub identity: DeviceIdentity,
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
        Ok(()) => Ok(()),
        Err(error) => {
            // logind before systemd 257 rejects the flag. On those versions, the polkit rule lets
            // `PowerOff` ignore block inhibitors.
            warn!(
                %error,
                "logind rejected the skip-inhibitors flag, so brownout calls PowerOff without it"
            );
            // `false` means logind doesn't ask a person to authenticate.
            logind.power_off(false).await
        }
    }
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
        info!("dry run: would call org.freedesktop.login1.Manager.PowerOff");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        };

        flag.write(&path).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "outlet_off_after = \"1m\"\n\n[identity]\nvendor_id = 1892\nproduct_id = 1281\nmodel = \"CP1500PFCLCD\"\n"
        );
        assert!(!path.with_extension("tmp").exists());
    }
}

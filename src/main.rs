use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, bail};
use brownout::config::{ClientConfig, Config, DriverConfig, ServerConfig};
use brownout::driver::Driver;
use brownout::driver::hid::{fixture, quirk, usb};
use brownout::grpc::proto::run_command_request::Command as Requested;
use brownout::grpc::proto::{BatteryTest, RunCommandRequest};
use brownout::shutdown::{self, DryRunHost, KillPowerFlag, LocalHost};
use brownout::{client, server, telemetry};
use clap::Parser;
use tracing::error;

use crate::cli::{BatteryTestArg, Cli, Command, ConnectArgs, OnOff, RunArgs, connect, status};

mod cli;

/// How often the driver reads the UPS.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Where the server records that a shutdown has started. The flag is under `/run` because a boot
/// clears `/run`, and `/run` is still mounted when the shutdown hook runs.
const KILL_POWER_FLAG: &str = "/run/brownout/killpower";

/// How long `kill-power` waits before it sends the outlet command again.
const KILL_POWER_RETRY: Duration = Duration::from_secs(2);

/// How long `kill-power` keeps trying. The limit is shorter than the 90 seconds that systemd
/// allows a shutdown hook, because the attempt that is running at the limit can take several
/// seconds more.
const KILL_POWER_GIVE_UP_AFTER: Duration = Duration::from_mins(1);

/// The Unix socket where the server accepts connections from the CLI on the same host.
const LOCAL_SOCKET: &str = "/run/brownout/brownout.sock";

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    telemetry::init_logging();

    let result = match cli.command {
        Command::Run(args) => run(args).await,
        Command::Status { connect, follow } => show_status(connect, follow).await,
        Command::TestBattery { connect, test } => {
            let test = match test {
                BatteryTestArg::Quick => BatteryTest::Quick,
                BatteryTestArg::Deep => BatteryTest::Deep,
            };
            send(connect, Requested::BatteryTest(test.into())).await
        }
        Command::Beeper { connect, state } => {
            send(connect, Requested::Beeper(matches!(state, OnOff::On))).await
        }
        Command::Probe { dump, config } => probe(dump.as_deref(), config.as_deref()),
        Command::KillPower { flag } => kill_power(&flag),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // `{:#}` prints the error and every error that caused it.
            error!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: RunArgs) -> anyhow::Result<()> {
    match Config::load(&args.config)? {
        Config::Server(config) => run_server(args, *config).await,
        Config::Client(config) => run_client(&args, config).await,
    }
}

async fn run_server(args: RunArgs, mut config: ServerConfig) -> anyhow::Result<()> {
    if let Some(scenario) = args.scenario {
        config.ups.driver = DriverConfig::Sim { scenario };
    }
    if args.dry_run {
        // A dry run skips the network listener, because a shutdown order from a dry run would
        // power the clients off.
        config.grpc = None;
        // A dry run skips MQTT, because a simulated outage would appear in Home Assistant as a
        // real one.
        config.mqtt = None;
    } else {
        // Only a real run exports metrics, because a collector would record a dry run's simulated
        // outage as a real one.
        telemetry::init_metrics();
    }
    let options = server::Options {
        poll_interval: POLL_INTERVAL,
        stop_after_power_off: args.dry_run,
        // A dry run skips the socket, because a real server on this host may be using it.
        socket: (!args.dry_run).then(|| PathBuf::from(LOCAL_SOCKET)),
    };

    if args.dry_run {
        server::run(config, options, DryRunHost).await
    } else {
        server::run(config, options, local_host()).await
    }
    .context("server mode stopped")
}

async fn run_client(args: &RunArgs, config: ClientConfig) -> anyhow::Result<()> {
    if args.scenario.is_some() {
        bail!("`--scenario` applies only to server mode, but the config file selects client mode");
    }
    let options = client::Options {
        stop_after_power_off: args.dry_run,
    };

    if args.dry_run {
        client::run(config, options, DryRunHost).await
    } else {
        client::run(config, options, local_host()).await
    }
    .context("client mode stopped")
}

fn local_host() -> LocalHost {
    LocalHost {
        kill_power_flag: PathBuf::from(KILL_POWER_FLAG),
    }
}

async fn show_status(args: ConnectArgs, follow: bool) -> anyhow::Result<()> {
    let client = connect::connect(args, PathBuf::from(LOCAL_SOCKET)).await?;

    status::run(client, follow, &mut std::io::stdout()).await
}

/// Reads the UPS once and prints its state. If `dump` is set, it first writes the UPS's report
/// descriptor and feature reports to the `dump` directory. If `config` is set, it applies the
/// `[[quirk]]` entries of the server config file at `config`.
fn probe(dump: Option<&Path>, config: Option<&Path>) -> anyhow::Result<()> {
    let configured = match config.map(Config::load).transpose()? {
        Some(Config::Server(config)) => config.quirks,
        Some(Config::Client(_)) => bail!(
            "`probe --config` needs a server config file, but this file is a client config file"
        ),
        None => Vec::new(),
    };

    let mut device = usb::find().context("can't find the UPS")?;
    if let Some(directory) = dump {
        let missing = fixture::dump(directory, &device.descriptor, &mut device.transport)?;
        println!(
            "Wrote the report descriptor and the feature reports to {}.",
            directory.display()
        );
        for (id, error) in missing {
            println!("The UPS didn't return feature report {id:#04x}: {error}");
        }
    }

    let mut driver = device.into_driver(&quirk::table(&configured))?;
    let state = driver.read().context("can't read the UPS")?;
    print!(
        "{}",
        status::UpsReport {
            identity: driver.identity(),
            state: &state,
        }
    );

    Ok(())
}

/// Sends the outlet command to the UPS that the flag file identifies.
fn kill_power(flag: &Path) -> anyhow::Result<()> {
    let flag = KillPowerFlag::read(flag)?;
    if !flag.can_cut_outlets {
        println!(
            "brownout skipped the outlet command because the UPS can't cut power to its outlets."
        );
        return Ok(());
    }
    // The server applied the quirks before it wrote the flag, and the flag records whether the
    // UPS accepts the command. `kill-power` opens the UPS without the quirks.
    let open = || usb::find()?.into_driver(&[]);

    shutdown::kill_power(&flag, open, KILL_POWER_RETRY, KILL_POWER_GIVE_UP_AFTER)
        .context("can't send the outlet command")?;
    println!(
        "The UPS will cut power to its outlets in {}.",
        humantime::format_duration(flag.outlet_off_after)
    );

    Ok(())
}

/// Sends `command` to the UPS through the server.
async fn send(args: ConnectArgs, command: Requested) -> anyhow::Result<()> {
    let mut client = connect::connect(args, PathBuf::from(LOCAL_SOCKET)).await?;
    let request = RunCommandRequest {
        command: Some(command),
    };

    match client.run_command(request).await {
        Ok(_) => {
            println!("The UPS accepted the command.");
            Ok(())
        }
        Err(status) => bail!("the command failed: {}", status::failure(&status)),
    }
}

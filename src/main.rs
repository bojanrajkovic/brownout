use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use brownout::config::{DriverConfig, ServerConfig};
use brownout::server::{self, Options};
use brownout::shutdown::{DryRunHost, LocalHost};
use clap::Parser;
use tracing::error;

use crate::cli::{Cli, Command, RunArgs};

mod cli;

/// How often the driver reads the UPS.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Where the server records that a shutdown has started. The flag is under `/run` because a boot
/// clears `/run`, and `/run` is still mounted when the shutdown hook runs.
const KILL_POWER_FLAG: &str = "/run/brownout/killpower";

/// The Unix socket where the server accepts connections from the CLI on the same host.
const LOCAL_SOCKET: &str = "/run/brownout/brownout.sock";

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();

    let result = match cli.command {
        Command::Run(args) => run(args).await,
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
    let mut config = ServerConfig::load(&args.config)?;
    if let Some(scenario) = args.scenario {
        config.ups.driver = DriverConfig::Sim { scenario };
    }
    if args.dry_run {
        // A dry run skips the network listener, because a shutdown order from a dry run would
        // power the clients off.
        config.grpc = None;
    }
    let options = Options {
        poll_interval: POLL_INTERVAL,
        stop_after_power_off: args.dry_run,
        // A dry run skips the socket, because a real server on this host may be using it.
        socket: (!args.dry_run).then(|| PathBuf::from(LOCAL_SOCKET)),
    };

    if args.dry_run {
        server::run(config, options, DryRunHost).await
    } else {
        let host = LocalHost {
            kill_power_flag: PathBuf::from(KILL_POWER_FLAG),
        };
        server::run(config, options, host).await
    }
    .context("server mode stopped")
}

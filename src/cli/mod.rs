//! Defines brownout's command-line arguments.

use std::path::PathBuf;

use brownout::grpc::client::ServerUrl;
use clap::{Args, Parser, Subcommand, ValueEnum};

pub mod connect;
pub mod status;

#[derive(Debug, Parser)]
#[command(version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Read the UPS and shut the host down when a shutdown trigger fires
    Run(RunArgs),
    /// Print the UPS's state and the shutdown policy's state
    Status {
        #[command(flatten)]
        connect: ConnectArgs,

        /// Keep running and print a line each time the UPS's state or the policy's state changes
        #[arg(long)]
        follow: bool,
    },
    /// Start a battery self-test
    TestBattery {
        #[command(flatten)]
        connect: ConnectArgs,

        test: BatteryTestArg,
    },
    /// Turn the UPS's beeper on or off
    Beeper {
        #[command(flatten)]
        connect: ConnectArgs,

        state: OnOff,
    },
    /// Tell the UPS to cut power to its outlets after a delay, and to restore power when mains
    /// power returns. The packaged shutdown hook runs this command at the end of a shutdown
    KillPower {
        /// The flag file that the server wrote when the shutdown started
        #[arg(long, value_name = "FILE", default_value = crate::KILL_POWER_FLAG)]
        flag: PathBuf,
    },
    /// Read the UPS once, without the server, and print its state
    Probe {
        /// Also write the UPS's report descriptor and feature reports to this directory, for use
        /// as test fixtures
        #[arg(long, value_name = "DIR")]
        dump: Option<PathBuf>,

        /// Apply the `[[quirk]]` entries of this server config file
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// The config file
    #[arg(long, default_value = DEFAULT_CONFIG)]
    pub config: PathBuf,

    /// Log each shutdown action instead of performing it, and exit after the power-off action
    #[arg(long)]
    pub dry_run: bool,

    /// Replay this scenario file with the simulator instead of reading the configured UPS.
    /// Requires --dry-run, so that a simulated outage can't power the host off
    #[arg(long, value_name = "FILE", requires = "dry_run")]
    pub scenario: Option<PathBuf>,
}

const DEFAULT_CONFIG: &str = "/etc/brownout/brownout.toml";

/// The flags that set which server a command connects to.
#[derive(Debug, Args)]
pub struct ConnectArgs {
    /// The config file. On the server's host, the command connects to the local socket. On a
    /// client, it connects with the settings in the `[client]` table
    #[arg(long, default_value = DEFAULT_CONFIG)]
    pub config: PathBuf,

    /// The server's URL. Overrides `server` in the config file
    #[arg(long, value_name = "https://HOST:PORT")]
    pub server: Option<ServerUrl>,

    /// The client certificate, as a PEM file. Overrides `cert` in the config file
    #[arg(long, value_name = "FILE")]
    pub cert: Option<PathBuf>,

    /// The client certificate's private key, as a PEM file. Overrides `key` in the config file
    #[arg(long, value_name = "FILE")]
    pub key: Option<PathBuf>,

    /// The certificate of the CA that signed the server's certificate, as a PEM file. Overrides
    /// `ca` in the config file
    #[arg(long, value_name = "FILE")]
    pub ca: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum BatteryTestArg {
    /// A test that takes a few seconds
    Quick,
    /// A test that runs until the battery is low
    Deep,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

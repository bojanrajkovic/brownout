//! Defines brownout's command-line arguments.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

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
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// The config file
    #[arg(long, default_value = "/etc/brownout/brownout.toml")]
    pub config: PathBuf,

    /// Log each shutdown action instead of performing it, and exit after the power-off action
    #[arg(long)]
    pub dry_run: bool,

    /// Replay this scenario file with the simulator instead of reading the configured UPS.
    /// Requires --dry-run, so that a simulated outage can't power the host off
    #[arg(long, value_name = "FILE", requires = "dry_run")]
    pub scenario: Option<PathBuf>,
}

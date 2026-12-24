//! `thermostat`: reads and controls a Google Nest thermostat for the Omarchy bar widget.
//!
//! Derived from Thermo (https://github.com/IronsideXXVI/thermo), MIT, © 2026 IronsideXXVI.

mod backend;
mod cli;
mod config;
mod domain;
mod limits;
mod login;
mod outbox;

use clap::Parser;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

/// Control your Nest thermostat
#[derive(Debug, Parser)]
#[command(name = "thermostat", version, about)]
struct Cli {
    /// Use two simulated thermostats, without a Google account
    #[arg(long, global = true)]
    demo: bool,

    #[command(subcommand)]
    command: cli::Command,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Commands report their own errors, once. RUST_LOG shows more.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("off"));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
    cli::run(cli.command, cli.demo)
}

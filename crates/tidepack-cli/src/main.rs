#![forbid(unsafe_code)]

//! The `tidepack` command.

mod cli;
mod commands;
mod config;
mod context;
mod exit;
mod output;

use std::process::ExitCode;

use clap::Parser;
use tracing::Level;

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    let level = match (cli.global.quiet, cli.global.verbose) {
        (true, _) => Level::ERROR,
        (false, 0) => Level::WARN,
        (false, 1) => Level::INFO,
        (false, 2) => Level::DEBUG,
        (false, _) => Level::TRACE,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(std::io::stderr)
        .with_target(false)
        .without_time()
        .init();
    // Before any key is loaded: no core dumps, not ptrace-readable.
    if let Err(error) = tidepack_store::harden_process() {
        tracing::warn!("could not disable core dumps: {error}");
    }

    match commands::run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            exit::report(&error);
            ExitCode::from(exit::exit_code(&error))
        }
    }
}

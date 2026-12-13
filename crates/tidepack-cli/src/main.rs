#![forbid(unsafe_code)]

//! The `tidepack` command.

mod cli;
mod commands;
mod config;
mod confirm;
mod context;
mod exit;
mod output;
mod state;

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
    // Fail closed: running unhardened would risk key material in a
    // core dump, which the security model forbids outright.
    if let Err(error) = tidepack_store::harden_process() {
        tracing::error!("could not disable core dumps ({error}); refusing to run");
        return if matches!(cli.command, cli::Command::Snap(ref args) if args.hook.is_some()) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    match commands::run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            exit::report(&error);
            ExitCode::from(exit::exit_code(&error))
        }
    }
}

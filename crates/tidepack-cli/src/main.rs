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

use tracing::Level;

/// Whether a command line clap refused asked for JSON. The hook never
/// prints on stdout, not even for this.
fn refused_wants_json() -> bool {
    let args: Vec<_> = std::env::args_os().take_while(|arg| arg != "--").collect();
    args.iter().any(|arg| arg == "--json")
        && !args
            .iter()
            .any(|arg| arg.as_encoded_bytes().starts_with(b"--hook"))
}

fn main() -> ExitCode {
    let parsed = cli::Cli::grouped()
        .try_get_matches()
        .and_then(|matches| <cli::Cli as clap::FromArgMatches>::from_arg_matches(&matches));
    let cli = match parsed {
        Ok(cli) => cli,
        Err(error) => {
            if error.use_stderr() && refused_wants_json() {
                output::json_error(&exit::usage_json(&error));
            }
            error.exit();
        }
    };
    let json = cli.global.json
        && !matches!(cli.command, cli::Command::Snap(ref args) if args.hook.is_some());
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
            if json {
                output::json_error(&exit::error_json(&anyhow::anyhow!(
                    "could not disable core dumps ({error}); refusing to run"
                )));
            }
            ExitCode::FAILURE
        };
    }

    match commands::run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            exit::report(&error);
            if json {
                output::json_error(&exit::error_json(&error));
            }
            ExitCode::from(exit::exit_code(&error))
        }
    }
}

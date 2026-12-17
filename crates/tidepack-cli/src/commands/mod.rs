//! One module per group of commands.

mod changes;
mod doctor;
mod fork;
mod gc;
mod handoff;
mod hooks;
mod init;
pub mod key;
mod operation;
mod pair;
mod ready;
mod shell_init;
mod snapshots;
mod sync;
mod update;
mod verify;

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{Value, json};
use tidepack_restore::Change;

use crate::cli::{Cli, Command};
use crate::context::Context;
use crate::output::{self, Out};

pub fn run(cli: Cli) -> Result<()> {
    let context = Context::new(cli.global);
    match cli.command {
        Command::Init(args) => init::run(&context, args),
        Command::Snap(args) => {
            if args.hook.is_some() {
                hooks::hook_snap(&context, &args)
            } else {
                snapshots::snap(&context, args)
            }
        }
        Command::Log(args) => snapshots::log(&context, args),
        Command::Show(args) => snapshots::show(&context, args),
        Command::Status => snapshots::status(&context),
        Command::Diff(args) => changes::diff(&context, args),
        Command::Restore(args) => changes::restore(&context, args),
        Command::Undo(args) => changes::undo(&context, args),
        Command::Key(command) => key::run(&context, command),
        Command::Verify(args) => verify::run(&context, args),
        Command::Fork(args) => fork::run(&context, args),
        Command::Doctor(args) => doctor::run(&context, args),
        Command::Remote(command) => sync::remote(&context, command),
        Command::Push(args) => sync::push_command(&context, args),
        Command::Pull(args) => sync::pull_command(&context, args),
        Command::Serve(args) => sync::serve_command(&context, args),
        Command::Take(args) => sync::take_command(&context, args),
        Command::Refs(args) => sync::refs_command(&context, args),
        Command::Handoff(args) => handoff::handoff_command(&context, args),
        Command::Resume(args) => handoff::resume_command(&context, args),
        Command::Hooks(command) => hooks::run(&context, command),
        Command::Gc(args) => gc::gc_command(&context, args),
        Command::Rekey(args) => gc::rekey_command(&context, args),
        Command::ShellInit(args) => shell_init::run(&context, args),
        Command::Ready(args) => ready::run(&context, args),
        Command::Pair(args) => pair::run(&context, args),
        Command::Operation(args) => operation::run(&context, args),
        Command::Update(args) => update::run(&context, args),
    }
}

/// Print one line per change (or counts with `stat`); returns the JSON
/// list either way.
pub fn print_changes(out: &Out, changes: &[(Vec<u8>, Change)], stat: bool) -> Vec<Value> {
    if stat {
        let mut counts: BTreeMap<char, usize> = BTreeMap::new();
        for (_, change) in changes {
            *counts.entry(change.letter()).or_default() += 1;
        }
        for (letter, count) in counts {
            out.line(format!("{letter}  {count}"));
        }
    } else {
        for (path, change) in changes {
            out.line(format!("{}  {}", change.letter(), output::path(path)));
        }
    }
    changes
        .iter()
        .map(|(path, change)| {
            let mut entry = output::path_json(path);
            entry["change"] = json!(output::change_name(*change));
            entry
        })
        .collect()
}

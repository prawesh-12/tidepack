//! `tidepack shell-init`: print the snippet that defines the `tp`
//! alias, but only when `tp` is not already a command, alias or
//! function. Tidepack never installs a `tp` binary; the alias lives
//! in the user's shell rc file via `eval "$(tidepack shell-init)"`.

use anyhow::Result;
use serde_json::json;

use crate::cli::ShellInitArgs;
use crate::context::Context;
use crate::exit::Hinted;

const POSIX_SCRIPT: &str =
    "if ! command -v tp >/dev/null 2>&1 && ! alias tp >/dev/null 2>&1; then alias tp=tidepack; fi";
const FISH_SCRIPT: &str = "if not type -q tp; alias tp tidepack; end";

pub fn run(context: &Context, args: ShellInitArgs) -> Result<()> {
    let shell = match args.shell.as_deref() {
        Some(shell) => shell.to_owned(),
        None => detect_shell()?,
    };
    let script = match shell.as_str() {
        "bash" | "zsh" => POSIX_SCRIPT,
        "fish" => FISH_SCRIPT,
        other => {
            return Err(Hinted::error(
                format!("'{other}' is not a shell tidepack shell-init knows"),
                "use bash, zsh or fish: tidepack shell-init bash",
            ));
        }
    };
    let out = &context.out;
    out.line(script);
    out.json(&json!({ "shell": shell, "script": script }));
    Ok(())
}

fn detect_shell() -> Result<String> {
    let shell_env = std::env::var("SHELL").unwrap_or_default();
    let name = shell_env.rsplit('/').next().unwrap_or("");
    match name {
        "bash" | "zsh" | "fish" => Ok(name.to_owned()),
        _ => Err(Hinted::error(
            "could not tell which shell to target".to_owned(),
            "name it explicitly: tidepack shell-init bash (or zsh, fish)",
        )),
    }
}

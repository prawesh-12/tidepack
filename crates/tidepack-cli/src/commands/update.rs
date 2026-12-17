//! `tidepack update`: upgrade this copy of Tidepack through the tool
//! that installed it. Tidepack never downloads or replaces its own
//! binary: Homebrew and Cargo already fetch, check and swap it, and a
//! copy installed any other way is left for the person to replace.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

use crate::cli::UpdateArgs;
use crate::commands::hooks::find_on_path;
use crate::context::Context;
use crate::exit::{Because as _, Hinted};

const HOMEBREW_FORMULA: &str = "prawesh-12/tap/tidepack-cli";
const CRATE: &str = "tidepack-cli";
/// What a copy from the install script or a release archive runs instead.
pub(crate) const INSTALL_SCRIPT: &str = "curl --proto '=https' --tlsv1.2 -LsSf https://github.com/prawesh-12/tidepack/releases/latest/download/tidepack-cli-installer.sh | sh";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Homebrew,
    Cargo,
    Manual,
}

impl Method {
    fn name(self) -> &'static str {
        match self {
            Self::Homebrew => "homebrew",
            Self::Cargo => "cargo",
            Self::Manual => "manual",
        }
    }

    fn command(self) -> Option<(&'static str, Vec<&'static str>)> {
        match self {
            Self::Homebrew => Some(("brew", vec!["upgrade", HOMEBREW_FORMULA])),
            Self::Cargo => Some(("cargo", vec!["install", CRATE, "--locked"])),
            Self::Manual => None,
        }
    }
}

fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
}

/// Whether `cargo install` put `tidepack` in `cargo_home/bin`, by its
/// own record of installs.
fn installed_by_cargo(exe: &Path, cargo_home: &Path) -> bool {
    let Ok(bin) = cargo_home.join("bin").canonicalize() else {
        return false;
    };
    if exe.parent() != Some(bin.as_path()) {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(cargo_home.join(".crates2.json")) else {
        return false;
    };
    let Ok(record) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    record["installs"].as_object().is_some_and(|installs| {
        installs.iter().any(|(key, install)| {
            key.starts_with(&format!("{CRATE} "))
                && install["bins"]
                    .as_array()
                    .is_some_and(|bins| bins.iter().any(|bin| bin == "tidepack"))
        })
    })
}

fn detect(exe: &Path) -> Method {
    let components: Vec<_> = exe.components().map(|part| part.as_os_str()).collect();
    if components
        .windows(2)
        .any(|pair| pair[0] == "Cellar" && pair[1] == CRATE)
    {
        return Method::Homebrew;
    }
    if cargo_home().is_some_and(|home| installed_by_cargo(exe, &home)) {
        return Method::Cargo;
    }
    Method::Manual
}

/// The version `tidepack --version` prints for the binary at `path`.
fn version_of(path: &Path) -> Option<String> {
    let output = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    text.split_whitespace().last().map(str::to_owned)
}

pub fn run(context: &Context, args: UpdateArgs) -> Result<()> {
    let exe = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .context("cannot find this tidepack binary")?;
    let method = detect(&exe);
    let before = env!("CARGO_PKG_VERSION");
    let out = &context.out;
    let report = |command: Option<Vec<&str>>, updated: bool, after: Option<String>| {
        json!({
            "method": method.name(),
            "binary": exe.to_string_lossy(),
            "command": command,
            "updated": updated,
            "version_before": before,
            "version_after": after,
        })
    };

    let Some((program, program_args)) = method.command() else {
        if args.check {
            out.line(format!(
                "tidepack {before} at {} was not installed with Homebrew or Cargo",
                exe.display()
            ));
            out.line(format!(
                "if it came from the install script, update by running it again:\n    {INSTALL_SCRIPT}"
            ));
            out.json(&report(None, false, None));
            return Ok(());
        }
        return Err(Hinted::error(
            format!(
                "tidepack at {} was not installed with Homebrew or Cargo, so it can't update itself",
                exe.display()
            ),
            format!(
                "if it came from the install script, run it again: {INSTALL_SCRIPT}\nother ways to install: https://github.com/prawesh-12/tidepack/blob/main/docs/install.md"
            ),
        )
        .because("not_updatable"));
    };
    let mut shown = vec![program];
    shown.extend(&program_args);
    if args.check {
        out.line(format!(
            "tidepack {before} was installed with {}; `tidepack update` runs: {}",
            method.name(),
            shown.join(" ")
        ));
        out.json(&report(Some(shown), false, None));
        return Ok(());
    }

    out.line(format!("updating tidepack {before}: {}", shown.join(" ")));
    // The installer's own output goes to stderr: stdout is for this
    // command's result only.
    let status = Command::new(program)
        .args(&program_args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::from(std::io::stderr()))
        .stderr(Stdio::inherit())
        .status();
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => {
            return Err(Hinted::error(
                format!("`{}` failed ({status})", shown.join(" ")),
                "read the installer's output above",
            )
            .because("update_failed"));
        }
        Err(error) => {
            return Err(Hinted::error(
                format!("could not run `{program}`: {error}"),
                format!("make sure `{program}` is on PATH, then run `tidepack update` again"),
            )
            .because("update_failed"));
        }
    }
    // Cargo replaces the file in place. Homebrew installs into a new
    // versioned folder and points the `tidepack` on PATH at it.
    let installed = match method {
        Method::Homebrew => find_on_path("tidepack").unwrap_or_else(|| exe.clone()),
        Method::Cargo | Method::Manual => exe.clone(),
    };
    let after = version_of(&installed);
    match after.as_deref() {
        Some(version) if version == before => {
            out.line(format!("tidepack {before} is already the newest version"));
        }
        Some(version) => out.line(format!("updated tidepack {before} -> {version}")),
        None => out.line("updated; run `tidepack --version` to check"),
    }
    let updated = after.as_deref().is_some_and(|version| version != before);
    out.json(&report(Some(shown), updated, after));
    Ok(())
}

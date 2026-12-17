//! Human and JSON output. Results go to stdout; progress and warnings go to
//! stderr.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};

use data_encoding::BASE64;
use serde_json::{Value, json};
use tidepack_core::{CaptureMethod, ObjectId};
use tidepack_engine::{Progress, Stage};
use tidepack_restore::Change;

use crate::cli::Global;

/// Whether this process printed its one JSON object yet. Process-wide
/// because `main` reports a failure after the command's `Out` is gone.
static PRINTED: AtomicBool = AtomicBool::new(false);

/// Print a failed command's error object, unless the command already
/// printed its result.
pub fn json_error(value: &Value) {
    if !PRINTED.swap(true, Ordering::Relaxed) {
        println!("{value}");
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Out {
    pub json: bool,
    pub quiet: bool,
    pub progress: bool,
}

impl Out {
    pub fn new(global: &Global) -> Self {
        Self {
            json: global.json,
            quiet: global.quiet,
            progress: !global.no_progress
                && !global.quiet
                && !global.json
                && std::io::stderr().is_terminal(),
        }
    }

    /// A line of human output; nothing in JSON or quiet mode.
    pub fn line(&self, text: impl AsRef<str>) {
        if !self.json && !self.quiet {
            println!("{}", text.as_ref());
        }
    }

    /// A warning on stderr, unless quiet.
    pub fn warn(&self, text: impl AsRef<str>) {
        if !self.quiet {
            eprintln!("warning: {}", text.as_ref());
        }
    }

    /// The one JSON object a command prints with `--json`.
    pub fn json(&self, value: &Value) {
        if self.json {
            PRINTED.store(true, Ordering::Relaxed);
            println!("{value}");
        }
    }
}

/// Text made safe for one terminal line: control characters (which
/// a crafted snapshot message or machine name could smuggle in) are
/// dropped. JSON output keeps the raw values, which encoding escapes.
pub fn one_line(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// One stage name per line on stderr, only when stderr is a terminal.
pub struct StageLines(pub bool);

impl Progress for StageLines {
    fn scanned(&self, _: u64) {}
    fn read_bytes(&self, _: u64) {}
    fn stored_bytes(&self, _: u64) {}
    fn stage(&self, stage: Stage) {
        if self.0 {
            let text = match stage {
                Stage::Scanning => "scanning",
                Stage::Reading => "reading changed files",
                Stage::Settling => "checking nothing changed meanwhile",
                Stage::BuildingTrees => "building trees",
                Stage::Committing => "committing",
            };
            eprintln!("{text}…");
        }
    }
}

pub fn short(id: &ObjectId) -> String {
    id.short()
}

pub fn method(method: CaptureMethod) -> &'static str {
    match method {
        CaptureMethod::Hook => "hook",
        CaptureMethod::DoubleScan => "double_scan",
        CaptureMethod::FsSnapshot => "fs_snapshot",
        CaptureMethod::Fuzzy => "fuzzy",
    }
}

/// How a snapshot was taken, for the human `log` column: an agent turn's
/// hook, or a scan (`snap`, `init`, `handoff`, the save before a restore).
/// `--json` keeps the exact [`method`] names.
pub fn method_label(method: CaptureMethod) -> &'static str {
    match method {
        CaptureMethod::Hook => "hook",
        CaptureMethod::DoubleScan | CaptureMethod::FsSnapshot => "snap",
        CaptureMethod::Fuzzy => "fuzzy",
    }
}

pub fn change_name(change: Change) -> &'static str {
    match change {
        Change::Added => "added",
        Change::Deleted => "deleted",
        Change::Modified => "modified",
        Change::PermChanged => "mode_changed",
        Change::TypeChanged => "type_changed",
        Change::SymlinkChanged => "symlink_changed",
    }
}

/// A path for one line of output: control characters and bytes that
/// aren't UTF-8 are printed as `\xHH`.
pub fn path(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            if character.is_control() || character == '\\' {
                let mut buffer = [0u8; 4];
                for byte in character.encode_utf8(&mut buffer).bytes() {
                    out.push_str(&format!("\\x{byte:02x}"));
                }
            } else {
                out.push(character);
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}

/// A path in JSON: the readable form and the raw bytes.
pub fn path_json(bytes: &[u8]) -> Value {
    json!({ "path": path(bytes), "path_b64": BASE64.encode(bytes) })
}

/// `1 file`, `2 files`: a count with its noun in the right number.
pub fn counted(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub fn bytes(count: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{count} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// How long ago, roughly: `45s`, `12m`, `3h`, `5d`.
pub fn age(created_at_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(created_at_ms) / 1000;
    match seconds {
        0..60 => format!("{seconds}s ago"),
        60..3_600 => format!("{}m ago", seconds / 60),
        3_600..86_400 => format!("{}h ago", seconds / 3_600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

/// `YYYY-MM-DD HH:MM:SS UTC`.
pub fn utc(ms: u64) -> String {
    let seconds = ms / 1000;
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Howard Hinnant's civil-from-days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

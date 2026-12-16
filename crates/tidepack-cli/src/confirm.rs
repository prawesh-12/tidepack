//! Terminal confirmation: the prompt goes to stderr, the answer is
//! read from `/dev/tty` directly, so redirected stdin can never grant
//! consent. With the test-only `confirm-env` feature, the answer can
//! instead come from `TIDEPACK_TEST_CONFIRM` on the child process.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};

use anyhow::Result;

/// No terminal is available to ask on.
#[derive(Debug)]
pub struct NoTerminal;

impl fmt::Display for NoTerminal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("no terminal available")
    }
}

impl std::error::Error for NoTerminal {}

/// Ask `question` (already including its trailing prompt) on stderr
/// and read one line from the controlling terminal.
pub fn confirm(question: &str) -> Result<bool> {
    let mut stderr = std::io::stderr().lock();
    write!(stderr, "{question}")?;
    stderr.flush()?;
    drop(stderr);
    #[cfg(feature = "confirm-env")]
    if let Ok(answer) = std::env::var("TIDEPACK_TEST_CONFIRM") {
        match answer.as_str() {
            "yes" => return Ok(true),
            "no" => return Ok(false),
            _ => {}
        }
    }
    let tty = OpenOptions::new()
        .read(true)
        .open("/dev/tty")
        .map_err(|_| anyhow::Error::new(NoTerminal))?;
    let mut line = String::new();
    BufReader::new(tty).read_line(&mut line)?;
    Ok(answer_accepted(&line))
}

fn answer_accepted(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answer_table() {
        for (line, expected) in [
            ("y\n", true),
            ("yes\n", true),
            ("Y\n", true),
            ("  YES  \n", true),
            ("\n", false),
            ("n\n", false),
            ("no\n", false),
            ("yeah\n", false),
            ("yess\n", false),
        ] {
            assert_eq!(answer_accepted(line), expected, "{line:?}");
        }
    }
}

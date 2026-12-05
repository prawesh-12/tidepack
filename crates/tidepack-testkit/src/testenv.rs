use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use tempfile::TempDir;
use tidepack_core::Paths;

/// An isolated home, config, state and agent-home tree for one test.
///
/// Every path is under `root`, and [`TestEnv::cmd`] sets the same values on the
/// child process. No test ever calls `std::env::set_var`.
#[derive(Debug)]
pub struct TestEnv {
    pub root: TempDir,
}

impl Default for TestEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl TestEnv {
    #[expect(
        clippy::expect_used,
        reason = "the test environment cannot function without a temporary directory"
    )]
    pub fn new() -> Self {
        Self {
            root: TempDir::new().expect("temporary directory for TestEnv"),
        }
    }

    /// A fresh workspace folder named `name`, created if missing.
    #[expect(
        clippy::expect_used,
        reason = "the test environment cannot create its workspace"
    )]
    pub fn workspace(&self, name: &str) -> PathBuf {
        let path = self.root.path().join("ws").join(name);
        fs::create_dir_all(&path).expect("create test workspace");
        path
    }

    pub fn paths(&self) -> Paths {
        let root = self.root.path();
        Paths::new(
            root.join("home"),
            root.join("config"),
            root.join("state"),
            root.join("claude"),
            root.join("codex"),
        )
    }

    /// The `tidepack` binary with every Tidepack and agent-home variable
    /// pointed inside this environment.
    #[expect(
        clippy::expect_used,
        reason = "a missing CLI binary is a broken test setup, not a recoverable case"
    )]
    pub fn cmd(&self) -> Command {
        let paths = self.paths();
        let mut command = Command::cargo_bin("tidepack").expect("tidepack binary is built");
        command
            .env("HOME", self.root.path())
            .env("TIDEPACK_HOME", paths.home())
            .env("TIDEPACK_CONFIG_DIR", paths.config_dir())
            .env("TIDEPACK_STATE_DIR", paths.state_dir())
            .env("CLAUDE_CONFIG_DIR", paths.claude_config_dir())
            .env("CODEX_HOME", paths.codex_home());
        command
    }

    /// Probe whether this filesystem distinguishes `a` from `A`.
    pub fn case_sensitive(&self) -> bool {
        let dir = self.root.path().join("case-probe");
        if fs::create_dir_all(&dir).is_err() {
            return true;
        }
        let lower = dir.join("a");
        if fs::write(&lower, b"a").is_err() {
            return true;
        }
        let sensitive = !dir.join("A").exists();
        let _ = fs::remove_dir_all(&dir);
        sensitive
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }
}

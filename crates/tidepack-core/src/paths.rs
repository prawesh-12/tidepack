use std::env;
use std::path::{Path, PathBuf};

/// Every directory Tidepack reads or writes, resolved once per process.
///
/// Tests construct this with [`crate::Paths::new`] (or through the testkit) so
/// they never touch the real home folder. Production code calls
/// [`Paths::from_env`], which honours the `TIDEPACK_*`, `XDG_*` and
/// `CLAUDE_CONFIG_DIR`/`CODEX_HOME` overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    home: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    claude_config_dir: PathBuf,
    codex_home: PathBuf,
}

impl Paths {
    pub fn new(
        home: PathBuf,
        config_dir: PathBuf,
        state_dir: PathBuf,
        claude_config_dir: PathBuf,
        codex_home: PathBuf,
    ) -> Self {
        Self {
            home,
            config_dir,
            state_dir,
            claude_config_dir,
            codex_home,
        }
    }

    /// Resolve the production locations from the process environment.
    ///
    /// `$HOME` is the only fallback; callers on an unsupported platform get a
    /// path under the current directory rather than a panic.
    pub fn from_env() -> Self {
        let home_dir = env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
        let data_dir = xdg_dir("XDG_DATA_HOME", &home_dir, ".local/share");
        let config_base = xdg_dir("XDG_CONFIG_HOME", &home_dir, ".config");
        let state_base = xdg_dir("XDG_STATE_HOME", &home_dir, ".local/state");

        let home =
            env::var_os("TIDEPACK_HOME").map_or_else(|| data_dir.join("tidepack"), PathBuf::from);
        let config_dir = env::var_os("TIDEPACK_CONFIG_DIR")
            .map_or_else(|| config_base.join("tidepack"), PathBuf::from);
        let state_dir = env::var_os("TIDEPACK_STATE_DIR")
            .map_or_else(|| state_base.join("tidepack"), PathBuf::from);
        let claude_config_dir = env::var_os("CLAUDE_CONFIG_DIR")
            .map_or_else(|| home_dir.join(".claude"), PathBuf::from);
        let codex_home =
            env::var_os("CODEX_HOME").map_or_else(|| home_dir.join(".codex"), PathBuf::from);

        Self::new(home, config_dir, state_dir, claude_config_dir, codex_home)
    }

    /// Root of all stores. One sub-folder per repository id lives here.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Identity file, machine id and global configuration.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Hook logs and other local state.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Claude Code's home, honoured so tests never read the real one.
    pub fn claude_config_dir(&self) -> &Path {
        &self.claude_config_dir
    }

    /// Codex's home, honoured so tests never read the real one.
    pub fn codex_home(&self) -> &Path {
        &self.codex_home
    }
}

fn xdg_dir(var: &str, home: &Path, fallback: &str) -> PathBuf {
    env::var_os(var).map_or_else(|| home.join(fallback), PathBuf::from)
}

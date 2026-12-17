//! `.tidepack.toml`, workspace discovery and the machine identity.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tidepack_scan::ScanRules;
use tidepack_store::RepoId;

use crate::exit::{Because, Hinted};

pub const CONFIG_FILE: &str = ".tidepack.toml";
const MACHINE_FILE: &str = "machine.toml";

/// `.tidepack.toml`, version 1. Unknown keys are refused, so a typo never
/// silently does nothing.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    pub workspace: WorkspaceSection,
    #[serde(default)]
    pub include: IncludeSection,
    #[serde(default)]
    pub exclude: ExcludeSection,
    #[serde(default)]
    pub agents: AgentsSection,
    #[serde(default)]
    pub encryption: EncryptionSection,
    #[serde(default)]
    pub compression: CompressionSection,
    #[serde(default)]
    pub remotes: BTreeMap<String, RemoteSection>,
    #[serde(default)]
    pub retention: RetentionSection,
    #[serde(default)]
    pub secrets: SecretsSection,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSection {
    /// The repository id, 32 hex characters.
    pub id: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct IncludeSection {
    pub ignored: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ExcludeSection {
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct AgentsSection {
    pub claude: bool,
    pub codex: bool,
}

impl Default for AgentsSection {
    fn default() -> Self {
        Self {
            claude: true,
            codex: true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct EncryptionSection {
    pub recipients: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct CompressionSection {
    pub never: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteSection {
    pub url: String,
    pub remote_bin: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct RetentionSection {
    pub keep_last: u32,
    pub keep_hourly: u32,
    pub keep_daily: u32,
}

impl Default for RetentionSection {
    fn default() -> Self {
        Self {
            keep_last: 50,
            keep_hourly: 48,
            keep_daily: 30,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct SecretsSection {
    pub allow: Vec<String>,
}

impl WorkspaceConfig {
    pub fn repo_id(&self) -> Result<RepoId> {
        self.workspace.id.parse().map_err(|_| {
            Hinted::error(
                format!(
                    "{CONFIG_FILE} has an invalid workspace id {:?}",
                    self.workspace.id
                ),
                "the id is written by `tidepack init`; restore the original line",
            )
        })
    }

    pub fn scan_rules(&self) -> ScanRules {
        ScanRules {
            include_ignored: self.include.ignored.clone(),
            exclude_paths: self.exclude.paths.clone(),
            never_compress: self.compression.never.clone(),
            ..ScanRules::default()
        }
    }
}

/// A workspace found on disk.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// The folder holding `.tidepack.toml`, canonical.
    pub root: PathBuf,
    pub config: WorkspaceConfig,
}

impl Workspace {
    pub fn name(&self) -> String {
        self.config.workspace.name.clone().unwrap_or_else(|| {
            self.root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
    }
}

/// Walk up from `start` to the first folder holding `.tidepack.toml`.
pub fn discover(start: &Path) -> Result<Workspace> {
    let start = start
        .canonicalize()
        .with_context(|| format!("cannot open {}", start.display()))?;
    for folder in start.ancestors() {
        let file = folder.join(CONFIG_FILE);
        if file.is_file() {
            return Ok(Workspace {
                root: folder.to_path_buf(),
                config: load(&file)?,
            });
        }
    }
    Err(Hinted::error(
        format!("not a Tidepack workspace (no {CONFIG_FILE} here or above)"),
        "run `tidepack init` in the workspace folder",
    )
    .because("no_workspace"))
}

pub fn load(file: &Path) -> Result<WorkspaceConfig> {
    let text =
        fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
    toml::from_str(&text).map_err(|error| {
        Hinted::error(
            format!("invalid {}: {}", file.display(), error.message()),
            "fix or remove that line; unknown keys are refused so typos never go unnoticed",
        )
    })
}

/// Add `[remotes.<name>]` to the config file, keeping everything else
/// in it (comments, order) as it was.
pub fn add_remote(
    file: &Path,
    state_dir: &Path,
    name: &str,
    url: &str,
    remote_bin: Option<&str>,
) -> Result<()> {
    edit(file, state_dir, |document| {
        let remotes = document
            .entry("remotes")
            .or_insert_with(|| {
                let mut table = toml_edit::Table::new();
                table.set_implicit(true);
                toml_edit::Item::Table(table)
            })
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("[remotes] in {CONFIG_FILE} is not a table"))?;
        let mut section = toml_edit::Table::new();
        section.insert("url", toml_edit::value(url));
        if let Some(remote_bin) = remote_bin {
            section.insert("remote_bin", toml_edit::value(remote_bin));
        }
        remotes.insert(name, toml_edit::Item::Table(section));
        Ok(())
    })
}

/// Remove `[remotes.<name>]` from the config file.
pub fn remove_remote(file: &Path, state_dir: &Path, name: &str) -> Result<()> {
    edit(file, state_dir, |document| {
        if let Some(remotes) = document
            .get_mut("remotes")
            .and_then(toml_edit::Item::as_table_mut)
        {
            remotes.remove(name);
        }
        Ok(())
    })
}

/// Point the workspace at a new repository id (rekey), keeping the
/// rest of the file as it was.
pub fn set_workspace_binding(
    file: &Path,
    state_dir: &Path,
    id: RepoId,
    remotes: &BTreeMap<String, (String, String)>,
    recipients: &[String],
) -> Result<()> {
    edit(file, state_dir, |document| {
        let workspace = document
            .entry("workspace")
            .or_insert_with(|| {
                let mut table = toml_edit::Table::new();
                table.set_implicit(true);
                toml_edit::Item::Table(table)
            })
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("[workspace] in {CONFIG_FILE} is not a table"))?;
        workspace.insert("id", toml_edit::value(id.to_string()));
        for (name, (old, new)) in remotes {
            let url = document
                .get_mut("remotes")
                .and_then(|r| r.get_mut(name))
                .and_then(|r| r.get_mut("url"))
                .ok_or_else(|| anyhow::anyhow!("remote {name} changed during rekey"))?;
            anyhow::ensure!(
                url.as_str() == Some(old.as_str()),
                "remote {name} changed during rekey"
            );
            *url = toml_edit::value(new);
        }
        tidepack_engine::binding::set_recipients(document, recipients)?;
        Ok(())
    })
}

/// Change the config file through `change`, check the result still loads,
/// and replace the file atomically.
fn edit(
    file: &Path,
    state_dir: &Path,
    change: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<()> {
    // Serialize the read-modify-write across processes: the lock is held
    // only for this edit, so unrelated sections edited concurrently are
    // re-read, never lost. It lives in the state folder, named by the
    // config's real path, so the workspace never gains a stray lock file.
    let real = fs::canonicalize(file).with_context(|| format!("cannot read {}", file.display()))?;
    let locks = state_dir.join("config-locks");
    fs::create_dir_all(&locks)?;
    fs::set_permissions(&locks, fs::Permissions::from_mode(0o700))?;
    let name = blake3::hash(real.as_os_str().as_encoded_bytes()).to_hex();
    let _lock = tidepack_store::StoreLock::acquire(
        &locks.join(format!("{name}.lock")),
        tidepack_store::lock::LOCK_TIMEOUT,
    )
    .context("cannot lock the workspace config")?;
    let text =
        fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
    let mut document: toml_edit::DocumentMut = text.parse().map_err(|error| {
        Hinted::error(
            format!("invalid {}: {error}", file.display()),
            "fix the file first",
        )
    })?;
    change(&mut document)?;
    let text = document.to_string();
    toml::from_str::<WorkspaceConfig>(&text)
        .map_err(|error| anyhow::anyhow!("the edited config would not load: {error}"))?;
    let folder = file.parent().unwrap_or(Path::new("."));
    let temp = folder.join(format!(".{CONFIG_FILE}.{}.tmp", std::process::id()));
    let permissions = fs::metadata(file)?.permissions();
    {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&temp)
            .with_context(|| format!("cannot write {}", temp.display()))?;
        out.write_all(text.as_bytes())?;
        out.sync_all()?;
    }
    fs::set_permissions(&temp, permissions)?;
    fs::rename(&temp, file).with_context(|| format!("cannot replace {}", file.display()))?;
    tidepack_store::dirs::fsync_dir(folder)?;
    Ok(())
}

/// The text `init` writes.
pub fn initial_config(id: RepoId, name: &str, recipients: &[String]) -> String {
    let recipients = recipients
        .iter()
        .map(|recipient| toml_string(recipient))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "# Tidepack workspace settings.\n\
         [workspace]\n\
         id = \"{id}\"  # the repository id; never edit by hand\n\
         name = {name}\n\
         \n\
         [include]\n\
         # Git-ignored folders to capture anyway, such as \"node_modules\" or \"target\".\n\
         ignored = []\n\
         \n\
         [exclude]\n\
         # Paths to leave out, on top of the built-in secret excludes.\n\
         paths = []\n\
         \n\
         [encryption]\n\
         # Keys besides this machine's that may open the store.\n\
         recipients = [{recipients}]\n",
        name = toml_string(name),
    )
}

/// A TOML basic string.
fn toml_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            control if control.is_control() => {
                out.push_str(&format!("\\u{:04X}", u32::from(control)));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// This machine: a random id that never changes, and a display name.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct MachineFile {
    pub id: String,
    pub name: String,
}

/// Load `machine.toml`, creating it on first use.
pub fn machine(config_dir: &Path) -> Result<MachineFile> {
    let path = config_dir.join(MACHINE_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => parse_machine(&path, &text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut id = [0u8; 16];
            getrandom::fill(&mut id).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
            let machine = MachineFile {
                id: hex::encode(id),
                name: hostname(),
            };
            fs::create_dir_all(config_dir)?;
            fs::set_permissions(config_dir, fs::Permissions::from_mode(0o700))?;
            let temp = config_dir.join(format!(".{MACHINE_FILE}.{}.tmp", std::process::id()));
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(toml::to_string(&machine)?.as_bytes())?;
            file.sync_all()?;
            // Two processes racing to create it: the first one wins.
            match fs::hard_link(&temp, &path) {
                Ok(()) => {
                    fs::remove_file(&temp)?;
                    Ok(machine)
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    fs::remove_file(&temp)?;
                    self::machine(config_dir)
                }
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

pub fn read_machine(config_dir: &Path) -> Result<MachineFile> {
    let path = config_dir.join(MACHINE_FILE);
    parse_machine(
        &path,
        &fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?,
    )
}

fn parse_machine(path: &Path, text: &str) -> Result<MachineFile> {
    let machine: MachineFile = toml::from_str(text).map_err(|error| {
        Hinted::error(
            format!("invalid {}: {}", path.display(), error.message()),
            "fix the machine configuration",
        )
    })?;
    if machine.name.len() > usize::from(u16::MAX) || machine.id.len() > usize::from(u16::MAX) {
        return Err(Hinted::error(
            "machine name or ID exceeds 65535 bytes",
            "shorten the field in machine.toml",
        ));
    }
    Ok(machine)
}

fn hostname() -> String {
    let name = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    let short = name.split('.').next().unwrap_or_default();
    if short.is_empty() {
        "machine".to_owned()
    } else {
        short.to_owned()
    }
}

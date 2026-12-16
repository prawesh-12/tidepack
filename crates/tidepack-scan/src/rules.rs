//! Which paths belong in a snapshot: forced includes and excludes, on top of
//! the ignore files the walk reads itself.

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};

use crate::ScanError;

/// Secrets and Tidepack's own temp files. Excluded everywhere, even inside
/// forced includes and `.git/`.
pub const DEFAULT_EXCLUDES: &[&str] = &[
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "id_rsa*",
    "id_ed25519*",
    "id_ecdsa*",
    "id_dsa*",
    ".netrc",
    ".pgpass",
    "*.tidepack-tmp-*",
    "*.tidepack-new-*",
    "*.tidepack-kept-*",
];

/// `.git/` is always captured whole, as plain files, without ignore rules,
/// so a restore brings back the exact git state.
const ALWAYS_FORCED: &[&str] = &[".git"];

/// Example env files carry no secrets and are kept.
const DEFAULT_EXCLUDE_EXCEPTIONS: &[&str] = &[".env.example", ".env.sample", ".env.template"];

/// The workspace's include and exclude settings (`.tidepack.toml`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanRules {
    /// `[include].ignored`: globs of git-ignored folders to capture anyway.
    pub include_ignored: Vec<String>,
    /// `[exclude].paths`: globs to leave out, always.
    pub exclude_paths: Vec<String>,
    /// File globs whose chunks must be stored raw.
    pub never_compress: Vec<String>,
    /// Also list what ignore files left out (for `--show-excluded`).
    pub report_ignored: bool,
    /// Folders (relative paths) never walked, such as a store that lives
    /// inside the workspace.
    pub skip_dirs: Vec<Vec<u8>>,
}

/// Why a path was left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcludeReason {
    /// One of [`DEFAULT_EXCLUDES`].
    Default(String),
    /// `[exclude].paths` in the config.
    Config(String),
    /// A `.gitignore`, `.git/info/exclude` or `.tidepackignore` rule.
    IgnoreFile,
}

/// Compiled rules.
#[derive(Debug, Clone)]
pub struct Matchers {
    defaults: GlobSet,
    exceptions: GlobSet,
    config: GlobSet,
    config_patterns: Vec<String>,
    includes: GlobSet,
    raw: GlobSet,
}

impl Matchers {
    pub fn new(rules: &ScanRules) -> Result<Self, ScanError> {
        Ok(Self {
            raw: glob_set(&rules.never_compress)?,
            defaults: glob_set(DEFAULT_EXCLUDES)?,
            exceptions: glob_set(DEFAULT_EXCLUDE_EXCEPTIONS)?,
            config: glob_set(&rules.exclude_paths)?,
            config_patterns: rules.exclude_paths.clone(),
            includes: glob_set(
                &rules
                    .include_ignored
                    .iter()
                    .map(String::as_str)
                    .chain(ALWAYS_FORCED.iter().copied())
                    .collect::<Vec<_>>(),
            )?,
        })
    }

    /// Why `path` (relative, `/`-separated) is excluded, if it is.
    pub fn excluded(&self, path: &[u8]) -> Option<ExcludeReason> {
        if path
            .rsplit(|&b| b == b'/')
            .next()
            .is_some_and(session_recovery_name)
        {
            return Some(ExcludeReason::Default("session recovery file".into()));
        }
        let candidate = globset::Candidate::from_bytes(path);
        if let Some(index) = self.config.matches_candidate(&candidate).first() {
            return Some(ExcludeReason::Config(self.config_patterns[*index].clone()));
        }
        if !self.exceptions.is_match_candidate(&candidate)
            && let Some(index) = self.defaults.matches_candidate(&candidate).first()
        {
            return Some(ExcludeReason::Default(DEFAULT_EXCLUDES[*index].to_owned()));
        }
        None
    }

    pub fn never_compress(&self, path: &[u8]) -> bool {
        self.raw
            .is_match_candidate(&globset::Candidate::from_bytes(path))
    }

    /// Whether `path` is a forced-include folder.
    pub fn forced(&self, path: &[u8]) -> bool {
        self.includes
            .is_match_candidate(&globset::Candidate::from_bytes(path))
    }
}

/// Recovery files created by atomic agent-session imports.
pub fn session_recovery_name(name: &[u8]) -> bool {
    let mark = b".tidepack-bak-";
    let Some(at) = name.windows(mark.len()).rposition(|bytes| bytes == mark) else {
        return false;
    };
    let suffix = &name[at + mark.len()..];
    let (stamp, nonce) = suffix
        .iter()
        .position(|&b| b == b'-')
        .map_or((suffix, None), |at| {
            (&suffix[..at], Some(&suffix[at + 1..]))
        });
    at > 0
        && !stamp.is_empty()
        && stamp.iter().all(u8::is_ascii_digit)
        && nonce.is_none_or(|n| n.len() == 16 && n.iter().all(u8::is_ascii_hexdigit))
}

/// A pattern without a `/` matches at any depth, like `.gitignore`.
fn glob_set<S: AsRef<str>>(patterns: &[S]) -> Result<GlobSet, ScanError> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let pattern = pattern.as_ref().trim_end_matches('/');
        let anchored = match pattern.strip_prefix('/') {
            Some(rooted) => rooted.to_owned(),
            None if pattern.contains('/') => pattern.to_owned(),
            None => format!("**/{pattern}"),
        };
        builder.add(compile(&anchored, pattern)?);
    }
    builder
        .build()
        .map_err(|error| ScanError::BadGlob(error.to_string()))
}

fn compile(glob: &str, shown: &str) -> Result<Glob, ScanError> {
    GlobBuilder::new(glob)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|error| ScanError::BadGlob(format!("{shown}: {error}")))
}

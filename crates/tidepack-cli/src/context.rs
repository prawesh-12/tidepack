//! What every command needs: where things live, the workspace, its store.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use tidepack_core::{ObjectId, Paths, RefName, SnapshotSelector};
use tidepack_engine::{Checkout, Engine, Machine};
use tidepack_store::{RepoId, Store, StoreDirs, load_or_create_identity};

use crate::cli::Global;
use crate::config;
use crate::exit::Hinted;
use crate::output::Out;

pub struct Context {
    pub paths: Paths,
    pub global: Global,
    pub out: Out,
}

/// A workspace with its store open.
pub struct Opened {
    pub engine: Engine,
    pub checkout: Checkout,
    /// The workspace's `.tidepack.toml`, for commands that need settings
    /// beyond scan rules (agents, secrets, retention).
    pub config: config::WorkspaceConfig,
}

impl Context {
    pub fn new(global: Global) -> Self {
        Self {
            paths: Paths::from_env(),
            out: Out::new(&global),
            global,
        }
    }

    /// `-C <dir>`, or the current folder.
    pub fn start_dir(&self) -> Result<PathBuf> {
        let current = std::env::current_dir().context("cannot read the current folder")?;
        Ok(match &self.global.dir {
            Some(dir) => current.join(dir),
            None => current,
        })
    }

    /// The real path of a `--to` folder that may not exist yet. Checkout
    /// rows and agents' per-folder session names both use real paths, so
    /// `..`, `.`, a trailing slash or a linked parent must not survive.
    /// A symlink as the last component is kept, for the caller to refuse.
    pub fn target_folder(&self, given: &Path) -> Result<PathBuf> {
        let full: PathBuf = self.start_dir()?.join(given).components().collect();
        let mut missing = Vec::new();
        let mut known = full.as_path();
        while let (Some(parent), Some(name)) = (known.parent(), known.file_name()) {
            missing.push(name);
            known = parent;
            if let Ok(mut real) = known.canonicalize() {
                real.extend(missing.iter().rev());
                return Ok(real);
            }
        }
        full.canonicalize()
            .with_context(|| format!("cannot open {}", full.display()))
    }

    pub fn identity(&self) -> Result<age::pq::Identity> {
        load_or_create_identity(self.paths.config_dir())
            .context("cannot load this machine's identity")
    }

    /// Load the existing identity without creating one.
    pub fn existing_identity(&self) -> Result<age::pq::Identity> {
        tidepack_store::keys::load_identity(self.paths.config_dir())
            .context("cannot load this machine's existing identity")
    }

    pub fn unlock_identities(&self) -> Result<Vec<Box<dyn age::Identity>>> {
        self.identities_with(load_or_create_identity)
    }

    pub fn unlock_identities_readonly(&self) -> Result<Vec<Box<dyn age::Identity>>> {
        self.identities_with(tidepack_store::keys::load_identity)
    }

    fn identities_with(
        &self,
        native: fn(&Path) -> Result<age::pq::Identity, tidepack_store::KeyError>,
    ) -> Result<Vec<Box<dyn age::Identity>>> {
        let identity: Box<dyn age::Identity> = match &self.global.unlock_file {
            Some(path) => Box::new(
                tidepack_store::keys::load_passphrase_identity(path)
                    .context("cannot read the unlock file")?,
            ),
            None => Box::new(
                native(self.paths.config_dir()).context("cannot load this machine's identity")?,
            ),
        };
        Ok(vec![identity])
    }

    /// Where this workspace's store lives, without opening it.
    pub fn store_location(&self) -> Result<(StoreDirs, RepoId)> {
        let workspace = config::discover(&self.start_dir()?)?;
        let repo_id = workspace.config.repo_id()?;
        Ok((StoreDirs::new(&self.paths, repo_id), repo_id))
    }

    pub fn open(&self) -> Result<Opened> {
        self.open_at(&self.start_dir()?)
    }

    /// Open the workspace found walking up from `dir` (agent hooks name
    /// their working folder on stdin, which may differ from ours).
    pub fn open_at(&self, dir: &std::path::Path) -> Result<Opened> {
        self.open_workspace(config::discover(dir)?, false)
    }

    pub fn open_workspace(&self, workspace: config::Workspace, readonly: bool) -> Result<Opened> {
        let repo_id = workspace.config.repo_id()?;
        let store = if readonly {
            Store::open_readonly(&self.paths, repo_id, &self.unlock_identities_readonly()?)
        } else {
            Store::open(&self.paths, repo_id, &self.unlock_identities()?)
        }
        .with_context(|| format!("cannot open the store for workspace '{}'", workspace.name()))?;
        let machine = if readonly {
            config::read_machine(self.paths.config_dir())?
        } else {
            config::machine(self.paths.config_dir())?
        };
        let engine = Engine::new(
            Arc::new(store),
            Machine {
                id: machine.id,
                name: machine.name,
            },
        );
        let key = workspace.root.as_os_str().as_encoded_bytes();
        let ref_name = match engine.store().db().checkout(key)? {
            Some(row) => row.ref_name,
            None => main_ref()?,
        };
        let checkout = Checkout {
            path: workspace.root.clone(),
            ref_name,
            rules: workspace.config.scan_rules(),
        };
        Ok(Opened {
            engine,
            checkout,
            config: workspace.config,
        })
    }
}

pub fn main_ref() -> Result<RefName> {
    Ok(RefName::parse("main")?)
}

impl Opened {
    /// The newest snapshot of this checkout's ref, if any.
    pub fn head(&self) -> Result<Option<ObjectId>> {
        let store = self.engine.store();
        Ok(store
            .db()
            .read_ref(&self.checkout.ref_name, store.crypto())?
            .map(|state| state.snapshot))
    }

    /// Resolve a `<SNAP>` argument to a snapshot id, once.
    pub fn resolve(&self, text: &str) -> Result<ObjectId> {
        let store = self.engine.store();
        let selector = SnapshotSelector::parse(text).map_err(|error| {
            Hinted::error(
                format!("'{text}' is not a snapshot: {error}"),
                "use `@`, `@-N`, a ref name, or 6+ hex digits of an id from `tidepack log`",
            )
        })?;
        let (start, back) = match selector {
            SnapshotSelector::Current { first_parents } => {
                (self.ref_head(&self.checkout.ref_name)?, first_parents)
            }
            SnapshotSelector::Ref {
                name,
                first_parents,
            } => {
                let head = store.db().read_ref(&name, store.crypto())?;
                let head = head.ok_or_else(|| {
                    Hinted::error(
                        format!("no ref or snapshot named '{text}'"),
                        "use `@`, `@-N`, a ref name, or 6+ hex digits of an id from `tidepack log`",
                    )
                })?;
                (head.snapshot, first_parents)
            }
            SnapshotSelector::IdPrefix(prefix) => {
                let found = store.db().resolve_prefix(&prefix)?;
                match found.as_slice() {
                    [one] => (*one, 0),
                    [] => {
                        return Err(Hinted::error(
                            format!("no snapshot id starts with {prefix}"),
                            "list snapshots with `tidepack log`",
                        ));
                    }
                    _ => {
                        return Err(Hinted::error(
                            format!("{} snapshots start with {prefix}", found.len()),
                            "give more hex digits",
                        ));
                    }
                }
            }
        };
        let mut id = start;
        for walked in 0..back {
            let row = store.db().snapshot_row(&id)?;
            // The log chain, not the object graph: gc rewires it past
            // forgotten snapshots, so `@-1` jumps over them.
            id = row.and_then(|row| row.log_parent).ok_or_else(|| {
                Hinted::error(
                    format!(
                        "'{text}' goes back {back} {}, but history ends after {walked}",
                        if back == 1 { "snapshot" } else { "snapshots" }
                    ),
                    "see how far it goes with `tidepack log`",
                )
            })?;
        }
        Ok(id)
    }

    fn ref_head(&self, name: &RefName) -> Result<ObjectId> {
        let store = self.engine.store();
        store
            .db()
            .read_ref(name, store.crypto())?
            .map(|state| state.snapshot)
            .ok_or_else(|| {
                Hinted::error(
                    format!("'{}' has no snapshots yet", name.as_str()),
                    "take one with `tidepack snap`",
                )
            })
    }
}

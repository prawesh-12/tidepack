//! `tidepack init`.

use std::fs::OpenOptions;
use std::io::Write;

use anyhow::{Context as _, Result};
use serde_json::json;
use tidepack_chunk::ChunkParams;
use tidepack_store::store::now_ms;
use tidepack_store::{CheckoutRow, CommitRequest, InitParams, Store};

use crate::cli::InitArgs;
use crate::commands::key::parse_recipient;
use crate::config::{CONFIG_FILE, initial_config};
use crate::context::{Context, main_ref};
use crate::exit::Hinted;

pub fn run(context: &Context, args: InitArgs) -> Result<()> {
    let folder = context.start_dir()?;
    let folder = folder
        .canonicalize()
        .with_context(|| format!("cannot open {}", folder.display()))?;
    let config_path = folder.join(CONFIG_FILE);
    if config_path.exists() {
        return Err(Hinted::error(
            format!("{} is already a Tidepack workspace", folder.display()),
            "take a snapshot with `tidepack snap`",
        ));
    }

    let identity = context.identity()?;
    let mut recipients: Vec<Box<dyn age::Recipient + Send>> = vec![Box::new(identity.to_public())];
    for text in &args.recipient {
        recipients.push(parse_recipient(text)?);
    }
    let name = args.name.unwrap_or_else(|| {
        folder
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".to_owned())
    });

    let store = Store::init(
        &context.paths,
        InitParams {
            workspace_name: name.clone(),
            chunk: ChunkParams::default(),
            recipients,
        },
    )
    .context("cannot create the store")?;
    let repo_id = store.repo_id();

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&config_path)
        .with_context(|| format!("cannot write {}", config_path.display()))?;
    file.write_all(initial_config(repo_id, &name, &args.recipient).as_bytes())?;
    file.sync_all()?;

    let checkout_key = folder.as_os_str().as_encoded_bytes().to_vec();
    store.begin_write()?.commit(CommitRequest {
        snapshot: None,
        ref_update: None,
        stat_cache: Vec::new(),
        checkout: Some(CheckoutRow {
            path: checkout_key,
            ref_name: main_ref()?,
            created_at: now_ms(),
        }),
        ..CommitRequest::default()
    })?;

    let out = &context.out;
    out.line(format!(
        "initialized workspace '{name}' (repository {repo_id}, encrypted)"
    ));
    out.line("next: tidepack snap");
    out.line("tip: make a recovery key in case this machine is lost: tidepack key add --recovery");
    out.json(&json!({
        "repository": repo_id.to_string(),
        "name": name,
        "path": folder.display().to_string(),
    }));
    Ok(())
}

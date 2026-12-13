//! `tidepack fork <name> [<snap>] [--to <dir>]`.

use anyhow::Result;
use serde_json::json;
use tidepack_core::RefName;
use tidepack_engine::{SnapMethod, SnapOptions, SnapOutcome};
use tidepack_restore::{RestoreError, fork};

use crate::cli::ForkArgs;
use crate::context::Context;
use crate::exit::{Hinted, portable_refusal};
use crate::output::{self, StageLines};

pub fn run(context: &Context, args: ForkArgs) -> Result<()> {
    let opened = context.open()?;
    let out = &context.out;
    let ref_name = RefName::parse(&format!("fork/{}", args.name)).map_err(|error| {
        Hinted::error(
            format!("'{}' can't name a fork: {error}", args.name),
            "use lower-case letters, digits, '.', '_' and '-'",
        )
    })?;

    let snapshot = match &args.snap {
        Some(text) => opened.resolve(text)?,
        // Snapshot first, so the fork starts from an exact recorded point.
        None => match opened.engine.snap(
            &opened.checkout,
            SnapOptions {
                message: format!("auto: before fork {}", args.name),
                method: SnapMethod::Manual,
                sessions: None,
                allow_empty: false,
            },
            &StageLines(out.progress),
        )? {
            SnapOutcome::Created { id, .. } => id,
            SnapOutcome::NoChanges { head } => head,
            SnapOutcome::RefMoved { .. } => {
                return Err(Hinted::conflict(
                    "the workspace kept changing while saving it before the fork; nothing was forked",
                    "another tidepack process is snapshotting this workspace; try again",
                ));
            }
        },
    };

    let workspace = &opened.checkout.path;
    let target = match &args.to {
        Some(dir) => context.start_dir()?.join(dir),
        None => {
            let mut folder = workspace
                .file_name()
                .unwrap_or("workspace".as_ref())
                .to_owned();
            folder.push("-");
            folder.push(&args.name);
            workspace.parent().unwrap_or(workspace).join(folder)
        }
    };
    let stats = fork(
        &opened.engine,
        &opened.checkout,
        snapshot,
        &target,
        &ref_name,
    )
    .map_err(|error| match error {
        RestoreError::NotPortable { layout } => portable_refusal(layout),
        other => {
            anyhow::Error::new(other).context(format!("cannot fork into {}", target.display()))
        }
    })?;

    out.line(format!(
        "fork '{}' at {} (reflinked {} files, copied {}, from store {})",
        args.name,
        target.display(),
        stats.reflinked,
        stats.copied,
        stats.from_store
    ));
    out.line(format!(
        "snapshots taken inside it go to {}; the original stays on {}",
        ref_name.as_str(),
        opened.checkout.ref_name.as_str()
    ));
    out.json(&json!({
        "fork": args.name,
        "ref": ref_name.as_str(),
        "path": output::path_json(target.as_os_str().as_encoded_bytes()),
        "snapshot": snapshot.to_string(),
        "reflinked": stats.reflinked,
        "copied": stats.copied,
        "from_store": stats.from_store,
        "symlinks": stats.restore.symlinks_written,
        "folders": stats.restore.folders_created,
    }));
    Ok(())
}

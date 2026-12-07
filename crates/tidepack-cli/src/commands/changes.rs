//! `tidepack diff` and `tidepack restore`.

use anyhow::{Context as _, Result};
use serde_json::json;
use tidepack_engine::{SnapMethod, SnapOptions, SnapOutcome};
use tidepack_restore::{
    DiffOptions, RestoreOptions, apply_restore, diff_trees, diff_with_folder, plan_restore,
};

use crate::cli::{DiffArgs, RestoreArgs};
use crate::commands::print_changes;
use crate::context::Context;
use crate::exit::Hinted;
use crate::output::{self, StageLines};

pub fn diff(context: &Context, args: DiffArgs) -> Result<()> {
    let opened = context.open()?;
    let store = opened.engine.store();
    let options = DiffOptions { mtime: args.mtime };
    // Both sides are resolved before anything is read.
    let a = opened.resolve(&args.a)?;
    let b = args
        .b
        .as_deref()
        .map(|text| opened.resolve(text))
        .transpose()?;
    let a_root = store.get_snapshot(&a)?.root;
    let changes = match b {
        Some(b) => diff_trees(
            store.as_ref(),
            a_root,
            store.get_snapshot(&b)?.root,
            options,
        )?,
        None => diff_with_folder(&opened.engine, a_root, &opened.checkout, options)?,
    };
    let listed = print_changes(&context.out, &changes, args.stat);
    context.out.json(&json!({
        "a": a.to_string(),
        "b": b.map(|id| id.to_string()),
        "changes": listed,
    }));
    Ok(())
}

pub fn restore(context: &Context, args: RestoreArgs) -> Result<()> {
    let opened = context.open()?;
    let out = &context.out;
    // Resolve first: `restore @` means the head when the command was typed,
    // not the snapshot taken below.
    let target = opened.resolve(&args.snap)?;
    let root = opened.engine.store().get_snapshot(&target)?.root;

    if args.dry_run {
        let plan = plan_restore(&opened.engine, &opened.checkout, root)?;
        out.line(format!(
            "restoring {} would write {} files ({}) and delete {} paths",
            output::short(&target),
            plan.files_to_write(),
            output::bytes(plan.bytes_to_write()),
            plan.deletions().len()
        ));
        for path in plan.deletions() {
            out.line(format!("D  {}", output::path(path)));
        }
        for path in plan.out_of_scope_losses() {
            out.line(format!(
                "untracked, would need --force: {}",
                output::path(path)
            ));
        }
        out.json(&json!({
            "target": target.to_string(),
            "dry_run": true,
            "files_to_write": plan.files_to_write(),
            "bytes_to_write": plan.bytes_to_write(),
            "deletions": plan.deletions().iter().map(|path| output::path_json(path)).collect::<Vec<_>>(),
            "out_of_scope_losses": plan.out_of_scope_losses().iter().map(|path| output::path_json(path)).collect::<Vec<_>>(),
        }));
        return Ok(());
    }

    let sessions = super::snapshots::sessions_tree(
        context,
        &opened,
        None,
        tidepack_store::WriteOptions::default().lock_timeout,
    )?;
    let saved = match opened.engine.snap(
        &opened.checkout,
        SnapOptions {
            message: format!("auto: before restore to {}", output::short(&target)),
            method: SnapMethod::Manual,
            sessions,
            allow_empty: false,
        },
        &StageLines(out.progress),
    )? {
        SnapOutcome::Created { id, .. } => id,
        SnapOutcome::NoChanges { head } => head,
        SnapOutcome::RefMoved { .. } => {
            return Err(Hinted::conflict(
                "the workspace kept changing while saving it before the restore; nothing was restored",
                "another tidepack process is snapshotting this workspace; try again",
            ));
        }
    };
    out.line(format!(
        "saved the folder as {0}; undo this restore with `tidepack restore {0}`",
        output::short(&saved)
    ));

    let options = RestoreOptions {
        force: args.force,
        durable: args.durable,
    };
    let stats = plan_restore(&opened.engine, &opened.checkout, root)
        .and_then(|plan| apply_restore(&opened.engine, &opened.checkout, &plan, &options))
        .with_context(|| format!("the folder was saved as {} first", output::short(&saved)))?;
    out.line(format!(
        "restored {}: {} files written, {} fixed, {} deleted",
        output::short(&target),
        stats.files_written,
        stats.files_fixed,
        stats.paths_deleted
    ));
    out.json(&json!({
        "restored": target.to_string(),
        "saved": saved.to_string(),
        "files_written": stats.files_written,
        "bytes_written": stats.bytes_written,
        "files_fixed": stats.files_fixed,
        "symlinks_written": stats.symlinks_written,
        "folders_created": stats.folders_created,
        "paths_deleted": stats.paths_deleted,
    }));
    Ok(())
}

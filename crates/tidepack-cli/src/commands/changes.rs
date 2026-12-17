//! `tidepack diff` and `tidepack restore`.

use anyhow::{Context as _, Result};
use data_encoding::BASE64;
use serde_json::json;
use tidepack_core::ObjectId;
use tidepack_engine::{SnapMethod, SnapOptions, SnapOutcome};
use tidepack_restore::{
    Change, DiffOptions, RestoreOptions, apply_restore, diff_trees, diff_with_folder, plan_restore,
};

use crate::cli::{DiffArgs, RestoreArgs, UndoArgs};
use crate::commands::print_changes;
use crate::context::Context;
use crate::exit::Hinted;
use crate::output::{self, StageLines};

pub fn diff(context: &Context, args: DiffArgs) -> Result<()> {
    let opened = context.open()?;
    let store = opened.engine.store();
    let options = DiffOptions { mtime: args.mtime };
    // Both sides are resolved before anything is read.
    let a = opened.resolve(args.a.as_deref().unwrap_or("@"))?;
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
    if changes.is_empty() {
        context.out.line("no differences");
    }
    context.out.json(&json!({
        "a": a.to_string(),
        "b": b.map(|id| id.to_string()),
        "changes": listed,
    }));
    Ok(())
}

pub fn restore(context: &Context, args: RestoreArgs) -> Result<()> {
    restore_to(context, &args).map(|_| ())
}

/// Restore the folder, then save it, so the head always matches the
/// folder and the next snapshot builds on the restored state. Returns
/// that head, or `None` for a dry run.
fn restore_to(context: &Context, args: &RestoreArgs) -> Result<Option<ObjectId>> {
    let opened = context.open()?;
    let out = &context.out;
    // Resolve first: `restore @` means the head when the command was typed,
    // not the snapshot taken below.
    let target = opened.resolve(&args.snap)?;
    let root = opened.engine.store().get_snapshot(&target)?.root;

    if args.dry_run {
        let plan = plan_restore(&opened.engine, &opened.checkout, root)?;
        out.line(format!(
            "restoring {} would write {} ({}) and delete {}",
            output::short(&target),
            output::counted(plan.files_to_write() as u64, "file", "files"),
            output::bytes(plan.bytes_to_write()),
            output::counted(plan.deletions().len() as u64, "path", "paths")
        ));
        // Files whose contents go back: changed since the target (`M`), or
        // gone from the folder and brought back (`A`). Files the folder only
        // has are the plan's deletions.
        let writes: Vec<(Vec<u8>, char)> = diff_with_folder(
            &opened.engine,
            root,
            &opened.checkout,
            DiffOptions::default(),
        )?
        .into_iter()
        .filter_map(|(path, change)| match change {
            Change::Added => None,
            Change::Deleted => Some((path, 'A')),
            _ => Some((path, 'M')),
        })
        .collect();
        for (path, letter) in &writes {
            out.line(format!("{letter}  {}", output::path(path)));
        }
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
            "writes": writes.iter().map(|(path, _)| output::path_json(path)).collect::<Vec<_>>(),
            "deletions": plan.deletions().iter().map(|path| output::path_json(path)).collect::<Vec<_>>(),
            "out_of_scope_losses": plan.out_of_scope_losses().iter().map(|path| output::path_json(path)).collect::<Vec<_>>(),
        }));
        return Ok(None);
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
        "restored {}: {} written, {} fixed, {} deleted",
        output::short(&target),
        output::counted(stats.files_written as u64, "file", "files"),
        stats.files_fixed,
        stats.paths_deleted
    ));
    let head = record_restored(context, &opened, &target, saved);
    out.json(&json!({
        "restored": target.to_string(),
        "saved": saved.to_string(),
        "head": head.to_string(),
        "files_written": stats.files_written,
        "bytes_written": stats.bytes_written,
        "files_fixed": stats.files_fixed,
        "symlinks_written": stats.symlinks_written,
        "folders_created": stats.folders_created,
        "paths_deleted": stats.paths_deleted,
    }));
    Ok(Some(head))
}

/// Save the restored folder as the new head. The restore itself already
/// succeeded, so a failure here is a warning: the folder is right, only
/// the head still points at the state saved before it.
fn record_restored(
    context: &Context,
    opened: &crate::context::Opened,
    target: &ObjectId,
    saved: ObjectId,
) -> ObjectId {
    let outcome = super::snapshots::sessions_tree(
        context,
        opened,
        None,
        tidepack_store::WriteOptions::default().lock_timeout,
    )
    .and_then(|sessions| {
        opened
            .engine
            .snap(
                &opened.checkout,
                SnapOptions {
                    message: format!("restored {}", output::short(target)),
                    method: SnapMethod::Manual,
                    sessions,
                    allow_empty: false,
                },
                &StageLines(context.out.progress),
            )
            .map_err(anyhow::Error::from)
    });
    match outcome {
        Ok(SnapOutcome::Created { id, .. }) => id,
        Ok(SnapOutcome::NoChanges { head }) => head,
        Ok(SnapOutcome::RefMoved { .. }) | Err(_) => {
            context.out.warn(format!(
                "the folder is restored, but saving it as the newest snapshot failed; run `tidepack snap` so the next snapshot starts from {}",
                output::short(target)
            ));
            saved
        }
    }
}

/// How many snapshots `undo` walks past whose files are all the same,
/// such as hook snapshots of turns that only talked.
const UNDO_SEARCH: usize = 1000;

/// `tidepack undo`: go back one saved state from where the folder is.
///
/// - Unsaved changes: back to the newest snapshot.
/// - Folder matches the newest snapshot: back to the nearest earlier
///   snapshot whose files differ. Snapshots that only add conversation
///   are passed over, so every undo changes files.
///
/// An earlier undo leaves a new head that stands for the snapshot it went
/// back to. The local undo record maps it back, so repeated undos keep
/// going back instead of swapping between two states. `restore` saves
/// the folder first, so every undo can itself be undone.
pub fn undo(context: &Context, args: UndoArgs) -> Result<()> {
    let opened = context.open()?;
    let store = opened.engine.store();
    let head = opened.head()?.ok_or_else(|| {
        Hinted::error(
            "there is nothing to undo: this workspace has no snapshots yet",
            "take one with `tidepack snap`",
        )
    })?;
    let repo_id = store.repo_id();
    let machine_id = opened.engine.machine().id.clone();
    let path_b64 = BASE64.encode(opened.checkout.path.as_os_str().as_encoded_bytes());
    let root_of = |id: &ObjectId| store.get_snapshot(id).map(|snapshot| snapshot.root);
    let parent_of = |id: &ObjectId| -> Result<Option<ObjectId>> {
        Ok(store.db().snapshot_row(id)?.and_then(|row| row.log_parent))
    };
    let head_root = root_of(&head)?;
    // Same files as far as a person can tell: the same root, or roots that
    // differ only in what `diff` ignores, such as modification times.
    let same_files = |a: ObjectId, b: ObjectId| -> Result<bool> {
        Ok(a == b || diff_trees(&**store, a, b, DiffOptions::default())?.is_empty())
    };

    // Where the folder logically is. Walk back over snapshots with the
    // head's files; if one is the head an earlier undo left, the folder
    // stands for the snapshot that undo went to.
    let point = crate::state::read_undo_point(&context.paths, &repo_id, &machine_id, &path_b64);
    let mut at = head;
    let mut id = head;
    for _ in 0..UNDO_SEARCH {
        if let Some(point) = &point
            && point.head == id.to_string()
            && let Ok(went) = point.at.parse::<ObjectId>()
            && store.get_snapshot(&went).is_ok()
        {
            at = went;
            break;
        }
        match parent_of(&id)? {
            Some(parent) if same_files(root_of(&parent)?, head_root)? => id = parent,
            _ => break,
        }
    }

    let clean = diff_with_folder(
        &opened.engine,
        head_root,
        &opened.checkout,
        DiffOptions::default(),
    )?
    .is_empty();
    let target = if clean {
        let at_root = root_of(&at)?;
        let mut id = at;
        let mut found = None;
        for _ in 0..UNDO_SEARCH {
            let Some(parent) = parent_of(&id)? else { break };
            if !same_files(root_of(&parent)?, at_root)? {
                found = Some(parent);
                break;
            }
            id = parent;
        }
        found.ok_or_else(|| {
            Hinted::error(
                "there is nothing to undo: no earlier snapshot has different files",
                "list snapshots with `tidepack log`",
            )
        })?
    } else {
        head
    };
    let lands_on = if clean { target } else { at };

    let row = store.get_snapshot(&target)?;
    let message = if row.message.is_empty() {
        String::new()
    } else {
        format!(", \"{}\"", row.message)
    };
    context.out.line(format!(
        "going back to {} ({}{message})",
        output::short(&target),
        output::age(row.created_at_ms, tidepack_store::store::now_ms())
    ));
    drop(opened);
    let restored = restore_to(
        context,
        &RestoreArgs {
            snap: target.to_string(),
            force: false,
            durable: false,
            dry_run: args.dry_run,
        },
    )?;
    if let Some(new_head) = restored {
        // Best effort: without this record the next undo goes back from
        // the new head, which returns to the state this undo saved.
        let _ = crate::state::record_undo_point(
            &context.paths,
            &repo_id,
            &machine_id,
            crate::state::UndoEntry {
                path_b64,
                at: lands_on.to_string(),
                head: new_head.to_string(),
            },
        );
    }
    Ok(())
}

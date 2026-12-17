//! `tidepack snap`, `log`, `show` and `status`.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};
use tidepack_core::{Entry, ObjectId};
use tidepack_engine::{SideRef, SnapMethod, SnapOptions, SnapOutcome};
use tidepack_restore::{DiffOptions, diff_with_folder};
use tidepack_scan::{ExcludeReason, ScanWarning, scan};
use tidepack_store::SnapshotRow;
use tidepack_store::store::now_ms;

use tidepack_agents::{AgentKind, SessionAdapter, adapters, put_captured};
use tidepack_store::CommitRequest;

use crate::cli::{LogArgs, ShowArgs, SnapArgs};
use crate::commands::print_changes;
use crate::context::{Context, Opened};
use crate::exit::Hinted;
use crate::output::{self, StageLines};

/// Capture the enabled agents' session files for this workspace into
/// the store and return the sessions tree id, for the snapshot being
/// taken. The objects are committed in their own transaction first, so
/// the snapshot transaction can point at them.
pub(crate) fn sessions_tree(
    context: &Context,
    opened: &Opened,
    last_session: Option<(AgentKind, String)>,
    lock_timeout: Duration,
) -> Result<Option<ObjectId>> {
    capture_sessions_tree(
        context,
        opened.engine.store(),
        &opened.checkout.path,
        &opened.config.agents,
        last_session,
        lock_timeout,
    )
}

/// After a command edited `.tidepack.toml` (a remote added or
/// removed), save that edit as its own snapshot when it is the only
/// change since the last one, so `push` and `ready` don't report the
/// command's own edit as unsaved work. Any other change is left for the
/// next turn or `snap`. Best effort: a store that can't be opened, or a
/// workspace with no snapshot yet, saves nothing.
pub(crate) fn save_settings_edit(context: &Context, message: &str) -> Option<ObjectId> {
    let opened = context.open().ok()?;
    let store = opened.engine.store();
    let head = store
        .db()
        .read_ref(&opened.checkout.ref_name, store.crypto())
        .ok()??
        .snapshot;
    let root = store.get_snapshot(&head).ok()?.root;
    let changes = diff_with_folder(
        &opened.engine,
        root,
        &opened.checkout,
        DiffOptions::default(),
    )
    .ok()?;
    let only_settings = matches!(
        changes.as_slice(),
        [(path, _)] if path.as_slice() == crate::config::CONFIG_FILE.as_bytes()
    );
    if !only_settings {
        return None;
    }
    let sessions = sessions_tree(
        context,
        &opened,
        None,
        tidepack_store::WriteOptions::default().lock_timeout,
    )
    .ok()?;
    let options = SnapOptions {
        message: message.to_owned(),
        method: SnapMethod::Manual,
        sessions,
        allow_empty: false,
    };
    match opened
        .engine
        .snap(&opened.checkout, options, &StageLines(false))
        .ok()?
    {
        SnapOutcome::Created { id, .. } => Some(id),
        _ => None,
    }
}

/// Capture the enabled agents' sessions for `workspace` in `store`.
pub(crate) fn capture_sessions_tree(
    context: &Context,
    store: &tidepack_store::Store,
    workspace: &std::path::Path,
    agents: &crate::config::AgentsSection,
    last_session: Option<(AgentKind, String)>,
    lock_timeout: Duration,
) -> Result<Option<ObjectId>> {
    let owned = adapters(&context.paths);
    let enabled: Vec<&dyn SessionAdapter> = owned
        .iter()
        .filter_map(|adapter| {
            let on = match adapter.agent() {
                AgentKind::Claude => agents.claude,
                AgentKind::Codex => agents.codex,
            };
            on.then(|| adapter.as_ref())
        })
        .collect();
    if enabled.is_empty() {
        return Ok(None);
    }
    let hints: Vec<(AgentKind, String)> = last_session.into_iter().collect();
    // Discover first: with nothing captured there is no transaction
    // at all (no empty commit, no lock wait).
    let Some(files) = tidepack_agents::capture_files(&enabled, workspace, &hints)? else {
        return Ok(None);
    };
    let txn = store.begin_write_with(tidepack_store::WriteOptions {
        lock_timeout,
        ..tidepack_store::WriteOptions::default()
    })?;
    let id = put_captured(store, &txn, &files)?;
    txn.commit(CommitRequest::default())?;
    Ok(Some(id))
}

pub fn snap(context: &Context, args: SnapArgs) -> Result<()> {
    let opened = context.open()?;
    let out = &context.out;
    let mut excluded = Vec::new();
    if args.show_excluded {
        let mut rules = opened.engine.scan_rules(&opened.checkout)?;
        rules.report_ignored = true;
        for item in scan(&opened.checkout.path, &rules)?.excluded {
            let reason = match item.reason {
                ExcludeReason::Default(pattern) => format!("default exclude {pattern}"),
                ExcludeReason::Config(pattern) => format!("[exclude] {pattern}"),
                ExcludeReason::IgnoreFile => "ignore file".to_owned(),
            };
            out.line(format!(
                "excluded  {}  ({reason})",
                output::path(&item.path)
            ));
            let mut entry = output::path_json(&item.path);
            entry["reason"] = json!(reason);
            excluded.push(entry);
        }
    }

    let sessions = sessions_tree(
        context,
        &opened,
        None,
        tidepack_store::WriteOptions::default().lock_timeout,
    )?;
    let options = SnapOptions {
        message: args.message.unwrap_or_default(),
        method: SnapMethod::Manual,
        sessions,
        allow_empty: args.allow_empty,
    };
    let outcome = opened
        .engine
        .snap(&opened.checkout, options, &StageLines(out.progress))?;
    let mut report = match outcome {
        SnapOutcome::Created {
            id,
            stats,
            side_ref,
            warnings,
        } => {
            report_capture_warnings(out, &warnings, side_ref.as_ref(), &stats.unstable);
            out.line(format!(
                "snapshot {} ({} read, {} new)",
                output::short(&id),
                output::counted(stats.files_read, "file", "files"),
                output::bytes(stats.new_bytes_stored)
            ));
            json!({
                "snapshot": id.to_string(),
                "created": true,
                "files": stats.files,
                "files_read": stats.files_read,
                "bytes_read": stats.bytes_read,
                "new_bytes_stored": stats.new_bytes_stored,
                "method": stats.method.map(output::method),
                "unstable": stats.unstable.iter().map(|path| output::path_json(path)).collect::<Vec<_>>(),
                "elapsed_ms": stats.elapsed.as_millis() as u64,
                "side_ref": side_ref.as_ref().map(|side| side.name.as_str()),
            })
        }
        SnapOutcome::NoChanges { head } => {
            out.line(format!("no changes since {}", output::short(&head)));
            json!({ "snapshot": head.to_string(), "created": false })
        }
        SnapOutcome::RefMoved { .. } => {
            return Err(Hinted::conflict(
                format!(
                    "'{}' kept moving while this snapshot was taken; nothing was recorded",
                    opened.checkout.ref_name.as_str()
                ),
                "another tidepack process is snapshotting this workspace; run `tidepack snap` again",
            ));
        }
    };
    if args.show_excluded {
        report["excluded"] = Value::Array(excluded);
    }
    out.json(&report);
    Ok(())
}

/// Tell the user what a new snapshot left out or where it went instead
/// of its ref: shared by `snap` and the first snapshot `init` takes.
pub(crate) fn report_capture_warnings(
    out: &output::Out,
    warnings: &[ScanWarning],
    side_ref: Option<&SideRef>,
    unstable: &[Vec<u8>],
) {
    for warning in warnings {
        out.warn(match warning {
            ScanWarning::Unreadable { path, error } => format!(
                "could not read {}; left out of this snapshot ({error})",
                output::path(path)
            ),
            ScanWarning::Special { path, kind } => {
                format!("skipped {kind} {}; not captured", output::path(path))
            }
            ScanWarning::MountPoint { path } => format!(
                "did not walk into {} (another filesystem); left out of this snapshot",
                output::path(path)
            ),
        });
    }
    if let Some(side) = side_ref {
        out.warn(match &side.owner_name {
            Some(owner) => format!(
                "this workspace was handed off to {}; saved as {}",
                output::path(owner.as_bytes()),
                side.name.as_str()
            ),
            None => format!(
                "this workspace was handed off; saved as {}",
                side.name.as_str()
            ),
        });
    }
    for path in unstable {
        out.warn(format!(
            "{} kept changing while read; left out of this snapshot",
            output::path(path)
        ));
    }
}

fn row_json(row: &SnapshotRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "parent": row.first_parent.map(|id| id.to_string()),
        "created_at_ms": row.created_at_ms,
        "machine": row.machine_name,
        "method": output::method(row.method),
        "message": row.message,
    })
}

/// Up to `count` snapshots from `start`, following the log chain
/// (gc rewires it past forgotten snapshots).
fn history(opened: &Opened, start: ObjectId, count: usize) -> Result<Vec<SnapshotRow>> {
    let db = opened.engine.store().db();
    let mut rows = Vec::new();
    let mut next = Some(start);
    while let Some(id) = next
        && rows.len() < count
    {
        let Some(row) = db.snapshot_row(&id)? else {
            break;
        };
        next = row.log_parent;
        rows.push(row);
    }
    Ok(rows)
}

pub fn log(context: &Context, args: LogArgs) -> Result<()> {
    let opened = context.open()?;
    let mut rows = if args.all_refs {
        let store = opened.engine.store();
        let heads = store.db().list_refs(store.crypto())?;
        let mut seen = HashSet::new();
        let mut all = Vec::new();
        for head in heads {
            for row in history(&opened, head.snapshot, args.count)? {
                if seen.insert(row.id) {
                    all.push(row);
                }
            }
        }
        all.sort_by_key(|row| std::cmp::Reverse(row.created_at_ms));
        all.truncate(args.count);
        all
    } else {
        match opened.head()? {
            Some(head) => history(&opened, head, args.count)?,
            None => Vec::new(),
        }
    };
    rows.truncate(args.count);

    let out = &context.out;
    if rows.is_empty() {
        out.line("no snapshots yet; take one with `tidepack snap`");
    }
    let now = now_ms();
    for row in &rows {
        out.line(format!(
            "{}  {:>8}  {}  {:<5}  {}",
            output::short(&row.id),
            output::age(row.created_at_ms, now),
            output::one_line(&row.machine_name),
            output::method_label(row.method),
            output::one_line(&row.message)
        ));
    }
    out.json(&json!({ "snapshots": rows.iter().map(row_json).collect::<Vec<_>>() }));
    Ok(())
}

pub fn show(context: &Context, args: ShowArgs) -> Result<()> {
    let opened = context.open()?;
    let id = opened.resolve(&args.snap)?;
    let snapshot = opened.engine.store().get_snapshot(&id)?;
    let (mut files, mut folders, mut symlinks, mut size) = (0u64, 0u64, 0u64, 0u64);
    for item in opened.engine.walk_tree(snapshot.root) {
        match item?.1 {
            Entry::File { size: length, .. } => {
                files += 1;
                size += length;
            }
            Entry::Dir { .. } => folders += 1,
            Entry::Symlink { .. } => symlinks += 1,
        }
    }

    let out = &context.out;
    let parents: Vec<String> = snapshot.parents.iter().map(ToString::to_string).collect();
    out.line(format!("snapshot  {id}"));
    out.line(format!(
        "parents   {}",
        if parents.is_empty() {
            "none".to_owned()
        } else {
            parents.join(" ")
        }
    ));
    out.line(format!(
        "created   {} ({})",
        output::utc(snapshot.created_at_ms),
        output::age(snapshot.created_at_ms, now_ms())
    ));
    out.line(format!(
        "machine   {} ({})",
        output::one_line(&snapshot.machine_name),
        snapshot.machine_id
    ));
    out.line(format!("method    {}", output::method(snapshot.method)));
    if !snapshot.message.is_empty() {
        out.line(format!("message   {}", output::one_line(&snapshot.message)));
    }
    out.line(format!(
        "folder    {}",
        output::path(&snapshot.workspace_path)
    ));
    out.line(format!(
        "contents  {files} files ({}), {folders} folders, {symlinks} symlinks",
        output::bytes(size)
    ));
    if let Some(sessions) = snapshot.sessions {
        out.line(format!("sessions  {sessions}"));
    }
    out.json(&json!({
        "id": id.to_string(),
        "root": snapshot.root.to_string(),
        "parents": parents,
        "created_at_ms": snapshot.created_at_ms,
        "machine": snapshot.machine_name,
        "machine_id": snapshot.machine_id,
        "method": output::method(snapshot.method),
        "message": snapshot.message,
        "workspace_path": output::path_json(&snapshot.workspace_path),
        "files": files,
        "folders": folders,
        "symlinks": symlinks,
        "bytes": size,
        "sessions": snapshot.sessions.map(|id| id.to_string()),
        "tool_version": snapshot.tool_version,
    }));
    Ok(())
}

pub fn status(context: &Context) -> Result<()> {
    let opened = context.open()?;
    let out = &context.out;
    let Some(head) = opened.head()? else {
        out.line("no snapshots yet; take one with `tidepack snap`");
        out.json(&json!({ "head": null, "changes": [] }));
        return Ok(());
    };
    let root = opened.engine.store().get_snapshot(&head)?.root;
    let changes = diff_with_folder(
        &opened.engine,
        root,
        &opened.checkout,
        DiffOptions::default(),
    )?;
    if changes.is_empty() {
        out.line(format!("no changes since {}", output::short(&head)));
    } else {
        out.line(format!(
            "{} since {}",
            output::counted(changes.len() as u64, "change", "changes"),
            output::short(&head)
        ));
    }
    let listed = print_changes(out, &changes, false);
    out.json(&json!({ "head": head.to_string(), "changes": listed }));
    Ok(())
}

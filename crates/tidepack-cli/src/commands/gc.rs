//! `tidepack gc` (local and remote) and `tidepack rekey`.
//!
//! Local gc runs in the store: retention, mark, repack, a fresh mark,
//! then sweep under grace and lease checks. Remote gc is client-driven:
//! the client marks from its key and the remote enforces grace and
//! leases itself. Rekey rewrites the kept history under a new master
//! key so the old one stops opening anything written afterwards.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, IsTerminal, Read};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};
use tidepack_chunk::chunk_reader;
use tidepack_core::{Encode, Entry, ObjectId, ObjectKind, Snapshot, TreeBuilder};
use tidepack_store::gc::{GcOptions, RetentionPolicy, prune_retention, run_gc};
use tidepack_store::{
    CommitRequest, InitParams, RefUpdate, RepoId, SnapshotRow, Store, store::now_ms, tool_version,
};
use tidepack_transport::{
    PushOptions, RemoteGcReport, RemoteUrl, SyncTarget, delete_remote_repo, gc_remote, push,
};

use super::handoff::connect_remote;
use super::key::parse_recipient;
use super::sync::pick_remote;
use crate::cli::{GcArgs, RekeyArgs};
use crate::config::{self, RemoteSection};
use crate::context::Context;
use crate::exit::Hinted;
use crate::output;

/// Default grace period: 24 hours.
const DEFAULT_GRACE_MS: u64 = 24 * 3600 * 1000;
/// The shortest grace a user may ask for outside tests.
const MIN_GRACE_MS: u64 = 3600 * 1000;

/// Parse a duration like `24h`, `7d`, `90m`, or a compound `1h30m`.
fn parse_duration_ms(text: &str) -> Result<u64> {
    let bad = || {
        Hinted::error(
            format!("'{text}' is not a duration"),
            "write it like 24h, 7d, 90m, or 1h30m",
        )
    };
    let mut total: u64 = 0;
    let mut rest = text.trim();
    if rest.is_empty() {
        return Err(bad());
    }
    while !rest.is_empty() {
        let digits: usize = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return Err(bad());
        }
        let value: u64 = rest[..digits].parse().map_err(|_| bad())?;
        rest = &rest[digits..];
        let (unit_ms, used) = if rest.starts_with("ms") {
            (1, 2)
        } else if rest.starts_with('s') {
            (1_000, 1)
        } else if rest.starts_with('m') {
            (60_000, 1)
        } else if rest.starts_with('h') {
            (3_600_000, 1)
        } else if rest.starts_with('d') {
            (86_400_000, 1)
        } else {
            return Err(bad());
        };
        total = total
            .checked_add(value.checked_mul(unit_ms).ok_or_else(bad)?)
            .ok_or_else(bad)?;
        rest = &rest[used..];
    }
    Ok(total)
}

fn resolve_grace(args: &GcArgs) -> Result<u64> {
    // Test seam, debug builds only: the torture tests waive the grace
    // period. A release binary ignores the variable, so the
    // 1 h floor below cannot be env-overridden in production.
    #[cfg(debug_assertions)]
    if let Ok(test_ms) = std::env::var("TIDEPACK_GC_TEST_GRACE_MS")
        && let Ok(ms) = test_ms.trim().parse::<u64>()
    {
        return Ok(ms);
    }
    let grace_ms = match &args.grace {
        Some(text) => parse_duration_ms(text)?,
        None => DEFAULT_GRACE_MS,
    };
    if grace_ms < MIN_GRACE_MS {
        return Err(Hinted::error(
            format!("--grace of {}ms is under the 1h minimum", grace_ms),
            "the grace period protects against stale views; use at least 1h",
        ));
    }
    Ok(grace_ms)
}

fn retention_policy(opened: &crate::context::Opened) -> RetentionPolicy {
    RetentionPolicy {
        keep_last: opened.config.retention.keep_last,
        keep_hourly: opened.config.retention.keep_hourly,
        keep_daily: opened.config.retention.keep_daily,
    }
}

pub fn gc_command(context: &Context, args: GcArgs) -> Result<()> {
    let grace_ms = resolve_grace(&args)?;
    let workspace = config::discover(&context.start_dir()?)?;
    if let Some(name) = &args.remote
        && !(args.delete_repo.is_some() && name.contains("://"))
    {
        pick_remote(&workspace.config.remotes, Some(name))?;
    }
    let opened = context.open_workspace(workspace, args.dry_run)?;
    let store = opened.engine.store();
    let policy = retention_policy(&opened);
    let out = &context.out;

    if let Some(old_text) = &args.delete_repo {
        return delete_repo(context, &opened, &args, grace_ms, old_text);
    }

    if args.all_remotes {
        let runtime = super::sync::runtime()?;
        let _entered = runtime.enter();
        if !args.dry_run {
            prune_retention(store, &policy, now_ms(), false)?;
        }
        let mut failures = 0usize;
        let mut reports: Vec<Value> = Vec::new();
        for (name, section) in opened.config.remotes.clone() {
            match run_remote_gc(RemoteGcCall {
                opened: &opened,
                runtime: &runtime,
                name: &name,
                section: &section,
                policy: &policy,
                grace_ms,
                dry_run: args.dry_run,
            }) {
                Ok(report) => {
                    out.line(format!(
                        "remote {name}: {} deleted, {} kept, {} freed",
                        output::counted(report.deleted.len() as u64, "pack", "packs"),
                        report.kept.len(),
                        output::bytes(report.bytes_freed)
                    ));
                    reports.push(remote_json(&name, &report));
                }
                Err(error) => {
                    failures += 1;
                    out.warn(format!("remote {name}: {error:#}"));
                }
            }
        }
        out.json(&json!({ "remotes": reports, "failures": failures }));
        if failures > 0 {
            return Err(Hinted::error(
                format!(
                    "{} could not be cleaned",
                    output::counted(failures as u64, "remote", "remotes")
                ),
                "fix the named remotes and run `tidepack gc --all-remotes` again",
            ));
        }
        return Ok(());
    }

    if let Some(name) = &args.remote {
        let runtime = super::sync::runtime()?;
        let _entered = runtime.enter();
        let section = pick_remote(&opened.config.remotes, Some(name))?.1;
        if !args.dry_run {
            prune_retention(store, &policy, now_ms(), false)?;
        }
        let report = run_remote_gc(RemoteGcCall {
            opened: &opened,
            runtime: &runtime,
            name,
            section: &section,
            policy: &policy,
            grace_ms,
            dry_run: args.dry_run,
        })?;
        print_remote_report(out, name, &report);
        out.json(&remote_json(name, &report));
        return Ok(());
    }

    // Local gc.
    let options = GcOptions {
        retention: policy,
        grace_ms,
        dry_run: args.dry_run,
        no_repack: args.no_repack,
        now_ms: now_ms(),
    };
    let report = run_gc(store, &options)?;
    out.line(format!(
        "snapshots forgotten: {}{}",
        report.forgotten,
        if args.dry_run { " (dry run)" } else { "" }
    ));
    if args.dry_run {
        out.line(format!(
            "packs waiting for the grace period: {}",
            report.waiting.len()
        ));
    } else {
        out.line(format!(
            "packs deleted: {} ({} freed)",
            report.packs_deleted,
            output::bytes(report.bytes_freed)
        ));
        out.line(format!("packs repacked: {}", report.packs_repacked));
        let next = report
            .waiting
            .iter()
            .map(|(_, marked)| (*marked as u64).saturating_add(grace_ms))
            .max();
        match next {
            Some(at) => out.line(format!(
                "packs waiting for the grace period: {} (next at {})",
                report.waiting.len(),
                output::utc(at)
            )),
            None => out.line("packs waiting for the grace period: 0"),
        }
    }
    out.line(format!(
        "meta.db: {} -> {}",
        output::bytes(report.meta_db_before),
        output::bytes(report.meta_db_after)
    ));
    out.json(&json!({
        "forgotten": report.forgotten,
        "packs_deleted": report.packs_deleted,
        "packs_repacked": report.packs_repacked,
        "bytes_freed": report.bytes_freed,
        "waiting": report.waiting.iter().map(|(pack, marked)| json!({
            "pack": pack.to_string(),
            "marked_ms": marked,
        })).collect::<Vec<_>>(),
        "dry_run": args.dry_run,
        "meta_db_before": report.meta_db_before,
        "meta_db_after": report.meta_db_after,
    }));
    Ok(())
}

fn remote_json(name: &str, report: &RemoteGcReport) -> Value {
    json!({
        "remote": name,
        "candidates": report.candidates,
        "marked": report.marked.len(),
        "deleted": report.deleted.len(),
        "kept": report.kept.iter().map(|(pack, why)| json!({
            "pack": pack.to_string(),
            "reason": why,
        })).collect::<Vec<_>>(),
        "bytes_freed": report.bytes_freed,
        "repo_deleted": report.repo_deleted,
    })
}

fn print_remote_report(out: &output::Out, name: &str, report: &RemoteGcReport) {
    out.line(format!(
        "remote {name}: {} marked, {} deleted ({} freed), {} kept",
        output::counted(report.marked.len() as u64, "pack", "packs"),
        report.deleted.len(),
        output::bytes(report.bytes_freed),
        report.kept.len()
    ));
    for (pack, why) in &report.kept {
        out.line(format!("  kept {pack}: {why}"));
    }
}

/// One remote's gc, recording `remote_gc_ms:<name>` on success.
struct RemoteGcCall<'a> {
    opened: &'a crate::context::Opened,
    runtime: &'a tokio::runtime::Runtime,
    name: &'a str,
    section: &'a RemoteSection,
    policy: &'a RetentionPolicy,
    grace_ms: u64,
    dry_run: bool,
}

fn run_remote_gc(call: RemoteGcCall<'_>) -> Result<RemoteGcReport> {
    let RemoteGcCall {
        opened,
        runtime,
        name,
        section,
        policy,
        grace_ms,
        dry_run,
    } = call;
    let url = RemoteUrl::parse(&section.url).map_err(|error| {
        Hinted::error(
            format!("remote {name}: {error}"),
            "fix its url in .tidepack.toml, or remove and add it again",
        )
    })?;
    let store = opened.engine.store();
    let remote = connect_remote(
        &url,
        Some(store.crypto().clone()),
        section.remote_bin.clone(),
    )?;
    let key = url.to_string();
    let target = tidepack_transport::SyncTarget {
        remote_name: &key,
        ref_name: &opened.checkout.ref_name,
        machine_id: &opened.engine.machine().id,
        machine_name: &opened.engine.machine().name,
    };
    let report = runtime.block_on(async {
        let result = gc_remote(store, remote.as_ref(), &target, policy, grace_ms, dry_run).await;
        let _ = remote.close().await;
        result
    })?;
    if !dry_run {
        store.set_meta(
            &format!("remote_gc_ms:{name}"),
            now_ms().to_string().as_bytes(),
        )?;
    }
    Ok(report)
}

fn delete_repo(
    context: &Context,
    opened: &crate::context::Opened,
    args: &GcArgs,
    grace_ms: u64,
    old_text: &str,
) -> Result<()> {
    let Some(name) = &args.remote else {
        return Err(Hinted::error(
            "--delete-repo needs --remote <name>",
            "name the remote that holds the old repository",
        ));
    };
    let old_id: RepoId = old_text.parse().map_err(|_| {
        Hinted::error(
            format!("'{old_text}' is not a repository id"),
            "give the 32-hex id `tidepack rekey` printed",
        )
    })?;
    let section = if name.contains("://") {
        RemoteSection {
            url: name.clone(),
            remote_bin: None,
        }
    } else {
        pick_remote(&opened.config.remotes, Some(name))?.1
    };
    let url = RemoteUrl::parse(&section.url).map_err(|error| {
        Hinted::error(
            format!("remote {name}: {error}"),
            "fix its url in .tidepack.toml, or remove and add it again",
        )
    })?;
    let store = opened.engine.store();
    let runtime = super::sync::runtime()?;
    let _entered = runtime.enter();
    let remote = connect_remote(
        &url,
        Some(store.crypto().clone()),
        section.remote_bin.clone(),
    )?;
    let report = runtime.block_on(async {
        let result = delete_remote_repo(store, remote.as_ref(), old_id, grace_ms).await;
        let _ = remote.close().await;
        result
    })?;
    let out = &context.out;
    if report.repo_deleted {
        out.line(format!("deleted repository {old_id} from {name}"));
    } else {
        out.line(format!(
            "repository {old_id} on {name}: {} deleted, {} kept",
            output::counted(report.deleted.len() as u64, "pack", "packs"),
            report.kept.len()
        ));
        for (pack, why) in &report.kept {
            out.line(format!("  kept {pack}: {why}"));
        }
        out.line("rerun the same command after the grace period to finish");
    }
    out.json(&json!({
        "remote": name,
        "url": url.to_string(),
        "repository": old_id.to_string(),
        "deleted": report.deleted.len(),
        "kept": report.kept.iter().map(|(pack, why)| json!({"pack": pack.to_string(), "reason": why})).collect::<Vec<_>>(),
        "bytes_freed": report.bytes_freed,
        "repo_deleted": report.repo_deleted,
    }));
    Ok(())
}

// ---------------------------------------------------------------------
// Rekey

/// A recipient for display: whole when short, otherwise head…tail
/// trimmed on char boundaries (input is config text, never trusted
/// to slice at a fixed byte offset).
fn redact_recipient(text: &str) -> String {
    if text.len() <= 48 {
        return text.to_owned();
    }
    let head_end = text
        .char_indices()
        .map(|(index, _)| index)
        .take_while(|&index| index <= 24)
        .last()
        .unwrap_or(0);
    let tail_start = text
        .char_indices()
        .map(|(index, _)| index)
        .find(|&index| index + 8 >= text.len())
        .unwrap_or(text.len());
    format!("{}…{}", &text[..head_end], &text[tail_start..])
}

pub fn rekey_command(context: &Context, args: RekeyArgs) -> Result<()> {
    let opened = context.open()?;
    let old_store = opened.engine.store().clone();
    let old_id = old_store.repo_id();
    let machine = opened.engine.machine().clone();

    if args.upgrade_ids
        && old_store.crypto().keys.id_key().version() == tidepack_core::IdVersion::KindV2
    {
        context.out.line(format!(
            "repository {old_id} already uses version 2 object IDs"
        ));
        context
            .out
            .json(&json!({ "repository": old_id.to_string(), "upgraded": false }));
        return Ok(());
    }

    // Recipients to keep: the machine's own identity always, plus the
    // config's list unless --keep narrows it.
    let machine_recipient = context.identity()?.to_public().to_string();
    let mut kept: Vec<String> = Vec::new();
    let push_unique = |text: &str, kept: &mut Vec<String>| {
        if !kept.iter().any(|have| have == text) {
            kept.push(text.to_owned());
        }
    };
    if args.keep.is_empty() {
        for recipient in &opened.config.encryption.recipients {
            push_unique(recipient, &mut kept);
        }
        push_unique(&machine_recipient, &mut kept);
    } else {
        for recipient in &args.keep {
            push_unique(recipient, &mut kept);
        }
        push_unique(&machine_recipient, &mut kept);
    }

    // Validate every recipient before printing any of them: config
    // text is untrusted input, and slicing unvalidated strings for
    // display could panic mid-character or echo foreign material.
    let mut recipients: Vec<Box<dyn age::Recipient + Send>> = Vec::new();
    for text in &kept {
        recipients.push(parse_recipient(text)?);
    }

    let out = &context.out;
    out.line("rekeying with these recipients kept:");
    for recipient in &kept {
        out.line(format!("  {}", redact_recipient(recipient)));
    }
    out.line("anyone whose key is not listed loses access to what is written from now on");
    if std::io::stdin().is_terminal() {
        out.line("continue? [y/N]");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Err(Hinted::error("rekey cancelled", "nothing was changed"));
        }
    }
    let new_store = Arc::new(Store::init(
        &context.paths,
        InitParams {
            workspace_name: old_store.config().workspace_name.clone(),
            chunk: old_store.config().chunk.clone(),
            recipients,
        },
    )?);
    let new_id = new_store.repo_id();
    let destinations = rekey_destinations(
        &opened.config.remotes,
        &args.destination,
        new_id,
        &old_store.db().seen_remotes()?,
    )?;
    let runtime = super::sync::runtime()?;
    let _entered = runtime.enter();
    for (old, new) in destinations.values().filter(|_| !args.upgrade_ids) {
        let old = tidepack_transport::S3Remote::from_url(&RemoteUrl::parse(old)?, None)?;
        if runtime
            .block_on(old.repo_id_at_prefix())?
            .is_some_and(|id| id != old_id)
        {
            anyhow::bail!("configured S3 source holds a different repository");
        }
        let dest = tidepack_transport::S3Remote::from_url(&RemoteUrl::parse(new)?, None)?;
        runtime.block_on(dest.require_empty_destination())?;
    }

    if !args.upgrade_ids {
        let policy = retention_policy(&opened);
        prune_retention(&old_store, &policy, now_ms(), false)?;
    }
    let source_lock = tidepack_store::StoreLock::acquire(
        &old_store.dirs().lock_file(),
        tidepack_store::lock::LOCK_TIMEOUT,
    )?;
    let workspace_file = opened.checkout.path.join(crate::config::CONFIG_FILE);
    anyhow::ensure!(
        config::load(&workspace_file)?.repo_id()? == old_id,
        "checkout changed repositories during rewrite"
    );
    let old_refs = old_store.db().list_refs(old_store.crypto())?;
    let rows = old_store.db().snapshot_rows_all()?;
    let order = snapshot_order(&old_store, rows)?;
    let configured_recipients: Vec<_> = kept
        .iter()
        .filter(|r| *r != &machine_recipient)
        .cloned()
        .collect();
    let routing = RekeySettings {
        remotes: &destinations,
        recipients: &configured_recipients,
    };
    let mut copied: HashMap<ObjectId, ObjectId> = HashMap::new();
    let mut tree_memo = HashMap::new();
    for (old_snap_id, parents) in &order {
        let old_snapshot = old_store.get_snapshot(old_snap_id)?;
        let new_root = copy_tree(
            &old_store,
            &new_store,
            old_snapshot.root,
            &mut tree_memo,
            Some(&routing),
        )?;
        let new_sessions = match old_snapshot.sessions {
            Some(sessions) => Some(copy_tree(
                &old_store,
                &new_store,
                sessions,
                &mut tree_memo,
                None,
            )?),
            None => None,
        };
        let new_parents: Vec<ObjectId> = parents
            .iter()
            .filter_map(|parent| copied.get(parent).copied())
            .collect();
        let new_snapshot = Snapshot {
            root: new_root,
            parents: new_parents.clone(),
            created_at_ms: old_snapshot.created_at_ms,
            method: old_snapshot.method,
            machine_id: old_snapshot.machine_id.clone(),
            machine_name: old_snapshot.machine_name.clone(),
            message: old_snapshot.message.clone(),
            workspace_path: old_snapshot.workspace_path.clone(),
            sessions: new_sessions,
            tool_version: tool_version(),
        };
        let bytes = new_snapshot.encode();
        let txn = new_store.begin_write()?;
        let new_snap_id = txn.put(ObjectKind::Snapshot, &bytes)?;
        let outcome = txn.commit(CommitRequest {
            imported: vec![SnapshotRow {
                id: new_snap_id,
                root: new_root,
                first_parent: new_parents.first().copied(),
                log_parent: new_parents.first().copied(),
                created_at_ms: old_snapshot.created_at_ms,
                machine_name: old_snapshot.machine_name.clone(),
                message: old_snapshot.message.clone(),
                method: old_snapshot.method,
            }],
            ..CommitRequest::default()
        })?;
        match outcome {
            tidepack_store::CommitOutcome::Committed { .. } => {}
            tidepack_store::CommitOutcome::RefConflict { .. } => {
                return Err(Hinted::conflict(
                    "the new store changed while rekeying",
                    "nothing was switched over; run `tidepack rekey` again",
                ));
            }
        }
        copied.insert(*old_snap_id, new_snap_id);
    }

    let checkout = old_store
        .db()
        .checkout(opened.checkout.path.as_os_str().as_encoded_bytes())?;
    // Recreate every ref with its owner and fence.
    if !old_refs.is_empty() || checkout.is_some() {
        let mut updates: Vec<RefUpdate> = Vec::new();
        for state in &old_refs {
            let new_head = copied.get(&state.snapshot).ok_or_else(|| {
                anyhow::anyhow!("ref {} points outside the retained snapshots", state.name)
            })?;
            updates.push(RefUpdate {
                name: state.name.clone(),
                expect_version: None,
                new_snapshot: *new_head,
                ownership: Some(state.ownership()),
            });
        }
        let mut meta = Vec::new();
        for state in &old_refs {
            if !state.name.is_side()
                && let Some(side) = old_store.active_side_ref(&state.name)?
            {
                anyhow::ensure!(
                    old_refs.iter().any(|s| s.name == side),
                    "active side ref {side} is missing from the old store"
                );
                meta.push(tidepack_store::MetaChange::ActiveSideRef {
                    of: state.name.clone(),
                    side: Some(side),
                });
            }
        }
        let mut iter = updates.into_iter();
        let first = iter.next();
        let outcome = new_store.begin_write()?.commit(CommitRequest {
            checkout,
            ref_update: first,
            extra_ref_updates: iter.collect(),
            meta,
            ..CommitRequest::default()
        })?;
        if matches!(outcome, tidepack_store::CommitOutcome::RefConflict { .. }) {
            return Err(Hinted::conflict(
                "a ref already exists in the new store",
                "nothing was switched over; remove the new store folder and run `tidepack rekey` again",
            ));
        }
    }

    // Verify using the persisted key wrap and index before switching the checkout.
    let reopened = Store::open(&context.paths, new_id, &[Box::new(context.identity()?)])?;
    let report =
        tidepack_store::verify(&reopened, tidepack_store::VerifyOptions { read_data: true })?;
    anyhow::ensure!(
        report.is_ok(),
        "rewritten repository {new_id} failed verification: {:?}",
        report.problems
    );
    drop(reopened);

    // Verify transfers before publishing the new binding.
    let mut failures = 0usize;
    let mut pushed_remotes: Vec<String> = Vec::new();
    for (name, section) in opened.config.remotes.iter().filter(|_| !args.upgrade_ids) {
        let cleanup_target = if destinations.contains_key(name) {
            tidepack_transport::url::shell_quote(&section.url)
        } else {
            name.clone()
        };
        let deleted_hint = format!("tidepack gc --remote {cleanup_target} --delete-repo {old_id}");
        let new_url = destinations.get(name).map_or(&section.url, |(_, new)| new);
        let url = match RemoteUrl::parse(new_url) {
            Ok(url) => url,
            Err(error) => {
                failures += 1;
                out.warn(format!("remote {name}: {error}"));
                continue;
            }
        };
        let result: Result<()> = (|| {
            let remote = connect_remote(
                &url,
                Some(new_store.crypto().clone()),
                section.remote_bin.clone(),
            )?;
            if old_refs.is_empty() {
                runtime.block_on(tidepack_transport::push::connect(
                    &new_store,
                    remote.as_ref(),
                    true,
                ))?;
            }
            // The secret scan covers the rewritten history too: a
            // credential that never left this machine must not ride
            // the rekey push to every remote unscanned.
            for state in &old_refs {
                let (_scan, scanned_head) = super::sync::scan_before_push(
                    &new_store,
                    &url.to_string(),
                    &state.name,
                    &opened.config.secrets.allow,
                    out,
                )?;
                let target = SyncTarget {
                    remote_name: &url.to_string(),
                    ref_name: &state.name,
                    machine_id: &machine.id,
                    machine_name: &machine.name,
                };
                runtime.block_on(async {
                    let pushed = push(
                        &new_store,
                        remote.clone(),
                        &target,
                        PushOptions {
                            expected_head: scanned_head,
                            ..PushOptions::default()
                        },
                    )
                    .await;
                    pushed.map(|_| ())
                })?;
            }
            runtime.block_on(async {
                let _ = remote.close().await;
                Ok::<(), tidepack_transport::SyncError>(())
            })?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                if destinations.contains_key(name) {
                    out.line("Legacy S3 layout 1 refuses deletion. Retain that prefix or arrange offline cleanup with its bucket administrator after verifying the new backup and stopping old clients.");
                }
                pushed_remotes.push(name.clone());
                out.line(format!(
                    "pushed the new repository to {name}; retire the old repository with: {deleted_hint}"
                ));
            }
            Err(error) => {
                failures += 1;
                out.warn(format!(
                    "remote {name}: could not push the new repository ({error:#}); \
                     the checkout remains on the old repository"
                ));
            }
        }
    }

    if failures > 0 {
        return Err(Hinted::error(
            format!(
                "the new repository {new_id} could not be sent to every remote; this checkout still uses {old_id}"
            ),
            "fix the named destinations before rekeying again",
        ));
    }
    config::set_workspace_binding(
        &workspace_file,
        context.paths.state_dir(),
        new_id,
        &destinations,
        &configured_recipients,
    )?;
    drop(source_lock);
    if args.upgrade_ids {
        out.line(format!(
            "upgraded {old_id} to {new_id} (version 2 object IDs); {} snapshots verified",
            copied.len()
        ));
        out.line("The old repository and backups remain available. Push the new repository to back it up.");
        out.json(&json!({
            "upgraded": true, "old_repository": old_id.to_string(), "new_repository": new_id.to_string(),
            "snapshots_copied": copied.len(), "remotes_pushed": [],
        }));
        return Ok(());
    }

    out.line(format!(
        "rekeyed '{old_id}' -> '{new_id}': {} rewritten, {} kept; \
         the old store stays in place until you delete it after the grace period",
        output::counted(copied.len() as u64, "snapshot", "snapshots"),
        output::counted(kept.len() as u64, "recipient", "recipients")
    ));
    out.json(&json!({
        "old_repository": old_id.to_string(),
        "new_repository": new_id.to_string(),
        "snapshots_copied": copied.len(),
        "recipients_kept": kept.len(),
        "remotes_pushed": pushed_remotes,
        "failures": failures,
    }));

    Ok(())
}

/// Retained rows, in parent-before-child order even when timestamps coincide.
fn snapshot_order(store: &Store, rows: Vec<SnapshotRow>) -> Result<Vec<(ObjectId, Vec<ObjectId>)>> {
    let kept: HashSet<_> = rows.iter().map(|row| row.id).collect();
    let mut nodes = HashMap::new();
    let mut dependents: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    let mut ready = Vec::new();
    for row in rows {
        let snapshot = store.get_snapshot(&row.id)?;
        let mut parents: Vec<_> = row.log_parent.into_iter().collect();
        for parent in snapshot.parents.iter().skip(1) {
            if kept.contains(parent) && !parents.contains(parent) {
                parents.push(*parent);
            }
        }
        if parents.is_empty() {
            ready.push(row.id);
        }
        for parent in &parents {
            dependents.entry(*parent).or_default().push(row.id);
        }
        nodes.insert(row.id, (parents.len(), parents));
    }
    let mut order = Vec::new();
    while let Some(id) = ready.pop() {
        let (_, parents) = nodes
            .remove(&id)
            .ok_or_else(|| anyhow::anyhow!("invalid retained history"))?;
        order.push((id, parents));
        for child in dependents.remove(&id).unwrap_or_default() {
            let (n, _) = nodes
                .get_mut(&child)
                .ok_or_else(|| anyhow::anyhow!("invalid child in retained history"))?;
            *n -= 1;
            if *n == 0 {
                ready.push(child);
            }
        }
    }
    anyhow::ensure!(
        nodes.is_empty(),
        "cycle or missing log parent in retained history"
    );
    Ok(order)
}

/// Old and new URLs by configured name. An older peer can recursively remove
/// the whole old prefix, including any nested successor.
fn rekey_destinations(
    remotes: &BTreeMap<String, RemoteSection>,
    overrides: &[String],
    id: RepoId,
    seen: &[String],
) -> Result<BTreeMap<String, (String, String)>> {
    let mut supplied = BTreeMap::new();
    for arg in overrides {
        let (name, url) = arg
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("--destination needs NAME=s3://bucket/prefix"))?;
        anyhow::ensure!(
            supplied.insert(name, RemoteUrl::parse(url)?).is_none(),
            "duplicate destination for {name}"
        );
    }
    let mut occupied: Vec<_> = seen
        .iter()
        .filter_map(|url| RemoteUrl::parse(url).ok())
        .collect();
    for section in remotes.values() {
        occupied.push(RemoteUrl::parse(&section.url)?);
    }
    let mut destinations = BTreeMap::new();
    for (name, section) in remotes {
        let RemoteUrl::S3 { bucket, prefix } = RemoteUrl::parse(&section.url)? else {
            continue;
        };
        let dest = match supplied.remove(name.as_str()) {
            Some(url) => url,
            None if prefix.is_empty() => anyhow::bail!(
                "S3 remote {name} uses a bucket root; give --destination {name}=s3://another-bucket/prefix"
            ),
            None => RemoteUrl::S3 {
                bucket,
                prefix: format!("{prefix}-{id}"),
            },
        };
        let RemoteUrl::S3 { bucket, prefix } = &dest else {
            anyhow::bail!("destination for {name} must be S3");
        };
        let path = std::path::Path::new(prefix);
        anyhow::ensure!(
            !prefix.starts_with('/')
                && !prefix.contains("//")
                && path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "destination must have a canonical S3 prefix"
        );
        for old in &occupied {
            if let RemoteUrl::S3 {
                bucket: old_bucket,
                prefix: old_prefix,
            } = old
                && old_bucket == bucket
            {
                let old_path = std::path::Path::new(old_prefix.trim_matches('/'));
                anyhow::ensure!(
                    !old_path.starts_with(path) && !path.starts_with(old_path),
                    "destination for {name} overlaps another repository location"
                );
            }
        }
        destinations.insert(name.clone(), (section.url.clone(), dest.to_string()));
        occupied.push(dest);
    }
    anyhow::ensure!(
        supplied.is_empty(),
        "--destination must name a configured S3 remote"
    );
    Ok(destinations)
}

struct ChunkStream<'a> {
    store: &'a Store,
    chunks: std::slice::Iter<'a, ObjectId>,
    buffer: Cursor<Vec<u8>>,
    raw: &'a std::cell::Cell<bool>,
}
impl Read for ChunkStream<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.buffer.read(out)?;
            if n > 0 {
                return Ok(n);
            }
            let Some(id) = self.chunks.next() else {
                return Ok(0);
            };
            let (kind, encoding, bytes) = self
                .store
                .get_with_encoding(id)
                .map_err(std::io::Error::other)?;
            if kind != ObjectKind::Chunk {
                return Err(std::io::Error::other("expected a file chunk"));
            }
            if encoding == tidepack_chunk::Compression::None {
                self.raw.set(true);
            }
            self.buffer = Cursor::new(bytes);
        }
    }
}

struct RekeySettings<'a> {
    remotes: &'a BTreeMap<String, (String, String)>,
    recipients: &'a [String],
}

/// Copy a tree from the old store to the new one, re-chunking file
/// contents under the new keys. Returns the new tree id.
fn copy_tree(
    old_store: &Store,
    new_store: &Store,
    old_tree_id: ObjectId,
    memo: &mut HashMap<(ObjectId, bool), ObjectId>,
    routing: Option<&RekeySettings>,
) -> Result<ObjectId> {
    if let Some(new_id) = memo.get(&(old_tree_id, routing.is_some())) {
        return Ok(*new_id);
    }
    let tree = old_store.get_tree(&old_tree_id)?;
    let mut builder = TreeBuilder::new();
    for entry in tree.entries() {
        match entry {
            Entry::File {
                name,
                perm,
                mtime_sec,
                mtime_nsec,
                chunks,
                size,
            } => {
                let raw = std::cell::Cell::new(false);
                let mut stream = ChunkStream {
                    store: old_store,
                    chunks: chunks.iter(),
                    buffer: Cursor::default(),
                    raw: &raw,
                };
                let mut settings;
                let (source, size): (&mut dyn Read, u64) = if let Some(routing) =
                    routing.filter(|_| name == tidepack_engine::binding::WORKSPACE_FILE.as_bytes())
                {
                    let mut bytes = Vec::new();
                    stream.read_to_end(&mut bytes)?;
                    let new = tidepack_engine::binding::rebind_for_rekey(
                        &bytes,
                        new_store.repo_id(),
                        routing.remotes,
                        Some(routing.recipients),
                    )?
                    .unwrap_or(bytes);
                    let len = new.len() as u64;
                    settings = Cursor::new(new);
                    (&mut settings, len)
                } else {
                    (&mut stream, *size)
                };
                let mut new_chunks: Vec<ObjectId> = Vec::new();
                let crypto = new_store.crypto();
                let txn = new_store.begin_write()?;
                let iter = chunk_reader(
                    source,
                    size,
                    &new_store.config().chunk,
                    crypto.keys.chunk_keys(),
                    crypto.keys.id_key(),
                );
                for chunk in iter {
                    let chunk = chunk?;
                    if raw.get() {
                        new_store.put_raw_chunk(&txn, chunk.id, &chunk.data)?;
                    } else if !new_store.has(&chunk.id)? {
                        txn.put_with_id(chunk.id, ObjectKind::Chunk, &chunk.data)?;
                    }
                    new_chunks.push(chunk.id);
                }
                txn.commit(CommitRequest::default())?;
                builder.add(Entry::File {
                    name: name.clone(),
                    perm: *perm,
                    mtime_sec: *mtime_sec,
                    mtime_nsec: *mtime_nsec,
                    size,
                    chunks: new_chunks,
                })?;
            }
            Entry::Symlink { name, target } => {
                builder.add(Entry::Symlink {
                    name: name.clone(),
                    target: target.clone(),
                })?;
            }
            Entry::Dir { name, perm, tree } => {
                let new_child = copy_tree(old_store, new_store, *tree, memo, None)?;
                builder.add(Entry::Dir {
                    name: name.clone(),
                    perm: *perm,
                    tree: new_child,
                })?;
            }
        }
    }
    let bytes = builder.build()?.encode();
    let txn = new_store.begin_write()?;
    let id = txn.put(ObjectKind::Tree, &bytes)?;
    txn.commit(CommitRequest::default())?;
    memo.insert((old_tree_id, routing.is_some()), id);
    Ok(id)
}

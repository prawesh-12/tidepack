//! `tidepack ready [REMOTE]`: what is saved, what has reached the named
//! remote, and what remains unknown. Local-only checks open the store
//! read-only and connect nowhere; a named remote is read with
//! authentication checks only.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use serde_json::json;
use tidepack_agents::{AgentKind, adapters};
use tidepack_core::{ObjectId, RefName};
use tidepack_restore::{DiffOptions, GitLayout, diff_with_folder, live_layout};
use tidepack_store::{RefState, RepoId, Store, store::now_ms};
use tidepack_transport::proto::ErrorCode;
use tidepack_transport::{Remote, SyncError, is_ancestor, read_remote_ref};

use crate::cli::ReadyArgs;
use crate::config;
use crate::context::{Context, Opened};
use crate::exit::Hinted;
use crate::output;

use super::handoff::session_files_newer_than;
use super::sync;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteState {
    Absent,
    Matches,
    Behind,
    Ahead,
    Diverged,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    SelfOwned,
    Other,
    Unowned,
    Unknown,
}

impl RemoteFacts {
    /// "owned by laptop" when the ref names its owner, else the
    /// owner's generic phrase.
    fn owner_phrase(&self) -> String {
        match (&self.owner, &self.owner_name) {
            (Owner::Other, Some(name)) => format!("owned by {name}"),
            (owner, _) => owner.phrase().to_owned(),
        }
    }
}

impl Owner {
    fn as_str(self) -> &'static str {
        match self {
            Self::SelfOwned => "self",
            Self::Other => "other",
            Self::Unowned => "unowned",
            Self::Unknown => "unknown",
        }
    }

    fn phrase(self) -> &'static str {
        match self {
            Self::SelfOwned => "owned by this machine",
            Self::Other => "owned by another machine",
            Self::Unowned => "unowned",
            Self::Unknown => "owner unknown",
        }
    }
}

struct RemoteFacts {
    name: String,
    state: RemoteState,
    snapshot: Option<ObjectId>,
    version: Option<u64>,
    fence: Option<u64>,
    owner: Owner,
    /// The owning machine's name as the ref records it, when another
    /// machine owns it.
    owner_name: Option<String>,
    reason: Option<&'static str>,
    detail: Option<String>,
    record_changed: bool,
}

struct LocalFacts {
    head: Option<ObjectId>,
    created_at_ms: Option<u64>,
    changed_files: Option<usize>,
    session_newer: Option<usize>,
    settling: bool,
    partial_tail: bool,
    git: GitLayout,
}

pub fn run(context: &Context, args: ReadyArgs) -> Result<()> {
    let workspace = config::discover(&context.start_dir()?)?;
    let workspace_name = workspace.name();
    let wanted_ref = match &args.ref_name {
        Some(text) => Some(RefName::parse(text).map_err(|error| {
            Hinted::error(
                format!("'{text}' is not a ref name: {error}"),
                "use lower-case letters, digits, '.', '_', '-' and '/'",
            )
        })?),
        None => None,
    };
    let observed_at_ms = now_ms();
    let remote_names: Vec<String> = workspace.config.remotes.keys().cloned().collect();

    if args.list_sessions {
        let opened = context.open_workspace(workspace, true)?;
        return list_sessions(context, &opened, args.cursor.as_deref());
    }

    if let Some(remote_name) = &args.remote {
        let remote_name = remote_name.clone();
        // Read-only inspection: no identity or machine creation, no
        // catch-up, no migration. The anti-rollback observation is
        // recorded through the narrow checked writer instead.
        let opened = context.open_workspace(workspace.clone(), true)?;
        let ref_name = wanted_ref.unwrap_or_else(|| opened.checkout.ref_name.clone());
        let runtime = sync::runtime()?;
        let _entered = runtime.enter();
        let (url, remote) = sync::remote_for(
            context,
            &workspace,
            &remote_name,
            opened.engine.store().crypto().clone(),
        )?;
        let head = read_head(&opened, &ref_name)?;
        let first = facts_at(context, &opened, head)?;
        let key = url.to_string();
        let raw = runtime.block_on(async {
            let observed =
                read_remote_observation(opened.engine.store(), &remote, &key, &ref_name).await;
            let _ = remote.close().await;
            observed
        })?;
        let (local, stale) = refresh_local(context, &opened, &ref_name, first)?;
        let remote = classify_remote(raw, &opened, &local, remote_name)?;
        let readiness = Readiness {
            workspace_name,
            repo_id: opened.engine.store().repo_id(),
            ref_name,
            local,
            remote: Some(remote),
            configured_remotes: remote_names,
            stale,
            observed_at_ms,
        };
        return readiness.render(context);
    }

    let opened = context.open_workspace(workspace, true)?;
    let ref_name = wanted_ref.unwrap_or_else(|| opened.checkout.ref_name.clone());
    let (local, stale) = gather_local(context, &opened, &ref_name)?;
    let readiness = Readiness {
        workspace_name,
        repo_id: opened.engine.store().repo_id(),
        ref_name,
        local,
        remote: None,
        configured_remotes: remote_names,
        stale,
        observed_at_ms,
    };
    readiness.render(context)
}

struct Readiness {
    workspace_name: String,
    repo_id: RepoId,
    ref_name: RefName,
    local: LocalFacts,
    remote: Option<RemoteFacts>,
    configured_remotes: Vec<String>,
    stale: bool,
    observed_at_ms: u64,
}

struct ListRow {
    agent: AgentKind,
    id: String,
    last_write_ms: Option<u64>,
    state: &'static str,
}

fn parse_cursor(text: Option<&str>) -> Result<Option<(usize, AgentKind, String)>> {
    let Some(text) = text else {
        return Ok(None);
    };
    let usage = || {
        Hinted::usage(
            "invalid --cursor value",
            "run `tidepack ready --list-sessions` without --cursor",
        )
    };
    let mut parts = text.splitn(3, ':');
    let offset: usize = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(usage)?;
    let agent = parts.next().and_then(AgentKind::parse).ok_or_else(usage)?;
    let id = parts.next().filter(|id| !id.is_empty()).ok_or_else(usage)?;
    if parts.next().is_some() {
        return Err(usage());
    }
    Ok(Some((offset, agent, id.to_string())))
}

/// Local candidate listing for explicit selection: exact ids, last
/// write, and usability per session — no titles, paths, or excerpts.
fn list_sessions(context: &Context, opened: &Opened, cursor: Option<&str>) -> Result<()> {
    let mut rows: Vec<ListRow> = Vec::new();
    let since = std::time::SystemTime::now() - Duration::from_secs(10);
    for adapter in adapters(&context.paths) {
        let enabled = match adapter.agent() {
            AgentKind::Claude => opened.config.agents.claude,
            AgentKind::Codex => opened.config.agents.codex,
        };
        if !enabled {
            continue;
        }
        for group in adapter.discover(&opened.checkout.path)? {
            for id in &group.session_ids {
                let mut last_write_ms: Option<u64> = None;
                let mut settling = false;
                let mut attributed = false;
                for rel in &group.files {
                    if !adapter.owns_file(id, rel) {
                        continue;
                    }
                    attributed = true;
                    let path = group.root.join(std::ffi::OsStr::from_bytes(rel));
                    let Ok(meta) = fs::metadata(&path) else {
                        continue;
                    };
                    if let Ok(modified) = meta.modified() {
                        if modified > since {
                            settling = true;
                        }
                        if let Ok(elapsed) = modified.duration_since(UNIX_EPOCH) {
                            let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                            last_write_ms = Some(last_write_ms.map_or(ms, |old| old.max(ms)));
                        }
                    }
                }
                let state = if !attributed || !adapter.session_format_known(id, &group) {
                    "unknown_format"
                } else if settling {
                    "settling"
                } else {
                    "usable"
                };
                rows.push(ListRow {
                    agent: adapter.agent(),
                    id: id.clone(),
                    last_write_ms,
                    state,
                });
            }
        }
    }
    rows.sort_by(|a, b| (a.agent.as_str(), a.id.as_str()).cmp(&(b.agent.as_str(), b.id.as_str())));

    let offset = match parse_cursor(cursor)? {
        Some((offset, agent, id)) => {
            let valid = offset >= 1
                && rows
                    .get(offset - 1)
                    .is_some_and(|row| row.agent == agent && row.id == id);
            if !valid {
                return Err(Hinted::error(
                    "the session list changed since that cursor",
                    "run `tidepack ready --list-sessions` without --cursor",
                ));
            }
            offset
        }
        None => 0,
    };
    let page: Vec<&ListRow> = rows.iter().skip(offset).take(20).collect();
    let next_cursor = if offset + page.len() < rows.len() {
        page.last()
            .map(|row| format!("{}:{}:{}", offset + page.len(), row.agent.as_str(), row.id))
    } else {
        None
    };

    let out = &context.out;
    for row in &page {
        let when = match row.last_write_ms {
            Some(ms) => format!("{} UTC", &output::utc(ms)[11..16]),
            None => "unknown".to_string(),
        };
        out.line(format!(
            "{}  {}  last write {when}  {}",
            row.agent.as_str(),
            row.id,
            row.state
        ));
    }
    if let Some(next) = &next_cursor {
        out.line(format!(
            "{} more: tidepack ready --list-sessions --cursor {next}",
            rows.len() - offset - page.len()
        ));
    }
    out.json(&json!({
        "schema_version": 1,
        "sessions": page
            .iter()
            .map(|row| json!({
                "agent": row.agent.as_str(),
                "id": row.id,
                "last_write_ms": row.last_write_ms,
                "state": row.state,
            }))
            .collect::<Vec<_>>(),
        "next_cursor": next_cursor,
    }));
    Ok(())
}

fn read_head(opened: &Opened, ref_name: &RefName) -> Result<Option<ObjectId>> {
    let store = opened.engine.store();
    Ok(store
        .db()
        .read_ref(ref_name, store.crypto())?
        .map(|state| state.snapshot))
}

/// Local facts for one head, plus a freshness re-read: if the head moved
/// during the first gather, refresh once; if it moved again, report the
/// second head with change counts unknown.
fn gather_local(
    context: &Context,
    opened: &Opened,
    ref_name: &RefName,
) -> Result<(LocalFacts, bool)> {
    let head = read_head(opened, ref_name)?;
    let facts = facts_at(context, opened, head)?;
    refresh_local(context, opened, ref_name, facts)
}

/// Re-read the head after other observations: refresh the facts once if
/// it moved, and report counts unknown if it moved again.
fn refresh_local(
    context: &Context,
    opened: &Opened,
    ref_name: &RefName,
    mut facts: LocalFacts,
) -> Result<(LocalFacts, bool)> {
    if read_head(opened, ref_name)? == facts.head {
        return Ok((facts, false));
    }
    let head = read_head(opened, ref_name)?;
    facts = facts_at(context, opened, head)?;
    if read_head(opened, ref_name)? == facts.head {
        return Ok((facts, false));
    }
    facts.changed_files = None;
    facts.session_newer = None;
    Ok((facts, true))
}

enum RawRemote {
    Absent,
    Present(RefState, bool),
    Failed {
        reason: &'static str,
        detail: String,
    },
}

fn is_integrity(error: &SyncError) -> bool {
    matches!(
        error,
        SyncError::RemoteTampered { .. }
            | SyncError::RemoteRolledBack { .. }
            | SyncError::CorruptRemote { .. }
            | SyncError::RemoteIncomplete { .. }
    )
}

fn transport_reason(error: &SyncError) -> &'static str {
    match error {
        SyncError::SshFailed { detail, .. } => {
            let lowered = detail.to_lowercase();
            if lowered.contains("permission denied")
                || lowered.contains("authentication failed")
                || lowered.contains("host key verification")
            {
                "auth_failed"
            } else {
                "unreachable"
            }
        }
        SyncError::ProtocolMismatch { .. } => "protocol_mismatch",
        SyncError::Remote {
            code: ErrorCode::Busy,
            ..
        } => "busy",
        SyncError::Remote {
            code: ErrorCode::ProtocolMismatch | ErrorCode::Protocol,
            ..
        } => "protocol_mismatch",
        SyncError::Remote {
            code: ErrorCode::RepoMismatch,
            ..
        } => "repo_mismatch",
        _ => "unreachable",
    }
}

fn short_detail(error: &SyncError) -> String {
    let text = match error {
        SyncError::SshFailed { detail, .. } => detail.clone(),
        other => other.to_string(),
    };
    let first = text.lines().next().unwrap_or_default().trim();
    first.chars().take(100).collect()
}

/// Authenticated read of one remote ref. Integrity failures propagate;
/// transport failures become an `unknown` observation. A present ref is
/// recorded for rollback detection before returning.
async fn read_remote_observation(
    store: &Store,
    remote: &Arc<dyn Remote>,
    key: &str,
    ref_name: &RefName,
) -> Result<RawRemote> {
    match tidepack_transport::push::connect(store, remote.as_ref(), false).await {
        Ok(()) => {}
        Err(SyncError::NoRemoteRepo) => {
            tidepack_transport::check_remote_absent(store, key, ref_name)?;
            return Ok(RawRemote::Absent);
        }
        Err(error) if is_integrity(&error) => return Err(error.into()),
        Err(error) => {
            return Ok(RawRemote::Failed {
                reason: transport_reason(&error),
                detail: short_detail(&error),
            });
        }
    }
    match read_remote_ref(store, remote.as_ref(), key, ref_name).await {
        Ok(None) => Ok(RawRemote::Absent),
        Ok(Some(state)) => {
            // Record the authenticated observation for rollback
            // detection only: `remote_refs` (the secret-scan baseline
            // and held fences) is sync knowledge, not inspection output.
            let canonical = tidepack_transport::canonical_remote(key);
            let record_changed = store.record_observation_checked(&canonical, &state)?;
            Ok(RawRemote::Present(state, record_changed))
        }
        Err(error) if is_integrity(&error) => Err(error.into()),
        Err(error @ SyncError::Store(_)) => Err(error.into()),
        Err(error) => Ok(RawRemote::Failed {
            reason: transport_reason(&error),
            detail: short_detail(&error),
        }),
    }
}

fn classify_remote(
    raw: RawRemote,
    opened: &Opened,
    local: &LocalFacts,
    name: String,
) -> Result<RemoteFacts> {
    let base = |state: RemoteState,
                snapshot: Option<ObjectId>,
                version: Option<u64>,
                fence: Option<u64>,
                owner: Owner,
                reason: Option<&'static str>,
                detail: Option<String>,
                record_changed: bool| RemoteFacts {
        name: name.clone(),
        state,
        snapshot,
        version,
        fence,
        owner,
        owner_name: None,
        reason,
        detail,
        record_changed,
    };
    match raw {
        RawRemote::Absent => Ok(base(
            RemoteState::Absent,
            None,
            None,
            None,
            Owner::Unknown,
            None,
            None,
            false,
        )),
        RawRemote::Failed { reason, detail } => Ok(base(
            RemoteState::Unknown,
            None,
            None,
            None,
            Owner::Unknown,
            Some(reason),
            Some(detail),
            false,
        )),
        RawRemote::Present(state, record_changed) => {
            let machine_id = opened.engine.machine().id.clone();
            let owner = match state.owner.as_deref() {
                None => Owner::Unowned,
                Some(id) if id == machine_id => Owner::SelfOwned,
                Some(_) => Owner::Other,
            };
            let fields = (Some(state.snapshot), Some(state.version), Some(state.fence));
            let classified = match local.head {
                None => (RemoteState::Ahead, None, None),
                Some(local_head) if local_head == state.snapshot => {
                    (RemoteState::Matches, None, None)
                }
                Some(local_head) => {
                    let store = opened.engine.store();
                    if store.db().snapshot_row(&state.snapshot)?.is_none() {
                        (RemoteState::Unknown, Some("remote_head_not_local"), None)
                    } else if is_ancestor(store, state.snapshot, local_head)? {
                        (RemoteState::Behind, None, None)
                    } else if is_ancestor(store, local_head, state.snapshot)? {
                        (RemoteState::Ahead, None, None)
                    } else {
                        (RemoteState::Diverged, None, None)
                    }
                }
            };
            let (remote_state, reason, detail) = classified;
            let mut facts = base(
                remote_state,
                fields.0,
                fields.1,
                fields.2,
                owner,
                reason,
                detail,
                record_changed,
            );
            if owner == Owner::Other {
                facts.owner_name.clone_from(&state.owner_name);
            }
            Ok(facts)
        }
    }
}

/// Whether any enabled agent's candidate file changed within ten
/// seconds, and whether any does not end with a newline.
pub(crate) fn session_observations(context: &Context, opened: &Opened) -> (bool, bool) {
    let mut settling = false;
    let mut partial_tail = false;
    let since = std::time::SystemTime::now() - Duration::from_secs(10);
    for adapter in adapters(&context.paths) {
        let enabled = match adapter.agent() {
            AgentKind::Claude => opened.config.agents.claude,
            AgentKind::Codex => opened.config.agents.codex,
        };
        if !enabled {
            continue;
        }
        let Ok(groups) = adapter.discover(&opened.checkout.path) else {
            continue;
        };
        for group in &groups {
            for rel in &group.files {
                let path = group.root.join(std::ffi::OsStr::from_bytes(rel));
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if meta.modified().is_ok_and(|modified| modified > since) {
                    settling = true;
                }
                if meta.len() > 0
                    && let Ok(mut file) = fs::File::open(&path)
                    && file.seek(SeekFrom::End(-1)).is_ok()
                {
                    let mut last = [0u8; 1];
                    if file.read_exact(&mut last).is_ok() && last[0] != b'\n' {
                        partial_tail = true;
                    }
                }
            }
        }
    }
    (settling, partial_tail)
}

fn facts_at(context: &Context, opened: &Opened, head: Option<ObjectId>) -> Result<LocalFacts> {
    let git = live_layout(&opened.checkout.path).unwrap_or(GitLayout::Unsupported);
    let (settling, partial_tail) = session_observations(context, opened);
    let Some(head) = head else {
        return Ok(LocalFacts {
            head: None,
            created_at_ms: None,
            changed_files: None,
            session_newer: None,
            settling,
            partial_tail,
            git,
        });
    };
    let store = opened.engine.store();
    let created_at_ms = store.db().snapshot_row(&head)?.map(|row| row.created_at_ms);
    let root = store.get_snapshot(&head)?.root;
    let changed_files = diff_with_folder(
        &opened.engine,
        root,
        &opened.checkout,
        DiffOptions::default(),
    )?
    .len();
    let session_newer = if opened.config.agents.claude || opened.config.agents.codex {
        created_at_ms.map(|created| {
            session_files_newer_than(context, opened, UNIX_EPOCH + Duration::from_millis(created))
        })
    } else {
        None
    };
    Ok(LocalFacts {
        head: Some(head),
        created_at_ms,
        changed_files: Some(changed_files),
        session_newer,
        settling,
        partial_tail,
        git,
    })
}

fn git_str(layout: GitLayout) -> &'static str {
    match layout {
        GitLayout::NoGit => "none",
        GitLayout::Standalone => "standalone",
        GitLayout::GitFile => "git_file",
        GitLayout::SharedCommonDir => "shared_common_dir",
        GitLayout::Unsupported => "git_unsupported",
    }
}

impl Readiness {
    fn blockers(&self) -> Vec<&'static str> {
        let mut blockers = Vec::new();
        if !self.local.git.is_portable() {
            blockers.push("not_portable");
        }
        if self.local.head.is_none() {
            blockers.push("no_snapshot");
        }
        if self.local.changed_files.is_some_and(|count| count > 0) {
            blockers.push("local_changes");
        }
        if self.local.session_newer.is_some_and(|count| count > 0) {
            blockers.push("session_newer");
        }
        if self.local.partial_tail {
            blockers.push("session_partial_tail");
        }
        if self.local.settling && self.local.head.is_some() {
            blockers.push("session_settling");
        }
        if self.local.head.is_some()
            && matches!(
                self.remote.as_ref().map(|remote| remote.state),
                Some(RemoteState::Absent | RemoteState::Behind)
            )
        {
            blockers.push("remote_behind");
        }
        if self.owned_elsewhere() {
            blockers.push("owned_elsewhere");
        }
        match self.remote.as_ref().map(|remote| remote.state) {
            Some(RemoteState::Ahead) => blockers.push("remote_ahead"),
            Some(RemoteState::Diverged) => blockers.push("remote_diverged"),
            Some(RemoteState::Unknown) => blockers.push("remote_unknown"),
            _ => {}
        }
        blockers
    }

    fn dirty(&self) -> bool {
        // A settling file may still gain its last line: until it
        // settles, "saved" is not proven, however equal the refs are.
        self.local.changed_files.is_some_and(|count| count > 0)
            || self.local.session_newer.is_some_and(|count| count > 0)
            || self.local.partial_tail
            || self.local.settling
    }

    fn state(&self) -> &'static str {
        if self.stale {
            return "unknown";
        }
        if self.local.head.is_none() {
            return "local_only";
        }
        if self.dirty() {
            return "changes_pending";
        }
        match self.remote.as_ref().map(|remote| remote.state) {
            None => "local_only",
            Some(RemoteState::Absent | RemoteState::Behind) => "changes_pending",
            Some(RemoteState::Diverged) => "diverged",
            Some(RemoteState::Matches) => {
                if self.local.git.is_portable() {
                    "remote_matches"
                } else {
                    "unknown"
                }
            }
            Some(RemoteState::Ahead | RemoteState::Unknown) => "unknown",
        }
    }

    /// Another machine owns the ref on the remote: it resumed or took
    /// the work, so a handoff from here is refused.
    fn owned_elsewhere(&self) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|remote| remote.owner == Owner::Other)
    }

    /// The `next` line when another machine owns the work.
    fn owned_elsewhere_line(&self) -> String {
        let name = self
            .remote
            .as_ref()
            .map_or("", |remote| remote.name.as_str());
        let owner = self
            .remote
            .as_ref()
            .and_then(|remote| remote.owner_name.as_deref())
            .unwrap_or("another machine");
        format!(
            "{owner} owns this work now, so a handoff from here is refused; hand it back \
             from there (`tidepack handoff {name}`), then `tidepack resume` here. If that machine \
             is gone for good: `tidepack take {name} --force`"
        )
    }

    /// Another machine handed this ref off with a snapshot this one
    /// lacks, and nobody has claimed it since.
    fn waiting(&self) -> bool {
        self.remote.as_ref().is_some_and(|remote| {
            remote.owner == Owner::Unowned
                && remote.fence.is_some_and(|fence| fence > 0)
                && (remote.state == RemoteState::Ahead
                    || remote.reason == Some("remote_head_not_local"))
        })
    }

    /// The arguments that pick waiting work up, after the binary name.
    fn resume_argv(&self) -> Option<Vec<String>> {
        (self.next_action() == "resume").then(|| {
            vec![
                "resume".to_owned(),
                self.repo_id.to_string(),
                "--ref".to_owned(),
                self.ref_name.to_string(),
            ]
        })
    }

    fn next_action(&self) -> &'static str {
        if !self.local.git.is_portable() {
            return "fix_git_layout";
        }
        if self.stale {
            return "none";
        }
        if self.local.head.is_none() {
            return if self
                .remote
                .as_ref()
                .is_some_and(|remote| remote.snapshot.is_some())
            {
                "inspect_remote"
            } else {
                "snapshot"
            };
        }
        if self.dirty() {
            return "review_local_changes";
        }
        if self.waiting() {
            return "resume";
        }
        match self.remote.as_ref().map(|remote| remote.state) {
            None => "name_a_remote",
            Some(RemoteState::Absent | RemoteState::Behind) if self.owned_elsewhere() => {
                "inspect_remote"
            }
            Some(RemoteState::Absent | RemoteState::Behind) => "handoff",
            Some(RemoteState::Matches) => "none",
            Some(RemoteState::Ahead | RemoteState::Diverged | RemoteState::Unknown) => {
                "inspect_remote"
            }
        }
    }

    fn render(&self, context: &Context) -> Result<()> {
        let out = &context.out;
        out.line(format!(
            "workspace  {}  (ref {}, git: {})",
            self.workspace_name,
            self.ref_name.as_str(),
            git_str(self.local.git)
        ));
        match (self.stale, self.local.head) {
            (_, None) => out.line("saved      no snapshot yet"),
            (true, Some(head)) => out.line(format!(
                "saved      snapshot {}, changed while checking",
                output::short(&head)
            )),
            (false, Some(head)) => match self.local.changed_files {
                Some(0) => out.line(format!(
                    "saved      snapshot {}, no changes since",
                    output::short(&head)
                )),
                Some(count) => out.line(format!(
                    "saved      snapshot {}, {} file{} changed since",
                    output::short(&head),
                    count,
                    if count == 1 { "" } else { "s" }
                )),
                None => out.line(format!("saved      snapshot {}", output::short(&head))),
            },
        }
        if let Some(count) = self.local.session_newer {
            if count == 0 {
                out.line("sessions   no session files newer than that snapshot");
            } else {
                out.line(format!(
                    "sessions   {} session file{} newer than that snapshot",
                    count,
                    if count == 1 { "" } else { "s" }
                ));
            }
        }
        match &self.remote {
            None => {
                if let Some(name) = self.configured_remotes.first() {
                    out.line(format!(
                        "remote     not checked (name one: tidepack ready {name})"
                    ));
                } else {
                    out.line("remote     not checked (no remote configured)");
                }
            }
            Some(remote) => out.line(remote_line(remote, self.observed_at_ms)),
        }
        out.line(format!("next       {}", self.next_line()));
        out.json(&self.json());
        Ok(())
    }

    fn next_line(&self) -> String {
        match self.next_action() {
            "fix_git_layout" => {
                "fix the Git layout first; handoff and fork refuse this checkout as it is"
                    .to_string()
            }
            "snapshot" => "take a snapshot first with `tidepack snap`".to_string(),
            "review_local_changes" => self.review_line(),
            "inspect_remote" if self.owned_elsewhere() => self.owned_elsewhere_line(),
            "inspect_remote" => match self.remote.as_ref().map(|remote| remote.state) {
                Some(RemoteState::Diverged) => {
                    "inspect both lines before handing off (`tidepack pull` keeps yours on a side ref)"
                        .to_string()
                }
                Some(RemoteState::Ahead) => {
                    "inspect the incoming work first (`tidepack pull` keeps yours on a side ref)"
                        .to_string()
                }
                _ => "check the remote again when it is reachable; nothing was changed".to_string(),
            },
            "resume" => format!(
                "another machine handed this work off; pick it up with `tidepack {}`",
                self.resume_argv().unwrap_or_default().join(" ")
            ),
            "name_a_remote" => "name a remote to check it, or hand off when ready".to_string(),
            "handoff" => match self.remote.as_ref().map(|remote| remote.state) {
                Some(RemoteState::Absent) => "hand off or push to send the first copy".to_string(),
                _ => "push or hand off to send the newer snapshot".to_string(),
            },
            _ if self.stale => {
                "run `tidepack ready` again; the snapshot changed while it was being checked"
                    .to_string()
            }
            _ if self.owned_elsewhere() => self.owned_elsewhere_line(),
            _ => "nothing to do; the remote has this snapshot".to_string(),
        }
    }

    fn review_line(&self) -> String {
        if self.owned_elsewhere() {
            return self.owned_elsewhere_line();
        }
        let changed = self.local.changed_files.unwrap_or(0);
        let session = self.local.session_newer.unwrap_or(0);
        if changed == 0 && session == 0 && (self.local.partial_tail || self.local.settling) {
            return match self.remote.as_ref().map(|remote| remote.state) {
                Some(RemoteState::Matches) => {
                    "finish the turn so the session file ends cleanly, then snapshot again; the remote has the snapshot, not the incomplete last line".to_string()
                }
                _ => "finish the turn so the session file ends cleanly, then snapshot again".to_string(),
            };
        }
        let what = if changed > 0 {
            format!(
                "the {changed} local change{}",
                if changed == 1 { "" } else { "s" }
            )
        } else {
            "the conversation's newest lines".to_string()
        };
        match self.remote.as_ref().map(|remote| remote.state) {
            Some(RemoteState::Matches) => {
                format!("review {what}; the remote has the snapshot, not these edits")
            }
            None => "take a snapshot or hand off; nothing has left this machine yet".to_string(),
            Some(RemoteState::Absent | RemoteState::Behind) => {
                let name = self
                    .remote
                    .as_ref()
                    .map_or("", |remote| remote.name.as_str());
                format!("`tidepack handoff {name}` saves {what} and sends everything")
            }
            Some(_) if self.waiting() => format!(
                "review {what}; newer work is waiting there, and `tidepack resume` saves yours on a side ref before taking it"
            ),
            Some(RemoteState::Unknown) => {
                format!("review {what}; the remote could not be checked")
            }
            Some(RemoteState::Ahead | RemoteState::Diverged) => {
                "inspect the remote line first; local changes are listed above".to_string()
            }
        }
    }

    fn json(&self) -> serde_json::Value {
        let remote = self.remote.as_ref().map(|remote| {
            json!({
                "name": remote.name,
                "state": remote_state_str(remote.state),
                "snapshot": remote.snapshot.map(|id| id.to_string()),
                "version": remote.version,
                "fence": remote.fence,
                "owner": remote.owner.as_str(),
                "reason": remote.reason,
            })
        });
        json!({
            "schema_version": 1,
            "state": self.state(),
            "ref": self.ref_name.as_str(),
            "workspace": {
                "git": git_str(self.local.git),
                "changed_files": self.local.changed_files,
            },
            "local": {
                "snapshot": self.local.head.map(|id| id.to_string()),
                "created_at_ms": self.local.created_at_ms,
            },
            "session": {
                "files_newer_than_snapshot": self.local.session_newer,
                "settling": self.local.settling,
                "partial_tail": self.local.partial_tail,
            },
            "remote": remote,
            "observed_at_ms": self.observed_at_ms,
            "blockers": self
                .blockers()
                .iter()
                .map(|reason| json!({ "reason": reason }))
                .collect::<Vec<_>>(),
            "next_action": self.next_action(),
            "resume_argv": self.resume_argv(),
        })
    }
}

fn remote_state_str(state: RemoteState) -> &'static str {
    match state {
        RemoteState::Absent => "absent",
        RemoteState::Matches => "matches",
        RemoteState::Behind => "behind",
        RemoteState::Ahead => "ahead",
        RemoteState::Diverged => "diverged",
        RemoteState::Unknown => "unknown",
    }
}

fn remote_line(remote: &RemoteFacts, observed_at_ms: u64) -> String {
    // output::utc is "YYYY-MM-DD HH:MM:SS UTC"; the clock time is chars 11..19.
    let checked = format!("{} UTC", &output::utc(observed_at_ms)[11..19]);
    let suffix = if remote.record_changed {
        " (updated this machine's record of the remote ref)"
    } else {
        ""
    };
    let short = remote.snapshot.map(|id| output::short(&id));
    let body = match remote.state {
        RemoteState::Absent => remote.name.clone() + ": no copy yet",
        RemoteState::Matches => format!(
            "{}: matches {} (fence {}, {}), checked {checked}",
            remote.name,
            short.as_deref().unwrap_or_default(),
            remote.fence.unwrap_or_default(),
            remote.owner_phrase()
        ),
        RemoteState::Behind => format!(
            "{}: behind (has {}, an older snapshot; {}), checked {checked}",
            remote.name,
            short.as_deref().unwrap_or_default(),
            remote.owner_phrase()
        ),
        RemoteState::Ahead => format!(
            "{}: ahead (has {}; inspect before handing off), checked {checked}",
            remote.name,
            short.as_deref().unwrap_or_default()
        ),
        RemoteState::Diverged => format!(
            "{}: diverged (both have snapshots the other lacks), checked {checked}",
            remote.name
        ),
        RemoteState::Unknown if remote.reason == Some("remote_head_not_local") => format!(
            "{}: has {}, a snapshot this machine has not fetched, checked {checked}",
            remote.name,
            short.as_deref().unwrap_or("a snapshot")
        ),
        RemoteState::Unknown => {
            let reason = remote.reason.unwrap_or("unreachable");
            let detail = remote.detail.as_deref().unwrap_or_default();
            let label = match reason {
                "auth_failed" => "authentication failed",
                "busy" => "busy",
                "protocol_mismatch" => "protocol mismatch",
                "repo_mismatch" => "different repository",
                "remote_head_not_local" => "remote head not in this store",
                _ => "unreachable",
            };
            if detail.is_empty() {
                format!("{}: unknown ({label}), checked {checked}", remote.name)
            } else {
                format!(
                    "{}: unknown ({label}: {detail}), checked {checked}",
                    remote.name
                )
            }
        }
    };
    format!("remote     {body}{suffix}")
}

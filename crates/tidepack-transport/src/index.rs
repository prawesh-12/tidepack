//! The client's index of a remote, built from footers only a key holder
//! can open, and the checks on every ref read from a remote.

use std::collections::{BTreeMap, HashMap};

use tidepack_core::RefName;
use tidepack_store::storage::LIST_PAGE;
use tidepack_store::{
    HiddenRef, IndexedPack, PackId, PackInfo, RefState, RemoteRef, Store, StoreError,
    hidden_ref_name, open_ref_record, open_remote_footer,
};

use crate::error::{Result, SyncError};
use crate::remote::Remote;

/// Footers asked for per request. A footer is at most 16 MiB, so this
/// bounds one reply.
const FOOTER_BATCH: usize = 16;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefreshReport {
    /// Packs the remote holds now.
    pub packs: usize,
    /// Footers fetched and opened.
    pub fetched: usize,
    /// Packs that left the remote since the last refresh.
    pub removed: usize,
}

/// Bring this machine's index of `remote` up to date: list every pack
/// (ids only), fetch and open the footers of new ones, and forget packs
/// that left. Run at the start of every push and pull.
pub async fn refresh_index(
    store: &Store,
    remote: &dyn Remote,
    remote_name: &str,
) -> Result<RefreshReport> {
    let listed = list_all_packs(remote).await?;
    refresh_listed(store, remote, remote_name, &listed).await
}

pub(crate) async fn refresh_listed(
    store: &Store,
    remote: &dyn Remote,
    remote_name: &str,
    listed: &BTreeMap<PackId, PackInfo>,
) -> Result<RefreshReport> {
    let known = store.remote_packs(remote_name)?;
    let removed = known
        .iter()
        .filter(|(id, info)| listed.get(*id) != Some(*info))
        .count();
    if removed == 0 {
        let new: Vec<PackInfo> = listed
            .values()
            .filter(|info| !known.contains_key(&info.id))
            .copied()
            .collect();
        let added = fetch_footers(store, remote, &new).await?;
        store.add_to_remote_index(remote_name, &added)?;
        return Ok(RefreshReport {
            packs: listed.len(),
            fetched: added.len(),
            removed: 0,
        });
    }
    // Packs left (remote gc). The index keeps one location per object, so
    // re-read every footer rather than guess which objects moved.
    let all: Vec<PackInfo> = listed.values().copied().collect();
    let packs = fetch_footers(store, remote, &all).await?;
    store.replace_remote_index(remote_name, &packs)?;
    Ok(RefreshReport {
        packs: listed.len(),
        fetched: packs.len(),
        removed,
    })
}

/// Every pack on the remote, page by page. Pages must be sorted, after the
/// last id asked for, and within the page size.
pub(crate) async fn list_all_packs(
    remote: &(impl Remote + ?Sized),
) -> Result<BTreeMap<PackId, PackInfo>> {
    let mut listed = BTreeMap::new();
    let mut after: Option<PackId> = None;
    loop {
        let page = remote.list_packs(after).await?;
        if page.packs.len() > LIST_PAGE {
            return Err(SyncError::corrupt("pack list page is over 10,000 packs"));
        }
        for info in &page.packs {
            if after.is_some_and(|after| info.id <= after) {
                return Err(SyncError::corrupt("pack list is not sorted"));
            }
            after = Some(info.id);
            listed.insert(info.id, *info);
        }
        if listed.len() > 1_000_000 {
            return Err(SyncError::corrupt("pack list is over a million packs"));
        }
        if !page.more {
            return Ok(listed);
        }
        if page.packs.is_empty() {
            return Err(SyncError::corrupt("pack list says more but sent none"));
        }
    }
}

/// Fetch and open footers. Each must be the one asked for, open with this
/// repository's key, and fit its pack's size and kind.
async fn fetch_footers(
    store: &Store,
    remote: &dyn Remote,
    packs: &[PackInfo],
) -> Result<Vec<IndexedPack>> {
    let mut out = Vec::with_capacity(packs.len());
    for batch in packs.chunks(FOOTER_BATCH) {
        let ids: Vec<PackId> = batch.iter().map(|info| info.id).collect();
        let replies = remote.get_footers(&ids).await?;
        if replies.len() != batch.len() {
            return Err(SyncError::corrupt("footer reply has the wrong count"));
        }
        for (info, (id, blob)) in batch.iter().zip(replies) {
            if id != info.id {
                return Err(SyncError::corrupt("footer reply is for another pack"));
            }
            let (is_tree, entries) =
                open_remote_footer(store.crypto(), &id, info.size, &blob).map_err(footer_error)?;
            if is_tree != info.is_tree {
                return Err(SyncError::corrupt(format!(
                    "pack {id} is listed with the wrong kind"
                )));
            }
            out.push(IndexedPack {
                info: *info,
                entries,
            });
        }
    }
    Ok(out)
}

fn footer_error(error: StoreError) -> SyncError {
    match error {
        StoreError::Corrupt { pack, reason, .. } => {
            SyncError::corrupt(format!("pack {}: {reason}", pack.unwrap_or_default()))
        }
        other => other.into(),
    }
}

/// The hidden name of `name` in this repository.
pub fn hidden(store: &Store, name: &RefName) -> HiddenRef {
    HiddenRef(hidden_ref_name(&store.crypto().keys, name))
}

pub fn canonical_remote(remote: &str) -> String {
    crate::RemoteUrl::parse(remote).map_or_else(|_| remote.to_owned(), |url| url.to_string())
}

/// Combine the strongest observation and held fence across older URL spellings.
pub fn seen_remote_ref(
    store: &Store,
    remote: &str,
    name: &RefName,
) -> Result<Option<tidepack_store::SeenRef>> {
    let Ok(url) = crate::RemoteUrl::parse(remote) else {
        return Ok(store.seen_remote_ref(remote, name)?);
    };
    let key = url.to_string();
    let rows = store.seen_ref_aliases(name, |alias| {
        alias == key || crate::RemoteUrl::parse(alias).is_ok_and(|parsed| parsed.to_string() == key)
    })?;
    let Some(mut newest) = rows.first().cloned() else {
        return Ok(None);
    };
    for seen in &rows {
        if seen.version == newest.version && seen.snapshot != newest.snapshot {
            return Err(SyncError::RemoteTampered {
                name: name.to_string(),
                reason: "equivalent remote URLs have conflicting snapshots at the same version"
                    .to_owned(),
            });
        }
        newest.fence = newest.fence.max(seen.fence);
    }
    Ok(Some(newest))
}

/// Read `name` from the remote and check it: the sealed record must open,
/// name this ref and carry the row's numbers, and it must not be older
/// than (or differ at the same version from) what this machine saw last.
pub async fn read_remote_ref(
    store: &Store,
    remote: &dyn Remote,
    remote_name: &str,
    name: &RefName,
) -> Result<Option<RefState>> {
    let hidden = hidden(store, name);
    let found = remote.read_ref(&hidden).await?;
    if found.as_ref().is_some_and(|found| found.hidden != hidden) {
        return Err(SyncError::RemoteTampered {
            name: name.to_string(),
            reason: "the remote answered with another ref".to_owned(),
        });
    }
    check_remote_ref(store, remote_name, name, found.as_ref())
}

/// The checks of [`read_remote_ref`] on a ref already read.
pub fn check_remote_ref(
    store: &Store,
    remote_name: &str,
    name: &RefName,
    found: Option<&RemoteRef>,
) -> Result<Option<RefState>> {
    let seen = seen_remote_ref(store, remote_name, name)?;
    let canonical = canonical_remote(remote_name);
    let observed = store.observed_ref(&canonical, name)?;
    if let Some(prior) = &observed {
        let version = found.map_or(0, |r| r.version);
        if version < prior.version {
            return Err(SyncError::RemoteRolledBack {
                name: name.to_string(),
                seen: prior.version,
                found: version,
            });
        }
    }
    let Some(found) = found else {
        return match seen {
            Some(seen) => Err(SyncError::RemoteRolledBack {
                name: name.to_string(),
                seen: seen.version,
                found: 0,
            }),
            None => Ok(None),
        };
    };
    let state = open_ref_record(
        store.crypto(),
        &found.hidden.0,
        Some(name),
        found.version,
        found.fence,
        found.owner.as_deref(),
        &found.sealed,
    )
    .map_err(|error| SyncError::RemoteTampered {
        name: name.to_string(),
        reason: match error {
            StoreError::Corrupt { reason, .. } => reason,
            other => other.to_string(),
        },
    })?;
    if let Some(prior) = observed
        && (state.fence < prior.fence
            || (state.version == prior.version
                && (state.snapshot.to_string() != prior.snapshot || state.fence != prior.fence)))
    {
        return Err(SyncError::RemoteTampered {
            name: name.to_string(),
            reason: "the ref disagrees with its last authenticated listing".into(),
        });
    }
    if let Some(seen) = seen {
        if found.version < seen.version {
            return Err(SyncError::RemoteRolledBack {
                name: name.to_string(),
                seen: seen.version,
                found: found.version,
            });
        }
        if found.fence < seen.fence {
            return Err(SyncError::RemoteTampered {
                name: name.to_string(),
                reason: format!("its fence went back from {} to {}", seen.fence, found.fence),
            });
        }
        if found.version == seen.version && state.snapshot != seen.snapshot {
            return Err(SyncError::RemoteTampered {
                name: name.to_string(),
                reason: format!(
                    "version {} was snapshot {} and is now {}",
                    seen.version,
                    seen.snapshot.short(),
                    state.snapshot.short()
                ),
            });
        }
    }
    Ok(Some(state))
}

/// Check a demanded-absent repository against everything this machine
/// has authenticated for the endpoint: the target ref itself, and any
/// other ref observed under the canonical URL or an alias spelling.
/// A repository that vanished after any authenticated observation is
/// a rollback, never a genuinely new repository.
pub fn check_remote_absent(store: &Store, remote_name: &str, name: &RefName) -> Result<()> {
    check_remote_ref(store, remote_name, name, None)?;
    let canonical = canonical_remote(remote_name);
    for known in
        store.known_remote_names(&canonical, |alias| canonical_remote(alias) == canonical)?
    {
        if known == *name {
            continue;
        }
        let seen_version = seen_remote_ref(store, remote_name, &known)?
            .map(|seen| seen.version)
            .max(
                store
                    .observed_ref(&canonical, &known)?
                    .map(|observed| observed.version),
            );
        if let Some(prior) = seen_version
            && prior > 0
        {
            return Err(SyncError::RemoteRolledBack {
                name: known.to_string(),
                seen: prior,
                found: 0,
            });
        }
    }
    Ok(())
}

/// Remember the remote's ref state, so a later rollback is caught.
pub fn record_seen(
    store: &Store,
    remote_name: &str,
    name: &RefName,
    state: &RefState,
) -> Result<()> {
    store.record_remote_ref(remote_name, name, state.snapshot, state.version)?;
    Ok(())
}

/// Ids grouped by the pack they sit in, each group sorted by offset.
pub(crate) fn by_pack<T: Copy>(
    items: impl IntoIterator<Item = (PackId, u64, T)>,
) -> BTreeMap<PackId, Vec<(u64, T)>> {
    let mut groups: HashMap<PackId, Vec<(u64, T)>> = HashMap::new();
    for (pack, offset, item) in items {
        groups.entry(pack).or_default().push((offset, item));
    }
    groups
        .into_iter()
        .map(|(pack, mut items)| {
            items.sort_by_key(|(offset, _)| *offset);
            (pack, items)
        })
        .collect()
}

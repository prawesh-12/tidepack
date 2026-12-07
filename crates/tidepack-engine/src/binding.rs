//! Keep the root workspace settings bound to the repository being materialized.
use std::collections::BTreeMap;
use std::io;
use tidepack_core::ObjectId;
use tidepack_store::{RepoId, Store};
use toml_edit::DocumentMut;

pub const WORKSPACE_FILE: &str = ".tidepack.toml";

/// Adjust only repository routing. Unchanged settings retain their original bytes.
pub fn rebind(
    bytes: &[u8],
    id: RepoId,
    remotes: &BTreeMap<String, (String, String)>,
) -> io::Result<Option<Vec<u8>>> {
    rebind_for_rekey(bytes, id, remotes, None)
}

pub fn rebind_for_rekey(
    bytes: &[u8],
    id: RepoId,
    remotes: &BTreeMap<String, (String, String)>,
    recipients: Option<&[String]>,
) -> io::Result<Option<Vec<u8>>> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    let mut doc: DocumentMut = text.parse().map_err(io::Error::other)?;
    let workspace = doc
        .get_mut("workspace")
        .and_then(|w| w.get_mut("id"))
        .ok_or_else(|| invalid("missing repository ID in workspace settings"))?;
    let old = workspace
        .as_str()
        .ok_or_else(|| invalid("invalid workspace repository ID"))?;
    let mut changed = old != id.to_string();
    if changed {
        *workspace = toml_edit::value(id.to_string());
    }
    for (name, (old, new)) in remotes {
        if let Some(url) = doc
            .get_mut("remotes")
            .and_then(|r| r.get_mut(name))
            .and_then(|r| r.get_mut("url"))
            && url.as_str() == Some(old)
            && old != new
        {
            *url = toml_edit::value(new);
            changed = true;
        }
    }
    if let Some(kept) = recipients {
        changed |= set_recipients(&mut doc, kept)?;
    }
    Ok(changed.then(|| doc.to_string().into_bytes()))
}

/// Persist the recipients enrolled by rekey for the next default rotation.
pub fn set_recipients(doc: &mut DocumentMut, kept: &[String]) -> io::Result<bool> {
    if doc
        .get("encryption")
        .and_then(|s| s.get("recipients"))
        .is_none()
        && kept.is_empty()
    {
        return Ok(false);
    }
    let section = doc
        .entry("encryption")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
    let table = section
        .as_table_like_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid encryption settings"))?;
    if let Some(array) = table.get("recipients").and_then(|item| item.as_array())
        && array
            .iter()
            .map(|v| v.as_str())
            .eq(kept.iter().map(|v| Some(v.as_str())))
    {
        return Ok(false);
    }
    let values: toml_edit::Array = kept.iter().map(String::as_str).collect();
    table.insert("recipients", toml_edit::value(values));
    Ok(true)
}

pub fn stored_settings(store: &Store, chunks: &[ObjectId]) -> tidepack_store::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for id in chunks {
        bytes.extend_from_slice(&store.get(id)?);
    }
    Ok(bytes)
}

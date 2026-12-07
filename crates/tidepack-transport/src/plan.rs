//! Which packs a push sends: whole local data packs when most of one is
//! missing, otherwise new packs of just the missing objects' stored bytes
//! (never decrypted, never recompressed).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use tidepack_core::ObjectId;
use tidepack_store::{PACK_TARGET, PackEntry, PackId, PackReader, PackWriter, Store, UploadPack};

use crate::error::{Result, SyncError};

/// How one local data pack's missing chunks are sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackChoice {
    /// The whole pack file as it is.
    Whole,
    /// Just these entries, copied into new packs.
    Copy(Vec<PackEntry>),
}

/// Send `pack` whole when the missing entries are at least half of its
/// entry bytes. Counted in bytes, not entries: one 4 MiB chunk can matter
/// more than 500 small ones.
pub fn choose(pack_entries: &[PackEntry], missing: &[PackEntry]) -> PackChoice {
    let total: u64 = pack_entries
        .iter()
        .map(|entry| u64::from(entry.stored_len))
        .sum();
    let wanted: u64 = missing
        .iter()
        .map(|entry| u64::from(entry.stored_len))
        .sum();
    if wanted.saturating_mul(2) >= total {
        PackChoice::Whole
    } else {
        PackChoice::Copy(missing.to_vec())
    }
}

/// Missing chunks grouped by the local pack holding them.
#[derive(Debug, Default)]
pub struct DataGroups {
    pub groups: BTreeMap<PackId, Group>,
}

#[derive(Debug)]
pub struct Group {
    /// Every entry still names the locally selected representation.
    pub current: bool,
    /// The pack's own entries (from its footer).
    pub pack_entries: Vec<PackEntry>,
    /// The missing ones, in pack order.
    pub missing: Vec<PackEntry>,
}

/// Look up where each chunk lives locally and group by pack.
pub fn group_chunks(store: &Store, chunks: &[ObjectId]) -> Result<DataGroups> {
    let locations = store.db().lookup_many(chunks)?;
    let mut missing: HashMap<PackId, Vec<PackEntry>> = HashMap::new();
    for (id, location) in chunks.iter().zip(locations) {
        let location = location.ok_or(tidepack_store::StoreError::NotFound(*id))?;
        missing
            .entry(location.pack_id)
            .or_default()
            .push(PackEntry {
                id: *id,
                kind: location.kind,
                offset: location.pack_offset,
                stored_len: location.stored_len,
            });
    }
    let mut groups = BTreeMap::new();
    for (pack, mut entries) in missing {
        entries.sort_by_key(|entry| entry.offset);
        let reader = PackReader::open(&store.dirs().pack_path(&pack), store.crypto().clone())?;
        let ids: Vec<_> = reader.entries().iter().map(|entry| entry.id).collect();
        let current = reader.wire_compatible()
            && store
                .db()
                .lookup_many(&ids)?
                .iter()
                .zip(reader.entries())
                .all(|(location, entry)| {
                    location
                        .as_ref()
                        .is_some_and(|loc| loc.pack_id == pack && loc.pack_offset == entry.offset)
                });
        groups.insert(
            pack,
            Group {
                current,
                pack_entries: reader.entries().to_vec(),
                missing: entries,
            },
        );
    }
    Ok(DataGroups { groups })
}

/// One pack ready to upload.
#[derive(Debug)]
pub enum Outgoing {
    /// A local pack, sent whole.
    Local {
        id: PackId,
        path: PathBuf,
        objects: usize,
    },
    /// A pack built for this upload; its file goes when it is dropped.
    Built(UploadPack),
}

impl Outgoing {
    pub fn id(&self) -> PackId {
        match self {
            Self::Local { id, .. } => *id,
            Self::Built(pack) => pack.pack().id,
        }
    }

    pub fn objects(&self) -> usize {
        match self {
            Self::Local { objects, .. } => *objects,
            Self::Built(pack) => pack.pack().entries.len(),
        }
    }

    pub fn read(&self) -> Result<Vec<u8>> {
        let path = match self {
            Self::Local { path, .. } => path.as_path(),
            Self::Built(pack) => return Ok(pack.read()?),
        };
        Ok(std::fs::read(path).map_err(tidepack_store::StoreError::Io)?)
    }
}

/// Copies objects' stored bytes into new packs of up to `pack_target`
/// entry bytes, one pack at a time, so a push never holds more than the
/// pack being built in `tmp/`.
pub struct Packer<'s> {
    store: &'s Store,
    is_tree: bool,
    pack_target: u64,
    /// `(pack, entry)` in sending order.
    queue: std::vec::IntoIter<(PackId, PackEntry)>,
    reader: Option<(PackId, Arc<PackReader>)>,
}

impl<'s> Packer<'s> {
    pub fn new(
        store: &'s Store,
        is_tree: bool,
        pack_target: u64,
        entries: Vec<(PackId, PackEntry)>,
    ) -> Self {
        Self {
            store,
            is_tree,
            pack_target: pack_target.clamp(1, PACK_TARGET),
            queue: entries.into_iter(),
            reader: None,
        }
    }

    /// Trees and snapshots in this order: the caller lists children before
    /// parents and snapshots last, so packs sent in order keep closure.
    pub fn for_objects(
        store: &'s Store,
        is_tree: bool,
        pack_target: u64,
        ids: &[ObjectId],
    ) -> Result<Self> {
        let locations = store.db().lookup_many(ids)?;
        let entries = ids
            .iter()
            .zip(locations)
            .map(|(id, location)| {
                let location = location.ok_or(tidepack_store::StoreError::NotFound(*id))?;
                Ok((
                    location.pack_id,
                    PackEntry {
                        id: *id,
                        kind: location.kind,
                        offset: location.pack_offset,
                        stored_len: location.stored_len,
                    },
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self::new(store, is_tree, pack_target, entries))
    }

    /// The next finished pack, or `None` when every object is packed.
    pub fn next_pack(&mut self) -> Result<Option<UploadPack>> {
        let mut writer: Option<PackWriter> = None;
        while let Some((pack, entry)) = self.queue.as_slice().first().copied() {
            if let Some(open) = &writer
                && !open.is_empty()
                && (open.footer_full()
                    || open.data_len() + u64::from(entry.stored_len) > self.pack_target)
            {
                break;
            }
            self.queue.next();
            let stored = self.reader(&pack)?.read_stored(&entry)?;
            let open = match &mut writer {
                Some(open) => open,
                None => writer.insert(PackWriter::create(
                    self.store.dirs(),
                    self.is_tree,
                    self.store.crypto().clone(),
                )?),
            };
            open.append(entry.id, entry.kind, &stored)?;
        }
        writer
            .map(|writer| writer.finish_for_upload().map_err(SyncError::from))
            .transpose()
    }

    fn reader(&mut self, pack: &PackId) -> Result<Arc<PackReader>> {
        if let Some((id, reader)) = &self.reader
            && id == pack
        {
            return Ok(reader.clone());
        }
        let reader = Arc::new(PackReader::open(
            &self.store.dirs().pack_path(pack),
            self.store.crypto().clone(),
        )?);
        self.reader = Some((*pack, reader.clone()));
        Ok(reader)
    }
}

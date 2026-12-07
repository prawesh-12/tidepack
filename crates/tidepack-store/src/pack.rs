//! The pack file: sealed objects, a sealed footer and a plaintext trailer.
//!
//! Layout and checks are pinned in `docs/formats/pack.md`.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use tidepack_chunk::{Compression, MAX_META_OBJECT, decompress, params::MAX_LEN};
use tidepack_core::{ObjectId, ObjectKind};

use crate::crypto::{RepoCrypto, open_footer, open_object, seal_footer};
use crate::dirs::{FILE_MODE, StoreDirs, create_private_dir, fsync_dir};
use crate::error::{Result, StoreError};
use crate::failpoint::failpoint;

pub const PACK_MAGIC: &[u8; 4] = b"TDPK";
pub const TRAILER_MAGIC: &[u8; 4] = b"TDPE";
pub const PACK_VERSION: u8 = 1;
pub const HEADER_LEN: u64 = 8;
pub const TRAILER_LEN: u64 = 16;
pub const FOOTER_ENTRY_LEN: usize = 45;
/// A pack is sealed when the next entry would take its entry bytes past this.
pub const PACK_TARGET: u64 = 32 * 1024 * 1024;

const FLAG_ENCRYPTED: u8 = 1;
const FLAG_TREE_PACK: u8 = 1 << 1;

/// BLAKE3 of a whole pack file, header to trailer. It names the file.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackId(pub [u8; 32]);

impl fmt::Display for PackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for PackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PackId({self})")
    }
}

impl FromStr for PackId {
    type Err = StoreError;

    fn from_str(text: &str) -> Result<Self> {
        let mut bytes = [0u8; 32];
        if text.len() != 64 || hex::decode_to_slice(text, &mut bytes).is_err() {
            return Err(StoreError::corrupt(None, None, "pack id is not 64 hex"));
        }
        Ok(Self(bytes))
    }
}

/// Where one object sits inside a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackEntry {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub offset: u64,
    pub stored_len: u32,
}

/// A pack that is durable on disk, but not yet recorded in `meta.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedPack {
    pub id: PackId,
    pub size: u64,
    pub is_tree_pack: bool,
    pub entries: Vec<PackEntry>,
}

/// The 8-byte pack header.
pub fn header_bytes(is_tree_pack: bool) -> [u8; 8] {
    let flags = FLAG_ENCRYPTED | if is_tree_pack { FLAG_TREE_PACK } else { 0 };
    let [m0, m1, m2, m3] = *PACK_MAGIC;
    [m0, m1, m2, m3, PACK_VERSION, flags, 0, 0]
}

/// Parse a header; returns whether it is a tree pack.
fn parse_header(bytes: &[u8; 8]) -> Result<bool, &'static str> {
    if &bytes[..4] != PACK_MAGIC {
        return Err("bad pack magic");
    }
    if bytes[4] != PACK_VERSION {
        return Err("unknown pack version");
    }
    if bytes[6..8] != [0, 0] {
        return Err("reserved header bytes are not zero");
    }
    let flags = bytes[5];
    if flags & FLAG_ENCRYPTED == 0 {
        return Err("pack is not encrypted");
    }
    if flags & !(FLAG_ENCRYPTED | FLAG_TREE_PACK) != 0 {
        return Err("unknown pack flags");
    }
    Ok(flags & FLAG_TREE_PACK != 0)
}

/// The 16-byte trailer: where the sealed footer is.
pub fn trailer_bytes(footer_offset: u64, footer_len: u32) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&footer_offset.to_le_bytes());
    bytes[8..12].copy_from_slice(&footer_len.to_le_bytes());
    bytes[12..].copy_from_slice(TRAILER_MAGIC);
    bytes
}

/// What can be checked about a pack without a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackShape {
    pub is_tree_pack: bool,
    pub header: [u8; 8],
    pub footer_offset: u64,
    pub footer_len: u32,
}

/// Header, trailer and size checks that need no key (used by `serve`).
pub fn check_pack_structure<R: Read + Seek>(reader: &mut R, size: u64) -> Result<PackShape> {
    let bad = |reason: &str| StoreError::corrupt(None, None, reason);
    if size < HEADER_LEN + TRAILER_LEN {
        return Err(bad("pack is shorter than a header and trailer"));
    }
    let mut header = [0u8; 8];
    reader.seek(SeekFrom::Start(0))?;
    reader.read_exact(&mut header)?;
    let is_tree_pack = parse_header(&header).map_err(bad)?;

    let mut trailer = [0u8; 16];
    reader.seek(SeekFrom::Start(size - TRAILER_LEN))?;
    reader.read_exact(&mut trailer)?;
    if &trailer[12..] != TRAILER_MAGIC {
        return Err(bad("bad trailer magic"));
    }
    let footer_offset = u64::from_le_bytes(trailer[..8].try_into().map_err(|_| bad("trailer"))?);
    let footer_len = u32::from_le_bytes(trailer[8..12].try_into().map_err(|_| bad("trailer"))?);
    if footer_offset < HEADER_LEN {
        return Err(bad("footer starts inside the header"));
    }
    if footer_offset.checked_add(u64::from(footer_len) + TRAILER_LEN) != Some(size) {
        return Err(bad("trailer does not match the file size"));
    }
    Ok(PackShape {
        is_tree_pack,
        header,
        footer_offset,
        footer_len,
    })
}

/// The largest sealed footer a pack may have. A footer entry is 45 bytes,
/// so this is far above any real pack; it bounds what a remote can make a
/// client allocate.
pub const MAX_FOOTER_LEN: u32 = 16 * 1024 * 1024;

/// Legacy local writers rotated on entry bytes alone. A 32 MiB pack of
/// minimum-size sealed entries can have a larger footer than the wire limit.
fn local_footer_limit() -> u64 {
    let min_stored = 40 + crate::padme(9);
    40 + crate::padme(4 + (PACK_TARGET / min_stored + 1) * FOOTER_ENTRY_LEN as u64)
}

fn stored_limit(kind: ObjectKind) -> u64 {
    40 + crate::padme(9 + cap_for(kind) as u64)
}

/// Open a footer fetched from a remote: `header (8) || sealed footer`, for
/// a pack of `size` bytes. Returns whether it is a tree pack, and its
/// entries, checked to tile the pack exactly as a local open would.
pub fn open_remote_footer(
    crypto: &RepoCrypto,
    pack: &PackId,
    size: u64,
    blob: &[u8],
) -> Result<(bool, Vec<PackEntry>)> {
    let corrupt = |reason: &str| StoreError::corrupt(Some(pack.to_string()), None, reason);
    let (header, sealed) = blob
        .split_first_chunk::<8>()
        .ok_or_else(|| corrupt("footer reply is shorter than a header"))?;
    let is_tree_pack = parse_header(header).map_err(corrupt)?;
    let footer_len = u32::try_from(sealed.len())
        .ok()
        .filter(|len| *len <= MAX_FOOTER_LEN)
        .ok_or_else(|| corrupt("footer is over the size limit"))?;
    let footer_offset = size
        .checked_sub(TRAILER_LEN + u64::from(footer_len))
        .filter(|offset| *offset >= HEADER_LEN)
        .ok_or_else(|| corrupt("footer does not fit the pack size"))?;
    let shape = PackShape {
        is_tree_pack,
        header: *header,
        footer_offset,
        footer_len,
    };
    let plain = open_footer(&crypto.keys, crypto.repo_id, shape.header, sealed)
        .map_err(|_| corrupt("footer does not decrypt"))?;
    let entries = decode_footer(&plain, &shape).map_err(corrupt)?;
    Ok((is_tree_pack, entries))
}

fn kind_fits(kind: ObjectKind, is_tree_pack: bool) -> bool {
    match kind {
        ObjectKind::Chunk => !is_tree_pack,
        ObjectKind::Tree | ObjectKind::Snapshot => is_tree_pack,
    }
}

/// The largest plaintext an object of this kind may have.
pub fn cap_for(kind: ObjectKind) -> usize {
    match kind {
        ObjectKind::Chunk => MAX_LEN as usize,
        ObjectKind::Tree | ObjectKind::Snapshot => MAX_META_OBJECT,
    }
}

fn encode_footer(entries: &[PackEntry]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(4 + entries.len() * FOOTER_ENTRY_LEN);
    bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        bytes.extend_from_slice(entry.id.as_bytes());
        bytes.push(entry.kind as u8);
        bytes.extend_from_slice(&entry.offset.to_le_bytes());
        bytes.extend_from_slice(&entry.stored_len.to_le_bytes());
    }
    bytes
}

/// Parse an opened (padded) footer and apply every entry check.
fn decode_footer(plain: &[u8], shape: &PackShape) -> Result<Vec<PackEntry>, &'static str> {
    if plain.len() < 4 {
        return Err("footer is truncated");
    }
    let count = u32::from_le_bytes([plain[0], plain[1], plain[2], plain[3]]) as usize;
    let end = count
        .checked_mul(FOOTER_ENTRY_LEN)
        .and_then(|len| len.checked_add(4))
        .filter(|end| *end <= plain.len())
        .ok_or("footer entry count exceeds the footer")?;
    if plain[end..].iter().any(|byte| *byte != 0) {
        return Err("footer padding is not zero");
    }
    let mut entries = Vec::with_capacity(count);
    let mut next = HEADER_LEN;
    for raw in plain[4..end].as_chunks::<FOOTER_ENTRY_LEN>().0 {
        let (id, rest) = raw.split_first_chunk::<32>().ok_or("footer entry")?;
        let (&[kind], rest) = rest.split_first_chunk::<1>().ok_or("footer entry")?;
        let (offset, stored_len) = rest.split_first_chunk::<8>().ok_or("footer entry")?;
        let kind = ObjectKind::try_from(kind).map_err(|_| "unknown object kind in footer")?;
        if !kind_fits(kind, shape.is_tree_pack) {
            return Err("object kind does not belong in this pack");
        }
        let offset = u64::from_le_bytes(*offset);
        let stored_len = u32::from_le_bytes(stored_len.try_into().map_err(|_| "footer entry")?);
        if offset != next {
            return Err("footer entries are not contiguous");
        }
        if u64::from(stored_len) > stored_limit(kind) {
            return Err("object exceeds its sealed size limit");
        }
        next = offset
            .checked_add(u64::from(stored_len))
            .ok_or("entry offset overflow")?;
        entries.push(PackEntry {
            id: ObjectId::from_bytes(*id),
            kind,
            offset,
            stored_len,
        });
    }
    if next != shape.footer_offset {
        return Err("footer entries do not end where the footer starts");
    }
    Ok(entries)
}

/// Appends sealed objects to `tmp/<random>.pack.tmp`, then seals the file
/// into `packs/` (fsync file, rename, fsync folder).
pub struct PackWriter {
    dirs: StoreDirs,
    crypto: Arc<RepoCrypto>,
    tmp_path: PathBuf,
    out: Option<BufWriter<File>>,
    hasher: blake3::Hasher,
    header: [u8; 8],
    is_tree_pack: bool,
    offset: u64,
    entries: Vec<PackEntry>,
}

impl PackWriter {
    pub fn create(dirs: &StoreDirs, is_tree_pack: bool, crypto: Arc<RepoCrypto>) -> Result<Self> {
        let mut name = [0u8; 8];
        getrandom::fill(&mut name).map_err(|error| io::Error::other(error.to_string()))?;
        create_private_dir(&dirs.tmp())?;
        let tmp_path = dirs.tmp().join(format!("{}.pack.tmp", hex::encode(name)));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(&tmp_path)?;
        let header = header_bytes(is_tree_pack);
        let mut writer = Self {
            dirs: dirs.clone(),
            crypto,
            tmp_path,
            out: Some(BufWriter::with_capacity(1 << 20, file)),
            hasher: blake3::Hasher::new(),
            header,
            is_tree_pack,
            offset: 0,
            entries: Vec::new(),
        };
        writer.write(&header)?;
        Ok(writer)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let out = self.out.as_mut().ok_or(StoreError::WriterGone)?;
        out.write_all(bytes)?;
        self.hasher.update(bytes);
        self.offset += bytes.len() as u64;
        Ok(())
    }

    pub fn is_tree_pack(&self) -> bool {
        self.is_tree_pack
    }

    /// Append one sealed object. Its kind must belong in this pack.
    pub fn append(&mut self, id: ObjectId, kind: ObjectKind, stored: &[u8]) -> Result<PackEntry> {
        if !kind_fits(kind, self.is_tree_pack) {
            return Err(StoreError::corrupt(
                None,
                Some(id),
                "object kind does not belong in this pack",
            ));
        }
        if self.footer_full() {
            return Err(StoreError::Limit("pack footer is full".into()));
        }
        let stored_len = u32::try_from(stored.len()).map_err(|_| StoreError::TooLarge {
            len: stored.len(),
            cap: u32::MAX as usize,
        })?;
        let entry = PackEntry {
            id,
            kind,
            offset: self.offset,
            stored_len,
        };
        self.write(stored)?;
        self.entries.push(entry);
        failpoint("pack.after_append");
        Ok(entry)
    }

    /// Entry bytes written so far (not counting the header).
    pub fn footer_full(&self) -> bool {
        40 + crate::padme(4 + (self.entries.len() as u64 + 1) * FOOTER_ENTRY_LEN as u64)
            > u64::from(MAX_FOOTER_LEN)
    }

    pub fn data_len(&self) -> u64 {
        self.offset - HEADER_LEN
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Write footer and trailer and flush, without syncing or moving the
    /// file: a pack built only to be uploaded. The file is deleted when the
    /// returned [`UploadPack`] is dropped.
    pub fn finish_for_upload(mut self) -> Result<UploadPack> {
        self.write_footer()?;
        let out = self.out.take().ok_or(StoreError::WriterGone)?;
        let file = out.into_inner().map_err(|error| error.into_error())?;
        Ok(UploadPack {
            file,
            path: std::mem::take(&mut self.tmp_path),
            pack: SealedPack {
                id: PackId(*self.hasher.finalize().as_bytes()),
                size: self.offset,
                is_tree_pack: self.is_tree_pack,
                entries: std::mem::take(&mut self.entries),
            },
        })
    }

    fn write_footer(&mut self) -> Result<()> {
        let footer = encode_footer(&self.entries);
        let sealed_footer =
            seal_footer(&self.crypto.keys, self.crypto.repo_id, self.header, &footer)?;
        let footer_offset = self.offset;
        let footer_len = u32::try_from(sealed_footer.len()).map_err(|_| StoreError::TooLarge {
            len: sealed_footer.len(),
            cap: u32::MAX as usize,
        })?;
        self.write(&sealed_footer)?;
        self.write(&trailer_bytes(footer_offset, footer_len))
    }

    /// Write footer and trailer, fsync, rename into `packs/`, fsync the folder.
    pub fn seal(mut self) -> Result<SealedPack> {
        self.write_footer()?;

        // Flush the buffer before syncing, or its last part is never synced.
        let out = self.out.take().ok_or(StoreError::WriterGone)?;
        let file = out.into_inner().map_err(|error| error.into_error())?;
        file.sync_all()?;
        drop(file);
        failpoint("pack.after_fsync_before_rename");

        let id = PackId(*self.hasher.finalize().as_bytes());
        let pack_dir = self.dirs.pack_dir(&id);
        if !pack_dir.is_dir() {
            create_private_dir(&self.dirs.packs())?;
            create_private_dir(&pack_dir)?;
            fsync_dir(&self.dirs.packs())?;
        }
        let final_path = self.dirs.pack_path(&id);
        fs::rename(&self.tmp_path, &final_path)?;
        failpoint("pack.after_rename_before_dirsync");
        fsync_dir(&pack_dir)?;

        Ok(SealedPack {
            id,
            size: self.offset,
            is_tree_pack: self.is_tree_pack,
            entries: std::mem::take(&mut self.entries),
        })
    }

    /// Delete the unsealed file.
    pub fn abandon(mut self) {
        self.remove_tmp();
    }

    fn remove_tmp(&mut self) {
        // Unconditional: seal() takes `out` before sync/rename, and a
        // failure there must not strand the temp file either. After a
        // successful rename the path no longer exists, so the remove
        // is a no-op. Temp names are unique per writer.
        self.out.take();
        let _ = fs::remove_file(&self.tmp_path);
    }
}

impl Drop for PackWriter {
    fn drop(&mut self) {
        self.remove_tmp();
    }
}

/// A finished pack in the store's `tmp/`, waiting to be uploaded. Never
/// part of this store; deleted on drop.
#[derive(Debug)]
pub struct UploadPack {
    file: File,
    path: PathBuf,
    pack: SealedPack,
}

impl UploadPack {
    /// The open inode remains readable if local GC clears its temporary name.
    pub fn read(&self) -> Result<Vec<u8>> {
        let mut bytes = vec![0; self.pack.size as usize];
        self.file.read_exact_at(&mut bytes, 0)?;
        Ok(bytes)
    }

    pub fn pack(&self) -> &SealedPack {
        &self.pack
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UploadPack {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// An open, structurally checked pack.
pub struct PackReader {
    file: File,
    name: String,
    crypto: Arc<RepoCrypto>,
    is_tree_pack: bool,
    wire_compatible: bool,
    entries: Vec<PackEntry>,
}

impl fmt::Debug for PackReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackReader")
            .field("name", &self.name)
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl PackReader {
    /// Open a pack, check header and trailer, open and check the footer.
    pub fn open(path: &Path, crypto: Arc<RepoCrypto>) -> Result<Self> {
        let name = pack_name(path);
        let corrupt = |reason: &str| StoreError::corrupt(Some(name.clone()), None, reason);
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let shape = check_pack_structure(&mut file, size).map_err(|error| match error {
            StoreError::Corrupt { reason, .. } => corrupt(&reason),
            other => other,
        })?;

        if u64::from(shape.footer_len) > local_footer_limit() {
            return Err(corrupt("local pack footer exceeds its size limit"));
        }
        let mut sealed = vec![0u8; shape.footer_len as usize];
        file.read_exact_at(&mut sealed, shape.footer_offset)?;
        let plain = open_footer(&crypto.keys, crypto.repo_id, shape.header, &sealed)
            .map_err(|_| corrupt("footer does not decrypt"))?;
        let entries = decode_footer(&plain, &shape).map_err(corrupt)?;

        Ok(Self {
            file,
            name,
            crypto,
            is_tree_pack: shape.is_tree_pack,
            wire_compatible: shape.footer_len <= MAX_FOOTER_LEN
                && size <= crate::storage::MAX_PACK_LEN,
            entries,
        })
    }

    /// Whether this pack can be sent whole under the wire limits.
    pub fn wire_compatible(&self) -> bool {
        self.wire_compatible
    }

    pub fn entries(&self) -> &[PackEntry] {
        &self.entries
    }

    pub fn is_tree_pack(&self) -> bool {
        self.is_tree_pack
    }

    /// Read the stored bytes at an authenticated footer entry. The recipient verifies the plaintext ID.
    pub fn read_stored(&self, entry: &PackEntry) -> Result<Vec<u8>> {
        if u64::from(entry.stored_len) > stored_limit(entry.kind)
            || self
                .entries
                .binary_search_by_key(&entry.offset, |e| e.offset)
                .ok()
                .is_none_or(|at| self.entries[at] != *entry)
        {
            return Err(StoreError::corrupt(
                Some(self.name.clone()),
                Some(entry.id),
                "indexed entry exceeds its bounds or differs from the authenticated footer",
            ));
        }
        let mut stored = vec![0u8; entry.stored_len as usize];
        self.file
            .read_exact_at(&mut stored, entry.offset)
            .map_err(|error| match error.kind() {
                io::ErrorKind::UnexpectedEof => StoreError::corrupt(
                    Some(self.name.clone()),
                    Some(entry.id),
                    "pack is truncated",
                ),
                _ => StoreError::Io(error),
            })?;
        Ok(stored)
    }

    /// Read, decrypt, decompress and check one object against its id.
    pub fn read(&self, entry: &PackEntry) -> Result<Vec<u8>> {
        Ok(self.read_with_compression(entry)?.1)
    }

    pub fn read_with_compression(&self, entry: &PackEntry) -> Result<(Compression, Vec<u8>)> {
        let stored = self.read_stored(entry)?;
        verified_payload(&self.crypto, entry.id, entry.kind, &stored)
            .map_err(|reason| StoreError::corrupt(Some(self.name.clone()), Some(entry.id), reason))
    }
}

/// Open stored bytes and check them against `id`. Never returns bytes that
/// failed a check.
pub fn open_verified(
    crypto: &RepoCrypto,
    id: ObjectId,
    kind: ObjectKind,
    stored: &[u8],
) -> Result<Vec<u8>, String> {
    Ok(verified_payload(crypto, id, kind, stored)?.1)
}

fn verified_payload(
    crypto: &RepoCrypto,
    id: ObjectId,
    kind: ObjectKind,
    stored: &[u8],
) -> Result<(Compression, Vec<u8>), String> {
    let opened = open_object(&crypto.keys, crypto.repo_id, &id, kind, stored)
        .map_err(|error| error.to_string())?;
    let plain = match opened.compression {
        Compression::None if opened.data.len() == opened.raw_len => opened.data,
        Compression::None => return Err("raw length does not match the data".to_owned()),
        Compression::Zstd => decompress(
            &opened.data,
            Compression::Zstd,
            opened.raw_len,
            cap_for(kind),
        )
        .map_err(|error| error.to_string())?,
    };
    if crypto.keys.id_key().id(kind, &plain) != id {
        return Err("content does not match its id".to_owned());
    }
    Ok((opened.compression, plain))
}

/// Compress (only if smaller) and seal plaintext; the id must already be
/// the keyed hash of `plaintext`.
pub fn seal_plain(
    crypto: &RepoCrypto,
    id: ObjectId,
    kind: ObjectKind,
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let cap = cap_for(kind);
    if plaintext.len() > cap {
        return Err(StoreError::TooLarge {
            len: plaintext.len(),
            cap,
        });
    }
    let compressed = tidepack_chunk::compress(plaintext)?;
    Ok(crate::crypto::seal_object(
        &crypto.keys,
        crypto.repo_id,
        &id,
        kind,
        compressed.compression,
        plaintext.len() as u32,
        &compressed.bytes,
    )?)
}

fn pack_name(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Result of re-reading a whole pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackReport {
    pub pack: String,
    /// The file name equals BLAKE3 of the file's bytes.
    pub name_matches: bool,
    pub entries: usize,
    /// Objects that failed a check, with the reason.
    pub bad_entries: Vec<(ObjectId, String)>,
}

impl PackReport {
    pub fn is_ok(&self) -> bool {
        self.name_matches && self.bad_entries.is_empty()
    }
}

/// Re-hash the whole file and check every object (used by `verify`).
pub fn verify_pack_file(path: &Path, crypto: Arc<RepoCrypto>) -> Result<PackReport> {
    let mut hasher = blake3::Hasher::new();
    let mut file = File::open(path)?;
    io::copy(&mut file, &mut hasher)?;
    let name = pack_name(path);
    let name_matches = hasher.finalize().to_hex().as_str() == name;

    let reader = PackReader::open(path, crypto)?;
    let bad_entries = reader
        .entries()
        .iter()
        .filter_map(|entry| match reader.read(entry) {
            Ok(_) => None,
            Err(StoreError::Corrupt { reason, .. }) => Some((entry.id, reason)),
            Err(other) => Some((entry.id, other.to_string())),
        })
        .collect();
    Ok(PackReport {
        pack: name,
        name_matches,
        entries: reader.entries().len(),
        bad_entries,
    })
}

#[cfg(test)]
mod tests;

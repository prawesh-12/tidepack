use crate::encode::{Decode, DecodeError, Encode, Reader, Writer};
use crate::ids::ObjectId;

const TREE_MAGIC: &[u8; 4] = b"TPT1";

/// One entry in a folder listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    File {
        name: Vec<u8>,
        perm: u32,
        mtime_sec: i64,
        mtime_nsec: u32,
        size: u64,
        chunks: Vec<ObjectId>,
    },
    Symlink {
        name: Vec<u8>,
        target: Vec<u8>,
    },
    Dir {
        name: Vec<u8>,
        perm: u32,
        tree: ObjectId,
    },
}

impl Entry {
    pub fn name(&self) -> &[u8] {
        match self {
            Self::File { name, .. } | Self::Symlink { name, .. } | Self::Dir { name, .. } => name,
        }
    }
}

/// A folder listing, always sorted by name bytes and free of duplicates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    entries: Vec<Entry>,
}

impl Tree {
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Builds a [`Tree`], sorting by raw name bytes and rejecting duplicates and
/// names that cannot exist on a filesystem.
#[derive(Debug, Default)]
pub struct TreeBuilder {
    entries: Vec<Entry>,
}

impl TreeBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an entry, applying every rule the decoder applies, so a built tree
    /// always decodes.
    pub fn add(&mut self, entry: Entry) -> Result<(), DecodeError> {
        validate_entry(&entry)?;
        self.entries.push(entry);
        Ok(())
    }

    pub fn build(mut self) -> Result<Tree, DecodeError> {
        self.entries
            .sort_by(|left, right| left.name().cmp(right.name()));
        for pair in self.entries.windows(2) {
            if pair[0].name() == pair[1].name() {
                return Err(DecodeError::UnsortedOrDuplicateName);
            }
        }
        Ok(Tree {
            entries: self.entries,
        })
    }
}

fn validate_name(name: &[u8]) -> Result<(), DecodeError> {
    let valid = (1..=255).contains(&name.len())
        && !name.contains(&0)
        && !name.contains(&b'/')
        && name != b"."
        && name != b"..";
    if valid {
        Ok(())
    } else {
        Err(DecodeError::InvalidName)
    }
}

const MAX_PERM: u32 = 0o777;
const MAX_TARGET: usize = 4096;

fn validate_entry(entry: &Entry) -> Result<(), DecodeError> {
    validate_name(entry.name())?;
    match entry {
        Entry::File {
            perm, mtime_nsec, ..
        } => {
            validate_perm(*perm)?;
            if *mtime_nsec > 999_999_999 {
                return Err(DecodeError::NsecOutOfRange);
            }
        }
        Entry::Symlink { target, .. } => {
            if target.is_empty() {
                return Err(DecodeError::EmptyTarget);
            }
            if target.len() > MAX_TARGET {
                return Err(DecodeError::TargetTooLong);
            }
        }
        Entry::Dir { perm, .. } => validate_perm(*perm)?,
    }
    Ok(())
}

// setuid, setgid and sticky bits are never stored, so a tree carrying them was
// not written by Tidepack and must not reach a restore.
fn validate_perm(perm: u32) -> Result<(), DecodeError> {
    if perm > MAX_PERM {
        Err(DecodeError::BadPerm(perm))
    } else {
        Ok(())
    }
}

impl Encode for Tree {
    const KIND: crate::ObjectKind = crate::ObjectKind::Tree;

    fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.put_raw(TREE_MAGIC);
        writer.put_u32(self.entries.len() as u32);
        for entry in &self.entries {
            entry.encode_into(&mut writer);
        }
        writer.into_inner()
    }
}

impl Entry {
    fn encode_into(&self, writer: &mut Writer) {
        match self {
            Self::File {
                name,
                perm,
                mtime_sec,
                mtime_nsec,
                size,
                chunks,
            } => {
                writer.put_u8(1);
                writer.put_bytes16(name);
                writer.put_u32(*perm);
                writer.put_i64(*mtime_sec);
                writer.put_u32(*mtime_nsec);
                writer.put_u64(*size);
                writer.put_u32(chunks.len() as u32);
                for chunk in chunks {
                    writer.put_id(*chunk);
                }
            }
            Self::Symlink { name, target } => {
                writer.put_u8(2);
                writer.put_bytes16(name);
                writer.put_bytes32(target);
            }
            Self::Dir { name, perm, tree } => {
                writer.put_u8(3);
                writer.put_bytes16(name);
                writer.put_u32(*perm);
                writer.put_id(*tree);
            }
        }
    }
}

impl Decode for Tree {
    fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(bytes);
        if reader.take_exact(4)? != TREE_MAGIC {
            return Err(DecodeError::BadMagic);
        }
        let count = reader.u32()? as usize;
        // Each entry is at least four bytes, so this bounds allocation by input.
        if count > reader.remaining() / 4 {
            return Err(DecodeError::Truncated);
        }
        let mut entries = Vec::with_capacity(count);
        let mut previous: Option<Vec<u8>> = None;
        for _ in 0..count {
            let entry = decode_entry(&mut reader)?;
            if let Some(previous) = &previous
                && previous.as_slice() >= entry.name()
            {
                return Err(DecodeError::UnsortedOrDuplicateName);
            }
            previous = Some(entry.name().to_vec());
            entries.push(entry);
        }
        reader.finish()?;
        Ok(Self { entries })
    }
}

fn decode_entry(reader: &mut Reader<'_>) -> Result<Entry, DecodeError> {
    let kind = reader.u8()?;
    let name = reader.bytes16()?.to_vec();
    validate_name(&name)?;
    let entry = match kind {
        1 => {
            let perm = reader.u32()?;
            let mtime_sec = reader.i64()?;
            let mtime_nsec = reader.u32()?;
            let size = reader.u64()?;
            let nchunks = reader.u32()? as usize;
            if nchunks > reader.remaining() / 32 {
                return Err(DecodeError::Truncated);
            }
            let mut chunks = Vec::with_capacity(nchunks);
            for _ in 0..nchunks {
                chunks.push(reader.id()?);
            }
            Entry::File {
                name,
                perm,
                mtime_sec,
                mtime_nsec,
                size,
                chunks,
            }
        }
        2 => Entry::Symlink {
            name,
            target: reader.bytes32()?.to_vec(),
        },
        3 => {
            let perm = reader.u32()?;
            let tree = reader.id()?;
            Entry::Dir { name, perm, tree }
        }
        other => return Err(DecodeError::BadKind(other)),
    };
    validate_entry(&entry)?;
    Ok(entry)
}

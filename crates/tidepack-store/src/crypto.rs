use std::io;

use chacha20poly1305::aead::{Aead, Generate, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use thiserror::Error;
use tidepack_chunk::{Compression, MAX_META_OBJECT, params::MAX_LEN};
use tidepack_core::ObjectKind;

use crate::keys::{RepoId, RepoKeys};

const OBJECT_AAD: &[u8] = b"tidepack object v1";
const FOOTER_AAD: &[u8] = b"tidepack pack footer v1";
const RECORD_AAD: &[u8] = b"tidepack record v1";

const OBJECT_HEADER: usize = 9;

/// Padmé (PURBs paper, §4): round `l` up so only its top ~log2(log2(l)) bits
/// can vary. Results are powers-of-two aligned buckets.
pub fn padme(l: u64) -> u64 {
    if l < 2 {
        return l;
    }
    let e = 63 - u64::from(l.leading_zeros());
    let s = 64 - u64::from(e.leading_zeros());
    let mask = (1u64 << (e - s)) - 1;
    (l + mask) & !mask
}

/// The repository id and its keys: everything needed to seal and open.
#[derive(Debug)]
pub struct RepoCrypto {
    pub repo_id: RepoId,
    pub keys: RepoKeys,
}

/// A decrypted object payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedObject {
    pub compression: Compression,
    pub raw_len: usize,
    pub data: Vec<u8>,
}

/// Seal a chunk, tree or snapshot. The compression flag and raw length travel
/// inside the authenticated ciphertext.
pub fn seal_object(
    keys: &RepoKeys,
    repo_id: RepoId,
    id: &tidepack_core::ObjectId,
    kind: ObjectKind,
    compression: Compression,
    raw_len: u32,
    data: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut inner = Vec::with_capacity(padme((OBJECT_HEADER + data.len()) as u64) as usize);
    inner.push(compression as u8);
    inner.extend_from_slice(&raw_len.to_le_bytes());
    inner.extend_from_slice(&(data.len() as u32).to_le_bytes());
    inner.extend_from_slice(data);
    inner.resize(padme((OBJECT_HEADER + data.len()) as u64) as usize, 0);

    let mut aad = Vec::with_capacity(OBJECT_AAD.len() + 16 + 32 + 1);
    aad.extend_from_slice(OBJECT_AAD);
    aad.extend_from_slice(repo_id.as_bytes());
    aad.extend_from_slice(id.as_bytes());
    aad.push(kind as u8);

    seal(keys.object_key(), &aad, &inner)
}

/// Open an object, checking the tag, lengths, padding and compression flag.
pub fn open_object(
    keys: &RepoKeys,
    repo_id: RepoId,
    id: &tidepack_core::ObjectId,
    kind: ObjectKind,
    stored: &[u8],
) -> Result<OpenedObject, CryptoError> {
    let mut aad = Vec::with_capacity(OBJECT_AAD.len() + 16 + 32 + 1);
    aad.extend_from_slice(OBJECT_AAD);
    aad.extend_from_slice(repo_id.as_bytes());
    aad.extend_from_slice(id.as_bytes());
    aad.push(kind as u8);

    let inner = open(keys.object_key(), &aad, stored)?;
    if inner.len() < OBJECT_HEADER {
        return Err(CryptoError::Corrupt("object header is truncated"));
    }
    let raw_len = u32::from_le_bytes([inner[1], inner[2], inner[3], inner[4]]) as usize;
    let data_len = u32::from_le_bytes([inner[5], inner[6], inner[7], inner[8]]) as usize;
    if data_len > inner.len() - OBJECT_HEADER {
        return Err(CryptoError::Corrupt(
            "declared data length exceeds the object",
        ));
    }
    let padding = &inner[OBJECT_HEADER + data_len..];
    if padding.iter().any(|byte| *byte != 0) {
        return Err(CryptoError::Corrupt("object padding is not zero"));
    }
    if inner.len() as u64 != padme((OBJECT_HEADER + data_len) as u64) {
        return Err(CryptoError::Corrupt(
            "object length is not the padded length",
        ));
    }
    let compression = match inner[0] {
        0 => Compression::None,
        1 => Compression::Zstd,
        _ => return Err(CryptoError::Corrupt("unknown compression flag")),
    };
    let cap = cap_for(kind);
    if raw_len > cap {
        return Err(CryptoError::RawLenOverCap { raw_len, cap });
    }
    Ok(OpenedObject {
        compression,
        raw_len,
        data: inner[OBJECT_HEADER..OBJECT_HEADER + data_len].to_vec(),
    })
}

fn cap_for(kind: ObjectKind) -> usize {
    match kind {
        ObjectKind::Chunk => MAX_LEN as usize,
        ObjectKind::Tree | ObjectKind::Snapshot => MAX_META_OBJECT,
    }
}

/// Seal a pack footer. The plaintext starts with its own entry count, so the
/// zero padding can be stripped by the pack parser.
pub fn seal_footer(
    keys: &RepoKeys,
    repo_id: RepoId,
    pack_header: [u8; 8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut inner = plaintext.to_vec();
    inner.resize(padme(plaintext.len() as u64) as usize, 0);

    let mut aad = Vec::with_capacity(FOOTER_AAD.len() + 16 + 8);
    aad.extend_from_slice(FOOTER_AAD);
    aad.extend_from_slice(repo_id.as_bytes());
    aad.extend_from_slice(&pack_header);

    seal(keys.footer_key(), &aad, &inner)
}

/// Open a pack footer and return its padded plaintext.
pub fn open_footer(
    keys: &RepoKeys,
    repo_id: RepoId,
    pack_header: [u8; 8],
    stored: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut aad = Vec::with_capacity(FOOTER_AAD.len() + 16 + 8);
    aad.extend_from_slice(FOOTER_AAD);
    aad.extend_from_slice(repo_id.as_bytes());
    aad.extend_from_slice(&pack_header);
    open(keys.footer_key(), &aad, stored)
}

/// Seal a small metadata record (ref state, repository config).
pub fn seal_record(
    keys: &RepoKeys,
    repo_id: RepoId,
    record_type: u8,
    context: &[u8],
    body: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let body_len = body.len() as u32;
    let inner_len = padme((5 + body.len()) as u64) as usize;
    let mut inner = Vec::with_capacity(inner_len);
    inner.push(record_type);
    inner.extend_from_slice(&body_len.to_le_bytes());
    inner.extend_from_slice(body);
    inner.resize(inner_len, 0);

    let mut aad = Vec::with_capacity(RECORD_AAD.len() + 16 + 1 + context.len());
    aad.extend_from_slice(RECORD_AAD);
    aad.extend_from_slice(repo_id.as_bytes());
    aad.push(record_type);
    aad.extend_from_slice(context);

    seal(keys.record_key(), &aad, &inner)
}

/// Open a record. The caller supplies the record type and context; wrong ones
/// fail authentication rather than returning someone else's body.
pub fn open_record(
    keys: &RepoKeys,
    repo_id: RepoId,
    record_type: u8,
    context: &[u8],
    stored: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut aad = Vec::with_capacity(RECORD_AAD.len() + 16 + 1 + context.len());
    aad.extend_from_slice(RECORD_AAD);
    aad.extend_from_slice(repo_id.as_bytes());
    aad.push(record_type);
    aad.extend_from_slice(context);

    let inner = open(keys.record_key(), &aad, stored)?;
    if inner.len() < 5 {
        return Err(CryptoError::Corrupt("record header is truncated"));
    }
    if inner[0] != record_type {
        return Err(CryptoError::Corrupt("record type mismatch"));
    }
    let body_len = u32::from_le_bytes([inner[1], inner[2], inner[3], inner[4]]) as usize;
    if body_len > inner.len() - 5 {
        return Err(CryptoError::Corrupt(
            "declared record length exceeds the record",
        ));
    }
    if inner[5 + body_len..].iter().any(|byte| *byte != 0) {
        return Err(CryptoError::Corrupt("record padding is not zero"));
    }
    if inner.len() as u64 != padme((5 + body_len) as u64) {
        return Err(CryptoError::Corrupt(
            "record length is not the padded length",
        ));
    }
    Ok(inner[5..5 + body_len].to_vec())
}

/// Disable core dumps and, on Linux, make the process non-dumpable before any
/// key is loaded.
pub fn harden_process() -> Result<(), CryptoError> {
    rustix::process::setrlimit(
        rustix::process::Resource::Core,
        rustix::process::Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    )
    .map_err(|error| CryptoError::Hardening(error.to_string()))?;

    #[cfg(target_os = "linux")]
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        .map_err(|error| CryptoError::Hardening(error.to_string()))?;

    Ok(())
}

fn seal(key: &[u8; 32], aad: &[u8], inner: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| CryptoError::Cipher)?;
    let nonce = XNonce::generate();
    let ciphertext = cipher
        .encrypt(&nonce, Payload { msg: inner, aad })
        .map_err(|_| CryptoError::Cipher)?;
    let mut stored = Vec::with_capacity(nonce.len() + ciphertext.len());
    stored.extend_from_slice(&nonce);
    stored.extend_from_slice(&ciphertext);
    Ok(stored)
}

fn open(key: &[u8; 32], aad: &[u8], stored: &[u8]) -> Result<Vec<u8>, CryptoError> {
    if stored.len() < 24 + 16 {
        return Err(CryptoError::Authentication);
    }
    let (nonce, ciphertext) = stored.split_at(24);
    let nonce = XNonce::try_from(nonce).map_err(|_| CryptoError::Authentication)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| CryptoError::Cipher)?;
    cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| CryptoError::Authentication)
}

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("authentication failed")]
    Authentication,
    #[error("cipher failure")]
    Cipher,
    #[error("corrupt object: {0}")]
    Corrupt(&'static str),
    #[error("object raw length {raw_len} exceeds the {cap}-byte cap")]
    RawLenOverCap { raw_len: usize, cap: usize },
    #[error("process hardening failed: {0}")]
    Hardening(String),
    #[error("io: {0}")]
    Io(#[from] io::Error),
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::process::Command;

    use super::*;
    use crate::keys::{MasterKey, RepoId, RepoKeys};
    use tidepack_core::ObjectId;

    fn keys() -> RepoKeys {
        RepoKeys::derive(&MasterKey::from_bytes(
            [0x11; 32],
            tidepack_core::IdVersion::KindV2,
        ))
        .unwrap()
    }

    fn repo() -> RepoId {
        RepoId::from_bytes([0x22; 16])
    }

    fn id() -> ObjectId {
        ObjectId::from_bytes([0x33; 32])
    }

    fn seal_raw(inner: &[u8]) -> Vec<u8> {
        let mut aad = OBJECT_AAD.to_vec();
        aad.extend_from_slice(repo().as_bytes());
        aad.extend_from_slice(id().as_bytes());
        aad.push(ObjectKind::Chunk as u8);
        seal(keys().object_key(), &aad, inner).unwrap()
    }

    fn object_inner(
        compression: u8,
        raw_len: u32,
        data_len: u32,
        body: &[u8],
        pad_to: usize,
    ) -> Vec<u8> {
        let mut inner = vec![compression];
        inner.extend_from_slice(&raw_len.to_le_bytes());
        inner.extend_from_slice(&data_len.to_le_bytes());
        inner.extend_from_slice(body);
        inner.resize(pad_to, 0);
        inner
    }

    #[test]
    fn padme_table() {
        let table = [
            (0, 0),
            (1, 1),
            (2, 2),
            (9, 10),
            (100, 104),
            (1000, 1024),
            (1_048_577, 1_081_344),
        ];
        for (input, expected) in table {
            assert_eq!(padme(input), expected, "padme({input})");
        }

        for l in 2..=2_000_000u64 {
            let padded = padme(l);
            assert!(padded >= l);
            let overhead = (padded - l) as f64 / l as f64;
            assert!(
                overhead <= 0.12,
                "padme({l}) = {padded} is {:.2}% larger",
                overhead * 100.0
            );

            let e = 63 - u64::from(l.leading_zeros());
            let s = 64 - u64::from(e.leading_zeros());
            let mask = (1u64 << (e - s)) - 1;
            assert_eq!(padded & mask, 0, "padme({l}) has nonzero low bits");
        }
    }

    #[test]
    fn object_roundtrip() {
        let keys = keys();
        let data = b"a small object";
        let stored = seal_object(
            &keys,
            repo(),
            &id(),
            ObjectKind::Tree,
            Compression::Zstd,
            data.len() as u32,
            data,
        )
        .unwrap();
        let opened = open_object(&keys, repo(), &id(), ObjectKind::Tree, &stored).unwrap();
        assert_eq!(
            opened,
            OpenedObject {
                compression: Compression::Zstd,
                raw_len: data.len(),
                data: data.to_vec(),
            }
        );
    }

    #[test]
    fn object_tamper_table() {
        let keys = keys();
        let data = b"payload";
        let stored = seal_object(
            &keys,
            repo(),
            &id(),
            ObjectKind::Chunk,
            Compression::None,
            data.len() as u32,
            data,
        )
        .unwrap();

        let wrong_id = ObjectId::from_bytes([0x44; 32]);
        assert!(open_object(&keys, repo(), &wrong_id, ObjectKind::Chunk, &stored).is_err());

        assert!(open_object(&keys, repo(), &id(), ObjectKind::Tree, &stored).is_err());
        assert!(
            open_object(
                &keys,
                RepoId::from_bytes([0x55; 16]),
                &id(),
                ObjectKind::Chunk,
                &stored
            )
            .is_err()
        );

        let mut flipped = stored.clone();
        flipped[30] ^= 0x01;
        assert!(matches!(
            open_object(&keys, repo(), &id(), ObjectKind::Chunk, &flipped),
            Err(CryptoError::Authentication)
        ));

        let bad_padding = seal_raw(&object_inner(0, 0, 0, b"", 10).tap_last(1));
        assert!(matches!(
            open_object(&keys, repo(), &id(), ObjectKind::Chunk, &bad_padding),
            Err(CryptoError::Corrupt(_))
        ));

        let huge_data_len = seal_raw(&object_inner(0, 0, 100, b"", 10));
        assert!(matches!(
            open_object(&keys, repo(), &id(), ObjectKind::Chunk, &huge_data_len),
            Err(CryptoError::Corrupt(_))
        ));

        let over_cap = seal_raw(&object_inner(0, MAX_LEN + 1, 0, b"", 10));
        assert!(matches!(
            open_object(&keys, repo(), &id(), ObjectKind::Chunk, &over_cap),
            Err(CryptoError::RawLenOverCap { .. })
        ));

        let bad_compression = seal_raw(&object_inner(9, 0, 0, b"", 10));
        assert!(matches!(
            open_object(&keys, repo(), &id(), ObjectKind::Chunk, &bad_compression),
            Err(CryptoError::Corrupt(_))
        ));

        let short = seal_raw(&object_inner(0, 0, 0, b"", 9));
        assert!(matches!(
            open_object(&keys, repo(), &id(), ObjectKind::Chunk, &short),
            Err(CryptoError::Corrupt(_))
        ));
    }

    trait TapLast {
        fn tap_last(self, value: u8) -> Self;
    }

    impl TapLast for Vec<u8> {
        fn tap_last(mut self, value: u8) -> Self {
            if let Some(last) = self.last_mut() {
                *last = value;
            }
            self
        }
    }

    #[test]
    fn stored_len_is_padded() {
        let keys = keys();
        let first = seal_object(
            &keys,
            repo(),
            &id(),
            ObjectKind::Chunk,
            Compression::None,
            1000,
            &vec![0x5a; 1000],
        )
        .unwrap();
        let second = seal_object(
            &keys,
            repo(),
            &id(),
            ObjectKind::Chunk,
            Compression::None,
            1007,
            &vec![0x5a; 1007],
        )
        .unwrap();
        assert_eq!(first.len(), second.len());
        assert_eq!(first.len(), 24 + 16 + 1024);
    }

    #[test]
    fn nonces_are_unique() {
        let keys = keys();
        let mut seen = HashSet::new();
        for _ in 0..10_000 {
            let stored = seal_object(
                &keys,
                repo(),
                &id(),
                ObjectKind::Chunk,
                Compression::None,
                0,
                b"",
            )
            .unwrap();
            let nonce: [u8; 24] = stored[..24].try_into().unwrap();
            assert!(seen.insert(nonce), "nonce reused");
        }
    }

    #[test]
    fn footer_roundtrip() {
        let keys = keys();
        let plaintext = b"footer entries live here";
        let header = [0xaa; 8];
        let stored = seal_footer(&keys, repo(), header, plaintext).unwrap();
        let opened = open_footer(&keys, repo(), header, &stored).unwrap();
        assert_eq!(&opened[..plaintext.len()], plaintext);
        assert!(opened[plaintext.len()..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn footer_wrong_header_fails() {
        let keys = keys();
        let stored = seal_footer(&keys, repo(), [0xaa; 8], b"footer").unwrap();
        assert!(matches!(
            open_footer(&keys, repo(), [0xbb; 8], &stored),
            Err(CryptoError::Authentication)
        ));
    }

    #[test]
    fn record_roundtrip() {
        let keys = keys();
        let body = b"{\"ref\":\"main\"}";
        let stored = seal_record(&keys, repo(), 1, b"refs/hidden", body).unwrap();
        assert_eq!(
            open_record(&keys, repo(), 1, b"refs/hidden", &stored).unwrap(),
            body
        );
    }

    #[test]
    fn record_wrong_context_fails() {
        let keys = keys();
        let stored = seal_record(&keys, repo(), 1, b"refs/one", b"body").unwrap();
        assert!(matches!(
            open_record(&keys, repo(), 1, b"refs/two", &stored),
            Err(CryptoError::Authentication)
        ));
        assert!(matches!(
            open_record(&keys, repo(), 2, b"refs/one", &stored),
            Err(CryptoError::Authentication)
        ));
    }

    #[test]
    fn harden_sets_core_limit_zero() {
        harden_process().unwrap();
        let limit = rustix::process::getrlimit(rustix::process::Resource::Core);
        assert_eq!(limit.current, Some(0));

        let output = Command::new("sh")
            .arg("-c")
            .arg("ulimit -c")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "0");
    }
}

//! Fuzz sealed-object opening (kind byte + id + stored bytes come
//! from the input; keys are the fixed test keys).
#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use tidepack_core::{ObjectId, ObjectKind};
use tidepack_store::{MasterKey, RepoCrypto, RepoId, RepoKeys, open_verified};

fn crypto() -> &'static RepoCrypto {
    static CRYPTO: OnceLock<RepoCrypto> = OnceLock::new();
    CRYPTO.get_or_init(|| RepoCrypto {
        repo_id: RepoId::from_bytes([0x11; 16]),
        keys: RepoKeys::derive(&MasterKey::from_bytes(
            [0x11; 32],
            tidepack_core::IdVersion::KindV2,
        ))
        .expect("fixed test keys"),
    })
}

fuzz_target!(|data: &[u8]| {
    let Some((&kind_byte, rest)) = data.split_first() else {
        return;
    };
    let kind = match kind_byte % 3 {
        0 => ObjectKind::Chunk,
        1 => ObjectKind::Tree,
        _ => ObjectKind::Snapshot,
    };
    let mut id_bytes = [0u8; 32];
    let take = rest.len().min(32);
    id_bytes[..take].copy_from_slice(&rest[..take]);
    let stored = if rest.len() > 32 { &rest[32..] } else { &[][..] };
    let _ = open_verified(crypto(), ObjectId(id_bytes), kind, stored);
});

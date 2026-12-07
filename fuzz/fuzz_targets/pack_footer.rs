//! Fuzz remote footer opening (header + sealed footer from a remote;
//! the claimed pack size is derived from the input length).
#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use tidepack_store::{MasterKey, PackId, RepoCrypto, RepoId, RepoKeys, open_remote_footer};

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
    let pack = PackId([0x22; 32]);
    let size = data.len() as u64 * 2;
    let _ = open_remote_footer(crypto(), &pack, size, data);
});

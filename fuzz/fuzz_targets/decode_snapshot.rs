//! Fuzz the snapshot object decoder (remote/stored bytes).
#![no_main]

use libfuzzer_sys::fuzz_target;
use tidepack_core::{Decode, Snapshot};

fuzz_target!(|data: &[u8]| {
    let _ = Snapshot::decode(data);
});

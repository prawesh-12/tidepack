//! Fuzz the tree object decoder (remote/stored bytes).
#![no_main]

use libfuzzer_sys::fuzz_target;
use tidepack_core::{Decode, Tree};

fuzz_target!(|data: &[u8]| {
    let _ = Tree::decode(data);
});

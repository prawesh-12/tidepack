//! Fuzz agent-session manifest decoding and kind parsing
//! (session metadata crosses machines verbatim).
#![no_main]

use libfuzzer_sys::fuzz_target;
use tidepack_agents::{AgentKind, Manifest};

fuzz_target!(|data: &[u8]| {
    if let Ok(manifest) = Manifest::from_bytes(data) {
        std::hint::black_box(manifest.to_bytes());
    }
    let text = String::from_utf8_lossy(data);
    let _ = AgentKind::parse(&text);
});

//! Fuzz wire frame reading (a remote controls every byte).
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use tidepack_transport::frame::read_frame;

fuzz_target!(|data: &[u8]| {
    let mut cursor = Cursor::new(data);
    // Bounded: a hostile stream of tiny frames could otherwise loop
    // the fuzzer for a long time on one input.
    for _ in 0..16 {
        match read_frame(&mut cursor) {
            Ok(Some(frame)) => {
                std::hint::black_box((frame.header.len(), frame.body.len()));
            }
            _ => break,
        }
    }
});

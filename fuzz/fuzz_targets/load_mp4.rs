//! Any byte string given as a rendition file must be rejected or segmented, never panic.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(src) = seseragi::source::parse(bytes::Bytes::copy_from_slice(data)) {
        let _ = seseragi::library::build_video("fuzz", 2.0, &["r"], vec![src]);
    }
});

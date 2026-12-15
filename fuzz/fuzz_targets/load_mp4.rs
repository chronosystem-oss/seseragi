/*
 * seseragi
 * load_mp4.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Any byte string given as a rendition file must be rejected or segmented, never panic.
#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use seseragi::library::{Residency, build_video};
use seseragi::source::{ReadAt, parse};

fuzz_target!(|data: &[u8]| {
    let file = bytes::Bytes::copy_from_slice(data);
    if let Ok(src) = parse(file.clone()) {
        let reader: Arc<dyn ReadAt> = Arc::new(file);
        if let Ok(v) = build_video("fuzz", 2.0, &["r"], vec![(src, reader)], Residency::Lazy) {
            let _ = v.renditions[0].build_segment(0);
        }
    }
});

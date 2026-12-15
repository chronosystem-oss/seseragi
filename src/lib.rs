/*
 * seseragi
 * lib.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! seseragi: adaptive HLS (CMAF / fMP4) from pre-encoded MP4 renditions held in memory.
//!
//! The server never encodes or decodes video. It reads each rendition's sample tables, cuts at
//! keyframes shared by all renditions and rewrites the samples into fragmented MP4.
#![forbid(unsafe_code)]

pub mod align;
pub mod cache;
pub mod codec;
pub mod config;
pub mod fmp4;
pub mod library;
pub mod memlimit;
pub mod metrics;
pub mod net;
pub mod pressure;
pub mod range;
pub mod reload;
pub mod rss;
pub mod select;
pub mod server;
pub mod source;

#[cfg(test)]
pub(crate) mod test_util {
    use bytes::Bytes;

    pub fn fixture(name: &str) -> Bytes {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        Bytes::from(std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
    }

    /// A fixture with its `moov` changed by `edit`. Chunk offsets are moved by the change in
    /// `moov` size when `moov` comes before the media data, so they still point at the samples.
    pub fn craft(name: &str, edit: impl FnOnce(&mut mp4_atom::Moov)) -> Bytes {
        use mp4_atom::{Decode, Encode};
        let data = fixture(name);
        let start = (0..data.len() - 8)
            .find(|&i| &data[i + 4..i + 8] == b"moov")
            .expect("moov");
        let len = u32::from_be_bytes(data[start..start + 4].try_into().unwrap()) as usize;
        let mut moov = mp4_atom::Moov::decode(&mut &data[start..start + len]).unwrap();
        edit(&mut moov);
        let mut out = Vec::new();
        moov.encode(&mut out).unwrap();
        let delta = out.len() as i64 - len as i64;
        if delta != 0 {
            for t in &mut moov.trak {
                if let Some(stco) = &mut t.mdia.minf.stbl.stco {
                    for o in &mut stco.entries {
                        if *o as usize > start {
                            *o = (i64::from(*o) + delta) as u32;
                        }
                    }
                }
            }
            out.clear();
            moov.encode(&mut out).unwrap();
        }
        let mut file = data[..start].to_vec();
        file.extend_from_slice(&out);
        file.extend_from_slice(&data[start + len..]);
        Bytes::from(file)
    }
}

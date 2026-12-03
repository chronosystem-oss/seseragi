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
}

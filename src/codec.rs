/*
 * seseragi
 * codec.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! RFC 6381 `CODECS` strings from the sample entries. Only the boxes are read; no bitstream.

use mp4_atom::{Av1c, Avcc, Codec, Hvcc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoInfo {
    pub codecs: String,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInfo {
    pub codecs: String,
}

pub fn video_info(codec: &Codec) -> Result<VideoInfo, String> {
    let (codecs, visual) = match codec {
        Codec::Avc1(c) => (avc("avc1", &c.avcc), &c.visual),
        Codec::Avc3(c) => (avc("avc3", &c.avcc), &c.visual),
        Codec::Hvc1(c) => (hevc("hvc1", &c.hvcc), &c.visual),
        Codec::Hev1(c) => (hevc("hev1", &c.hvcc), &c.visual),
        Codec::Av01(c) => (av1(&c.av1c), &c.visual),
        other => {
            return Err(format!(
                "unsupported video codec {} (H.264, HEVC or AV1 only)",
                fourcc(other)
            ));
        }
    };
    if visual.width == 0 || visual.height == 0 {
        return Err("video sample entry has no width or height".into());
    }
    Ok(VideoInfo {
        codecs,
        width: visual.width,
        height: visual.height,
    })
}

pub fn audio_info(codec: &Codec) -> Result<AudioInfo, String> {
    let codecs = match codec {
        Codec::Mp4a(m) => {
            let dc = &m.esds.es_desc.dec_config;
            if dc.object_type_indication != 0x40 {
                return Err(format!(
                    "unsupported mp4a object type 0x{:02x} (AAC only)",
                    dc.object_type_indication
                ));
            }
            let aot = dc.dec_specific.as_ref().map_or(2, |d| d.profile);
            format!("mp4a.40.{aot}")
        }
        Codec::Opus(_) => "Opus".to_string(),
        other => {
            return Err(format!(
                "unsupported audio codec {} (AAC or Opus only)",
                fourcc(other)
            ));
        }
    };
    Ok(AudioInfo { codecs })
}

fn fourcc(codec: &Codec) -> String {
    match codec {
        Codec::Unknown(k, _) => k.to_string(),
        other => format!("{other:?}")
            .split('(')
            .next()
            .unwrap_or("?")
            .to_lowercase(),
    }
}

fn avc(entry: &str, c: &Avcc) -> String {
    format!(
        "{entry}.{:02x}{:02x}{:02x}",
        c.avc_profile_indication, c.profile_compatibility, c.avc_level_indication
    )
}

/// ISO/IEC 14496-15 Annex E.3.
fn hevc(entry: &str, c: &Hvcc) -> String {
    let space = match c.general_profile_space {
        1 => "A",
        2 => "B",
        3 => "C",
        _ => "",
    };
    let compat = u32::from_be_bytes(c.general_profile_compatibility_flags).reverse_bits();
    let tier = if c.general_tier_flag { 'H' } else { 'L' };
    let mut s = format!(
        "{entry}.{space}{}.{compat:X}.{tier}{}",
        c.general_profile_idc, c.general_level_idc
    );
    let flags = &c.general_constraint_indicator_flags;
    let used = flags.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    for b in &flags[..used] {
        s.push_str(&format!(".{b:02X}"));
    }
    s
}

/// AV1 Codec ISO Media File Format Binding, "Codecs Parameter String".
fn av1(c: &Av1c) -> String {
    let depth = match (c.high_bitdepth, c.twelve_bit) {
        (true, true) => 12,
        (true, false) => 10,
        _ => 8,
    };
    let tier = if c.seq_tier_0 { 'H' } else { 'M' };
    format!("av01.{}.{:02}{tier}.{depth:02}", c.seq_profile, c.seq_level_idx_0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::parse;
    use crate::test_util::fixture;

    #[test]
    fn avc_string() {
        let c = Avcc {
            avc_profile_indication: 0x64,
            profile_compatibility: 0,
            avc_level_indication: 0x2a,
            ..Default::default()
        };
        assert_eq!(avc("avc1", &c), "avc1.64002a");
    }

    #[test]
    fn hevc_main_string() {
        let c = Hvcc {
            general_profile_idc: 1,
            general_profile_compatibility_flags: [0x60, 0, 0, 0],
            general_level_idc: 93,
            general_constraint_indicator_flags: [0xb0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert_eq!(hevc("hvc1", &c), "hvc1.1.6.L93.B0");
        let c = Hvcc {
            general_profile_idc: 2,
            general_profile_compatibility_flags: [0x20, 0, 0, 0],
            general_tier_flag: true,
            general_level_idc: 120,
            ..c
        };
        assert_eq!(hevc("hev1", &c), "hev1.2.4.H120.B0");
    }

    #[test]
    fn av1_string() {
        let c = Av1c {
            seq_profile: 0,
            seq_level_idx_0: 8,
            ..Default::default()
        };
        assert_eq!(av1(&c), "av01.0.08M.08");
        let c = Av1c {
            seq_level_idx_0: 13,
            high_bitdepth: true,
            ..c
        };
        assert_eq!(av1(&c), "av01.0.13M.10");
    }

    #[test]
    fn fixtures() {
        let v = |f| parse(fixture(f)).unwrap().video_info.codecs;
        assert!(v("aligned-180-h264.mp4").starts_with("avc1.64"));
        assert!(
            v("aligned-180-hevc.mp4").starts_with("hvc1.1.6.L"),
            "{}",
            v("aligned-180-hevc.mp4")
        );
        assert!(
            v("aligned-180-av1.mp4").starts_with("av01.0."),
            "{}",
            v("aligned-180-av1.mp4")
        );
    }
}

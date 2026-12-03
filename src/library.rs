//! Builds every video at startup: parse, validate, cut, write segments and playlists.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use m3u8_rs::{MasterPlaylist, MediaPlaylist, MediaPlaylistType, MediaSegment, Resolution, VariantStream};
use sha2::{Digest, Sha256};

use crate::align;
use crate::config::VideoPlan;
use crate::fmp4::{self, Run};
use crate::source::{self, Source};

/// Immutable bytes with the content hash used in its URL and ETag.
#[derive(Debug, Clone)]
pub struct Asset {
    pub hash: String,
    pub data: Bytes,
}

impl Asset {
    pub fn new(data: Bytes) -> Self {
        Self {
            hash: content_hash(&data),
            data,
        }
    }
}

/// First 64 bits of SHA-256, hex: short for URLs, ample against accidental collision.
pub fn content_hash(data: &[u8]) -> String {
    let d = Sha256::digest(data);
    d[..8].iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug)]
pub struct Rendition {
    pub name: String,
    pub codecs: String,
    pub width: u16,
    pub height: u16,
    pub frame_rate: f64,
    pub bandwidth: u64,
    pub average_bandwidth: u64,
    pub init: Asset,
    pub segments: Vec<Asset>,
    pub durations: Vec<f64>,
    pub media: Asset,
}

#[derive(Debug)]
pub struct Video {
    pub id: String,
    pub renditions: Vec<Rendition>,
    pub master: Asset,
}

impl Video {
    pub fn rendition(&self, name: &str) -> Option<&Rendition> {
        self.renditions.iter().find(|r| r.name == name)
    }

    pub fn bytes(&self) -> usize {
        self.renditions
            .iter()
            .map(|r| r.init.data.len() + r.segments.iter().map(|s| s.data.len()).sum::<usize>())
            .sum()
    }
}

#[derive(Debug, Default)]
pub struct Library {
    pub videos: HashMap<String, Arc<Video>>,
}

impl Library {
    /// Loads every planned video; a video that fails is skipped and the reason logged.
    pub fn load(plans: &[VideoPlan]) -> Self {
        let mut videos = HashMap::new();
        for plan in plans {
            let started = std::time::Instant::now();
            match load_video(plan) {
                Ok(v) => {
                    tracing::info!(
                        id = %v.id,
                        renditions = v.renditions.len(),
                        segments = v.renditions[0].segments.len(),
                        mib = v.bytes() as f64 / 1048576.0,
                        ms = started.elapsed().as_millis() as u64,
                        "video loaded"
                    );
                    videos.insert(v.id.clone(), Arc::new(v));
                }
                Err(e) => tracing::error!(id = %plan.id, "video skipped: {e}"),
            }
        }
        Self { videos }
    }
}

pub fn load_video(plan: &VideoPlan) -> Result<Video, String> {
    // Read and parse renditions in parallel; each file is only needed until its segments exist.
    let sources: Vec<Result<Source, String>> = std::thread::scope(|s| {
        let handles: Vec<_> = plan
            .renditions
            .iter()
            .map(|(name, path)| {
                s.spawn(move || {
                    let data = std::fs::read(path)
                        .map_err(|e| format!("{name}: cannot read {}: {e}", path.display()))?;
                    source::parse(Bytes::from(data)).map_err(|e| format!("{name}: {e}"))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("loader panicked".into())))
            .collect()
    });
    let sources = sources.into_iter().collect::<Result<Vec<_>, _>>()?;
    let names: Vec<&str> = plan.renditions.iter().map(|(n, _)| n.as_str()).collect();
    build_video(&plan.id, plan.segment_seconds, &names, sources)
}

pub fn build_video(id: &str, target: f64, names: &[&str], sources: Vec<Source>) -> Result<Video, String> {
    let with_audio = sources.iter().filter(|s| s.audio.is_some()).count();
    if with_audio != 0 && with_audio != sources.len() {
        return Err("some renditions have an audio track and some do not".into());
    }
    let tracks: Vec<_> = sources.iter().map(|s| &s.video).collect();
    let cuts = align::plan(names, &tracks, target)?;

    let renditions: Vec<Rendition> = std::thread::scope(|s| {
        let handles: Vec<_> = sources
            .iter()
            .zip(names)
            .zip(&cuts.0)
            .map(|((src, name), starts)| s.spawn(move || build_rendition(name, src, starts)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("segmenter panicked".into())))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .collect::<Result<_, _>>()?;
    drop(sources);

    let master = Asset::new(master_playlist(&renditions));
    Ok(Video {
        id: id.to_string(),
        renditions,
        master,
    })
}

fn build_rendition(name: &str, src: &Source, starts: &[usize]) -> Result<Rendition, String> {
    let v = &src.video;
    let total = v.duration_seconds();
    let init = Asset::new(fmp4::init_segment(src).map_err(|e| format!("{name}: init segment: {e}"))?);

    let mut segments = Vec::with_capacity(starts.len());
    let mut durations = Vec::with_capacity(starts.len());
    let mut audio_pos = 0usize;
    for (k, &start) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(v.samples.len());
        let t0 = v.seconds(v.samples[start].pts());
        let t1 = starts
            .get(k + 1)
            .map_or(total, |&n| v.seconds(v.samples[n].pts()));
        durations.push(t1 - t0);

        let mut runs = vec![Run {
            track: v,
            samples: &v.samples[start..end],
            video: true,
        }];
        if let Some((a, _)) = &src.audio {
            let a_end = if k + 1 == starts.len() {
                a.samples.len()
            } else {
                // First audio sample at or after the next cut (exact: cross-multiplied timescales).
                let cut = v.samples[end].pts().max(0) as u128 * u128::from(a.timescale);
                audio_pos
                    + a.samples[audio_pos..]
                        .partition_point(|s| u128::from(s.dts) * u128::from(v.timescale) < cut)
            };
            runs.push(Run {
                track: a,
                samples: &a.samples[audio_pos..a_end],
                video: false,
            });
            audio_pos = a_end;
        }
        let seq = u32::try_from(k + 1).map_err(|_| "too many segments")?;
        let bytes =
            fmp4::media_segment(&src.data, seq, &runs).map_err(|e| format!("{name}: segment {k}: {e}"))?;
        segments.push(Asset::new(bytes));
    }

    let bits = |a: &Asset| a.data.len() as f64 * 8.0;
    let bandwidth = segments
        .iter()
        .zip(&durations)
        .map(|(s, d)| bits(s) / d.max(1e-3))
        .fold(0.0, f64::max)
        .ceil() as u64;
    let average_bandwidth = (segments.iter().map(bits).sum::<f64>() / total.max(1e-3)).ceil() as u64;
    let frame_rate = (v.samples.len() as f64 / total.max(1e-3) * 1000.0).round() / 1000.0;
    let mut codecs = src.video_info.codecs.clone();
    if let Some((_, a)) = &src.audio {
        codecs.push(',');
        codecs.push_str(&a.codecs);
    }

    let media = Asset::new(media_playlist(&init, &segments, &durations));
    Ok(Rendition {
        name: name.to_string(),
        codecs,
        width: src.video_info.width,
        height: src.video_info.height,
        frame_rate,
        bandwidth,
        average_bandwidth,
        init,
        segments,
        durations,
        media,
    })
}

pub fn media_playlist(init: &Asset, segments: &[Asset], durations: &[f64]) -> Bytes {
    // RFC 8216 4.3.3.1: each EXTINF rounded to the nearest integer must not exceed it.
    let target = durations.iter().fold(0.0, |a: f64, &b| a.max(b)).round().max(1.0) as u64;
    let segments = segments
        .iter()
        .zip(durations)
        .enumerate()
        .map(|(n, (s, &d))| MediaSegment {
            uri: format!("{n}.{}.m4s", s.hash),
            duration: ((d * 1000.0).round() / 1000.0) as f32,
            map: (n == 0).then(|| m3u8_rs::Map {
                uri: format!("init.{}.mp4", init.hash),
                ..Default::default()
            }),
            ..Default::default()
        })
        .collect();
    let pl = MediaPlaylist {
        version: Some(7),
        target_duration: target,
        segments,
        end_list: true,
        playlist_type: Some(MediaPlaylistType::Vod),
        independent_segments: true,
        ..Default::default()
    };
    let mut out = Vec::new();
    pl.write_to(&mut out).expect("write to Vec");
    Bytes::from(out)
}

pub fn master_playlist(renditions: &[Rendition]) -> Bytes {
    let variants = renditions
        .iter()
        .map(|r| VariantStream {
            uri: format!("{}/media.m3u8", r.name),
            bandwidth: r.bandwidth,
            average_bandwidth: Some(r.average_bandwidth),
            codecs: Some(r.codecs.clone()),
            resolution: Some(Resolution {
                width: r.width.into(),
                height: r.height.into(),
            }),
            frame_rate: Some(r.frame_rate),
            ..Default::default()
        })
        .collect();
    let pl = MasterPlaylist {
        version: Some(7),
        independent_segments: true,
        variants,
        ..Default::default()
    };
    let mut out = Vec::new();
    pl.write_to(&mut out).expect("write to Vec");
    Bytes::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::fixture;

    fn video(id: &str, files: &[&str], target: f64) -> Result<Video, String> {
        let sources = files.iter().map(|f| source::parse(fixture(f)).unwrap()).collect();
        let names: Vec<&str> = files.iter().map(|f| f.trim_end_matches(".mp4")).collect();
        build_video(id, target, &names, sources)
    }

    #[test]
    fn hash_is_stable_and_short() {
        assert_eq!(content_hash(b""), "e3b0c44298fc1c14");
        assert_eq!(content_hash(b"abc").len(), 16);
    }

    #[test]
    fn builds_aligned_set() {
        let v = video(
            "demo",
            &[
                "aligned-360-h264.mp4",
                "aligned-180-h264.mp4",
                "aligned-180-av1.mp4",
                "aligned-180-hevc.mp4",
            ],
            2.0,
        )
        .unwrap();
        assert_eq!(v.renditions.len(), 4);
        for r in &v.renditions {
            assert_eq!(r.segments.len(), 4, "{}", r.name);
            assert!((r.durations.iter().sum::<f64>() - 8.0).abs() < 1e-6);
            assert_eq!(r.frame_rate, 30.0);
            assert!(r.bandwidth >= r.average_bandwidth);
        }
        let master = std::str::from_utf8(&v.master.data).unwrap();
        assert!(master.contains("#EXT-X-VERSION:7"));
        assert!(master.contains("RESOLUTION=640x360"));
        assert!(master.contains("FRAME-RATE=30"));
        assert!(master.contains("CODECS=\"av01.0."));
        assert!(master.contains("aligned-180-hevc/media.m3u8"));
    }

    #[test]
    fn target_duration_rounds_to_nearest() {
        let init = Asset::new(Bytes::from_static(b"i"));
        let segs = vec![Asset::new(Bytes::from_static(b"s")); 3];
        let text = media_playlist(&init, &segs, &[4.003, 3.878, 4.4]);
        assert!(
            std::str::from_utf8(&text)
                .unwrap()
                .contains("#EXT-X-TARGETDURATION:4\n")
        );
        let text = media_playlist(&init, &segs, &[4.6, 3.0, 0.2]);
        assert!(
            std::str::from_utf8(&text)
                .unwrap()
                .contains("#EXT-X-TARGETDURATION:5\n")
        );
    }

    #[test]
    fn media_playlist_text() {
        let v = video("demo", &["aligned-180-h264.mp4"], 2.0).unwrap();
        let r = &v.renditions[0];
        let text = std::str::from_utf8(&r.media.data).unwrap();
        let expected_head = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n";
        assert!(text.starts_with(expected_head), "{text}");
        assert!(text.contains(&format!("#EXT-X-MAP:URI=\"init.{}.mp4\"", r.init.hash)));
        assert!(text.contains(&format!("#EXTINF:2,\n0.{}.m4s\n", r.segments[0].hash)));
        assert!(text.ends_with("#EXT-X-ENDLIST\n"));
        assert_eq!(text.matches("#EXT-X-MAP").count(), 1);
    }

    #[test]
    fn audio_is_split_with_video() {
        let v = video("a", &["audio-180-h264.mp4", "audio-90-h264.mp4"], 2.0).unwrap();
        assert!(v.renditions[0].codecs.ends_with(",mp4a.40.2"));
        let a = video("a", &["audio-180-h264.mp4", "aligned-180-h264.mp4"], 2.0).unwrap_err();
        assert!(a.contains("audio"));
    }

    #[test]
    fn misaligned_is_rejected() {
        let e = video("m", &["aligned-180-h264.mp4", "misaligned-90-h264.mp4"], 2.0).unwrap_err();
        assert!(e.contains("not aligned"), "{e}");
    }
}

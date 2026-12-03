//! Builds videos: parse, validate, cut, write segments and playlists.
//!
//! Every segment is built once at load to learn its hash (it is in the URL) and size. With
//! [`Residency::Prebuilt`] the bytes are kept; with [`Residency::Lazy`] they are dropped and
//! rebuilt from the open file on request (the server caches them in a bounded LRU).

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use m3u8_rs::{MasterPlaylist, MediaPlaylist, MediaPlaylistType, MediaSegment, Resolution, VariantStream};
use sha2::{Digest, Sha256};

use crate::align;
use crate::config::VideoPlan;
use crate::fmp4::{self, Run};
use crate::source::{self, FileReader, ReadAt, Sample, Source};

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

/// Whether segment bytes stay in memory after load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Residency {
    Prebuilt,
    Lazy,
}

#[derive(Debug)]
pub struct Segment {
    pub hash: String,
    pub len: usize,
    pub duration: f64,
    /// The bytes when prebuilt.
    pub data: Option<Bytes>,
}

/// Which samples make up one segment.
#[derive(Debug, Clone)]
struct Recipe {
    video: Range<usize>,
    audio: Range<usize>,
}

#[derive(Debug)]
struct Samples {
    track_id: u32,
    samples: Vec<Sample>,
}

/// What a lazy rendition needs to rebuild a segment.
struct LazyParts {
    reader: Arc<dyn ReadAt>,
    video: Samples,
    audio: Option<Samples>,
    recipes: Vec<Recipe>,
}

impl std::fmt::Debug for LazyParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyParts")
            .field("segments", &self.recipes.len())
            .finish()
    }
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
    pub segments: Vec<Segment>,
    pub media: Asset,
    lazy: Option<LazyParts>,
}

impl Rendition {
    /// Rebuilds segment `n` from the source file and checks it against the hash from load time.
    pub fn build_segment(&self, n: usize) -> Result<Bytes, String> {
        let (Some(lazy), Some(seg)) = (&self.lazy, self.segments.get(n)) else {
            return Err(format!("{}: segment {n} cannot be rebuilt", self.name));
        };
        let bytes = segment_bytes(
            lazy.reader.as_ref(),
            &lazy.video,
            lazy.audio.as_ref(),
            &lazy.recipes[n],
            n,
        )
        .map_err(|e| format!("{}: segment {n}: {e}", self.name))?;
        if content_hash(&bytes) != seg.hash {
            return Err(format!(
                "{}: segment {n} differs from load time (source file changed; reload to pick it up)",
                self.name
            ));
        }
        Ok(bytes)
    }

    /// Bytes held for this rendition: init, playlist and prebuilt segments.
    pub fn resident_bytes(&self) -> usize {
        self.init.data.len()
            + self.media.data.len()
            + self
                .segments
                .iter()
                .filter_map(|s| s.data.as_ref())
                .map(Bytes::len)
                .sum::<usize>()
    }

    /// Total size of all segments, built or not.
    pub fn segment_bytes(&self) -> usize {
        self.segments.iter().map(|s| s.len).sum()
    }
}

/// File size and modification time, if the file can be read.
pub type FileStamp = Option<(u64, SystemTime)>;

/// Size and modification time of every input, to tell whether a video needs rebuilding.
#[derive(Debug, Clone, PartialEq)]
pub struct Fingerprint {
    segment_seconds: u64,
    files: Vec<(String, PathBuf, FileStamp)>,
}

impl Fingerprint {
    pub fn of(plan: &VideoPlan) -> Self {
        Self {
            segment_seconds: plan.segment_seconds.to_bits(),
            files: plan
                .renditions
                .iter()
                .map(|(name, path)| {
                    let meta = std::fs::metadata(path)
                        .ok()
                        .and_then(|m| Some((m.len(), m.modified().ok()?)));
                    (name.clone(), path.clone(), meta)
                })
                .collect(),
        }
    }

    pub fn total_len(&self) -> u64 {
        self.files.iter().filter_map(|f| f.2.map(|m| m.0)).sum()
    }
}

#[derive(Debug)]
pub struct Video {
    pub id: String,
    pub renditions: Vec<Rendition>,
    /// Master playlist listing every rendition.
    pub master: Asset,
    pub residency: Residency,
    pub fingerprint: Option<Fingerprint>,
}

impl Video {
    pub fn rendition(&self, name: &str) -> Option<&Rendition> {
        self.renditions.iter().find(|r| r.name == name)
    }

    /// Master playlist for a subset of renditions (indices in order).
    pub fn master_for(&self, selected: &[usize]) -> Asset {
        if selected.len() == self.renditions.len() {
            return self.master.clone();
        }
        Asset::new(master_playlist(selected.iter().map(|&i| &self.renditions[i])))
    }

    pub fn resident_bytes(&self) -> usize {
        self.master.data.len()
            + self
                .renditions
                .iter()
                .map(Rendition::resident_bytes)
                .sum::<usize>()
    }

    pub fn segment_bytes(&self) -> usize {
        self.renditions.iter().map(Rendition::segment_bytes).sum()
    }
}

#[derive(Debug, Default)]
pub struct Library {
    pub videos: HashMap<String, Arc<Video>>,
}

/// What a load did, for logs and metrics.
#[derive(Debug, Default)]
pub struct LoadReport {
    pub built: usize,
    pub reused: usize,
    /// (video id, reason). A failed video keeps its previous version when there is one.
    pub failed: Vec<(String, String)>,
}

impl Library {
    /// Loads every planned video. A video whose inputs are unchanged since `previous` is reused;
    /// one that fails keeps its version from `previous`, or is skipped. Reasons are logged.
    pub fn load(plans: &[VideoPlan], residency: Residency, previous: Option<&Library>) -> (Self, LoadReport) {
        let mut videos = HashMap::new();
        let mut report = LoadReport::default();
        for plan in plans {
            let fingerprint = Fingerprint::of(plan);
            let old = previous.and_then(|p| p.videos.get(&plan.id));
            if let Some(old) = old
                && old.residency == residency
                && old.fingerprint.as_ref() == Some(&fingerprint)
            {
                videos.insert(plan.id.clone(), old.clone());
                report.reused += 1;
                continue;
            }
            let started = std::time::Instant::now();
            match load_video(plan, residency) {
                Ok(mut v) => {
                    tracing::info!(
                        id = %v.id,
                        renditions = v.renditions.len(),
                        segments = v.renditions[0].segments.len(),
                        mib = v.segment_bytes() as f64 / 1048576.0,
                        resident_mib = v.resident_bytes() as f64 / 1048576.0,
                        ms = started.elapsed().as_millis() as u64,
                        "video loaded"
                    );
                    v.fingerprint = Some(fingerprint);
                    videos.insert(v.id.clone(), Arc::new(v));
                    report.built += 1;
                }
                Err(e) => {
                    match old {
                        Some(old) => {
                            tracing::error!(id = %plan.id, "video not rebuilt, keeping the previous version: {e}");
                            videos.insert(plan.id.clone(), old.clone());
                        }
                        None => tracing::error!(id = %plan.id, "video skipped: {e}"),
                    }
                    report.failed.push((plan.id.clone(), e));
                }
            }
        }
        (Self { videos }, report)
    }

    pub fn resident_bytes(&self) -> usize {
        self.videos.values().map(|v| v.resident_bytes()).sum()
    }
}

/// Prebuilt unless the rendition files add up to more than `limit` (segments are about as large).
pub fn residency_for(plans: &[VideoPlan], limit: Option<u64>) -> Residency {
    let total: u64 = plans.iter().map(|p| Fingerprint::of(p).total_len()).sum();
    match limit {
        Some(l) if total > l => Residency::Lazy,
        _ => Residency::Prebuilt,
    }
}

pub fn load_video(plan: &VideoPlan, residency: Residency) -> Result<Video, String> {
    // Parse renditions in parallel; only `moov` is read here.
    type Opened = Result<(Source, Arc<dyn ReadAt>), String>;
    let sources: Vec<Opened> = std::thread::scope(|s| {
        let handles: Vec<_> = plan
            .renditions
            .iter()
            .map(|(name, path)| {
                s.spawn(move || {
                    let file = FileReader::open(path)
                        .map_err(|e| format!("{name}: cannot open {}: {e}", path.display()))?;
                    let src = source::parse_from(&file).map_err(|e| format!("{name}: {e}"))?;
                    Ok((src, Arc::new(file) as Arc<dyn ReadAt>))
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
    build_video(&plan.id, plan.segment_seconds, &names, sources, residency)
}

pub fn build_video(
    id: &str,
    target: f64,
    names: &[&str],
    sources: Vec<(Source, Arc<dyn ReadAt>)>,
    residency: Residency,
) -> Result<Video, String> {
    let with_audio = sources.iter().filter(|s| s.0.audio.is_some()).count();
    if with_audio != 0 && with_audio != sources.len() {
        return Err("some renditions have an audio track and some do not".into());
    }
    let tracks: Vec<_> = sources.iter().map(|s| &s.0.video).collect();
    let cuts = align::plan(names, &tracks, target)?;

    let renditions: Vec<Rendition> = std::thread::scope(|s| {
        let handles: Vec<_> = sources
            .into_iter()
            .zip(names)
            .zip(&cuts.0)
            .map(|(((src, reader), name), starts)| {
                s.spawn(move || build_rendition(name, src, reader, starts, residency))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("segmenter panicked".into())))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .collect::<Result<_, _>>()?;

    let master = Asset::new(master_playlist(renditions.iter()));
    Ok(Video {
        id: id.to_string(),
        renditions,
        master,
        residency,
        fingerprint: None,
    })
}

fn segment_bytes(
    reader: &dyn ReadAt,
    video: &Samples,
    audio: Option<&Samples>,
    recipe: &Recipe,
    n: usize,
) -> Result<Bytes, String> {
    let mut runs = vec![Run {
        track_id: video.track_id,
        samples: &video.samples[recipe.video.clone()],
        video: true,
    }];
    if let Some(a) = audio {
        runs.push(Run {
            track_id: a.track_id,
            samples: &a.samples[recipe.audio.clone()],
            video: false,
        });
    }
    let seq = u32::try_from(n + 1).map_err(|_| "too many segments")?;
    fmp4::media_segment(reader, seq, &runs)
}

fn build_rendition(
    name: &str,
    src: Source,
    reader: Arc<dyn ReadAt>,
    starts: &[usize],
    residency: Residency,
) -> Result<Rendition, String> {
    let v = &src.video;
    let total = v.duration_seconds();
    let init = Asset::new(fmp4::init_segment(&src).map_err(|e| format!("{name}: init segment: {e}"))?);

    let mut recipes = Vec::with_capacity(starts.len());
    let mut durations = Vec::with_capacity(starts.len());
    let mut audio_pos = 0usize;
    for (k, &start) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(v.samples.len());
        let t0 = v.seconds(v.samples[start].pts());
        let t1 = starts
            .get(k + 1)
            .map_or(total, |&n| v.seconds(v.samples[n].pts()));
        durations.push(t1 - t0);
        let audio = match &src.audio {
            Some((a, _)) => {
                let a_end = if k + 1 == starts.len() {
                    a.samples.len()
                } else {
                    // First audio sample at or after the next cut (exact: cross-multiplied timescales).
                    let cut = v.samples[end].pts().max(0) as u128 * u128::from(a.timescale);
                    audio_pos
                        + a.samples[audio_pos..]
                            .partition_point(|s| u128::from(s.dts) * u128::from(v.timescale) < cut)
                };
                let r = audio_pos..a_end;
                audio_pos = a_end;
                r
            }
            None => 0..0,
        };
        recipes.push(Recipe {
            video: start..end,
            audio,
        });
    }

    let frame_rate = (v.samples.len() as f64 / total.max(1e-3) * 1000.0).round() / 1000.0;
    let mut codecs = src.video_info.codecs.clone();
    if let Some((_, a)) = &src.audio {
        codecs.push(',');
        codecs.push_str(&a.codecs);
    }
    let (width, height) = (src.video_info.width, src.video_info.height);
    let Source { video, audio, .. } = src;
    let video = Samples {
        track_id: video.track_id,
        samples: video.samples,
    };
    let audio = audio.map(|(a, _)| Samples {
        track_id: a.track_id,
        samples: a.samples,
    });

    let mut segments = Vec::with_capacity(recipes.len());
    for (k, recipe) in recipes.iter().enumerate() {
        let bytes = segment_bytes(reader.as_ref(), &video, audio.as_ref(), recipe, k)
            .map_err(|e| format!("{name}: segment {k}: {e}"))?;
        segments.push(Segment {
            hash: content_hash(&bytes),
            len: bytes.len(),
            duration: durations[k],
            data: (residency == Residency::Prebuilt).then_some(bytes),
        });
    }

    let bits = |s: &Segment| s.len as f64 * 8.0;
    let bandwidth = segments
        .iter()
        .map(|s| bits(s) / s.duration.max(1e-3))
        .fold(0.0, f64::max)
        .ceil() as u64;
    let average_bandwidth = (segments.iter().map(bits).sum::<f64>() / total.max(1e-3)).ceil() as u64;
    let media = Asset::new(media_playlist(&init, &segments));
    let lazy = (residency == Residency::Lazy).then(|| LazyParts {
        reader,
        video,
        audio,
        recipes,
    });
    Ok(Rendition {
        name: name.to_string(),
        codecs,
        width,
        height,
        frame_rate,
        bandwidth,
        average_bandwidth,
        init,
        segments,
        media,
        lazy,
    })
}

pub fn media_playlist(init: &Asset, segments: &[Segment]) -> Bytes {
    // RFC 8216 4.3.3.1: each EXTINF rounded to the nearest integer must not exceed it.
    let target = segments
        .iter()
        .fold(0.0, |a: f64, s| a.max(s.duration))
        .round()
        .max(1.0) as u64;
    let segments = segments
        .iter()
        .enumerate()
        .map(|(n, s)| MediaSegment {
            uri: format!("{n}.{}.m4s", s.hash),
            duration: ((s.duration * 1000.0).round() / 1000.0) as f32,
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

pub fn master_playlist<'a>(renditions: impl Iterator<Item = &'a Rendition>) -> Bytes {
    let variants = renditions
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
pub(crate) mod tests {
    use super::*;
    use crate::test_util::fixture;
    use mp4_atom::Decode;

    pub fn video_with(id: &str, files: &[&str], target: f64, residency: Residency) -> Result<Video, String> {
        let sources = files
            .iter()
            .map(|f| {
                let data = fixture(f);
                (
                    source::parse(data.clone()).unwrap(),
                    Arc::new(data) as Arc<dyn ReadAt>,
                )
            })
            .collect();
        let names: Vec<&str> = files.iter().map(|f| f.trim_end_matches(".mp4")).collect();
        build_video(id, target, &names, sources, residency)
    }

    fn video(id: &str, files: &[&str], target: f64) -> Result<Video, String> {
        video_with(id, files, target, Residency::Prebuilt)
    }

    fn seg(duration: f64) -> Segment {
        Segment {
            hash: "h".into(),
            len: 1,
            duration,
            data: None,
        }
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
            assert!((r.segments.iter().map(|s| s.duration).sum::<f64>() - 8.0).abs() < 1e-6);
            assert_eq!(r.frame_rate, 30.0);
            assert!(r.bandwidth >= r.average_bandwidth);
        }
        let master = std::str::from_utf8(&v.master.data).unwrap();
        assert!(master.contains("#EXT-X-VERSION:7"));
        assert!(master.contains("RESOLUTION=640x360"));
        assert!(master.contains("FRAME-RATE=30"));
        assert!(master.contains("CODECS=\"av01.0."));
        assert!(master.contains("aligned-180-hevc/media.m3u8"));

        let sub = v.master_for(&[1, 2]);
        let text = std::str::from_utf8(&sub.data).unwrap();
        assert!(!text.contains("aligned-360-h264"));
        assert!(text.contains("aligned-180-h264/media.m3u8") && text.contains("aligned-180-av1/media.m3u8"));
        assert_ne!(sub.hash, v.master.hash);
    }

    #[test]
    fn lazy_rebuilds_identical_segments() {
        let files = ["aligned-360-h264.mp4", "aligned-180-h264.mp4"];
        let pre = video_with("d", &files, 2.0, Residency::Prebuilt).unwrap();
        let lazy = video_with("d", &files, 2.0, Residency::Lazy).unwrap();
        assert_eq!(pre.master.hash, lazy.master.hash);
        for (p, l) in pre.renditions.iter().zip(&lazy.renditions) {
            assert!(l.segments.iter().all(|s| s.data.is_none()));
            assert!(l.resident_bytes() < p.resident_bytes());
            assert_eq!(p.media.hash, l.media.hash);
            for (n, s) in p.segments.iter().enumerate() {
                assert_eq!(&l.build_segment(n).unwrap(), s.data.as_ref().unwrap());
            }
        }
        assert!(pre.renditions[0].build_segment(0).is_err());
    }

    #[test]
    fn lazy_detects_changed_source() {
        let data = fixture("aligned-180-h264.mp4");
        let src = source::parse(data.clone()).unwrap();
        let mut changed = data.to_vec();
        let last = changed.len() - 10;
        changed[last] ^= 0xff;
        let reader: Arc<dyn ReadAt> = Arc::new(Bytes::from(changed));
        // Built from the original bytes, then read as if the file were edited in place.
        let mut v = build_video("d", 2.0, &["r"], vec![(src, Arc::new(data))], Residency::Lazy).unwrap();
        let r = &mut v.renditions[0];
        r.lazy.as_mut().unwrap().reader = reader;
        let n = r.segments.len() - 1;
        let e = r.build_segment(n).unwrap_err();
        assert!(e.contains("changed"), "{e}");
        assert!(r.build_segment(0).is_ok());
    }

    #[test]
    fn target_duration_rounds_to_nearest() {
        let init = Asset::new(Bytes::from_static(b"i"));
        let text = media_playlist(&init, &[seg(4.003), seg(3.878), seg(4.4)]);
        assert!(
            std::str::from_utf8(&text)
                .unwrap()
                .contains("#EXT-X-TARGETDURATION:4\n")
        );
        let text = media_playlist(&init, &[seg(4.6), seg(3.0), seg(0.2)]);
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
    fn delayed_audio_starts_in_the_first_segment_at_its_offset() {
        let v = video("e", &["edit-90-h264.mp4"], 2.0).unwrap();
        let seg = v.renditions[0].segments[0].data.clone().unwrap();
        let moof = mp4_atom::Moof::decode(&mut &seg[..]).unwrap();
        let audio = &moof.traf[1];
        assert_eq!(audio.tfdt.as_ref().unwrap().base_media_decode_time, 21026);
        assert_eq!(moof.traf[0].tfdt.as_ref().unwrap().base_media_decode_time, 0);
    }

    #[test]
    fn misaligned_is_rejected() {
        let e = video("m", &["aligned-180-h264.mp4", "misaligned-90-h264.mp4"], 2.0).unwrap_err();
        assert!(e.contains("not aligned"), "{e}");
    }
}

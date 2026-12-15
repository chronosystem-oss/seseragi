/*
 * seseragi
 * library.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Builds videos: parse, validate, cut, write segments and playlists.
//!
//! Every segment is built once at load to learn its hash (it is in the URL) and size. With
//! [`Residency::Prebuilt`] the bytes are kept; with [`Residency::Lazy`] they are dropped and
//! rebuilt from the open file on request (the server caches them in a bounded LRU).

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64};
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

/// Bytes that prebuilt segments may still take, shared by every video of one load. A prebuilt
/// load keeps a segment only while this lasts, so the decision rests on the segments as built,
/// not on file sizes, and memory never goes past the budget on the way.
#[derive(Debug)]
pub struct KeepBudget {
    left: AtomicU64,
    overflowed: AtomicBool,
}

impl KeepBudget {
    /// The media budget of `limit` (no limit: unbounded).
    pub fn new(limit: Option<u64>) -> Self {
        Self {
            left: AtomicU64::new(limit.map_or(u64::MAX, media_budget)),
            overflowed: AtomicBool::new(false),
        }
    }

    /// Takes `n` bytes if they are left; otherwise records the overflow.
    pub fn take(&self, n: u64) -> bool {
        let mut left = self.left.load(Relaxed);
        loop {
            let Some(rest) = left.checked_sub(n) else {
                self.overflowed.store(true, Relaxed);
                return false;
            };
            match self.left.compare_exchange_weak(left, rest, Relaxed, Relaxed) {
                Ok(_) => return true,
                Err(now) => left = now,
            }
        }
    }

    /// Whether some prebuilt segment did not fit: the load must be lazy.
    pub fn overflowed(&self) -> bool {
        self.overflowed.load(Relaxed)
    }
}

#[derive(Debug, Clone)]
pub struct Segment {
    pub hash: String,
    pub len: usize,
    pub duration: f64,
    /// The bytes when prebuilt.
    pub data: Option<Bytes>,
}

/// Which samples make up one segment.
#[derive(Debug, Clone, PartialEq)]
struct Recipe {
    video: Range<usize>,
    audio: Range<usize>,
}

#[derive(Debug, Clone)]
struct Samples {
    track_id: u32,
    samples: Vec<Sample>,
}

/// What it takes to rebuild a segment from the open source file.
#[derive(Clone)]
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

#[derive(Debug, Clone)]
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
    parts: LazyParts,
}

impl Rendition {
    /// Rebuilds segment `n` from the source file and checks it against the hash from load time.
    pub fn build_segment(&self, n: usize) -> Result<Bytes, String> {
        let lazy = &self.parts;
        let Some(seg) = self.segments.get(n) else {
            return Err(format!("{}: no segment {n}", self.name));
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

    /// (playlist, init, segment) bytes held in memory.
    pub fn resident_by_kind(&self) -> (usize, usize, usize) {
        let segs = self
            .segments
            .iter()
            .filter_map(|s| s.data.as_ref())
            .map(Bytes::len)
            .sum();
        (self.media.data.len(), self.init.data.len(), segs)
    }

    /// Total size of all segments, built or not.
    pub fn segment_bytes(&self) -> usize {
        self.segments.iter().map(|s| s.len).sum()
    }
}

/// File size and modification time, if the file can be read.
pub type FileStamp = Option<(u64, SystemTime)>;

/// Size and modification time of every input, and a hash of its content once loaded: to tell
/// whether a video needs rebuilding.
#[derive(Debug, Clone, PartialEq)]
pub struct Fingerprint {
    segment_seconds: u64,
    files: Vec<(String, PathBuf, FileStamp)>,
    content: Vec<String>,
}

impl Fingerprint {
    /// Stamps only; `content` is filled in after a load.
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
            content: Vec::new(),
        }
    }

    pub fn total_len(&self) -> u64 {
        self.files.iter().filter_map(|f| f.2.map(|m| m.0)).sum()
    }

    fn same_stamps(&self, other: &Fingerprint) -> bool {
        self.segment_seconds == other.segment_seconds && self.files == other.files
    }

    /// Same names, paths, segment length and file sizes (contents may still differ).
    fn same_shape(&self, other: &Fingerprint) -> bool {
        self.segment_seconds == other.segment_seconds
            && self.files.len() == other.files.len()
            && self
                .files
                .iter()
                .zip(&other.files)
                .all(|(a, b)| a.0 == b.0 && a.1 == b.1 && a.2.map(|m| m.0) == b.2.map(|m| m.0))
    }
}

/// SHA-256 of each rendition file, read in parallel in 1 MiB steps (no whole-file buffer).
pub fn hash_files(plan: &VideoPlan) -> Result<Vec<String>, String> {
    std::thread::scope(|s| {
        let handles: Vec<_> = plan
            .renditions
            .iter()
            .map(|(_, path)| {
                s.spawn(move || {
                    use std::io::Read;
                    let err = |e: std::io::Error| format!("{}: {e}", path.display());
                    let mut f = std::fs::File::open(path).map_err(err)?;
                    let mut h = Sha256::new();
                    let mut buf = vec![0u8; 1 << 20];
                    loop {
                        let n = f.read(&mut buf).map_err(err)?;
                        if n == 0 {
                            break;
                        }
                        h.update(&buf[..n]);
                    }
                    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("hasher panicked".into())))
            .collect()
    })
}

/// What [`refresh`] decided for one video.
#[derive(Debug)]
pub enum Refresh {
    /// Sizes and modification times as before.
    Unchanged,
    /// Stamps changed but the bytes did not (a `touch`, a copy of the same file).
    SameContent(Fingerprint),
    Built(Box<Video>, Fingerprint),
    Failed(String),
}

/// Rebuilds one video unless its inputs are unchanged since `old`.
///
/// A prebuilt build keeps segment bytes only while `budget` lasts; a video built after the
/// budget ran out comes back lazy (see [`KeepBudget`]).
pub fn refresh(
    plan: &VideoPlan,
    residency: Residency,
    old: Option<(&Video, &Fingerprint)>,
    budget: &KeepBudget,
) -> Refresh {
    let mut fp = Fingerprint::of(plan);
    if let Some((v, old_fp)) = old
        && v.residency == residency
    {
        if fp.same_stamps(old_fp) {
            return Refresh::Unchanged;
        }
        if fp.same_shape(old_fp)
            && let Ok(content) = hash_files(plan)
            && content == old_fp.content
        {
            fp.content = content;
            return Refresh::SameContent(fp);
        }
    }
    // Renditions whose file is unchanged can keep their segments (shared bytes, no copy).
    let reuse: Vec<Option<&Rendition>> = match old {
        Some((v, old_fp)) if v.residency == residency && fp.segment_seconds == old_fp.segment_seconds => fp
            .files
            .iter()
            .map(|f| {
                let same = old_fp.files.iter().any(|o| o == f && f.2.is_some());
                same.then(|| v.rendition(&f.0)).flatten()
            })
            .collect(),
        _ => Vec::new(),
    };
    let started = std::time::Instant::now();
    match load_video_reusing(plan, residency, &reuse, budget) {
        Ok(v) => {
            fp.content = hash_files(plan).unwrap_or_default();
            tracing::info!(
                id = %v.id,
                renditions = v.renditions.len(),
                segments = v.renditions[0].segments.len(),
                mib = v.segment_bytes() as f64 / 1048576.0,
                resident_mib = v.resident_bytes() as f64 / 1048576.0,
                ms = started.elapsed().as_millis() as u64,
                "video loaded"
            );
            Refresh::Built(Box::new(v), fp)
        }
        Err(e) => Refresh::Failed(e),
    }
}

#[derive(Debug)]
pub struct Video {
    pub id: String,
    pub renditions: Vec<Rendition>,
    /// Master playlist listing every rendition.
    pub master: Asset,
    pub residency: Residency,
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

    /// (playlist, init, segment) bytes held in memory.
    pub fn resident_by_kind(&self) -> (usize, usize, usize) {
        self.renditions
            .iter()
            .map(Rendition::resident_by_kind)
            .fold((self.master.data.len(), 0, 0), |a, b| {
                (a.0 + b.0, a.1 + b.1, a.2 + b.2)
            })
    }

    /// The same video without segment bytes: kept after a replacement so that old URLs still
    /// work, rebuilt on request from the old (still open) file.
    pub fn light(&self) -> Video {
        self.keeping(|_| false)
    }

    /// The same video as a lazy one: only the segments within [`PINNED_SECONDS`] keep their bytes.
    pub fn demoted(&self) -> Video {
        self.keeping(|start| start < PINNED_SECONDS)
    }

    /// Bytes of every segment held in memory.
    pub fn held_segment_bytes(&self) -> u64 {
        self.resident_by_kind().2 as u64
    }

    /// A copy whose segments keep their bytes only where `keep(start time)` holds.
    fn keeping(&self, keep: impl Fn(f64) -> bool) -> Video {
        let renditions = self
            .renditions
            .iter()
            .map(|r| Rendition {
                name: r.name.clone(),
                codecs: r.codecs.clone(),
                width: r.width,
                height: r.height,
                frame_rate: r.frame_rate,
                bandwidth: r.bandwidth,
                average_bandwidth: r.average_bandwidth,
                init: r.init.clone(),
                segments: starts(&r.segments)
                    .zip(&r.segments)
                    .map(|(start, s)| Segment {
                        data: s.data.clone().filter(|_| keep(start)),
                        ..s.clone()
                    })
                    .collect(),
                media: r.media.clone(),
                parts: r.parts.clone(),
            })
            .collect();
        Video {
            id: self.id.clone(),
            master: self.master.clone(),
            residency: Residency::Lazy,
            renditions,
        }
    }
}

/// Start time of each segment.
fn starts(segments: &[Segment]) -> impl Iterator<Item = f64> + '_ {
    segments.iter().scan(0.0, |t, s| {
        let start = *t;
        *t += s.duration;
        Some(start)
    })
}

#[derive(Debug, Default, Clone)]
pub struct Library {
    pub videos: HashMap<String, Arc<Video>>,
    pub fingerprints: HashMap<String, Fingerprint>,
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
    /// Loads every planned video; a video that fails is skipped and the reason logged.
    pub fn load(plans: &[VideoPlan], residency: Residency) -> (Self, LoadReport) {
        Self::load_with(plans, residency, &KeepBudget::new(None))
    }

    /// Loads every planned video within the media budget of `limit`: prebuilt if the segments
    /// as built fit, else lazy. Returns the residency chosen.
    pub fn load_within(plans: &[VideoPlan], limit: Option<u64>) -> (Self, LoadReport, Residency) {
        let budget = KeepBudget::new(limit);
        let residency = residency_for(plans, limit, &Library::default());
        let (mut lib, report) = Self::load_with(plans, residency, &budget);
        if residency == Residency::Prebuilt && budget.overflowed() {
            tracing::warn!("segments as built exceed the media budget: serving them lazily");
            lib.demote();
            return (lib, report, Residency::Lazy);
        }
        (lib, report, residency)
    }

    /// Makes every video lazy (see [`Video::demoted`]).
    pub fn demote(&mut self) {
        for v in self.videos.values_mut() {
            if v.residency == Residency::Prebuilt {
                *v = Arc::new(v.demoted());
            }
        }
    }

    fn load_with(plans: &[VideoPlan], residency: Residency, budget: &KeepBudget) -> (Self, LoadReport) {
        let mut lib = Library::default();
        let mut report = LoadReport::default();
        let mut residency = residency;
        for plan in plans {
            if budget.overflowed() {
                // The rest would not be kept anyway.
                residency = Residency::Lazy;
            }
            match refresh(plan, residency, None, budget) {
                Refresh::Built(v, fp) => {
                    lib.videos.insert(plan.id.clone(), Arc::new(*v));
                    lib.fingerprints.insert(plan.id.clone(), fp);
                    report.built += 1;
                }
                Refresh::Failed(e) => {
                    tracing::error!(id = %plan.id, "video skipped: {e}");
                    report.failed.push((plan.id.clone(), e));
                }
                Refresh::Unchanged | Refresh::SameContent(_) => unreachable!("no previous version"),
            }
        }
        (lib, report)
    }

    pub fn resident_bytes(&self) -> usize {
        self.videos.values().map(|v| v.resident_bytes()).sum()
    }
}

/// Share of the memory limit given to media; the rest is headroom for request buffers, sample
/// tables and the allocator, so that the process as a whole stays under the limit.
pub fn media_budget(limit: u64) -> u64 {
    limit / 5 * 4
}

/// Segments of a lazy video that start before this stay resident, so playback starts at once.
pub const PINNED_SECONDS: f64 = 8.0;

/// A first guess before building: prebuilt unless the segments add up to more than the media
/// budget of `limit`. Segment sizes come from `known` for videos whose files are unchanged, else
/// from the file sizes (segments are about as large as the files). A prebuilt load is still
/// bounded by a [`KeepBudget`] and turns lazy if the segments as built do not fit.
pub fn residency_for(plans: &[VideoPlan], limit: Option<u64>, known: &Library) -> Residency {
    let total: u64 = plans
        .iter()
        .map(|p| {
            let fp = Fingerprint::of(p);
            match (known.videos.get(&p.id), known.fingerprints.get(&p.id)) {
                (Some(v), Some(old)) if fp.same_stamps(old) => v.segment_bytes() as u64,
                _ => fp.total_len(),
            }
        })
        .sum();
    residency_of(total, limit)
}

/// Prebuilt if `segment_bytes` fit in the media budget of `limit`.
pub fn residency_of(segment_bytes: u64, limit: Option<u64>) -> Residency {
    match limit {
        Some(l) if segment_bytes > media_budget(l) => Residency::Lazy,
        _ => Residency::Prebuilt,
    }
}

pub fn load_video(plan: &VideoPlan, residency: Residency) -> Result<Video, String> {
    load_video_reusing(plan, residency, &[], &KeepBudget::new(None))
}

/// Like [`load_video`]; `reuse[i]`, if set, is the previous build of rendition `i` from the same
/// file, taken over as is when its cut points are unchanged.
pub fn load_video_reusing(
    plan: &VideoPlan,
    residency: Residency,
    reuse: &[Option<&Rendition>],
    budget: &KeepBudget,
) -> Result<Video, String> {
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
    build_video_reusing(
        &plan.id,
        plan.segment_seconds,
        &names,
        sources,
        residency,
        reuse,
        budget,
    )
}

pub fn build_video(
    id: &str,
    target: f64,
    names: &[&str],
    sources: Vec<(Source, Arc<dyn ReadAt>)>,
    residency: Residency,
) -> Result<Video, String> {
    build_video_reusing(id, target, names, sources, residency, &[], &KeepBudget::new(None))
}

fn build_video_reusing(
    id: &str,
    target: f64,
    names: &[&str],
    sources: Vec<(Source, Arc<dyn ReadAt>)>,
    residency: Residency,
    reuse: &[Option<&Rendition>],
    budget: &KeepBudget,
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
            .enumerate()
            .map(|(i, (((src, reader), name), starts))| {
                let old = reuse.get(i).copied().flatten();
                s.spawn(move || build_rendition(name, src, reader, starts, residency, old, budget))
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
    let video = Video {
        id: id.to_string(),
        renditions,
        master,
        residency,
    };
    if residency == Residency::Prebuilt && budget.overflowed() {
        return Ok(video.demoted());
    }
    Ok(video)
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
    old: Option<&Rendition>,
    budget: &KeepBudget,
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

    if let Some(old) = old
        && old.name == name
        && old.parts.recipes == recipes
    {
        if residency == Residency::Prebuilt {
            let held: usize = old
                .segments
                .iter()
                .filter_map(|s| s.data.as_ref())
                .map(Bytes::len)
                .sum();
            budget.take(held as u64);
        }
        return Ok(old.clone());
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
    let mut start_time = 0.0;
    for (k, recipe) in recipes.iter().enumerate() {
        let pinned = start_time < PINNED_SECONDS;
        start_time += durations[k];
        let bytes = segment_bytes(reader.as_ref(), &video, audio.as_ref(), recipe, k)
            .map_err(|e| format!("{name}: segment {k}: {e}"))?;
        let keep = match residency {
            Residency::Prebuilt => budget.take(bytes.len() as u64) || pinned,
            Residency::Lazy => pinned,
        };
        segments.push(Segment {
            hash: content_hash(&bytes),
            len: bytes.len(),
            duration: durations[k],
            data: keep.then_some(bytes),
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
    let parts = LazyParts {
        reader,
        video,
        audio,
        recipes,
    };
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
        parts,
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
            // An 8 s video lies entirely within PINNED_SECONDS: all of it stays resident.
            assert!(l.segments.iter().all(|s| s.data.is_some()));
            assert_eq!(p.media.hash, l.media.hash);
            for (n, s) in p.segments.iter().enumerate() {
                assert_eq!(&l.build_segment(n).unwrap(), s.data.as_ref().unwrap());
            }
        }
        assert!(pre.renditions[0].build_segment(9).is_err());
        let light = pre.light();
        assert!(
            light
                .renditions
                .iter()
                .all(|r| r.segments.iter().all(|s| s.data.is_none()))
        );
        let rebuilt = light.renditions[0].build_segment(2).unwrap();
        assert_eq!(&rebuilt, pre.renditions[0].segments[2].data.as_ref().unwrap());
        assert_eq!(light.master.hash, pre.master.hash);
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
        r.parts.reader = reader;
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
    fn crafted_keyframes_with_no_common_time_fail_the_load() {
        // Edit lists move one rendition 0.4 frames earlier and the other 0.4 frames later.
        let shifted = |by: i64| {
            let data = crate::test_util::craft("aligned-180-h264.mp4", |m| {
                let e = &mut m.trak[0].edts.as_mut().unwrap().elst.as_mut().unwrap().entries[0];
                e.media_time = e.media_time.map(|t| (t as i64 + by) as u64);
            });
            (
                source::parse(data.clone()).unwrap(),
                Arc::new(data) as Arc<dyn ReadAt>,
            )
        };
        let e = build_video(
            "x",
            2.0,
            &["a", "b"],
            vec![shifted(205), shifted(-205)],
            Residency::Lazy,
        )
        .unwrap_err();
        assert!(e.contains("time 0"), "{e}");
    }

    #[test]
    fn prebuilt_load_turns_lazy_when_built_segments_exceed_the_budget() {
        let files = ["aligned-360-h264.mp4", "aligned-180-h264.mp4"];
        let sources = || {
            files
                .iter()
                .map(|f| {
                    let data = fixture(f);
                    (
                        source::parse(data.clone()).unwrap(),
                        Arc::new(data) as Arc<dyn ReadAt>,
                    )
                })
                .collect::<Vec<_>>()
        };
        let names = ["a", "b"];
        let full = build_video("d", 2.0, &names, sources(), Residency::Prebuilt).unwrap();
        let total = full.segment_bytes() as u64;

        // Room for every segment: prebuilt.
        let budget = KeepBudget::new(Some(total * 5 / 4 + 10));
        let v = build_video_reusing("d", 2.0, &names, sources(), Residency::Prebuilt, &[], &budget).unwrap();
        assert!(!budget.overflowed());
        assert_eq!(v.residency, Residency::Prebuilt);

        // One byte short: the same load comes back lazy (the fixtures lie within the pinned start,
        // so their bytes stay).
        let budget = KeepBudget::new(Some(total * 5 / 4 - 5));
        let v = build_video_reusing("d", 2.0, &names, sources(), Residency::Prebuilt, &[], &budget).unwrap();
        assert!(budget.overflowed());
        assert_eq!(v.residency, Residency::Lazy);
        assert_eq!(v.held_segment_bytes(), total);
    }

    #[test]
    fn demoted_keeps_only_the_pinned_start() {
        let v = video("d", &["aligned-180-h264.mp4"], 2.0).unwrap();
        let mut long = v.renditions[0].clone();
        // Pretend each segment is 3 s long: segments starting at 0, 3, 6 s are pinned, 9 s is not.
        long.segments.iter_mut().for_each(|s| s.duration = 3.0);
        let v = Video {
            renditions: vec![long],
            ..v
        };
        let d = v.demoted();
        let kept: Vec<bool> = d.renditions[0]
            .segments
            .iter()
            .map(|s| s.data.is_some())
            .collect();
        assert_eq!(kept, [true, true, true, false]);
        assert_eq!(d.residency, Residency::Lazy);
    }

    #[test]
    fn misaligned_is_rejected() {
        let e = video("m", &["aligned-180-h264.mp4", "misaligned-90-h264.mp4"], 2.0).unwrap_err();
        assert!(e.contains("not aligned"), "{e}");
    }
}

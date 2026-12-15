/*
 * seseragi
 * source.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Reads one rendition MP4: finds `moov` and expands the sample tables. Sample bytes are read
//! later through [`ReadAt`], from memory or straight from the file.

use bytes::Bytes;
use mp4_atom::{Atom, Codec, Decode, FourCC, Moov, Trak};

use crate::codec::{self, AudioInfo, VideoInfo};

/// `sample_depends_on = 2` (does not depend on others): a sync sample.
pub const SYNC_FLAGS: u32 = 0x0200_0000;
/// `sample_depends_on = 1` and `sample_is_non_sync_sample = 1`.
pub const NON_SYNC_FLAGS: u32 = 0x0101_0000;

/// Hard limit on samples per track, so a corrupt `stsz` cannot make us allocate without bound.
const MAX_SAMPLES: u32 = 20_000_000;
/// Hard limit on the `moov` box, read into memory whole.
const MAX_MOOV: u64 = 256 << 20;

/// Random access to the bytes of one rendition file.
pub trait ReadAt: Send + Sync {
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Exactly `len` bytes at `offset`, or an error (never a short read).
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Bytes>;
    /// Fills `buf` from `offset`, or fails.
    fn read_into(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        buf.copy_from_slice(&self.read_at(offset, buf.len())?);
        Ok(())
    }
}

fn eof() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "read past the end")
}

impl ReadAt for Bytes {
    fn len(&self) -> u64 {
        Bytes::len(self) as u64
    }

    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Bytes> {
        let start = usize::try_from(offset).map_err(|_| eof())?;
        let end = start.checked_add(len).ok_or_else(eof)?;
        if end > Bytes::len(self) {
            return Err(eof());
        }
        Ok(self.slice(start..end))
    }
}

/// An open file. Keeping it open lets a file replaced by rename still be read until reload.
#[derive(Debug)]
pub struct FileReader {
    file: std::fs::File,
    len: u64,
}

impl FileReader {
    pub fn open(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

impl ReadAt for FileReader {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Bytes> {
        let mut buf = vec![0u8; len];
        #[cfg(unix)]
        std::os::unix::fs::FileExt::read_exact_at(&self.file, &mut buf, offset)?;
        #[cfg(windows)]
        {
            let mut done = 0;
            while done < len {
                let n = std::os::windows::fs::FileExt::seek_read(
                    &self.file,
                    &mut buf[done..],
                    offset + done as u64,
                )?;
                if n == 0 {
                    return Err(eof());
                }
                done += n;
            }
        }
        Ok(Bytes::from(buf))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub offset: u64,
    pub size: u32,
    pub dts: u64,
    pub duration: u32,
    /// Composition offset relative to the decode time, after the edit list shift (may be negative).
    pub cts: i64,
    pub sync: bool,
}

impl Sample {
    /// Presentation time. Loading checks that it fits; saturates rather than wraps otherwise.
    pub fn pts(&self) -> i64 {
        i64::try_from(self.dts)
            .unwrap_or(i64::MAX)
            .saturating_add(self.cts)
    }
}

#[derive(Debug, Clone)]
pub struct Track {
    pub track_id: u32,
    pub timescale: u32,
    pub samples: Vec<Sample>,
    /// The original `trak`, used as the template for the init segment.
    pub trak: Trak,
}

impl Track {
    /// Sum of sample durations, in `timescale` units.
    pub fn duration(&self) -> u64 {
        self.samples.iter().map(|s| u64::from(s.duration)).sum()
    }

    pub fn seconds(&self, t: i64) -> f64 {
        t as f64 / f64::from(self.timescale)
    }

    pub fn duration_seconds(&self) -> f64 {
        self.seconds(self.duration() as i64)
    }

    /// Average sample duration in seconds (one frame for video).
    pub fn frame_seconds(&self) -> f64 {
        if self.samples.is_empty() {
            return 0.0;
        }
        self.duration_seconds() / self.samples.len() as f64
    }
}

#[derive(Debug, Clone)]
pub struct Source {
    pub moov: Moov,
    pub video: Track,
    pub video_info: VideoInfo,
    pub audio: Option<(Track, AudioInfo)>,
    pub file_len: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LoadError(pub String);

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LoadError {}

fn err<T>(msg: impl Into<String>) -> Result<T, LoadError> {
    Err(LoadError(msg.into()))
}

/// One top-level box: its kind, where it starts and ends, and where its payload starts.
#[derive(Debug, Clone, Copy)]
struct TopBox {
    kind: FourCC,
    start: u64,
    body: u64,
    end: u64,
}

/// Payload ranges of the `mdat` boxes, in file order: where sample bytes may lie.
#[derive(Debug, Default)]
struct MediaData(Vec<(u64, u64)>);

impl MediaData {
    fn total(&self) -> u64 {
        self.0.iter().map(|(a, b)| b - a).sum()
    }

    /// Whether `start..end` lies inside one `mdat` payload.
    fn contains(&self, start: u64, end: u64) -> bool {
        let i = self.0.partition_point(|&(_, e)| e < end);
        self.0.get(i).is_some_and(|&(a, e)| a <= start && end <= e)
    }
}

/// More top-level boxes than this is not a file to serve: a progressive MP4 has a handful, and
/// each box costs a read (a large file tiled with 8-byte boxes would cost millions).
const MAX_TOP_LEVEL_BOXES: usize = 16_384;

/// Every top-level box, in file order.
fn top_level_boxes(r: &dyn ReadAt) -> Result<Vec<TopBox>, LoadError> {
    let len = r.len();
    let io = |pos: u64, e: std::io::Error| LoadError(format!("cannot read box header at byte {pos}: {e}"));
    let mut boxes = Vec::new();
    let mut pos = 0u64;
    while pos < len {
        let rest = len - pos;
        if rest < 8 {
            return err(format!("truncated box header at byte {pos}"));
        }
        let h = r.read_at(pos, 8).map_err(|e| io(pos, e))?;
        let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        let kind = FourCC::new(&[h[4], h[5], h[6], h[7]]);
        let (size, header) = match size32 {
            0 => (rest, 8u64),
            1 => {
                if rest < 16 {
                    return err(format!("truncated large box header at byte {pos}"));
                }
                let l = r.read_at(pos + 8, 8).map_err(|e| io(pos, e))?;
                let mut b = [0u8; 8];
                b.copy_from_slice(&l);
                (u64::from_be_bytes(b), 16)
            }
            n => (u64::from(n), 8),
        };
        if size < header || size > rest {
            return err(format!("box '{kind}' at byte {pos} has invalid size {size}"));
        }
        if boxes.len() == MAX_TOP_LEVEL_BOXES {
            return err(format!(
                "more than {MAX_TOP_LEVEL_BOXES} top-level boxes (is this a fragmented MP4?)"
            ));
        }
        boxes.push(TopBox {
            kind,
            start: pos,
            body: pos + header,
            end: pos + size,
        });
        pos += size;
    }
    Ok(boxes)
}

/// Parses a whole MP4 file held in memory.
pub fn parse(data: Bytes) -> Result<Source, LoadError> {
    parse_from(&data)
}

/// Parses an MP4 file through `r`: reads the top-level box headers and `moov` only.
pub fn parse_from(r: &dyn ReadAt) -> Result<Source, LoadError> {
    let file_len = r.len();
    let boxes = top_level_boxes(r)?;
    let mut moovs = boxes.iter().filter(|b| b.kind == Moov::KIND);
    let Some(&TopBox { start, end, .. }) = moovs.next() else {
        return err("no 'moov' box (is this an MP4 file?)");
    };
    if moovs.next().is_some() {
        return err("more than one 'moov' box");
    }
    if boxes.iter().any(|b| b.kind == FourCC::new(b"moof")) {
        return err("fragmented MP4 input is not supported; provide a regular (progressive) MP4");
    }
    if end - start > MAX_MOOV {
        return err(format!(
            "'moov' is {} bytes, over the {MAX_MOOV} byte limit",
            end - start
        ));
    }
    let moov_bytes = r
        .read_at(start, (end - start) as usize)
        .map_err(|e| LoadError(format!("cannot read 'moov': {e}")))?;
    let moov = Moov::decode(&mut &moov_bytes[..]).map_err(|e| LoadError(format!("invalid 'moov': {e}")))?;
    drop(moov_bytes);
    let media = MediaData(
        boxes
            .iter()
            .filter(|b| b.kind == FourCC::new(b"mdat"))
            .map(|b| (b.body, b.end))
            .collect(),
    );

    let mut video = None;
    let mut audio = None;
    for trak in &moov.trak {
        let handler = trak.mdia.hdlr.handler;
        if handler == FourCC::new(b"vide") {
            if video.is_some() {
                return err("more than one video track");
            }
            video = Some(trak);
        } else if handler == FourCC::new(b"soun") {
            if audio.is_some() {
                return err("more than one audio track");
            }
            audio = Some(trak);
        } else {
            tracing::debug!(%handler, track = trak.tkhd.track_id, "ignoring non audio/video track");
        }
    }
    let Some(video) = video else {
        return err("no video track");
    };
    let movie_timescale = moov.mvhd.timescale;
    if movie_timescale == 0 {
        return err("movie timescale is 0");
    }

    let video_codec = single_codec(video)?;
    let video_info = codec::video_info(video_codec).map_err(LoadError)?;
    let video_edit = Edit::of(video)?;
    let video = build_track(video, &media, Some(video_edit.media_time))?;
    if video.samples.is_empty() {
        return err("video track has no samples");
    }
    if !video.samples[0].sync {
        return err("first video sample is not a keyframe");
    }

    let audio = match audio {
        Some(trak) => {
            let info = codec::audio_info(single_codec(trak)?).map_err(LoadError)?;
            let edit = Edit::of(trak)?;
            let mut track = build_track(trak, &media, None)?;
            // Video time 0 is the origin; place audio relative to it.
            let offset = edit.offset_from(&video_edit, movie_timescale, track.timescale);
            align_audio(&mut track, offset)?;
            if track.samples.is_empty() {
                None
            } else {
                Some((track, info))
            }
        }
        None => None,
    };
    if video.track_id == 0
        || audio
            .as_ref()
            .is_some_and(|(a, _)| a.track_id == 0 || a.track_id == video.track_id)
    {
        return err("invalid or duplicate track IDs");
    }
    check_no_overlap(&video, audio.as_ref().map(|(a, _)| a))?;

    Ok(Source {
        moov,
        video,
        video_info,
        audio,
        file_len,
    })
}

/// The start of a track's edit list: leading empty edits (a delay, in movie timescale units) and
/// the media time where presentation starts (in track timescale units: B-frame delay, AAC priming).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Edit {
    pub empty: u64,
    pub media_time: u64,
}

impl Edit {
    pub fn of(trak: &Trak) -> Result<Self, LoadError> {
        let mut edit = Edit::default();
        let Some(elst) = trak.edts.as_ref().and_then(|e| e.elst.as_ref()) else {
            return Ok(edit);
        };
        for e in &elst.entries {
            match e.media_time {
                None => {
                    edit.empty = edit.empty.checked_add(e.segment_duration).ok_or_else(|| {
                        LoadError(format!("track {}: edit list out of range", trak.tkhd.track_id))
                    })?
                }
                Some(t) => {
                    edit.media_time = t;
                    break;
                }
            }
        }
        if edit.media_time > i64::MAX as u64 || edit.empty > i64::MAX as u64 {
            return err(format!("track {}: edit list out of range", trak.tkhd.track_id));
        }
        Ok(edit)
    }

    /// Presentation offset of this track's samples, in `timescale` units, with `origin`'s first
    /// presented frame at time 0.
    pub fn offset_from(&self, origin: &Edit, movie_timescale: u32, timescale: u32) -> i128 {
        let delay = i128::from(self.empty) - i128::from(origin.empty);
        delay * i128::from(timescale) / i128::from(movie_timescale) - i128::from(self.media_time)
    }
}

/// Moves audio decode times by `offset`. Samples that would end before time 0 (AAC priming) are
/// dropped; a sample straddling 0 starts at 0, off by less than one audio frame.
fn align_audio(track: &mut Track, offset: i128) -> Result<(), LoadError> {
    let range = || LoadError(format!("track {}: edit list out of range", track.track_id));
    if offset >= 0 {
        let add = u64::try_from(offset).map_err(|_| range())?;
        for s in &mut track.samples {
            s.dts = s.dts.checked_add(add).ok_or_else(range)?;
            i64::try_from(s.dts)
                .ok()
                .and_then(|d| d.checked_add(s.cts))
                .ok_or_else(range)?;
        }
        return Ok(());
    }
    let cut = u64::try_from(-offset).map_err(|_| range())?;
    let hidden = track
        .samples
        .partition_point(|s| s.dts.saturating_add(u64::from(s.duration)) <= cut);
    track.samples.drain(..hidden);
    if let Some(first) = track.samples.first() {
        let shift = cut.min(first.dts);
        for s in &mut track.samples {
            s.dts -= shift;
        }
    }
    Ok(())
}

/// No byte of the file belongs to two samples (of one track or of both).
fn check_no_overlap(video: &Track, audio: Option<&Track>) -> Result<(), LoadError> {
    let mut ranges: Vec<(u64, u64)> = video
        .samples
        .iter()
        .chain(audio.into_iter().flat_map(|a| &a.samples))
        .map(|s| (s.offset, s.offset + u64::from(s.size)))
        .collect();
    ranges.sort_unstable();
    match ranges.windows(2).find(|w| w[1].0 < w[0].1) {
        Some(w) => err(format!(
            "samples overlap in the file (bytes {}..{} and {}..{})",
            w[0].0, w[0].1, w[1].0, w[1].1
        )),
        None => Ok(()),
    }
}

fn single_codec(trak: &Trak) -> Result<&Codec, LoadError> {
    match trak.mdia.minf.stbl.stsd.codecs.as_slice() {
        [codec] => Ok(codec),
        [] => err(format!("track {} has no sample description", trak.tkhd.track_id)),
        _ => err(format!(
            "track {} has more than one sample description",
            trak.tkhd.track_id
        )),
    }
}

/// Expands stts / ctts / stsc / stco / stsz / stss into one entry per sample. `video_shift` is the video edit's media time: subtracting it from the
/// composition offsets gives the first frame presentation time 0 (negative offsets, trun v1).
fn build_track(trak: &Trak, media: &MediaData, video_shift: Option<u64>) -> Result<Track, LoadError> {
    let is_video = video_shift.is_some();
    let id = trak.tkhd.track_id;
    let stbl = &trak.mdia.minf.stbl;
    let timescale = trak.mdia.mdhd.timescale;
    if timescale == 0 {
        return err(format!("track {id}: timescale is 0"));
    }

    // Before expanding anything: every sample has bytes, and together they fit in `mdat`. With
    // no overlap (checked later) this bounds the sample count by the file size.
    let (count, total, empty) = match &stbl.stsz.samples {
        mp4_atom::StszSamples::Identical { count, size } => (
            u64::from(*count),
            u64::from(*count) * u64::from(*size),
            *count > 0 && *size == 0,
        ),
        mp4_atom::StszSamples::Different { sizes } => (
            sizes.len() as u64,
            sizes.iter().map(|&s| u64::from(s)).sum(),
            sizes.contains(&0),
        ),
    };
    if count > u64::from(MAX_SAMPLES) {
        return err(format!("track {id}: too many samples ({count})"));
    }
    if empty {
        return err(format!("track {id}: a sample has size 0"));
    }
    if total > media.total() {
        return err(format!(
            "track {id}: samples add up to {total} bytes, more than the {} bytes of 'mdat'",
            media.total()
        ));
    }
    let sizes: Vec<u32> = match &stbl.stsz.samples {
        mp4_atom::StszSamples::Identical { count, size } => vec![*size; *count as usize],
        mp4_atom::StszSamples::Different { sizes } => sizes.clone(),
    };
    let count = sizes.len();

    // Decode times.
    let mut durations = Vec::with_capacity(count);
    for e in &stbl.stts.entries {
        let n = e.sample_count as usize;
        if durations.len() + n > count {
            return err(format!("track {id}: stts describes more samples than stsz"));
        }
        durations.extend(std::iter::repeat_n(e.sample_delta, n));
    }
    if durations.len() != count {
        return err(format!(
            "track {id}: stts describes {} samples, stsz {count}",
            durations.len()
        ));
    }

    // Composition offsets.
    let mut ctts = Vec::with_capacity(count);
    if let Some(c) = &stbl.ctts {
        for e in &c.entries {
            let n = e.sample_count as usize;
            if ctts.len() + n > count {
                return err(format!("track {id}: ctts describes more samples than stsz"));
            }
            ctts.extend(std::iter::repeat_n(e.sample_offset, n));
        }
        if ctts.len() != count {
            return err(format!(
                "track {id}: ctts describes {} samples, stsz {count}",
                ctts.len()
            ));
        }
    } else {
        ctts.resize(count, 0);
    }

    let shift = i64::try_from(video_shift.unwrap_or(0))
        .map_err(|_| LoadError(format!("track {id}: edit list out of range")))?;

    // Offsets from chunks.
    let chunk_offsets: Vec<u64> = match (&stbl.stco, &stbl.co64) {
        (Some(s), _) => s.entries.iter().map(|&o| u64::from(o)).collect(),
        (None, Some(c)) => c.entries.clone(),
        (None, None) => return err(format!("track {id}: no chunk offset table")),
    };
    let stsc = &stbl.stsc.entries;
    if stsc.is_empty() && count > 0 {
        return err(format!("track {id}: empty stsc"));
    }
    let mut offsets = Vec::with_capacity(count);
    for (i, entry) in stsc.iter().enumerate() {
        let first = entry.first_chunk as usize;
        let last = match stsc.get(i + 1) {
            Some(next) => next.first_chunk as usize,
            None => chunk_offsets.len() + 1,
        };
        if first == 0 || last < first || last > chunk_offsets.len() + 1 {
            return err(format!("track {id}: invalid stsc entry"));
        }
        for chunk in first..last {
            let mut off = chunk_offsets[chunk - 1];
            for _ in 0..entry.samples_per_chunk {
                let Some(&size) = sizes.get(offsets.len()) else {
                    return err(format!("track {id}: stsc describes more samples than stsz"));
                };
                offsets.push(off);
                off = off.saturating_add(u64::from(size));
            }
        }
    }
    if offsets.len() != count {
        return err(format!(
            "track {id}: stsc describes {} samples, stsz {count}",
            offsets.len()
        ));
    }

    let mut sync = match &stbl.stss {
        Some(stss) => {
            let mut v = vec![false; count];
            for &n in &stss.entries {
                match (n as usize).checked_sub(1).and_then(|i| v.get_mut(i)) {
                    Some(slot) => *slot = true,
                    None => return err(format!("track {id}: stss refers to sample {n} of {count}")),
                }
            }
            v
        }
        None => vec![true; count],
    };
    if !is_video {
        sync.iter_mut().for_each(|s| *s = true);
    }

    let mut samples = Vec::with_capacity(count);
    let mut dts = 0u64;
    for i in 0..count {
        let end = offsets[i].checked_add(u64::from(sizes[i]));
        if end.is_none_or(|e| !media.contains(offsets[i], e)) {
            return err(format!("track {id}: sample {} lies outside 'mdat'", i + 1));
        }
        let range = || {
            LoadError(format!(
                "track {id}: sample {}: composition time out of range",
                i + 1
            ))
        };
        let cts = ctts[i].checked_sub(shift).ok_or_else(range)?;
        i64::try_from(dts)
            .ok()
            .and_then(|d| d.checked_add(cts))
            .ok_or_else(range)?;
        samples.push(Sample {
            offset: offsets[i],
            size: sizes[i],
            dts,
            duration: durations[i],
            cts,
            sync: sync[i],
        });
        dts = dts
            .checked_add(u64::from(durations[i]))
            .ok_or_else(|| LoadError(format!("track {id}: duration overflow")))?;
    }

    Ok(Track {
        track_id: id,
        timescale,
        samples,
        trak: trak.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{craft, fixture};

    #[test]
    fn too_many_top_level_boxes_are_rejected() {
        let tiled = |n: usize| Bytes::from(b"\0\0\0\x08free".repeat(n));
        let e = parse(tiled(MAX_TOP_LEVEL_BOXES + 1)).unwrap_err();
        assert!(e.0.contains("top-level boxes"), "{e}");
        // At the cap the file is read through (and has no 'moov').
        let e = parse(tiled(MAX_TOP_LEVEL_BOXES)).unwrap_err();
        assert!(e.0.contains("no 'moov' box"), "{e}");
    }

    #[test]
    fn parses_h264_with_bframes() {
        let s = parse(fixture("aligned-180-h264.mp4")).unwrap();
        assert_eq!(s.video.samples.len(), 240);
        assert_eq!(s.video_info.width, 320);
        assert_eq!(s.video_info.height, 180);
        assert!(s.video_info.codecs.starts_with("avc1.64"));
        assert!(s.audio.is_none());
        // One keyframe per second (GOP 30 at 30 fps).
        let keys: Vec<f64> = s
            .video
            .samples
            .iter()
            .filter(|x| x.sync)
            .map(|x| s.video.seconds(x.pts()))
            .collect();
        assert_eq!(keys.len(), 8);
        assert!(
            keys.iter().enumerate().all(|(i, t)| (t - i as f64).abs() < 1e-6),
            "{keys:?}"
        );
        // B-frames: some composition offsets are negative after the edit list shift.
        assert!(s.video.samples.iter().any(|x| x.cts < 0));
        assert!((s.video.duration_seconds() - 8.0).abs() < 1e-6);
    }

    #[test]
    fn parses_audio_track() {
        let s = parse(fixture("audio-180-h264.mp4")).unwrap();
        let (a, info) = s.audio.as_ref().unwrap();
        assert_eq!(info.codecs, "mp4a.40.2");
        assert!(a.samples.iter().all(|x| x.sync));
        assert!((a.duration_seconds() - 8.0).abs() < 0.1);
    }

    fn raw_audio_count(s: &Source) -> usize {
        let trak = s
            .moov
            .trak
            .iter()
            .find(|t| t.mdia.hdlr.handler == FourCC::new(b"soun"))
            .unwrap();
        match &trak.mdia.minf.stbl.stsz.samples {
            mp4_atom::StszSamples::Identical { count, .. } => *count as usize,
            mp4_atom::StszSamples::Different { sizes } => sizes.len(),
        }
    }

    #[test]
    fn aac_priming_is_trimmed() {
        // elst media_time 1024: the first AAC frame (1024 samples) is encoder delay.
        let s = parse(fixture("audio-90-h264.mp4")).unwrap();
        let (a, _) = s.audio.as_ref().unwrap();
        assert_eq!(a.samples.len(), raw_audio_count(&s) - 1);
        assert_eq!(a.samples[0].dts, 0);
        assert_eq!(a.samples[1].dts, 1024);
        // Video still starts at 0.
        assert_eq!(s.video.samples[0].pts(), 0);
    }

    #[test]
    fn initial_empty_edit_delays_audio() {
        // ffmpeg folds the priming into the empty edit: 21026 / 44100 s = 0.5 s - 1024 samples.
        let s = parse(fixture("edit-90-h264.mp4")).unwrap();
        let (a, _) = s.audio.as_ref().unwrap();
        assert_eq!(a.samples.len(), raw_audio_count(&s));
        assert_eq!(a.samples[0].dts, 21026);
        let first_real = a.seconds(a.samples[1].dts as i64);
        assert!((first_real - 0.5).abs() < 1e-3, "{first_real}");
    }

    #[test]
    fn edit_offsets() {
        let e = |empty, media_time| Edit { empty, media_time };
        // Audio priming only.
        assert_eq!(e(0, 1024).offset_from(&e(0, 0), 1000, 48000), -1024);
        // Empty edit of 0.5 s (movie timescale 1000) in a 48 kHz track.
        assert_eq!(e(500, 0).offset_from(&e(0, 0), 1000, 48000), 24000);
        // Video delayed by 0.25 s: audio moves earlier relative to it.
        assert_eq!(e(0, 0).offset_from(&e(250, 0), 1000, 48000), -12000);
    }

    fn audio_track(n: usize, duration: u32) -> Track {
        Track {
            track_id: 2,
            timescale: 48000,
            samples: (0..n)
                .map(|i| Sample {
                    offset: 0,
                    size: 1,
                    dts: i as u64 * u64::from(duration),
                    duration,
                    cts: 0,
                    sync: true,
                })
                .collect(),
            trak: Trak::default(),
        }
    }

    #[test]
    fn audio_alignment() {
        // Opus-like pre-skip 312 in 960-sample frames: nothing is fully hidden, the first
        // frame starts at 0 (312 samples, 6.5 ms, early).
        let mut t = audio_track(4, 960);
        align_audio(&mut t, -312).unwrap();
        assert_eq!(
            t.samples.iter().map(|s| s.dts).collect::<Vec<_>>(),
            [0, 960, 1920, 2880]
        );
        // Two full frames hidden, the third straddles 0.
        let mut t = audio_track(4, 1024);
        align_audio(&mut t, -2100).unwrap();
        assert_eq!(t.samples.iter().map(|s| s.dts).collect::<Vec<_>>(), [0, 1024]);
        // Everything hidden.
        let mut t = audio_track(2, 1024);
        align_audio(&mut t, -5000).unwrap();
        assert!(t.samples.is_empty());
        // Delay.
        let mut t = audio_track(2, 1024);
        align_audio(&mut t, 100).unwrap();
        assert_eq!(t.samples[0].dts, 100);
        let mut t = audio_track(1, 1024);
        t.samples[0].dts = u64::MAX - 5;
        assert!(align_audio(&mut t, 100).is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(Bytes::from_static(b"")).is_err());
        assert!(parse(Bytes::from_static(b"\0\0\0\x08ftyp")).is_err());
        assert!(parse(Bytes::from_static(b"\0\0\0\x09ftypxx")).is_err());
        assert!(parse(Bytes::from_static(b"\0\0\0\x01moov")).is_err());
        assert!(
            parse(Bytes::from_static(
                b"\0\0\0\x01moov\xff\xff\xff\xff\xff\xff\xff\xff"
            ))
            .is_err()
        );
    }

    #[test]
    fn truncated_file_does_not_panic() {
        let full = fixture("audio-90-h264.mp4");
        // faststart: moov is near the start, so cutting the tail leaves samples outside the file.
        for cut in [16, 100, 1000, 5000, full.len() / 2, full.len() - 1] {
            assert!(parse(full.slice(..cut)).is_err(), "cut at {cut}");
        }
    }

    fn video_stbl(m: &mut Moov) -> &mut mp4_atom::Stbl {
        let t = m
            .trak
            .iter_mut()
            .find(|t| t.mdia.hdlr.handler == FourCC::new(b"vide"))
            .unwrap();
        &mut t.mdia.minf.stbl
    }

    #[test]
    fn crafted_tables_are_rejected() {
        // Unchanged, the helper gives a file that loads.
        assert!(parse(craft("aligned-180-h264.mp4", |_| {})).is_ok());

        // One sample per chunk, every chunk at the same offset: samples overlap.
        let e = parse(craft("aligned-180-h264.mp4", |m| {
            let stbl = video_stbl(m);
            let stco = stbl.stco.as_mut().unwrap();
            stco.entries = vec![stco.entries[0]; 240];
            stbl.stsc.entries = vec![mp4_atom::StscEntry {
                first_chunk: 1,
                samples_per_chunk: 1,
                sample_description_index: 1,
            }];
        }))
        .unwrap_err();
        assert!(e.0.contains("overlap"), "{e}");

        // The reviewer's case: one tiny sample repeated 20 million times from one chunk. Rejected
        // before anything is expanded.
        let e = parse(craft("aligned-180-h264.mp4", |m| {
            let stbl = video_stbl(m);
            let n = 20_000_000;
            stbl.stsz.samples = mp4_atom::StszSamples::Identical { count: n, size: 16 };
            stbl.stts.entries = vec![mp4_atom::SttsEntry {
                sample_count: n,
                sample_delta: 1,
            }];
            stbl.ctts = None;
            stbl.stss = None;
            stbl.stsc.entries = vec![mp4_atom::StscEntry {
                first_chunk: 1,
                samples_per_chunk: n,
                sample_description_index: 1,
            }];
        }))
        .unwrap_err();
        assert!(e.0.contains("more than the"), "{e}");

        // Sizes of zero would let the count grow without using bytes.
        let e = parse(craft("aligned-180-h264.mp4", |m| {
            if let mp4_atom::StszSamples::Different { sizes } = &mut video_stbl(m).stsz.samples {
                sizes[3] = 0;
            }
        }))
        .unwrap_err();
        assert!(e.0.contains("size 0"), "{e}");

        // A chunk pointing into `moov`: inside the file but not media data.
        let e = parse(craft("aligned-180-h264.mp4", |m| {
            video_stbl(m).stco.as_mut().unwrap().entries[0] = 40;
        }))
        .unwrap_err();
        assert!(e.0.contains("outside 'mdat'"), "{e}");
    }

    #[test]
    fn composition_overflow_is_an_error() {
        let e = parse(craft("aligned-180-h264.mp4", |m| {
            let t = m
                .trak
                .iter_mut()
                .find(|t| t.mdia.hdlr.handler == FourCC::new(b"vide"))
                .unwrap();
            t.edts.as_mut().unwrap().elst.as_mut().unwrap().entries[0].media_time = Some(i64::MAX as u64);
            t.mdia.minf.stbl.ctts.as_mut().unwrap().entries[0].sample_offset = -5;
        }))
        .unwrap_err();
        assert!(e.0.contains("composition time out of range"), "{e}");
    }

    #[test]
    fn flipped_bytes_do_not_panic() {
        let full = fixture("audio-90-h264.mp4").to_vec();
        for i in (0..4000).step_by(7) {
            let mut v = full.clone();
            v[i] ^= 0x5a;
            let _ = parse(Bytes::from(v));
        }
    }
}

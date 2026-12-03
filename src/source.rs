//! Reads one rendition MP4: finds `moov`, expands the sample tables and keeps the file bytes so
//! that samples can be sliced out without another read.

use bytes::Bytes;
use mp4_atom::{Atom, Codec, Decode, FourCC, Moov, Trak};

use crate::codec::{self, AudioInfo, VideoInfo};

/// `sample_depends_on = 2` (does not depend on others): a sync sample.
pub const SYNC_FLAGS: u32 = 0x0200_0000;
/// `sample_depends_on = 1` and `sample_is_non_sync_sample = 1`.
pub const NON_SYNC_FLAGS: u32 = 0x0101_0000;

/// Hard limit on samples per track, so a corrupt `stsz` cannot make us allocate without bound.
const MAX_SAMPLES: u32 = 20_000_000;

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
    pub fn pts(&self) -> i64 {
        self.dts as i64 + self.cts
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

    pub fn data<'a>(&self, file: &'a Bytes, s: &Sample) -> &'a [u8] {
        // Bounds were checked when the table was built.
        &file[s.offset as usize..s.offset as usize + s.size as usize]
    }
}

#[derive(Debug, Clone)]
pub struct Source {
    pub data: Bytes,
    pub moov: Moov,
    pub video: Track,
    pub video_info: VideoInfo,
    pub audio: Option<(Track, AudioInfo)>,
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

/// Byte range of each top-level box: (kind, start of box, end of box).
fn top_level_boxes(data: &[u8]) -> Result<Vec<(FourCC, usize, usize)>, LoadError> {
    let mut boxes = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let rest = &data[pos..];
        if rest.len() < 8 {
            return err(format!("truncated box header at byte {pos}"));
        }
        let size32 = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
        let kind = FourCC::new(&[rest[4], rest[5], rest[6], rest[7]]);
        let (size, header) = match size32 {
            0 => (rest.len() as u64, 8u64),
            1 => {
                if rest.len() < 16 {
                    return err(format!("truncated large box header at byte {pos}"));
                }
                let mut b = [0u8; 8];
                b.copy_from_slice(&rest[8..16]);
                (u64::from_be_bytes(b), 16)
            }
            n => (u64::from(n), 8),
        };
        if size < header || size > rest.len() as u64 {
            return err(format!("box '{kind}' at byte {pos} has invalid size {size}"));
        }
        let end = pos + size as usize;
        boxes.push((kind, pos, end));
        pos = end;
    }
    Ok(boxes)
}

/// Parses a whole MP4 file held in memory.
pub fn parse(data: Bytes) -> Result<Source, LoadError> {
    let boxes = top_level_boxes(&data)?;
    let mut moovs = boxes.iter().filter(|b| b.0 == Moov::KIND);
    let Some(&(_, start, end)) = moovs.next() else {
        return err("no 'moov' box (is this an MP4 file?)");
    };
    if moovs.next().is_some() {
        return err("more than one 'moov' box");
    }
    if boxes.iter().any(|b| b.0 == FourCC::new(b"moof")) {
        return err("fragmented MP4 input is not supported; provide a regular (progressive) MP4");
    }
    let moov = Moov::decode(&mut &data[start..end]).map_err(|e| LoadError(format!("invalid 'moov': {e}")))?;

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

    let video_codec = single_codec(video)?;
    let video_info = codec::video_info(video_codec).map_err(LoadError)?;
    let video = build_track(video, data.len() as u64, true)?;
    if video.samples.is_empty() {
        return err("video track has no samples");
    }
    if !video.samples[0].sync {
        return err("first video sample is not a keyframe");
    }

    let audio = match audio {
        Some(trak) => {
            let info = codec::audio_info(single_codec(trak)?).map_err(LoadError)?;
            let track = build_track(trak, data.len() as u64, false)?;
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

    Ok(Source {
        data,
        moov,
        video,
        video_info,
        audio,
    })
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

/// Expands stts / ctts / stsc / stco / stsz / stss into one entry per sample.
fn build_track(trak: &Trak, file_len: u64, is_video: bool) -> Result<Track, LoadError> {
    let id = trak.tkhd.track_id;
    let stbl = &trak.mdia.minf.stbl;
    let timescale = trak.mdia.mdhd.timescale;
    if timescale == 0 {
        return err(format!("track {id}: timescale is 0"));
    }

    let sizes: Vec<u32> = match &stbl.stsz.samples {
        mp4_atom::StszSamples::Identical { count, size } => {
            if *count > MAX_SAMPLES {
                return err(format!("track {id}: too many samples ({count})"));
            }
            vec![*size; *count as usize]
        }
        mp4_atom::StszSamples::Different { sizes } => sizes.clone(),
    };
    let count = sizes.len();
    if count as u64 > u64::from(MAX_SAMPLES) {
        return err(format!("track {id}: too many samples ({count})"));
    }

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

    // Edit list: the first non-empty edit says where presentation starts (B-frame delay).
    // Shifting the composition offsets by it gives presentation time 0 for the first frame,
    // the CMAF way (negative offsets in trun version 1). Audio priming is left as is.
    let shift = if is_video {
        trak.edts
            .as_ref()
            .and_then(|e| e.elst.as_ref())
            .and_then(|elst| elst.entries.iter().find_map(|e| e.media_time))
            .unwrap_or(0)
    } else {
        0
    };
    let shift = i64::try_from(shift).map_err(|_| LoadError(format!("track {id}: edit list out of range")))?;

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
        if end.is_none_or(|e| e > file_len) {
            return err(format!("track {id}: sample {} lies outside the file", i + 1));
        }
        samples.push(Sample {
            offset: offsets[i],
            size: sizes[i],
            dts,
            duration: durations[i],
            cts: ctts[i] - shift,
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
    use crate::test_util::fixture;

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

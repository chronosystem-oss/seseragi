//! Writes the CMAF init segment and media segments (moof + mdat) from expanded sample tables.

use bytes::Bytes;
use mp4_atom::{
    Encode, FourCC, Ftyp, Mdia, Mfhd, Minf, Moof, Moov, Mvex, Stbl, Stco, Tfdt, Tfhd, Traf, Trak, Trex, Trun,
    TrunEntry, TrunSamples,
};

use crate::source::{NON_SYNC_FLAGS, ReadAt, SYNC_FLAGS, Sample, Source, Track};

fn fragment_trak(t: &Track) -> Trak {
    let src = &t.trak;
    let mut tkhd = src.tkhd.clone();
    tkhd.duration = 0;
    let mut mdhd = src.mdia.mdhd.clone();
    mdhd.duration = 0;
    Trak {
        tkhd,
        mdia: Mdia {
            mdhd,
            hdlr: src.mdia.hdlr.clone(),
            minf: Minf {
                vmhd: src.mdia.minf.vmhd.clone(),
                smhd: src.mdia.minf.smhd.clone(),
                dinf: src.mdia.minf.dinf.clone(),
                stbl: Stbl {
                    stsd: src.mdia.minf.stbl.stsd.clone(),
                    stco: Some(Stco::default()),
                    ..Default::default()
                },
                ..Default::default()
            },
        },
        ..Default::default()
    }
}

/// `ftyp` + `moov` (with `mvex`), no samples.
pub fn init_segment(src: &Source) -> Result<Bytes, String> {
    let mut tracks = vec![&src.video];
    if let Some((a, _)) = &src.audio {
        tracks.push(a);
    }
    let mut mvhd = src.moov.mvhd.clone();
    mvhd.duration = 0;
    mvhd.next_track_id = tracks
        .iter()
        .map(|t| t.track_id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let moov = Moov {
        mvhd,
        trak: tracks.iter().map(|t| fragment_trak(t)).collect(),
        mvex: Some(Mvex {
            mehd: None,
            trex: tracks
                .iter()
                .map(|t| Trex {
                    track_id: t.track_id,
                    default_sample_description_index: 1,
                    ..Default::default()
                })
                .collect(),
        }),
        ..Default::default()
    };
    let ftyp = Ftyp {
        major_brand: FourCC::new(b"iso6"),
        minor_version: 0,
        compatible_brands: vec![FourCC::new(b"iso6"), FourCC::new(b"cmfc"), FourCC::new(b"mp41")],
    };
    let mut out = Vec::new();
    ftyp.encode(&mut out).map_err(|e| e.to_string())?;
    moov.encode(&mut out).map_err(|e| e.to_string())?;
    Ok(Bytes::from(out))
}

/// The samples of one track that go into a segment.
pub struct Run<'a> {
    pub track_id: u32,
    pub samples: &'a [Sample],
    pub video: bool,
}

/// One media segment: `moof` with one `traf` per run, then a single `mdat`. Sample bytes come from
/// `file`, which may have changed since the tables were read: every read is checked.
pub fn media_segment(file: &dyn ReadAt, sequence: u32, runs: &[Run<'_>]) -> Result<Bytes, String> {
    let mut trafs = Vec::new();
    let mut payload_len = 0usize;
    for run in runs.iter().filter(|r| !r.samples.is_empty()) {
        let entries = run
            .samples
            .iter()
            .map(|s| TrunEntry {
                duration: Some(s.duration),
                size: Some(s.size),
                flags: Some(if s.sync || !run.video {
                    SYNC_FLAGS
                } else {
                    NON_SYNC_FLAGS
                }),
                cts: run.video.then_some(s.cts),
            })
            .collect();
        trafs.push(Traf {
            tfhd: Tfhd {
                track_id: run.track_id,
                default_base_is_moof: true,
                ..Default::default()
            },
            tfdt: Some(Tfdt {
                base_media_decode_time: run.samples[0].dts,
            }),
            trun: vec![Trun {
                data_offset: Some(0),
                samples: TrunSamples::Explicit(entries),
            }],
            ..Default::default()
        });
        payload_len += run.samples.iter().map(|s| s.size as usize).sum::<usize>();
    }
    let mut moof = Moof {
        mfhd: Mfhd {
            sequence_number: sequence,
        },
        traf: trafs,
    };

    let mut probe = Vec::new();
    moof.encode(&mut probe).map_err(|e| e.to_string())?;
    let mdat_header = 8usize;
    let mut offset = probe.len() + mdat_header;
    for (traf, run) in moof
        .traf
        .iter_mut()
        .zip(runs.iter().filter(|r| !r.samples.is_empty()))
    {
        traf.trun[0].data_offset = Some(i32::try_from(offset).map_err(|_| "moof too large")?);
        offset += run.samples.iter().map(|s| s.size as usize).sum::<usize>();
    }

    let mdat_size = u32::try_from(payload_len + mdat_header).map_err(|_| "segment larger than 4 GiB")?;
    let mut out = Vec::with_capacity(probe.len() + mdat_header + payload_len);
    moof.encode(&mut out).map_err(|e| e.to_string())?;
    debug_assert_eq!(out.len(), probe.len());
    out.extend_from_slice(&mdat_size.to_be_bytes());
    out.extend_from_slice(b"mdat");
    for run in runs {
        append_samples(&mut out, file, run.samples)?;
    }
    if out.len() != probe.len() + mdat_header + payload_len {
        return Err("sample sizes changed while reading".into());
    }
    Ok(Bytes::from(out))
}

/// Copies the samples in order. Interleaved files keep a run's samples close together, so one
/// read covers them; a run scattered across the file is read sample by sample.
fn append_samples(out: &mut Vec<u8>, file: &dyn ReadAt, samples: &[Sample]) -> Result<(), String> {
    let Some(start) = samples.iter().map(|s| s.offset).min() else {
        return Ok(());
    };
    let end = samples
        .iter()
        .map(|s| s.offset + u64::from(s.size))
        .max()
        .unwrap_or(start);
    let payload: u64 = samples.iter().map(|s| u64::from(s.size)).sum();
    let read = |off: u64, len: u64| {
        file.read_at(off, len as usize)
            .map_err(|e| format!("cannot read {len} bytes at {off}: {e}"))
    };
    if end - start <= payload.saturating_mul(2).saturating_add(64 << 10) {
        let span = read(start, end - start)?;
        for s in samples {
            let at = (s.offset - start) as usize;
            out.extend_from_slice(&span[at..at + s.size as usize]);
        }
    } else {
        for s in samples {
            out.extend_from_slice(&read(s.offset, u64::from(s.size))?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::parse;
    use crate::test_util::fixture;
    use mp4_atom::{Any, Decode};

    fn top_kinds(mut b: &[u8]) -> Vec<String> {
        let mut v = Vec::new();
        while !b.is_empty() {
            let atom = Any::decode(&mut b).unwrap();
            v.push(format!("{atom:?}").split(['(', ' ']).next().unwrap().to_string());
        }
        v
    }

    #[test]
    fn init_roundtrips() {
        let src = parse(fixture("audio-90-h264.mp4")).unwrap();
        let init = init_segment(&src).unwrap();
        let mut b = &init[..];
        let ftyp = Ftyp::decode(&mut b).unwrap();
        assert_eq!(ftyp.major_brand, FourCC::new(b"iso6"));
        let moov = Moov::decode(&mut b).unwrap();
        assert!(b.is_empty());
        assert_eq!(moov.trak.len(), 2);
        assert_eq!(moov.mvex.unwrap().trex.len(), 2);
        assert!(moov.trak.iter().all(|t| t.edts.is_none()));
    }

    #[test]
    fn segment_offsets_point_at_samples() {
        let file = fixture("audio-90-h264.mp4");
        let src = parse(file.clone()).unwrap();
        let (audio, _) = src.audio.as_ref().unwrap();
        let v = &src.video.samples[..30];
        let a = &audio.samples[..20];
        let seg = media_segment(
            &file,
            1,
            &[
                Run {
                    track_id: src.video.track_id,
                    samples: v,
                    video: true,
                },
                Run {
                    track_id: audio.track_id,
                    samples: a,
                    video: false,
                },
            ],
        )
        .unwrap();
        assert_eq!(top_kinds(&seg), ["Moof", "Mdat"]);
        let moof = Moof::decode(&mut &seg[..]).unwrap();
        let first_video = file.read_at(v[0].offset, v[0].size as usize).unwrap();
        let off = moof.traf[0].trun[0].data_offset.unwrap() as usize;
        assert_eq!(&seg[off..off + first_video.len()], &first_video[..]);
        let first_audio = file.read_at(a[0].offset, a[0].size as usize).unwrap();
        let off = moof.traf[1].trun[0].data_offset.unwrap() as usize;
        assert_eq!(&seg[off..off + first_audio.len()], &first_audio[..]);
        let TrunSamples::Explicit(e) = &moof.traf[0].trun[0].samples else {
            panic!()
        };
        assert_eq!(e[0].flags, Some(SYNC_FLAGS));
        assert_eq!(e[1].flags, Some(NON_SYNC_FLAGS));
    }
}

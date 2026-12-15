/*
 * seseragi
 * align.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Checks that the renditions of one video line up and picks the common cut points.

use crate::source::Track;

/// Sample indices at which each segment starts, one list per rendition (all the same length).
#[derive(Debug, PartialEq)]
pub struct Cuts(pub Vec<Vec<usize>>);

/// `names` and `videos` are parallel. Fails with a reason a person can act on.
pub fn plan(names: &[&str], videos: &[&Track], target: f64) -> Result<Cuts, String> {
    assert_eq!(names.len(), videos.len());
    let Some(first) = videos.first() else {
        return Err("no renditions".into());
    };

    // Durations equal within one frame.
    let d0 = first.duration_seconds();
    for (name, t) in names.iter().zip(videos).skip(1) {
        let d = t.duration_seconds();
        let frame = first.frame_seconds().max(t.frame_seconds());
        if (d - d0).abs() > frame + 1e-6 {
            return Err(format!(
                "duration of '{name}' is {d:.3} s but '{}' is {d0:.3} s (must match within one frame)",
                names[0]
            ));
        }
    }

    let tol = videos
        .iter()
        .map(|t| t.frame_seconds())
        .fold(f64::INFINITY, f64::min)
        / 2.0;
    let keys: Vec<Vec<(f64, usize)>> = videos
        .iter()
        .map(|t| {
            let mut k: Vec<(f64, usize)> = t
                .samples
                .iter()
                .enumerate()
                .filter(|(_, s)| s.sync)
                .map(|(i, s)| (t.seconds(s.pts()), i))
                .collect();
            k.sort_by(|a, b| a.0.total_cmp(&b.0));
            k
        })
        .collect();
    for (name, k) in names.iter().zip(&keys) {
        if k.first().is_none_or(|(t, _)| t.abs() > tol) {
            return Err(format!("'{name}' does not start with a keyframe at time 0"));
        }
    }

    let find = |k: &[(f64, usize)], t: f64| -> Option<usize> {
        let i = k.partition_point(|(x, _)| *x < t - tol);
        k.get(i)
            .filter(|(x, _)| (x - t).abs() <= tol)
            .map(|(_, idx)| *idx)
    };

    // Keyframe times present in every rendition.
    let common: Vec<f64> = keys[0]
        .iter()
        .map(|(t, _)| *t)
        .filter(|&t| keys[1..].iter().all(|k| find(k, t).is_some()))
        .collect();

    if common.first().is_none_or(|t| t.abs() > tol) {
        return Err(format!(
            "the renditions do not share a keyframe at time 0 ({} of {} keyframes of '{}' are in every \
             rendition): keyframes are not aligned",
            common.len(),
            keys[0].len(),
            names[0]
        ));
    }
    let mut cut_times = vec![0.0];
    for &t in &common[1..] {
        if t - cut_times[cut_times.len() - 1] + tol >= target {
            cut_times.push(t);
        }
    }
    // A short tail (a lone keyframe after the last full segment, say) joins the segment before
    // it: alone, its few bytes over a few milliseconds would set the peak BANDWIDTH.
    if let [.., before, last] = cut_times[..]
        && d0 - last < target / 2.0
        && d0 - before <= 2.0 * target
    {
        cut_times.pop();
    }

    let mut ends = cut_times[1..].to_vec();
    ends.push(d0);
    let longest = cut_times
        .iter()
        .zip(&ends)
        .map(|(s, e)| e - s)
        .fold(0.0, f64::max);
    if longest > 2.0 * target + tol {
        return Err(format!(
            "a segment would be {longest:.3} s, over twice segment_seconds ({target} s): keyframes are \
             too sparse or not aligned across renditions ({} of {} keyframes of '{}' are in every \
             rendition); encode all renditions with the same fixed GOP and scene-cut detection off",
            common.len(),
            keys[0].len(),
            names[0]
        ));
    }

    let mut cuts = Vec::with_capacity(keys.len());
    for (name, k) in names.iter().zip(&keys) {
        let starts: Vec<usize> = cut_times
            .iter()
            .map(|&t| find(k, t).expect("common keyframe"))
            .collect();
        // Presentation order of keyframes must match decode order (closed GOPs).
        if starts.windows(2).any(|w| w[0] >= w[1]) {
            return Err(format!(
                "'{name}': keyframes are not in decode order (corrupt composition offsets?)"
            ));
        }
        cuts.push(starts);
    }
    Ok(Cuts(cuts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{Sample, parse};
    use crate::test_util::fixture;

    fn synthetic(frames: usize, gop: usize, timescale: u32, delta: u32) -> Track {
        let samples = (0..frames)
            .map(|i| Sample {
                offset: 0,
                size: 0,
                dts: i as u64 * u64::from(delta),
                duration: delta,
                cts: 0,
                sync: i % gop == 0,
            })
            .collect();
        Track {
            track_id: 1,
            timescale,
            samples,
            trak: Default::default(),
        }
    }

    #[test]
    fn cuts_every_target_seconds() {
        let a = synthetic(300, 30, 15360, 512); // 10 s, keyframe every 1 s
        let b = synthetic(300, 30, 90000, 3000); // same times, other timescale
        let c = plan(&["a", "b"], &[&a, &b], 4.0).unwrap();
        assert_eq!(c.0[0], vec![0, 120, 240]);
        assert_eq!(c.0[1], vec![0, 120, 240]);
    }

    #[test]
    fn short_tail_joins_the_previous_segment() {
        // 4 s and one frame at 30 fps, keyframe every second: the frame at 4.0 s is a keyframe.
        let a = synthetic(121, 30, 15360, 512);
        let c = plan(&["a"], &[&a], 2.0).unwrap();
        assert_eq!(c.0[0], vec![0, 60]);
        // Half a segment or more stays on its own.
        let a = synthetic(150, 30, 15360, 512);
        assert_eq!(plan(&["a"], &[&a], 2.0).unwrap().0[0], vec![0, 60, 120]);
        // Joined only while the result stays within twice the target.
        let a = synthetic(301, 150, 15360, 512);
        assert_eq!(plan(&["a"], &[&a], 5.0).unwrap().0[0], vec![0, 150]);
        let a = synthetic(240, 119, 15360, 512);
        assert_eq!(plan(&["a"], &[&a], 2.0).unwrap().0[0], vec![0, 119, 238]);
    }

    #[test]
    fn no_common_keyframe_is_an_error_not_a_panic() {
        // Each starts within half a frame of 0, but 0.8 frames apart from each other.
        let mut a = synthetic(60, 30, 15360, 512);
        let mut b = synthetic(60, 30, 15360, 512);
        a.samples.iter_mut().for_each(|s| s.cts = 200);
        b.samples.iter_mut().for_each(|s| s.cts = -200);
        let e = plan(&["a", "b"], &[&a, &b], 1.0).unwrap_err();
        assert!(e.contains("time 0"), "{e}");
    }

    #[test]
    fn rejects_keyframes_out_of_decode_order() {
        // Found by fuzzing: corrupt composition offsets put a later keyframe before an earlier one.
        let mut a = synthetic(120, 30, 15360, 512);
        // Keyframes at decode 1 s and 2 s swap their presentation times.
        a.samples[30].cts = 15360;
        a.samples[60].cts = -15360;
        let e = plan(&["a"], &[&a], 1.0).unwrap_err();
        assert!(e.contains("decode order"), "{e}");
    }

    #[test]
    fn rejects_misaligned_gop() {
        let a = synthetic(300, 30, 15360, 512);
        let b = synthetic(300, 37, 15360, 512);
        let e = plan(&["a", "b"], &[&a, &b], 2.0).unwrap_err();
        assert!(e.contains("not aligned"), "{e}");
    }

    #[test]
    fn tolerates_one_frame_of_length_difference() {
        let a = synthetic(300, 30, 15360, 512);
        let b = synthetic(299, 30, 15360, 512);
        assert!(plan(&["a", "b"], &[&a, &b], 2.0).is_ok());
        let c = synthetic(297, 30, 15360, 512);
        let e = plan(&["a", "c"], &[&a, &c], 2.0).unwrap_err();
        assert!(e.contains("duration"), "{e}");
    }

    #[test]
    fn single_rendition_with_sparse_keyframes_is_rejected() {
        let a = synthetic(300, 300, 15360, 512);
        assert!(plan(&["a"], &[&a], 2.0).is_err());
        assert!(plan(&["a"], &[&a], 6.0).is_ok());
    }

    #[test]
    fn fixtures() {
        let load = |f| parse(fixture(f)).unwrap().video;
        let (a, b, av1, hevc) = (
            load("aligned-360-h264.mp4"),
            load("aligned-180-h264.mp4"),
            load("aligned-180-av1.mp4"),
            load("aligned-180-hevc.mp4"),
        );
        let c = plan(&["a", "b", "av1", "hevc"], &[&a, &b, &av1, &hevc], 2.0).unwrap();
        assert_eq!(c.0[0].len(), 4);
        let mis = load("misaligned-90-h264.mp4");
        assert!(
            plan(&["a", "m"], &[&a, &mis], 2.0)
                .unwrap_err()
                .contains("not aligned")
        );
        let short = load("short-90-h264.mp4");
        assert!(
            plan(&["a", "s"], &[&a, &short], 2.0)
                .unwrap_err()
                .contains("duration")
        );
    }
}

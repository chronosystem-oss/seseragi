//! Narrows the master playlist to the renditions that suit the device (milestone 2).
//!
//! The player still adapts to the connection segment by segment; this only removes renditions
//! the device cannot use or asked not to get. Rules work on sizes, so every codec of a kept size
//! stays, and each rule keeps at least one size.

use axum::http::HeaderMap;

/// Renditions at or below this height count as "low" for `Save-Data: on`.
pub const SAVE_DATA_MAX_HEIGHT: u32 = 480;

/// Request headers that change the master playlist. Also the `Vary` value.
pub const VARY: &str = "Save-Data, Sec-CH-Viewport-Width, Sec-CH-DPR";
/// Client Hints the master playlist asks for.
pub const ACCEPT_CH: &str = "Sec-CH-Viewport-Width, Sec-CH-DPR";

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Hints {
    pub save_data: bool,
    /// CSS pixels.
    pub viewport_width: Option<f64>,
    pub dpr: Option<f64>,
    /// From `?max=`: largest height to list.
    pub max_height: Option<u32>,
}

impl Hints {
    pub fn from_request(headers: &HeaderMap, query: Option<&str>) -> Self {
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
        let number = |name: &str, range: std::ops::RangeInclusive<f64>| {
            header(name)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| range.contains(v))
        };
        let max_height = query.and_then(|q| {
            q.split('&')
                .filter_map(|kv| kv.strip_prefix("max="))
                .next_back()
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&v| v > 0)
        });
        Self {
            save_data: header("save-data").is_some_and(|v| v.eq_ignore_ascii_case("on")),
            viewport_width: number("sec-ch-viewport-width", 1.0..=100_000.0),
            dpr: number("sec-ch-dpr", 0.1..=16.0),
            max_height,
        }
    }

    /// Device pixels across the viewport, if the width is known (DPR defaults to 1).
    pub fn needed_width(&self) -> Option<f64> {
        self.viewport_width.map(|w| w * self.dpr.unwrap_or(1.0))
    }
}

/// Indices of `sizes` (width, height per rendition) to list, in their original order.
pub fn select(sizes: &[(u32, u32)], hints: &Hints) -> Vec<usize> {
    let mut keep: Vec<usize> = (0..sizes.len()).collect();
    if let Some(max) = hints.max_height {
        keep = at_most(sizes, keep, |(_, h)| h, max);
    }
    if hints.save_data {
        keep = at_most(sizes, keep, |(_, h)| h, SAVE_DATA_MAX_HEIGHT);
    }
    if let Some(needed) = hints.needed_width() {
        keep = fit_width(sizes, keep, needed);
    }
    keep
}

/// Keeps renditions whose `dim` is at most `limit`; if none, those of the smallest `dim`.
fn at_most(sizes: &[(u32, u32)], keep: Vec<usize>, dim: fn((u32, u32)) -> u32, limit: u32) -> Vec<usize> {
    let fits: Vec<usize> = keep.iter().copied().filter(|&i| dim(sizes[i]) <= limit).collect();
    if !fits.is_empty() {
        return fits;
    }
    let smallest = keep.iter().map(|&i| dim(sizes[i])).min();
    keep.into_iter()
        .filter(|&i| Some(dim(sizes[i])) == smallest)
        .collect()
}

/// Keeps renditions no wider than `needed`, plus the next width up (so a viewport between two
/// sizes still gets the sharper one) and always the smallest width.
fn fit_width(sizes: &[(u32, u32)], keep: Vec<usize>, needed: f64) -> Vec<usize> {
    let widths = || keep.iter().map(|&i| sizes[i].0);
    let Some(smallest) = widths().min() else {
        return keep;
    };
    let next_up = widths().filter(|&w| f64::from(w) > needed).min();
    keep.iter()
        .copied()
        .filter(|&i| {
            let w = sizes[i].0;
            f64::from(w) <= needed || Some(w) == next_up || w == smallest
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1080 AV1, 1080 H.264, 720 AV1, 720 H.264, 480 H.264, 360 H.264.
    const SIZES: [(u32, u32); 6] = [
        (1920, 1080),
        (1920, 1080),
        (1280, 720),
        (1280, 720),
        (854, 480),
        (640, 360),
    ];

    fn hints(save_data: bool, vw: Option<f64>, dpr: Option<f64>, max: Option<u32>) -> Hints {
        Hints {
            save_data,
            viewport_width: vw,
            dpr,
            max_height: max,
        }
    }

    #[test]
    fn no_hints_keeps_all() {
        assert_eq!(select(&SIZES, &Hints::default()), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn save_data_keeps_low_sizes() {
        assert_eq!(select(&SIZES, &hints(true, None, None, None)), [4, 5]);
        // Nothing at 480 or below: the smallest size, every codec of it.
        let big = [(1920, 1080), (1280, 720), (1280, 720)];
        assert_eq!(select(&big, &hints(true, None, None, None)), [1, 2]);
    }

    #[test]
    fn max_drops_taller() {
        assert_eq!(select(&SIZES, &hints(false, None, None, Some(720))), [2, 3, 4, 5]);
        assert_eq!(select(&SIZES, &hints(false, None, None, Some(719))), [4, 5]);
        assert_eq!(select(&SIZES, &hints(false, None, None, Some(100))), [5]);
    }

    #[test]
    fn viewport_keeps_next_size_up_and_both_codecs() {
        // 390 CSS px at DPR 3 = 1170 device px: 720p (1280) is the next size up.
        assert_eq!(
            select(&SIZES, &hints(false, Some(390.0), Some(3.0), None)),
            [2, 3, 4, 5]
        );
        // Exactly 1280: 720p fits, 1080p is the next size up.
        assert_eq!(
            select(&SIZES, &hints(false, Some(1280.0), None, None)),
            [0, 1, 2, 3, 4, 5]
        );
        // Tiny viewport: smallest and the one above it.
        assert_eq!(select(&SIZES, &hints(false, Some(100.0), Some(1.0), None)), [5]);
        assert_eq!(
            select(&SIZES, &hints(false, Some(700.0), Some(1.0), None)),
            [4, 5]
        );
        // Huge viewport: everything.
        assert_eq!(
            select(&SIZES, &hints(false, Some(3000.0), Some(2.0), None)),
            [0, 1, 2, 3, 4, 5]
        );
        // DPR alone says nothing about the width.
        assert_eq!(
            select(&SIZES, &hints(false, None, Some(3.0), None)),
            [0, 1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn rules_combine() {
        // Save-Data wins over a large viewport.
        assert_eq!(
            select(&SIZES, &hints(true, Some(1920.0), Some(2.0), None)),
            [4, 5]
        );
        // max=720 and a phone viewport (780 device px: 480p is the next size up).
        assert_eq!(
            select(&SIZES, &hints(false, Some(390.0), Some(2.0), Some(720))),
            [4, 5]
        );
        // max and Save-Data: the lower of the two.
        assert_eq!(select(&SIZES, &hints(true, None, None, Some(360))), [5]);
        // Everything at once never empties the list.
        assert_eq!(select(&SIZES, &hints(true, Some(10.0), Some(0.5), Some(1))), [5]);
    }

    #[test]
    fn parses_request() {
        let mut h = HeaderMap::new();
        h.insert("save-data", "On".parse().unwrap());
        h.insert("sec-ch-viewport-width", "390".parse().unwrap());
        h.insert("sec-ch-dpr", "2.625".parse().unwrap());
        let got = Hints::from_request(&h, Some("x=1&max=720"));
        assert_eq!(got, hints(true, Some(390.0), Some(2.625), Some(720)));
        assert_eq!(got.needed_width(), Some(1023.75));

        let mut bad = HeaderMap::new();
        bad.insert("save-data", "off".parse().unwrap());
        bad.insert("sec-ch-viewport-width", "-5".parse().unwrap());
        bad.insert("sec-ch-dpr", "NaN".parse().unwrap());
        assert_eq!(Hints::from_request(&bad, Some("max=abc")), Hints::default());
        assert_eq!(
            Hints::from_request(&HeaderMap::new(), Some("max=0")),
            Hints::default()
        );
    }
}

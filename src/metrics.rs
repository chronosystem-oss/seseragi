/*
 * seseragi
 * metrics.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Counters and gauges in the Prometheus text exposition format (version 0.0.4), written by hand.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// What a request asked for, as a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Master,
    Media,
    Init,
    Segment,
    Other,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Master => "master",
            Kind::Media => "media",
            Kind::Init => "init",
            Kind::Segment => "segment",
            Kind::Other => "other",
        }
    }
}

#[derive(Debug, Default)]
pub struct Metrics {
    requests: Mutex<BTreeMap<(Kind, u16), u64>>,
    bytes: Mutex<BTreeMap<Kind, u64>>,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub segment_build_errors: AtomicU64,
    pub library_builds: AtomicU64,
    /// Total and last library build time, microseconds.
    pub library_build_micros: AtomicU64,
    pub library_last_build_micros: AtomicU64,
    pub reload_success: AtomicU64,
    pub reload_failure: AtomicU64,
}

/// Values read at scrape time.
#[derive(Debug, Default, Clone, Copy)]
pub struct Gauges {
    pub videos: usize,
    pub resident_playlist: usize,
    pub resident_init: usize,
    pub resident_segment: usize,
    pub cache_bytes: usize,
    /// Segments being built on request right now (not yet in the cache).
    pub building_bytes: usize,
    pub cache_entries: usize,
    pub cache_evictions: u64,
    pub cache_rejected: u64,
    /// Configured limit and where it came from.
    pub memory_limit: Option<u64>,
    pub limit_source: &'static str,
    /// The limit in force (lower under memory pressure).
    pub effective_limit: Option<u64>,
    pub under_pressure: bool,
    pub rss: Option<u64>,
    pub peak_rss: u64,
    pub healthy: bool,
}

impl Metrics {
    pub fn request(&self, kind: Kind, status: u16, body_bytes: usize) {
        let mut r = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        *r.entry((kind, status)).or_default() += 1;
        drop(r);
        if body_bytes > 0 {
            let mut b = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
            *b.entry(kind).or_default() += body_bytes as u64;
        }
    }

    pub fn library_built(&self, took: std::time::Duration) {
        let us = took.as_micros() as u64;
        self.library_builds.fetch_add(1, Relaxed);
        self.library_build_micros.fetch_add(us, Relaxed);
        self.library_last_build_micros.store(us, Relaxed);
    }

    pub fn render(&self, g: &Gauges) -> String {
        let mut out = String::new();
        let requests = self.requests.lock().unwrap_or_else(|e| e.into_inner()).clone();
        family(
            &mut out,
            "seseragi_requests_total",
            "counter",
            "HTTP requests by kind and status.",
            requests.iter().map(|((k, s), v)| {
                (
                    format!("{{kind=\"{}\",status=\"{s}\"}}", k.as_str()),
                    v.to_string(),
                )
            }),
        );
        let bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        family(
            &mut out,
            "seseragi_response_bytes_total",
            "counter",
            "Response body bytes sent, by kind.",
            bytes
                .iter()
                .map(|(k, v)| (format!("{{kind=\"{}\"}}", k.as_str()), v.to_string())),
        );
        let one = |v: String| [(String::new(), v)];
        let count = |a: &AtomicU64| one(a.load(Relaxed).to_string());
        family(
            &mut out,
            "seseragi_segment_cache_hits_total",
            "counter",
            "Lazy segments served from the cache.",
            count(&self.cache_hits),
        );
        family(
            &mut out,
            "seseragi_segment_cache_misses_total",
            "counter",
            "Lazy segments built on request.",
            count(&self.cache_misses),
        );
        family(
            &mut out,
            "seseragi_segment_cache_evictions_total",
            "counter",
            "Segments evicted from the cache.",
            one(g.cache_evictions.to_string()),
        );
        family(
            &mut out,
            "seseragi_segment_cache_entries",
            "gauge",
            "Segments in the cache.",
            one(g.cache_entries.to_string()),
        );
        family(
            &mut out,
            "seseragi_segment_build_errors_total",
            "counter",
            "Lazy segment builds that failed.",
            count(&self.segment_build_errors),
        );
        family(
            &mut out,
            "seseragi_memory_bytes",
            "gauge",
            "Media bytes held, by part: playlists, init and segments resident, the segment cache, and segments being built.",
            [
                ("playlist", g.resident_playlist),
                ("init", g.resident_init),
                ("segment", g.resident_segment),
                ("cache", g.cache_bytes),
                ("building", g.building_bytes),
            ]
            .map(|(k, v)| (format!("{{part=\"{k}\"}}"), v.to_string())),
        );
        let hits = self.cache_hits.load(Relaxed);
        let lookups = hits + self.cache_misses.load(Relaxed);
        let ratio = if lookups == 0 {
            0.0
        } else {
            hits as f64 / lookups as f64
        };
        family(
            &mut out,
            "seseragi_segment_cache_hit_ratio",
            "gauge",
            "Cache hits over lazy segment lookups.",
            one(format!("{ratio:.4}")),
        );
        family(
            &mut out,
            "seseragi_segment_cache_rejected_total",
            "counter",
            "Segments not admitted to the cache (colder than the victim).",
            one(g.cache_rejected.to_string()),
        );
        if let Some(limit) = g.memory_limit {
            family(
                &mut out,
                "seseragi_memory_limit_bytes",
                "gauge",
                "Configured memory limit.",
                one(limit.to_string()),
            );
        }
        if let Some(limit) = g.effective_limit {
            family(
                &mut out,
                "seseragi_memory_effective_limit_bytes",
                "gauge",
                "Memory limit in force, lowered under memory pressure.",
                one(limit.to_string()),
            );
        }
        family(
            &mut out,
            "seseragi_memory_limit_info",
            "gauge",
            "Where the memory limit came from (cli, env, config, cgroup_v2, cgroup_v1, physical_memory, fallback, default).",
            [(format!("{{source=\"{}\"}}", g.limit_source), "1".to_string())],
        );
        family(
            &mut out,
            "seseragi_memory_pressure",
            "gauge",
            "1 while the cgroup reports memory pressure.",
            one(u8::from(g.under_pressure).to_string()),
        );
        if let Some(rss) = g.rss {
            family(
                &mut out,
                "seseragi_resident_set_bytes",
                "gauge",
                "Resident set size of the process.",
                one(rss.to_string()),
            );
        }
        family(
            &mut out,
            "seseragi_resident_set_peak_bytes",
            "gauge",
            "Highest resident set size seen.",
            one(g.peak_rss.to_string()),
        );
        family(
            &mut out,
            "seseragi_healthy",
            "gauge",
            "1 when /healthz answers ok.",
            one(u8::from(g.healthy).to_string()),
        );
        family(
            &mut out,
            "seseragi_videos",
            "gauge",
            "Videos being served.",
            one(g.videos.to_string()),
        );
        family(
            &mut out,
            "seseragi_library_builds_total",
            "counter",
            "Library builds (startup and reloads).",
            count(&self.library_builds),
        );
        family(
            &mut out,
            "seseragi_library_build_seconds_total",
            "counter",
            "Time spent building the library.",
            one(secs(self.library_build_micros.load(Relaxed))),
        );
        family(
            &mut out,
            "seseragi_library_last_build_seconds",
            "gauge",
            "Duration of the last library build.",
            one(secs(self.library_last_build_micros.load(Relaxed))),
        );
        family(
            &mut out,
            "seseragi_reloads_total",
            "counter",
            "Reloads by result.",
            [
                (
                    "{result=\"success\"}".to_string(),
                    self.reload_success.load(Relaxed).to_string(),
                ),
                (
                    "{result=\"failure\"}".to_string(),
                    self.reload_failure.load(Relaxed).to_string(),
                ),
            ],
        );
        out
    }
}

/// One metric family: HELP, TYPE, then `name{labels} value` per sample.
fn family(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    samples: impl IntoIterator<Item = (String, String)>,
) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
    for (labels, value) in samples {
        let _ = writeln!(out, "{name}{labels} {value}");
    }
}

fn secs(micros: u64) -> String {
    format!("{:.6}", micros as f64 / 1e6)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A strict reading of the text format: every family has HELP then TYPE, samples follow their
    /// family, names and labels are well formed, values parse, and no series repeats.
    pub fn check_exposition(text: &str) -> Result<usize, String> {
        let mut family: Option<(String, String)> = None;
        let mut seen = std::collections::HashSet::new();
        let mut samples = 0;
        let mut lines = text.lines().peekable();
        let valid_name = |n: &str| {
            !n.is_empty()
                && !n.starts_with(|c: char| c.is_ascii_digit())
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
        };
        while let Some(line) = lines.next() {
            if let Some(rest) = line.strip_prefix("# HELP ") {
                let name = rest.split(' ').next().unwrap_or("");
                let ty = lines.next().ok_or("HELP without TYPE")?;
                let t = ty
                    .strip_prefix(&format!("# TYPE {name} "))
                    .ok_or(format!("bad TYPE: {ty}"))?;
                if !["counter", "gauge"].contains(&t) || !valid_name(name) {
                    return Err(format!("bad family {name} {t}"));
                }
                if !seen.insert(format!("#{name}")) {
                    return Err(format!("family {name} twice"));
                }
                family = Some((name.to_string(), t.to_string()));
                continue;
            }
            let (series, value) = line.rsplit_once(' ').ok_or(format!("no value: {line}"))?;
            let v: f64 = value.parse().map_err(|_| format!("bad value: {line}"))?;
            let name = series.split('{').next().unwrap_or("");
            let (fname, ftype) = family.as_ref().ok_or("sample before HELP")?;
            if name != fname {
                return Err(format!("{name} outside its family"));
            }
            if ftype == "counter" && (v < 0.0 || !name.ends_with("_total")) {
                return Err(format!("bad counter {line}"));
            }
            if let Some(labels) = series.strip_prefix(name)
                && !labels.is_empty()
            {
                let inner = labels
                    .strip_prefix('{')
                    .and_then(|l| l.strip_suffix('}'))
                    .ok_or(format!("bad labels: {line}"))?;
                for kv in inner.split(',') {
                    let (k, v) = kv.split_once('=').ok_or(format!("bad label: {kv}"))?;
                    if !valid_name(k) || !(v.starts_with('"') && v.ends_with('"') && v.len() >= 2) {
                        return Err(format!("bad label: {kv}"));
                    }
                }
            }
            if !seen.insert(series.to_string()) {
                return Err(format!("series twice: {series}"));
            }
            samples += 1;
        }
        Ok(samples)
    }

    #[test]
    fn renders_valid_exposition() {
        let m = Metrics::default();
        m.request(Kind::Segment, 200, 1000);
        m.request(Kind::Segment, 200, 500);
        m.request(Kind::Segment, 206, 10);
        m.request(Kind::Master, 304, 0);
        m.request(Kind::Other, 404, 10);
        m.library_built(std::time::Duration::from_millis(1500));
        m.cache_hits.fetch_add(3, Relaxed);
        let text = m.render(&Gauges {
            videos: 2,
            resident_segment: 10,
            cache_bytes: 20,
            cache_entries: 1,
            cache_evictions: 4,
            memory_limit: Some(100),
            effective_limit: Some(90),
            limit_source: "env",
            rss: Some(1000),
            ..Gauges::default()
        });
        let n = check_exposition(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert!(n >= 20, "{text}");
        assert!(text.contains("seseragi_requests_total{kind=\"segment\",status=\"200\"} 2\n"));
        assert!(text.contains("seseragi_response_bytes_total{kind=\"segment\"} 1510\n"));
        assert!(text.contains("seseragi_library_last_build_seconds 1.500000\n"));
        assert!(text.contains("seseragi_memory_limit_bytes 100\n"));
        assert!(text.contains("seseragi_segment_cache_hits_total 3\n"));
        assert!(text.contains("seseragi_segment_cache_hit_ratio 1.0000\n"));
        assert!(text.contains("seseragi_memory_limit_info{source=\"env\"} 1\n"));
        assert!(text.contains("seseragi_memory_effective_limit_bytes 90\n"));
        assert!(text.contains("seseragi_memory_bytes{part=\"segment\"} 10\n"));

        let no_limit = m.render(&Gauges::default());
        check_exposition(&no_limit).unwrap();
        assert!(!no_limit.contains("seseragi_memory_limit_bytes"));
    }

    #[test]
    fn checker_rejects_bad_text() {
        assert!(check_exposition("x 1\n").is_err());
        assert!(check_exposition("# HELP a_total h\n# TYPE a_total counter\nb 1\n").is_err());
        assert!(check_exposition("# HELP a h\n# TYPE a gauge\na{k=v} 1\n").is_err());
        assert!(check_exposition("# HELP a h\n# TYPE a gauge\na one\n").is_err());
    }
}

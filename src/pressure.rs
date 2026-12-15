/*
 * seseragi
 * pressure.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Memory pressure on Linux (cgroup v2): `memory.pressure` (PSI) and the `high` counter in
//! `memory.events`. Under pressure the effective limit drops in steps of 10% (down to half);
//! once calm it recovers by 5% per minute. Kernels without PSI (`psi=0`) still have
//! `memory.events`, so that alone is enough. Without either file nothing happens.

use std::path::{Path, PathBuf};

use crate::memlimit::Probe;

/// `some avg10` at or above this (percent of time stalled on memory) counts as pressure.
pub const PSI_THRESHOLD: f64 = 10.0;
pub const STEP_DOWN: f64 = 0.10;
pub const STEP_UP: f64 = 0.05;
pub const FLOOR: f64 = 0.5;
/// Calm checks needed before each step up (with checks every 5 s: one minute).
pub const CALM_CHECKS: u32 = 12;

#[derive(Debug, Clone)]
pub struct Files {
    pub pressure: PathBuf,
    pub events: PathBuf,
}

/// The process's own cgroup v2 directory, if `memory.pressure` or `memory.events` is there.
pub fn files(probe: &Probe) -> Option<Files> {
    let own = std::fs::read_to_string(&probe.proc_self_cgroup).ok()?;
    let path = own.lines().find_map(|l| l.strip_prefix("0::"))?;
    let mut dir = probe.cgroup_root.clone();
    for part in path.split('/').filter(|s| !s.is_empty() && *s != "..") {
        dir.push(part);
    }
    // In a container the path from the host may not exist; the mount root is our cgroup.
    let has = |d: &Path| d.join("memory.pressure").exists() || d.join("memory.events").exists();
    let dir = if has(&dir) { dir } else { probe.cgroup_root.clone() };
    has(&dir).then(|| Files {
        pressure: dir.join("memory.pressure"),
        events: dir.join("memory.events"),
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    pub some_avg10: Option<f64>,
    pub high_events: Option<u64>,
}

pub fn parse_pressure(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    line.split_whitespace()
        .find_map(|kv| kv.strip_prefix("avg10="))?
        .parse()
        .ok()
}

pub fn parse_events(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("high "))
        .and_then(|v| v.trim().parse().ok())
}

pub fn read(files: &Files) -> Option<Reading> {
    let text = |p: &Path| std::fs::read_to_string(p).ok();
    let r = Reading {
        some_avg10: text(&files.pressure).as_deref().and_then(parse_pressure),
        high_events: text(&files.events).as_deref().and_then(parse_events),
    };
    (r.some_avg10.is_some() || r.high_events.is_some()).then_some(r)
}

/// Turns readings into a factor applied to the configured limit.
#[derive(Debug, Clone)]
pub struct Controller {
    pub factor: f64,
    pub under_pressure: bool,
    last_high: Option<u64>,
    calm: u32,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            factor: 1.0,
            under_pressure: false,
            last_high: None,
            calm: 0,
        }
    }
}

impl Controller {
    pub fn step(&mut self, reading: Option<Reading>) -> f64 {
        let Some(r) = reading else {
            return self.factor;
        };
        let new_high = match (self.last_high, r.high_events) {
            (Some(a), Some(b)) => b > a,
            _ => false,
        };
        if r.high_events.is_some() {
            self.last_high = r.high_events;
        }
        self.under_pressure = r.some_avg10.is_some_and(|v| v >= PSI_THRESHOLD) || new_high;
        if self.under_pressure {
            self.calm = 0;
            self.factor = (self.factor - STEP_DOWN).max(FLOOR);
        } else if self.factor < 1.0 {
            self.calm += 1;
            if self.calm >= CALM_CHECKS {
                self.calm = 0;
                self.factor = (self.factor + STEP_UP).min(1.0);
            }
        }
        self.factor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(avg10: f64, high: u64) -> Option<Reading> {
        Some(Reading {
            some_avg10: Some(avg10),
            high_events: Some(high),
        })
    }

    #[test]
    fn steps_down_under_pressure_and_recovers_slowly() {
        let mut c = Controller::default();
        assert_eq!(c.step(r(0.0, 0)), 1.0);
        assert!((c.step(r(25.0, 0)) - 0.9).abs() < 1e-9);
        assert!(c.under_pressure);
        // A new "high" event alone is pressure too.
        assert!((c.step(r(0.0, 3)) - 0.8).abs() < 1e-9);
        for _ in 0..20 {
            c.step(r(50.0, 3));
        }
        assert_eq!(c.factor, FLOOR);
        // Calm: one step up per CALM_CHECKS readings.
        for _ in 0..CALM_CHECKS - 1 {
            assert_eq!(c.step(r(0.0, 3)), FLOOR);
        }
        assert!(!c.under_pressure);
        assert!((c.step(r(0.0, 3)) - (FLOOR + STEP_UP)).abs() < 1e-9);
        for _ in 0..CALM_CHECKS * 20 {
            c.step(r(1.0, 3));
        }
        assert_eq!(c.factor, 1.0);
        // No files: nothing changes.
        assert_eq!(c.step(None), 1.0);
    }

    #[test]
    fn parses_files() {
        let psi = "some avg10=12.50 avg60=3.00 avg300=0.50 total=12345\nfull avg10=1.00 avg60=0.00 avg300=0.00 total=1\n";
        assert_eq!(parse_pressure(psi), Some(12.5));
        assert_eq!(parse_pressure("full avg10=1.00"), None);
        assert_eq!(parse_events("low 0\nhigh 7\nmax 0\noom 0\n"), Some(7));
        assert_eq!(parse_events("low 0\n"), None);
    }

    #[test]
    fn finds_and_reads_cgroup_files() {
        let d = std::env::temp_dir().join(format!("seseragi-psi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let cg = d.join("sys/fs/cgroup/app.slice");
        std::fs::create_dir_all(&cg).unwrap();
        std::fs::create_dir_all(d.join("proc/self")).unwrap();
        std::fs::write(d.join("proc/self/cgroup"), "0::/app.slice\n").unwrap();
        let probe = Probe {
            proc_self_cgroup: d.join("proc/self/cgroup"),
            cgroup_root: d.join("sys/fs/cgroup"),
            meminfo: d.join("none"),
            ask_os: false,
        };
        assert!(files(&probe).is_none());
        std::fs::write(
            cg.join("memory.pressure"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        )
        .unwrap();
        std::fs::write(cg.join("memory.events"), "low 0\nhigh 2\n").unwrap();
        let f = files(&probe).unwrap();
        assert_eq!(
            read(&f),
            Some(Reading {
                some_avg10: Some(0.0),
                high_events: Some(2)
            })
        );
        // Without PSI (psi=0) memory.events alone still counts.
        std::fs::remove_file(cg.join("memory.pressure")).unwrap();
        let f = files(&probe).unwrap();
        assert_eq!(
            read(&f),
            Some(Reading {
                some_avg10: None,
                high_events: Some(2)
            })
        );
        let mut c = Controller::default();
        c.step(read(&f));
        std::fs::write(cg.join("memory.events"), "low 0\nhigh 5\n").unwrap();
        assert!((c.step(read(&f)) - 0.9).abs() < 1e-9);
        assert!(c.under_pressure);
        let _ = std::fs::remove_dir_all(&d);
    }
}

/*
 * seseragi
 * memlimit.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Where the memory limit comes from: config < `SESERAGI_MEMORY_LIMIT` < `--memory-limit`, each
//! a size, `auto` (the default) or `off`. `auto` takes 70% of the cgroup limit, or 25% of
//! physical memory when there is none.

use std::path::{Path, PathBuf};

use crate::config::ByteSize;

pub const ENV: &str = "SESERAGI_MEMORY_LIMIT";
/// Used when neither a cgroup limit nor the physical memory size can be read.
pub const FALLBACK: u64 = 512 << 20;
/// cgroup v1 reports "no limit" as a huge number (about 2^63 rounded to the page size).
const UNLIMITED_FROM: u64 = 1 << 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    Auto,
    Off,
    Bytes(u64),
}

impl std::str::FromStr for Setting {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Setting::Auto),
            "off" | "none" | "unlimited" => Ok(Setting::Off),
            _ => s.parse::<ByteSize>().map(|b| Setting::Bytes(b.0)),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Setting {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Int(u64),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Int(n) => Ok(Setting::Bytes(n)),
            Raw::Text(t) => t.parse().map_err(serde::de::Error::custom),
        }
    }
}

/// Which layer gave the setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Default,
    Config,
    Env,
    Cli,
}

/// The highest layer that is set wins. Env and CLI text is parsed here.
pub fn choose(
    config: Option<Setting>,
    env: Option<&str>,
    cli: Option<&str>,
) -> Result<(Setting, Layer), String> {
    if let Some(c) = cli {
        return c
            .parse()
            .map(|s| (s, Layer::Cli))
            .map_err(|e| format!("--memory-limit: {e}"));
    }
    if let Some(e) = env.filter(|e| !e.trim().is_empty()) {
        return e
            .parse()
            .map(|s| (s, Layer::Env))
            .map_err(|err| format!("{ENV}: {err}"));
    }
    Ok(match config {
        Some(s) => (s, Layer::Config),
        None => (Setting::Auto, Layer::Default),
    })
}

/// The limit in force and where it came from (a label for logs and metrics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolved {
    pub bytes: Option<u64>,
    pub source: &'static str,
}

/// Files read by `auto`; tests point them at temporary files.
#[derive(Debug, Clone)]
pub struct Probe {
    pub proc_self_cgroup: PathBuf,
    pub cgroup_root: PathBuf,
    pub meminfo: PathBuf,
    /// Ask the OS for physical memory when /proc/meminfo is missing (macOS: `sysctl hw.memsize`).
    pub ask_os: bool,
}

impl Default for Probe {
    fn default() -> Self {
        Self {
            proc_self_cgroup: "/proc/self/cgroup".into(),
            cgroup_root: "/sys/fs/cgroup".into(),
            meminfo: "/proc/meminfo".into(),
            ask_os: true,
        }
    }
}

pub fn resolve(setting: Setting, layer: Layer, probe: &Probe) -> Resolved {
    let named = match layer {
        Layer::Cli => "cli",
        Layer::Env => "env",
        Layer::Config => "config",
        Layer::Default => "default",
    };
    match setting {
        Setting::Off => Resolved {
            bytes: None,
            source: named,
        },
        Setting::Bytes(b) => Resolved {
            bytes: Some(b),
            source: named,
        },
        Setting::Auto => {
            if let Some((limit, source)) = cgroup_limit(probe) {
                return Resolved {
                    bytes: Some(limit / 10 * 7),
                    source,
                };
            }
            match physical_memory(probe) {
                Some(total) => Resolved {
                    bytes: Some(total / 4),
                    source: "physical_memory",
                },
                None => Resolved {
                    bytes: Some(FALLBACK),
                    source: "fallback",
                },
            }
        }
    }
}

fn read(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

/// A limit value from a cgroup file; `max` and huge values mean none.
pub fn parse_limit(text: &str) -> Option<u64> {
    let t = text.trim();
    if t == "max" {
        return None;
    }
    t.parse::<u64>().ok().filter(|&n| n > 0 && n < UNLIMITED_FROM)
}

/// The tightest memory limit on this process's cgroup or its ancestors.
pub fn cgroup_limit(p: &Probe) -> Option<(u64, &'static str)> {
    let own = read(&p.proc_self_cgroup).unwrap_or_default();
    // v2: a single "0::/path" line.
    if let Some(path) = own.lines().find_map(|l| l.strip_prefix("0::")) {
        let dirs = ancestors(&p.cgroup_root, path);
        let found = dirs
            .iter()
            .filter_map(|d| read(&d.join("memory.max")).and_then(|t| parse_limit(&t)))
            .min();
        if found.is_some() {
            return found.map(|n| (n, "cgroup_v2"));
        }
    }
    // v1: "N:controllers:/path" with memory among the controllers.
    let v1_root = p.cgroup_root.join("memory");
    let path = own.lines().find_map(|l| {
        let mut it = l.splitn(3, ':');
        let (_, ctrl, path) = (it.next()?, it.next()?, it.next()?);
        ctrl.split(',').any(|c| c == "memory").then_some(path)
    });
    let dirs = match path {
        Some(path) => ancestors(&v1_root, path),
        None => vec![v1_root],
    };
    dirs.iter()
        .filter_map(|d| read(&d.join("memory.limit_in_bytes")).and_then(|t| parse_limit(&t)))
        .min()
        .map(|n| (n, "cgroup_v1"))
}

/// `root/a/b`, `root/a`, `root` for "/a/b". Inside a container the path may not exist under
/// the mount; the root is then the container's own cgroup.
fn ancestors(root: &Path, path: &str) -> Vec<PathBuf> {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect();
    (0..=parts.len())
        .rev()
        .map(|n| parts[..n].iter().fold(root.to_path_buf(), |p, s| p.join(s)))
        .collect()
}

pub fn physical_memory(p: &Probe) -> Option<u64> {
    if let Some(text) = read(&p.meminfo) {
        return parse_meminfo(&text);
    }
    if p.ask_os && cfg!(target_os = "macos") {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        return String::from_utf8(out.stdout).ok()?.trim().parse().ok();
    }
    None
}

pub fn parse_meminfo(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("seseragi-mem-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }

        fn put(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }

        fn probe(&self) -> Probe {
            Probe {
                proc_self_cgroup: self.0.join("proc/self/cgroup"),
                cgroup_root: self.0.join("sys/fs/cgroup"),
                meminfo: self.0.join("proc/meminfo"),
                ask_os: false,
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parses_settings() {
        assert_eq!("auto".parse(), Ok(Setting::Auto));
        assert_eq!(" OFF ".parse(), Ok(Setting::Off));
        assert_eq!("800M".parse(), Ok(Setting::Bytes(800_000_000)));
        assert_eq!("1G".parse(), Ok(Setting::Bytes(1_000_000_000)));
        assert_eq!("1.5GiB".parse(), Ok(Setting::Bytes(3 << 29)));
        assert_eq!("12345".parse(), Ok(Setting::Bytes(12345)));
        assert!("lots".parse::<Setting>().is_err());
        let c: crate::config::Config = toml::from_str("memory_limit = \"auto\"").unwrap();
        assert_eq!(c.memory_limit, Some(Setting::Auto));
        let c: crate::config::Config = toml::from_str("memory_limit = 1024").unwrap();
        assert_eq!(c.memory_limit, Some(Setting::Bytes(1024)));
    }

    #[test]
    fn precedence() {
        let cfg = Some(Setting::Bytes(1));
        assert_eq!(choose(None, None, None), Ok((Setting::Auto, Layer::Default)));
        assert_eq!(choose(cfg, None, None), Ok((Setting::Bytes(1), Layer::Config)));
        assert_eq!(choose(cfg, Some("2"), None), Ok((Setting::Bytes(2), Layer::Env)));
        assert_eq!(
            choose(cfg, Some("2"), Some("off")),
            Ok((Setting::Off, Layer::Cli))
        );
        assert_eq!(
            choose(cfg, Some(" "), None),
            Ok((Setting::Bytes(1), Layer::Config))
        );
        assert!(choose(cfg, Some("bad"), None).unwrap_err().contains(ENV));
        assert!(
            choose(cfg, None, Some("bad"))
                .unwrap_err()
                .contains("--memory-limit")
        );
        let r = resolve(Setting::Bytes(5), Layer::Env, &Probe::default());
        assert_eq!(
            r,
            Resolved {
                bytes: Some(5),
                source: "env"
            }
        );
        let r = resolve(Setting::Off, Layer::Cli, &Probe::default());
        assert_eq!(
            r,
            Resolved {
                bytes: None,
                source: "cli"
            }
        );
    }

    #[test]
    fn cgroup_v2_takes_the_tightest_ancestor() {
        let d = Dir::new("v2");
        d.put("proc/self/cgroup", "0::/system.slice/seseragi.service\n");
        d.put("sys/fs/cgroup/system.slice/seseragi.service/memory.max", "max\n");
        d.put("sys/fs/cgroup/system.slice/memory.max", "2000000000\n");
        d.put("sys/fs/cgroup/memory.max", "max\n");
        assert_eq!(cgroup_limit(&d.probe()), Some((2_000_000_000, "cgroup_v2")));
        d.put(
            "sys/fs/cgroup/system.slice/seseragi.service/memory.max",
            "1000000000\n",
        );
        let r = resolve(Setting::Auto, Layer::Default, &d.probe());
        assert_eq!(
            r,
            Resolved {
                bytes: Some(700_000_000),
                source: "cgroup_v2"
            }
        );
    }

    #[test]
    fn cgroup_v2_in_a_container() {
        // The path from /proc/self/cgroup is not under the container's mount: the root counts.
        let d = Dir::new("v2c");
        d.put("proc/self/cgroup", "0::/docker/abc\n");
        d.put("sys/fs/cgroup/memory.max", "536870912\n");
        assert_eq!(cgroup_limit(&d.probe()), Some((536_870_912, "cgroup_v2")));
    }

    #[test]
    fn cgroup_v1() {
        let d = Dir::new("v1");
        d.put(
            "proc/self/cgroup",
            "12:pids:/x\n4:cpu,memory:/user.slice\n1:name=systemd:/x\n",
        );
        d.put(
            "sys/fs/cgroup/memory/user.slice/memory.limit_in_bytes",
            "9223372036854771712\n",
        );
        d.put(
            "sys/fs/cgroup/memory/memory.limit_in_bytes",
            "9223372036854771712\n",
        );
        assert_eq!(cgroup_limit(&d.probe()), None);
        d.put(
            "sys/fs/cgroup/memory/user.slice/memory.limit_in_bytes",
            "268435456\n",
        );
        assert_eq!(cgroup_limit(&d.probe()), Some((268_435_456, "cgroup_v1")));
    }

    #[test]
    fn no_cgroup_limit_falls_back_to_physical_memory() {
        let d = Dir::new("phys");
        d.put("proc/self/cgroup", "0::/\n");
        d.put("sys/fs/cgroup/memory.max", "max\n");
        d.put("proc/meminfo", "MemTotal:       16384000 kB\nMemFree: 1 kB\n");
        let r = resolve(Setting::Auto, Layer::Default, &d.probe());
        assert_eq!(
            r,
            Resolved {
                bytes: Some(16_384_000 * 1024 / 4),
                source: "physical_memory"
            }
        );
        // Nothing readable at all: the fixed fallback.
        let empty = Dir::new("none");
        let r = resolve(Setting::Auto, Layer::Config, &empty.probe());
        assert_eq!(
            r,
            Resolved {
                bytes: Some(FALLBACK),
                source: "fallback"
            }
        );
    }

    #[test]
    fn limit_values() {
        assert_eq!(parse_limit("max"), None);
        assert_eq!(parse_limit("0"), None);
        assert_eq!(parse_limit("junk"), None);
        assert_eq!(parse_limit("9223372036854771712"), None);
        assert_eq!(parse_limit(" 1048576\n"), Some(1 << 20));
        assert_eq!(parse_meminfo("MemTotal: 2 kB"), Some(2048));
        assert_eq!(parse_meminfo("nothing"), None);
    }

    #[test]
    fn this_machine_resolves_auto() {
        let r = resolve(Setting::Auto, Layer::Default, &Probe::default());
        assert!(r.bytes.is_some_and(|b| b > 0), "{r:?}");
    }
}

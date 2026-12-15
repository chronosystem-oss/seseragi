/*
 * seseragi
 * config.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! TOML configuration. Every name that can appear in a URL is checked here.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Where `/healthz` and `/metrics` are served, apart from the media: an address, or `"off"`.
    #[serde(default = "default_admin_listen")]
    pub admin_listen: AdminListen,
    /// Base for relative rendition paths. Default: the directory of the config file.
    pub media_dir: Option<PathBuf>,
    /// Memory limit: a size, `auto` (default) or `off`. `SESERAGI_MEMORY_LIMIT` and
    /// `--memory-limit` override it.
    #[serde(default)]
    pub memory_limit: Option<crate::memlimit::Setting>,
    /// Send `Accept-CH` with master playlists.
    #[serde(default = "yes")]
    pub client_hints: bool,
    /// Serve `/metrics` on the admin listener.
    #[serde(default = "yes")]
    pub metrics: bool,
    /// Poll the config and rendition files and reload when they change.
    #[serde(default)]
    pub watch: bool,
    #[serde(default = "default_watch_interval")]
    pub watch_interval_seconds: f64,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    #[serde(default = "default_max_concurrent_requests")]
    pub max_concurrent_requests: usize,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_seconds: f64,
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_seconds: f64,
    /// A request header must arrive in full within this time (also the longest an unused
    /// keep-alive connection stays open).
    #[serde(default = "default_header_timeout")]
    pub header_timeout_seconds: f64,
    /// After SIGTERM or Ctrl-C, connections still open after this time are dropped.
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown_timeout_seconds: f64,
    /// How long replaced media stays reachable by its old URLs after a reload.
    #[serde(default = "default_keep_replaced")]
    pub keep_replaced_seconds: f64,
    #[serde(default, rename = "video")]
    pub videos: Vec<VideoConfig>,
}

/// The settings read only at startup: a reload does not apply changes to them.
#[derive(Debug, Clone, PartialEq)]
pub struct RestartOnly {
    pub listen: SocketAddr,
    pub admin_listen: AdminListen,
    pub client_hints: bool,
    pub metrics: bool,
    pub watch: bool,
    pub watch_interval_seconds: f64,
    pub max_connections: usize,
    pub max_concurrent_requests: usize,
    pub request_timeout_seconds: f64,
    pub idle_timeout_seconds: f64,
    pub header_timeout_seconds: f64,
    pub shutdown_timeout_seconds: f64,
    pub keep_replaced_seconds: f64,
}

impl RestartOnly {
    /// Names of the settings that differ in `now`.
    pub fn changed(&self, now: &RestartOnly) -> Vec<&'static str> {
        macro_rules! differing {
            ($($field:ident),*) => {
                [$((stringify!($field), self.$field != now.$field)),*]
            };
        }
        differing!(
            listen,
            admin_listen,
            client_hints,
            metrics,
            watch,
            watch_interval_seconds,
            max_connections,
            max_concurrent_requests,
            request_timeout_seconds,
            idle_timeout_seconds,
            header_timeout_seconds,
            shutdown_timeout_seconds,
            keep_replaced_seconds
        )
        .into_iter()
        .filter_map(|(name, differs)| differs.then_some(name))
        .collect()
    }
}

/// The admin listener's address, or off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminListen {
    Off,
    At(SocketAddr),
}

impl<'de> Deserialize<'de> for AdminListen {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s.trim().eq_ignore_ascii_case("off") {
            return Ok(AdminListen::Off);
        }
        s.trim().parse().map(AdminListen::At).map_err(|_| {
            serde::de::Error::custom(format!(
                "admin_listen {s:?}: an address such as \"127.0.0.1:4141\", or \"off\""
            ))
        })
    }
}

/// A byte count: an integer, or a string such as `"512MiB"`, `"1.5GB"`, `"800k"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl std::str::FromStr for ByteSize {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let split = s
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(s.len());
        let (num, unit) = s.split_at(split);
        let n: f64 = num.parse().map_err(|_| format!("{s:?} is not a size"))?;
        let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "b" => 1,
            "k" | "kb" => 1000,
            "m" | "mb" => 1000u64.pow(2),
            "g" | "gb" => 1000u64.pow(3),
            "t" | "tb" => 1000u64.pow(4),
            "ki" | "kib" => 1 << 10,
            "mi" | "mib" => 1 << 20,
            "gi" | "gib" => 1 << 30,
            "ti" | "tib" => 1 << 40,
            u => {
                return Err(format!(
                    "unknown size unit {u:?} (use B, KB, MB, GB, KiB, MiB, GiB)"
                ));
            }
        };
        let bytes = n * mult as f64;
        if !bytes.is_finite() || bytes >= u64::MAX as f64 {
            return Err(format!("{s:?} is too large"));
        }
        Ok(ByteSize(bytes as u64))
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Int(u64),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Int(n) => Ok(ByteSize(n)),
            Raw::Text(t) => t.parse().map_err(serde::de::Error::custom),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoConfig {
    pub id: String,
    /// Rendition files. The URL name of each is its file stem (`top-720-h264.mp4` -> `top-720-h264`).
    pub renditions: Vec<PathBuf>,
    #[serde(default = "default_segment_seconds")]
    pub segment_seconds: f64,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8080))
}

fn default_admin_listen() -> AdminListen {
    AdminListen::At(SocketAddr::from(([127, 0, 0, 1], 4141)))
}

fn default_segment_seconds() -> f64 {
    4.0
}

fn yes() -> bool {
    true
}

fn default_watch_interval() -> f64 {
    2.0
}

fn default_max_connections() -> usize {
    1024
}

fn default_max_concurrent_requests() -> usize {
    256
}

fn default_request_timeout() -> f64 {
    30.0
}

fn default_idle_timeout() -> f64 {
    60.0
}

fn default_header_timeout() -> f64 {
    10.0
}

fn default_shutdown_timeout() -> f64 {
    30.0
}

fn default_keep_replaced() -> f64 {
    600.0
}

/// A video with its renditions resolved to (URL name, file path).
#[derive(Debug, Clone, PartialEq)]
pub struct VideoPlan {
    pub id: String,
    pub segment_seconds: f64,
    pub renditions: Vec<(String, PathBuf)>,
}

/// Names used in URLs: ASCII letters, digits, `-`, `_` and `.`, not starting with `.`.
pub fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl Config {
    pub fn from_file(path: &Path) -> anyhow::Result<(Self, Vec<VideoPlan>)> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        let config: Config = toml::from_str(&text)?;
        let base = match &config.media_dir {
            Some(d) => d.clone(),
            None => path.parent().map(Path::to_path_buf).unwrap_or_default(),
        };
        let plans = config.plan(&base)?;
        Ok((config, plans))
    }

    pub fn restart_only(&self) -> RestartOnly {
        RestartOnly {
            listen: self.listen,
            admin_listen: self.admin_listen,
            client_hints: self.client_hints,
            metrics: self.metrics,
            watch: self.watch,
            watch_interval_seconds: self.watch_interval_seconds,
            max_connections: self.max_connections,
            max_concurrent_requests: self.max_concurrent_requests,
            request_timeout_seconds: self.request_timeout_seconds,
            idle_timeout_seconds: self.idle_timeout_seconds,
            header_timeout_seconds: self.header_timeout_seconds,
            shutdown_timeout_seconds: self.shutdown_timeout_seconds,
            keep_replaced_seconds: self.keep_replaced_seconds,
        }
    }

    fn check_limits(&self) -> anyhow::Result<()> {
        let secs = |v: f64, name: &str, range: std::ops::RangeInclusive<f64>| {
            anyhow::ensure!(
                range.contains(&v),
                "{name} must be between {} and {}",
                range.start(),
                range.end()
            );
            Ok(())
        };
        secs(
            self.watch_interval_seconds,
            "watch_interval_seconds",
            0.1..=3600.0,
        )?;
        secs(
            self.request_timeout_seconds,
            "request_timeout_seconds",
            0.1..=3600.0,
        )?;
        secs(self.idle_timeout_seconds, "idle_timeout_seconds", 0.1..=86400.0)?;
        secs(
            self.header_timeout_seconds,
            "header_timeout_seconds",
            0.1..=3600.0,
        )?;
        secs(
            self.shutdown_timeout_seconds,
            "shutdown_timeout_seconds",
            0.0..=3600.0,
        )?;
        secs(
            self.keep_replaced_seconds,
            "keep_replaced_seconds",
            0.0..=604800.0,
        )?;
        anyhow::ensure!(self.max_connections >= 1, "max_connections must be at least 1");
        anyhow::ensure!(
            self.admin_listen != AdminListen::At(self.listen),
            "admin_listen must differ from listen"
        );
        anyhow::ensure!(
            self.max_concurrent_requests >= 1,
            "max_concurrent_requests must be at least 1"
        );
        Ok(())
    }

    pub fn plan(&self, base: &Path) -> anyhow::Result<Vec<VideoPlan>> {
        self.check_limits()?;
        let mut ids = HashSet::new();
        let mut plans = Vec::new();
        for v in &self.videos {
            anyhow::ensure!(
                valid_name(&v.id),
                "video id {:?}: use 1-64 of A-Z a-z 0-9 - _ .",
                v.id
            );
            anyhow::ensure!(ids.insert(v.id.clone()), "video id {:?} is listed twice", v.id);
            anyhow::ensure!(!v.renditions.is_empty(), "video {:?} has no renditions", v.id);
            anyhow::ensure!(
                (0.5..=60.0).contains(&v.segment_seconds),
                "video {:?}: segment_seconds must be between 0.5 and 60",
                v.id
            );
            let mut names = HashSet::new();
            let mut renditions = Vec::new();
            for file in &v.renditions {
                let name = file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                anyhow::ensure!(
                    valid_name(&name),
                    "video {:?}: rendition file {:?} needs a stem of A-Z a-z 0-9 - _ .",
                    v.id,
                    file
                );
                anyhow::ensure!(
                    name != "master",
                    "video {:?}: 'master' is reserved as a rendition name",
                    v.id
                );
                anyhow::ensure!(
                    names.insert(name.clone()),
                    "video {:?}: rendition {name:?} twice",
                    v.id
                );
                renditions.push((name, base.join(file)));
            }
            plans.push(VideoPlan {
                id: v.id.clone(),
                segment_seconds: v.segment_seconds,
                renditions,
            });
        }
        Ok(plans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(toml: &str) -> anyhow::Result<Vec<VideoPlan>> {
        let c: Config = toml::from_str(toml)?;
        c.plan(Path::new("/media"))
    }

    #[test]
    fn names() {
        assert!(valid_name("top-1080-av1"));
        assert!(valid_name("a.b_c"));
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
            "a b",
            "%2e%2e",
            "é",
            &"x".repeat(65),
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn resolves_relative_paths_and_stems() {
        let p = plan(
            r#"
            [[video]]
            id = "top"
            renditions = ["top-720-h264.mp4", "/abs/top-480-h264.mp4"]
            segment_seconds = 2
            "#,
        )
        .unwrap();
        assert_eq!(
            p[0].renditions[0],
            ("top-720-h264".into(), PathBuf::from("/media/top-720-h264.mp4"))
        );
        assert_eq!(
            p[0].renditions[1],
            ("top-480-h264".into(), PathBuf::from("/abs/top-480-h264.mp4"))
        );
        assert_eq!(p[0].segment_seconds, 2.0);
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../examples/config.example.toml");
        let c: Config = toml::from_str(text).unwrap();
        let p = c.plan(c.media_dir.as_deref().unwrap()).unwrap();
        assert_eq!(p[0].renditions.len(), 5);
    }

    #[test]
    fn rejects_bad_config() {
        assert!(plan("[[video]]\nid = \"../x\"\nrenditions = [\"a.mp4\"]").is_err());
        assert!(plan("[[video]]\nid = \"x\"\nrenditions = []").is_err());
        assert!(plan("[[video]]\nid = \"x\"\nrenditions = [\"a.mp4\", \"d/a.mp4\"]").is_err());
        assert!(plan("[[video]]\nid = \"x\"\nrenditions = [\"master.mp4\"]").is_err());
        assert!(plan("[[video]]\nid = \"x\"\nrenditions = [\"a.mp4\"]\n[[video]]\nid = \"x\"\nrenditions = [\"a.mp4\"]").is_err());
        assert!(plan("[[video]]\nid = \"x\"\nrenditions = [\"a.mp4\"]\nsegment_seconds = 0").is_err());
        assert!(plan("unknown = 1").is_err());
        assert!(plan("max_connections = 0").is_err());
        assert!(plan("request_timeout_seconds = 0").is_err());
        assert!(plan("shutdown_timeout_seconds = -1").is_err());
        assert!(plan("memory_limit = \"12 parsecs\"").is_err());
    }

    #[test]
    fn restart_only_settings_that_changed_are_named() {
        let at_start = toml::from_str::<Config>("").unwrap().restart_only();
        // Reloadable settings are not in the list.
        let same: Config = toml::from_str(
            "memory_limit = \"1GiB\"\nmedia_dir = \"/m\"\n[[video]]\nid = \"x\"\nrenditions = [\"a.mp4\"]",
        )
        .unwrap();
        assert!(at_start.changed(&same.restart_only()).is_empty());
        for (line, name) in [
            ("listen = \"127.0.0.1:9\"", "listen"),
            ("admin_listen = \"off\"", "admin_listen"),
            ("client_hints = false", "client_hints"),
            ("metrics = false", "metrics"),
            ("watch = true", "watch"),
            ("watch_interval_seconds = 9", "watch_interval_seconds"),
            ("max_connections = 9", "max_connections"),
            ("max_concurrent_requests = 9", "max_concurrent_requests"),
            ("request_timeout_seconds = 9", "request_timeout_seconds"),
            ("idle_timeout_seconds = 9", "idle_timeout_seconds"),
            ("header_timeout_seconds = 9", "header_timeout_seconds"),
            ("shutdown_timeout_seconds = 9", "shutdown_timeout_seconds"),
            ("keep_replaced_seconds = 9", "keep_replaced_seconds"),
        ] {
            let now = toml::from_str::<Config>(line).unwrap().restart_only();
            assert_eq!(at_start.changed(&now), [name], "{line}");
        }
        let now: Config = toml::from_str("watch = true\nmax_connections = 9").unwrap();
        assert_eq!(
            at_start.changed(&now.restart_only()),
            ["watch", "max_connections"]
        );
    }

    #[test]
    fn options_and_sizes() {
        let c: Config =
            toml::from_str("memory_limit = \"100MB\"\nwatch = true\nclient_hints = false").unwrap();
        assert_eq!(c.memory_limit, Some(crate::memlimit::Setting::Bytes(100_000_000)));
        assert!(c.watch && !c.client_hints && c.metrics);
        assert_eq!(c.max_connections, 1024);
        assert_eq!(c.admin_listen, default_admin_listen());
        let c: Config = toml::from_str("admin_listen = \"off\"").unwrap();
        assert_eq!(c.admin_listen, AdminListen::Off);
        let c: Config = toml::from_str("admin_listen = \"[::1]:9000\"").unwrap();
        assert_eq!(c.admin_listen, AdminListen::At("[::1]:9000".parse().unwrap()));
        assert!(toml::from_str::<Config>("admin_listen = \"nope\"").is_err());
        assert!(plan("listen = \"127.0.0.1:4141\"").is_err());
        let c: Config = toml::from_str("memory_limit = 4096").unwrap();
        assert_eq!(c.memory_limit, Some(crate::memlimit::Setting::Bytes(4096)));
        for (text, n) in [
            ("512MiB", 512 << 20),
            ("1.5 GB", 1_500_000_000),
            ("800k", 800_000),
            ("7", 7),
        ] {
            assert_eq!(text.parse::<ByteSize>(), Ok(ByteSize(n)), "{text}");
        }
        for bad in ["", "MB", "1.2.3MB", "-5MB", "1e30GB", "5 XB"] {
            assert!(bad.parse::<ByteSize>().is_err(), "{bad}");
        }
    }
}

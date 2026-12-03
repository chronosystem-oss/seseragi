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
    /// Base for relative rendition paths. Default: the directory of the config file.
    pub media_dir: Option<PathBuf>,
    #[serde(default, rename = "video")]
    pub videos: Vec<VideoConfig>,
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

fn default_segment_seconds() -> f64 {
    4.0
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

    pub fn plan(&self, base: &Path) -> anyhow::Result<Vec<VideoPlan>> {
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
    }
}

//! Rebuilds the library on SIGHUP or when watched files change, then swaps it in whole.
//!
//! Requests in flight keep the video they started with. A rebuild that fails keeps the running
//! library (bad config) or the previous version of the failed video.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::config::Config;
use crate::library::{self, Library, LoadReport};
use crate::server::AppState;

/// Re-reads the config and rebuilds what changed. Blocking: run it off the async workers.
pub fn reload(state: &AppState, config_path: &Path) -> Result<LoadReport, String> {
    let result = Config::from_file(config_path).map_err(|e| format!("config: {e:#}"));
    let (config, plans) = match result {
        Ok(c) => c,
        Err(e) => {
            state.metrics.reload_failure.fetch_add(1, Relaxed);
            tracing::error!("reload failed, still serving the previous library: {e}");
            return Err(e);
        }
    };
    if config.memory_limit.map(|b| b.0) != state.options.memory_limit
        || config.client_hints != state.options.client_hints
        || config.metrics != state.options.metrics
        || config.keep_replaced_seconds != state.options.keep_replaced.as_secs_f64()
    {
        tracing::warn!(
            "memory_limit, client_hints, metrics and keep_replaced_seconds change only on restart"
        );
    }
    let residency = library::residency_for(&plans, state.options.memory_limit);
    let started = Instant::now();
    let previous = state.library();
    let (lib, report) = Library::load(&plans, residency, Some(&previous));
    drop(previous);
    state.metrics.library_built(started.elapsed());
    state.swap(lib);
    if report.failed.is_empty() {
        state.metrics.reload_success.fetch_add(1, Relaxed);
    } else {
        state.metrics.reload_failure.fetch_add(1, Relaxed);
    }
    tracing::info!(
        built = report.built,
        reused = report.reused,
        failed = report.failed.len(),
        ms = started.elapsed().as_millis() as u64,
        "reloaded"
    );
    Ok(report)
}

/// Runs a reload each time `trigger` fires; triggers during a reload coalesce into one more.
pub async fn run(state: Arc<AppState>, config_path: PathBuf, trigger: Arc<Notify>) {
    loop {
        trigger.notified().await;
        let (s, p) = (state.clone(), config_path.clone());
        if let Err(e) = tokio::task::spawn_blocking(move || reload(&s, &p)).await {
            tracing::error!("reload task failed: {e}");
        }
    }
}

#[cfg(unix)]
pub async fn on_sighup(trigger: Arc<Notify>) {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut hup) = signal(SignalKind::hangup()) else {
        tracing::warn!("cannot listen for SIGHUP");
        return;
    };
    while hup.recv().await.is_some() {
        tracing::info!("SIGHUP: reloading");
        trigger.notify_one();
    }
}

type Snapshot = Vec<(PathBuf, library::FileStamp)>;

/// Size and modification time of the config file and every rendition it names.
pub fn snapshot(config_path: &Path) -> Snapshot {
    let meta = |p: &Path| {
        std::fs::metadata(p)
            .ok()
            .and_then(|m| Some((m.len(), m.modified().ok()?)))
    };
    let mut files = vec![(config_path.to_path_buf(), meta(config_path))];
    if let Ok((_, plans)) = Config::from_file(config_path) {
        for plan in plans {
            for (_, path) in plan.renditions {
                let m = meta(&path);
                files.push((path, m));
            }
        }
    }
    files
}

/// Polls file metadata every `interval`. A change triggers a reload once the files have stayed
/// the same for one more interval, so a file still being copied is not loaded half-written.
pub async fn watch(config_path: PathBuf, interval: Duration, trigger: Arc<Notify>) {
    let take = |p: PathBuf| async move {
        tokio::task::spawn_blocking(move || snapshot(&p))
            .await
            .unwrap_or_default()
    };
    let mut loaded = take(config_path.clone()).await;
    let mut pending: Option<Snapshot> = None;
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let now = take(config_path.clone()).await;
        match pending.take() {
            Some(prev) if prev == now => {
                tracing::info!("watched files changed: reloading");
                trigger.notify_one();
                loaded = now;
            }
            _ if now != loaded => pending = Some(now),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Options;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("seseragi-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_config(dir: &Path, renditions: &[&str]) -> PathBuf {
        let list: Vec<String> = renditions.iter().map(|r| format!("{r:?}")).collect();
        let p = dir.join("seseragi.toml");
        std::fs::write(
            &p,
            format!(
                "[[video]]\nid = \"v\"\nsegment_seconds = 2\nrenditions = [{}]\n",
                list.join(", ")
            ),
        )
        .unwrap();
        p
    }

    fn copy(dir: &Path, from: &str, to: &str) {
        // Replace by rename, as an operator should.
        let tmp = dir.join(format!(".{to}.tmp"));
        std::fs::copy(fixtures().join(from), &tmp).unwrap();
        std::fs::rename(&tmp, dir.join(to)).unwrap();
    }

    fn start(config: &Path) -> Arc<AppState> {
        let (_, plans) = Config::from_file(config).unwrap();
        let (lib, report) = Library::load(&plans, library::Residency::Prebuilt, None);
        assert!(report.failed.is_empty());
        AppState::new(lib, Options::default())
    }

    fn hashes(state: &AppState) -> Vec<String> {
        let lib = state.library();
        lib.videos["v"]
            .renditions
            .iter()
            .map(|r| r.media.hash.clone())
            .collect()
    }

    #[test]
    fn reload_swaps_changed_video_and_keeps_old_on_failure() {
        let dir = scratch("reload");
        copy(&dir, "aligned-360-h264.mp4", "hi.mp4");
        copy(&dir, "aligned-180-h264.mp4", "lo.mp4");
        let config = write_config(&dir, &["hi.mp4", "lo.mp4"]);
        let state = start(&config);
        let before = hashes(&state);
        let old_video = state.library().videos["v"].clone();

        // Unchanged: reused, not rebuilt.
        let r = reload(&state, &config).unwrap();
        assert_eq!((r.built, r.reused), (0, 1));
        assert!(Arc::ptr_eq(&old_video, &state.library().videos["v"]));

        // A different encode of the same size: new hashes.
        copy(&dir, "aligned-180-hevc.mp4", "lo.mp4");
        let r = reload(&state, &config).unwrap();
        assert_eq!(r.built, 1);
        let after = hashes(&state);
        assert_eq!(after[0], before[0]);
        assert_ne!(after[1], before[1]);
        // The request that held the old video can still finish.
        assert!(old_video.renditions[1].segments[0].data.is_some());

        // Broken replacement: the previous version stays.
        std::fs::write(dir.join("lo.mp4"), b"not an mp4").unwrap();
        let r = reload(&state, &config).unwrap();
        assert_eq!(r.failed.len(), 1);
        assert_eq!(hashes(&state), after);

        // Broken config: nothing changes.
        std::fs::write(&config, "[[video]\n").unwrap();
        assert!(reload(&state, &config).is_err());
        assert_eq!(hashes(&state), after);

        let m = &state.metrics;
        assert_eq!(
            (m.reload_success.load(Relaxed), m.reload_failure.load(Relaxed)),
            (2, 2)
        );
        assert_eq!(m.library_builds.load(Relaxed), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn watch_triggers_after_files_settle() {
        let dir = scratch("watch");
        copy(&dir, "aligned-180-h264.mp4", "a.mp4");
        let config = write_config(&dir, &["a.mp4"]);
        let trigger = Arc::new(Notify::new());
        let task = tokio::spawn(watch(config.clone(), Duration::from_millis(50), trigger.clone()));
        tokio::time::sleep(Duration::from_millis(120)).await;

        // Quiet: no trigger.
        let quiet = tokio::time::timeout(Duration::from_millis(200), trigger.notified()).await;
        assert!(quiet.is_err());

        copy(&dir, "aligned-180-hevc.mp4", "a.mp4");
        let fired = tokio::time::timeout(Duration::from_secs(3), trigger.notified()).await;
        assert!(fired.is_ok());
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

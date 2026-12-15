/*
 * seseragi
 * reload.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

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
use crate::library::{self, LoadReport, Refresh};
use crate::memlimit;
use crate::server::AppState;

/// Re-reads the config and rebuilds what changed, one video at a time: each rebuilt video is
/// swapped in as soon as it is ready, and the version it replaces drops its segment bytes, so
/// memory peaks at the library plus one video. Blocking: run it off the async workers.
pub fn reload(state: &AppState, config_path: &Path) -> Result<LoadReport, String> {
    let fail = |e: String| {
        state.metrics.reload_failure.fetch_add(1, Relaxed);
        state.last_reload_ok.store(false, Relaxed);
        tracing::error!("reload failed, still serving the previous library: {e}");
        Err(e)
    };
    let (config, plans) = match Config::from_file(config_path) {
        Ok(c) => c,
        Err(e) => return fail(format!("config: {e:#}")),
    };
    if let Some(startup) = &state.options.startup {
        let changed = startup.changed(&config.restart_only());
        if !changed.is_empty() {
            tracing::warn!(
                "changed in the config but applied only on restart: {}",
                changed.join(", ")
            );
        }
    }
    let opts = &state.options;
    let (setting, layer) = match memlimit::choose(
        config.memory_limit,
        opts.memory_env.as_deref(),
        opts.memory_cli.as_deref(),
    ) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let limit = memlimit::resolve(setting, layer, &memlimit::Probe::default());
    tracing::info!(bytes = ?limit.bytes, source = limit.source, "memory limit");
    state.set_memory(limit);
    let mut lib = (*state.library()).clone();
    let mut residency = library::residency_for(&plans, limit.bytes, &lib);
    let budget = library::KeepBudget::new(limit.bytes);

    let sampler = RssSampler::start();
    let started = Instant::now();
    let mut report = LoadReport::default();
    for plan in &plans {
        if budget.overflowed() {
            residency = library::Residency::Lazy;
        }
        let old = lib.videos.get(&plan.id).cloned();
        let old_fp = lib.fingerprints.get(&plan.id).cloned();
        let previous = old.as_deref().zip(old_fp.as_ref());
        // A video kept as it is still holds its segments: they count against the budget.
        let kept = |v: &Option<Arc<library::Video>>| {
            if let Some(v) = v
                && v.residency == library::Residency::Prebuilt
            {
                budget.take(v.held_segment_bytes());
            }
        };
        match library::refresh(plan, residency, previous, &budget) {
            Refresh::Unchanged => {
                kept(&old);
                report.reused += 1;
            }
            Refresh::SameContent(fp) => {
                tracing::info!(id = %plan.id, "files touched but unchanged: not rebuilt");
                kept(&old);
                lib.fingerprints.insert(plan.id.clone(), fp);
                report.reused += 1;
            }
            Refresh::Built(v, fp) => {
                lib.videos.insert(plan.id.clone(), Arc::new(*v));
                lib.fingerprints.insert(plan.id.clone(), fp);
                state.swap(lib.clone());
                report.built += 1;
            }
            Refresh::Failed(e) => {
                if old.is_some() {
                    tracing::error!(id = %plan.id, "video not rebuilt, keeping the previous version: {e}");
                    kept(&old);
                } else {
                    tracing::error!(id = %plan.id, "video skipped: {e}");
                }
                report.failed.push((plan.id.clone(), e));
            }
        }
    }
    lib.videos.retain(|id, _| plans.iter().any(|p| &p.id == id));
    lib.fingerprints.retain(|id, _| plans.iter().any(|p| &p.id == id));
    if budget.overflowed() {
        tracing::warn!("segments as built exceed the media budget: serving them lazily");
        lib.demote();
    }
    state.swap(lib);
    let peak = sampler.stop();
    state.metrics.library_built(started.elapsed());
    let ok = report.failed.is_empty();
    state.last_reload_ok.store(ok, Relaxed);
    if ok {
        state.metrics.reload_success.fetch_add(1, Relaxed);
    } else {
        state.metrics.reload_failure.fetch_add(1, Relaxed);
    }
    tracing::info!(
        built = report.built,
        reused = report.reused,
        failed = report.failed.len(),
        ms = started.elapsed().as_millis() as u64,
        peak_rss_mib = peak.map(|b| b as f64 / 1048576.0),
        "reloaded"
    );
    Ok(report)
}

/// Samples RSS every [`crate::rss::SAMPLE_INTERVAL`] on a thread until stopped; returns the
/// highest value.
struct RssSampler {
    stop: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<Option<u64>>,
}

impl RssSampler {
    fn start() -> Self {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            use std::sync::mpsc::RecvTimeoutError::Timeout;
            let mut peak = crate::rss::current();
            // Ends as soon as `stop` is dropped, without waiting out the interval.
            while stopped.recv_timeout(crate::rss::SAMPLE_INTERVAL) == Err(Timeout) {
                peak = peak.max(crate::rss::current());
            }
            peak.max(crate::rss::current())
        });
        Self { stop, thread }
    }

    fn stop(self) -> Option<u64> {
        drop(self.stop);
        self.thread.join().ok().flatten()
    }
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
        let (lib, report) = library::Library::load(&plans, library::Residency::Prebuilt);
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

        // Touched but identical: content hash says unchanged, nothing rebuilt.
        let f = std::fs::File::options()
            .write(true)
            .open(dir.join("lo.mp4"))
            .unwrap();
        f.set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        drop(f);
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
        // The unchanged rendition shares its bytes with the previous build: no second copy.
        let new_video = state.library().videos["v"].clone();
        let ptr = |v: &crate::library::Video| v.renditions[0].segments[0].data.as_ref().unwrap().as_ptr();
        assert_eq!(ptr(&new_video), ptr(&old_video));
        drop(new_video);
        // The request that held the old video can still finish; the kept copy has no bytes.
        assert!(old_video.renditions[1].segments[0].data.is_some());
        drop(old_video);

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
            (3, 2)
        );
        assert_eq!(m.library_builds.load(Relaxed), 4);
        assert!(!state.last_reload_ok.load(Relaxed));
        assert_eq!(state.health().unwrap_err(), ["last reload failed"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A video kept because its replacement failed still holds its segments: with them counted,
    /// the other video's new build no longer fits and the library turns lazy.
    #[test]
    fn a_version_kept_after_a_failed_rebuild_counts_against_the_budget() {
        let dir = scratch("kept-budget");
        copy(&dir, "aligned-360-h264.mp4", "a.mp4");
        copy(&dir, "aligned-180-h264.mp4", "b.mp4");
        let videos = "[[video]]\nid = \"a\"\nsegment_seconds = 2\nrenditions = [\"a.mp4\"]\n\
                      [[video]]\nid = \"b\"\nsegment_seconds = 2\nrenditions = [\"b.mp4\"]\n";
        let config = dir.join("seseragi.toml");
        std::fs::write(&config, videos).unwrap();
        let state = start(&config);
        let a = state.library().videos["a"].held_segment_bytes();

        std::fs::write(dir.join("a.mp4"), b"not an mp4").unwrap();
        copy(&dir, "aligned-180-hevc.mp4", "b.mp4");
        let (_, plans) = Config::from_file(&config).unwrap();
        let b = library::load_video(&plans[1], library::Residency::Prebuilt)
            .unwrap()
            .held_segment_bytes();
        // A media budget (80% of the limit) just short of both, though each fits alone.
        let budget = (a + b - 1) / 4 * 4;
        assert!(budget > a.max(b));
        std::fs::write(&config, format!("memory_limit = {}\n{videos}", budget / 4 * 5)).unwrap();

        let r = reload(&state, &config).unwrap();
        assert_eq!((r.built, r.failed.len()), (1, 1));
        let lib = state.library();
        assert_eq!(lib.videos["a"].held_segment_bytes(), a);
        assert_eq!(lib.videos["b"].residency, library::Residency::Lazy);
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

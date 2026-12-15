/*
 * seseragi
 * server.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! HTTP routes. URL parts are only compared with names already in memory; nothing reaches the
//! filesystem from here.

use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use axum::Router;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use http_body::Body as _;
use tokio::sync::{Semaphore, watch};

use crate::cache::SegmentCache;
use crate::library::{self, Library, Rendition, Video};
use crate::memlimit::Resolved;
use crate::metrics::{Gauges, Kind, Metrics};
use crate::range::{self, ByteRange};
use crate::select::{self, Hints};

const PLAYLIST: &str = "application/vnd.apple.mpegurl";
const MP4: &str = "video/mp4";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
/// Playlists keep their URL when a video is replaced, so they are cached briefly.
const SHORT: &str = "public, max-age=60";

#[derive(Debug, Clone)]
pub struct Options {
    /// Send `Accept-CH` with master playlists.
    pub client_hints: bool,
    /// Serve `/metrics` (on the admin router).
    pub metrics: bool,
    /// The memory limit at startup and where it came from.
    pub memory: Resolved,
    /// `SESERAGI_MEMORY_LIMIT` and `--memory-limit` as given at startup (they outrank the config
    /// file on reload too).
    pub memory_env: Option<String>,
    pub memory_cli: Option<String>,
    /// How long a replaced version stays reachable by its hashed URLs, for players that loaded
    /// its playlist before the replacement.
    pub keep_replaced: Duration,
    /// The restart-only settings as read at startup, to warn when a reload finds them changed.
    pub startup: Option<crate::config::RestartOnly>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            client_hints: true,
            metrics: true,
            memory: Resolved {
                bytes: None,
                source: "off",
            },
            memory_env: None,
            memory_cli: None,
            keep_replaced: Duration::from_secs(600),
            startup: None,
        }
    }
}

/// Health checks that must fail this many times in a row (5 s apart) to count.
pub const OVER_LIMIT_CHECKS: u32 = 3;

#[derive(Debug, Clone)]
pub struct MemState {
    pub configured: Resolved,
    /// Lowered under memory pressure (1.0 = the configured limit).
    pub factor: f64,
    pub under_pressure: bool,
    pub rss: Option<u64>,
    pub peak_rss: u64,
    /// Consecutive checks with RSS above 95% of the effective limit.
    pub over_checks: u32,
}

impl MemState {
    pub fn effective(&self) -> Option<u64> {
        self.configured.bytes.map(|b| (b as f64 * self.factor) as u64)
    }
}

/// A failed segment build is not tried again for this long: requests for it in the meantime get
/// the same error without reading the source file or logging again.
const BUILD_FAILURE_MEMORY: Duration = Duration::from_secs(10);

/// The outcome of a segment build, once there is one.
type Pending = watch::Receiver<Option<Result<Bytes, String>>>;

/// Shared by all requests. The library is swapped whole on reload; a request keeps the
/// `Arc<Video>` it started with.
pub struct AppState {
    library: ArcSwap<Library>,
    pub cache: SegmentCache,
    pub metrics: Metrics,
    pub options: Options,
    /// Segments being built on request, by hash: later requests wait for the same build.
    building: Mutex<HashMap<String, Pending>>,
    /// Recent build failures, by hash (see [`BUILD_FAILURE_MEMORY`]).
    failed: Mutex<HashMap<String, (Instant, String)>>,
    /// Bytes of the segments being built (counted against the media budget).
    building_bytes: AtomicUsize,
    /// Media budget left after resident data; the cache gets this minus `building_bytes`.
    cache_room: AtomicUsize,
    /// Builds running at once (each holds a whole segment in memory and a blocking thread).
    build_slots: Arc<Semaphore>,
    /// Replaced or removed versions (without segment bytes), newest last.
    retired: Mutex<Vec<(Instant, Arc<Video>)>>,
    mem: Mutex<MemState>,
    pub last_reload_ok: AtomicBool,
}

impl AppState {
    pub fn new(library: Library, options: Options) -> Arc<Self> {
        let state = Arc::new(Self {
            library: ArcSwap::from_pointee(Library::default()),
            cache: SegmentCache::default(),
            metrics: Metrics::default(),
            mem: Mutex::new(MemState {
                configured: options.memory,
                factor: 1.0,
                under_pressure: false,
                rss: None,
                peak_rss: 0,
                over_checks: 0,
            }),
            options,
            building: Mutex::default(),
            failed: Mutex::default(),
            building_bytes: AtomicUsize::new(0),
            cache_room: AtomicUsize::new(0),
            build_slots: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(2, |n| n.get()),
            )),
            retired: Mutex::default(),
            last_reload_ok: AtomicBool::new(true),
        });
        state.swap(library);
        state
    }

    pub fn library(&self) -> Arc<Library> {
        self.library.load_full()
    }

    pub fn mem(&self) -> MemState {
        self.mem.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The limit now in force (configured, lowered under pressure).
    pub fn memory_limit(&self) -> Option<u64> {
        self.mem().effective()
    }

    /// A new configured limit (reload).
    pub fn set_memory(&self, configured: Resolved) {
        self.mem.lock().unwrap_or_else(|e| e.into_inner()).configured = configured;
        self.apply_limit();
    }

    /// Puts `library` in service. A version it replaces stays reachable for `keep_replaced`,
    /// without its segment bytes: those are rebuilt on request from the old file.
    pub fn swap(&self, library: Library) {
        let library = Arc::new(library);
        let old = self.library.swap(library.clone());
        let now = Instant::now();
        {
            let mut retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
            for v in old.videos.values() {
                if !library.videos.get(&v.id).is_some_and(|n| Arc::ptr_eq(n, v)) {
                    retired.push((now, Arc::new(v.light())));
                }
            }
        }
        drop(old);
        self.expire_retired();
    }

    /// Drops replaced versions older than `keep_replaced`, then resizes the cache.
    pub fn expire_retired(&self) {
        let keep = self.options.keep_replaced;
        self.retired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(t, _)| t.elapsed() < keep);
        self.apply_limit();
    }

    /// The cache gets the media budget of the effective limit minus resident data and the
    /// segments being built.
    fn apply_limit(&self) {
        let Some(limit) = self.memory_limit() else {
            self.cache_room.store(0, Relaxed);
            self.cache.set_capacity(0);
            return;
        };
        let budget = library::media_budget(limit);
        let resident = self.resident_bytes() as u64;
        if resident > budget {
            tracing::warn!(resident, budget, "resident media alone exceeds the media budget");
        }
        let room = budget.saturating_sub(resident);
        self.cache_room
            .store(usize::try_from(room).unwrap_or(usize::MAX), Relaxed);
        self.fit_cache();
    }

    /// Cache capacity: the room left by resident data, minus the segments being built.
    fn fit_cache(&self) {
        let room = self.cache_room.load(Relaxed);
        self.cache
            .set_capacity(room.saturating_sub(self.building_bytes.load(Relaxed)));
    }

    fn resident_bytes(&self) -> usize {
        self.resident_by_kind().iter().sum()
    }

    /// [playlist, init, segment] bytes held, current and replaced versions.
    fn resident_by_kind(&self) -> [usize; 3] {
        let lib = self.library();
        let retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        lib.videos
            .values()
            .chain(retired.iter().map(|(_, v)| v))
            .map(|v| v.resident_by_kind())
            .fold([0; 3], |a, b| [a[0] + b.0, a[1] + b.1, a[2] + b.2])
    }

    /// One periodic check: RSS, memory pressure (a factor from [`crate::pressure`]), expiry.
    pub fn check(&self, rss: Option<u64>, factor: f64, under_pressure: bool) {
        {
            let mut m = self.mem.lock().unwrap_or_else(|e| e.into_inner());
            if (m.factor - factor).abs() > 1e-9 {
                tracing::warn!(
                    factor,
                    limit = m.configured.bytes.map(|b| (b as f64 * factor) as u64),
                    under_pressure,
                    "memory pressure: effective limit changed"
                );
            }
            m.factor = factor;
            m.under_pressure = under_pressure;
            m.rss = rss;
            m.peak_rss = m
                .peak_rss
                .max(rss.unwrap_or(0))
                .max(crate::rss::peak().unwrap_or(0));
            let over = matches!((rss, m.effective()), (Some(r), Some(l)) if r as f64 > l as f64 * 0.95);
            m.over_checks = if over { m.over_checks + 1 } else { 0 };
        }
        self.expire_retired();
    }

    /// Ok, or the reasons the server is degraded.
    pub fn health(&self) -> Result<(), Vec<String>> {
        let mut why = Vec::new();
        if self.library().videos.is_empty() {
            why.push("no video loaded".to_string());
        }
        if !self.last_reload_ok.load(Relaxed) {
            why.push("last reload failed".to_string());
        }
        let m = self.mem();
        if m.over_checks >= OVER_LIMIT_CHECKS {
            why.push(format!(
                "memory above 95% of the limit (rss {} of {} bytes)",
                m.rss.unwrap_or(0),
                m.effective().unwrap_or(0)
            ));
        }
        if why.is_empty() { Ok(()) } else { Err(why) }
    }

    pub fn gauges(&self) -> Gauges {
        let lib = self.library();
        let c = self.cache.stats();
        let m = self.mem();
        let [playlist, init, segment] = self.resident_by_kind();
        Gauges {
            videos: lib.videos.len(),
            resident_playlist: playlist,
            resident_init: init,
            resident_segment: segment,
            cache_bytes: c.used,
            building_bytes: self.building_bytes.load(Relaxed),
            cache_entries: c.entries,
            cache_evictions: c.evictions,
            cache_rejected: c.rejected,
            memory_limit: m.configured.bytes,
            effective_limit: m.effective(),
            limit_source: m.configured.source,
            under_pressure: m.under_pressure,
            rss: m.rss,
            peak_rss: m.peak_rss,
            healthy: self.health().is_ok(),
        }
    }

    fn video(&self, id: &str) -> Option<Arc<Video>> {
        self.library.load().videos.get(id).cloned()
    }

    /// The current version of a rendition if `wanted` accepts it, else the newest replaced
    /// version that does (hashed URLs from an older playlist).
    fn find(
        &self,
        id: &str,
        rendition: &str,
        wanted: impl Fn(&Rendition) -> bool,
    ) -> Option<(Arc<Video>, usize)> {
        let pick = |v: &Arc<Video>| {
            let i = v.renditions.iter().position(|r| r.name == rendition)?;
            wanted(&v.renditions[i]).then(|| (v.clone(), i))
        };
        if let Some(found) = self.video(id).as_ref().and_then(pick) {
            return Some(found);
        }
        let retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        retired
            .iter()
            .rev()
            .filter(|(t, v)| v.id == id && t.elapsed() < self.options.keep_replaced)
            .find_map(|(_, v)| pick(v))
    }

    /// Segment bytes: prebuilt, cached, or built now (once, however many requests wait for it).
    ///
    /// The build runs in its own task, which puts the result in the cache and removes the map
    /// entry: requests that give up waiting do not stop it, and the next request finds the result.
    async fn segment(self: &Arc<Self>, video: &Arc<Video>, r: usize, n: usize) -> Result<Bytes, String> {
        let seg = &video.renditions[r].segments[n];
        if let Some(d) = &seg.data {
            return Ok(d.clone());
        }
        if let Some(d) = self.cache.get(&seg.hash) {
            self.metrics.cache_hits.fetch_add(1, Relaxed);
            return Ok(d);
        }
        let mut pending = {
            let mut b = self.building.lock().unwrap_or_else(|e| e.into_inner());
            match b.get(&seg.hash) {
                Some(p) => p.clone(),
                None => {
                    // Checked again under the lock: a build may have just finished.
                    if let Some(d) = self.cache.get(&seg.hash) {
                        self.metrics.cache_hits.fetch_add(1, Relaxed);
                        return Ok(d);
                    }
                    if let Some(e) = self.recent_failure(&seg.hash) {
                        return Err(e);
                    }
                    let (tx, rx) = watch::channel(None);
                    b.insert(seg.hash.clone(), rx.clone());
                    self.start_build(video.clone(), r, n, tx);
                    rx
                }
            }
        };
        match pending.wait_for(Option::is_some).await {
            Ok(done) => done.clone().unwrap_or_else(|| Err("segment build lost".into())),
            Err(_) => Err("segment builder failed".into()),
        }
    }

    fn recent_failure(&self, hash: &str) -> Option<String> {
        let failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        let (at, e) = failed.get(hash)?;
        (at.elapsed() < BUILD_FAILURE_MEMORY).then(|| e.clone())
    }

    fn start_build(
        self: &Arc<Self>,
        video: Arc<Video>,
        r: usize,
        n: usize,
        tx: watch::Sender<Option<Result<Bytes, String>>>,
    ) {
        self.metrics.cache_misses.fetch_add(1, Relaxed);
        let len = video.renditions[r].segments[n].len;
        // Removes the map entry and the byte count however the task ends.
        let mut guard = BuildGuard {
            state: self.clone(),
            hash: video.renditions[r].segments[n].hash.clone(),
            len: 0,
        };
        tokio::spawn(async move {
            let state = guard.state.clone();
            let slot = state.build_slots.clone().acquire_owned().await;
            // Counted only now: builds waiting for a slot hold no bytes yet, and must not
            // shrink the cache.
            guard.hold_bytes(len);
            let v = video.clone();
            let built = tokio::task::spawn_blocking(move || {
                let _slot = slot;
                v.renditions[r].build_segment(n)
            })
            .await
            .unwrap_or_else(|e| Err(format!("segment builder failed: {e}")));
            // Built bytes now either enter the cache or are dropped.
            guard.release_bytes();
            match &built {
                Ok(d) => state
                    .cache
                    .insert(&guard.hash, d.clone(), video.renditions[r].bandwidth),
                Err(e) => {
                    state.metrics.segment_build_errors.fetch_add(1, Relaxed);
                    tracing::error!(video = %video.id, "{e}");
                    let mut failed = state.failed.lock().unwrap_or_else(|e| e.into_inner());
                    failed.retain(|_, (at, _)| at.elapsed() < BUILD_FAILURE_MEMORY);
                    failed.insert(guard.hash.clone(), (Instant::now(), e.clone()));
                }
            }
            drop(guard);
            let _ = tx.send(Some(built));
        });
    }
}

struct BuildGuard {
    state: Arc<AppState>,
    hash: String,
    len: usize,
}

impl BuildGuard {
    fn hold_bytes(&mut self, len: usize) {
        self.state.building_bytes.fetch_add(len, Relaxed);
        self.len = len;
        self.state.fit_cache();
    }

    fn release_bytes(&mut self) {
        self.state.building_bytes.fetch_sub(self.len, Relaxed);
        self.len = 0;
        self.state.fit_cache();
    }
}

impl Drop for BuildGuard {
    fn drop(&mut self) {
        self.state
            .building
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.hash);
        if self.len > 0 {
            self.release_bytes();
        }
    }
}

/// Limits applied to every request.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_concurrent_requests: usize,
    pub request_timeout: Duration,
}

/// The media: playlists and segments. Nothing else is served here.
pub fn router(state: Arc<AppState>) -> Router {
    counted(media_routes(), state)
}

fn media_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v/{id}/master.m3u8", get(master))
        .route("/v/{id}/{rendition}/{file}", get(rendition_file))
        .fallback(|| async { not_found() })
}

/// The counting layer goes outermost, so a 503 from [`with_limits`] is counted too.
fn counted(routes: Router<Arc<AppState>>, state: Arc<AppState>) -> Router {
    routes
        .layer(middleware::from_fn_with_state(state.clone(), count))
        .with_state(state)
}

/// `/healthz` and `/metrics` (unless turned off), for the admin listener only.
pub fn admin_router(state: Arc<AppState>) -> Router {
    let mut r = Router::new().route("/healthz", get(healthz));
    if state.options.metrics {
        r = r.route("/metrics", get(metrics));
    }
    r.fallback(|| async { not_found() }).with_state(state)
}

/// [`router`] with a request timeout and a cap on requests handled at once.
pub fn router_with_limits(state: Arc<AppState>, limits: Limits) -> Router {
    counted(with_limits(media_routes(), limits), state)
}

/// One cap on requests handled at once, shared by every route (a tower concurrency layer added
/// with `Router::layer` would get a semaphore per route), and a timeout that also covers the wait
/// for a slot: a request not answered within `request_timeout` gets 503.
pub fn with_limits<S: Clone + Send + Sync + 'static>(router: Router<S>, limits: Limits) -> Router<S> {
    let gate = Arc::new(Gate {
        slots: tokio::sync::Semaphore::new(limits.max_concurrent_requests.max(1)),
        timeout: limits.request_timeout,
    });
    router.layer(middleware::from_fn_with_state(gate, limit))
}

struct Gate {
    slots: tokio::sync::Semaphore,
    timeout: Duration,
}

async fn limit(State(gate): State<Arc<Gate>>, req: Request, next: Next) -> Response {
    let run = async {
        let _slot = gate.slots.acquire().await.expect("never closed");
        next.run(req).await
    };
    match tokio::time::timeout(gate.timeout, run).await {
        Ok(res) => res,
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, "no-store"), (header::RETRY_AFTER, "2")],
            "busy\n",
        )
            .into_response(),
    }
}

fn kind_of(path: &str) -> Kind {
    let Some(rest) = path.strip_prefix("/v/") else {
        return Kind::Other;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [_, "master.m3u8"] => Kind::Master,
        [_, _, file] => match parse_file(file) {
            Some(FileRequest::Media) => Kind::Media,
            Some(FileRequest::Init { .. }) => Kind::Init,
            Some(FileRequest::Segment { .. }) => Kind::Segment,
            None => Kind::Other,
        },
        _ => Kind::Other,
    }
}

async fn count(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let kind = kind_of(req.uri().path());
    let head = req.method() == Method::HEAD;
    let res = next.run(req).await;
    let bytes = if head {
        0
    } else {
        res.body().size_hint().exact().unwrap_or(0) as usize
    };
    state.metrics.request(kind, res.status().as_u16(), bytes);
    res
}

async fn healthz(State(state): State<Arc<AppState>>) -> Response {
    match state.health() {
        Ok(()) => ([(header::CACHE_CONTROL, "no-store")], "ok\n").into_response(),
        Err(why) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, "no-store")],
            format!("degraded: {}\n", why.join("; ")),
        )
            .into_response(),
    }
}

async fn metrics(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        state.metrics.render(&state.gauges()),
    )
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CACHE_CONTROL, "no-store")],
        "not found\n",
    )
        .into_response()
}

async fn master(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let Some(v) = state.video(&id) else {
        return not_found();
    };
    let ch = state.options.client_hints;
    let hints = Hints::from_request(&headers, query.as_deref(), ch);
    let sizes: Vec<(u32, u32)> = v
        .renditions
        .iter()
        .map(|r| (r.width.into(), r.height.into()))
        .collect();
    let asset = v.master_for(&select::select(&sizes, &hints));
    let mut h = base_headers(&asset.hash, SHORT);
    let vary = if ch { select::VARY } else { select::VARY_NO_CH };
    h.insert(header::VARY, HeaderValue::from_static(vary));
    if ch {
        h.insert(
            HeaderName::from_static("accept-ch"),
            HeaderValue::from_static(select::ACCEPT_CH),
        );
    }
    if not_modified(&headers, &asset.hash) {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }
    full(h, PLAYLIST, asset.data)
}

/// What the last path segment asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum FileRequest<'a> {
    Media,
    Init { hash: &'a str },
    Segment { n: usize, hash: &'a str },
}

pub fn parse_file(file: &str) -> Option<FileRequest<'_>> {
    if file == "media.m3u8" {
        return Some(FileRequest::Media);
    }
    if let Some(hash) = file.strip_prefix("init.").and_then(|f| f.strip_suffix(".mp4")) {
        return Some(FileRequest::Init { hash });
    }
    let (n, hash) = file.strip_suffix(".m4s")?.split_once('.')?;
    // Digits only and no leading zeros: one URL per segment.
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) || (n.len() > 1 && n.starts_with('0')) {
        return None;
    }
    Some(FileRequest::Segment {
        n: n.parse().ok()?,
        hash,
    })
}

async fn rendition_file(
    State(state): State<Arc<AppState>>,
    Path((id, rendition, file)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    match parse_file(&file) {
        Some(FileRequest::Media) => {
            let Some((v, ri)) = state.video(&id).and_then(|v| {
                let i = v.renditions.iter().position(|r| r.name == rendition)?;
                Some((v, i))
            }) else {
                return not_found();
            };
            let r = &v.renditions[ri];
            let h = base_headers(&r.media.hash, SHORT);
            if not_modified(&headers, &r.media.hash) {
                return (StatusCode::NOT_MODIFIED, h).into_response();
            }
            full(h, PLAYLIST, r.media.data.clone())
        }
        Some(FileRequest::Init { hash }) => match state.find(&id, &rendition, |r| r.init.hash == hash) {
            Some((v, ri)) => {
                let init = &v.renditions[ri].init;
                media_body(&headers, &init.hash, init.data.clone())
            }
            None => not_found(),
        },
        Some(FileRequest::Segment { n, hash }) => {
            let found = state.find(&id, &rendition, |r| {
                r.segments.get(n).is_some_and(|s| s.hash == hash)
            });
            let Some((v, ri)) = found else {
                return not_found();
            };
            // Answer revalidation before building a lazy segment.
            if not_modified(&headers, hash) {
                return (StatusCode::NOT_MODIFIED, media_headers(hash)).into_response();
            }
            match state.segment(&v, ri, n).await {
                Ok(data) => media_body(&headers, hash, data),
                Err(_) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::CACHE_CONTROL, "no-store"), (header::RETRY_AFTER, "2")],
                    "segment unavailable\n",
                )
                    .into_response(),
            }
        }
        None => not_found(),
    }
}

fn base_headers(hash: &str, cache: &'static str) -> HeaderMap {
    let etag = HeaderValue::from_str(&format!("\"{hash}\"")).expect("hex is a valid header value");
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(header::ETAG, etag);
    // Public media for players on other origins (hls.js uses fetch/XHR).
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h
}

fn media_headers(hash: &str) -> HeaderMap {
    let mut h = base_headers(hash, IMMUTABLE);
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h
}

fn full(mut h: HeaderMap, content_type: &'static str, body: Bytes) -> Response {
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    (StatusCode::OK, h, body).into_response()
}

/// Init or media segment: whole, or one byte range of it.
fn media_body(req: &HeaderMap, hash: &str, data: Bytes) -> Response {
    let mut h = media_headers(hash);
    if not_modified(req, hash) {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }
    let len = data.len() as u64;
    // If-Range with another validator: the client's copy is stale, send it all.
    let if_range_ok = req
        .get(header::IF_RANGE)
        .is_none_or(|v| v.as_bytes() == format!("\"{hash}\"").as_bytes());
    let range = req.get(header::RANGE).and_then(|v| v.to_str().ok());
    let wanted = if if_range_ok {
        range::parse(range, len)
    } else {
        ByteRange::Full
    };
    match wanted {
        ByteRange::Full => full(h, MP4, data),
        ByteRange::Partial(a, b) => {
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(MP4));
            h.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {a}-{b}/{len}")).expect("ascii"),
            );
            let body = data.slice(a as usize..=b as usize);
            (StatusCode::PARTIAL_CONTENT, h, body).into_response()
        }
        ByteRange::Unsatisfiable => {
            h.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{len}")).expect("ascii"),
            );
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            (StatusCode::RANGE_NOT_SATISFIABLE, h).into_response()
        }
    }
}

fn not_modified(req: &HeaderMap, hash: &str) -> bool {
    let etag = format!("\"{hash}\"");
    req.get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .map(str::trim)
                .any(|t| t == "*" || t.trim_start_matches("W/") == etag)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Residency;
    use crate::library::tests::video_with;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn file_names() {
        assert_eq!(parse_file("media.m3u8"), Some(FileRequest::Media));
        assert_eq!(
            parse_file("init.abc.mp4"),
            Some(FileRequest::Init { hash: "abc" })
        );
        assert_eq!(
            parse_file("12.abc.m4s"),
            Some(FileRequest::Segment { n: 12, hash: "abc" })
        );
        assert_eq!(
            parse_file("0.abc.m4s"),
            Some(FileRequest::Segment { n: 0, hash: "abc" })
        );
        for bad in [
            "01.abc.m4s",
            "+1.abc.m4s",
            "-1.abc.m4s",
            ".abc.m4s",
            "1.m4s",
            "x.abc.m4s",
            "../media.m3u8",
            "",
        ] {
            assert_eq!(parse_file(bad), None, "{bad}");
        }
    }

    const FILES: [&str; 4] = [
        "aligned-360-h264.mp4",
        "aligned-180-h264.mp4",
        "aligned-180-av1.mp4",
        "aligned-180-hevc.mp4",
    ];

    fn state_with(residency: Residency, options: Options) -> Arc<AppState> {
        let mut v = video_with("demo", &FILES, 2.0, residency).unwrap();
        if residency == Residency::Lazy {
            // The fixtures are shorter than PINNED_SECONDS; drop the bytes to exercise the cache.
            v = v.light();
        }
        let mut lib = Library::default();
        lib.videos.insert("demo".into(), Arc::new(v));
        AppState::new(lib, options)
    }

    fn app() -> (Router, Arc<AppState>) {
        let s = state_with(Residency::Prebuilt, Options::default());
        (router(s.clone()), s)
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = res.into_parts();
        (
            parts.status,
            parts.headers,
            body.collect().await.unwrap().to_bytes(),
        )
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        inm: Option<&str>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        match inm {
            Some(t) => send(app, method, uri, &[("if-none-match", t)]).await,
            None => send(app, method, uri, &[]).await,
        }
    }

    fn seg_url(s: &AppState, r: &str, n: usize) -> (String, Bytes) {
        let lib = s.library();
        let rend = lib.videos["demo"].rendition(r).unwrap();
        let seg = &rend.segments[n];
        let data = seg.data.clone().unwrap_or_else(|| rend.build_segment(n).unwrap());
        (format!("/v/demo/{r}/{n}.{}.m4s", seg.hash), data)
    }

    #[tokio::test]
    async fn serves_all_urls() {
        let (app, state) = app();
        let lib = state.library();
        let r = lib.videos["demo"].rendition("aligned-180-h264").unwrap();

        let (s, h, b) = call(&app, "GET", "/v/demo/master.m3u8", None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h[header::CACHE_CONTROL], SHORT);
        assert_eq!(h[header::CONTENT_TYPE], PLAYLIST);
        assert!(
            std::str::from_utf8(&b)
                .unwrap()
                .contains("aligned-180-h264/media.m3u8")
        );

        let (s, h, b) = call(&app, "GET", "/v/demo/aligned-180-h264/media.m3u8", None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, r.media.data);
        assert!(h.get(header::VARY).is_none() && h.get(header::ACCEPT_RANGES).is_none());

        let init = format!("/v/demo/aligned-180-h264/init.{}.mp4", r.init.hash);
        let (s, h, b) = call(&app, "GET", &init, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h[header::CACHE_CONTROL], IMMUTABLE);
        assert_eq!(h[header::ACCEPT_RANGES], "bytes");
        assert_eq!(b, r.init.data);

        let (seg, data) = seg_url(&state, "aligned-180-h264", 3);
        let (s, h, b) = call(&app, "GET", &seg, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h[header::ETAG], format!("\"{}\"", r.segments[3].hash));
        assert!(h.get(header::VARY).is_none());
        assert_eq!(b, data);

        let (s, h, b) = call(&app, "HEAD", &seg, None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.is_empty());
        assert_eq!(h[header::ETAG], format!("\"{}\"", r.segments[3].hash));

        let etag = h[header::ETAG].to_str().unwrap().to_string();
        let (s, h, b) = call(&app, "GET", &seg, Some(&etag)).await;
        assert_eq!(s, StatusCode::NOT_MODIFIED);
        assert!(b.is_empty());
        assert_eq!(h[header::CACHE_CONTROL], IMMUTABLE);

        let (s, _, b) = call(&admin_router(state.clone()), "GET", "/healthz", None).await;
        assert_eq!((s, &b[..]), (StatusCode::OK, &b"ok\n"[..]));
    }

    #[tokio::test]
    async fn health_and_metrics_are_not_on_the_media_router() {
        let (app, state) = app();
        for uri in ["/healthz", "/metrics"] {
            assert_eq!(
                call(&app, "GET", uri, None).await.0,
                StatusCode::NOT_FOUND,
                "{uri}"
            );
            assert_eq!(
                call(&admin_router(state.clone()), "GET", uri, None).await.0,
                StatusCode::OK,
                "{uri}"
            );
        }
        let admin = admin_router(state);
        assert_eq!(
            call(&admin, "GET", "/v/demo/master.m3u8", None).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn unknown_names_are_404() {
        let (app, state) = app();
        let lib = state.library();
        let r = lib.videos["demo"].rendition("aligned-180-h264").unwrap();
        let good = &r.segments[0].hash;
        for uri in [
            "/v/nope/master.m3u8".to_string(),
            "/v/demo/nope/media.m3u8".into(),
            "/v/demo/aligned-180-h264/init.0000.mp4".into(),
            "/v/demo/aligned-180-h264/0.0000.m4s".into(),
            format!("/v/demo/aligned-180-h264/99.{good}.m4s"),
            format!("/v/demo/aligned-180-h264/1.{good}.m4s"),
            "/v/demo/../../etc/passwd".into(),
            "/v/demo/aligned-180-h264/..%2f..%2fCargo.toml".into(),
            "/v/%2e%2e/aligned-180-h264/media.m3u8".into(),
            "/".into(),
        ] {
            let (s, _, _) = call(&app, "GET", &uri, None).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{uri}");
        }
    }

    fn listed(body: &Bytes) -> Vec<String> {
        std::str::from_utf8(body)
            .unwrap()
            .lines()
            .filter(|l| l.ends_with("/media.m3u8"))
            .map(|l| l.trim_end_matches("/media.m3u8").to_string())
            .collect()
    }

    #[tokio::test]
    async fn master_follows_hints() {
        let (app, _) = app();
        let url = "/v/demo/master.m3u8";
        let (_, h, b) = call(&app, "GET", url, None).await;
        assert_eq!(listed(&b).len(), 4);
        assert_eq!(h[header::VARY], select::VARY);
        assert_eq!(h["accept-ch"], select::ACCEPT_CH);
        let all_etag = h[header::ETAG].clone();

        // 320 device px: the 320-wide renditions (three codecs) plus the next size up (640).
        let vp = [("sec-ch-viewport-width", "160"), ("sec-ch-dpr", "2")];
        let (_, h, b) = send(&app, "GET", url, &vp).await;
        assert_eq!(listed(&b).len(), 4);
        assert_eq!(h[header::ETAG], all_etag);

        let (_, h, b) = send(&app, "GET", "/v/demo/master.m3u8?max=180", &[]).await;
        assert_eq!(
            listed(&b),
            ["aligned-180-h264", "aligned-180-av1", "aligned-180-hevc"]
        );
        assert_ne!(h[header::ETAG], all_etag);
        let small = h[header::ETAG].to_str().unwrap().to_string();

        let (s, h, b) = send(
            &app,
            "GET",
            "/v/demo/master.m3u8?max=180",
            &[("if-none-match", &small)],
        )
        .await;
        assert_eq!(s, StatusCode::NOT_MODIFIED);
        assert!(b.is_empty());
        assert_eq!(h[header::VARY], select::VARY);

        let (_, _, b) = send(&app, "GET", url, &[("save-data", "on")]).await;
        assert_eq!(listed(&b).len(), 4); // all at or below 480

        let s = state_with(
            Residency::Prebuilt,
            Options {
                client_hints: false,
                ..Options::default()
            },
        );
        let app = router(s);
        let (_, h, _) = call(&app, "GET", url, None).await;
        assert!(h.get("accept-ch").is_none());
        assert_eq!(h[header::VARY], "Save-Data");
        // The hints are not read either: a small viewport still gets every rendition.
        let vp = [("sec-ch-viewport-width", "100"), ("sec-ch-dpr", "1")];
        let (_, _, b) = send(&app, "GET", url, &vp).await;
        assert_eq!(listed(&b).len(), 4);
    }

    #[tokio::test]
    async fn ranges() {
        let (app, state) = app();
        let (seg, data) = seg_url(&state, "aligned-360-h264", 1);
        let len = data.len();

        let (s, h, b) = send(&app, "GET", &seg, &[("range", "bytes=0-99")]).await;
        assert_eq!(s, StatusCode::PARTIAL_CONTENT);
        assert_eq!(h[header::CONTENT_RANGE], format!("bytes 0-99/{len}"));
        assert_eq!(b, data.slice(0..100));

        let (s, _, b) = send(&app, "GET", &seg, &[("range", "bytes=-10")]).await;
        assert_eq!(s, StatusCode::PARTIAL_CONTENT);
        assert_eq!(b, data.slice(len - 10..));

        let (s, h, b) = send(&app, "GET", &seg, &[("range", &format!("bytes={len}-"))]).await;
        assert_eq!(s, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(h[header::CONTENT_RANGE], format!("bytes */{len}"));
        assert!(b.is_empty());

        // If-Range with a stale validator: the whole body.
        let stale = [("range", "bytes=0-9"), ("if-range", "\"other\"")];
        let (s, _, b) = send(&app, "GET", &seg, &stale).await;
        assert_eq!((s, b.len()), (StatusCode::OK, len));

        let lib = state.library();
        let r = lib.videos["demo"].rendition("aligned-360-h264").unwrap();
        let init = format!("/v/demo/aligned-360-h264/init.{}.mp4", r.init.hash);
        let (s, _, b) = send(&app, "GET", &init, &[("range", "bytes=4-7")]).await;
        assert_eq!((s, &b[..]), (StatusCode::PARTIAL_CONTENT, &b"ftyp"[..]));

        // Playlists ignore Range.
        let (s, _, _) = send(
            &app,
            "GET",
            "/v/demo/aligned-360-h264/media.m3u8",
            &[("range", "bytes=0-1")],
        )
        .await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn lazy_segments_use_the_bounded_cache() {
        let probe = state_with(Residency::Lazy, Options::default());
        let resident = probe.library().resident_bytes() as u64;
        let one = probe.library().videos["demo"].renditions[0].segments[0].len as u64;
        // Media budget (80% of the limit) for about two segments of the largest rendition.
        let limit = (resident + 2 * one + one / 2) * 5 / 4 + 5;
        let state = state_with(
            Residency::Lazy,
            Options {
                memory: Resolved {
                    bytes: Some(limit),
                    source: "config",
                },
                ..Options::default()
            },
        );
        let app = router(state.clone());
        for round in 0..2 {
            for n in 0..4 {
                let (url, data) = seg_url(&state, "aligned-360-h264", n);
                let (s, _, b) = call(&app, "GET", &url, None).await;
                assert_eq!(s, StatusCode::OK, "round {round} segment {n}");
                assert_eq!(b, data);
                let g = state.gauges();
                let resident = g.resident_playlist + g.resident_init + g.resident_segment;
                assert!((resident + g.cache_bytes) as u64 <= limit * 4 / 5);
            }
        }
        let m = &state.metrics;
        let hits = m.cache_hits.load(Relaxed);
        let misses = m.cache_misses.load(Relaxed);
        assert_eq!(hits + misses, 8);
        assert!(misses >= 5, "{misses}");
        assert!(state.cache.stats().evictions >= 3);

        // Repeated requests for one segment hit the cache.
        let (url, _) = seg_url(&state, "aligned-180-h264", 0);
        for _ in 0..3 {
            call(&app, "GET", &url, None).await;
        }
        assert!(m.cache_hits.load(Relaxed) >= hits + 2);
    }

    #[tokio::test]
    async fn concurrent_misses_build_once() {
        let state = state_with(
            Residency::Lazy,
            Options {
                memory: Resolved {
                    bytes: Some(u64::MAX / 2),
                    source: "config",
                },
                ..Options::default()
            },
        );
        let (url, data) = seg_url(&state, "aligned-360-h264", 2);
        let app = router(state.clone());
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let app = app.clone();
                let url = url.clone();
                tokio::spawn(async move { call(&app, "GET", &url, None).await })
            })
            .collect();
        for t in tasks {
            let (s, _, b) = t.await.unwrap();
            assert_eq!((s, b), (StatusCode::OK, data.clone()));
        }
        assert_eq!(state.metrics.cache_misses.load(Relaxed), 1);
    }

    #[tokio::test]
    async fn builds_waiting_for_a_slot_do_not_shrink_the_cache() {
        let state = state_with(
            Residency::Lazy,
            Options {
                memory: Resolved {
                    bytes: Some(u64::MAX / 2),
                    source: "config",
                },
                ..Options::default()
            },
        );
        let capacity = state.cache.stats().capacity;
        let video = state.library().videos["demo"].clone();
        // Every build slot is busy.
        let slots = state.build_slots.available_permits() as u32;
        let busy = state.build_slots.clone().acquire_many_owned(slots).await.unwrap();
        let waiters: Vec<_> = (0..3)
            .map(|n| {
                let (s, v) = (state.clone(), video.clone());
                tokio::spawn(async move { s.segment(&v, 0, n).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(state.building.lock().unwrap().len(), 3);
        assert_eq!(state.building_bytes.load(Relaxed), 0);
        assert_eq!(state.cache.stats().capacity, capacity);
        drop(busy);
        for w in waiters {
            w.await.unwrap().unwrap();
        }
        assert_eq!(state.building_bytes.load(Relaxed), 0);
        assert_eq!(state.cache.stats().capacity, capacity);
    }

    #[tokio::test]
    async fn a_failed_build_is_not_repeated_at_once() {
        let state = state_with(Residency::Lazy, Options::default());
        // As if the source file had been overwritten: the segment no longer matches its hash.
        let mut video = state.library().videos["demo"].light();
        video.renditions[0].segments[1].hash = "0".repeat(16);
        let video = Arc::new(video);
        for _ in 0..3 {
            let e = state.segment(&video, 0, 1).await.unwrap_err();
            assert!(e.contains("differs from load time"), "{e}");
        }
        assert_eq!(state.metrics.cache_misses.load(Relaxed), 1);
        assert_eq!(state.metrics.segment_build_errors.load(Relaxed), 1);
        assert!(state.building.lock().unwrap().is_empty());

        // Once the failure is forgotten the build is tried again.
        let long_ago = Instant::now().checked_sub(BUILD_FAILURE_MEMORY).unwrap();
        state
            .failed
            .lock()
            .unwrap()
            .values_mut()
            .for_each(|f| f.0 = long_ago);
        state.segment(&video, 0, 1).await.unwrap_err();
        assert_eq!(state.metrics.segment_build_errors.load(Relaxed), 2);
        assert_eq!(state.failed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_abandoned_build_finishes_once_and_cleans_up() {
        let state = state_with(
            Residency::Lazy,
            Options {
                memory: Resolved {
                    bytes: Some(u64::MAX / 2),
                    source: "config",
                },
                ..Options::default()
            },
        );
        let video = state.library().videos["demo"].clone();
        // Every waiter goes away at once.
        let waiter = tokio::spawn({
            let (s, v) = (state.clone(), video.clone());
            async move { s.segment(&v, 0, 1).await }
        });
        tokio::task::yield_now().await;
        waiter.abort();
        let hash = video.renditions[0].segments[1].hash.clone();
        let mut waited = 0;
        while state.cache.get(&hash).is_none() && waited < 200 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            waited += 1;
        }
        assert!(
            state.cache.get(&hash).is_some(),
            "the build went on and filled the cache"
        );
        assert!(state.building.lock().unwrap().is_empty());
        assert_eq!(state.building_bytes.load(Relaxed), 0);
        state.segment(&video, 0, 1).await.unwrap();
        assert_eq!(state.metrics.cache_misses.load(Relaxed), 1);
    }

    #[tokio::test]
    async fn metrics_endpoint() {
        let (app, state) = app();
        call(&app, "GET", "/v/demo/master.m3u8", None).await;
        call(&app, "GET", "/nope", None).await;
        let (seg, data) = seg_url(&state, "aligned-180-h264", 0);
        call(&app, "GET", &seg, None).await;
        call(&app, "HEAD", &seg, None).await;
        let (s, h, b) = call(&admin_router(state.clone()), "GET", "/metrics", None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(
            h[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/plain; version=0.0.4")
        );
        let text = std::str::from_utf8(&b).unwrap();
        crate::metrics::tests::check_exposition(text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert!(text.contains("seseragi_requests_total{kind=\"master\",status=\"200\"} 1\n"));
        assert!(text.contains("seseragi_requests_total{kind=\"other\",status=\"404\"} 1\n"));
        assert!(text.contains("seseragi_requests_total{kind=\"segment\",status=\"200\"} 2\n"));
        assert!(text.contains(&format!(
            "seseragi_response_bytes_total{{kind=\"segment\"}} {}\n",
            data.len()
        )));
        assert!(text.contains("seseragi_videos 1\n"));

        let off = state_with(
            Residency::Prebuilt,
            Options {
                metrics: false,
                ..Options::default()
            },
        );
        let (s, _, _) = call(&admin_router(off), "GET", "/metrics", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn replaced_versions_stay_reachable_for_a_while() {
        let (app, state) = app();
        let (seg, data) = seg_url(&state, "aligned-180-h264", 0);
        let old_master = call(&app, "GET", "/v/demo/master.m3u8", None).await.2;

        // Replace the video with a different encode under the same rendition names.
        let mut v = video_with(
            "demo",
            &["aligned-360-h264.mp4", "aligned-180-hevc.mp4"],
            2.0,
            Residency::Prebuilt,
        )
        .unwrap();
        v.renditions[1].name = "aligned-180-h264".into();
        let mut lib = Library::default();
        lib.videos.insert("demo".into(), Arc::new(v));
        state.swap(lib);
        let (new_seg, new_data) = seg_url(&state, "aligned-180-h264", 0);
        assert_ne!(new_seg, seg);

        // Old URLs from an earlier playlist still work; playlists are the new version.
        let (s, _, b) = call(&app, "GET", &seg, None).await;
        assert_eq!((s, b), (StatusCode::OK, data));
        let (s, _, b) = call(&app, "GET", &new_seg, None).await;
        assert_eq!((s, b), (StatusCode::OK, new_data));
        assert_ne!(call(&app, "GET", "/v/demo/master.m3u8", None).await.2, old_master);
        let g = state.gauges();
        assert!(
            g.resident_playlist + g.resident_init + g.resident_segment > state.library().resident_bytes()
        );

        // Removed entirely: still reachable by hash.
        state.swap(Library::default());
        assert_eq!(call(&app, "GET", &new_seg, None).await.0, StatusCode::OK);
        assert_eq!(
            call(&app, "GET", "/v/demo/master.m3u8", None).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn expired_versions_are_dropped() {
        let state = state_with(
            Residency::Prebuilt,
            Options {
                keep_replaced: Duration::ZERO,
                ..Options::default()
            },
        );
        let app = router(state.clone());
        let (seg, _) = seg_url(&state, "aligned-180-h264", 0);
        state.swap(Library::default());
        assert!(state.retired.lock().unwrap().is_empty());
        assert_eq!(call(&app, "GET", &seg, None).await.0, StatusCode::NOT_FOUND);
        let g = state.gauges();
        assert_eq!(g.resident_playlist + g.resident_init + g.resident_segment, 0);
    }

    #[tokio::test]
    async fn routes_share_one_cap_and_the_wait_counts_toward_the_timeout() {
        let routes = Router::new()
            .route(
                "/a",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    "a"
                }),
            )
            .route("/b", get(|| async { "b" }));
        let limited = |n| {
            with_limits(
                routes.clone(),
                Limits {
                    max_concurrent_requests: n,
                    request_timeout: Duration::from_millis(300),
                },
            )
        };
        let start_a = |app: &Router| {
            let app = app.clone();
            tokio::spawn(async move { call(&app, "GET", "/a", None).await.0 })
        };
        // One slot: /b waits for /a, which is on another route.
        let app = limited(1);
        let a = start_a(&app);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        assert_eq!(call(&app, "GET", "/b", None).await.0, StatusCode::OK);
        assert!(
            started.elapsed() >= Duration::from_millis(120),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(a.await.unwrap(), StatusCode::OK);

        // Waiting 150 ms and running 200 ms passes the 300 ms timeout: 503.
        let a = start_a(&app);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (s, h, _) = call(&app, "GET", "/a", None).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert_eq!(a.await.unwrap(), StatusCode::OK);

        // Two slots: /b does not wait.
        let app = limited(2);
        let a = start_a(&app);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        assert_eq!(call(&app, "GET", "/b", None).await.0, StatusCode::OK);
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(a.await.unwrap(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_busy_503_is_counted() {
        let (_, state) = app();
        let slow = Router::new().route(
            "/v/demo/master.m3u8",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "slow"
            }),
        );
        let limits = Limits {
            max_concurrent_requests: 1,
            request_timeout: Duration::from_millis(100),
        };
        let app = counted(with_limits(slow, limits), state.clone());
        let (s, _, _) = call(&app, "GET", "/v/demo/master.m3u8", None).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
        let (_, _, b) = call(&admin_router(state), "GET", "/metrics", None).await;
        let text = String::from_utf8(b.to_vec()).unwrap();
        assert!(
            text.contains("seseragi_requests_total{kind=\"master\",status=\"503\"} 1\n"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn healthz_states() {
        let state = state_with(
            Residency::Prebuilt,
            Options {
                memory: Resolved {
                    bytes: Some(1_000_000),
                    source: "config",
                },
                ..Options::default()
            },
        );
        let app = admin_router(state.clone());
        assert_eq!(call(&app, "GET", "/healthz", None).await.0, StatusCode::OK);

        // Over 95% of the limit: degraded only after OVER_LIMIT_CHECKS checks in a row.
        for _ in 0..OVER_LIMIT_CHECKS - 1 {
            state.check(Some(990_000), 1.0, false);
        }
        assert!(state.health().is_ok());
        state.check(Some(900_000), 1.0, false);
        state.check(Some(990_000), 1.0, false);
        assert!(state.health().is_ok());
        for _ in 0..OVER_LIMIT_CHECKS {
            state.check(Some(990_000), 1.0, false);
        }
        let (s, _, b) = call(&app, "GET", "/healthz", None).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            std::str::from_utf8(&b)
                .unwrap()
                .starts_with("degraded: memory above 95%")
        );

        // Pressure lowers the effective limit; fine again once memory drops.
        state.check(Some(100_000), 0.9, true);
        assert_eq!(state.memory_limit(), Some(900_000));
        assert!(state.gauges().under_pressure);
        assert!(state.health().is_ok());

        state.last_reload_ok.store(false, Relaxed);
        state.swap(Library::default());
        let why = state.health().unwrap_err();
        assert_eq!(why, ["no video loaded", "last reload failed"]);
        let (s, _, b) = call(&app, "GET", "/healthz", None).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(&b[..], b"degraded: no video loaded; last reload failed\n");
        assert!(!state.gauges().healthy);
    }
}

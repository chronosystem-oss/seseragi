//! HTTP routes. URL parts are only compared with names already in memory; nothing reaches the
//! filesystem from here.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;

use crate::library::{Asset, Library};

const PLAYLIST: &str = "application/vnd.apple.mpegurl";
const MP4: &str = "video/mp4";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
/// Playlists keep their URL when a video is replaced, so they are cached briefly.
const SHORT: &str = "public, max-age=60";

pub fn router(library: Arc<Library>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v/{id}/master.m3u8", get(master))
        .route("/v/{id}/{rendition}/{file}", get(rendition_file))
        .fallback(|| async { not_found() })
        .with_state(library)
}

async fn healthz() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], "ok\n")
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CACHE_CONTROL, "no-store")],
        "not found\n",
    )
        .into_response()
}

async fn master(State(lib): State<Arc<Library>>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    match lib.videos.get(&id) {
        Some(v) => respond(&headers, &v.master, PLAYLIST, SHORT),
        None => not_found(),
    }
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
    State(lib): State<Arc<Library>>,
    Path((id, rendition, file)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(r) = lib.videos.get(&id).and_then(|v| v.rendition(&rendition)) else {
        return not_found();
    };
    match parse_file(&file) {
        Some(FileRequest::Media) => respond(&headers, &r.media, PLAYLIST, SHORT),
        Some(FileRequest::Init { hash }) if hash == r.init.hash => respond(&headers, &r.init, MP4, IMMUTABLE),
        Some(FileRequest::Segment { n, hash }) => match r.segments.get(n) {
            Some(s) if s.hash == hash => respond(&headers, s, MP4, IMMUTABLE),
            _ => not_found(),
        },
        _ => not_found(),
    }
}

fn respond(req: &HeaderMap, asset: &Asset, content_type: &'static str, cache: &'static str) -> Response {
    let etag = format!("\"{}\"", asset.hash);
    let etag = HeaderValue::from_str(&etag).expect("hex is a valid header value");
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(header::ETAG, etag.clone());
    // Public media for players on other origins (hls.js uses fetch/XHR).
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );

    if if_none_match(req, &etag) {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    let body: Bytes = asset.data.clone();
    (StatusCode::OK, h, body).into_response()
}

fn if_none_match(req: &HeaderMap, etag: &HeaderValue) -> bool {
    req.get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .map(str::trim)
                .any(|t| t == "*" || t.trim_start_matches("W/").as_bytes() == etag.as_bytes())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::build_video;
    use crate::source::parse;
    use crate::test_util::fixture;
    use axum::body::Body;
    use axum::http::Request;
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

    fn app() -> (Router, Arc<Library>) {
        let files = ["aligned-360-h264.mp4", "aligned-180-h264.mp4"];
        let sources = files.iter().map(|f| parse(fixture(f)).unwrap()).collect();
        let v = build_video("demo", 2.0, &["hi", "lo"], sources).unwrap();
        let mut lib = Library::default();
        lib.videos.insert("demo".into(), Arc::new(v));
        let lib = Arc::new(lib);
        (router(lib.clone()), lib)
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        inm: Option<&str>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = inm {
            req = req.header(header::IF_NONE_MATCH, t);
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

    #[tokio::test]
    async fn serves_all_urls() {
        let (app, lib) = app();
        let r = lib.videos["demo"].rendition("lo").unwrap();

        let (s, h, b) = call(&app, "GET", "/v/demo/master.m3u8", None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h[header::CACHE_CONTROL], SHORT);
        assert_eq!(h[header::CONTENT_TYPE], PLAYLIST);
        assert!(std::str::from_utf8(&b).unwrap().contains("lo/media.m3u8"));

        let (s, _, b) = call(&app, "GET", "/v/demo/lo/media.m3u8", None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, r.media.data);

        let init = format!("/v/demo/lo/init.{}.mp4", r.init.hash);
        let (s, h, b) = call(&app, "GET", &init, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h[header::CACHE_CONTROL], IMMUTABLE);
        assert_eq!(b, r.init.data);

        let seg = format!("/v/demo/lo/3.{}.m4s", r.segments[3].hash);
        let (s, h, b) = call(&app, "GET", &seg, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h[header::ETAG], format!("\"{}\"", r.segments[3].hash));
        assert_eq!(b, r.segments[3].data);

        let (s, h, b) = call(&app, "HEAD", &seg, None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.is_empty());
        assert_eq!(h[header::ETAG], format!("\"{}\"", r.segments[3].hash));

        let etag = h[header::ETAG].to_str().unwrap().to_string();
        let (s, h, b) = call(&app, "GET", &seg, Some(&etag)).await;
        assert_eq!(s, StatusCode::NOT_MODIFIED);
        assert!(b.is_empty());
        assert_eq!(h[header::CACHE_CONTROL], IMMUTABLE);

        let (s, _, b) = call(&app, "GET", "/healthz", None).await;
        assert_eq!((s, &b[..]), (StatusCode::OK, &b"ok\n"[..]));
    }

    #[tokio::test]
    async fn unknown_names_are_404() {
        let (app, lib) = app();
        let r = lib.videos["demo"].rendition("lo").unwrap();
        let good = &r.segments[0].hash;
        for uri in [
            "/v/nope/master.m3u8".to_string(),
            "/v/demo/nope/media.m3u8".into(),
            "/v/demo/lo/init.0000.mp4".into(),
            "/v/demo/lo/0.0000.m4s".into(),
            format!("/v/demo/lo/99.{good}.m4s"),
            format!("/v/demo/lo/1.{good}.m4s"),
            "/v/demo/../../etc/passwd".into(),
            "/v/demo/lo/..%2f..%2fCargo.toml".into(),
            "/v/%2e%2e/lo/media.m3u8".into(),
            "/".into(),
        ] {
            let (s, _, _) = call(&app, "GET", &uri, None).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{uri}");
        }
    }
}

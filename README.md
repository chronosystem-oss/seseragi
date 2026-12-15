# seseragi

English | [日本語](README.ja.md)

Adaptive-bitrate HLS (CMAF / fragmented MP4) from MP4 files you have already encoded, held in
memory. Give seseragi one MP4 per quality level ("rendition") of a video; it cuts them at shared
keyframes into CMAF segments at startup and serves a master playlist, one media playlist per
rendition and the segments. Players (Safari natively, hls.js elsewhere) pick the rendition that
fits the screen and the connection, segment by segment.

seseragi never encodes or decodes video. It reads the MP4 boxes and sample tables and rewrites
the same compressed samples into fragments. It does not call or bundle ffmpeg or any codec
library: you prepare the renditions with whatever tool you like.

Status: early development (version 0.1). The configuration and URLs may still change before 1.0.
seseragi is not on crates.io; build it from source (Rust 1.100 or later):

```sh
git clone https://github.com/chronosystem-oss/seseragi
cd seseragi
cargo build --release              # the binary is target/release/seseragi
```

## Goals and non-goals

| Does | Does not |
|---|---|
| Serve HLS (version 7, fMP4) for on-demand video from pre-made renditions | Transcode, scale, or encode anything |
| H.264, HEVC and AV1 video; optional single AAC or Opus audio track | Live streaming |
| Validate renditions at startup and skip a video with a clear reason | DRM or encryption |
| Content-hashed, immutable segment URLs (cache forever, no purge) | Uploads or a management UI |
| | Terminate TLS (put a reverse proxy in front) |

## Preparing renditions

Every rendition of one video must

- have one video track and at most one audio track (all renditions with audio, or none),
- start with a keyframe and have keyframes at the same times as the other renditions,
- have the same length (within one frame).

In practice: use a fixed GOP length and turn scene-cut detection off. seseragi cuts segments only
at keyframes present in every rendition, close to `segment_seconds`. A segment longer than twice
`segment_seconds` means the keyframes are not aligned (or too sparse), and that video is skipped.

ffmpeg is one tool that can do this (seseragi does not depend on it). For a 24 fps source and
2-second GOPs (48 frames):

```sh
# H.264, 1080p / 720p / 480p
for h in 1080 720 480; do
  ffmpeg -i source.mp4 -vf "scale=-2:$h" -c:v libx264 -preset slow -crf 22 \
    -g 48 -keyint_min 48 -sc_threshold 0 -pix_fmt yuv420p \
    -c:a aac -b:a 128k -movflags +faststart "hero-$h-h264.mp4"
done

# AV1 (SVT-AV1), same GOP, scene detection off
ffmpeg -i source.mp4 -vf "scale=-2:1080" -c:v libsvtav1 -preset 6 -crf 32 \
  -g 48 -svtav1-params scd=0 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -movflags +faststart hero-1080-av1.mp4

# HEVC: tag as hvc1 for Safari
ffmpeg -i source.mp4 -vf "scale=-2:1080" -c:v libx265 -tag:v hvc1 -crf 26 \
  -x265-params keyint=48:min-keyint=48:scenecut=0 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -movflags +faststart hero-1080-hevc.mp4
```

Background videos usually have no audio: use `-an` instead of the `-c:a` options.

Check a configuration without serving:

```sh
seseragi --check config.toml
```

## Configuration

```toml
listen = "127.0.0.1:8080"
media_dir = "/srv/videos"          # base for relative paths (default: the config file's directory)

[[video]]
id = "hero"
renditions = ["hero-1080-av1.mp4", "hero-1080-h264.mp4", "hero-720-h264.mp4", "hero-480-h264.mp4"]
segment_seconds = 4
```

See `examples/config.example.toml`. The URL name of a rendition is its file stem.

```sh
seseragi config.toml               # RUST_LOG=debug for more detail
seseragi --memory-limit 800M config.toml
```

## URLs

| URL | Content | Cache-Control |
|---|---|---|
| `/v/{id}/master.m3u8` | Variant list, narrowed per device (below): BANDWIDTH (peak, measured from segments), AVERAGE-BANDWIDTH, RESOLUTION, FRAME-RATE, CODECS | `public, max-age=60` |
| `/v/{id}/{rendition}/media.m3u8` | VOD media playlist (EXT-X-MAP, ENDLIST) | `public, max-age=60` |
| `/v/{id}/{rendition}/init.{hash}.mp4` | CMAF init segment | `public, max-age=31536000, immutable` |
| `/v/{id}/{rendition}/{n}.{hash}.m4s` | CMAF media segment | `public, max-age=31536000, immutable` |

- `{hash}` is derived from the content, so replaced media gets new URLs
- `{id}` and `{rendition}` are only looked up among configured names; no URL part is ever used to
  build a filesystem path
- ETag (strong, from the content hash), `If-None-Match` (304) and HEAD are supported
- Init and media segments answer single byte ranges (`Range: bytes=…`, 206, `If-Range`; 416 when
  out of range) and send `Accept-Ranges: bytes`. A request with several ranges gets the whole body
- Responses carry `Access-Control-Allow-Origin: *` so players on other origins can fetch them

`listen` serves only these. `/healthz` and `/metrics` are on a separate admin listener (below),
so the media listener can face a proxy, or the internet, without exposing them.

## Fitting the device

The player adapts to the connection segment by segment. seseragi only removes renditions from the
master playlist that the device cannot use or asked not to get:

| Request | Master playlist lists |
|---|---|
| no hints | every rendition |
| `?max=720` | renditions at most 720 px tall |
| `Save-Data: on` | renditions at most 480 px tall |
| `Sec-CH-Viewport-Width` × `Sec-CH-DPR` (DPR 1 if absent) | renditions no wider than that many device pixels, plus the next width up |

- Rules apply in that order and combine. Each keeps at least the smallest size, so a list is never empty
- Rules select sizes, not files: every codec of a kept size stays (AV1 and H.264 alike)
- Example: 390 CSS px at DPR 3 = 1170 px: 480p and the 720p renditions are listed, 1080p is not
- Master playlists carry `Vary: Save-Data, Sec-CH-Viewport-Width, Sec-CH-DPR` and
  `Accept-CH: Sec-CH-Viewport-Width, Sec-CH-DPR`. With `client_hints = false` the Client Hints are
  not read at all, and master playlists carry `Vary: Save-Data` only. Media playlists and
  segments are the same for everyone and carry no `Vary`
- Browsers send Client Hints only after the page's own response asks for them (Chromium only;
  Safari and Firefox do not send them). Send `Accept-CH: Sec-CH-Viewport-Width, Sec-CH-DPR` with
  the HTML page; if the video is on another origin, also delegate them, e.g.
  `Permissions-Policy: ch-viewport-width=(self "https://video.example.com"), ch-dpr=(self "https://video.example.com")`
- The legacy `Viewport-Width` and `DPR` headers are not read: current browsers send them only when
  asked, and they would have to join `Vary` and every cache key

### Caching master playlists in front of seseragi

A caching proxy must key master playlists on what seseragi reads. Keyed on the raw Client Hints,
every viewport width (hundreds of values) and DPR becomes its own cache entry. The playlist only
changes where the device width, viewport width × DPR, crosses a width threshold: every distinct
rendition width but the largest. `seseragi --check` prints them per video:

```text
hero	client-hint width thresholds (device px): 854, 1280
```

With renditions 1920, 1280 and 854 wide there are three answers: below 854, 854 to 1279, and 1280
or more. A proxy can map the hints to one of those buckets, key on the bucket and send seseragi a
representative value (its lower bound, and no DPR), so the key has a handful of values and the
cached playlist is right for every request in the bucket. nginx cannot multiply, so this rounds
the DPR up to 1, 2, 3 or 4 and matches the viewport width per DPR (rounding up can list one size
more near a threshold, never one fewer):

```nginx
map $http_save_data $seseragi_save_data {
    default "";
    "~*^\s*on\s*$" on;
}
map $http_sec_ch_dpr $seseragi_dpr {
    default 1;                              # absent or unreadable: DPR 1, as seseragi assumes
    "~^(0(\.[0-9]*)?|1(\.0*)?)$" 1;
    "~^(1\.[0-9]*|2(\.0*)?)$" 2;
    "~^(2\.[0-9]*|3(\.0*)?)$" 3;
    "~^[0-9]+(\.[0-9]*)?$" 4;
}
# viewport width x DPR against the thresholds 854 and 1280; regexes are tried in order
map "$seseragi_dpr:$http_sec_ch_viewport_width" $seseragi_width {
    default "";                             # no viewport width: no hint
    "~^1:([0-9]{1,2}|[1-7][0-9]{2}|8[0-4][0-9]|85[0-3])$" 1;
    "~^1:([0-9]{1,3}|1[0-1][0-9]{2}|12[0-6][0-9]|127[0-9])$" 854;
    "~^1:[0-9]+$" 1280;
    "~^2:([0-9]{1,2}|[1-3][0-9]{2}|4[0-1][0-9]|42[0-6])$" 1;
    "~^2:([0-9]{1,2}|[1-5][0-9]{2}|6[0-2][0-9]|63[0-9])$" 854;
    "~^2:[0-9]+$" 1280;
    "~^3:([0-9]{1,2}|1[0-9]{2}|2[0-7][0-9]|28[0-4])$" 1;
    "~^3:([0-9]{1,2}|[1-3][0-9]{2}|4[0-1][0-9]|42[0-6])$" 854;
    "~^3:[0-9]+$" 1280;
    "~^4:([0-9]{1,2}|1[0-9]{2}|20[0-9]|21[0-3])$" 1;
    "~^4:([0-9]{1,2}|[1-2][0-9]{2}|30[0-9]|31[0-9])$" 854;
    "~^4:[0-9]+$" 1280;
}
upstream seseragi {
    server 127.0.0.1:8080;
    keepalive 8;
    keepalive_timeout 5s;                   # below seseragi's header_timeout_seconds
}
server {
    # ...
    location ~ ^/v/[^/]+/master\.m3u8$ {
        proxy_pass http://seseragi;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Save-Data $seseragi_save_data;
        proxy_set_header Sec-CH-Viewport-Width $seseragi_width;   # empty: not sent
        proxy_set_header Sec-CH-DPR "";
        proxy_cache video;
        proxy_cache_key "$scheme$host$request_uri|$seseragi_save_data|$seseragi_width";
        proxy_ignore_headers Vary;              # the key already holds what Vary names
    }
    location /v/ {
        proxy_pass http://seseragi;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_cache video;                      # segments: one entry each, cached for a year
    }
}
```

Different videos may have different thresholds; one map serves them all only if their rendition
widths match. With `client_hints = false`, key on Save-Data alone.

## Memory

The memory limit comes from, highest first: `--memory-limit`, `SESERAGI_MEMORY_LIMIT`, then
`memory_limit` in the config. Each takes a size (`800M`, `1G`, `1.5GiB`, plain bytes; K/M/G are
powers of 1000, KiB/MiB/GiB of 1024), `auto` (the default) or `off`.

| `auto` finds | Limit |
|---|---|
| a cgroup memory limit (v2 `memory.max` of the process's cgroup or an ancestor, else v1 `memory.limit_in_bytes`; `max` and huge values mean none) | 70% of it |
| no cgroup limit | 25% of physical memory (`/proc/meminfo` MemTotal; on macOS `sysctl -n hw.memsize`) |
| neither readable | 512 MiB |

The limit and its source are logged at startup and on every reload, and exported as
`seseragi_memory_limit_bytes` and `seseragi_memory_limit_info{source=…}`.

Media gets 80% of the limit; the rest is headroom for request buffers, sample tables and the
allocator.

- If the rendition files of all videos fit in that budget, every segment is built at load and
  stays in memory as shared `bytes::Bytes` (one copy; serving a request clones a reference).
  Only `moov` is read whole; sample bytes are read with positioned reads straight into segments
- Otherwise segments are built on request from the open file and kept in a cache bounded by the
  budget. Playlists, init segments and the first 8 s of every rendition always stay resident, so
  playback starts at once. The cache counts how often each segment is asked for (counts halve
  over time); the least asked-for go first, and among equally cold ones the highest bitrate, then
  the least recent. A newcomer colder than what it would replace is not admitted. Concurrent
  requests for a segment being built wait for one build, which finishes and fills the cache even
  if every request for it gives up. Builds run at most one per CPU at a time; the segments being
  built count against the budget (`seseragi_memory_bytes{part="building"}`). Not counted: bytes
  of a segment that left the cache while a response still sends them, and request buffers (the
  20% headroom covers these)
- On Linux with cgroup v2, `memory.pressure` (PSI `some avg10` ≥ 10%) or a new `high` event in
  `memory.events` lowers the effective limit by 10% (down to half), checked every 5 s; it recovers
  by 5% per calm minute. `seseragi_memory_effective_limit_bytes` and `seseragi_memory_pressure`
  show it. Without PSI (kernel `psi=0`) the `high` events alone are used. Elsewhere this does nothing
- Allocators: the default build uses Rust's default, the system allocator (glibc `malloc` on
  Linux), and needs no C toolchain. Two alternatives can be chosen at build time:

  | Build | Allocator | Notes |
  |---|---|---|
  | `cargo build --release` | system `malloc` (default) | On glibc, `MALLOC_ARENA_MAX=2` and `MALLOC_TRIM_THRESHOLD_=131072` return freed memory to the OS sooner |
  | `--features mimalloc` | mimalloc (MIT) | Builds bundled C code |
  | `--features jemalloc` | jemalloc via tikv-jemallocator | Builds bundled C code |

  The system allocator keeps freed memory longer. Measured on macOS with a 100 MB limit after
  cache churn and 20 s idle: RSS 153 MiB with the system allocator, 88 MiB with mimalloc, 79 MiB
  with jemalloc (cache and resident data: 76 MiB). With a cgroup limit the kernel reclaims under
  pressure either way; pick an alternative only if RSS matters more than a plain build

systemd and Docker set a cgroup limit that `auto` picks up:

```ini
# /etc/systemd/system/seseragi.service
[Service]
ExecStart=/usr/local/bin/seseragi /etc/seseragi/config.toml
# auto: seseragi limits itself to 70% of this
MemoryMax=1G
ExecReload=/bin/kill -HUP $MAINPID
```

No container image is published; with an image you built yourself:

```sh
docker run --memory 1g -v /srv/videos:/srv/videos:ro seseragi /srv/videos/config.toml
```

## Reload

`SIGHUP`, or with `watch = true` a change of the config file or any rendition file (polled every
`watch_interval_seconds`; a change counts once the files stayed the same for one more interval,
so a file being copied is not read half-written), rebuilds the library in the background:

- Videos are rebuilt one at a time and swapped in as each is ready. A video whose files have the
  same size and modification time is kept; if only the times changed, a content hash decides. A
  rendition whose file is unchanged keeps its segments (shared bytes), so replacing one rendition
  costs memory for that rendition only
- Requests in flight finish with the data they started with. The replaced version stays
  reachable by its old hashed URLs for `keep_replaced_seconds` (default 600), without its segment
  bytes (they are rebuilt from the old file on request), because a VOD player reads its media
  playlist once
- A video that fails to load keeps its previous version; a config that does not parse changes
  nothing. Either is logged, counted in `seseragi_reloads_total{result="failure"}` and makes
  `/healthz` report `degraded` until a reload succeeds
- Replace files by renaming a finished file into place (`mv`), not by writing over them: the old
  file stays readable through the open descriptor
- `memory_limit` is re-read on reload; `listen`, `admin_listen`, connection limits, timeouts,
  `watch`, `watch_interval_seconds`, `client_hints`, `metrics` and `keep_replaced_seconds` need a
  restart. A reload that finds one of them changed logs a warning naming it

## Health and metrics

Served on `admin_listen` (default `127.0.0.1:4141`), never on `listen`. `admin_listen = "off"`
turns both off; `metrics = false` turns off `/metrics` only. Both answer with `Cache-Control: no-store`.

```sh
curl http://127.0.0.1:4141/healthz
curl http://127.0.0.1:4141/metrics
```

`/healthz` answers 200 `ok`, or 503 `degraded: …` when no video is loaded, the last reload failed,
or the resident set has been above 95% of the effective limit for three checks in a row (15 s).

`/metrics` (Prometheus text format):

| Metric | Meaning |
|---|---|
| `seseragi_requests_total{kind,status}` | Requests by kind (master, media, init, segment, other) and status |
| `seseragi_response_bytes_total{kind}` | Body bytes sent |
| `seseragi_segment_cache_hits_total`, `_misses_total`, `_evictions_total`, `_rejected_total`, `_entries`, `_hit_ratio` | Segment cache |
| `seseragi_segment_build_errors_total` | Segments that could not be rebuilt (file changed in place). A failed segment is not tried again for 10 s; requests for it get 503 meanwhile |
| `seseragi_memory_bytes{part}` | Bytes held: playlist, init, segment (resident), cache, and building (segments being built on request) |
| `seseragi_memory_limit_bytes`, `seseragi_memory_effective_limit_bytes`, `seseragi_memory_limit_info{source}`, `seseragi_memory_pressure` | Limit, limit in force, its source, pressure |
| `seseragi_resident_set_bytes`, `seseragi_resident_set_peak_bytes` | Process RSS and its peak |
| `seseragi_library_builds_total`, `seseragi_library_build_seconds_total`, `seseragi_library_last_build_seconds` | Library builds |
| `seseragi_reloads_total{result}` | Reloads by result |
| `seseragi_videos`, `seseragi_healthy` | Videos served; 1 when `/healthz` is ok |

## Connections

| Setting | Default | Effect |
|---|---|---|
| `max_connections` | 1024 | Open connections; more wait in the kernel backlog |
| `idle_timeout_seconds` | 60 | A connection that neither reads nor writes this long is closed |
| `header_timeout_seconds` | 10 | A request header must arrive in full within this time, however slowly it trickles in; an unused keep-alive connection is closed after it too |
| `max_concurrent_requests` | 256 | Media requests handled at once, all URLs together; more wait |
| `request_timeout_seconds` | 30 | A request not answered in time, waiting for a slot included, gets 503 |
| `shutdown_timeout_seconds` | 30 | On SIGTERM or Ctrl-C, open requests get this long to finish; connections still open are then dropped and their number logged |

seseragi speaks HTTP/1.1 (plain); TLS and HTTP/2 to clients belong to the reverse proxy. A proxy
that keeps upstream connections open should close them before `header_timeout_seconds` (nginx:
`keepalive_timeout` in the `upstream` block).

## Audio

The audio edit list is applied: AAC priming (the first `media_time` samples) is trimmed, and an
initial empty edit delays the audio. Video time 0 is the origin; audio is placed relative to it.
When the edit falls inside an audio frame, that frame starts at 0, off by less than one frame
(at most 21 ms for AAC at 48 kHz).

## Development

```sh
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo deny check
scripts/make-fixtures.sh            # regenerates tests/fixtures (needs ffmpeg; development only)
cargo +nightly fuzz run load_mp4 -s address   # fuzz the MP4 loading path
cargo build --release                         # system malloc (default)
cargo build --release --features mimalloc    # or --features jemalloc
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.

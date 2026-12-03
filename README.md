# seseragi

Adaptive-bitrate HLS (CMAF / fragmented MP4) from MP4 files you have already encoded, held in
memory. Give seseragi one MP4 per quality level ("rendition") of a video; it cuts them at shared
keyframes into CMAF segments at startup and serves a master playlist, one media playlist per
rendition and the segments. Players (Safari natively, hls.js elsewhere) pick the rendition that
fits the screen and the connection, segment by segment.

seseragi never encodes or decodes video. It reads the MP4 boxes and sample tables and rewrites
the same compressed samples into fragments. It does not call or bundle ffmpeg or any codec
library: you prepare the renditions with whatever tool you like.

Status: early development (milestone 1). Not yet published.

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
```

## URLs

| URL | Content | Cache-Control |
|---|---|---|
| `/v/{id}/master.m3u8` | Variant list: BANDWIDTH (peak, measured from segments), AVERAGE-BANDWIDTH, RESOLUTION, FRAME-RATE, CODECS | `public, max-age=60` |
| `/v/{id}/{rendition}/media.m3u8` | VOD media playlist (EXT-X-MAP, ENDLIST) | `public, max-age=60` |
| `/v/{id}/{rendition}/init.{hash}.mp4` | CMAF init segment | `public, max-age=31536000, immutable` |
| `/v/{id}/{rendition}/{n}.{hash}.m4s` | CMAF media segment | `public, max-age=31536000, immutable` |
| `/healthz` | `ok` | `no-store` |

- `{hash}` is derived from the content, so replaced media gets new URLs
- `{id}` and `{rendition}` are only looked up among configured names; no URL part is ever used to
  build a filesystem path
- ETag (strong, from the content hash), `If-None-Match` (304) and HEAD are supported. Range
  requests are not (segments are small; planned)
- Responses carry `Access-Control-Allow-Origin: *` so players on other origins can fetch them

## Memory

All segments are built at startup and kept in memory as shared `bytes::Bytes`; serving a request
clones a reference, not the data. Memory use is about the total size of the rendition files.
While a video loads, its source files are in memory too.

## Development

```sh
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo deny check
scripts/make-fixtures.sh            # regenerates tests/fixtures (needs ffmpeg; development only)
cargo +nightly fuzz run load_mp4    # fuzz the MP4 loading path
```

See CONTRIBUTING.md and SECURITY.md.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.

# seseragi

[English](README.md) | 日本語

エンコード済みの MP4 ファイルをメモリに載せ アダプティブビットレートの HLS (CMAF / fragmented MP4)
として配信するサーバーです。1 本の動画につき画質ごとの MP4 (レンディション) を渡すと 起動時に
共通のキーフレームで CMAF セグメントに切り分け マスタープレイリスト レンディションごとの
メディアプレイリスト セグメントを配信します。プレイヤー (Safari は標準機能 それ以外は hls.js) が
画面と回線に合うレンディションをセグメント単位で選びます。

seseragi は動画のエンコードもデコードもしません。MP4 の box とサンプルテーブルを読み 圧縮済みの
サンプルをそのままフラグメントに詰め直すだけです。ffmpeg やコーデックのライブラリを呼び出すことも
同梱することもありません。レンディションは好きなツールで用意してください。

状態: 開発の初期段階 (バージョン 0.1) です。設定と URL は 1.0 までに変わる可能性があります。
crates.io には公開していないので ソースからビルドしてください (Rust 1.100 以降)。

```sh
git clone https://github.com/chronosystem-oss/seseragi
cd seseragi
cargo build --release              # the binary is target/release/seseragi
```

## 目的と対象外

| すること | しないこと |
|---|---|
| 用意済みのレンディションからオンデマンド動画を HLS (バージョン 7・fMP4) で配信する | トランスコード・拡大縮小・エンコード |
| 映像は H.264・HEVC・AV1 音声は AAC か Opus のトラックを 1 本まで (省略可) | ライブ配信 |
| 起動時にレンディションを検証し 問題のある動画は理由を示して除外する | DRM や暗号化 |
| 内容のハッシュを含む不変のセグメント URL (無期限にキャッシュでき パージが要らない) | アップロードや管理画面 |
| | TLS の終端 (前段にリバースプロキシを置く) |

## レンディションの用意

1 本の動画のレンディションは すべて次を満たす必要があります。

- 映像トラックが 1 本 音声トラックは 1 本まで (音声は全レンディションにあるか 全レンディションにないか)
- キーフレームで始まり ほかのレンディションと同じ時刻にキーフレームがある
- 長さが同じ (差は 1 フレーム以内)

実際には GOP の長さを固定し シーンカット検出を切ります。seseragi は全レンディションに共通する
キーフレームのうち `segment_seconds` に近い位置でだけセグメントを切ります。セグメントが
`segment_seconds` の 2 倍を超える場合は キーフレームがそろっていない (またはまばらすぎる) と
みなし その動画を除外します。

ffmpeg はこれができるツールの 1 つです (seseragi は ffmpeg に依存しません)。24 fps のソースを
2 秒の GOP (48 フレーム) にする例です。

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

背景動画にはたいてい音声がありません。その場合は `-c:a` のオプションの代わりに `-an` を使います。

配信せずに設定だけを検査できます。

```sh
seseragi --check config.toml
```

## 設定

```toml
listen = "127.0.0.1:8080"
media_dir = "/srv/videos"          # base for relative paths (default: the config file's directory)

[[video]]
id = "hero"
renditions = ["hero-1080-av1.mp4", "hero-1080-h264.mp4", "hero-720-h264.mp4", "hero-480-h264.mp4"]
segment_seconds = 4
```

全項目は `examples/config.example.toml` にあります。レンディションの URL 上の名前は
ファイル名から拡張子を除いたものです。

```sh
seseragi config.toml               # RUST_LOG=debug for more detail
seseragi --memory-limit 800M config.toml
```

## URL

| URL | 内容 | Cache-Control |
|---|---|---|
| `/v/{id}/master.m3u8` | バリアントの一覧。端末ごとに絞り込む (後述)。BANDWIDTH (セグメントから測ったピーク)・AVERAGE-BANDWIDTH・RESOLUTION・FRAME-RATE・CODECS | `public, max-age=60` |
| `/v/{id}/{rendition}/media.m3u8` | VOD のメディアプレイリスト (EXT-X-MAP・ENDLIST) | `public, max-age=60` |
| `/v/{id}/{rendition}/init.{hash}.mp4` | CMAF の初期化セグメント | `public, max-age=31536000, immutable` |
| `/v/{id}/{rendition}/{n}.{hash}.m4s` | CMAF のメディアセグメント | `public, max-age=31536000, immutable` |

- `{hash}` は内容から作るので メディアを差し替えると URL が変わります
- `{id}` と `{rendition}` は設定済みの名前と照合するだけです。URL の一部からファイルシステムの
  パスを組み立てることはありません
- ETag (内容のハッシュによる強い検証子)・`If-None-Match` (304)・HEAD に対応しています
- 初期化セグメントとメディアセグメントは単一のバイトレンジ (`Range: bytes=…`・206・`If-Range`・
  範囲外は 416) に応答し `Accept-Ranges: bytes` を返します。複数のレンジを指定したリクエストには
  全体を返します
- レスポンスには `Access-Control-Allow-Origin: *` が付くので 別オリジンのプレイヤーからも取得できます

`listen` が配信するのはこれらだけです。`/healthz` と `/metrics` は別の管理用リスナー (後述) に
あるので メディア用のリスナーはそれらをさらさずにプロキシやインターネットに向けられます。

## 端末に合わせる

回線への適応はプレイヤーがセグメント単位で行います。seseragi がするのは 端末が使えない
レンディションや 端末が望まないレンディションをマスタープレイリストから外すことだけです。

| リクエスト | マスタープレイリストに載るもの |
|---|---|
| ヒントなし | すべてのレンディション |
| `?max=720` | 高さが 720 px 以下のレンディション |
| `Save-Data: on` | 高さが 480 px 以下のレンディション |
| `Sec-CH-Viewport-Width` × `Sec-CH-DPR` (なければ DPR は 1) | 幅がそのデバイスピクセル数以下のレンディションと その 1 つ上の幅 |

- ルールはこの順に適用され 組み合わせて効きます。どのルールも最小のサイズは必ず残すので 一覧が空になることはありません
- ルールが選ぶのはサイズで ファイルではありません。残ったサイズのコーデックはすべて載ります (AV1 も H.264 も)
- 例: 390 CSS px・DPR 3 は 1170 px なので 480p と 720p のレンディションが載り 1080p は載りません
- マスタープレイリストには `Vary: Save-Data, Sec-CH-Viewport-Width, Sec-CH-DPR` と
  `Accept-CH: Sec-CH-Viewport-Width, Sec-CH-DPR` が付きます。`client_hints = false` にすると
  Client Hints を一切読まず マスタープレイリストの `Vary` は `Save-Data` だけになります。
  メディアプレイリストとセグメントは誰に対しても同じ内容で `Vary` は付きません
- ブラウザが Client Hints を送るのは ページ自体のレスポンスが要求した後だけです (Chromium のみ。
  Safari と Firefox は送りません)。HTML のページで `Accept-CH: Sec-CH-Viewport-Width, Sec-CH-DPR` を
  返してください。動画が別オリジンにあるときは委任も必要です。例:
  `Permissions-Policy: ch-viewport-width=(self "https://video.example.com"), ch-dpr=(self "https://video.example.com")`
- 旧式の `Viewport-Width` と `DPR` ヘッダーは読みません。現在のブラウザは要求されたときにしか
  送らず 読むなら `Vary` とすべてのキャッシュキーに加える必要があるためです

### seseragi の前段でマスタープレイリストをキャッシュする

キャッシュするプロキシは seseragi が読む値をマスタープレイリストのキーに含める必要があります。
ただし Client Hints の生の値をキーにすると ビューポートの幅 (数百通り) と DPR の組ごとに
キャッシュのエントリができてしまいます。プレイリストが変わるのは デバイスの幅
(ビューポートの幅 × DPR) が幅のしきい値をまたぐときだけです。しきい値は レンディションの幅の
うち最大のものを除いた各値で `seseragi --check` が動画ごとに表示します。

```text
hero	client-hint width thresholds (device px): 854, 1280
```

レンディションの幅が 1920・1280・854 なら応答は 3 通りです: 854 未満・854 から 1279・1280 以上。
プロキシでヒントをこのバケットのどれかに対応づけ バケットをキーにし seseragi には代表値
(バケットの下限。DPR は送らない) を渡せば キーの値は数個で済み キャッシュしたプレイリストは
バケット内のどのリクエストにも正しいものになります。nginx は掛け算ができないので 次の例では
DPR を 1・2・3・4 に切り上げ DPR ごとにビューポートの幅を照合します (切り上げによって
しきい値の近くで 1 サイズ多く載ることはあっても 少なくなることはありません)。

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

しきい値は動画ごとに違うことがあります。1 つの map を全動画で共用できるのは レンディションの幅が
そろっているときだけです。`client_hints = false` なら Save-Data だけをキーにします。

## メモリ

メモリの上限は 優先度の高い順に `--memory-limit`・`SESERAGI_MEMORY_LIMIT`・設定の `memory_limit` から
決まります。どれもサイズ (`800M`・`1G`・`1.5GiB`・バイト数。K/M/G は 1000 の累乗 KiB/MiB/GiB は
1024 の累乗)・`auto` (既定)・`off` のいずれかを取ります。

| `auto` が見つけたもの | 上限 |
|---|---|
| cgroup のメモリ上限 (v2 はプロセスの cgroup か祖先の `memory.max` なければ v1 の `memory.limit_in_bytes`。`max` と極端に大きい値は上限なしとみなす) | その 70% |
| cgroup の上限がない | 物理メモリの 25% (`/proc/meminfo` の MemTotal。macOS は `sysctl -n hw.memsize`) |
| どちらも読めない | 512 MiB |

上限とその出どころは 起動時とリロードのたびにログに出し `seseragi_memory_limit_bytes` と
`seseragi_memory_limit_info{source=…}` としても公開します。

メディアに使うのは上限の 80% です。残りは リクエストのバッファ・サンプルテーブル・アロケーターの
ための余裕です。

- 全動画のレンディションファイルがこの予算に収まるなら すべてのセグメントを読み込み時に作り
  共有の `bytes::Bytes` としてメモリに置き続けます (コピーは 1 つ。リクエストへの応答は参照を
  複製するだけ)。丸ごと読むのは `moov` だけで サンプルのバイト列は位置指定の読み込みで
  セグメントへ直接読みます
- 収まらないなら セグメントはリクエストを受けたときに開いたままのファイルから作り 予算を上限とする
  キャッシュに置きます。プレイリスト・初期化セグメント・各レンディションの先頭 8 秒は常にメモリに
  残すので 再生はすぐに始まります。キャッシュはセグメントごとに要求された回数を数え (回数は時間と
  ともに半減) 要求の少ないものから追い出します。同じくらい冷えたものの中では ビットレートの
  高いもの 次に最後に使われてから長いものが先です。追い出される側より冷えた新入りは
  キャッシュに入れません。作成中のセグメントへの同時リクエストは 1 回の作成を待ちます。
  その作成は 待っていたリクエストがすべて諦めても最後まで進み キャッシュに入ります。同時に走る
  作成は CPU 1 つにつき 1 つまでで 作成中のセグメントも予算に数えます
  (`seseragi_memory_bytes{part="building"}`)。数えないもの: キャッシュから出た後もレスポンスが
  送信中のセグメントのバイト列と リクエストのバッファ (20% の余裕でまかなう)
- cgroup v2 の Linux では `memory.pressure` (PSI の `some avg10` が 10% 以上) か `memory.events` の
  新しい `high` イベントがあると 実効の上限を 10% 下げます (半分まで)。確認は 5 秒ごとで
  落ち着いた状態が 1 分続くごとに 5% 戻します。`seseragi_memory_effective_limit_bytes` と
  `seseragi_memory_pressure` で確認できます。PSI がない (カーネルが `psi=0`) 場合は `high` イベント
  だけを使います。それ以外の環境では何もしません
- アロケーター: 既定のビルドは Rust の既定であるシステムのアロケーター (Linux なら glibc の
  `malloc`) を使い C のツールチェーンは要りません。ビルド時に次の 2 つへ切り替えられます。

  | ビルド | アロケーター | 備考 |
  |---|---|---|
  | `cargo build --release` | システムの `malloc` (既定) | glibc では `MALLOC_ARENA_MAX=2` と `MALLOC_TRIM_THRESHOLD_=131072` を指定すると 解放したメモリが早く OS に戻る |
  | `--features mimalloc` | mimalloc (MIT) | 同梱の C コードをビルドする |
  | `--features jemalloc` | jemalloc (tikv-jemallocator 経由) | 同梱の C コードをビルドする |

  システムのアロケーターは解放したメモリを長く抱えます。macOS で上限を 100 MB にし キャッシュを
  入れ替えた後 20 秒アイドルにして測った RSS は システムのアロケーターで 153 MiB・mimalloc で
  88 MiB・jemalloc で 79 MiB でした (キャッシュと常駐データは 76 MiB)。cgroup の上限があれば
  メモリが逼迫したときにカーネルが回収するのはどれでも同じです。素のビルドより RSS のほうが
  大事なときだけ別のアロケーターを選んでください

systemd と Docker は cgroup の上限を設定するので `auto` がそれを拾います。

```ini
# /etc/systemd/system/seseragi.service
[Service]
ExecStart=/usr/local/bin/seseragi /etc/seseragi/config.toml
# auto: seseragi limits itself to 70% of this
MemoryMax=1G
ExecReload=/bin/kill -HUP $MAINPID
```

コンテナイメージは公開していません。自分でビルドしたイメージを使う例です。

```sh
docker run --memory 1g -v /srv/videos:/srv/videos:ro seseragi /srv/videos/config.toml
```

## リロード

`SIGHUP` を受けたとき または `watch = true` で設定ファイルかレンディションファイルが変わったときに
ライブラリをバックグラウンドで作り直します。変更の検出は `watch_interval_seconds` ごとの
ポーリングで ファイルがもう 1 間隔のあいだ変わらなかった時点で変更とみなすので コピー中の
ファイルを書きかけのまま読むことはありません。

- 動画は 1 本ずつ作り直し できたものから差し替えます。ファイルのサイズと更新時刻が同じ動画は
  そのまま使い 時刻だけが変わっていれば内容のハッシュで判断します。ファイルが変わっていない
  レンディションはセグメント (共有のバイト列) を引き継ぐので レンディションを 1 つ差し替えても
  必要なメモリはその 1 つ分だけです
- 処理中のリクエストは 開始時点のデータで最後まで応答します。差し替え前の版は
  `keep_replaced_seconds` (既定 600) のあいだ 古いハッシュ付きの URL で取得できます。ただし
  セグメントのバイト列は持たず リクエストを受けたときに古いファイルから作り直します。
  VOD のプレイヤーはメディアプレイリストを 1 回しか読まないためです
- 読み込みに失敗した動画は前の版を使い続けます。パースできない設定は何も変えません。どちらも
  ログに出し `seseragi_reloads_total{result="failure"}` に数え 次のリロードが成功するまで
  `/healthz` が `degraded` を返します
- ファイルの差し替えは 上書きではなく 書き終えたファイルをリネーム (`mv`) で置き換えてください。
  古いファイルは開いたままのディスクリプターから読み続けられます
- `memory_limit` はリロードで読み直します。`listen`・`admin_listen`・接続数の上限・タイムアウト・
  `watch`・`watch_interval_seconds`・`client_hints`・`metrics`・`keep_replaced_seconds` の変更には
  再起動が必要です。リロードの時にこれらが変わっていれば その名前を警告としてログに出します

## ヘルスチェックとメトリクス

`admin_listen` (既定 `127.0.0.1:4141`) で提供し `listen` には出しません。`admin_listen = "off"` で
両方を止め `metrics = false` で `/metrics` だけを止めます。どちらも `Cache-Control: no-store` で
応答します。

```sh
curl http://127.0.0.1:4141/healthz
curl http://127.0.0.1:4141/metrics
```

`/healthz` は 200 `ok` を返します。動画が 1 本も読み込まれていないとき 直近のリロードが失敗した
とき RSS が実効の上限の 95% を 3 回の確認 (15 秒) 続けて超えたときは 503 `degraded: …` を返します。

`/metrics` (Prometheus のテキスト形式):

| メトリクス | 意味 |
|---|---|
| `seseragi_requests_total{kind,status}` | 種類 (master・media・init・segment・other) とステータスごとのリクエスト数 |
| `seseragi_response_bytes_total{kind}` | 送信したボディのバイト数 |
| `seseragi_segment_cache_hits_total`, `_misses_total`, `_evictions_total`, `_rejected_total`, `_entries`, `_hit_ratio` | セグメントのキャッシュ |
| `seseragi_segment_build_errors_total` | 作り直せなかったセグメント (ファイルがその場で書き換えられた)。失敗したセグメントは 10 秒間は作り直さず その間のリクエストには 503 を返す |
| `seseragi_memory_bytes{part}` | 保持しているバイト数: playlist・init・segment (常駐)・cache・building (リクエストを受けて作成中のセグメント) |
| `seseragi_memory_limit_bytes`, `seseragi_memory_effective_limit_bytes`, `seseragi_memory_limit_info{source}`, `seseragi_memory_pressure` | 上限・実効の上限・その出どころ・メモリの逼迫 |
| `seseragi_resident_set_bytes`, `seseragi_resident_set_peak_bytes` | プロセスの RSS とそのピーク |
| `seseragi_library_builds_total`, `seseragi_library_build_seconds_total`, `seseragi_library_last_build_seconds` | ライブラリの構築 |
| `seseragi_reloads_total{result}` | 結果ごとのリロード数 |
| `seseragi_videos`, `seseragi_healthy` | 配信中の動画数。`/healthz` が ok なら 1 |

## 接続

| 設定 | 既定 | 効果 |
|---|---|---|
| `max_connections` | 1024 | 同時に開く接続数。超えた分はカーネルのバックログで待つ |
| `idle_timeout_seconds` | 60 | この時間 読み書きのない接続を閉じる |
| `header_timeout_seconds` | 10 | リクエストヘッダーは どれだけ少しずつ届いても この時間内に全部届く必要がある。使われていない keep-alive の接続もこの時間で閉じる |
| `max_concurrent_requests` | 256 | 同時に処理するメディアのリクエスト数 (全 URL の合計)。超えた分は待つ |
| `request_timeout_seconds` | 30 | 空きを待つ時間も含め この時間内に応答できなかったリクエストは 503 になる |
| `shutdown_timeout_seconds` | 30 | SIGTERM か Ctrl-C を受けた後 処理中のリクエストが終わるのをこの時間まで待つ。まだ開いている接続は切り その数をログに出す |

seseragi が話すのは平文の HTTP/1.1 です。クライアントとの TLS と HTTP/2 はリバースプロキシの
役目です。上流への接続を開いたままにするプロキシは `header_timeout_seconds` より前に閉じるように
してください (nginx では `upstream` ブロックの `keepalive_timeout`)。

## 音声

音声の edit list を適用します。AAC のプライミング (先頭の `media_time` サンプル) を切り落とし
先頭の空の edit があれば音声をその分遅らせます。映像の時刻 0 を原点とし 音声はそれに対して
配置します。edit が音声フレームの途中に当たるときは そのフレームを 0 から始めるので 1 フレーム
未満のずれが出ます (48 kHz の AAC で最大 21 ms)。

## 開発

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

[CONTRIBUTING.md](CONTRIBUTING.md) と [SECURITY.md](SECURITY.md) も参照してください (どちらも英語)。

## ライセンス

次のいずれかのライセンスを選んで利用できます。

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) または
  <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) または <https://opensource.org/licenses/MIT>)

### コントリビューション

明示的に別の意思表示をしない限り Apache-2.0 ライセンスの定義に基づいてあなたが本ソフトウェアに
含める目的で意図的に提出したコントリビューションは 追加の条件なしに 上記のデュアルライセンスで
提供されるものとします。

この節は参考訳です。正文は [README.md](README.md) の英語の記述です。

# perf — Veil vs nginx パフォーマンス計測ハーネス

`veil:glibc` / `veil:musl`（full features ビルド）と `nginx:alpine` を **同一ネットワーク上のコンテナ間通信** で計測し、HTTP/1.1（`wrk`）と HTTP/2（`h2load`）のスループット・レイテンシ・CPU/メモリ使用量を TSV に集約するハーネスです。

すべて **docker コマンドのみ** で完結し、ホストへの追加インストールは不要です（証明書生成に `openssl` を使う場合を除く）。

計測結果は [docs/perf/](../../docs/perf/) を参照してください（Linux/Docker の生データは [`docs/perf/linux_suite_ab_raw.tsv`](../../docs/perf/linux_suite_ab_raw.tsv)、**FreeBSD ネイティブ計測の生データは [`docs/perf/freebsd_results_raw.tsv`](../../docs/perf/freebsd_results_raw.tsv)**）。バックログ上は [F-58](../../docs/backlog/features/F-58-perf-report-glibc-musl-nginx.md) の再現ハーネスです。

---

## 構成

| パス | 役割 |
|------|------|
| `run_perf.sh` | 計測オーケストレータ（nginx → veil glibc/musl × 全バリアント × 反復）。完了後に集計も実行 |
| `gen_configs.sh` | 計測用 `config.toml` バリアントを生成（**完全直交 2⁴=16** + full features 機能ショーケース `feat_*` + **全プロトコル×全機能マトリクス**（F-114: `h2_1_proxy_*` / `h3_file_*` / `h3_proxy*` / `grpc_h2_*` / `grpc_h3*`）+ **h2c（平文 HTTP/2 prior knowledge）**（`h2c_file` / `h2c_proxy`）） |
| `h2c_proxy_lab.sh` | h2c 単一構成のラボハーネス（`run_perf.sh` は 1 構成の計測が終わるとコンテナを落とすため、**負荷をかけたまま**の CPU 内訳・syscall 集計・メモリ推移が取れない）。`up`/`upnginx` で veil と比較対象 nginx を起動しっぱなしにし、`load`（rps）・`cpu`（クライアント/プロキシ/上流の 3 者同時サンプル）・`strace`（**1 リクエストあたりの syscall 回数**）・`mem`（持続負荷中の RSS 推移）を差し込む。ペイロードは `/`（54,576B）と `/3b.html`（3B）の 2 サイズを配信し、**バイト単価と固定費を切り分けられる**ようにしてある |
| `analyze_results.sh` | 反復生データ（`results_raw.tsv`）を **median±stdev** に集計し Markdown を出力。**Linux ハーネスの 11 列形式専用**で、FreeBSD ネイティブ計測（8/10 列）を渡すと列位置がずれるため**明示エラーで停止する**（黙って全行 0.0 を出さない）。`#` 始まりの節見出し・列凡例・ヘッダ行は集計対象外 |
| `configs/*.toml` | 生成済みバリアント（`gen_configs.sh` で再生成可能）。**`*_compression_cached` は F-169 で追加した「静的キャッシュ有効」版**で、`static_file_cache` + `open_file_cache` を有効にしないと F-169 の圧縮結果キャッシュは有効化条件を満たさず一切効かない（既存の `*_compression` はキャッシュ無効時のコストを測るため据え置き） |
| `nginx/nginx.conf` | 比較対象 nginx の設定（`access_log off` で公平化。平文 8080 で `listen 8080; http2 on;` により h2c も有効化し、veil の `listen_cleartext` と条件を揃える）。v0.8.0 で同じ仕事の相手を足した: `base`（443、TLS 静的、HTTP/3 も）・`base_proxy`（8443、TLS で受けて perf-backend へ中継、HTTP/3 も）・`base_compression`（8444、毎回 gzip）・`base_proxy_compression`（8445、中継 + gzip）。HTTP/3 の送信の GSO は veil の既定（F-305）に揃えて `quic_gso on` |
| `proxy_ab.py` | 2 つの `veil` を Docker なしで交互に比べる退行確認（[下の節](#プロキシ本体の交互-abproxy_abpyf-300)） |
| `istat.py` | 別プロセスのユーザー空間の命令数・サイクル数を `perf_event_open` で数える（標準ライブラリだけ。`proxy_ab.py`・`api_ab.py` が使う。`python3 tools/perf/istat.py <pid> <秒>` で単体でも使える。F-357） |
| `api_ab.py`・`veil-load/`・`api-app/`・`syscall_count/` | API 経路の交互 A/B（[下の節](#api-経路の交互-abapi_abpyf-295)。Docker を使わない） |
| `results/` | 計測結果（`results_raw.tsv` / `results_summary.md` / `logs/` は `.gitignore` 対象）。公開する生データは [docs/perf/linux_suite_ab_raw.tsv](../../docs/perf/linux_suite_ab_raw.tsv) へコピーしてコミットする（サマリは [docs/perf/README.md](../../docs/perf/README.md)） |

計測に必要な静的アセットは **`docker/assets/`** を参照します（このディレクトリには複製しません）。

- TLS 証明書: `docker/assets/ssl/{cert.pem,key.pem}`
- 配信コンテンツ: `docker/assets/www/index.html`
- seccomp 許可リスト: `docker/assets/security/seccomp.json`（io_uring 許可のため必須）。HTTP/3 の mmsg バッチングのため `recvmmsg` / `sendmmsg` も許可に入れてある

---

## 前提条件

| 項目 | 内容 |
|------|------|
| Docker | daemon が起動していること |
| Veil イメージ | `veil:glibc` / `veil:musl`（[docker/README.md](../../docker/README.md) の手順で `--build-arg CARGO_FEATURES='full'` ビルド） |
| nginx イメージ | `nginx:alpine`（初回 `docker run` で自動 pull） |
| wrk イメージ | `williamyeh/wrk:latest`（HTTP/1.1 負荷、自動 pull） |
| h2load イメージ | `local/h2load:latest`（HTTP/2 負荷。`nghttp2` の `h2load` を含むイメージを事前に `local/h2load:latest` としてビルド） |
| h2load-h3 イメージ | `local/h2load-h3:latest`（**HTTP/3 負荷**。QUIC 対応 h2load。`docker build -t local/h2load-h3:latest tools/perf/h2load-http3` でビルド。未ビルドなら http3 計測は自動スキップ） |
| k6 イメージ | `grafana/k6:latest`（**gRPC / WebSocket 負荷**、自動 pull） |
| grpcbin イメージ | `moul/grpcbin:latest`（gRPC 上流エコー、自動 pull） |
| echo-server イメージ | `jmalloc/echo-server:latest`（WebSocket エコー上流、自動 pull） |
| TLS 証明書 | `docker/assets/ssl/` に自己署名証明書（[docker/README.md](../../docker/README.md) の openssl 手順で生成） |

> `local/h2load:latest` は環境に h2load を含むイメージがない場合、`nghttp2` を含む任意の Dockerfile から `docker build -t local/h2load:latest .` で用意してください（`--entrypoint h2load` で起動します）。
>
> **HTTP/3 計測**には QUIC 対応 h2load が必要です。既定の `local/h2load` は ngtcp2 非搭載で
> HTTP/3 を計測できないため、`docker build -t local/h2load-h3:latest tools/perf/h2load-http3` で
> ngtcp2/nghttp3/quictls 組み込みの h2load をビルドしてください。未ビルドの場合、http3 構成は
> スキップされます（gRPC/WebSocket/その他は影響しません）。
>
> **Docker が無い環境（FreeBSD 等）で HTTP/3 を計測する場合**は、上記 QUIC 対応 h2load の
> 代わりに `quinn` + `h3`（テスト・計測ツール向けの HTTP/3 ライブラリ。本番データプレーンの
> `quiche` とは別方針、[docs/dev/protocols-and-proxy.md](../../docs/dev/protocols-and-proxy.md) の「TLS・暗号」参照）で実装した自前クライアント
> `tools/perf/h3load`（`h2load` 互換の CLI・出力書式、`cargo build --release --manifest-path
> tools/perf/h3load/Cargo.toml` でビルド）を使えます。`tools/perf/bsd/run_perf_bsd.sh`（F-176 で FreeBSD / NetBSD / OpenBSD 共通化。旧パス `tools/perf/freebsd/` は互換用の転送スクリプト）は
> これを優先して使い（無ければ `h2load --h3` にフォールバック）、詳細は同スクリプトのヘッダ
> コメントを参照してください。
>
> h3load はクライアント UDP ソケットの送受信バッファを通る最大値（2MB から 1/8 ずつ下げる）まで
> 広げる（B-95）。BSD の既定（FreeBSD 42KB）のままだとサーバの応答バーストをクライアント側で
> 取りこぼし、それがサーバの損失回復（PTO の指数バックオフ）として計測に乗って
> **1 接続が 30 秒止まる**（10 秒の計測が 35〜39 秒かかり、errored が 32 の倍数で出る）。
> 切り分け用に `H3LOAD_SLOW_MS=<ms>` を設定すると、それを超えたリクエストの経過時間・
> エラー・quinn の接続統計（RTT・損失・送受信データグラム数）を標準エラーへ出す。

---

## 実行方法

```sh
# 1) 計測用 config バリアントを生成（configs/*.toml を再生成）
bash tools/perf/gen_configs.sh

# 2) 計測を実行（nginx → veil:glibc → veil:musl × 各バリアント）
bash tools/perf/run_perf.sh
```

### `full-container`（epoll reactor）ビルドの計測

`BUILDS` は `veil:<name>` というイメージ名と `veil_<name>` というラベルにそのまま使われる。
したがって **`full-container` feature セット（`full` + `epoll` = readiness reactor）のイメージを
`veil:container` としてビルドしておけば、`BUILDS` に足すだけで同じマトリクスを計測できる**。

```sh
# full-container ビルドのイメージを作る（io_uring 既定ビルドと同一コミットから）
docker build -f docker/Dockerfile.glibc -t veil:container \
    --build-arg CARGO_FEATURES='full-container' .

# io_uring 既定ビルドと reactor ビルドを同一スイートで比較する
BUILDS='glibc container' ITERATIONS=3 bash tools/perf/run_perf.sh
```

**必ず同一コミットから両方をビルドすること**（片方だけ古いイメージを使うと、比較しているのが
ランタイムバックエンドの差なのかコード差なのか分からなくなる）。reactor で動いていることは
起動ログの `enable_io_uring_restrictions is set but this build uses the reactor (epoll) runtime
backend` 警告で確認できる（2026-10 の最新フルスイートは glibc / musl の 2 ビルドで、
`full-container` は含めていない）。

リポジトリのどこから実行しても、スクリプトが自身の位置からリポジトリルートと `docker/assets/` を解決します。

### 手元の `docker run` で挙動を再現するときの注意（2026-08-27）

`run_perf.sh` の `start_veil` は計測用設定を **`/etc/veil/conf.d/config.toml`** へマウントする。
手動で再現するときも**必ず同じマウント先を使うこと**。`/etc/veil/config.toml` へマウントすると
イメージ同梱の既定設定（静的 File ルート）が生き残り、**意図した構成とは別の経路を測ってしまう**。

さらに **snap 版 docker はリポジトリ外のパス（`/tmp/claude-*` 等）を bind mount できず、
エラーを返さずに空ディレクトリを作る**。設定ファイルは**リポジトリ配下**に置くこと
（`run_perf.sh` が `$LOGDIR` に runtime 設定を書くのはこのため）。

この 2 つが重なると「設定を変えたのに何も変わらない」という形で現れる。
**差し替え検証では、まず起動ログで意図した経路（`Proxy` か `SendFile` か）を確認する。**


各構成は**ウォームアップ後に `ITERATIONS`（既定 3）回**計測します。生データは `results/results_raw.tsv`
（1 反復 1 行）に、median±stdev 集計は `results/results_summary.md` に保存され、後者が標準出力にも表示されます。
個別の負荷ツールログと CPU/メモリサンプルは `results/logs/` に残ります。

集計だけをやり直す場合:

```sh
bash tools/perf/analyze_results.sh tools/perf/results/results_raw.tsv
```

### 負荷パラメータ（環境変数で上書き可）

| 変数 | 既定 | 意味 |
|------|------|------|
| `ITERATIONS` | `3` | 各 (config, proto) の反復回数（median±stdev 集計用） |
| `WRK_ARGS` | `-t4 -c100 -d10s --timeout 5s --latency` | HTTP/1.1（wrk）: 4 スレッド・100 接続・10 秒 |
| `H2_ARGS` | `-t4 -n 30000 -c100 -m10` | HTTP/2（h2load）: 4 スレッド・30000 リクエスト・100 接続・多重化 10 |
| `H3_ARGS` | `--alpn-list=h3 -t4 -n 30000 -c100 -m10` | HTTP/3（h2load QUIC）: ALPN=h3・4 スレッド・30000 リクエスト・100 接続・多重化 10。v0.8.0 までは 1 スレッドで、h2load 自体が律速だった（veil・nginx とも 4 コア中 1.5〜1.7 コアしか使っていなかった） |
| `H2C_PORT` | `8080` | h2c（平文 HTTP/2 prior knowledge）: veil の `listen_cleartext` / nginx の `listen 8080 http2` のポート |
| `H2C_ARGS` | `-t4 -n 120000 -c100 -m10`（v0.8.0。3 万要求だと 1 秒で終わり ±10% ぶれる） | h2c（h2load 平文 prior knowledge）: 既定は HTTP/2 と同条件 |
| `K6_VUS` | `50` | gRPC / WebSocket（k6）並列仮想ユーザ数 |
| `K6_DURATION` | `10s` | gRPC / WebSocket（k6）計測時間 |
| `CONFIG_GLOB` | `*` | 計測対象 config を絞り込む glob（例: `h3_*` / `grpc_*` / `h2_1_proxy_*`）。既定は全構成 |
| `CONFIGS` | （空） | 計測対象 config 名を空白区切りで列挙（指定時は `CONFIG_GLOB` より優先）。例: `CONFIGS='h2_1_ktls_0_lb_kernel_ofc_1 h2_1_feat_proxy h2c_proxy'` |
| `SKIP_NGINX` | `0` | `1` で nginx ベースラインを省く（veil 同士の A/B を `BUILDS='old new'` / `'new old'` と順を入れ替えて繰り返すとき用） |
| `BUILDS` | `glibc musl` | 計測対象の veil ビルド。改修の A/B 中は片方のイメージしか作り直さないため、`BUILDS=glibc` で古い `veil:musl` を混ぜないようにする |

> 全構成（65+）× glibc/musl × 反復 のフルスイートは時間がかかります。素早く確認したい場合は
> `ITERATIONS=1` や `CONFIG_GLOB='h3_*'`（対象構成のみ）で実行してください。

---

## 計測バリアント（`gen_configs.sh`）

いずれも同一の静的ファイル（`/var/www/index.html`）を `File` アクションで配信し、4 因子
**`http2 × ktls × reuseport_balancing(cbpf/kernel) × open_file_cache`** を **完全直交（2⁴=16 構成）**
で組み合わせます。アクセスログは `logging.level = "warn"` で抑止し、nginx の `access_log off` と条件を揃えます。

バリアント名は `h2_<0|1>_ktls_<0|1>_lb_<cbpf|kernel>_ofc_<0|1>`。`run_perf.sh` は名前の `h2_1` から
HTTP/2 負荷（h2load）の要否を判定します（`h2_0_*` は wrk のみ）。

### full features 機能ショーケース（`h2_1_feat_*` / `h2_0_feat_l4`）

直交表に加え、full features に含まれる各機能のオーバーヘッドを計測する `feat_*` 構成を生成します。
いずれも共通ベース（**HTTP/2 有効・kTLS 無効・kernel LB**。kTLS はコンテナ環境と相性が悪いため
feat 系では既定オフ）へ **1 機能だけを重ね**、ベースライン比の相対オーバーヘッドを見ます（F-89）。

| 構成 | 機能 | 計測対象 |
|------|------|----------|
| `h2_1_feat_compression` | compression | zstd/br/gzip 圧縮（Accept-Encoding 付与） |
| `h2_1_feat_cache` | cache | インメモリキャッシュ |
| `h2_1_feat_proxy` | 逆プロキシ | perf-backend(nginx) へ中継 |
| `h2_1_feat_buffering` | buffering | 逆プロキシ + full バッファリング |
| `h2_1_feat_wasm` | wasm | パススルー Proxy-Wasm フィルタ 1 枚の wasmtime オーバーヘッド |
| `h2_1_feat_metrics` | metrics | Prometheus カウンタ/ヒストグラム更新コスト |
| `h2_1_feat_access_log` | access-log | JSON 構造化ログのフォーマット + 非同期出力 |
| `h2_1_feat_rate_limit` | rate-limit | スライディングウィンドウ判定コスト |
| `h2_1_feat_admin` | admin | Admin API 有効化時のルーティング判定 |
| `h2_1_feat_otel` | opentelemetry(+metrics) | OTLP エクスポートスレッドのデータプレーン干渉 |
| `h2_0_feat_l4` | l4-proxy | L4 TCP 素通し（**平文 9080** を wrk で計測。`run_perf.sh` が URL を切替。readiness 確認も 443 に加えて 9080 の 200 応答を待つ） |
| `h2_1_feat_http3` | http3 | HTTP/3 (QUIC) 静的配信。**h2load QUIC**（`--alpn-list=h3`）で UDP/QUIC 計測 |
| `h2_1_feat_grpc` | grpc-full | gRPC unary（**k6**）→ veil(TLS h2) → grpcbin(h2c) 中継のフレーミング/中継コスト |
| `h2_1_feat_websocket` | websocket | WebSocket エコー（**k6**）の Upgrade + フレーム転送コスト |

wasm 構成は `docker/assets/wasm/passthrough_filter.wasm`（`examples/wasm-filters/passthrough-filter/`）を
`run_perf.sh` が `/etc/veil/wasm:ro` にマウントして使用します。

http3 / grpc / websocket は専用クライアントで計測します（`run_perf.sh` が構成名から自動判定）:

- **http3**: QUIC 対応 h2load（`local/h2load-h3`）で `--alpn-list=h3` の QUIC 負荷。
  `http2_enabled=true` も併設するため同一構成で HTTP/1.1・HTTP/2・HTTP/3 を比較できます。
- **grpc**: `grafana/k6` の gRPC クライアント（[k6/grpc.js](k6/grpc.js) + [k6/hello.proto](k6/hello.proto)）が
  `hello.HelloService/SayHello` を veil 経由で呼び、上流 `moul/grpcbin`（h2c）へ中継。
  gRPC は Content-Type 検出でフルパス保持 + h2c 中継（B-40）。k6 は完了ストリームごとに
  RST_STREAM を送るため、構成で `[http2] max_rst_stream_per_second` を大きく設定し
  Rapid Reset 対策（CVE-2023-44487）の誤検知を避けています。
- **websocket**: `grafana/k6` の WebSocket クライアント（[k6/websocket.js](k6/websocket.js)）が
  `/.ws` でフレームを往復し、上流 `jmalloc/echo-server` がエコー。

計測結果とボトルネック分析は [docs/perf/README.md](../../docs/perf/README.md)
を参照（要約: **TLS 終端が支配的コスト**で L4 平文は最大 2.2 倍、L7 機能ロジックのオーバーヘッドは
ノイズ範囲内・全構成 Non-2xx=0、逆プロキシのみバックエンドホップで −15%）。

### 全プロトコル×全機能 網羅マトリクス（F-114）

`docs/artifacts/perf_coverage_report.md` の網羅性評価を受け、上記 File+機能 に加えて
**Proxy / HTTP/3 / gRPC(H2/H3)** へ各機能を重ねた組み合わせを生成します（`gen_configs.sh` の
ヘルパー関数でループ生成）。命名からプロトコル・アクション・機能が一意に定まります。

| 命名パターン | プロトコル | アクション | 機能 |
|--------------|-----------|-----------|------|
| `h2_1_proxy_<feat>` | HTTP/1.1 & HTTP/2 | Proxy(perf-backend) | cache / compression / wasm / metrics / access_log / rate_limit / otel |
| `h3_file_<feat>` | HTTP/3(+H1/H2) | File | cache / compression / wasm / metrics / access_log / rate_limit / admin / otel |
| `h3_proxy[_<feat>]` | HTTP/3(+H1/H2) | Proxy(perf-backend) | （ベース）+ buffering / cache / compression / wasm / metrics / access_log / rate_limit / otel |
| `grpc_h2_<feat>` | gRPC over H2 | Proxy(perf-grpc, h2c) | wasm / metrics / access_log / rate_limit / otel |
| `grpc_h3[_<feat>]` | gRPC over H3 | Proxy(perf-grpc, h2c) | （ベース）+ wasm / metrics / access_log / rate_limit / otel |

- `h3_*` 構成は `http2_enabled=true` も併設するため、**同一構成で HTTP/1.1・HTTP/2・HTTP/3** を計測します。
- **gRPC over HTTP/3（`grpc_h3*`）** は k6 が gRPC over QUIC/H3 をネイティブ非対応のため、
  `run_perf.sh` が **フェイルセーフでスキップ**し `NA` を出力します（計測全体は停止しません）。
- **L4 + metrics/access_log/rate_limit**（レポートのグループD）は `L4ListenerConfig` に
  per-listener の該当設定が無く（L7 の `[route.*]` / グローバル `[prometheus]` の責務）、
  設定として表現できないため **N/A**（L4 ベース `h2_0_feat_l4` 1 種のみ維持）。

### h2c（平文 HTTP/2 prior knowledge、`h2c_file` / `h2c_proxy`）

veil の平文リスナー `listen_cleartext` は既定（`enable_secure_redirect = true`）では HTTPS への 301
リダイレクトだけを返すため計測に使えません。そのため h2c は専用の 2 構成を用意し、
`gen_srv_head` の第 2 引数（h2c ポート）で `listen_cleartext = "0.0.0.0:8080"` /
`enable_secure_redirect = false` に切り替えます（`:80` のリダイレクトリスナーはこの 2 構成では無くなります）。

| 構成 | プロトコル | アクション | 計測対象 |
|------|-----------|-----------|----------|
| `h2c_file` | h2c | File | 平文 HTTP/2 prior knowledge での静的配信 |
| `h2c_proxy` | h2c | Proxy(perf-backend) | 平文 HTTP/2 prior knowledge での逆プロキシ中継 |

比較対象の nginx も `nginx/nginx.conf` の平文 8080 サーバブロックで `http2 on;` により h2c を
有効化しており、`/proxy/` へのアクセスで `h2c_proxy` 相当の逆プロキシ経路も計測します
（`run_perf.sh` が nginx ベースラインでも `h2c_file` / `h2c_proxy` と同じ config 名で結果を出力し、
比較できるようにしています）。クライアントは通常の HTTP/2 と同じ `h2load` を `http://` スキームで
使い、prior knowledge（ALPN ネゴシエーションなし）で接続します。

> 網羅マトリクスを加えた全構成（65+）× glibc/musl × 反復 のフルスイートは非常に時間がかかります。
> `CONFIG_GLOB` 環境変数で対象を絞り込めます（例: `CONFIG_GLOB='h3_*' bash tools/perf/run_perf.sh`
> で HTTP/3 構成のみ、`CONFIG_GLOB='grpc_*'` で gRPC 構成のみ）。既定は全構成。

主な着目点（[docs/perf/README.md](../../docs/perf/README.md) 参照。**最新のフルスイートは
2026-10-27（v0.10.0、`suite_ab.sh` で v0.9.2 と交互、69 構成 × 3 反復 = 834 計測、Non-2xx = 0、NA なし）**）:

- 対 nginx（同じ仕事の相手）の中央値は HTTP/1.1 **1.32×**・HTTP/2 **1.64×**・HTTP/3 **1.32×**・h2c **2.54×**、
  全 120 構成で nginx 以上（最小は kTLS を有効にした HTTP/1.1 の 1.03×、5 反復の測り直し）。最良の静的配信
  `h2_1_ktls_0_lb_kernel_ofc_1` は HTTP/1.1 1.44×・HTTP/2 1.64×、h2c は静的 3.28×・中継 1.80×、L4 平文素通しは 1.98×、
  圧縮結果キャッシュ有効の `h2_1_feat_compression_cached` は 4.15×。
- v0.9.2 との交互 A/B は全体 0.996。0.95 未満の 7 組は 5 反復で測り直して 0.976 以上（13 組の中央値 1.001）。
- FreeBSD 14.3 aarch64 のネイティブ計測（`tools/perf/bsd/`）は CPU/要求の効率が 16 項目中 15 項目で nginx 以上
  （残りは `h3_file` 54KB の 0.92、スループットは同等）。
- **対 nginx は同じ仕事の相手と比べる**（v0.8.0。`tools/perf/vs_nginx.py` の対応）: `*_proxy*` は
  `base_proxy`、キャッシュ無しの `*_compression` は `base_compression`、`*_proxy_compression` は
  `base_proxy_compression`、`h2c_*` は同名、HTTP/3 の静的は `base`（http3）・中継は `base_proxy`（http3）、
  それ以外は `base`（TLS 静的）。v0.8.0 より前は nginx の中継・圧縮の相手が無く、`feat_proxy` 等を
  nginx の静的配信と比べていた。
- 機能別オーバーヘッド（HTTP/2・基準 `h2_1_ktls_0_lb_kernel_ofc_0` = 8,452、2026-10-22）は
  観測系（metrics / otel / admin / rate-limit / wasm / cache）が **99〜102%**、access-log が **95%**、
  proxy / buffering が **78〜79%**（バックエンドホップそのもの）、
  キャッシュ無効の compression が **46%**（54,576B を毎リクエスト圧縮する CPU バウンド処理）、
  圧縮結果キャッシュ有効（`compression_cached`）は **294%**（圧縮後 16KB を返すため）。
- glibc と musl の差は代表構成のいずれでも **数 % 以内でノイズ範囲**。
- コンテナ（veth）では **kTLS 有効が不利**（`ktls_1` は rustls 比で低下）。
- `cbpf` と `kernel` の振り分けは同等（`h2_1_ktls_0_lb_{cbpf,kernel}_ofc_1` の HTTP/1.1 で 9,721 / 9,667）。B-76 以前は cBPF が全接続をワーカー 0 に寄せていた。
- 過去計測（2026-07-06）で異常だった「`feat_proxy` HTTP/1.1 の wrk 完了 0」「`kernel` +
  HTTP/2 + `ktls_1` の激減」「HTTP/2 逆プロキシの 5xx 混入」は、それぞれ
  B-25（splice `SPLICE_F_MORE`）/ B-27（`write_all` short write）/ B-28（バックエンド接続
  プーリング欠如）として **v0.5.0 で修正済み**（[docs/backlog/backlog.md](../../docs/backlog/backlog.md) 参照）。

---

## 出力フォーマット

`results_raw.tsv` の行順は **(1) nginx ベースライン → (2) veil_glibc の各構成 →
(3) veil_musl の各構成** の順であることが保証される（`run_perf.sh` の実行順そのもの）。

### 生データ `results/results_raw.tsv`（1 反復 1 行）

```
target  config  proto  iteration  req_per_sec  transfer  lat_avg  lat_p99  non2xx  cpu_pct  mem_mb
```

- `target`: `nginx` / `veil_glibc` / `veil_musl`
- `config`: バリアント名（nginx は `base` 固定）
- `proto`: `http1.1`（wrk）/ `http2`（h2load）/ `http3`（h2load QUIC）/ `h2c`（h2load 平文 prior knowledge）/ `grpc`（k6）/ `websocket`（k6）
- `iteration`: 反復番号（1..`ITERATIONS`）
- `cpu_pct` / `mem_mb`: 各反復の負荷中に `docker stats` を 3 回サンプルした平均

### 集計 `results/results_summary.md`（`analyze_results.sh`）

`(target, config, proto)` 単位で **Req/s の median±stdev**、レイテンシ/CPU/メモリの median、
エラー合計を Markdown 表にまとめます。

---

## バイナリ交互 A/B（改修前 vs 改修後）の手順と落とし穴

`profile_ab.sh` は **cargo プロファイル**（lto/codegen-units）の A/B 用である。
**ソース改修の効果**（例: F-158）を測るときは「改修前後の 2 バイナリを交互に走らせる」
別の手順が要る。[docs/dev/workflow-and-testing.md](../../docs/dev/workflow-and-testing.md) の「計測の原則（交互 A/B）」（性能改善は必ず交互 A/B で確認する）はこちらを指す。

### 手順

1. **2 バイナリを別ディレクトリに置く。basename は `veil` のままにする**（F-156）。
   `/root/ab/base/veil` と `/root/ab/new/veil` のように**ディレクトリで分ける**。
   `veil.base` のような別名にすると `pkill -x veil` が 1 つも kill せず、
   `SO_REUSEPORT`(_LB) で旧プロセスが同じポートを掴んだまま残り、
   **新旧混合を計測する**（F-156 で実際に踏んだ）。
2. **計測前に 2 バイナリの md5 が異なることを必ず確認する**（下記の落とし穴 1・2）。
3. **ラウンドごとに実行順を入れ替える**（奇数ラウンドは base→new、偶数は new→base）。
   計測系には時間ドリフトがあるため、順序を固定すると後半の変種が不利になる。
4. **判定は「何ラウンド勝ったか」と「分布が重なるか」で行う**。
   F-156 の教訓どおり、**4 ラウンド方向が揃っただけでは有意ではない**。
   F-158 は 10 ラウンド全勝かつ **base の最大 < new の最小**（完全分離）で確定させた。

### 落とし穴（F-158 で実際に踏んだもの）

| # | 事象 | 対策 |
|---|---|---|
| 1 | **`tools/qemu/bsd-vm.sh <os> <arch> ssh` は stdin を転送しない。** `tar czf - src \| bsd-vm.sh ... ssh "tar xzf -"` が**エラーを出さずに何も展開しない** | VM へのファイル流し込みは直接 `ssh -i ~/.ssh/veil_qemu_key -p <port> root@127.0.0.1` を使う。**ただしビルド実行は迂回しない**（下記 5） |
| 2 | **`git archive HEAD` はファイル mtime をコミット時刻にする。** cargo は mtime で差分判定するため既存フィンガープリントより古いと**再ビルドが走らない** | 展開後に `find src -name '*.rs' -exec touch {} +` |
| 3 | 1+2 の合わせ技で **base と new の md5 が完全一致**したまま A/B を回しかけた（＝「差が無い＝退行なし」という誤結論が出るところだった） | **A/B 開始前に md5 差分を assert する** |
| 4 | **`bsd-vm.sh fetch` はビルドが失敗しても、過去の `target/<profile>/veil` が残っていれば「取得完了」と報告する** | fetch 前に `rm -rf target/<profile>`、または取得後に**バイナリの日付・サイズを VM 側と突き合わせる** |
| 5 | **`CARGO_PROFILE=dist` を `build` にだけ渡して `fetch` に渡し忘れる**と、`release` の成果物を取得してしまう | `build` と `fetch` の**両方**に渡す |

**共通する失敗モードは「成功メッセージを出しながら間違った成果物を作る」こと。**
数字を読む前に、**測っている 2 つが本当に別物か**を毎回確認すること。

### 適用例

F-158（HTTP/2 インライン初回 poll）の A/B 結果は
[F-158 のチケット](../../docs/backlog/features/F-158-h2-inline-first-poll.md) を参照
（`docs/perf` は最新の計測だけを載せるため、過去の A/B の生データは git 履歴にある）。
**同一の変更が kqueue で +27.3%、io_uring で −4.6% と正反対になった**ため、
**ホットパス最適化は必ず両バックエンドで A/B を取ること**。

## BSD のネイティブ計測（`bsd/`）

- `bsd/run_perf_bsd.sh`: veil と nginx をゲストの中のループバックで比べる。計測対象（veil・nginx）は `SRV_CPUS`
  （既定 0,1）、負荷生成は `GEN_CPUS`（既定 2,3）、proxy・L4 の上流は **別プロセスの nginx**（`nginx-up.conf`）で
  `UP_CPUS`（既定は `GEN_CPUS`）に固定する。反復ごとに veil と nginx の順を入れ替え、veil は HTTP の応答が返るまで
  待ってから測る（v0.8.0、B-153: 以前は nginx を固定せず、上流を計測対象の nginx と共有し、いつも nginx を先に測って
  いた）。
- **サーバ律速**: h2c・HTTP/3 の 54KB 等はクライアント（2 コア）やホストが律速になる。計測対象 1 コア・負荷 3 コアで
  測ると、サーバの差が出る:
  `SRV_CPUS=0 GEN_CPUS=1,2,3 UP_CPUS=1,2,3 SRV_THREADS=1 LOAD_THREADS=3 sh tools/perf/bsd/run_perf_bsd.sh -r 4 -d 10`。
- `bsd/cpu_per_req.sh`: 全シナリオのサーバの CPU 時間 / 要求（ns）と rps を veil・nginx で交互に測る。VM はホストの
  負荷で rps が大きく揺れる（同じバイナリでラウンドごとに 3 割下がることがある）ので、効率の比較はこれを主にする。
- `bsd/version_ab_bsd.sh`: 同じ全シナリオを 2 つの veil のビルドで交互に測る（リリース間の退行確認。v0.12.0）。
  バイナリはそれぞれ別のディレクトリに `veil` という名前で置く:
  `A_DIR=/root/ab/old B_DIR=/root/ab/new sh tools/perf/bsd/version_ab_bsd.sh > ab.tsv`。
- `bsd/syscalls_per_req.sh`・`bsd/profile_cpu.sh`: 1 要求あたりの syscall（DTrace）と関数別の CPU。profile プローブの
  `ustack` は aarch64 の FreeBSD では取れないので、呼び出し元はコードを読んで追う。

## フルスイートの交互 A/B（`suite_ab.sh`、リリース間の退行確認）

`run_perf.sh` はビルドを外側のループにするため、`BUILDS="base new"` では片方の全構成（約 4.5 時間）の後に
もう片方を測ることになり、時間をまたいだ比較になる。`suite_ab.sh` は構成 1 つごとに `run_perf.sh` を呼んで
2 つのイメージを続けて測り、構成ごとに順番を入れ替える（実行順の偏りを打ち消す）。

```bash
git worktree add /tmp/v070 v0.7.0 && (cd /tmp/v070 && docker build -f docker/Dockerfile.glibc -t veil:v070 .)
docker build -f docker/Dockerfile.glibc -t veil:glibc .
BASE=v070 NEW=glibc bash tools/perf/suite_ab.sh                                   # 約 4 時間（69 構成 × 2 イメージ × 3 反復）
python3 tools/perf/suite_ab_summary.py tools/perf/results/suite_ab/<日時>.tsv v070 glibc
```

集計は (構成, プロトコル) ごとの rps 中央値の比（new / base）の分布と、0.95 未満の組・errors のある行の一覧。
0.95 未満の組は単独で再計測して戻るかを見る（`CONFIG_GLOB` で絞って `suite_ab.sh` を再実行）。

## API 経路の交互 A/B（`api_ab.py`、F-295）

API ライブラリの経路（ハンドラ・圧縮・gRPC・Python）を、Docker を使わず 1 台で測る。v0.12.0 の性能改善の 4 領域を 1 コマンドずつ回せる。

| 部品 | 役割 |
|---|---|
| `veil-load/` | 負荷ツール。HTTP/1.1・h2c・gRPC、閉ループと固定レート（予定時刻から測るので Coordinated Omission を含む）、CPU の固定、1 行の `key=value` か `--tsv`。HTTP/1.1 は HttpArena の gcannon と同じ回し方もできる: `--raw a.raw,b.raw,...`（要求のひな形をそのまま送る。接続ごとにひな形を 1 つに固定し、接続を張り直すたびに次のひな形へ移る）、`-r N`（N 要求ごとに RST で閉じて張り直す。`--rate` とは一緒に使えない） |
| `api-app/` | HttpArena の `veil-api` と同じ形のハンドラ（`/baseline11`・`/json/{count}`・unary gRPC）の API サーバ |
| `api_ab.py` | シナリオを交互に回して TSV と中央値の表を出すドライバ |
| `syscall_count/` | 1 要求あたりのシステムコール数を数える LD_PRELOAD の小片（`--syscalls`。futex は数えない） |

```bash
# 改修前の作業ツリーを用意する（api-app・veil-load は同じソースを改修前の木へ置いてビルドする）
git worktree add ../veil-base <基準のコミット>
cp -r tools/perf/api-app tools/perf/api_ab.py ../veil-base/tools/perf/
(cd tools/perf/api-app && cargo build --release --features epoll)
(cd ../veil-base/tools/perf/api-app && cargo build --release --features epoll)
(cd tools/perf/veil-load && cargo build --release)

# サーバは CPU 0-7、負荷は CPU 8-15（lscpu -e の CORE 列で兄弟を両側にまたがせない）
python3 tools/perf/api_ab.py --new . --base ../veil-base --scenario latency --rates 300000,400000,475000,500000 --rounds 5
python3 tools/perf/api_ab.py --new . --base ../veil-base --scenario json
python3 tools/perf/api_ab.py --new . --base ../veil-base --scenario grpc
python3 tools/perf/api_ab.py --new . --base ../veil-base --new-venv <新の venv> --base-venv <旧の venv> --scenario python
python3 tools/perf/api_ab.py --summary api_ab.tsv    # 表だけ作り直す
```

| シナリオ | 行 | 見るもの |
|---|---|---|
| `json` | `identity`・`gzip`・`br`（`Accept-Encoding: gzip, br`） | 差が圧縮のコスト。`identity` が直列化と送信 |
| `latency` | `saturation` と `rate-<N>k` | 固定レートの達成率（`rate_ratio`）と p50/p99/p99.9。サーバの CPU は `--server-cpus` で固定する |
| `grpc` | `grpc-c256-m100` など閉ループの行、`grpc-rate-<N>k`、比較用の `h2-c256-m100` | 遅延の分布。固定レート（`--grpc-rates`）の行は到着を固定するので、スループットの裏返しでない遅延が出る |
| `python` | `<offload\|inline\|async>-t<スレッド>-<plaintext\|json>` | `--py-variants`・`--py-threads`・`--conns`。コア制限は `--server-cpus 0,1` |

- 固定レートの veil-load は **全接続を FIFO で回し、次の予定まで眠る**。同じ接続だけを使うと負荷が軽くなり、回し続ける
  （`epoll_wait(0)`）と、ループバックで相手のスレッドを起こす費用がサーバの `send(2)` から消えてシステム時間が半分になる。
  どちらも直す前は基準の版が外部の結果（rate 0.7455）を再現せず 500k を維持してしまった。
- `--syscalls` は LD_PRELOAD の分だけ遅くなるので、飽和に近い固定レートの遅延を見る回では付けない（p99 が 1 桁変わる）。
- 飽和に近い固定レートの p99 は回ごとに大きく揺れる（`docs/perf/` の表は 5 回の中央値）。
- 速度の判定は **サイクル** で。命令数は下がったのにサイクルが上がることがある（フューチャの状態が接続ごとの冷たいメモリに
  載るなど。`perf stat -e instructions:u,cycles:u` を閉ループの飽和で採る）。

### 同じバイナリの中で比べる（`--new-env`・`--base-env`、B-339）

`json` の `identity` の行は、ビルドごとのコードの配置だけで 15% 動く（同じ意味のコードで 144k〜171k rps。命令数は同じで、
フロントエンドの停止と分岐予測ミスが増える。`perf stat -e cycles:u,instructions:u,branch-misses:u,stalled-cycles-frontend:u`）。
小さな変更の効果を 2 つのビルドの A/B で判定すると、配置の当たり外れを変更の効果と取り違える。

変更を環境変数で切れるようにした一時的なビルドを 1 つ作り、同じ木を `--new`・`--base` に渡して片側だけ切る
（切り替えはコミットしない）。

```bash
python3 tools/perf/api_ab.py --new . --base . --base-env VEIL_EXP_NOSORT=1 --scenario json --rounds 5
```

`api_ab.py` の TSV にも `insn_per_req`・`cycles_per_req` の列を足した（CPU 時間と同じ窓、ウォームアップを含む。数えられないときは `-`。`--summary` はまだ出さない）。要求数は `veil-load` の rps × 時間の見積りのまま（`veil-load` が終わった要求の数を出さないため）。

## プロキシ本体の交互 A/B（`proxy_ab.py`、F-300）

`suite_ab.sh` は 2 つのイメージで全構成を何時間も回す。ランタイムや転送の経路に手を入れたときの退行確認は、手元の 2 つの
`veil` を直接比べる `proxy_ab.py` で足りる（Docker を使わない）。HTTP/1.1・TLS の HTTP/1.1・h2c・TLS の HTTP/2・HTTP/3 ×
静的配信（`/`）・上流への転送（`/p/`、上流は nginx）× 3B・54KB を、1 ケースごとに起動し直して交互に測る。

```bash
cargo build --release --features full --target-dir target-uring            # io_uring
cargo build --release --features full,epoll --target-dir target-epoll      # epoll

python3 tools/perf/proxy_ab.py --base <旧の veil> --new target-uring/release/veil --rounds 3 --out r.tsv
python3 tools/perf/proxy_ab.py --base A --new B --cases '^h2c_file' --rounds 5   # 名前を正規表現で絞る
python3 tools/perf/proxy_ab.py --base A --new B --cases '_file_' --no-file-caches  # キャッシュ無しの静的配信（HTTP/2・HTTP/3 は要求ごとに offload）
python3 tools/perf/proxy_ab.py --base A --new B --cases '^h1' --access-log /dev/shm/ab.log  # veil の JSON アクセスログを有効に（ケースごとに消す。tmpfs に置くとディスクを測らない）
python3 tools/perf/proxy_ab.py --summary r.tsv

# 同じバイナリの実行時の切り替えを比べる（片側だけに環境変数を渡す。繰り返し指定できる。B-339）
python3 tools/perf/proxy_ab.py --base target-uring/release/veil --new target-uring/release/veil --base-env VEIL_X=1
# 両方のルートに IP 制限を足す・本文を HEADERS の後から送る HTTP/2 の POST の行を足す（F-337）
python3 tools/perf/proxy_ab.py --base A --new B --ip-restriction --h2-post --cases '_proxy_|_post100k$'
# 転送のルートに Proxy-Wasm のモジュールを付け、モジュールの付いた Respond のルート（/baseline11）の行を足す（F-336）
python3 tools/perf/proxy_ab.py --base A --new B --wasm tests/fixtures/wasm/baseline_filter.wasm --cases '_proxy_3b$|_wasm_'
# 圧縮するルート（/z/）と事前圧縮した兄弟のあるルート（/pc/）の行を足す（gzip を受け付ける要求。静的配信のキャッシュの経路。F-361）
python3 tools/perf/proxy_ab.py --base A --new B --compressed --precompressed --cases '_zfile_|_pcfile_'
# open_file_cache の無い File のルート（/c/。本体のキャッシュは有効）の行を足す（要求ごとに同じ版を入れ直す経路。F-361）
python3 tools/perf/proxy_ab.py --base A --new B --content-only --cases '_cfile_'
# 圧縮を有効にした中継のルート（/zp/）の行を足す（B-1234）
python3 tools/perf/proxy_ab.py --base A --new B --proxy-compressed --cases '_zproxy_'

# サーバが律速になる条件（下の注意を参照）
python3 tools/perf/proxy_ab.py --base A --new B --server-cpus 0-3 --threads 4 --load-cpus 4-13 --load-threads 10 \
    --proxy-load-cpus 4-11 --proxy-load-threads 8

# HTTP/3 は QUIC 対応の h2load を渡す（名前が h2load で始まるものは h2load の引数で呼ぶ）
docker build -t local/h2load-h3:latest tools/perf/h2load-http3
id=$(docker create local/h2load-h3:latest)
docker cp $id:/usr/local/bin/h2load ~/h2load-h3/h2load && docker cp $id:/usr/local/lib ~/h2load-h3/lib && docker rm $id
LD_LIBRARY_PATH=~/h2load-h3/lib python3 tools/perf/proxy_ab.py --base A --new B --cases '^h3_' --h3load ~/h2load-h3/h2load
```

- 既定の CPU はサーバ 0-7、負荷 8-13（転送の行は 8-11）、上流の nginx 12-15 の 4 ワーカー（`--server-cpus` など）。8 コア 16 スレッドの機械の
  割り当てなので、ほかの機械では `lscpu -e` を見て兄弟のスレッドが両側にまたがらないように変える。
- kTLS は既定で切る。`--ktls` で両方を有効にする（`tls` モジュールが要る）。
- 暖機は結果を捨てる。h2load の行は要求の数（`-n` = 接続 × ストリーム × 20。POST は × 2。`_zproxy_1m` の行は接続 × 2）で終え、30 秒を超えたら打ち切って警告を出し、
  測る窓へ進む。時間で止めると h2load は途中の要求を捨てて切るので、去ったクライアントの扱い（上流の接続を返すか閉じるか）が違う版では
  測る窓の頭のプールの状態が変わり、見かけの差が出る（B-925）。wrk と `tools/perf/h3load` は時間でしか止まらないので、その差が入り得る。
- veil を止めた後は、待ち受け（`127.0.0.1:18080`）へつながらなくなるまで待つ（最長 15 秒。`--count` も同じ）。io_uring の後片付けは
  プロセスの終了より後になり得るため。15 秒で閉じなければ警告を出し、次の場合の「already in use」の検査（残ったサーバを測らない）で止まる。
- 表の `wins` は同じラウンドで new が勝った回数。`errs` が 0 でない行はスループットより先に見る。
- 延びた回は集計から外す（B-677）。TSV の `elapsed_s` は負荷ツールの実行の秒数（`time.monotonic()`。壁時計は WSL2 で戻る。B-357）、
  `stretched` は外す回の印（1）で、指定の秒数（`--duration`）の 1.5 倍を越えて走った回、または `errors`・`wrk_timeouts` が 0 でない回に付く。
  `--summary` は印の回を中央値・`new/base`・`wins`（両側が残ったラウンドの組だけ）・命令数の表から外し、各表の `cut b/n` に外した回数を
  base・new 別に出す（片側に偏っていれば、それ自体が結果）。`errs` は外した回も含む合計のまま。`python3 tools/perf/proxy_ab.py --summary r.tsv
  --excluded-only` は外した回だけを並べる。外した回の負荷ツールの出力は `r.tsv.raw/<周>-<側>-<ケース>.txt`（`--out` の横）に残る。外した回は
  やり直さない（混んだ時間帯を避けた回だけが残って偏る）。既存の列の並びは変えず、2 列を末尾に足しただけなので、列名で読む側はそのまま動く。
  古い TSV（`stretched` の無いもの）は `errors`・`wrk_timeouts` だけで決めるので、エラーのある回が外れて表示が変わる。
- 差が小さい行は、同じバイナリを `--base` と `--new` に渡した A/A で計測器のぶれを先に見る。
- `insn_per_req`・`cycles_per_req`（F-357）は、負荷の間のサーバの**ユーザー空間**の命令数・サイクル数を要求数で割った値
  （`tools/perf/istat.py` が `perf_event_open` を直接呼ぶ。`perf` コマンドも Docker も要らない）。カーネルの中の仕事は数えないので、
  システムコールの費用は `sys_us_per_req` に出る。混んだ共有の機械では同じバイナリの A/A でも rps と CPU 時間が 10〜20% ぶれる
  （機械が速い状態と遅い状態の 2 つを行き来する）が、要求あたりの命令数は 1% ほどに収まるので、数 % の差を判定するときはこの列を使う
  （`--summary` は各ケースの先頭に、中央値と最小値と new/base の比を出す。A/A の比がその機械での下限）。サイクルは機械の状態で動くので、
  命令数の補助に使う。命令数が減っても速くなるとは限らない（コードの配置・分岐予測で変わる）ので、速さの判定は rps とサイクルでも行う。
  - 列が `-` のとき: カーネルが数えさせない（`perf_event_paranoid` が高い。ユーザー空間だけなら 2 までで足りる。4 は不可）・ハードウェア
    カウンタの無い VM・未対応のアーキテクチャ（x86_64 と aarch64 だけ）。理由は実行の始めに 1 回出る。ほかの列は変わらず動く。
  - 数えるのは、暖機の後に開いた時点で在るスレッド全部（`inherit` 付き）。開いた後に作られてまだ動いているスレッドの分は読み取りに出ない
    ので、負荷の中でスレッドを足し続けるサーバの比較には向かない。
  - 古い TSV（新しい列の無いもの）も `--summary` で読める。
- 命令数はユーザー空間だけ。核の側の変化は末尾の列で見る（F-413。区間は命令数と同じ。`--summary` は中央値と最小値の比の表を足す）。
  `syscr_per_req`・`syscw_per_req` はサーバのプロセス（全スレッド。子プロセスは含まない）の `/proc/<pid>/io` で、read/write 系だけ。
  `recv`・`send`・`recvmsg`・`sendmsg`・`splice`・`epoll_wait` や io_uring の操作は数えない = **見えない型が在る**（veil のソケットの
  送受信の多くはここに出ない）。`vcsw_per_req`（待ちで眠った回数の目安）・`ivcsw_per_req` は全スレッドの文脈の切り替え
  （区間の中で終わったスレッドの分は入らない）。`kinsn_per_req`（核の側の命令数）は `perf_event_paranoid` が 1 以下か特権があるときだけ。
- 要求数は負荷ツール自身の数: wrk は `N requests in`、h2load・h3load は `requests: … N succeeded`（B-608）。rps × 指定の秒数の見積りだと、
  負荷が延びた回（接続が止まった回）の要求あたりの値が数倍に出る。`rps` の列は従来どおり（wrk は要求数 ÷ 設定の秒数。B-357）。
- 小さな変更は、環境変数で前の処理に戻せる一時的なビルド（コミットしない）を 1 つ作り、`--base` と `--new` に同じバイナリを渡して
  `--base-env`（または `--new-env`）で切り替える。ビルドごとのコードの配置の差（JSON の行で 15%）を比べずに済む（B-339）。
  渡した変数はその側の veil にだけ足し、上流の nginx と負荷のツールには渡さない。
- `--ip-restriction` は 2 つのルートの `[route.security]` に `allowed_ips`（5 個）と `denied_ips`（3 個）を足す。クライアント
  （127.0.0.1）は拒否リストを全部見て当たらず、許可リストで当たるので、応答は変わらずに照合の費用だけが毎回乗る。
- `--h2-post` は `h2c_proxy_post100k`・`h2_proxy_post100k`（h2load `-d` で 100 KB の本文を POST する）を足す。h2load は本文を
  HEADERS の後の DATA で送るので、HTTP/2 の下見（`h2_route_streaming_plan`）とストリーミングの本文の中継を通る。転送のルートが
  POST を受け、上流の nginx は `error_page 405 =200 $uri;` で本文を読み捨てて 3B のファイルを返す。どちらのオプションも、
  付けなければ構成は前と 1 バイトも変わらない。
- `--compressed` は `/z/` の File ルート（`[route.compression]` の gzip のレベル 1）と `*_zfile_54k` の行を、`--precompressed` は
  `/pc/` の File ルート（`precompressed = ["gzip"]` と `index.html.gz`）と `*_pcfile_54k` の行を足す。どちらの行も負荷のツールが
  `Accept-Encoding: gzip` を付ける（圧縮結果のキャッシュ・事前圧縮の兄弟の表と兄弟の open_file_cache・本体のキャッシュに当たる経路。
  F-361）。文書は圧縮の効く 54KB の HTML で、付けなければ構成は前と 1 バイトも変わらない。
- `--content-only` は `/c/` の File ルート（静的配信のルートと同じ文書。`[route.open_file_cache] enabled = false`）と
  `*_cfile_54k` の行を足す。open_file_cache が当たらないので、HTTP/2・HTTP/3 は要求ごとにファイルを開いて読み、本体の
  キャッシュへ同じ版を入れ直す（F-361 の見直しで、入れ直しが表を読むだけになった経路）。付けなければ構成は前と同じ。
- `--buffered` は `[route.buffering] mode = "full"` の転送のルート（`/b/`。上流の応答を溜めてから返す `proxy_request_buffered` の
  経路）と、`h1_buffered_3b`・`h1tls_buffered_54k`・`h2c_buffered_3b` などの行（静的配信・転送と同じ 5 プロトコル × 3B・54KB。
  HTTP/3 は `--h3load` のときだけ）を足す（F-374）。付けなければ構成は前と同じ。
- `--proxy-compressed` は `/zp/` の転送のルート（`[route.compression]`。zstd・br・gzip、水準は既定、`min_size = 1024`）と次の行を
  足す（B-1234）。付けなければ構成と行は前と同じ。
  - `{h1,h2c,h2,h3}_zproxy_{3b,54k,1m}` と `h1tls_zproxy_{54k,1m}`: gzip を受け付ける要求。3b は `min_size` 未満（判定だけ）、54k は
    丸ごと圧縮する道。54k は `x` の繰り返しでほとんどが縮み、1m は行ごとに連番とハッシュを混ぜた HTML。
  - `h2c_zproxy_1m_br`・`h2c_zproxy_1m_zstd`: `Accept-Encoding` を br・zstd だけにする。
  - `{h1,h2c}_zproxy_1m_nolen`: 上流が `Content-Length` を付けない（nginx の `ssi on`）。始めに nginx へ直接聞いて、長さの有無と
    `Cache-Control`・`Content-Range` が無いことを確かめ、違えば止まる。
  - 1m は、中継の圧縮を逐次にする前の版では本文を丸ごと集めて圧縮し、後の版では流しながら圧縮する（境は 256 KiB）。後の版は
    `Content-Length` を付けず、塊ごとに送るので、命令数と一緒に処理量・待ち時間も見る。
  - 名前に `_zproxy_1m` を含む h2load・h3load の行は、1 要求が重い（圧縮 1 回が CPU 数十 ms）ので、`--streams` に依らず 1 接続 1 本
    （`-m 1`。同時は `--conns` = wrk の行と同じ）で流し、暖機は `--conns` × 2 要求。wrk の行は変わらない。
  - `_zproxy_` の行は、測った後に `note: <base|new> <場合> avg_body_bytes=<整数>` を標準エラーへ出す（TSV の列は変えない）。応答の本文の
    平均の大きさで、圧縮されなかった応答が混じると大きくなる。h2load は `traffic:` の行の `data` ÷ 成功した要求の数、wrk は読んだ量
    （ヘッダ込み）÷ 要求の数。量には終了の時点で途中の応答の分も入るので、目安として読む。量の行を出さない道具
    （`tools/perf/h3load`）では出ない。
- 転送の行の上流は veil より速くないといけない。nginx が同じ物理コアの 2 スレッドだけだと、nginx 直でも 8 万 rps で飽和して、大きさにもプロトコルにも
  関係なく 6〜7 万に揃う（veil は 6 割しか動かず、比べられない）。物理コア 2 つの 4 ワーカーなら nginx 直で 28 万、転送で 20 万を超える。
  `listen` の `reuseport` を外すとワーカーの負荷が偏る。行が頭打ちに見えたら、上流へ直接 wrk を当てて確かめる。
- 静的配信の 54KB と TLS の行はサーバが飽和しない（8 ワーカーで約 6 コア）。`rps` はサーバの費用を映さず、`cpu` が同じでも数 % 動くので、サーバの比較には
  CPU を絞った条件を使う。
- `tools/perf/h3load`（quinn）はクライアントが律速で、同じ条件でも回ごとに 16k〜105k へ分かれる。版の比較には QUIC 対応の h2load を使う。
- wrk の `timeout` は `errs` に入れず TSV の `wrk_timeouts` へ分ける。wrk は `gettimeofday` の差で判定するので、時計が戻るとその瞬間に処理中の全接続を
  数える（WSL2 は 30 秒ごとに約 75 ms 戻り、1 回の実行で 100 件前後の偽の `timeout` になる。Max の遅延は動かない）。
  戻りが大きいとき（v0.12.0 の最後の計測では約 29 秒ごとに合わせて 1.6 秒）は wrk の `Requests/sec` が高く出るので（4 秒の実行で 1.7 倍）、`proxy_ab.py` と `run_perf.sh` は要求数を設定の秒数で割る（[B-357](../../docs/backlog/bugs/B-357-wrk-rps-wall-clock-jump.md)）。

### 上流が HTTP/2（h2c）の転送（`--h2-upstream`、F-395）

`h2c_*`・`h2_*` の場合が HTTP/2 なのはクライアントの側だけで、上流は HTTP/1.1 になる。上流の HTTP/2 の受信（DATA の経路）を
変えたときは、`--h2-upstream` を付けて測る。付けなければ、設定・場合の一覧・出力は変わらない。

```bash
python3 tools/perf/proxy_ab.py --base A --new B --h2-upstream --cases '_h2cup' --rounds 5 --out r.tsv
```

nginx に平文の HTTP/2 を受けるサーバを 3 つ足し、veil のそれぞれへの転送のルート（`use_h2c = true` の upstream）を足す。

| ルート | nginx のポート | `http2_chunk_size` | 測るもの |
|---|---|---|---|
| `/u/` | 18082 | 既定（8k） | 普通の応答。54 KB は 8 KiB の DATA で、受け手が追いつく限り、保留の印は立たない |
| `/u4k/` | 18083 | 4k | 1 回の読み取り（64 KiB）に、1 本のストリーム宛ての断片が 8 個を超えやすい。印は立つが、まとめは起きない |
| `/u512/` | 18084 | 512 | 1 KiB 未満の DATA が 1 応答に 100 個を超える。印が立ち、列が 64 個を超えるとまとめる |

場合は、クライアントが HTTP/1.1（wrk）の `h1_h2cup_3b`・`h1_h2cup_54k`・`h1_h2cup4k_54k`・`h1_h2cup512_54k` と、h2c（h2load）の
`h2c_h2cup_3b`・`h2c_h2cup_54k`・`h2c_h2cup512_54k`。負荷の CPU は転送の場合（`--proxy-load-*`）を使う。`--wasm`・`--h2-post`・
`--buffered` は、この 3 つのルートには効かない。

大きい応答の行は `h1_h2cup_1m`（wrk）と `h2c_h2cup_1m`（h2load）で、`/u/1m.bin`（1 MiB の乱数）を取る。負荷の形は既定のまま。上流の
大きい応答を、溜めて 1 回で送る版と流して送る版で比べるときに使う（B-1353・B-1354）。

- **上流が HTTP/2 で話したことの確かめ**: 場合ごと・起動ごとに、暖機の前に 1 要求を送り（クライアントと同じプロトコル。ヘッダ
  `x-veil-ab-probe`）、nginx がその要求を `HTTP/2.0`・そのルートのポート・200 で記録したことを見る。nginx はこのヘッダのある要求だけを
  記録するので、計測の間の要求は記録しない。違えばその場合は測らず、理由を標準エラーに出して、最後に 0 以外で終わる。
- 起動の前に `nginx -t` で設定を確かめる。平文の HTTP/2 の書き方は、`nginx -v` の版で切り替える（1.25.1 から `http2 on;`、
  それより前は `listen ... http2;`）。
- **読み方**: HTTP/2 の中継は命令数/要求が 2 つの山に分かれ、同じバイナリどうし（A/A）でも数 % 動くことがある（F-395）。
  A/B の比だけで判定せず、同じ掛け方の A/A（`--base X --new X`）の幅と比べる。

### L4 の中継（`--l4`、F-397）

L4 のストリームプロキシ（`[[l4]]`）を変えたときは `--l4` を付けて測る（`l4-proxy` を含むビルドが要る。`full` は含む）。付けなければ、
設定・場合の一覧・出力は変わらない。

```bash
python3 tools/perf/proxy_ab.py --base A --new B --l4 --cases '^l4' --rounds 5 --out r.tsv
python3 tools/perf/proxy_ab.py --base A --new B --l4 --cases '^l4tls_' --ktls --rounds 5 --out k.tsv   # TLS 終端を kTLS で
python3 tools/perf/proxy_ab.py --l4 --cases '^l4' --dry-run   # 設定と負荷の命令を印字するだけ
```

| 場合 | veil のリスナー | クライアント（wrk） |
|---|---|---|
| `l4_proxy_3b`・`l4_proxy_54k` | 127.0.0.1:18090（`tls = "none"`） | http |
| `l4tls_proxy_3b`・`l4tls_proxy_54k` | 127.0.0.1:18091（`tls = "terminate"`。証明書は `[tls]` のもの） | https |

- 上流はどちらも nginx の平文（127.0.0.1:18081）。負荷の CPU は転送の場合（`--proxy-load-*`）を使う。要求あたりの値は、ほかの場合と同じく
  wrk が数えた要求の数で割る（接続は使い回すので、ハンドシェイクの費用はほぼ含まない）。
- L4 の行は、負荷ツールが結果を出さない回（接続できないなど。実行は止めない）と要求が 0 件の回も `stretched` にする（要求あたりの列は
  `-`）。片側の全回がそうなら、表にその場合は `all runs of one side were left out` と出る（測れないのであって、0 ではない）。
  TLS 終端の中継が両側を順に待つ版（B-774 の前）は、`l4tls_proxy_54k` がこうなる。
- `--ip-restriction`・`--wasm` などの HTTP のルート向けのオプションは、L4 の場合には効かない。

### HTTP/3 の下流 → HTTPS の上流（`--h3-tls-upstream`、F-409）

`src/http3_stream.rs` のユーザー空間の TLS（`TlsBackend`）の読み書きの輪を測る。nginx に HTTPS の HTTP/1.1 の待ち受け（18085。
TLS モジュールが要る）を足し、`/ts/` の転送（証明書の検証は切る）の `h3_tlsup_proxy_{3b,54k,1m}`・`h3_tlsup_post{100k,1m}` と、比べる
平文の `h3_proxy_post{100k,1m}`（GET の相手はいつもある `h3_proxy_{3b,54k,1m}`）を足す。QUIC 対応の h2load（`--h3load`）が要り、
`tools/perf/h3load` は GET の行だけ回る。`--ktls` を付けると上流の TLS も kTLS へ移り得るので、この輪を測るときは付けない。
POST の宛先（`post.html`）は nginx が本文を読み切ってから返す（早く返すと veil が上流の接続を捨てる。B-104）。1 MiB の行が重ければ `--conns`・`--streams` を下げる。

```bash
python3 tools/perf/proxy_ab.py --base A --new B --h3-tls-upstream --h3load ~/h2load-h3/h2load --cases '^h3_(tlsup|proxy)_' --rounds 5 --out r.tsv
```

### 静的配信の大きさ別（`--static`、F-412）

`--static` は `/s/` の File ルートと乱数のファイル（16k〜4m）、`h2c_static_*`・`h2_static_*`・`h1_static_{100k,1m}`（sendfile。比べる相手）・`h3_static_*`（`--h3load` のときだけ）の行を足す。本体のキャッシュは無効。`--static-cache` を重ねると有効にして行の名前に `_cached` を付ける。大きい行が詰まるときは `--conns`・`--streams` を下げる
（塊で流す前の版は、キャッシュに入らないファイルを丸ごと読み、合計 256 MiB を超えると 503。500k 以上は `--conns 8 --streams 4`）。

```bash
python3 tools/perf/proxy_ab.py --base A --new B --static --cases '_static_(16k|64k|100k)' --rounds 5 --out s.tsv
python3 tools/perf/proxy_ab.py --base A --new B --static --cases '_static_(500k|1m|4m)' --conns 8 --streams 4 --rounds 5 --out l.tsv
```

### 流れていた要求の数・核の側の仕事・キャッシュ・動いている接続（F-414）

A と B で「動いている接続の数」が違うと、p99・サイクル・処理量の比べは成り立たない（一部の接続が止まる版は、残りの接続が速く見える）。

```bash
# いつもの A/B（littles とキャッシュの列は指定なしで付く）
python3 tools/perf/proxy_ab.py --base A --new B --l4 --cases '^l4' --rounds 5 --out r.tsv
# 要求あたりの io_uring の操作と syscall の数（別の短い実行。処理量は比べない）
python3 tools/perf/proxy_ab.py --base A --new B --l4 --cases '^l4' --count --duration 3 --out c.tsv
# 動いている接続と、未読を残して止まっている上流のソケット
python3 tools/perf/proxy_ab.py --base A --new B --l4 --cases '^l4' --active --rounds 3 --out a.tsv
```

**`littles`**（TSV の列と要約の表）: 「処理量 × 平均の応答時間」= その時に流れていた要求の数（リトルの法則）。HTTP/2・HTTP/3 では接続ではなく
ストリームの数（`--conns` × `--streams` が上限）。new/base が 0.9〜1.1 の外の場合は表に `!` が付き、要約の末尾に警告が 1 行出る。
その場合の p99・サイクル・処理量の比はそのまま読まない。

| 負荷の道具（場合） | 平均の応答時間の出どころ |
|---|---|
| wrk（`h1_*`・`h1tls_*`・`l4*`） | `Thread Stats` の `Latency` の平均 |
| h2load（`h2c_*`・`h2_*`・`*_post*`、`--h3load` に QUIC の h2load を渡した `h3_*`） | `time for request:` の `mean` |
| `tools/perf/h3load`（`h3_*` の GET） | `time for request:` の `mean` |

道具が平均を出さない回（要求が 0 件など）は `-`。

- wrk の `timeout` の数が、流れていた要求の数（接続の数）とほぼ同じで、処理量に跡が無いときは、計測の機械の時計の飛び（WSL2）で、
  中継の止まりではない。その行の p99 は使わない（`timeout` のある回は集計から外れる）。

**`cref_per_req`・`cmiss_per_req`・`l1dmiss_per_req`**: ユーザー空間の `cache-references`・`cache-misses`・L1D の読みのミス（要求あたり。
命令数と同じ `perf_event_open`）。命令が減ってサイクルが増える退行を見分ける。カーネルが数えさせない機械では `-`。イベントごとに開くので、
対応の無いものだけ `-` になる（理由は 1 回出る）。ハードウェアのカウンタが足りないときは多重化されて按分の値になる。

**`--count`**: A/B の代わりに、場合ごと・側ごとに 1 回（`--rounds` で増やせる）だけ流し、`tools/perf/syscount.c` を `cc` で出力の横
（`<out>.syscount.so`）にビルドして `LD_PRELOAD` で veil を起こす。要求あたりの `io_uring_enter`（回数・完了を待つ呼び出し・誤り）・
SQE の数と、`read`・`readv`・`recv`・`recvmsg`・`write`・`writev`・`send`・`sendmsg`・`epoll_wait`・`epoll_ctl` の呼び出し・成功・`EAGAIN`
（両側とも 0 の行は出さない）。既定の `--out` は `proxy_ab_count.tsv`。`--summary` はこの TSV も読める。`--active` とは併せられない。

- 数えるのは libc のその関数を通る呼び出しだけ（インラインの syscall は見えない）。`syscall()` の直の呼び出しは `io_uring_enter` だけ種類が分かる。
- 数える分だけ遅くなる。この実行の処理量は A/B の表に入れない。
- `cc` が無い・ビルドの失敗は理由を出して終わる。ライブラリが読み込まれない（静的リンクのバイナリ）・何も数えられない側は、
  理由を 1 回出してその行を書かない（0 とは書かない）。片側だけのときは、表のその側が `-`。

**`--active`**: 負荷の 35% と 75% の時点で、`ss -tin` の写しを 0.25 秒あけて 2 回ずつ取り、2 組の平均を TSV の `active`・
`stuck_with_data` と要約の表に出す。`active` は veil の受け口の接続のうち送信バイト数（`bytes_sent`）が進んだ数、`stuck_with_data` は
veil から上流へのソケットのうち、未読（`Recv-Q`）を残したまま 2 回の写しの間で何も変わらない数。

- ポートの分からない側は `-`: HTTP/3 の受け口（UDP）、ファイルの配信と `Respond` の上流。
- 写しは負荷の間に `ss` を起こすので、処理量がわずかに下がり得る（両側に同じだけかかる）。`ss` が無ければ理由を出して `-`。
- 短い `--duration`（2 秒未満）では、写しが負荷の終わりに間に合わず `-` になる。

## kTLS + HTTP/2 の回帰の手順（`ktls_h2_repro.sh`、B-75・F-297）

reactor の待ち方（武装・確認の `poll(2)`・起こす順番）や kTLS の読み取りに手を入れたら、epoll と io_uring の両方のバイナリで回す。
kTLS + CBPF の同じサーバへ wrk を 3 回流してから h2load を 3 回流す。[B-75](../../docs/backlog/bugs/B-75-epoll-et-ktls-hang.md) は
この順で h2load が止まり、単体・統合・E2E は全部通っていた。

```bash
sudo modprobe tls
bash tools/perf/ktls_h2_repro.sh target-epoll/release/veil      # 最後に OK / FAILED。失敗なら 0 以外で終わる
SERVER_CPUS=0-3 LOAD_CPUS=4-7 bash tools/perf/ktls_h2_repro.sh target-uring/release/veil
```

h2load が 30 秒で終わらない・失敗が出る・kTLS が有効にならない、のどれかで FAILED になる。

## アロケータの比較（`alloc_ab.sh`・`alloc_soak.sh`・`alloc_bench`、F-183）

アロケータ・メモリの変更や設定（`VEIL_ALLOC_*`・`MIMALLOC_*`・`[logging] channel_size` 等）は、時間をまたがず交互 A/B で比べる。
スループットだけでなく RSS の推移と要求あたりの CPU 時間（`*_cpu_us_per_req`）も見る。

- **`alloc_ab.sh`**（Linux。メモリアロケータや設定の交互 A/B）: veil をホストでネイティブ起動し（イメージを作り直さずにバイナリと環境変数だけを
  差し替えられる）、負荷は `local/h2load` などのコンテナを `--network host` で別コアから掛ける。ラウンドごとに全バリアントを交互に 1 回ずつ
  起動して同じ負荷列を流し、アイドル RSS・負荷ごとの rps・失敗数・期間中のピーク RSS・負荷後のアイドル RSS の推移（0 / 5 / 15 / 30 / 60 秒後）を採る。
  負荷列の既定は TLS の HTTP/1.1（54KB・3B）、HTTP/2 の 3B、プロキシ（HTTP/1.1・h2c）、ハンドシェイク（wrk・OpenSSL 3 の wrk による TLS 1.3 の再開）。
  ```bash
  VARIANTS_FILE=variants.txt bash tools/perf/alloc_ab.sh
  python3 tools/perf/alloc_ab_summary.py tools/perf/results/alloc_ab/<日時>.tsv
  ```
  `variants.txt` は 1 行 1 バリアント（`#` 始まりは無視）: `<名前> <veil バイナリのパス> [ENV=VAL ...] [OPT:<設定キー>=<値> ...]`（`OPT:` は `veil -o` に渡す）。
  環境変数は `ROUNDS`（3）・`DURATION`（10 秒）・`THREADS`（2）・`VEIL_CPUS`（`0,1`）・`LOAD_CPUS`（`2,3`）・`WORKLOADS`・`IDLE_POINTS`・`OUT`。
- **`alloc_soak.sh`**（長時間の RSS の安定性）: veil を 1 プロセス起動したまま、負荷（全種をランダムな順・接続数で、同時に最大 2 本）とアイドルを
  交互に繰り返し、RSS を一定間隔で採る。負荷の山を越えるたびに RSS の底が上がっていく（断片化・保持の蓄積）ことを見つける。終了時に失敗要求の合計、
  各アイドル区間の末尾の RSS（底）の推移と回帰の傾き（MB/時）、前半と後半の底の平均の差を出す。アイドル後の底は、上限付きのプール・キャッシュが
  最大負荷の規模まで埋まる間だけ上がってその後は頭打ちになるので、傾きは後半で判断する。
  ```bash
  BIN=/path/to/veil MINUTES=60 bash tools/perf/alloc_soak.sh [ENV=VAL ...] [OPT:<key>=<value> ...]
  ```
  環境変数は `BIN`（必須）・`MINUTES`（30）・`LOAD_SECS`（20）・`IDLE_SECS`（15）・`SAMPLE_SECS`（2）・`SEED`（42。同じ乱数の種の負荷列を両方に与える）・
  `THREADS`・`VEIL_CPUS`・`LOAD_CPUS`・`OUT`。`alloc_ab.sh` と同じ作業ディレクトリ・設定・上流（nginx）を使う。
- **`alloc_bench`**（アロケータのマイクロベンチ）: veil-alloc・mimalloc・システムアロケータを `GlobalAlloc` 経由で直接呼び、データプレーンに近い確保パターン
  （小物・要求単位のバッチ・64KiB バッファ・スレッド間解放・`realloc`・生存集合）を全アロケータで交互に 5 回ずつ走らせて ns/op の中央値を出す。
  veil 本体のワークスペースからは除外した独立クレート。
  ```bash
  cargo run --release --manifest-path tools/perf/alloc_bench/Cargo.toml            # 全シナリオ
  cargo run --release --manifest-path tools/perf/alloc_bench/Cargo.toml -- live_set  # シナリオ名で絞る
  ```
- **BSD**: ゲストの中で `VARIANTS_FILE=variants.txt sh tools/perf/bsd/alloc_ab_bsd.sh`（`alloc_ab.sh` の BSD 版）と
  `BIN=./target/release/veil MINUTES=40 sh tools/perf/bsd/alloc_soak_bsd.sh`（先に `alloc_ab_bsd.sh` を 1 回回して作業ディレクトリを作る）。
  FreeBSD は VM では `cpu_us_per_req` で比べる。

リーク（接続チャーン・異常切断・リロードの反復でメモリや fd が増え続けないこと）は次の `leak_check.sh` で見る。

## リーク試験（`leak_check.sh`、F-185）

veil を 1 プロセス起動したまま、シナリオ（TLS の HTTP/1.1・HTTP/2 と h2c・HTTP/3 の 1 接続 1 要求の
チャーン、ハンドシェイク・要求・応答の途中での RST、SIGHUP による設定・証明書のリロード）ごとに
「操作 1 回分 → 静定待ち → 採取」を繰り返し、生存ヒープ・RSS・fd・スレッド数をサイクル番号に回帰した
傾きで判定する（リークはサイクルごとに一定量ずつ増える。プール・キャッシュが満ちる飽和型の増加は
先頭の `WARMUP` サイクルで除く）。生存ヒープ（`veil_alloc_live_bytes`）は `alloc-stats` ビルドで採れる。

```bash
cargo build --release --features full,alloc-stats
BIN=target/release/veil CYCLES=30 bash tools/perf/leak_check.sh   # 約 50 分
python3 tools/perf/leak_check_summary.py tools/perf/results/leak_check/<日時>.tsv 5
```

異常切断は `leak_abort_client.py`（標準ライブラリのみ）が作る。リロードは veil のログの成功行の数で
実際に行われたかを確かめる。

## 注意

- 4 コア程度のホストや co-tenant 負荷がある環境では計測が揺れます。**quiet host（loadavg 低）** での
  計測と、同一実行内の相対比較を推奨します（負荷フレークに注意）。
- `configs/_debug*.toml` / `results/logs/` / `results/results_raw.tsv` / `results/results_summary.md` は `.gitignore` 対象です。

# B-552: 下見で検査した後に溜める経路へ回る HTTP/2・HTTP/3 の要求は、レート制限を 2 回数える

**状態: 修正済み（2026-12-06、fix/v0120-b550。[B-550](B-550-h2-streaming-preview-matches-pseudo-header-conditions.md) の修正の調べで見つけた。修正の前の木で、上限 3 のルートが 2 件目から 429 を返すこと〈h2c・TLS の h2・HTTP/3〉と、HTTP/2 の断る要求が本文の終わりまで応えないことを自己完結型 E2E で確かめた）**

## 事象

- `check_security` はレート制限の枠を呼ぶたびに 1 つ使う（`check_rate_limit` は拒否する要求も記録する）。
- HTTP/2 の下見（`h2_route_streaming_plan`）は `check_security` を呼んだ後で、次の場合に溜める経路（`h2_dispatch`）へ回す。
  溜める経路はもう一度 `check_security` を呼ぶので、1 つの要求で枠を 2 つ使う。
  - gRPC の要求で、上流のグループに HTTP/2 で中継しないサーバがある（`is_grpc && !all_servers_h2()`。検査の後で判定している）。
  - 下見の検査が拒否した要求（拒否の応答は溜める経路が返す）。レート制限を超えた要求は 1 回ごとに 2 つ数えるので、超えた
    クライアントの枠が戻るのが遅れる。
- HTTP/3 の `classify` も、`check_security` の後で gRPC を HTTP/1.1 の上流へ送る構成（`is_grpc && !all_servers_h2()`）と、
  http2 feature の無いビルドの h2c の上流をバッファ経路へ回す。タスクは `classify` がキャッシュを引いていなければもう一度
  検査する。`classify` が拒否した要求はその場で応えるので 2 回にはならない。
- v0.11.0 にもある（`git show v0.11.0:src/proxy/h2.rs` の下見は検査の後で gRPC の上流を見て溜める経路へ回す。HTTP/3 の
  `classify` も同じ順）。

## 案

- 検査に関わらない判定（gRPC と上流のグループ）を `check_security` の前へ移し、下見はストリーミングにする要求だけを検査する。
- 下見の検査が拒否した要求は、その結果（状態コード）を要求のタスクへ渡して応える（HTTP/3 の `classify` と同じく、溜める経路で
  検査し直さない）。

## 原因

- 下見（HTTP/2 の `h2_route_streaming_plan`・HTTP/3 の `classify`）の `check_security` の後に、検査の結果に関わらない判断
  （gRPC を HTTP/2 で中継しない上流のグループ）で溜める経路へ回す分岐があった。溜める経路（HTTP/2 の `h2_dispatch`・HTTP/3 の
  タスク）は下見が検査したことを知らないので、もう一度検査した。`check_rate_limit` は呼ぶたびに数えるので（断る要求も数える）、
  1 要求で 2 つ数えた（上限 N のルートは約 N/2 件で 429）。
- HTTP/2 の下見は、検査で断った要求も溜める経路へ回していた（断りの応答は溜める経路が返す）。溜める経路は本文の終わりを待つので、
  大きなアップロードを全部受けてから断り、断るたびに 2 つ数えた。
- HTTP/3 の `classify` は検査で断った要求にはその場で応える（2 回にならない）。検査の後でバッファ経路へ回す要求のうち、
  キャッシュの結果を持つ要求だけはタスクが検査を省いていた（F-257）が、それ以外（gRPC を HTTP/2 で中継しない上流・キャッシュの
  無いルートで上流を選べない要求〈502〉・http2 feature の無いビルドの h2c・HTTP/1.1 と分かった HTTPS の上流への gRPC）は検査し直した。
- v0.11.0 にもある（HTTP/2 の下見は `check_security` の後で上流を選んで gRPC を溜める経路へ回し、断った要求も溜める経路へ回す。
  HTTP/3 の `classify` は検査の後で上流を選べない要求と gRPC をバッファ経路へ回し、タスクは常に検査する）。

## 修正

不変条件: 要求の `[route.security]` は 1 回だけ、中継するルートで検査する（[B-553](B-553-h3-cached-traffic-route-reload-skips-security.md) と同じ）。

- HTTP/2（`src/proxy/h2.rs`）:
  - 下見は、検査の結果に関わらない判断（Wasm・キャッシュ・`buffering = "full"`・gRPC の上流のグループ。ハンドラのルートは
    ストリーミングで受けるか・Wasm があるか）を全部 `check_security` の前に済ませる（gRPC の上流の判定を検査の後から前へ移した）。検査を通ればストリーミング、溜める経路へ回す要求は検査しない
    （溜める経路が 1 回だけ検査する）。メトリクスのエンドポイント（`h2_dispatch` が経路の解決より先に応える）の本文の続く GET も
    溜める経路へ回す（下見のルートの検査で断ると、溜める経路の応答と違ってしまう）。
  - 検査が断った要求は、理由（`SecurityCheckResult`）を `H2StreamPlan::denied` → `H2RequestCtx::denied` で要求のタスクへ渡し、
    `streaming` を `Some(0)` にする（ヘッダの上限〈B-482〉と同じ形）。`h2_request_task` はヘッダの上限の分岐の隣で、溜める経路と
    同じ応答（`h2_emit_error` の状態コードと本文。`Retry-After`・CORS は溜める経路にも無い）を本文を待たずに返す。アクセスログ・
    メトリクスは 1 回。届く本文はメインループが捨てて受信のウィンドウを返し（B-130。チャネルの受け手が閉じている）、応答の後に
    `RST_STREAM(NO_ERROR)` を送る。同じ接続の次の要求はそのまま通る。
- HTTP/3（`src/http3_server/mod.rs`・`request_task.rs`）: `classify` が検査を通した後でバッファ経路へ回す要求は、検査したルートと
  検査の印（`ClassifiedRoute::checked`）をタスクへ渡し、タスクは本文の長さだけ見る（[B-553](B-553-h3-cached-traffic-route-reload-skips-security.md)
  の修正と同じ変更。印は検査したルートと一緒にだけ渡す）。

## 確認

自己完結型 E2E を `tests/standalone/route_preview_tests.rs` に足した（どちらも unix に限らない）。aofish の WSL（16 CPU）の、この
作業ツリーの写しで回した（2026-12-07）。

- `b552_rate_limit_counts_each_buffered_request_once`: `rate_limit_requests_per_min = 3` の HTTP/1.1 の上流のルートへ、
  `content-type: application/grpc` の POST を 4 件（h2c・TLS の h2 は本文を HEADERS の後から、HTTP/3 は本文付き）。3 件を受けて
  4 件目だけが 429、上流に届くのは 3 件。プロトコルごとに veil を起動し直す（レート制限の表のキーを 1 つにする）。
  - 窓が揺れない理由: レート制限は（ルート, IP）ごとに「今の分の数 + 前の分の数 × 分の残りの割合（切り上げ）」で推定する。
    前の分に p 件あると推定が p より小さくなるのは分の境目から 60 / p 秒たった後（p ≤ 3 なら 20 秒）なので、数秒で送る 4 件は
    分の境目をまたいでも推定が送った数と等しい（境目で早く 429 になることも、遅れることも無い）。
- `b552_h2_denied_request_is_answered_before_the_body`: h2c と TLS の h2（それぞれ veil を起動し直す。受信のウィンドウは接続・
  ストリームとも 65,535 バイト）の 1 つの接続で順に:
  1. `denied_ips` のルートへ POST の HEADERS だけ → 本文を送る前に 403 `Forbidden`。
  2. `allowed_methods = ["GET"]` のルートへ PUT の HEADERS と 65,535 バイトの本文（END_STREAM 無し）→ 本文の終わりを待たずに
     405 `Method Not Allowed`。
  3. 同じ接続で、通るルートへ 196,605 バイトの POST → 200、上流が本文の全部を受ける（2 の本文を捨てたときに接続のウィンドウを
     返していなければ、ここで止まる）。
  4. `rate_limit_requests_per_min = 2` のルートへ 2 件 → 200、200。3 件目は HEADERS だけで 429 `Too Many Requests`。
  5. 断った後も同じ接続で次の POST が 200。
  - 断った要求は上流に届かず、`veil_proxy_http_requests_total` は 403・405・429 がそれぞれ 1。

| 木（`--features full`） | rate_limit | h2_denied |
|---|---|---|
| 修正の前（9fa7b420 + 試験だけ） | **失敗**: h2c・TLS の h2・HTTP/3 とも `[200, 429, 429, 429]`、上流に届いたのは 1 件（2 件目から 429） | **失敗**: `tls = false: /deny-ip/step1: no response before the body was sent`（10 秒待っても応答が無い） |
| 修正の全部 | ok | ok |

B-550・B-551 の試験は修正の前と後の両方で ok。

修正の全部（B-553 を含む）で回した確認（aofish の WSL、2026-12-07。どれも終了コード 0）:

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check` | ok |
| `cargo clippy --all-targets --features full -- -D warnings` | ok |
| `cargo clippy --all-targets --features full,epoll -- -D warnings` | ok |
| `cargo check --no-default-features`・`--no-default-features --features http2`・`--no-default-features --features http3`・`--features full,handler` | ok |
| `cargo clippy --all-targets --features full,mesh-istio,mesh-linkerd -- -D warnings`（`src/mesh/` は `full` に入らない） | ok |
| `cargo test --lib --features full` | 1587 passed |
| `cargo test --lib --features full,mesh-istio,mesh-linkerd` | 1649 passed |
| `cargo test --test integration_tests --features full` | 63 passed |
| `cargo test --test standalone_e2e --features full`（2 回） | 116 passed、116 passed |
| `cargo test --test standalone_e2e --features full,epoll`（2 回） | 116 passed、116 passed |
| `tools/lint/check-messages.py`・`tools/lint/check-user-docs.py` | ok |

## ホットパス

- 要求ごとの確保・ロック・アトミック・ログは増やしていない。経路の解決・設定の読み込みも増やしていない（HTTP/2 の下見は前と同じく
  設定を 1 回読み、メトリクスのパスの比較は本文の続く要求で `[prometheus] enabled` のときだけ）。
- HTTP/2 の断りは `Option<SecurityCheckResult>`（1 バイト）を計画・要求の文脈で運ぶだけ。`H2RequestCtx` は 408 → 408 バイト
  （隙間に入る）、`H2StreamPlan` は 136 → 144 バイト。
- HTTP/3 の型の大きさは [B-553](B-553-h3-cached-traffic-route-reload-skips-security.md) の「ホットパス」。
- 1 要求あたりの確保の回数（`full,alloc-stats` の release ビルド、`veil_alloc_allocs_total` の差。上流は veil の Respond。修正の前・後を
  交互に 2 巡、各 2 回の 4 回の平均と幅。aofish の WSL、2026-12-07）。HTTP/2 は `h2load`、HTTP/3 は `tests/common/http3_client.rs`
  の quinn のクライアントを 1 接続・同時 10 本で回した一時的な試験（写しの中だけで作って消した。aofish の `h2load` は HTTP/3 を話さない）。
  `/ip` は `[route.security]` の IP 制限のあるルート、`/cache` は `[route.cache]` のあるルート（当たり）:

| 負荷 | 修正の前 | 修正の後 |
|---|---|---|
| h2c GET（`/plain`） | 15.258（15.239〜15.269） | 15.250（15.240〜15.261） |
| h2c POST 1 KiB（`/ip`） | 23.097（23.029〜23.180） | 23.139（23.093〜23.179） |
| h2c POST 100 KiB（`/ip`。本文が後から届く。下見の経路） | 46.077（46.062〜46.095） | 46.081（46.055〜46.110） |
| TLS の h2 POST 100 KiB（`/ip`） | 57.547（57.454〜57.657） | 57.611（57.551〜57.673） |
| h2c gRPC POST 100 KiB（`/ip`。HTTP/1.1 の上流なので溜める経路。下見は検査しなくなった） | 29.174（29.159〜29.190） | 29.162（29.135〜29.177） |
| HTTP/3 GET（`/plain`） | 50.22（50.15〜50.31） | 50.19（50.09〜50.33） |
| HTTP/3 GET（`/ip`） | 50.22（50.19〜50.24） | 50.11（49.85〜50.22） |
| HTTP/3 GET キャッシュの当たり（`/cache`。`classify` が検査したルートを渡す経路） | 39.59（39.57〜39.63） | 39.55（39.42〜39.63） |
| HTTP/3 POST 1 KiB（`/ip`） | 60.93（60.73〜61.05） | 61.03（60.98〜61.09） |
| HTTP/3 POST 100 KiB（`/ip`） | 627.88（624.69〜630.13） | 633.07（626.68〜641.99） |
| HTTP/3 gRPC POST 1 KiB（`/ip`。HTTP/1.1 の上流なのでバッファ経路。タスクは検査し直さなくなった） | 61.10（61.01〜61.20） | 61.23（61.07〜61.38） |

  どれも幅が重なる（HTTP/3 の 100 KiB は回ごとの揺れが大きい。データグラムの数で決まる分）。HTTP/3 の値は 1 接続の確立の分を含む。

## 残り

- HTTP/2 の本文が後から届く要求の `content-length` が上限を超えるときの 413 は、この修正の外（[B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md)）。
- 確かめたのは Linux（io_uring と epoll の自己完結型 E2E）だけ。Windows・macOS・BSD、`tests/e2e_setup.sh` の E2E、スループット・
  サイクルの交互 A/B は回していない（確保の回数と型の大きさだけ）。

## 関連

- B-31（レート制限の表）・B-132（検査の順）・B-317（ストリーミングの経路の検査を下見で行う）・B-429（分割先ごとに数えていた）・
  F-257（HTTP/3 の `classify` がキャッシュを引いた要求は検査し直さない）

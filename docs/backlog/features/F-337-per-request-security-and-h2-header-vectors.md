# F-337: 要求ごとの IP 制限の作り直しと HTTP/2 の経路の解決用のヘッダの `Vec` をなくす

**状態: 実装済み・交互 A/B 待ち（2026-12-06、perf/v0120-fixed-cost-reactor。範囲を HTTP/3・拡張 CONNECT へ広げた。[F-327](F-327-proxy-wasm-path-cost.md) の調査で見つけた。Wasm に限らない。2026-11-26）**

## 現状

- `l7::check_security`（`src/l7.rs`）が要求ごとに `SecurityConfig::ip_filter()`（`src/config/net_policy.rs`）で `IpFilter` を作り直す。
  `IpFilter::from_lists` は `allowed_ips`・`denied_ips` の文字列を毎回 `CidrRange::parse` して `Vec` に集める。一覧が空なら確保は無いが、
  IP 制限を書いたルートでは要求ごとに確保と解析が走る（ホットパスの規則に反する）。
- HTTP/2 の要求は、経路の解決に渡すヘッダを要求ごとに `Vec<(&[u8], &[u8])>` へ集める（`src/proxy/h2.rs` の `h2_dispatch`・
  `h2_serve_streaming`。`h2_route_streaming_plan` は `Bytes` の組の `Vec` も作る）。HTTP/1.1 は 16 個までスタックの配列
  （`proxy::h1::handle_requests` の `raw_buf`）。

2026-11-30 にコードで確かめて足したもの:

- `CidrRange::parse` は先に `parse_ipv4` を通り、`split('.')` を `Vec<&str>` に集める。IPv6 の要素も含め、一覧の 1 要素につき要求ごとに
  1 回確保していた。照合（`IpFilter::is_allowed`）は範囲ごとにクライアントの IP の文字列を `IpAddr` に読み直していた。
- `h2_route_streaming_plan`（本文が後から届く要求の下見）は、ヘッダの 2 つの `Vec` のほかに、method・path・authority の `to_vec` 3 つと、
  共有の `Arc` の複製 3 つ（上流のグループ・セキュリティ・バッファリングの設定。F-321 の規則に反する）も要求ごとに行っていた。
- HTTP/3（`http3_server` の `classify`・`h3_route_request`）と拡張 CONNECT（HTTP/2・HTTP/3 の WebSocket。`proxy::ws_tunnel::serve`）にも
  同じヘッダの `Vec` がある。
- HTTP/1.1 は、IP 制限の無いルートでは確保しない（一覧が空なら `from_lists` は確保しない）。IP 制限の無いルートで減るのは HTTP/2・
  HTTP/3 のヘッダの `Vec` の分だけ。

## 案

1. `IpFilter` を設定のロードの時に解決し、ルート（`Route` の `#[serde(skip)]` のフィールド、F-148/F-159）か `SecurityConfig` に持つ。
   リロードは設定ごと作り直すので、要求の経路は参照だけにする。
2. HTTP/2 の経路の解決はヘッダの表（`stream.request_headers`）を直接見る形にするか、HTTP/1.1 と同じく小さな数までスタックの配列にする。

## 受け入れ条件

- IP 制限のあるルート・無いルートの両方で、1 要求の確保の回数が減る（`allocs.py`）。挙動は変えない（既存の IP 制限・経路の解決の試験）。
- HTTP/2（TLS・h2c）の交互 A/B で退行が無い（両バックエンド）。

確保の回数は `alloc-stats` のビルドの `veil_alloc_allocs_total` で数えた（`tools/api-bench/allocs.py` は API のハンドラの経路を HTTP/1.1 で
測る台本で、プロキシの経路・HTTP/2・IP 制限は測れない）。

## 実装（2026-12-06）

- IP 制限: `SecurityConfig` に `#[serde(skip)]` の `ip_filter_resolved`（`OnceLock<IpFilter>`）を足した。`ip_filter()` は最初の呼び出しで
  `IpFilter::from_lists` を 1 回だけ作って参照を返す（作り方は前のまま。B-322 の全部拒否も同じ）。`check_security` から届くのは
  `backend.security()` の `SecurityConfig` だけなので、`Route` ではなくこちらに置いた。`config::loaded::build_backend` の頭でルートの設定
  そのものに作るので、組み立てで取る写し（Backend・File の分岐・トラフィック制御の応答・CORS とレート制限の枠の写し）は作った値ごと
  写り、要求の経路は読むだけ（全ワーカーが共有する `OnceLock` を最初の要求で作ると、同時に来たワーカーが待つ）。リロードは
  `SecurityConfig` ごと作り直す。不変条件（一覧は最初に使った後で書き換えない）はコメントに書いた。
- `check_security` は `SecurityConfig::has_ip_rules`（一覧が空でないか）を先に見る。IP 制限の無いルートは長さの比較 2 つで抜け、
  `OnceLock` にも触れない。
- `IpFilter::is_allowed` はクライアントの IP の文字列を 1 回だけ `IpAddr` に読み、`is_allowed_addr` で照合する。読めない文字列は前と同じく、
  拒否リストには当たらず、許可リストがあれば拒否。
- ヘッダ: `l7::with_route_headers`（`http2`・`http3` のどちらかがあるときだけ）が、経路の解決に渡すヘッダの組を 16 個まではスタックの
  配列に並べ、超えたときだけ `Vec` にする（HTTP/1.1 の `raw_buf`〈F-202〉と同じ大きさ）。配列は `.await` を含まない区画・同期関数の
  フレームに置く（フューチャの状態に入れない）。使う所は HTTP/2 の `h2_dispatch`（同期の `h2_route_request` の中で並べ、管理 API の
  認証にも同じ配列を渡す）・`h2_serve_streaming`・`h2_route_streaming_plan`、HTTP/3 の `classify`・`h3_route_request`、拡張 CONNECT の
  `ws_tunnel::serve`。
- 下見（`h2_route_streaming_plan`）は method・path・authority・ヘッダをストリームから借り、gRPC の判定もストリームのヘッダを直接見る。
  上流のグループ・セキュリティ・バッファリングの設定は `Arc` を複製せずに借りる（F-321）。下見だけ疑似ヘッダも経路の解決に渡す
  前の挙動はそのまま写した（ほかの経路は除いている。下見と本番が別のルートを選び得るので
  [B-550](../bugs/B-550-h2-streaming-preview-matches-pseudo-header-conditions.md) に起票した）。
- 外部契約（設定キー・応答・ログ・メトリクス）は変えない。ガイドと `examples/config.toml` は直していない（`allowed_ips`・`denied_ips`
  の説明は今のままで正しい）。

### 1 要求の確保の回数

aofish（WSL、16 CPU）。HEAD（7d6580d5）と変更後を `--release --features full,alloc-stats`（epoll は `full,epoll,alloc-stats`）で
ビルドした。上流は veil の `Respond`、前段の veil は `threads = 2`・`[prometheus]`。h2load（nghttp2 1.59）で 3,000 要求の暖機の後、
20,000 要求（本文 100 KB の POST は 5,000）の前後で `veil_alloc_allocs_total` を採り、スクレイプ 1 回分（続けて 2 回採った差）を
引いた。各 2 回測り、2 回の差は 0.15 以内（表は 1 回目）。IP 制限のルートは `allowed_ips` 5 個・`denied_ips` 3 個（クライアントは許可）。

| 要求 | io_uring 前 | 後 | 差 | epoll 前 | 後 | 差 |
|---|---|---|---|---|---|---|
| h1 GET | 6.00 | 6.00 | 0 | 6.00 | 6.00 | 0 |
| h1 GET（IP 制限） | 16.00 | 6.00 | −10.0 | 16.00 | 6.00 | −10.0 |
| h1 POST 1 KB | 7.00 | 7.00 | 0 | 7.00 | 7.00 | 0 |
| h1 POST 1 KB（IP 制限） | 17.00 | 7.00 | −10.0 | 17.00 | 7.00 | −10.0 |
| h2c GET | 16.27 | 15.30 | −1.0 | 16.27 | 15.21 | −1.1 |
| h2c GET（IP 制限） | 26.24 | 15.28 | −11.0 | 26.22 | 15.19 | −11.0 |
| h2c POST 1 KB | 28.85 | 23.07 | −5.8 | 27.88 | 21.97 | −5.9 |
| h2c POST 1 KB（IP 制限） | 38.93 | 23.20 | −15.7 | 37.90 | 21.98 | −15.9 |
| h2c POST 100 KB | 52.11 | 46.03 | −6.1 | 48.70 | 42.72 | −6.0 |
| h2c POST 100 KB（IP 制限） | 62.12 | 46.12 | −16.0 | 58.71 | 42.70 | −16.0 |
| h2（TLS）GET | 16.70 | 15.72 | −1.0 | 16.60 | 15.60 | −1.0 |
| h2（TLS）GET（IP 制限） | 26.69 | 15.73 | −11.0 | 26.61 | 15.58 | −11.0 |
| h2（TLS）POST 100 KB（IP 制限） | 73.57 | 57.60 | −16.0 | 69.72 | 53.74 | −16.0 |

- IP 制限の照合 1 回で −10（一覧 8 要素の `parse_ipv4` の `Vec` 8 個と `IpFilter` の `Vec` 2 個）。IP 制限のあるルートの確保は、制限の
  無いルートと同じになった。
- HTTP/2 のヘッダの `Vec` で −1。本文が後から届いて下見を通る要求（h2load の POST はほぼ全部）は下見の写しの分 −5 が足される。
- 環境変数で前の処理に戻せる一時的なビルド（コミットしない）でも同じ数になった（戻すと前の数、戻さないと後の数）。
- HTTP/3 は数えていない（aofish の h2load は QUIC を話さない。QUIC に対応した h2load〈`tools/perf/h2load-http3`〉か `tools/perf/h3load` が要る）。

### 試験

- 単体: `config::net_policy`（1 回だけ読む照合が範囲ごとに読み直す前の形と同じ結果になる〈読めない文字列・空・射影・CIDR の境界・
  B-322 の全部拒否を含む表〉、`ip_filter()` は 1 回だけ作って同じものを返し、`clone` は作った値ごと写る）、`l7`（16 個を超えたときも
  並びが保たれる・IP の許可と拒否）、`config::loaded`（組み立てで Backend・フォルトの応答・File の分岐の写しが作った値を持つ）。
- 自己完結型 E2E: `matrix_tests` に「IP restriction (allowed_ips / denied_ips)」の行を足した（`denied_ips` に当たる・`allowed_ips` に
  無い・`allowed_ips` にある〈射影の表記〉ルート × GET・POST。HTTP/2 は HEADERS と本文を分けて送る POST で下見も通す。拒否した要求は
  上流に届かず、許可した POST は本文が全部届く）。h1・h1tls・h2c・h2tls・h3 の全部で通る（io_uring・epoll）。変更前のコードに
  試験だけを当てても全部通る（挙動が同じ）。
- aofish で通したもの: `cargo fmt --all -- --check`、clippy（`--all-targets`、`full` と `full,epoll`、`-D warnings`）、`cargo check`
  （`--no-default-features`、`--no-default-features --features http2`・`http3`、`full`、`full,epoll`）、`cargo test --lib --features full`
  （1,578 件）、`cargo test --test integration_tests --features full`（63 件）、`cargo test --test standalone_e2e`（`full`・`full,epoll`
  とも 103 件）。

### 残り

- HTTP/2（TLS・h2c）と HTTP/1.1 の交互 A/B（同じバイナリ、両バックエンド、IP 制限あり・なし）。
- HTTP/3 の確保の数え。
- `tests/e2e_setup.sh` の E2E、`-Zprint-type-sizes` でのフューチャの大きさの確かめ、Linux 以外の OS（プラットフォームに依るコードには
  触れていない）は回していない。

## 関連

- [F-327](F-327-proxy-wasm-path-cost.md)（調査で見つけた）・[B-550](../bugs/B-550-h2-streaming-preview-matches-pseudo-header-conditions.md)（この作業で見つけた）・B-322（許可リストが 1 つも読めないときは全部拒否）・F-202（HTTP/1.1 の
  `raw_buf`）・F-321（要求ごとのルートの値はワーカーの表から借りる）

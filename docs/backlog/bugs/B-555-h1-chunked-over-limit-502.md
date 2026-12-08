# B-555: HTTP/1.1 の chunked の要求本文が `max_chunked_body_size` を超えると、413 でなく 502 を返す

**状態: 修正済み（2026-12-07、fix/v0120-b555。[B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md) の 3 つのプロトコルの比較で見つけた。修正の前の木で、平文・応答の圧縮・`buffering = "full"`・TLS の上流のルートで 502 になることを自己完結型 E2E で確かめた）**

## 事象

- HTTP/1.1 の上流への Proxy のルート（Wasm の本文の段・ハンドラでない普通の中継）で、`Transfer-Encoding: chunked` の要求本文が
  `max_chunked_body_size` を超えると、veil は 502 `Bad Gateway`（本文は空、`Connection: close`）を返す。上流は要求の見出しと
  途中までの本文を受けて接続を切られる。メトリクス・アクセスログ・Proxy-Wasm の `on_log` には 502 で 1 回載る。
- 本文が見出しと一緒に届いた（1 回の読み取りに入った）ときは、上限を超えていても本文の全部（終端のチャンクまで）が上流へ
  届いてから 502 になる（上流はその要求を処理し得る。修正の前の木で一時的な調べの試験を回して、4 つのルートとも上流が
  1200 バイトの本文を終端まで受けたことを確かめた。本文を後から送ったときは、上流は本文を終端まで受けない）。
- 確かめた: aofish の WSL、`max_chunked_body_size = 1000` のルートへ 600 バイトのチャンクを 2 回送る（2026-12-07。B-554 の調べと、
  この修正の試験を修正の前の木で回した結果）。v0.11.0 も同じ作り。
- ほかの経路は 413: HTTP/1.1 の Wasm の本文の段・ハンドラ・h2c の上流（`read_h2c_request_body`）、HTTP/2・HTTP/3 の
  宣言の無い本文（転送の途中で上限を超えたら 413）。`docs/guide/routing.md` の Check order は本文の上限を 413 と書く。

## 原因

- `src/proxy/transfer.rs` の `transfer_chunked_body` は上限を超えると `ChunkedTransferResult::SizeLimitExceeded` を返すが、
  呼び出し側（`src/proxy/buffered.rs`・`src/proxy/compress.rs`・`src/proxy/https.rs`）はほかの失敗と同じく `None` にし、
  `src/proxy/forward.rs` が `None` を 502 にする。
- 呼び出し側は見出しと一緒に読めた本文（`initial_body`）を、`transfer_chunked_body` が上限を見る前に上流へ書いていた。

## 修正

- `src/proxy/transfer.rs`:
  - `transfer_chunked_body` が `initial_body` をデコーダに通してから上流へ送る（呼び出し側は送らない）。上限を超える本文・
    フレーミングの不正な本文は、見出しと一緒に届いた分も上流へ送らない。受け付ける本文で送るバイト列・確保
    （`initial_body.to_vec()` 1 回）・書き込みの回数は以前の呼び出し側と同じ。
  - 新しい関数 `reply_chunked_too_large`: `ERR_MSG_REQUEST_TOO_LARGE`（`[route.security]` の 413 と同じ。本文は空、
    `Connection: close`）を書き、`lingering_drain_before_close` で送信中の本文を上限付き（無通信 200ms・全体 2 秒）で読み捨てて
    から閉じる（B-102。`Content-Length` の要求の早い 413 と同じ）。残りの本文は上流へ送らない。戻り値は中継の関数の形
    `(413, 0, false, true)`（上流の接続はキープアライブにしない＝プールへ戻さず捨てる。クライアントの接続は閉じる）。
- `src/proxy/buffered.rs`（`buffering = "full"` 等の溜める経路）・`src/proxy/compress.rs`（平文の上流の普通の中継。応答の圧縮の
  有無に関わらず chunked の要求はここを通る）・`src/proxy/https.rs`（TLS の上流）: chunked の要求は `initial_body` を先に送らず、
  `SizeLimitExceeded` を `Some(reply_chunked_too_large(..))` にする。`Failed`・`Invalid` は従来どおり `None`（502）。
- `src/proxy/forward.rs`: h2c の上流（`read_h2c_request_body`）は以前から 413・400 を返していたが、本文の途中で打ち切っても
  読み捨てずに閉じていた。同じく `lingering_drain_before_close` を通す。

ほかの経路: `transfer_chunked_body` を呼ぶのは上の 3 つだけ。平文の上流の splice の経路は chunked の要求を通らない
（`!is_chunked` のときだけ）。`proxy_h1_via_https_h2`（ALPN で h2 を選んだ TLS の上流）は本文の揃った `Content-Length` の要求だけ。
h2c の上流は `h1::read_full_request_body` が本文を読み切ってから送る（上限を超えれば 413）。

- 応答の見出しをクライアントへ送った後に上限を超えることは、この 3 つの経路では起きない（HTTP/1.1 の上流へは本文を送り終えて
  から応答を読む。上流の 1xx は読み捨てる〈B-11〉）。設計の「応答の見出しを送った後なら今の打ち切りのまま」に当たる枝は無い。
- 再送されない: 上流のプール接続の再送（F-177）は `!is_chunked` の要求だけ。
- アクセスログ・メトリクス・Proxy-Wasm の `on_log` は、中継の関数の戻り値の状態コードを記録する `src/proxy/h1.rs` の既存の経路で
  413 を 1 回記録する。
- サーキットブレーカ・異常検知（`upstream_group.record_request`）は `status < 500` を成功と数えるので、この 413 は上流の失敗に
  数えない（以前は 502 を上流の失敗に数えていた。上限を超える本文を送るクライアントが上流のサーキットを開けられた）。

## 確認

自己完結型 E2E `route_preview_tests::b555_h1_chunked_body_over_the_limit_gets_413` を `tests/standalone/route_preview_tests.rs` に
足した（unix に限らない）。上限 1000 バイトの 4 つのルート（平文の上流 `/plain/*`・応答の圧縮 `/gz/*`〈`Accept-Encoding: gzip`〉・
`buffering = "full"` の `/buf/*`・TLS の上流 `/tls/*`）へ、HTTP/1.1 の chunked の POST を送る:

- 600 バイトのチャンク 2 つと終端を、見出しと一緒に 1 回で送る（over-now）・見出しの後から 50ms ずつ空けて送る（over-later）
  → 413、`Connection: close`、本文は空、応答は 1 つ、クライアントは接続の終わりまで読める（リセットされない）。上流は本文の
  全部を受けない（見出しと途中までを受けて切られるか、何も受けない）。
- 500 バイトのチャンク 2 つ（上限ちょうど）→ 200、上流は 1000 バイトを全部受ける。
- メトリクスの 413 は 8（断った要求ごとに 1）、502 は 0。アクセスログ（JSON）の断った要求の行はそれぞれ 1 つで `"status":413`。

TLS の上流の試験のため、`tests/standalone/parity.rs` に `spawn_recording_tls_upstream`（rcgen の自己署名の証明書で TLS を受け、
受けた要求を記録する上流）を足した（平文の `spawn_recording_upstream` と接続ごとの処理を共有する）。

| 木（`--features full`、aofish の WSL） | `b555_h1_chunked_body_over_the_limit_gets_413` |
|---|---|
| 修正の前（2ec494e0 + 試験だけ） | **失敗**: `/plain/over-now` が `left: 502, right: 413` |
| 修正の後 | ok |

この段（B-555 だけ）の木を aofish の WSL（16 CPU）で回した:

| コマンド | 結果 |
|---|---|
| `cargo clippy --all-targets --features full -- -D warnings` | ok |
| `cargo check --no-default-features`（`--features http2`・`--features http3` も） | ok |
| `cargo test --lib --features full` | 1602 passed |
| `cargo fmt --all -- --check` | 試験の整形を直した（コードの変更は無し） |

3 つの修正（B-555・B-556・B-557）を全部当てた木を aofish の WSL（16 CPU）で回した（2026-12-07〜08）:

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check` | ok |
| `cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`） | ok |
| `cargo check`（`--no-default-features`・`--no-default-features --features http2`・`--no-default-features --features http3`・`--features full,handler`） | ok |
| `RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --no-default-features --features full,api` | 元の 2ec494e0 にある `CacheConfig::store` の非公開の項目へのリンクのエラーだけ（main の 5ed5adf3 で直したもの）。その 1 行を足すと ok（足した 2ec494e0 だけでも ok） |
| `cargo test --doc --no-default-features --features full,api` | 8 passed（10 ignored） |
| `cargo test --lib --features full` | 1605 passed |
| `cargo test --test integration_tests --features full` | 63 passed |
| `cargo test --test proxy_wasm_conformance --features full` | 24 passed |
| `cargo test --test standalone_e2e --features full`（2 回） | 134 passed・134 passed |
| `cargo test --test standalone_e2e --features full,epoll`（2 回） | 134 passed・134 passed |
| `tools/lint/check-messages.py`・`tools/lint/check-user-docs.py`・変えた文書のリンクの検査 | ok |

確かめていないもの: Windows・macOS・BSD、`tests/e2e_setup.sh` の E2E。

## 直していないもの

- gRPC の要求の `content-length` が `MAX_GRPC_BODY_SIZE` を超えるときの 413（`src/proxy/forward.rs`）は、読み捨てずに閉じる。
- メッシュ（`src/mesh/http1.rs`）は上限を超える chunked の本文を 400 にする（B-369 の作り）。

## ホットパス

- 受け付ける要求の経路は変わらない（`initial_body` を送る箇所が呼び出し側から `transfer_chunked_body` へ移っただけで、送るバイト・
  確保・syscall の数は同じ）。413 を返す枝は上限を超えた要求だけが通る。

## 関連

- [B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md)・[B-557](B-557-h1-security-rejections-not-logged.md)・B-102（未読の
  まま閉じない）・B-277（途中で切れた本文に終端を送らない）・F-177（再送）・F-236（chunked の厳格な解析）

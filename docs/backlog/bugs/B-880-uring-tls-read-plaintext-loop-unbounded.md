# B-880: 平文の出ない TLS のレコードを送り続ける相手が、io_uring のワーカーを 1 回の poll に留められる

**状態: 直した（2026-12-23）**。優先度 **P1**（セキュリティ。認証なしで届く）。

## 事象と範囲

- ユーザー空間の TLS（rustls。既定）の読み `read_plaintext`（`src/ktls_rustls.rs`・`src/simple_tls.rs`）は、平文が出るまで
  「生の `read(2)` → rustls へ渡す」を回り、待つのは `WouldBlock` の時だけだった。平文の出ないレコード（KeyUpdate と空の
  データの交互。互いに rustls の回数の制限を戻す）が途切れずに届く間、io_uring のビルドではタスクが 1 度も `Pending` を返さず、
  同じワーカーのほかの接続・accept・タイマーが止まる。握手だけで（認証なしで）送れる。
- reactor の `read`・`read_ready` は、生の読みごとに `CoopTick` を数えるので戻る（B-816）。1 回だけ poll して終える `try_read`
  （上流の HTTP/2 の書き込みを待つ間の読み）は、両方のランタイムで上限が無かった。
- 試験で再現した（下の「直す前」）。

## 穴の一覧

平文の出ないレコードが途切れずに届く時に、1 回の poll の中で行う生の読み（16 KiB）の回数。「サーバ」は `KtlsServerStream`・
`SimpleTlsServerStream`、「クライアント」は `KtlsClientStream`・`SimpleTlsClientStream`。2 つのファイルの形は同じ。

| 読み | 側 | io_uring: 前 → 後 | reactor: 前 → 後 | 実行器への戻り方 |
|---|---|---|---|---|
| `read`（`READ_WAIT`） | 両方 | **無制限 → 1** | 16（`CoopTick`）→ 同じ | io_uring: 満杯の読みの後は `yield_now`、短い読みの後は可読の待ち（POLL_ADD）。reactor: 予算 |
| `read_ready`（`READ_READY`） | 両方 | **無制限 → 4** | 16（`CoopTick`）→ 同じ | io_uring: `WouldBlock` で戻り、呼び出し側の可読の待ち（POLL_ADD は最初の poll で終わらない） |
| `try_read`（`READ_TRY`） | クライアント | **無制限 → 4** | **無制限 → 4** | 呼び出し側（`upstream_mux` の `attend`）は 4 回の `try_read` で自分を起こして `Pending`（= 生の読み 16 回） |
| `read_now`（`READ_STEP`） | サーバ | 4（B-774）→ 同じ | 同じ | L4 の `read_tls`: io_uring は可読の待ち、reactor は `CoopTick` |
| `fill_plaintext_nonblocking` | 両方 | 4（B-865）→ 同じ | 同じ | メッシュの `relay`: 同上 |
| kTLS・平文 | 両方 | 1 | 16（予算） | `ControlRecord::Skipped` の `continue` も、毎周 `inner.read` を待つ。kTLS の `try_read` は 1 回 |

待たない読みの呼び出し側:

| 呼び出し側 | `WouldBlock` の後 |
|---|---|
| HTTP/2 のサーバ（`proxy::h2` の輪 → `fill_read_buf_ready`） | `h2_select_readable_*` へ戻る（io_uring は新しい POLL_ADD で必ず戻る。reactor は次の `read_ready` の `CoopTick`） |
| 上流の HTTP/2 のアクター（`run_actor`・`read_out`） | `wait_for_work`（同上） |
| 書き込みを待つ間（`WriteWatch::attend` → `try_read`） | 1 回の呼び出しを 16 KiB 以上と数え、64 KiB で自分を起こして戻る。`CoopTick` は要らない |
| `proxy::detect`・`mesh::upstream` | 中の接続へ渡すだけ |

`read` を呼ぶ側（HTTP/1.1 の要求・本文・読み捨て、HTTP/2 のプリフェース、WebSocket、API など）は `read` の中で戻る。
握手の輪（`read_handshake_bytes` など）は、rustls が握手の 1 つのメッセージを 64 KiB まで・CCS を 2 つまでに抑え、空の握手の
レコードを断るので、読みの量に上限が在る（コードの読みだけ）。

## 直し

- `read`（io_uring だけ）: 生の読みを渡しても平文が出なかったとき、読みが満杯（16 KiB = 続きが在り得る）なら、次の生の読みの前に
  `yield_now` で 1 回譲る。短い読みなら受信の列を読み切ったので、そのまま可読の待ちへ入る（空振りの `read(2)` をしない。待ちは
  必ず実行器へ戻る）。最初の形はどちらでも譲り、細切れに届く 16 KiB のレコード（1,460 バイト刻み）で 1 レコードに最大約 11 回
  譲っていた（見直しの指摘）。close_notify が同じ読みで届いていたら、可読を待たずに輪の先頭へ戻って EOF を返す（B-691）。
- 待たない読み（`READ_TRY`。io_uring の `read_ready` も同じ実体）: 平文の出ない生の読みを `FILL_READS`（4）回で止め、
  `WouldBlock` の腕（KeyUpdate への返事を書いて `WouldBlock`）へ進む。
- 回数は、受信のスクラッチを借りる同期のクロージャの中に置いた。`read_plaintext` は全部の `MODE` で 1 つの `async fn` なので、本体に
  置くと `read` のフューチャにも残る（B-774 と同じ理由）。
- 上限の回の読みで close_notify が届いていたら、`WouldBlock` でなく EOF を返す。ソケットは空なので、戻って可読を待つと、相手が
  TCP を閉じるまで気付かない（B-691）。
- `READ_STEP`（L4）とはまとめていない。`src/l4/tls_relay.rs` の製品のコードがこの作業の範囲の外だった。`read_now` は `READ_TRY` と同じ
  意味になったので、後で `RelayClient::read_step` と `READ_STEP` を消せる。

### 平文が出た読みに足した命令（コードの行で数えた。計測はしていない）

| 読み | 足したもの（生の読み 1 回ごと） |
|---|---|
| io_uring の `read` | `drained_buffer` が空かの読み込みと分岐 1 つ |
| `READ_TRY`（io_uring の `read_ready`、両方の `try_read`） | 空かの読み込みと分岐 1 つ、回数の初期化 1 つ。サーバの側は、close_notify の印の書き込み先が捨てる変数から局所の変数に替わった |
| reactor の `read`・`read_ready`、L4 の `READ_STEP`、kTLS・平文 | なし（`MODE` の定数で消える） |

io_uring の `read` で平文が出なかったときは、読みの長さと close_notify の比べが足され、短い読みでは空振りの `read(2)` が 1 回減る
（生の読み → 空振り → POLL_ADD が、生の読み → POLL_ADD になる）。正規の通信で譲るのは、満杯の読みで平文が出なかったとき（最大の
レコードは 16 KiB の読み 1 回より大きいので、受信の列が埋まっている大きい本文の最初の読みなど）だけ。`yield_now` は、積まれた SQE が
在ればそこで提出する。待たない読みと reactor の空振りは変えていない（F-404）。

## 試験

`src/pool.rs` の `b880_read_without_plaintext_tests`。約 96 KiB の平文の出ないレコードと `end` を先に書き終え、読み終えた量を
`FIONREAD` で見る（実時間・スレッドに頼らない。量に限りが在るのでハングしない）。`ktls` の有無で 2 つのファイルの両方を通る。

| 試験 | 見るもの |
|---|---|
| `b880_{server,client}_read_lets_the_neighbor_run` | `read` が `end` を返す前に、隣のタスクが 64 KiB 以内で走る |
| `b880_{server,client}_read_ready_lets_the_neighbor_run` | `read_ready` と可読の待ちの輪で、同じこと |
| `b880_try_read_caps_reads_without_plaintext` | 1 回の `try_read` は 64 KiB まで。続きは失われない |
| `b880_{server,client}_close_notify_at_the_read_cap_is_eof` | 上限ちょうどの読みで届いた close_notify が EOF になる。reactor の `read_ready` は上限を通らない（`READ_READY` = 1）ので、上限の確かめになるのは io_uring だけ |
| `b880_{server,client}_short_read_waits_for_readable`（io_uring だけ） | レコードの途中までの短い読みの後、最初の poll の生の読みは 1 回で、自分を起こさずに（= 譲らずに）待つ。残りが届いて読み終えるまでの生の読みは 2 回 |

生の読みの回数は、試験のときだけ `with_rx_scratch` が数える（待つ読みでは 1 回の生の読みにつき 1 回呼ぶ）。

空のデータのレコードを作る暗号の包み（`EmptyRecords`）は、L4 の試験から `pool::idle_tls_test_util` へ移した（両側で使う）。

## 確かめ（dev-check）

| 何を | 番号 | 結果 |
|---|---|---|
| 直す前（`full`。直しだけを外した枝 `probe/b880-mut-before`） | 51239521575 | 赤 5 件: `read`・`read_ready` の 4 件は「the neighbor did not run within 65536 bytes (ran after None of 98368)」、`try_read` は「98368 bytes were read in one call」 |
| 直す前（`full,epoll`。試験だけの木） | 51238953865 | 赤 1 件（`try_read`）。`read`・`read_ready` は緑（B-816） |
| 直す前（`http2` だけ = `simple_tls`。試験だけの木） | 51238958741 | 赤 5 件（`full` と同じ 5 件） |
| 直した後（見直しの前の形。下の「見直し」の行までは同じ） × 20（`full`・`full,epoll`） | 51239553600・51239517006 | 緑（`b880_`・`b865_`・`b774_`・`b769_`、epoll は `b816_` も） |
| 直した後 × 20（`http2` だけ = `simple_tls`） | 51241098006 | 緑 |
| 変異: `yield_now` を外す | 51239835311 | 赤 2 件（`read` だけ） |
| 変異: 待たない読みの上限を外す | 51240119350 | 赤 3 件（`read_ready`・`try_read`） |
| 変異: 上限の読みの close_notify を見ない（サーバ） | 51240124749 | 赤 1 件（「the close_notify was missed」） |
| 単体の全部（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`） | 51240529876・51240535396・51241384072 | 緑 |
| 自己完結型 E2E の全部（`full`・`full,epoll`） | 51241389049・51241458053 | 緑 |
| clippy（`full`・`full,epoll`・1.96.0 の `full`・feature なし）、doc | 51240540774・51240808695・51240931726・51241908575・51242144099 | 緑 |
| feature の組（`handler,http3`・`http2`。フィルタなし） | 51244571437・51244576328 | 緑 |
| macOS の単体の全部（`full-macos`。`b880_` の 7 件を含む） | 51242540504 | 緑 |
| Windows の単体・clippy（`full-windows`。`b880_` は unix だけなので、既存の試験とコンパイルだけ） | 51242544863・51243684348 | 緑 |
| macOS の clippy（`full-macos`） | 51245081388 | 緑 |
| **見直しの手直しの後**（短い読みは可読を待つ） × 20（`full`・`full,epoll`・`http2` だけ） | 51246996263・51247001045・51247704983 | 緑（`full` は `b691_` も） |
| 同: 単体の全部（`full`）・自己完結型 E2E の全部（`full`） | 51247292615・51247418634 | 緑 |
| 同: clippy（`full`・`full,epoll`・1.96.0 の `full`） | 51247033138・51247414249・51247700409 | 緑 |
| 同: 変異（短い読みの腕を外す = 前の形） | 51247005846 | 赤 2 件（`short_read` の 2 本。自分を起こした回数が 1、期待は 0） |
| 同: 変異（短い読みで close_notify を見ない） | 51247952532 | 赤（`b691_` の、TCP を閉じない close_notify の試験） |
| 同: macOS（clippy・単体の全部） | 51247974281・51248244682 | 起動だけ（結果は親が見る） |

## 確かめていないこと・残り

- 攻撃に要る帯域は計測していない。
- 性能（命令数の A/B）・BSD・aarch64 の実機・kTLS の接続（コードの読みだけ）。
- 本物の接続での E2E は足していない（起票の案。`tests/standalone/` で、握手した A が流し続ける間の B の要求の待ちを見る）。
- HTTP/3 の下流から HTTPS の上流への読み（`src/http3_stream.rs` の `TlsBackend::read_into`）は、別の実装で同じ輪を持ち、
  両方のランタイムで上限も予算も無い（送れるのは上流だけ。直していない。B-881）。

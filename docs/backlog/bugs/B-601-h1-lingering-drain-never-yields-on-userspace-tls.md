# B-601: 閉じる前の読み捨て（`lingering_drain_before_close`）が、データが届き続ける間ワーカーを譲らない

**状態: 修正済み（2026-12-09、fix/v0120-b600-h1-followups）**

（2026-12-09 に B-590〜B-593 の見直しで見つけた。コードの読みと自己完結型 E2E で確かめた）

## 事象

- `lingering_drain_before_close`（`src/proxy/h1.rs`）は、「読み取りが 200ms 来ない」か「全体で 2 秒」になるまで読み続ける。
  読んだバイト数の上限は無く、途中で実行器へ戻る箇所も無かった（`detect.rs` の読み捨ては 64KiB の上限を持つ）。
- ユーザー空間の TLS（`ktls_enabled = false` が既定。`TlsMode::Rustls`）のストリームの `read` は、`raw_read`（非ブロッキングの
  `read(2)`）と rustls の復号を同期に回し、`EWOULDBLOCK` のときだけ `readable()` を待つ（`src/ktls_rustls.rs` の
  `KtlsServerStream` の `read`、`src/simple_tls.rs` の `SimpleTlsServerStream` の `read`）。`timeout` は、中のフューチャがすぐ
  終われば中断しない（`src/runtime/uring/timer.rs` の `timeout` はタイマーを最初の poll で終わらなかったときに作る）。
- そのため、受信の列を空にさせない速さで送り続ける相手に対して、この繰り返しは最長 2 秒、ワーカーのスレッドを手放さなかった。
  その間、同じワーカーのほかの接続は進まず、io_uring の完了も刈り取られない。下の試験で再現した（ループバック・小さな TLS の
  レコード）。
- 入口: 断って閉じる経路の全部（431・414・413・400・404 と、B-600・B-599 で足した閉じる経路）。
- 平文・kTLS の接続は当たらない（io_uring は読み取りごとに完了を待つ。reactor の `ReadFuture` は `COOP_BUDGET` で譲る）。

## 起票の案の誤り

- 「`yield_now` で実行器へ戻る」は io_uring の実行器では足りない。`yield_now`（`src/runtime/uring/executor.rs`）は自分を
  準備のできたタスクの列へ戻すだけで、`run_ready_tasks` は列が空になるまで回り、`wait_for_completions`（完了の刈り取り・
  タイマーの満了）へ進まない。読み捨てるタスクが自分を起こし続けると、ほかの接続の完了は刈り取られない（`SUBMIT_INTERVAL` ごとの
  `flush_sqes` は提出だけ）。期限 0 の `sleep` はタイマーに登録して park を通る（io_uring は期限 0 の `IORING_OP_TIMEOUT` を
  積んですぐ戻り、完了を刈り取ってからタイマーを満了させる。reactor は待ち時間 0 で poller を見る）。
- 「読むバイト数にも上限を付ける」は付けなかった（下の「修正」）。

## 修正

- `lingering_drain_before_close` は、データを読めた周回ごとに `crate::runtime::time::sleep(Duration::ZERO)` を待つ
  （実行器を 1 周させる）。全体の 2 秒・無通信の 200ms の上限はそのまま。
- バイト数の上限は付けない。理由:
  - 費用は時間の上限（2 秒）で決まっている。譲るようにしたので、読み捨ての 2 秒はワーカーを独り占めしない。送られた分だけ
    復号の費用が掛かるのは、受け付けた要求の本文を上流へ中継するときと同じ。
  - 小さな上限は、正しく断られたクライアントの応答を RST で消す（B-580 の試験は 10 MiB + 1 バイトの本文を送り、413 を
    最後まで読めることを確かめている）。上限で閉じれば、その分だけ B-102・B-580・B-592 の修正を戻すことになる。
  - 接続を張り直せば同じ費用を何度でも払わせられるのは、上限があっても同じ。
- 平文の接続（io_uring）では、読めた周回ごとに park が 1 回増える（`IORING_OP_TIMEOUT` の SQE が 1 つ）。断って閉じる枝の中だけ。

### ほかの読み取りの繰り返し（`src/proxy/`・`src/http_utils.rs` で `ServerTls` から読むもの）

どれも同じく、ユーザー空間の TLS ではデータが届き続ける間は譲らないが、読む量に上限があるので、止まる時間は上限の分の復号に
限られる。受け付けた要求の経路にあるので、周回ごとに park を足さない（変えていない）。

| 関数 | 読む量の上限 |
|---|---|
| `drain_request_body`（`h1.rs`。本文を読まないルートの応答の前の読み捨て） | `MAX_BODY_SIZE`（10 MiB。`Content-Length` は見出しの段で 10 MiB を超えると断る。chunked はデコーダの上限） |
| `read_full_request_body`（`h1.rs`。Proxy-Wasm の本文の段・ハンドラ） | ルートの `max_request_body_size`・`max_chunked_body_size` |
| `pump_api_body`・`pump_api_chunked_body`（`h1.rs`。ハンドラへ本文を流す。API ライブラリだけ） | ハンドラの設定の上限（ストリーミングで受けるハンドラは大きさを見ない）。ハンドラへのチャネルが詰まれば待つ |
| `read_h2c_request_body`（`forward.rs`。h2c の上流） | ルートの上限・gRPC は 1 MiB |
| 要求の見出しの読み取り（`handle_requests`） | `MAX_HEADER_SIZE`（8 KiB）と空行の上限 |
| 本文の中継（`transfer_exact_bytes`・`transfer_chunked_body` 等） | ルートの `max_request_body_size`・`max_chunked_body_size`。平文の上流へは書くたびに完了を待つ（io_uring） |
| `detect.rs` の読み捨て（`reject_plain_http1` 等） | 平文の `TcpStream`（読み取りごとに完了を待つ）。64 KiB・500ms |

ユーザー空間の TLS の読み取りが譲らないこと自体（小さなレコードで復号の費用を上げると、上限までの読み取りでも長く止まる）は、
この票では直していない（ストリームの `read` に予算を足すのは、全部の TLS の読み取りの経路を変える）。見つけたこととして報告する。

## 確認

自己完結型 E2E `b601_h1_lingering_drain_lets_the_worker_serve_other_connections`（`tests/standalone/route_preview_tests.rs`）。
`threads = 1`。接続 A（TLS、`max_fragment_size = 32`＝平文 27 バイトのレコード）は、ハンドシェイクの後に見出しと本文 24 MiB の
暗号文を先に作っておき、見出し（`Content-Length` が veil 全体の本文の上限を超える）を送って 413 を読んでから、本文の暗号文を書くだけの
スレッドで送り続ける（送り手は暗号化しないので、veil の復号より速い）。200ms 後に接続 B（TLS）の要求の時間を測る。B が 700ms より
速く答えられ、A が 5 秒より前に閉じられる（読み捨ての上限 2 秒は変わらない）ことを確かめる。

B の時間（無負荷の B は 4〜6ms）と、A が閉じられるまでの時間（413 を読んでから）。aofish の WSL、debug ビルド、2026-12-09。

| 木 | io_uring（`--features full`） | epoll（`--features full,epoll`） |
|---|---|---|
| 修正の前（9af480df + B-600 + 試験。読み捨ての変更だけを戻す） | **失敗**: B 1.57 秒。A 1.98 秒 | **失敗**: B 1.54 秒（試験の前の版。A の閉じた時刻は測っていない） |
| 修正の後 | ok: B 5.3ms。A 2.17 秒 | ok: B 4.7ms。A 1.94 秒 |

どちらのバックエンドでも、修正の前は B が読み捨ての終わりまで待った。A が閉じられる時刻（約 2 秒）は修正の前後で変わらない。
修正の後の木で `cargo test --test standalone_e2e --features full -- b555 b557 b579 b580 b590 b591 b592 b593 b600 b601` も 12 passed。

ループバックでは、送り手が書くだけ（暗号化しない）なので、veil の復号より速く届き続ける。実際の網でこの状態を作るには、相手の送る
速さが veil の 1 コアの復号より速い必要がある（小さなレコードで復号の費用を上げると届きやすい）。

## ホットパス

受け付ける要求の経路は変わらない。足した `await` は、断って閉じる枝の読み捨ての中だけ。

## 関連

- B-102（閉じる前の読み捨て）・B-555・B-580・B-592・B-593（入口を足した修正）・B-332（reactor の `COOP_BUDGET`）・B-599・B-600

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。

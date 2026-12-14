# B-586: HTTP/2・HTTP/3 の、中継の途中で本文が上限を超えたときの 413 がアクセスログとメトリクスに載らない

**状態: 修正済み（2026-12-08、fix/v0120-b579-h1-logging）**

（2026-12-08。B-557 の「残り」。HTTP/2 を直した。HTTP/3 は前提が違っていてここでは直していない〈下の「HTTP/3」〉。
[B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md) で直した。修正の前の木で、HTTP/2 の 413 がアクセスログに載らないことを
自己完結型 E2E で確かめた）

## 事象

[B-557](B-557-h1-security-rejections-not-logged.md) の「直していないもの」の続き。

- HTTP/2: 宣言の無い本文が中継の途中で `max_request_body_size` を超えると、メインループが `h2_send_too_large`
  （`src/proxy/h2.rs:1015`。B-554）で 413 を返す。メインループの `H2ActiveStream`（`:592`）は応答のチャネル・本文の受け渡し・
  フロー制御の状態だけを持ち、アクセスログに要る method・`:authority`・`:path`・User-Agent・開始の時刻は要求のタスク
  （`H2RequestCtx`）が持つ。タスクは本文のチャネルを切られると状態 0 で終わり、`status != 0` のときだけの `log_access`
  （`:1582`）が呼ばれない。
- HTTP/3: 本文を待たずに中継する要求の 413 はメインループの `send_simple_h3_error(.., 413)`
  （`src/http3_server/streaming.rs:364`。`ProxyStream::req_too_large`〈`mod.rs:897`〉）で、同じく要求の情報を持たない。

どちらもこの修正の前から記録していない（`docs/guide/observability.md` に書いてある）。

## 案（B-557 の報告から）

- (a) ストリームごとのチャネルの共有の状態（HTTP/2 は `stream_channel::Shared`、HTTP/3 は `http3_stream` のチャネル）に「メインループが
  413 を返した」印を 1 つ置き、要求のタスクの終わりで状態 0 なら印を見て 413 で `log_access` を呼ぶ。確保は増えず、要求ごとの
  状態が 1 つ増える。
- (b) メインループの構造体に要求の情報（method・path 等）の写しを持たせる（要求ごとの写しが増える。ホットパスの規則に反する
  ので (a) を優先する）。
- 試験: B-557 の `b557_h1_refusals_are_logged_once` と同じ形で、HTTP/2・HTTP/3 の 413 が 1 回数えられること。

(a) に決めて HTTP/2 を直した。

## 原因

- HTTP/2: メインループ（`src/proxy/h2.rs:290`〜、c010abca）は `h2_send_too_large`（`:1015`）で 413 を送ってからストリームを表から除き、
  本文のチャネルの送信端を `finish` せずに捨てる。要求のタスク（`h2_serve_streaming` → `h2_run_streaming_upload`・
  `h2_relay_h2_streaming`）は本文が切れたのを見て状態 0（クライアントが去ったのと同じ）で終わり、タスクの終わりの
  `if status != 0 { log_access(..) }`（`:1581`）は何も記録しない。メインループは 413 を送ったことをタスクへ伝えていなかった。
- HTTP/3: チケットの前提（要求のタスクは要求の情報を持ち、状態 0 で終わるので記録しない）が違っていた。本文を待たずに中継する
  Proxy の要求（`Decision::Stream`）の上流のタスク（`src/http3_stream.rs` の `backend_task`）は `log_access` を一度も呼ばず、
  `BackendTaskParams` は要求の method・`:authority`・`:path`・User-Agent を持たない。この経路は 413 だけでなく、成功の応答も含めて
  何も記録しない（[B-579](B-579-h1-400-404-ws502-not-in-access-log.md) の HTTP/3 の節。aofish の WSL で、HTTP/3 の GET の 200 と
  宣言の無い本文の 413 がアクセスログにも `veil_proxy_http_requests_total` にも載らないことを確かめた）。

## 修正（HTTP/2）

- `src/stream_channel.rs`: チャネルの共有の状態 `Shared` に `answered_status: u16`（0 = 応えていない）と `answered_len: u16` を足した。
  受信端の `Receiver::set_answered(status, body_len)` で記し、送信端の `Sender::answered()` で読む（受信端を捨てた後も、共有の状態は
  送信端が持つので読める）。確保・アトミックは無い。u16 2 つは bool 3 つの後ろの詰め物に収まり、`Shared<Bytes>` は 80 バイト、
  `RefCell<Shared<Bytes>>` は 88 バイトのまま（aofish の WSL・x86_64 で、修正の前と後に `size_of` を出して確かめた。一時的な試験）。
- `src/proxy/h2.rs` の `h2_send_too_large`: 413 の HEADERS と本文を書き出した（`flush_write_buf` が成功した）後に、応答のチャネルの
  受信端（`H2ActiveStream::resp_rx`）へ `set_answered(413, 積めた本文の長さ)` を記す。本文を積み切れずに
  `RST_STREAM(ENHANCE_YOUR_CALM)` で打ち切るときも、クライアントが受けたステータスは 413 なので記す。応答を始めていたストリーム
  （`head_sent`。上流が先に応えた全二重の中継）はメインループが 413 を送らない（リセットだけ）ので記さない（クライアントが受けたのは
  タスクの応答のステータスで、タスクがそれを返せば記録する）。
- `src/proxy/h2.rs` の `h2_request_task`: 本文を流す要求（`h2_serve_streaming`）が終わったら、`resp_tx.answered()` を見て、
  メインループが応えていれば `(413, 応答の大きさ, 要求の本文の大きさ)` に替える（タスクの状態に関わらず先に見る。タスクは本文を
  切られてふつう状態 0 で終わるが、上流の応答と行き違うと自分のステータス〈送られずに捨てられた応答のもの〉を返すことがある）。
  記録は今までの `if status != 0 { log_access(..) }` の 1 か所（1 回だけ）。method・`:authority`・`:path`・User-Agent・開始の時刻は
  タスクの `H2RequestCtx` のもの。応答の大きさは、メインループが 413 の本文として送り出した長さ（普通は `Request Entity Too Large` の
  24 バイト。HEADERS は数えない。ほかの応答と同じ）。要求の本文の大きさは、タスクが上流へ渡した長さ。
- Proxy-Wasm: 本文を流す経路はモジュールの無いルートだけ（`h2_route_streaming_plan` がモジュールのあるルートを溜める経路へ回す）で、
  本文を流すハンドラは本文の上限を掛けない（0）。メインループの 413 が起きる要求に Proxy-Wasm のログの段は無い（合わせる状態が無い）。

受け付ける要求の経路: 印を記すのはメインループの上限を超えた枝の中だけ。読むのは本文を流す要求のタスクの終わりに 1 回
（`RefCell` の借用 1 回と `u16` の比較 1 つ。溜める要求・トンネルは変わらない）。チャネルの共有の状態は大きくならない。

## HTTP/3（ここでは直していない。B-588 で直した）

（2026-12-08 追記）[B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md) で、本文を待たずに中継する要求を、メインループが
ストリームを表から外すときに 1 回記録するようにした（`classify` が読み終えた要求のヘッダの表をストリームの状態へ移す。この 413 も
含む）。下はこのチケットのときの記録。

上の「原因」のとおり、本文を待たずに中継する経路は要求を一切記録しないので、(a) の印をチャネルに置いても読んで記録する相手がいない。
直すには、要求の情報を `backend_task` へ渡して（例: `classify` が使い終えた要求のヘッダの表 `Vec<quiche::h3::Header>` を
`BackendTaskParams` へ移す〈確保は増えない〉、または本文を流すハンドラの経路の `H3AccessLog` と同じ写し〈要求ごとの確保〉）、
タスクの終わりで状態・応答の大きさ（上流のタスクは送った長さを数えていない）とメインループの 413・502・504 を合わせて記録する
変更が要る。HTTP/3 の主な中継の経路の、受け付ける要求ごとの処理が変わる（交互 A/B で測る）ので、このチケットの範囲（受け付ける
要求の経路を変えない）の外とした。`docs/guide/observability.md`（英日）は、HTTP/3 のこの 413 を記録しないと書いたまま（HTTP/2 は
記録すると書き足した）。同じ文書の「HTTP/3 も中継した要求と同じく記録する」は、この経路では成り立っていない。

## 確認

自己完結型 E2E `route_preview_tests::b586_h2_midstream_413_is_logged_once` を `tests/standalone/route_preview_tests.rs` に足した
（unix に限らない。B-554 の設定〈上限 1000 の Proxy のルート〉と HTTP/2 のクライアントを使う）。h2c と TLS の HTTP/2 で、
`content-length` の無い 600 バイトの本文を 2 回送って（終わりは送らない）413 `Request Entity Too Large` を受け、アクセスログ（JSON）に
そのパスの行が 1 つだけ（`status` 413・`method` POST・`user_agent`・`resp_body_size` 24。300ms 待っても増えない）、
`veil_proxy_http_requests_total` の 413 が 1 であることを確かめる。`stream_channel` の単体試験 `answered_outlives_the_receiver` も足した。

| 木（`--features full`、aofish の WSL、2026-12-08） | `b586_h2_midstream_413_is_logged_once` |
|---|---|
| 修正の前（c010abca + B-580 + B-579 + 試験だけ） | **失敗**: h2c で 413 は返るが、アクセスログにそのパスの行が無い（`tls = false: []`） |
| 修正の後 | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b586 b579 b580 b557 b555 b554` は 8 passed、
`cargo test --lib --features full stream_channel` は 6 passed。

### 試験の補助の待ちを確かめに替えた（2026-12-14、B-626 の見直し 5 の 7）

NetBSD のゲストで平文の場合に 1 回落ち、アクセスログの行の `req_body_size` は 0 だった。補助 `b554_h2_send` は 2 つの断片の
前に 50ms 待つだけで、混んだ機械では veil が 2 つを 1 回で読んだ。メインループは 1 つ目を要求のタスクへ渡す列に積み、チャネルへ
移す前に 2 つ目で上限を超えてストリームを除くので、タスクは何も受け取らずに 0 を記録する（上限を超える前に中継へ渡せなかった
ので 0 も正しい）。補助は HEADERS と各断片の後、次を書く前に PING の往復を 2 回待つ（`h2_processed_so_far`）。PING の応答の
後に書いた断片は後の読み取りで届き、その処理の前にメインループは周回の始め（`drive_h2_streams`）で 1 つ目をチャネルへ移す。
チャネルは送信端が閉じても列の残りを渡すので、タスクは 1 つ目を受け取って 600 を記録する。試験は `req_body_size` 600 も見る
ようにし、行の項目を 1 つずつ確かめる（どの項目で落ちたかを出す）。aofish の WSL で io_uring・epoll とも 20 回ずつ通った
（40 回とも `req_body_size` 600。B-626 の票の「確認の結果（5 回目）」）。

## 直していないもの

- HTTP/3（上の節）。→ [B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md) で直した。
- 応答を始めていたストリームでメインループがリセットし、タスクが本文の切れを見て状態 0 で終わった場合は、今までどおり記録しない
  （クライアントはタスクの応答の見出しを受けてからリセットされた。メインループは送った見出しのステータスを持っていない）。
  → [B-589](B-589-requests-reset-after-response-head-not-logged.md) で、タスクが送った見出しのステータスとそこまでの本文で記録するようにした。

## ホットパス

上の「受け付ける要求の経路」。確保・アトミック・ストリームごとの構造体の大きさは増えていない。

## 関連

- B-554・B-555・B-557・B-579

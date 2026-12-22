# B-816: reactor（epoll・kqueue・WSAPoll）で、ユーザー空間の TLS の HTTP/2 の読み取りの輪が協調の予算を通らない

**状態: 再現した。直しは未着手（2026-12-22 第 1 段 = 再現と測定。下の「再現と測定」）**。優先度 P2。

## 内容

- 所: `src/runtime/reactor/tcp/unix.rs`・`windows.rs` の `ReadableFd`、`http2::upstream_mux::wait_for_work`、`proxy/h2.rs` の
  `h2_select_*`。`ReadableFd` の注記「飢えの上限は読み取りの `coop_proceed`」は、生の `read(2)` で読むユーザー空間の TLS では
  成り立たない。
- 筋書き: 相手が途切れずに送る → `ReadableFd` は `poll(2)` で可読ならその場で `Ready`、読み取りも `Pending` を返さない →
  書き込みも通れば、タスクが 1 度も `Pending` を返さずに回り得る → 同じワーカーのほかの接続が進まない。
- 全部そろったレコードでは前から同じ。途中までのレコードは、以前は読み取りの中の `readable()` が予算を数えていたが、B-769 の
  直しでそれが無くなった。io_uring は待ちごとにリングを通るので当たらない。コードの読みだけ。
- 直す案: ユーザー空間の TLS の読み取り（`read_plaintext` の生の `read(2)` の前）か、2 つのループの待ちで `coop_proceed` を
  数える。平文・kTLS の経路には足さない（`ReadableFd` に足すと UDP と平文にも掛かる）。
- 見直しの案: 2 つの輪（`run_actor`・`proxy/h2.rs`）の `WouldBlock` の腕で、`QUIET_READS_PER_LAP` 回目に `yield_now` する
  （途中までのレコードの分だけが塞がり、平文・kTLS に触れない。そろったレコードの分は別に要る）。
- 起票のときの要約（B-769 の見直しの N2: 待ちが `ReadableFd`〈`coop_proceed` を通らない〉なので、途切れずに送る相手に
  対して `Pending` を返さずに回り得る = 同じワーカーのほかの接続を飢えさせ得る。全部そろったレコードでは前からそう・B-769 で途中までの
  レコードにも広がった。`reactor/tcp/unix.rs` の `ReadableFd` の注記はユーザー空間の TLS では成り立たない。io_uring は当たらない）。
  配布のコンテナイメージは epoll なので P2。最初に、1 接続が送り続ける時に同じワーカーのほかの接続の遅れを測る試験で、起きるかを確かめる。

## 再現と測定（第 1 段。2026-12-22。枝 `fix/v0120-b816-reactor-tls-h2-coop-budget`）

試験: `tests/standalone/coop_budget_tests.rs`（`b816_` の 3 本）。先に暗号化した 200 万レコード（中身 32 バイト・1 レコード
1 フレーム）を接続 A に送り続け、その間、**同じリスナー**の接続 B の小さな GET の所要時間を 50 ms おきに測る（ワーカーは
リスナーごとに別のスレッドで、`threads = 1` はリスナーごとに 1 本。違うリスナーの B は待たされない）。判定は B の 1 本が
500 ms（A の無い時の最大の 10 倍がそれより大きければそちら）を超えること。GitHub の dev-check（Linux・debug・kTLS 無効）。

| 筋書き | A の無い時の B（中央値 / 最大） | A の送信中の B（中央値 / 最大 / 本数） | A の送信の時間 |
|---|---|---|---|
| epoll・サーバの側・未知のフレーム | 249 µs / 2.4 ms | 4.68 s / 4.68 s / 1 | 4.57 s |
| epoll・サーバの側・要求の本文（DATA） | 225 µs / 421 µs | 5.30 s / 5.30 s / 1 | 5.23 s |
| epoll・上流のアクター・未知のフレーム | 330 µs / 891 µs | 4.18 s / 4.18 s / 1 | 4.12 s |
| io_uring・サーバの側・未知のフレーム | 595 µs / 640 µs | 1.1 ms / 3.4 ms / 95 | 4.85 s |
| io_uring・サーバの側・要求の本文 | 564 µs / 665 µs | 0.93 ms / 4.8 ms / 107 | 5.46 s |
| io_uring・上流のアクター・未知のフレーム | 867 µs / 1.3 ms | 3.8 ms / 5.5 ms / 92 | 4.98 s |

- epoll の実行は 51161986330（3 本とも赤）、io_uring は 51161993475（3 本とも緑）。B は A の送信の間ずっと止まり、
  送る量に比例して長くなる（途切れずに送る限り上限が無い）。
- 票の読みより広い: 途中までのレコードだけでなく、**全部そろったレコードでも**回り続ける。`WouldBlock` の腕だけで
  `yield_now` する案では直らない。

### 回り続ける道

reactor で協調の予算（`executor::coop_proceed`。1 回の poll で 16）を数えるのは `reactor/tcp/unix.rs`・`windows.rs` の
`ReadFuture`・`WriteFuture`・`SendMsgFuture`・`Readable`・`Writable`（平文・kTLS の読み書きはここを通る）と aio だけ。

- 待ち: `ReadableFd::poll`（`reactor/tcp/unix.rs`）は `poll(2)` が可読ならその場で `Ready`。数えない。
- 読み: `ktls_rustls.rs` の `read_plaintext` のユーザー空間の TLS の腕は、`raw_read`（生の `read(2)`）と rustls だけ。
  `Pending` を返し得るのは `WAIT` の時の `readable()`（`WouldBlock` の後）だけで、HTTP/2 の輪は `read_ready`（`WAIT` = 偽）。
- 書き: `write` → `tls_writev::flush_tls_writev` は `writev(2)` が `WouldBlock` の時だけ `writable()` を待つ。
- サーバの側: `proxy/h2.rs` の `'lap` → `'wait` → `h2_select_readable_or_notify` / `..._notify_or_sweep`（`ReadableFd`）→
  `fill_read_buf_ready`。要求の本文を溜める経路は別のタスクを要らないので、送り手が速い限り抜けない。
- 上流: `http2/upstream_mux.rs` の `run_actor` の `'lap` → `wait_for_work`（reactor は毎回 `poll_readable`）→
  `read_ready` → フレームの処理 → 送るものが無ければ待ちへ。B-833 の脇の読み（`attend`）は `READ_CHUNK` で譲る。

### 直しの案（第 2 段）

ユーザー空間の TLS の `read_plaintext`（`ktls_rustls.rs` のサーバと上流、`simple_tls.rs` のサーバと上流）の、生の
`read(2)` の前で `coop_proceed` を 1 回数える（reactor の cfg だけ。`mode != Rustls` の分岐より後なので、平文・kTLS・
io_uring に命令を足さない）。2 つの輪の両方に効き、最大でも 16 KiB × 16 回ごとに譲る。2 つの輪の待ちの側で数える形は、
輪ごとに直す必要があり、`ReadableFd` に足すと UDP と平文にも掛かる。フューチャに待ちが 1 つ増えるので大きさを測る。

### 確かめていないこと

kqueue・WSAPoll（BSD・macOS・Windows）、kTLS（コードの読みでは `ReadFuture` を通るので当たらない）、HTTP/1.1 などほかの
ユーザー空間の TLS の読み取り、release ビルド、20 回の繰り返し。

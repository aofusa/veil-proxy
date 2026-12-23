# B-816: reactor（epoll・kqueue・WSAPoll）で、ユーザー空間の TLS の HTTP/2 の読み取りの輪が協調の予算を通らない

**状態: 直した（2026-12-22。下の「直し（第 2 段）」）**。優先度 **P1**（P2 から上げた）: reactor のビルド（配布のコンテナイメージ = epoll、
BSD・macOS = kqueue、Windows = WSAPoll）で、1 本の TLS の接続がワーカーの処理より速く送り続ける・受け取り続けるだけで、
同じワーカーのほかの接続を送受信の間ずっと止める（認証も正しい要求も要らない = 無視されるフレームで足りる）。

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

## 直し（第 2 段）

規則: **ユーザー空間の TLS がソケットを生の `read(2)`・`writev(2)` で読み書きする経路は、1 回ごとに協調の予算を数える**（平文・
kTLS の `ReadFuture`・`WriteFuture` と同じ）。reactor の cfg だけ（io_uring は変わらない）。`src/runtime/` と `ReadableFd` は
変えていない。

- `src/tls_writev.rs`: `CoopTick`（`coop_proceed` を呼ぶだけの大きさ 0 のフューチャ。`cfg(veil_rt_reactor)`）。`flush_tls_writev` の
  `writev(2)` の前と、`ClientTlsWrite::poll`（上流の HTTP/2 の書き込み）の `write_tls` の前で数える。
- `src/ktls_rustls.rs`・`src/simple_tls.rs` の `read_plaintext`（サーバと上流の 4 つ）: 定数引数 `MODE`
  （`READ_TRY`・`READ_READY`・`READ_WAIT`）にし、`MODE != READ_TRY` のとき生の `read(2)` の前で数える。kTLS・平文の分岐は
  その前で返る（二重に数えない）。io_uring では `READ_READY == READ_TRY` で、実体は今と同じ 2 つ。

### try_read（数えない）

`MuxIo::try_read` は `read_at_once`（1 回だけ poll）で本体を呼ぶので、`Pending` を返せない（返すと
「a read that never waits was left pending」で上流の接続が落ち、読み取りのバッファを失う）。`READ_TRY` はその不変条件を持つ
（単体 `b816_try_read_never_pends_when_the_budget_is_spent`）。量の上限は呼び出し側にある: `upstream_mux.rs` の `attend` の輪は
`taken >= READ_CHUNK`（926 行。1 回の読み取りは `READ_CHUNK / 4` 以上に数える = 941 行）で自分を起こして抜ける。

### `read`・`read_ready` の呼び出し元（予算切れの `Pending` で壊れないか）

| 呼び出し元 | 形 | 判定 |
|---|---|---|
| `http2/connection.rs:603` `fill_read_buf_ready`（呼ぶのは `proxy/h2.rs:518` だけ） | 素の await | 落とさない |
| `http2/upstream_mux.rs:1246` `run_actor` | 素の await | 落とさない |
| `http2/upstream_mux.rs:1392` `read_out` | `timeout(left, ..)` | 期限で落ちたら `break` して以後読まない（以前から） |
| `mesh/upstream.rs:48`・`proxy/detect.rs:96` | 中の接続への素の転送 | 外側の呼び方のまま |
| `pool.rs:2982` | 試験（`timeout`） | 予算は poll ごとに戻るので影響なし |
| `read`（`WAIT`）の呼び出し元 | 以前から `WouldBlock` で `Pending` を返し得る | 落としても、何も読んでいない時点の `Pending` なので失うものは無い |

`Pending` の時点ではソケットから何も読んでいない・書いていない（rustls の中の分は型が持つ）。可読の待ち（B-833）は
`poll_readable` が真を返して消費した後にだけ読むので、読み取りが `Pending` の間に張ったままの待ちは無い。

### 書き込みの側の判断（測って足した）

読み取りの側だけを直した版で、大きな応答を相手が遅れずに読むと、B が送信の間ずっと待った（epoll。静的ファイル・HTTP/2 で
5.77 秒 / 送信 5.77 秒、メモリ応答・HTTP/2 で 1.87 秒 / 2.54 秒。51166613176）。`writev(2)` が `WouldBlock` にならない間、
`Pending` が返らないため。書き込みを数えると最大 113 ms（51167442849）。

### 測った値（B の所要時間の最大。GitHub の dev-check・debug・kTLS 無効）

| 筋書き | 直す前（epoll。51169575928） | 直した後（epoll。51167442849） | 直した後（io_uring。51167449431） |
|---|---|---|---|
| サーバの側・未知のフレーム | 4.15 s | 517 ms | 1.2 ms |
| サーバの側・要求の本文 | 5.18 s | 511 ms | 0.9 ms |
| 上流のアクター・未知のフレーム | 4.10 s | 520 ms | 2.6 ms |
| ダウンロード HTTP/2・メモリ | 3.88 s | 47 ms | 418 ms |
| ダウンロード HTTP/2・静的ファイル | 6.41 s | 113 ms | 111 ms |
| ダウンロード HTTP/1.1・メモリ | 283 ms | 46 ms | 298 ms |
| ダウンロード HTTP/1.1・静的ファイル | 316 ms | 48 ms | 371 ms |
| HTTP/1.1 のアップロード・読み捨て | 5.7 ms | 9 ms | 7 ms |
| HTTP/1.1 のアップロード・中継 | 361 ms | 259 ms | 1.1 ms |

送信の時間は 3.5〜9.5 秒。直した後の 0.5 秒は、実行器がイベントを見るのが「タスクの poll 61 回ごと」（`EVENT_INTERVAL`）で、
1 回の poll が予算 16 回ぶん（16 KiB × 16）まで進むため（debug で 1 レコード 32 バイトの時の値。平文の受信と同じ規則）。
試験の閾値は 2 秒・送信は 2.5 秒以上（直す前は送信の時間そのもの = 3.5 秒以上待つ）。HTTP/1.1 は直す前も止まらない
（読み捨ての輪・中継の書き込みが譲る）。

### フューチャの大きさ（`size_of`。epoll。直す前 → 後）

サーバの `read`・`read_ready` 104 → 104、上流の `read`・`read_ready` 96 → 104、`fill_read_buf_ready` 152 → 152、
`write` 152・144 → 変わらず。

### 後で確かめること

L4 の TLS 終端は、B-774 が `src/l4/proxy.rs` の中継の輪を作り直しているので試験を足していない（B-774 の後に確かめる）。
kqueue（BSD・macOS）の実測、命令数（epoll の A/B）、release ビルド、kTLS の実測はしていない。

### 確かめた実行（GitHub の dev-check。先頭 57c0df4d）

- `standalone_e2e` の `b816_` 9 本 × 20: epoll 51175599846・io_uring 51184514388（どちらも緑）。Windows（WSAPoll）× 1: 51175593524。
- `standalone_e2e` の全部（283 本）: `full,epoll` 51177681619・`full` 51179790200。
- 直す前（`src/` を c34e229d に戻して今の試験。epoll）: 51184508430（5 本が赤）。
- 変異: 読み取りの数える行を外す 51170365209（サーバ・上流の 3 本が赤）・書き込みの数える行を外す 51170375086
  （HTTP/2 のダウンロードの 2 本が赤）・`try_read` の形でも数える 51172223262（単体が赤）。読み書きの 2 つの変異は、試験の区間を
  「veil が読み終えるまで」に直す前の試験で回した。
- 単体: `full,epoll` の全部 51171666766、`b816_` × 20 51185120721、`b833_` × 20 51172232879。feature の組は `http2` 51185749093、
  `handler,http3` 51185743015（土台の B-775 の直しを取り込んだ枝で。取り込まない枝は土台と同じくコンパイルできない）。
  Windows（`full-windows`。`http2:: pool::`）51177619526、macOS（`full-macos`。同じ語）51192055568。clippy は `full`・
  `full,epoll`・`full,mesh-istio,mesh-linkerd`・feature なし・1.96.0、doc は `full,api`。

### 見直しの結果と手直し

独立の見直し: 止める指摘は無し。直したのは次の 4 つ。

- `coop_tick`（`async fn`）を、`poll` が `#[inline(always)]` の `CoopTick` にした。呼ぶ所が複数の `async fn` は `poll` が展開されず、
  読み書きごとに呼び出しの命令が掛かるため（B-612 と同じ形）。命令数の A/B は未測定。
- 試験の B の待ちの上限に、送り続けた時間の半分の天井を置いた。下限の固定の 2 秒は変えていない（極端に遅い環境では偽の赤に
  なり得る）。
- `reads_may_complete_inline`・`drain_loop!` のコメントを今の動きに合わせた。
- `try_read` の単体に、平文の出ないレコードが届いている場合を足した。


手直しの後の実行（df80e398）: `b816_` の E2E × 20 は epoll 51196673351・io_uring 51199448365、Windows 51197791652。単体は
`full,epoll` の `b816_ b833_` 51196667477、macOS の全部 51203670933。clippy 51196661370・51197246188・51197787021（1.96.0）。

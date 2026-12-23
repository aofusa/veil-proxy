# B-857: reactor のビルドで、L4 の平文の中継の splice の輪が実行器へ戻らない

**状態: 直した（2026-12-23）**。優先度 P1: `[[l4]]` の TCP のリスナー（`l4-proxy`）が在る reactor のビルド（配布のコンテナイメージ =
epoll）で、1 本の速い流れが同じワーカーのほかの接続を、流れの間ずっと止め得る（認証も TLS も要らない）。

## 内容

- 所: `src/l4/proxy.rs` の `forward_direction_splice`（`src → pipe → dst`）。
- reactor の `SpliceFuture::poll` は `splice(2)` をその場で呼んで必ず `Ready` を返し、協調の予算も数えない。送る側が途切れず、
  受ける側が遅れない間は `WouldBlock` が来ないので、タスクが `Pending` を返さない。io_uring は完了待ちで譲る。
- HTTP の本文の splice（`src/proxy/splice.rs`）は B-295 で直してあり、L4 には同じ手当てが無かった。
- 見つけた所: B-816 の直しの独立の見直し。

## 直し

reactor の cfg だけ、パイプから `dst` へ流し切った後に動かした量を数え、`SPLICE_YIELD_BYTES`（1 MiB。`proxy/splice.rs` と同じ値）を
超えるごとに `runtime::yield_now`（イベントを取り込む。B-610）。io_uring のビルドは変数ごと `cfg` で消える。

呼び出し元は `bidirectional_forward`（`join_directions`）だけで、`select`・`timeout` で包まれていない。譲る所はパイプを流し切った
後なので、そこで落とされてもパイプに残りは無い（残りがあれば `release_pipe` は捨てる）。`join_directions` は
`FuturesUnordered` なので、譲った方向が同じ poll の中でもう 1 回回ることがあり、タスクの 1 回の poll は最大で約 2 MiB。

## 試験

`tests/standalone/coop_budget_tests.rs` の `l4_relay`（`b857_` の 2 本。Linux・`l4-proxy`）。`threads = 1` の `[[l4]]` のリスナー
1 本に、A が 4 秒送り続け（`sendfile`）、受け手は `MSG_TRUNC` で読み捨てる。同じリスナーの接続 B の 8 バイトの折り返しを 50 ms
おきに測り、上限は 250 ms（TLS の筋書きの 2 秒より短い。直す前の待ちは相手が偶然途切れるまでで 0.6〜4 秒と揺れる）。

## 測った値（B の待ちの最大。GitHub の dev-check・debug）

| 向き | 直す前（epoll） | 直した後（epoll × 20） | 直す前（io_uring） | 直した後（io_uring × 20） |
|---|---|---|---|---|
| 上り | 3.99 s | 0.86 ms | 0.32 ms | 0.75 ms |
| 下り | 2.77 s | 2.08 ms | 0.28 ms | 5.44 ms |

- 直す前: epoll 51208186840（2 本とも赤）。送り続ける時間は 4.0 秒。io_uring は 51207195963（直しの前の試験。緑）。
- 直した後: epoll 51208637229・io_uring 51208642315（どちらも × 20 で緑）。
- 変異（`yield_now` を外す）: 51209797678（2 本が赤。下り 2.39 s・上り 2.46 s）。
- clippy: `full,epoll` 51208647189・`full` 51209803724・`l4-proxy,system-allocator` 51210184924。
- `standalone_e2e` の `b816_ b857_ l4`（`full,epoll`。17 本）51210173344、単体 `l4::`（`full,epoll`。47 本）51210178631。
- macOS の clippy（`full-macos`）51210946820。

## 確かめていないこと

命令数の A/B（epoll）、release ビルド、kqueue・WSAPoll（L4 の splice は Linux だけ）、`forward_direction`（パイプを作れない時の
read/write のフォールバック）と UDP（B-859）・TLS の中継（B-774・B-816）の飢え。

# B-752: 既定の feature の `cargo clippy --all-targets -- -D warnings` が `unreachable call` 4 件で落ちる（CI が回していない組）

**状態: 未着手（2026-12-22 起票。Wasm の 9 巡目の dev-check〈実行 50967737947〉で見つかった。main dad65dba でも同じ。チケットだけ）**

## 見つけたこと

- 既定の feature（`ktls`・`http2`・`mimalloc`）の `cargo clippy --all-targets -- -D warnings` は、`src/proxy/h2.rs` の
  4 か所（main dad65dba の 3942・4315・4380・4522 行）で `error: unreachable call` になる（lib と lib test の両方）。
- 見立て（直すときに確かめる）: wasm の feature の無いビルドでは、Wasm のローカル応答の側の値の型が空の型（`!`）になり、
  その値を引数に取る呼び出しが「届かない呼び出し」と判定される。
- `ci.yml` の clippy のジョブが回す組は `full`・`full,epoll`・メッシュ・feature なし（`--no-default-features`）で、既定の
  feature の組は回していない。ビルド（`build` のジョブ）は既定の feature で通る（`-D warnings` の clippy でだけ失敗になる）。
- 利用者への影響は無い（lint だけ）。既定の feature は利用者が `cargo install` で作る組なので、lint の対象にしておく。
- `wasm,http3,system-allocator`（既定の feature 無し）と `http3` だけの組の clippy が、`src/http3_server/mod.rs` の
  `needless_borrow`（木によって 3122 行・3139 行）で落ちる（B-771・B-758 の担当が別々に報告。1 行を直した probe では成功
  = 実行 50992546448）。B-752（feature の部分集合の clippy）で一緒に直す。
- 2026-12-22、B-814 の担当も同じものを見た（`handler` あり・`wasm` なしで、`src/proxy/h2.rs` の 4 か所
  〈4031・4405・4470・4626 行あたり〉に `unreachable_code`）。
- 2026-12-22 に見つけた追加: toolchain 1.96.0 の clippy で `full,api` の組が `clippy::nonminimal_bool` 2 件で落ちる
  （`src/api/dispatch.rs:380`・`src/api/handler.rs:209`。main でも同じ。dev-check 51155020591）。CI の clippy に `api` を含む
  組が無い。この票で、式を直して、CI の組に足すかを決める。

## 案

- 4 か所を直す（wasm の無いビルドで、届かない呼び出しを作らない形にする。`#[allow]` で隠さない。製品の動きは変えない。
  ホットパスなので、wasm の有るビルドの命令を増やさない）。
- `ci.yml` の clippy のジョブに、既定の feature の組を足す。

## 確認

- dev-check: `command=clippy`・`features=default` が通る。`full`・`full,epoll`・メッシュ・feature なしも通ったまま。

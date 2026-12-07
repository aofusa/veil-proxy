# B-571: 受理の回帰試験（`b497_burst_of_connections_is_accepted_while_busy`）が、macOS で受理待ちの列より多い接続を一度に張って落ちる

**状態: 修正済み（2026-12-07、fix/v0120-b571-macos-burst。GitHub の macOS のランナーで自己完結型 E2E を回して見つけた）**

## 事象

- 自己完結型 E2E は CI で回していない（Linux の手元だけ）。2026-12-07 に、確かめ用の一時ブランチで GitHub の macOS のランナー
  （macos-15、`--no-default-features --features full-macos`）で回すと、1 回目に
  `accept_burst_tests::b497_burst_of_connections_is_accepted_while_busy` が落ちた（run 47725174708。2 回目は通った）。
  ```
  b497: 300/300 answered, slowest 1.063849542s, connected in 1.01847225s, busy round 10.902782ms, limit 500ms
  ```
- クライアントが 300 本を張り終えるまでに 1.02 秒かかっていて、最後の応答はその 45ms 後に届いている。veil の受理は遅れていない。

## 原因

- 試験は 300 本を一度に張る。macOS の受理待ちの列の長さの上限は既定で 128（`kern.ipc.somaxconn`。veil は `listen(2)` に 1024 を
  渡すが、カーネルが上限で切る）。列からあふれた SYN はカーネルが捨て、クライアントは約 1 秒後に送り直す。その 1 秒を試験が
  「受理の遅れ」として数えていた。
- FreeBSD（`kern.ipc.soacceptqueue`）・OpenBSD・NetBSD（`kern.somaxconn`）の既定も 128 なので、同じことが起きる（未確認。コードと
  既定値からの推測）。Linux（既定 4096）と Windows（veil は `SOMAXCONN_HINT(1024)` を渡す。B-534）は 300 本が列に入る。

## 修正

- 一度に張る数を、Linux・Windows は 300 のまま、ほかの OS は 100 にする（列に全部が入る数）。1 周回に 1 件ずつの受理なら
  100 周回かかり、上限（忙しい負荷の 40 往復）を超えるので、退行は今までどおり捉えられる。
- 張り終えるまでの時間を引く方法は採らない（列があふれていると、受理が遅いほど張り終えるのも遅くなり、受理の遅れが
  クライアントの側の時間に隠れる）。

## 確認

- Linux（この試験の定数は変わらない）: コンパイルの分岐だけ。
- macOS（GitHub の macos-15 のランナー、`full-macos`、run 47726906077）: 修正を載せた確かめ用の一時ブランチで自己完結型 E2E を
  4 回続けて回し、4 回とも全部通った（統合試験 63 件・適合試験も成功）。直す前は 2 回のうち 1 回落ちた（run 47725174708）。
- Windows（windows-2022、`full-windows`、同じ run）: 自己完結型 E2E 2 回と統合試験が通った（300 本のまま）。
- FreeBSD・OpenBSD・NetBSD では未実行。

## 関連

- B-497（受理をまとめる）・B-534（Windows の列の長さ）・B-545（自己完結型 E2E のポート）

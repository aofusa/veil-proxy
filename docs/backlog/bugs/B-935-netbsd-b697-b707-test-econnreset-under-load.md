# B-935: NetBSD: 負荷の時、`b697_b707_*` の試験のクライアントが `ECONNRESET` で落ちる

**状態: 未着手（2026-12-23 起票。g19 の NetBSD の全体の E2E で 1 回）**。優先度 P3。

## 内容

試験（NetBSD・負荷の時）: `route_preview_tests::b697_b707_request_body_timeout_is_idle_on_every_h1_path` が g19 の nb16（p19 の木・ホストの負荷 5.3）の全体の E2E で 1 回赤。落ちた所は試験のクライアント `b707_upload` の `s.set_read_timeout(..).unwrap()`（`route_preview_tests.rs:7868`）= `ECONNRESET`（BSD は、相手に RST で閉じられたソケットへの `setsockopt` が失敗する。Linux は成功する）。`client_body_timeout_secs = 1` の行で、負荷で塊の間が 1 秒を超える → veil が正しく期限で閉じる → 次の書き込みで RST、の順とみる（p17〜p19 は HTTP/1.1 の本文の道を触っていない・nb14・nb15・FreeBSD・OpenBSD の全部の回では緑）。直し = 読みの期限を書き込みの前（接続の直後）に置く・`unwrap` をやめて結果で判定する・1 秒の行の余裕を Linux 以外で広げる。切り分け = g19b（NetBSD で 10 回。`r39-chain.sh`）

## 見つけた所

- g19 の nb16（p19 の木）の全体の E2E。

## 確かめていないこと

- 期限で閉じる順は見立て（g19b の 10 回で切り分ける）。

## BSD の確かめ

- NetBSD で `b697_b707_request_body_timeout_is_idle_on_every_h1_path` だけを 10 回 = 10/10 緑（各 6.4〜7.6 秒）。E2E の全部の中での赤 1 本は、負荷の下の試験の側の揺れ。

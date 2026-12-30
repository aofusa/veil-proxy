# B-1391: 書き込みの失敗で切れた応答に close_notify を送る枝が残っている

**状態: 未着手（2026-12-29 起票。B-1386 と同じ単位。p42 の後）**。起票 2026-12-29。優先度 P3（安全性）。

- 場所・領域: `src/proxy/splice.rs` の「Failed to send response header」の枝、`src/proxy/buffered.rs` の書き・読みの失敗の枝

## 事実（コードの読みだけ。動かして確かめていない）

接続の終わりで区切る応答は、書きが失敗して切れたら close_notify を止める必要がある（送ると、TLS の上では完結した応答に見える）。止めていない枝が次に残る。
- splice の道の、最初の書き込みの失敗。当たるのは、HTTP/1.1 で上流が接続を閉じて終える応答だけ（HTTP/1.0 はこの道を通らない）。
- 溜める道で `Transfer-Encoding: gzip` など chunked で終わらない応答（`ResponseBody::UntilClose` になり、`Content-Length` も付かない）の、書き・読みの失敗の枝（見直しの控えでは 6 か所）。

## 直し方の案

失敗の枝に 1 行ずつ足す。HTTP/1.1 の成功の道には何も足さない。[B-1386](B-1386-truncated-close-delimited-response-looks-complete-plaintext.md) と 1 つの単位にする。

## 仕分け

v0.12.0。理由 = 安全性（応答の切り詰め）。

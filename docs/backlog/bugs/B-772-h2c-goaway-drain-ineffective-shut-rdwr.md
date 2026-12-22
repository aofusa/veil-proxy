# B-772: 平文の HTTP/2（h2c）では、GOAWAY の後の読み捨てがほぼ効いていない（閉じ方が `SHUT_RDWR` で、後から届いた要求に RST が返る）

**状態: 未着手（2026-12-22 起票。B-687 の見直しで見つけた。チケットだけ）**。優先度 P3。

## 見つけた所

B-687 の見直し（2026-12-22。呼び出しはコードで確かめた。RST は Linux の動きの知識からで、再現していない）。
`TcpStream` の `AsyncWriteRent::shutdown` は `SHUT_RDWR`（`src/runtime/uring/tcp.rs` の末尾・`src/runtime/reactor/tcp/unix.rs:843`・
`windows.rs:693`）。`close_with_goaway`（`src/http2/connection.rs`）は h2c でこれを呼んでから読み捨てる。Linux では、届いていた分を
読んだ後の `read` はすぐ 0 を返し、その後に届いたデータには RST を返す。GOAWAY と行き違いに次の要求を書いたクライアントは、
GOAWAY を読む前に RST を受け得る（B-102 の事象の残り）。TLS の型は固有の `shutdown(Write)` を呼ぶので該当しない。

## 内容

- 既存の試験 `b503_cleartext_invalid_preface_gets_goaway` は、後からデータを送らないので見つけられない。

## 案

- 案: h2c の閉じる経路で、送信側だけを閉じる（`SHUT_WR`）口を使ってから読み捨てる（HTTP/1.1 の B-626・B-628 と同じ形）。
  `AsyncWriteRent::shutdown` の意味そのもの（`SHUT_RDWR`）を変えるかは、呼び手を全部見てから決める。平常の経路は変えない。

## 確認

GOAWAY の後に次の要求を書くクライアントが、RST でなく GOAWAY を読めること（E2E。io_uring と epoll）。

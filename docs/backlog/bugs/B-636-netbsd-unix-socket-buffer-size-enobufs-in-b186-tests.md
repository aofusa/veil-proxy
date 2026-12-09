# B-636: NetBSD で `proxy::h1::b186_overflow_tests` の 4 件が落ちる（AF_UNIX の `SO_SNDBUF`・`SO_RCVBUF` に 256 KiB を設定できない）

**状態: 未着手（2026-12-09。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。試験の側）**

## 事象

- NetBSD 10.1 で、`proxy::h1::b186_overflow_tests` の 4 件（`read_full_request_body_returns_pipelined_bytes`・
  `drain_request_body_returns_pipelined_bytes`・`read_full_request_body_bounds_chunked_framing`・
  `wasm_local_response_sends_the_same_bytes_on_every_path`）が落ちる。
- 試験の補助（`src/proxy/h1.rs` の試験のモジュール）が `setsockopt(SO_SNDBUF / SO_RCVBUF, 256 KiB)` を AF_UNIX の
  ソケットに設定し、NetBSD は上限を超える値を `ENOBUFS` で断る（Linux は黙って切り詰める）。B-477 で入れた設定が
  NetBSD では通らない。

## 影響

- 試験だけ（NetBSD で 4 件の単体テストが落ちる）。

## 案

- 試験の補助を、製品と同じ「断られたら通る最大値まで下げる」形にする（B-95 の `set_buffer_size_clamped` 相当を使う）。
  設定できた大きさに合わせて、試験が送る量を決める。

## 関連

- B-95（BSD は上限を超えるバッファの大きさを `ENOBUFS` で断る）・B-477・B-186・
  [B-635](B-635-netbsd-close-notify-test-hangs.md)

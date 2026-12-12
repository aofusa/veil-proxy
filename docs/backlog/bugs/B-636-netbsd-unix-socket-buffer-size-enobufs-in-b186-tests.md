# B-636: NetBSD で `proxy::h1::b186_overflow_tests` の 4 件が落ちる（AF_UNIX の `SO_SNDBUF`・`SO_RCVBUF` に 256 KiB を設定できない）

**状態: 修正済み（2026-12-09、fix/v0120-bsd-tests）**

（2026-12-09 起票。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。試験の側）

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

## 原因

- B-477 で、試験の補助 `pair()` が AF_UNIX の `socketpair` の両端の `SO_SNDBUF`・`SO_RCVBUF` を 256 KiB にした（同じ
  スレッドで本文と応答を書き終えてから読むので、BSD・macOS の既定の 8 KiB では書き込みが止まる）。NetBSD 10.1 は
  `kern.sbmax = 262144` を超える分（AF_UNIX は約 230 KiB まで）を `ENOBUFS` で断り、`assert_eq!(rc, 0)` で落ちていた
  （B-95 と同じ型。Linux は黙って切り詰める）。

## 修正

- `src/proxy/h1.rs` の `b186_overflow_tests::pair()`: 256 KiB から始め、`ENOBUFS` で断られたら 1/8 ずつ下げて通る最大の値に
  する（製品の UDP の B-95 と同じ形）。下限の `MIN_BUFFER` は 64 KiB（試験が片方向へ読まずに溜める量の最大は、Wasm の
  ローカル応答の 40 KiB の本文と約 2 KiB のヘッダ）。`ENOBUFS` 以外の失敗と、下限でも断られた場合は落とす。
- 試験の判定は変えていない（送る量も同じ）。
- `docs/dev/protocols-and-proxy.md` の B-95 の項に、試験の補助の AF_UNIX も同じことを足した。

## 確認

（2026-12-09。記録は `docs/artifacts/v0120-backlog/other-os/round2/`）

- 修正の前: NetBSD 10.1 で 4 件が `assertion left == right failed: setsockopt: No buffer space available (os error 55)` で
  失敗（`other-os/netbsd-x86_64/20-lib-failures-alone.log`）。
- 修正の後:
  - NetBSD 10.1: `b186_overflow_tests` の 5 件（落ちていた 4 件を含む）が 3 回とも通った（`round2/netbsd/r2-lib.log`・
    `r3-lib.log`・`x2-req.log`）。
  - OpenBSD 7.9: `cargo test --lib` 全体で通った（`round2/openbsd/o1-lib.log`）。
  - Linux（aofish）: `--features full`・`--features full,epoll` の両方で通った（最終の木。aofish の `~/vv/w4/bsdt-logs/r3/`）。

## 関連

- B-95（BSD は上限を超えるバッファの大きさを `ENOBUFS` で断る）・B-477・B-186・
  [B-635](B-635-netbsd-close-notify-test-hangs.md)

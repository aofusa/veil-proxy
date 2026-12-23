# B-892: 試験（NetBSD）: `tests/standalone/wasm_attribute_tests.rs` の `dual_stack()`（`[::]` のソケットへ IPv4 で繋げるかの判定）が、std の `TcpStream::connect_timeout(…).is_ok()` をそのまま使っていて、NetBSD では拒まれた接続でも `Ok` が返る（`tests/standalone/mod.rs` の `connect_once` が `take_error()` で確かめている既知の罠）。NetBSD の `[::]` のソケットは既定で IPv6 だけなので、本当は SKIP になるはずの 3 本（`b562_wasm_ipv4_clients_on_a_dual_stack_listener_on_{http1,h2c,http3}`）が走り、veil の起動の待ち（`wasm_attribute_tests.rs:680`）で落ちる。直し = 判定を `connect_once(port, 5 秒).is_ok()` にする（1 行）。製品の不具合ではない

**状態: 完了（試験の 1 行。Linux で確かめた。NetBSD のゲストは g17 で確かめる）**。優先度 P3。

## 内容

- 試験（NetBSD）: `tests/standalone/wasm_attribute_tests.rs` の `dual_stack()`（`[::]` のソケットへ IPv4 で繋げるかの判定）が、std の `TcpStream::connect_timeout(…).is_ok()` をそのまま使っていて、NetBSD では拒まれた接続でも `Ok` が返る（`tests/standalone/mod.rs` の `connect_once` が `take_error()` で確かめている既知の罠）。NetBSD の `[::]` のソケットは既定で IPv6 だけなので、本当は SKIP になるはずの 3 本（`b562_wasm_ipv4_clients_on_a_dual_stack_listener_on_{http1,h2c,http3}`）が走り、veil の起動の待ち（`wasm_attribute_tests.rs:680`）で落ちる。直し = 判定を `connect_once(port, 5 秒).is_ok()` にする（1 行）。製品の不具合ではない
- 見つけた所: ゲスト g16 の NetBSD nb14 の `sa`（2026-12-23。親）。

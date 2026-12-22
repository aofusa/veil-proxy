# B-811: E2E `b562_wasm_ipv4_clients_on_a_dual_stack_listener_on_{http1,h2c,http3}` が NetBSD で落ちる（試験の「二重スタックか」の確かめが、NetBSD で偽の成功になる）

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた所: 統合の枝 p4（66ac0cea）の NetBSD のゲスト試験（2026-12-22。`tests/standalone/wasm_attribute_tests.rs:680` =
  `[::]:<port>` で待ち受ける veil の起動の待ち〈127.0.0.1 への connect〉が 120 秒で時間切れ。veil のログに誤りは無い）。
  試験は main に前からある（c94d56c5。B-562）。NetBSD で回したのは今回が初めて。
- 原因（読み）: `dual_stack()`（同じファイルの 1296 行付近）は、std の `[::]:0` のリスナーへ `TcpStream::connect_timeout` で
  127.0.0.1 から繋いで `is_ok()` を見る。**NetBSD の `connect_timeout` は、拒否された接続も `Ok` で返すことがある**（そのために
  `tests/standalone/mod.rs` の `connect_local` は `take_error()` を見ている）。→ 二重スタックでないのに「二重スタック」と判定して
  先へ進み、`[::]` の veil（NetBSD の既定は `net.inet6.ip6.v6only=1` = IPv6 だけ）へ IPv4 で繋げずに落ちる。
  FreeBSD のゲスト（`net.inet6.ip6.v6only: 1` を確認）では、確かめが正しく偽になって 3 本とも飛ばされている（「ok」は飛ばした結果）。
- 直し: `dual_stack()` の接続を `connect_local` と同じ確かめ（`take_error()`）にする（`connect_local` を使う形に）。ほかの試験の
  `connect_timeout(...).is_ok()` で、拒否を成功と読む所が無いかを洗う（`grep -rn "connect_timeout" tests | grep is_ok`）。
- あわせて分かったこと（直さない。文書に 1 文）: `[::]` のリスナーが IPv4 も受けるかは OS の設定しだい（veil は `IPV6_V6ONLY` を
  触らない。Linux・macOS の既定は受ける、FreeBSD・NetBSD・Windows の既定と OpenBSD は IPv6 だけ）。B-562 の IPv4 射影アドレスの
  扱いは、E2E では Linux（と macOS）でだけ確かめている。ガイド（英日）のリスナーの節に「両方で受けるには `0.0.0.0` と `[::]` の
  両方を書く」を足す。
- 確かめ: NetBSD のゲストで 3 本が「SKIP」で通る（`net.inet6.ip6.v6only` の値も記録する）。

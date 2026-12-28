# B-1316: メッシュ: HBONE の接続が `transport_socket_matches` を読まない

**状態: 未着手（M29 の枝が `hbone.rs` を変えている = F-431 の 2 本の線を合わせた後）（2026-12-28 起票）**。起票 2026-12-28。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

（U4-3c の票の案・コードの読み）メッシュ（Istio）: HBONE の接続（`hbone.rs` の `originate`）は、クラスタの種類に関わらず `tls_default` だけを使い、`transport_socket_matches` を読まない = 一致の表にだけ TLS を書いた、ORIGINAL_DST でないクラスタをトンネルの宛先にすると平文で繋ぎ得る。どの形が実物で現れるかは U4-3d が事実を集める

## 仕分け

v0.12.0。

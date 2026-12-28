# B-1315: メッシュ: ORIGINAL_DST のクラスタが `transport_socket_matches` を読まない

**状態: 完了（2026-12-28。v0.12.0・未リリース）**。起票 2026-12-28。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

（U4-3c の票の案・コードの読み）メッシュ（Istio）: ORIGINAL_DST のクラスタ（`upstream.rs` の `pick`）は `transport_socket_matches` を黙って読まず、TLS を一致の表にだけ書いたクラスタは平文で繋ぐ。Istio は ORIGINAL_DST に一致の表を付けない見込み（未確認）。直しの向き = 変換の時に解く（相手はメタデータを持たない = 最初の条件の空の項、無ければ `transport_socket`）

## 仕分け

v0.12.0。

## 直し（2026-12-28）

- ORIGINAL_DST のクラスタは、一致の表の最初の条件の空の項の送り方を使う。

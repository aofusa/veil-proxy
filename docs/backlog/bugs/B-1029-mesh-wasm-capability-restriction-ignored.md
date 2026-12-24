# B-1029: メッシュの Wasm: `capability_restriction_config` が読まれず権限が制限されない

**状態: 未着手（2026-12-24 起票）**。優先度 P2（安全性・権限の境界）。

- 場所・領域: メッシュ／Wasm

## 事実

メッシュ × Proxy-Wasm: Wasm の `capability_restriction_config` の欄の定義が無く、いつも拡張の権限を与える（`xds/proto.rs:1364-1380`・`mesh/wasm.rs:108-112`）= 制限を求めたフィルタが、制限なしで動く。直し = 許した関数の一覧を権限へ写す。写せなければ NACK（S20）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）

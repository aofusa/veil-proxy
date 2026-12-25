# B-1132: TOML の `max_ejection_percent` が効かない

**状態: 未着手（2026-12-25 起票）**。優先度 P2（バグ。点検 A1 で見つけた）。

- 場所・領域: 上流の選択

## 事実

（点検 A1 の P-4）TOML の `[upstreams.*.outlier_detection] max_ejection_percent` を、どこも読んでいない（定義と既定だけ。`src/config/mod.rs`）。`docs/guide/ja/load-balancing.md`・`examples/config.toml` は最大排除割合として書いている

## 直しの向き

B-1129 と同じ単位

## 出どころ

点検 A1（2026-12-25。433b29cc のコードの読み。動かして確かめていない）。

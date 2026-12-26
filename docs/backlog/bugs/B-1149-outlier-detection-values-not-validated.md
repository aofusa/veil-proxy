# B-1149: `outlier_detection` の値の検証が無い

**状態: 未着手（次の版）（2026-12-25 起票）**。優先度 P4（バグ）。

- 場所・領域: 設定の検証

## 事実

（B-1129 の見直しが見つけた）`[upstreams]` の `outlier_detection` の値の検証が無い（`error_rate_threshold` が 1 を超える・`base_ejection_time_secs` が極端な値。`config/validate.rs` のブレーカーの検証の隣）。極端な秒の panic は B-1129 で丸めた。B-1132 と一緒が安い。（2026-12-25 仕分け = 次の版。理由: 新しく見つけた P4 の不具合）

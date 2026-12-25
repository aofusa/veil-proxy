# B-1112: `path_separated_prefix` が `case_sensitive: false` を見ない

**状態: 未着手（2026-12-25 起票）・次の版**。優先度 P4（バグ）。

- 場所・領域: メッシュ

## 事実

メッシュ（Istio）: `path_separated_prefix` のルートが `case_sensitive: false` を見ない

- 2026-12-25: 次の版へ回す（所有者の 2026-12-25 の決定での仕分け直し）。理由: ルートの照合の端（設定より厳しい側に外れる。安全性・失う／止まる／落ちるに当たらない P4）

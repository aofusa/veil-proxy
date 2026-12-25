# B-1114: `present_match: false` と `runtime_fraction` の読み方

**状態: 未着手（2026-12-25 起票）・次の版**。優先度 P4（バグ）。

- 場所・領域: メッシュ

## 事実

メッシュ（Istio）: `present_match: false` を「在る」と読む・`runtime_fraction` の `default_value` が無い時に割合を見ない（istiod は出さない）

- 2026-12-25: 次の版へ回す（所有者の 2026-12-25 の決定での仕分け直し）。理由: istiod が出さない形（EnvoyFilter だけ）のルートの条件の P4

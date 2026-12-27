# B-1237: メッシュ: ルートの fault を切る指定（`FilterConfig` の `disabled`）を読まない

**状態: 次の版（2026-12-27 起票）**。優先度 P4（バグ・**次の版**）。

- 場所・領域: メッシュ

## 事実

`per_filter_fault` が、`route.v3.FilterConfig` の `disabled: true` の包みを読まず、ルートで切ったつもりの fault の代わりに仮想ホストの fault が効く（EnvoyFilter でだけ作れる形）。

## 仕分け

次の版。理由 = P4 のバグで、安全性・データ・停止に当たらない

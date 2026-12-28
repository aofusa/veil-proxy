# B-1277: メッシュ: 内部の受け口のほかの `tcp_proxy` の `tunneling_config` が効かない

**状態: 実装済み（U4-1 + U4-1b = 枝 `fix/v0120-f431-u4-1-narrow-closing` 974fbe71・基点 p38b。独立の見直し = 止める 0・直す 0）→ U4-2・U4-3 と同じ統合の枝で（2026-12-28 起票）**。起票 2026-12-28。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

（M27 の票の案 = `M20-u3b-review.md` の T1。コードの読み・中身が平文で出るかは未確認）メッシュ（Istio）: 内部の受け口のほかの `tcp_proxy` の `tunneling_config` が効かず、CONNECT を張らずに中身を流す（`xds/translate.rs` の `tcp_proxy`）。「読む」の宣言なので走査の指摘も出ない

## 仕分け

v0.12.0。

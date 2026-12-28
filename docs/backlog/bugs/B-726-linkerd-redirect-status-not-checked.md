# B-726: Linkerd の RequestRedirect のステータスを確かめず、切り詰めた値・1xx・3xx でない値で応答する

**状態: 完了（2026-12-28。v0.12.0・未リリース。2026-12-21 起票。B-725 の作業で見つけた〈コードの読み〉）**

## 事象

`src/mesh/linkerd/discovery.rs` は Linkerd のポリシーの RequestRedirect のステータスを `if rd.status == 0 { 302 } else { rd.status as u16 }`
で取る。16 ビットを超える値は切り詰め、1xx（最後の応答にならない。B-725）や 3xx でない値もそのまま `l7::redirect` の応答の
ステータスにする（`location` を付けた 1xx・2xx・4xx 等）。xDS のリダイレクトは列挙（301・302・303・307・308）から選ぶので当たらない。

## 改修案

- linkerd2-proxy が RequestRedirect のステータスをどう確かめるか（範囲の外をルートの誤りにするか、既定値に替えるか）を確かめて
  合わせる。少なくとも 1xx と 16 ビットを超える値は使わない（B-725 の「最後のローカル応答は 1xx にしない」）。

## 直し（2026-12-28。F-431 の U5-2）

- 状態は 300〜399 だけ使う。範囲の外、65535 を超えるポート、読めない方式・パスの書き換えは、その規則を 500 にする（切り詰めない）。
  状態の省略は 301（[B-1328](B-1328-mesh-linkerd-redirect-default-302.md)）。[B-1225](B-1225-mesh-linkerd-redirect-status-truncated.md) も同じ直し。
- 試験: `b1033_an_unreadable_redirect_closes_its_rule_only`・`b1033_readable_redirects_keep_their_meaning`（`src/mesh/linkerd/rules_tests.rs`）。

## 関連

- [B-725](B-725-local-reply-1xx-final-status.md)

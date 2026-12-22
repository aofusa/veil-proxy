# B-726: Linkerd の RequestRedirect のステータスを確かめず、切り詰めた値・1xx・3xx でない値で応答する

**状態: 未着手（2026-12-21 起票。B-725 の作業で見つけた〈コードの読み〉。コードは変えていない）**

## 事象

`src/mesh/linkerd/discovery.rs` は Linkerd のポリシーの RequestRedirect のステータスを `if rd.status == 0 { 302 } else { rd.status as u16 }`
で取る。16 ビットを超える値は切り詰め、1xx（最後の応答にならない。B-725）や 3xx でない値もそのまま `l7::redirect` の応答の
ステータスにする（`location` を付けた 1xx・2xx・4xx 等）。xDS のリダイレクトは列挙（301・302・303・307・308）から選ぶので当たらない。

## 改修案

- linkerd2-proxy が RequestRedirect のステータスをどう確かめるか（範囲の外をルートの誤りにするか、既定値に替えるか）を確かめて
  合わせる。少なくとも 1xx と 16 ビットを超える値は使わない（B-725 の「最後のローカル応答は 1xx にしない」）。

## 関連

- [B-725](B-725-local-reply-1xx-final-status.md)

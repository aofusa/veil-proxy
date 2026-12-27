# B-1187: メッシュ: 重みつき宛先の authority の書き換えを読まない

**状態: 完了（2026-12-27。重みつき宛先の `host_rewrite_literal` を読む。ルートの書き換えが在ればそちら）**。優先度 P2（バグ）。

- 場所・領域: メッシュ

## 事実

`ClusterWeight.host_rewrite_literal`(11) を読まない = VirtualService の重みつき宛先の `headers.request.set` の authority が効かない（Host が書き換わらない。`translate.rs:1623-1641`）。U4 で断る側にすると、正しいルート表が全部 NACK になる

## 仕分け

v0.12.0。理由 = P2 の不具合（設定が意味どおりに効かない）。前から在る

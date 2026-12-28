# B-1263: メッシュ（Istio）: `filter_chain_matcher` の SNI の鍵を小文字にしない

**状態: 次の版（2026-12-27 起票）**。起票 2026-12-27。優先度 P4（バグ・次の版）。

- 場所・領域: メッシュ（`src/mesh/xds/translate.rs`）

## 事実

`filter_chain_matcher` の `ServerNameInput` の鍵を小文字にしないので、大文字を含む鍵は一致せず `on_no_match` へ行く（`server_names` の照合と SNI の取り出しは小文字にしている）。istiod の出す名前は小文字で、書けるのは EnvoyFilter だけ。

## 仕分け

次の版。理由 = 新しく見つけた P4。

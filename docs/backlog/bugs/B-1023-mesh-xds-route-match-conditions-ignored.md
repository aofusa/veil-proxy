# B-1023: メッシュ（xDS）: `RouteMatch` の読まない条件が黙って無視される

**状態: 完了（2026-12-25）**。優先度 P1（安全性）。

- 場所・領域: メッシュ

## 事実

メッシュ（xDS）: `RouteMatch` の読まない条件（`dynamic_metadata`・`tls_context`・`filter_state`・`cookies`。`xds/proto.rs:912-926`）が黙って落ち、**条件の無いルートとして誰にでも一致する**（JWT の claim で絞ったルートが、claim の無い利用者にも当たる見込み）。同じ形 = `StringMatcher` の未知の型が `Prefix("")`（何にでも一致。`xds/translate.rs:38`）・未知の path の指定やヘッダ・クエリの条件が緩む（`translate.rs:1345`・`72`・`1358`）・RBAC の metadata の値の照合の未知の型が常に偽（DENY が外れる。`xds/rbac.rs:464-480`）。直し = jwt_authn の `dynamic_metadata` を実装、ほかは NACK か、RBAC の安全側の置き換えを通す（S4・S10・S11・S12）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）

B-1024 の独立の見直しから: 空の正規表現は原典の `min_len: 1` に反するので、xDS の側は NACK にする。メタデータの未知の値の照合（`MetaMatch::Never`）は、`invert` の付いた ALLOW では開く（上の事実は DENY の側だけ）。

- 2026-12-25: 直した。JWT の claim でのルート（`dynamic_metadata`）を評価する。veil が評価できない条件・照合の在る設定は、変換の時に断る（NACK）。「何にでも一致」「何にも一致しない」の既定へ落とさない。

# B-1174: メッシュ: Istio の `corsPolicy.allowOrigins` が効かない

**状態: 未完了（2026-12-27。型を分ける直し〈F-431 の U3a〉はこの版の木に入っている。完了の印は親の確認待ち）**。優先度 P2（バグ）。

- 場所・領域: メッシュ

## 事実

Istio の `corsPolicy.allowOrigins` が効かない。ルートの `typed_per_filter_config` の `filters.http.cors.v3.CorsPolicy`（`allow_origin_string_match` = 1）を、route.v3 の番号（11）の型で読む（`src/mesh/xds/translate.rs` の CorsPolicy の復号・`xds/proto.rs` の型）= 許す origin が常に空 = プリフライトと応答に CORS のヘッダが付かない（閉じる側）。控えの試験は `is_some()` だけを見るので緑だった。`filter_enabled`(7)・`forward_not_matching_preflights`(10) も読まない。出どころ = F-431 の設計の probe

## 番号（原本での確かめ）

`filters.http.cors.v3.CorsPolicy` と `route.v3.CorsPolicy` は番号が違う（origin 1 と 11・`filter_enabled` 7 と 9・`shadow_enabled` 8 と 10・private network 9 と 12・`forward_not_matching_preflights` 10 と 13）。veil は 1 つの型を両方に使っている。

# B-1174: メッシュ: Istio の `corsPolicy.allowOrigins` が効かない

**状態: 未着手（2026-12-27 起票。F-431 の U3 で直す）**。優先度 P2（バグ）。

- 場所・領域: メッシュ

## 事実

Istio の `corsPolicy.allowOrigins` が効かない。ルートの `typed_per_filter_config` の `filters.http.cors.v3.CorsPolicy`（`allow_origin_string_match` = 1）を、route.v3 の番号（11）の型で読む（`src/mesh/xds/translate.rs` の CorsPolicy の復号・`xds/proto.rs` の型）= 許す origin が常に空 = プリフライトと応答に CORS のヘッダが付かない（閉じる側）。控えの試験は `is_some()` だけを見るので緑だった。`filter_enabled`(7)・`forward_not_matching_preflights`(10) も読まない。出どころ = F-431 の設計の probe

# B-1032: メッシュ（xDS）: 解釈できない設定の素通しの残り

**状態: 未着手（2026-12-24 起票）**。優先度 P3（安全性の束・xDS）。

- 場所・領域: メッシュ

## 事実

メッシュ（xDS）: 解釈できない設定の素通しの残り。`connection_limit` を「受け身」として捨てる・未知の listener filter は `debug!` だけ・JWT の未知の requirement や条件・RBAC の主体の metadata（jwt_authn 以外）・`io.istio.peer_principal` の文字列でない条件・`typed_config` の無い `transport_socket` = 平文・SDS の秘密の SAN の条件・`san_type` を見ない・`FilterChainMatch` の読まない条件・HCM の `common_http_protocol_options` ほか・`is_optional` の無視に気付けない・数の切り詰め（CIDR の `prefix_len as u8` = 256 → 0 = 全部）・RBAC の未知の action ほか（S21〜S30・S35〜S37）。F-431 の仕組みで大半が閉じる見込み = F-431 の後に、残りを 1 単位で。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）

- 2026-12-25: `destination_port_range` の `start >= end` が空の OR になる（B-1023 の 2 回目の見直し）。

- 2026-12-25: （B-1022 の見直し）`proxy_protocol` の受け口フィルタを、受けるのに読まない（`src/mesh/xds/translate.rs`。点検 A2 の S22）= ヘッダの在る接続は 400 か切断（閉じる側）だが、**ヘッダの無い接続は通り、IP の認可が LB のアドレスで決まる**（種類 = バグ・安全性）

## 追記（2026-12-28。F-431 の U4-1）

一部は済み: JWT の未知の要件・`io.istio.peer_principal` の文字列でない照合・`transport_socket_matches` の `transport_socket` の無い項・範囲の外の
CIDR の桁・RBAC の未知の `action`・空の `destination_port_range`・`pattern` の無い `regex_rewrite`・復号できない Wasm の `configuration`。
`connection_limit`・未知の受け口のフィルタは B-1257。

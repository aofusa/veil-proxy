# B-1257: メッシュ: 働きを持つフィルタを黙って読み飛ばす

**状態: 未着手（コードの読み。着手の前に B-1020〜B-1034・F-431 の U4 の「断る」宣言との重なりを確かめる）**。起票 2026-12-27。優先度 P3（安全性）。

- 場所・領域: メッシュ（Istio。`src/mesh/xds/translate.rs`）

## 事実

(a) ネットワークの `connection_limit`（名前だけで読み飛ばす = 接続数の上限が黙って消える）・`set_filter_state`（部分一致。istiod の waypoint の分は veil が代わりにするが、EnvoyFilter の別の鍵〈上流の SNI・SAN の上書き〉は黙って消える）・型の違う `cors`／`fault`（空の設定になる）・受け口のフィルタの未知の物（`local_ratelimit` など）と `proxy_protocol`（`debug!` だけ）。(b) 名前・型 URL の部分一致の読み飛ばし（`metadataexchange`・`grpc_stats`・`alpn`・`peer_metadata`・`set_filter_state`）で、同じ語を名前に持つ別の型のフィルタ（認可を含む）が黙って落ちる。書けるのは EnvoyFilter だけ。直し = 型 URL の全体一致にし、働きを持つ物は鎖（受け口のフィルタは受け口）の単位で断る。

## 仕分け

v0.12.0。理由 = 安全性（P3 でも入れる）。

## 追記（2026-12-28。F-431 の M30）

型 URL の全体の一致と、名前・部分一致で別の型が落ちる所は B-1294 で済み。残り = 働きを持つ物を断る（型の合う `connection_limit`・
`set_filter_state` の未知の鍵・受け口のフィルタの未知の物と `proxy_protocol`）。

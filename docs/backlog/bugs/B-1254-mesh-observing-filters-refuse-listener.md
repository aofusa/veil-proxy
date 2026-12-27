# B-1254: メッシュ: 観測だけのフィルタ（`mongo_proxy` など）で受け口を断る

**状態: 完了（2026-12-27。働きを変える欄の無い `mongo_proxy`・`grpc_web`・HTTP の `dynamic_forward_proxy` は、警告して読み飛ばす。試験 `b1254_*`。実物の制御プレーンでは確かめていない）**。優先度 P2（バグ）。

- 場所・領域: メッシュ（Istio）

## 事実

既定の Istio は、ポート名 `mongo`・`mongo-*` のサービスの受け口に `mongo_proxy`（観測だけ）を足す → veil は受け口を断る（直しの前は平文の素通し = mTLS が当たらない）。`grpc-web` のポートが先頭の HTTP の受け口（`grpc_web`）・DYNAMIC_DNS の HTTP（`http.dynamic_forward_proxy`）は、そのポートの HTTP の全部に及ぶ。

見つけた所 = B-1111 の独立の見直し（2026-12-27）。

## 直し（2026-12-27）

- `mongo_proxy`: `delay`・`emit_dynamic_metadata`・知らない欄が無い時だけ読み飛ばす。在る・復号できない時は鎖を閉じる。
- `envoy.filters.http.grpc_web`・`dynamic_forward_proxy`: 型 URL の全体の一致で読み飛ばす（gRPC-Web の変換はしない）。
- `envoy.clusters.dynamic_forward_proxy` のクラスタは、以前は警告して空の静的なクラスタにしていた。クラスタの単位で断る（そこへのルートは 503）。
- ほかの読めないフィルタは今までどおり断る（単位は鎖。B-1253）。

# B-1160: メッシュ（Linkerd）: `:authority` と違う `host` をそのまま渡す

**状態: 未着手（2026-12-25 起票）**。優先度 P4（安全性）。

- 場所・領域: メッシュ

## 事実

（B-1145 の担当が見つけ、見直しが確かめた。コードの読み・差分の前から）メッシュ（Linkerd）の outbound: `hostnames` の無い表では、HTTP/2 の要求の `:authority` と違う `host` を、相手のプロキシへそのまま渡す（`http2/upstream_mux.rs` の `set_keep_host`・`mesh/upstream.rs`）= 相手が `:authority` で認可するプロキシで、アプリが `Host` に従う時に、認可した名前と違う名前で届く。`hostnames` の在る表は B-1145 で 404。直しの案 = メッシュの HTTP/2 の受け口で、`:authority` と違う `host` を断る（費用 = 要求ごとのヘッダの走査 1 回。測る）。（2026-12-25 仕分け: 安全性 = v0.12.0）

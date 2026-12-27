# B-1186: メッシュ: listener filter の無効化と期限の欄を読まない

**状態: 未着手（2026-12-27 起票。先に再現の試験）**。優先度 P2（バグ）。

- 場所・領域: メッシュ

## 事実

Istio の `ListenerFilter.filter_disabled`(4)・`Listener.listener_filters_timeout`(15)・`continue_on_listener_filters_timeout`(17) を読まない。PeerAuthentication の DISABLE のポートで、アプリが自分で話す TLS は閉じられ（`select_chain` が `None`）、サーバが先に話すプロトコルは 30 秒待って閉じられる見込み（`translate.rs:833-840`・`server.rs:539-557`・`detect.rs:81,290`。読みの推測・実機は未確認）。meshConfig の `protocolDetectionTimeout` も効かない。U3b で宣言を `warn` にする

## 仕分け

v0.12.0。理由 = P2 の不具合（正しい設定で接続が落ちる・止まる）。前から在る

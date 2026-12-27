# B-1185: メッシュ: `mesh-istio` だけの組の `clippy --all-targets` が落ちる

**状態: 完了（2026-12-27。mesh-istio だけ・mesh-linkerd だけの clippy で確かめた）**。優先度 P4（試験・CI・道具）。

- 場所・領域: メッシュ

## 事実

`cargo clippy --all-targets --features mesh-istio`（`mesh-linkerd` 無し）が、試験のビルドの lint 2 件で落ちる: `src/mesh/tcp.rs:983` の要らない `mut`（cab62378・main に在る）・`src/mesh/host_routes.rs:163` の `entries`（Linkerd の試験だけが使う。ae2edcec = p32）。普通のビルドは通る（警告）。CI は `mesh-istio` だけの組を回していない

## 仕分け

v0.12.0。理由 = v0.12.0 で入った退行（lint。片方は p32 から）。直しは 2 行 = 同じレーンの単位で一緒に閉じる

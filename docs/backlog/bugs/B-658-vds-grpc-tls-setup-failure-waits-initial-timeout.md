# B-658: gRPC の VDS の TLS の準備に失敗すると、起動が `initial_fetch_timeout_ms` いっぱい待ってから「期限切れ」で始まる

**状態: 未着手（2026-12-13。B-597 の修正〈fix/v0120-startup-sandbox〉で、最初のスナップショットの待ちの出口を確かめていて見つけた。コードの読み）**

## 事象

- `[vds] transport = "rest"` は、TLS の準備（CA・クライアント証明書・鍵の読み込み）を main がスレッドを作る前に行い、失敗すると
  `[VDS] TLS setup failed: …` を `error!` で出して、待たずに起動を続ける（`src/vds.rs` の `spawn_if_enabled`、`HttpClient::new` の失敗）。
- `transport = "grpc"`（既定）は、同じ準備を VDS のスレッドの中で行う（`src/vds_grpc.rs` の `run_async`、`connector`）。失敗すると
  `warn!` を出してスレッドが終わるが、main は `initial_fetch_timeout_ms` が過ぎるまで待ち、その後に
  `[VDS] no snapshot within initial_fetch_timeout_ms (… ms); starting with the file configuration` を出して起動する。
  VDS のスレッドが panic で終わったときも同じ（期限まで待つ）。
- どちらも VDS はその後動かない（作り直さない）。

## 影響

- 設定の誤り（鍵のパスの誤り等）で、gRPC だけ起動が最大 `initial_fetch_timeout_ms` 遅れ、最後の警告は原因（TLS の準備の失敗）ではなく
  期限切れを示す。ログの水準も REST（error）と gRPC（warn）で違う。

## 案

- gRPC も、TLS の準備（`connector`）を main がスレッドを作る前に行い、失敗したら REST と同じく `error!` を出して待たずに起動する
  （準備は起動のコールドパスで、制御プレーンのスレッドの外へ出しても要求の経路には載らない）。
- または、VDS のスレッドが終わったら待ちを抜ける（`InitialSnapshot` に「VDS が止まった」を足す）。
- 試験: 存在しない `client_key` で gRPC の VDS を `initial_fetch_timeout_ms = 60000` で起動し、すぐに待ち受けが開くこと。

## 関連

- B-597（最初のスナップショットの待ちの出口）・F-211

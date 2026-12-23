# B-877: メッシュの HTTP/1.1 の下流（`src/mesh/http1.rs` の `read_resp_head`。943 行付近）: 上流の 1xx を数の上限なく読み捨てる。ルートの期限が無効だと、1xx を送り続ける上流で要求が終わらない（B-872 が `to_h1` に入れた上限 = 捨てた 1xx の合計が `MAX_HEAD_BYTES` を超えたら 502 = を、こちらにも入れる）

**状態: 直した（2026-12-23。枝 `fix/v0120-b877-b876-mesh-resp-head`。`dev-check` の結果は統合の前に確かめる）**。優先度 P3。

## 内容

- メッシュの HTTP/1.1 の下流（`src/mesh/http1.rs` の `read_resp_head`。943 行付近）: 上流の 1xx を数の上限なく読み捨てる。ルートの期限が無効だと、1xx を送り続ける上流で要求が終わらない（B-872 が `to_h1` に入れた上限 = 捨てた 1xx の合計が `MAX_HEAD_BYTES` を超えたら 502 = を、こちらにも入れる）
- 見つけた所: B-872 の担当（2026-12-23。コードの読みだけ）。場所: `src/mesh/http1.rs` の `read_resp_head`（`early_reply` は 1 秒の期限が在るので対象外）。

## 原因

`read_resp_head` が 101 以外の 1xx を数の上限なく読み捨てていた。

## 直し

捨てた 1xx の合計が `MAX_HEAD_BYTES` を超えたら 502（上流の失敗に数える・再試行しない・接続はプールへ戻さない）。HTTP/1.1 の下流の「大きすぎるヘッダ」は今も 503（`upstream response head too large`）で、変えていない。試験 `b877_interim_then_final`・`b877_endless_interim_responses_are_bounded`。

## 確かめ

- 直す前の木（試験だけのコミット 97d8f39f）の `dev-check`: 51323658662。
- 確かめていないこと: TLS の上流・Linux 以外・kind のメッシュ・性能。

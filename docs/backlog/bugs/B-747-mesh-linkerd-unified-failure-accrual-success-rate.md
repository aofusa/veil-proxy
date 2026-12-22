# B-747: Linkerd の unified failure accrual の成功率の側（`success_rate_threshold`・`decay`・`min_requests`）を読まない

**状態: 未着手（2026-12-22 起票。[B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md) の作業で読まないフィールドを
数えて見つけた。チケットだけ）**

## 事象

- Linkerd の `OutboundPolicy` の `FailureAccrual` の `Unified`（`outbound.proto` の 2 番）を、veil の
  `linkerd::discovery::outlier` は `max_consecutive_failures` と `backoff` だけを読み、consecutive failures と同じに扱う。
  `success_rate_threshold`（1 番）・`decay`（2 番。窓の長さ）・`min_requests`（3 番）を読まない。
- そのため、unified のポリシーで、連続しない失敗が続く（半分ずつ失敗する）エンドポイントを linkerd2-proxy は外すが、veil は
  外さない。`max_consecutive_failures` が 0（連続の側を止めて成功率の側だけを使う）のポリシーは、veil では外れ値検出が無い。

## linkerd2-proxy の振る舞い（参照だけ。`linkerd/app/outbound/src/http/breaker/unified.rs`・`success_rate.rs`、
`linkerd/proxy/client-policy/src/lib.rs`）

- 門は 1 つで、2 つの条件のどちらでも閉じる: 連続した失敗（5xx）が `max_failures` に達した（0 はこの側を止める）か、窓
  （`decay`、既定 10 秒、閾値が 0 でなければ最小の長さがある）の成功率が `threshold`（0.0〜1.0、0 はこの側を止める）を下回り、
  窓に `min_requests` 以上の応答がある。窓は決まった長さの桶の輪で、古い桶は自然に消える（静かな間の後は数え直し）。
- 成功率の側は 429 と gRPC の RESOURCE_EXHAUSTED を失敗に数える。探り（probation）でも、これらは分類が成功でも探りの失敗にする
  （負荷を落としている間に罰を短くしない）。
- 閉じた後の罰・探りは consecutive failures と同じ（B-728）。
- 範囲の外の値（閾値が 0〜1 の外、`min_requests` が 1,000,000 超、短すぎる窓）はポリシーを拒否する。

## 直す案（このチケットでは直さない）

- エンドポイントごとの状態に、窓の桶（成功・全部の数え）を足す。要求の経路の費用（成功のたびに共有の数えを足す）が出るので、
  閾値が 0 でないクラスタだけ数える（`OutlierCfg` で分ける。閾値 0 は今と同じ費用）。桶の回しは時計が要るので、桶の切り替えは
  失敗・外すときの cold の経路か、桶の番号を時刻から決めて書く形にする。
- 429・RESOURCE_EXHAUSTED の扱いは、`Picked::end` の呼び手が応答の分類を渡す形が要る（今は `status_5xx`・`gateway_error` だけ）。

## 関連

- [B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md)（読む・読まないフィールドの表）
- `FailureAccrual.ejection`（`EjectionConfig.min_ready_endpoints`）は linkerd2-proxy も読まない（制御プレーンも送らない）ので、
  このチケットの対象ではない。`ExponentialBackoff.respect_retry_after_hint` も linkerd2-proxy は読まない。

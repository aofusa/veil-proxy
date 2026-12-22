# B-748: メッシュ（Envoy の形）の外れ値検出が、成功率・失敗の割合・内側の失敗の分離・劣化の検出を実装しない

**状態: 未着手（2026-12-22 起票。[B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md) の作業で読まないフィールドを
数えて見つけた。チケットだけ）**

## 事象

veil の `translate::outlier_detection` は、Envoy の `OutlierDetection` のうち連続 5xx・連続ゲートウェイの失敗の検出だけを
実装する（B-728 の表）。次の検出とフィールドは読まない。振る舞いが Envoy と変わるものだけを挙げる。

| フィールド（番号） | Envoy の振る舞い（参照だけ。`source/common/upstream/outlier_detection_impl.cc`） | veil | Istio で起きるか |
|---|---|---|---|
| 成功率の検出: `enforcing_success_rate`（6、既定 100）・`success_rate_minimum_hosts`（7、5）・`success_rate_request_volume`（8、100）・`success_rate_stdev_factor`（9、1900） | `interval` ごとに、要求が `request_volume` 以上のホストが `minimum_hosts` 以上あれば、成功率が「平均 − 標準偏差 × factor / 1000」を下回るホストを外す（`processSuccessRateEjections`）。既定で有効 | 外さない | 起きない（Istio は常に `enforcing_success_rate: 0`） |
| 失敗の割合の検出: `failure_percentage_threshold`（16、85）・`enforcing_failure_percentage`（17、0）・`enforcing_failure_percentage_local_origin`（18、0）・`failure_percentage_minimum_hosts`（19、5）・`failure_percentage_request_volume`（20、50） | 失敗の割合が閾値以上のホストを外す。強制の既定 0 で、既定では外さない | 外さない | 起きない（Istio は書かない） |
| 内側の失敗の分離: `split_external_local_origin_errors`（12）・`consecutive_local_origin_failure`（13、5）・`enforcing_consecutive_local_origin_failure`（14、100）・`enforcing_local_origin_success_rate`（15、100） | 真なら、接続の失敗・タイムアウト（内側の失敗）を 5xx・ゲートウェイの数えに入れず、別の連続の数え（13 番の回数で外す）と成功率に数える | 分けない（内側の失敗を 5xx とゲートウェイの両方に数える。分離しない Envoy の既定と同じ） | 起きる: DestinationRule の `splitExternalLocalOriginErrors: true`（と `consecutiveLocalOriginFailures`）。veil は接続の失敗を `consecutive5xxErrors` に数えて外し、`consecutiveLocalOriginFailures` の回数では外さない |
| 劣化の検出: `detect_degraded_hosts`（26、false） | 真なら、`x-envoy-degraded` の付いた応答のホストを劣化（`DEGRADED_OUTLIER_DETECTION`）として、外す時間と同じ形で優先度を下げる | 見ない | 起きない（Istio は書かない） |
| 戻す時刻: `interval`（2） | 罰が明けた後の最初の `interval` の見回りで戻す（罰は実質 `interval` まで長い） | 罰の終わりちょうど（次に選ばれたとき）に戻す | 起きる（差は最大 `interval`） |

## 直す案（このチケットでは直さない）

- 内側の失敗の分離（Istio で起きる）: `Picked::end` の呼び手が、上流の答え（応答の状態）と内側の失敗（接続の失敗・タイムアウト）を
  分けて渡す形が要る（今は `end(false, true)` で区別しない）。[B-735](B-735-mesh-outlier-counters-differ-from-envoy.md) の
  1 語に 3 つ目の数えを入れる（成功の経路は 1 回の読みのまま）。
- 成功率・失敗の割合: 要求ごとの成功・全部の数え（共有の書き込み）と `interval` の見回り（制御のスレッド）が要る。検出の設定が
  ある（強制の割合が 0 でない）クラスタだけ数える形にして、ほかのクラスタの費用を変えない。
- 戻す時刻の差は、利用者が気づく差ではない（罰が少し短い）ので、直すなら見回りを足すより文書に書く。

## 関連

- [B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md)（読む・読まないフィールドの表）・
  [B-734](B-734-mesh-outlier-enforcing-percentages-ignored.md)（Istio が書くフィールドの表）

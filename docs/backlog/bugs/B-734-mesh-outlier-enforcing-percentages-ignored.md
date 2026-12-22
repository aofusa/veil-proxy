# B-734: メッシュの外れ値検出が強制の割合（`enforcing_consecutive_5xx`・`enforcing_consecutive_gateway_failure`）を読まない

**状態: 未着手（2026-12-22 起票。[B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md) の作業で読まない
フィールドを数えて見つけた。v0.8.0 から）**

## 事象

- veil の `translate::cluster` は `OutlierDetection` の `enforcing_consecutive_5xx`（5 番）・
  `enforcing_consecutive_gateway_failure`（11 番）を使わず、回数に達したら必ず外す。
- `consecutive_gateway_failure`（10 番）が無ければ 0（検出しない）と読む（Envoy の既定は 5 回。下）。

## Envoy の振る舞い（参照だけ）

- `api/envoy/config/cluster/v3/outlier_detection.proto` と `source/common/upstream/outlier_detection_impl.cc` の
  `DetectorConfig`: `enforcing_consecutive_5xx` の既定は 100、`enforcing_consecutive_gateway_failure` の既定は 0、
  `consecutive_gateway_failure` の既定は 5。
- 回数に達すると、`ejectHost` が上限（[B-733](B-733-mesh-max-ejection-percent-differs-from-envoy.md)）の内なら
  `enforceEjection` が `runtime.featureEnabled(…, 強制の割合)`（割合の確からしさ。100 は必ず、0 は外さない）で外すかを決める。
  外さなくても、回数に達した数えは 0 にする。
- そのため、`OutlierDetection` を書いただけのクラスタ（ゲートウェイの失敗の欄なし）は、502・503・504 が 5 回続いても
  ゲートウェイの検出では外さない（5xx の検出の 5 回で外す）。

## Istio が書くもの（`pilot/pkg/networking/core/cluster_traffic_policy.go` の `applyOutlierDetection`、1.31.1）

| DestinationRule の `outlierDetection` | Envoy の `OutlierDetection` |
|---|---|
| （いつも） | `enforcing_success_rate: 0`（成功率の検出を止める） |
| `consecutive5xxErrors: v`（書いたとき） | `consecutive_5xx: v`、`enforcing_consecutive_5xx`: `v > 0` なら 100、0 なら 0 |
| `consecutiveGatewayErrors: v`（書いたとき） | `consecutive_gateway_failure: v`、`enforcing_consecutive_gateway_failure`: `v > 0` なら 100、0 なら 0 |
| `interval` | `interval` |
| `baseEjectionTime` | `base_ejection_time` |
| `maxEjectionPercent`（0 より大きいとき） | `max_ejection_percent`（0 は書かない = 既定 10 %） |
| `splitExternalLocalOriginErrors: true` | `split_external_local_origin_errors: true`、`enforcing_local_origin_success_rate: 0`、`consecutiveLocalOriginFailures` が 0 より大きければ `consecutive_local_origin_failure` とその強制 100（veil は読まない。[B-748](B-748-mesh-envoy-outlier-detectors-not-implemented.md)） |
| `minHealthPercent` | クラスタの `common_lb_config.healthy_panic_threshold`（外れ値検出ではない） |

- Istio は `max_ejection_time`・`max_ejection_time_jitter`・`always_eject_one_host`・失敗の割合の検出・`detect_degraded_hosts` を
  書かない。
- Istio の書く強制の割合は 0 か 100 だけ。0 のときは回数も 0 なので、今の veil でも同じに動く（回数 0 は検出しない）。違いが
  出るのは、Istio 以外の xDS（強制の割合を 1〜99 にする・回数だけ書いて強制の割合を 0 にする）と、`consecutive_gateway_failure`
  を書かずに強制の割合だけを書く設定。

## 直す案

- `translate::outlier_detection` で 5 番・11 番を読み（既定 100・0、100 で止める）、`OutlierCfg` に強制の割合を 2 つ足す
  （Linkerd の形は 100）。`consecutive_gateway_failure` の既定を Envoy と同じ 5 にする（強制の既定 0 なので、既定では外さない）。
- `upstream::failed`（失敗のときだけ通る `#[cold]`）が、どちらの検出が回数に達したかを `upstream::try_eject` に渡し、上限の内なら
  `割合 < 100` のときだけ乱数を引く。割合が 0 の検出は数えなくてよい（Envoy は `ejections_detected_*` の統計に出すが、veil に
  この統計は無い）。
- [B-735](B-735-mesh-outlier-counters-differ-from-envoy.md)（2 つの数え）と同じ関数なので、一緒に直す。

## 確かめの案

- 100 % は必ず・0 % は外さない・50 % は多数回の比。ゲートウェイの失敗は Envoy の既定（5 回・0 %）では外さず、強制 100 % なら
  5 回で外す（4 回では外さない）。既定と読み、フィクスチャ（istiod は `enforcing_consecutive_5xx: 100` を送る）。

## 関連

- [B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md)・[B-733](B-733-mesh-max-ejection-percent-differs-from-envoy.md)・
  [B-735](B-735-mesh-outlier-counters-differ-from-envoy.md)

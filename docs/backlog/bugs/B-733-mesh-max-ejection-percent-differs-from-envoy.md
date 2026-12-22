# B-733: メッシュの外れ値検出の上限（`max_ejection_percent`）が Envoy と違う（いつも 1 つは外す・0 % を 1 % に読む・`always_eject_one_host` を読まない）

**状態: 修正済み（2026-12-22、fix/v0120-b728-outlier。[B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md) の
作業で Envoy のコードを読んで見つけた。同じ関数の直しに含めた。v0.8.0 から）**

## 事象

- veil の `upstream::Picked::end` は、回数に達したエンドポイントを
  `(外れている数 + 1) × 100 ≤ 全部の数 × max(max_ejection_percent, 1)` **か、外れているものが無いとき**に外した。
- そのため、Istio の既定（`max_ejection_percent` 10 %）でエンドポイントが 10 未満のクラスタでも、いつも 1 つは外した。
  `max_ejection_percent: 0` は 1 % として扱い、やはり 1 つは外した。

## Envoy の振る舞い（参照だけ）

- 確かめた所（2026-12-22、main の `source/common/upstream/outlier_detection_impl.cc`）: `DetectorConfig` の構築子（既定
  `DEFAULT_MAX_EJECTION_PERCENT` = 10・`always_eject_one_host` = false）、`DetectorImpl::ejectHost`・`onConsecutiveErrorWorker`。
  `outlier_detection.proto` の説明も、値にかかわらず 1 つ外すのは `always_eject_one_host` が有効なときと書く。
- `DetectorImpl::ejectHost`: 外すのは、外れているものに 1 足した割合
  `100 × (外れている数 + 1) / ホストの数` が `min(max_ejection_percent, 100)` 以下のときか、`always_eject_one_host`
  （`OutlierDetection` の 25 番、既定 false）が真で外れているものが無いときだけ。外さないときは `ejections_overflow` を数える。
- 0 % は（`always_eject_one_host` でなければ）外さない。「いつも 1 つは外す」のは `always_eject_one_host` のときだけ。
- 外さなかったときも、回数に達した数えは 0 にする（`onConsecutiveErrorWorker`）。

## Istio が送るもの（確かめ）

- `pilot/pkg/networking/core/cluster_traffic_policy.go`（1.31.1）の `applyOutlierDetection`: DestinationRule の
  `maxEjectionPercent` が 0 より大きいときだけ `max_ejection_percent` を書く（0 は書かない = Envoy の既定 10 %）。
  `always_eject_one_host` は書かない（Istio の API に無い）。
- フィクスチャ（`tests/fixtures/istio/1.31.1/client` の fortio のクラスタ。DestinationRule は `maxEjectionPercent: 50`）:
  `max_ejection_percent` は 50、25 番は無い。
- Istio の E2E（`tools/k8s/kind-e2e.sh`）・フィクスチャの試験で、前の「いつも 1 つは外す」に頼るものは無い（外れ値検出を
  確かめる Istio の E2E は無い）。

## Linkerd

- linkerd2-proxy に外れの上限は無い（`EjectionConfig.min_ready_endpoints` は linkerd2-proxy も読まない。B-728 の表）。veil の
  Linkerd の形は 100 % で、上限は効かない（変えていない）。

## 直し方

- `translate::outlier_detection` が `always_eject_one_host`（`BoolValue`）を読み、`OutlierCfg::always_eject_one` に入れる。
  `max_ejection_percent` は 100 で止める。
- `upstream::try_eject`（回数に達したときだけ通る）: `(外れている数 + 1) × 100 ≤ 全部の数 × max_ejection_percent` か、
  `always_eject_one` で外れているものが無いときだけ外す（`max(…, 1)` と無条件の 1 つを除いた）。回数に達した数えは外さなくても
  0 にする（前は外したときだけ 0 にしたので、上限で外せない間は失敗のたびに全部のエンドポイントを数え直した）。
- 上限は、外す瞬間に外れているものを数えて決める。Envoy は主スレッド 1 つで決めるので超えない。veil はワーカーごとに決めるので、
  N ワーカーが別々のエンドポイントで同時に数えると、最大 N−1 個まで超え得る（`always_eject_one` の 1 つも同じ。前から。ロック
  を足さないために残す）。
- 利用者に見える: Istio の既定（10 %）でエンドポイントが 10 未満なら、Envoy と同じく外さなくなる。外したいときは
  DestinationRule の `outlierDetection.maxEjectionPercent` を上げる（2 つのエンドポイントの 1 つなら 50 以上）。`mesh.md` に書いた。
- 理由（main の判断）: 上限は利用者が容量を守るためのもの（過負荷の 3 つのうち 1 つを外すと過負荷がひどくなる）で、置き換えの
  データプレーンは同じ DestinationRule で Envoy と同じことをする。

## 試験

- `mesh::upstream::tests::b733_ejection_cap_follows_envoy`: 10 % は 1・2・9 つなら外さず、10・19 なら 1 つ、20 なら 2 つ。0 % は
  3 つでも 100 でも外さない。`always_eject_one` なら 10 %・0 % の 3 つで 1 つ。2 つの 50 % は 1 つ、3 つの 66 % は 1 つ・67 % は 2 つ、
  100 % は全部。外さなくても数えは 0 になる。
- `mesh::xds::translate::tests::outlier_detection_is_read_like_envoy`: 既定 10 %・0 は 0 のまま・`always_eject_one_host` の読み・
  100 で止める。

## 受け入れ条件

- 同じ `OutlierDetection` で、外すかどうかが Envoy の `ejectHost` と同じ。

## 関連

- [B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md)・[B-734](B-734-mesh-outlier-enforcing-percentages-ignored.md)・
  [B-735](B-735-mesh-outlier-counters-differ-from-envoy.md)

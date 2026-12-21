# B-728: メッシュの外れ値検出で、外した後の戻し方が Linkerd・Envoy と違う（罰の後に探りの 1 回だけを通さない・外すたびに外す時間が延びない）

**状態: 未着手（2026-12-21 起票。B-710 の調べで見つかった。チケットだけ。設計の案は main の判断待ち）**

## 事象

- veil: `upstream::Picked::end` は、連続した失敗が `OutlierCfg` の回数（Linkerd は `max_failures`、Envoy は `consecutive_5xx`・
  `consecutive_gateway_failure`）に達すると `ejected_until_ms = now + base_ejection` を書き、数えを 0 に戻す。時間が過ぎると、
  そのエンドポイントは普通に選ばれ、また同じ回数の失敗で外れる。外す時間は毎回同じ。
- B-710 の調べの実行（Linkerd の E2E。外す時間 30 秒・3 回の失敗）では、通った回でも、外して 30 秒ほど後に失敗する方へまた 3 回
  届いて外し直した（実行 50694217857 の外し 23:37:33.539 と 23:38:04.425、50696342434 の 23:55:19.401 と 23:55:49.664）。壊れた
  上流は、外す時間ごとに回数分の失敗を客へ返し続ける。

## Linkerd（linkerd2-proxy）との違い

- linkerd2-proxy の consecutive failure accrual（`linkerd/app/outbound/src/http/breaker/consecutive_failures.rs` の
  `ConsecutiveFailures`。`run` が `open`・`closed`・`probation` を回す。参照だけ）:
  - 門が開いている間は、成功で数えを 0 に、失敗で 1 足し、`max_failures` に達したら門を閉じる。
  - 閉じている間は、ポリシーの `failure_accrual` の `backoff`（`ExponentialBackoff`: 最小・最大・ゆらぎ）の次の時間だけ待つ。
    その間の応答は数えない。
  - 待った後は `probation`: 要求を 1 つだけ通す（`gate.limit(1)`）。その 1 回が成功なら門を開け（数えは 0 から）、失敗なら
    また閉じて次の（倍の）時間を待つ。待つ時間は門が開くまで倍々で延び（最大まで）、開いた後に次に閉じたときは最小から。
  - 門の閉じたエンドポイントは釣り合わせで準備のできていないものとして扱われ、選ばれない。
- veil との違い:
  - (a) 罰の後に探りの 1 回だけを通さず、全部の要求の候補に戻す。壊れたままのエンドポイントへ `max_failures` 回の要求が届いて
    から外れる（上の実行の 30 秒ごとの 3 回）。
  - (b) 探りが失敗しても罰が延びない。`linkerd::discovery::outlier` は `min_backoff` だけを読み（無ければ 1 秒）、
    `max_backoff` を読まない。veil の `linkerd::proto::ExponentialBackoff` にはゆらぎの欄も無い。

## Envoy（Istio）との違い

- Envoy の外れ値検出（`config.cluster.v3.OutlierDetection`。文書 intro/arch_overview/upstream/outlier）: 外す時間は
  `base_ejection_time`（既定 30 秒）× そのホストが続けて外された回数で、`max_ejection_time`（既定 300 秒か `base_ejection_time`
  の大きい方）で止まり、`max_ejection_time_jitter`（既定 0）を足す。外されていないホストは `interval`（既定 10 秒）ごとの確かめの
  たびに回数を 1 減らす。外す時間が過ぎたホストは釣り合わせへ戻る（探りは無い）。
- veil との違い:
  - (c) 外す時間が一定（`base_ejection` だけ）。`max_ejection_time`・`max_ejection_time_jitter` を読まず、`interval` は
    `OutlierCfg` に持つが使っていない。壊れたままのホストは 30 秒ごとに戻り、`consecutive_5xx` 回（既定 5）の失敗を客へ返す。

## 設計の案（main の判断へ）

- エンドポイントごとの状態（`EndpointState`）に、続けて外した回数 `ejections: AtomicU32` と、戻した時刻（Envoy の回数の減り
  を後で数えるため）を足す。外れの表し方は今の `ejected_until_ms` の 1 つの `u64` のまま、読み方を 3 つにする: 0 = 外して
  いない（戻った）、`> now` = 外している、`0 < v ≤ now` = 罰が明けた（Linkerd は探り待ち）。
- 選ぶ側（`pick` の `usable`）:
  - 外したことの無いエンドポイント: `v == 0` で使える。今の `v > now` の比べと同じ 1 回の読みで、分岐が 1 つ増えるだけ。
  - `v > now`: 使えない（今と同じ）。
  - `0 < v ≤ now`（罰が明けた。罰 1 回につき 1 度だけ通る cold の経路）: Linkerd の形では、`ejected_until_ms` の
    `compare_exchange(v, now + 探りの期限)` に勝った 1 つの要求だけが探りとして選び、ほかは使えないもののまま。Envoy の形では
    `v` を 0 にして普通に選ぶ（戻した時刻を書く）。
- 終わる側（`Picked::end`）:
  - Linkerd: 探りが成功なら `v = 0`・`ejections = 0`。失敗なら `ejections` を 1 足し、
    `v = now + min(min_backoff × 2^ejections, max_backoff)`（ゆらぎを掛ける）。
  - Envoy: 外すとき、戻してから過ぎた `interval` の数だけ `ejections` を減らしてから 1 足し（時計の仕事を足さずに後で数える）、
    `v = now + min(base × ejections, max) + ゆらぎ`。
  - 探りの要求が終わらずに捨てられる（中断・`Picked` の Drop）と門が閉じたままになるので、Drop で探りを返す（`v` を明けた値に
    戻す）か、探りの期限（接続と要求の時間切れ）を過ぎたら次の要求が引き継ぐ。
- 要求の経路の費用: 外したことの無いエンドポイントは今と同じ 1 回の読みと比べ 1 つ。共有の書き込みは、罰が明けたときの
  `compare_exchange`（罰 1 回につき 1 つ）と、外す・戻すときだけ。確保は無い。今の `Picked::end` は成功のたびに失敗の数えへ 0 を
  書く（共有の書き込み）ので、読んで 0 でないときだけ書く形にすると同じ変更で減らせる。
- 残る違い（判断が要る）: veil は全部のエンドポイントが使えないとき 1 つを返す（パニック。Envoy の形）。linkerd2-proxy の
  釣り合わせは、準備のできたエンドポイントが無いと要求を待たせて failfast の時間で失敗させる（と読んでいる。確かめていない）。

## 確かめの案

- 単体: 外した後の罰の間は選ばない・罰が明けたら同時の 2 つのうち 1 つだけが探り・探りの失敗で罰が倍（最大まで）・成功で戻り、
  次の罰は最小から。Envoy の形は外すたびに時間が延びる・最大で止まる・`interval` ごとに減る。
- E2E: Linkerd の failure accrual の確かめに、罰の後に失敗する方へ届くのは 1 回だけ、を足す（今は 30 秒後に 3 回）。

## 関連

- [B-710](B-710-mesh-pick-returns-unusable-endpoint.md)（見つけた調べ）・F-218（外れ値検出の状態の引き継ぎ）・F-223（Linkerd の
  互換）

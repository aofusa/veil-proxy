# B-728: メッシュの外れ値検出で、外した後の戻し方が Linkerd・Envoy と違う（罰の後に探りの 1 回だけを通さない・外すたびに外す時間が延びない）

**状態: 修正済み（2026-12-22、fix/v0120-b728-outlier。Linkerd の形は罰の後に探りの 1 要求だけを通し、探りの失敗で罰を倍にする
〈最大まで・ゆらぎ〉。Envoy の形は外す時間を続けて外した回数で延ばす〈`max_ejection_time` まで・ゆらぎ・`interval` ごとに減る〉。
起票は 2026-12-21、B-710 の調べ。外れの上限は [B-733](B-733-mesh-max-ejection-percent-differs-from-envoy.md) で同時に直した。
kind の上の E2E は統合の後）**

## 事象

- veil: `upstream::Picked::end` は、連続した失敗が `OutlierCfg` の回数（Linkerd は `max_failures`、Envoy は `consecutive_5xx`・
  `consecutive_gateway_failure`）に達すると `ejected_until_ms = now + base_ejection` を書き、数えを 0 に戻した。時間が過ぎると、
  そのエンドポイントは普通に選ばれ、また同じ回数の失敗で外れた。外す時間は毎回同じだった。
- B-710 の調べの実行（Linkerd の E2E。外す時間 30 秒・3 回の失敗）では、通った回でも、外して 30 秒ほど後に失敗する方へまた 3 回
  届いて外し直した（実行 50694217857 の外し 23:37:33.539 と 23:38:04.425、50696342434 の 23:55:19.401 と 23:55:49.664）。壊れた
  上流は、外す時間ごとに回数分の失敗を客へ返し続けた。v0.8.0 から。

## 参照の振る舞い（参照だけ。コードは写していない）

- linkerd2-proxy の consecutive failure accrual（`linkerd/app/outbound/src/http/breaker/consecutive_failures.rs` の
  `ConsecutiveFailures`。`run` が `open`・`closed`・`probation` を回す）: 門が開いている間は成功で数えを 0 に、失敗で 1 足し、
  `max_failures` に達したら門を閉じる。閉じている間は `backoff`（`linkerd/exp-backoff/src/lib.rs` の `ExponentialBackoff`:
  `min × 2^n` を `max` で止め、`[0, base × jitter]` の一様なゆらぎを足し、足して `max` を超えない）の次の時間だけ待ち、その間の
  応答は数えない。待った後は `probation`: 要求を 1 つだけ通す（`gate.limit(1)`）。成功なら門を開け、失敗ならまた閉じて次の
  （倍の）時間を待つ。待つ時間の列は閉じるたびに作り直すので、開いた後に次に閉じたときは最小から。探りに期限は無い。
- Envoy（`source/common/upstream/outlier_detection_impl.cc`）: `ejectHost` は外した回数 `ejectTimeBackoff` を
  `n × base < max + base` の間だけ 1 足し、`checkHostForUneject` は `min(base × n, max_ejection_time) + ゆらぎ` が過ぎたら
  `interval` ごとの見回りで戻す（探りは無い。戻すときに連続の数えを全部 0 に）。ゆらぎは外すたびに
  `random % (max_ejection_time_jitter + 1)` ミリ秒。外されていないホストの回数は、戻してから `interval` 以上たった見回りのたびに
  1 減る。`max_ejection_time` が `base_ejection_time` より短い設定は拒否する（`DetectorImpl::create`）。

## 直し方

- 外れの 1 語（`EndpointState::ejected_until_ms`）を 3 通りに読む: 0 = 外していない・戻した、`> 今` = 外している、
  `0 < v ≤ 今` = 外す時間が過ぎた。最下位のビットは、罰（0）と Linkerd の探りの最中（1。値は探りの期限）を分ける。外していない
  エンドポイントの選択（`usable`）は、この 1 回の読みと 0 との比べだけで、時計を読まない。0 でないときだけ `#[cold]` の
  `time_over` を通る。
- `EndpointState` に `ejections`（続けて外した回数。Envoy の `ejectTimeBackoff`、Linkerd の罰の回数）と `readmitted_ms`
  （戻した時刻）を足した。
- 選んだ後（`pick`）: 選んだものの外れの 1 語が 0 でないときだけ `#[cold]` の `settle` を通る。時間が過ぎていれば、Envoy の形は
  0 を、Linkerd の形は探りの期限を `compare_exchange` で書く。Linkerd の形で勝った 1 つの要求だけが探り（`Picked::probe` に
  書いた値を持つ）。負けた要求は、使えるものがある間は選び直す。
- Linkerd の形（`Readmit::Linkerd`。`linkerd::discovery::outlier` が `max_backoff`・`jitter_ratio` も読む）:
  - 罰 = `min(min_backoff × 2^n, max_backoff)` + `[0, その × jitter_ratio]` のゆらぎ（足して `max_backoff` を超えない）。
    `n` は今までの罰の回数（最初の罰は 0）。
  - 探りの成功で戻し（数えは 0。罰の回数は次に外すときに最初から数えるので、戻すときには書かない）、失敗で次の罰。
  - 結果の無い探り（`Picked::abandon`、`end`・`abandon` を呼ばずに捨てた `Picked` の Drop）は返し、次の要求がすぐ探りを取れる。
    後の探り・結果の決まった後の状態は書き換えない。クライアントが要求の本文の途中で切った探りも返す
    （[B-755](B-755-mesh-client-body-abort-counted-as-upstream-failure.md)）。
  - 終わらない探りは、`PROBE_DEADLINE_MS`（10 秒）を過ぎたら次の要求も探りとして通し、**先に出た結果で決める**。前の探りの結果を
    捨てる形にすると、どの要求も 10 秒より長いエンドポイント（長いストリーム・時間切れまで待つ上流）が、戻れない・罰が
    延びないままになる。後から出た結果は、探りの段が終わっていれば普通の要求として扱う（罰を 2 回進めない）。
    先に出た結果で決めるのは、同じ罰の後の探りの間だけ: `Picked::probe` は罰の通しの回数（`EndpointState::penalties`）の下の
    16 ビットを持ち、その後に別の罰が始まっていれば、前の探りの結果は捨てる（後の探りの段を終わらせず、罰も延ばさない）。
    linkerd2-proxy の探りに期限は無い。
  - 罰の間・探りの最中・探り待ちの間の、探りでない要求の結果は数えず、戻しも外しもしない。linkerd2-proxy は、罰の間に届いた
    応答は捨てるが、`probation` の間は届いた次の応答 1 つで決めるので、外す前に送った要求の応答が先に届くとそれが結果になる。
    veil は探りとして送った要求の結果だけで決める（ガイドの違いの節に書いた）。
- Envoy の形（`Readmit::Envoy`。`translate::outlier_detection` が `max_ejection_time`・`max_ejection_time_jitter` を読む）:
  - 外す時間 = `min(base_ejection_time × 外した後の回数, max_ejection_time)` + `[0, max_ejection_time_jitter]` ミリ秒。回数は
    `n × base < max + base` の間だけ増える。`max_ejection_time` の既定は 300 秒と base の大きい方で、base より短い設定は拒否する
    （Envoy と同じ。NACK）。
  - 回数の減りは、外すときに、戻した時刻（まだ選ばれていなければ時間の過ぎた時刻）から過ぎた `interval` の数だけまとめて引く
    （Envoy は見回りのたびに 1 引く。時計の仕事をデータプレーンに足さない）。
  - 探りは無い。時間が過ぎたら次に選ばれたときに戻す。過ぎて戻す前の失敗は数える（Envoy では見回りで戻った後）。
- 費用（コードの読み。命令数は測っていない）: 外していないエンドポイントの選択は、候補ごとの読みと 0 との比べ（前は今との比べ）と、
  選んだ 1 つの読み直しと比べ 1 つ。選択ごとの時計の読み（`now_ms`）は無くなった。`Picked` の `end` と Drop に、探りかの比べ
  （自分のフィールド）が 1 つずつ増えた。共有の書き込みは、時間が過ぎたときの `compare_exchange` と、外す・戻すときだけ。
  確保・ロックは無い。
- `Picked::end` の成功は、失敗の数えを読んで 0 でないときだけ 0 を書く（前は成功のたびに共有の語へ書いた）。

## 残る違い

- 全部のエンドポイントが使えないとき、veil は 1 つを返す（パニック。Envoy の形。結果は数えない）。linkerd2-proxy は、使える
  ものが無い釣り合わせを failfast にして要求を失敗させる（`linkerd/app/outbound/src/http/concrete.rs` の説明で確かめた）。Istio は
  既定で `healthy_panic_threshold` を 0 にする（`applyOutlierDetection` の `minHealthPercent`）ので、Envoy もパニックにせず要求を
  失敗させる（veil は `healthy_panic_threshold` を読まない）。変えていない。`mesh.md` に書いた。
- Envoy は外すかどうかを主スレッド 1 つで決める。veil はワーカーごとに決めるので、別々のエンドポイントが同じ瞬間に回数に
  達すると、どれも「まだ上限の内」と読んで外し、N ワーカーで最大 N−1 個まで上限を超え得る（`always_eject_one` の 1 つも同じ。
  前から）。

## `Picked` の使い方（呼び手がすること）

- `pick` が返す `Picked` に `probe: Cell<u64>`（`pub`。0 は探りでない）を足し、`Drop` を実装した（`Picked` を構造体の式で作る
  ところは `probe: Default::default()` を足す。今は `hbone` だけ。フィールドを外へ移す分解はできない）。ほかのフィールドと
  `begin`・`end(status_5xx, gateway_error)`・`with_request_host` の形は変えていない。
- `begin` を呼んだら、要求の終わりにちょうど 1 回、次のどちらかを呼ぶ:
  - `end(status_5xx, gateway_error)`: 上流が答えた（応答の状態）か、上流の側で失敗した（接続できない・リセット・タイムアウトは
    `end(false, true)`）。両方偽は成功で、探りなら戻す。上流が答えた後に客が切れた・Wasm のローカル応答に替わったときも、
    上流の状態で呼ぶ。
  - `abandon()`（新しい）: 上流の答えが無い終わり（下流の本文の誤りなど）。同時要求数だけを戻し、外れ値検出には数えず、探りなら
    返す。
- このチケットで替えた呼び手: 下流の不正な chunked（`http1.rs`）・宣言と合わない本文（`h2.rs` の `to_h1`）は `abandon()`
  （途中で切れた本文・上流への書き込みの失敗との見分けは B-755）、応答のヘッダを客へ書けなかった終わり（`http1.rs`・`h2.rs` の `to_h1`）は上流の状態で `end`。前はどれも
  `end(false, false)`（成功）で、探りなら壊れたエンドポイントを戻した。Wasm のローカル応答の `end(false, false)` は、Wasm の束の
  枝が上流の状態に直している。
- どちらも呼ばずに `Picked` を捨てると（フューチャの取り消し）、探りは Drop で返る。同時要求数は戻らない（今と同じ）。

## 読む・読まないフィールド

### Envoy の `config.cluster.v3.OutlierDetection`（`api/envoy/config/cluster/v3/outlier_detection.proto`）

| 番号 | フィールド | Envoy の既定 | veil |
|---|---|---|---|
| 1 | `consecutive_5xx` | 5 | 読む |
| 2 | `interval` | 10 秒 | 読む（外した回数の減り）。Envoy は見回りの周期でもあり、罰が明けた後の最初の見回りで戻す。veil は罰の終わりちょうど（次に選ばれたとき）に戻す |
| 3 | `base_ejection_time` | 30 秒 | 読む |
| 4 | `max_ejection_percent` | 10 | 読む（[B-733](B-733-mesh-max-ejection-percent-differs-from-envoy.md) で Envoy と同じ比べに） |
| 5 | `enforcing_consecutive_5xx` | 100 | 読まない（[B-734](B-734-mesh-outlier-enforcing-percentages-ignored.md)） |
| 6 | `enforcing_success_rate` | 100 | 読まない（成功率の検出が無い。[B-748](B-748-mesh-envoy-outlier-detectors-not-implemented.md)。Istio は常に 0） |
| 7 | `success_rate_minimum_hosts` | 5 | 読まない（B-748） |
| 8 | `success_rate_request_volume` | 100 | 読まない（B-748） |
| 9 | `success_rate_stdev_factor` | 1900 | 読まない（B-748） |
| 10 | `consecutive_gateway_failure` | 5 | 読む（無ければ 0 = 検出しない。[B-734](B-734-mesh-outlier-enforcing-percentages-ignored.md)。数え方は [B-735](B-735-mesh-outlier-counters-differ-from-envoy.md)） |
| 11 | `enforcing_consecutive_gateway_failure` | 0 | 読まない（B-734） |
| 12 | `split_external_local_origin_errors` | false | 読まない（B-748。true なら接続の失敗・タイムアウトを 5xx に数えず別の数えへ） |
| 13 | `consecutive_local_origin_failure` | 5 | 読まない（B-748） |
| 14 | `enforcing_consecutive_local_origin_failure` | 100 | 読まない（B-748） |
| 15 | `enforcing_local_origin_success_rate` | 100 | 読まない（B-748） |
| 16 | `failure_percentage_threshold` | 85 | 読まない（B-748） |
| 17 | `enforcing_failure_percentage` | 0 | 読まない（B-748。既定では検出しない） |
| 18 | `enforcing_failure_percentage_local_origin` | 0 | 読まない（B-748） |
| 19 | `failure_percentage_minimum_hosts` | 5 | 読まない（B-748） |
| 20 | `failure_percentage_request_volume` | 50 | 読まない（B-748） |
| 21 | `max_ejection_time` | 300 秒と base の大きい方 | 読む（このチケット。base より短いものは拒否） |
| 22 | `max_ejection_time_jitter` | 0 | 読む（このチケット） |
| 23 | `successful_active_health_check_uneject_host` | true | 読まない（veil のメッシュには能動の健康確認が無い。振る舞いは変わらない） |
| 24 | `monitors` | なし | 読まない（隠しの拡張の監視） |
| 25 | `always_eject_one_host` | false | 読む（B-733） |
| 26 | `detect_degraded_hosts` | false | 読まない（B-748。`x-envoy-degraded` の応答のホストを劣化として扱う） |

Istio 1.31.1 が DestinationRule から書くのは 1〜6・10〜15（`applyOutlierDetection`。[B-734](B-734-mesh-outlier-enforcing-percentages-ignored.md) の表）。

### Linkerd の `io.linkerd.proxy.outbound`（linkerd2-proxy-api の `outbound.proto`）

| メッセージ | フィールド | linkerd2-proxy | veil |
|---|---|---|---|
| `FailureAccrual` | `kind`（1 `ConsecutiveFailures`・2 `Unified`） | 読む | 読む |
| `FailureAccrual` | `ejection`（3。`EjectionConfig.min_ready_endpoints`） | 読まない（`linkerd/proxy/client-policy` の変換が範囲の外とする。制御プレーンも `None` を送る） | 読まない（同じ） |
| `ConsecutiveFailures` | `max_failures` | 読む | 読む |
| `ConsecutiveFailures` | `backoff` | 読む（無ければポリシーを拒否） | 読む（無ければ 1 秒・延ばさない） |
| `Unified` | `max_consecutive_failures`・`backoff` | 読む | 読む（consecutive failures と同じに扱う） |
| `Unified` | `success_rate_threshold`・`decay`（窓）・`min_requests` | 読む（窓の成功率が下回っても門を閉じる） | 読まない（[B-747](B-747-mesh-linkerd-unified-failure-accrual-success-rate.md)） |
| `ExponentialBackoff` | `min_backoff` | 読む（無ければ拒否） | 読む（無ければ 1 秒） |
| `ExponentialBackoff` | `max_backoff` | 読む（無い・`min` より小さい・0 は拒否） | 読む（このチケット。無い・`min` より小さいなら `min`） |
| `ExponentialBackoff` | `jitter_ratio` | 読む（負・100 超・有限でないものは拒否） | 読む（このチケット。範囲の外は 0〜100 に丸め、NaN は 0） |
| `ExponentialBackoff` | `respect_retry_after_hint` | 読まない（プロキシはこのフィールドで動かない） | 読まない（同じ） |

- 拒否と丸めの違い: linkerd2-proxy は不正な `backoff` のポリシーを拒否する。veil は丸めて使う（Linkerd の制御プレーンは同じ範囲を
  検査してから送る〈`policy-controller` の注釈の読み〉ので、実物では起きない）。
- 外れの上限: linkerd2-proxy には無い（veil は 100 % で、上限が効かない）。

## 試験

どれも時計を渡す（`upstream::clock_ms` が試験ではスレッドごとの時計を読む。`sleep` しない）。

- `mesh::upstream::tests`:
  - `b728_linkerd_penalty_probe_and_backoff`: 罰の終わりの 1 ミリ秒前まで選ばれない（一貫性ハッシュも）、明けたら探りの 1 要求
    だけ、探りの失敗で 30→60→120→120 秒、成功で戻り（次は探りでない要求が届く）、次の罰は 30 秒。LEAST_REQUEST・RANDOM・
    ROUND_ROBIN × 失敗する方が先・後 × 重み 1・10000。
  - `b728_linkerd_one_probe_among_simultaneous_requests`: 8 つのスレッドが同時に選んだ 400 の要求のうち、失敗する方へ届くのは
    ちょうど 1 つで、それが探り。捨てた探りは返る。
  - `b728_settle_does_not_overwrite_another_request`: 外れの 1 語を読んでから書くまでの間に、ほかの要求を必ず割り込ませる
    （試験のビルドだけの差し込み点）。ほかの要求が取った探りを 2 つ目の探りにしない、ほかの要求が始めた罰を消さない（Linkerd・
    Envoy の形、釣り合わせの 3 つの方式）。
  - `b728_linkerd_late_probe_result_does_not_decide_a_later_round`: 期限を過ぎて引き継がれた探りの結果が、後の罰の探りの最中に
    届いても、成功・失敗のどちらも何も変えない。
  - `b728_linkerd_probe_without_a_result_is_given_back`: `abandon` と Drop は探りを返し、罰の回数・後の探りを変えない。
  - `b728_linkerd_first_result_of_overlapping_probes_decides`: 期限の前は引き継がない、過ぎたら 1 つだけ引き継ぐ、前・後の
    どちらが先に終わっても、成功なら戻り失敗なら 60 秒、後の結果は罰を進めない。
  - `b728_linkerd_single_endpoint_recovers_through_a_probe`: エンドポイント 1 つ。罰の間の要求の結果は状態を変えず、探りだけが
    戻す。
  - `b728_linkerd_penalty_and_jitter`: 罰の列と最大、桁あふれ、ゆらぎの範囲と最大での切り詰め。
  - `b728_envoy_ejection_time_grows_and_is_capped`: 30→60→90→100→100 秒（最大 100 秒）、回数は 5 で止まる、探りは無い（2 つ
    同時に届く）。ゆらぎの範囲。
  - `b728_envoy_ejection_count_decays_per_interval`: 戻してから `interval` ごとに 1 減る。戻す前は時間の過ぎた時刻から数える。
    外れている間・同時の要求は外し直さない。
  - 前からの `linkerd_failure_accrual_counts_failures_from_every_worker`（B-710）は新しい形で通る。
- `mesh::xds::translate::tests::outlier_detection_is_read_like_envoy`・
  `mesh::linkerd::discovery::tests::b728_failure_accrual_reads_the_backoff`: 新しく読むフィールドと既定・拒否・丸め。
- フィクスチャ（`tests/mesh_istio_fixtures.rs`）: istiod のクラスタの外れ値検出は `max_ejection_time`・ゆらぎ・
  `always_eject_one_host` を送らず、veil は既定の 300 秒・0・偽を使う。

## E2E

- `tools/k8s/linkerd-e2e.sh` の failure accrual: 外れたことを確かめた後、1 秒ごとに送って次の 500（探り）を 90 秒まで待ち、外して
  から 28 秒以上たっていること（罰は 30〜45 秒。1 秒の刻みの分だけ緩める）と、その後の 20 要求に 500 が無いこと（次の罰は 60 秒）を
  確かめる。直す前は罰の後に max-failures の 3 回が届いた。本家のプロキシでも同じ確かめが回る。

## 関連

- [B-755](B-755-mesh-client-body-abort-counted-as-upstream-failure.md)（クライアントの側の終わりを数えない）
- [B-710](B-710-mesh-pick-returns-unusable-endpoint.md)（見つけた調べ）・F-218（外れ値検出の状態の引き継ぎ）・F-223（Linkerd の
  互換）・[B-733](B-733-mesh-max-ejection-percent-differs-from-envoy.md)・[B-734](B-734-mesh-outlier-enforcing-percentages-ignored.md)・
  [B-735](B-735-mesh-outlier-counters-differ-from-envoy.md)・[B-747](B-747-mesh-linkerd-unified-failure-accrual-success-rate.md)・
  [B-748](B-748-mesh-envoy-outlier-detectors-not-implemented.md)

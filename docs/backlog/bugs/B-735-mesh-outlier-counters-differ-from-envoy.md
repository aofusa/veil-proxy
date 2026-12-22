# B-735: メッシュの外れ値検出の連続の数えが Envoy と違う（5xx とゲートウェイの失敗を 1 つの数えで数え、500 がゲートウェイの数えを 0 にしない）

**状態: 未着手（2026-12-22 起票。[B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md) の作業で Envoy のコードを
読んで見つけた。v0.8.0 から）**

## 事象

- veil の `upstream::failed` は、エンドポイントごとに失敗の数え 1 つ（`EndpointState::consecutive_5xx`）を持ち、5xx の応答と
  上流の側の失敗（`gateway_error`）の両方で 1 足し、成功で 0 にする。外すのは、数えが `consecutive_5xx` 以上か、
  **この失敗がゲートウェイの失敗で**数えが `consecutive_gateway_failure` 以上のとき。
- そのため、ゲートウェイの失敗の検出が、間に挟まった 500 も数える: `consecutive_gateway_failure: 3` で 500・500・502 と続くと
  外す（Envoy はゲートウェイの数えが 1 なので外さない）。
- 逆に、ゲートウェイの回数に達して上限で外せなかったときも数え 1 つを 0 にするので、5xx の数えも始めからになる（Envoy は達した方
  だけを 0 にする）。

## Envoy の振る舞い（参照だけ）

- `source/common/upstream/outlier_detection_impl.cc` の `DetectorHostMonitorImpl::putHttpResponseCode`: 5xx の応答は
  `consecutive_5xx_` を 1 足す。そのうちゲートウェイの失敗（502・503・504）は `consecutive_gateway_failure_` も 1 足し、ほかの
  5xx（500 など）は `consecutive_gateway_failure_` を 0 にする。5xx でない応答は両方を 0 にする。それぞれ、回数に**ちょうど**
  達したら検出（`onConsecutive5xx`・`onConsecutiveGatewayFailure`）。ゲートウェイを先に調べる。
- 上流の側の失敗（`split_external_local_origin_errors` が偽の既定）: `resultToHttpCode` が接続の失敗を 503、タイムアウトを 504
  に読み替えるので、両方の数えに入る。
- 検出（`onConsecutiveErrorWorker`）: 外れているホストなら何もしない。外す（上限・強制の割合で外さないこともある）・その種類の
  数えを 0 にする。戻すとき（`unejectHost`）は全部の数えを 0 にする。

## 直す案

- `EndpointState::consecutive_5xx` を `AtomicU64` の 1 語に替えて 2 つの数えを入れる（下の 32 ビットが 5xx、上の 32 ビットが
  ゲートウェイ）。成功した要求は、今と同じ 1 回の読みと 0 との比べだけで、0 でないときだけ 0 を書く。
- 失敗（`upstream::failed`、`#[cold]`）: 読んだ値からの `compare_exchange` で、5xx の数えを 1 足し、ゲートウェイの失敗なら
  ゲートウェイの数えも 1 足し、ほかの 5xx ならゲートウェイの数えを 0 にする。回数に達した数えだけを 0 にして外すかを決める
  （ゲートウェイが先）。外したら両方を 0 にする。
- 上流の側の失敗は今と同じく `end(false, true)`（両方の数えに入る。Envoy の既定の読み替えと同じ）。
- Linkerd の形は失敗の数え 1 つ（linkerd2-proxy と同じ）で、ゲートウェイの検出は使わない。
- 注意: `http1.rs` の `forward_to_h2` のリトライは `end(st5, !st5)` を呼び、5xx でない応答の状態でのリトライ（409 など）を
  ゲートウェイの失敗に、502〜504 をゲートウェイでない失敗に数える。2 つの数えにするときに一緒に直す。

## 確かめの案

- 500・502 は 5xx 2・ゲートウェイ 1、502・502・500 はゲートウェイ 0、接続の失敗はゲートウェイの失敗、成功で両方 0、回数に達した
  数えだけ 0（上限 0 % で外さないとき）、502・502・500・502・502 では外さず続く 502 で外す。

## 関連

- [B-728](B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md)・[B-733](B-733-mesh-max-ejection-percent-differs-from-envoy.md)・
  [B-734](B-734-mesh-outlier-enforcing-percentages-ignored.md)

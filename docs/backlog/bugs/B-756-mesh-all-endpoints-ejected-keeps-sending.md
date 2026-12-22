# B-756: メッシュで全部のエンドポイントが外れたとき、veil はその 1 つへ送り続ける（Istio の既定の Envoy と linkerd2-proxy は要求を失敗させる）

**状態: 未着手（2026-12-22 起票。B-728 の実装の報告と見直しで見つけた。チケットだけ）**。優先度 P3。

## 見つけた所

B-728 の実装の報告と見直し（2026-12-22）。`src/mesh/upstream.rs` の `select`（B-728 の枝の木で 435 行あたり）と
`settle` の戻り `(idx, 0)`。`healthy_panic_threshold` は読んでいない（`src/mesh/model.rs` にコメントがあるだけ）。

## 違い

本家の事実は起票の時点では票の記述と記憶による。直すときにソースで確かめる。

- Envoy は健全なホストの割合が `healthy_panic_threshold` を下回ると全部のホストへ配り（panic）、Istio はこの値を既定で
  0 にするので、全部が外れると要求を 503 にする。
- linkerd2-proxy は全部が罰の間は要求を待たせ、failfast の期限で失敗させる。

B-728 でガイド（`docs/guide/mesh.md`・`ja/mesh.md`）に違いとして書いた。

## 案

Envoy の側は `healthy_panic_threshold` を読み、下回ったら全部へ配る・0 なら 503（応答の印も合わせる）。Linkerd の側は
failfast の動きに合わせる。平常の経路（外れているものが無いクラスタ）に読み込み・分岐を足さない。

## 確認

単体（全部が外れたときの選び方）と kind の E2E（Istio・Linkerd）。

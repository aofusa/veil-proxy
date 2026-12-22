# B-848: メッシュの E2E（`tools/k8s/mesh-e2e.sh`）の「ambient HTTPRoute default」は、ルートの反映を待たずに数える（HTTPRoute を当てた直後の 6 本のうち 1 本が v2 に届いて落ちる）

**状態: 直した（2026-12-22。試験の台本。nightly 51153483002〈`run_mesh_e2e=true`〉の結果待ち）**。優先度 P3。

## 内容

- 見つけた所: p10（62a9139a）の nightly 51139238359 の `mesh E2E on kind (istio)`（2026-12-22。87 件のうちこの 1 件だけ失敗。同じコミットの
  再実行の結果は、統合の記録に書く）。p6〜p9 の同じジョブは通っていた。
- 事象: `ambient waypoint` の組は、HTTPRoute（`x-canary: 1` → whoami-v2、ほかは whoami-v1）を当てた後、(1) `x-canary: 1` の要求が v2 に
  届くまで `retry` し、(2) ヘッダ無しの要求を 6 本送って 6 本とも v1 であることを見る。HTTPRoute の前は、`whoami` の Service が v1 と v2 の
  両方の Pod を選ぶので、(1) は**ルートが反映される前でも 1/2 の確率で通る**。その直後の (2) の 6 本（約 70 ms 間隔）は、反映までの間、
  1 本ごとに 1/2 で v2 に届く。記録の時刻: HTTPRoute を当てた直後の (1) が 18:55:45.82 に通り、(2) が 18:55:46.24 に 5/6 で失敗
  （6 本で 0.42 秒 = どの要求も期限〈`curl -m 5`〉には当たっていない。waypoint のログに警告は無い）。
- 判定: 試験の台本の競合（前から）。製品の退行とは読まない（落ちた 1 本はすぐ返っている・B-777 の期限の経路は通らない）。ただし、落ちた
  要求の中身（状態コード・`Hostname`）を台本が残さないので、言い切る材料は時刻だけ。
- 直す案: 反映の収束を性質そのもので待つ。`retry` の 1 回を「`x-canary: 1` を 6 本 = 6 本とも v2 **かつ** ヘッダ無しを 6 本 = 6 本とも v1」に
  し、通ったら ok（反映の前に両方が偶然通る確率は 1/4096）。期限まで通らなければ、最後の回の内訳（v1・v2・それ以外の状態コードの数）を
  `bad` の文に入れる。同じ形（当てた直後に 1 本で確かめて、続きを数える）がほかの組に無いかを見て、在れば同じ形に直す
  （`grep -n "retry .*grep -q" tools/k8s/mesh-e2e.sh` の後ろで数えている所）。Linkerd の側（`tools/k8s/` の同じ台本の Linkerd の組）も同じ目で見る。
- 確かめ: nightly の `run_mesh_e2e=true` を 2 回（istio・linkerd）。

## 直し（`tools/k8s/mesh-e2e.sh`・`tools/k8s/linkerd-e2e.sh`。製品のコードは変えていない）

- ambient の HTTPRoute: ヘッダあり 6 本が v2 かつヘッダ無し 6 本が v1 になるまで待つ。失敗時は内訳を出す。
- 再送・ミラーの VirtualService: 前のルートの x-veil-test が消えた 200 を待つ。
- egress ゲートウェイ: 応答と egress のメトリクスの両方がそろうまで待つ。
- Linkerd の AuthorizationPolicy: client2 の 403・client の 200・未注入の 403 がそろうまで待つ。
- 期待の値・本数は変えていない。

## 確かめていないこと

- kind の上での実行（nightly の結果待ち。2 回のうち 2 回目も未実施）。shellcheck。

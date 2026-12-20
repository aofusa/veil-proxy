# B-712: Linkerd の E2E の証明書の更新の確かめが、注入の無い新しい Pod を終わりかけの古い Pod で見逃す

**状態: 修正済み（2026-12-20、fix/v0120-mesh-crl。台本の側。veil のコードは変えない。GitHub の実行 50677846878 の
`mesh E2E on kind (linkerd)` の失敗から、成果物と台本の読みで調べた）**

## 事象

- 実行 50677846878（integ/v0120-crl d9a94d1b、F-377 の束の 2 回目の見直しの後の木）の `mesh E2E on kind (linkerd)` で、
  `veil all` が pass=37 で落ちた。落ちたのは `certs` の 2 件だけ:
  `FAIL certificate not renewed: 1797886864 -> `（更新の後の期限が空）と `FAIL mTLS after renewal`。同じ実行の failure accrual
  の確かめ（B-710 の直し）は `20/20 ok; warm-up: 24 requests, 3 failed` で通った。
- 成果物の Pod の一覧（pods.txt）で、`certs` の作り直しの後の whoami の Pod は 1/1（linkerd-proxy の無い 1 コンテナ）、client は
  3/3。`container linkerd-proxy is not valid for pod whoami-...` が出ていた。

## 原因（台本）

- `tools/k8s/linkerd-e2e.sh` の `certs()` は、`linkerd upgrade` で証明書の寿命を 1 分にし、proxy-injector の `rollout status` を
  待ってから whoami と client を作り直す。webhook は失敗を無視する（`failurePolicy: Ignore`）ので、injector が要求を受けられる前に
  作った Pod は注入されない。台本はこれを確かめていたが、確かめは
  `kubectl get pod -l app=$d -o jsonpath='{.items[*]...}' | grep -q linkerd-proxy` で、作り直しの直後に残る**終わりかけの古い
  Pod**（注入されている）が満たし、注入の無い新しい Pod を作り直さなかった。
- 最初の期限 e1 は `linkerd diagnostics proxy-metrics deploy/whoami` で読み、その古い Pod の値（寿命の設定が効く前の 24 時間の
  証明書。`1797886864`）だった。75 秒後には古い Pod は消え、新しい Pod には linkerd-proxy が無いので e2 は空。whoami に
  プロキシが無いので mTLS の確かめ（`L5d-Client-Id`）も落ちた。
- veil の変更とは関係しない（注入は Linkerd の proxy-injector の仕事で、veil は注入されたコンテナの中身）。

## 修正（台本）

- `injected_pods <deploy>`: 終わりかけでない（`deletionTimestamp` の無い）Pod だけを見て、1 つ以上あり、その全部に
  linkerd-proxy があるときだけ成功（その名前を出す）。
- `ensure_injected <deploy>`: それが成り立つまで `rollout restart` と `rollout status` を繰り返す（3 回まで）。成り立たなければ
  `FAIL certs: <deploy> pods are not injected after 3 restarts` と、Pod の行・proxy-injector の最近のイベントとログを出す。
- 期限は、名前で決めた同じ Pod から 2 回読む（`proxy-metrics po/<名前>`。読めるまで 30 秒待つ）。最初の期限が 1 時間より先なら、
  寿命の設定が効く前の証明書なので、比べずにもう 1 回作り直してから読む。更新の確かめが落ちたら、Pod の行と injector のイベント・
  ログを出す。確かめに進めなくても、最後に寿命を 24 時間に戻す処理は必ず通る。
- 手元の確かめ（Linux の端末。偽の `kubectl` で `injected_pods` を回した）: 古い Pod（終わりかけ・注入あり）と新しい Pod（注入
  なし）→ 失敗（前の確かめは通していた形）。新しい Pod だけ（注入あり。ネイティブのサイドカーの `initContainers`）→ 成功で
  その名前。古い Pod（注入なし）と新しい Pod（注入あり）→ 成功で新しい名前だけ。Pod なし・終わりかけだけ・新しい 2 つの片方に
  注入なし → 失敗。`bash -n` は通る。クラスタでは次のメッシュの E2E のジョブで確かめる。
- ほかの `items[...]` の判定: `linkerd-e2e.sh` の `smoke` の `.items[0]` の画像の確かめは、作り直しの前（`deploy` の直後に最初に
  回る）なので当たらない。`kind-e2e.sh` の注入の確かめ（`.items[0]`）も `deploy` の直後で、作り直しは無い。`mesh-e2e.sh`
  （Istio）の `.items[0]` は Pod の名前を引くだけ（注入の判定ではない）で、その前に client・whoami を作り直さない。
  istio-e2e.sh という台本は無い。

## 再発の防止

- [docs/dev/workflow-and-testing.md](../../dev/workflow-and-testing.md): `rollout restart` の後に Pod を判定するときは、終わりかけの
  古い Pod を除き、残る全部が条件を満たすまで期限つきで待つ。`deploy/<名前>` で指す読み取りは古い Pod を選び得るので、比べる値は
  名前で決めた同じ Pod から読む。

## 気づいたこと（直していない）

- `ops` の `kubectl exec deploy/whoami -c linkerd-proxy -- ... --version` も作り直しの直後に終わりかけの Pod を選び得るが、veil の
  ときに合格の行を足すだけで、落とす判定ではない。
- 証明書の寿命を変える `linkerd upgrade` は injector を作り直し、`rollout status` の後もしばらく webhook が要求を受けられない
  ことがある（この実行）。待ちを足すより、上の確かめと作り直しで吸収する。

## 関連

- [F-376](../features/F-376-mesh-e2e-on-kind-in-ci.md)（このジョブ）・[B-710](B-710-linkerd-e2e-failure-accrual-warm-up-not-counted.md)・
  F-225（台本）

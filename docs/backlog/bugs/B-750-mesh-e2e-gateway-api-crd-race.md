# B-750: メッシュの E2E の台本が、Gateway API の CRD が API に載る前に HTTPRoute を作って落ちる

**状態: 修正済み（2026-12-22 起票・同じ日に修正。別の束の検証の GitHub のジョブ「mesh E2E on kind (istio)」が 1 回落ちて
見つかった。試験の台本の側。製品は変えていない）**

## 事象

- `container-security-nightly.yml` の `mesh-e2e`（istio）が、86 件が通った後に 1 件だけ落ちた（実行 50960341225。同じ台本・
  同じ製品のコードの別の実行は通っている）:

  ```
  error: resource mapping not found for name: "gapi" namespace: "" from "STDIN": no matches for kind "HTTPRoute" in version "gateway.networking.k8s.io/v1"
  ensure CRDs are installed first
    FAIL Gateway API HTTPRoute
  ```

## 原因

- `tools/k8s/mesh-e2e.sh` の Gateway API の節は、CRD（`httproutes.gateway.networking.k8s.io`）が無ければ upstream の
  `standard-install.yaml` を `kubectl apply` し、すぐ後に Gateway と HTTPRoute を作る。`kubectl apply` は CRD の登録
  （`Established` の条件）を待たないので、API サーバがその種類をまだ出していない間に作ると「no matches for kind」になる。
  Gateway（先に書いてある）は通り HTTPRoute だけ落ちたのは、1 つの `apply` の中で資源ごとに種類を引くため（先の種類だけ
  載っていた）。
- `tools/k8s/linkerd-e2e.sh`・`tools/k8s/kind-e2e.sh` も同じ形（apply の直後に `linkerd install --crds`。Linkerd は Gateway API の
  CRD を前提にする）。

## 修正

- 3 つの台本とも、apply の後に `kubectl wait --for=condition=Established --timeout=120s` で `gatewayclasses`・`gateways`・
  `httproutes` の CRD を待つ（既に載っていればすぐ戻る。120 秒で載らなければ警告を出して続け、後の確かめが落ちる）。

## 確かめ

- 台本の文法（`bash -n`）。kind の上の実行は、次にメッシュの E2E を回す統合の枝で確かめる（その実行の番号をここに書く）。
- 2026-12-22: 統合の枝 `integ/v0120-p1` の nightly 50972083821 で、istio・linkerd のメッシュの E2E が 1 回目で成功

## 関連

- F-376（メッシュの E2E を GitHub のジョブで回す）・B-712（同じ台本の、終わりかけの Pod の見逃し）

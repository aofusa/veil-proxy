# F-376: メッシュのデータプレーンの E2E（kind の上の Istio・Linkerd）を GitHub のジョブで回す

**状態: 対応中（2026-12-20 起票・ジョブを足した。GitHub のランナーでの最初の結果を下に書く）**

## 見つけたこと（2026-12-20、Proxy-Wasm の属性の束〈[B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md)・
B-646〉を main へ入れる前の確認で）

メッシュのデータプレーン（`src/mesh/`。Istio の Envoy・linkerd2-proxy の代わりに veil を動かす）の E2E
（`tools/k8s/mesh-e2e.sh`・`tools/k8s/linkerd-e2e.sh`）は、Docker と kind が要るので、どの workflow も回していない。

- `ci.yml` の `mesh` のジョブは単体テストと、保存した xDS の変換（`mesh_istio_fixtures`）だけ。本物の istiod・Linkerd の
  制御プレーン、注入された Pod の中（iptables の転送・seccomp RuntimeDefault・SDS の証明書）、Istio の WasmPlugin の配信
  （ECDS + OCI）は、どれも kind の上の台本でしか確かめられない。
- 台本は F-225 の実装のとき（2026-10）に手元の Docker で回したのが最後で、その後のメッシュの変更（B-661 など）と今回の
  束（メッシュの応答が応答ヘッダの段を通る・外れ値検出の数え方）は、台本を通していない。
- 作業の担当（エージェント）は Docker を使わない約束なので、束の中では回せない。回すのは main へ入れる前の 1 回だけに
  なり、その 1 回も手作業（共有機の Docker Desktop）だった。
- サイドカーに入れるバイナリ（`docker/Dockerfile.musl` を `CARGO_FEATURES=mesh-istio,mesh-linkerd,epoll,wasm` でビルドした
  もの。`docker/Dockerfile.mesh-*` の説明の作り方）の feature の組は、CI のどのジョブもビルドしていない（clippy と単体は
  `full,mesh-istio,mesh-linkerd`）。Dockerfile はこの組で単体テストも回すので、ここでしか見えない失敗があり得る。

## 対応

- `container-security-nightly.yml` に `mesh-e2e` のジョブ（`istio`・`linkerd` の行列）を足す。週次（土曜の重いジョブと
  同じ時刻）と、手動の実行で入力 `run_mesh_e2e` を立てたときに走る。毎日の実行と、入力を立てない手動の実行では走らない。
- 手順: 道具を版とハッシュを固定して入れる（kind は `tools/release/install-k8s-tools.sh`、istioctl・linkerd の CLI は
  新しい `tools/k8s/install-mesh-tools.sh`）→ `docker/Dockerfile.musl` で veil をビルド（メッシュの feature の組。単体テスト
  込み）→ `tools/k8s/ci-mesh-e2e.sh <istio|linkerd>`。
- `tools/k8s/ci-mesh-e2e.sh`（新規。手元でも使える）: サイドカーのイメージを作り、kind のクラスタで `veil all` と
  `mixed smoke` を流す。回ごとに、終了コードと「通った確かめが 1 件以上」の両方を見る（0 件のまま緑にしない）。失敗した
  回は、名前空間を消す前に Pod の一覧・イベント・`describe`・プロキシのコンテナのログを残し、ジョブが成果物として上げる。
- 作業の決まり（`docs/dev/workflow-and-testing.md`）: メッシュに触る変更は、main へ入れる前にこのジョブを回す。

## 範囲の外

- `stock`（本家のプロキシで同じ台本を回す。台本そのものの確認）は毎回は回さない。台本か土台のイメージの変化を疑うときに
  手元か手動で回す。
- Gateway API の conformance（`mesh-gateway-conformance.sh`）・性能（`mesh-bench.sh`・`linkerd-bench.sh`）・
  `kind-e2e.sh`（メッシュの中のアプリのサイドカーとしての veil）は、このジョブに入れない。
- 台本が使う試験のアプリのイメージ（`fortio/fortio:latest` など）の版の固定。

## 検証

（最初の実行の結果をここに書く）

## 関連

- [F-225](F-225-mesh-conformance-perf-harness.md)（台本を作った）・[F-364](F-364-ci-manual-run-on-branch.md)（main へ入れる前の
  枝を GitHub で検証する）・B-646（この確認が要った束。Proxy-Wasm の属性の束と一緒に入る）

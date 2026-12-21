# F-376: メッシュのデータプレーンの E2E（kind の上の Istio・Linkerd）を GitHub のジョブで回す

**状態: 完了（2026-12-20 起票・ジョブを足した。GitHub のランナーで両方のメッシュの台本が回る。最初の実行で
B-704 = Istio のサイドカーが v0.11.0 から mTLS を張れない退行が見つかった。Istio のジョブは B-704 の修正が入ると通る）**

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

## 検証（2026-12-20、GitHub のランナー `ubuntu-24.04`）

最初の実行（main 267c8358 のコード + このジョブ。実行 50598820720）:

| ジョブ | 道具（チェックサム） | musl のビルド（単体テスト込み） | E2E | かかった時間 |
|---|---|---|---|---|
| `mesh E2E on kind (linkerd)` | 成功 | 成功（`mesh-istio,mesh-linkerd,epoll,wasm` の単体 1,341 件） | **成功**（`veil all` 39 件・`mixed smoke` 14 件） | ビルド 13 分 + E2E 18 分 |
| `mesh E2E on kind (istio)` | 成功 | 成功（同じ 1,341 件） | **失敗**（`veil all` は 30 件だけ通り、基本の疎通から 503。`mixed smoke` は veil の側だけ失敗し、Envoy 同士は通る） | ビルド 9 分 + E2E 28 分 |

- Istio の失敗の原因は veil の側の退行（B-704）: istio-agent は既定で ROOTCA の秘密に `crl`（ファイル名。中身は空）を付け、
  veil は B-323（v0.11.0）から `crl` を持つ検証コンテキストを断るので、信頼アンカーが入らず mTLS が全部落ちる。失敗した回の
  診断（成果物 `mesh-e2e-istio` の `diag-istio-veil-all/`）の istio-agent のログ
  `ADS:SDS: ACK ERROR 2 InvalidArgument:certificate revocation lists (crl) are not supported` で分かった。
- 切り分けの実行（捨てた枝。空の失効リストを「無し」として通す 1 か所だけを変えた。実行 50603123422）では Istio のジョブが
  **成功**（`veil all` 87 件・`mixed smoke` 26 件）。ほかの失敗は隠れていない。台本・道具・ランナーの側の直しは要らなかった。
- 同じ実行の、いつもの nightly のジョブ（suite・e2e・standalone-e2e・privileged-e2e・SBOM・Windows と macOS の単体）は全部成功。

台本を 10 月の手元の実行から変えずに、最初の実行で両方のメッシュが最後まで流れた（kind v0.30.0・Istio 1.31.1 の ambient の
プロファイル・Linkerd edge-26.10.1）。

B-704 の修正の後の実行（integ/v0120-crl 2bdbbce1。実行 50630560834）:

- `mesh E2E on kind (istio)`: **成功**（`veil all` 87 件・`mixed smoke` 26 件。イメージのビルドの中の単体 1,366 件）。
- `mesh E2E on kind (linkerd)`: `veil all` の failure accrual の確かめが 1 回だけ `17/20` で落ち、再実行で通った。測った 20 回の
  失敗がちょうど `max-failures`（3）で、慣らしの 20 回をクライアントの釣り合わせが数えていなかった形（宛先の更新・ポリシーの
  購読の時間に台本が頼っていた）。台本を、失敗する方が外れるのを待ってから測る形に直した（B-710）。それまでの標本: main のコード
  20/20・B-704 の枝 17/20 と 20/20・その土台の枝 20/20。

2 回目の見直しの後の木の実行（integ/v0120-crl d9a94d1b）:

- `mesh E2E on kind (istio)`: **成功**。
- `mesh E2E on kind (linkerd)`（実行 50677846878）: `veil all` が pass=37 で、`certs` の 2 件（`FAIL certificate not renewed:
  1797886864 -> `・`FAIL mTLS after renewal`）で落ちた。B-710 の直しの failure accrual の確かめは
  `20/20 ok; warm-up: 24 requests, 3 failed` で通った。`certs` の作り直しで新しい whoami の Pod に linkerd-proxy が注入されず
  （成果物の Pod の一覧で whoami が 1/1、client は 3/3）、注入の確かめは終わりかけの古い Pod で満たされ、最初の期限もその古い Pod
  （24 時間の証明書）から読んでいた。台本の穴で、veil の変更とは関係しない（B-712。終わりかけでない Pod の全部の注入を確かめて
  作り直し、期限は名前で決めた同じ Pod から 2 回読む形に直した）。

3 巡目の木（integ/v0120-crl 9724a0cd。実行 50688525530）:

- `mesh E2E on kind (istio)`: **成功**。
- `mesh E2E on kind (linkerd)`: 証明書の更新の確かめは通った（B-712 の直し: `workload certificate renewed (whoami-…:
  1797806664 -> 1797806720)`）。failure accrual の確かめが `17/20 (warm-up: 172 requests, 23 from the failing endpoint (500),
  0 other)` で落ちた。直した台本が数えを出したので、外した上流が 30 秒外れたままになっていないことが見えた（B-710 は
  未解決に戻した。製品の側の原因を調べる）。
- 原因は veil の上流の選択（`upstream::pick`）だった（2026-12-21。B-710 を書き直した）: Linkerd の重み 10000 で `rr_pick` の
  選び直しが外れた方に留まり、最後の 1 行が `usable` を見ずに選んだ。エンドポイントの並び次第でプロセスの約半分で起き、
  外れている間の選択の約 1 割が外れた方へ行った（main の調べの実行 50696355911。並べた 3 本のうち 1 本）。

## 関連

- B-704（このジョブの最初の実行で見つかった退行。修正と一緒に票が入る）・B-710（メッシュの上流の選択が外れたエンドポイントを返した。Linkerd の failure accrual の確かめで見つかった）・B-712（Linkerd の証明書の更新の確かめの台本の穴）・[F-225](F-225-mesh-conformance-perf-harness.md)（台本を作った）・[F-364](F-364-ci-manual-run-on-branch.md)（main へ入れる前の
  枝を GitHub で検証する）・B-646（この確認が要った束。Proxy-Wasm の属性の束と一緒に入る）

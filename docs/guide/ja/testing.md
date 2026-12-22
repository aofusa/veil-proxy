# テスト（開発者向け）

[← ドキュメント目次](README.md) · [English](../testing.md)

## テスト

Veilには、ユニットテスト、統合テスト、エンドツーエンド（E2E）テストを含む包括的なテストスイートが含まれています。

### テスト概要

| テスト種別 | 回し方 |
|-----------|--------|
| **ユニットテスト**（lib） | `cargo test --lib --features full` |
| **統合テスト**（`integration_tests` + プロパティ + キャンセル安全性） | `cargo test --test integration_tests --features full`（`tests/` の他のテストターゲットも同様） |
| **E2Eテスト**（`e2e_tests`） | `./tests/e2e_setup.sh test` |
| **Fuzz ターゲット**（`cargo fuzz`） | `fuzz/` で `cargo fuzz run <ターゲット>` |
| **ベンチマーク** | `cargo bench --features full` |

テストの数は、一覧で数えます: `cargo test --lib --features full -- --list`。

Fuzz ターゲットには `io_uring_executor` が含まれます。ランタイムの完了ディスパッチ経路
（`src/runtime/uring/executor.rs`）へ任意の擬似 CQE 列を注入し、op テーブルが panic せず・スロットを
リークせず・drop ガードを二重実行しないことを検証します（実リング上で in-flight な
recv/send/accept/timer Future をランダムに Drop する `runtime_cancellation_test` 統合テストと補完関係です）。
このモデルでは drop ガードが op テーブルを再入し、テーブルを借りたままガードを走らせると失敗します。
`http2_connection_state` は HTTP/2 のサーバの接続にフレームの列を流し、フレームごとに HPACK の表・同時ストリーム数・
溜めたヘッダブロックが上限内かを確かめます。`http_response_parse` は上流の応答の解析と chunked の復号（一括と 1 バイトずつ、
厳格と緩いの本文の終わりが一致する）、`path_norm`・`h3_field_section` はパスの正規化と HTTP/3 の要求のフィールドセクションの検査、
`h3_priority` は HTTP/3 の要求の優先度（RFC 9218 の `priority` ヘッダ・PRIORITY_UPDATE の値）の読み取り、
`crl_scope` は証明書に対応する失効リストを選ぶための読み取りを確かめます。

ホットパス規則（「イベントループ上でブロッキング呼び出しをしない」）は
[`clippy.toml`](../../../clippy.toml) の clippy `disallowed-methods` により AST レベルで強制します。
同期 `std::fs`・`std::thread::sleep`・ブロッキング `std::net` ソケットをデータプレーンのコードで
拒否し、正当な利用箇所（offload 閉包・専用スレッド・起動/リロードのコールドパス・テスト/ベンチ）
には理由付き `#[allow]` を付与します。

ユニットテストはリリースイメージビルドの中でも実行しています（`docker/Dockerfile.musl` が
`cargo test --lib --features "${CARGO_FEATURES}"`（既定は `full`）を実行し、失敗したら直列で 1 回だけやり直します）。
リポジトリ内テストに加え、Docker ベースの外形検証ハーネスを 2 つ用意しています。

- **[`tools/container_security/`](../../../tools/container_security/)** — ファジング・カオス・
  h2spec（HTTP/2 準拠）・リクエストスマグリング/差分プローブ・イメージ/セキュリティ
  スキャンを **full features** のコンテナイメージに対して実行します。ファジングと不正
  バックエンドモックは Rust バイナリ（Python 非依存）、TLS/平文プローブは `openssl` /
  bash `/dev/tcp` を用います。
- **[`tools/perf/`](../../../tools/perf/)** — `veil:glibc` / `veil:musl`（full features）と
  `nginx` のスループット/レイテンシ/CPU/メモリ比較。HTTP/1.1（`wrk`）・HTTP/2（`h2load`）・
  **HTTP/3（QUIC 対応 `h2load`）**・**gRPC / WebSocket（`grafana/k6`）** の各クライアントで計測します。
  default+http2 チューニング（2⁴=16 直交表）に加え、ベースへ 1 機能だけを重ねた機能ショーケース構成
  （compression / cache / buffering / 逆プロキシ /
  **wasm / metrics / access-log / rate-limit / admin / opentelemetry / l4-proxy / http3 / grpc /
  websocket**、`h2_1_feat_*` / `h2_0_feat_l4`）で機能単位のオーバーヘッドを計測します。さらに
  **全プロトコル×全機能マトリクス**（`h2_1_proxy_*` / `h3_file_*` / `h3_proxy*` / `grpc_h2_*` /
  `grpc_h3*`）を生成し、Proxy / HTTP/3 / gRPC(over H2/H3) 経路へ各機能を重ねて計測する
  （`CONFIG_GLOB` で対象を絞り込み可。gRPC over H3 は k6 非対応のためフェイルセーフで `NA`）。HTTP/3 は
  QUIC 対応 h2load（`docker build -t local/h2load-h3:latest tools/perf/h2load-http3`。未ビルド時は
  スキップ）、gRPC/WebSocket は `moul/grpcbin` / `jmalloc/echo-server` を上流に `grafana/k6` で計測します。
  結果は [docs/perf/README.md](../../perf/README.md) を参照してください。ローカルで計測した出力は
  `tools/perf/results/results_raw.tsv` に書かれます（詳細は [`tools/perf/README.md`](../../../tools/perf/README.md)）。
  自分の環境を測るには [ベンチマーク](performance.md#ベンチマーク) を参照してください。
  なお HTTP/3 の mmsg バッチングは Docker seccomp 許可リストに `recvmmsg`/`sendmmsg` が必要
  （`docker/assets/security/seccomp.json` は対応済み）。

### テストの実行

#### ユニットテスト

```bash
# すべてのユニットテストを実行
cargo test --lib --features full

# 特定のテストモジュールを実行
cargo test --lib --features full wasm::tests

# 出力付きで実行
cargo test --lib --features full -- --nocapture
```

#### 統合テスト

```bash
# 統合テストを実行
cargo test --test integration_tests --features full
```

#### E2Eテスト

E2Eテストは実行中のテスト環境が必要です。セットアップスクリプトを使用してください：

```bash
# 方法1: 自動実行（推奨）
./tests/e2e_setup.sh test

# 方法2: 手動実行
./tests/e2e_setup.sh start
cargo test --test e2e_tests --features full -- --test-threads=1
./tests/e2e_setup.sh stop

# クリーンアップのみ
./tests/e2e_setup.sh clean
```

**コンテナモード** — 同じ E2E のスイート・設定・トポロジーを、プロキシだけ **veil のコンテナイメージ**から起動して回します
（配布するイメージの検証）。`container`（と、任意で `glibc` / `musl`。既定は `glibc`）を渡します。バックエンドはホストで動き、
`--network host` でポートと設定は同じです。`container` を付けなければホスト上のバイナリで回します。

```bash
# veil:glibc（既定のイメージ）でのコンテナ E2E
./tests/e2e_setup.sh test container

# veil:musl でのコンテナ E2E
./tests/e2e_setup.sh test container musl
```

> コンテナイメージは先に full features でビルドしておく必要があります
> （`docker build -f docker/Dockerfile.glibc -t veil:glibc --build-arg CARGO_FEATURES='full' .`）。

#### ベンチマーク

```bash
# E2E環境を起動
./tests/e2e_setup.sh start

# すべてのベンチマークを実行
cargo bench --features full

# 特定のベンチマークを実行
cargo bench --bench throughput --features full
cargo bench --bench latency --features full

# WASM フィルタオーバーヘッド（WASM ルート付きでプロキシ起動が前提。e2e_setup を利用）。
# WASM 適用ルート（/wasm/*）と非適用ルート（/）の同一リクエストを比較し、Keep-Alive 群で
# 接続コストを償却して 1 リクエストあたりのフィルタオーバーヘッドを切り出す。
# 期待オーダー: ヘッダフィルタで 1 リクエストあたり数 µs〜数十 µs（マシン/wasmtime 依存）。
# RSS は `/usr/bin/time -v` で別途計測。
cargo bench --bench wasm --features wasm

# 環境を停止
./tests/e2e_setup.sh stop

# または自動化スクリプトを使用
./tests/run_bench.sh              # すべてのベンチマーク
./tests/run_bench.sh throughput   # スループットのみ
./tests/run_bench.sh latency      # レイテンシのみ
```

#### 機能別の E2E スクリプト

自分でプロセスを起動する自己完結型の試験（`e2e_setup.sh` の共有環境は使わない）:

| 対象 | コマンド | 内容 |
|------|---------|------|
| プロセス単位の挙動 | `cargo test --test standalone_e2e --features full` | `VEIL_OVERRIDE_<n>`（SIGHUP・CLI 優先含む）、Kubernetes Secret 形式の証明書差し替え、平文専用サーバと `allow_http` / `allow_h2c` / `enable_secure_redirect`（`listen_cleartext`）、削除されたキーのエラー、リスナーの検証規則、参照制御プレーンを使った VDS |
| API ライブラリ | `tests/api/library_e2e.sh [rust\|grpc\|upgrade\|websocket\|autobahn\|kit\|c\|c-kit\|python\|production\|nonregression\|external\|all]`（既定 `all`） | Rust のショーケース、C のサンプル（動的・静的）、Python のサンプルをビルド・起動し、curl で叩きます（ルーティング・検証・OpenAPI・tower 層・L4 エコー・ストリーミング・HTTP/1.1 と h2c・config.toml 無しの既定、`examples/api/rust-graphql` で GraphQL と SSE のサブスクリプション）。`grpc`: `examples/api/rust-grpc` に対する gRPC の相互運用（Linux は io_uring と epoll の両方のビルド）。`websocket`: ハンドシェイク・エコー・断片化・まとめ送り・プロトコル違反・2,000 接続（`WS_E2E_CONNS=16384` で増やせる）・繋ぎ直しの繰り返し・graceful shutdown の 1001、平文・TLS・kTLS。docker と `crossbario/autobahn-testsuite` があれば Autobahn TestSuite の fuzzingclient も。`upgrade`: ハンドラの HTTP/1.1 のアップグレード（`examples/api/rust-websocket`。h2c・HTTP/2 の同じ要求は 400）。`c-kit`: C の helpers kit（`examples/api/c-kit`）。`python`: `examples/api/python-websocket` に同じ WebSocket の試験と Autobahn の 1.*〜7.*、`await asyncio.sleep(1)` の要求 2,000 本の同時実行（`PY_E2E_SLEEPERS` で増やせる）・lifespan・アップグレード。`nonregression`: `full` バイナリにライブラリのコードが無いこと。`kit`: Rust の kit（`examples/api/rust-kit`）と tower のサンプル（`examples/api/rust-tower-recipes`）。`production`: 本番の推奨設定（`examples/api/production`）を Rust と Python で読みます。`autobahn`: `websocket` の中の Autobahn TestSuite の fuzzingclient だけ。`external`（Linux のみ・`all` に含まれない）: リポジトリの外に veil を path 依存にしたプロジェクトを作り、`.cargo/config.toml` の `[env]` 無しと有りでビルドして、quiche がそれぞれ接頭辞付き・接頭辞無しの aws-lc の記号にリンクすること、`boring` に依存しないこと、`aws-lc-sys` が 1 つであることと、HTTP/1.1・HTTP/2（TLS）・HTTP/3 の応答を確かめます（HTTP/3 は docker のイメージの curl で確かめます。既定は `alpine/curl-http3` で、`H3_CURL_IMAGE` で変えられます）。台本は Linux・macOS・FreeBSD・OpenBSD・NetBSD・Windows（Git Bash）で動き、OS の `full*` feature を選びます。cargo・C コンパイラと make（BSD は GNU make、Windows は MSVC）・HTTP/2 対応の curl・openssl・protoc（gRPC 用）・python3 が要ります（python3 の名前が違うときは `PY3` で指定。Windows では `PY3=python`）。[対応プラットフォーム](library.md#対応プラットフォーム)も参照してください。単体テスト: `cargo test --lib --features full,api`、`cargo test -p veil-capi-core -p veil-capi-helpers`、Python は `tests/test_binding.py` と `tests/test_aio.py` |
| ACME | `tests/acme/pebble_e2e.sh` | Pebble から HTTP-01 で発行してホットリロード（docker が必要） |
| コンテナ | `examples/container/e2e.sh` | Docker secrets・環境変数の上書き・証明書の差し替え・graceful stop（ビルド済みイメージが必要） |
| Kubernetes | `tools/k8s/kind-e2e.sh <musl\|glibc> <plain\|istio\|linkerd\|all>` | kind 上の Istio / Linkerd メッシュ内のサイドカー（[kubernetes.md](kubernetes.md)）。kind のクラスタを作り、イメージを読み込み、メッシュを導入して overlay をデプロイし、疎通（HTTP/1.1・h2c）、mTLS の証拠（Istio の XFCC の SPIFFE ID・Linkerd の `l5d-client-id`）、メッシュ外クライアントの拒否（Istio STRICT）、Secret の証明書での TLS と Secret 更新での差し替え、`VEIL_OVERRIDE_<n>`、VDS でのルート追加（メッシュ越しの gRPC ストリーム、制御プレーン再起動後の再接続）、SIGTERM 後の graceful shutdown を確かめます。docker・kind・kubectl・istioctl・linkerd・openssl が要ります。snap 版 docker は `/tmp` を読めないため、一時ファイルは `target/tmp` に置く |
| Helm chart | `tools/release/helm-kind-test.sh <veil-image>`（例: `ghcr.io/aofusa/veil:musl-v<版>`） | kind に `deploy/helm/veil` を入れて試験します。既定の values（`helm test`、port-forward で `/` と h2c が 200、アクセスログ、Pod の `securityContext`）、TLS・HTTP/3・metrics・ServiceMonitor・ダッシュボードの values への upgrade（Pod が入れ替わり、HTTPS と `/__metrics` が返る）、自分の設定（`--set-file config`）への upgrade |
| Grafana のダッシュボード | `tools/grafana/test-dashboard.sh [veil-image]`、`python3 tools/grafana/gen_dashboard.py [--check]` | 台本は `gen_dashboard.py --check` を回し、`examples/grafana` の compose の例を起動し（docker が要る）、負荷を掛けて全パネルの式を Prometheus に問い合わせます。有効な機能のパネルは結果が空でないこと（メトリクスやラベルの名前を変えると落ちる）。`examples/grafana/veil-overview.json`（と `deploy/helm/veil/dashboards/` の写し）は `gen_dashboard.py` が作ります。JSON を直さず、生成側を直して作り直す |
| サービスメッシュ（Istio） | `tools/k8s/mesh-e2e.sh <stock\|veil\|mixed> <smoke\|tasks\|gateway\|telemetry\|wasm\|ambient\|observe\|chaos\|all>` | Envoy の代わりの veil: サイドカー・ゲートウェイ・waypoint・bookinfo と Kiali / Grafana / Jaeger・カオス（[mesh.md](mesh.md)）。`observe` は bookinfo を Prometheus・Kiali・Grafana・Jaeger（Istio の samples/addons）と動かし、Kiali のグラフ（全部の辺に mTLS の鍵マーク）、Istio のダッシュボードのパネルの式、4 つのサービスにまたがるトレース、`istioctl analyze`、Pod の起動時間、SIGTERM の排出を確かめます。`chaos` は負荷を掛けたまま istiod を再起動・停止し、宛先の Pod を消し、プロキシのプロセスを殺す |
| サービスメッシュ（Linkerd） | `tools/k8s/linkerd-e2e.sh <stock\|veil\|mixed> <smoke\|tasks\|ops\|certs\|viz\|all>` | linkerd2-proxy の代わりの veil（[mesh.md](mesh.md)）。`viz` は emojivoto と booksapp で `linkerd viz` を確かめる |
| Gateway API の conformance | `tools/k8s/mesh-gateway-conformance.sh <stock\|veil>` | Istio の GatewayClass で GATEWAY-HTTP（コアと Istio が対応する拡張機能） |
| istiod の xDS のフィクスチャ | `cargo test --test mesh_istio_fixtures --features mesh-istio` | `tools/k8s/mesh-fixtures.sh` で保存した xDS の変換（NACK が無い・主な設定） |
| サービスメッシュの性能 | `tools/k8s/mesh-bench.sh [rounds] [duration]`、`tools/k8s/linkerd-bench.sh [rounds] [duration]` | fortio で veil と Envoy（Istio）・linkerd2-proxy（Linkerd）のサイドカーを比べます。クライアントとサーバの両側のプロキシ、交互のラウンド（[mesh.md](mesh.md)） |
| 透過転送の syscall | `tools/k8s/mesh-syscalls.sh [image] [connections]` | 透過転送した接続あたりに veil が出す syscall を数える（strace） |

`mesh-e2e.sh`・`linkerd-e2e.sh` は最初の引数が動かし方です（`mesh-gateway-conformance.sh` は `stock`・`veil` だけ）。`stock` は同じ試験を本家のプロキシで回し（台本の確認）、`veil` は veil で回し、`mixed` は一部の
ワークロードを veil、残りを本家にして両方向の通信を通します。kind・kubectl・istioctl・linkerd が要ります。
`tools/k8s/mesh-fixtures.sh` は istiod の xDS を `tests/fixtures/istio/<版>/` に保存し、`mesh_istio_fixtures` がそれを変換します。

### テストカバレッジ

#### ユニットテストの範囲

- **CIDR/IPフィルタリング**: IPアドレスフィルタリング、CIDR範囲検証
- **レート制限**: スライディングウィンドウレート制限、エントリ管理
- **設定パース**: TOMLパース、デフォルト値
- **ロードバランシング**: Round Robin、Least Connections、IP Hashアルゴリズム
- **ヘルスチェック**: サーバー状態管理、成功/失敗カウント
- **コネクションプール**: プール管理、タイムアウト検証
- **キャッシュ管理**: メモリ/ディスクキャッシュ、キー生成
- **HTTP/2**: フレームエンコード/デコード、HPACK圧縮
- **セキュリティ**: セキュリティ設定、カーネルバージョン検出
- **WASM**: Proxy-Wasm ABI、フィルターライフサイクル、ホスト関数コールバック
- **ユーティリティ**: 各種ヘルパー関数

#### 統合テストの範囲

- TCP接続処理
- HTTPサーバーレスポンス
- 複数サーバー連携
- 動的ポート割り当て
- TLS証明書生成
- 設定ファイル生成
- ポート可用性ユーティリティ

#### E2Eテストの範囲

- **プロキシコア**: 基本リクエスト、ヘルスエンドポイント
- **ヘッダー操作**: ヘッダーの追加/削除、バックエンドID
- **ロードバランシング**: Round Robin分散
- **静的ファイル配信**: インデックスファイル、大容量ファイル
- **圧縮**: gzip、brotli、優先順位処理
- **バックエンドアクセス**: 直接バックエンド接続
- **Prometheus**: メトリクスエンドポイント
- **エラーハンドリング**: 404レスポンス
- **HTTPリダイレクト**: HTTPからHTTPSへのリダイレクト（専用の veil インスタンス `proxy_redirect.toml` の `listen_cleartext` + `enable_secure_redirect`。メインのテスト用プロキシは `listen_cleartext` で平文 h2c を配信するため）
- **並行性**: 並行および順次リクエスト
- **パフォーマンス**: レスポンスタイム検証
- **Content-Type**: HTML、JSON処理
- **Keep-Alive**: 持続接続
- **カスタムヘッダー**: User-Agent、Hostヘッダー

### 環境クリーンアップ

すべてのテスト環境は自動的にクリーンアップされます：

- **Rust Dropトレイト**: サーバー構造体がスコープを抜けると自動終了
- **シェルスクリプトのtrap**: 成功/失敗/中断時にクリーンアップ
- **Graceful Shutdown**: SIGTERM → 待機 → SIGKILLの段階的終了
- **プロセスクリーンアップ**: 残存プロセスの自動クリーンアップ

クリーンアップ機構により、テスト結果に関わらず、テスト実行後にクリーンな状態が保証されます。

### テストファイル構造

```
veil-proxy/
├── src/
│   ├── security.rs      # ユニットテスト
│   ├── cache/           # ユニットテスト
│   ├── http2/           # ユニットテスト
│   └── ...
├── tests/
│   ├── integration_tests.rs  # 統合テスト
│   ├── e2e_tests/            # E2E テスト（main.rs が共通のヘルパー、機能ごとに 1 ファイル）
│   ├── e2e_setup.sh          # E2E環境セットアップ
│   ├── run_bench.sh          # ベンチマーク自動化
│   └── common/
│       └── mod.rs            # テストユーティリティ
└── benches/
    ├── throughput.rs      # スループットベンチマーク
    ├── latency.rs         # レイテンシベンチマーク
    ├── http2.rs           # HTTP/2ベンチマーク
    ├── http3.rs           # HTTP/3ベンチマーク
    ├── wasm.rs            # WASM フィルターのベンチマーク
    ├── tls.rs             # TLSベンチマーク
    ├── compression.rs     # 圧縮ベンチマーク
    ├── connection_pool.rs # コネクションプールベンチマーク
    ├── cache.rs           # キャッシュベンチマーク
    ├── load_balancing.rs  # ロードバランシングベンチマーク
    ├── websocket.rs       # WebSocketベンチマーク
    ├── memory.rs          # メモリ使用量ベンチマーク
    └── routing.rs         # ルーティングベンチマーク
```

### 継続的インテグレーション

| workflow | いつ | 何を |
|---|---|---|
| `ci.yml` | `main` への push・pull request | rustfmt・メッセージの検査・clippy（`full`・`full,epoll`・`full` とメッシュの feature・feature を全部外した構成）・文書・feature の組み合わせのビルド・単体と統合の試験・プロパティの試験・Proxy-Wasm の適合の試験・ランタイムの取り消しの試験・メッシュの単体試験と xDS のフィクスチャ・Python の文書と Linux の wheel の `stubtest` |
| `bindings.yml` | `main` への push・pull request のうち `src/`・`crates/`・`examples/api/`・`tests/api/`・マニフェスト・同梱の Swagger UI に触れるもの | macOS（arm64、`macos-15`）と Windows（x86_64、`windows-2022`）で `tests/api/library_e2e.sh c` と `python`、Linux（`ubuntu-24.04`）で `c`: C のライブラリ（`veil-capi`）と例、Python の wheel と単体・E2E（HTTP/1.1・h2c・ストリーミング・async・L4・gRPC・GraphQL） |
| `examples-nightly.yml` | 毎晩 | 移行ガイドの nginx・Envoy との等価性、Grafana のダッシュボード |
| `container-security-nightly.yml` | 毎晩 | ファジング・カオス・h2spec / h3spec・セキュリティの検査、Windows（`windows-2022`、`full-windows`）と macOS（`macos-15`、`full-macos`）の単体テスト（`cargo test --lib`）と clippy |
| `release.yml` | タグ | 全プラットフォームの wheel・crates・パッケージ・コンテナイメージ（draft のリリース） |

E2E（`./tests/e2e_setup.sh test`）は CI ではなく手元で回します。`bindings` の job を手元で再現するには、その OS で同じ
台本を回します（Windows は Git Bash から `PY3=python`、HTTP/2 の使える curl を `PATH` の先頭、NASM と MSVC を入れておく）。

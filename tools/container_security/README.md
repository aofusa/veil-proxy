# container_security テストスイート

Veil の **Docker イメージ**（`veil:glibc` 等）を対象に、ファジング・カオスエンジニアリング・プロトコル準拠・セキュリティスキャンを **docker コマンドのみ** で実行するオーケストレータです。

ホストに Rust や h2spec をインストールする必要はありません。バックログ上は [F-07](../../docs/backlog/features/fuzzing-chaos-security.md) の一部で、F-52〜F-57 で段階的に拡充されています。

---

## 前提条件

| 項目 | 内容 |
|------|------|
| Docker | daemon が起動し、`docker info` が成功すること |
| Veil イメージ | 既定 `veil:glibc`（[docker/README.md](../../docker/README.md) 参照） |
| TLS 証明書 | `docker/assets/ssl/cert.pem` と `key.pem` が存在すること |
| seccomp | `docker/assets/security/seccomp.json`（io_uring 許可） |

イメージのビルド例:

```bash
cd docker
docker build -f Dockerfile.glibc -t veil:glibc --build-arg CARGO_FEATURES='full' ..
```

証明書が無い場合:

```bash
openssl req -x509 -newkey EC -pkeyopt ec_paramgen_curve:secp384r1 -nodes \
    -keyout docker/assets/ssl/key.pem \
    -out docker/assets/ssl/cert.pem \
    -days 3650 \
    -subj "/CN=localhost" \
    -addext "subjectAltName=DNS:localhost,IP:127.0.0.1"
```

---

## クイックスタート

リポジトリルートから:

```bash
# 既定（libFuzzer / cargo-audit / cargo-deny と重いフェーズはスキップ。既定値は「スキップ制御」の表）
./tools/container_security/run.sh
```

所要時間の目安: 10〜20 分（h2spec・Toxiproxy カオス含む）

レポート出力先: `tools/container_security/results/`。`run.sh` は始めに、この最上位の前回のレポート（ファイル）を消します
（`.gitkeep` と、ビルドのキャッシュ等のディレクトリは残します）。前回の結果を残したいときは、先に別の場所へ写してください。

### 判定の行の決まり

各フェーズの台本は、自分のレポートに判定の行を 1 行書きます。集計（`lib/report.sh`）はその行だけで決めます。

| 行 | 集計 |
|---|---|
| `<判定の名前>: ok` / `<判定の名前>: ok (WARN: …)` | passed（`WARN` は、赤にしない指摘の件数を添えた ok） |
| `<判定の名前>: FAIL (…)` / `: FAILURES (…)` / `: failed (…)`、行頭の `FAIL <項目>` | failed |
| `<判定の名前>: skipped (…)` | skipped（飛ばしたフェーズも必ず書く） |
| 判定の行が無い・レポートが無い | failed（`no verdict line`・`report missing`。途中で終わった・書かずに終わった） |

- 判定の名前はフェーズの名前と同じです。違うものは toxiproxy（`toxiproxy_chaos`）・circuit_breaker（`circuit_breaker_chaos`）・
  slowloris（`slowloris_chaos`）・security（`security_scan`）で、`lib/report.sh` の一覧に書いてあります。
- 有効にしたのに走れない（veil のコンテナが無い・イメージを作れない・道具が動かない）ときは、飛ばした扱いにせず
  `FAIL (cannot run: …)` を書きます。
- 赤にしない指摘: ZAP の WARN-NEW と、semgrep のレジストリの規則（`p/rust` 等）の検出は、件数を添えた ok です。ZAP の FAIL-NEW、
  semgrep の独自の規則（`.semgrep/`）の検出、gitleaks の検出、SBOM を作れないこと、pumba でヘルスが戻らないことは failed です。

---

## 実行パターン

### 通常 CI / 開発

```bash
./tools/container_security/run.sh
```

### スモーク（重いフェーズを省略）

```bash
SKIP_TRIVY=1 SKIP_H2SPEC=1 SKIP_TESTSSL=1 ./tools/container_security/run.sh
```

### GitHub Actions での実行（`.github/workflows/container-security-nightly.yml`）

| ジョブ | 頻度 | 内容 |
|--------|------|------|
| `suite` | 毎日 | 既定フェーズ（trivy / h2spec / h3spec（必須・既知の失敗の一覧の外は失敗）/ toxiproxy / testssl / semgrep / gitleaks / cargo-audit / cargo-deny / 短時間 libFuzzer）を glibc・musl で |
| `chaos-extended` | 毎週 | bad_backend / Pumba netem / リソース枯渇 / syscall 障害注入 / OWASP ZAP |
| `sanitizers` | 毎週 | ASAN・TSAN の E2E カオス + ASAN libFuzzer（コーパスを cache で持ち越し `FUZZ_CMIN=1`） |
| `e2e` | 毎日 | `tests/e2e_setup.sh test`（io_uring / epoll） |
| `sbom` | 毎日 | SBOM 生成 + grype 照合。リリース公開時は `release-sbom.yml` がアセットへ添付 |

### nightly / リリース前（フル拡張）

```bash
SKIP_LIBFUZZER=0 SKIP_CARGO_AUDIT=0 SKIP_CARGO_DENY=0 SKIP_TRIVY=0 \
  ./tools/container_security/run.sh
```

nightly の `suite` ジョブ（`.github/workflows/container-security-nightly.yml`）は、これに `H2SPEC_FULL=1`・`H3SPEC_REQUIRED=1`・`H3SPEC_STRICT=1`・`FUZZ_MAX_TIME=300` と、vendoring 版を GitHub の勧告と照合する API の上限を広げる `GITHUB_TOKEN` を足して回します。

### libFuzzer のみ

```bash
# 既定: 各ターゲット 2000 runs、最大 120 秒/ターゲット
./tools/container_security/fuzz/run_libfuzzer.sh

# runs / 時間を変更
FUZZ_RUNS=5000 FUZZ_MAX_TIME=300 ./tools/container_security/fuzz/run_libfuzzer.sh
```

初回はコンテナ内で `cargo-fuzz` のインストールと `veil` のビルドが走るため **15〜20 分** かかることがあります。2 回目以降はキャッシュで短縮されます。

検証済み例（4 ターゲット × 2000 runs、クラッシュなし、`libfuzzer: ok`）:

```bash
FUZZ_RUNS=2000 FUZZ_MAX_TIME=120 ./tools/container_security/fuzz/run_libfuzzer.sh
```

### h2spec のみ

```bash
./tools/container_security/run_h2spec.sh
```

---

## テストフェーズ一覧

`run.sh` は以下の順で実行します。終了時に `trap cleanup` でコンテナ・ネットワークを削除します。

| フェーズ | スクリプト / ツール | 検証内容 |
|----------|---------------------|----------|
| 0 起動 | `lib/common.sh` | ネットワーク作成、ハーネスビルド、Veil 起動、ヘルス待ち |
| 0b カオス基盤 | `chaos/toxiproxy_setup.sh` | whoami backend + Toxiproxy 2.9（API :8474、proxy :8480） |
| 0c 実行時セキュリティ | `validate_veil_image_security` | ReadonlyRootfs、seccomp、特権降下ログ |
| 1 HTTP ファジング | `harness/tools`（Rust `fuzz-http`） | 不正ヘッダー・不完全リクエストのブラックボックス送信 |
| 1b libFuzzer | `fuzz/run_libfuzzer.sh` | HPACK / TOML / HTTP/2 フレーム / HTTP/1 ヘッダー境界（オプション） |
| 1c libFuzzer(ASAN) | `fuzz/run_libfuzzer_asan.sh` | 上記を AddressSanitizer + 永続 corpus で実行（F-71、既定 SKIP） |
| 1d libFuzzer(TSAN) | `fuzz/run_libfuzzer_tsan.sh` | ThreadSanitizer でデータ競合検出（F-71、既定 SKIP） |
| 2 h2spec | `harness/scripts/h2spec_run.sh` | HTTP/2 プロトコル準拠（TLS + H2C） |
| 2b h3spec | `harness/scripts/h3spec_run.sh` | HTTP/3・QUIC のプロトコル準拠（h3spec のエラーケース）。既定は記録と事後のヘルス確認だけ。`H3SPEC_STRICT=1` で、既知の失敗の一覧（`harness/scripts/h3spec_known_failures.txt`。件数と、失敗してよいケース）の外の失敗・件数の不足・要約の行が無いこと・タイムアウトを、`H3SPEC_REQUIRED=1` でバイナリが無いことを `h3spec_report.txt` の FAIL として書く（集計で failed になり、`run.sh` が 1 で終わる）。h3spec を回すのはこの段だけ（`SKIP_H3SPEC=1` なら回さない）。h3spec か quiche を上げたら一覧を見直す（F-94・F-95） |
| 3 カオス負荷 | `harness/scripts/chaos_load.sh` | 高並行 HTTP/HTTPS、接続チャーン、SIGHUP リロード |
| 3b Toxiproxy | `toxiproxy_chaos.sh` | 遅延注入・回復、`limit_data` による接続リセット |
| 3c サーキットブレーカー | `circuit_breaker_chaos.sh` | upstream 障害 → CB 発火 → 回復（Prometheus + 5xx カウント） |
| 3d slowloris | `slowloris_chaos.sh` | 部分リクエストによる backpressure、事後ヘルス |
| 3e bad_backend | `chaos/bad_backend_chaos.sh` | バックエンドのプロトコル違反（F-67、既定 SKIP。B-16/B-17 検出実績） |
| 3f Pumba netem | `chaos/pumba_chaos.sh` | パケットロス/遅延/重複/破損/順序逆転 + 複合(loss+delay)の注入と回復（F-69、既定 SKIP） |
| 3g リソース枯渇 | `chaos/resource_exhaustion_chaos.sh` | cgroup 制約下の高並行負荷で panic/OOM/ハング回避（F-68、既定 SKIP。`RX_MEMORY_FLOOR` より小さい段の、負荷をさばいた後のメモリの枯渇は境目の記録で、合否に数えない。B-509） |
| 3h syscall 障害注入 | `chaos/syscall_chaos.sh` | strace inject で io_uring_enter/setup に EBUSY/ENOMEM/EINTR/EFAULT を注入し panic/segfault なしを検証（F-86、既定 SKIP。CAP_SYS_PTRACE 必要） |
| 3i E2E sanitizer | `chaos/e2e_sanitizer_chaos.sh` | ASAN/TSAN ビルドの Veil にカオス負荷 + SIGHUP を与え UAF/リーク/データ競合を実行検出（F-85、既定 SKIP。`RUN_E2E_ASAN=1`/`RUN_E2E_TSAN=1`。両方 1 なら address → thread の順に別々に回し、`e2e_sanitizer_<sanitizer>_report.txt` に分ける。B-241）。LeakSanitizer は終了時に走るので SIGTERM 後の終了（`SAN_EXIT_WAIT` 秒以内・終了コード 0）まで確かめ、ptrace を妨げる seccomp・Landlock・特権降格は外して起動する（B-116） |
| 4 セキュリティ | `security_scan.sh` | TLS ハンドシェイク、メソッド制限、TRACE、パストラバーサル |
| 4a testssl | `security/run_testssl.sh` | `drwetter/testssl.sh` コンテナで TLS 設定スキャン |
| 4b cargo-audit | `security/run_cargo_audit.sh` | Rust 依存関係の脆弱性（と、ライブラリが同梱する Swagger UI の npm の advisory。F-264）。vendoring 版（`third_party/*`）は `README.veil.md` の元の名前と版で RustSec と GitHub の勧告（`vendored_ghsa_audit.py`）に照合し、差分で直した勧告は `- advisory-ignore: ID（理由）` で外す（F-277） |
| 4c cargo-deny | `security/run_cargo_deny.sh` | advisory + ライセンス（`deny.toml`） |
| 4d semgrep(SAST) | `security/run_semgrep.sh` | 自作コードの静的解析（`p/rust`+`p/security-audit`、F-64） |
| 4e SBOM | `security/run_sbom.sh` | syft で source(CycloneDX)+image(SPDX) 生成（F-65） |
| 4f ZAP(DAST) | `security/run_zap.sh` | OWASP ZAP baseline（F-66、既定 SKIP） |
| 4g gitleaks | `security/run_gitleaks.sh` | シークレット（鍵/トークン）誤コミット検出（SARIF、F-75） |
| 4h smuggling | `security/run_smuggling.sh` | HTTP リクエストスマグリング能動テスト（CL.TE/TE.CL を 400 検証、F-76） |
| 4i differential | `security/run_differential.sh` | Veil vs nginx の応答差分比較（曖昧解釈検出、F-77、専用トポロジ・既定 SKIP） |
| 4j full features | `security/run_full_features_security.sh` | admin/compression+cache/http3/l4/ws/grpc/rate-limit/wasm/metrics/otel プローブ（F-90） |
| 5 Trivy | `run_trivy_scan` | イメージ脆弱性（HIGH/CRITICAL） |
| 6 レポート集約 | `lib/report.sh` | `suite_summary.json` / `suite_summary_junit.xml`（同じ判定から書く。失敗には理由が付く）。failed のフェーズが 1 つでもあれば `run.sh` は終了コード 1 で終わる（B-217。各フェーズは失敗しても続行し、最後にまとめて判定する）。判定は各レポートの判定の行だけで決める（上の「判定の行の決まり」）。`run.sh` の終了コードを決めるのはこの集計だけで、各台本の `*_BLOCKING` は台本の終了コードにしか効かない。自己試験（docker 不要）は `python3 tools/container_security/lib/test_report.py`（集計）・`lib/test_h3spec_verdict.py`（h3spec の照合）・`lib/test_phase_verdicts.py`（偽の docker で semgrep・sbom・zap・gitleaks の台本を回し、判定の行を確かめる） |
| 最終 | `health_check.sh` | 全フェーズ後の応答確認（最大 10 回リトライ） |

---

## libFuzzer ターゲット（F-52）

`fuzz/` クレート（`veil-fuzz`）から `veil` ライブラリをリンクして実行します。

| ターゲット | 対象 |
|-----------|------|
| `hpack_decode` | HTTP/2 HPACK デコーダ |
| `config_toml` | 設定 TOML パーサ（`test_config_file`） |
| `http2_frame_decode` | HTTP/2 フレームデコーダ |
| `http_header_validate` | HTTP/1 ヘッダー名・値の境界検証（`fuzz_api`） |
| `io_uring_executor` | io_uring executor への擬似 CQE 注入（異常 res・偽造/stale user_data・順序逆転・ガードの再入。`fuzz_api::io_uring_executor_smoke`、F-84・F-279） |
| `http2_connection_state` | HTTP/2 の接続状態機械（SETTINGS・ストリームの列・CONTINUATION。HPACK の表・同時ストリーム数・ヘッダブロックの上限。F-279） |
| `http_response_parse` | 上流の応答のヘッダの解析と chunked の復号（一括と 1 バイトずつ・厳格と緩いの一致。F-279） |
| `path_norm` | パスの正規化（ドットのセグメントが残らない・クエリを保つ。F-279） |
| `h3_field_section` | HTTP/3 の要求のフィールドセクションの検査（RFC 9114 §4.3.1。F-279） |
| `h3_priority` | HTTP/3 の要求の優先度（RFC 9218 の `priority` ヘッダ・PRIORITY_UPDATE の値）の読み取り（panic しない・結果が範囲内。F-360） |
| `crl_scope` | メッシュの失効リストを選ぶための印（証明書・失効リストの DER、issuingDistributionPoint と CRL 配布点の突き合わせ）の読み取り（panic しない・読み手どうしが食い違わない。F-379）と、符号化だけが違う名前の比べ（B-776） |
| `wasm_abi` | WASM モジュール/ABI 境界（`fuzz_api::wasm_module_smoke`、F-70。`--features wasm` で有効化。手元では `cargo fuzz run wasm_abi --features wasm`） |
| `wasm_host_abi` | WASM ホスト ABI 境界＝ゲスト→ホスト マップ復元の冪等性（`fuzz_api::wasm_host_abi_map_smoke`、F-70。`--features wasm`。`RUN_WASM_FUZZ=1` で有効化） |

環境変数:

| 変数 | 既定 | 説明 |
|------|------|------|
| `FUZZ_RUNS` | `2000` | ターゲットあたりの実行回数 |
| `FUZZ_MAX_TIME` | `120` | ターゲットあたりの最大秒数 |
| `FUZZ_TARGETS` | 上記 4 つ | スペース区切りでターゲット指定 |
| `RUST_FUZZ_IMAGE` | `rustlang/rust:nightly-bookworm` | ビルド用 Rust イメージ |
| `SKIP_LIBFUZZER` | `1`（`run.sh` 経由時） | `0` で libFuzzer フェーズを有効化 |

ローカル（cargo-fuzz インストール済み）での短時間確認:

```bash
CARGO_TARGET_DIR=/tmp/veil-build-target cargo build -p veil-fuzz
/tmp/veil-build-target/debug/hpack_decode -runs=1000
```

コンテナ実行の成功条件: レポート末尾に `libfuzzer: ok` が出力されること。

---

## 環境変数（オーケストレータ）

### スキップ制御

| 変数 | 既定 | 説明 |
|------|------|------|
| `SKIP_LIBFUZZER` | `1` | libFuzzer フェーズ |
| `SKIP_H2SPEC` | `0` | h2spec |
| `SKIP_H3SPEC` | `0` | h3spec（HTTP/3・QUIC の準拠。F-94） |
| `SKIP_TOXIPROXY` | `0` | Toxiproxy 系カオス（3b〜3d） |
| `SKIP_TRIVY` | `0` | Trivy イメージスキャン |
| `SKIP_TESTSSL` | `0` | testssl.sh |
| `SKIP_CARGO_AUDIT` | `1` | cargo-audit |
| `SKIP_CARGO_DENY` | `1` | cargo-deny |
| `SKIP_SEMGREP` | `0` | semgrep（SAST、F-64。独自の規則の検出・SARIF が無いことは failed、レジストリの規則の検出は件数を添えた ok） |
| `SKIP_SBOM` | `0` | SBOM 生成（syft、F-65。ソースとイメージのどちらかを作れなければ failed） |
| `SKIP_ZAP` | `1` | OWASP ZAP baseline（DAST、F-66。FAIL-NEW・レポートを作れないことは failed、WARN-NEW は件数を添えた ok。`zap_baseline_report.html`・`.xml` を `results/` に残す） |
| `SKIP_GITLEAKS` | `0` | gitleaks シークレットスキャン（F-75。`GITLEAKS_MODE=dir\|git`、`GITLEAKS_BLOCKING=1` で検出時 fail） |
| `SKIP_SMUGGLING` | `0` | HTTP リクエストスマグリング能動テスト（F-76。`SMUGGLING_BLOCKING=1` で退行時 fail） |
| `SKIP_DIFFERENTIAL` | `1` | Veil vs nginx 差分テスト（F-77。専用トポロジ。`DIFFERENTIAL_BLOCKING=1` で差分時 fail） |
| `SKIP_FULL_FEATURES_SECURITY` | `0` | full features セキュリティプローブ群（F-90。`FULL_FEATURES_SECURITY_BLOCKING=1` で失敗時 fail） |
| `RUN_WASM_FUZZ` | `0` | `1` で WASM 系 libFuzzer ターゲット（`wasm_abi`/`wasm_host_abi`、`--features wasm`）を実行 |
| `SKIP_BAD_BACKEND` | `1` | バックエンドプロトコル違反カオス（F-67） |
| `SKIP_PUMBA` | `1` | Pumba netem カオス（F-69。どれかの段の後にヘルスが戻らなければ failed。HTTP/3 が戻らないのは件数を添えた ok） |
| `SKIP_RESOURCE_EXHAUSTION` | `1` | リソース枯渇カオス（F-68） |
| `RX_MEMORY_SWEEP` | `128m 96m 64m 48m 32m` | リソース枯渇カオスのメモリの段（空白区切り。`SKIP_RESOURCE_EXHAUSTION_SWEEP=1` で `RX_MEMORY`〈既定 `48m`〉の 1 段だけ） |
| `RX_MEMORY_FLOOR` | `64m`（単発では `RX_MEMORY`） | この値より小さい段で合否に数えない（`NOTE:` の行と、GitHub Actions では警告の注記だけにする）のは、負荷をさばいた後（wrk の要求が 1 以上）のメモリの枯渇だけ: OOM kill と、cgroup の上限に当たった（`memory.events` の `max` が 1 以上）うえで負荷の後に応答しないこと。既定は利用者向けの目安（`docs/guide/performance.md` の 64MB）。それ以外（panic・起動の失敗・それ以外の終了・メモリの割り当ての失敗・要求を 1 件もさばかずに止まる・負荷を掛けられない・負荷の後の確認を走らせられない・コンテナを作れない）は段によらず失敗。起動した段の行には wrk の要求の数（`reqs`）・`rps` と、cgroup v2 から採ったメモリの最大（`anon_max`・`sock_max`、`memory.events` の `max` の `limit_hits`・`oom_kill`、cgroup が残っている段だけ `cg_peak`。cgroup が見つからなければ `mem=n/a`）を書く。OOM kill の段は cgroup が先に消えるので、最後に採れた値（下限）になる（B-509） |
| `RX_SETTLE_SECS` | `3` | リソース枯渇カオスで、負荷の後に状態を決める前に見続ける秒数（整数。OOM kill が負荷の終わりの後に来ることがある。その後、負荷をさばいてまだ動いていれば 1 本の接続の wrk で応答を確かめ、応えなければ 1 回だけやり直す。B-509） |
| `SKIP_SYSCALL_CHAOS` | `1` | syscall 障害注入カオス（F-86。strace inject。`SC_INJECTIONS`/`SC_WHEN_FIRST`/`SC_WHEN_STEP`。注入ごとに strace が実際に注入した回数（`injected=N`）を残す。検出（panic・終了・注入の後に応答が戻らない・`io_uring_enter` への注入が 0 回）があるか、有効にしたのに走れなければ、レポートに `syscall_chaos: FAIL` を書いて集計で failed になる。`SYSCALL_CHAOS_BLOCKING=1` は台本の終了コードも 1 にする） |
| `RUN_E2E_ASAN` | `0` | `1` で ASAN ビルドの Veil に E2E カオス負荷（F-85。nightly + -Zbuild-std。検出があるか、有効にしたのにビルド・起動できなければ、レポートに `e2e_sanitizer: FAIL` を書いて集計で failed になる。`E2E_SANITIZER_BLOCKING=1` は台本の終了コードも 1 にする） |
| `RUN_E2E_TSAN` | `0` | `1` で TSAN ビルドの Veil に E2E カオス負荷（F-85。データ競合検出） |
| `SKIP_LIBFUZZER_ASAN` | `1` | libFuzzer + ASAN（F-71） |
| `SKIP_LIBFUZZER_TSAN` | `1` | libFuzzer + TSAN（データ競合、F-71） |
| `SKIP_PUMBA_COMPOUND` | `0` | Pumba の複合障害（tc で loss+delay 同時、F-69。適用できたら「compound: applied」を残し、できなければ failed） |
| `FUZZ_CMIN` | `0` | `1` で ASAN libFuzzer の各ターゲット実行後に `cargo fuzz cmin` で永続コーパスを最小化（F-82。nightly の `sanitizers` ジョブが使用） |
| `H3SPEC_STRICT` / `H3SPEC_REQUIRED` | `0` / `0` | 既知の失敗の一覧の外の h3spec の失敗・件数の不足・タイムアウト / バイナリ未導入を `h3spec_report.txt` の FAIL にする（F-95。ハーネスコンテナへ渡す。集計で failed になる） |
| `H3SPEC_REPORT` / `H3SPEC_KNOWN_FAILURES` | `/results/h3spec_report.txt` / `harness/scripts/h3spec_known_failures.txt` | h3spec のレポートの出力先と、既知の失敗の一覧（自己試験 `lib/test_h3spec_verdict.py` が差し替える） |
| `SEED_REGRESSION_CORPUS` | `1` | `fuzz/regression_corpus/` の既知クラッシュ seed をコーパスへ複製（F-80） |
| `SEMGREP_CUSTOM_RULES` | `1` | `.semgrep/` の Veil カスタムルールを併用（F-64） |
| `SKIP_CHAOS_LOAD` | `0` | 高並行負荷 + SIGHUP（`KERNEL_REQUIRE_IO_URING=1` 時は自動） |

### h2spec

| 変数 | 既定 | 説明 |
|------|------|------|
| `H2SPEC_FULL` | `0` | `1` でフルスイート（時間増）。1 件でも落ちたら h2spec の段階を失敗に数える（B-503） |
| `H2SPEC_STRICT` | `0` | `1` で h2spec の `-S`（strict のテストケースも走らせる）。フルスイートの失敗でハーネスを終了コード 1 で止める |
| `H2SPEC_TIMEOUT` | `30` | タイムアウト秒（ハーネスへ渡す） |

### タイムアウト・ポーリング

| 変数 | 既定 | 説明 |
|------|------|------|
| `CHAOS_TIMEOUT_SEC` | `300` | カオス負荷バックグラウンドジョブの上限 |
| `DOCKER_BUILD_TIMEOUT_SEC` | `1800` | `docker build` 1 回の上限（秒）。ハーネスイメージ・カオス用のイメージのビルドが止まったとき、ジョブの時間切れまで待たずに失敗にする（B-578） |
| `RELOAD_POLL_ATTEMPTS` | `30` | SIGHUP 後のメトリクス+ヘルスポーリング回数 |
| `METRICS_PATH` | `/__metrics` | リロード完了検知用 Prometheus パス |

### イメージ・リソース名

| 変数 | 既定 |
|------|------|
| `VEIL_IMAGE` | `veil:glibc` |
| `HARNESS_IMAGE` | `veil-sec-harness:local` |
| `NET_NAME` | `veil-sec-test-net` |
| `RESULTS_DIR` | `tools/container_security/results` |
| `TRIVY_SEVERITY` | `HIGH,CRITICAL` |

### カーネル能力

| 変数 | 説明 |
|------|------|
| `KERNEL_REQUIRE_IO_URING=1` | io_uring 非対応ホストで chaos 負荷をスキップ（理由をログ・レポートに記録） |

---

## ディレクトリ構成

```
tools/container_security/
├── run.sh                 # メインオーケストレータ
├── run_h2spec.sh          # h2spec のみ
├── README.md              # 本ファイル
├── fixtures/
│   └── veil-config.toml   # テスト用 Veil 設定（Landlock・CB・prometheus）
├── chaos/
│   └── toxiproxy_setup.sh # backend + Toxiproxy 起動
├── fuzz/
│   └── run_libfuzzer.sh   # cargo-fuzz ラッパー
├── security/
│   ├── run_cargo_audit.sh
│   ├── run_cargo_deny.sh
│   ├── vendored_ghsa_audit.py   # vendoring 版を GitHub の勧告と照合（F-277）
│   ├── test_vendored_ghsa_audit.py  # 上の照合の版の範囲の解釈の試験（B-400。ci.yml で回す）
│   └── run_testssl.sh
├── lib/
│   ├── common.sh          # 起動・cleanup・run_harness
│   ├── capabilities.sh    # io_uring / kTLS 検出
│   └── report.sh          # JSON / JUnit 集約
├── harness/
│   ├── Dockerfile         # rust builder + debian + curl + h2spec + openssl
│   ├── tools/             # Rust 製ツール（fuzz-http / bad-backend、std のみ）
│   ├── fixtures/seeds/    # HTTP ファジングシード
│   └── scripts/           # 各フェーズの実行スクリプト（bash + openssl）
└── results/               # レポート出力（gitignore、.gitkeep のみ追跡）
```

---

## テスト用設定の要点

`fixtures/veil-config.toml` はランタイムで `results/veil-config.runtime.toml` にコピーされ、Veil コンテナへマウントされます。

- **Landlock** 有効（seccomp と併用）
- **Prometheus** `/__metrics` 有効（SIGHUP リロード検知・CB メトリクス用）
- **ルート `/`**: 静的ファイル（h2spec 用 200 応答）
- **`[http2] max_frame_size = 16384`**（RFC の既定）: h2spec 4.2/3 は相手のフレームの上限を 16384 と決め打ちして約 17.5 KB の HEADERS を送る。veil の既定（65536）ではこのフレームは上限の内で 431 になるので、試験では既定に戻してフレームの大きさの検査を確かめる（B-503）
- **ルート `/api/`**: `toxi-pool` upstream（Toxiproxy 経由）+ サーキットブレーカー

Toxiproxy 起動後、`prepare_veil_test_config()` が Docker DNS ホスト名 `veil-sec-toxiproxy` を **コンテナ IP に置換** します（Landlock 下の DNS/NSS 制約回避）。

---

## レポート

| ファイル | 内容 |
|----------|------|
| `fuzz_report.txt` | HTTP ブラックボックスファジング |
| `libfuzzer_report.txt` | libFuzzer 各ターゲット |
| `h2spec_*_junit.xml` | h2spec JUnit |
| `chaos_report.txt` | 高並行負荷 |
| `toxiproxy_chaos_report.txt` | 遅延・reset |
| `circuit_breaker_chaos_report.txt` | サーキットブレーカー |
| `slowloris_chaos_report.txt` | slowloris |
| `security_scan_report.txt` | TLS・メソッド制限等 |
| `testssl_report.txt` | testssl.sh |
| `cargo_audit_report.txt` | cargo-audit |
| `cargo_deny_report.txt` | cargo-deny |
| `trivy_report.txt` | イメージ脆弱性 |
| `kernel_capabilities.txt` | io_uring / kTLS |
| `suite_summary.json` | フェーズ別 pass/fail/skip 集約 |
| `suite_summary_junit.xml` | CI 向けサマリ |
| `container_inspect.json` | Veil コンテナ inspect |

---

## HIGH / CRITICAL の脆弱性の対応

外部からの脆弱性の報告の窓口は、リポジトリ直下の [SECURITY.md](../../SECURITY.md) です。この節は、検査で見つかった HIGH / CRITICAL の脆弱性への対応の流れと、例外（ignore）の基準です。

### 対応の流れ

1. **検知**: 次の結果を見ます。
   - `run.sh`（nightly の `suite` ジョブも同じ）: `results/` の `trivy_report.txt`（イメージ）と `cargo_audit_report.txt`・`cargo_deny_report.txt`（依存）。Trivy は検出があると `trivy: findings detected — triage required` を書きます。musl のイメージ（scratch）には Trivy が調べる物が無く、`trivy: skipped` になります（Rust の依存は cargo-audit・cargo-deny が見ます）。
   - grype: nightly の `sbom` ジョブ（`security/run_sbom.sh` が作るソースの SBOM と `veil:glibc` のイメージの SBOM を照合し、High 以上で失敗）と、`release.yml` の `image-test`（公開する前の musl・glibc のイメージを照合し、High 以上があれば公開しない）。`release-sbom.yml` はリリースの公開時にソースの SBOM を照合して表を出すだけで、失敗にしません。
   - `release.yml` の `advisories`: cargo-audit・cargo-deny（失敗すると何も公開しない）。
2. **トリアージ**: 配布物に入る依存か、試験・ビルド・計測だけで使う依存かを切り分けます。配布物は ghcr のイメージ（`latest`・`vX.Y.Z`・`musl` 系は musl、`glibc` 系は glibc。どちらも `full-container` でビルド。[docker/README.md](../../docker/README.md)）、GitHub Release に付ける各 OS のパッケージとアーカイブ、crates.io のクレート、PyPI のパッケージです。`run.sh`（既定の `VEIL_IMAGE` は `veil:glibc`）と nightly が調べる `veil:glibc`・`veil:musl` は `full` を入れてビルドする試験用のイメージで、公開するイメージ（`full-container`）とは feature が違います。
3. **修正**: 直した版への更新、feature の無効化、別のクレートへの置き換え、土台のイメージの差し替えのいずれかで取り除きます。
4. **検証**: `SKIP_TRIVY=0 SKIP_CARGO_AUDIT=0 SKIP_CARGO_DENY=0 ./tools/container_security/run.sh` をもう一度回し、同じ ID が出ないことを確かめます。依存だけなら、`release.yml` の `advisories` と同じく `./tools/container_security/security/run_cargo_audit.sh` と `SKIP_CARGO_DENY=0 ./tools/container_security/security/run_cargo_deny.sh` を単独で回せます（vendoring 版の照合は GitHub の API を使うので、上限に当たるときは `release.yml` と同じく `GITHUB_TOKEN` を渡します）。grype は `run.sh` に無いので、`container-security-nightly.yml` を手動で起動して（`sbom` ジョブも走ります）確かめます。
5. **記録**: 対応の内容を PR の説明かリリースノートに書きます。

### 例外（ignore）の基準

[docs/dev/security-and-ops.md](../../docs/dev/security-and-ops.md) の「サンドボックス・脆弱性検査」の方針（B-158）に従います。

- 直す版の無いもの・保守終了（unmaintained）・unsound・yanked も失敗に数えます。Trivy に `--ignore-unfixed` を、grype に `only-fixed` を戻しません（cargo-audit は `--deny warnings`、cargo-deny は `unmaintained = "all"`・`yanked = "deny"`）。
- cargo-audit はリポジトリ内のすべての `Cargo.lock`（例・試験用のクレート・計測ツール・VDS の参照サーバ。`target`・`third_party` の下は除く）を見ます。`third_party` の vendoring 版は `README.veil.md` に書いた元の版で、同梱の Swagger UI は `tools/release/update-swagger-ui.sh --audit` で、別に照合します。試験・計測だけで使う依存も失敗に数えます。
- 直せないものは、土台のイメージや依存を替えて取り除きます。
- それでも取り除けないときだけ、理由を付けて ignore に書きます。書く場所は、grype が `.grype.yaml`、cargo-audit が `.cargo/audit.toml`、cargo-deny が `deny.toml` の `[advisories]` の `ignore` です（vendoring 版の差分で直した勧告は、フェーズ 4b のとおり `third_party/*/README.veil.md` の `advisory-ignore`）。理由には、どこで使うか（配布物に入るか）、なぜ直す版を選べないか、いつ外すか（直す版が出たら、など）を書きます。直す版が出たら上げて、ignore から消します。

---

## トラブルシューティング

### Veil が起動しない

- `veil:glibc` イメージが存在するか: `docker images veil:glibc`
- TLS 証明書・seccomp プロファイルのパスを確認
- 前回のコンテナが残っている場合:

```bash
docker rm -f veil-sec-proxy veil-sec-harness veil-sec-toxiproxy veil-sec-backend veil-sec-trivy
docker network rm veil-sec-test-net
```

### Toxiproxy / `/api/` が 502

- Landlock 有効時は上流 URL が IP 置換されているか `results/veil-config.runtime.toml` を確認
- `docker logs veil-sec-toxiproxy` で proxy 状態を確認

### SIGHUP カオスで警告が出る

高並行負荷と SIGHUP が重なると、メトリクス/ヘルス復帰のポーリングが間に合わないことがあります。オーケストレータは警告ログのあと継続し、**最終 health チェック** で判定します。

### libFuzzer が遅い / ディスクを消費する

- ビルド成果物: `results/cargo-target/`（`.gitignore` 対象）
- 2 回目以降は Docker volume キャッシュで短縮
- CI では `SKIP_LIBFUZZER=1`（既定）を維持し、nightly のみ `SKIP_LIBFUZZER=0`

### ホストビルドで target/ 権限エラー

```bash
CARGO_TARGET_DIR=/tmp/veil-build-target cargo build -p veil-fuzz
```

---

## 関連ドキュメント

| パス | 内容 |
|------|------|
| [docker/README.md](../../docker/README.md) | イメージビルド・単体コンテナ実行 |
| [SECURITY.md](../../SECURITY.md) | 脆弱性の報告の窓口（検査で見つかったものの対応は上の「HIGH / CRITICAL の脆弱性の対応」） |
| [docs/backlog/features/fuzzing-chaos-security.md](../../docs/backlog/features/fuzzing-chaos-security.md) | バックログ親チケット（F-07） |
| [fuzz/](../../fuzz/) | cargo-fuzz ターゲット定義 |

---

## 残作業（バックログ）

F-52〜F-57 は完了しています。このスイートに関わる未着手のチケット（2026-11-27 時点。状態は [docs/backlog/backlog.md](../../docs/backlog/backlog.md)）:

| ID | 残件 |
|----|------|
| F-79 | ファジングのカバレッジ計測の常設化（cargo llvm-cov、suite のサマリへの統合） |
| F-83 | Nuclei（DAST のテンプレートスキャン）と、Landlock 違反を意図的に起こすコンテナの試験 |
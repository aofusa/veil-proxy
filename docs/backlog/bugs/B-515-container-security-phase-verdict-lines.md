# B-515: container_security の各フェーズの判定の行が結果を表さない（結果によらず ok を書く台本・missing を失敗に数えない集計・前回のレポート・残らない証拠）

**状態: 未着手（2026-11-30 起票。[B-506](B-506-container-security-summary-misses-phases.md) の確かめ〈2026-11-29、コードと nightly の run 46268480621 の
成果物〉で見つけた。B-506 の改修の案のうち、全フェーズに判定の行の決まりを入れるものを分けた。B-506 を先に直す）**

## 事象

- 判定の行を結果によらず「<名前>: ok」で書く台本がある。集計（`tools/container_security/lib/report.sh`）はその行で passed にする。
  - pumba: 障害の後にヘルスが戻らなくても `WARNING … ヘルス復帰せず` を書くだけで、最後に「pumba: ok」（`chaos/pumba_chaos.sh:129`）。
    compound の段は、`tc` を起動するイメージ（`gaiadocker/iproute2`）に `tc qdisc …` を渡すので `tc` が重なり（`chaos/pumba_chaos.sh:109-111`・
    `116-118`）、CI に限らず毎回走っていない（chaos-extended の `pumba_chaos_report.txt` に、tc が `tc` を対象の名前として受け取ったときの
    「Object "tc" is unknown, try "tc help".」と「compound: skipped (tc 適用不可 …)」の後に「pumba: ok」）。
  - zap: `zap-baseline.py -I`（警告があっても 0 で終わる）と `|| true` の後に「zap: ok」（`security/run_zap.sh:43-48`）。
  - semgrep: `|| true` の後に「semgrep: ok」（`security/run_semgrep.sh:45-52`）。
  - sbom: SBOM を作れなくても `|| true` の後に「sbom: ok」（`security/run_sbom.sh:31-44`）。
- 集計はレポートが無いフェーズを missing として skipped に数える（`lib/report.sh:75-76`・`94-96`）。`run.sh` の SKIP の分岐の多く
  （`run.sh:200`・`207`・`255`・`262`、`run_trivy_scan` の `:68-71`、`:225-229`）はレポートを書かないので、有効にしたフェーズが走らずに
  終わっても気づけない。run 46268480621 の chaos-extended・sanitizers では、h2spec・toxiproxy・circuit_breaker・slowloris・cargo_audit・
  cargo_deny・trivy の 7 フェーズが missing だった。
- `results/` は実行ごとに消さない（`run.sh:182-185` のコメント）ので、手元の実行では前回の古いレポートを集計し得る（飛ばしたときに
  skipped を上書きで書く分岐・台本〈`run.sh` の libfuzzer `:187`・chaos `:220`、syscall_chaos・pumba・semgrep 等〉は防げているが、書かない
  分岐〈h2spec・h3spec・toxiproxy の 3 つ・cargo_audit・cargo_deny・trivy〉と、4j を飛ばしたときのプローブのレポートは前回のものが残る）。
- `security/run_cargo_audit.sh` はホスト側で `cargo_audit_report.txt` に「cargo_audit start」（`:13`）、Swagger UI の照合（`:17`）、
  vendoring 版の GHSA の照合（`:20`）を書くが、コンテナの中の `tee /results/cargo_audit_report.txt`（`:37`。`-a` 無し）が上書きして消す。
  失敗の検出には効かない（`set -euo pipefail` なので、照合が失敗すると台本はそこで止まり、ok の行を書かない）が、成果物に証拠が残らない
  （run 46268480621 の成果物には「cargo_audit start」も GHSA の行も無く、ジョブのログにだけある）。
- syscall_chaos は `strace -o /dev/null`（`chaos/syscall_chaos.sh:130`）で、注入が実際に起きた証拠を残さない。attach の後の
  `io_uring_setup` への注入（既定の `SC_INJECTIONS`。`:23`）は、起動の後に `io_uring_setup` が呼ばれなければ空振りになる（推測）。注入の後に応答しなくなっても
  （`runtime=ok recovered=no`）findings に数えない（`:191` は runtime の値だけを見る）。findings は件数でなく 0 か 1。

## 改修案

- 判定の行の決まりを全フェーズに入れる。各台本が最後に 1 行「<フェーズ>: ok|FAIL (…)」を追記で書き（飛ばしたときは
  「<フェーズ>: skipped (…)」の 1 行を上書きで書く。本文の証拠を消さない）、集計はフェーズの名前の
  付いたその行だけを見る。行が無ければ failed にする。飛ばしたフェーズは、台本か `run.sh` が skipped の行を書く（今の libfuzzer と同じ）。
- 台本・プローブとフェーズの名前の対応を揃える（30 余り。`security` → `security_scan` のように名前が違うものがある）。
- 非ブロッキングにしている検査（zap の `-I`、pumba のヘルスの戻り、gitleaks の誤検知の扱い）を、判定の行でどう表すか（WARN を添えた ok
  か FAIL か）を決め直す。
- `run.sh` の始めに `results/` の前回のレポートを片付けるか、今回走ったフェーズだけを集計する。
- `run_cargo_audit.sh:37` の `tee` を追記にする。
- pumba の compound の段のコマンドから `tc` を外す（`:111`・`118`。イメージが `tc` を起動する）。
- syscall_chaos は strace の出力を残し、注入が起きた回数を判定に入れる。`recovered=no` を findings に数え、findings を件数にする。
- 手間は大（1.5〜3 日。全ジョブの確かめも要る）。

## 受け入れ条件

- ヘルスが戻らない pumba・作れない SBOM・検出のある zap・semgrep が、決めた扱い（failed か WARN を添えた ok）になり、黙って passed にならない。
- 有効にしたフェーズのレポートが無いと failed になる。
- pumba の compound の段が走り、遅延と損失を入れたことがレポートに残る。
- 前回の実行のレポートが集計に入らない。
- `cargo_audit_report.txt` に Swagger UI と GHSA の照合の結果が残る。
- `syscall_chaos_report.txt` に注入が起きた回数が残り、注入の後に応答しないと failed になる。

## 関連

- [B-506](B-506-container-security-summary-misses-phases.md)（集計に入っていない 3 つのフェーズと、集計・JUnit の判定）
- [B-217](B-217-container-security-false-ok.md)（集計で failed なら `run.sh` が 1 で終わる）
- [B-509](B-509-resource-exhaustion-floor-runner-speed.md)（判定の行の形の手本）

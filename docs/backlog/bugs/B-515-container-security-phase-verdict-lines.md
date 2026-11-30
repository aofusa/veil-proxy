# B-515: container_security の各フェーズの判定の行が結果を表さない（結果によらず ok を書く台本・missing を失敗に数えない集計・前回のレポート・残らない証拠）

**状態: 修正済み（2026-11-30、fix/container-security-verdicts。自己試験と手動の nightly〈run 46524810912〉で確かめた。2026-11-30 起票。[B-506](B-506-container-security-summary-misses-phases.md) の確かめ〈2026-11-29、コードと nightly の
run 46268480621 の成果物〉で見つけた。B-506 の改修の案のうち、全フェーズに判定の行の決まりを入れるものを分けた）**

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

## 対応（2026-11-30）

決めたこと（利用者の「推奨で」に従う）: 非ブロッキングの検査は検査ごとに扱いを決める。前回のレポートは `run.sh` の始めに消す。
判定の行に加えて、行頭の `FAIL <項目>` も失敗に数える。

- 集計（`lib/report.sh`）: 各フェーズの判定の行（`<判定の名前>: ok|FAIL|FAILURES|failed|skipped`）と、行頭の `FAIL <項目>` だけで決める。
  レポートが無い・判定の行が無いフェーズは failed にし、理由（`report missing`・`no verdict line`）を JSON と JUnit に書く。
  本文のどこかの `: ok` や `healthy_after_fuzz=true` では passed にしない。
- 飛ばす分岐は必ず `skipped` の行を書く（`lib/common.sh` の `write_skipped`）: h2spec・toxiproxy の 3 つ（`else` の枝が無かった）・
  cargo_audit・cargo_deny・trivy・libfuzzer・h3spec、full_features_security を飛ばしたときの子のフェーズ 11 個、h3spec のバイナリが
  無いとき。`run.sh` は始めに `results/` の最上位の前回のレポートを消す（`clear_previous_reports`。`.gitkeep` とディレクトリは残す）。
- 結果によらず ok を書いていた台本:
  - pumba: ヘルスが戻らない段があれば `pumba: FAIL`。HTTP/3 が戻らないのは件数を添えた ok。compound の段は引数から `tc` を外し
    （イメージの ENTRYPOINT が `tc`）、適用できたら「compound: applied」を残す。適用できなければ失敗。
  - zap: `-I` と `|| true` をやめ、終了コードで見分ける（0 = ok、2 = WARN だけ → `ok (WARN: n)`、1 = FAIL-NEW → FAIL、それ以外 → FAIL）。
    html・xml は、コンテナの中の利用者が `results/` に書けずに作られていなかった（事象に無かった欠け。AccessDeniedException）。
    書ける作業ディレクトリを渡して `results/` へ写し、xml が無ければ FAIL。
  - semgrep: SARIF が無い・壊れていれば FAIL、独自の規則（`.semgrep/`）の検出は FAIL、レジストリの規則の検出は `ok (WARN: n)`
    （今の 2,616 件は `p/rust` の unsafe の使用の一覧などで、独自の規則の検出は 0 件）。
  - sbom: ソースとイメージのどちらかを作れなければ FAIL。gitleaks: 検出・道具の失敗に FAIL の行。bad_backend: panic の痕跡・veil が
    止まっていれば FAIL。chaos・testssl・differential・trivy・fuzz にも結果どおりの判定の行を足した。
- 有効なのに走れないとき（veil のコンテナが無い等。zap・pumba・smuggling・full_features_security・differential）は、`skipped` ではなく
  `FAIL (cannot run: …)`。
- cargo_audit: コンテナの中の最初の `tee` を追記にした（Swagger UI と GHSA の照合の結果が残る）。どの段で止まっても
  `cargo_audit: FAIL` を残す（cargo_deny も同じ）。
- syscall_chaos: strace の出力をコンテナの中に残し、注入ごとに `injected=N` を書く（trace は注入する syscall だけ）。`recovered=no` と、
  `io_uring_enter` への注入が 0 回のものを findings に数える。**`io_uring_setup` への注入は空振りだった**（事象の推測のとおり。
  nightly で `injected=0`。strace は veil が応答してから attach するので、リングを作る `io_uring_setup` は呼ばれない）ので、
  既定の注入から外した。`io_uring_enter` の 3 つは 75〜81 回注入されている。
- 自己試験（docker 不要。ci.yml の messages ジョブ）: `lib/test_report.py`（16 本）を新しい決まりに合わせ、`lib/test_phase_verdicts.py`
  （18 本）を足した。偽の docker（道具の出力ファイルと終了コードだけを真似る）で本物の semgrep・sbom・zap・gitleaks・pumba の
  台本を回す。
- 手動の nightly:
  - 1 回目（run 46488994883、23fe9e9f）: suite の semgrep が `no verdict line` で failed。独自の規則の検出を数える `grep` が 0 件のとき
    1 で終わり、`pipefail` で台本が判定の行を書く前に止まっていた（このチケットの実装の誤り）。集計が「判定の行が無い」を失敗に
    したので見つかった。`|| true` で受け、同じ入力を `test_phase_verdicts.py` に入れた（直す前の台本では 2 本が失敗する）。
  - 2 回目（run 46524810912、8f25ec11）: suite（glibc・musl）は成功。glibc は passed 30・skipped 9・failed 0 で、レポートの無い
    フェーズは 0。semgrep は「ok (WARN: 2616 …)」。chaos-extended は passed 21・skipped 18・failed 0（1 つ前の版では missing が 7）。
    pumba は「compound: applied (delay 80ms loss 8% on eth0)」「health during compound: up」「pumba: ok (compound=applied)」。
    zap は「zap: ok (WARN: 9 WARN-NEW alerts …)」で、`zap_baseline_report.html`・`.xml` が成果物にある。`cargo_audit_report.txt` に
    「cargo_audit start」・Swagger UI・GHSA の照合の行が残る。syscall_chaos は `injected=80`・`81`・`78`。e2e の 4 つ・sbom も成功。

残り（確かめ）:

- [x] 負の確かめ: pumba の台本は、偽の docker の自己試験で確かめる形にした（`PumbaTests` の 5 本。Docker Desktop の WSL では
  netem を試せないため）。ヘルスが戻らない（veil が止まった）と `pumba: FAIL (unhealthy_after_recovery=6 compound=applied)`、
  複合の段の tc を適用できないと `pumba: FAIL (… compound=failed)`、HTTP/3 だけが戻らないと件数を添えた ok、veil のコンテナが
  無いと `FAIL (cannot run: …)`。適用できる側は nightly（run 46524810912）で確かめた。syscall_chaos・h3spec・サニタイザの負の
  確かめは [B-506](B-506-container-security-summary-misses-phases.md) の「残り」（aofish の Docker で確かめた）。

## 関連

- [B-506](B-506-container-security-summary-misses-phases.md)（集計に入っていない 3 つのフェーズと、集計・JUnit の判定）
- [B-217](B-217-container-security-false-ok.md)（集計で failed なら `run.sh` が 1 で終わる）
- [B-509](B-509-resource-exhaustion-floor-runner-speed.md)（判定の行の形の手本）

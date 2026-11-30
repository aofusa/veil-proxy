# B-506: container_security の集計（`lib/report.sh`）に h3spec・syscall カオス・E2E サニタイザのレポートが入っておらず、失敗しても `run.sh` が成功で終わる

**状態: 修正済み（2026-11-30、fix/container-security-verdicts。自己試験・手動の nightly〈run 46481584826〉・Docker での負の確かめ
〈aofish〉で確かめた。2026-11-28 起票、feat/v0120-docs-cleanup。[F-341](../features/F-341-user-docs-structure.md) で `SECURITY.md` の
手順を `tools/container_security/README.md` へ移したときに見つけた。2026-11-29 にコードと nightly の成果物〈run 46268480621〉で確かめ直し、
改修案と受け入れ条件を書き直した）**

## 事象

- `tools/container_security/run.sh:204-208`（フェーズ 2b）は `run_harness h3spec h3spec || log …` で h3spec の失敗を警告にして続ける。
  `|| log` で続ける段階の成否は、`lib/report.sh` の `aggregate_reports` が作る `suite_summary.json` の `status: "failed"` だけで決まる
  （`run.sh:306-313`）。fuzz・h2spec・security は `|| log` が無く `set -e` で、chaos のタイムアウト・最後のヘルスは `die` で、その場で 1 で
  終わる（`run.sh:175`・`198`・`216`・`245`・`295`）。
- ところが `lib/report.sh:11-48` の `phases` に h3spec・syscall_chaos・e2e_sanitizer が無い（`git log -S` で一度も入ったことが無い）。
  `harness/scripts/h3spec_run.sh` は `H3SPEC_STRICT=1`・`H3SPEC_REQUIRED=1` で `h3spec_report.txt` に FAIL を書いて 1 で終わるが、集計に
  入らないので `run.sh` は 0 で終わる（AGENTS.md の「container_security の判定は本当に走ったかを見る」に反する）。
- しかも `h3spec_report.txt` は、フェーズ 4j で上書きされる。`security/run_full_features_security.sh` が走らせる
  `harness/scripts/http3_probe.sh:118-129`（S-H3-09）が、`h3spec_run.sh` を `H3SPEC_STRICT=0`・`H3SPEC_REQUIRED=0` でもう一度走らせる
  （`run_full_features_security.sh:75-82` が渡すのは `VEIL_HOST`・`VEIL_SNI`・`ADMIN_SECRET`・`METRICS_PATH` だけ。`h3spec_run.sh:18`・`21` は
  同じファイルを空にしてから書く）。nightly の成果物の `h3spec_report.txt` の 1 行目は「host=veil-proxy … strict=0 required=0」で、
  2b（`required=1`）の結果は残らない。`SKIP_H3SPEC=1` のジョブ（chaos-extended・sanitizers）でも 4j で h3spec が走る。
- nightly の suite（`.github/workflows/container-security-nightly.yml:96-98`）は `H3SPEC_REQUIRED=1` だけで `H3SPEC_STRICT` を設定しない
  ので、h3spec の失敗はもともと WARN（`h3spec_run.sh:71-77`）。バイナリはハーネスのイメージ（`harness/Dockerfile:41-43`）が入れ、取れなければ
  イメージのビルドで `run.sh` が止まるので、標準のハーネスで「バイナリが無い」はほぼ起きない。見えていないのは、新しい失敗・打ち切り・
  件数の不足。
- `chaos/syscall_chaos.sh`（`syscall_chaos_report.txt`）と `chaos/e2e_sanitizer_chaos.sh`（`e2e_sanitizer_report.txt`）は既定では飛ばし
  （`run.sh:25-27`）、呼び出し（`run.sh:236-237`）は `|| log` で続ける。そのため nightly の `SYSCALL_CHAOS_BLOCKING=1`（yml:167）・
  `E2E_SANITIZER_BLOCKING=1`（yml:221）は `run.sh` の終了コードに効いていない。有効にしたのに走れない経路（`syscall_chaos.sh:71`・`84`、
  `e2e_sanitizer_chaos.sh:105`・`111`・`132`・`168`）は「スキップ」と書いて 0 で終わる。

## 確かめたこと（2026-11-29）

- 直近の nightly（run 46268480621、11312fca、`run_extended=true`）の 3 つのフェーズに、隠れた失敗は無い。
  - h3spec は 4 ジョブとも 49 件中 11 件の失敗で、[B-100](B-100-http3-malformed-request-accepted.md) が「quiche の設計。対応しない」とした
    11 件と同じ集合（TRANSPORT_PARAMETER_ERROR が 8 件・CRYPTO in 0-RTT・QPACK_ENCODER/DECODER_STREAM_ERROR）。
  - syscall_chaos は findings=0（4 つの注入とも runtime=ok recovered=yes）。
  - e2e_sanitizer は address・thread ともエラー無しで exit_code=0。
- 判定はそのまま `phases` に 3 行だけ足した写しで、同じ成果物を集計した（本物の `report.sh` での再集計は 4 ジョブとも CI の
  `suite_summary.json` と一致）。
  - suite（glibc・musl）は緑のまま（h3spec は 4j の上書きの後のファイルで passed、ほかの 2 つは skipped）。
  - chaos-extended は syscall_chaos、sanitizers は e2e_sanitizer が failed になり、`run.sh` が 1 で終わる。検出は 0 なのに、成功の行
    （`syscall_chaos.sh:198` の「syscall_chaos: done (findings=0; …)」、`e2e_sanitizer_chaos.sh:269`・`272`）が集計の ok の形（`: ok`）で
    ないため。
- 集計の判定（`report.sh:59-77`）は、明示の失敗の印（`^FAIL`・`: FAILURES`・`: FAIL`・`: fail`。直後が空白か行末）→ どこかの行の
  「: ok」等 → 大文字小文字を問わない部分一致の `skip` → それ以外は failed、の順。レポートが無ければ missing で、skipped に数える。
  このため次の取りこぼしが起きる（本物の `aggregate_reports` を source して、作った例で確かめた）。
  - syscall_chaos の検出（runtime≠ok）は `syscall_chaos.sh:110`・`126`・`131`・`171-172` で必ず `recovered=skip` を書き、FAIL の印も無いので、
    足しても skipped になる。
  - 今 `phases` にある gitleaks・trivy でも、検出の本文に `skip` の語があると skipped になり、`run.sh` が 0 で終わる。e2e_sanitizer の
    ASAN の報告に `skip_close_notify`（`src/ktls_rustls.rs:100`）のような関数名が出ても同じ。
  - kernel は `lib/capabilities.sh:36` の `skip_reason=` の行のせいで、全ジョブで毎回 skipped。
  - 小文字の「<名前>: failed」（e2e_sanitizer・h2spec のゲート・toxiproxy・circuit_breaker・slowloris）は明示の失敗の印に当たらず、else に
    頼る。h2spec のゲートの失敗は、同じレポートの「h2c_preface: ok」の行で passed になる（今は `run.sh:198` の `set -e` で止まるので表に出ない）。
  - 「findings detected」は印に無い。足すと、Trivy の凡例の「Clean (no security findings detected)」で trivy が常に failed になる。
- JUnit（`report.sh:86-106`）は失敗の印を見ず、「: ok」→ skip → failure の順で判定し、見出しの failures には JSON の数を使う。FAIL の行が
  あっても、別の行に「: ok」があれば JUnit は pass（full_features_security・metrics_probe のほか、http3 の「udp_reachability: ok」
  「http3_client: ok」や websocket の「post_probe_health: ok」が残る失敗）、「: ok」が無く skip の語（http3 の `SKIP` の行、websocket の
  `WARN … skip` の行）があれば skipped（http3 で UDP の到達と GET がともに失敗したとき等）になる。どちらも JSON の failed と食い違い、
  見出しの failures と `<failure>` の数が合わない。JSON だけに失敗の印を足した 6f5db9b1（[B-159](B-159-metrics-label-cardinality.md)。
  見つけたのは B-158 の確かめ）からのずれで、`suite_summary_junit.xml` を読む CI は無い。
  [B-509](B-509-resource-exhaustion-floor-runner-speed.md) の resource_exhaustion も、`resource_exhaustion_chaos.sh:379` が写す veil の
  ログの行に `skip` の語が入ると、JUnit だけ skipped になり得る。
- `h3spec_run.sh` は `STRICT=0` だとタイムアウトでも「h3spec: ok」を書き、実行した件数も確かめない（`:64-77`・`83-85`）。`STRICT=1` は
  B-100 の既知の 11 件で毎回失敗するので、そのままでは nightly に入れられない。
- いつから: syscall_chaos・e2e_sanitizer は導入（9080f39d・4af313f2、2026-07-06、[F-86](../features/F-86-syscall-fault-injection-chaos.md)・
  [F-85](../features/F-85-e2e-chaos-sanitizers.md)）から、h3spec の段階と 4j の再実行は導入（779cec12、2026-07-10、
  [F-94](../features/F-94-http3-grpc-report-items-1-11.md)）から、一度も `phases` に入っていない。ほかの段階と違って終了コードに効かなく
  なったのは、集計で failed なら 1 で終わるようにした b68ab924（2026-10-27、[B-217](B-217-container-security-false-ok.md)）から。
  nightly の `H3SPEC_REQUIRED=1`・`*_BLOCKING=1` は、足した 40440bd2（2026-10-05）から効いていない。
- 見つからなかった理由: `lib/report.sh` を試す試験が無い（CI が回す container_security の試験は `test_vendored_ghsa_audit.py` だけ）。
  nightly の Job Summary（yml:122-128）は `h3spec_report.txt` の末尾 20 行だけを出すので、上書きの後の「h3spec: ok」しか見えない。
- 確かめていないこと: 確かめたのは run 46268480621 の 1 回だけで、それより前の nightly で 3 つのフェーズに失敗が隠れていなかったかは
  見ていない（成果物は suite が 14 日〈yml:110〉、chaos-extended・sanitizers が 30 日〈yml:178・242〉で消える。ジョブのログは残る）。
  下の改修案の効き目は、手元の写しでの試算だけ。
- 確かめの全文・集計の写し・作った例は `docs/artifacts/v0120-docs/verify-tickets/`（`b506.txt`・`B-506/exp/`）。

## 改修案

集計・台本・h3spec を同じ変更で直す。`phases` に足すだけだと、上記のとおり受け入れ条件を満たさず、週次の 2 ジョブが偽の赤になる
（syscall_chaos の検出も skipped に化ける）。手間は 0.5〜1 日と、手動の nightly 1 回の見込み。

- `lib/report.sh`:
  - `phases` に `h3spec:h3spec_report.txt`（h2spec の次）、`syscall_chaos:syscall_chaos_report.txt`・`e2e_sanitizer:e2e_sanitizer_report.txt`
    （resource_exhaustion の次）を足す。e2e_sanitizer は合本だけにする（サニタイザごとのレポートは、手元に古いものが残るので入れない）。
  - JSON の判定を配列に残し、JUnit も同じ判定で出す（見出しの数も合わせる）。
  - skipped は行頭の判定の行（`^SKIP␠` か `^<名前>: skipped`）だけで数える。
  - 明示の失敗の印に `^<名前>: failed`（直後が空白か行末）を足す。
  - kernel は `lib/capabilities.sh` で「kernel: ok (…)」を書く（または `phases` から外す）。今は `skip_reason=` の偶然で skipped なので、
    忘れると全ジョブが赤になる。
- `syscall_chaos.sh`: 最後の行を「syscall_chaos: ok (findings=0)」/「syscall_chaos: FAIL (findings=N)」にし（B-509 の resource_exhaustion
  と同じ形）、`:110`・`126`・`131`・`172` の `recovered=skip` を `n/a` にする。有効なのに走れない `:71`・`84` は FAIL にする。
- `e2e_sanitizer_chaos.sh`: `:256-272` を「e2e_sanitizer: ok (<san>: no errors)」/「e2e_sanitizer: FAIL (…)」にし、`:105`・`111`・`132`・
  `168` の「スキップ」と `:53` のレポートの欠けは FAIL にする。
- h3spec:
  - `http3_probe.sh:118-132` での再実行をやめる（h3spec は 2b の段階だけで回す）。`run.sh:206-207` で「h3spec: skipped (SKIP_H3SPEC=1)」を
    上書きで書く（`run.sh:187` の libfuzzer と同じ）。
  - `h3spec_run.sh` に、失敗したケースを既知の一覧（B-100 の 11 件）と照らすことと、件数（49）の確かめを入れ、新しい失敗・件数の不足・
    タイムアウトを FAIL にする。それから nightly に `H3SPEC_STRICT=1` を入れる。quiche を上げたら一覧を見直す。
- 文書: `tools/container_security/README.md:126`・`227` の「集計に入らない」の注記を消す。`:220-221`（`*_BLOCKING` が効くのは台本の終了
  コードだけで、`run.sh` の終了コードには集計だけが効く）・`:71`（「h3spec（必須）」）と、nightly の yml:96 のコメント（「バイナリ未導入なら
  失敗」）を実態に合わせる。
- 試験:
  - `lib/report.sh` の自己試験（docker 不要）を足し、`ci.yml` の messages ジョブ（`test_vendored_ghsa_audit.py` と同じ並び）で回す。
    フィクスチャは run 46268480621 の実物（chaos-extended の `syscall_chaos_report.txt`、sanitizers の `e2e_sanitizer_report.txt`、glibc の
    `h3spec_report.txt`・`kernel_capabilities.txt`・`full_features_security_report.txt`）と、作った例（FAIL と skip、ok と別の行の FAIL、FAIL
    だけ、missing、`skip` の語を含む gitleaks・trivy の検出、syscall の `runtime=panic recovered=skip`、`skip_close_notify` を含む ASAN の
    報告、h2spec のゲートの小文字の failed と「h2c_preface: ok」、toxiproxy の failed）。各ケースで JSON の status・JUnit の testcase・
    `run.sh:309` と同じ抽出の終了コードを照らし、全フェーズで JSON と JUnit が一致すること、見出しの failures が `<failure>` の数と一致する
    ことも見る。
  - `h3spec_run.sh` の照合の自己試験: 実物の出力 → ok、一覧から 1 件消す → FAIL、「2 examples」に切り詰める → FAIL、タイムアウト → FAIL。
  - 直した後に `run_extended=true` の手動の nightly（約 35 分）で、suite の `h3spec_report.txt` の 1 行目が 2b（`required=1`）であることと、
    4 ジョブが緑で 3 つのフェーズが passed（SKIP を指定したジョブでは skipped）になることを確かめる。負の確かめとして、syscall_chaos を
    検出ありにする（veil を落とす注入。例: `io_uring_enter:signal=SIGKILL`。注入は応答の後に attach するので、起動の失敗は注入では
    作れない。効くかは直すときに確かめる）と chaos-extended 相当の `run.sh` が 1 で終わること、h3spec を消したハーネスで `REQUIRED=1` が
    failed になることも見る。
- 全フェーズに判定の行の決まりを入れること（判定の行を結果によらず ok で書く台本・missing を失敗に数えない扱い・古いレポート・残らない証拠）は
  [B-515](B-515-container-security-phase-verdict-lines.md) で扱う。

## 受け入れ条件

- h3spec の新しい失敗（既知の 11 件の外）・件数の不足・タイムアウト（`H3SPEC_STRICT=1`）と、バイナリが無いこと（`H3SPEC_REQUIRED=1`）で、
  `suite_summary.json` が failed になり、`run.sh` が 1 で終わる。
- フェーズ 4j が `h3spec_report.txt` を上書きしない（nightly の 1 行目が 2b の `required=1`）。`SKIP_H3SPEC=1` で h3spec が走らず skipped になる。
- 検出 0 で走った syscall_chaos・e2e_sanitizer が passed になり、検出がある（`runtime=panic`、`ERROR: AddressSanitizer`）と failed になる。
  有効にしたのに走れないと failed になる。
- 既定（飛ばす）の実行で、足したフェーズが failed にならない。
- 検出の本文に `skip` の語があっても skipped にならない。
- `suite_summary.json` と `suite_summary_junit.xml` の判定が全フェーズで一致し、見出しの failures が `<failure>` の数と一致する。

## 対応（2026-11-30）

- `lib/report.sh`: フェーズの一覧に h3spec・syscall_chaos・e2e_sanitizer を足した（39 個）。判定はフェーズごとに 1 回だけ決め
  （`phase_status`）、JSON と JUnit を同じ配列から書く。飛ばした印は行頭の判定の行（`SKIP <項目>`・`<判定の名前>: skipped`）だけ。
  失敗の印に小文字の `<判定の名前>: failed` を足した。判定の名前がフェーズの名前と違う台本（toxiproxy・circuit_breaker・slowloris・
  security）は一覧に書く（改修案の「`^<名前>: failed`」は、任意の名前だと道具の出力の `error: failed to …` で誤って失敗になり、
  フェーズの名前だけだと `toxiproxy_chaos: failed` に当たらないので、判定の名前の欄にした）。`run.sh` の failed の取り出しは
  `report_failed_phases` にした。レポートが無い（missing）を skipped に数える扱いと、本文の `: ok` の印は [B-515](B-515-container-security-phase-verdict-lines.md) で直す。
- `lib/capabilities.sh`: 判定の行「kernel: ok (…)」を書く。
- `syscall_chaos.sh`・`e2e_sanitizer_chaos.sh`: 判定の行を `ok (…)` / `FAIL (…)` にし、有効なのに走れないときは
  `FAIL (cannot run: …)`（`*_BLOCKING=1` なら 1 で終わる）。`recovered=skip` は `recovered=n/a`。findings は検出のあった注入の数。
- h3spec: `http3_probe.sh` の再実行（S-H3-09）を外した。`run.sh` は `SKIP_H3SPEC=1` で「h3spec: skipped」を上書きで書く。
  `h3spec_run.sh` は、失敗したケースと件数を `h3spec_known_failures.txt`（件数 49 と 11 件）と照らす（`h3spec_verdict.sh`）。一覧の外の
  失敗・件数の不足・要約の行が無いこと・一覧と要約の食い違い・タイムアウトを `H3SPEC_STRICT=1` で FAIL にする。一覧のケースが通るように
  なったら WARN。nightly の suite に `H3SPEC_STRICT=1` を入れた。
- 自己試験（docker 不要。ci.yml の messages ジョブ）: `lib/test_report.py`（13 本）、`lib/test_h3spec_verdict.py`（8 本。偽の h3spec と
  偽の curl で本物の `h3spec_run.sh` を回す。フィクスチャは run 46268480621 の glibc の h3spec の出力）。
- 実物の成果物（run 46268480621 の 4 ジョブ）を新しい集計で集計し直すと、変わるのは h3spec・syscall_chaos・e2e_sanitizer が入ることと
  kernel が skipped → passed になることだけ（新しい台本が書く判定の行を足した場合）。
- 手動の nightly（run 46481584826、`run_extended=true`、2026-11-30）:
  - suite（glibc）: 39 フェーズ、passed 30・skipped 9・failed 0。h3spec は passed で、`h3spec_report.txt` の 1 行目は
    `strict=1 required=1`（2b のもの。上書きされていない）、「PASS h3spec: every failure is a known one and all examples ran」。kernel は passed。
    JUnit は tests=39・failures=0・skipped=9 で JSON と一致。
  - chaos-extended: syscall_chaos は passed（「syscall_chaos: ok (findings=0)」）、h3spec は skipped（「h3spec: skipped (SKIP_H3SPEC=1)」）。
    missing は 7 つ（h2spec・toxiproxy・circuit_breaker・slowloris・cargo_audit・cargo_deny・trivy。B-515 で直す）。
  - sanitizers: e2e_sanitizer は passed（address・thread の両方の「e2e_sanitizer: ok (…)」）。
  - e2e の 4 つと sbom も成功。

残り（確かめ）:

- [x] suite（musl）の結果（run 46481584826。成功）
- [x] 負の確かめ（aofish の Docker、2026-11-30、8f25ec11 と veil a4cef160 の `full` のイメージ）:
  - 対照（syscall_chaos の既定の注入だけを有効にした `run.sh`）: 終了コード 0、syscall_chaos は passed
    （`injected=114`・`118`・`122`、`syscall_chaos: ok (findings=0)`）。
  - veil を落とす注入（`SC_INJECTIONS='io_uring_enter:signal=SIGKILL'`）: レポートは
    `runtime=exited(137) recovered=n/a injected=?`・`syscall_chaos: FAIL (findings=1)`、集計は failed（`phase failed`）、
    `run.sh` は終了コード 1。
  - h3spec のバイナリを消したハーネスで `H3SPEC_REQUIRED=1`: `FAIL h3spec: binary not installed (H3SPEC_REQUIRED=1)`、終了コード 1。
  - サニタイザのビルドができない（存在しないイメージを指定）で `E2E_SANITIZER_BLOCKING=1`:
    `e2e_sanitizer: FAIL (cannot run: the address sanitizer build failed (see the log above))`、終了コード 1。

## 関連

- [B-100](B-100-http3-malformed-request-accepted.md)（h3spec の既知の 11 件）
- [B-217](B-217-container-security-false-ok.md)（集計で failed なら `run.sh` が 1 で終わる）
- [B-509](B-509-resource-exhaustion-floor-runner-speed.md)（判定の行の形の手本）
- [B-515](B-515-container-security-phase-verdict-lines.md)（全フェーズの判定の行）

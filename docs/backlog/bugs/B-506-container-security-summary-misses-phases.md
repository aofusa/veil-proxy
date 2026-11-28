# B-506: container_security の集計（`lib/report.sh`）に h3spec・syscall カオス・E2E サニタイザのレポートが入っておらず、失敗しても `run.sh` が成功で終わる

**状態: 未着手（2026-11-28 起票、feat/v0120-docs-cleanup。[F-341](../features/F-341-user-docs-structure.md) で `SECURITY.md` の手順を
`tools/container_security/README.md` へ移したときに見つけ、Gemini のレビュー〈`docs/artifacts/v0120-docs/gemini/ans-04-review-b505-security.md` の指摘 3〉
で確かめた。直すのは v0.12.0 の前のセキュリティスキャンのとき）**

## 事象

- `tools/container_security/run.sh:205` は `run_harness h3spec h3spec || log …` で h3spec の失敗を警告にして続け、最後の成否は
  `lib/report.sh` の `aggregate_reports` が作る `suite_summary.json` の `status: "failed"` だけで決まる（`run.sh` の終わり）。
- ところが `lib/report.sh:11-48` の `phases` に `h3spec:h3spec_report.txt` が無い。`harness/scripts/h3spec_run.sh` は `H3SPEC_STRICT=1`・
  `H3SPEC_REQUIRED=1` で `h3spec_report.txt` に FAIL を書いて 1 で終わるが、集計に入らないので `run.sh` の終了コードは 0 のまま。
  nightly の `suite`（`.github/workflows/container-security-nightly.yml` の `H3SPEC_REQUIRED: "1"`）も、h3spec のバイナリが無い・失敗が
  あっても成功に見える（AGENTS.md の「container_security の判定は本当に走ったかを見る」に反する）。
- 同じく `chaos/syscall_chaos.sh`（`syscall_chaos_report.txt`）と `chaos/e2e_sanitizer_chaos.sh`（`e2e_sanitizer_report.txt`・
  `e2e_sanitizer_<san>_report.txt`）のレポートも `phases` に無い（どちらも既定では飛ばす。`run.sh:236-237`）。

## 改修案

- `phases` に `h3spec:h3spec_report.txt`・`syscall_chaos:syscall_chaos_report.txt`・`e2e_sanitizer:e2e_sanitizer_report.txt` を足す。
  飛ばしたときに各台本が「skipped」を書くか（書かないと missing になる）を確かめ、`missing` を失敗に数えない今の扱いと合わせる。
- 確かめること（未確認の懸念）: 集計はレポートに `skipped|skip` を含むと skipped に数える。Trivy 等の出力の本文にその語が
  入ると、検出があっても failed にならないことがないか。明示の失敗の印（`FAIL`・`findings detected`）を先に見る今の順で足りるかを
  台本ごとに確かめる。
- 足した後に nightly が赤くなるなら、それは今まで見えていなかった失敗なので、h3spec の結果を先に確かめてから入れる。
- `tools/container_security/README.md` の h3spec の行と `H3SPEC_STRICT`・`H3SPEC_REQUIRED` の行の「集計に入らない」の注記を消す。

## 受け入れ条件

- h3spec の失敗（`H3SPEC_STRICT=1`）・バイナリが無いこと（`H3SPEC_REQUIRED=1`）で `suite_summary.json` が failed になり、`run.sh` が 1 で終わる。
- 既定（飛ばす）の実行で、足したフェーズが failed にならない。

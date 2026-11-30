#!/usr/bin/env python3
"""Tests for the verdict lines of the tool phases (semgrep・sbom・zap・gitleaks・pumba。docker は要らない)。

偽の docker（道具の出力ファイルと終了コードだけを真似る）を PATH の先頭に置いて、本物の台本を回す。台本が
結果どおりの判定の行を書くこと（結果によらず ok を書かない・途中で止まって判定の行を書きそびれない）と、
その行を lib/report.sh の集計が意図どおりに読むことを確かめる。

使い方: python3 tools/container_security/lib/test_phase_verdicts.py
"""

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
REPORT_SH = HERE / "report.sh"

# 偽の docker: `-v <dir>:/results…`・`-v <dir>:/zap/wrk…` の <dir> を探し、FAKE_WRITE の「名前=中身のファイル」を
# そこへ写して、FAKE_STDOUT を印字し、FAKE_RC で終わる。inspect は FAKE_INSPECT を印字する。
# 引数で見分けられる呼び出し（pumba の台本の 4 種類）は、FAKE_<役> の「終了コード[:印字]」で振る舞いを決める:
# TC（`qdisc …`）・PROBE（`--entrypoint bash …`）・HEALTH（ハーネスの `health`）・PUMBA（`netem …`）
FAKE_DOCKER = r'''#!/usr/bin/env bash
case "$1" in
    inspect) [ -n "${FAKE_INSPECT:-}" ] && { echo "${FAKE_INSPECT}"; exit 0; }; exit 1 ;;
    run) ;;
    *) exit 0 ;;
esac
role=""
for a in "$@"; do [ "$a" = "netem" ] && role=PUMBA; done
for a in "$@"; do [ "$a" = "health" ] && role=HEALTH; done
for a in "$@"; do [ "$a" = "--entrypoint" ] && role=PROBE; done
for a in "$@"; do [ "$a" = "qdisc" ] && role=TC; done
if [ -n "$role" ]; then
    var="FAKE_${role}"
    spec="${!var:-}"
    if [ -n "$spec" ]; then
        case "$spec" in *:*) printf '%s\n' "${spec#*:}" ;; esac
        exit "${spec%%:*}"
    fi
fi
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-v" ]; then
        case "$a" in
            *:/results:*|*:/results) out="${a%%:*}" ;;
            *:/zap/wrk:*) out="${a%%:*}" ;;
        esac
    fi
    prev="$a"
done
# 呼び出しごとに違う出力（sbom は 2 回呼ぶ）: FAKE_WRITE_<n> があれば n 回目に使う
count_file="${FAKE_STATE}/count"
n=$(( $(cat "$count_file" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$count_file"
var="FAKE_WRITE_${n}"
spec="${!var:-${FAKE_WRITE:-}}"
if [ -n "$out" ] && [ -n "$spec" ]; then
    for pair in $spec; do
        cp "${pair#*=}" "$out/${pair%%=*}"
    done
fi
[ -n "${FAKE_STDOUT:-}" ] && printf '%s\n' "${FAKE_STDOUT}"
exit "${FAKE_RC:-0}"
'''


def run_script(script, env_extra, files=None):
    """`script` を偽の docker で回して (レポートの最後の行, 集計の status, レポートの全文, 結果のディレクトリの中身) を返す。"""
    phase = env_extra.pop("_phase")
    report_name = env_extra.pop("_report")
    with tempfile.TemporaryDirectory() as d:
        d = Path(d)
        bindir = d / "bin"
        bindir.mkdir()
        docker = bindir / "docker"
        docker.write_text(FAKE_DOCKER, encoding="utf-8")
        docker.chmod(docker.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        if env_extra.pop("_no_sleep", None):
            # 台本の待ち（netem の適用の間・回復の確かめの間隔）を飛ばす
            nosleep = bindir / "sleep"
            nosleep.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            nosleep.chmod(nosleep.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        (d / "state").mkdir()
        results = d / "results"
        results.mkdir()
        fixtures = d / "fx"
        fixtures.mkdir()
        env = dict(os.environ)
        env.update(PATH=f"{bindir}:{env['PATH']}", RESULTS_DIR=str(results), FAKE_STATE=str(d / "state"))
        for key, value in env_extra.items():
            env[key] = value
        # FAKE_WRITE の「名前=@内容」を、内容を書いたフィクスチャのファイルへ置き換える
        for key in [k for k in env if k.startswith("FAKE_WRITE")]:
            pairs = []
            for i, pair in enumerate(env[key].split("||")):
                name, body = pair.split("=", 1)
                fx = fixtures / f"{key}_{i}"
                fx.write_text(body, encoding="utf-8")
                pairs.append(f"{name}={fx}")
            env[key] = " ".join(pairs)
        proc = subprocess.run(["bash", str(ROOT / script)], env=env, capture_output=True, text=True)
        report = (results / report_name).read_text(encoding="utf-8")
        status = subprocess.run(
            ["bash", "-c", 'set -euo pipefail; log() { :; }; source "$1"; phase_status "$2" "$3"',
             "bash", str(REPORT_SH), phase, str(results / report_name)],
            check=True, capture_output=True, text=True,
        ).stdout.strip()
        listing = sorted(p.name for p in results.iterdir())
        return report.strip().splitlines()[-1], status, report, listing, proc.returncode


SARIF_NONE = '{"runs": [{"results": []}]}'
SARIF_REGISTRY = '{"runs": [{"results": [{"ruleId": "rust.lang.security.unsafe-usage"}, {"ruleId": "rust.lang.security.temp-dir"}]}]}'
SARIF_CUSTOM = '{"runs": [{"results": [{"ruleId": "rust.lang.security.unsafe-usage"}, {"ruleId": "repo..semgrep.veil-no-bare-allow-dead-code"}]}]}'


class SemgrepTests(unittest.TestCase):
    def run_semgrep(self, **env):
        env.update(_phase="semgrep", _report="semgrep_report.txt")
        return run_script("security/run_semgrep.sh", env)

    def test_no_findings(self):
        last, status, report, _, rc = self.run_semgrep(FAKE_WRITE=f"semgrep.sarif={SARIF_NONE}")
        self.assertEqual((last, status, rc), ("semgrep: ok", "passed", 0), report)

    def test_registry_findings_are_a_warning(self):
        # 独自の規則の検出が 0 件でも、判定の行まで書く（grep が 1 で終わって台本が止まっていた）
        last, status, report, _, rc = self.run_semgrep(FAKE_WRITE=f"semgrep.sarif={SARIF_REGISTRY}", FAKE_RC="1")
        self.assertEqual(last, "semgrep: ok (WARN: 2 findings of registry rules, see semgrep.sarif)", report)
        self.assertEqual((status, rc), ("passed", 0))
        self.assertIn("semgrep findings=2 custom_rule_findings=0", report)

    def test_custom_rule_findings_fail(self):
        last, status, report, _, _ = self.run_semgrep(FAKE_WRITE=f"semgrep.sarif={SARIF_CUSTOM}")
        self.assertEqual(last, "semgrep: FAIL (1 findings of the veil rules in .semgrep/)", report)
        self.assertEqual(status, "failed")

    def test_no_sarif_fails(self):
        last, status, report, _, _ = self.run_semgrep(FAKE_RC="2")
        self.assertEqual(last, "semgrep: FAIL (no SARIF output: semgrep did not run to the end)", report)
        self.assertEqual(status, "failed")
        last, status, _, _, _ = self.run_semgrep(FAKE_WRITE="semgrep.sarif=not json")
        self.assertEqual(status, "failed")

    def test_skipped(self):
        last, status, _, _, _ = self.run_semgrep(SKIP_SEMGREP="1")
        self.assertEqual((last, status), ("semgrep: skipped (SKIP_SEMGREP=1)", "skipped"))


class SbomTests(unittest.TestCase):
    def run_sbom(self, **env):
        env.update(_phase="sbom", _report="sbom_report.txt")
        return run_script("security/run_sbom.sh", env)

    def test_both_generated(self):
        last, status, report, listing, _ = self.run_sbom(
            FAKE_WRITE_1="sbom_source.cdx.json={}", FAKE_WRITE_2="sbom_image.spdx.json={}"
        )
        self.assertEqual((last, status), ("sbom: ok", "passed"), report)
        self.assertIn("sbom_image.spdx.json", listing)

    def test_one_missing_fails(self):
        last, status, report, _, _ = self.run_sbom(FAKE_WRITE_1="sbom_source.cdx.json={}", FAKE_RC="1")
        self.assertEqual(last, "sbom: FAIL (not generated: sbom_image.spdx.json)", report)
        self.assertEqual(status, "failed")
        last, status, report, _, _ = self.run_sbom(FAKE_RC="1")
        self.assertEqual(last, "sbom: FAIL (not generated: sbom_source.cdx.json sbom_image.spdx.json)", report)
        self.assertEqual(status, "failed")


ZAP_SUMMARY = "WARN-NEW: Modern Web Application [10109] x 1 \nFAIL-NEW: {f}\tFAIL-INPROG: 0\tWARN-NEW: {w}\tWARN-INPROG: 0\tINFO: 0\tIGNORE: 0\tPASS: 59"
ZAP_FILES = "zap_baseline_report.xml=<OWASPZAPReport/>||zap_baseline_report.html=<html/>"


class ZapTests(unittest.TestCase):
    def run_zap(self, **env):
        env.update(_phase="zap", _report="zap_report.txt", VEIL_TARGET_URL="https://127.0.0.1:443/")
        return run_script("security/run_zap.sh", env)

    def test_clean(self):
        last, status, report, listing, _ = self.run_zap(
            FAKE_WRITE=ZAP_FILES, FAKE_STDOUT=ZAP_SUMMARY.format(f=0, w=0), FAKE_RC="0"
        )
        self.assertEqual((last, status), ("zap: ok", "passed"), report)
        # レポートは results/ に残り、作業ディレクトリは残らない
        self.assertIn("zap_baseline_report.html", listing)
        self.assertIn("zap_baseline_report.xml", listing)
        self.assertNotIn("zap-wrk", listing)

    def test_warnings_only(self):
        last, status, report, _, _ = self.run_zap(
            FAKE_WRITE=ZAP_FILES, FAKE_STDOUT=ZAP_SUMMARY.format(f=0, w=9), FAKE_RC="2"
        )
        self.assertEqual(last, "zap: ok (WARN: 9 WARN-NEW alerts, see zap_baseline_report.html)", report)
        self.assertEqual(status, "passed")

    def test_failures(self):
        last, status, report, _, _ = self.run_zap(
            FAKE_WRITE=ZAP_FILES, FAKE_STDOUT=ZAP_SUMMARY.format(f=2, w=9), FAKE_RC="1"
        )
        self.assertEqual(last, "zap: FAIL (2 FAIL-NEW alerts, see zap_baseline_report.html)", report)
        self.assertEqual(status, "failed")

    def test_tool_failure_and_missing_report(self):
        last, status, report, _, _ = self.run_zap(FAKE_WRITE=ZAP_FILES, FAKE_RC="3")
        self.assertEqual(last, "zap: FAIL (zap-baseline.py failed; rc=3)", report)
        self.assertEqual(status, "failed")
        # 終了コードが 0 でも、レポートが作られていなければ失敗
        last, status, report, _, _ = self.run_zap(FAKE_STDOUT=ZAP_SUMMARY.format(f=0, w=0), FAKE_RC="0")
        self.assertEqual(last, "zap: FAIL (the report was not generated; rc=0)", report)
        self.assertEqual(status, "failed")

    def test_cannot_run_without_a_target(self):
        env = dict(_phase="zap", _report="zap_report.txt")
        last, status, _, _, _ = run_script("security/run_zap.sh", env)
        self.assertTrue(last.startswith("zap: FAIL (cannot run:"), last)
        self.assertEqual(status, "failed")


class GitleaksTests(unittest.TestCase):
    def run_gitleaks(self, **env):
        env.update(_phase="gitleaks", _report="gitleaks_report.txt")
        return run_script("security/run_gitleaks.sh", env)

    def test_verdicts(self):
        last, status, report, _, rc = self.run_gitleaks(FAKE_RC="0")
        self.assertEqual((last, status, rc), ("gitleaks: ok (no leaks)", "passed", 0), report)
        sarif = '{"runs": [{"results": [{"ruleId": "generic-api-key"}]}]}'
        last, status, report, _, rc = self.run_gitleaks(FAKE_RC="1", FAKE_WRITE=f"gitleaks_report.sarif={sarif}")
        self.assertEqual((last, status, rc), ("gitleaks: FAIL (findings=1)", "failed", 0), report)
        last, status, report, _, rc = self.run_gitleaks(FAKE_RC="2")
        self.assertEqual((last, status), ("gitleaks: FAIL (gitleaks did not run to the end; rc=2)", "failed"), report)
        # GITLEAKS_BLOCKING=1 は台本の終了コードも 1 にする
        *_, rc = self.run_gitleaks(FAKE_RC="1", GITLEAKS_BLOCKING="1")
        self.assertEqual(rc, 1)


class PumbaTests(unittest.TestCase):
    """pumba の台本: ヘルスが戻らない・複合の段を適用できないときは FAIL、HTTP/3 が戻らないだけなら件数を添えた ok。"""

    def run_pumba(self, **env):
        env.setdefault("SKIP_PUMBA", "0")
        env.setdefault("FAKE_INSPECT", "172.18.0.2")
        env.update(_phase="pumba", _report="pumba_chaos_report.txt", _no_sleep="1")
        return run_script("chaos/pumba_chaos.sh", env)

    def test_healthy_run_applies_the_compound_stage(self):
        last, status, report, _, rc = self.run_pumba(FAKE_HEALTH="0", FAKE_PROBE="0:ok", FAKE_PUMBA="0", FAKE_TC="0")
        self.assertEqual((last, status, rc), ("pumba: ok (compound=applied)", "passed", 0), report)
        self.assertIn("compound: applied (delay 80ms loss 8% on eth0)", report)
        self.assertEqual(report.count("health after recovery: up"), 6, report)

    def test_veil_down_fails(self):
        # veil が止まってヘルスが戻らない（以前は結果によらず「pumba: ok」を書いていた）
        last, status, report, _, rc = self.run_pumba(FAKE_HEALTH="1", FAKE_PROBE="0:fail", FAKE_PUMBA="0", FAKE_TC="0")
        self.assertEqual(last, "pumba: FAIL (unhealthy_after_recovery=6 compound=applied)", report)
        self.assertEqual((status, rc), ("failed", 0))
        self.assertIn("health during chaos: down", report)

    def test_compound_stage_that_cannot_be_applied_fails(self):
        last, status, report, _, _ = self.run_pumba(FAKE_HEALTH="0", FAKE_PROBE="0:ok", FAKE_PUMBA="0", FAKE_TC="1")
        self.assertEqual(last, "pumba: FAIL (unhealthy_after_recovery=0 compound=failed)", report)
        self.assertEqual(status, "failed")

    def test_http3_not_recovering_is_a_warning(self):
        last, status, report, _, _ = self.run_pumba(FAKE_HEALTH="0", FAKE_PROBE="0:fail", FAKE_PUMBA="0", FAKE_TC="0")
        self.assertEqual(
            last, "pumba: ok (WARN: http3 did not recover after 5 scenarios; compound=applied)", report)
        self.assertEqual(status, "passed")

    def test_cannot_run_and_skipped(self):
        last, status, _, _, _ = self.run_pumba(FAKE_INSPECT="")
        self.assertEqual(last, "pumba: FAIL (cannot run: the veil container is not running)")
        self.assertEqual(status, "failed")
        last, status, _, _, _ = self.run_pumba(SKIP_PUMBA="1")
        self.assertEqual((last, status), ("pumba: skipped (SKIP_PUMBA=1)", "skipped"))
        # 複合の段だけを飛ばす
        last, status, report, _, _ = self.run_pumba(
            FAKE_HEALTH="0", FAKE_PROBE="0:ok", FAKE_PUMBA="0", SKIP_PUMBA_COMPOUND="1")
        self.assertEqual((last, status), ("pumba: ok (compound=skipped)", "passed"), report)


if __name__ == "__main__":
    unittest.main()

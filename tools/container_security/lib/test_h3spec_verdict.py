#!/usr/bin/env python3
"""Tests for harness/scripts/h3spec_run.sh（h3spec の結果を既知の失敗の一覧と件数で判定することを確かめる。docker は要らない）。

偽の h3spec（保存した実物の出力を印字する）と偽の curl（事後のヘルスに 200 を返す）を PATH の先頭に置いて、
本物の h3spec_run.sh を回す。レポートは lib/report.sh の集計にも通す。

使い方: python3 tools/container_security/lib/test_h3spec_verdict.py
"""

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
RUN_SH = ROOT / "harness" / "scripts" / "h3spec_run.sh"
KNOWN = ROOT / "harness" / "scripts" / "h3spec_known_failures.txt"
REPORT_SH = HERE / "report.sh"
# container-security-nightly（run 46268480621、glibc）の h3spec の出力そのまま（49 examples, 11 failures）
REAL_OUTPUT = (HERE / "testdata" / "h3spec_output.txt").read_text(encoding="utf-8")


def write_exe(path, body):
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def run(output=REAL_OUTPUT, *, strict="1", required="1", rc=1, known=None, installed=True, sleep=0, timeout="30"):
    """h3spec_run.sh を回して (終了コード, レポート, 集計の status) を返す。"""
    with tempfile.TemporaryDirectory() as d:
        d = Path(d)
        bindir = d / "bin"
        bindir.mkdir()
        (d / "out.txt").write_text(output, encoding="utf-8")
        if installed:
            write_exe(bindir / "h3spec", f'#!/bin/sh\nsleep {sleep}\ncat "{d}/out.txt"\nexit {rc}\n')
        write_exe(bindir / "curl", "#!/bin/sh\nprintf 200\n")
        results = d / "results"
        results.mkdir()
        env = dict(os.environ)
        env.update(
            PATH=f"{bindir}:{env['PATH']}",
            H3SPEC_REPORT=str(results / "h3spec_report.txt"),
            H3SPEC_STRICT=strict,
            H3SPEC_REQUIRED=required,
            H3SPEC_TIMEOUT=timeout,
            H3SPEC_KNOWN_FAILURES=str(known or KNOWN),
        )
        proc = subprocess.run(["bash", str(RUN_SH)], env=env, capture_output=True, text=True)
        report = (results / "h3spec_report.txt").read_text(encoding="utf-8")
        script = 'set -euo pipefail; log() { :; }; source "$1"; phase_status h3spec "$2"'
        status = subprocess.run(
            ["bash", "-c", script, "bash", str(REPORT_SH), str(results / "h3spec_report.txt")],
            check=True, capture_output=True, text=True,
        ).stdout.strip()
        return proc.returncode, report, status


class H3specVerdictTests(unittest.TestCase):
    def test_known_failures_only_is_ok(self):
        rc, report, status = run()
        self.assertEqual(rc, 0, report)
        self.assertIn("strict=1 required=1", report.splitlines()[0])
        self.assertIn("PASS h3spec: every failure is a known one and all examples ran", report)
        self.assertEqual(report.splitlines()[-1], "h3spec: ok")
        self.assertEqual(status, "passed")

    def test_a_new_failure_fails_in_strict_mode(self):
        with tempfile.TemporaryDirectory() as d:
            lines = KNOWN.read_text(encoding="utf-8").splitlines()
            dropped = next(l for l in lines if "CRYPTO in 0-RTT" in l)
            known = Path(d) / "known.txt"
            known.write_text("\n".join(l for l in lines if l != dropped) + "\n", encoding="utf-8")
            rc, report, status = run(known=known)
            self.assertEqual(rc, 1, report)
            self.assertIn(f"FAIL h3spec: new failure: {dropped} (strict)", report)
            self.assertEqual(report.splitlines()[-1], "h3spec: FAILURES (fails=1)")
            self.assertEqual(status, "failed")
            # 観測のモード（strict=0）では警告だけ
            rc, report, status = run(known=known, strict="0")
            self.assertEqual(rc, 0, report)
            self.assertIn(f"WARN h3spec: new failure: {dropped}", report)
            self.assertEqual(status, "passed")

    def test_too_few_examples_fails(self):
        cut = "\nQUIC servers\n  MUST send FLOW_CONTROL_ERROR [v]\n  MUST send STREAM_LIMIT_ERROR [v]\n\nFinished in 0.5 seconds\n2 examples, 0 failures\n"
        rc, report, status = run(cut, rc=0)
        self.assertEqual(rc, 1, report)
        self.assertIn("FAIL h3spec: only 2 examples ran (expected 49) (strict)", report)
        self.assertEqual(status, "failed")

    def test_no_summary_line_fails(self):
        cut = REAL_OUTPUT.split("Failures:")[0]
        rc, report, status = run(cut)
        self.assertEqual(rc, 1, report)
        self.assertIn("FAIL h3spec: no summary line: h3spec did not run to the end (strict)", report)
        self.assertEqual(status, "failed")

    def test_failure_list_must_match_the_summary(self):
        # 失敗の一覧が途中で切れた出力（要約は 11 件と言うが、一覧には 10 件しか無い）
        lines = REAL_OUTPUT.splitlines()
        drop = next(i for i, l in enumerate(lines) if l.startswith("  11) "))
        rc, report, status = run("\n".join(lines[:drop] + lines[drop + 1:]) + "\n")
        self.assertEqual(rc, 1, report)
        self.assertIn("the summary reports 11 failures but 10 are listed", report)
        self.assertEqual(status, "failed")

    def test_timeout(self):
        rc, report, status = run(sleep=5, timeout="1")
        self.assertEqual(rc, 1, report)
        self.assertIn("FAIL h3spec: timed out before the last example (strict)", report)
        self.assertEqual(status, "failed")
        rc, report, status = run(sleep=5, timeout="1", strict="0")
        self.assertEqual(rc, 0, report)
        self.assertIn("WARN h3spec: timeout after 1s", report)
        self.assertEqual(status, "passed")

    def test_missing_binary(self):
        rc, report, status = run(installed=False, required="1")
        self.assertEqual(rc, 1, report)
        self.assertIn("FAIL h3spec: binary not installed (H3SPEC_REQUIRED=1)", report)
        self.assertEqual(status, "failed")
        rc, report, status = run(installed=False, required="0")
        self.assertEqual(rc, 0, report)
        self.assertIn("SKIP h3spec: binary not installed", report)
        self.assertEqual(status, "skipped")

    def test_a_fixed_known_failure_is_only_a_note(self):
        # 既知の 11 件のうち 1 件が通るようになった出力（一覧の見直しを促すだけで、失敗にしない）
        lines = REAL_OUTPUT.splitlines()
        start = next(i for i, l in enumerate(lines) if l.startswith("  11) "))
        fixed = lines[start][len("  11) "):]
        end = next(i for i in range(start + 1, len(lines)) if lines[i].startswith("Randomized"))
        out = "\n".join(lines[:start] + lines[end:]).replace("49 examples, 11 failures", "49 examples, 10 failures") + "\n"
        rc, report, status = run(out)
        self.assertEqual(rc, 0, report)
        self.assertIn(f"WARN h3spec: known failure now passes: {fixed}; update the list", report)
        self.assertEqual(status, "passed")


if __name__ == "__main__":
    unittest.main()

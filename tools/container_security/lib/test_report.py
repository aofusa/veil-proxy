#!/usr/bin/env python3
"""Tests for lib/report.sh（集計が失敗を見逃さず、JSON と JUnit が同じ判定になることを確かめる。docker は要らない）。

使い方: python3 tools/container_security/lib/test_report.py
"""

import json
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPORT_SH = HERE / "report.sh"


def aggregate(reports):
    """`reports`（レポートのファイル名 → 中身）を置いた結果のディレクトリを集計する。

    返すのは (フェーズ名 → JSON の status, フェーズ名 → JUnit の分類, JUnit の見出し, JSON の summary,
    run.sh が終了コードを決めるのに使う failed のフェーズの一覧)。
    """
    with tempfile.TemporaryDirectory() as d:
        for name, body in reports.items():
            (Path(d) / name).write_text(body, encoding="utf-8")
        script = (
            'set -euo pipefail; log() { :; }; source "$1"; RESULTS_DIR="$2"; aggregate_reports; '
            'report_failed_phases "$2/suite_summary.json"'
        )
        out = subprocess.run(
            ["bash", "-c", script, "bash", str(REPORT_SH), d],
            check=True, capture_output=True, text=True,
        ).stdout
        summary = json.loads((Path(d) / "suite_summary.json").read_text(encoding="utf-8"))
        root = ET.parse(Path(d) / "suite_summary_junit.xml").getroot()
    status = {p["name"]: p["status"] for p in summary["phases"]}
    junit = {}
    for case in root.findall("testcase"):
        if case.find("failure") is not None:
            junit[case.get("name")] = "failed"
        elif case.find("skipped") is not None:
            junit[case.get("name")] = "missing" if case.find("skipped").get("message") == "report missing" else "skipped"
        else:
            junit[case.get("name")] = "passed"
    return status, junit, root.attrib, summary["summary"], out.split()


def status_of(phase, report, body):
    return aggregate({report: body})[0][phase]


class VerdictTests(unittest.TestCase):
    def test_explicit_failure_wins_over_ok_on_another_line(self):
        # B-158: 別の行の「: ok」で passed に数えない
        body = "metrics_probe start\nFAIL metrics_cardinality: series=20001 limit=10000\npost_flood_health: ok\nmetrics_probe: FAILURES (fails=1)\n"
        self.assertEqual(status_of("metrics_probe", "metrics_probe_report.txt", body), "failed")
        body = "wasm_invalid_module_probe: ok\nmetrics_probe: FAIL (rc=1)\nfull_features_security: ok\n"
        self.assertEqual(status_of("full_features_security", "full_features_security_report.txt", body), "failed")

    def test_only_a_fail_line(self):
        self.assertEqual(
            status_of("resource_exhaustion", "resource_exhaustion_report.txt", "resource_exhaustion: FAIL (findings=2)\n"),
            "failed",
        )

    def test_lowercase_failed_with_the_verdict_name(self):
        # h2spec のゲート: 「h2spec_h2c_gate: ok」が残っていても、最後の小文字の failed で失敗
        body = "52 tests, 52 passed, 0 skipped, 0 failed\nh2spec_h2c_gate: ok\nh2spec_summary tls_gate=0 h2c_gate=1\nh2spec: failed (generic/hpack gate did not pass)\n"
        self.assertEqual(status_of("h2spec", "h2spec_report.txt", body), "failed")
        # 判定の名前がフェーズの名前と違う台本（toxiproxy・circuit_breaker・slowloris）
        for phase, report, verdict in (
            ("toxiproxy", "toxiproxy_chaos_report.txt", "toxiproxy_chaos"),
            ("circuit_breaker", "circuit_breaker_chaos_report.txt", "circuit_breaker_chaos"),
            ("slowloris", "slowloris_chaos_report.txt", "slowloris_chaos"),
        ):
            body = f"baseline_code=200\nreset_toxic: ok\n{verdict}: failed (recovered=0)\n"
            self.assertEqual(status_of(phase, report, body), "failed", phase)
            self.assertEqual(status_of(phase, report, f"baseline_code=200\n{verdict}: ok\n"), "passed", phase)

    def test_failed_in_tool_output_is_not_a_verdict(self):
        # 道具の出力の「failed」は判定の行ではない（判定の名前で始まる行だけを見る）
        body = "curl: (7) failed to connect\nerror: failed to resolve host\ntoxiproxy_chaos: ok\n"
        self.assertEqual(status_of("toxiproxy", "toxiproxy_chaos_report.txt", body), "passed")

    def test_skip_is_counted_only_from_a_verdict_line(self):
        self.assertEqual(status_of("trivy", "trivy_report.txt", "trivy: skipped (nothing to scan in veil:glibc)\n"), "skipped")
        self.assertEqual(status_of("h3spec", "h3spec_report.txt", "h3spec: skipped (SKIP_H3SPEC=1)\n"), "skipped")
        self.assertEqual(
            status_of("h3spec", "h3spec_report.txt", "h3spec_run start strict=0 required=0\nSKIP h3spec: binary not installed\n"),
            "skipped",
        )
        # 検出の本文に skip の語があっても skipped にしない（判定の行が無いので失敗）
        leak = "Finding: token\nFile: tests/skip_list.rs\nWRN leaks found: 1\ngitleaks: findings detected (count=1) — triage required\n"
        self.assertEqual(status_of("gitleaks", "gitleaks_report.txt", leak), "failed")
        vuln = "usr/bin/skipper (gobinary)\nTotal: 1 (HIGH: 1, CRITICAL: 0)\n"
        self.assertEqual(status_of("trivy", "trivy_report.txt", vuln), "failed")

    def test_an_item_level_skip_does_not_hide_the_verdict(self):
        body = "PASS h3_get\nSKIP h3_0rtt_curl_post: curl http3 unavailable\nhttp3: FAILURES (fails=2)\n"
        self.assertEqual(status_of("http3", "http3_report.txt", body), "failed")
        body = "PASS h3_get\nSKIP h3_0rtt_curl_post: curl http3 unavailable\nhttp3: ok\n"
        self.assertEqual(status_of("http3", "http3_report.txt", body), "passed")

    def test_syscall_chaos(self):
        report = "syscall_chaos_report.txt"
        ok = "syscall_chaos start when=1+5 load=15s\n  io_uring_enter:error=EBUSY runtime=ok recovered=yes\nsyscall_chaos: done (findings=0)\nsyscall_chaos: ok (findings=0)\n"
        self.assertEqual(status_of("syscall_chaos", report, ok), "passed")
        bad = (
            "  io_uring_enter:error=ENOMEM runtime=panic recovered=n/a\n"
            "thread 'veil-worker-0' panicked at src/runtime/uring/mod.rs:1:1:\n"
            "syscall_chaos: done (findings=1)\nsyscall_chaos: FAIL (findings=1)\n"
        )
        self.assertEqual(status_of("syscall_chaos", report, bad), "failed")
        self.assertEqual(status_of("syscall_chaos", report, "syscall_chaos: skipped (SKIP_SYSCALL_CHAOS=1)\n"), "skipped")
        self.assertEqual(
            status_of("syscall_chaos", report, "syscall_chaos start\nsyscall_chaos: FAIL (cannot run: the strace image could not be built)\n"),
            "failed",
        )
        # 判定の行の無いレポート（以前の台本の形）は、recovered=skip があっても skipped にしない
        old = "  io_uring_enter:error=ENOMEM runtime=panic recovered=skip\nsyscall_chaos: done (findings=1; SQ 満杯ハングは B-24 で修正済み)\n"
        self.assertEqual(status_of("syscall_chaos", report, old), "failed")

    def test_e2e_sanitizer(self):
        report = "e2e_sanitizer_report.txt"
        ok = "e2e_sanitizer: TERM 後の終了 exited=1 exit_code=0\ne2e_sanitizer: ok (address: no errors, exit_code=0)\ne2e_sanitizer: done (findings=0)\n"
        self.assertEqual(status_of("e2e_sanitizer", report, ok), "passed")
        # ASAN の報告の関数名に skip の語（skip_close_notify）があっても skipped にしない
        asan = (
            "==1==ERROR: AddressSanitizer: heap-use-after-free on address 0x602000000010\n"
            "    #1 0x55 in veil::ktls_rustls::KtlsServerStream::skip_close_notify /app/src/ktls_rustls.rs:101:9\n"
            "e2e_sanitizer: FAIL (address: sanitizer errors detected)\ne2e_sanitizer: done (findings=1)\n"
        )
        self.assertEqual(status_of("e2e_sanitizer", report, asan), "failed")
        both = ok + "e2e_sanitizer: FAIL (thread: sanitizer errors detected)\ne2e_sanitizer: done (findings=1)\n"
        self.assertEqual(status_of("e2e_sanitizer", report, both), "failed")
        self.assertEqual(status_of("e2e_sanitizer", report, "e2e_sanitizer: skipped (RUN_E2E_ASAN=0 かつ RUN_E2E_TSAN=0)\n"), "skipped")
        self.assertEqual(status_of("e2e_sanitizer", report, "e2e_sanitizer: FAIL (cannot run: the address sanitizer build failed)\n"), "failed")
        self.assertEqual(status_of("e2e_sanitizer", report, "e2e_sanitizer: FAIL (address report missing)\n"), "failed")

    def test_h3spec(self):
        report = "h3spec_report.txt"
        self.assertEqual(status_of("h3spec", report, "49 examples, 11 failures\nPASS post_h3spec: tls_health=200\nh3spec: ok\n"), "passed")
        self.assertEqual(
            status_of("h3spec", report, "FAIL h3spec: new failure: QUIC servers MUST x (strict)\nPASS post_h3spec: tls_health=200\nh3spec: FAILURES (fails=1)\n"),
            "failed",
        )
        self.assertEqual(status_of("h3spec", report, "h3spec_run start\nFAIL h3spec: binary not installed (H3SPEC_REQUIRED=1)\n"), "failed")

    def test_kernel_needs_its_verdict_line(self):
        report = "kernel_capabilities.txt"
        body = "io_uring_available=1\nktls_module_loaded=0\nskip_reason=\n"
        self.assertEqual(status_of("kernel", report, body + "kernel: ok (io_uring_available=1 ktls_module_loaded=0)\n"), "passed")
        # 判定の行が無いと失敗（以前は「skip_reason=」の行が skip の語に当たって、毎回 skipped だった）
        self.assertEqual(status_of("kernel", report, body), "failed")

    def test_a_report_without_any_marker_fails(self):
        self.assertEqual(status_of("zap", "zap_report.txt", "started\n"), "failed")
        self.assertEqual(status_of("zap", "zap_report.txt", ""), "failed")


class SummaryTests(unittest.TestCase):
    REPORTS = {
        "fuzz_report.txt": "healthy_after_fuzz=true\n",
        "h2spec_report.txt": "h2spec_tls_gate: ok\nh2spec: failed (generic/hpack gate did not pass)\n",
        "h3spec_report.txt": "h3spec: skipped (SKIP_H3SPEC=1)\n",
        "http3_report.txt": "post_h3: ok\nhttp3: FAILURES (fails=1)\n",
        "websocket_report.txt": "post_probe_health: ok\nFAIL ws_fragment: unexpected close\n",
        "syscall_chaos_report.txt": "syscall_chaos: ok (findings=0)\n",
        "e2e_sanitizer_report.txt": "e2e_sanitizer: FAIL (cannot run: the run image could not be built)\n",
        "security_scan_report.txt": "tls_handshake: ok\nsecurity_scan: ok\n",
        "trivy_report.txt": "trivy: skipped (nothing to scan)\n",
        "kernel_capabilities.txt": "skip_reason=\nkernel: ok (io_uring_available=1 ktls_module_loaded=1)\n",
        "gitleaks_report.txt": "skipping binary file\nWRN leaks found: 2\n",
    }

    def test_json_and_junit_agree_for_every_phase(self):
        status, junit, header, summary, failed = aggregate(self.REPORTS)
        self.assertEqual(status, junit)
        # 集計に入るフェーズ（h3spec・syscall_chaos・e2e_sanitizer を含む）
        self.assertEqual(len(status), 39)
        for phase in ("h3spec", "syscall_chaos", "e2e_sanitizer", "kernel"):
            self.assertIn(phase, status)
        want_failed = {"h2spec", "http3", "websocket", "e2e_sanitizer", "gitleaks"}
        self.assertEqual({p for p, s in status.items() if s == "failed"}, want_failed)
        self.assertEqual({p for p, s in status.items() if s == "passed"}, {"fuzz", "syscall_chaos", "security", "kernel"})
        self.assertEqual({p for p, s in status.items() if s == "skipped"}, {"h3spec", "trivy"})
        # 見出しの数は testcase の数と一致する
        self.assertEqual(int(header["tests"]), len(junit))
        self.assertEqual(int(header["failures"]), sum(1 for s in junit.values() if s == "failed"))
        self.assertEqual(int(header["skipped"]), sum(1 for s in junit.values() if s in ("skipped", "missing")))
        self.assertEqual(summary["failed"], len(want_failed))
        self.assertEqual(summary["passed"], 4)
        self.assertEqual(summary["passed"] + summary["failed"] + summary["skipped"], len(status))
        # run.sh の終了コードを決める一覧
        self.assertEqual(set(failed), want_failed)

    def test_no_failed_phase_means_exit_zero(self):
        status, junit, _, summary, failed = aggregate({"fuzz_report.txt": "healthy_after_fuzz=true\n"})
        self.assertEqual(failed, [])
        self.assertEqual(summary["failed"], 0)
        self.assertEqual(status["h2spec"], "missing")
        self.assertEqual(junit["h2spec"], "missing")


if __name__ == "__main__":
    unittest.main()

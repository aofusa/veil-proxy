#!/usr/bin/env python3
"""F-357: istat.py（perf_event_open）と proxy_ab.py の要求数パーサ・集計の自己試験（標準ライブラリだけ）。

    python3 tools/perf/test_istat.py
"""

import os
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import istat  # noqa: E402
import proxy_ab  # noqa: E402

# 計測機（WSL2 の Ubuntu）で実際に取った出力（rps などの値はそのまま）
WRK_SAMPLE = """Running 2s test @ http://127.0.0.1:18080/p/3b.html
  4 threads and 128 connections
  Thread Stats   Avg      Stdev     Max   +/- Stdev
    Latency     7.51ms   15.34ms 148.88ms   94.96%
    Req/Sec     7.52k     1.89k   12.08k    70.13%
  Latency Distribution
     50%    3.45ms
     75%    7.23ms
     90%   13.49ms
     99%   96.10ms
  59421 requests in 2.07s, 15.75MB read
Requests/sec:  28715.26
Transfer/sec:      7.61MB
"""
H2LOAD_SAMPLE = """starting benchmark...
spawning thread #0: 32 total client(s). Timing-based test with 0s of warm-up time and 2s of main duration for measurements.
spawning thread #1: 32 total client(s). Timing-based test with 0s of warm-up time and 2s of main duration for measurements.
spawning thread #2: 32 total client(s). Timing-based test with 0s of warm-up time and 2s of main duration for measurements.
spawning thread #3: 32 total client(s). Timing-based test with 0s of warm-up time and 2s of main duration for measurements.
Warm-up started for thread #0.
Warm-up started for thread #2.
Warm-up started for thread #3.
Warm-up started for thread #1.
progress: 9% of clients started
progress: 18% of clients started
progress: 28% of clients started
progress: 37% of clients started
progress: 46% of clients started
progress: 56% of clients started
progress: 65% of clients started
Warm-up phase is over for thread #2.
Main benchmark duration is started for thread #2.
progress: 75% of clients started
progress: 84% of clients started
Warm-up phase is over for thread #3.
Main benchmark duration is started for thread #3.
progress: 93% of clients started
Warm-up phase is over for thread #1.
Main benchmark duration is started for thread #1.
Warm-up phase is over for thread #0.
Main benchmark duration is started for thread #0.
Application protocol: h2c
Main benchmark duration is over for thread #3. Stopping all clients.
Stopped all clients for thread #3
Main benchmark duration is over for thread #2. Stopping all clients.
Stopped all clients for thread #2
Main benchmark duration is over for thread #0. Stopping all clients.
Stopped all clients for thread #0
Main benchmark duration is over for thread #1. Stopping all clients.
Stopped all clients for thread #1

finished in 2.08s, 71469.00 req/s, 2.06MB/s
requests: 142938 total, 144218 started, 142938 done, 142938 succeeded, 0 failed, 0 errored, 0 timeout
status codes: 142938 2xx, 0 3xx, 0 4xx, 0 5xx
traffic: 4.12MB (4317196) total, 1.25MB (1306922) headers (space savings 95.65%), 418.76KB (428814) data
                     min         max         mean         sd        +/- sd
time for request:      109us    164.60ms     17.26ms     13.73ms    84.09%
time for connect:      130us      7.30ms      3.48ms      3.08ms    53.13%
time to 1st byte:   101.60ms    169.51ms    126.01ms     16.48ms    64.06%
req/s           :     440.14     1075.65      556.77      119.15    84.38%
"""


class AttrTest(unittest.TestCase):
    def test_layout(self):
        attr = istat.pack_attr(istat.PERF_COUNT_HW_INSTRUCTIONS)
        self.assertEqual(len(attr), 128)
        typ, size = struct.unpack_from("II", attr, 0)
        self.assertEqual((typ, size), (istat.PERF_TYPE_HARDWARE, 128))
        self.assertEqual(struct.unpack_from("Q", attr, 8)[0], 1)  # instructions
        self.assertEqual(struct.unpack_from("Q", attr, 16)[0], 0)  # sample_period
        self.assertEqual(struct.unpack_from("Q", attr, 24)[0], 0)  # sample_type
        flags = struct.unpack_from("Q", attr, 40)[0]
        # inherit・exclude_kernel・exclude_hv だけが立つ（disabled=0、exclude_user=0）
        self.assertEqual(flags, (1 << 1) | (1 << 5) | (1 << 6))
        self.assertEqual(attr[48:], bytes(128 - 48))

    def test_cycles_config(self):
        self.assertEqual(struct.unpack_from("Q", istat.pack_attr(istat.PERF_COUNT_HW_CPU_CYCLES), 8)[0], 0)

    def test_syscall_numbers(self):
        self.assertEqual(istat.syscall_number("x86_64"), 298)
        self.assertEqual(istat.syscall_number("aarch64"), 241)
        self.assertIsNone(istat.syscall_number("riscv64"))
        self.assertIsNone(istat.syscall_number("s390x"))


class OpenTest(unittest.TestCase):
    def test_wrong_pid_returns_none_with_reason(self):
        self.assertIsNone(istat.open_counters(2 ** 22 + 12345))
        self.assertTrue(istat.last_reason)

    def test_unknown_architecture(self):
        real = istat.platform.machine
        istat.platform.machine = lambda: "riscv64"
        try:
            self.assertIsNone(istat.open_counters(os.getpid()))
            self.assertIn("riscv64", istat.last_reason)
        finally:
            istat.platform.machine = real

    def test_live_count_of_a_busy_child(self):
        child = subprocess.Popen([sys.executable, "-c", "x = 0\nwhile True:\n    x += 1\n"])
        try:
            time.sleep(0.1)
            counters = istat.open_counters(child.pid)
            if counters is None:
                self.skipTest(f"kernel refuses counting: {istat.last_reason}")
            try:
                i0, c0 = counters.read()
                time.sleep(0.2)
                i1, c1 = counters.read()
            finally:
                counters.close()
            self.assertGreater(i1 - i0, 0)
            self.assertGreater(c1 - c0, 0)
        finally:
            child.kill()
            child.wait()


class CacheCounterTest(unittest.TestCase):
    """F-414: キャッシュのイベント。"""

    def test_attr_takes_the_event_type(self):
        attr = istat.pack_attr(istat.PERF_COUNT_L1D_READ_MISS, ptype=istat.PERF_TYPE_HW_CACHE)
        self.assertEqual(struct.unpack_from("II", attr, 0), (3, istat.ATTR_SIZE))
        self.assertEqual(struct.unpack_from("Q", attr, 8)[0], 1 << 16)
        self.assertEqual(struct.unpack_from("II", istat.pack_attr(1), 0), (0, istat.ATTR_SIZE))

    def test_each_event_opens_on_its_own(self):
        real = istat._open

        def fake(pid, events, kernel, ptype=0):
            if events[0][0] == "l1dmiss":
                return None, "no hardware counters"
            return [(events[0][0], -1)], ""

        istat._open = fake
        try:
            counters, failed = istat.open_cache_counters(1)
        finally:
            istat._open = real
        self.assertEqual(counters.kinds, ["cref", "cmiss"])
        self.assertEqual(list(failed), ["l1dmiss"])
        counters.fds = []
        self.assertEqual(counters.read(), {"cref": 0, "cmiss": 0})


class ParserTest(unittest.TestCase):
    def test_wrk(self):
        rps, p99, errs, timeouts, reqs = proxy_ab.parse_wrk(WRK_SAMPLE, 2)
        self.assertEqual(reqs, 59421)
        self.assertEqual(rps, reqs / 2)  # rps は要求数 ÷ 設定の秒数（B-357）
        self.assertGreater(p99, 0)

    def test_h2load_uses_succeeded(self):
        rps, p99, errs, timeouts, reqs = proxy_ab.parse_h2load(H2LOAD_SAMPLE)
        self.assertEqual(reqs, 142938)
        self.assertGreater(rps, 0)

    def test_h2load_stalled_connection(self):
        # 止まった接続の分は done に入るが succeeded に入らない
        out = ("finished in 35.00s, 100.00 req/s, 1B/s\n"
               "requests: 3500 total, 3500 started, 3500 done, 3490 succeeded, 10 failed, 10 errored, 0 timeout\n"
               "status codes: 3490 2xx, 0 3xx, 0 4xx, 0 5xx\n")
        self.assertEqual(proxy_ab.parse_h2load(out)[4], 3490)
        self.assertEqual(proxy_ab.parse_h2load(out)[2], 20)  # errors は従来どおり failed + errored + timeout の和

    def test_h2load_without_request_line(self):
        out = "finished in 2.00s, 100.00 req/s, 1B/s\n"
        self.assertIsNone(proxy_ab.parse_h2load(out)[4])


class SummaryTest(unittest.TestCase):
    def run_summary(self, text):
        with tempfile.NamedTemporaryFile("w", suffix=".tsv", delete=False) as f:
            f.write(text)
        try:
            import io
            import contextlib
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                proxy_ab.summarize(f.name)
            return buf.getvalue()
        finally:
            os.unlink(f.name)

    def test_new_columns(self):
        head = "\t".join(proxy_ab.COLUMNS)
        rows = []
        for rnd, (bi, ni) in enumerate([(1000, 1100), (1010, 1090), (990, 1110)], 1):
            for target, insn in (("base", bi), ("new", ni)):
                rows.append("\t".join([str(rnd), target, "c1", "1000", "0", "0", "0", "5", "4", "1", str(insn), str(insn * 2)]))
        out = self.run_summary(head + "\n" + "\n".join(rows) + "\n")
        self.assertIn("instructions", out.splitlines()[0])
        self.assertTrue(out.index("instructions") < out.index("base rps"))
        self.assertIn("1.1000", out)  # 中央値の比 1100/1000
        self.assertIn("1.1010", out)  # 最小値の比 1090/990

    def test_old_tsv_without_new_columns(self):
        old = "round\ttarget\tcase\trps\tp99_us\terrors\twrk_timeouts\tcpu_us_per_req\tuser_us_per_req\tsys_us_per_req\n"
        rows = [f"1\t{t}\tc1\t1000\t0\t0\t0\t5\t4\t1\n" for t in ("base", "new")]
        out = self.run_summary(old + "".join(rows))
        self.assertIn("base rps", out)
        self.assertNotIn("instructions", out)

    def test_dash_columns(self):
        head = "\t".join(proxy_ab.COLUMNS)
        rows = [f"1\t{t}\tc1\t1000\t0\t0\t0\t5\t4\t1\t-\t-\n" for t in ("base", "new")]
        out = self.run_summary(head + "\n" + "".join(rows))
        self.assertIn("base rps", out)
        self.assertNotIn("instructions", out)


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""B-677: proxy_ab.py の延びた回の印と、それを外す集計の自己試験（標準ライブラリだけ。負荷ツールも veil も使わない）。

    python3 tools/perf/test_proxy_ab.py
"""

import contextlib
import io
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import proxy_ab  # noqa: E402


def tsv(rows, columns=None):
    """rows は列名 → 値の辞書の並び。足りない列は 0・`-`。"""
    cols = columns or proxy_ab.COLUMNS
    default = {"rps": "1000", "p99_us": "0", "errors": "0", "wrk_timeouts": "0", "cpu_us_per_req": "5",
               "user_us_per_req": "4", "sys_us_per_req": "1", "insn_per_req": "-", "cycles_per_req": "-",
               "elapsed_s": "5.02", "stretched": "0"}
    lines = ["\t".join(cols)]
    for r in rows:
        d = dict(default, **r)
        lines.append("\t".join(str(d[c]) for c in cols))
    return "\n".join(lines) + "\n"


def run(text, **kw):
    with tempfile.NamedTemporaryFile("w", suffix=".tsv", delete=False) as f:
        f.write(text)
    try:
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            proxy_ab.summarize(f.name, **kw)
        return buf.getvalue()
    finally:
        os.unlink(f.name)


def row(rnd, target, case="c1", **kw):
    return dict(round=rnd, target=target, case=case, **kw)


class MarkTest(unittest.TestCase):
    def test_normal_run_is_not_marked(self):
        self.assertFalse(proxy_ab.mark_stretched(5.1, 5, 0, 0))

    def test_exactly_one_and_a_half_times_is_not_marked(self):
        self.assertFalse(proxy_ab.mark_stretched(7.5, 5, 0, 0))

    def test_longer_than_one_and_a_half_times_is_marked(self):
        self.assertTrue(proxy_ab.mark_stretched(35.0, 5, 0, 0))
        self.assertTrue(proxy_ab.mark_stretched(7.51, 5, 0, 0))

    def test_errors_or_timeouts_mark_a_short_run(self):
        self.assertTrue(proxy_ab.mark_stretched(5.0, 5, 10, 0))
        self.assertTrue(proxy_ab.mark_stretched(5.0, 5, 0, 100))

    def test_unknown_elapsed_uses_counters_only(self):
        self.assertFalse(proxy_ab.mark_stretched(None, 5, 0, 0))
        self.assertTrue(proxy_ab.mark_stretched(None, 5, 1, 0))

    def test_row_follows_the_stretched_column(self):
        self.assertTrue(proxy_ab.row_stretched({"stretched": "1", "errors": "0", "wrk_timeouts": "0"}))
        # 列があるときは errors の値を見直さない
        self.assertFalse(proxy_ab.row_stretched({"stretched": "0", "errors": "5", "wrk_timeouts": "0"}))

    def test_row_of_an_old_tsv_uses_errors_and_timeouts(self):
        self.assertFalse(proxy_ab.row_stretched({"errors": "0", "wrk_timeouts": "0"}))
        self.assertTrue(proxy_ab.row_stretched({"errors": "20", "wrk_timeouts": "0"}))
        self.assertTrue(proxy_ab.row_stretched({"errors": "0", "wrk_timeouts": "3"}))
        self.assertFalse(proxy_ab.row_stretched({"errors": "-", "wrk_timeouts": ""}))

    def test_split_rows(self):
        rows = [row(1, "base"), row(1, "new", stretched="1"), row(2, "base", stretched="0")]
        rows = [{k: str(v) for k, v in dict(dict(errors="0", wrk_timeouts="0"), **r).items()} for r in rows]
        kept, cut = proxy_ab.split_rows(rows)
        self.assertEqual(len(kept), 2)
        self.assertEqual([r["target"] for r in cut], ["new"])


class WinsTest(unittest.TestCase):
    def test_pairs_by_round_after_a_run_is_left_out(self):
        base = [{"round": "1", "rps": "100"}, {"round": "3", "rps": "100"}]  # 周 2 の base を外した
        new = [{"round": "1", "rps": "110"}, {"round": "2", "rps": "50"}, {"round": "3", "rps": "90"}]
        self.assertEqual(proxy_ab.paired_wins(base, new), (1, 2))


class SummaryTest(unittest.TestCase):
    def three_rounds(self, stretched_new_round=None):
        rows = []
        for rnd, (b, n) in enumerate([(1000, 1100), (1010, 1090), (990, 1110)], 1):
            rows.append(row(rnd, "base", rps=b))
            if rnd == stretched_new_round:
                # 35 秒走って rps が外れ値になり、エラーも出た回
                rows.append(row(rnd, "new", rps=10, errors=20, elapsed_s="35.00", stretched=1))
            else:
                rows.append(row(rnd, "new", rps=n))
        return rows

    def test_stretched_run_is_left_out_of_median_ratio_and_wins(self):
        out = run(tsv(self.three_rounds(stretched_new_round=2)))
        line = [x for x in out.splitlines() if x.startswith("c1")][0]
        # new の中央値は周 1・3 の 1100 と 1110 の中央値 1105（外れ値の 10 が入れば 1100）、勝ちは 2 組中 2
        self.assertIn("1105", line)
        self.assertIn("2/2", line)
        self.assertIn("0/1", line)  # 外した回数 base/new
        self.assertIn("1 run(s) left out", out)

    def test_without_marks_nothing_is_left_out(self):
        out = run(tsv(self.three_rounds()))
        line = [x for x in out.splitlines() if x.startswith("c1")][0]
        self.assertIn("3/3", line)
        self.assertIn("0/0", line)
        self.assertNotIn("left out", out)

    def test_errors_stay_visible_in_errs(self):
        out = run(tsv(self.three_rounds(stretched_new_round=2)))
        line = [x for x in out.splitlines() if x.startswith("c1")][0]
        self.assertIn("    20", line)

    def test_excluded_only_lists_just_the_left_out_runs(self):
        out = run(tsv(self.three_rounds(stretched_new_round=2)), excluded_only=True)
        self.assertIn("35.00", out)
        self.assertIn("1 run(s) left out", out)
        self.assertNotIn("base rps", out)
        self.assertEqual(len([x for x in out.splitlines() if x.split()[:2] == ["2", "new"]]), 1)

    def test_excluded_only_with_nothing_excluded(self):
        out = run(tsv(self.three_rounds()), excluded_only=True)
        self.assertIn("0 run(s) left out", out)

    def test_all_runs_of_one_side_left_out(self):
        rows = [row(1, "base"), row(1, "new", stretched=1, errors=3), row(2, "base"), row(2, "new", stretched=1, errors=3)]
        out = run(tsv(rows))
        self.assertIn("all runs of one side were left out", out)
        self.assertIn("0/2", out)

    def test_counts_table_uses_kept_runs_and_prints_cut_counts(self):
        rows = []
        for rnd, (bi, ni) in enumerate([(1000, 1100), (1010, 1090), (990, 1110)], 1):
            rows.append(row(rnd, "base", insn_per_req=bi, cycles_per_req=bi * 2))
            if rnd == 2:
                # 止まった回は要求数が小さく、要求あたりの命令数が外れ値になる
                rows.append(row(rnd, "new", insn_per_req=9000, cycles_per_req=18000, errors=10, stretched=1))
            else:
                rows.append(row(rnd, "new", insn_per_req=ni, cycles_per_req=ni * 2))
        out = run(tsv(rows))
        head = out.index("instructions")
        counts = out[head:out.index("base rps")]
        line = [x for x in counts.splitlines() if x.startswith("c1")][0]
        self.assertIn("1.1050", line)  # new の中央値 1105 / base の中央値 1000（外れ値の 9000 は入らない）
        self.assertIn("cut b/n", counts)
        self.assertTrue(line.rstrip().endswith("0/1"))

    def test_old_tsv_without_new_columns(self):
        cols = [c for c in proxy_ab.COLUMNS if c not in ("elapsed_s", "stretched", "insn_per_req", "cycles_per_req")]
        rows = [row(1, "base"), row(1, "new", rps=1100), row(2, "base"), row(2, "new", errors=40)]
        out = run(tsv(rows, cols))
        line = [x for x in out.splitlines() if x.startswith("c1")][0]
        self.assertIn("1/1", line)  # エラーのある周 2 は外れ、周 1 の 1 組だけ
        self.assertIn("0/1", line)


class StaticCacheOptionsTest(unittest.TestCase):
    """F-361: `--compressed`・`--precompressed` のルートとケース（付けなければ構成は前と同じ）。"""

    def config(self, work, **kw):
        path = Path(work) / "veil.toml"
        proxy_ab.write_config(path, Path(work), 8, False, True, None, **kw)
        return path.read_text()

    def test_without_the_options_the_config_has_no_extra_routes(self):
        with tempfile.TemporaryDirectory() as d:
            text = self.config(d)
        self.assertNotIn('"/z/*"', text)
        self.assertNotIn('"/pc/*"', text)
        self.assertNotIn('"/c/*"', text)
        self.assertNotIn("precompressed", text)
        self.assertNotIn("[route.open_file_cache]\nenabled = false", text)

    def test_content_only_adds_a_route_without_open_file_cache(self):
        with tempfile.TemporaryDirectory() as d:
            text = self.config(d, content_only=True)
        c, root = text.index('path = "/c/*"'), text.index('path = "/"\n')
        self.assertLess(c, root)
        self.assertIn("[route.open_file_cache]\nenabled = false", text[c:root])
        self.assertIn("[static_file_cache]\nenabled = true", text)
        names = [n for n, _, _ in proxy_ab.cases() if "_cfile_" in n]
        self.assertEqual(len(names), 5)
        self.assertFalse(any(proxy_ab.accepts_gzip(n) for n in names))

    def test_the_options_add_cached_file_routes_before_the_catch_all(self):
        with tempfile.TemporaryDirectory() as d:
            text = self.config(d, compressed=True, precompressed=True)
        z, pc, root = text.index('path = "/z/*"'), text.index('path = "/pc/*"'), text.index('path = "/"\n')
        self.assertLess(z, root)
        self.assertLess(pc, root)
        self.assertIn("[route.compression]", text[z:pc])
        self.assertIn("[route.open_file_cache]", text[z:pc])
        self.assertIn('precompressed = ["gzip"]', text[pc:root])
        self.assertIn("[route.open_file_cache]", text[pc:root])

    def test_only_the_new_cases_accept_gzip(self):
        names = [c[0] for c in proxy_ab.cases()]
        gz = [n for n in names if proxy_ab.accepts_gzip(n)]
        self.assertEqual(len(gz), 10)
        self.assertTrue(all("_zfile_" in n or "_pcfile_" in n for n in gz))
        self.assertFalse(proxy_ab.accepts_gzip("h1_file_54k"))


class BufferedTest(unittest.TestCase):
    """F-374: `--buffered` の行とルート。付けなければ構成は前と同じ"""

    def config(self, **kw):
        # 作業ディレクトリは構成に入るので、比べる 2 つで同じにする
        path = Path(self.dir.name) / "config.toml"
        proxy_ab.write_config(path, Path(self.dir.name), 1, False, True, None, **kw)
        return path.read_text()

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()

    def tearDown(self):
        self.dir.cleanup()

    def test_cases_are_listed_for_every_protocol_and_size(self):
        names = [c[0] for c in proxy_ab.cases() if "_buffered_" in c[0]]
        self.assertEqual(len(names), 10)
        self.assertIn("h1_buffered_3b", names)
        self.assertIn("h2_buffered_54k", names)
        url = [c[2] for c in proxy_ab.cases() if c[0] == "h1_buffered_3b"][0]
        self.assertIn("/b/3b.html", url)

    def test_route_only_with_the_flag(self):
        plain = self.config()
        self.assertNotIn('"/b/*"', plain)
        self.assertNotIn("[route.buffering]", plain)
        with_flag = self.config(buffered=True)
        self.assertIn('path = "/b/*"', with_flag)
        self.assertIn('[route.buffering]\nmode = "full"', with_flag)
        # 足したルートを除くと、付けないときと 1 バイトも変わらない
        start = with_flag.index('\n[[route]]\n[route.conditions]\npath = "/b/*"')
        end = with_flag.index('allowed_methods = ["HEAD", "GET"]\n', start) + len('allowed_methods = ["HEAD", "GET"]\n')
        self.assertEqual(with_flag[:start] + with_flag[end:], plain)


if __name__ == "__main__":
    unittest.main()

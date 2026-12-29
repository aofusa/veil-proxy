#!/usr/bin/env python3
"""B-677: proxy_ab.py の延びた回の印と、それを外す集計の自己試験（標準ライブラリだけ。負荷ツールも veil も使わない）。

    python3 tools/perf/test_proxy_ab.py
"""

import contextlib
import io
import os
import struct
import sys
import tempfile
import threading
import types
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import proxy_ab  # noqa: E402


def tsv(rows, columns=None):
    """rows は列名 → 値の辞書の並び。足りない列は 0・`-`。"""
    cols = columns or proxy_ab.COLUMNS
    default = {"rps": "1000", "p99_us": "0", "errors": "0", "wrk_timeouts": "0", "cpu_us_per_req": "5",
               "user_us_per_req": "4", "sys_us_per_req": "1", "insn_per_req": "-", "cycles_per_req": "-",
               "elapsed_s": "5.02", "stretched": "0", "syscr_per_req": "-", "syscw_per_req": "-", "vcsw_per_req": "-",
               "ivcsw_per_req": "-", "kinsn_per_req": "-", "littles": "-", "cref_per_req": "-",
               "cmiss_per_req": "-", "l1dmiss_per_req": "-", "active": "-", "stuck_with_data": "-"}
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


class ProxyCompressedTest(unittest.TestCase):
    """B-1234: `--proxy-compressed` の行・ルート・上流（付けなければ構成も行の一覧も前と同じ）。"""

    NAMES = [f"{p}_zproxy_{s}" for s, ps in (("3b", ("h1", "h2c", "h2", "h3")), ("54k", ("h1", "h2c", "h2", "h3", "h1tls")),
                                             ("1m", ("h1", "h2c", "h2", "h3", "h1tls"))) for p in ps]
    NAMES += ["h2c_zproxy_1m_br", "h2c_zproxy_1m_zstd", "h1_zproxy_1m_nolen", "h2c_zproxy_1m_nolen"]

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.work = Path(self.dir.name)

    def tearDown(self):
        self.dir.cleanup()

    def config(self, **kw):
        path = self.work / "config.toml"
        proxy_ab.write_config(path, self.work, 1, False, True, None, **kw)
        return path.read_text()

    def nginx(self, **kw):
        path = self.work / "nginx.conf"
        proxy_ab.write_nginx(path, self.work, 4, **kw)
        return path.read_text()

    def test_cases_are_added_only_with_the_flag(self):
        plain, with_flag = proxy_ab.cases(), proxy_ab.cases(proxy_compressed=True)
        self.assertFalse(any("zproxy" in c[0] for c in plain))
        self.assertEqual(with_flag[:len(plain)], plain)
        added = with_flag[len(plain):]
        self.assertEqual([c[0] for c in added], self.NAMES)
        self.assertLessEqual(len(added), 20)
        self.assertTrue(all(proxy_ab.is_proxied(n) for n in self.NAMES))
        for name, tool, url in added:
            self.assertEqual(proxy_ab.active_ports(name, tool, url)[1], proxy_ab.BACKEND)
            self.assertIn("/zp/", url)
            self.assertEqual("/nolen/" in url, name.endswith("_nolen"))

    def test_config_only_adds_the_route(self):
        plain, with_flag = self.config(), self.config(proxy_compressed=True)
        self.assertNotIn('"/zp/*"', plain)
        route = ('\n[[route]]\n[route.conditions]\npath = "/zp/*"\n[route.action]\ntype = "Proxy"\nupstream = "backend"\n'
                 '[route.security]\nallowed_methods = ["HEAD", "GET"]\n[route.compression]\nenabled = true\n'
                 'preferred_encodings = ["zstd", "br", "gzip"]\nmin_size = 1024\n')
        self.assertEqual(with_flag.count(route), 1)
        self.assertEqual(with_flag.replace(route, ""), plain)
        self.assertLess(with_flag.index('path = "/zp/*"'), with_flag.index('path = "/"\n'))

    def test_nginx_only_adds_the_nolen_location(self):
        plain, with_flag = self.nginx(), self.nginx(proxy_compressed=True)
        self.assertNotIn("ssi", plain)
        self.assertEqual(with_flag.replace(proxy_ab.NGINX_NOLEN_LOCATION, ""), plain)
        for directive in ("add_header", "expires", "gzip"):
            self.assertNotIn(directive, with_flag)

    def test_upstream_files_only_with_the_flag(self):
        made = {}
        real = proxy_ab.subprocess.run
        proxy_ab.subprocess.run = lambda *a, **kw: None  # 証明書は要らない
        try:
            for flag in (False, True):
                work = self.work / str(flag)
                work.mkdir()
                proxy_ab.prepare(work, proxy_compressed=flag)
                made[flag] = {str(p.relative_to(work)) for p in work.rglob("*")}
        finally:
            proxy_ab.subprocess.run = real
        self.assertEqual(made[True] - made[False],
                         {"up/1m.html", "up/nolen", "up/nolen/1m.html", "up/zp", "up/zp/3b.html", "up/zp/index.html",
                          "up/zp/1m.html", "up/zp/nolen", "up/zp/nolen/1m.html"})
        self.assertEqual(made[False] - made[True], set())

    def test_the_large_document_is_deterministic_and_moderately_compressible(self):
        doc = proxy_ab.compressible_1m()
        self.assertEqual(len(doc), 1 << 20)
        self.assertEqual(doc, proxy_ab.compressible_1m())
        ratio = len(proxy_ab.gzip.compress(doc, 4, mtime=0)) / len(doc)
        self.assertTrue(0.1 < ratio < 0.6, ratio)

    def test_accept_encoding_headers(self):
        self.assertTrue(proxy_ab.accepts_gzip("h1_zproxy_3b"))
        self.assertTrue(proxy_ab.accepts_gzip("h2c_zproxy_1m_nolen"))
        self.assertFalse(proxy_ab.accepts_gzip("h2c_zproxy_1m_br"))
        self.assertFalse(proxy_ab.accepts_gzip("h2c_zproxy_1m_zstd"))
        self.assertIsNone(proxy_ab.accept_encoding("h2c_proxy_54k"))
        args = types.SimpleNamespace(load_cpus="8-13", proxy_load_cpus="12-13", load_threads=6, proxy_load_threads=2,
                                     conns=128, streams=10, h3load="/opt/h2load", post_body=Path("/tmp/post.bin"))
        for name, tool, header in (("h1_zproxy_54k", "wrk", "Accept-Encoding: gzip"),
                                   ("h2c_zproxy_54k", "h2load", "accept-encoding: gzip"),
                                   ("h2c_zproxy_1m_br", "h2load", "accept-encoding: br"),
                                   ("h2c_zproxy_1m_zstd", "h2load", "accept-encoding: zstd"),
                                   ("h3_zproxy_1m", "h3load", "accept-encoding: gzip")):
            cmd = proxy_ab.load_cmd(args, name, tool, "u", 5)[0]
            self.assertEqual(cmd[cmd.index("-H") + 1], header, name)
            self.assertEqual(cmd.count("-H"), 1, name)

    def test_upstream_header_check(self):
        ok = [("Content-Type", "text/html"), ("Content-Length", "5")]
        self.assertIsNone(proxy_ab.check_upstream_headers("/a", ok, True))
        self.assertIsNone(proxy_ab.check_upstream_headers("/a", ok[:1], False))
        for headers, length_expected in ((ok, False), (ok[:1], True), (ok + [("Cache-Control", "no-transform")], True),
                                         (ok + [("Content-Range", "bytes 0-4/5")], True),
                                         ([("Content-Type", "application/octet-stream"), ok[1]], True)):
            self.assertIsNotNone(proxy_ab.check_upstream_headers("/a", headers, length_expected), headers)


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


class H2UpstreamTest(unittest.TestCase):
    """F-395: `--h2-upstream` のルート・upstream・ケース。付けなければ構成は前と同じ"""

    NAMES = ["h1_h2cup_3b", "h1_h2cup_54k", "h1_h2cup4k_54k", "h1_h2cup512_54k",
             "h2c_h2cup_3b", "h2c_h2cup_54k", "h2c_h2cup512_54k", "h1_h2cup_1m", "h2c_h2cup_1m"]

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.work = Path(self.dir.name)

    def tearDown(self):
        self.dir.cleanup()

    def config(self, **kw):
        path = self.work / "config.toml"
        proxy_ab.write_config(path, self.work, 1, False, True, None, **kw)
        return path.read_text()

    def nginx(self, **kw):
        path = self.work / "nginx.conf"
        proxy_ab.write_nginx(path, self.work, 4, **kw)
        return path.read_text()

    def test_cases_are_added_only_with_the_flag(self):
        plain, with_flag = proxy_ab.cases(), proxy_ab.cases(True)
        self.assertFalse(any("h2cup" in c[0] for c in plain))
        self.assertEqual(with_flag[:len(plain)], plain)
        added = with_flag[len(plain):]
        self.assertEqual([c[0] for c in added], self.NAMES)
        self.assertTrue(all(c[1] == ("wrk" if c[0].startswith("h1_") else "h2load") for c in added))
        self.assertTrue(all(proxy_ab.is_proxied(c[0]) for c in added))
        ports = {c[0]: proxy_ab.h2_upstream_port(c[2]) for c in added}
        self.assertEqual(ports["h1_h2cup_3b"], 18082)
        self.assertEqual(ports["h1_h2cup4k_54k"], 18083)
        self.assertEqual(ports["h2c_h2cup512_54k"], 18084)
        self.assertTrue(all(proxy_ab.h2_upstream_port(c[2]) is None for c in plain))
        for name, tool, url in added:
            if name.endswith("_1m"):
                self.assertTrue(url.endswith("/u/1m.bin"), url)
                self.assertEqual(proxy_ab.active_ports(name, tool, url), (proxy_ab.CLEAR, 18082))
                self.assertFalse(proxy_ab.heavy_per_request(name))

    def test_large_upstream_file_only_with_the_flag(self):
        real = proxy_ab.subprocess.run
        proxy_ab.subprocess.run = lambda *a, **kw: None  # 証明書は要らない
        try:
            for flag in (False, True):
                work = self.work / str(flag)
                work.mkdir()
                proxy_ab.prepare(work, h2_upstream=flag)
                self.assertEqual((work / "up" / "u" / "1m.bin").exists(), flag)
            self.assertEqual((work / "up" / "u" / "1m.bin").stat().st_size, 1 << 20)
        finally:
            proxy_ab.subprocess.run = real

    def test_config_only_adds_the_upstreams_and_routes(self):
        plain, with_flag = self.config(), self.config(h2_upstream=True)
        self.assertNotIn("use_h2c", plain)
        rest = with_flag
        for name, prefix, port, _ in proxy_ab.H2_UPSTREAMS:
            upstream = (f'\n[upstreams."{name}"]\nalgorithm = "round_robin"\n'
                        f'servers = [{{ url = "http://127.0.0.1:{port}/", use_h2c = true }}]\n')
            route = (f'\n[[route]]\n[route.conditions]\npath = "/{prefix}/*"\n[route.action]\ntype = "Proxy"\n'
                     f'upstream = "{name}"\n[route.security]\nallowed_methods = ["HEAD", "GET"]\n')
            for block in (upstream, route):
                self.assertEqual(rest.count(block), 1, block)
                rest = rest.replace(block, "")
        self.assertEqual(rest, plain)

    def test_nginx_without_the_flag_has_one_server(self):
        text = self.nginx()
        self.assertEqual(text.count("server {"), 1)
        self.assertNotIn("http2", text)
        self.assertNotIn("abprobe", text)
        self.assertTrue(text.endswith(f"        root {self.work}/up;\n    }}\n}}\n"))

    def test_nginx_http2_directive_follows_the_version(self):
        plain = self.nginx()
        new = self.nginx(h2_version=(1, 25, 1))
        old = self.nginx(h2_version=(1, 25, 0))
        for text in (new, old):
            self.assertTrue(text.startswith(plain[:-2]))  # HTTP/1.1 の上流はそのまま
            self.assertEqual(text.count("server {"), 4)
            self.assertEqual(text.count("http2_chunk_size"), 2)
            self.assertIn("http2_chunk_size 4k;", text)
            self.assertIn("http2_chunk_size 512;", text)
            self.assertEqual(text.count("abprobe if=$http_x_veil_ab_probe;"), 3)
        self.assertEqual(new.count("http2 on;"), 3)
        self.assertNotIn("reuseport http2;", new)
        self.assertEqual(old.count("reuseport http2;"), 3)
        self.assertNotIn("http2 on;", old)

    def test_nginx_version(self):
        self.assertEqual(proxy_ab.parse_nginx_version("nginx version: nginx/1.24.0 (Ubuntu)\n"), (1, 24, 0))
        self.assertEqual(proxy_ab.parse_nginx_version("nginx version: openresty/1.27.1.2\n"), (1, 27, 1))
        with self.assertRaises(SystemExit):
            proxy_ab.parse_nginx_version("command not found")

    def test_probe_log_lines(self):
        self.assertIsNone(proxy_ab.check_probe(["HTTP/2.0 18083 200"], 18083))
        self.assertIsNotNone(proxy_ab.check_probe([], 18083))
        self.assertIsNotNone(proxy_ab.check_probe(["HTTP/1.1 18083 200"], 18083))
        self.assertIsNotNone(proxy_ab.check_probe(["HTTP/2.0 18082 200"], 18083))
        self.assertIsNotNone(proxy_ab.check_probe(["HTTP/2.0 18083 404"], 18083))


class StaticSizesTest(unittest.TestCase):
    """F-412: `--static` の大きさ別の行とルート（付けなければ構成も場合の一覧も前と同じ）。"""

    def config(self, **kw):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "veil.toml"
            proxy_ab.write_config(path, Path(d), 8, False, True, None, **kw)
            return path.read_text()

    def names(self, **kw):
        return [n for n, _, _ in proxy_ab.cases(**kw) if "_static_" in n]

    def test_cases_only_with_the_flag(self):
        self.assertEqual(self.names(), [])
        sizes = ["16k", "64k", "100k", "500k", "1m", "4m"]
        want = [f"{p}_static_{s}" for p in ("h2c", "h2") for s in sizes]
        want += ["h1_static_100k", "h1_static_1m", "h3_static_100k", "h3_static_1m", "h3_static_4m"]
        self.assertEqual(self.names(static=True), want)
        self.assertEqual(self.names(static=True, static_cache=True), [n + "_cached" for n in want])

    def test_route_only_with_the_flag(self):
        self.assertNotIn('"/s/*"', self.config())
        text = self.config(static=True)
        s, root = text.index('path = "/s/*"'), text.index('path = "/"\n')
        self.assertLess(s, root)
        self.assertIn("[route.static_file_cache]\nenabled = false", text[s:root])
        self.assertNotIn("[route.compression]", text[s:root])

    def test_static_cache_holds_the_largest_file_even_without_file_caches(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "veil.toml"
            proxy_ab.write_config(path, Path(d), 8, False, False, None, static=True, static_cache_rows=True)
            text = path.read_text()
        route = text[text.index('path = "/s/*"'):text.index('path = "/"\n')]
        self.assertIn("[route.open_file_cache]\nenabled = true", route)
        self.assertIn("[route.static_file_cache]\nenabled = true", route)
        self.assertIn("max_file_size_bytes = 4194304", route)


class H3LargeProxyTest(unittest.TestCase):
    """F-429: HTTP/3 の 1 MiB の中継の行（`h3_proxy_1m`・`h3_tlsup_proxy_1m`）。"""

    def test_rows_and_urls(self):
        plain = {n: u for n, _, u in proxy_ab.cases()}
        self.assertTrue(plain["h3_proxy_1m"].endswith("/p/1m.bin"))
        self.assertNotIn("h3_tlsup_proxy_1m", plain)
        tls = {n: u for n, _, u in proxy_ab.cases(h3_tls_upstream=True)}
        self.assertTrue(tls["h3_tlsup_proxy_1m"].endswith("/ts/1m.bin"))
        for name in ("h3_proxy_1m", "h3_tlsup_proxy_1m"):
            self.assertRegex(name, r"^h3_(tlsup|proxy)_")
            self.assertTrue(proxy_ab.is_proxied(name))


class KernelSideTest(unittest.TestCase):
    """F-413: 核の側の費用の列と集計。"""

    def test_new_columns_are_appended_after_the_old_ones(self):
        self.assertEqual(proxy_ab.COLUMNS[13:], ["stretched", "syscr_per_req", "syscw_per_req", "vcsw_per_req",
                                                 "ivcsw_per_req", "kinsn_per_req", "littles", "cref_per_req", "cmiss_per_req",
                                                 "l1dmiss_per_req", "active", "stuck_with_data"])

    def test_cells(self):
        sw0 = {"1": (10, 1), "2": (5, 0)}
        sw1 = {"1": (30, 2), "3": (4, 1)}  # 2 は区間の中で終わり、3 は作られた
        self.assertEqual(proxy_ab.switch_delta(sw0, sw1), (24, 2))
        self.assertEqual(proxy_ab.kernel_side_cells((10, 20), (30, 60), sw0, sw1, 100, 1100, 10.0),
                         ["2.0000", "4.0000", "2.4000", "0.2000", "100"])
        self.assertEqual(proxy_ab.kernel_side_cells(None, None, None, None, None, None, 10.0), ["-"] * 5)

    def test_read_own_process(self):
        before = proxy_ab.read_syscalls(os.getpid())
        if before is None:
            self.skipTest("/proc/self/io is not readable")
        r, w = os.pipe()
        try:
            for _ in range(100):
                os.write(w, b"x")
                os.read(r, 1)
        finally:
            os.close(r)
            os.close(w)
        after = proxy_ab.read_syscalls(os.getpid())
        self.assertGreaterEqual(after[0] - before[0], 100)
        self.assertGreaterEqual(after[1] - before[1], 100)
        switches = proxy_ab.read_switches(os.getpid())
        self.assertIn(str(os.getpid()), switches)

    def test_missing_process_is_noted_once(self):
        proxy_ab._noted_proc.clear()
        buf = io.StringIO()
        with contextlib.redirect_stderr(buf):
            for _ in range(2):
                self.assertIsNone(proxy_ab.read_syscalls(2 ** 22 + 12345))
                self.assertIsNone(proxy_ab.read_switches(2 ** 22 + 12345))
        self.assertEqual(buf.getvalue().count("note:"), 2)

    def test_summary_tables(self):
        rows = [row(1, "base", syscr_per_req="2.0", syscw_per_req="0", vcsw_per_req="0.5"),
                row(1, "new", syscr_per_req="3.0", syscw_per_req="1", vcsw_per_req="0.5")]
        out = run(tsv(rows))
        self.assertIn("read-family syscalls (syscr) per request", out)
        self.assertIn("1.5000", out)
        self.assertIn("voluntary context switches per request", out)
        self.assertNotIn("kernel-side instructions", out)  # 値の無い列は表ごと出さない
        line = [x for x in out.split("(syscw)")[1].splitlines() if x.startswith("c1")][0]
        self.assertEqual(line.split()[3:5], ["-", "-"])  # 分母が 0

    def test_summary_kinsn_table(self):
        out = run(tsv([row(1, "base", kinsn_per_req="1000"), row(1, "new", kinsn_per_req="1100")]))
        self.assertIn("kernel-side instructions per request", out)
        self.assertIn("1.1000", out)

    def test_old_tsv_without_the_columns(self):
        out = run(tsv([row(1, "base"), row(1, "new")], columns=proxy_ab.COLUMNS[:14]))
        self.assertIn("base rps", out)
        self.assertNotIn("per request", out)


class LittlesTest(unittest.TestCase):
    """F-414: 流れていた要求の数（リトルの法則）と、その違いの印。"""

    def test_mean_latency_of_each_tool(self):
        wrk = ("  Thread Stats   Avg      Stdev     Max   +/- Stdev\n"
               "    Latency     2.50ms    1.10ms  20.00ms   80.00%\n"
               "  Latency Distribution\n     50%    2.00ms\n")
        self.assertEqual(proxy_ab.mean_latency_us("wrk", wrk), 2500)
        h2 = ("                     min         max         mean         sd        +/- sd\n"
              "time for request:      109us    164.60ms     17.26ms     13.73ms    84.09%\n")
        self.assertAlmostEqual(proxy_ab.mean_latency_us("h2load", h2), 17260)
        longer = ("                     min         max       median        p95         p99         mean         sd        +/- sd\n"
                  "time for request:      1us         9s          2us         3us         4us       5.00ms       1ms    84.09%\n")
        self.assertEqual(proxy_ab.mean_latency_us("h2load-post", longer), 5000)
        h3 = "time for request: min 10us max 2.00ms mean 300us p50 200us p99 1ms\n"
        self.assertEqual(proxy_ab.mean_latency_us("h3load", h3), 300)
        for tool in ("wrk", "h2load", "h3load"):
            self.assertIsNone(proxy_ab.mean_latency_us(tool, "nothing here\n"))
        self.assertIsNone(proxy_ab.mean_latency_us("h3load", "time for request: min 0us max 0us mean 0us p50 0us p99 0us\n"))

    def test_cell(self):
        self.assertEqual(proxy_ab.littles_cell(10000, 12800), "128.0")
        self.assertEqual(proxy_ab.littles_cell(10000, None), "-")
        self.assertEqual(proxy_ab.littles_cell(0.0, 100), "-")

    def test_table_marks_cases_outside_the_range(self):
        rows = [row(1, "base", "same", littles="128"), row(1, "new", "same", littles="120"),
                row(1, "base", "fewer", littles="90"), row(1, "new", "fewer", littles="128"),
                row(1, "base", "none"), row(1, "new", "none")]
        out = run(tsv(rows))
        table = out[out.index("requests in flight (Little"):].split("\n\n")[0]
        lines = {x.split()[0]: x for x in table.splitlines()[2:] if x.strip()}
        self.assertEqual(sorted(lines), ["fewer", "same"])  # 値の無い場合は出さない
        self.assertTrue(lines["fewer"].endswith("!"))
        self.assertIn("1.422", lines["fewer"])
        self.assertFalse(lines["same"].endswith("!"))
        last = out.strip().splitlines()[-1]
        self.assertIn("for fewer;", last)

    def test_one_side_missing_and_old_tsv(self):
        out = run(tsv([row(1, "base", littles="10"), row(1, "new")]))
        line = [x for x in out.split("requests in flight (Little")[1].splitlines() if x.startswith("c1")][0]
        self.assertEqual(line.split()[1:4], ["10.0", "-", "-"])
        self.assertNotIn("warning", out)
        old = run(tsv([row(1, "base"), row(1, "new")], columns=proxy_ab.COLUMNS[:19]))
        self.assertNotIn("in flight", old)


class SyscountTest(unittest.TestCase):
    """F-414: `--count` の共有ファイルの読み方・要求あたりの値・要約の表。"""

    def image(self, rows):
        v = [0] * (proxy_ab.SYSCOUNT_ROWS * proxy_ab.SYSCOUNT_COLS)
        v[0] = len(rows)
        for r, cells in enumerate(rows, 1):
            for name, value in cells.items():
                v[r * proxy_ab.SYSCOUNT_COLS + proxy_ab.SYSCOUNT_NAMES.index(name)] = value
        return struct.pack(f"{len(v)}Q", *v)

    def test_read_sums_the_thread_rows(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "c"
            path.write_bytes(self.image([{"sqe": 5, "recv_calls": 2}, {"sqe": 7, "epoll_ctl_eagain": 1}]))
            got = dict(zip(proxy_ab.SYSCOUNT_NAMES, proxy_ab.read_syscount(path)))
            self.assertEqual((got["sqe"], got["recv_calls"], got["epoll_ctl_eagain"], got["io_uring_enter"]), (12, 2, 1, 0))
            path.write_bytes(b"short")
            self.assertIsNone(proxy_ab.read_syscount(path))
            self.assertIsNone(proxy_ab.read_syscount(Path(d) / "missing"))

    def test_cells_never_report_zero_for_nothing_counted(self):
        n = len(proxy_ab.SYSCOUNT_NAMES)
        self.assertIsNone(proxy_ab.count_cells([1] * n, [1] * n, 100))
        self.assertIsNone(proxy_ab.count_cells(None, [1] * n, 100))
        self.assertIsNone(proxy_ab.count_cells([0] * n, [1] * n, 0))
        cells = proxy_ab.count_cells([0] * n, [50] + [0] * (n - 1), 100)
        self.assertEqual(cells[:2], ["0.5000", "0.0000"])

    def test_library_loaded_looks_at_the_maps(self):
        with open("/proc/self/maps") as f:
            mapped = [x.split()[-1] for x in f if ".so" in x]
        if not mapped:
            self.skipTest("no shared library mapped")
        self.assertTrue(proxy_ab.library_loaded(os.getpid(), mapped[0]))
        self.assertFalse(proxy_ab.library_loaded(os.getpid(), "/nonexistent/syscount.so"))

    def test_summary(self):
        def count_row(target, **kw):
            d = dict({k: "0.0000" for k in proxy_ab.SYSCOUNT_NAMES}, round=1, target=target, case="c1", reqs=100, errors=0)
            d.update(kw)
            return d
        rows = [count_row("base", recv_calls="2.0000", sqe="4.0000"), count_row("new", recv_calls="3.0000", errors=2)]
        out = run(tsv(rows, proxy_ab.COUNT_COLUMNS))
        lines = {x[20:42].strip(): x[42:].split() for x in out.splitlines() if x.startswith("c1")}
        self.assertEqual(lines, {"SQEs": ["4.0000", "0.0000", "0.0000"], "recv calls": ["2.0000", "3.0000", "1.5000"]})
        self.assertIn("c1 (new) had 2 errors", out)
        self.assertNotIn("base rps", out)


class CacheColumnsTest(unittest.TestCase):
    """F-414: キャッシュの列と表。"""

    def test_cells(self):
        before = {"cref": 100, "cmiss": 10}
        after = {"cref": 1100, "cmiss": 30}
        self.assertEqual(proxy_ab.cache_cells(before, after, 10), ["100.0", "2.0", "-"])
        self.assertEqual(proxy_ab.cache_cells(None, None, 10), ["-"] * 3)

    def test_summary_tables(self):
        out = run(tsv([row(1, "base", cmiss_per_req="10"), row(1, "new", cmiss_per_req="12")]))
        self.assertIn("user-space cache misses per request", out)
        self.assertIn("1.2000", out)
        self.assertNotIn("cache references", out)
        old = run(tsv([row(1, "base"), row(1, "new")], columns=proxy_ab.COLUMNS[:20]))
        self.assertNotIn("cache", old)


class ActiveTest(unittest.TestCase):
    """F-414: `ss` の写しの数え方と表。"""

    SS = ("0      0      127.0.0.1:18443   127.0.0.1:50000 cubic bytes_sent:100 bytes_received:7\n"
          "512    0      127.0.0.1:40000   127.0.0.1:18081 cubic bytes_received:9\n")

    def test_parse(self):
        got = proxy_ab.parse_ss(self.SS)
        self.assertEqual(got["127.0.0.1:18443", "127.0.0.1:50000"], (0, 100, 7))
        self.assertEqual(got["127.0.0.1:40000", "127.0.0.1:18081"], (512, 0, 9))

    def test_counts(self):
        first = {"a": (0, 100, 1), "b": (0, 100, 1), "c": (5, 0, 9), "d": (5, 0, 9)}
        second = {"a": (0, 200, 1), "b": (0, 100, 1), "c": (5, 0, 9), "d": (0, 0, 20), "new": (3, 5, 5)}
        self.assertEqual(proxy_ab.moved_count(first, second), 1)
        self.assertEqual(proxy_ab.stuck_count(first, second), 1)

    def test_ports(self):
        ports = {name: proxy_ab.active_ports(name, tool, url)
                 for name, tool, url in proxy_ab.cases(True, True, True, True)}
        self.assertEqual(ports["h1_file_3b"], (18080, None))
        self.assertEqual(ports["h2_proxy_54k"], (18443, 18081))
        self.assertEqual(ports["h1_h2cup4k_54k"], (18080, 18083))
        self.assertEqual(ports["l4tls_proxy_54k"], (18091, 18081))
        self.assertEqual(ports["h3_proxy_post1m"], (None, 18081))
        self.assertEqual(ports["h3_tlsup_post1m"], (None, 18085))
        self.assertEqual(ports["h3_static_1m"], (None, None))

    def test_sampler_averages_the_pairs_and_skips_unknown_ports(self):
        real, gap, at = proxy_ab.snapshot, proxy_ab.SNAPSHOT_GAP, proxy_ab.SNAPSHOT_AT
        sent = iter(range(100))
        proxy_ab.snapshot = lambda f: {"a": (0, next(sent), 0)}
        proxy_ab.SNAPSHOT_GAP, proxy_ab.SNAPSHOT_AT = 0.0, (0.0, 0.0)
        try:
            sampler = proxy_ab.Sampler((18080, None), 1)
            sampler.run(threading.Event())
        finally:
            proxy_ab.snapshot, proxy_ab.SNAPSHOT_GAP, proxy_ab.SNAPSHOT_AT = real, gap, at
        self.assertEqual(sampler.cells(), ["1.0", "-"])

    def test_load_with_sampler_does_not_wait_for_it(self):
        out, raw, elapsed = proxy_ab.run_load([sys.executable, "-c", "print('ok')"], lambda o: o.strip(),
                                              during=lambda stop: stop.wait(30))
        self.assertEqual(out, "ok")
        self.assertLess(elapsed, 20)

    def test_summary_tables(self):
        out = run(tsv([row(1, "base", active="90", stuck_with_data="0"), row(1, "new", active="128", stuck_with_data="0")]))
        self.assertIn("connections whose sent bytes advanced (ss) (median", out)
        self.assertIn("upstream sockets holding unread data", out)
        self.assertIn("1.4222", out)
        self.assertNotIn("advanced", run(tsv([row(1, "base"), row(1, "new")])))


class WarmupTest(unittest.TestCase):
    def args(self, h3load="/opt/h2load"):
        return types.SimpleNamespace(load_cpus="8-13", proxy_load_cpus="12-13", load_threads=6, proxy_load_threads=2,
                                     conns=128, streams=10, h3load=h3load, post_body=Path("/tmp/post.bin"))

    def cmds(self, tool, name="c1", h3load="/opt/h2load"):
        args = self.args(h3load)
        url = "https://127.0.0.1:18443/3b.html"
        return (proxy_ab.warmup_cmd(args, name, tool, url)[0], proxy_ab.load_cmd(args, name, tool, url, 1)[0],
                proxy_ab.load_cmd(args, name, tool, url, 5)[0])

    def test_h2load_warmup_ends_by_request_count(self):
        for tool, n in (("h2load", "25600"), ("h2load-post", "2560"), ("h3load", "25600"), ("h3load-post", "2560")):
            warm, timed, measured = self.cmds(tool)
            self.assertNotIn("-D", warm, tool)
            self.assertEqual(warm[warm.index("-n") + 1], n, tool)
            i = timed.index("-D")
            self.assertEqual(warm, timed[:i] + ["-n", n] + timed[i + 2:], tool)
            # 測る窓の命令は時間で止まるまま
            self.assertEqual(measured[measured.index("-D") + 1], "5", tool)
            self.assertNotIn("-n", measured, tool)

    def test_time_bounded_tools_are_unchanged(self):
        for tool in ("wrk", "h3load"):
            warm, timed, _ = self.cmds(tool, h3load="tools/perf/h3load")
            self.assertEqual(warm, timed, tool)

    def test_warmup_over_the_limit_warns_and_returns(self):
        real_cmd, real_limit = proxy_ab.warmup_cmd, proxy_ab.WARMUP_LIMIT_S
        proxy_ab.warmup_cmd = lambda *a: ([sys.executable, "-c", "import time; time.sleep(30)"], str)
        proxy_ab.WARMUP_LIMIT_S = 0.2
        try:
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                proxy_ab.run_warmup(None, ("c1", "h2load", "u"))
        finally:
            proxy_ab.warmup_cmd, proxy_ab.WARMUP_LIMIT_S = real_cmd, real_limit
        self.assertIn("warmup for c1 did not finish", err.getvalue())


class HeavyRowTest(unittest.TestCase):
    """B-1234: 1 要求が重い行（`_zproxy_1m`）は 1 接続 1 本。ほかの行は `--streams` のまま。"""

    HEAVY = [("h2c_zproxy_1m", "h2load"), ("h2_zproxy_1m", "h2load"), ("h3_zproxy_1m", "h3load"),
             ("h2c_zproxy_1m_br", "h2load"), ("h2c_zproxy_1m_zstd", "h2load"), ("h2c_zproxy_1m_nolen", "h2load")]
    OTHER = [("h2c_zproxy_54k", "h2load"), ("h3_zproxy_3b", "h3load"), ("h2c_h2cup_1m", "h2load"),
             ("h3_proxy_1m", "h3load")]

    def args(self, h3load):
        return types.SimpleNamespace(load_cpus="8-13", proxy_load_cpus="12-13", load_threads=6, proxy_load_threads=2,
                                     conns=128, streams=10, h3load=h3load, post_body=Path("/tmp/post.bin"))

    def test_streams_and_warmup_count(self):
        url = "https://127.0.0.1:18443/zp/1m.html"
        for h3load in ("/opt/h2load", "tools/perf/h3load"):
            args = self.args(h3load)
            for rows, streams, count in ((self.HEAVY, "1", "256"), (self.OTHER, "10", "25600")):
                for name, tool in rows:
                    cmd = proxy_ab.load_cmd(args, name, tool, url, 5)[0]
                    self.assertEqual(cmd[cmd.index("-m") + 1], streams, name)
                    # 先頭の `-c` は taskset のもの
                    self.assertEqual(cmd[cmd.index("-c", cmd.index("-t")) + 1], "128", name)
                    warm = proxy_ab.warmup_cmd(args, name, tool, url)[0]
                    self.assertEqual(warm[warm.index("-m") + 1], streams, name)
                    if "-D" in cmd:
                        self.assertEqual(warm[warm.index("-n") + 1], count, name)
                    else:
                        self.assertNotIn("-n", warm, name)  # `tools/perf/h3load` は時間で止まる

    def test_wrk_rows_are_unchanged(self):
        args, url = self.args(None), "http://127.0.0.1:18080/zp/1m.html"
        for name in ("h1_zproxy_1m", "h1tls_zproxy_1m", "h1_zproxy_1m_nolen"):
            warm = proxy_ab.warmup_cmd(args, name, "wrk", url)[0]
            self.assertEqual(warm, proxy_ab.load_cmd(args, name, "wrk", url, 1)[0], name)
            self.assertEqual(warm[warm.index("-c", warm.index("-t")) + 1], "128", name)
            self.assertNotIn("-m", warm, name)


class WaitClosedTest(unittest.TestCase):
    """止めた後の待ち（時計と `port_open` を差し替えて、実際には待たない）。"""

    def wait(self, open_probes):
        """始めの `open_probes` 回だけ開いている待ち受けで呼び、(戻り値, 眠った秒数の列, 標準エラー) を返す。"""
        now, sleeps, probes = [100.0], [], [0]

        def port_open(addr):
            probes[0] += 1
            return probes[0] <= open_probes

        def sleep(secs):
            sleeps.append(secs)
            now[0] += secs

        real = proxy_ab.port_open, proxy_ab.time
        proxy_ab.port_open = port_open
        proxy_ab.time = types.SimpleNamespace(monotonic=lambda: now[0], sleep=sleep)
        try:
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                closed = proxy_ab.wait_closed("127.0.0.1:18080")
        finally:
            proxy_ab.port_open, proxy_ab.time = real
        return closed, sleeps, err.getvalue()

    def test_returns_at_once_when_closed(self):
        self.assertEqual(self.wait(0), (True, [], ""))

    def test_returns_as_soon_as_it_closes(self):
        closed, sleeps, err = self.wait(3)
        self.assertTrue(closed)
        self.assertEqual(sleeps, [proxy_ab.CLOSE_POLL_S] * 3)
        self.assertEqual(err, "")

    def test_gives_up_at_the_limit(self):
        closed, sleeps, err = self.wait(10 ** 9)
        self.assertFalse(closed)
        self.assertAlmostEqual(sum(sleeps), proxy_ab.CLOSE_LIMIT_S, delta=2 * proxy_ab.CLOSE_POLL_S)
        self.assertIn("127.0.0.1:18080 is still open", err)


class AvgBodyBytesTest(unittest.TestCase):
    H2LOAD = ("requests: 600 total, 600 started, 500 done, 500 succeeded, 0 failed, 0 errored, 0 timeout\n"
              "traffic: 105.20MB (110312000) total, 10.00KB (10240) headers (space savings 90.00%), "
              "104.90MB (110000000) data\n")
    WRK = "  1000 requests in 5.01s, 215.00MB read\nRequests/sec:    199.60\nTransfer/sec:     42.91MB\n"

    def test_h2load(self):
        for tool in ("h2load", "h3load"):
            self.assertEqual(proxy_ab.avg_body_bytes(tool, self.H2LOAD, 500), 220000, tool)

    def test_wrk(self):
        self.assertEqual(proxy_ab.avg_body_bytes("wrk", self.WRK, 1000), round(215 * 1024 * 1024 / 1000))
        self.assertEqual(proxy_ab.avg_body_bytes("wrk", "  2 requests in 1.00s, 300.00B read\n", 2), 150)

    def test_nothing_to_report(self):
        for tool, out, reqs in (("h2load", self.H2LOAD, 0), ("h2load", self.H2LOAD, None), ("wrk", self.WRK, 0),
                                ("h2load", "finished in 5.00s, 1.00 req/s, 2B/s\n", 5), ("wrk", "", 5)):
            self.assertIsNone(proxy_ab.avg_body_bytes(tool, out, reqs), (tool, reqs))


class MeasureTest(unittest.TestCase):
    """`measure` の 1 回（サーバ・負荷の道具は差し替える）: 止めた後に待ち、圧縮の行だけ本文の大きさを出す。"""

    def measure(self, name):
        calls = []
        fakes = {
            "port_open": lambda addr: False,
            "wait_port": lambda *a: None,
            "run_warmup": lambda *a: None,
            "run_load": lambda *a: ((100.0, 0.0, 0, 0, 500), AvgBodyBytesTest.H2LOAD, 5.0),
            "cpu_ticks": lambda pid: (0.0, 0.0),
            "read_syscalls": lambda pid: None,
            "read_switches": lambda pid: None,
            "stop": lambda proc: calls.append("stop"),
            "wait_closed": lambda addr: calls.append(f"wait_closed {addr}"),
            "subprocess": types.SimpleNamespace(Popen=lambda *a, **kw: types.SimpleNamespace(pid=0), DEVNULL=-3),
            "time": types.SimpleNamespace(sleep=lambda secs: None),
            "istat": types.SimpleNamespace(open_counters=lambda pid: None, last_reason="test", CACHE_EVENTS=()),
            "_noted": True,
        }
        real = {k: getattr(proxy_ab, k) for k in fakes}
        args = types.SimpleNamespace(load_cpus="8-13", proxy_load_cpus="12-13", load_threads=6, proxy_load_threads=2,
                                     conns=128, streams=10, h3load=None, post_body=None, server_cpus="0-7",
                                     side_env={}, active=False, duration=5, access_log=None)
        for k, v in fakes.items():
            setattr(proxy_ab, k, v)
        try:
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                proxy_ab.measure(args, "veil", Path("/nonexistent/config.toml"), "new", 1,
                                 (name, "h2load", "http://127.0.0.1:18080/zp/1m.html"),
                                 types.SimpleNamespace(writerow=lambda row: None))
        finally:
            for k, v in real.items():
                setattr(proxy_ab, k, v)
        return calls, err.getvalue()

    def test_waits_after_stop_and_reports_the_size_of_compressed_rows(self):
        calls, err = self.measure("h2c_zproxy_1m")
        self.assertEqual(calls, ["stop", "wait_closed 127.0.0.1:18080"])
        self.assertEqual(err, "note: new h2c_zproxy_1m avg_body_bytes=220000\n")
        self.assertEqual(self.measure("h2c_proxy_54k")[1], "")


if __name__ == "__main__":
    unittest.main()

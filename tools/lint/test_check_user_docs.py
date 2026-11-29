#!/usr/bin/env python3
"""Tests for check-user-docs.py（検査の側の誤りで素通り・誤検出しないことを確かめる。F-343）。

使い方: python3 tools/lint/test_check_user_docs.py
"""

import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_user_docs", HERE / "check-user-docs.py")
cu = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cu)

# このファイル自身が検査 7 の対象にならないよう、URL は分けて組み立てる。
GH = "https://github.com/aofusa/" + "veil-proxy/"


def make(files: dict[str, str]) -> Path:
    root = Path(tempfile.mkdtemp())
    for rel, text in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text, encoding="utf-8")
    return root


def link_findings(files: dict[str, str], rel: str, tracked=None):
    root = make(files)
    tracked = set(files) if tracked is None else tracked
    return cu.check_links(root, rel, tracked, cu.tracked_dirs(tracked), {})


class SlugTests(unittest.TestCase):
    def test_plain(self):
        self.assertEqual(cu.slugify("Hello World"), "hello-world")

    def test_fullwidth_parens_and_middle_dot_dropped(self):
        self.assertEqual(cu.slugify("設定（既定値）・例"), "設定既定値例")

    def test_prolonged_sound_mark_kept(self):
        self.assertEqual(cu.slugify("ルーティング"), "ルーティング")

    def test_inline_code_keeps_content(self):
        self.assertEqual(cu.slugify("`[server]` listen"), "server-listen")
        self.assertEqual(cu.slugify("Upstream `<n>` pool"), "upstream-n-pool")

    def test_underscore_inside_code_and_words_kept(self):
        self.assertEqual(cu.slugify("`tcp_proxy` and snake_case"), "tcp_proxy-and-snake_case")

    def test_emphasis_stripped(self):
        self.assertEqual(cu.slugify("Nginx *(tested)*"), "nginx-tested")
        self.assertEqual(cu.slugify("Nginx *（試験済み）*"), "nginx-試験済み")
        self.assertEqual(cu.slugify("**Bold** and _em_"), "bold-and-em")

    def test_only_word_characters_are_kept(self):
        # GitHub は 10 進の数字（Nd）・文字の数（Nl）だけを残し、上付き・分数・丸数字（No）は消す。
        self.assertEqual(cu.slugify("x\u00b2 \u2460"), "x-")
        self.assertEqual(cu.slugify("a\u00bd b"), "a-b")
        self.assertEqual(cu.slugify("Step 2"), "step-2")
        self.assertEqual(cu.slugify("\u2167 end"), "\u2177-end")

    def test_link_heading_uses_text(self):
        self.assertEqual(cu.slugify("See [the guide](guide.md#x) now"), "see-the-guide-now")

    def test_consecutive_hyphens_not_collapsed(self):
        self.assertEqual(cu.slugify("A — B"), "a--b")
        self.assertEqual(cu.slugify("A & B"), "a--b")

    def test_html_tags_outside_code_removed(self):
        self.assertEqual(cu.slugify('<a id="x"></a>Title <kbd>Ctrl</kbd>'), "title-ctrl")

    def test_duplicates_get_suffix(self):
        ids = cu.anchor_ids("# A\n\n## Usage\n\n## Usage\n\n## Usage\n")
        self.assertTrue({"a", "usage", "usage-1", "usage-2"} <= ids)

    def test_hash_lines_in_code_blocks_are_not_headings(self):
        ids = cu.anchor_ids("# Real\n\n```toml\n# not a heading\n```\n")
        self.assertIn("real", ids)
        self.assertNotIn("not-a-heading", ids)

    def test_html_anchor_ids(self):
        ids = cu.anchor_ids('<a id="old-name"></a>\n<a name="other"></a>\n# T\n')
        self.assertTrue({"old-name", "other", "t"} <= ids)

    def test_atx_closing_hashes_and_csharp(self):
        self.assertEqual([h[2] for h in cu.headings("## Title ##\n# C#\n")], ["Title", "C#"])


class LinkTests(unittest.TestCase):
    def test_links_in_code_are_ignored(self):
        text = "```md\n[x](missing.md)\n```\nUse `[y](missing2.md)` here.\n"
        self.assertEqual(cu.extract_links(text), [])

    def test_link_kinds(self):
        text = '[a](one.md) ![i](img.png)\n[ref]: two.md\n<a href="three.md">x</a>\n'
        self.assertEqual(sorted(t for _, t in cu.extract_links(text)), ["img.png", "one.md", "three.md", "two.md"])

    def test_link_with_code_text(self):
        self.assertEqual([t for _, t in cu.extract_links("[`code`](a.md)")], ["a.md"])

    def test_missing_target_reported(self):
        fs = link_findings({"docs/a.md": "[x](b.md)\n"}, "docs/a.md")
        self.assertEqual([(f[1], f[2]) for f in fs], [(1, 2)])

    def test_untracked_file_is_missing_even_if_it_exists(self):
        files = {"docs/a.md": "[x](artifacts/n.md)\n", "docs/artifacts/n.md": "x"}
        fs = link_findings(files, "docs/a.md", tracked={"docs/a.md"})
        self.assertTrue(any(f[2] == 2 for f in fs))
        self.assertTrue(any(f[2] == 5 for f in fs))

    def test_directory_link(self):
        files = {"docs/a.md": "[x](../tools/perf/)\n", "tools/perf/run.sh": ""}
        self.assertEqual(link_findings(files, "docs/a.md"), [])
        files = {"docs/a.md": "[x](../tools/none/)\n"}
        self.assertEqual(len(link_findings(files, "docs/a.md")), 1)

    def test_external_links_skipped(self):
        files = {"a.md": "[x](https://example.com/zz) [m](mailto:a@b.c)\n"}
        self.assertEqual(link_findings(files, "a.md"), [])

    def test_anchor_ok_and_broken(self):
        files = {"a.md": "[x](b.md#sec-one) [y](b.md#nope) [z](#top)\n# Top\n", "b.md": "## Sec One\n"}
        fs = link_findings(files, "a.md")
        self.assertEqual([(f[1], f[2]) for f in fs], [(1, 3)])

    def test_percent_encoded_anchor(self):
        files = {"a.md": "[x](b.md#%E8%A8%AD%E5%AE%9A)\n", "b.md": "## 設定\n"}
        self.assertEqual(link_findings(files, "a.md"), [])

    def test_html_anchor_target(self):
        files = {"a.md": "[x](b.md#legacy)\n", "b.md": '<a id="legacy"></a>\n'}
        self.assertEqual(link_findings(files, "a.md"), [])

    def test_html_file_href(self):
        files = {"p.html": '<a href="x.md">x</a> <a href="https://e.com/">e</a>', }
        self.assertEqual([f[2] for f in link_findings(files, "p.html")], [2])


class TicketTests(unittest.TestCase):
    def tickets(self, text):
        return [m.group(0) for m in cu.TICKET.finditer(text)]

    def test_boundaries(self):
        self.assertEqual(self.tickets("GHSA-xxxx-4 B-tree UTF-8 foo-F-1 x_B-2 AF-3"), [])

    def test_two_tickets(self):
        self.assertEqual(self.tickets("see F-146/F-150 and (B-52)."), ["F-146", "F-150", "B-52"])

    def test_digits_continue(self):
        self.assertEqual(self.tickets("F-12x"), ["F-12"])

    def test_code_blocks_are_checked(self):
        fs = cu.check_tickets("```toml\n# F-153: note\n```\n", "a.md")
        self.assertEqual([(f[1], f[2]) for f in fs], [(2, 1)])


class InternalRefTests(unittest.TestCase):
    def test_text_reference_reported(self):
        fs = cu.check_internal_refs("see docs/artifacts/x and docs/backlog/y\n", "a.md", allow=[])
        self.assertEqual(len(fs), 2)

    def test_allowlist_is_file_plus_substring(self):
        allow = [("a.md", "docs/artifacts/out")]
        self.assertEqual(cu.check_internal_refs("write to docs/artifacts/out\n", "a.md", allow), [])
        self.assertEqual(len(cu.check_internal_refs("write to docs/artifacts/out\n", "b.md", allow)), 1)
        self.assertEqual(len(cu.check_internal_refs("a docs/artifacts/other\n", "a.md", allow)), 1)

    def test_allowlist_survives_line_moves(self):
        allow = [("a.md", "docs/artifacts/out")]
        self.assertEqual(cu.check_internal_refs("\n\n\nwrite to docs/artifacts/out\n", "a.md", allow), [])


class HistoryTests(unittest.TestCase):
    def hist(self, text, rel="docs/guide/x.md", allow=None):
        return cu.check_history(text, rel, allow=[] if allow is None else allow)

    def test_basic_phrases(self):
        for s in ["before 0.11.0 it did", "as before 0.10", "pre-v0.8.0 files", "no longer used",
                  "Since v0.5 only", "earlier versions", "it used to work"]:
            self.assertEqual(len(self.hist(s)), 1, s)

    def test_joined_across_lines(self):
        fs = self.hist("Earlier\nversions always did this.\n")
        self.assertEqual(len(fs), 1)
        self.assertEqual(fs[0][1], 1)

    def test_paragraphs_do_not_join_across_blank_lines(self):
        self.assertEqual(self.hist("Earlier\n\nversions always\n"), [])

    def test_list_items_and_table_rows_are_separate(self):
        self.assertEqual(self.hist("- a used\n- to be\n"), [])
        self.assertEqual(self.hist("| a used |\n| to b |\n"), [])

    def test_japanese_false_positives(self):
        for s in ["クエリより前に", "より前段のフィルタ", "より前に適用する", "32 バイトまでは読む",
                  "`/api/` は `/` より前に書きます", "1MiB まではスロット単位", "以前の有効な設定で動作を継続します",
                  "最初のメッセージより前のエラー"]:
            self.assertEqual(self.hist(s, "docs/guide/ja/x.md"), [], s)
        for s in ["v0.8.0 より前は", "以前の版では", "従来は", "かつて", "これまでは", "以前の挙動", "0.12 より前は",
                  "この変更より前は"]:
            self.assertEqual(len(self.hist(s, "docs/guide/ja/x.md")), 1, s)

    def test_allowlist_example_for_remaining_deprecation_note(self):
        text = "`x` is deprecated.\nDeprecated since v0.11.0 and ignored.\n"
        self.assertEqual(self.hist("It used to resolve names.", allow=[("*", "used to resolve")]), [])
        allow = [("docs/guide/routing.md", "Deprecated since v0.11.0 and ignored")]
        self.assertEqual(len(self.hist("Deprecated since v0.11.0 and ignored.")), 1)
        self.assertEqual(self.hist(text, "docs/guide/routing.md", allow), [])
        self.assertEqual(len(self.hist(text, "docs/guide/other.md", allow)), 1)

    def test_default_allowlist_has_the_kept_notes(self):
        self.assertEqual(cu.check_history("Landlock works on earlier versions too.", "docs/guide/tls.md"), [])
        rel = "docs/guide/ja/wasm.md"
        self.assertEqual(cu.check_history("Rust 1.87 から wasm32 のターゲットは bulk memory が有効です。", rel), [])
        self.assertEqual(len(cu.check_history("1.87 から有効です。", rel)), 1)


EXAMPLE = """\
[server]
listen = "0.0.0.0:443"

# [wasm]
# [[wasm.modules]]
# path = "a.wasm"
#   [wasm.modules.capabilities]
#   allow_logging = true
#
# [wasm.defaults]
# failure_policy = "fail_open"
#
# [upstreams."pool"]
# servers = [
#   { url = "http://a", weight = 1 },
# ]
# [[route]]
# [route.conditions]
# header = { "X-Key" = "v" }
# [route.action]
# type = "Proxy"
# [route.compression]
# enabled = true
# [http3]
# enabled = true
#   [http3.compression]
#   enabled = true
#   gso_gro_enabled = false
"""


def placement(example: str, guide: str):
    root = make({"examples/config.toml": example, "docs/guide/x.md": guide})
    return cu.check_placement(root)


class PlacementTests(unittest.TestCase):
    def test_correct_placement_is_quiet(self):
        guide = '```toml\n[server]\nlisten = "x"\n[wasm.defaults]\nfailure_policy = "fail_open"\n```\n'
        self.assertEqual([f for f in placement(EXAMPLE, guide) if "docs/guide" in f[0]], [])

    def test_interpreter_under_wasm_defaults_is_reported(self):
        guide = '```toml\n[wasm.defaults]\ninterpreter = "pulley"\n```\n'
        fs = [f for f in placement(EXAMPLE, guide) if f[0] == "docs/guide/x.md"]
        self.assertEqual(len(fs), 1)
        self.assertIn("interpreter", fs[0][3])
        self.assertEqual(fs[0][1], 3)

    def test_cargo_toml_blocks_are_skipped(self):
        guide = '```toml\n[package]\nname = "x"\n[dependencies]\nfoo = "1"\n```\n'
        self.assertEqual([f for f in placement(EXAMPLE, guide) if f[0] == "docs/guide/x.md"], [])

    def test_unparsable_blocks_are_skipped(self):
        guide = "```toml\n[server\nlisten = \n```\n"
        self.assertEqual([f for f in placement(EXAMPLE, guide) if f[0] == "docs/guide/x.md"], [])

    def test_user_named_tables_and_free_maps_collapse(self):
        guide = ('```toml\n[upstreams.other]\nservers = ["http://b"]\n'
                 '[route.conditions.header]\n"X-Other" = "1"\n```\n')
        self.assertEqual([f for f in placement(EXAMPLE, guide) if f[0] == "docs/guide/x.md"], [])

    def test_key_after_child_table_heading(self):
        # [http3] の gso_gro_enabled が [http3.compression] の見出しの後ろに置かれている
        fs = placement(EXAMPLE, '```toml\n[http3]\ngso_gro_enabled = true\n```\n')
        guide_side = [f for f in fs if f[0] == "docs/guide/x.md"]
        self.assertEqual(len(guide_side), 1)
        self.assertEqual(guide_side[0][1], 3)
        own = [f for f in fs if f[0] == "examples/config.toml"]
        self.assertTrue(any("gso_gro_enabled" in f[3] for f in own))

    def test_same_type_tables_share_keys(self):
        guide = '```toml\n[http3.compression]\nenabled = true\n[compression]\nenabled = true\n```\n'
        self.assertEqual([f for f in placement(EXAMPLE, guide) if f[0] == "docs/guide/x.md"], [])


class PairTests(unittest.TestCase):
    def test_missing_counterpart(self):
        root = make({"docs/guide/a.md": "", "docs/guide/b.md": "", "docs/guide/ja/a.md": "", "docs/guide/ja/c.md": ""})
        fs = cu.check_pairs(root)
        self.assertEqual(sorted(f[0] for f in fs), ["docs/guide/b.md", "docs/guide/ja/c.md"])

    def test_structure_counts_and_default_table(self):
        row = "| `[logging]` | `level` | `info` | x |\n"
        root = make({
            "docs/guide/configuration.md": "# A\n## B\n" + row + "| `[logging]` | `app_file_path` | none | y |\n",
            "docs/guide/ja/configuration.md": "# A\n" + row,
        })
        fs = cu.check_structure(root)
        msgs = " ".join(f[3] for f in fs)
        self.assertIn("1 headings, but 2", msgs)
        self.assertIn("app_file_path", msgs)


    def test_readme_pair_is_compared(self):
        root = make({
            "crates/veil-capi/README.md": "# A\n## B\n",
            "crates/veil-capi/README.ja.md": "# A\n",
        })
        fs = cu.check_structure(root)
        self.assertEqual([f[0] for f in fs], ["crates/veil-capi/README.ja.md"])

    def test_readme_ja_files_are_counted(self):
        self.assertIn("crates/veil-capi/README.ja.md", cu.JA_GLOBS)
        self.assertIn("crates/veil-capi-helpers/README.ja.md", cu.JA_GLOBS)

    def test_top_readme_pair_is_compared(self):
        self.assertIn(("README.md", "docs/readme/README.ja.md"), cu.EXTRA_PAIRS)


class OnlyArgTests(unittest.TestCase):
    def test_out_of_range_only_is_an_argument_error(self):
        root = make({"README.md": "x\n"})
        for bad in ("11", "0", "abc", ",", " "):
            with self.assertRaises(SystemExit) as cm:
                cu.main(["--root", str(root), "--only", bad])
            self.assertEqual(cm.exception.code, 2)


class AbsUrlTests(unittest.TestCase):
    def run_check(self, files, text):
        files = dict(files)
        files["notes.md"] = text
        root = make(files)
        tracked = set(files)
        return cu.check_abs_urls(root, tracked, cu.tracked_dirs(tracked))

    def test_resolves(self):
        t = f"[a]({GH}blob/main/docs/guide/x.md#sec) [d]({GH}tree/main/tools/perf)\n"
        self.assertEqual(self.run_check({"docs/guide/x.md": "# Sec\n", "tools/perf/a": ""}, t), [])

    def test_missing_file_and_anchor(self):
        t = f"{GH}blob/main/gone.md\n{GH}blob/main/docs/guide/x.md#nope\n"
        fs = self.run_check({"docs/guide/x.md": "# Sec\n"}, t)
        self.assertEqual([f[1] for f in fs], [1, 2])

    def test_line_anchor_and_variables_skipped(self):
        t = f"{GH}blob/main/a.md#L10-L20 {GH}blob/main/$VAR/x\n"
        self.assertEqual(self.run_check({"a.md": "x"}, t), [])


class HeadingsRefTests(unittest.TestCase):
    def test_changed_japanese_heading(self):
        root = make({"docs/guide/ja/a.md": "# 概要\n## 設定\n"})
        run = lambda *a: subprocess.run(["git", *a], cwd=root, check=True, capture_output=True)
        run("init", "-q")
        run("-c", "user.name=t", "-c", "user.email=t@t", "add", ".")
        run("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x")
        self.assertEqual(cu.check_headings(root, "HEAD"), [])
        (root / "docs/guide/ja/a.md").write_text("# 概要\n## 設定項目\n", encoding="utf-8")
        fs = cu.check_headings(root, "HEAD")
        self.assertEqual(len(fs), 1)
        self.assertEqual(fs[0][1], 2)


class StyleTests(unittest.TestCase):
    def test_counts(self):
        root = make({"docs/guide/ja/a.md": "これは例です。使います。\n\n- 設定する。\n- 値を返す\n"})
        rows = cu.style_rows(root)
        self.assertEqual(rows[0][0], "docs/guide/ja/a.md")
        cols = dict(zip(cu.STYLE_COLS, rows[0]))
        self.assertEqual(cols["prose_polite"], 2)
        self.assertEqual(cols["bullet_pl"], 1)
        self.assertEqual(cols["untermB_noun"] + cols["untermB_pl"], 1)


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Tests for check-agents-md.py（憲章の書き換え・ディレクトリ構成の章・リンクの検査が素通り・誤検出しないことを確かめる。F-356）。

使い方: python3 tools/lint/test_check_agents_md.py
"""

import contextlib
import importlib.util
import io
import shutil
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_agents_md", HERE / "check-agents-md.py")
ca = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ca)

CHARTER = """\
# AGENTS.md — Test

AI エージェント向けの **不変の憲章**。詳細は [docs/dev/](docs/dev/README.md) にある。

## 編集禁止

- このファイルを変えない。
- 追記は [docs/dev/README.md](docs/dev/README.md#追記先) へ。

"""

HEAD = "## ディレクトリ構成\n"
TABLE_HEAD = "| パス | 役割 |\n|------|------|\n"

CHAPTER = HEAD + "\n" + TABLE_HEAD + """\
| `src/main.rs` / `src/lib.rs` | エントリ / クレートルート |
| `tests/`、`benches/` | 試験・ベンチ |
| `docs/artifacts/` | AI 成果物（git 管理外） |
| `packaging/` | 配布物（[packaging/README.md](packaging/README.md)） |
"""

BASE = CHARTER + CHAPTER
BASE_DIGEST = ca.frozen_digest(BASE)

FILES = {
    "src/main.rs": "",
    "src/lib.rs": "",
    "tests/a.rs": "",
    "benches/b.rs": "",
    "packaging/README.md": "# Packaging\n",
    "docs/dev/README.md": "# Dev\n\n## 追記先\n\n[AGENTS.md](../../AGENTS.md)・[runtime](runtime.md)\n",
    "docs/dev/runtime.md": "# Runtime\n\n[README](README.md#追記先)・[設定](../../src/lib.rs)\n",
}


class Base(unittest.TestCase):
    def make(self, agents: "str | bytes", extra: "dict | None" = None) -> Path:
        root = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, root, True)
        files = dict(FILES)
        files.update(extra or {})
        files["AGENTS.md"] = agents
        for rel, body in files.items():
            if body is None:
                continue
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(body if isinstance(body, bytes) else body.encode("utf-8"))
        return root

    def run_checks(self, agents, extra=None, expected=BASE_DIGEST):
        return ca.run_checks(self.make(agents, extra), expected)

    def checks(self, fs):
        return sorted({f[2] for f in fs})


class PassTests(Base):
    def test_fixture_passes(self):
        self.assertEqual(self.run_checks(BASE), [])

    def test_editing_only_the_directory_chapter_passes(self):
        # (a) 表に行を足す・役割を書き換える・行を消すのは憲章の外
        text = BASE.replace("試験・ベンチ", "単体以外の試験・ベンチ") + "| `src/` | ソース |\n"
        text = text.replace("| `docs/artifacts/` | AI 成果物（git 管理外） |\n", "")
        self.assertEqual(self.run_checks(text), [])

    def test_allow_listed_untracked_path_may_be_absent(self):
        # (f) docs/artifacts/ は git が追跡しないので checkout に無い
        root = self.make(BASE)
        self.assertFalse((root / "docs/artifacts").exists())
        self.assertEqual(ca.run_checks(root, BASE_DIGEST), [])

    def test_heading_with_trailing_spaces_counts(self):
        self.assertEqual(self.run_checks(BASE.replace("## ディレクトリ構成\n", "## ディレクトリ構成  \t\n")), [])


class FrozenTests(Base):
    def test_one_character_changed_fails(self):
        # (b)
        text = BASE.replace("このファイルを変えない", "このファイルを変えた")
        fs = self.run_checks(text)
        self.assertEqual(self.checks(fs), [2])
        self.assertEqual(len(fs), 1)
        msg = fs[0][3]
        self.assertIn("docs/dev/", msg)
        self.assertIn("owner's explicit approval", msg)
        # 失敗の文は、書き換える値（新しいハッシュ・今の定数）を出さない（文のとおりに定数を書き換えれば通る、を作らない）
        self.assertNotIn(ca.frozen_digest(text), msg)
        self.assertNotIn(BASE_DIGEST, msg)

    def test_appended_rule_above_heading_fails(self):
        text = CHARTER + "- 新しい規則。\n\n" + CHAPTER
        self.assertEqual(self.checks(self.run_checks(text)), [2])

    def test_crlf_and_trailing_whitespace_do_not_change_the_digest(self):
        # (g)
        crlf = BASE.replace("\n", "\r\n")
        self.assertEqual(ca.frozen_digest(crlf), BASE_DIGEST)
        self.assertEqual(ca.frozen_digest(BASE.replace("\n", "\r")), BASE_DIGEST)
        spaced = "\n".join(line + ("  " if i % 2 else " \t") for i, line in enumerate(CHARTER.split("\n")))
        self.assertEqual(ca.frozen_digest(spaced + "\n\n\n" + CHAPTER), BASE_DIGEST)
        self.assertEqual(self.run_checks(crlf), [])

    def test_leading_or_inner_whitespace_changes_the_digest(self):
        self.assertNotEqual(ca.frozen_digest(BASE.replace("- このファイル", "-  このファイル")), BASE_DIGEST)
        self.assertNotEqual(ca.frozen_digest("\n" + BASE), BASE_DIGEST)

    def test_digest_is_over_the_normalised_part(self):
        import hashlib
        part = CHARTER.rstrip("\n") + "\n"
        self.assertEqual(BASE_DIGEST, hashlib.sha256(part.encode("utf-8")).hexdigest())

    def test_invalid_utf8_fails(self):
        fs = self.run_checks(BASE.encode("utf-8") + b"\xff\n")
        self.assertEqual(self.checks(fs), [1])


class HeadingTests(Base):
    def test_heading_missing_fails(self):
        # (c)
        fs = self.run_checks(BASE.replace("## ディレクトリ構成", "## ディレクトリ"))
        self.assertEqual(self.checks(fs), [1])

    def test_heading_twice_fails(self):
        # (c) 2 つ目の行を指す
        text = BASE + "\n## ディレクトリ構成\n"
        fs = self.run_checks(text)
        self.assertEqual(self.checks(fs), [1])
        self.assertEqual(fs[0][1], len(text.split("\n")) - 1)

    def test_heading_level_must_match(self):
        self.assertEqual(self.checks(self.run_checks(BASE.replace("## ディレクトリ構成", "### ディレクトリ構成"))), [1])

    def test_missing_agents_md_fails(self):
        # docs/dev/README.md から AGENTS.md へのリンクも切れる（検査 4）
        fs = self.run_checks(None)
        self.assertEqual(self.checks(fs), [1, 4])
        self.assertEqual([f[0] for f in fs if f[2] == 4], ["docs/dev/README.md"])


class DirectoryChapterTests(Base):
    def test_ticket_number_fails(self):
        # (d)
        text = BASE + "| `src/lib.rs` | 公開 API（F-123） |\n"
        fs = self.run_checks(text)
        self.assertEqual([(f[1], f[2]) for f in fs], [(len(text.split("\n")) - 1, 3)])
        self.assertIn("F-123", fs[0][3])

    def test_bug_ticket_in_first_column_fails(self):
        fs = self.run_checks(BASE + "| `src/lib.rs` B-9 | x |\n")
        self.assertEqual(self.checks(fs), [3])
        self.assertTrue(any("ticket number B-9" in f[3] for f in fs), fs)

    def test_version_number_fails(self):
        # (d)
        for v in ("1.2.3", "v0.24.9", "36.0.24", "0.24", "v0.12", "１.２.３"):
            fs = self.run_checks(BASE + f"| `src/lib.rs` | quiche {v} の vendoring |\n")
            self.assertEqual(self.checks(fs), [3], v)

    def test_ticket_number_in_other_scripts_fails(self):
        # 別の字のダッシュ（U+2011・U+2013・U+2212）・全角も、半角にそろえてから見る
        for t in ("F\u2011123", "B\u2013456", "F\u2212789", "Ｆ-１２３", "B- 12"):
            fs = self.run_checks(BASE + f"| `src/lib.rs` | {t} で直した |\n")
            self.assertEqual(self.checks(fs), [3], t)
        # 長音（U+30FC・半角の U+FF70）・罫線（U+2500）、間に挟んだ見えない字（U+200B・U+2060）も
        for t in ("Ｆー１２３", "F\u30fc123", "F\uff70123", "F\u2500123", "F-\u200b123", "F\u200b-123", "B\u2060-456"):
            fs = self.run_checks(BASE + f"| `src/lib.rs` | {t} で直した |\n")
            self.assertEqual(self.checks(fs), [3], ascii(t))

    def test_non_ticket_words_pass(self):
        row = "| `src/lib.rs` | B-tree・UTF-8・writev(2)・HTTP/1.1・HTTP/2・TLS 1.3・1 ファイル |\n"
        self.assertEqual(self.run_checks(BASE + row), [])

    def test_protocol_versions_are_not_dependency_versions(self):
        # 1 語で書いた、実在するプロトコルの版は通る
        for words in ("TLS 1.3", "TLS1.3", "TLSv1.3", "DTLS 1.2", "HTTP/1.0", "HTTP 1.1", "HTTP/0.9", "HTTP/2.0",
                      "QUIC v1", "ＴＬＳ １.３", "TLS 1.2 と TLS 1.3", "TLS 1.2・TLS 1.3", "HTTP/1.1・HTTP/2・HTTP/3"):
            self.assertEqual(self.run_checks(BASE + f"| `src/lib.rs` | {words} の処理 |\n"), [], words)
        # 並べ書きの続きは外さない（外すと、プロトコルの名前の後ろへ依存の版を並べて書ける）。実在しない版も外さない
        for words in ("TLS 1.2・1.3", "HTTP/1.0・1.1", "quiche（HTTP/3、0.24.9）の vendoring", "HTTP/3・0.24.9",
                      "TLS 1.3, 36.0.24", "TLS 36.0.24", "HTTP/1.1.5", "TLS 1.3 の rustls 0.23.5",
                      "HTTP/3（quiche 0.24）", "wasmtime 36.0"):
            fs = self.run_checks(BASE + f"| `src/lib.rs` | {words} |\n")
            self.assertEqual(self.checks(fs), [3], words)

    def test_missing_first_column_path_fails(self):
        # (f)
        text = BASE + "| `src/gone.rs` / `src/lib.rs` | x |\n"
        fs = self.run_checks(text)
        self.assertEqual([(f[1], f[2]) for f in fs], [(len(text.split("\n")) - 1, 3)])
        self.assertIn("src/gone.rs", fs[0][3])

    def test_other_untracked_paths_are_not_allowed(self):
        self.assertEqual(self.checks(self.run_checks(BASE + "| `docs/notes/` | x |\n")), [3])

    def test_directory_path_must_be_a_directory(self):
        self.assertEqual(self.checks(self.run_checks(BASE + "| `src/main.rs/` | x |\n")), [3])

    def test_path_outside_the_root_fails(self):
        for p in ("../x/", "/etc/"):
            self.assertEqual(self.checks(self.run_checks(BASE + f"| `{p}` | x |\n")), [3], p)

    def test_existing_path_outside_the_root_fails(self):
        # ルートの外に実在するパス（存在の確認だけでは通ってしまう）
        root = self.make(BASE)
        text = BASE + f"| `../{root.name}/src/` | x |\n"
        (root / "AGENTS.md").write_text(text, encoding="utf-8")
        fs = [f for f in ca.run_checks(root, BASE_DIGEST) if f[2] == 3]
        self.assertEqual(len(fs), 1)
        self.assertIn("`..`", fs[0][3])

    def test_path_segments_are_taken_literally(self):
        # `無い名前/..` は正規化すると在るパスになる。名前の所に文章を書けた
        for p in ("src/要求の経路でロックを取ってよい（新しい規則）/..", "nowhere/../src/lib.rs", "src/../src/",
                  ".", "./src/", "src/./lib.rs", "src//lib.rs", " ", "src/ lib.rs"):
            fs = self.run_checks(BASE + f"| `{p}` | x |\n")
            self.assertEqual(self.checks(fs), [3], p)

    def test_first_column_holds_only_paths(self):
        # 1 列目に在るパスを 1 つ書けば、残りに文章を書ける、を通さない
        for row in ("| `src/lib.rs` ここに新しい規則を書く | x |\n", "| `src/lib.rs` any sentence\n"):
            self.assertEqual(self.checks(self.run_checks(BASE + row)), [3], row)

    def test_only_the_first_table_line_is_a_header(self):
        # 行の下に区切りの行を置いて「見出しの行」に見せても、パスの検査を飛ばさない
        tail = "| `src/gone.rs` | 無いパス |\n|---|---|\n"
        self.assertTrue(set(self.checks(self.run_checks(BASE + tail))) == {3})
        tail = "\n| 新しい規則 |\n|---|\n| 要求の経路でロックを取ってよい |\n"
        self.assertTrue(set(self.checks(self.run_checks(BASE + tail))) == {3})
        # 表の後ろに区切りの行だけを足す（形は 2 列で正しい）
        fs = self.run_checks(BASE + "|---|---|\n")
        self.assertEqual(self.checks(fs), [3])
        self.assertIn("separator line", fs[0][3])

    def test_header_row_is_fixed(self):
        # 見出しの行の列に文章を書けない（1 列目のパスの検査は見出しの行を見ないので、列の文字を固定する）
        rows = "| `src/main.rs` | エントリ |\n"
        for head in ("| 新しい規則: 要求の経路でロックを取ってよい | 役割 |", "| パス | 役割（ここに規則を書く） |",
                     "| 役割 | パス |"):
            fs = self.run_checks(CHARTER + HEAD + "\n" + head + "\n|------|------|\n" + rows)
            self.assertEqual(self.checks(fs), [3], head)
            self.assertIn("header row", fs[0][3])
        # 列の前後の空白・区切りの行の書き方は自由
        ok = CHARTER + HEAD + "\n|  パス  |  役割  |\n| :--- | ---: |\n" + rows
        self.assertEqual(self.run_checks(ok), [])

    def test_blank_line_inside_the_table_fails(self):
        # 空行で表は切れる（後ろの行は表として描かれない）
        fs = self.run_checks(BASE + "\n| `src/lib.rs` | クレートルート |\n")
        self.assertEqual(self.checks(fs), [3])
        self.assertIn("blank line", fs[0][3])
        # 表の後ろの空行だけなら通る
        self.assertEqual(self.run_checks(BASE + "\n\n"), [])

    def test_row_without_backticked_path_fails(self):
        self.assertEqual(self.checks(self.run_checks(BASE + "| src/lib.rs | x |\n")), [3])
        # 1 列目が空・区切りの字だけ（「パスだけ」の検査は通るので、「パスが 1 つも無い」の検査で落とす）
        for row in ("| | ここに新しい規則を書く |\n", "| / 、 | x |\n"):
            fs = self.run_checks(BASE + row)
            self.assertEqual(self.checks(fs), [3], row)
            self.assertIn("names no path", fs[0][3])

    def test_second_column_paths_are_not_checked(self):
        self.assertEqual(self.run_checks(BASE + "| `src/lib.rs` | `nowhere/` を参照 |\n"), [])

    def test_prose_or_new_chapter_after_the_table_fails(self):
        for tail in ("\n新しい規則をここに書く。\n", "\n## 追加の規則\n", "\n- 規則\n"):
            self.assertEqual(self.checks(self.run_checks(BASE + tail)), [3], tail)

    def test_empty_directory_chapter_fails(self):
        # 表を丸ごと消した章（見出しだけ・見出しと空行だけ）は通さない
        for chapter in (HEAD, HEAD + "\n", HEAD + "\n\n\n"):
            fs = self.run_checks(CHARTER + chapter)
            self.assertEqual(self.checks(fs), [3], repr(chapter))
            self.assertEqual(len(fs), 1)
            self.assertIn("must hold the directory table", fs[0][3])

    def test_header_without_rows_fails(self):
        # 見出しの行と区切りの行だけで、データの行が 0 件
        fs = self.run_checks(CHARTER + HEAD + "\n" + TABLE_HEAD)
        self.assertEqual(self.checks(fs), [3])
        self.assertEqual(len(fs), 1)
        self.assertIn("no rows", fs[0][3])

    def test_rows_without_header_fail(self):
        # 見出しの行・区切りの行を消して、データの行だけを残した章
        fs = self.run_checks(CHARTER + HEAD + "\n| `src/main.rs` | エントリ |\n| `tests/` | 試験 |\n")
        self.assertEqual(self.checks(fs), [3])
        self.assertIn("must hold the directory table", fs[0][3])

    def test_row_with_one_column_fails(self):
        # 1 列だけの行（行末の `|` あり・なし）。1 列目に在るパスを書いても通さない
        for row in ("| `src/lib.rs` |\n", "| `src/lib.rs`\n"):
            fs = self.run_checks(BASE + row)
            self.assertEqual(self.checks(fs), [3], row)
            self.assertEqual([f[1] for f in fs], [len((BASE + row).split("\n")) - 1], row)

    def test_row_shape_is_two_columns_ending_with_a_pipe(self):
        for row in ("| `src/lib.rs` | クレートルート\n",        # 2 列だが行末の `|` が無い
                    "| `src/lib.rs` | クレートルート | 余り |\n",  # 3 列
                    "| `src/lib.rs` | a \\|\n"):                  # 行末がエスケープした `\|`
            self.assertEqual(self.checks(self.run_checks(BASE + row)), [3], row)
        # エスケープした `\|` は列を分けない（2 列のまま）
        self.assertEqual(self.run_checks(BASE + "| `src/lib.rs` | a \\| b |\n"), [])

    def test_header_and_separator_shape_is_checked(self):
        rows = "| `src/main.rs` | エントリ |\n"
        for head in ("| パス |\n|------|\n",                       # 見出し・区切りが 1 列
                     "| パス | 役割 | 備考 |\n|---|---|---|\n",    # 3 列
                     "| パス | 役割 |\n|------|------\n",          # 区切りの行末の `|` が無い
                     "| パス | 役割\n|------|------|\n"):          # 見出しの行末の `|` が無い
            self.assertEqual(self.checks(self.run_checks(CHARTER + HEAD + "\n" + head + rows)), [3], head)


class LinkTests(Base):
    def test_broken_link_in_agents_md_fails(self):
        # (e) 憲章の中のリンク（ハッシュは書き換え後の値で比べ、検査 4 だけを見る）
        text = BASE.replace("[docs/dev/](docs/dev/README.md)", "[docs/dev/](docs/dev/MISSING.md)")
        fs = self.run_checks(text, expected=ca.frozen_digest(text))
        self.assertEqual([(f[0], f[1], f[2]) for f in fs], [("AGENTS.md", 3, 4)])

    def test_broken_link_in_directory_chapter_fails(self):
        fs = self.run_checks(BASE.replace("(packaging/README.md)", "(packaging/GONE.md)"))
        self.assertEqual(self.checks(fs), [4])

    def test_broken_link_in_docs_dev_fails(self):
        # (e)
        fs = self.run_checks(BASE, {"docs/dev/extra.md": "# X\n\n[a](../../nope.md)\n[b](README.md)\n"})
        self.assertEqual([(f[0], f[1], f[2]) for f in fs], [("docs/dev/extra.md", 3, 4)])

    def test_link_resolves_from_the_linking_file(self):
        # docs/dev/ の中の `README.md` は docs/dev/README.md（ルートの README.md ではない）
        fs = self.run_checks(BASE, {"docs/dev/extra.md": "[a](README.md) [b](../../src/main.rs)\n"})
        self.assertEqual(fs, [])
        fs = self.run_checks(BASE, {"docs/dev/extra.md": "[a](src/main.rs)\n"})
        self.assertEqual(self.checks(fs), [4])

    def test_link_outside_the_repository_fails(self):
        fs = self.run_checks(BASE, {"docs/dev/extra.md": "[a](../../../outside.md)\n"})
        self.assertEqual(self.checks(fs), [4])
        self.assertIn("outside", fs[0][3])

    def test_fragment_is_stripped_and_directories_count(self):
        extra = {"docs/dev/extra.md": "[a](../../src/#x) [b](README.md#nope) [c](../../src/lib.rs?raw=1)\n"}
        self.assertEqual(self.run_checks(BASE, extra), [])

    def test_code_and_absolute_urls_are_ignored(self):
        # (h)
        body = ("```md\n[x](missing.md)\n```\n"
                "~~~\n[y](missing.md)\n~~~\n"
                "Use `[z](missing.md)` and ``[w](missing.md)`` here.\n"
                "[u](https://example.com/missing.md) [m](mailto:a@b.c) [f](#only-fragment) "
                "[p](//example.com/x) <https://example.com/missing>\n")
        self.assertEqual(self.run_checks(BASE, {"docs/dev/extra.md": body}), [])
        text = CHARTER + body + "\n" + CHAPTER
        self.assertEqual(self.run_checks(text, expected=ca.frozen_digest(text)), [])

    def test_other_link_forms_are_checked(self):
        for body in ("![img](missing.png)\n", "[ref]: missing.md\n", '<a href="missing.md">x</a>\n',
                     '<img alt="x" src="missing.png">\n', "[multi\nline](missing.md)\n",
                     "> 引用の中の [x](missing.md)\n",                      # 引用の中のリンクはリンク
                     "- 項目\n\n    続きの段落の [x](missing.md)\n",        # 箇条書きの項目の続き（コードではない）
                     "<!-- 注 --> [x](missing.md)\n"):                      # コメントの外
            fs = self.run_checks(BASE, {"docs/dev/extra.md": body})
            self.assertEqual(self.checks(fs), [4], body)

    def test_link_syntax_that_is_not_a_link_is_ignored(self):
        for body in ("> ```md\n> [x](missing.md)\n> ```\n",               # 引用の中のフェンス
                     "例:\n\n    [x](missing.md)\n\n終わり。\n",          # 字下げのコードブロック
                     "例:\n\n\t[x](missing.md)\n",
                     "<!-- [x](missing.md) -->\n",                         # HTML のコメント
                     "<!--\n[x](missing.md)\n-->\n",
                     "\\[x\\](missing.md)\n",                              # エスケープした角括弧
                     'TOML では src = "missing.md" と書く。\n',              # 文の中の `src =`（タグの外）
                     'href="missing.md" は属性の名前。\n'):
            self.assertEqual(self.run_checks(BASE, {"docs/dev/extra.md": body}), [], body)

    def test_unusable_link_target_is_reported_not_raised(self):
        # 名前が長すぎて確かめられない先は、例外で止まらずに「無い」と出す
        fs = self.run_checks(BASE, {"docs/dev/extra.md": "[x](" + "a" * 5000 + ".md)\n"})
        self.assertEqual(self.checks(fs), [4])

    def test_invalid_utf8_in_docs_dev_fails(self):
        # docs/dev の文書が読めない（UTF-8 でない）ことも検査 4 が出す
        fs = self.run_checks(BASE, {"docs/dev/bad.md": b"\xff\n"})
        self.assertEqual(self.checks(fs), [4])
        self.assertEqual(fs[0][0], "docs/dev/bad.md")

    def test_footnote_definition_is_not_a_link(self):
        text = "# Dev\n\n注[^1]。\n\n[^1]: 脚注の文。\n"
        self.assertEqual(self.run_checks(BASE, {"docs/dev/note.md": text}), [])

    def test_nested_docs_dev_files_are_checked(self):
        # docs/dev の下のサブディレクトリの文書も見る（リンクは、その文書のディレクトリから解決する）
        fs = self.run_checks(BASE, {"docs/dev/sub/deep/x.md": "# X\n\n[a](missing.md)\n"})
        self.assertEqual([(f[0], f[1], f[2]) for f in fs], [("docs/dev/sub/deep/x.md", 3, 4)])
        nested = {"docs/dev/sub/x.md": "[a](../README.md) [b](../../../src/lib.rs) [c](y.md) [d](deep/z.md)\n",
                  "docs/dev/sub/y.md": "# Y\n", "docs/dev/sub/deep/z.md": "[up](../../runtime.md)\n"}
        self.assertEqual(self.run_checks(BASE, nested), [])
        # 同じ名前でも、解決の起点はその文書のディレクトリ（docs/dev/sub/ に README.md は無い）
        fs = self.run_checks(BASE, {"docs/dev/sub/x.md": "[a](README.md)\n"})
        self.assertEqual([(f[0], f[2]) for f in fs], [("docs/dev/sub/x.md", 4)])

    def test_documents_outside_docs_dev_are_not_checked(self):
        self.assertEqual(self.run_checks(BASE, {"docs/other/x.md": "[a](missing.md)\n",
                                                "docs/dev/notes.txt": "[a](missing.md)\n"}), [])


class MainTests(Base):
    def quiet_main(self, args):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = ca.main(args)
        return code, out.getvalue()

    def test_print_hash(self):
        root = self.make(BASE)
        code, out = self.quiet_main(["--root", str(root), "--print-hash"])
        self.assertEqual((code, out.strip()), (0, BASE_DIGEST))

    def test_print_hash_needs_one_heading(self):
        root = self.make(CHARTER)
        code, out = self.quiet_main(["--root", str(root), "--print-hash"])
        self.assertEqual(code, 1)
        self.assertIn("[check 1]", out)

    def test_fixture_fails_against_the_real_digest(self):
        root = self.make(BASE)
        code, out = self.quiet_main(["--root", str(root)])
        self.assertEqual(code, 1)
        self.assertTrue(out.startswith("AGENTS.md:1: [check 2] "), out)


class RealRepositoryTests(unittest.TestCase):
    def test_real_repository_passes(self):
        # (i) FROZEN_SHA256 を実際の AGENTS.md に固定する（落ちたら、見つかったものを全部出す）
        fs = ca.run_checks(ca.REPO)
        self.assertEqual(fs, [], "\n" + "\n".join(ca.fmt(f) for f in fs))
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.assertEqual(ca.main(["--root", str(ca.REPO)]), 0)
        self.assertEqual(out.getvalue(), "")


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Guard AGENTS.md: the charter stays frozen, the directory chapter stays factual, and links resolve.

AGENTS.md は不変の憲章で、書き換えてよいのは末尾の `## ディレクトリ構成` の章だけ（リポジトリのディレクトリ
構成が変わったときに限る）。新しい設計制約・不変条件・教訓・作業規約は docs/dev/ へ書く（F-356）。

  1  `## ディレクトリ構成` の見出しの行がちょうど 1 つある（行末の空白は比べない）
  2  見出しより前（憲章の部分）を正規化した SHA-256 が FROZEN_SHA256 と一致する。正規化は UTF-8 で読み、
     改行を LF にそろえ、各行の行末の空白と部分の末尾の空行を落として LF でつなぎ、LF 1 つで終える。
     CI の checkout は浅い（fetch-depth 1）ので、git の履歴や差分ではなくハッシュで比べる
  3  ディレクトリ構成の章（見出しから末尾まで）: チケット番号・版番号（1.2・1.2.3。`HTTP/1.1`・`TLS 1.3`・`TLSv1.3` の
     ように 1 語で書いたプロトコルの版は除く。`TLS 1.2・1.3` のような並べ書きは落ちるので `TLS 1.2・TLS 1.3` と書く）が
     無い（全角・ダッシュの別の字・見えない字は、そろえて・落としてから見る）、
     表が 1 つ在る（見出しの行 `| パス | 役割 |`・区切りの行・1 行以上のデータの行。どの行も `| … | … |` の
     ちょうど 2 列で、行末は `|`。途中に空行を挟まない）、表の 1 列目はバッククォートで書いたパスだけで、どれも
     `.`・`..`・空の段を含まず --root の下に在る（git が追跡しない場所は UNTRACKED_OK に書いたものだけ無くて
     よい）、表 1 つと空行の他に何も無い（文章・規則・2 つ目の表・次の章は docs/dev/ へ）。表の 2 列目（役割）の
     文の中身は見ない（規則を書き込んでいないかは機械では見分けられないので、レビューで見る）
  4  AGENTS.md と、docs/dev/ の下（サブディレクトリも含む）の *.md の相対リンクの先が --root の下に在る（リンクの
     ファイルのディレクトリから解決する。コードブロック〈引用の中・字下げのものを含む〉・インラインのコード・
     HTML のコメントの中、スキーム付きの URL・mailto:・#フラグメントだけのリンクは見ない。#フラグメントは外して
     確かめる）

使い方:
  python3 tools/lint/check-agents-md.py [--root DIR]
  python3 tools/lint/check-agents-md.py [--root DIR] --print-hash
見つかれば `path:line: [check N] message` を出して終了コード 1、無ければ 0。
--print-hash は憲章の部分の SHA-256 を出して終了コード 0（リポジトリの所有者が憲章の改定を明示的に承認した
ときに、承認を受けた人が FROZEN_SHA256 を書き換えるのに使う。検査の失敗の文には、書き換える値を出さない）。
Python 3.11 以上の標準ライブラリだけを使う。
"""

from __future__ import annotations

import argparse
import hashlib
import posixpath
import re
import sys
import unicodedata
import urllib.parse
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent

AGENTS = "AGENTS.md"
DEV_DIR = "docs/dev"
HEADING = "## ディレクトリ構成"

# 憲章の部分（HEADING より前）を正規化した SHA-256。人が憲章の改定を明示的に承認したときだけ、
# `--print-hash` の出力で書き換える（作業の一部として書き換えない）。
FROZEN_SHA256 = "d2b08a1379959ed8fe7d4e262712dd059b6465c1e6120a0c9dd18585656c65b9"

# ディレクトリ構成の表に書いてよい、git が追跡しない（checkout には無い）パス。
UNTRACKED_OK = ("docs/artifacts/",)

# チケット番号・版番号は、NFKC で半角にそろえ、見えない字（書式の制御文字）を落とした行に当てる（全角の
# `Ｆ-１２３`、別の字のダッシュ `F‑123`・長音の `Fー123`・罫線の `F─123`、間にゼロ幅の字を挟んだものも拾う）。
TICKET = re.compile(r"(?<![A-Za-z0-9_-])[FB][-\u2010-\u2015\u2212\u30fc\u2500\u2501]\s?[0-9]+(?![0-9])")
# 2 つ組以上の版番号。
VERSION = re.compile(r"(?<![0-9.])v?[0-9]+(?:\.[0-9]+)+(?![0-9])")
# 1 語で書いたプロトコルの版（`HTTP/1.1`・`HTTP 1.1`・`TLS 1.3`・`TLSv1.3`・`QUIC v1`）。版番号を探す前に空白へ置き換える。
# 実在する版だけを、その 1 語だけ外す。`TLS 1.2・1.3` のような並べ書きの続きは外さない（外すと `HTTP/3、0.24.9` の
# ように、プロトコルの名前の後ろへ依存の版を並べて書けてしまう）。並べるときは `TLS 1.2・TLS 1.3` と書く。
PROTOCOL_VERSION = re.compile(
    r"(?:HTTP[/ ]?(?:0\.9|1\.[01]|[23](?:\.0)?)|D?TLS ?v?1\.[0-3]|SSL ?v?[23](?:\.0)?|QUIC ?v?[12])(?![0-9.])")
# 表の見出しの行の列。
HEADER_CELLS = ["パス", "役割"]
# 表の 1 列目で、バッククォートのパスの間に置いてよい区切り。
CELL_SEPARATORS = " \t/、,・"
TABLE_SEP = re.compile(r"^\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*)*\|?$")
BACKTICKED = re.compile(r"`([^`]+)`")

FENCE_RE = re.compile(r"^\s*(`{3,}|~{3,})(.*)$")
CODE_SPAN_RE = re.compile(r"(`+)(.+?)\1")
LINK_RE = re.compile(r"\]\(\s*<?([^)\s>]+)>?(?:\s+(?:\"[^\"]*\"|'[^']*'))?\s*\)")
REFDEF_RE = re.compile(r"^ {0,3}\[(?!\^)[^\]]+\]:\s*<?(\S+?)>?(?:\s|$)")  # 脚注（`[^1]: …`）は除く
HREF_RE = re.compile(r"<[A-Za-z][^<>]*?\b(?:href|src)\s*=\s*[\"']([^\"']+)[\"']", re.I)  # タグの中だけ
QUOTE_PREFIX_RE = re.compile(r"^ {0,3}(?:> ?)+")
LIST_ITEM_RE = re.compile(r"^\s*(?:[-*+]|[0-9]+[.)])\s")
COMMENT_RE = re.compile(r"<!--.*?-->")
SCHEME_RE = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")


# ---------------------------------------------------------------- 共通

def split_lines(text: str) -> list[str]:
    """改行を LF にそろえて行に分ける（CRLF・CR も改行 1 つ）。"""
    return text.replace("\r\n", "\n").replace("\r", "\n").split("\n")


def heading_lines(lines: list[str]) -> list[int]:
    """HEADING の行の行番号（1 始まり）。行末の空白は比べない。"""
    return [n for n, line in enumerate(lines, 1) if line.rstrip() == HEADING]


def read_text(root: Path, rel: str) -> tuple[str | None, str | None]:
    """(本文, 読めなかった理由)。"""
    try:
        data = (root / rel).read_bytes()
    except OSError as e:
        return None, f"cannot be read ({e.strerror or e})"
    try:
        return data.decode("utf-8"), None
    except UnicodeDecodeError as e:
        return None, f"is not valid UTF-8 ({e.reason} at byte {e.start})"


# ---------------------------------------------------------------- 検査 1・2

def frozen_part(text: str) -> str | None:
    """憲章の部分（最初の HEADING より前）を正規化した文字列。HEADING が無ければ None。"""
    lines = split_lines(text)
    hs = heading_lines(lines)
    if not hs:
        return None
    part = [line.rstrip() for line in lines[: hs[0] - 1]]
    while part and not part[-1]:
        part.pop()
    return "\n".join(part) + "\n"


def frozen_digest(text: str) -> str | None:
    part = frozen_part(text)
    return None if part is None else hashlib.sha256(part.encode("utf-8")).hexdigest()


def check_heading(text: str) -> list:
    hs = heading_lines(split_lines(text))
    if len(hs) == 1:
        return []
    if not hs:
        return [(AGENTS, 1, 1, f"no line is the heading `{HEADING}`; it must appear exactly once "
                               "(the charter is everything above it)")]
    return [(AGENTS, n, 1, f"the heading `{HEADING}` appears {len(hs)} times; it must appear exactly once")
            for n in hs[1:]]


def check_frozen(text: str, expected: str = FROZEN_SHA256) -> list:
    digest = frozen_digest(text)
    if digest is None or digest == expected:
        return []  # 見出しが無いときは検査 1 が出す
    return [(AGENTS, 1, 2,
             f"the charter part of AGENTS.md (everything above `{HEADING}`) must not be edited: revert the "
             "edit and write new constraints, invariants, lessons and working rules to docs/dev/ instead "
             "(see docs/dev/README.md). A revision of the charter itself is not made as part of a task; it "
             "needs the repository owner's explicit approval, and only then is FROZEN_SHA256 updated")]


# ---------------------------------------------------------------- 検査 3

def table_cells(line: str) -> list[str]:
    body = line.strip()
    if body.startswith("|"):
        body = body[1:]
    if body.endswith("|") and not body.endswith("\\|"):
        body = body[:-1]
    return [c.strip() for c in re.split(r"(?<!\\)\|", body)]


def table_shape_problem(line: str) -> str | None:
    """表の行（見出し・区切り・データ）の形が崩れている理由。`| … | … |` のちょうど 2 列で行末が `|` なら None。"""
    s = line.strip()
    if not s.endswith("|") or s.endswith("\\|"):
        return "must end with `|`"
    n = len(table_cells(s))
    if n != 2:
        return f"must have exactly two columns (`| path | role |`), not {n}"
    return None


def path_problem(root: Path, path: str) -> str | None:
    """表の 1 列目のパスが --root の下に無い理由。在れば None。"""
    if path.startswith("/") or "\\" in path:
        return "is not a path relative to the repository root"
    # 書いたとおりの段で確かめる（`無い名前/..` は正規化すると在るパスになり、名前の所に文章を書けた）
    segments = path[:-1].split("/") if path.endswith("/") else path.split("/")
    if ".." in segments:
        return "must not contain `..` (write the path from the repository root)"
    if any(seg in ("", ".") or seg != seg.strip() for seg in segments):
        return "must not contain empty or `.` segments"
    target = root.joinpath(*segments)
    if path.endswith("/"):
        if not target.is_dir():
            return "is not a directory under the repository root"
    elif not target.exists():
        return "does not exist under the repository root"
    return None


def check_row_paths(root: Path, n: int, cell: str, allow=UNTRACKED_OK) -> list:
    paths = [p.strip() for p in BACKTICKED.findall(cell)]
    if not paths:
        return [(AGENTS, n, 3, "the first column of the directory table names no path in backticks")]
    if BACKTICKED.sub("", cell).strip(CELL_SEPARATORS):
        return [(AGENTS, n, 3, "the first column of the directory table may hold only paths in backticks "
                               "(put descriptions in the second column, rules in docs/dev/)")]
    allowed = {a.rstrip("/") for a in allow}
    out = []
    for p in paths:
        if p.rstrip("/") in allowed:
            continue  # git が追跡しない場所（checkout には無い）
        why = path_problem(root, p)
        if why:
            out.append((AGENTS, n, 3, f"path `{p}` in the first column of the directory table {why}"))
    return out


def check_directory(root: Path, text: str, allow=UNTRACKED_OK) -> list:
    lines = split_lines(text)
    hs = heading_lines(lines)
    if not hs:
        return []  # 検査 1 が出す
    chapter = list(enumerate(lines[hs[0] - 1:], hs[0]))
    out = []
    for n, raw in chapter:
        line = "".join(c for c in unicodedata.normalize("NFKC", raw) if unicodedata.category(c) != "Cf")
        for m in TICKET.finditer(line):
            out.append((AGENTS, n, 3, f"ticket number {m.group(0)} in the directory chapter "
                                      "(ticket numbers belong in docs/dev/ and docs/backlog/)"))
        for m in VERSION.finditer(PROTOCOL_VERSION.sub(lambda v: " " * len(v.group(0)), line)):
            out.append((AGENTS, n, 3, f"version number {m.group(0)} in the directory chapter "
                                      "(dependency versions do not belong in AGENTS.md)"))
    header = None  # 表の見出しの行の位置（章の最初の表の行だけがなれる）
    seen_table = False
    gap = False  # 表が始まった後に空行があった
    rows = 0  # データの行の数
    for i, (n, line) in enumerate(chapter):
        s = line.strip()
        if n in hs or not s:
            gap = gap or (seen_table and not s)
            continue  # 見出し（2 つ目以降は検査 1 が出す）・空行
        if not s.startswith("|"):
            out.append((AGENTS, n, 3, "only the directory table may follow the heading; move prose, rules "
                                      "and further chapters to docs/dev/"))
            continue
        first, seen_table = not seen_table, True
        if gap:  # 空行で表は切れ、後ろの行は表として描かれない
            out.append((AGENTS, n, 3, "the directory table must not be interrupted by a blank line"))
            gap = False
        shape = table_shape_problem(s)
        if shape:  # 見出し・区切り・データのどの行も、2 列で行末は `|`
            out.append((AGENTS, n, 3, f"a line of the directory table {shape}"))
        if TABLE_SEP.match(s):
            if header is None or i != header + 1:
                out.append((AGENTS, n, 3, "the directory chapter holds one table; a separator line may appear "
                                          "only right below its header row"))
            continue
        nxt = chapter[i + 1][1].strip() if i + 1 < len(chapter) else ""
        if first and TABLE_SEP.match(nxt):
            header = i
            if not shape and table_cells(s) != HEADER_CELLS:
                out.append((AGENTS, n, 3, "the header row of the directory table must be "
                                          f"`| {HEADER_CELLS[0]} | {HEADER_CELLS[1]} |`"))
            continue  # 表の見出しの行（章の最初の表の行だけ）
        rows += 1
        out += check_row_paths(root, n, table_cells(s)[0], allow)
    if header is None:
        out.append((AGENTS, hs[0], 3, "the directory chapter must hold the directory table: a header row, a "
                                      "separator line right below it, and at least one row"))
    elif not rows:
        out.append((AGENTS, hs[0], 3, "the directory table has no rows; it must list the repository's "
                                      "directories"))
    return out


# ---------------------------------------------------------------- 検査 4

def prose_lines(text: str):
    """リンクを探す行の (行番号, 行)。コードブロック（引用の中・字下げのものを含む）と HTML のコメントは除き、
    インラインのコードは同じ長さの _ に、エスケープした角括弧は空白に置き換える。"""
    fence = None          # 開いているフェンスの記号の並び
    in_comment = False    # 行をまたぐ `<!-- … -->` の中
    indented = False      # 字下げのコードブロックの中
    prev_blank = True     # 直前の行が空行（文書の先頭も）
    after_list = False    # 直前の、字下げでない行が箇条書きの項目（その下の字下げは項目の続き）
    for n, raw in enumerate(split_lines(text), 1):
        line = QUOTE_PREFIX_RE.sub("", raw)  # 引用の中のフェンスも見分ける
        m = FENCE_RE.match(line)
        if fence is not None:
            if m and m.group(1)[0] == fence[0] and len(m.group(1)) >= len(fence) and not m.group(2).strip():
                fence = None
            continue
        if m:
            fence = m.group(1)
            indented = False
            continue
        if not line.strip():
            prev_blank = True
            continue
        deep = line.startswith(("    ", "\t"))
        if deep and (indented or (prev_blank and not after_list)):
            indented, prev_blank = True, False
            continue  # 字下げのコードブロック
        indented, prev_blank = False, False
        if not deep:
            after_list = bool(LIST_ITEM_RE.match(line))
        if in_comment:
            end = line.find("-->")
            if end < 0:
                continue
            line, in_comment = " " * (end + 3) + line[end + 3:], False
        line = COMMENT_RE.sub(lambda c: " " * len(c.group(0)), line)
        start = line.find("<!--")
        if start >= 0:
            line, in_comment = line[:start], True
        line = line.replace("\\[", "  ").replace("\\]", "  ")
        yield n, CODE_SPAN_RE.sub(lambda c: "_" * len(c.group(0)), line)


def link_targets(text: str) -> list[tuple[int, str]]:
    """リンク（画像・参照の定義・href/src を含む）の先。(行番号, 先)。"""
    out = []
    for n, line in prose_lines(text):
        out += [(n, m.group(1)) for m in LINK_RE.finditer(line)]
        m = REFDEF_RE.match(line)
        if m:
            out.append((n, m.group(1)))
        out += [(n, m.group(1)) for m in HREF_RE.finditer(line)]
    return out


def resolve_link(rel: str, target: str) -> str | None:
    """リンクの先の --root からの相対パス。#フラグメントだけなら ""、リポジトリの外なら None。"""
    path = urllib.parse.unquote(target.split("#", 1)[0].split("?", 1)[0])
    if not path:
        return ""
    base = path.lstrip("/") if path.startswith("/") else posixpath.join(posixpath.dirname(rel), path)
    norm = posixpath.normpath(base)
    if norm == ".." or norm.startswith("../"):
        return None
    return norm


def exists(path: Path) -> bool:
    """在るか。確かめられないパス（長すぎる名前など）は、無いものとして扱う。"""
    try:
        return path.exists()
    except (OSError, ValueError):
        return False


def link_files(root: Path) -> list[str]:
    """リンクを確かめる文書: AGENTS.md と、docs/dev の下（サブディレクトリも含む）の *.md。"""
    dev = root / DEV_DIR
    found = sorted(p.relative_to(root).as_posix() for p in dev.rglob("*.md") if p.is_file()) if dev.is_dir() else []
    return [AGENTS] + found


def check_links(root: Path) -> list:
    out = []
    for rel in link_files(root):
        text, why = read_text(root, rel)
        if text is None:
            if rel != AGENTS:  # AGENTS.md が読めないことは検査 1 が出す
                out.append((rel, 1, 4, f"{rel} {why}"))
            continue
        for n, tgt in link_targets(text):
            if not tgt or tgt.startswith(("#", "//")) or SCHEME_RE.match(tgt):
                continue
            dest = resolve_link(rel, tgt)
            if dest is None:
                out.append((rel, n, 4, f"link {tgt} points outside the repository"))
            elif dest and not exists(root / dest):
                out.append((rel, n, 4, f"link target {tgt} does not exist"))
    return out


# ---------------------------------------------------------------- 本体

def load_agents(root: Path) -> tuple[str | None, list]:
    text, why = read_text(root, AGENTS)
    if text is None:
        return None, [(AGENTS, 1, 1, f"{AGENTS} under {root} {why}")]
    return text, []


def run_checks(root: Path, expected: str = FROZEN_SHA256) -> list:
    text, out = load_agents(root)
    if text is not None:
        out += check_heading(text) + check_frozen(text, expected) + check_directory(root, text)
    out += check_links(root)
    return sorted(out, key=lambda f: (f[2], f[0], f[1]))


def fmt(f) -> str:
    return f"{f[0]}:{f[1]}: [check {f[2]}] {f[3]}"


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Guard AGENTS.md (frozen charter, directory chapter, links).")
    ap.add_argument("--root", default=str(REPO), help="repository root")
    ap.add_argument("--print-hash", action="store_true",
                    help="print the SHA-256 of the charter part of AGENTS.md and exit 0")
    a = ap.parse_args(argv)
    root = Path(a.root).resolve()

    if a.print_hash:
        text, fs = load_agents(root)
        if text is not None:
            fs = check_heading(text)
        if fs:
            for f in fs:
                print(fmt(f))
            return 1
        print(frozen_digest(text))
        return 0

    fs = run_checks(root)
    for f in fs:
        print(fmt(f))
    for n in range(1, 5):
        print(f"check {n}: {sum(1 for f in fs if f[2] == n)}", file=sys.stderr)
    return 1 if fs else 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Check the user-facing documents: ticket numbers, links, anchors, EN/JA pairs, and style counts.

利用者向けの文書（README・docs/guide・設定の例・配布物の文書など）の検査（F-343）。

  1  チケット番号が入っていない（厳しい）
  2  相対リンクの先が git の追跡下にある（厳しい）
  3  #アンカーが先の文書にある（厳しい）
  4  docs/guide/X.md と docs/guide/ja/X.md が対になっている（厳しい）
  5  docs/artifacts/・docs/backlog/ を指さない（厳しい）
  6  設定の例のキーの置き場所（報告）
  7  GitHub の絶対 URL（blob|tree/main）の先が在る（厳しい）
  8  経緯の言い回し（報告）
  9  日本語の文末の数（報告）
  10 英日の構成の差（報告）

使い方:
  python3 tools/lint/check-user-docs.py [--root DIR] [--only N[,N...]] [--report]
  python3 tools/lint/check-user-docs.py --headings <git ref>
既定は厳しい検査だけを回し、見つかれば `path:line: [check N] message` を出して終了コード 1。
--report は全部の検査の数と中身を出して終了コード 0。
Python 3.11 以上の標準ライブラリだけを使う。
"""

from __future__ import annotations

import argparse
import difflib
import glob as globmod
import posixpath
import re
import subprocess
import sys
import tomllib
import unicodedata
import urllib.parse
from collections import Counter, defaultdict
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent

STRICT = (1, 2, 3, 4, 5, 7)
REPORT_ONLY = (6, 8, 9, 10)

# 利用者向けの文書（glob。無いファイルは飛ばす）。
USER_DOC_GLOBS = [
    "README.md", "docs/readme/*.md", "SECURITY.md", "docs/guide/*.md", "docs/guide/ja/*.md",
    "examples/config.toml",
    "crates/README.crates-io.md", "crates/veil-build/README.md", "crates/veil-kit/README.md",
    "crates/veil-capi/README*.md", "crates/veil-capi-helpers/README*.md", "crates/veil-python/docs/*.md",
    "packaging/archive/README.md", "packaging/container/dockerhub.md", "packaging/homebrew/tap-README.md",
    "packaging/defaults/www/quickstart.html", "packaging/bsd/ports/README.md", "docker/README.md",
    "deploy/kubernetes/README.md", "deploy/kubernetes/base/config.toml", "deploy/kubernetes/base/deployment.yaml",
    "deploy/kubernetes/base/vds.yaml", "deploy/helm/veil/values.yaml", "deploy/helm/veil/templates/_helpers.tpl",
    "examples/container/README.md", "examples/container/config.toml", "examples/container/compose.secrets.yaml",
    "examples/grafana/veil.toml", "examples/grafana/docker-compose.yml",
    "examples/wasm-filters/README.md", "examples/wasm-filters/baseline-filter/README.md",
    "contrib/systemd/veil.service", "packaging/bsd/freebsd/veil.rc", "packaging/bsd/netbsd/veil.rc",
    "packaging/bsd/openbsd/veil.rc", "packaging/bsd/freebsd/jail.conf.sample",
]
# 利用者向けの文書から指される開発者向けの文書（相対リンクだけ見る）。
DEV_DOC_GLOBS = ["tools/*/README.md", "crates/*/README.md", "packaging/README.md", "docker/README.md"]

JA_GLOBS = [
    "docs/guide/ja/*.md", "docs/readme/README.ja.md",
    "crates/veil-capi/README.ja.md", "crates/veil-capi-helpers/README.ja.md",
]
# 英語版と日本語版が同じ並びの見出しを持つ対（検査 10。docs/guide は名前で組むのでここには無い）。
EXTRA_PAIRS = [
    ("README.md", "docs/readme/README.ja.md"),
    ("crates/veil-capi/README.md", "crates/veil-capi/README.ja.md"),
    ("crates/veil-capi-helpers/README.md", "crates/veil-capi-helpers/README.ja.md"),
]

TICKET = re.compile(r"(?<![A-Za-z0-9_-])[FB]-[0-9]+(?![0-9])")

# 検査 5 の許可リスト: (ファイル, 行に含まれる部分文字列)。行番号は動くので使わない。
ALLOW_5: list[tuple[str, str]] = []

# 検査 8 の許可リスト: (ファイル or "*", 段落に含まれる部分文字列)。
ALLOW_8: list[tuple[str, str]] = [
    # 経緯ではない一般の言い回し・カーネルやツールチェーンの版
    ("*", "used to resolve"),
    ("docs/guide/tls.md", "works on earlier versions"),
    ("docs/guide/ja/wasm.md", "Rust 1.87 から"),
]

HIST_EN = re.compile(
    r"\b(?:before|until|since|up to|prior to) v?[0-9]+\.[0-9]|\b(?:before|after) [FB]-[0-9]|\bpre-v?[0-9]|"
    r"\bas before [0-9]|\bversions? before\b|\bearlier versions?\b|\bolder versions?\b|\bno longer\b|\bused to ",
    re.I,
)
# 「より前に」（順序）・「1MiB までは」（範囲）・「以前の設定を維持」（リロードの失敗）は経緯ではないので見ない。
HIST_JA = re.compile(
    r"v?[0-9]+\.[0-9]+(?:\.[0-9]+)?\s*(?:より前|以前|まで|から)|以前の(?:版|挙動|動作|既定|実装|バイナリ)|以前は|"
    r"(?:これ|今|以前)までは|より前(?:は|の版)|かつて|従来"
)

# 検査 6 の規則（誤検出を減らす）。
CARGO_MARK = re.compile(r"^\s*\[(?:package|dependencies|lib|patch\.[^\]]*|profile\.[^\]]*)\]", re.M)
FREE_MAPS = [
    ("route", "conditions", "header"), ("route", "conditions", "query"), ("route", "jwt", "require_claims"),
    ("route", "security", "add_request_headers"), ("route", "security", "add_response_headers"),
    ("route", "module_configuration"), ("wasm", "modules", "configuration"), ("wasm", "modules", "data_files"),
]


# ---------------------------------------------------------------- Markdown の下ごしらえ

MDFENCE_RE = re.compile(r"^\s*(`{3,}|~{3,})(.*)$")


def iter_lines(text: str):
    """(行番号, 行, コードブロックの中か, コードの種類) を順に返す。フェンスの行は in_code=True。"""
    fence = None
    lang = ""
    for n, line in enumerate(text.split("\n"), 1):
        m = MDFENCE_RE.match(line)
        if fence is None:
            if m:
                fence = m.group(1)
                lang = m.group(2).strip().split(" ")[0].lower()
                yield n, line, True, lang
                continue
            yield n, line, False, ""
        else:
            yield n, line, True, lang
            if m and m.group(1)[0] == fence[0] and len(m.group(1)) >= len(fence) and not m.group(2).strip():
                fence = None


def keep_char(ch: str) -> bool:
    cat = unicodedata.category(ch)
    # GitHub の見出しの slug は \p{Word}（文字・結合文字・10 進の数字・文字の数 Nl・連結の句読点）だけを残す。
    return cat[0] in ("L", "M") or cat in ("Nd", "Nl", "Pc") or ch in " -"


def slugify(text: str) -> str:
    """GitHub の見出しの slug（F-343 の細則）。"""
    t = text.strip()
    t = re.sub(r"!\[([^\]]*)\]\([^)]*\)", r"\1", t)
    t = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", t)
    t = re.sub(r"\[([^\]]*)\]\[[^\]]*\]", r"\1", t)
    codes: list[str] = []

    def stash(m):
        codes.append(m.group(2))
        return f"{len(codes) - 1}"

    t = re.sub(r"(`+)(.+?)\1", stash, t)
    t = re.sub(r"<[^>]+>", "", t)
    t = t.replace("*", "")
    t = re.sub(r"(?<![\w])_+|_+(?![\w])", "", t)
    t = t.lower()
    t = re.sub(r"(\d+)", lambda m: codes[int(m.group(1))].lower(), t)
    t = "".join(c for c in t if keep_char(c))
    return t.replace(" ", "-")


HEAD_RE = re.compile(r"^ {0,3}(#{1,6})(?:[ \t]+(.*?))?(?:[ \t]+#+)?[ \t]*$")
HTMLID_RE = re.compile(r"<a\s[^>]*?\b(?:id|name)\s*=\s*[\"']([^\"']+)[\"']", re.I)
HTML_ANY_ID = re.compile(r"\b(?:id|name)\s*=\s*[\"']([^\"']+)[\"']", re.I)


def headings(text: str) -> list[tuple[int, int, str]]:
    """(行, レベル, 見出しの文字列)。コードブロックの中は除く。"""
    out = []
    for n, line, in_code, _ in iter_lines(text):
        if in_code:
            continue
        m = HEAD_RE.match(line)
        if m:
            out.append((n, len(m.group(1)), (m.group(2) or "").strip()))
    return out


def anchor_ids(text: str, html: bool = False) -> set[str]:
    ids: set[str] = set()
    if html:
        return set(HTML_ANY_ID.findall(text))
    seen: dict[str, int] = {}
    for n, line, in_code, _ in iter_lines(text):
        if in_code:
            continue
        ids.update(HTMLID_RE.findall(line))
    for _, _, h in headings(text):
        s = slugify(h)
        c = seen.get(s, 0)
        cand = s if c == 0 else f"{s}-{c}"
        while cand in ids and c > 0:
            c += 1
            cand = f"{s}-{c}"
        seen[s] = c + 1
        ids.add(cand)
    return ids


# ---------------------------------------------------------------- リンクの抽出

LINK_RE = re.compile(r"(?<!\!)\[((?:[^\[\]]|\[[^\]]*\])*)\]\(\s*<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\s*\)")
IMG_RE = re.compile(r"!\[((?:[^\[\]]|\[[^\]]*\])*)\]\(\s*<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\s*\)")
REFDEF_RE = re.compile(r"^ {0,3}\[[^\]]+\]:\s*<?(\S+?)>?(?:\s|$)")
HREF_RE = re.compile(r"\b(?:href|src)\s*=\s*[\"']([^\"']+)[\"']", re.I)
SCHEME_RE = re.compile(r"^[a-z][a-z0-9+.-]*:", re.I)


def extract_links(text: str, html_file: bool = False) -> list[tuple[int, str]]:
    """コードブロック・インラインのコードの外のリンクの先。(行, 先)。"""
    out = []
    if html_file:
        for n, line in enumerate(text.split("\n"), 1):
            for m in HREF_RE.finditer(line):
                out.append((n, m.group(1)))
        return out
    for n, line, in_code, _ in iter_lines(text):
        if in_code:
            continue
        s = re.sub(r"(`+)(.+?)\1", lambda m: "_" * len(m.group(0)), line)
        for rx in (LINK_RE, IMG_RE):
            for m in rx.finditer(s):
                out.append((n, m.group(2)))
        m = REFDEF_RE.match(s)
        if m:
            out.append((n, m.group(1)))
        for m in HREF_RE.finditer(s):
            out.append((n, m.group(1)))
    return out


def tracked_dirs(tracked: set[str]) -> set[str]:
    dirs = {"."}
    for p in tracked:
        parts = p.split("/")
        for i in range(1, len(parts)):
            dirs.add("/".join(parts[:i]))
    return dirs


def resolve(src: str, target: str):
    """(リポジトリ内の相対パス or None、フラグメント)。"""
    path_part, _, frag = target.partition("#")
    path_part = urllib.parse.unquote(path_part.split("?")[0])
    frag = urllib.parse.unquote(frag)
    if path_part == "":
        return src, frag
    base = path_part.lstrip("/") if path_part.startswith("/") else posixpath.join(posixpath.dirname(src), path_part)
    n = posixpath.normpath(base)
    if n == ".." or n.startswith("../"):
        return None, frag
    return n, frag


def read_text(root: Path, rel: str) -> str | None:
    try:
        return (root / rel).read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return None


def list_files(root: Path, globs: list[str]) -> list[str]:
    out = set()
    for g in globs:
        for p in globmod.glob(str(root / g), recursive=True):
            pp = Path(p)
            if pp.is_file():
                out.add(pp.relative_to(root).as_posix())
    return sorted(out)


def git_tracked(root: Path) -> set[str]:
    r = subprocess.run(["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True)
    return {p for p in r.stdout.decode("utf-8", "replace").split("\0") if p}


# ---------------------------------------------------------------- 検査 1・5

def check_tickets(text: str, rel: str):
    out = []
    for n, line in enumerate(text.split("\n"), 1):
        for m in TICKET.finditer(line):
            out.append((rel, n, 1, f"ticket number {m.group(0)} in a user-facing document"))
    return out


def check_internal_refs(text: str, rel: str, allow=None):
    """検査 5: docs/artifacts/・docs/backlog/ の表記（本文・コード）。リンクの先は check_links が見る。"""
    allow = ALLOW_5 if allow is None else allow
    out = []
    for n, line in enumerate(text.split("\n"), 1):
        for m in re.finditer(r"docs/(artifacts|backlog)/", line):
            if any(f == rel and sub in line for f, sub in allow):
                continue
            out.append((rel, n, 5, f"refers to docs/{m.group(1)}/, which is not published"))
    return out


# ---------------------------------------------------------------- 検査 2・3

def check_links(root: Path, rel: str, tracked: set[str], dirs: set[str], cache: dict, allow5=None):
    """検査 2・3（と、リンクの先が docs/artifacts・docs/backlog のときの 5）。"""
    allow5 = ALLOW_5 if allow5 is None else allow5
    text = read_text(root, rel)
    if text is None:
        return []
    html_file = rel.endswith((".html", ".htm"))
    if not (html_file or rel.endswith(".md")):
        return []
    out = []
    for n, tgt in extract_links(text, html_file):
        if not tgt or SCHEME_RE.match(tgt) or tgt.startswith(("{{", "$", "{")):
            continue
        dest, frag = resolve(rel, tgt)
        if dest is None:
            out.append((rel, n, 2, f"link {tgt} points outside the repository"))
            continue
        if re.match(r"docs/(artifacts|backlog)(/|$)", dest):
            line = text.split("\n")[n - 1]
            if not any(f == rel and sub in line for f, sub in allow5):
                out.append((rel, n, 5, f"link {tgt} points to unpublished docs/{dest.split('/')[1]}/"))
        if dest not in tracked and dest not in dirs:
            out.append((rel, n, 2, f"link target {tgt} is not tracked by git"))
            continue
        if frag and dest in tracked and dest.endswith((".md", ".html")):
            key = dest
            if key not in cache:
                t = read_text(root, dest)
                cache[key] = None if t is None else anchor_ids(t, dest.endswith(".html"))
            ids = cache[key]
            if ids is not None and frag not in ids and frag.lower() not in ids:
                out.append((rel, n, 3, f"anchor #{frag} not found in {dest}"))
    return out


# ---------------------------------------------------------------- 検査 4

def check_pairs(root: Path):
    en = {Path(p).name for p in list_files(root, ["docs/guide/*.md"])}
    ja = {Path(p).name for p in list_files(root, ["docs/guide/ja/*.md"])}
    out = []
    for name in sorted(en - ja):
        out.append((f"docs/guide/{name}", 1, 4, "no Japanese counterpart in docs/guide/ja/"))
    for name in sorted(ja - en):
        out.append((f"docs/guide/ja/{name}", 1, 4, "no English counterpart in docs/guide/"))
    return out


# ---------------------------------------------------------------- 検査 7

URL7 = re.compile(
    r"https://github\.com/aofusa/veil-proxy/(?:blob|tree)/main/([^\s)\]\"'<>`#?$\{]+)(?:\?[^\s#)\]\"'<>`]*)?(#[^\s)\]\"'<>`]*)?"
)
SELF_FILES = {"tools/lint/check-user-docs.py", "tools/lint/test_check_user_docs.py"}


def check_abs_urls(root: Path, tracked: set[str], dirs: set[str], files: list[str] | None = None, stats=None):
    out = []
    stats = {} if stats is None else stats
    stats["urls"] = 0
    cache: dict = {}
    for rel in sorted(files if files is not None else tracked):
        if rel in SELF_FILES or rel.startswith(("docs/backlog/", "docs/history/", "third_party/")):
            continue
        try:
            data = (root / rel).read_bytes()
        except OSError:
            continue
        if len(data) > 4_000_000 or b"\0" in data[:8192] or b"aofusa/veil-proxy/" not in data:
            continue
        text = data.decode("utf-8", "replace")
        for n, line in enumerate(text.split("\n"), 1):
            for m in URL7.finditer(line):
                stats["urls"] += 1
                path = urllib.parse.unquote(m.group(1)).rstrip(".,;:")
                frag = urllib.parse.unquote((m.group(2) or "")[1:]).rstrip(".,;:")
                p = posixpath.normpath(path)
                if p not in tracked and p not in dirs:
                    out.append((rel, n, 7, f"absolute URL target {path} is not tracked by git"))
                    continue
                if frag and p in tracked and p.endswith(".md") and not re.fullmatch(r"L\d+(-L\d+)?", frag):
                    if p not in cache:
                        t = read_text(root, p)
                        cache[p] = None if t is None else anchor_ids(t)
                    ids = cache[p]
                    if ids is not None and frag not in ids and frag.lower() not in ids:
                        out.append((rel, n, 7, f"absolute URL anchor #{frag} not found in {p}"))
    return out


# ---------------------------------------------------------------- 検査 6（設定の例のキーの置き場所）

def _split_header(h: str) -> tuple[str, ...]:
    segs = re.findall(r'"[^"]*"|[^.\s]+', h)
    return tuple("*" if s.startswith('"') else s for s in segs)


def norm_pair(path: tuple[str, ...], key: str):
    """利用者が付ける名前・自由なマップ・同じ型の表をまとめた (表, キー)。"""
    segs = tuple("*" if i > 0 and path[i - 1] == "upstreams" else s for i, s in enumerate(path))
    for fm in FREE_MAPS:
        if segs[: len(fm)] == fm:
            return fm, "*"
    if segs and segs[-1] == "compression":
        segs = ("compression",)
    return segs, key


def toml_pairs(data: dict) -> set:
    out: set = set()

    def walk(d, path):
        for k, v in d.items():
            if isinstance(v, dict):
                walk(v, path + (k,))
            elif isinstance(v, list) and v and all(isinstance(x, dict) for x in v):
                for x in v:
                    walk(x, path + (k,))
            else:
                out.add((path, k))

    walk(data, ())
    return out


def guide_toml_blocks(text: str):
    """(開始行, 本文) のうち tomllib で読めて Cargo.toml の例でないもの。"""
    import textwrap

    blocks, cur, start = [], None, 0
    for n, line, in_code, lang in iter_lines(text):
        if in_code and MDFENCE_RE.match(line):
            if cur is None and lang == "toml":
                cur, start = [], n + 1
            elif cur is not None:
                blocks.append((start, "\n".join(cur)))
                cur = None
            continue
        if cur is not None:
            cur.append(line)
    out = []
    for start, body in blocks:
        body = textwrap.dedent(body)
        if CARGO_MARK.search(body):
            continue
        try:
            out.append((start, body, tomllib.loads(body)))
        except tomllib.TOMLDecodeError:
            continue
    return out


def example_pairs(text: str):
    """examples/config.toml（コメントアウトされた例も）から (表, キー) を集める。
    戻り値: ({raw (表, キー): 最初の行}, 正規化した集合)。"""
    raw: dict = {}
    norm: set = set()
    path: tuple[str, ...] = ()

    def add(p, k, n):
        raw.setdefault((p, k), n)
        norm.add(norm_pair(p, k))
        for fm in FREE_MAPS:  # 自由なマップの名前のキー自体が書かれていれば、そのマップはある
            if fm[: len(p) + 1] == p + (k,) and len(fm) == len(p) + 1:
                norm.add((fm, "*"))

    pending = None  # [key, path, buf, depth, line]

    def finish(key, p, buf, n):
        for g in re.findall(r"\{([^{}]*)\}", buf):
            for sk in re.findall(r'(?:^|,)\s*("[^"]*"|[A-Za-z_][\w-]*)\s*=', g):
                add(p + (key,), sk.strip('"'), n)

    def depth_of(v):
        v = re.sub(r'"[^"]*"', '""', v)
        return v.count("[") - v.count("]")

    for n, line in enumerate(text.split("\n"), 1):
        s = line.strip()
        if s.startswith("#"):
            s = re.sub(r"^(?:#\s*)+", "", s)
        s = s.strip()
        if pending:
            pending[2] += " " + s
            pending[3] += depth_of(s)
            if pending[3] <= 0:
                finish(pending[0], pending[1], pending[2], pending[4])
                pending = None
            continue
        m = re.match(r"^\[\[?\s*([^\[\]]+?)\s*\]\]?\s*(?:#.*)?$", s)
        if m:
            path = _split_header(m.group(1))
            p, k = norm_pair(path, "*")
            if k == "*" and p != path or (p in FREE_MAPS):
                norm.add((p, "*"))
            continue
        m = re.match(r'^("[^"]+"|[A-Za-z_][\w.-]*)\s*=\s*(.*)$', s)
        if not m:
            continue
        key, val = m.group(1), m.group(2)
        p = path
        if key.startswith('"'):
            key = key.strip('"')
        elif "." in key:
            parts = key.split(".")
            p, key = path + tuple(parts[:-1]), parts[-1]
        add(p, key, n)
        d = depth_of(val)
        if d > 0:
            pending = [key, p, val, d, n]
        else:
            finish(key, p, val, n)
    return raw, norm


def check_placement(root: Path):
    out = []
    ex = read_text(root, "examples/config.toml")
    if ex is None:
        return out
    raw, known = example_pairs(ex)
    seen: set = set()
    guide_known: set = set()
    findings = []
    for rel in list_files(root, ["docs/guide/*.md", "docs/guide/ja/*.md"]):
        text = read_text(root, rel) or ""
        for start, body, data in guide_toml_blocks(text):
            for pair in sorted(toml_pairs(data)):
                np_ = norm_pair(*pair)
                guide_known.add(np_)
                if not np_[0] or np_ in known or (rel, np_) in seen:
                    continue
                seen.add((rel, np_))
                k = pair[1]
                off = next((i for i, l in enumerate(body.split("\n")) if re.match(rf"\s*{re.escape(k)}\s*=", l)), 0)
                findings.append((rel, start + off, 6,
                                 f"[{'.'.join(pair[0])}] {k} is not placed in that table in examples/config.toml"))
    out += findings
    # (d) 親の表にもあるキー（例の中、またはガイドが親の表に置くキー）が、子の表の見出しの後ろに置かれている
    for (path, key), n in sorted(raw.items(), key=lambda kv: kv[1]):
        if len(path) < 2 or norm_pair(path, key)[1] == "*":
            continue
        parent = path[:-1]
        in_example = (parent, key) in raw
        in_guide = norm_pair(parent, key) in guide_known and norm_pair(path, key) not in guide_known
        if in_example or in_guide:
            out.append(("examples/config.toml", n, 6,
                        f"{key} is documented for [{'.'.join(parent)}] but placed under [{'.'.join(path)}]"))
    return out


# ---------------------------------------------------------------- 検査 8（経緯の言い回し）

LIST_RE_8 = re.compile(r"^\s*(?:[-*+]|\d+[.)])\s+")


def paragraphs(text: str, comment: bool = False):
    """段落（箇条書きは 1 項目、表は 1 行）を 1 行につないだ [(行の並び, 文字列)]。"""
    blocks: list[list[tuple[int, str]]] = []
    cur: list[tuple[int, str]] = []

    def flush():
        nonlocal cur
        if cur:
            blocks.append(cur)
        cur = []

    for n, line, in_code, _ in iter_lines(text):
        s = line.strip()
        if in_code and MDFENCE_RE.match(line):
            flush()
            continue
        if comment:
            s = re.sub(r"^#+\s?", "", s)
        if not s:
            flush()
            continue
        if not in_code and (HEAD_RE.match(line) or s.startswith("|")):
            flush()
            blocks.append([(n, s)])
            continue
        if not in_code and LIST_RE_8.match(line):
            flush()
        cur.append((n, s))
    flush()
    out = []
    for b in blocks:
        out.append((b, " ".join(s for _, s in b)))
    return out


def check_history(text: str, rel: str, allow=None):
    allow = ALLOW_8 if allow is None else allow
    ja = "/ja/" in rel or rel.endswith(".ja.md")
    comment = not rel.endswith((".md", ".html"))
    out = []
    for lines, joined in paragraphs(text, comment):
        pats = (HIST_JA, HIST_EN) if ja else (HIST_EN,)
        for rx in pats:
            for m in rx.finditer(joined):
                if any(f in ("*", rel) and sub.lower() in joined.lower() for f, sub in allow):
                    continue
                pos, line_no = 0, lines[0][0]
                for n, s in lines:
                    if m.start() < pos + len(s) + 1:
                        line_no = n
                        break
                    pos += len(s) + 1
                ctx = joined[m.start(): m.end() + 30].strip()
                out.append((rel, line_no, 8, f"history wording: {ctx!r}"))
    return out


# ---------------------------------------------------------------- 検査 10（英日の構成）

DEFAULT_ROW = re.compile(r"^\|\s*`([^`]+)`\s*\|\s*`([^`]+)`\s*\|")


def default_pairs(text: str) -> dict:
    out: dict = {}
    for n, line, in_code, _ in iter_lines(text):
        if in_code:
            continue
        m = DEFAULT_ROW.match(line)
        if m and m.group(1).startswith("["):
            out.setdefault((m.group(1), m.group(2)), n)
    return out


def check_structure(root: Path):
    out = []
    en = {Path(p).name for p in list_files(root, ["docs/guide/*.md"])}
    ja = {Path(p).name for p in list_files(root, ["docs/guide/ja/*.md"])}
    pairs = [(f"docs/guide/{n}", f"docs/guide/ja/{n}") for n in sorted(en & ja)] + list(EXTRA_PAIRS)
    for pe_, pj_ in pairs:
        te = read_text(root, pe_)
        tj = read_text(root, pj_)
        if te is None or tj is None:
            continue
        he, hj = headings(te), headings(tj)
        rel = pj_
        if len(he) != len(hj):
            out.append((rel, 1, 10, f"{len(hj)} headings, but {len(he)} in the English file"))
        else:
            for (_, le, _), (nj, lj, tx) in zip(he, hj):
                if le != lj:
                    out.append((rel, nj, 10, f"heading level {lj} differs from the English level {le}: {tx}"))
                    break
    te = read_text(root, "docs/guide/configuration.md")
    tj = read_text(root, "docs/guide/ja/configuration.md")
    if te is not None and tj is not None:
        pe, pj = default_pairs(te), default_pairs(tj)
        for k in sorted(set(pe) - set(pj)):
            out.append(("docs/guide/ja/configuration.md", 1, 10,
                        f"defaults table lacks [{k[0]}] {k[1]} (English line {pe[k]})"))
        for k in sorted(set(pj) - set(pe)):
            out.append(("docs/guide/configuration.md", 1, 10,
                        f"defaults table lacks [{k[0]}] {k[1]} (Japanese line {pj[k]})"))
    return out


# ---------------------------------------------------------------- 検査 9（日本語の文末の数。ja_style_count の分類を取り込む）
POLITE = ("ませんでした", "でしょうか", "ございます", "ください", "下さい", "でしょう",
          "ましょう", "ません", "でした", "ました", "ですか", "ますか", "です", "ます")
PLAIN_WORDS = ("である", "であった", "ではない", "でない", "だった", "だろう")
PLAIN_LAST = set("るたいうくすつぬぶむぐずだ")
NOUN_ADVERB_DA = ("まだ", "ただ", "あいだ")
CODE = ""  # placeholder for inline code (counted as a noun)

FENCE_RE = re.compile(r"^\s*(`{3,}|~{3,})")
HEADING_RE = re.compile(r"^\s{0,3}#{1,6}(\s|$)")
LIST_RE = re.compile(r"^(\s*)([-*+]|\d+[.)])\s+(.*)$")
TABLE_RE = re.compile(r"^\s*\|")
SEP_RE = re.compile(r"^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$")
HTML_ONLY_RE = re.compile(r"^\s*(<[^>]+>\s*)+$")
QUOTE_RE = re.compile(r"^\s*>\s?")


def clean(text):
    # inline code (single or double backticks)
    text = re.sub(r"``(.+?)``", CODE, text)
    text = re.sub(r"`[^`]*`", CODE, text)
    # images and links -> text
    text = re.sub(r"!\[([^\]]*)\]\([^)]*\)", r"\1", text)
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)
    text = re.sub(r"\[([^\]]*)\]\[[^\]]*\]", r"\1", text)
    text = re.sub(r"<[^>]+>", "", text)
    text = text.replace("**", "").replace("__", "").replace("*", "")
    return text


def strip_tail(s):
    s = s.rstrip()
    for _ in range(50):
        if not s:
            return s
        c = s[-1]
        if c in "）)":
            depth = 0
            i = len(s) - 1
            while i >= 0:
                ch = s[i]
                if ch in "）)":
                    depth += 1
                elif ch in "（(":
                    depth -= 1
                    if depth == 0:
                        break
                i -= 1
            s = s[:i].rstrip() if i >= 0 else s[:-1].rstrip()
            continue
        if c in "_~ 　":
            s = s[:-1].rstrip()
            continue
        break
    return s


def classify(seg):
    """Return (bucket, sub) for a sentence body (text before the terminator)."""
    s = strip_tail(seg)
    if not s:
        return "empty", ""
    if s.endswith(CODE):
        return "noun", "code"
    if s[-1] in "」』\"”’'":
        return "noun", "quote"
    for p in POLITE:
        if s.endswith(p):
            return "polite", p
    for p in PLAIN_WORDS:
        if s.endswith(p):
            return "plain", p
    if s.endswith(NOUN_ADVERB_DA):
        return "noun", "adverb"
    if s.endswith("こと"):
        return "noun", "こと"
    if s.endswith("ため"):
        return "noun", "ため"
    last = s[-1]
    if last == "つ" and re.search(r"[0-9０-９一二三四五六七八九十何]\s*つ$", s):
        return "noun", "counter"
    if last in PLAIN_LAST:
        if s.endswith("する"):
            return "plain", "する"
        if s.endswith("ない"):
            return "plain", "ない"
        if last in "るたいだ":
            return "plain", last
        return "plain", "other-verb"
    if re.match(r"[぀-ゟ]", last):
        return "other", last
    return "noun", "noun"


def blocks_of(path):
    """Yield (context, lineno, text) for each prose block / table cell."""
    with open(path, encoding="utf-8") as f:
        lines = f.read().split("\n")
    in_fence = None
    cur = None  # [context, start_line, [texts]]
    in_list = False
    prev_blank = True
    out = []

    def flush():
        nonlocal cur
        if cur and "".join(cur[2]).strip():
            out.append((cur[0], cur[1], "".join(cur[2])))
        cur = None

    for n, raw in enumerate(lines, 1):
        m = FENCE_RE.match(raw)
        if in_fence:
            if m and m.group(1)[0] == in_fence[0] and len(m.group(1)) >= len(in_fence):
                in_fence = None
            continue
        if m:
            flush()
            in_fence = m.group(1)
            continue
        line = raw
        if not line.strip():
            flush()
            prev_blank = True
            continue
        if HEADING_RE.match(line):
            flush()
            in_list = False
            prev_blank = False
            continue
        quote = False
        if QUOTE_RE.match(line):
            quote = True
            line = QUOTE_RE.sub("", line, count=1)
            while QUOTE_RE.match(line):
                line = QUOTE_RE.sub("", line, count=1)
            if not line.strip():
                flush()
                continue
        if TABLE_RE.match(line):
            flush()
            in_list = False
            if SEP_RE.match(line):
                continue
            body = line.strip()
            if body.startswith("|"):
                body = body[1:]
            if body.endswith("|") and not body.endswith("\\|"):
                body = body[:-1]
            cells = re.split(r"(?<!\\)\|", body)
            for c in cells:
                if c.strip():
                    out.append(("table", n, c.strip()))
            prev_blank = False
            continue
        if HTML_ONLY_RE.match(line):
            flush()
            continue
        lm = LIST_RE.match(line)
        if lm:
            flush()
            ctx = "bullet"
            cur = [ctx, n, [lm.group(3)]]
            in_list = True
            prev_blank = False
            continue
        indented = len(line) - len(line.lstrip(" ")) >= 2
        if cur is not None:
            cur[2].append(line.strip())
            prev_blank = False
            continue
        # new block
        if in_list and (indented or not prev_blank):
            ctx = "bullet"
        else:
            in_list = False
            ctx = "quote" if quote else "para"
        cur = [ctx, n, [line.strip()]]
        prev_blank = False
    flush()
    return out


def analyse(path, detail=False):
    res = defaultdict(Counter)  # ctx -> bucket counts (terminated by 。)
    unt = defaultdict(Counter)  # ctx -> bucket counts of unterminated tails
    sub = defaultdict(Counter)  # bucket -> sub counts (terminated, prose only)
    samples = defaultdict(list)
    for ctx, n, text in blocks_of(path):
        t = clean(text)
        parts = t.split("。")
        for p in parts[:-1]:
            b, sb = classify(p)
            if b == "empty":
                continue
            res[ctx][b] += 1
            if ctx != "table":
                sub[b][sb] += 1
            if detail and b in ("plain", "polite"):
                samples[(ctx, b)].append((n, p.strip()[-30:]))
        tail = parts[-1].strip()
        if tail:
            tail2 = tail.rstrip("：:")
            b, sb = classify(tail2)
            if b != "empty":
                unt[ctx][b] += 1
    return res, unt, sub, samples




STYLE_COLS = ["file", "prose_polite", "prose_plain", "prose_noun", "prose_other",
              "para_pol", "para_pl", "bullet_pol", "bullet_pl", "table_pol", "table_pl", "table_noun",
              "untermB_pol", "untermB_pl", "untermB_noun", "untermT_pol", "untermT_pl", "untermT_noun",
              "untermP_pol", "untermP_pl"]


def style_rows(root: Path) -> list[list]:
    rows = []
    tot = defaultdict(Counter)
    tot_unt = defaultdict(Counter)
    for rel in list_files(root, JA_GLOBS):
        res, unt, _sub, _ = analyse(str(root / rel))
        for k, v in res.items():
            tot[k].update(v)
        for k, v in unt.items():
            tot_unt[k].update(v)
        rows.append([rel] + _style_values(res, unt))
    rows.append(["TOTAL"] + _style_values(tot, tot_unt))
    return rows


def _style_values(res, unt):
    prose = Counter()
    for ctx in ("para", "quote", "bullet"):
        prose.update(res[ctx])
    para = res["para"] + res["quote"]
    up = unt["para"] + unt["quote"]
    return [prose["polite"], prose["plain"], prose["noun"], prose["other"],
            para["polite"], para["plain"], res["bullet"]["polite"], res["bullet"]["plain"],
            res["table"]["polite"], res["table"]["plain"], res["table"]["noun"],
            unt["bullet"]["polite"], unt["bullet"]["plain"], unt["bullet"]["noun"],
            unt["table"]["polite"], unt["table"]["plain"], unt["table"]["noun"],
            up["polite"], up["plain"]]


# ---------------------------------------------------------------- --headings

def check_headings(root: Path, ref: str):
    out = []
    for rel in list_files(root, JA_GLOBS):
        r = subprocess.run(["git", "show", f"{ref}:{rel}"], cwd=root, capture_output=True)
        if r.returncode != 0:
            continue  # その参照に無いファイル（新規）は比べない
        old = [f"{'#' * lv} {tx}" for _, lv, tx in headings(r.stdout.decode("utf-8", "replace"))]
        cur_h = headings(read_text(root, rel) or "")
        new = [f"{'#' * lv} {tx}" for _, lv, tx in cur_h]
        if old == new:
            continue
        sm = difflib.SequenceMatcher(None, old, new, autojunk=False)
        for tag, i1, i2, j1, j2 in sm.get_opcodes():
            if tag == "equal":
                continue
            line = cur_h[j1][0] if j1 < len(cur_h) else (cur_h[-1][0] if cur_h else 1)
            out.append((rel, line, "headings",
                        f"changed: {old[i1:i2]!r} -> {new[j1:j2]!r}"))
    return out


# ---------------------------------------------------------------- 本体

def run_checks(root: Path, only: set[int]):
    tracked = git_tracked(root)
    dirs = tracked_dirs(tracked)
    user = list_files(root, USER_DOC_GLOBS)
    res: dict[int, list] = {n: [] for n in range(1, 11)}
    stats7: dict = {}
    texts = {rel: read_text(root, rel) for rel in user}
    if 1 in only:
        for rel in user:
            if texts[rel] is not None:
                res[1] += check_tickets(texts[rel], rel)
    if 5 in only:
        for rel in user:
            if texts[rel] is not None:
                res[5] += check_internal_refs(texts[rel], rel)
    if only & {2, 3, 5}:
        cache: dict = {}
        linked = set()
        for rel in user:
            for f in check_links(root, rel, tracked, dirs, cache):
                if f[2] in only:
                    res[f[2]].append(f)
            if texts[rel] is not None:
                for _, tgt in extract_links(texts[rel], rel.endswith(".html")):
                    if tgt and not SCHEME_RE.match(tgt):
                        d, _ = resolve(rel, tgt)
                        if d:
                            linked.add(d)
        dev = [p for p in list_files(root, DEV_DOC_GLOBS) if p in linked and p not in set(user)]
        for rel in dev:
            for f in check_links(root, rel, tracked, dirs, cache):
                if f[2] in only and f[2] != 5:
                    res[f[2]].append(f)
    if 4 in only:
        res[4] = check_pairs(root)
    if 6 in only:
        res[6] = check_placement(root)
    if 7 in only:
        res[7] = check_abs_urls(root, tracked, dirs, stats=stats7)
    if 8 in only:
        for rel in user:
            if texts[rel] is not None:
                res[8] += check_history(texts[rel], rel)
    if 10 in only:
        res[10] = check_structure(root)
    res["stats7"] = stats7  # type: ignore[assignment]
    return res


def dedupe(fs):
    """検査 5 は、本文の表記とリンクが同じ行で重なるので 1 つにする。"""
    seen, out = set(), []
    for f in fs:
        if f[2] != 5:
            out.append(f)
            continue
        key = (f[0], f[1], f[2])
        if key not in seen:
            seen.add(key)
            out.append(f)
    return out


def fmt(f) -> str:
    return f"{f[0]}:{f[1]}: [check {f[2]}] {f[3]}"


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Check user-facing documents.")
    ap.add_argument("--root", default=str(REPO), help="repository root")
    ap.add_argument("--report", action="store_true", help="run every check, print counts and findings, exit 0")
    ap.add_argument("--only", default="", help="comma-separated check numbers")
    ap.add_argument("--headings", metavar="REF", help="report Japanese headings changed since a git ref")
    a = ap.parse_args(argv)
    root = Path(a.root).resolve()

    if a.headings:
        fs = check_headings(root, a.headings)
        for f in fs:
            print(f"{f[0]}:{f[1]}: [{f[2]}] {f[3]}")
        print(f"{len(fs)} Japanese heading change(s) since {a.headings}", file=sys.stderr)
        return 1 if fs else 0

    try:
        only = {int(x) for x in a.only.split(",") if x.strip()} if a.only else (
            set(range(1, 11)) if a.report else set(STRICT))
    except ValueError:
        ap.error("--only takes comma-separated check numbers")
    if not only:
        ap.error("--only takes at least one check number")
    if only - set(range(1, 11)):
        ap.error("--only numbers must be between 1 and 10")
    res = run_checks(root, only - {9})
    stats7 = res.pop("stats7", {})  # type: ignore[arg-type]
    for n in sorted(res):
        for f in dedupe(res[n]):
            print(fmt(f))
    if 9 in only:
        print("[check 9] Japanese sentence endings")
        print("\t".join(STYLE_COLS))
        for row in style_rows(root):
            print("\t".join(str(x) for x in row))
    print("", file=sys.stderr)
    bad = 0
    for n in sorted(only):
        if n == 9:
            continue
        res[n] = dedupe(res[n])
        cnt = len(res[n])
        kind = "report" if n in REPORT_ONLY else "strict"
        print(f"check {n} ({kind}): {cnt}", file=sys.stderr)
        if n in (1, 8) and cnt:
            per = Counter(f[0] for f in res[n])
            for p, c in sorted(per.items()):
                print(f"    {c:5d}  {p}", file=sys.stderr)
        if n == 7 and stats7:
            print(f"    {stats7['urls']} absolute URLs checked", file=sys.stderr)
        if n in STRICT:
            bad += cnt
    if a.report:
        return 0
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

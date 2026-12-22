#!/usr/bin/env python3
"""Check that wasmtime engines are not built from a plain `wasmtime::Config` without a stated reason.

素の `wasmtime::Config::new()`・`wasmtime::Config::default()`・`wasmtime::Engine::default()` から作ったエンジンで非同期の
呼び出し（ファイバー）を使うと、OpenBSD ではスタックが `MAP_STACK` でなく、試験のバイナリごと SIGSEGV で落ちる。Linux の
CI では分からない（B-829）。エンジンは `ModuleRegistry::test_engine`（`src/wasm/registry.rs`）か
`build_conformance_test_engine`（`src/wasm/mod.rs`）で作る。

`clippy.toml` の `disallowed-methods` だけでは足りないので、この検査も掛ける:
- `Config::default`・`Engine::default` はトレイトの実装のメソッドで、clippy のパスでは指せない
- `#[allow(clippy::disallowed_methods)]` は同期 FS の試験のために広い範囲に付いていて、その中は素通りする
- `fuzz/`・独立のクレート・`tools/`・Linux でコンパイルされない `cfg` の中は、CI の clippy が見ない

正当な所（ファイバーを使わない・OS ごとの設定を自分で入れる）は、同じ行か直前の行のコメント
`// wasmtime-plain-engine-ok: <理由>` で通す。理由の無い印は失敗にする。

限界: 型注釈だけから決まる `Default::default()` と、`use` の別名を重ねた形（`use wasmtime as w;` の先の `use w::Engine;`）は
見ない。

使い方: python3 tools/lint/check-wasmtime-engine.py [ROOT]   （ROOT の既定はリポジトリのルート）
見つかれば `ファイル:行: 内容` を出して終了コード 1。毎回、先に自己試験をする。
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

# third_party（vendoring の wasmtime 自身）は見ない
TOPS = ("src", "tests", "benches", "crates", "fuzz", "tools", "examples")
MARKER = re.compile(r"wasmtime-plain-engine-ok\b(?::(.*))?")

# 文字列・文字リテラル・コメントの先頭（先に来たものを 1 つの字句として読む）
TOKEN = re.compile(
    r"""(?P<line>//[^\n]*)
      |(?P<block>/\*)
      |(?P<raw>(?<![A-Za-z0-9_])[bc]?r(?P<hashes>\#*)".*?"(?P=hashes))
      |(?P<str>"(?:\\.|[^"\\])*")
      |(?P<char>'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^\\'\n])')
    """,
    re.VERBOSE | re.DOTALL,
)
BLOCK_EDGE = re.compile(r"/\*|\*/")
USE = re.compile(r"\buse\s+(?:::\s*)?wasmtime\s*::\s*([^;]*);")
CRATE_ALIAS = re.compile(r"\b(?:use|extern\s+crate)\s+(?:::\s*)?wasmtime\s+as\s+(\w+)\s*;")


def split_code(src: str) -> tuple[str, dict[int, str]]:
    """コメントと文字列を空白にしたコード（行の数は同じ）と、行番号 -> コメントの本文を返す。"""
    code: list[str] = []
    comments: dict[int, str] = {}
    pos = 0
    while True:
        m = TOKEN.search(src, pos)
        if not m:
            code.append(src[pos:])
            break
        start, end = m.start(), m.end()
        if m.lastgroup == "block":
            depth = 1
            while depth:
                edge = BLOCK_EDGE.search(src, end)
                if not edge:
                    end = len(src)
                    break
                depth += 1 if edge.group() == "/*" else -1
                end = edge.end()
        code.append(src[pos:start])
        text = src[start:end]
        if m.lastgroup in ("line", "block"):
            first = src.count("\n", 0, start) + 1
            for offset, part in enumerate(text.split("\n")):
                comments[first + offset] = comments.get(first + offset, "") + part
        code.append(" " + "\n" * text.count("\n"))
        pos = end
    return "".join(code), comments


def pattern(code: str) -> re.Pattern[str]:
    """このファイルで素の `Config`・`Engine` を作る式に当たる正規表現。"""
    crates = ["wasmtime", *CRATE_ALIAS.findall(code)]
    crate = r"(?<!\w)(?:%s)\s*::\s*" % "|".join(crates)
    names: dict[str, str] = {}
    for tree in USE.findall(code):
        if "*" in tree:
            names.update({"Config": "Config", "Engine": "Engine"})
        for m in re.finditer(r"(?:^|[{,])\s*(Config|Engine)\b(?:\s+as\s+(\w+))?(?!\s*::)", tree):
            names[m.group(2) or m.group(1)] = m.group(1)
    configs = [n for n, t in names.items() if t == "Config"]
    engines = [n for n, t in names.items() if t == "Engine"]

    def path(type_name: str, bare: list[str]) -> str:
        alts = [crate + type_name]
        alts += [r"(?<![\w:])%s" % re.escape(n) for n in bare]
        return "(?:%s)" % "|".join(alts)

    config, engine = path("Config", configs), path("Engine", engines)
    plain = [
        config + r"\s*::\s*(?:new|default)\b",
        engine + r"\s*::\s*default\b",
        # `<wasmtime::Engine>::default()`・`<Engine as Default>::default()`
        r"<\s*(?:::\s*)?(?:%s|%s)\b[^<>]*>\s*::\s*default\b" % (config, engine),
    ]
    return re.compile("|".join(plain))


def check_source(src: str) -> list[tuple[int, str]]:
    """(行番号, 内容) の一覧を返す。"""
    code, comments = split_code(src)
    problems = []
    for m in pattern(code).finditer(code):
        line = code.count("\n", 0, m.start()) + 1
        marks = [x for n in (line, line - 1) if (x := MARKER.search(comments.get(n, "")))]
        what = "".join(m.group().split())
        if not marks:
            problems.append((line, f"`{what}` builds a plain wasmtime engine/config"))
        elif not any((x.group(1) or "").strip(" */") for x in marks):
            problems.append((line, f"`{what}`: the wasmtime-plain-engine-ok marker needs a reason"))
    return problems


def self_test() -> None:
    bad = [
        "let c = wasmtime::Config::new();",
        "let c = ::wasmtime::Config::default();",
        "let e = wasmtime::Engine::default();",
        "use wasmtime::{Engine, Module};\nlet e = Engine::default();",
        "use wasmtime::{\n    Config,\n    Store,\n};\nlet c = Config::new();",
        "use wasmtime::Config as C;\nlet c = C::default();",
        "use wasmtime::*;\nlet e = Engine::default();",
        "use wasmtime as wt;\nlet c = wt::Config::new();",
        "let e = <wasmtime::Engine as Default>::default();",
        "let e = x.unwrap_or_else(wasmtime::Engine::default);",
        "// wasmtime-plain-engine-ok:\nlet e = wasmtime::Engine::default();",
        "/* wasmtime-plain-engine-ok */\nlet e = wasmtime::Engine::default();",
        'let s = "wasmtime-plain-engine-ok: x"; let e = wasmtime::Engine::default();',
        "// wasmtime-plain-engine-ok: too far above\n\nlet e = wasmtime::Engine::default();",
    ]
    good = [
        "// wasmtime-plain-engine-ok: compile only\nlet e = wasmtime::Engine::default();",
        "let e = wasmtime::Engine::default(); // wasmtime-plain-engine-ok: compile only",
        "use quiche::Config;\nlet c = Config::new(1);",
        "use wasmtime::{Engine, Store};\nlet c = quiche::Config::new(1); let e = FilterEngine::default();",
        "// wasmtime::Engine::default()\n/* /* wasmtime::Config::new() */ */",
        'let s = r#"wasmtime::Engine::default()"#; let q = \'"\'; let t = "a\\"b";',
        "let e = wasmtime::Engine::new(&config);",
    ]
    for src in bad:
        if not check_source(src):
            sys.exit(f"check-wasmtime-engine: self-test failed (not detected): {src!r}")
    for src in good:
        if check_source(src):
            sys.exit(f"check-wasmtime-engine: self-test failed (false positive): {src!r}")


def collect(root: Path) -> list[Path]:
    files = [root / "build.rs"] if (root / "build.rs").exists() else []
    for top in TOPS:
        for dirpath, dirnames, filenames in os.walk(root / top):
            dirnames[:] = [d for d in dirnames if d != "target"]
            files += [Path(dirpath) / f for f in filenames if f.endswith(".rs")]
    return sorted(files)


def main() -> int:
    self_test()
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent.parent
    files = collect(root)
    if not files:
        print(f"check-wasmtime-engine: no Rust sources under {root}", file=sys.stderr)
        return 1
    count = 0
    for f in files:
        src = f.read_text(encoding="utf-8")
        # どの形もパスか `use` に `wasmtime` が要る。無いファイルは読み解かない
        if "wasmtime" not in src:
            continue
        for line, what in check_source(src):
            print(f"{f.relative_to(root)}:{line}: {what}")
            count += 1
    if count:
        print(
            "check-wasmtime-engine: use ModuleRegistry::test_engine or build_conformance_test_engine "
            "(fiber stacks need MAP_STACK on OpenBSD), or state why in a "
            "`// wasmtime-plain-engine-ok: <reason>` comment",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

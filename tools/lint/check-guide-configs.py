#!/usr/bin/env python3
"""F-255: 文書の中の完全な config.toml の例が `veil -t` を通ることを確かめる。

    python3 tools/lint/check-guide-configs.py <veil-binary> <file.md>...

```toml のブロックを取り出して 1 つずつ検査する。設定の断片（そのままでは完全な設定にならないもの）は、直前の行に
`<!-- not-a-full-config -->` を書いて除く。-t は File のルートや証明書が在ることも見るので、使い捨てのコンテナ（debian）の中で、
例が参照するディレクトリ・ファイル・自己署名の証明書を作ってから検査する。-t はルートも組み立てる（B-516）ので、ルートの
`[route.jwt] jwks_path` の JWKS と、ルート・`[upstreams.<名前>]` の上流の TLS のファイル（`tls_ca`・`tls_client_cert`・
`tls_client_key`）も作る。
"""
import os
import re
import subprocess
import sys
import tempfile
import tomllib

MARK = "<!-- not-a-full-config -->"


def blocks(path):
    lines = open(path, encoding="utf-8").read().split("\n")
    out = []
    i = 0
    while i < len(lines):
        if lines[i].strip() == "```toml":
            skip = i > 0 and lines[i - 1].strip() == MARK
            j = i + 1
            while j < len(lines) and lines[j].strip() != "```":
                j += 1
            if not skip:
                out.append((i + 1, "\n".join(lines[i + 1:j]) + "\n"))
            i = j
        i += 1
    return out


# 例の `jwks_path` に置く JWKS（RFC 7515 A.3 の ES256 の公開鍵。検査は読めて解析できることだけを見る）
JWKS = ('{"keys":[{"kty":"EC","crv":"P-256","alg":"ES256","x":"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU",'
        '"y":"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0"}]}')


def upstream_tls(table):
    """上流の TLS のキーを持つ表から（CA のファイルの並び, (クライアント証明書, 鍵) か None）を返す"""
    ca = table.get("tls_ca", [])
    cas = [c for c in ([ca] if isinstance(ca, str) else ca) if c.startswith("/")]
    pair = None
    if table.get("tls_client_cert") and table.get("tls_client_key"):
        pair = (table["tls_client_cert"], table["tls_client_key"])
    return cas, pair


def needed_paths(cfg):
    dirs, files, certs, jwks = set(), set(), set(), set()
    tables = list(cfg.get("upstreams", {}).values())
    for r in cfg.get("route", []):
        a = r.get("action", {})
        if a.get("type", "File") == "File" and "path" in a:
            p = a["path"]
            (files if re.search(r"\.[a-z0-9]+$", p) else dirs).add(p)
        tables.append(a)
        if r.get("jwt", {}).get("jwks_path"):
            jwks.add(r["jwt"]["jwks_path"])
    tls = cfg.get("tls", {})
    for k in ("cert_path", "key_path"):
        if k in tls:
            certs.add((tls.get("cert_path"), tls.get("key_path")))
    # 上流の TLS: CA は自己署名の証明書（鍵は捨てる）、クライアント証明書は証明書と鍵の組
    for t in tables:
        cas, pair = upstream_tls(t)
        for c in cas:
            certs.add((c, c + ".unused-key"))
        if pair:
            certs.add(pair)
    return dirs, files, certs, jwks


def main():
    binary = os.path.abspath(sys.argv[1])
    work = tempfile.mkdtemp(prefix="veil-guide-", dir=os.environ.get("VEIL_DOCKER_TMP", os.path.expanduser("~")))
    script = ["set -u", "apt-get update -qq >/dev/null && apt-get install -y -qq openssl >/dev/null 2>&1", "fail=0"]
    n = 0
    for md in sys.argv[2:]:
        for line, text in blocks(md):
            n += 1
            name = f"c{n}.toml"
            try:
                cfg = tomllib.loads(text)
            except tomllib.TOMLDecodeError as e:
                print(f"FAIL {md}:{line}: TOML: {e}")
                script.append("fail=1")
                continue
            open(os.path.join(work, name), "w").write(text)
            dirs, files, certs, jwks = needed_paths(cfg)
            for d in sorted(dirs):
                script.append(f"mkdir -p '{d}'")
            for f in sorted(files):
                script.append(f"mkdir -p \"$(dirname '{f}')\" && touch '{f}'")
            for j in sorted(jwks):
                script.append(f"mkdir -p \"$(dirname '{j}')\" && printf '%s\\n' '{JWKS}' > '{j}'")
            for c, k in certs:
                script.append(f"mkdir -p \"$(dirname '{c}')\" \"$(dirname '{k}')\" && [ -f '{c}' ] || openssl req -x509 -newkey ec "
                              f"-pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout '{k}' -out '{c}' -days 1 -subj /CN=t >/dev/null 2>&1")
            script.append(f"if /veil -t -c /w/{name} >/w/{name}.log 2>&1; then echo 'ok   {md}:{line}'; "
                          f"else echo 'FAIL {md}:{line}'; sed 's/^/     /' /w/{name}.log | tail -5; fail=1; fi")
    script.append('exit "$fail"')
    open(os.path.join(work, "run.sh"), "w").write("\n".join(script) + "\n")
    r = subprocess.run(["docker", "run", "--rm", "-v", f"{work}:/w", "-v", f"{binary}:/veil:ro", "debian:13", "bash", "/w/run.sh"])
    print(f"{n} configuration example(s) checked")
    sys.exit(r.returncode)


if __name__ == "__main__":
    main()

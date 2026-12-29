#!/usr/bin/env python3
"""F-300: プロキシ本体の交互 A/B（Docker を使わない退行確認）。手順は tools/perf/README.md「プロキシ本体の交互 A/B」。

    python3 tools/perf/proxy_ab.py --base ~/base/target/release/veil --new target/release/veil --out r.tsv
    python3 tools/perf/proxy_ab.py --base A --new B --cases 'h2c_' --rounds 5 --ktls
    python3 tools/perf/proxy_ab.py --summary r.tsv

`suite_ab.sh` はイメージを 2 つ作って全構成を何時間も回す。こちらは手元の 2 つの `veil` を CPU に固定して、
HTTP/1.1・HTTP/2・h2c・HTTP/3 × 静的配信・上流への転送 × 3B・54KB を 1 ケースごとに交互に測る（ケースごとに
起動し直し、ラウンドごとに順番を入れ替える）。上流は nginx（`--nginx`）。負荷は wrk・h2load、HTTP/3 は
`--h3load` に渡した QUIC 対応の h2load か `tools/perf/h3load`（渡したときだけ測る）。

列 `insn_per_req`・`cycles_per_req`（F-357）は、負荷の間のサーバの「ユーザー空間」の命令数・サイクル数を要求数で割った値
（`perf_event_open` を直接呼ぶ。`perf` も Docker も要らない。`tools/perf/istat.py`）。カーネルの中の仕事は含まないので、
システムコールの費用は `sys_us_per_req` で見る。混んだ機械で同じバイナリの rps が 10〜20% ぶれても、命令数は 1% ほどに収まる。
カーネルが数えさせないとき（`perf_event_paranoid`・ハードウェアカウンタの無い VM）は理由を 1 回出して `-` を書く。
核の側の費用の列（F-413。末尾）: `syscr_per_req`・`syscw_per_req`（`/proc/<pid>/io` の read/write 系の syscall の数）、
`vcsw_per_req`・`ivcsw_per_req`（全スレッドの自発・非自発の文脈の切り替え）、`kinsn_per_req`（核の側の命令数。開けるときだけ）。
区間は命令数と同じで、読むのは前後の 2 回だけ。読み方と数えない物は README。
`littles`（F-414）は負荷の道具の「処理量 × 平均の応答時間」= 流れていた要求の数。new/base が 0.9〜1.1 の外の場合は
`--summary` の末尾で知らせる（その場合の p99・サイクル・処理量はそのまま比べない）。
`cref_per_req`・`cmiss_per_req`・`l1dmiss_per_req`（F-414）はユーザー空間のキャッシュの参照・ミス・L1D の読みのミス
（命令数と同じ仕組み。開けないイベントは `-`）。
`--active` は負荷の間に `ss` の写しを 0.25 秒あけて 2 回ずつ 2 組取り、列 `active`（送信バイト数が進んだ受け口の接続の数）と
`stuck_with_data`（未読を残したまま動かない上流向きのソケットの数）を足す（F-414。ポートの分からない側と HTTP/3 は `-`）。
`--count` は A/B の代わりに、場合ごと・側ごとに短く 1 回流して、要求あたりの io_uring_enter・SQE・socket の syscall の数を
数える（`tools/perf/syscount.c` を `cc` でビルドして `LD_PRELOAD`。処理量は比べない。別のファイルに書く。F-414）。

要求数は負荷ツール自身の数（wrk の `N requests in`、h2load の `succeeded`）で、rps × 指定の秒数の見積りではない（B-608）。

列 `elapsed_s` は負荷ツールの実行の秒数（単調時計）、`stretched` は外す回の印（1）。指定の秒数の 1.5 倍を越えて走った回、または
`errors`・`wrk_timeouts` が 0 でない回に付く。`--summary` はその回を中央値・比・勝ち数から外し、ケースごとに外した回数
（`cut b/n` = base/new）を出す。`--summary r.tsv --excluded-only` は外した回だけを並べる。外した回の負荷ツールの出力は
`<out>.raw/<周>-<側>-<ケース>.txt` に残る。外した回は自動ではやり直さない（混んだ時間帯を避けた回だけが残って偏るため。B-677）。

同じバイナリの実行時の切り替えは `--base-env`・`--new-env` で片側だけに環境変数を渡して比べる（B-339）。IP 制限のあるルート
（`--ip-restriction`）と、本文を HEADERS の後から送る HTTP/2 の POST（`--h2-post`）も測れる（F-337）。`--wasm` は転送のルートに
Proxy-Wasm のモジュールを付け、モジュールの付いた `Respond` のルート（`/baseline11`）の行を足す（F-336）。`--compressed`・
`--precompressed` は圧縮するルート（`/z/`）・事前圧縮した兄弟のあるルート（`/pc/`）と、gzip を受け付ける要求の
`*_zfile_54k`・`*_pcfile_54k` の行を足す（静的配信のキャッシュの経路。F-361）。`--content-only` は open_file_cache の無い
File のルート（`/c/`。本体のキャッシュは有効）と `*_cfile_54k` の行を足す（HTTP/2・HTTP/3 が要求ごとに本体を読んで同じ版を
入れ直す経路。F-361 の見直し）。`--buffered` は
`[route.buffering] mode = "full"` の転送のルート（`/b/`。上流の応答を溜めてから返す経路）の行を足す（F-374）。
`--h2-upstream` は上流が HTTP/2（h2c）の転送のルート（`/u/`・`/u4k/`・`/u512/`）と `*_h2cup*` の行を足す。場合ごとに、上流が
本当に HTTP/2 で話したことを計測の前に 1 回確かめる（F-395）。
`--l4` は L4（`[[l4]]`）のリスナー（平文・TLS 終端。上流は同じ nginx の平文）と `l4_proxy_*`・`l4tls_proxy_*` の行を足す。L4 の行は、
負荷ツールが結果を出さない回・要求が 0 件の回も外す回にする（F-397）。`--dry-run` は設定と負荷の命令を印字して終わる。
`--h3-tls-upstream` は上流が HTTPS（HTTP/1.1・ユーザー空間の TLS）の転送のルート（`/ts/`）と `h3_tlsup_*` の行、比べる相手の
平文の POST の `h3_proxy_post*` の行を足す（HTTP/3 の下流。`--h3load` が要る。POST の行は h2load だけ。F-409）。1 MiB の中継の
`h3_proxy_1m` はいつも在り、`--h3-tls-upstream` は `h3_tlsup_proxy_1m` も足す（F-429）。
`--static` は veil が自分でファイルを配るルート（`/s/`。本体のキャッシュは無効）と `*_static_{16k..4m}` の行を足し、
`--static-cache` を重ねると本体のキャッシュを有効にして行の名前に `_cached` を付ける（F-412）。`--static-precompressed` を重ねると、
open_file_cache も本体のキャッシュも無い 2 つのルート（事前圧縮なし・あり）から 100 KiB のファイルを gzip を受け付ける要求で取る
`*_static_nopc_100k`（事前圧縮なし。比べる相手）・`*_static_pcmiss_100k`（事前圧縮あり・兄弟なし）・`*_static_pchit_100k`
（兄弟あり）の行を足す（B-948）。
`--proxy-compressed` は、圧縮を有効にした中継のルート（`/zp/`。方式は zstd・br・gzip、水準は veil の既定、`min_size = 1024`）と
`*_zproxy_{3b,54k,1m}`（gzip を受け付ける要求）、`h2c_zproxy_1m_{br,zstd}`、上流が長さを付けない応答（nginx の `ssi on`）の
`{h1,h2c}_zproxy_1m_nolen` の行を足す（B-1234）。3b は `min_size` 未満で判定だけ、54k は丸ごと圧縮する道。
1m を圧縮する行は 1 要求が重いので、h2load・h3load は 1 接続 1 本にする。圧縮の行は、平均の応答の本文の大きさを標準エラーへ出す。
"""

import argparse
import csv
import gzip
import hashlib
import http.client
import os
import re
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from api_ab import cpu_ticks, port_open, wait_port  # noqa: E402
import istat  # noqa: E402

COLUMNS = ["round", "target", "case", "rps", "p99_us", "errors", "wrk_timeouts", "cpu_us_per_req", "user_us_per_req",
           "sys_us_per_req", "insn_per_req", "cycles_per_req", "elapsed_s", "stretched",
           "syscr_per_req", "syscw_per_req", "vcsw_per_req", "ivcsw_per_req", "kinsn_per_req",
           "littles", "cref_per_req", "cmiss_per_req", "l1dmiss_per_req", "active", "stuck_with_data"]
# `--count`（F-414）の共有ファイルの形（`tools/perf/syscount.c` と同じ）と、数える列
SYSCOUNT_ROWS, SYSCOUNT_COLS = 256, 64
SYSCOUNT_URING = ("io_uring_enter", "io_uring_wait", "io_uring_errors", "sqe")
SYSCOUNT_KINDS = ("read", "readv", "recv", "recvmsg", "write", "writev", "send", "sendmsg", "epoll_wait", "epoll_ctl")
SYSCOUNT_RESULTS = ("calls", "ok", "eagain")
SYSCOUNT_NAMES = SYSCOUNT_URING + tuple(f"{k}_{r}" for k in SYSCOUNT_KINDS for r in SYSCOUNT_RESULTS)
COUNT_COLUMNS = ["round", "target", "case", "reqs", "errors"] + list(SYSCOUNT_NAMES)
# `littles` の new/base がこの外の場合は、流れていた要求の数が違う（F-414）
LITTLES_RANGE = (0.9, 1.1)
TIME_UNITS_US = {"us": 1, "ms": 1000, "s": 1000000, "m": 60000000}
# `--summary` が比の表にする核の側の列（F-413）: (列, 見出し, 小数の桁)。`ivcsw_per_req` は TSV にだけ残す
KERNEL_SIDE_TABLES = (("syscr_per_req", "read-family syscalls (syscr)", 4),
                      ("syscw_per_req", "write-family syscalls (syscw)", 4),
                      ("vcsw_per_req", "voluntary context switches", 4),
                      ("kinsn_per_req", "kernel-side instructions", 0))
# `--summary` が比の表にするキャッシュの列（F-414）。(列, 見出し, 小数の桁)
CACHE_TABLES = (("cref_per_req", "user-space cache references", 1),
                ("cmiss_per_req", "user-space cache misses", 1),
                ("l1dmiss_per_req", "user-space L1D read misses", 1))
# `--active`（F-414）の表。(列, 見出し, 小数の桁)
ACTIVE_TABLES = (("active", "connections whose sent bytes advanced (ss)", 1),
                 ("stuck_with_data", "upstream sockets holding unread data without progress (ss)", 1))
# `--active` の写しを取り始める時点（指定の秒数に対する割合）と、組の 2 回の間隔（秒）
SNAPSHOT_AT, SNAPSHOT_GAP = (0.35, 0.75), 0.25
# 負荷が指定の秒数のこの倍を越えて延びた回は `stretched`（B-677。止まった接続が負荷ツールを待たせた回）
STRETCH_FACTOR = 1.5
CLEAR, TLS, BACKEND = 18080, 18443, 18081
# `--h2-upstream` の h2c の上流（F-395）。(upstream の名前, ルートの接頭辞, nginx の待ち受けポート, `http2_chunk_size`。None は既定の 8k)
H2_UPSTREAMS = (("h2up", "u", 18082, None), ("h2up4k", "u4k", 18083, "4k"), ("h2up512", "u512", 18084, "512"))
# `--l4` の L4 のリスナー（F-397）。平文と TLS 終端（証明書は `[tls]` のもの）。上流はどちらも nginx の `BACKEND`（平文）
L4_CLEAR, L4_TLS = 18090, 18091
# `--h3-tls-upstream` の HTTPS（HTTP/1.1）の上流の nginx の待ち受け（F-409）
TLS_UPSTREAM = 18085
POST_BODY_1M = 1048576
# `--static` の大きさ別のファイル（F-412）。名前 → バイト数
STATIC_SIZES = {"16k": 16 << 10, "64k": 64 << 10, "100k": 100 << 10, "500k": 500 << 10, "1m": 1 << 20, "4m": 4 << 20}
# 上流の確かめの要求に付けるヘッダ。nginx はこのヘッダのある要求だけを記録する（計測の間の要求は記録しない）
PROBE_HEADER = "x-veil-ab-probe"
PROBE_LOG = "h2probe.log"
BODY_54K = 54576
POST_BODY = 102400
# `--ip-restriction` の一覧（F-337）。クライアント（127.0.0.1）は拒否リストを全部見て当たらず、許可リストの 4 つ目で当たる
IP_RESTRICTION = """
allowed_ips = ["10.0.0.0/8", "192.168.0.0/16", "172.16.0.0/12", "127.0.0.0/8", "::1"]
denied_ips = ["10.1.0.0/16", "192.168.100.0/24", "127.0.0.2"]"""


def cases(h2_upstream=False, l4=False, h3_tls_upstream=False, static=False, static_cache=False, static_pre=False,
          proxy_compressed=False):
    """(名前, 負荷ツール, URL) の一覧。"""
    out = []
    for size, name in (("3b", "3b.html"), ("54k", "index.html")):
        # `buffered` は `--buffered` のときだけ（F-374）
        for kind, prefix in (("file", "/"), ("proxy", "/p/"), ("buffered", "/b/")):
            clear = f"http://127.0.0.1:{CLEAR}{prefix}{name}"
            tls = f"https://127.0.0.1:{TLS}{prefix}{name}"
            out += [
                (f"h1_{kind}_{size}", "wrk", clear),
                (f"h1tls_{kind}_{size}", "wrk", tls),
                (f"h2c_{kind}_{size}", "h2load", clear),
                (f"h2_{kind}_{size}", "h2load", tls),
                (f"h3_{kind}_{size}", "h3load", tls),
            ]
    # `--h2-post` のときだけ: 本文（100 KB）を HEADERS の後から送る POST。HTTP/2 の下見（`h2_route_streaming_plan`）と
    # ストリーミングの本文の中継を通る
    out += [
        ("h2c_proxy_post100k", "h2load-post", f"http://127.0.0.1:{CLEAR}/p/3b.html"),
        ("h2_proxy_post100k", "h2load-post", f"https://127.0.0.1:{TLS}/p/3b.html"),
    ]
    # `--wasm` のときだけ: モジュールの付いた `Respond` のルート。`baseline_filter.wasm` はフィルタのローカル応答（クエリの和）を返し、
    # ほかのモジュールはルートの固定の応答になる
    path = "/baseline11?a=1&b=2"
    out += [
        ("h1_wasm_respond", "wrk", f"http://127.0.0.1:{CLEAR}{path}"),
        ("h2c_wasm_respond", "h2load", f"http://127.0.0.1:{CLEAR}{path}"),
        ("h2_wasm_respond", "h2load", f"https://127.0.0.1:{TLS}{path}"),
        ("h3_wasm_respond", "h3load", f"https://127.0.0.1:{TLS}{path}"),
    ]
    # `--compressed` のときだけ: 圧縮するルート（`/z/`）の 54KB の文書を gzip を受け付ける要求で取る（圧縮結果のキャッシュに
    # 当たる）。`--precompressed` のときだけ: 事前圧縮した兄弟（`index.html.gz`）のあるルート（`/pc/`）を同じ要求で取る（兄弟の
    # 表と兄弟の open_file_cache・本体のキャッシュに当たる。F-361）
    # `--content-only` のときだけ: open_file_cache の無い File のルート（`/c/`）の 54KB の文書（gzip を受け付けない）
    for kind, prefix in (("zfile", "/z/"), ("pcfile", "/pc/"), ("cfile", "/c/")):
        clear = f"http://127.0.0.1:{CLEAR}{prefix}index.html"
        tls = f"https://127.0.0.1:{TLS}{prefix}index.html"
        out += [
            (f"h1_{kind}_54k", "wrk", clear),
            (f"h1tls_{kind}_54k", "wrk", tls),
            (f"h2c_{kind}_54k", "h2load", clear),
            (f"h2_{kind}_54k", "h2load", tls),
            (f"h3_{kind}_54k", "h3load", tls),
        ]
    # HTTP/3 の 64 KiB を超える本文の中継（長い本文の列で送る経路。F-429・B-938）
    out.append(("h3_proxy_1m", "h3load", f"https://127.0.0.1:{TLS}/p/1m.bin"))
    # `--h2-upstream` のときだけ: 上流が h2c の転送（F-395）。クライアントは HTTP/1.1（wrk）と h2c（h2load）
    if h2_upstream:
        for name, tool, prefix, file in (
            ("h1_h2cup_3b", "wrk", "u", "3b.html"), ("h1_h2cup_54k", "wrk", "u", "index.html"),
            ("h1_h2cup4k_54k", "wrk", "u4k", "index.html"), ("h1_h2cup512_54k", "wrk", "u512", "index.html"),
            ("h2c_h2cup_3b", "h2load", "u", "3b.html"), ("h2c_h2cup_54k", "h2load", "u", "index.html"),
            ("h2c_h2cup512_54k", "h2load", "u512", "index.html"),
            # 大きい応答（溜めて 1 回で送る形と流す形の比較。B-1353・B-1354）
            ("h1_h2cup_1m", "wrk", "u", "1m.bin"), ("h2c_h2cup_1m", "h2load", "u", "1m.bin"),
        ):
            out.append((name, tool, f"http://127.0.0.1:{CLEAR}/{prefix}/{file}"))
    # `--l4` のときだけ: L4 の中継（平文・TLS 終端）。クライアントは wrk の HTTP/1.1 の接続の使い回し（F-397）
    if l4:
        for size, name in (("3b", "3b.html"), ("54k", "index.html")):
            out += [
                (f"l4_proxy_{size}", "wrk", f"http://127.0.0.1:{L4_CLEAR}/{name}"),
                (f"l4tls_proxy_{size}", "wrk", f"https://127.0.0.1:{L4_TLS}/{name}"),
            ]
    # `--h3-tls-upstream` のときだけ: HTTP/3 の下流 → HTTPS の上流（F-409）。POST は本文の大きさごとに、平文の上流の行と並べる。
    # 宛先の `post.html` は、nginx が本文を読み切ってから返す（`nginx_post_location`）
    if h3_tls_upstream:
        for size, name in (("3b", "3b.html"), ("54k", "index.html"), ("1m", "1m.bin")):
            out.append((f"h3_tlsup_proxy_{size}", "h3load", f"https://127.0.0.1:{TLS}/ts/{name}"))
        for label in ("post100k", "post1m"):
            out += [
                (f"h3_proxy_{label}", "h3load-post", f"https://127.0.0.1:{TLS}/p/post.html"),
                (f"h3_tlsup_{label}", "h3load-post", f"https://127.0.0.1:{TLS}/ts/post.html"),
            ]
    # `--static` のときだけ: veil が自分で配る大きさ別のファイル（F-412）。`h1_static_*` は比べる相手（sendfile の経路）
    if static:
        suffix = "_cached" if static_cache else ""
        for kind, tool, base, sizes in (
            ("h2c", "h2load", f"http://127.0.0.1:{CLEAR}", STATIC_SIZES),
            ("h2", "h2load", f"https://127.0.0.1:{TLS}", STATIC_SIZES),
            ("h1", "wrk", f"http://127.0.0.1:{CLEAR}", ("100k", "1m")),
            ("h3", "h3load", f"https://127.0.0.1:{TLS}", ("100k", "1m", "4m")),
        ):
            out += [(f"{kind}_static_{size}{suffix}", tool, f"{base}/s/{size}.bin") for size in sizes]
    # `--static-precompressed` のときだけ: 事前圧縮のルートの、丸ごと読む大きさのファイル（B-948）
    if static_pre:
        for kind, tool, base in (
            ("h2c", "h2load", f"http://127.0.0.1:{CLEAR}"),
            ("h2", "h2load", f"https://127.0.0.1:{TLS}"),
            ("h3", "h3load", f"https://127.0.0.1:{TLS}"),
        ):
            out += [(f"{kind}_static_{name}_100k", tool, f"{base}{path}")
                    for name, path in (("nopc", "/sn/100k.bin"), ("pcmiss", "/spc/100k.bin"), ("pchit", "/spc/sib.bin"))]
    # `--proxy-compressed` のときだけ: 圧縮を有効にした中継のルート（`/zp/`。B-1234）。`h1tls_` は圧縮の道に入る大きさだけ
    if proxy_compressed:
        for size, name in (("3b", "3b.html"), ("54k", "index.html"), ("1m", "1m.html")):
            clear = f"http://127.0.0.1:{CLEAR}/zp/{name}"
            tls = f"https://127.0.0.1:{TLS}/zp/{name}"
            out += [
                (f"h1_zproxy_{size}", "wrk", clear),
                (f"h2c_zproxy_{size}", "h2load", clear),
                (f"h2_zproxy_{size}", "h2load", tls),
                (f"h3_zproxy_{size}", "h3load", tls),
            ]
            if size != "3b":
                out.append((f"h1tls_zproxy_{size}", "wrk", tls))
        url = f"http://127.0.0.1:{CLEAR}/zp/1m.html"
        out += [(f"h2c_zproxy_1m_{enc}", "h2load", url) for enc in ("br", "zstd")]
        # 上流が `Content-Length` を付けない応答
        url = f"http://127.0.0.1:{CLEAR}/zp/nolen/1m.html"
        out += [("h1_zproxy_1m_nolen", "wrk", url), ("h2c_zproxy_1m_nolen", "h2load", url)]
    return out


def is_l4(name):
    """`--l4` の行か。"""
    return name.startswith(("l4_", "l4tls_"))


def l4_addr(url):
    """L4 のケースの URL が向くリスナーの `host:port`。"""
    return url.split("://", 1)[1].split("/", 1)[0]


def is_proxied(name):
    """上流の nginx が働くケースか（負荷の CPU を減らす）。"""
    return "_proxy_" in name or "_zproxy_" in name or "_h2cup" in name or "_tlsup_" in name


def h2_upstream_port(url):
    """`--h2-upstream` のケースの URL が向く上流のポート。それ以外の URL は None。"""
    for _, prefix, port, _ in H2_UPSTREAMS:
        if f":{CLEAR}/{prefix}/" in url:
            return port
    return None


def accept_encoding(name):
    """要求に付ける `Accept-Encoding` の値。付けないケースは None。"""
    if "_zproxy_" in name:
        # `--proxy-compressed` の方式の違いの行は、名前の末尾の方式だけを受け付ける
        return next((enc for enc in ("br", "zstd") if name.endswith(f"_{enc}")), "gzip")
    if any(kind in name for kind in ("_zfile_", "_pcfile_", "_nopc_", "_pcmiss_", "_pchit_")):
        return "gzip"
    return None


def accepts_gzip(name):
    """gzip を受け付ける要求で取るケースか（`--compressed`・`--precompressed`・`--static-precompressed`・
    `--proxy-compressed` の行）。"""
    return accept_encoding(name) == "gzip"


def write_config(path, work, threads, ktls, file_caches, access_log, ip_restriction=False, h2_post=False, wasm=None,
                 wasm_reuse=True, compressed=False, precompressed=False, content_only=False, buffered=False, h2_upstream=False, l4=False,
                 h3_tls_upstream=False, static=False, static_cache_rows=False, static_pre=False, proxy_compressed=False):
    # キャッシュ無しの静的配信は、HTTP/2・HTTP/3 が要求ごとに offload する（B-354 の経路）
    static_cache = """
[static_file_cache]
enabled = true
valid_duration_secs = 60
max_entries = 1024
max_file_size_bytes = 1048576
""" if file_caches else ""
    route_cache = """[route.open_file_cache]
enabled = true
valid_duration_secs = 60
max_entries = 1024
""" if file_caches else ""
    # 上流の nginx は `access_log off` のまま（測るのは veil の行の費用）
    access_log_section = f"""
[access_log]
enabled = true
format = "json"
file_path = "{access_log}"
""" if access_log else ""
    ip_rules = IP_RESTRICTION if ip_restriction else ""
    # `--h2-post` の POST は転送のルートだけが受ける（静的配信は GET・HEAD のまま）
    proxy_methods = '["HEAD", "GET", "POST"]' if h2_post or h3_tls_upstream else '["HEAD", "GET"]'
    # `--wasm`: 転送のルートと `/baseline11` の `Respond` のルートにモジュールを付ける（静的配信のルートには付けない）
    wasm_section = f"""
[wasm]
enabled = true

[[wasm.modules]]
name = "m"
path = "{wasm}"
instance_reuse = {str(wasm_reuse).lower()}
[wasm.modules.capabilities]
allow_send_local_response = true
allow_request_headers_read = true
allow_response_headers_read = true
allowed_properties = ["request.*", "plugin_data.*"]
""" if wasm else ""
    modules = 'modules = ["m"]\n' if wasm else ""
    respond_route = f"""
[[route]]
{modules}[route.conditions]
path = "/baseline11"
[route.action]
type = "Respond"
status = 200
body = "ok"
""" if wasm else ""
    # `--compressed`・`--precompressed` のルート（付けなければ構成は前と同じ）
    compressed_route = f"""
[[route]]
[route.conditions]
path = "/z/*"
[route.action]
type = "File"
path = "{work}/zw/"
[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
[route.compression]
enabled = true
preferred_encodings = ["gzip"]
gzip_level = 1
min_size = 1024
{route_cache}""" if compressed else ""
    precompressed_route = f"""
[[route]]
[route.conditions]
path = "/pc/*"
[route.action]
type = "File"
path = "{work}/pcw/"
precompressed = ["gzip"]
[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
{route_cache}""" if precompressed else ""
    # `--content-only`: 静的配信のルートと同じ文書を、open_file_cache を切ったルートで配る（本体のキャッシュはグローバルの値）
    content_route = f"""
[[route]]
[route.conditions]
path = "/c/*"
[route.action]
type = "File"
path = "{work}/www/"
[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
[route.open_file_cache]
enabled = false
""" if content_only else ""
    # `--buffered`: 上流の応答を溜めてから返す転送のルート（F-374。付けなければ構成は前と同じ）
    buffered_route = f"""
[[route]]
[route.conditions]
path = "/b/*"
[route.action]
type = "Proxy"
upstream = "backend"
[route.buffering]
mode = "full"
[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
""" if buffered else ""
    # `--proxy-compressed`: 圧縮を有効にした中継のルート（B-1234。付けなければ構成は前と同じ）。水準の鍵は書かない
    zproxy_route = f"""
[[route]]
[route.conditions]
path = "/zp/*"
[route.action]
type = "Proxy"
upstream = "backend"
[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
[route.compression]
enabled = true
preferred_encodings = ["zstd", "br", "gzip"]
min_size = 1024
""" if proxy_compressed else ""
    # `--h2-upstream`: 上流が h2c の upstream と転送のルート（F-395。付けなければ構成は前と同じ）
    h2_upstreams = "".join(f"""
[upstreams."{name}"]
algorithm = "round_robin"
servers = [{{ url = "http://127.0.0.1:{port}/", use_h2c = true }}]
""" for name, _, port, _ in H2_UPSTREAMS) if h2_upstream else ""
    h2_routes = "".join(f"""
[[route]]
[route.conditions]
path = "/{prefix}/*"
[route.action]
type = "Proxy"
upstream = "{name}"
[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
""" for name, prefix, _, _ in H2_UPSTREAMS) if h2_upstream else ""
    # `--l4`: 平文と TLS 終端の L4 のリスナー（F-397。付けなければ構成は前と同じ）
    l4_section = "".join(f"""
[[l4]]
name = "{name}"
listen = "127.0.0.1:{port}"
tls = "{mode}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{BACKEND}"
""" for name, port, mode in (("l4-clear", L4_CLEAR, "none"), ("l4-tls", L4_TLS, "terminate"))) if l4 else ""
    # `--h3-tls-upstream`: HTTPS（HTTP/1.1）の upstream と転送のルート（F-409。付けなければ構成は前と同じ）。`http2 = "off"` で
    # ALPN を `http/1.1` だけにする。証明書は道具が作る自己署名なので検証を切る（計測用）
    tls_upstream = f"""
[upstreams."tlsup"]
algorithm = "round_robin"
servers = ["https://127.0.0.1:{TLS_UPSTREAM}/"]
tls_insecure = true
http2 = "off"
""" if h3_tls_upstream else ""
    tls_route = f"""
[[route]]
[route.conditions]
path = "/ts/*"
[route.action]
type = "Proxy"
upstream = "tlsup"
[route.security]
allowed_methods = ["HEAD", "GET", "POST"]{ip_rules}
""" if h3_tls_upstream else ""
    # `--static`: 大きさ別のファイルのルート（F-412。付けなければ構成は前と同じ）。グローバルの本体のキャッシュは上で有効に
    # なり得るので、ルートで明示する。`--static-cache` は 4 MiB の行もキャッシュに入る上限にし、当たりの前提の
    # open_file_cache を `--no-file-caches` でも有効にする
    content_cache = f"""enabled = true
valid_duration_secs = 60
max_entries = 1024
max_file_size_bytes = {max(STATIC_SIZES.values())}
""" if static_cache_rows else "enabled = false\n"
    static_open_cache = """[route.open_file_cache]
enabled = true
valid_duration_secs = 60
max_entries = 1024
""" if static_cache_rows else route_cache
    static_route = f"""
[[route]]
[route.conditions]
path = "/s/*"
[route.action]
type = "File"
path = "{work}/sw/"
[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
{static_open_cache}[route.static_file_cache]
{content_cache}""" if static else ""
    # `--static-precompressed`: 事前圧縮なし（`/sn/`）・あり（`/spc/`）。どちらもキャッシュは無し（既定の構成。B-948）
    for prefix, pre in (("sn", ""), ("spc", 'precompressed = ["gzip"]\n')) if static_pre else ():
        static_route += f"""
[[route]]
[route.conditions]
path = "/{prefix}/*"
[route.action]
type = "File"
path = "{work}/sw/"
{pre}[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
[route.open_file_cache]
enabled = false
[route.static_file_cache]
enabled = false
"""
    path.write_text(f"""[server]
listen = "127.0.0.1:{TLS}"
listen_cleartext = "127.0.0.1:{CLEAR}"
enable_secure_redirect = false
http2_enabled = true
threads = {threads}

[logging]
level = "warn"

[performance]
huge_pages_enabled = false
reuseport_balancing = "kernel"

[tls]
cert_path = "{work}/cert.pem"
key_path = "{work}/key.pem"
ktls_enabled = {str(ktls).lower()}
ktls_fallback_enabled = true

[http3]
enabled = true
listen = "127.0.0.1:{TLS}"
{static_cache}{access_log_section}{wasm_section}
[upstreams."backend"]
algorithm = "round_robin"
servers = ["http://127.0.0.1:{BACKEND}/"]
{h2_upstreams}{tls_upstream}
[[route]]
{modules}[route.conditions]
path = "/p/*"
[route.action]
type = "Proxy"
upstream = "backend"
[route.security]
allowed_methods = {proxy_methods}{ip_rules}
{buffered_route}{h2_routes}{tls_route}{respond_route}{compressed_route}{precompressed_route}{content_route}{static_route}{zproxy_route}
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{work}/www/"
[route.security]
allowed_methods = ["HEAD", "GET"]{ip_rules}
{route_cache}{l4_section}""")


def nginx_version(binary):
    """`nginx -v` の版 (major, minor, patch)。"""
    r = subprocess.run([binary, "-v"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    return parse_nginx_version(r.stdout)


def parse_nginx_version(out):
    m = re.search(r"nginx version: [^/]+/(\d+)\.(\d+)\.(\d+)", out)
    if not m:
        raise SystemExit(f"could not read the nginx version from: {out.strip()!r}")
    return tuple(int(x) for x in m.groups())


def h2_servers(work, version, post):
    """平文の HTTP/2 の上流のサーバと、確かめの要求だけを書くログ。`http2 on;` は 1.25.1 から（前は `listen ... http2;`）。"""
    out = f"""    log_format abprobe '$server_protocol $server_port $status';
"""
    for _, _, port, chunk in H2_UPSTREAMS:
        if version >= (1, 25, 1):
            listen = f"listen 127.0.0.1:{port} reuseport;\n        http2 on;"
        else:
            listen = f"listen 127.0.0.1:{port} reuseport http2;"
        size = f"\n        http2_chunk_size {chunk};" if chunk else ""
        out += f"""    server {{
        {listen}{size}
        access_log {work}/{PROBE_LOG} abprobe if=$http_{PROBE_HEADER.replace("-", "_")};
        root {work}/up;{post}
    }}
"""
    return out


def nginx_post_location():
    """`--h3-tls-upstream` の POST の宛先（F-409）。静的ファイルへの POST の 405（`--h2-post`）は本文を読む前に返るので、veil は
    本文を送り切る前に応答を受けて上流の接続を捨てる（B-104）。要求ごとの接続と TLS のハンドシェイクを測らないように、
    proxy モジュールで本文を読み切ってから、平文のサーバの 3 バイトを返す。"""
    return f"""
        location ~ ^/(p/|ts/)?post\\.html$ {{
            client_max_body_size 2m;
            client_body_buffer_size 2m;
            rewrite ^ /3b.html break;
            proxy_method GET;
            proxy_pass_request_body off;
            proxy_set_header Content-Length "";
            proxy_pass http://127.0.0.1:{BACKEND};
        }}"""


def tls_server(work, post):
    """`--h3-tls-upstream` の HTTPS（HTTP/1.1）の上流のサーバ。証明書は `prepare` の作ったもの。"""
    return f"""    server {{
        listen 127.0.0.1:{TLS_UPSTREAM} ssl reuseport;
        ssl_certificate {work}/cert.pem;
        ssl_certificate_key {work}/key.pem;
        ssl_protocols TLSv1.2 TLSv1.3;
        root {work}/up;{post}{nginx_post_location()}
    }}
"""


def compressible_1m():
    """`--proxy-compressed` の 1 MiB の文書。行ごとに連番とそのハッシュの先頭を混ぜる（ほどほどに縮み、何度作っても同じ）。"""
    lines, size = [], 0
    while size < STATIC_SIZES["1m"]:
        token = hashlib.sha256(b"%d" % len(lines)).hexdigest()[:16].encode()
        lines.append(b"<p>veil %07d %s lorem ipsum dolor sit amet</p>\n" % (len(lines), token))
        size += len(lines[-1])
    return b"".join(lines)[:STATIC_SIZES["1m"]]


# 上流が長さを付けないようにする location。`ssi` は本文を書き換え得るので `Content-Length` を外す（`ssi_types` の既定は
# text/html。文書に SSI の命令は無い）
NGINX_NOLEN_LOCATION = """
        location ~ /nolen/ {
            ssi on;
        }"""


def check_upstream_headers(path, headers, length_expected):
    """`--proxy-compressed` の上流の応答が、veil の圧縮の道を通る形か。よければ None、だめなら理由。"""
    got = {k.lower(): v for k, v in headers}
    for name in ("cache-control", "content-range", "content-encoding"):
        if name in got:
            return f"{path}: the upstream sends {name}: {got[name]}"
    if not got.get("content-type", "").startswith("text/"):
        return f"{path}: the upstream content type is not text: {got.get('content-type')}"
    if ("content-length" in got) != length_expected:
        return f"{path}: Content-Length is {'missing' if length_expected else 'present'}"
    return None


def check_compress_upstream():
    """起動した nginx に直接聞いて、長さの有る・無い応答が意図どおりかを確かめる。違えば終わる。"""
    for path, length_expected in (("/zp/1m.html", True), ("/zp/nolen/1m.html", False)):
        conn = http.client.HTTPConnection("127.0.0.1", BACKEND, timeout=10)
        try:
            conn.request("GET", path, headers={"accept-encoding": "gzip"})
            response = conn.getresponse()
            response.read()
            reason = f"{path}: status {response.status}" if response.status != 200 else \
                check_upstream_headers(path, response.getheaders(), length_expected)
        finally:
            conn.close()
        if reason:
            raise SystemExit(f"--proxy-compressed upstream check failed: {reason}")


def write_nginx(path, work, workers, h2_post=False, h2_version=None, h3_tls_upstream=False, proxy_compressed=False):
    """`h2_version`（nginx の版）を渡すと `--h2-upstream` のサーバを足す。"""
    # `--h2-post`: 静的なファイルへの POST は 405 になるので、本文を読み捨てて同じファイルを返す
    post = "\n        error_page 405 =200 $uri;" if h2_post else ""
    h2 = h2_servers(work, h2_version, post) if h2_version else ""
    plain_post = nginx_post_location() if h3_tls_upstream else ""
    tls = tls_server(work, post) if h3_tls_upstream else ""
    nolen = NGINX_NOLEN_LOCATION if proxy_compressed else ""
    path.write_text(f"""worker_processes {workers};
daemon off;
pid {work}/nginx.pid;
error_log /dev/null;
events {{ worker_connections 8192; }}
http {{
    access_log off;
    sendfile on;
    tcp_nopush on;
    keepalive_timeout 65;
    keepalive_requests 1000000;
    client_body_temp_path {work}/nginx-tmp;
    proxy_temp_path {work}/nginx-tmp;
    fastcgi_temp_path {work}/nginx-tmp;
    uwsgi_temp_path {work}/nginx-tmp;
    scgi_temp_path {work}/nginx-tmp;
    server {{
        listen 127.0.0.1:{BACKEND} reuseport;
        root {work}/up;{post}{plain_post}{nolen}
    }}
{h2}{tls}}}
""")


def prepare(work, h2_post=False, compressed=False, precompressed=False, h2_upstream=False, h3_tls_upstream=False,
            static=False, static_pre=False, proxy_compressed=False):
    if static:
        # 圧縮の効かない乱数（F-412）
        (work / "sw").mkdir()
        for name, size in STATIC_SIZES.items():
            (work / "sw" / f"{name}.bin").write_bytes(os.urandom(size))
    if static_pre:
        # 兄弟（90 KiB ほど）は元のファイルの後に書く（B-948）
        (work / "sw" / "sib.bin").write_bytes(os.urandom(100 << 10))
        (work / "sw" / "sib.bin.gz").write_bytes(gzip.compress(os.urandom(90 << 10), 1, mtime=0))
    www, up = work / "www", work / "up"
    www.mkdir()
    # 圧縮の効く 54KB の文書（`--compressed`・`--precompressed`）。兄弟は元のファイルの後に書く（古い兄弟は使わない）
    text = b"".join(b"<p>veil %d lorem ipsum dolor sit amet</p>\n" % i for i in range(2000))[:BODY_54K]
    for flag, d in ((compressed, work / "zw"), (precompressed, work / "pcw")):
        if flag:
            d.mkdir()
            (d / "index.html").write_bytes(text)
    if precompressed:
        (work / "pcw" / "index.html.gz").write_bytes(gzip.compress(text, 6, mtime=0))
    (up / "p").mkdir(parents=True)
    (up / "b").mkdir()
    (work / "nginx-tmp").mkdir()
    h2_dirs = [up / prefix for _, prefix, _, _ in H2_UPSTREAMS] if h2_upstream else []
    if h3_tls_upstream:
        h2_dirs.append(up / "ts")
    for d in h2_dirs:
        d.mkdir()
    # 静的配信と上流で根を分ける（ルートを間違えると 404 で errs に出る）。上流は接頭辞の有無のどちらでも返す
    for d in [www, up, up / "p", up / "b"] + h2_dirs:
        (d / "3b.html").write_bytes(b"abc")
        (d / "index.html").write_bytes(b"x" * BODY_54K)
    # `--proxy-compressed` の上流の文書。veil が接頭辞を残しても外しても返せる場所に置く
    if proxy_compressed:
        doc = compressible_1m()
        for d in (up, up / "zp"):
            (d / "nolen").mkdir(parents=True)
            (d / "3b.html").write_bytes(b"abc")
            (d / "index.html").write_bytes(b"x" * BODY_54K)
            (d / "1m.html").write_bytes(doc)
            (d / "nolen" / "1m.html").write_bytes(doc)
    # `h3_proxy_1m`・`h3_tlsup_proxy_1m` の上流のファイル（圧縮の効かない乱数。F-429）
    big = os.urandom(STATIC_SIZES["1m"])
    for d in [up, up / "p"] + ([up / "ts"] if h3_tls_upstream else []) + ([up / "u"] if h2_upstream else []):
        (d / "1m.bin").write_bytes(big)
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", work / "key.pem",
         "-out", work / "cert.pem", "-days", "2", "-subj", "/CN=localhost"],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    if h2_post or h3_tls_upstream:
        (work / "post.bin").write_bytes(b"y" * POST_BODY)
    if h3_tls_upstream:
        (work / "post1m.bin").write_bytes(b"y" * POST_BODY_1M)


def parse_wrk(out, secs):
    # wrk の Requests/sec は gettimeofday の差で割る。WSL2 の壁時計は約 29 秒ごとに合わせて 1.6 秒ほど戻ることがあり（B-357）、4 秒の実行が
    # 2.4 秒に見えて 1.7 倍の値になる（CPU/要求はその分小さく見える）。要求数を設定の秒数で割る
    reqs = int(re.search(r"(\d+) requests in ", out).group(1))
    rps = reqs / secs
    p99 = 0.0
    m = re.search(r"^\s*99%\s+([0-9.]+)(us|ms|s)\s*$", out, re.M)
    if m:
        p99 = float(m.group(1)) * {"us": 1, "ms": 1000, "s": 1000000}[m.group(2)]
    errs = sum(int(x) for x in re.findall(r"(?:connect|read|write) (\d+)", out))
    # wrk の timeout は gettimeofday の差。時計が戻るとその瞬間に処理中の全接続を数える（WSL2 は 30 秒ごとに約 75 ms 戻る）
    m = re.search(r"timeout (\d+)", out)
    timeouts = int(m.group(1)) if m else 0
    m = re.search(r"Non-2xx or 3xx responses: (\d+)", out)
    return rps, p99, errs + (int(m.group(1)) if m else 0), timeouts, reqs


def parse_h2load(out):
    rps = float(re.search(r"finished in [^,]+, ([0-9.]+) req/s", out).group(1))
    m = re.search(r"(\d+) failed, (\d+) errored, (\d+) timeout", out)
    errs = sum(int(x) for x in m.groups()) if m else 0
    m = re.search(r"status codes: \d+ 2xx, (\d+) 3xx, (\d+) 4xx, (\d+) 5xx", out)
    # 要求数は h2load の `requests: N total, N started, N done, N succeeded, ...` の succeeded（応答を受けて成功した要求）。
    # done は失敗・エラー・取り消した要求も含む。-D の終わりに取り消した要求や止まった接続の分をサーバの仕事として数えない
    mr = re.search(r"requests: \d+ total, \d+ started, \d+ done, (\d+) succeeded", out)
    reqs = int(mr.group(1)) if mr else None
    return rps, 0.0, errs + (sum(int(x) for x in m.groups()) if m else 0), 0, reqs


def mean_latency_us(tool, out):
    """負荷の道具の出力の平均の応答時間（マイクロ秒）。出ていない・0 なら None（F-414）。"""
    duration = r"([0-9.]+)(us|ms|s|m)"
    if tool == "wrk":
        # `Thread Stats` の行（`Latency Distribution` は数が続かないので当たらない）
        m = re.search(rf"^\s*Latency\s+{duration}\s", out, re.M)
    else:
        # tools/perf/h3load は 1 行に `mean X` を書く
        m = re.search(rf"^time for request: min .*?\bmean {duration}", out, re.M)
        if not m:
            # h2load は列の見出しの行を持つ。版で列が増えるので、見出しの `mean` の位置を使う（見出しが無ければ 3 列目）
            head = re.search(r"^\s+(min\s+max\s.*)$", out, re.M)
            names = head.group(1).split() if head else []
            column = names.index("mean") if "mean" in names else 2
            line = re.search(r"^time for request:\s+(.*)$", out, re.M)
            values = line.group(1).split() if line else []
            m = re.fullmatch(duration, values[column]) if column < len(values) else None
    if not m:
        return None
    return float(m.group(1)) * TIME_UNITS_US[m.group(2)] or None


def littles_cell(rps, mean_us):
    """列 `littles` の値（リトルの法則: 処理量 × 平均の応答時間）。"""
    return "-" if not rps or mean_us is None else f"{rps * mean_us / 1e6:.1f}"


def heavy_per_request(name):
    """1 要求が重い行（1 MiB を圧縮する中継）か。圧縮 1 回が CPU 数十 ms なので、同時の数を `--conns` 本に抑える
    （`--streams` 倍にすると 1 要求の待ちが測る窓より長くなり、完了が数えられない）。"""
    return "_zproxy_1m" in name


def avg_body_bytes(tool, out, reqs):
    """負荷の道具の出力から、成功した要求あたりの応答の本文のバイト数（整数）。取れなければ None。
    wrk は本文だけの量を出さないので、読んだ量（ヘッダ込み）で割る。"""
    if not reqs:
        return None
    if tool == "wrk":
        m = re.search(r"requests in [^,]+, ([0-9.]+)([KMGT]?)B read", out)
        return round(float(m.group(1)) * 1024 ** ("", "K", "M", "G", "T").index(m.group(2)) / reqs) if m else None
    m = re.search(r"^traffic: .*\((\d+)\) data\s*$", out, re.M)
    return round(int(m.group(1)) / reqs) if m else None


def load_cmd(args, name, tool, url, secs):
    streams = str(1 if heavy_per_request(name) else args.streams)
    # 転送の行は上流に CPU を渡すぶん負荷の CPU を減らす（静的配信の行は上流が眠っているので 12・13 も使える）
    proxied = is_proxied(name)
    pin = ["taskset", "-c", args.proxy_load_cpus if proxied else args.load_cpus]
    t = str(args.proxy_load_threads if proxied else args.load_threads)
    if tool == "wrk":
        gz = ["-H", "Accept-Encoding: gzip"] if accepts_gzip(name) else []
        return pin + ["wrk", "-t", t, "-c", str(args.conns), "-d", f"{secs}s", "--latency"] + gz + [url], \
            lambda out: parse_wrk(out, secs)
    encoding = accept_encoding(name)
    gz = ["-H", f"accept-encoding: {encoding}"] if encoding else []
    if tool == "h2load":
        return pin + ["h2load", "-t", t, "-c", str(args.conns), "-m", streams, "-D", str(secs)] + gz + [url], \
            parse_h2load
    if tool == "h2load-post":
        return pin + ["h2load", "-t", t, "-c", str(args.conns), "-m", streams, "-D", str(secs), "-d",
                      str(args.post_body), url], parse_h2load
    if tool == "h3load-post":
        # `--h3-tls-upstream` の POST（F-409）。本文を送れるのは h2load だけ（`tools/perf/h3load` の `-d` は秒数）
        body = args.post_body.with_name("post1m.bin") if name.endswith("_post1m") else args.post_body
        return pin + [args.h3load, "--alpn-list=h3", "-t", t, "-c", str(args.conns), "-m", streams, "-D", str(secs),
                      "-d", str(body), url], parse_h2load
    if Path(args.h3load).name.startswith("h2load"):
        return pin + [args.h3load, "--alpn-list=h3", "-t", t, "-c", str(args.conns), "-m", streams, "-D", str(secs)] \
            + gz + [url], parse_h2load
    return pin + [args.h3load, "-t", t, "-c", str(args.conns), "-m", streams, "-d", str(secs)] + gz + [url], \
        parse_h2load


def active_ports(name, tool, url):
    """(veil の受け口の番号, veil から上流へのポート番号)。分からない側は None（F-414）。HTTP/3 の受け口は UDP なので数えない。"""
    listen = None if tool.startswith("h3") else int(url.split("://", 1)[1].split("/", 1)[0].rsplit(":", 1)[1])
    if "_tlsup_" in name:
        upstream = TLS_UPSTREAM
    else:
        upstream = h2_upstream_port(url) or (BACKEND if is_l4(name) or any(
            kind in name for kind in ("_proxy_", "_zproxy_", "_buffered_")) else None)
    return listen, upstream


def parse_ss(out):
    """`ss -tinHO state established` の出力 → {(手元, 相手): (Recv-Q, bytes_sent, bytes_received)}。"""
    sockets = {}
    for line in out.splitlines():
        f = line.split()
        if len(f) < 4 or not f[0].isdigit():
            continue
        sent, received = (int(m.group(1)) if (m := re.search(rf"\b{k}:(\d+)", line)) else 0
                          for k in ("bytes_sent", "bytes_received"))
        sockets[f[2], f[3]] = (int(f[0]), sent, received)
    return sockets


def snapshot(port_filter):
    """`ss` の写し 1 回。取れなければ None（理由は 1 回だけ出す）。"""
    try:
        r = subprocess.run(["ss", "-tinHO", "state", "established", port_filter], stdout=subprocess.PIPE,
                           stderr=subprocess.PIPE, text=True, timeout=10)
    except (OSError, subprocess.TimeoutExpired) as e:
        note_no_active(f"ss failed: {e}")
        return None
    if r.returncode:
        note_no_active(f"ss failed: {r.stderr.strip()[-200:]}")
        return None
    return parse_ss(r.stdout)


def moved_count(first, second):
    """2 回の写しの両方に在り、送信バイト数が進んだ接続の数。"""
    return sum(k in first and v[1] != first[k][1] for k, v in second.items())


def stuck_count(first, second):
    """未読（Recv-Q）を残したまま、2 回の写しの間で何も変わらないソケットの数。"""
    return sum(k in first and v[0] > 0 and v == first[k] for k, v in second.items())


_noted_active = set()


def note_no_active(reason):
    if reason not in _noted_active:
        _noted_active.add(reason)
        print(f"note: {reason}; active and stuck_with_data will be '-'", file=sys.stderr, flush=True)


class Sampler:
    """`--active` の写し（F-414）。`run(stop)` を負荷の間の別スレッドで走らせる。"""

    def __init__(self, ports, duration):
        listen, upstream = ports
        self.filters = [None if listen is None else f"( sport = :{listen} )",
                        None if upstream is None else f"( dport = :{upstream} )"]
        self.duration = duration
        self.values = [[], []]  # 組ごとの (受け口の動いた数, 上流の止まった数)

    def run(self, stop):
        start = time.monotonic()
        for at in SNAPSHOT_AT:
            if stop.wait(max(0.0, start + self.duration * at - time.monotonic())):
                return
            first = [f and snapshot(f) for f in self.filters]
            if stop.wait(SNAPSHOT_GAP):
                return
            second = [f and snapshot(f) for f in self.filters]
            if stop.is_set():
                return  # 2 回目の写しの前に負荷が終わった組は、動きを数えない
            for i, count in enumerate((moved_count, stuck_count)):
                if first[i] is not None and second[i] is not None:
                    self.values[i].append(count(first[i], second[i]))

    def cells(self):
        return [f"{sum(v) / len(v):.1f}" if v else "-" for v in self.values]


# 暖機の上限の秒数。要求の数で終える暖機は、遅い行・止まったサーバでは終わらないことがある（B-925）
WARMUP_LIMIT_S = 30


def warmup_cmd(args, name, tool, url):
    """暖機の命令。h2load は時間で止まると途中の要求を捨てて切るので、要求の数（`-n`）で終える（B-925）。
    時間でしか止められない wrk・`tools/perf/h3load` は 1 秒のまま。"""
    cmd, parse = load_cmd(args, name, tool, url, 1)
    if "-D" in cmd:
        i = cmd.index("-D")
        if heavy_per_request(name):
            count = args.conns * 2  # 1 接続 1 本で 2 要求ずつ
        else:
            per_stream = 2 if tool.endswith("-post") else 20  # POST は本文が大きい
            count = args.conns * args.streams * per_stream
        cmd[i:i + 2] = ["-n", str(count)]
    return cmd, parse


def run_warmup(args, case, no_result=None):
    """暖機を回して結果を捨てる。上限の秒数に達したら負荷を打ち切り、警告を 1 行出して戻る（測る窓へ進む）。"""
    cmd, parse = warmup_cmd(args, *case)
    try:
        run_load(cmd, parse, no_result, timeout=WARMUP_LIMIT_S)
    except subprocess.TimeoutExpired:
        print(f"warning: the warmup for {case[0]} did not finish in {WARMUP_LIMIT_S} s and was cut off; measuring anyway",
              file=sys.stderr, flush=True)


def run_load(cmd, parse, no_result=None, during=None, timeout=None):
    """負荷を回し、(解析した値, 負荷ツールの出力, 実行の秒数) を返す。秒数は単調時計で測る（壁時計は WSL2 で戻る。B-357）。

    `no_result` を渡すと、出力を解析できない回（接続できないなど）は実行を止めずにその値を返す（F-397）。
    `during(stop)` を渡すと、負荷の間の別スレッドで呼ぶ（`stop` は負荷が終わると立つ。秒数には入らない。F-414）。
    `timeout` は `during` の無いときだけ効く（超えると負荷ツールを止めて `subprocess.TimeoutExpired`。B-925）。"""
    t0 = time.monotonic()
    if during is None:
        out = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=timeout).stdout
        elapsed = time.monotonic() - t0
    else:
        stopped = threading.Event()
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        thread = threading.Thread(target=during, args=(stopped,))
        thread.start()
        try:
            out = proc.communicate()[0]
            elapsed = time.monotonic() - t0
        finally:
            stopped.set()
            thread.join()
    try:
        return parse(out), out, elapsed
    except AttributeError:
        if no_result is not None:
            return no_result, out, elapsed
        raise SystemExit(f"could not parse the load tool output:\n{out[-1500:]}")


class ProbeError(Exception):
    """上流が HTTP/2 で話したことを確かめられなかった（そのケースは失敗にする）。"""


def check_probe(lines, port):
    """確かめの要求の nginx のログの行を調べる。よければ None、だめなら理由。"""
    if not lines:
        return "the probe request did not reach any of the HTTP/2 upstream servers"
    for line in lines:
        got = line.split()
        if got != ["HTTP/2.0", str(port), "200"]:
            return f"expected 'HTTP/2.0 {port} 200' (protocol, upstream port, status) in the nginx log, got '{line}'"
    return None


def probe_upstream(tool, url, log, port):
    """ケースのクライアントと同じプロトコルで 1 要求を送り、nginx が HTTP/2 で受けたことを確かめる。違えば ProbeError。"""
    before = log.stat().st_size if log.exists() else 0
    try:
        if tool == "h2load":
            subprocess.run(["h2load", "-n", "1", "-c", "1", "-H", f"{PROBE_HEADER}: 1", url],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
        else:
            host, path = url.split("://", 1)[1].split("/", 1)
            conn = http.client.HTTPConnection(host, timeout=10)
            try:
                conn.request("GET", "/" + path, headers={PROBE_HEADER: "1"})
                conn.getresponse().read()
            finally:
                conn.close()
    except (OSError, http.client.HTTPException, subprocess.TimeoutExpired) as e:
        raise ProbeError(f"the probe request failed: {e!r}")
    # nginx は応答を送り終えてから記録するので、少し待つ
    end = time.monotonic() + 2
    while True:
        text = log.read_bytes()[before:].decode(errors="replace") if log.exists() else ""
        if text.endswith("\n") or time.monotonic() > end:
            break
        time.sleep(0.02)
    reason = check_probe(text.splitlines(), port)
    if reason:
        raise ProbeError(reason)


def mark_stretched(elapsed, duration, errors, timeouts):
    """延びた回か（B-677）。指定の秒数の 1.5 倍を越えて走った回、またはエラー・タイムアウトの数が 0 でない回。"""
    if elapsed is not None and elapsed > duration * STRETCH_FACTOR:
        return True
    return bool(errors) or bool(timeouts)


def row_stretched(row):
    """TSV の 1 行が外す回か。`stretched` の列があればそれに従い、無い古い TSV はエラー・タイムアウトの数だけで決める。"""
    flag = row.get("stretched")
    if flag in ("0", "1"):
        return flag == "1"
    return any((num(row.get(k)) or 0) > 0 for k in ("errors", "wrk_timeouts"))


def split_rows(rows):
    """(中央値などに使う行, 外す行)。"""
    kept = [r for r in rows if not row_stretched(r)]
    cut = [r for r in rows if row_stretched(r)]
    return kept, cut


def cut_counts(cut, name):
    """ケース `name` で外した回数の (base, new)。"""
    return tuple(sum(r["case"] == name and r["target"] == t for r in cut) for t in ("base", "new"))


def paired_wins(base, new):
    """同じラウンドの両側が残っている組だけで、new の rps が勝った数と組の数を返す。"""
    nb = {r["round"]: float(r["rps"]) for r in base}
    nn = {r["round"]: float(r["rps"]) for r in new}
    rounds = [k for k in nb if k in nn]
    return sum(nb[k] < nn[k] for k in rounds), len(rounds)


def stop(proc):
    proc.send_signal(signal.SIGTERM)
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


# 止めた veil の待ち受けが閉じるのを待つ上限の秒数と、確かめる間隔
CLOSE_LIMIT_S, CLOSE_POLL_S = 15.0, 0.1


def wait_closed(addr):
    """`addr` へつながらなくなるまで待つ。上限まで開いたままなら False（次の「already in use」の検査で止まる）。"""
    # io_uring の後片付けはプロセスの終了より後になり得て、SIGKILL と wait() の後も待ち受けがしばらく開いたままになる
    end = time.monotonic() + CLOSE_LIMIT_S
    while port_open(addr):
        if time.monotonic() >= end:
            print(f"warning: {addr} is still open {CLOSE_LIMIT_S:.0f} s after the server was stopped", file=sys.stderr,
                  flush=True)
            return False
        time.sleep(CLOSE_POLL_S)
    return True


_noted = False


def note_no_counters(reason):
    """命令数が数えられない理由を 1 回だけ出す（その列は `-`）。"""
    global _noted
    if not _noted:
        _noted = True
        print(f"note: instruction counters unavailable ({reason}); insn_per_req and cycles_per_req will be '-'",
              file=sys.stderr, flush=True)


_noted_proc = set()


def note_no_proc(what, reason):
    """/proc から取れない理由を種類ごとに 1 回だけ出す（その列は `-`）。"""
    if what not in _noted_proc:
        _noted_proc.add(what)
        print(f"note: {what} unavailable ({reason}); the columns will be '-'", file=sys.stderr, flush=True)


def proc_fields(path):
    """`名前: 値` の行の並ぶ /proc のファイルを辞書にする。"""
    with open(path) as f:
        return dict(line.split(":", 1) for line in f if ":" in line)


def read_syscalls(pid):
    """プロセス全体（終わったスレッドの分も含む。子プロセスは含まない）の (syscr, syscw)。取れなければ None。"""
    try:
        fields = proc_fields(f"/proc/{pid}/io")
        return int(fields["syscr"]), int(fields["syscw"])
    except (OSError, KeyError, ValueError) as e:
        note_no_proc("syscall counts (syscr_per_req, syscw_per_req)", e)
        return None


def read_switches(pid):
    """スレッドごとの {tid: (自発, 非自発)} の文脈の切り替えの数。取れなければ None。"""
    out, error = {}, "no threads"
    try:
        tids = os.listdir(f"/proc/{pid}/task")
    except OSError as e:
        tids, error = [], e
    for tid in tids:
        try:
            fields = proc_fields(f"/proc/{pid}/task/{tid}/status")
            out[tid] = (int(fields["voluntary_ctxt_switches"]), int(fields["nonvoluntary_ctxt_switches"]))
        except (OSError, KeyError, ValueError) as e:
            error = e  # 一覧の後に終わったスレッド
    if not out:
        note_no_proc("context switch counts (vcsw_per_req, ivcsw_per_req)", error)
        return None
    return out


def switch_delta(before, after):
    """区間の (自発, 非自発) の増え。スレッドごとの差の合計（区間の中で作られたスレッドは 0 からの分。区間の中で
    終わったスレッドの分は読めないので入らない）。"""
    return tuple(sum(v[i] - before.get(tid, (0, 0))[i] for tid, v in after.items()) for i in (0, 1))


def kernel_side_cells(sys0, sys1, sw0, sw1, k0, k1, n):
    """末尾の列 `syscr_per_req` … `kinsn_per_req` の値（`n` は要求数。取れなかった物は `-`）。"""
    cells = ["-", "-"] if sys0 is None or sys1 is None else [f"{(sys1[i] - sys0[i]) / n:.4f}" for i in (0, 1)]
    cells += ["-", "-"] if sw0 is None or sw1 is None else [f"{d / n:.4f}" for d in switch_delta(sw0, sw1)]
    cells.append("-" if k0 is None else f"{(k1 - k0) / n:.0f}")
    return cells


_noted_cache = set()


def open_cache(pid):
    """キャッシュのカウンタ（F-414）。開けないイベントは理由を 1 回ずつ出す。"""
    counters, failed = istat.open_cache_counters(pid)
    for kind, reason in failed.items():
        if kind not in _noted_cache:
            _noted_cache.add(kind)
            print(f"note: cache counter unavailable ({reason}); {kind}_per_req will be '-'", file=sys.stderr, flush=True)
    return counters


def cache_cells(before, after, n):
    """列 `cref_per_req`・`cmiss_per_req`・`l1dmiss_per_req`（数えられなかった物は `-`）。"""
    cells = []
    for kind, _, _ in istat.CACHE_EVENTS:
        ok = before is not None and after is not None and kind in before and kind in after
        cells.append(f"{(after[kind] - before[kind]) / n:.1f}" if ok else "-")
    return cells


def measure(args, binary, config, target, rnd, case, writer):
    name, tool, url = case
    addr = f"127.0.0.1:{CLEAR}"
    if port_open(addr):
        raise SystemExit(f"{addr} is already in use")  # 残ったサーバを測らない（B-218）
    srv = subprocess.Popen(
        ["taskset", "-c", args.server_cpus, binary, "-c", str(config)],
        env=dict(os.environ, **args.side_env.get(target, {})),
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        wait_port(addr, srv)
        if is_l4(name):
            wait_port(l4_addr(url), srv)
        # L4 の行は、測れない回（中継が止まるなど）でも実行を続けて、外す回として残す（rps 0・要求 0・エラー 1）
        no_result = (0.0, 0.0, 1, 0, 0) if is_l4(name) else None
        time.sleep(0.3)
        port = h2_upstream_port(url)
        if port:
            probe_upstream(tool, url, config.parent / PROBE_LOG, port)
        run_warmup(args, case, no_result)  # 暖機（キャッシュと上流のプールを埋める）
        cmd, parse = load_cmd(args, name, tool, url, args.duration)
        # 暖機の後（ワーカーのスレッドが出そろってから）に命令数のカウンタを開く
        counters = istat.open_counters(srv.pid)
        if counters is None:
            note_no_counters(istat.last_reason)
        # 核の側の命令数（F-413）。開けない機械では黙って `-`
        kcounters = istat.open_kernel_counters(srv.pid) if counters else None
        ccounters = open_cache(srv.pid) if counters else None
        u0, s0 = cpu_ticks(srv.pid)
        sys0, sw0 = read_syscalls(srv.pid), read_switches(srv.pid)
        i0 = counters.read() if counters else None
        k0 = kcounters.read() if kcounters else None
        c0 = ccounters.read() if ccounters else None
        sampler = Sampler(active_ports(name, tool, url), args.duration) if args.active else None
        (rps, p99, errs, timeouts, reqs), raw, elapsed = run_load(cmd, parse, no_result, sampler and sampler.run)
        i1 = counters.read() if counters else None
        k1 = kcounters.read() if kcounters else None
        c1 = ccounters.read() if ccounters else None
        sys1, sw1 = read_syscalls(srv.pid), read_switches(srv.pid)
        u1, s1 = cpu_ticks(srv.pid)
        for c in (counters, kcounters, ccounters):
            if c:
                c.close()
    finally:
        stop(srv)
        wait_closed(addr)
        if args.access_log:
            Path(args.access_log).unlink(missing_ok=True)  # ケースごとに消す（tmpfs に置くと積もった分がメモリを食う）
    # 要求数は負荷ツールが数えた終わった要求の数。取れないときだけ rps × 指定の秒数の見積りへ戻す（B-608）
    n = max(float(reqs) if reqs is not None else rps * args.duration, 1.0)
    insn, cycles = ("-", "-") if i0 is None else (f"{(i1[0] - i0[0]) / n:.0f}", f"{(i1[1] - i0[1]) / n:.0f}")
    row = [rnd, target, name, f"{rps:.0f}", f"{p99:.0f}", errs, timeouts, f"{(u1 - u0 + s1 - s0) * 1e6 / n:.2f}",
           f"{(u1 - u0) * 1e6 / n:.2f}", f"{(s1 - s0) * 1e6 / n:.2f}", insn, cycles, f"{elapsed:.2f}"]
    kernel_side = kernel_side_cells(sys0, sys1, sw0, sw1, k0, k1, n)
    stretched = mark_stretched(elapsed, args.duration, errs, timeouts)
    if is_l4(name) and not reqs:
        # 要求が 0 件の回は、要求あたりの値が無い。エラーの数が 0 でも外す（F-397）
        stretched = True
        row[COLUMNS.index("cpu_us_per_req"):COLUMNS.index("elapsed_s")] = ["-"] * 5
        kernel_side = ["-"] * len(kernel_side)
        c0 = None
    row.append(int(stretched))
    row += kernel_side
    row.append(littles_cell(rps, mean_latency_us(tool, raw)))
    row += cache_cells(c0, c1, n)
    row += sampler.cells() if sampler else ["-", "-"]
    if stretched:
        # 止まり方を後から調べられるよう、外す回の負荷ツールの出力を `--out` の横に残す（やり直しはしない）
        raw_dir = Path(f"{args.out}.raw")
        raw_dir.mkdir(parents=True, exist_ok=True)
        (raw_dir / f"{rnd}-{target}-{name}.txt").write_text(raw)
    writer.writerow(row)
    print("\t".join(str(x) for x in row), flush=True)
    if "_zproxy_" in name:
        # 応答が圧縮されたかの割合を、行の結果から読めるようにする（TSV の列は変えない）
        size = avg_body_bytes(tool, raw, reqs)
        if size is not None:
            print(f"note: {target} {name} avg_body_bytes={size}", file=sys.stderr, flush=True)


def build_syscount(out):
    """`--count` の計数ライブラリを `out`（絶対パス）へビルドする。できなければ理由を出して終わる（F-414）。"""
    cc = shutil.which("cc")
    if not cc:
        raise SystemExit("note: --count needs a C compiler and `cc` was not found; nothing was counted")
    source = Path(__file__).resolve().parent / "syscount.c"
    r = subprocess.run([cc, "-O2", "-shared", "-fPIC", "-Wall", "-Wextra", "-o", str(out), str(source), "-ldl"],
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if r.returncode:
        raise SystemExit(f"note: building {source.name} failed; nothing was counted\n{r.stdout[-1500:]}")


def library_loaded(pid, library):
    """プロセスが `library` を読み込んでいるか（静的リンクのバイナリには `LD_PRELOAD` が効かない）。"""
    try:
        with open(f"/proc/{pid}/maps") as f:
            return any(line.rstrip("\n").endswith(str(library)) for line in f)
    except OSError:
        return False


def read_syscount(path):
    """共有ファイルの全スレッドの合計（`SYSCOUNT_NAMES` の順）。読めなければ None。"""
    try:
        raw = Path(path).read_bytes()
    except OSError:
        return None
    if len(raw) != SYSCOUNT_ROWS * SYSCOUNT_COLS * 8:
        return None
    v = struct.unpack(f"{len(raw) // 8}Q", raw)
    return [sum(v[r * SYSCOUNT_COLS + c] for r in range(1, SYSCOUNT_ROWS)) for c in range(len(SYSCOUNT_NAMES))]


def count_cells(before, after, reqs):
    """要求あたりの値の列。数えられていない（読めない・全部 0・要求が 0 件）なら None（0 を出さない）。"""
    if before is None or after is None or not reqs:
        return None
    delta = [a - b for b, a in zip(before, after)]
    if not any(delta):
        return None
    return [f"{d / reqs:.4f}" for d in delta]


_noted_count = set()


def note_no_count(reason):
    """数えの表を出せない理由を 1 回だけ出す。"""
    if reason not in _noted_count:
        _noted_count.add(reason)
        print(f"note: {reason}; no syscall counts for it", file=sys.stderr, flush=True)


def measure_count(args, binary, library, config, target, rnd, case, writer):
    """`--count` の 1 回（F-414）。処理量・命令数は取らない。"""
    name, tool, url = case
    addr = f"127.0.0.1:{CLEAR}"
    if port_open(addr):
        raise SystemExit(f"{addr} is already in use")
    counter_file = config.parent / "syscount.bin"
    counter_file.unlink(missing_ok=True)
    extra = dict(args.side_env.get(target, {}), LD_PRELOAD=str(library), VEIL_SYSCOUNT_FILE=str(counter_file))
    srv = subprocess.Popen(["taskset", "-c", args.server_cpus, binary, "-c", str(config)], env=dict(os.environ, **extra),
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_port(addr, srv)
        if is_l4(name):
            wait_port(l4_addr(url), srv)
        no_result = (0.0, 0.0, 1, 0, 0)
        time.sleep(0.3)
        port = h2_upstream_port(url)
        if port:
            probe_upstream(tool, url, config.parent / PROBE_LOG, port)
        run_warmup(args, case, no_result)
        if not library_loaded(srv.pid, library):
            note_no_count(f"the preload library was not loaded into the {target} server (a statically linked binary?)")
            return
        cmd, parse = load_cmd(args, name, tool, url, args.duration)
        before = read_syscount(counter_file)
        (_, _, errs, _, reqs), _, _ = run_load(cmd, parse, no_result)
        after = read_syscount(counter_file)
    finally:
        stop(srv)
        wait_closed(addr)
        if args.access_log:
            Path(args.access_log).unlink(missing_ok=True)
    cells = count_cells(before, after, reqs)
    if cells is None:
        note_no_count(f"nothing was counted for {name} on the {target} side (no requests, or no call went through libc)")
        return
    row = [rnd, target, name, reqs, errs] + cells
    writer.writerow(row)
    print("\t".join(str(x) for x in row), flush=True)


def summarize_syscounts(rows):
    """`--count` の TSV の要約（要求あたりの中央値と new/base の比）。両側とも 0 の行は出さない。"""
    names = list(dict.fromkeys(r["case"] for r in rows))
    print("system calls per request (--count: preload library; median; ratio = new/base; do not read throughput from "
          "these runs)")
    print(f"{'case':<20}{'counter':<22}{'base':>12}{'new':>12}{'ratio':>10}")
    labels = {"io_uring_wait": "io_uring_enter wait", "io_uring_errors": "io_uring_enter errors", "sqe": "SQEs"}
    for name in names:
        for key in SYSCOUNT_NAMES:
            med = []
            for t in ("base", "new"):
                v = [x for x in (num(r.get(key)) for r in rows if r["case"] == name and r["target"] == t) if x is not None]
                med.append(statistics.median(v) if v else None)
            if not any(med):
                continue
            b, n = med
            label = labels.get(key) or key.replace("_calls", " calls").replace("_ok", " ok").replace("_eagain", " EAGAIN")
            cells = "".join(f"{'-':>12}" if v is None else f"{v:>12.4f}" for v in med)
            ratio = f"{n / b:.4f}" if b and n is not None else "-"
            print(f"{name:<20}{label:<22}{cells}{ratio:>10}")
    errors = {}
    for r in rows:
        errors[r["case"], r["target"]] = errors.get((r["case"], r["target"]), 0) + int(r["errors"])
    for (name, t), n in errors.items():
        if n:
            print(f"note: {name} ({t}) had {n} errors during the counted run")


def num(value):
    """TSV の値を数にする。無い列・`-`・空は None（新しい列の無い古い TSV も読む）。"""
    try:
        return float(value)
    except (TypeError, ValueError):
        return None


def summarize_counts(rows, names, cut=()):
    """ケースごとの要求あたりの命令数・サイクル数の中央値・最小値と new/base の比。先頭に出す。

    `rows` は外した回（`cut`）を除いた行。`cut` の回数はケースごとに base・new 別で出す（B-677）。"""
    printed = False
    for name in names:
        col = {t: [r for r in rows if r["case"] == name and r["target"] == t] for t in ("base", "new")}
        vals = {}
        for key in ("insn_per_req", "cycles_per_req"):
            for t in col:
                vals[key, t] = [v for v in (num(r.get(key)) for r in col[t]) if v is not None]
        if not vals["insn_per_req", "base"] or not vals["insn_per_req", "new"]:
            continue
        if not printed:
            print("user-space instructions and cycles per request (median / best-of = min; ratio = new/base)")
            print(f"{'case':<20}{'insn base':>12}{'insn new':>12}{'med ratio':>10}{'min ratio':>10}"
                  f"{'cyc base':>12}{'cyc new':>12}{'med ratio':>10}{'min ratio':>10}{'cut b/n':>9}")
            printed = True
        cells = []
        for key in ("insn_per_req", "cycles_per_req"):
            b, n = vals[key, "base"], vals[key, "new"]
            if not b or not n:
                cells += [f"{'-':>12}{'-':>12}{'-':>10}{'-':>10}"]
                continue
            mb, mn = statistics.median(b), statistics.median(n)
            cells.append(f"{mb:>12.0f}{mn:>12.0f}{mn / mb:>10.4f}{min(n) / min(b):>10.4f}")
        cb, cn = cut_counts(cut, name)
        print(f"{name:<20}" + "".join(cells) + f"{f'{cb}/{cn}':>9}")
    if printed:
        print()


def summarize_kernel_side(rows, names, cut=(), tables=KERNEL_SIDE_TABLES, per=" per request"):
    """核の側の列（F-413。`tables` でキャッシュの列〈F-414〉も）の中央値・最小値と new/base の比を、列ごとの表にする。両側の値があるケースだけ出し、
    どのケースにも無い列（古い TSV など）は表ごと出さない。比の分母が 0 なら `-`。"""
    for key, label, digits in tables:
        lines = []
        for name in names:
            b, n = ([v for v in (num(r.get(key)) for r in rows if r["case"] == name and r["target"] == t) if v is not None]
                    for t in ("base", "new"))
            if not b or not n:
                continue
            cells = ""
            for x, y in ((statistics.median(b), statistics.median(n)), (min(b), min(n))):
                cells += f"{y / x:>10.4f}" if x else f"{'-':>10}"
            cb, cn = cut_counts(cut, name)
            lines.append(f"{name:<20}{statistics.median(b):>12.{digits}f}{statistics.median(n):>12.{digits}f}{cells}"
                         f"{f'{cb}/{cn}':>9}")
        if lines:
            print(f"{label}{per} (median / best-of = min; ratio = new/base)")
            print(f"{'case':<20}{'base':>12}{'new':>12}{'med ratio':>10}{'min ratio':>10}{'cut b/n':>9}")
            print("\n".join(lines) + "\n")


def summarize_littles(rows, names, cut=()):
    """流れていた要求の数（列 `littles`。F-414）の中央値と new/base の表を出し、比が `LITTLES_RANGE` の外の場合の
    名前を返す。列の無い古い TSV では何も出さない。"""
    lines, marked = [], []
    for name in names:
        b, n = ([v for v in (num(r.get("littles")) for r in rows if r["case"] == name and r["target"] == t) if v is not None]
                for t in ("base", "new"))
        if not b and not n:
            continue
        mb, mn = (statistics.median(v) if v else None for v in (b, n))
        ratio = mn / mb if mb and mn is not None else None
        mark = ""
        if ratio is not None and not LITTLES_RANGE[0] <= ratio <= LITTLES_RANGE[1]:
            mark = "  !"
            marked.append(name)
        cells = "".join(f"{'-':>12}" if v is None else f"{v:>12.1f}" for v in (mb, mn))
        cb, cn = cut_counts(cut, name)
        lines.append(f"{name:<20}{cells}{'-' if ratio is None else f'{ratio:.3f}':>10}{f'{cb}/{cn}':>9}{mark}")
    if lines:
        print("requests in flight (Little's law: req/s x mean latency; median, ratio = new/base)")
        print(f"{'case':<20}{'base':>12}{'new':>12}{'ratio':>10}{'cut b/n':>9}")
        print("\n".join(lines) + "\n")
    return marked


def print_excluded(cut):
    """外した回だけを並べる（`--excluded-only`）。"""
    print(f"{'round':>5} {'target':<6}{'case':<20}{'rps':>10}{'errors':>8}{'timeouts':>9}{'elapsed_s':>10}")
    for r in cut:
        print(f"{r['round']:>5} {r['target']:<6}{r['case']:<20}{r['rps']:>10}{r['errors']:>8}{r['wrk_timeouts']:>9}"
              f"{(r.get('elapsed_s') or '-'):>10}")
    print(f"{len(cut)} run(s) left out")


def summarize(path, excluded_only=False):
    with open(path) as f:
        reader = csv.DictReader(f, delimiter="\t")
        all_rows = list(reader)
    if "sqe" in (reader.fieldnames or []):
        summarize_syscounts(all_rows)
        return
    names = list(dict.fromkeys(r["case"] for r in all_rows))
    rows, cut = split_rows(all_rows)
    if excluded_only:
        print_excluded(cut)
        return
    summarize_counts(rows, names, cut)
    summarize_kernel_side(rows, names, cut)
    summarize_kernel_side(rows, names, cut, CACHE_TABLES)
    summarize_kernel_side(rows, names, cut, ACTIVE_TABLES, per="")
    marked = summarize_littles(rows, names, cut)
    print(f"{'case':<20}{'base rps':>12}{'new rps':>12}{'new/base':>10}{'wins':>7}{'base cpu':>10}{'new cpu':>9}{'errs':>6}"
          f"{'cut b/n':>9}")
    for name in names:
        col = {}
        for t in ("base", "new"):
            col[t] = [r for r in rows if r["case"] == name and r["target"] == t]
        cb, cn = cut_counts(cut, name)
        # errs は外した回も含めた合計（エラーのある回を外しても、エラーがあったことは見えるように）
        errs = sum(int(r["errors"]) for r in all_rows if r["case"] == name)
        if not col["base"] or not col["new"]:
            all_here = [r for r in all_rows if r["case"] == name]
            if all_here:
                print(f"{name:<20}  all runs of one side were left out{errs:>40}{f'{cb}/{cn}':>9}")
            continue
        med = {t: statistics.median(float(r["rps"]) for r in col[t]) for t in col}
        cpu = {t: statistics.median(float(r["cpu_us_per_req"]) for r in col[t]) for t in col}
        win, pairs = paired_wins(col["base"], col["new"])
        ratio = med["new"] / med["base"] if med["base"] else 0.0
        print(f"{name:<20}{med['base']:>12.0f}{med['new']:>12.0f}{ratio:>10.3f}{win:>4}/{pairs}"
              f"{cpu['base']:>10.2f}{cpu['new']:>9.2f}{errs:>6}{f'{cb}/{cn}':>9}")
    if cut:
        print(f"\n{len(cut)} run(s) left out of the medians, ratios and wins (ran longer than {STRETCH_FACTOR}x the duration, "
              f"or had errors/timeouts); list them with --summary FILE --excluded-only")
    if marked:
        print(f"\nwarning: the number of requests in flight differs between base and new (ratio outside "
              f"{LITTLES_RANGE[0]}-{LITTLES_RANGE[1]}) for {', '.join(marked)}; do not compare p99, cycles or throughput of "
              f"these cases as they are")


def dry_run(args, selected):
    """選んだケースの veil の設定と負荷の命令を印字する（何も起動しない。`{work}` は実行のときの一時ディレクトリ）。"""
    with tempfile.TemporaryDirectory(prefix="veil-proxy-ab-") as tmp:
        work = Path(tmp)
        args.post_body = work / "post.bin"
        config = work / "config.toml"
        write_config(config, work, args.threads, args.ktls, not args.no_file_caches, args.access_log, args.ip_restriction,
                     args.h2_post, os.path.abspath(args.wasm) if args.wasm else None, not args.wasm_no_reuse,
                     args.compressed, args.precompressed, args.content_only, args.buffered, args.h2_upstream, args.l4,
                     args.h3_tls_upstream, args.static, args.static_cache, args.static_precompressed, args.proxy_compressed)
        print(config.read_text().replace(tmp, "{work}"))
        for case in selected:
            cmd, _ = load_cmd(args, *case, args.duration)
            print(f"# {case[0]}: " + " ".join(str(x) for x in cmd).replace(tmp, "{work}"))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--base", help="the baseline veil binary")
    ap.add_argument("--new", help="the veil binary under test")
    ap.add_argument("--new-env", action="append", default=[], metavar="KEY=VALUE",
                    help="extra environment variable for the --new server (repeatable)")
    ap.add_argument("--base-env", action="append", default=[], metavar="KEY=VALUE",
                    help="extra environment variable for the --base server (repeatable)")
    ap.add_argument("--out", help="the TSV to write (default proxy_ab.tsv; proxy_ab_count.tsv with --count)")
    ap.add_argument("--summary", help="print the medians of a TSV and exit (runs marked stretched are left out; B-677)")
    ap.add_argument("--excluded-only", action="store_true",
                    help="with --summary: list only the runs that were left out (stretched or with errors/timeouts)")
    ap.add_argument("--cases", default=".", help="regular expression over the case names")
    ap.add_argument("--rounds", type=int, help="default 3; 1 with --count")
    ap.add_argument("--duration", type=int, default=5)
    ap.add_argument("--conns", type=int, default=128)
    ap.add_argument("--streams", type=int, default=10,
                    help="concurrent streams per connection (the *_zproxy_1m* rows always use 1)")
    ap.add_argument("--threads", type=int, default=8, help="veil worker threads")
    ap.add_argument("--server-cpus", default="0-7")
    ap.add_argument("--load-cpus", default="8-13")
    ap.add_argument("--load-threads", type=int, default=6)
    ap.add_argument("--proxy-load-cpus", default="8-11", help="load CPUs of the proxied cases")
    ap.add_argument("--proxy-load-threads", type=int, default=4)
    ap.add_argument("--backend-cpus", default="12-15")
    ap.add_argument("--backend-workers", type=int, default=4)
    ap.add_argument("--nginx", default=shutil.which("nginx") or "/usr/sbin/nginx")
    ap.add_argument("--h3load", help="a QUIC h2load or the tools/perf/h3load binary; without it the HTTP/3 cases are skipped")
    ap.add_argument("--ktls", action="store_true", help="turn kTLS on for both sides")
    ap.add_argument("--no-file-caches", action="store_true",
                    help="serve the files without open_file_cache and the content cache (HTTP/2 and HTTP/3 offload every request)")
    ap.add_argument("--access-log", metavar="PATH",
                    help="turn on the JSON access log of veil and write it to PATH (use a tmpfs path to leave the disk out)")
    ap.add_argument("--ip-restriction", action="store_true",
                    help="add allowed_ips and denied_ips to both routes (the client is allowed after walking both lists)")
    ap.add_argument("--h2-post", action="store_true",
                    help="add the h2c/h2 proxy cases that POST a 100 KB body after the HEADERS (the /p/ route accepts POST)")
    ap.add_argument("--wasm", metavar="MODULE",
                    help="attach this Proxy-Wasm module (.wasm or .wat) to the /p/ route and add the *_wasm_respond cases "
                         "(a Respond route at /baseline11 with the module)")
    ap.add_argument("--wasm-no-reuse", action="store_true", help="run the --wasm module without instance_reuse")
    ap.add_argument("--compressed", action="store_true",
                    help="add a File route that compresses (/z/, gzip level 1) and the *_zfile_54k cases (requests accept gzip; "
                         "the compressed result cache is hit)")
    ap.add_argument("--precompressed", action="store_true",
                    help="add a File route with a precompressed sibling (/pc/, index.html.gz) and the *_pcfile_54k cases "
                         "(requests accept gzip)")
    ap.add_argument("--content-only", action="store_true",
                    help="add a File route without open_file_cache (/c/, the content cache stays on) and the *_cfile_54k cases "
                         "(HTTP/2 and HTTP/3 read the file and put the same version again on every request)")
    ap.add_argument("--buffered", action="store_true",
                    help='add the *_buffered_* cases (a proxy route at /b/ with [route.buffering] mode = "full")')
    ap.add_argument("--h2-upstream", action="store_true",
                    help="add proxy routes to HTTP/2 (h2c) upstreams (/u/, /u4k/, /u512/: nginx http2_chunk_size 8k, 4k, 512) "
                         "and the *_h2cup* cases")
    ap.add_argument("--l4", action="store_true",
                    help="add L4 ([[l4]]) listeners (plain and TLS termination, both relaying to nginx) and the l4_proxy_* and "
                         "l4tls_proxy_* cases (wrk; needs a veil built with l4-proxy)")
    ap.add_argument("--h3-tls-upstream", action="store_true",
                    help="add a proxy route to an HTTPS (HTTP/1.1, userspace TLS) upstream (/ts/) and the HTTP/3 h3_tlsup_* cases, "
                         "plus the plaintext h3_proxy_post* cases to compare with (needs --h3load; the POST cases need h2load)")
    ap.add_argument("--static", action="store_true",
                    help="add a File route (/s/, content cache off) with random files of 16k to 4m and the h2c_static_*, "
                         "h2_static_*, h1_static_* and h3_static_* cases (h3 needs --h3load)")
    ap.add_argument("--static-cache", action="store_true",
                    help="with --static: turn the content cache on for /s/ (all sizes fit) and name the cases *_cached")
    ap.add_argument("--static-precompressed", action="store_true",
                    help="with --static: add File routes without any file cache (/sn/, and /spc/ with precompressed = gzip) and the "
                         "*_static_nopc_100k, *_static_pcmiss_100k (no sibling) and *_static_pchit_100k cases (requests accept gzip)")
    ap.add_argument("--proxy-compressed", action="store_true",
                    help="add a proxy route that compresses (/zp/, zstd/br/gzip at the default levels) and the *_zproxy_* cases "
                         "(3b, 54k, 1m; br and zstd variants; 1m without Content-Length from the upstream, needs nginx ssi)")
    ap.add_argument("--count", action="store_true",
                    help="instead of the A/B, run each case once per side with a preload library (built from syscount.c with cc) "
                         "and report io_uring_enter, SQEs and socket system calls per request; do not compare throughput")
    ap.add_argument("--active", action="store_true",
                    help="take two pairs of ss snapshots during each load and add the columns active (connections whose sent "
                         "bytes advanced) and stuck_with_data (upstream sockets holding unread data without progress)")
    ap.add_argument("--dry-run", action="store_true",
                    help="print the veil config and the load commands of the selected cases and exit (nothing is run)")
    args = ap.parse_args()
    if args.summary:
        summarize(args.summary, args.excluded_only)
        return
    args.out = args.out or ("proxy_ab_count.tsv" if args.count else "proxy_ab.tsv")
    args.rounds = args.rounds or (1 if args.count else 3)
    if args.active and args.count:
        ap.error("--active cannot be combined with --count")
    if args.active and not shutil.which("ss"):
        note_no_active("ss was not found")
        args.active = False
    if args.static_cache and not args.static:
        ap.error("--static-cache needs --static")
    if args.static_precompressed and not args.static:
        ap.error("--static-precompressed needs --static")
    if not args.dry_run and (not args.base or not args.new):
        ap.error("--base and --new are required")
    try:
        args.side_env = {"new": dict(kv.split("=", 1) for kv in args.new_env),
                         "base": dict(kv.split("=", 1) for kv in args.base_env)}
    except ValueError:
        raise SystemExit("--new-env/--base-env take KEY=VALUE")

    every = cases(args.h2_upstream, args.l4, args.h3_tls_upstream, args.static, args.static_cache,
                  args.static_precompressed, args.proxy_compressed)
    if args.static and not args.h3load:
        skipped = [c[0] for c in every if c[0].startswith("h3_static_") and re.search(args.cases, c[0])]
        if skipped:
            print(f"note: skipping {', '.join(skipped)} (no --h3load)", file=sys.stderr)
    selected = [c for c in every if re.search(args.cases, c[0])
                and (c[1] not in ("h3load", "h3load-post") or args.h3load)
                and (c[1] != "h2load-post" or args.h2_post) and ("_wasm_" not in c[0] or args.wasm)
                and ("_zfile_" not in c[0] or args.compressed) and ("_pcfile_" not in c[0] or args.precompressed)
                and ("_cfile_" not in c[0] or args.content_only)
                and ("_buffered_" not in c[0] or args.buffered)]
    if args.h3load and not Path(args.h3load).name.startswith("h2load"):
        skipped = [c[0] for c in selected if c[1] == "h3load-post"]
        if skipped:
            print(f"note: skipping {', '.join(skipped)} (only h2load can send a request body over HTTP/3)", file=sys.stderr)
            selected = [c for c in selected if c[1] != "h3load-post"]
    if args.dry_run:
        dry_run(args, selected)
        return
    # 前の実行の nginx が残っていると、こちらの起動は bind で失敗しても wait_port は残りの応答で通り、`--backend-*` の効かない
    # 別の上流を測る（B-218 のサーバと同じ）
    if port_open(f"127.0.0.1:{BACKEND}"):
        raise SystemExit(f"127.0.0.1:{BACKEND} is already in use")
    h2_version = None
    if args.h2_upstream:
        h2_version = nginx_version(args.nginx)
        for _, _, port, _ in H2_UPSTREAMS:
            if port_open(f"127.0.0.1:{port}"):
                raise SystemExit(f"127.0.0.1:{port} is already in use")
    if args.h3_tls_upstream and port_open(f"127.0.0.1:{TLS_UPSTREAM}"):
        raise SystemExit(f"127.0.0.1:{TLS_UPSTREAM} is already in use")
    if args.l4:
        for port in (L4_CLEAR, L4_TLS):
            if port_open(f"127.0.0.1:{port}"):
                raise SystemExit(f"127.0.0.1:{port} is already in use")
    library = None
    if args.count:
        # 出力の横にビルドする（F-414）
        library = Path(f"{args.out}.syscount.so").resolve()
        build_syscount(library)
    failed = {}  # ケース名 → 上流の確かめに失敗した理由
    # kill で止められたときも finally で上流を止める
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    with tempfile.TemporaryDirectory(prefix="veil-proxy-ab-") as tmp:
        work = Path(tmp)
        prepare(work, args.h2_post, args.compressed, args.precompressed, args.h2_upstream, args.h3_tls_upstream,
                args.static, args.static_precompressed, args.proxy_compressed)
        args.post_body = work / "post.bin"
        config = work / "config.toml"
        write_config(config, work, args.threads, args.ktls, not args.no_file_caches, args.access_log, args.ip_restriction,
                     args.h2_post, os.path.abspath(args.wasm) if args.wasm else None, not args.wasm_no_reuse,
                     args.compressed, args.precompressed, args.content_only, args.buffered, args.h2_upstream,
                     args.l4, args.h3_tls_upstream, args.static, args.static_cache, args.static_precompressed,
                     args.proxy_compressed)
        nginx_conf = work / "nginx.conf"
        write_nginx(nginx_conf, work, args.backend_workers, args.h2_post, h2_version, args.h3_tls_upstream,
                    args.proxy_compressed)
        if args.h2_upstream or args.h3_tls_upstream or args.proxy_compressed:
            # 下の起動は出力を捨てるので、設定の誤りは先に読める形で出す
            r = subprocess.run([args.nginx, "-t", "-p", str(work), "-c", str(nginx_conf)],
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            if r.returncode:
                raise SystemExit(f"nginx rejected the config:\n{r.stdout}")
        backend = subprocess.Popen(
            ["taskset", "-c", args.backend_cpus, args.nginx, "-p", str(work), "-c", str(nginx_conf)],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            wait_port(f"127.0.0.1:{BACKEND}", backend)
            if args.h2_upstream:
                for _, _, port, _ in H2_UPSTREAMS:
                    wait_port(f"127.0.0.1:{port}", backend)
            if args.h3_tls_upstream:
                wait_port(f"127.0.0.1:{TLS_UPSTREAM}", backend)
            if args.proxy_compressed:
                check_compress_upstream()
            with open(args.out, "w", newline="") as f:
                writer = csv.writer(f, delimiter="\t", lineterminator="\n")
                writer.writerow(COUNT_COLUMNS if args.count else COLUMNS)
                for rnd in range(1, args.rounds + 1):
                    for i, case in enumerate(selected):
                        order = [("base", args.base), ("new", args.new)]
                        if (rnd + i) % 2:
                            order.reverse()
                        for target, binary in order:
                            if case[0] in failed:
                                break
                            try:
                                if args.count:
                                    measure_count(args, os.path.abspath(binary), library, config, target, rnd, case, writer)
                                else:
                                    measure(args, os.path.abspath(binary), config, target, rnd, case, writer)
                            except ProbeError as e:
                                failed[case[0]] = f"{target}: {e}"
                                print(f"error: case {case[0]} failed ({failed[case[0]]})", file=sys.stderr, flush=True)
                            f.flush()
        finally:
            stop(backend)
    summarize(args.out)
    if failed:
        raise SystemExit("\n".join(["cases that failed the HTTP/2 upstream check (not measured):"]
                                   + [f"  {name}: {reason}" for name, reason in failed.items()]))


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""F-357: perf_event_open を直接呼んで、別プロセスのユーザー空間の命令数とサイクル数を数える（標準ライブラリだけ）。

    python3 tools/perf/istat.py <pid> <seconds>     # <seconds> 秒の間の命令数とサイクル数を出す

`perf` コマンドも Docker も要らない。カーネルの時間は含めない（`exclude_kernel`）ので `perf_event_paranoid` が 2 でも
自分の権限で数えられる。負荷や機械の混み具合でぶれる rps・CPU 時間と違い、同じバイナリの要求あたりの命令数は 1% ほどの
範囲に収まる。システムコールの費用は含まれない（`sys_us_per_req` で見る）。

数えるのは、開いた時点で在るスレッド（/proc/<pid>/task）のそれぞれ。`inherit` を付けるので、開いた後にそのスレッドが
作るスレッド・子プロセスも数えるが、カーネルは `inherit` の子の分を子が終わった時点で親の値へ足すので、開いた後に作られて
まだ動いているスレッドの分は `read()` に出ない。呼び出し側は、スレッドが出そろった後（暖機の後）で開く。
"""

import ctypes
import errno
import os
import platform
import struct
import sys
import time

# perf_event_open の syscall 番号（アーキテクチャごと）
SYSCALL_NUMBERS = {"x86_64": 298, "aarch64": 241}
PERF_TYPE_HARDWARE = 0
PERF_COUNT_HW_CPU_CYCLES = 0
PERF_COUNT_HW_INSTRUCTIONS = 1
PERF_COUNT_HW_CACHE_REFERENCES = 2
PERF_COUNT_HW_CACHE_MISSES = 3
PERF_TYPE_HW_CACHE = 3
# L1D の読みのミス: cache の id (L1D=0) | 操作 (READ=0) << 8 | 結果 (MISS=1) << 16
PERF_COUNT_L1D_READ_MISS = 0 | (0 << 8) | (1 << 16)
# F-414: キャッシュのイベント (名前, type, config)。どれかが開けなくても残りは数える
CACHE_EVENTS = (("cref", PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_REFERENCES),
                ("cmiss", PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_MISSES),
                ("l1dmiss", PERF_TYPE_HW_CACHE, PERF_COUNT_L1D_READ_MISS))
PERF_FORMAT_TOTAL_TIME_ENABLED = 1 << 0
PERF_FORMAT_TOTAL_TIME_RUNNING = 1 << 1
# perf_event_attr.flags のビット（先頭から: disabled=0 inherit=1 pinned=2 exclusive=3 exclude_user=4 exclude_kernel=5 exclude_hv=6）
FLAG_INHERIT = 1 << 1
FLAG_EXCLUDE_USER = 1 << 4
FLAG_EXCLUDE_KERNEL = 1 << 5
FLAG_EXCLUDE_HV = 1 << 6
ATTR_SIZE = 128  # PERF_ATTR_SIZE_VER7 以降の大きさ。古いカーネルは知らない後ろの部分がゼロなら受け付ける

# カーネルが数えることを断ったときの理由（errno → 1 行の説明）
REASONS = {
    errno.EACCES: "perf_event_paranoid does not allow counting this process",
    errno.EPERM: "perf_event_paranoid does not allow counting this process",
    errno.ENOENT: "no hardware counters (common in virtual machines)",
    errno.ENODEV: "no hardware counters (common in virtual machines)",
    errno.EOPNOTSUPP: "no hardware counters (common in virtual machines)",
    errno.ENOSYS: "perf_event_open is not available",
}


def syscall_number(machine=None):
    """アーキテクチャ名から perf_event_open の syscall 番号を返す。知らないアーキテクチャは None。"""
    return SYSCALL_NUMBERS.get(machine or platform.machine())


def pack_attr(config, kernel=False, ptype=PERF_TYPE_HARDWARE):
    """struct perf_event_attr を 128 バイト（ゼロ埋め）に詰める。`kernel` は核の側だけを数える（F-413）。"""
    attr = bytearray(ATTR_SIZE)
    struct.pack_into("II", attr, 0, ptype, ATTR_SIZE)  # +0 type, +4 size
    struct.pack_into("Q", attr, 8, config)  # +8 config
    # +16 sample_period、+24 sample_type は 0（数えるだけで標本は取らない）
    struct.pack_into("Q", attr, 32, PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING)  # +32 read_format
    # +40 flags: disabled=0（開いた時点から数える）、inherit、exclude_kernel（核の側を数えるときは exclude_user）、exclude_hv
    exclude = FLAG_EXCLUDE_USER if kernel else FLAG_EXCLUDE_KERNEL
    struct.pack_into("Q", attr, 40, FLAG_INHERIT | exclude | FLAG_EXCLUDE_HV)
    return attr


class Counters:
    """スレッドごとに開いた (命令数, サイクル数) のイベントの集まり。"""

    def __init__(self, fds):
        self.fds = fds  # [(kind, fd)]

    def read(self):
        """全イベントの合計 (instructions, cycles)。多重化で数えられなかった時間の分は按分で補う。"""
        total = self._totals()
        return total["insn"], total["cycles"]

    def _totals(self):
        total = {"insn": 0, "cycles": 0, "kinsn": 0}
        total.update({kind: 0 for kind, _, _ in CACHE_EVENTS})
        for kind, fd in self.fds:
            data = os.read(fd, 24)
            if len(data) < 24:
                continue
            value, enabled, running = struct.unpack("QQQ", data)
            if 0 < running < enabled:
                value = value * enabled // running
            total[kind] += value
        return total

    def close(self):
        for _, fd in self.fds:
            try:
                os.close(fd)
            except OSError:
                pass
        self.fds = []


class KernelCounters(Counters):
    """核の側の命令数のイベントの集まり（F-413）。"""

    def read(self):
        """全イベントの合計の核の側の命令数。"""
        return self._totals()["kinsn"]


class CacheCounters(Counters):
    """ユーザー空間のキャッシュのイベントの集まり（F-414）。開けなかったイベントは数えない。"""

    def __init__(self, fds, kinds):
        super().__init__(fds)
        self.kinds = kinds  # 開けたイベントの名前

    def read(self):
        """開けたイベントの名前 → 全スレッドの合計。"""
        total = self._totals()
        return {kind: total[kind] for kind in self.kinds}


def _threads(pid):
    try:
        return sorted(int(t) for t in os.listdir(f"/proc/{pid}/task"))
    except (OSError, ValueError):
        return []


def open_counters(pid):
    """pid の全スレッドの命令数・サイクル数を数え始める。数え始められたら Counters を返す。カーネルが断った・
    アーキテクチャが未対応・pid が無いときは None を返し、1 行の理由を `last_reason` に残す（呼び出し側が 1 回だけ出す）。"""
    global last_reason
    events = (("insn", PERF_COUNT_HW_INSTRUCTIONS), ("cycles", PERF_COUNT_HW_CPU_CYCLES))
    fds, last_reason = _open(pid, events, False)
    return None if fds is None else Counters(fds)


def open_kernel_counters(pid):
    """pid の全スレッドの核の側の命令数を数え始める（F-413）。開けない（`perf_event_paranoid` が 2 以上で特権が無いなど）
    ときは None。理由は出さず、`last_reason` も変えない。"""
    fds, _ = _open(pid, (("kinsn", PERF_COUNT_HW_INSTRUCTIONS),), True)
    return None if fds is None else KernelCounters(fds)


def open_cache_counters(pid):
    """pid の全スレッドのユーザー空間のキャッシュのイベントを数え始める（F-414）。(CacheCounters か None, {開けなかった
    名前: 理由}) を返す。イベントごとに別に開くので、対応の無いイベントがあっても残りは数える。`last_reason` は変えない。"""
    fds, kinds, failed = [], [], {}
    for kind, ptype, config in CACHE_EVENTS:
        opened, reason = _open(pid, ((kind, config),), False, ptype)
        if opened is None:
            failed[kind] = reason
        else:
            fds += opened
            kinds.append(kind)
    return (CacheCounters(fds, kinds) if kinds else None), failed


def _open(pid, events, kernel, ptype=PERF_TYPE_HARDWARE):
    """(開いた [(kind, fd)], "")、開けなければ (None, 理由)。"""
    nr = syscall_number()
    if nr is None:
        return None, f"unsupported architecture {platform.machine()}"
    tids = _threads(pid)
    if not tids:
        return None, f"process {pid} has no threads to count"
    libc = ctypes.CDLL(None, use_errno=True)
    fds = []
    for tid in tids:
        for kind, config in events:
            attr = pack_attr(config, kernel, ptype)
            buf = (ctypes.c_char * ATTR_SIZE).from_buffer(attr)
            fd = libc.syscall(nr, buf, tid, -1, -1, 0)  # pid=tid, cpu=-1（どの CPU でも）、group=-1、flags=0
            if fd < 0:
                err = ctypes.get_errno()
                if err == errno.ESRCH and tid != tids[0]:
                    continue  # 数え始める前に終わったスレッド
                Counters(fds).close()
                return None, REASONS.get(err, f"perf_event_open failed: {os.strerror(err)}")
            fds.append((kind, fd))
    return fds, ""


last_reason = ""


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: istat.py <pid> <seconds>")
    pid, secs = int(sys.argv[1]), float(sys.argv[2])
    c = open_counters(pid)
    if c is None:
        raise SystemExit(f"cannot count: {last_reason}")
    try:
        i0, y0 = c.read()
        time.sleep(secs)
        i1, y1 = c.read()
    finally:
        c.close()
    print(f"instructions={i1 - i0} cycles={y1 - y0}")


if __name__ == "__main__":
    main()

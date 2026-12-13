# F-362: 計測のハーネスに、要求あたりのシステムコールの数の列を足す

**状態: 未着手（2026-12-13。B-621 の 2 回目のレビューの提案。やり方は決めていない）**

**優先度: P3**

## 背景

- `tools/perf/proxy_ab.py` の `insn_per_req`（F-357）はユーザー空間の命令数だけを数え、システムコールの数・費用は見えない。
  B-621 の 1 回目は、ワーカーの上で開く経路の `fcntl` を 1 回増やした（`F_GETFL` と `F_SETFL`）が、命令数の表はそれを示さず、
  レビューでコードを読んで見つけた。今は要求あたりのシステムコールの表をコードを読んで作っている（docs/dev の
  workflow-and-testing.md）。

## やり方の候補（どれにするかは決めていない）

- **`perf_event_open` の `raw_syscalls:sys_enter` の数**（F-357 と同じく Python から直接呼ぶ）: tracepoint の id を
  `/sys/kernel/tracing/events/raw_syscalls/sys_enter/id`（か `/sys/kernel/debug/tracing/...`）から読む必要があり、tracefs が
  マウントされていて読めること・`perf_event_paranoid` が tracepoint を許すこと（普通は root か `CAP_PERFMON`）が要る。io_uring の
  経路は `io_uring_enter` 1 回に多くの操作がまとまるので、システムコールの数とカーネルの仕事の量がずれる（操作の数も別に数える
  必要がある）。
- **`/proc/<pid>/io` の `syscr`・`syscw`**: 権限は要らないが、読み書きの系統だけ（`openat2`・`statx`・`fcntl` は数えない）。
- **seccomp の `SECCOMP_RET_TRACE`・`ptrace`**: 数は正確だが、計測の対象を大きく遅くするので命令数と同時には測れない。別の回で
  数えるだけなら使える。
- **eBPF（`bpftrace` 等）**: 機械に道具と権限（`CAP_BPF`・root）が要る。共有の計測機（aofish の WSL2）では入れられない。
- **`strace -c -f`**: 権限は同じユーザーなら要らないが、`ptrace` で大きく遅くする（別の回で数えるだけ）。

## 決めること

- 共有の計測機で権限無しに使えるか（WSL2 の `perf_event_paranoid`・tracefs）。使えなければ、別の回で `strace -c` を使う形にする。
- 列の名前と、io_uring の操作の数を別の列にするか。

## 関連

- F-357・[B-621](../bugs/B-621-static-root-handles-owned-by-routes.md)

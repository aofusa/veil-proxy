# F-413: 計測の道具（`tools/perf/proxy_ab.py`）に、核の側の費用の列（syscall の数・文脈の切り替え）を足す

**状態: 道具は済み・実走は未（2026-12-23）**。優先度 P2。

## 内容

- 判定の柱の `insn_per_req`・`cycles_per_req` はユーザー空間だけで、核の側の仕事を含まない。L4 の平文の中継は CPU の約 9 割が核の側
  （`l4_proxy_3b` = user 2.4 µs／sys 23.8 µs）で、syscall の数や型が変わる退行（余分な `read`・`epoll_ctl`・小さい読みへの分割・
  起床の増え）を今の判定は見ていない。rps と `sys_us_per_req` は同じバイナリどうしでも ±4〜5% 揺れて判定に使えない。
- 見つけた所: p12ep の L4 の結果（2026-12-23）。

## 直し（2026-12-23）

- TSV の末尾に `syscr_per_req`・`syscw_per_req`（`/proc/<pid>/io`）・`vcsw_per_req`・`ivcsw_per_req`
  （`/proc/<pid>/task/*/status`）・`kinsn_per_req`（`perf_event_open` の `exclude_user`）を足した。区間は命令数と同じで、読むのは
  前後の 2 回だけ。取れないときは `-`（`/proc` は種類ごとに理由を 1 回出す。`kinsn` は黙って `-`）。
- 文脈の切り替えはスレッドごとの差の合計（区間の中で作られたスレッドは 0 からの分。終わったスレッドの分は入らない）。
- veil は Linux で子プロセスに分かれないので、サーバの 1 プロセスを読む（子プロセスの分は足さない）。
- `--summary` は命令数の表の後に `syscr`・`syscw`・`vcsw`・`kinsn` の表（中央値の比・最小の比）を足す。値の無い列は表ごと出さない。
- 既に在る列の値と並び・`--dry-run` の出力は変えていない。`istat.py` の `open_counters` の動きも変えていない（`api_ab.py` が使う）。

## 読むときの限界

`syscr`・`syscw` は read/write 系の syscall だけを数える。`recv`・`send` は数えない（この端末の自分のプロセスで確かめた:
socketpair の `send`/`recv` 1000 回で増えは 2/0、`os.write`/`os.read` 1000 回で 1002/1000）。io_uring の `RECV`・`SEND` も syscall を
通らないので出ない。veil のソケットの送受信の多くはこの 2 列に出ないと見ておく（epoll の平文の読みの `read` は出る）。
ソケットの側の型の変化は、`vcsw`・`kinsn` で見る。

## 確かめ

| 確かめ | 結果 |
|---|---|
| `py_compile`・`--help`・`test_proxy_ab.py`（36 件）・`test_istat.py`（13 件、1 件 skip） | 通った |
| `--dry-run`（4 通りの引数）が基点 7b59d6fa と同じ | 同じ |
| サーバと負荷を差し替えた `measure` の 1 行の列の数（通常の回・L4 の 0 件の回） | `COLUMNS` と同じ 19 列 |
| 文書の lint 3 本 | 通った |

確かめていないこと: 実走（veil・nginx・負荷の道具はこの端末で動かしていない）。`kinsn` が開ける機械での値（この端末は
`perf_event_paranoid` = 4）。同じバイナリの A/A での新しい列の揺れの幅。

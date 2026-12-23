# F-414: 計測の道具に、核の側の仕事を数える手段を足す

**状態: 実装済み（計測の機械での実走はまだ。2026-12-23）**。優先度 P2。B-891 の調べに要る（F-413 の担当の指摘と親の調べで起票）。

## 内容

- 計測の道具: 核の側の仕事を数える手段を足す。F-413 の `syscr`・`syscw`（`/proc/<pid>/io`）は `read`・`write`・`readv`・`writev` の系だけを数え、`recv`・`send`・`sendmsg` と io_uring の操作を数えない（io_uring の版ではほぼ見えない）。計測の機械（aofish の WSL）には `perf`・`strace` が無く（入れない）、`perf_event_paranoid` = 2 で核の側の数えも開けない。足す物の案 = (a) io_uring の版: `/proc/<pid>/fdinfo/<リングの fd>` の `SqTail`・`CqTail` の差 ÷ 要求の数（要求あたりの io_uring の操作の数。権限なしで取れる）(b) ユーザー空間のキャッシュミスの数え（`istat.py` に `cache-misses`・L1D のミス。命令が減ってサイクルが増える退行〈B-891〉を見分ける）(c) syscall の種類ごとの数（別の短い実行。`LD_PRELOAD` の計数ライブラリか Python の ptrace。処理量の比べには使わない）。B-891 の第 0 段の担当が試しの台本で使った物を、役に立った順に `tools/perf/` へ取り込む。
- 見つけた所: F-413 の担当の指摘（2026-12-23）。

## 足した物（`tools/perf/`）

- `proxy_ab.py` の列 `littles`（処理量 × 平均の応答時間）。new/base が 0.9〜1.1 の外の場合を要約の末尾で知らせる。
- `--count`: `syscount.c`（`LD_PRELOAD`）で、要求あたりの `io_uring_enter`・SQE・socket の syscall の数。
- 列 `cref_per_req`・`cmiss_per_req`・`l1dmiss_per_req`（`istat.py`）。
- `--active`: `ss` の写しで、動いている接続と、未読を残して止まっている上流のソケットの数。
- 使い方と読み方は `tools/perf/README.md`。内容の (a)（`/proc/<pid>/fdinfo` のリングの tail）は、`--count` の SQE の数で足りるので入れていない。

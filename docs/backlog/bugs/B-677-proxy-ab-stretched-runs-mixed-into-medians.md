# B-677: `tools/perf/proxy_ab.py` が、負荷が指定の秒数を越えて延びた回を中央値・比・勝ち数に混ぜ、その回の出力も捨てる

**状態: 修正済み（2026-12-20。B-609 の調べで分けた。計測の道具だけ）**

## 事象

- B-609 の止まった回は、h2load が指定の秒数（5 秒）を越えて約 35 秒走り、`errored` が 10 の倍数で出た。B-608 で要求あたりの値の
  分母は「終わった要求の数」になったが、その回の rps と比は外れ値のまま `summarize` の中央値・`new/base`・勝ち数に入る
  （errs の列の合計で気付けるだけ）。
- `run_load` は負荷ツールの出力を解析した後に捨てる。止まった回の `status codes:` の行・`errored` の数・終わった時刻が残らないので、
  後から止まり方を調べられない（B-609 では、調べるために出力を残す一時的な写しを作った）。
- 回の長さを測っていない。測るなら単調時計で測る（aofish の WSL2 の壁時計は数十秒ごとに戻り、`time.time()` の差で測ると
  5 秒の回が 2.8 秒に見えた。B-357）。

## 影響

- 計測の道具だけ。止まった回が片側に偏ると、比と勝ち数がその分だけ動く（B-588 の計測では、`h3_proxy_3b` の A/B の各周の
  比が 0.261〜6.526 に広がった）。

## 案

- 負荷の前後を `time.monotonic()` で測り、TSV に `elapsed_s` の列を足す。指定の秒数の 1.5 倍を越えた回、または `errors`・
  `wrk_timeouts` が 0 でない回に `stretched` の印を付ける。
- `summarize`・`summarize_counts` は印の回を中央値・比・勝ち数から外し、ケースごとに外した回数を base・new 別に出す
  （どちらかに偏っていれば、それ自体が結果）。外した回だけを並べて見る引数を足す。
- 印の回の負荷ツールの出力を `--out` の横（`<out>.raw/<周>-<側>-<ケース>.txt`）に残す。
- 外した回を自動でやり直さない（混んだ時間帯を避けた回だけが残り、偏る）。

## 対応（2026-12-20）

- `run_load` が負荷の実行を `time.monotonic()` で測り（解析した値・出力・秒数を返す）、TSV の末尾に `elapsed_s`・`stretched` を足した
  （既存の列の並びは変えない）。`stretched` は、指定の秒数の 1.5 倍を越えた回、または `errors`・`wrk_timeouts` が 0 でない回に 1。
- `summarize`・`summarize_counts` は印の回を中央値・`new/base`・命令数の比から外し、`wins` は両側が残ったラウンドの組だけで数える。
  ケースごとに外した回数を `cut b/n`（base/new）で出す。`errs` は外した回も含む合計のまま。`--summary FILE --excluded-only` は外した回だけを
  並べる。`stretched` の列が無い古い TSV は `errors`・`wrk_timeouts` だけで決める。
- 印の回の負荷ツールの出力は `<out>.raw/<周>-<側>-<ケース>.txt` に残す。外した回はやり直さない。
- TSV を読むのは `proxy_ab.py` の `summarize` だけ（`api_ab.py` は自分の TSV を書き、読むのも自分の `summarize`。`docs/perf/` の TSV は文書の
  データで、列名で読まれる）。単体の試験は `tools/perf/test_proxy_ab.py`。

## 関連

- [B-609](B-609-h3-proxy-3b-connection-stalls-about-30s-under-load.md)・[B-608](B-608-proxy-ab-cpu-per-request-inflated-when-run-stretches.md)・
  B-357（WSL2 の壁時計の戻り）

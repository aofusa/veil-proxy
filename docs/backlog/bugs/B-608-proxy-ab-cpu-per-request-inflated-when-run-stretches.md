# B-608: `tools/perf/proxy_ab.py` の要求あたりの CPU 時間が、計測が延びた回で大きく出る

**状態: 修正済み（2026-12-09、feat/v0120-perf-insn-per-req。B-588 の計測（2026-12-08、aofish）で見つけた。コードの読みで確かめた）**

## 事象

- `tools/perf/proxy_ab.py` は、要求あたりの CPU 時間（`cpu_us_per_req`・`user_us_per_req`・`sys_us_per_req`）を
  「負荷の前後のサーバの CPU 時間の差 ÷ 要求の数」で出す。要求の数は `n = max(rps * args.duration, 1.0)`
  （負荷ツールが報告した rps × 指定した秒数）で求めている。
- 負荷ツールが指定の秒数より長く走った回（HTTP/3 で 1 接続が約 30 秒止まった回など。B-609）は、rps が実際に掛かった時間で
  割られて小さくなる一方、サーバの CPU 時間は延びた間の分も含むので、要求あたりの CPU 時間が約 5 倍に出る。
- その回は errors の列も跳ねているので気付けるが、中央値・比を取る集計にそのまま混ざる。

## 影響

- 計測の道具だけ。交互 A/B の `cpu_us_per_req` の比が、止まった回の有無で大きく振れる（退行・改善の見誤り）。

## 案

- 要求の数を、負荷ツールの出力の「終わった要求の数」から取る（wrk の `N requests in …`、h2load の
  `requests: … total, … succeeded`）。取れないときだけ今の式を使う。
- 負荷の前後の壁時計の差も記録し、指定の秒数から大きく外れた回（例: 1.5 倍以上）に印を付けて、集計から外せるようにする。
- `api_ab.py`・`suite_ab.sh` など同じ式を使う道具が無いかを確かめる。

## 修正

- `proxy_ab.py` の負荷ツールの出力のパーサが、終わった要求の数を返すようにした。wrk は `N requests in` の N、h2load（と
  `tools/perf/h3load`、同じ書式）は `requests: … N succeeded` の N（応答を受けて成功した要求。`done` は取り消した・エラーの要求も含み、
  `-D` の終わりに切った分や止まった接続の分をサーバの仕事として数えてしまう）。`cpu_us_per_req`・`user_us_per_req`・
  `sys_us_per_req` と新しい `insn_per_req`・`cycles_per_req`（F-357）の分母はこの数。数が取れないときだけ従来の rps × 秒数に戻す。
  `rps` の列は従来のまま（wrk は要求数 ÷ 設定の秒数。B-357）。
- 壁時計の差の記録と外れ回の印は付けていない（要求数が実数になったので、延びた回は rps だけが下がり、要求あたりの値は動かない）。
- `api_ab.py` は `veil-load` が終わった要求の数を出さないので、rps × 時間の見積りのまま。`suite_ab.sh` は未確認。

## 関連

- [B-609](B-609-h3-proxy-3b-connection-stalls-about-30s-under-load.md)（延びる原因の 1 つ）・B-357（WSL2 の時計の戻りと wrk の
  timeout の数）・F-295（負荷ツール）

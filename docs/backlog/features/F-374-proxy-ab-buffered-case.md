# F-374: `tools/perf/proxy_ab.py` に、応答を溜める転送の経路（`buffering = "full"`）の行を足す

**状態: 完了（2026-12-20。W17a の 4 段目。B-629 の計測で、溜める経路を測る行が無かった）**

**優先度: P3**

## 背景

- `proxy_ab.py` の転送の行（`*_proxy_*`）は `buffering` の無いルート（`/p/`）だけで、上流の応答を溜めてから返す経路
  （`proxy_request_buffered`〈`src/proxy/buffered.rs`〉）の命令数を測れなかった。B-629 は溜める経路の応答の見出しの期限を
  変えたが、その経路の A/B を出せなかった。

## やったこと

- `--buffered` を足した: 設定に `[route.buffering] mode = "full"` の転送のルート（`/b/`。上流は同じ nginx）を足し、
  `h1_buffered_3b`・`h1tls_buffered_54k`・`h2c_buffered_3b` などの行（静的配信・転送と同じ 5 プロトコル × 3B・54KB。HTTP/3 は
  `--h3load` のときだけ）を測る。付けなければ構成は前と 1 バイトも変わらない（自己試験 `tools/perf/test_proxy_ab.py` の
  `BufferedTest`）。
- 手順は `tools/perf/README.md`（「プロキシ本体の交互 A/B」の項目の箇条書き）。

## 確認

- `python3 tools/perf/test_proxy_ab.py`（19 件）。W17a の 4・5 段目の計測で `h1_buffered_3b`・`h1_buffered_54k` を測った（B-627 の票の
  「W17a の検証（共通）」の計測の表）。

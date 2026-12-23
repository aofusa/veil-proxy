# F-412: 計測の道具（`tools/perf/proxy_ab.py`）に、静的配信の大きさ別の組を足す。今はプロキシの組だけで、F-408（HTTP/2・HTTP/3 の静的配信を塊で流す）が 64 KiB を超えるファイルの経路を変える費用（命令数・CPU・rps）を A/B で測れない

**状態: 道具は済み（`--static`・`--static-cache`）・実走は未（2026-12-23）**。優先度 P2。F-408 を main へ入れる前の関門。

## 内容

- 既定の設定は `[static_file_cache]` が無効なので、普通の静的ファイル（100 KiB〜数 MiB）の経路がまるごと変わる。
- 要る組: `h2c_static_*`・`h2_static_*`（TLS）・`h3_static_*`、比べる相手の HTTP/1.1（sendfile）、キャッシュ有効の場合（足した命令 0 の確かめ）。
  結果で塊の大きさ（64・128・256 KiB）を決める。

## 直し（2026-12-23）

- `--static`: `/s/` の File ルートと、実行の時に作る乱数のファイル 16k・64k・100k・500k・1m・4m。行は
  `h2c_static_*`・`h2_static_*`（6 つの大きさ）・`h1_static_{100k,1m}`・`h3_static_{100k,1m,4m}`（`--h3load` が無ければ理由を出して飛ばす）。
  `[route.compression]` は付けない。
- 道具の設定はグローバルの `[static_file_cache]` が有効（`--no-file-caches` で無効）なので、`/s/` はルートの
  `[route.static_file_cache] enabled = false` で切る。`open_file_cache` はほかの File ルートと同じ。
- `--static-cache`: 同じ行をキャッシュ有効で測る（名前に `_cached`）。4 MiB も入るように `max_file_size_bytes = 4194304`、
  当たりの前提の `open_file_cache` は `--no-file-caches` でも有効。
- 塊で流す前の版は、キャッシュに入らないファイルを丸ごと読み、合計 256 MiB を超えると 503（B-321・B-893）。既定の
  `--conns 128 --streams 10` では 500k 以上の HTTP/2・HTTP/3 の基準側がエラーになる見込み（未実走）。500k 以上は
  `--conns 8 --streams 4` で測る。

## 確かめ

| 確かめ | 結果 |
|---|---|
| `py_compile`・`--help`・`test_proxy_ab.py` | 通った |
| `--static` を付けないときの `--dry-run`（4 通りの引数）が基点 6e9f958c と同じ | 同じ |
| `--static`（`--static-cache` も）の `--dry-run` | 行と `/s/` のルートが出る |

確かめていないこと: 実走（nginx・h2load・wrk・veil はこの端末で動かしていない）。

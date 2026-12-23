# F-409: 計測の道具（`tools/perf/proxy_ab.py`）に、HTTP/3 の下流 → HTTPS の上流（ユーザー空間の TLS）の組を足す。今の `h3_proxy_*` は上流が平文なので、`src/http3_stream.rs` の `TlsBackend`（B-881・B-900 の触る読みの輪）の命令数を守る組が無い（B-881 は、成功の経路に足した命令を行で数えただけで、計測していない）

**状態: 道具は済み。計測の機械で `--h3-tls-upstream` の組が動くことを確かめた（実走済み）。A/B の値は p16 の計測の結果の後に足す（2026-12-23）**。優先度 P3。

## 内容

- 計測の道具（`tools/perf/proxy_ab.py`）に、HTTP/3 の下流 → HTTPS の上流（ユーザー空間の TLS）の組を足す。今の `h3_proxy_*` は上流が平文なので、`src/http3_stream.rs` の `TlsBackend`（B-881・B-900 の触る読みの輪）の命令数を守る組が無い（B-881 は、成功の経路に足した命令を行で数えただけで、計測していない）
- 見つけた所: B-881 の確かめ（2026-12-23）。

## 直し（2026-12-23）

- `proxy_ab.py --h3-tls-upstream` を足した。nginx の HTTPS（HTTP/1.1）の待ち受け（18085）と、veil の `/ts/` の転送
  （`tls_insecure = true`・`http2 = "off"`）。行は `h3_tlsup_proxy_{3b,54k}`・`h3_tlsup_post{100k,1m}` と、比べる平文の
  `h3_proxy_post{100k,1m}`。POST の行は h2load だけ（`tools/perf/h3load` は本文を送れない。`-d` は秒数）。
- POST の受け方は `--h2-post`（静的ファイルへの 405 を 200 に変える）に合わせていない。405 は本文を読む前に返り、veil は本文を
  送り切る前の応答で上流の接続を再利用しない（B-104、`src/http3_stream.rs` の `exchange`）ので、要求ごとの TLS のハンドシェイクを
  測ってしまう。POST の行の宛先は `post.html` にして、nginx の proxy モジュールで本文を読み切ってから返す。

## 確かめ

| 確かめ | 結果 |
|---|---|
| `py_compile`・`--help`・`test_proxy_ab.py`（29 件）・`test_istat.py`（13 件、1 件 skip） | 通った |
| 付けないときの `--dry-run`（4 通りの引数）が基点 95052fdf と同じ | 同じ |
| 付けないときの `nginx.conf`（6 通り）・`prepare` の作る木が基点と同じ | 同じ |
| `--h3-tls-upstream` の `--dry-run` | 8 行（h2load）。h3load では POST の行を飛ばして理由を出す |

確かめていないこと: 実走（nginx・h2load・veil はこの端末で動かしていない）。`nginx -t`、POST の行で上流の接続が再利用されること、
1 MiB の行が既定の `--conns 128 --streams 10` で回ること。

## 足した分（2026-12-23）

- **足す組（B-900 の見直しの N2）**: HTTP/3 の下流 → HTTPS の上流への「流す上り」（大きい POST）。io_uring の回数（`raw_run`）はチャネルの待ちで実際に戻っても 0 にならないので、約 5 断片ごとに余分に譲り得る = その費用を測る。書きの上限を 16 塊（約 1 MiB）から詰めるかも、この組の隣の待ちの数字で決める

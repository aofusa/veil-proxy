# B-602: `buffering = "full"` で応答が上限を超えたとき、507 の後に 502 も書く

**状態: 修正済み（2026-12-09、fix/v0120-b600-h1-followups）**

（2026-12-09 に B-590〜B-593 の見直しで報告された。修正の前の木で、自己完結型 E2E で再現した）

## 事象

- `proxy_request_buffered`（`src/proxy/buffered.rs`）は、上流の応答がバッファの上限を超える（`BufferedBodyResult::LimitExceeded`、
  `buffer_headers = true`）と 507 を書いて `(507, 0, false, true)` を返す。呼び出し側の `proxy_http_pooled`（`src/proxy/forward.rs`）と
  `proxy_https_pooled`（`src/proxy/https.rs`）は、「送ったバイト数が 0 でステータスが 500 以上」を「まだ何も送っていない」と見て
  `write_gateway_error` を呼び、502（stale-if-error のルートは保存した応答）を続けて書いた。
- クライアントは同じ接続で `HTTP/1.1 507 …` の直後に `HTTP/1.1 502 …` を受け取った（下の試験で再現）。アクセスログ・メトリクスは
  507 で 1 回（`write_gateway_error` は渡されたステータスを返す）。

### 同じ推し量りに当たっていたもの

「大きさ 0・500 以上」の推し量りは、中継の関数がクライアントへ書いた（書こうとした）後に 0 を返す場合を全部取り違える:

- 上流の 5xx の応答をクライアントへ書けなかった（書き込みの失敗・期限切れ。`proxy_request_buffered` の各書き込み、
  `transfer_response_with_compression`・`transfer_https_response_with_compression` の見出しの書き込み、splice の経路の見出しの書き込み）:
  書きかけの応答の後に 502 を続けて書いた（期限切れなら、さらに `WRITE_TIMEOUT` 待った）。
- 上流が 502 を返し、クライアントへ書けなかった: プールから取り出した接続なら、冪等な要求を新しい接続で上流へもう一度送った
  （F-177 の再送の条件 `Some((502, 0, …))` に当たる）。
- 圧縮の経路（`transfer_compressed_response`）は、本文が途中で止まった（何も書いていない）ときと、見出し・本文を書けなかったときの
  どちらも `None` を返し、呼び出し側は 502 を書いた（見出しを書いた後の本文の書き込みの失敗なら、応答の途中に 502）。

### HTTP/2・HTTP/3

当たらない（推し量りが無い）:

- HTTP/2（`src/proxy/h2.rs` の `h2_proxy` と、その上流 HTTP/1.1 の経路）は、失敗の各箇所で HEADERS を送る前に
  `h2_emit_gateway_error` を呼んで戻る。再送は状態 0（`retry_on_empty`）で印を付ける。
- HTTP/3（`src/http3_server/request_task.rs`）は、上流の結果が `Result<BackendProxyResult, status>` で、`Err` のときだけ
  `send_error_response` を書く。
- どちらも `max_memory_buffer` を使わない（溜める上限は `MAX_COLLECTED_RESPONSE_BODY`〈64 MiB〉で、超えると HEADERS の前に 502）。
  同じ設定で HTTP/1.1 は 507、HTTP/2・HTTP/3 は上限より大きな応答もそのまま返す（ガイドの `compression-cache.md` は「507 を返す」とだけ
  書いている）。この票では変えていない（見つけたこととして報告する）。

## 修正

- 中継の関数の戻り値を `Relay`（`src/proxy/transfer.rs`）にした:
  - `Answered(ステータス, 送ったバイト数, 上流の接続を戻せるか, クライアントの接続を閉じるか)`: クライアントへ応答を書いた（書き始めた。
    書き込みに失敗したものを含む）。呼び出し側はもう何も書かない。
  - `Unanswered(ステータス)`: まだ何も書いていない（上流の応答を得られなかった）。呼び出し側がこのステータス（502・504）を返す。
- 変えた関数: `proxy_request_buffered`・`proxy_http_request_with_compression`・`transfer_response_with_compression`・
  `transfer_compressed_response`・`transfer_uncompressed_fallback`・`proxy_https_request_with_compression`・
  `transfer_https_response_with_compression`・`try_splice_proxy`（`Option<Relay>`。`None` は通常の経路へ戻る印のまま）・
  `splice_transfer_response_ktls`・`reply_chunked_too_large`。以前の `None`（要求を上流へ送れなかった等）は `Unanswered(502)`。
- 507 は `Answered(507, 0, false, true)`。クライアントへ書けなかったときは `Answered`（閉じる）で、502 を続けて書かない。
  `buffer_headers = true` の溜めた本文を書けなかったときは、以前は送ったバイト数 0 のまま接続を続け得た（500 未満の応答）ので、
  ほかの書き込みの失敗と同じく閉じる。
- 呼び出し側（`proxy_http_pooled`・`proxy_https_pooled`）は `Unanswered` のときだけ `write_gateway_error` を呼ぶ。F-177 の再送は
  `Unanswered(502)` のときだけ（以前の `None` と、何も書かずに 502 になった場合。上流の 502 を書けなかった要求は再送しない）。

### 変えていないこと

- 圧縮の経路の応答ヘッダの段の Proxy-Wasm のローカル応答（`transfer_compressed_response`）は、記録するステータスが上流のもののまま
  （ローカル応答のステータスでない）。以前と同じ。見つけたこととして報告する。
- 記録するステータス・送ったバイト数は、書いた応答については以前と同じ（507 は 0 バイト）。

## 確認

自己完結型 E2E `b602_h1_buffering_limit_answers_507_once`（`tests/standalone/route_preview_tests.rs`）。`mode = "full"`・
`max_memory_buffer = 1024` のルートに、4096 バイトの本文を返す平文の上流と TLS の上流。keep-alive の GET の応答を接続の終わりまで読み、
応答が 507 の 1 つだけであること。上限より小さい上流の 503 は 503 が 1 つ。メトリクスの 507 が 2・503 が 1・502 が 0。

要求あたりの命令数（「ホットパス」の「要求あたりの命令数」）の測り方:

- 1 要求ずつ流す計測: `tools/perf/proxy_ab.py --threads 1 --conns 1 --proxy-load-threads 1 --load-threads 1`（veil のワーカー 1 つ・
  接続 1 本・負荷のスレッド 1 つ）。並びの深さと park あたりの要求の数が負荷で動かないので、同じバイナリの揺れが平文で ±3 前後に
  収まる（TLS は ±25 前後）。比べる組ごとに 1 回の計測（ロックを 1 回取る）、同じ計測の中に A/A を並べ、`--summary` の中央値で読む。
  場合は `h1_proxy_3b`・`h1_proxy_54k`・`h1tls_proxy_3b`・`h1tls_proxy_54k`・`h1_file_3b`、epoll（`--features full,epoll`）と
  io_uring（`--features full`）のリリースのビルド。
- 関数ごとの内訳: ptrace で 1 命令ずつ進める道具で、ワーカーのスレッドの命令ポインタを要求ごとに数え（`rep` の繰り返しは 1 回の
  命令として数え、繰り返しの回数は別に数える。要求ごとの合計が中央値から ±2% を外れる要求は捨てる）、記号ごとに base と new を
  比べる。関数の入口のアドレスを通った回数で、要求あたりの呼び出しの数と 1 回あたりの命令数も見る（関数の命令数の差が、呼び出しの
  数の差か、1 回あたりの差かを分ける）。
- フューチャの大きさ: `RUSTC_BOOTSTRAP=1 CARGO_TARGET_DIR=target/tsz cargo rustc --profile=check --lib --features … --
  -Zprint-type-sizes`（`CARGO_INCREMENTAL=0`）。

aofish の WSL、debug ビルド、2026-12-09。「修正の前」は B-600・B-601・B-599 の修正と B-602 の試験を入れ、B-602 の修正だけを戻した木。

| 木 | io_uring（`--features full`） | epoll（`--features full,epoll`） |
|---|---|---|
| 修正の前 | **失敗**: 平文の上流・TLS の上流のどちらも `HTTP/1.1 507 Insufficient Storage …` の直後に `HTTP/1.1 502 Bad Gateway …`（ステータスの並び `[507, 502]`）。503 の場合は通る | （測っていない） |
| 修正の後 | ok | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b555 b557 b579 b580 b590 b591 b592 b593 b599 b600 b601 b602`
（16 passed）。`cargo check --no-default-features`・`cargo check --no-default-features --features http2`・
`cargo clippy --all-targets --features full -- -D warnings` も通った（splice の経路は `veil_ktls`、`transfer_compressed_response` の
空の版は `compression` の無いビルドだけにある）。

### 見直し（2026-12-09、fix/v0120-wave10-review-fixes）

- 見直しの指摘: `proxy_request_buffered` の、溜めた見出しと本文を 1 回で書く（`buffer_headers = true`）書き込みの失敗の出口は、
  `Answered(status, 0, false, true)` にしていた。B-602 の前は、この出口は書いたものとして下へ進み、最後の `(status, 0,
  backend_wants_keep_alive, until_close)` で、上流の本文をメモリへ読み切った接続をプールへ戻していた。B-602 は「閉じる」だけを
  変えるつもりで、上流の接続を戻すかも変えていた。`Answered(status, 0, backend_wants_keep_alive, true)` に戻した（上流の本文は
  区切りまで読んでいる。B-628 の規則どおり）。
- ほかの出口の値を B-602 の前（9af480df）と比べた（`proxy_request_buffered`・`proxy_http_request_with_compression`・
  `transfer_response_with_compression`・`transfer_compressed_response`・`proxy_https_request_with_compression`・
  `transfer_https_response_with_compression`・`try_splice_proxy`）。意図せず値が変わったのは上の 1 つだけだった。Proxy-Wasm の
  ローカル応答を書けなかった `None`（以前は呼び出し側が 502 を書いて上流の接続を捨てた）は `Answered(…, false, true)` になり、
  どちらも上流の接続を捨てる。ほかの出口は、以前のタプルと同じ値を `Answered`・`Unanswered` で返す。
- 試験: `b602_h1_buffering_limit_answers_507_once` を HTTPS のクライアントでも回す（平文と HTTPS のクライアントそれぞれで、平文の
  上流・TLS の上流の 507 と、503。メトリクスの 507 が 4・503 が 2・502 が 0）。504 がちょうど 1 つ返ることは
  `b599_h1_silent_upstream_answers_exactly_one_504`（B-599 の票）。

### 確認の結果

aofish の WSL、debug ビルド、2026-12-09。見直しの後の木（64bf1fa8 + 見直しの変更）。

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`cargo check --no-default-features --features http2`、`cargo doc --no-deps --no-default-features
  --features full,api`（`RUSTDOCFLAGS=-Dwarnings`）が通った。
- 単体（`--lib`）は `full` で 1615・`full,epoll` で 1573、`integration_tests` は 63、`standalone_e2e` は `full`・`full,epoll` とも 162、
  どれも通った。
- 新しい・変えた試験（`standalone_e2e` の `b592 b593 b599 b600 b601 b602 b626 b628 b632`）を io_uring で 20 回・epoll で 10 回、どれも
  通った。
- 修正を外した木で、試験が落ちることを確かめた（見直しの後の木から、表の箇所だけを戻した。E2E は io_uring、`--test-threads 3`）:

| 戻したもの | 落ちた試験と様子 |
|---|---|
| `proxy_request_buffered` の 507 を `Relay::Answered` から `Relay::Unanswered(507)` に | `b602_h1_buffering_limit_answers_507_once`: 平文・HTTPS のクライアント × 平文・TLS の上流の 4 つとも、507 の後に 502（`[507, 502]`） |

## ホットパス

- 戻り値の型が変わっただけ（タプルから同じ大きさの列挙。確保は無い）。受け付けた要求の経路で足した処理は無い（`Answered` を
  作る箇所は、以前タプルを作っていた箇所）。
- 呼び出し側の「大きさ 0・500 以上」の比較は無くなり、列挙の判別になった。

### 要求あたりの命令数（見直し。2026-12-09、fix/v0120-wave10-review-fixes）

見直しの計測で、4 つの修正（B-600・B-601・B-599・B-602）の後に、epoll の中継の要求あたりのユーザー空間の命令数が約 1% 増えたと
報告された（`h1_proxy_3b` +1.10%・`h1tls_proxy_3b` +1.02%・`h1_proxy_54k` +1.04%・`h1tls_proxy_54k` +0.68%。io_uring は変わらない）。
コミットごとに分けて測り直した。

方法: aofish の WSL。各コミットの `cargo build --release --features full,epoll`（io_uring は `--features full`）。
`tools/perf/proxy_ab.py`（F-357）で、修正の前（49f2eb99）のバイナリと交互に測る。比べる組ごとに 1 回の計測（ロックを 1 回取る）、
同じ条件の A/A を並べる。表の値は `insn_per_req` の new/base: 「中央値」「最良」は `--summary` の median・min の比、「組」は
同じ周の base と new の比のうち rps が 0.8〜1.25 倍に揃った周の中央値（括弧は揃った周の数）。

コミットごと（epoll、5 周）:

| 木（49f2eb99 からの累積） | `h1_proxy_3b` 中央値 / 最良 / 組 | `h1_proxy_54k` 中央値 / 最良 / 組 |
|---|---|---|
| A/A（49f2eb99 同士） | 0.9998 / 0.9986 / 0.9999 (5) | 0.9970 / 0.9862 / 0.9973 (4) |
| + B-600（151164da） | 1.0012 / 1.0009 / 1.0012 (5) | 1.0029 / 1.0015 / 1.0015 (5) |
| + B-601（b414ee2f） | 1.0007 / 1.0009 / 1.0009 (5) | 1.0019 / 1.0000 / 1.0010 (5) |
| + B-599（c5e0f7c9） | 1.0013 / 0.9971 / 1.0011 (4) | 1.0020 / 1.0002 / 1.0002 (5) |
| + B-602（afc34e41） | 0.9959 / 0.9963 / 0.9963 (5) | 1.0031 / 1.0019 / 1.0013 (5) |

同じ計測の中では、どのコミットも +0.31% を超えず、4 つを重ねた木は 3B で -0.4%・54KB で +0.1〜0.3%。1% の増加は出なかった。

修正の前の土台より前（元の作業の土台 9af480df。間に B-588・B-589 など 7 コミット）も、epoll で 5 周ずつ、9af480df を base に比べた
（1 回の計測）:

| 木（9af480df と比べる） | `h1_proxy_3b` | `h1_proxy_54k` | `h1tls_proxy_3b` | `h1tls_proxy_54k` |
|---|---|---|---|---|
| A/A（9af480df 同士） | 0.9996 / 1.0015 / 0.9997 (5) | 1.0004 / 0.9986 / 0.9995 (5) | 1.0002 / 0.9998 / 1.0004 (4) | 1.0004 / 0.9999 / 1.0002 (5) |
| 49f2eb99（4 つの修正の前） | 1.0002 / 1.0001 / 1.0001 (5) | 0.9962 / 0.9983 / 0.9980 (5) | 0.9991 / 1.0015 / 0.9991 (5) | 1.0002 / 1.0006 / 1.0009 (5) |
| afc34e41（4 つの修正の後） | 1.0012 / 1.0018 / 1.0014 (5) | 1.0034 / 1.0020 / 1.0032 (5) | 0.9998 / 0.9970 / 1.0003 (5) | 1.0002 / 1.0004 / 1.0004 (5) |

（値は中央値 / 最良 / 組。）どちらの土台から見ても 1% の増加は無い。この計測では `h1_proxy_54k` が 49f2eb99 から afc34e41 で
約 0.5% 増えて見え、同じ計測の A/A（-0.05%）より大きいが、コミットごとの計測（上の表、組 +0.13%）では出ていない。

1 要求ずつ流す計測（`--threads 1 --conns 1 --proxy-load-threads 1 --load-threads 1`。並びの深さと park あたりの要求の数が負荷で
動かない）では、同じバイナリの要求あたりの命令数の揺れが ±3 前後（0.01%）に収まり、差がそのまま読める（3〜5 周の値）:

| バイナリ | `h1_proxy_3b` | `h1tls_proxy_3b` |
|---|---|---|
| epoll 49f2eb99（修正の前） | 25,179 | 約 35,415 |
| + B-600（151164da） | 25,211（+32） | 約 35,440 |
| + B-601（b414ee2f） | 25,211（+32） | 約 35,448 |
| + B-599（c5e0f7c9） | 25,223（+44） | 約 35,450 |
| + B-602（afc34e41） | 25,218（+39） | 約 35,442（+27） |
| epoll 最終の木 | 25,220（+41、+0.16%） | 35,469（+56、+0.16%） |
| io_uring 最終の木 / 修正の前 | 25,781 / 25,802（-21） | 37,440 / 37,407（+33） |
| 見直しの計測のバイナリ（epoll、62d02764 → a5ec8fde） | 25,172 → 25,435（+263、+1.04%） | 35,434 → 35,632（+198、+0.56%） |

見直しで報告された 1% は、見直しの計測のバイナリの組では本当にある（1 要求ずつでも +1.04%）。その組の土台 62d02764 は、main で
戻した静的配信の修正（B-582〜B-595）を含む。同じ 4 つの修正が、今の土台（49f2eb99）の上では +39 命令（epoll）。受け付けた要求の
経路に足した行は無い（B-600 のキャッシュの当たりの枝は通らない）ので、差はコード生成（インライン展開・コード生成の単位の分け方）の
違いから来ている（関数ごとの内訳と、消した分・残った分は下の「要求あたりの命令数の内訳と削減」）。

各周の値は計測機の状態で動く: 同じ計測の中で、同じバイナリの `h1_proxy_3b` が rps 150k 前後の周で 24,456〜24,486、計測機が混んで
59k に落ちた周で 24,611〜24,612（0.5〜0.6% 多い。最終の木の epoll の A/A）。`h1_proxy_54k` は 100k 前後の周で 26,269〜26,275、40k 前後の周で
26,565〜26,708（1.1〜1.7% 多い。B-600 の計測の base）。計測をまたぐと、同じバイナリ（49f2eb99）の `h1_proxy_3b` の中央値が
24,395〜24,622 と 0.9% 動いた。別々の計測や、混み具合の違う周の値を比べると、コードが同じでも 1% 前後の差が出る（理由は確かめて
いない。docs/dev の計測の原則に足した）。

記号の大きさ（`nm`）で要求の経路の関数を比べた: B-600 で `handle_proxy` のフューチャの poll が 1,766 バイト（キャッシュの当たりの枝）、
B-599 で `proxy_http_pooled` が 733 バイト増え、B-602 で 714 バイト減った。ほかの差は、コード生成の単位の分け方が変わって、
ソースの変わらない関数のインライン展開が入れ替わったもの（`KtlsServerStream::read` の大きさも、見直しの変更の前後で変わった）。
命令数の差として測れるものは無かった。

見直しの後の最終の木（64bf1fa8 + 見直しの変更。B-626 の残りの受け渡し・B-601 の park の数え方を含む）と修正の前（49f2eb99）を、
両バックエンドで 7 周（中央値か最良が A/A より 0.1% 以上大きかった場合は、11 周で A/A と一緒に測り直した）:

| 場合 | epoll A/A | epoll 最終/前 | io_uring A/A | io_uring 最終/前 |
|---|---|---|---|---|
| `h1_file_3b` | 1.0003 / 1.0000 / 1.0000 (5) | 0.9995 / 0.9986 / 0.9990 (6) | 1.0010 / 1.0002 / 1.0003 (3) | 0.9967 / 0.9966 / 0.9967 (5) |
| `h1_proxy_3b` | 0.9996 / 0.9994 / 1.0001 (7) | 1.0002 / 0.9995 / 1.0002 (5) | 1.0015 / 1.0031 / 1.0009 (3) | 1.0000 / 0.9985 / 1.0005 (3) |
| `h1_proxy_54k` | 1.0002 / 1.0005 / 0.9975 (6) | 0.9991 / 1.0029 / 0.9996 (6) | 1.0006 / 0.9982 / 0.9984 (5) | 0.9964 / 0.9984 / 1.0000 (7) |
| `h1_proxy_54k`（11 周） | 1.0001 / 1.0008 / 1.0006 (8) | 1.0030 / 0.9994 / 1.0005 (8) | | |
| `h1tls_proxy_3b` | 0.9996 / 0.9994 / 0.9990 (7) | 1.0048 / 0.9986 / 1.0010 (6) | 0.9945 / 0.9997 / 1.0035 (3) | 1.0031 / 0.9997 / 0.9997 (3) |
| `h1tls_proxy_3b`（11 周） | 1.0004 / 0.9990 / 0.9990 (7) | 1.0017 / 0.9976 / 1.0003 (7) | 1.0135 / 0.9997 / 0.9995 (4) | 0.9991 / 1.0007 / 1.0006 (7) |
| `h1tls_proxy_54k` | 1.0015 / 1.0002 / 1.0008 (5) | 1.0003 / 0.9973 / 1.0006 (7) | 0.9955 / 0.9999 / 1.0038 (5) | 1.0120 / 0.9991 / 0.9984 (5) |
| `h1tls_proxy_54k`（11 周） | | | 1.0024 / 1.0000 / 0.9994 (9) | 1.0018 / 1.0055 / 1.0008 (11) |

（値は中央値 / 最良 / 組。）組の比は、最終/前が -0.33%〜+0.10%、A/A が -0.25%〜+0.38%。中央値と最良は、どちらかが A/A を
上回る場合が 7 周の計測にも 11 周の計測にもあるが、同じ場合で向きが揃わない（`h1tls_proxy_54k` の io_uring は 7 周で中央値 +1.2%・
11 周で +0.2%、最良は 7 周で -0.1%・11 周で +0.6%）。どちらのバックエンドでも、受け付けた要求の命令数は修正の前と見分けられない。
見直しで足した B-626（本文の後ろまで読んだ分の受け渡し: 読み取りごとの比較 1 つは以前の `n.min(remaining)` の置き換え、引数の
ポインタ 1 つ）と B-601（reactor の park ごとのスレッドローカルの加算 1 つ）も、この中に入っている。

### 要求あたりの命令数の内訳と削減（2026-12-13、fix/v0120-wave10-review-fixes）

1 要求ずつ流す計測で残っていた差（epoll の `h1_proxy_3b` +41・`h1tls_proxy_3b` +56、io_uring の `h1tls_proxy_3b` +33）を、ptrace で
1 命令ずつ数える道具（上の「確認」）で関数に分け、閉じる経路・まれな枝のコードを要求ごとに回る `poll` の外へ出した。

内訳（修正の前 49f2eb99 → 見直しの後の最終の木。道具で数えた要求あたりの差）:

| 場合（1 要求ずつの計測の差） | 関数ごとの差 |
|---|---|
| epoll `h1_proxy_3b`（+41） | `handle_proxy` の `poll` +31、`proxy_http_pooled` の `poll` +13、`rep` の繰り返し +24、タイマー（`Sleep::poll` +30・`BinaryHeap::pop` +9・`ExecutorState::with` -18）、`heap_collect` -11 |
| epoll `h1tls_proxy_3b`（+56） | `handle_proxy` +33、`proxy_http_pooled` +22、`rep` +24、圧縮の経路の 2 つ +7、タイマー（`Sleep::poll` +39・`pop` +21・`ExecutorState::with` -27） |
| io_uring `h1tls_proxy_3b`（+33） | `handle_proxy` +37、`proxy_http_pooled` +20、`proxy_http_request_with_compression` +9、`rep` +24、タイマー（`TimerState::register` -63） |

- タイマーの関数の差は、呼び出しの数が同じで 1 回あたりの命令数が変わったもの（1 命令ずつ止めると時刻が進み、タイマーのヒープの
  形が変わる。データで動く揺れで、コードの差でない）。
- `rep` の繰り返し +24 は `memmove`（大きくなったフューチャを移す）。
- `handle_proxy` の +31〜37 は、受け付けた要求が通らない B-600 のキャッシュの当たりの枝（本文の残りの判定と印）が `poll` に展開されて
  レジスタの割り当てが変わり、状態のポインタを読み直す `mov` が増えたもの（命令の並びを比べた）。
- `proxy_http_pooled` は B-599・B-602 で変えた関数（中継の結果の判別と F-177 の再送の条件）。

変えたこと（今の木の行）:

- `src/proxy/h1.rs:65` `CloseDrain`: 閉じる前の読み捨て（`lingering_drain_before_close`。最長 2 秒の `await`）を `handle_requests` の
  状態機械の外へ出した。`handle_requests`（`h1.rs:285`）は読み捨ててから閉じる接続を `Option<CloseDrain>` で返し、呼び出し側
  （`src/proxy/detect.rs:334`・`504`・`547`）がループから戻った後に `CloseDrain::run` を await する。`CloseDrain::later`（`h1.rs:75`）は
  `#[cold] #[inline(never)]`。Box にはしていない（値で返しても `handle_connection` のフューチャも小さくなり、Box で得るものが無い）。
- `#[inline(never)]` を足した（`#[cold]` は前から）: `unread_body_may_follow`（`h1.rs:123`）・`request_body_unread`（`h1.rs:147`）。
- `#[cold] #[inline(never)]`: `defer_body_drain`（`src/ktls_rustls.rs:121`・`src/simple_tls.rs:182`。以前は `#[inline]`）、
  `keep_pipelined`（`src/proxy/transfer.rs:15`。B-626 の本文の後ろの受け渡し）。
- `src/proxy/forward.rs:448` `hit_leaves_body_unread`（`#[inline(never)]`）: B-600 の当たりの枝の判定と印を関数へ出した。
- `src/proxy/forward.rs:792`: F-177 の再送の条件で、応答を得られなかった中継（`matches!(result, Relay::Unanswered(502))`）を先に見る
  （受け付けた要求は比較 1 つで抜ける）。
- 見直しの 2 回目（B-626 の票）で足した `hand_back_pipelined`・`head_end_seen`（`h1.rs:2398`・`2384`）は `#[inline(never)]`、
  `answer_body_timeout`（`transfer.rs:25`）は `#[cold] #[inline(never)]`。

フューチャの大きさ（バイト。`-Zprint-type-sizes`、`--features full,epoll` / `--features full`）:

| async fn | 修正の前 | 見直しの後 | A4 |
|---|---|---|---|
| `h1::handle_requests` | 7,296 / 6,392 | 7,400 / 6,496 | 7,184 / 6,280 |
| `detect::handle_connection` | 7,640 / 6,736 | 7,744 / 6,840 | 7,528 / 6,624 |
| `detect::handle_plain_http1_connection` | 7,440 / 6,536 | 7,544 / 6,640 | 7,328 / 6,424 |
| `forward::handle_proxy` | 11,776 / 11,616 | 11,800 / 11,640 | 11,784 / 11,624 |
| `forward::proxy_http_pooled` | 10,040 / 9,880 | 10,056 / 9,896 | 10,040 / 9,880 |
| `h1::CloseDrain::run`（閉じる経路だけ） | — | — | 696 / 552 |

接続ごとのフューチャ（`handle_requests`・`handle_connection`）は修正の前より 112 バイト、見直しの後より 216 バイト小さくなった
（両バックエンド）。見直しの 2 回目を入れた最終の木も、表の 6 つは A4 と同じ大きさ（`read_h2c_request_body` は epoll で 760 → 776・
io_uring で 480 → 472、`proxy_h2c` は同じ）。

1 要求ずつ流す計測（aofish の WSL、リリースのビルド、`proxy_ab.py --threads 1 --conns 1 --proxy-load-threads 1 --load-threads 1`、
修正の前と A4 の木を 5 周、`--summary` の中央値。同じ計測の流れの中の A/A〈修正の前同士、3 周〉は全部の場合で ±5 以内）:

| 場合 | epoll 前 → A4 | io_uring 前 → A4 |
|---|---|---|
| `h1_file_3b` | 12,074 → 12,068（-6） | 14,843 → 14,842（-1） |
| `h1_proxy_3b` | 25,177 → 25,188（+11） | 25,799 → 25,787（-12） |
| `h1_proxy_54k` | 26,326 → 26,336（+10） | 26,955 → 26,941（-14） |
| `h1tls_proxy_3b` | 35,405 → 35,453（+48） | 37,400 → 37,403（+3） |
| `h1tls_proxy_54k` | 71,831 → 71,873（+42） | 73,809 → 73,819（+10） |

見直しの後の木と A4 の木を直接比べると（3 周）、epoll の平文は -34〜-35、TLS は -5〜-10、io_uring の TLS は -25〜-26。

残った差（epoll の TLS の +42〜48）の内訳（道具で数えた。修正の前 → A4、epoll の `h1tls_proxy_3b`）: `handle_proxy` の `poll` +34、
`proxy_http_pooled` +18、`handle_requests` +6、最上位のフューチャ（`CatchUnwindFuture`。接続の処理が展開されている）+6、
圧縮の経路の 2 つ +7、`rep` の繰り返し +8（A4 の前は +24）、タイマーの揺れ。io_uring では B-600 の枝を出したことで `handle_proxy` の差が
+37 から +2 に消えたが、epoll では +32〜34 のまま残った（epoll の `poll` は同じソースでもレジスタの割り当てが変わったままで、
状態のポインタを読み直す `mov` が残る）。ここで探すのをやめた（試したのは上の「変えたこと」の全部）。

### 見直しの 2 回目を入れた木の命令数（2026-12-13）

見直しの 2 回目（B-626・B-628・B-632 の票の「見直し」）を入れた木は、A4 の木より要求あたり約 30 命令多かった（1 要求ずつ、3 周の
中央値。A4 → 2 回目）:

| 場合 | epoll | io_uring |
|---|---|---|
| `h1_file_3b` | 12,068 → 12,081（+13） | 14,846 → 14,843（-3） |
| `h1_proxy_3b` | 25,187 → 25,220（+33） | 25,785 → 25,822（+37） |
| `h1_proxy_54k` | 26,335 → 26,364（+29） | 26,945 → 26,976（+31） |
| `h1tls_proxy_3b` | 35,455 → 35,486（+31） | 37,433 → 37,465（+32） |
| `h1tls_proxy_54k` | 71,876 → 71,905（+29） | 73,851 → 73,890（+39） |

変更の組ごとに分けた（2 回目の木から 1 つの組だけを A4 に戻した木を、A4 と比べた。`h1_file_3b` / `h1_proxy_3b` / `h1tls_proxy_3b`、
3 周の中央値の差）:

| 木 | epoll | io_uring |
|---|---|---|
| h2c の受け渡し（`forward.rs`）だけを戻す | +14 / +28 / +33 | +3 / +35 / +35 |
| 要求の処理のループ（`h1.rs`: 受け渡し・判定・閉じる箇所・数え方）だけを戻す | +13 / +25 / +20 | +1 / +33 / +39 |
| 408 の期限と退避ファイルの持ち主（`compress.rs`・`https.rs`・`buffered.rs`・`transfer.rs`・`handler.rs`・`offload.rs`）だけを戻す | +16 / +31 / +28 | +2 / +32 / +37 |
| 2 回目の木で、h2c の本文の読み取りを `poll` の外へ出す（`#[inline(never)]` の `poll` を挟む） | +52 / +217 / +172 | -23 / -8 / -14 |

- どの組を戻しても増えたまま: 1 つの変更から来る命令ではない。io_uring の `handle_proxy` の `poll` は、1 命令ずつ数える道具で
  +30（`h1_proxy_3b`）・+36（`h1tls_proxy_3b`）で、増えた命令は全部、フューチャの状態のポインタをスタックから読み直す `mov`（29 個。
  A4 の木では callee-saved のレジスタに置いたまま）。ソースの同じ関数（h2c の受け渡しを戻した木の `handle_proxy` は A4 と同じ）
  でも、クレートのほかの箇所の変更でレジスタの割り当てが変わる。epoll の増えは道具では関数に分けられなかった（`handle_requests`
  +2・`handle_proxy` +1 で、残りは割り当て器と vDSO の、1 命令ずつ止めると動く数）。
- h2c の本文の読み取りを外へ出すと、io_uring は A4 より少なくなったが、epoll は 52〜217 増えた。まれな経路の数行の置き方で、
  受け付けた要求の命令数が両方のバックエンドで逆向きに数十〜200 動く。採らなかった。ここで探すのをやめた。

### 最終の木の計測（2026-12-13）

最終の木（2 回目の木に、clippy の理由付き allow を 2 つ足しただけ）のリリースのバイナリを、修正の前（49f2eb99）と比べた。aofish の
WSL、1 要求ずつ（上と同じ）、比べる組ごとに 1 回ロックを取る。`h1_proxy` は 5 周、A/A（修正の前同士）は 3 周、ほかの 3 つは 3 周。
値は `--summary` の中央値:

| 場合 | epoll 前 → 最終 | epoll A/A | io_uring 前 → 最終 | io_uring A/A |
|---|---|---|---|---|
| `h1_proxy_3b` | 25,178 → 25,220（+42） | 0 | 25,801 → 25,819（+18） | -2 |
| `h1_proxy_54k` | 26,327 → 26,362（+35） | -1 | 26,956 → 26,977（+21） | +1 |
| `h1tls_proxy_3b` | 35,410 → 35,489（+79） | | 37,408 → 37,445（+37） | |
| `h1tls_proxy_54k` | 71,830 → 71,910（+80） | | 73,826 → 73,859（+33） | |
| `h1_file_3b` | 12,074 → 12,081（+7） | | 14,842 → 14,841（-1） | |

±10 に収まったのは `h1_file_3b`（両方）だけ。io_uring の `h1_proxy` は +18〜21、epoll は +35〜42、TLS は +33〜80（増えの内訳は
上の 2 つの節。io_uring の `handle_proxy` の状態のポインタの読み直し 29 命令と、epoll の B-600 以来の `handle_proxy` の +32〜34）。

1 要求あたりのシステムコール（LD_PRELOAD で libc の包みと `syscall(2)` の番号ごとに数えた。暖機の後に 20,000 要求ずつ、3 周の
中央値。futex は数えない）は、修正の前と同じ:

| 場合 | epoll 前 / 最終 | io_uring 前 / 最終 |
|---|---|---|
| `h1_proxy_3b` | 10.008 / 10.006（`read` 3・`write` 2・`epoll_wait` 2・`poll` 2・`ioctl` 1） | 7.007 / 7.007（`io_uring_enter` 2・`read` 2・`write` 2・`ioctl` 1） |
| `h1_proxy_54k` | 12.008 / 12.008（3B の内訳から `write` が 1 つ減り、`splice` 2・`send` 1） | 9.008 / 9.009（3B の内訳から `write` が 1 つ減り、`splice` 2・`send` 1） |

フューチャの大きさは上の表（最終の木の allow は型を変えない）。

### 4 回目の木の計測（リリースと dist。2026-12-14）

4 回目の見直し（B-626 の見直し 3・B-628 の見直し 2: 閉じる経路・停止の前の待ち・パイプラインの数え方。キープアライブで続ける
要求の経路に増えたのは、閉じるかを決める比較 1 つ）の木を、修正の前（49f2eb99）と比べた。リリースのほかに `--profile dist`
（fat LTO・codegen-units 1。計測の道具のためにシンボルを残す `CARGO_PROFILE_DIST_STRIP=none`。命令は同じ）でもビルドした。
aofish の WSL、1 要求ずつ（上と同じ）、比べる組ごとに 1 回ロックを取る。`h1_proxy` は 5 周、ほかは 3 周、A/A（修正の前の
同じバイナリ同士。dist は修正の前の 2 つの写し）は 3 周。値は `--summary` の中央値:

| 場合 | epoll リリース | epoll dist | io_uring リリース | io_uring dist |
|---|---|---|---|---|
| `h1_proxy_3b` | 25,178 → 25,198（+20） | 24,074 → 24,100（+26） | 25,800 → 25,799（-1） | 24,252 → 24,274（+22） |
| `h1_proxy_54k` | 26,326 → 26,345（+19） | 25,187 → 25,213（+26） | 26,956 → 26,964（+8） | 25,366 → 25,387（+21） |
| `h1tls_proxy_3b` | 35,413 → 35,511（+98） | 34,014 → 34,057（+43） | 37,407 → 37,416（+9） | 35,147 → 35,173（+26） |
| `h1tls_proxy_54k` | 71,837 → 71,927（+90） | 70,462 → 70,509（+47） | 73,823 → 73,843（+20） | 71,574 → 71,624（+50） |
| `h1_file_3b` | 12,074 → 12,054（-20） | 11,542 → 11,542（0） | 14,843 → 14,832（-11） | 13,521 → 13,528（+7） |
| A/A `h1_proxy_3b` | 0 | +2 | 0 | -1 |
| A/A `h1_proxy_54k` | +1 | | +1 | |
| A/A `h1tls_proxy_3b` | | 0 | | +7 |

3 回目の木（上の節。測る経路は 4 回目と同じで、違いは閉じる経路だけ）の dist も同じ計測機で測った（修正の前との差）:
`h1_proxy_3b` epoll +27・io_uring +24、`h1_proxy_54k` +26・+22、`h1tls_proxy_3b` +52・+28、`h1tls_proxy_54k` +52・+43、
`h1_file_3b` 0・+4。

- リリースの差は、測る経路を変えていない 2 つの木の間で 20〜30 動いた（epoll の `h1_proxy_3b` +42 → +20、`h1tls_proxy_3b`
  +79 → +98、io_uring の `h1_proxy_3b` +18 → -1、`h1tls_proxy_3b` +37 → +9）。dist は 0〜9（+27 → +26、+52 → +43、+24 → +22、
  +28 → +26）。
- dist でも、`h1_proxy` は A/A（±2）を超えて +21〜26、TLS は +26〜50（io_uring の TLS の A/A は +7）残る。`h1_file_3b` は
  A/A の内。1 要求あたりのシステムコールは上の節（変えた経路は閉じる接続だけ）。

dist のバイナリの関数ごとの内訳（1 命令ずつ進めて数える道具。1 つのワーカー・1 本の接続で 20 要求、外れ値を除いた平均。修正の
前の dist → 4 回目の dist。表に無い関数は ±2 未満）:

| 関数 | epoll `h1_proxy_3b` | io_uring `h1_proxy_3b` | epoll `h1tls_proxy_3b` | io_uring `h1tls_proxy_3b` |
|---|---|---|---|---|
| `handle_proxy` の `poll` | 711 → 740（+29） | 714 → 743（+29） | 750 → 779（+29） | 790 → 821（+31） |
| `proxy_http_pooled` の `poll` | 810 → 795（-15） | 810 → 796（-14） | 427 → 424（-3） | 466 → 462（-4） |
| `serve_cleartext` の `poll` | 41 → 44（+3） | 164 → 176（+12） | | |
| 接続のタスク（`PoolInner` の `poll`） | | | 150 → 158（+8） | 225 → 237（+12） |
| `proxy_http_request_with_compression` | | | 208 → 215（+7） | 1,317 → 1,320（+3） |
| `transfer_response_with_compression` | | | 1,172 → 1,176（+4） | |
| `handle_requests` | 2,072 → 2,072（0） | 2,411 → 2,413（+2） | 2,130 → 2,134（+4） | 2,129 → 2,129（0） |
| 道具で数えた合計 | 26,359 → 26,378（+19） | 29,940 → 29,951（+11） | 37,747 → 37,801（+54） | 38,295 → 38,408（+113） |

- `handle_proxy` の `poll` の +29〜31 は、ほぼ全部がスタックから読む `mov`（`h1_proxy_3b` で epoll +25・io_uring +28）。修正の
  前はフューチャの状態のポインタを callee-saved のレジスタ（`%rbx`・`%r13`）に置いたまま読み、4 回目の木では `(%rsp)` から
  読み直してから読む。リリースで見た io_uring の 29 個の読み直し（上の節）と同じ形で、fat LTO・codegen-units 1 でも残る。
  ほかは `cmove` +5・`movw` -6。`proxy_http_pooled` は平文で -14〜15（`cmp`・`jne` が減った）。
- 道具の合計は 1 回の 18〜19 要求の平均で、記録した時間の中のまれな仕事も入る（io_uring の TLS の +113 には、アロケータの
  回収〈`heap_collect` +20・`heap_purge` +17〉と、新しいスレッドのスレッドローカルの後始末の登録〈`calloc`・
  `__cxa_thread_atexit_impl` など約 +23〉が入る）。要求あたりの差は上の 1 要求ずつの計測の中央値で見る。
- dist で残る `handle_proxy` の読み直し（約 29 命令。平文で約 0.1%）は、この票では追わず
  [F-363](../features/F-363-h1-handle-proxy-poll-state-pointer-reloads.md) に分けた（同じ関数を触る HTTP/1.1 の残りの修正と
  一緒に、修正の前の数へ戻す）。

### 5 回目の木の計測（dist。2026-12-14）

5 回目の見直し（B-626 の見直し 4・B-628 の見直し 3）の木を、4 回目の dist（上の節の `dfin4`）・修正の前の dist（49f2eb99）と
比べた。キープアライブで続ける要求の経路に入る変更は 2 つ: R5-1（集約で閉じる要求に読み捨ての印を付ける。割り当てを取れた
ときだけ `#[cold]` の関数を呼ぶ）と R5-2（本文の無い要求の後ろが CR・LF だけならパイプラインと数えない）。aofish の WSL、
`--profile dist`（`CARGO_PROFILE_DIST_STRIP=none`）、1 要求ずつ（`--threads 1 --conns 1 --proxy-load-threads 1
--load-threads 1`）、5 周（A/A は 3 周）、`--summary` の中央値。値は要求あたりの命令数（`h1_proxy_3b` / `h1tls_proxy_3b`）:

| 組 | epoll | io_uring |
|---|---|---|
| 4 回目 → 5 回目の最初の版 | 24,100 → 24,100（0） / 34,065 → 34,061（-4） | 24,275 → 24,285（+10） / 35,175 → 35,192（+17）。もう一度: +14 / +18 |
| 修正の前 → 5 回目の最初の版 | +25 / +52 | +32 / +48 |
| A/A（修正の前の 2 つの写し） | 0 / -1 | +1 / 0 |

io_uring で 4 回目より増えたので、どちらが増やしたかを分けた（io_uring の dist。R5-1 か R5-2 の一方だけを外した木）:

| 組 | `h1_proxy_3b` | `h1tls_proxy_3b` |
|---|---|---|
| 4 回目 → R5-1 を外した木 | +10 | +6 |
| 4 回目 → R5-2 を外した木 | +2 | +8 |
| 5 回目の最初の版 → R5-1 を外した木 | 0 | +1 |
| 5 回目の最初の版 → R5-2 を外した木 | -7 | -7 |

1 命令ずつ数える道具（1 つのワーカー・1 本の接続で 18〜20 要求）では、R5-2 を外した木と 5 回目の最初の版の差は
`handle_requests` の `poll` だけで、`h1_proxy_3b` 2,417 → 2,424・`h1tls_proxy_3b` 2,133 → 2,140（どちらも +7）。ほかの関数
（`handle_proxy`・`proxy_http_pooled` など）は同じ。実行した命令を並べると、`mov` が +8（ほかは ±1〜2）で、後ろが空なら
呼ばれない `carries_a_request` の呼び出しを `is_pipelining` に足したことで、`handle_requests` の `poll` 全体のレジスタの
割り当てが変わった（`is_pipelining` 自身も、分岐の無い `setne`・`and` から `test`・`jne` になった）。検査そのものは
実行されていない。

R5-2 の形を変えて比べた（io_uring の dist。`handle_requests` の `poll` は 1 命令ずつ数えた値）:

| R5-2 の形 | 4 回目との差（`h1_proxy_3b` / `h1tls_proxy_3b`） | `handle_requests` の `poll`（`h1_proxy_3b` / TLS） |
|---|---|---|
| R5-2 を外した木 | +2 / +8 | 2,417 / 2,133 |
| 最初の版（`!rest.is_empty() && carries_a_request(rest)`） | +10〜14 / +17〜18 | 2,424 / 2,140 |
| `carries_a_request` に `#[cold]` | +12 / +13（最初の版と 0 / 0） | 2,424 |
| `carries_a_request` を展開（呼び出し無し） | 最初の版と -3 / -1 | |
| 最初のバイトで決める（`match rest.first()`。CR・LF のときだけ呼ぶ。採った形） | +5 / +9 | 2,419 / 2,135 |
| 上の形 + 集約の式を `may_shed(..) && take_shed_close(..)` の順に | +5 / +11（採った形と 0 / -9） | 2,419 / 2,135 |

- 採った形（最初のバイトで決める）は、4 回目と比べて io_uring の `handle_requests` の `poll` が +6（`h1_proxy_3b`・TLS とも）、
  1 要求ずつの計測で +5 / +9。epoll は +3 / -3（A/A の内）。
- 採った形から R5-1 の印だけを外した木の `handle_requests` の `poll` は 2,418 / 2,134（4 回目より +5 / +5。採った形はそこから
  +1）、R5-2 を外した木（R5-1 だけ）は +4 / +4。足し算にならない（どちらもレジスタの割り当ての変化で、片方だけでも数命令
  動く）ので、どちらか一方のせいとは言えない。R5-2 の最初の版だけが、はっきり大きかった（+7）。
- 残りの差（io_uring で要求あたり約 6 命令、0.02%）は F-363 で扱う（レジスタの割り当ては、変更の無い関数でもほかの箇所の
  変更で数命令動く）。
- 同じバイナリの中央値は、組をまたいでも `h1_proxy_3b` で ±2（io_uring の 5 回目の最初の版は 8 回の計測で 24,283〜24,285）、
  TLS で ±5〜8 動いた。数命令の差は 1 命令ずつ数える道具の `handle_requests` の値（決まった数になる）で見た。

## 関連

- B-17（何も書いていない上流の失敗に 502・504 を即時に返す）・B-293（splice の経路の ABORT）・B-593（記録した応答と書いた応答を
  合わせる）・F-177（プールの接続の再送）・F-257

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。

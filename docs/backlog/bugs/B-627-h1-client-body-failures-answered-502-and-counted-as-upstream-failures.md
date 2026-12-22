# B-627: HTTP/1.1 の中継で、クライアント側の本文の失敗が 502 になり、上流の失敗として数えられる

**状態: 修正済み（2026-12-20。W17a の 1 段目。B-600〜B-602 の見直しで報告された）**

## 事象

- HTTP/1.1 の上流へ本文を中継する経路（`proxy_http_request_with_compression`・`proxy_https_request_with_compression`・
  `proxy_request_buffered`）は、本文の中継の失敗を全部 `Relay::Unanswered(502)` にする:
  - `transfer_chunked_body` の `Invalid`（チャンクの形の誤り）・`Failed`（クライアントが閉じた・`READ_TIMEOUT` で止まった、または上流へ
    書けなかった）。
  - `transfer_exact_bytes` が `Content-Length` に届かずに終わった（クライアントが閉じた・止まった、または上流へ書けなかった）。
- 呼び出し側は 502（stale-if-error のルートは保存した応答）を返し、`handle_proxy` は `status < 500` でないので
  `upstream_group.record_request(server, …, false)` でサーキットブレーカー・外れ値の排除の失敗に数える。
- 例: サーキットブレーカーのある上流のグループへ、`Content-Length: 1000` の見出しと 10 バイトを送って閉じる要求を 5 回送ると、健全な
  サーバの失敗が 5 回数えられ、エラー率で排除され得る。chunked の本文に `zz\r\n` を送っても同じ。
- 見出しと一緒に届いた本文のチャンクの形の誤りは、見出しの段で 400 を返す（同じ誤りが、届いた時期で 400 と 502 に分かれる）。
- B-555 は上限超過（`SizeLimitExceeded`）だけを 413 にして、この数え方から外した（「クライアントが上流の回路を開けられる」）。
  ほかのクライアント側の失敗は残っている。

## 影響

- どのクライアントでも、壊れた・途中で止めた本文を送るだけで、健全な上流のサーバをサーキットブレーカー・外れ値の排除で外させ得る。
- クライアントの誤りに 502 を返す（ログ・メトリクスで上流の障害に見える）。

## 案

- 本文の中継の関数が、どちらの側で失敗したか（クライアントの読み取り・形の誤り／上流への書き込み）を返す。
- クライアント側の失敗は、クライアントへの応答（形の誤りは 400、止まった本文は 408）にして、`status < 500` で `record_request` の
  失敗に数えない。閉じる前に読み捨てる印（`defer_body_drain`）を付ける。上流への書き込みの失敗だけを 502（と F-177 の再送の
  候補。B-629）にする。
- 試験: サーキットブレーカーのある上流のグループに、途中で閉じる本文・壊れたチャンクの要求を送り、400・408 が返り、ブレーカーが
  開かず、健全なサーバが排除されないこと。

## 修正

- 要求の本文の中継が、どちらの側で終わったかを返す（`src/proxy/transfer.rs`）:
  - `BodyEnd`（`Done`・`ClientClosed`〈EOF・読み取りの誤り〉・`ClientStalled`〈止まった〉・`Upstream`〈上流へ書けなかった〉）。
    `transfer_exact_bytes` はこれを返す（以前は送ったバイト数）。splice の経路の `splice_body_transfer` も（送ったバイト数と一緒に）。
  - `ChunkedTransferResult::Ended(BodyEnd)`（以前の `Failed`）。
- `Relay` に 2 つ足した（`Dead` は B-629）: `Client(u16)` = 要求の本文がクライアントの側で終わった（400 = チャンクの形の誤り、408 =
  止まった本文〈ルートの `client_body_timeout_secs` の間届かない。B-707〉、413 = 上限を超えた chunked の本文、
  0 = クライアントが閉じた〈何も書かない〉）。中継の関数（`proxy_http_request_with_compression`・
  `proxy_https_request_with_compression`・`proxy_request_buffered`・splice の `try_splice_proxy`）は書かずに返し、プールの関数
  （`proxy_http_pooled`・`proxy_https_pooled`）が `forward::answer_client_body_end`（`#[cold]`）で答える: 応答を書き（期限
  `WRITE_TIMEOUT`）、読み捨ての印を付け（要求の処理のループが閉じる箇所で `CloseDrain`）、閉じる。上流の接続はプールへ戻さない
  （本文の途中なので）。stale-if-error の保存した応答も返さない（上流の誤りではない）。中継の `poll` から待ちを 1 つ外した
  （以前の 408 の `answer_body_timeout` と `reply_chunked_too_large` を消した）。
- 記録しない印: `answer_client_body_end` は返すステータスに `CLIENT_ENDED`（0x8000）を足す。`handle_proxy` は受け付けた要求の比較
  （`status < 500`）を 1 つのまま、成功でない枝（`record_unsuccessful`。`#[cold]`）でだけ印を見て、記録せずに外して返す
  （閉じたクライアントの 0 は `None`: アクセスログも書かない。以前の切れた接続と同じ）。h2c の上流のルートで本文を読めなかった
  400・413（以前は成功に数えた）、gRPC の大きすぎる本文の 413 も同じ。以前は成功に数えていた 408・413 も数えなくなった（B-651 の
  プローブの返しと揃える）。
- splice の経路（Linux の平文・kTLS のクライアントの `Content-Length` の本文）にもルートの本文の期限（`client_body_timeout_secs`）を
  効かせた。以前は固定の `READ_TIMEOUT`（30 秒）だけだった。期限の意味は「本文が届かなくなってから」で、クライアントの読み取りの
  待ち（`readable`）ごとに掛ける（`splice_body_transfer` の引数 `src_idle`。上流への書き込みの待ちは `WRITE_TIMEOUT` のまま）。
  W17a の 3〜4 段目では中継の全体を本文の期限で包んでいて（ユーザー空間の中継の B-632 の形）、届き続けている長いアップロードを
  408 で切り、上流が読まなくなった本文もクライアントの 408 にした（記録もしない。v0.11.0 は記録した 502）。5 段目の見直しで
  直した（利用者の判断: 本文の期限は全部の経路で idle の期限。B-707）。
- 上流へ書けなかったときだけ 502（`Relay::Dead`。プールの接続なら F-177 の再送の候補。B-629）。

## 確認

- この票の自己完結型 E2E は Unix だけ（`#[cfg(unix)]`。上流を手で書く試験の `std::net::TcpListener`・`Read`・`Write` の取り込みが、このファイルでは Unix だけ。上流の関数も同じに絞る〈Windows では使われない関数も誤りになる〉。単体の試験（`transfer_helpers_report_which_side_ended`）は全部の OS で回る）。
- 自己完結型 E2E `b627_client_body_failures_are_not_upstream_failures`（`tests/standalone/route_preview_tests.rs`）: サーキット
  ブレーカー（`failure_threshold = 2`）と外れ値の排除（`error_rate_threshold = 0.5`）のある 3 つのグループ（平文の上流・
  `buffering = "full"`・TLS の上流。止まった本文は `client_body_timeout_secs = 1` のルート、ほかは 30 秒のルート〈遅いホストで、
  上流が見出しを受けたのを待つ間に期限が切れて別の理由で落ちないように。5 段目の見直し〉）へ、壊れたチャンク（400）・止まった `Content-Length` の本文
  （408）・途中で閉じた chunked・`Content-Length` の本文（応答なし・EOF）を、平文と TLS のクライアントから送る（上流が見出しを
  受け取ったのを待ってから壊す）。その後の要求が 200、ブレーカーの状態が 0 のまま・開いた回数が無い・排除されない・502 が 0・
  400 と 408 の数が合うこと。
- 単体 `transfer_helpers_report_which_side_ended`（`src/proxy/h1.rs`）: `transfer_exact_bytes`・`transfer_chunked_body` が、
  クライアントが閉じた・上流が閉じた・形の誤り・上限超えを見分けること。
- 既存の試験の期待を変えた: `parity_tests::b293_truncated_request_body_is_not_resent_upstream`（splice の経路で本文の途中で送信側を
  閉じたクライアント）は `502` を期待していた。今はクライアントへ何も書かない（閉じたクライアント）ので、応答が空であることを
  見る（上流が要求の見出しを 1 回だけ受けることは同じ）。1〜3 段目の全体の試験（W17a の c3）で、この試験だけが両方の
  バックエンドで落ちて見つかった（ほかの 212 件は通った）。

### W17a の検証（共通。aofish の WSL〈`~/vv/w4`〉、debug ビルド、2026-12-20。土台 main 5ffb6a0f、各段の木は累積）

W17a の票（B-611・B-627・B-629・B-651・B-686・B-697・B-698・B-699・B-707・B-709・F-374）の共通の確認はここに書く。5 段目の木は
回さずに 6 段目（5 段目の見直しの修正を入れた累積の木）で確かめた。7 段目（性能だけの段。試験は変えていない）は、GitHub で
回らないものだけをこの機械で回した（命令数の計測・この束の試験の 20 回・変異・fmt と clippy 1 通り）。ほかは統合のときの
GitHub（ci・nightly・bindings）。

| 木 | fmt・clippy 4 通り・rustdoc | 単体（`full`／`full,epoll`／`handler,http3`） | 自己完結型 E2E 全部（`full`／`full,epoll`） | 新しい・変えた試験の 20 回 | lint・ライブラリの E2E（rust） |
|---|---|---|---|---|---|
| 1〜3 段目 | 通った | 1702／1656／1199 通った | 212／213（両方で `parity_tests::b293_truncated_request_body_is_not_resent_upstream` だけが落ちた。試験の期待を直した。上の「確認」） | E2E（`b627 b629 b651 b686`）io_uring・epoll とも 20/20、ブレーカーの単体 20/20 | 通った |
| 4 段目 | 通った | 1702／1656／1199 通った | 216／216 通った | E2E（`b627 b629 b651 b686 b697 b698 b699 b293_truncated`）io_uring・epoll とも 20/20 | 通った |
| 6 段目 | 通った | 1705／1659／1202 通った | 218／218 通った（ハンドラのビルド〈`full,api`〉の `b709 b707 b632` も通った） | E2E（`b627 b629 b632 b651 b686 b698 b699 b707 b709 b293_truncated` の 12 件。`b707` は `b697_b707` を含む）io_uring・epoll とも 20/20、単体（`halfopen b707_body_readers transfer_helpers b698_tests drain_request_body body_drain_refusal` の 11 件）io_uring・epoll とも 20/20 | lint は通った（1 回目は `check-user-docs.py` が `examples/config.toml` の注釈の票番号を指摘。消して通った）、ライブラリの E2E（rust）は通った |
| 7 段目 | fmt と clippy（`--all-targets --features full -- -D warnings`）は通った（ほかの 3 通りと rustdoc は GitHub） | GitHub | GitHub | E2E（6 段目と同じ 12 件）・単体（6 段目の 11 件と `head_read_ended_tells_no_byte_from_some_bytes`）とも io_uring・epoll で 20/20 | GitHub |

clippy の 4 通りは `--all-targets -- -D warnings` で `--features full`・`--features full,epoll`・`--no-default-features`・
`--no-default-features --features full,api`。rustdoc は `--no-deps --no-default-features --features full,api`（`-D warnings`）。lint は
`tools/lint` の `check-messages.py`・`check-user-docs.py`・`check-agents-md.py` とそれぞれの自己試験、`tools/perf` の
`test_proxy_ab.py`・`test_istat.py`。

要求あたりの命令数（ユーザー空間。dist〈fat LTO・シンボルを残す〉、`tools/perf/proxy_ab.py --threads 1 --conns 1
--proxy-load-threads 1 --load-threads 1`、5 回の中央値。同じ計測の中に A/A〈土台/土台〉を並べ、A/B〈土台/その段の木〉と比べる）:

| 場合 | io_uring A/A（1〜3 段目の計測） | io_uring A/B（1〜3 段目） | io_uring A/A（6 段目の計測） | io_uring A/B（6 段目） | epoll A/A（1〜3 段目の計測） | epoll A/B（1〜3 段目） | epoll A/A（6 段目の計測） | epoll A/B（6 段目） |
|---|---|---|---|---|---|---|---|---|
| `h1_proxy_3b` | 24259 → 24259（1.0000） | 24259 → 24276（1.0007） | 24283 → 24278（0.9998） | 24281 → 24333（1.0021） | 24085 → 24085（1.0000） | 24086 → 24108（1.0009） | 24096 → 24096（1.0000） | 24097 → 24141（1.0018） |
| `h1_proxy_54k` | 25370 → 25372（1.0001） | 25370 → 25391（1.0008） | 25394 → 25394（1.0000） | 25396 → 25453（1.0022） | 25195 → 25194（1.0000） | 25195 → 25219（1.0010） | 25209 → 25207（0.9999） | 25208 → 25261（1.0021） |
| `h1tls_proxy_3b` | 35162 → 35161（1.0000） | 35162 → 35182（1.0006） | 35346 → 35343（0.9999） | 35341 → 35367（1.0007） | 34053 → 34051（0.9999） | 34047 → 34049（1.0001） | 34221 → 34227（1.0002） | 34221 → 34208（0.9996） |
| `h1_file_3b` | 12808 → 12807（0.9999） | 12808 → 12808（1.0000） | 12818 → 12816（0.9998） | 12818 → 12810（0.9994） | 10831 → 10832（1.0001） | 10831 → 10834（1.0003） | 10836 → 10835（0.9999） | 10836 → 10839（1.0003） |
| `h2c_proxy_3b` | 32676 → 32718（1.0013） | 32712 → 32662（0.9985） | 32432 → 32461（1.0009） | 32512 → 32448（0.9980） | 30908 → 30890（0.9994） | 30881 → 30912（1.0010） | 30843 → 30803（0.9987） | 30819 → 30798（0.9993） |
| `h1_buffered_3b`（F-374） | — | — | 28342 → 28346（1.0002） | 28348 → 28474（1.0044） | — | — | 25026 → 25028（1.0001） | 25026 → 25118（1.0037） |
| `h1_buffered_54k`（F-374） | — | — | 29068 → 29076（1.0003） | 29074 → 29212（1.0047） | — | — | 25751 → 25752（1.0000） | 25752 → 25850（1.0038） |

（4・5 段目の木は別に計測していない。6 段目の木は 4〜6 段目を含む累積で、同じ計測の中に土台/土台の A/A を並べた。溜める経路の
行〈F-374〉は 6 段目の計測から）。1〜3 段目の `h1_proxy_3b` の +17〜22 は
`proxy_http_pooled` の `Relay` の照合（`Dead`・`Client` の 2 つの枝）と `select_with_key` の +3（`would_allow`）で、1 命令ずつ数える
道具の関数ごとの内訳で見た（ほかの関数は ±1 以内）。

6 段目の関数ごとの内訳（1 命令ずつ数える道具、20 要求のうち典型の 17〜18 要求の平均。土台 → 6 段目の木）:

- `h1_proxy_3b`: io_uring は合計 +50（29901 → 29951）で、`proxy_http_pooled`（中継の関数を畳み込んだもの）+49・
  `handle_requests` +6・`select_with_key` +3・`handle_proxy` −5、タイマーの関数（`Sleep::poll`・`BinaryHeap::pop`・
  `fire_expired`）が合わせて +8。epoll は合計 +40 で、`proxy_http_pooled` +46・`select_with_key` +3・`handle_requests` +1・
  `handle_proxy` −5・タイマーが +10。1〜3 段目の木の `proxy_http_pooled` の増え（`Relay` の照合）より大きい分は、4〜6 段目の中継の
  終わりの見分け（`Dead`〈B-629〉・`Client`〈B-627〉・本文の期限の引数〈B-707〉）で、関数の中の内訳は分けていない。
- `h1tls_proxy_3b`: io_uring は合計 +13（`transfer_response_with_compression` が別の関数になり +1069、呼び出し元の
  `proxy_http_request_with_compression` が −1035。畳み込みの境目が動いただけで、差し引き +34。ほかはタイマー +21・
  `handle_requests` +8・`select_with_key` +3）。epoll は合計 −6。
- `handle_requests` の +6（io_uring）・+1（epoll）は B-709 の分ではない: 10 MiB 以下の要求は経路を見る前の断りで定数と
  比べて終わり、比べる式も以前と同じ（`!is_chunked && content_length > MAX_BODY_SIZE` の後にだけ共有の値を読む）。
  （7 段目で行ごとに数え直すと、+1 は B-709 の門だった。下の「W17a の 7 段目の費用」）
- 溜める経路（`h1_buffered_*`）の +92〜138 は、この道具が測る行ではない（`h1_proxy_3b`・`h1tls_proxy_3b` だけ）。そこで
  別に確かめた（x1）: 6 段目の木の `receive_and_buffer_response`（`src/proxy/buffered.rs`）の見出しの蓄積を以前の
  `Vec::with_capacity(BUF_SIZE)` に戻し、最初のバイトが届いたかは別の `bool` で見る形を dist で作り、6 段目の木と比べた
  （io_uring、5 回の中央値）: `h1_buffered_3b` 28474 → 28386（−88）、`h1_buffered_54k` 29210 → 29114（−96）、対照の
  `h1_proxy_3b` 24338 → 24335（−3）。溜める経路の増えの大半（88〜96）は B-629 の `Vec::new()`（容量 0 で「まだ 1 バイトも
  読んでいない」を表すため、最初の読み取りで伸ばす確保になった）で、残り（+38〜42）は `h1_proxy_3b` と同じ中継の共通の分。
  6 段目の木には入れず、7 段目で直した（下の「W17a の 7 段目の費用」）。

#### W17a の 7 段目の費用（性能だけの段。振る舞いは変えない。2026-12-21）

6 段目の木の要求あたりの増え（上の表の A/B: `h1_proxy_3b` +52・+44、`h1_buffered_*` +92〜138）を、関数と行ごとに分けて
（1 命令ずつ数える道具。dist に行の表を付けて作り、関数に畳み込まれた関数と行で分ける）、受け付けた要求に要らない分を除いた。

6 段目の内訳（io_uring の `h1_proxy_3b`、土台 → 6 段目）:

- `proxy_http_pooled`（中継の関数を畳み込んだもの）+49:
  - `Relay::Answered` をスタックで組み立てて写す分 約 +37。`splice_transfer_response_ktls` の終わりで `Relay::Answered` を
    作る行 +9（値をスタックに置いて読み直す）、`proxy_http_request_splice` の `Some(result)` を返す行 +15（スタックの 4 か所を
    写す）、`proxy_http_pooled` の `if let Some(relayed)` +9 とその前の行 +4。まれな枝の 2 つの関数のせい: B-629 の
    `splice_head_read_ended`（`#[cold]`・`#[inline(never)]`）が `Relay` を返し、`answer_unrelayed` が `Relay` を値で受けた。
    関数の外から来る中身の分からない 16 バイトの `Relay` が中継の結果と合流するので、LLVM は受け付けた要求の `Relay` まで
    レジスタでなくメモリに置いた。
  - `Relay` の照合（`Dead`〈B-629〉・`Client`〈B-627〉）約 +6（forward.rs の 3 行に +1 ずつ、`Client` の枝 +3）。
  - 残りは行の付け替えと ±2 のレジスタの割り当て。要求の本文の期限（B-707）は本文の無い要求では計算も読み込みもしていなかった
    （本文の枝の中だけ。要求の本文を中継する行は土台と同じ命令数）。ブレーカーの `admit` はブレーカーの無いグループでは呼ばない。
- `select_with_key` +3: ブレーカーの無いグループでも、候補の絞り込みのループに展開された `would_allow`（錠を取る判定）のまわりで
  ループの変数がスタックへ退避された（B-651）。
- `handle_requests` +6（epoll +1）: +1 は B-709 の門（経路を見る前に断る比べで `Content-Length` を 2 回比べるので、土台がメモリと
  直接比べていた 1 命令が、読み込みと比較の 2 命令になった。両バックエンドで同じ）。残り（io_uring だけ）は 70 KB の `poll` の
  レジスタの割り当て（`timeout_idle` の準備の退避 +2、見出しの解析の行 +2 など。変更の無い行）。
- 54KB の応答（`h1_proxy_54k`）は加えて `splice_body_transfer` +7: 本文の期限の引数（B-707。応答の向きは `READ_TIMEOUT`）を
  フューチャへ写す +4（関数の頭）、`(u64, BodyEnd)` を返す +3（B-627）。
- 溜める経路（`h1_buffered_*`）: 上の x1 のとおり、見出しの蓄積の `Vec::new()`（B-629）が最初の読み取りで伸ばす確保になった
  （`finish_grow`・`do_reserve_and_handle`・`__rust_alloc`・`__rust_realloc` で約 +110）。

7 段目で直したもの:

- 溜める経路: 蓄積を以前の `Vec::with_capacity(BUF_SIZE)` に戻し、最初のバイトが届いたかは別の `bool`（`read_any`）で見る
  （B-629 の票）。`read_any` の費用は読み取りごとに 1 命令（立てる行）。
- `Relay` をレジスタへ戻した: まれな枝の関数は `Relay` でなく数を返す・受ける。`splice_head_read_ended`・
  `compress::head_read_ended` は「まだ 1 バイトも読んでいない」の `bool` を返し（`#[cold]`・`#[inline(never)]` はそのまま）、
  `Relay` は呼び出し側で `compress::head_relay` が定数で作る。`answer_unrelayed` は `Relay::unrelayed_code` の `u16` を受ける
  （`Client` は `CLIENT_ENDED` の印を足す）。
- `would_allow` は Closed なら状態のコードを 1 回読むだけで許す（`admit` と同じ。錠を取る判定は `#[cold]` の別の関数）。
- 試して戻したもの（どれも dist で作って 1 命令ずつ数えた）:
  - まれな枝の 2 つを `#[inline(always)]` にして `Relay` を返す形: `Relay` の写しは消えた（`proxy_http_pooled` −31）が、
    受け付けた要求の道の小さな関数 3 つ（`Vec::extend_from_slice` 26・スレッドごとのバッファの `LocalKey::with` 23・
    `ParsedResponse::body` 21）が畳み込まれなくなり、差し引き土台の約 +35。
  - 加えて、splice の本文の中継の待ちの上限を型で渡す形（応答の向きは大きさ 0 の型にして、54KB の +4 を消す狙い）: 型ごとの
    呼び出しが 1 か所になり、LLVM が `splice_body_transfer` を応答の中継の状態機械へ畳み込んで畳み込みの境目がずれた
    （`proxy_http_pooled` が `handle_proxy` へ入り、`proxy_http_request_splice` が別の関数になった。小さな関数 3 つは畳み込まれない
    まま）。土台の約 +100。`#[inline(never)]` は `async fn` の `poll` に届かない（[protocols-and-proxy.md](../../dev/protocols-and-proxy.md)）
    ので型で分けるのはやめ、54KB の +4 は残した。

7 段目の木の関数ごとの内訳（土台 → 7 段目。関わる関数だけ。ほかの差はタイマーの関数〈`Sleep::poll`・`BinaryHeap::pop`〉と
アロケータの揺れで、同じバイナリでも ±40 動く）:

| 場合 | io_uring | epoll |
|---|---|---|
| `h1_proxy_3b` | +1（`proxy_http_pooled` +2・`handle_requests` +6・`handle_proxy` −5・`select_with_key` −2） | −4（+2・+1・−5・−2） |
| `h1_proxy_54k` | +9（上に加えて `splice_body_transfer` +7。`proxy_http_pooled` は +3） | +4（同じく +7・+3） |
| `h1tls_proxy_3b` | −4（圧縮の関数 −7・`handle_requests` +8・`handle_proxy` −3・`select_with_key` −2） | −10（圧縮の関数 −4・+1・−5・−2） |
| `h1_buffered_3b` | +1（溜める経路の関数 +1・`proxy_http_pooled` +1・`handle_requests` +3・`handle_proxy` −2・`select_with_key` −2） | −1（+4・+1・+1・−5・−2） |

残した命令と、それが支える確かめ:

- `handle_requests` の +1（両バックエンド）: B-709 の門。10 MiB を超える `Content-Length` を経路を見る前に断る比べと、全ルートの
  上限の最大との比べで、同じ値を 2 回比べる。io_uring の残り +5 は変更の無い行のレジスタの割り当て（B-602・B-626 の見直しの
  とおり、70 KB の `poll` ではほかの箇所の変更でも動く。特定の確かめの命令ではない）。
- `splice_body_transfer` の +7（本文のある応答・要求だけ。本文の無い応答は呼ばない）: 本文の期限の引数 +4（B-707: 要求の本文の
  止まりをルートの `client_body_timeout_secs` で切る。応答の向きと分けると上のとおり畳み込みがずれる）、`BodyEnd` を返す +3
  （B-627: 要求の本文の中継の終わりを、クライアントの側の終わりと上流の失敗に見分ける）。
- `proxy_http_pooled` の +2〜3: `Dead`・`Client` の照合（B-627・B-629）はレジスタの上の比較に収まり、行ごとには ±2〜3 の散らばり
  （見出しの解析・`Relay::Answered` を返す行・パイプの準備）。
- 溜める経路の `read_any` の +1（B-629: 何も読まずに閉じた上流だけを F-177 の再送の候補にする）。
- 溜める経路の io_uring の約 +30（B-629 の見出しの 10 秒の期限。下の表の後の段落）。

要求あたりの命令数（7 段目の木。上の表と同じ計測の形で、同じ計測の中に A/A を並べた）:

| 場合 | io_uring A/A | io_uring A/B（7 段目） | epoll A/A | epoll A/B（7 段目） |
|---|---|---|---|---|
| `h1_proxy_3b` | 24278 → 24281（1.0001） | 24280 → 24282（1.0001） | 24097 → 24096（1.0000） | 24094 → 24090（0.9998） |
| `h1_proxy_54k` | 25390 → 25394（1.0002） | 25394 → 25404（1.0004） | 25201 → 25207（1.0002） | 25205 → 25207（1.0001） |
| `h1tls_proxy_3b` | 35423 → 35420（0.9999） | 35420 → 35437（1.0005） | 34304 → 34313（1.0003） | 34306 → 34298（0.9998） |
| `h1_file_3b` | 12817 → 12816（0.9999） | 12817 → 12818（1.0001） | 10836 → 10837（1.0001） | 10835 → 10837（1.0002） |
| `h2c_proxy_3b` | 32181 → 32089（0.9971） | 32147 → 32106（0.9987） | 30730 → 30716（0.9995） | 30709 → 30721（1.0004） |
| `h1_buffered_3b` | 28342 → 28345（1.0001） | 28346 → 28381（1.0012） | 25026 → 25025（1.0000） | 25026 → 25025（1.0000） |
| `h1_buffered_54k` | 29077 → 29078（1.0000） | 29078 → 29109（1.0010） | 25753 → 25751（0.9999） | 25752 → 25750（0.9999） |

（dist〈fat LTO・行の表を残す〉、7 つの場合 × 5 回の中央値。この計測では負荷の重なりで 1.5 倍より長く掛かった回が 4 つの組で
9〜13 回あり、中央値から外した〈B-677〉。6 段目の A/B は `h1_proxy_3b` +52・+44、`h1_proxy_54k` +57・+53、`h1_buffered_3b`
+126・+92、`h1_buffered_54k` +138・+98）

溜める経路の io_uring の +35・+31 は、B-629 の応答の見出しの期限（流す経路と同じ `BACKEND_HEADER_TIMEOUT` の 10 秒。以前は
`READ_TIMEOUT` の 30 秒）の分だった。7 段目の木の、溜める経路の見出しの期限だけを 30 秒に戻したバイナリ（切り分けのためだけ。
木には入れない）を同じ形で比べると（io_uring、5 回の中央値）、7 段目 → 戻したもの が `h1_buffered_3b` 28377 → 28346（−31）・
`h1_buffered_54k` 29108 → 29080（−28）・`h1_proxy_3b` 24284 → 24282（−2）、土台 → 戻したもの が 28346 → 28349（+3）・
29074 → 29078（+4）。epoll では差が出ない（上の表の −1・−2）。増えるのは中継のコードでなく io_uring の実行器（1 命令ずつ数える
道具で、完了の処理〈`process_cqe`・`poll_completions`〉・SQE の確保・タイマーの関数が増え、中継の関数は +1）で、10 秒の
タイマーがカーネルのタイムアウトを張り直させているとみられる（流す経路は以前から同じ 10 秒の期限を使う）。B-629 の確かめ（見出しを
返さない上流には 10 秒で 504 を返し、再送しない）のための期限なので残した。io_uring のタイマーの張り直しの費用は、実行器の側で
別に見る候補。

戻しと変異（試験が欠陥を捉えることを、落ちたときのログの中身で確かめた）:

- 土台 + 1〜3 段目の試験（`full`）: `b627_client_body_failures_are_not_upstream_failures` は壊れたチャンク・途中で閉じた本文に
  `HTTP/1.1 502 Bad Gateway`、止まった本文（splice の経路）は応答なし（固定の 30 秒を待つ）で落ちた。
  `b629_buffered_head_timeout_is_504_without_replay` は `[Ok(200), Ok(200)]`（期待は `[Ok(200), Ok(504)]`。見出しの期限切れを
  再送して 2 回目が 200 になった）、`b651_probe_of_a_cancelled_request_is_given_back` は戻ったサーバへ要求が届かず（`left: 0`）、
  `b686_refusal_close_is_not_reset_by_the_next_request` は 400・404・413・メトリクスの断りの後の接続がリセット（`Broken pipe`）で
  落ちた。`b629_dead_pooled_connection_is_still_replayed_once` は通る（土台も切れた接続を再送する。この試験は B-629 の修正が再送を
  消していないことを見る）。
- 1〜3 段目の木への変異: M1（`Dead` を返さない）→ `b629_dead_pooled_connection_is_still_replayed_once` が `[Ok(200), Ok(502)]` で
  落ちた。M2（プローブを返さない）→ `b651_probe_of_a_cancelled_request_is_given_back`（「no request reached the recovered
  upstream」）と単体 `halfopen_probe_given_back_is_allowed_again_and_can_close` が落ちた。M3（HalfOpen の時計なし）→ 単体
  `halfopen_without_conclusion_reopens_after_open_duration` が落ちた。M4（候補の絞り込みがプローブを使う）→ `b651` が落ちた。
- 土台 + 6 段目の試験（tests だけ、`full`）: W17a の 11 件のうち 9 件が落ちた。`b627`（壊れたチャンク・途中で閉じた本文に
  `502 Bad Gateway`、止まった本文〈splice〉は応答なし）、`b629_buffered_head_timeout_is_504_without_replay`（`[Ok(200), Ok(200)]`）、
  `b651`（戻ったサーバへ届かず `left: 0`）、`b686`（断りの後の接続が 8 通りとも `Broken pipe`）、`b697_b707`（止まった本文に応答なし、
  届き続ける・少しずつ届く本文に 408）、`b698`（`veil -t` が `success_threshold = 2`・`half_open_probes = 1` を通した）、`b699`
  （グループ `b699c` のブレーカーが Closed でない）、`b707_upstream`（4 つの経路とも 413）、`b709`（HTTP/1.1 の 20 MiB が 413）。
  通った 2 件は `b629_dead_pooled_connection_is_still_replayed_once`（土台も再送する。1〜3 段目と同じ）と `b632`（408 の後の読み捨ては
  土台にある。この試験が捉えるのは下の変異 m9）。
- 5 段目の木 + 6 段目の試験（`full`・`full,epoll` とも同じ）: `b709` が HTTP/1.1 の平文・TLS で落ちた（`/big/` の 20 MiB が
  `Ok((413, ""))`、リロードの後の `/later/` の 40 MiB も 413。HTTP/2・HTTP/3 は通った）。`b707_upstream` は 4 つの経路とも数 ms で
  `HTTP/1.1 413 Request Entity Too Large`（5 段目の見直しの s5-1 のとおり）。`b697_b707` は `/r/`（Respond）の止まった本文だけが
  応答なし（5 段目は固定の 30 秒を待つ）。`b632` は通った。ハンドラのビルド（`full,api`）でも `b709`（同じ 4 件の 413。経路を
  見た後の 413 の枝）と `b707_upstream`（413）が落ちた。
- 6 段目の木への変異（どれも落ちた）:
  - m8（新しいプローブを配るとき数えた成功を 0 に戻す）→ 単体 `halfopen_slow_probes_still_close_after_the_clock_runs_out` が
    3 つ目の成功の後も HalfOpen（`left: 2`・`right: 0`）で落ちた（5 段目の見直しの s5-4 の形でなければ捉えない）。
  - m5a（HalfOpen の時計が切れない）・m5b（時計が切れたら Open へ戻す。5 段目より前の形）→ 単体
    `halfopen_without_conclusion_hands_out_new_probes_after_open_duration` と `halfopen_slow_probes_still_close_after_the_clock_runs_out`
    が落ちた。
  - m9（`handle_requests` の閉じる枝で 408 なら `CloseDrain` を通らずに返す）→ `b632` が io_uring・epoll とも 3 つの経路で落ちた
    （408 を受けた後、接続の終わりまで読むところで `Broken pipe`）。同じ変異に 5 段目の `b632`（試験のファイルを 5 段目のものに
    差し替え、io_uring）を当てても同じ形で落ちた（B-632 の票に書いた。5 段目の見直しの s5-2 の「見つけられない」はこの機械では
    再現しなかった）。
  - m10（応える前の読み捨てを固定の `READ_TIMEOUT` にし、期限切れを `Failed`〈400〉に戻す）→ 単体
    `drain_request_body_returns_pipelined_bytes`（`Stalled` にならない）と `b697_b707`（`/r/` の止まった本文に応答なし）が落ちた。
  - m6（h2c の上流の経路の本文の読み取りを固定の `READ_TIMEOUT` に）→ 単体 `b707_body_readers_use_an_idle_timeout` と
    `b697_b707`（`/c/` の止まった本文に応答なし）が落ちた。m7（`body_idle_timeout(0)` を 0 秒に）→ 単体と `b697_b707`（`/z/` の
    止まる本文にすぐ 408）が落ちた。
  - m11（リロードで全ルートの上限の最大を決め直さない）→ `b709` がリロードの後の `/later/` の 40 MiB で HTTP/1.1 の平文・TLS とも
    413（HTTP/2・HTTP/3 の流す経路はこの値を使わないので通る）。
- 1〜3 段目の変異を 6 段目の木に当て直した（どれも落ちた）: M1 → `b629_dead_pooled_connection_is_still_replayed_once` が 3 つの
  経路・平文/TLS の 6 通りとも `[Ok(200), Ok(502)]`。M2 → `b651`（「no request reached the recovered upstream」）と単体
  `halfopen_probe_given_back_is_allowed_again_and_can_close`。M4 → `b651`（同じ）。
- 7 段目の木への変異（7 段目は振る舞いを変えないので、1〜6 段目の変異を全部当て直し、7 段目の分を足した。どれも落ちた）:
  - m12a（溜める経路で `read_any` を立てない）→ 単体 `head_read_ended_tells_no_byte_from_some_bytes` が、見出しの途中で閉じた
    上流に `Dead` を返して落ちた。m12b（溜める経路の見出しの前の EOF をいつも `Unanswered(502)`）→ 同じ単体が何も読まずに閉じた
    上流で `Unanswered(502)`、`b629_dead_pooled_connection_is_still_replayed_once` が溜めるルート（`/b`）の平文・TLS とも
    `[Ok(200), Ok(502)]` で落ちた。
  - m13（`would_allow` の速い道が Closed のほかに HalfOpen も錠を取らずに許す）→ 単体
    `halfopen_probe_given_back_is_allowed_again_and_can_close`・`halfopen_without_conclusion_hands_out_new_probes_after_open_duration`・
    `halfopen_slow_probes_still_close_after_the_clock_runs_out` が `!cb.would_allow()` で落ちた。
  - m14（`Relay::unrelayed_code` が `Client` の印〈`CLIENT_ENDED`〉を落とす）→ `b627_client_body_failures_are_not_upstream_failures`
    が壊れたチャンク・止まった本文に `HTTP/1.1 502 Bad Gateway` で落ちた。
  - M1（まれな枝が `bool` を返す形に合わせて作り直した: `compress::head_relay` が `Dead` を返さない）→
    `b629_dead_pooled_connection_is_still_replayed_once` が平文の上流（`/p`）・TLS の上流（`/t`）× 平文・TLS のクライアントで
    `[Ok(200), Ok(502)]`（溜めるルートは `read_any` の道で、m12b が捉える）。
  - M2・M4（`b651` が「no request reached the recovered upstream」、M2 は単体 `halfopen_probe_given_back_is_allowed_again_and_can_close`
    も）、m5a・m5b・m8（単体の HalfOpen の試験）、m6・m7・m10（単体と `b697_b707`）、m9（`b632` が io_uring・epoll とも）、m11
    （`b709` のリロードの後の `/later/` の 40 MiB が HTTP/1.1 の平文・TLS とも 413）は 6 段目と同じ形で落ちた。
- B-611 の確かめ（`Connection: close`。`examples/api/rust-showcase` の `/early-stream` へ 8 MiB を送り続ける）: 土台 +
  ルートと確かめ（修正なし）では 5 回のうち 3 回が落ちた（1 回は応答が 164 行で切れて RST、2 回は 1,000 行を受けた後の読み取りが
  `Connection reset by peer`）。6 段目の木では 10 回とも 1,000 行を受け取り、EOF で終わった。

## 関連

- B-555（上限超過だけ 413 にした）・B-602（`Relay`）・B-629（`Unanswered(502)` の意味が広い）・F-06（サーキットブレーカー・外れ値の排除）
- B-697・B-707（本文の期限は全部の経路で「届かなくなってから」）・F-378（本文の全体の期限・最低の速さ）

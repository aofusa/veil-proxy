# B-588: HTTP/3 の本文を待たずに中継する Proxy の要求が、アクセスログとメトリクスに一切載らない

**状態: 修正済み（2026-12-08、fix/v0120-b588-h3-logging）**

（2026-12-08。[B-586](B-586-h2-h3-midstream-413-not-in-access-log.md) の作業で見つけた。v0.5.0 から。修正の前の木で、自己完結型 E2E が
アクセスログに行を見つけられずに落ちることを確かめた）

## 事象

HTTP/3 の要求のうち、本文を待たずに上流へ中継する要求（`classify` が `Decision::Stream` を返すもの。Proxy-Wasm のモジュールの無い
Proxy のルートの既定の経路で、本文の無い GET を含む。gRPC を h2c・h2 の上流へ送る要求もここを通る）は、アクセスログにも
`veil_proxy_http_requests_total`・処理時間のヒストグラムにも載らなかった。上流の応答（200 等）も、上流のタスクが返す 502・504・
stale-if-error の保存した応答も、メインループが代わりに返す 413・502 も、どれも記録しなかった。HTTP/1.1・HTTP/2 と HTTP/3 の
溜める経路は記録するので、ダッシュボード・アラートからは HTTP/3 の Proxy の通常の要求がほぼ全部抜けていた。
`docs/guide/observability.md` は「HTTP/3 も中継した要求と同じく記録する」と書いていた（B-586 が書いた例外の 413 を除く）。

v0.5.0 から（F-32 の bf237b38、2026-06-30 が `Decision::Stream` と `src/http3_stream.rs` の `backend_task` を入れた。v0.4.0 は
`git show v0.4.0:src/http3_server.rs` の `handle_request` が Proxy の要求も `log_access` で記録していた。v0.5.0〜v0.11.0 の
`src/http3_stream.rs` に `log_access` は無い）。

## 原因

- 上流のタスク（`src/http3_stream.rs` の `backend_task`）はサーキットブレーカー・外れ値の排除への `record_request` だけを呼び、
  `log_access` を呼ばない。`BackendTaskParams` は上流へ送る HTTP/1.1 の要求の見出し（`request_head`。パスは上流のパスへ書き換え、
  Host は上流のもの）か上流 HTTP/2 の要求（`h2: Option<H2Upstream>`。`:authority` は上流のホスト）しか持たず、クライアントの
  method・`:authority`・`:path`・User-Agent を持たない。
- メインループのストリームの状態（`src/http3_server/mod.rs` の `ProxyStream`）も要求の情報を持たない。`classify` が読んだ要求の
  ヘッダの表は、`Decision::Stream` のストリームを作った後に捨てていた。
- メインループが代わりに返す応答（下の「ステータス」）は、どこにも記録の入口が無かった。

## 修正

### どこで記録するか: メインループがストリームを表から外すとき

上流のタスクの終わりではなく、メインループがストリームを `proxy_streams` から外すところで記録する。

- タスクは応答をチャネルへ渡し終えたら終わり、クライアントが見出しを受けたか（quiche が受け取ったか）を知らない。メインループは
  知っている（`send_h3_head` が `HeadSend::Sent` を返した）。
- メインループが代わりに返す 413・502 はメインループの中で決まり、`take_first_body` の 413 ではタスクを起動しない（記録する相手が
  いない）。
- クライアントのリセット・送れない状態の見張り（B-487）の打ち切り・接続の切断も、メインループがストリームを外すところで分かる。
- 応答の本文のバイト数は、メインループが quiche へ渡した量（`SendStallWatch::sent`。B-487）を既に数えている。タスクは送った量を
  数えていない。

このため B-586 の HTTP/2 の印（チャネルの共有の状態の `set_answered`・`answered`）は使わない（メインループが自分で記録する）。

### 材料: `classify` が読み終えた要求のヘッダの表をそのまま移して持つ（案 (a)）

- `src/http3_server/mod.rs:1900`（`Decision::Stream` の枝）: `crate::logging::access_outputs_active()` のときだけ、`classify` に渡した
  要求のヘッダの表（`Vec<quiche::h3::Header>`。以前はここで捨てていた）と開始の時刻（`Instant::now()`。`request_start_instant` と同じく
  出力先があるときだけ読む）を `ProxyStream::log: Option<StreamedLog>`（`:916`）へ移す。写さない・確保しない。どちらの出力も無効なら
  何も持たず、表は以前どおりここで捨てる。
- 記録（`src/http3_server/streaming.rs:188` の `log_streamed_request`）は表を 1 回なめて `:method`・`:path`・`:authority`・
  `user-agent`（`classify` と同じく疑似ヘッダが無ければ GET・`/`）を借り、溜める経路と同じ `log_access` を呼ぶ（行の形・メトリクスの
  ラベルは経路によらず同じ）。要求の本文の大きさはクライアントから受け取ったバイト数（`ProxyStream::req_bytes_total`）、クライアントの
  アドレスは接続の `client_ip`、上流の欄は溜める経路と同じく空。
- 退けた案: (b) 組み立て済みの `request_head` の中の位置を覚える — `request_head` のパスは上流のパス（ルートの接頭辞を落とし、上流の
  `path_prefix` を足したもの）、Host は上流のホストで、クライアントの値と違う。上流が HTTP/2 なら `request_head` は空で、`H2Upstream` の
  `:authority` も上流のホスト。(c) 要求のヘッダを `Bytes` の取っ手にする — `quiche::h3::Header` は `Vec<u8>` の組で、`Bytes` にするには
  写すか持ち替えるための確保が要る。(a) はメインループが既に持っている値なので、確保も写しも要らない。

### ステータス: クライアントが受けた見出しのもの

`ProxyStream::resp_status: u16`（`:881`。0 = まだ送っていない）に、quiche へ渡せた見出しのステータスを記す。

- タスクの応答の見出し（`streaming.rs:448` の保留した見出しの再送、`:541` の `RespMsg::Head`）。上流の応答・stale-if-error（B-492）の
  保存した応答・圧縮して返す応答も、タスクは見出しとして送るのでここに入る。
- メインループが代わりに返す応答（`send_simple_h3_error` が quiche へ渡せたときだけ。戻り値を `bool` にした。`:790`）:
  - `:427` 本文の上限（`req_too_large`）の 413。中継の途中で超えたものと、`take_first_body` が最初の束で超えたもの（タスクを起動しない）。
  - `:603` 見出しの前のタスクの `RespMsg::Error`（タスクが上流へつなげない・上流の見出しの前の切断の 502、上流の待ちの時間切れの 504）。
  - `:623` 見出しも `RespMsg::Error` も無いままタスクが終わった（チャネルが閉じた）ときの 502。
- 記さないもの（記録しない）: 見出しを送れなかった（`HeadSend::Error`・`send_simple_h3_error` の失敗）、`reject_body_length`
  （B-556 の `H3_MESSAGE_ERROR`。応答を返さずに断る）、見出しの前のクライアントのリセット・接続の切断、見出しの前の送れない状態の
  見張りの打ち切り。

応答の本文のバイト数は、タスクの応答なら quiche へ渡した本文の量（`send_watch.sent` から見出しの 1 を引いたもの。見出しの後で
リセットした要求はそこまで）、メインループが代わりに返した応答ならその本文の長さ（`simple_h3_error_body`。`:779`。413 は
`Payload Too Large` の 17 バイト、502 は 11、504 は 15）。

### 1 回だけ・見出しを受けた要求だけ

`log_streamed_request` は材料を `Option::take` で取り出し、`resp_status` が 0 なら何もしない。呼ぶのはストリームを表から外す 3 か所
（`mod.rs:2147` の応答を送り終えた・断った・送れなかったストリーム、`:2025` のクライアントのリセット、`:1478` の本文の受信と送信の
見張りの打ち切り）と、接続を捨てるとき（`Drop for Http3Handler`、`:1616`。相手の CONNECTION_CLOSE・アイドルタイムアウト・停止で
表に残っていたもの）。表から外したストリームは戻らず、`Drop` は残っているものだけを見るので、2 回は記録しない。

### ほかの経路

- 溜める経路（`H3BufferedTask`）・本文を流すハンドラ（`h3_api_stream_task`）・拡張 CONNECT（`h3_tunnel_task`）は自分のタスクが
  `log_access` を呼ぶ（読んで確かめた）。どれも `ProxyStream::log` は `None` のままなので、メインループは記録しない（2 回にならない）。
- gRPC: HTTP/3 の gRPC を h2c・h2 の上流へ送る要求は `Decision::Stream`（`h2: Some`）を通るので、この修正で記録する。HTTP/1.1 の
  上流へ送る gRPC は `classify` が溜める経路へ回す（`mod.rs:2487`）。
- Proxy-Wasm: `classify` はモジュールのあるルートを溜める経路へ回す（`mod.rs:2444`）ので、本文を待たずに中継する要求に `on_log` は
  無い（合わせる状態が無い）。

## 確認

自己完結型 E2E `route_preview_tests::b588_h3_streamed_requests_are_logged_once` を `tests/standalone/route_preview_tests.rs` に足した
（`http3` feature）。上限 1000 バイトの Proxy のルート（`/s/*`）と、誰も待ち受けていないポートへの Proxy のルート（`/down/*`）で、
HTTP/3 で GET（200 `ok`）・本文 7 バイトの POST（200）・上流へつなげない GET（502 `Bad Gateway`）・宣言の無い 600 バイトの本文を
2 回送る POST（メインループの 413 `Payload Too Large`）を送り、アクセスログ（JSON）にパスごとの行が 1 つだけあること（`status`・
`method`・`user_agent`・`resp_body_size` 2・2・11・17・`req_body_size` 0・7・0・1000 を超えて 1200 以下。300ms 待っても増えない）と、
`veil_proxy_http_requests_total` の 200 が 2・502 が 1・413 が 1 であることを確かめる。アクセスログを無効にした構成（Prometheus だけ）
でもメトリクスの数を確かめる。

| 木（`--features full`、aofish の WSL・io_uring、2026-12-08） | `b588_h3_streamed_requests_are_logged_once` |
|---|---|
| 修正の前（3dd04ff3 + 試験だけ） | **失敗**: 200 は返るが、アクセスログに `/s/get` の行が無い（`/s/get: []`） |
| 修正の後 | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b588 b586 b557 b554 b362 h3` は 8 passed（`b362` に当たる試験は
このターゲットに無い）。

## ホットパス

- 受け付ける要求の経路（`Decision::Stream`）: `access_outputs_active()`（`[access_log] enabled` の写しと Prometheus の有効の印の
  Relaxed の読み取り。`request_start_instant`・`log_access` が既に見ている印）を 1 回。どちらも無効（既定）なら何も持たない。
  有効なら、ヘッダの表を移して `Instant::now()` を 1 回（溜める経路・HTTP/2 と同じ）。
- ストリームを外すところ: `Option::take` を 1 回（無効なら `None` で終わる）。有効なら表を 1 回なめて `log_access`（ほかの経路と
  同じ記録の費用。以前はこの経路だけ払っていなかった）。
- 見出し・メインループの応答を送ったところ: `u16` の代入 1 つ。
- 確保・ロック・アトミックの書き込みは増えない。出力先が有効なときは、`classify` が作ったヘッダの表の確保が、捨てられずに要求の
  終わりまで残る（ストリームごとのメモリがヘッダの大きさだけ増える。新しい確保ではない）。
- 構造体の大きさ（aofish の WSL・x86_64、一時的な試験で `size_of` を出した。木には残していない）: `ProxyStream` 256 → 296 バイト
  （`Option<StreamedLog>` が 40 バイト〈`Vec` 24 + `Instant` 16。`Vec` のニッチで `Option` の印は要らない〉、`resp_status` の `u16` は
  既存の `bool` の後ろの詰め物に収まった）。`ProxyStream` は `proxy_streams`（`HashMap`）の値で、`Http3Handler` は 16,688 バイトのまま、
  `BackendTaskParams` は 528 バイトのまま。

### 計測

aofish の WSL（x86_64・io_uring。ほかの作業と共有のホストで、計測の間も load average 0.7〜4.4 のほかの作業があった）。
`tools/perf/proxy_ab.py` の構成（8 ワーカー〈CPU 0-7〉、上流の nginx〈CPU 12-15〉、負荷は CPU 8-11 の 4 スレッド・128 接続、
1 ケース 5 秒）。base は 3dd04ff3、new はこの修正（B-588 と B-589 を合わせた木）。どちらも release ビルド（`--features full`、
確保の数は `--features full,alloc-stats`）を作業用の clone に置いて使った。

**確保の数**（要求あたり。`veil_alloc_allocs_total` の差を成功した要求の数で割った。2 秒の慣らしの後の 5 秒、base と new を
ラウンドごとに順を入れ替えて 3 ラウンド、中央値〈範囲〉）。`alloc_measure.sh`・`alloc_ab.sh` は Docker を使うので、`proxy_ab.py` の
構成に `[prometheus]` を足して前後で採る一時的なスクリプトで測った。Prometheus を有効にしたので、new では B-588 の記録が
要求ごとに走る（base は記録しない）。

| ケース | アクセスログ無効: base | new | アクセスログ有効（JSON）: base | new |
|---|---|---|---|---|
| h3_proxy_3b | 60.086（60.031〜60.160） | 60.143（60.105〜60.149） | 60.054（60.021〜60.086） | 60.129（60.038〜60.267） |
| h3_proxy_54k | 142.323（141.665〜142.419） | 142.063（141.412〜142.326） | 142.311（142.098〜142.868） | 142.192（142.112〜142.294） |
| h2_proxy_3b | 27.992（27.987〜27.995） | 27.999（27.994〜28.000） | 27.978（27.978〜27.990） | 27.977（27.977〜27.982） |
| h1_proxy_3b | 6.008（6.006〜6.008） | 6.007（6.007〜6.007） | 6.007（6.006〜6.008） | 6.007（6.007〜6.009） |

差はラウンドの間のばらつきの中にあり、記録（メトリクスと JSON の行）は確保を増やさない。アクセスログもメトリクスも無効な構成は
数を Prometheus で読めないので採っていないが、new はその構成では `ps.log` を持たず `log_access` も呼ばない（上の「ホットパス」）。

**スループット**（`proxy_ab.py` の既定の構成。アクセスログ・Prometheus とも無効で、`access_outputs_active()` は偽）。各ラウンドの
new/base の比の中央値（範囲、new が上回ったラウンドの数）。A/A は base を両側に置いたもの。

| ケース | A/A（7 ラウンド） | A/B（7） | A/B アクセスログ有効（7） | A/A（交互、7） | A/B（交互、7） |
|---|---|---|---|---|---|
| h1_proxy_3b | 1.019（0.517〜1.046） | 0.960（0.843〜1.068、1/7） | 1.020（0.619〜1.130、4/7） | 1.092（0.820〜1.194） | 1.118（0.480〜1.262、4/7） |
| h2_proxy_3b | 1.010（0.796〜1.328） | 0.974（0.957〜1.137、2/7） | 0.969（0.907〜1.040、3/7） | 0.995（0.720〜1.740） | 0.974（0.611〜1.017、1/7） |
| h3_proxy_3b | 1.125（0.649〜1.234） | 0.971（0.261〜6.526、2/7） | 0.891（0.195〜2.501、3/7） | 0.431（0.185〜0.961） | 0.355（0.156〜1.402、2/7） |
| h3_proxy_54k | 1.009（0.828〜2.954） | 0.975（0.634〜1.388、3/7） | 0.982（0.759〜3.119、3/7） | 1.015（0.988〜1.533） | 0.915（0.636〜1.115、3/7） |

- 左の 3 列は続けて回した（A/A の後でホストが混み、A/B の rps は A/A の半分ほど）。右の 2 列は同じラウンドの中で A/A と A/B を
  続けて回し、ラウンドごとに base と new の側を入れ替えた（1 ラウンドずつ回したので、ケースの中の起動の順は固定。h3_proxy_3b は
  先に回す側が A/A でも半分ほどになる）。
- h3_proxy_3b の大きく外れた行は、1 接続が止まって errored が 10 の倍数で出て、計測が 30 秒（クライアントのアイドルタイムアウト）
  まで延びたもの（`tools/perf/README.md` が書いている止まり方）。静かな時間帯の A/A では 0/14、混んだ時間帯では両方に出た。
  表の計測を合わせると new に多く出た（new 9/21、base 5/49。A/A の両側を含む）ので、h3_proxy_3b だけを 20 ラウンド、順を
  ラウンドごとに入れ替えて回した: 止まったのは base 6/20・new 6/20 で同じ。rps の中央値は base 11,464・new 13,176（new が
  上回ったのは 10/20）。
- アクセスログを有効にした A/B では、new は base が書かなかった HTTP/3 の本文を待たずに中継する要求の行を書く（直したことの費用）。
- h2_proxy_3b の A/B は表の 3 回とも 0.97 前後（new が上回ったのは合わせて 6/21）、h3_proxy_54k の交互の A/B は 0.915 だった。
  交互の計測はケースの中の起動の順が固定で、h3_proxy_54k の 0.915 は new を先に回したラウンド（3 回、0.636〜0.862）が下げたもの
  （後に回したラウンドは 4 回で 0.915〜1.115）。この 2 つを 20 ラウンド、順をラウンドごとに入れ替えて回した（同じ時間帯、
  load average 2〜4.7）:

  | ケース | new/base の中央値（範囲） | new が上回った | rps の中央値 base / new | CPU µs/要求 base / new | errors |
  |---|---|---|---|---|---|
  | h2_proxy_3b | 1.007（0.716〜1.256） | 11/20 | 156,087 / 159,647 | 46.1 / 45.6 | 0 / 0 |
  | h3_proxy_54k | 1.000（0.738〜1.372） | 10/20 | 8,224 / 8,220 | 119.5 / 119.4 | 0 / 0 |

  h2_proxy_3b（HTTP/2 の GET を HTTP/1.1 の上流へ）が通るコードはこの修正で変わっていない（B-589 の HTTP/2 の変更は HTTP/2 の
  上流への全二重の中継だけで、フューチャの大きさも同じ）。
- 結論: 確保の数は変わらない。スループットと要求あたりの CPU は、順を入れ替えて十分なラウンドを回した比較ではどのケースも差が
  無い（このホストでは数 % の差は分けられない。A/A の範囲は上の表）。

## 残り

- （訂正 2026-12-09）本文を流すハンドラ（`Decision::StreamHandler`）の 413 が記録されない、と書いていたのは誤り。
  この経路は本文の累計の上限を掛けない（`max_request_body: 0`。F-266）ので、メインループが 413 を返すことは無い
  （[B-605](B-605-h3-stream-handler-413-not-recorded.md) は取り下げた）。
- 溜める経路は、見出しをチャネルへ渡せたら（メインループが quiche へ渡す前でも）記録する。クライアントがその間にリセットすると、
  受けていない見出しのステータスで記録する（以前から。HTTP/2 のタスクも同じ）。
- 応答の本文の大きさは quiche へ渡した量で、クライアントが受け取った量（ACK された量）ではない。
- 開始の時刻はメインループがストリームを作った時刻（溜める経路はタスクが走り始めた時刻）。
- 上の 3 つ（見出しの前後のリセットの扱い・大きさ・時刻の意味の違い）は
  [B-606](B-606-requests-ending-before-response-head-recorded-inconsistently.md) で方針を決める。
- 記録するかどうかは `classify` の時点で決める（アクセスログもメトリクスも無効なら材料を持たない）。無効のまま
  始まったストリームは、流れている間にリロードでどちらかが有効になっても記録されない（HTTP/1.1・HTTP/2・HTTP/3 の
  溜める経路は終わりの時点で見るので記録される）。材料を常に持つと、無効のときも全ストリームがヘッダの表を持ち続ける
  ので、受け入れている。
- 見直し（2026-12-09）で見つけた既存の不具合: 最初の断片の前で切れた要求を本文の無い要求として上流へ送る
  （[B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)）、メインループの 413・502・504 が送れない
  ときに捨てられる（[B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md)）、見出しの送り直しが `server` と FIN を
  落とす（[B-618](B-618-h3-blocked-head-retry-drops-own-server-and-fin.md)）。追いの作業は
  [B-619](B-619-b588-b589-followups-header-table-and-untested-exits.md)。

## 関連

- F-32（ストリーミングの経路）・B-487（送れない状態の見張りの送った量）・B-492（stale-if-error）・B-556（`content-length` の検査）
- [B-586](B-586-h2-h3-midstream-413-not-in-access-log.md)（HTTP/2 の中継の途中の 413。HTTP/3 は前提が違ってここへ回した）・
  [B-557](B-557-h1-security-rejections-not-logged.md)・[B-579](B-579-h1-400-404-ws502-not-in-access-log.md)
- [B-589](B-589-requests-reset-after-response-head-not-logged.md)（見出しの後でリセットされた要求の記録）

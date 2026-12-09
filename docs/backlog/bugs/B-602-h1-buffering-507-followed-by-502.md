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

aofish の WSL、debug ビルド、2026-12-09。「修正の前」は B-600・B-601・B-599 の修正と B-602 の試験を入れ、B-602 の修正だけを戻した木。

| 木 | io_uring（`--features full`） | epoll（`--features full,epoll`） |
|---|---|---|
| 修正の前 | **失敗**: 平文の上流・TLS の上流のどちらも `HTTP/1.1 507 Insufficient Storage …` の直後に `HTTP/1.1 502 Bad Gateway …`（ステータスの並び `[507, 502]`）。503 の場合は通る | （測っていない） |
| 修正の後 | ok | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b555 b557 b579 b580 b590 b591 b592 b593 b599 b600 b601 b602`
（16 passed）。`cargo check --no-default-features`・`cargo check --no-default-features --features http2`・
`cargo clippy --all-targets --features full -- -D warnings` も通った（splice の経路は `veil_ktls`、`transfer_compressed_response` の
空の版は `compression` の無いビルドだけにある）。

## ホットパス

- 戻り値の型が変わっただけ（タプルから同じ大きさの列挙。確保は無い）。受け付けた要求の経路で足した処理は無い（`Answered` を
  作る箇所は、以前タプルを作っていた箇所）。
- 呼び出し側の「大きさ 0・500 以上」の比較は無くなり、列挙の判別になった。

## 関連

- B-17（何も書いていない上流の失敗に 502・504 を即時に返す）・B-293（splice の経路の ABORT）・B-593（記録した応答と書いた応答を
  合わせる）・F-177（プールの接続の再送）・F-257

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。

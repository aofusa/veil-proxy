# B-950: Proxy-Wasm の `http_call` と名前解決が、同じブロッキングのスレッド群を使う

**状態: 実装（2026-12-24）。統合の後の確かめ（BSD・aofish）待ち**。優先度 P2。

## 事実

Proxy-Wasm の `http_call` と名前解決が、同じブロッキングのスレッド群（B-949 で分けた `offload_network`。8 本・全ワーカーで共有）を使う: (1) `http_call` の期限は読み 1 回ごと（`src/wasm/http_executor.rs`）で、少しずつ送る相手は既定の 60 秒を超えてスレッドを握れる。溜める応答の量にも上限が無い (2) 8 本が埋まると、30 秒のキャッシュが切れたホスト名の上流への新しい接続が、全ワーカーで待つ。

直す時にコードを読んで分かった、今までの読み方の誤り:

- 応答の枠を見ていなかった: chunked の本文は枠（大きさの行）のままフィルタへ渡していた。平文は `Content-Length` の後も EOF か期限まで
  待っていた（`Connection: close` を守らない相手では、毎回 `timeout_ms` だけ待つ）。途中で切れた応答・期限までに届いた分だけの応答を、
  完結した応答として渡していた。1xx を最終の応答にしていた。
- TLS は、長さの無い応答を、見出しが届いた所で終わりにしていた（本文が欠け得る）。
- 接続先は `"host:port"` を IP として読むだけなので、ホスト名と Unix ドメインソケットの上流へは、いつも 504 だった。
- TLS の検証は `[tls_client] ca` とホスト（IP）だけで、上流の `tls_ca`・`sni_name`・クライアント証明書・`tls_insecure` を見ていなかった。

## 直し

- 要求の経路の呼び出しは、ワーカーのランタイムの上の非同期の HTTP/1.1 クライアント（`execute_http_call_on_worker`）で行う。接続は
  `proxy::connect_target`（名前解決のキャッシュ・Unix ドメインソケット・FreeBSD の接続ブローカー）、TLS は `config::tls_connector`
  （上流のグループの `tls_profile` と `ProxyTarget::sni`）で、プロキシが同じ上流へつなぐ時と同じ部品。新しい io_uring のオペコード・
  `unsafe`・システムコールは無い。`offload_network` に残るのは名前解決だけ。
- 期限は呼び出しの全体（名前解決 + 接続 + TLS + 送り + 受け）に 1 つ（`runtime::timeout` を外側に 1 回。Envoy の `timeout_milliseconds` と
  同じ意味）。
- 応答の本文の上限 `[wasm] http_call_max_response_bytes`（既定 16 MiB。`0` は上限なし〈ほかの上限のキーの流儀。勧めない〉。どの値でも、大きさを
  `i32` で渡す ABI の限りで止める）。見出しは、プロキシの上流の応答と同じ 64 KiB。超えたら 504 `http_call_failed` で接続を閉じる。
- 応答は枠どおりに読む（`ResponseReader`。I/O をしないので、tick のスレッドの経路と共有）: `Content-Length`・chunked（復号し、トレーラは
  `HttpCallResponse.trailers` へ）・閉じるまで。1xx は読み飛ばし、HEAD・204・304 は本文なし。
- フューチャが落ちたら（クライアントが去った・要求の期限）、ソケットが閉じて終わる。
- tick のスレッドの経路はブロッキングのまま、同じ全体の期限（読み書きの前に、残りをソケットの期限にする）・同じ上限・同じ TLS の設定にした。

## 決め

- 要求の経路に足した費用: `http_call` を呼ばない要求には無い（呼び出しのフューチャは `Box::pin` し、作るのは呼ぶ時だけ）。
- 見出しの細かい誤り（名前の後ろの空白・読めない行・64 個を超える見出し）は断らない（今まで受けていた。拡張性が先）。本文の枠の誤り
  （食い違う `Content-Length`・`Transfer-Encoding` との併記・壊れた chunked）は、プロキシの上流の応答と同じく失敗にする。
- 長さの無い応答が TLS の close_notify 無しに切れたら失敗にする（F-282 の規則）。Envoy は終わりとして受けるので、ここだけ厳しい。
- 送りの失敗だけでは決めず、届いている応答を先に見る（B-851 の規則）。
- tick のスレッドはホスト名・Unix ドメインソケットの上流へつながらないまま（名前解決は期限で止められない）。別の票にする。

## フィルタから見える差

- `timeout_ms` は全体の期限になった。期限までに終わらない応答は、届いた分を渡さずに 504 になる。
- chunked の本文は復号して渡し、トレーラが見える。`Content-Length` の後ろのバイト・1xx は渡さない。途中で切れた応答・枠の誤りは 504。
- 16 MiB を超える本文は 504（`http_call_max_response_bytes` で変えられる）。
- TLS の上流は、その上流の設定（`tls_ca`・`sni_name`・`expected_san`・クライアント証明書・`tls_insecure`）で検証する。どれも書いていない上流は
  今までと同じ（`[tls_client] ca`・ホストが SNI）。ホスト名・Unix ドメインソケットの上流へつながる。
- 失敗の形（502 `upstream_not_found`・503 `no_healthy_servers`・504 `http_call_failed`）・コールバックの順と引数は変えていない。
  なお、要求の経路は、健全なサーバが無い時も 502 `upstream_not_found` を返す（503 は tick のスレッドの経路だけ。前からの形）。

## 確かめ

単体は `src/wasm/http_executor.rs` の `b950_*`、E2E は `tests/standalone/b950_http_call_tests.rs`。

| 内容 | 実行 | 結果 |
|---|---|---|
| lib の全部（`full`） | dev-check 51474438926 | 緑（2169 本） |
| lib の全部（`full,epoll`） | dev-check 51473901640 | 緑（2094 本） |
| 単体 `b950_` 14 本 ×20（`full`・`full,epoll`） | dev-check 51473039857・51478037279 | 20/20・20/20 |
| lib の全部（`wasm` だけ・Windows の `full-windows`） | dev-check 51480180140・51479120708 | 緑（1191 本・1684 本） |
| `standalone_e2e` の全部（`full`・`full,epoll`） | dev-check 51475300847・51473906305 | 緑（381 本ずつ） |
| E2E `b950_` 3 本 ×20（`full,epoll`） | dev-check 51477328866 | 20/20（`full` は 1 回ずつ 2 回だけ） |
| clippy（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・`wasm` だけ・`http2,http3` だけ・`full` を Rust 1.96.0 で） | dev-check 51471799484・51474859150・51476769778・51476167479・51476428659・51478389643 | 緑（1 つ目だけは、試験とコメントの手直しの前の木） |
| `doc`（`full,api`）・clippy（`http2,wasm` だけ・`handler,http3` だけ） | dev-check 51480944014・51481127298・51481306976 | 緑（`doc` の 1 回目 51480561432 は、非公開の関数へのリンクで赤 → 直した） |
| 変異: 期限を読み 1 回ごとに・本文の上限を外す（枝 `probe/b950-mut`） | dev-check 51473102727 | 赤 3/3。期限の単体 2 本（ワーカー・ブロッキング）は `Ok(200)` ≠ `Err("timed out after 300 ms")`、上限の単体は `unwrap_err()` が 200 の応答で落ちる |

確かめていないこと: macOS の lib（dev-check 51480816454 は順番待ちのまま）・BSD・aofish・kTLS の上流・性能（どれも測っていない・回していない）。

## 併せて

拡張性の制約（Envoy・Rust SDK のフィルタがそのまま動く・今できることを減らさない）を守る。B-949 の独立の見直しの 6

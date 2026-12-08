# B-577: container_security の HTTP/3 のフラッドの試験（`h3_get_after_flood`）が、まれに "QUIC handshake timeout" で落ちる

**状態: 未着手（2026-12-08。nightly の container_security（musl）で 1 回落ちた）**

## 事象

- 2026-12-07 の nightly（run 47762779798）の `run.sh (musl)` で、`h3_flood` の段の `h3_get_after_flood`（`initial_flood` が
  5000 個の Initial を送った直後の HTTP/3 の GET）が "QUIC handshake timeout" で落ちた。同じコミットの再実行と、同じ日の
  ほかの run は通った。試験の対象の変更は HTTP/3 のハンドシェイクに触れていない。
- 洪水のクライアントは `retry_responses_seen=0` を報告している（Retry を見ていない。下の「調べたこと」）。

## 調べたこと（コードで確かめた分）

- 落ちる GET は `tools/container_security/harness/scripts/h3_flood_probe.sh` の `HTTP3_MODE=get http3-client`。クライアントは
  `send_http3_get`（`harness/tools/src/bin/http3-client.rs:2147`）→ `establish_h3`（同 `:730`）で、確立まで **15 秒**
  （同 `:748`）待ち、超えると "QUIC handshake timeout"（同 `:753`）を返す。
- `http3-client.rs` に `on_timeout` の呼び出しが無い（`grep on_timeout` が 0 件）。quiche のクライアントは `on_timeout()` を
  呼ばないと Initial を再送しないので、最初の Initial が 1 つ捨てられると（洪水の直後はサーバの UDP の受信バッファが
  満ちていることがある）、残りの 15 秒は何も送らずに待つだけになる。**この読みは未確認**（再現していない）。
- Retry は有効になっている。`[http3] retry_threshold` の既定は 1000（`src/config/mod.rs:1345`）で、ハンドシェイク中の接続が
  ワーカーごとに 1000 に達したらトークンの無い Initial に Retry を返す（`src/http3_server/admission.rs`）。洪水の 5000 個が
  ワーカーに分かれると各ワーカーは 1000 に届かず、Retry は返らない（`retry_responses_seen=0` はこれと合う。洪水のクライアントは
  送った直後に非ブロッキングで読むだけなので、返っていても数えない可能性もある）。半開きの接続は `handshake_timeout`
  （既定 10 秒。`src/config/mod.rs:1348`）まで残る。
- `max_connections`（既定 10000、ワーカーごと）にも届かない。

## 案

1. まず再現の繰り返しを作る（洪水 → GET を数百回。musl と glibc、CPU を絞ったコンテナ）。落ちたときのサーバのログと、
   プローブの GET の最初の Initial が届いたかを `ss -u -a`・`nstat` の UDP の `RcvbufErrors` で見る。
2. 原因が最初の Initial の取りこぼしなら、プローブのクライアントに `on_timeout` で Initial を再送させる（現実のクライアントは
   再送する。サーバが洪水の後に応えられるかという問いは変わらない）。
3. 取りこぼしでなく、サーバが洪水の後に Initial に応えない時間があるなら、製品の問題として扱う（半開きの接続が受け付けを
   ふさぐ・Retry の閾値が洪水に対して高い、等）。

## 関連

- B-222・F-279（偽装 Initial の洪水への備え）・B-94（Initial の再送で別の接続を作らない）

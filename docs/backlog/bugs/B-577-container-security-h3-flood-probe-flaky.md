# B-577: container_security の HTTP/3 のフラッドの試験（`h3_get_after_flood`）が、まれに "QUIC handshake timeout" で落ちる

**状態: 対応済み（2026-12-08、fix/v0120-b587-small。プローブが再送するようにした。落ちた事象は再現していない — 再発したら製品の側を調べる）**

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

## 案（作業の前）

1. まず再現の繰り返しを作る（洪水 → GET を数百回。musl と glibc、CPU を絞ったコンテナ）。落ちたときのサーバのログと、
   プローブの GET の最初の Initial が届いたかを `ss -u -a`・`nstat` の UDP の `RcvbufErrors` で見る。
2. 原因が最初の Initial の取りこぼしなら、プローブのクライアントに `on_timeout` で Initial を再送させる（現実のクライアントは
   再送する。サーバが洪水の後に応えられるかという問いは変わらない）。
3. 取りこぼしでなく、サーバが洪水の後に Initial に応えない時間があるなら、製品の問題として扱う（半開きの接続が受け付けを
   ふさぐ・Retry の閾値が洪水に対して高い、等）。

## 対応

案の 2 を、ハンドシェイクに限って入れた（`tools/container_security/harness/tools/src/bin/http3-client.rs`）。落ちた事象そのものは
再現していない。

- ハンドシェイクの待ち（`establish_h3` と `qpack_bomb` の 2 箇所）で、受信の後に `conn.on_timeout()` を呼ぶ。期限の来た再送（PTO）が進み、
  すぐ後ろの `conn.send` の繰り返しが、送り直す Initial を出す。期限が来ていなければ `on_timeout` は何もしない。
- 受信の待ち（ソケットの 500ms）と 15 秒のハンドシェイクの期限は変えていない。quiche の最初の再送の期限は約 1 秒なので、捨てられた
  Initial は 1〜1.5 秒後に送り直される。
- 確立した後の待ち（`pump_io`・各検査の繰り返し）は変えていない。そこでタイマーを進めると、クライアントの側のアイドルの期限（10〜30 秒）や
  再送が検査の見るもの（サーバが閉じるのを待つ検査・送ったパケットの数を見る検査）を変え得る。確立した後の要求のパケットが捨てられた
  ときに再送しないのは今までどおり。
- 変えなかったもの: `malformed_frames`（部分的なハンドシェイクの後に不正なバイト列を送ることが目的）、洪水・Slowloris・増幅の確認
  （接続を作らない・送りっぱなし）。

## 確認

- コンパイルと実行時の確認（捨てられた Initial の再送・ほかの HTTP/3 の検査が変わらないこと）は、この修正を含むブランチの nightly の
  `run.sh`（ハーネスのイメージをビルドして `h3_flood`・h3spec などの段を回す）で見る。手元では回していない。
- 再発したら、案の 1（洪水 → GET を数百回の繰り返しと、落ちたときのサーバのログ・UDP の `RcvbufErrors`）を次の手にする。再送があっても
  落ちるなら、サーバが洪水の後に Initial に応えない時間がある（案の 3、製品の問題）。

## 関連

- B-222・F-279（偽装 Initial の洪水への備え）・B-94（Initial の再送で別の接続を作らない）

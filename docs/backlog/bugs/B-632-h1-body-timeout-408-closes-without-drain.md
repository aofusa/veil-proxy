# B-632: HTTP/1.1 の本文の受信の期限切れの 408 が、送られてくる本文を読み捨てずに閉じる（RST で 408 が届かない）

**状態: 修正済み（2026-12-09、fix/v0120-wave10-review-fixes）**

（2026-12-09 に B-600〜B-602 の見直しで報告された。修正の前の木で、自己完結型 E2E で確かめた。以前から）

## 事象

- HTTP/1.1 の上流へ本文を中継する経路（`proxy_http_request_with_compression`〈`src/proxy/compress.rs`〉・
  `proxy_https_request_with_compression`〈`src/proxy/https.rs`〉・`proxy_request_buffered`〈`src/proxy/buffered.rs`〉）は、
  `Content-Length` の本文の中継がルートの `client_body_timeout_secs` までに終わらないと、本文の途中で 408 を書いて
  `Answered(408, 0, false, true)` を返す（閉じる）。
- 3 か所とも、送られてくる本文を読み捨てる印（`defer_body_drain`）を付けていなかった。クライアントがまだ送っている（遅いだけの
  アップロード）と、veil は未読の本文を残して閉じ、カーネルは RST を送る。クライアントは 408 を読めないか、読んだ後に接続の
  リセットを受ける（B-102 と同じ形。B-599 が残した、答えて閉じる経路）。

## 修正

- 3 か所の 408 の枝で、408 を書いた後に `defer_body_drain()` を呼ぶ。読み捨ては `handle_requests` の閉じる 1 か所が、記録の後に行う
  （最大 2 秒・無通信 200ms。B-599・B-613 と同じ）。

## ホットパス

変わらない（期限切れの枝の中だけ）。

## 確認

自己完結型 E2E `b632_h1_body_timeout_408_is_delivered_while_the_body_is_sent`（`tests/standalone/route_preview_tests.rs`）。
`client_body_timeout_secs = 1` の 3 つのルート（平文の上流〈圧縮の経路〉・TLS の上流・`buffering = "full"`）へ、HTTPS のクライアントが
`Content-Length: 1048576` の見出しを送り、512 バイトずつ 50ms ごとに 1.6 秒まで送り続けて（408 は 1 秒で返る）、送り終えてから接続の
終わりまで読む。408 が 1 つだけで、接続が終わり（EOF）で閉じ、メトリクスの 408 が 3、上流は本文の終わりまで受けていないこと。
HTTPS のクライアントで見るのは、3 つのルートのどれでもこの 3 か所を通るため（平文のクライアントも、TLS の上流〈`/t`〉と
`buffering`〈`/f`〉のルート、Linux 以外のビルドのすべてのルートでは同じ 3 か所を通る。Linux で splice の経路を通るのは、平文の上流
〈`/s`〉で圧縮・`buffering` などの無いルートへの、平文・kTLS のクライアントの `Content-Length` の本文だけ。B-626 の見直しで訂正。
以前は「平文のクライアントの `Content-Length` の本文は splice の経路で、この 3 か所を通らない」と書いていた）。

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
| `proxy_request_buffered`・`proxy_http_request_with_compression`・`proxy_https_request_with_compression` の 408 の `defer_body_drain()` | `b632_…`: 3 つのルートとも、クライアントは 408 を受け取れず（何も読めない）、書き込みが `EPIPE` |

## 見直し（2026-12-13、fix/v0120-wave10-review-fixes）

- 3 か所の 408 の書き込みに期限が無かった（以前から）。受信の窓を閉じたまま読まないクライアントには書き込みが終わらず、接続の
  タスクが要求の処理のループへ戻らない（記録・メトリクス・読み捨てが走らず、接続と fd を持ち続ける）。3 か所を 1 つの関数
  （`answer_body_timeout`〈`src/proxy/transfer.rs`〉。`#[cold]`・`#[inline(never)]`）にまとめ、`timeout(WRITE_TIMEOUT, ..)` で書いてから
  読み捨ての印を付ける（ほかの断りの書き込みと同じ）。
- この変更の試験は置いていない: 書き込みを止めるには veil の送信の buffer とクライアントの受信の buffer を埋めたうえで 408 を
  起こす必要があり、その手前の応答の書き込みも同じ期限で止まる。さらに期限（30 秒）を待つので、遅く不安定な試験になる。
- 試験の時間への依存: 408 の後の読み捨ては、無通信が 200ms 続くと終わる。`b632_…` のクライアントは 50ms ごとに書くが、詰まった機械で
  書き込みの間が 200ms 近く空くと、veil は読み捨てを終えて閉じた後に次を受けたかもしれず、読み捨てを試していない（TLS のクライアントは
  veil の close_notify を読むので、落ちずに通る）。書き込みの間の最大を測り、150ms 以上なら印字する（試験のコメントにも書いた）。
- 確認の結果は B-626 の票の「確認の結果（2 回目）」。

## 見つけたこと（直していない）

- HTTP/1.1 の `client_body_timeout_secs` は、本文の中継の全体に掛かる期限（`timeout(期限, transfer_exact_bytes(..))`）で、止まった
  時間ではない（送り続けていても、全体が期限を超えると 408）。HTTP/2・HTTP/3（B-274）は最後に本文を受け取ってからの時間で、ガイド
  （`routing.md` の `client_body_timeout_secs`）も「本文が届かなくなってから」と書いている。大きなアップロードを遅い回線で送ると、
  HTTP/1.1 だけ 408 になり得る。上の試験はこの動き（送り続けても 1 秒で 408）に頼っている。起票はしていない（報告する）。

## 関連

- B-102（閉じる前の読み捨て）・B-599・B-613（記録の後に読み捨てる）・B-274（HTTP/2・HTTP/3 の `client_body_timeout_secs`）

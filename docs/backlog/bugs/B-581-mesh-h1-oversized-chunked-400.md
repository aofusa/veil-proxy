# B-581: メッシュの HTTP/1.1 は、上限を超える chunked の本文に 413 でなく 400 を返す（と報告された）

**状態: 未着手（2026-12-08。メッシュの HTTP/1.1 を B-555 の比較で読んで見つけた。報告のまま、未確認の部分あり）**

## 事象

- 報告: メッシュの HTTP/1.1 は、上限を超える chunked の要求の本文に 413 でなく 400 を返す（B-369 の設計）。**報告のまま（未確認）**。
- コードで確かめたこと（`src/mesh/http1.rs`）:
  - `chunked_end`（`:565`）は `ChunkedFeedResult::Invalid` と `SizeLimitExceeded` を同じ `BadChunked`（`:543`）にし、
    呼び出し側は `is_bad_chunked` で 400・`DownstreamProtocolError` にして閉じる（`:1037`〜）。
  - ただし上限を付けたデコーダは `discard_body` の `ChunkedDecoder::new_request(1024 * 1024)`（`:619`）だけで、これはローカルの
    応答（RBAC の拒否等）を返す前に本文を読み捨てる用。超えると `reply_before_body` が接続を閉じる（応答の状態コードは
    ローカルの応答のもので、400 にならない）。
  - 中継（`:665`・`:692`・`:1604`）は `new_request(0)`＝上限なし（`src/http_utils.rs:1715`）なので、中継で `SizeLimitExceeded` は
    出ず、メッシュには要求の本文の上限そのものが無い。
  - B-369（`docs/backlog/bugs/B-369-mesh-h1-chunk-scanner-smuggling.md`）は本文の終端の厳格な走査と不正なフレーミングの 400 を決めた
    だけで、本文の上限と 413 には触れていない。

## 案

- メッシュに要求の本文の上限があるべきか（Envoy は既定で無制限〈buffer するフィルタ以外〉）を決める。
- 上限を設けるなら、`SizeLimitExceeded` を `BadChunked` と分けて 413（`DPE` のフラグ）にする。設けないなら、1 MiB の読み捨ての
  失敗が 400 でなく接続を閉じるだけであることを `docs/guide/` のメッシュの節に書く。

## 関連

- B-369・B-444（読み捨ての失敗でキープアライブを続けない）・B-555

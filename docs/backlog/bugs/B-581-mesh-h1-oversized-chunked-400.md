# B-581: メッシュの HTTP/1.1 は、上限を超える chunked の本文に 413 でなく 400 を返す（と報告された）。メッシュには要求の本文の上限が無い

**状態: 対応済み（2026-12-08、fix/v0120-b587-small。上限は設けず、文書に書いた）**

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

## 対応

決定: コードは変えない。メッシュのデータプレーンは Envoy に合わせる（Envoy も、本文を貯めるフィルタが無ければ要求の本文に上限を設けない）。

- 2026-12-08 にコードで確かめ直した（上の記述のとおり）。HTTP/1.1: 上限付きのデコーダは `discard_body` の 1 MiB だけで、中継は
  `new_request(0)`（上限なし）。`Content-Length` の読み捨ても、読み残しが 1 MiB を超えると失敗する。失敗は
  `reply_before_body` で応答を返した後に接続を閉じる（`Connection: close`。400 にならない）。
- HTTP/2 側も同じ: `MeshH2Service::streaming_plan`（`src/mesh/h2.rs`）は `streaming: Some(0)`（0 = 無制限）を返し、
  `max_request_body_size` の検査（`src/proxy/h2.rs` のメインループ）は効かない。要求のタスクは `content-length` を超える本文だけを
  拒否する。
- `docs/guide/mesh.md`・`docs/guide/ja/mesh.md` の「違い・制限」に、メッシュのリスナーは要求の本文の大きさを制限しないこと
  （`[route.security] max_request_body_size` は veil 自身のルートのもの）と、本文を読む前にローカルの応答（RBAC の拒否等）を返すときの
  扱い（1 MiB までは読み捨てて接続を保ち、それを超えると応答の後に接続を閉じる）を書いた。

## 関連

- B-369・B-444（読み捨ての失敗でキープアライブを続けない）・B-555

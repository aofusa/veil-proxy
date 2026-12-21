# B-727: メッシュが HTTP/1.0 のクライアントへ chunked の応答を返す

**状態: 未着手（2026-12-21 起票。B-723 の作業で見つけた〈コードの読み〉。コードは変えていない）**

## 事象

`src/mesh/http1.rs` の `serve` は要求の版（`http10`）をキープアライブの判定とアクセスログにだけ使い、転送の経路へ渡さない。

- `forward_to_h2`（HTTP/2 の上流）: 本文のある応答をいつも `transfer-encoding: chunked` で返す。
- `forward`（HTTP/1.1 の上流）: 長さの無い応答（接続が閉じるまで）を chunked に直して返す。

RFC 9112 §6.1: サーバは、要求が HTTP/1.1 以上を示さないクライアントへ `transfer-encoding` を付けた応答を送ってはならない。
HTTP/1.0 のクライアントはチャンクの枠を本文として読む。メッシュのローカル応答（B-646 の第 6 段）は `content-length` で返すので
当たらない。

## 改修案

- `http10` を `forward`・`forward_to_h2` へ渡し、HTTP/1.0 のクライアントには長さの分からない本文を枠なしで送って接続を閉じる
  （`connection: close`）。長さが分かれば `content-length`。

## 関連

- [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md)

# B-721: Linkerd の管理のポート（4191）が HEAD への応答に本文を付ける

**状態: 未着手（2026-12-21 起票。[B-701](B-701-mesh-local-reply-body-on-head-and-204.md) の「メッシュが自分で作る応答」の表で見つけた。コードは変えていない）**

## 事象

`src/mesh/linkerd/admin.rs` の `serve_h1` は、どの要求にも `content-length` と本文（`/ready` の `ready` 等）を書く。HEAD への
応答も本文を書くので、キープアライブの接続（`connection: close` でない要求）では本文が次の応答の前に残り、応答の列がずれる
（B-701 と同じ形）。管理のポートはデータプレーンでなく、相手は kubelet のプローブ・Prometheus 等（ふつうは GET）。HTTP/2 の
`serve_h2` も本文を DATA で送るが、HTTP/2 の接続の層（B-266）が HEAD の本文を捨てるかは確かめていない。

## 改修案

- `serve_h1` が要求のメソッドを見て、HEAD には同じヘッダで本文を書かない（`route` の戻り値の本文の大きさを `content-length` に
  書くのは今のまま）。`serve_h2` は HEAD に END_STREAM の付いた HEADERS だけを送る。

## 関連

- [B-701](B-701-mesh-local-reply-body-on-head-and-204.md)

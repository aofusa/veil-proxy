# B-807: B-687（HTTP/2 の GOAWAY の後に入力を読み捨ててから閉じる）の E2E が `#[cfg(all(unix, feature = "http2"))]` で、Windows では回らない（接続を閉じるときの動きがいちばん違う OS なのに、E2E の確かめが無い）

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた所: p4 の木を dev-check の Windows のランナーで回したとき（2026-12-22。`b687_` の語が 0 件）。試験の補助が unix の
  API を使っているなら、Windows でも動く形にして、`full-windows` で回す（dev-check の `os=windows`）。

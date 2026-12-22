# B-826: 上流の HTTP/2 の接続の誤りで、GOAWAY を書かずに閉じる

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた経緯: 2026-12-22、[B-790](B-790-h2-upstream-does-not-enforce-receive-window.md) の担当と独立の見直し。
- **上流の接続の誤りで、GOAWAY を送らずに閉じる**（P3。`upstream_mux.rs` の `handle_frame`）。PUSH_PROMISE の腕は GOAWAY を `g.out` に
  積むが、`Err(ConnError)` で戻るので書き出されない。ほかの接続の誤り（フレームの大きさ・HPACK・SETTINGS の範囲）も GOAWAY が無い。
  B-790 で足した `closing` を立てれば、書き出してから閉じられる。

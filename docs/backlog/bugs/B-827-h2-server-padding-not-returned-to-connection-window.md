# B-827: HTTP/2 のサーバの側で詰め物を接続のウィンドウへ返さず、詰め物の累計 約 32 KiB でその接続のアップロードが止まる

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた経緯: 2026-12-22、[B-790](B-790-h2-upstream-does-not-enforce-receive-window.md) の担当と独立の見直し。コードの読みだけ。
- **サーバの側（クライアントからの DATA）は、詰め物をウィンドウに数えず、返さない**（P3。`src/http2/connection.rs` の `handle_data`・
  `recv_data_for_streaming`。デコーダが詰め物を捨て、長さが残らない）。`replenish_recv_window`・`maybe_send_window_update` は、自分の
  数え方で残りが 32,768 を切ったときだけ返すので、詰め物の累計が約 32 KiB（32,768 バイト）に達すると、クライアントから見た残りが先に
  0 になり、返らなくなる（既定の接続のウィンドウは 1 MiB なので、最初の 1 MiB を使った後に止まる）。影響はそのクライアント自身の接続
  だけ。コードの読みだけ。直しは `FrameDecoder::with_raw_padded_data` を使える。

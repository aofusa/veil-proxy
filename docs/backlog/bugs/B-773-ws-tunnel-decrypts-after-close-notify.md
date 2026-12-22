# B-773: HTTP/2・HTTP/3 の WebSocket トンネルは、上流へ close_notify を送った後も上流からの復号を続ける（上流が壊れたレコードを送ると、debug ビルドだけ rustls の `debug_assert!` で panic する）

**状態: 未着手（2026-12-22 起票。B-687 の見直しで、コードの読みで見つけた。チケットだけ）**。優先度 P4。

## 見つけた所

B-687 の見直し（2026-12-22。コードの読み）。`src/proxy/ws_tunnel.rs:998` あたり。クライアントの END_STREAM の後に
上流へ `close_write()`（`ClientTls` は close_notify）を送り、その後も `backend.read` で復号を続ける。B-687 と同じ形
（close_notify を送った後の rustls へ受信を渡す → 復号の失敗で `send_fatal_alert` → `common_state.rs:638` の `debug_assert!`）。

## 内容

- 影響: release のビルドでは panic しない。debug ビルドでは、そのトンネルのタスクだけが落ちる（`CatchUnwindFuture`）。
- 平文が要る経路（上流の残りのデータをクライアントへ中継する）なので、B-687 の直し方（生のソケットを読んで捨てる）は使えない。

## 案

- 案: 上流への半クローズを close_notify でなく TCP の FIN だけにする（メッシュの L4 転送の `half_close` と同じ考え。相手から
  見た意味の差を確かめる）か、rustls の更新でこの断言が無くなるかを確かめる。docs/dev に「close_notify を送った後の rustls へ
  受信を渡さない」の規則と、この残りを 1 行。

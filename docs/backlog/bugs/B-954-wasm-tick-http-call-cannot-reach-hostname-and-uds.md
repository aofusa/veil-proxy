# B-954: tick から出した `http_call` がホスト名・Unix ドメインソケットの上流へつながらない

**状態: 未着手（2026-12-24 起票）**。優先度 P3。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: tick から出した `http_call` は、ホスト名・Unix ドメインソケットの上流へつながらない（`src/wasm/http_executor.rs` の `call_blocking`。前からの形で、いつも 504。B-950 で要求の経路はつながるようになった）。tick のスレッドで名前を引くと、期限で止められずに tick が止まる。

## 確かめ方・案

案: tick の呼び出しも、専用のスレッドのランタイムの上で非同期のクライアントに載せる（呼び出しが順番に tick のスレッドを止めるのも同時に無くなる）。gRPC の呼び出し（`src/wasm/host/grpc_executor.rs` の `connect_new`）も同じで、加えて上流の `tls_ca`・`sni_name`・クライアント証明書を見ない（`wrap_tls`）。B-950 の担当の案

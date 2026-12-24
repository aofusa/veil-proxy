# B-956: `http_call` が `use_h2c`・`http2 = "on"` の上流へも HTTP/1.1 で送る

**状態: 未着手（2026-12-24 起票）**。優先度 P3。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: `http_call` は、`use_h2c`・`http2 = "on"` の上流へも HTTP/1.1 で送る（前からの形）。HTTP/1.1 を話さない上流へは失敗する。Envoy はクラスタのプロトコルに従う。B-950 の担当の案

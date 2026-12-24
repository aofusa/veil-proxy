# B-957: `http_call` の `Host` がフィルタの `:authority` を使わない

**状態: 未着手（2026-12-24 起票）**。優先度 P2（Envoy との互換 = 拡張性）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: `http_call` の `Host` は上流のホストに固定で、フィルタが渡した `:authority` を使わない（前からの形。`src/wasm/http_executor.rs` の `build_http_request`）。Envoy は `:authority` を送るので、名前で振り分ける認可サーバを IP の上流で書くと、Envoy で動いたフィルタの呼び出しが別の仮想ホストへ届く。

## 確かめ方・案

直しの向き: フィルタの `:authority` を検査（CR・LF・形）した上で `Host` に使い、無い時だけ上流のホスト（TLS の SNI・検証の名前は上流の設定のまま = `:authority` で検証の名前を変えない）。ゲストから見える差なので F-339 の表に書く。B-950 の担当の案

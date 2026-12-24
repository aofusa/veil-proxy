# B-973: 応答のコールバックに要求のコンテキストの ID を渡す

**状態: 完了（2026-12-24。v0.12.0・未リリース）**。優先度 P1（拡張性 = Go・C++ の SDK のフィルタが `http_call` の応答を受け取れない。実行で確認〈渡している ID〉+ SDK のソースの読み）。

- 場所・領域: Wasm

## 事象

`proxy_on_http_call_response`（2 か所）と gRPC の 4 つのコールバックの 1 つ目の引数に、要求のコンテキストの ID を渡していた。仕様（ABI v0.2.1 の
`plugin_context_id`）と Envoy は root のコンテキストの ID を渡す。Go の SDK は root でない ID で panic し、C++ の SDK は空のポインタを引く。
Rust の SDK はこの引数を見ないので動いていた。

## 直し

`FilterEngine` の 6 か所で root の ID（1）を渡す。ホスト関数は store の中の 1 つのコンテキストに働くので、応答の読み出し・
`proxy_send_local_response`・`proxy_continue_stream` の先は変わらない。

## 確かめ

単体と E2E。公式の Go の SDK の実物のフィルタで、`http_call` の応答がコールバックへ届くことを E2E で確かめた（B-975）。要求の ID を渡す
変異は赤になる。

## 残り

C++ の SDK の実物のフィルタ、gRPC のコールバックの引数の E2E（単体だけ）は未確認。

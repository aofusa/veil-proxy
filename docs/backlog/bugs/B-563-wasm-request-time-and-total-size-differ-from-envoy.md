# B-563: Proxy-Wasm の `request.time` が最初のバイトの時刻でなく、`request.total_size` が本文の長さ（Envoy は受信の記録）

**状態: 未着手（2026-12-06、[F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md) 段階 A の D4 で分けた。コードを読んだだけで、動かしていない）**

## 事象

F-338 段階 A で形は Envoy に揃えた（8 バイトのリトルエンディアン）が、値の意味が 2 つ違う。

- `request.time`: Envoy v1.36.0 は `StreamInfo::startTime()`（attributes.rst の「Time of the first byte received」）。veil は
  プロトコルの側が持っている要求の開始時刻（`RequestInfo::start`）:
  - HTTP/1.1・拡張 CONNECT のトンネル: Wasm の段の直前の `runtime::time::coarse_now()`（要求の頭を読み終えた周回の始まりの時刻）。
  - HTTP/2・HTTP/3: 要求のタスクを始めたとき（`logging::request_start_instant()`。アクセスログ・メトリクスが無効なら
    `coarse_now`）。Wasm のルートは本文を全部受けてからタスクを始めるので、本文の送信に掛かった時間だけ後になる。
- `request.total_size`: Envoy は受けたバイト数とヘッダの大きさの和（`source/extensions/filters/common/expr/context.cc` の
  `TotalSize`: `bytesReceived()` + 要求ヘッダの `byteSize()`）。veil は要求の本文の長さで、しかも本文の段
  （`on_http_request_body`）でだけ値があり、ほかの段では 0。

## 影響

- 大きな本文を送る HTTP/2・HTTP/3 の要求で、`request.time` から処理時間・待ち時間を測るフィルタの値が短くなる。
- `request.total_size` で要求の大きさを数える・制限するフィルタは、ヘッダの分を数えず、本文の段の外では 0 を読む。

## 改修案

- プロトコルの側で、ストリーム（HTTP/1.1 は要求）の最初のバイトを受けた時刻と、受けたバイト数（ヘッダ・本文）を数える。時刻は
  受信の完了の周回の `coarse_now`（要求ごとに時刻を読まない。AGENTS.md のホットパス規則）。HTTP/2 は `header_size`
  （`H2RequestCtx`）を既に持つ。
- `RequestInfo` に受けた大きさを持たせ、`request.total_size`（と [F-347](../features/F-347-wasm-envoy-attributes-missing.md) の
  `request.size`）をどの段でも返す。
- 費用: Wasm のルートだけで、既にある構造体への書き込みに限る。Wasm の無いルートに足さない（交互 A/B で確かめる）。

## 関連

- [F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md)（分けた元）・[F-347](../features/F-347-wasm-envoy-attributes-missing.md)
  （`request.size`・`request.duration`）

# B-563: Proxy-Wasm の `request.time` が最初のバイトの時刻でなく、`request.total_size` が本文の長さ（Envoy は受信の記録）

**状態: 修正済み（2026-12-09、ブランチ `feat/v0120-wasm-attributes`。2026-12-13 に第 2 段: 読めるルートでだけ値を作る。同日に第 3 段: 本文は Envoy と同じく「その段までに受けたバイト数」）。`request.total_size`・`request.size` を直した。`request.time` は直せず [B-644](B-644-wasm-request-time-not-first-byte.md) へ分けた**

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

## 修正

- 要求の大きさ（`wasm::RequestSizes`: 要求ヘッダの名前と値の長さの和〈擬似ヘッダを含む。Envoy の `HeaderMap::byteSize` と同じ
  数え方〉と本文の長さ）を、各プロトコルが Wasm のルートの分岐の中で要求の並びに置く（`set_request_info_and_sizes`。ルートの
  どれかのモジュールが大きさを読めるときだけ。`RequestInfo` には持たない。B-562 の「第 2 段」）:
  - HTTP/2: 復号のときに既に数えている `H2RequestCtx::header_size` と、受け終えた本文の長さ。
  - HTTP/3: 要求ヘッダの上限の検査で既に数えている `header_block`（`h3_request_header_section`）と、受け終えた本文の長さ。
  - HTTP/1.1: Wasm の分岐の中で要求ヘッダの表を 1 回なめて数える（接続のループの外の `h1_set_wasm_request_info`。理由は B-562）。要求の行と `Host` は `:method`・`:path`・`:scheme`・`:authority`
    として数える（HTTP/2 と同じ数え方）。本文は `Content-Length`。chunked は 0 で始め、本文の段がフィルタに本文を渡すときに受けた
    長さで置き換える（`RequestSessions::count_request_body`。ルートのどのフィルタも本文を読まなければ 0 のまま。ガイドに書いた）。
  - 拡張 CONNECT のトンネル: ヘッダの大きさだけ（本文はトンネルのバイト列なので 0）。
- 要求の並び（`RequestSessions`）に大きさ（`Cell<RequestSizes>`）を持たせ、`set_request_attrs` で段の始まりに context の
  `request_sizes` へ写す（大きさを読めるルートだけ）。`request.total_size` はヘッダと本文の和をどの段でも返し、
  [F-347](../features/F-347-wasm-envoy-attributes-missing.md) の `request.size` は本文の長さ（第 2 段まで。第 3 段で Envoy と同じく
  「その段までに受けたバイト数」にした。下の「第 3 段」）。`RequestInfo` の無い段（第 2 段まではトレーラの段も。メッシュ）は
  従来どおり（`request.total_size` は context の本文の長さ）。
- `request.time` は変えていない。最初のバイトの時刻はストリーム（HTTP/1.1 は要求）ごとに時刻を持つ必要があり、Wasm のルートかどうかが
  決まる前の経路に保存が増える（Wasm の無いルートの費用になる）ので、[B-644](B-644-wasm-request-time-not-first-byte.md) に分けた。
  ガイドの説明（veil が要求を扱い始めた時刻）は前のまま正しい。

## 第 3 段（2026-12-13）: 本文は「その段までに受けたバイト数」

第 2 段までは、どの段でも本文の全体を数えていた（veil の Wasm のルートは本文を受けてからフィルタを呼ぶので、要求ヘッダの段でも
本文の長さが見えた）。Envoy v1.36.0 は違う:

- `request.size` は `Content-Length` ヘッダの値、無ければ `StreamInfo::bytesReceived()`。`request.total_size` は
  `bytesReceived()` と要求ヘッダの `byteSize()` の和（`source/extensions/filters/common/expr/context.cc` の 120〜137 行）。
- `bytesReceived()` は HCM が本文のデータを受けるたびに、フィルタのチェーンへ渡す前に足す（`source/common/http/conn_manager_impl.cc`
  の 1569 行、`ActiveStream::decodeData`）。要求ヘッダの段では 0、要求本文の段ではその段のデータまで、その後の段では本文の全体。

veil も同じにした（`wasm::RequestSizes` を `header`・`content_length`・`body`〈プロトコルが入口で知っている本文の全体〉・
`received`〈本文の段が数えた分〉にした）:

| 段 | `request.size` | `request.total_size` |
|---|---|---|
| 要求ヘッダ | `Content-Length`、無ければ 0 | 要求ヘッダ |
| 要求本文 | `Content-Length`、無ければその段が受けた本文（veil は本文の全体を 1 回で渡す） | 要求ヘッダ + その段が受けた本文 |
| 要求トレーラ・応答・ログ | `Content-Length`、無ければ本文の全体 | 要求ヘッダ + 本文の全体 |

- 要求の並び（`RequestSessions`）: 本文の段が受けた分を `count_request_body` で足し、本文の段より前に本文の全体を持っている経路
  （HTTP/1.1 の `Content-Length`、HTTP/2・HTTP/3 の受け終えた本文）は `know_request_body` で全体を知らせる（数え重ねない。
  複数のモジュールの経路は `on_request_body_with_modules` だけが数え、1 つのモジュールの経路はチェーンの後で数える）。要求トレーラの段の
  前に `finish_request_body`、応答のステータスが決まった後とログの段は全体（`request_sizes` が `RequestSizes::finished` を返す）。
- 段の context: 要求ヘッダの段から続けて呼ぶ本文の段（F-329 のチェーン）は context を開き直さないので、本文の段の入口
  （`HttpContext::enter_request_body`）で受けた分を足し、要求の段から続けて呼ぶローカル応答のログの段（`LogLocal`）の入口で全体に
  する（`finish_request_sizes`）。
- Envoy と同じにならない形（ガイドに書いた）: 要求の本文を受けるモジュール（`allow_request_body_read`）の無いルートの HTTP/1.1 の
  chunked の本文は、veil が数えずに中継するので、どの段でも 0。拡張 CONNECT・WebSocket のトンネルは本文のバイト数を数えない（Envoy は
  トンネルのバイト列も `bytesReceived` に数える）。要求ヘッダの大きさは受けたときのヘッダ（Envoy はフィルタが書き換えた後の表の
  `byteSize`）。
- 0.11 は `request.total_size` を本文の段で本文の長さ、ほかの段で 0 にしていた。ガイドの 0.11 からの変更に書いた。
- 適合の試験と E2E の期待を段ごとの値に直した（要求ヘッダの段は `Content-Length`・ヘッダだけ、本文の段とログの段は本文の全体）。
  トレーラの段の E2E（`b564_wasm_trailer_phases_read_the_request_values_on_h2c`・`_http3`）は、`Content-Length` の無い gRPC の
  本文で、要求トレーラ・応答トレーラの段が全体を数えることを確かめる。

## ホットパス

- Wasm の無いルートには何も足していない（値はどれも Wasm の分岐の中で、既にある値から作る。時刻は読まない）。
- Wasm のルート: 要求ごとの確保は無い。大きさの値は、ルートのどれかのモジュールが `request.size`・`request.total_size` を
  読めるときだけ作る（[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md) の「第 2 段」の群 SIZES）: HTTP/1.1 は
  要求ヘッダの表を 1 回なめ（ヘッダの数に比例する足し算）、本文の段は `Cell` への書き込み 1 つ。読めないルート（既定の
  `allowed_properties`）は群の検査だけで、数え直し・和・段の context への写し・要求の終わりの戻しをしない（要求の属性
  〈`RequestInfo`〉も広げない）。
- どのルートでも作っていた最初の版は、本文の数え直しが要求あたり約 10 命令、HTTP/1.1 のヘッダの大きさの和が自分の側の
  アドレスの取り出しと合わせて約 90 命令だった。今の費用は B-562 の「確認」（同じ木で合わせて測った）。

## 確認

aofish（WSL2）で、作業の木（base 53919b6d への差分）に対して回した。

- 直す前に落ちること: `tests/standalone/wasm_attribute_tests.rs` を base に載せ、違いを全部書き出す写しにして回した。4 つの
  プロトコルすべてで、要求ヘッダの段とログの段の `request.total_size` が 0（期待は送った本文 11 バイトと要求ヘッダの大きさの和:
  HTTP/1.1 97・h2c 72・HTTP/2 と HTTP/3 73）、`request.size` が NotFound（期待は 11）。
- 直した後:
  - 単体: `b563_sizes_in_every_phase_and_duration_only_when_logging`（どの段でも同じ値、要求の属性の無い context は前の値、
    `request.duration` はログの段だけ）。`cargo test --lib --features full` 1621 件通過。
  - 適合: `b562_b564_connection_size_and_details_properties`（`request.size`・`request.total_size`・`request.duration` をゲストから読む）。
  - E2E: `b562_wasm_attributes_on_http1`・`_h2c`・`_http2`・`_http3` が両方の段で上の期待どおり。`full`・`full,epoll` でそれぞれ
    20 回続けて通った。
  - 計測: B-562 の「確認」（Wasm の無いルートは命令数が A/A の揺れの内）。
  - 第 2 段（大きさは SIZES の群を読めるルートでだけ数える。2026-12-13）: 単体の一部（337 件）・適合（26 件）・上の E2E を
    20 回ずつ aofish で回した。単体の全部・`standalone_e2e` の全部は CI。計測は [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md) の「第 2 段の確認」。
  - 第 3 段（本文は「その段までに受けたバイト数」。2026-12-14）: 単体の全部・`integration_tests`・`standalone_e2e` の全部・
    トレーラの段と同じ接続の続く要求の E2E（20 回ずつ）・計測は [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)
    の「第 3 段の確認」。第 2 段の木では、ヘッダの段の `request.total_size` が本文を含んでいた（HTTP/1.1 で 97、期待は 86）。

## 関連

- [F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md)（分けた元）・[F-347](../features/F-347-wasm-envoy-attributes-missing.md)
  （`request.size`・`request.duration`）

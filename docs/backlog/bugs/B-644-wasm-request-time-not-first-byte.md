# B-644: Proxy-Wasm の `request.time` が要求の最初のバイトの時刻でない（HTTP/2・HTTP/3 は本文を受け終えた後）

**状態: 未着手（2026-12-09、[B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md) で直せなかった分。コードを読んだだけ）**

## 事象

- Envoy v1.36.0 の `request.time` は `StreamInfo::startTime()`（attributes.rst の「Time of the first byte received」）。
- veil は B-563 の後も、プロトコルの側が要求の処理を始めた時刻（`RequestInfo::start`）を返す:
  - HTTP/1.1・拡張 CONNECT のトンネル: Wasm の段の直前の `runtime::time::coarse_now()`（要求の頭を読み終えた周回の始まり）。
    頭が複数の周回にまたがると、最初のバイトより後になる。
  - HTTP/2: `h2_spawn_for_request` が要求のタスクを作るときの `logging::request_start_instant()`。Wasm のルートは本文を溜める経路なので、
    END_STREAM を受けた周回の時刻（本文の送信に掛かった時間だけ後）。
  - HTTP/3: 要求のタスクの開始時刻（`start_time`）。HTTP/2 と同じく本文の後。

## 影響

- 大きな本文を送る HTTP/2・HTTP/3 の要求で、`request.time` から処理時間・待ち時間を測るフィルタの値が短くなる（`on_log` の
  `request.duration` も同じだけ短い）。

## 調べたこと（B-563 の作業で）

- 最初のバイトの時刻を持つには、ストリーム（HTTP/2 は `http2::stream` のストリーム、HTTP/3 はメインループのストリームの状態）に
  HEADERS を受けた周回の `coarse_now` を書く必要がある。Wasm のルートかどうかは HEADERS の後のルートの解決で決まるので、書く場所は
  全ストリームの経路になり、Wasm の無いルートにも保存が 1 つ増える（AGENTS.md のホットパス規則で B-563 では入れなかった）。

## 改修案

- HTTP/2: `streaming_plan` がルートを解決した分岐（本文のある要求だけが通る）で、計画が Wasm の溜める経路のときだけ
  `conn.get_stream_mut(stream_id)` に時刻を書く（計画に Wasm かどうかの印を足す。ストリームの構造体に 8 バイト増える費用は測る）。
  本文の無い要求・1 つの DATA で全部届く要求（F-298）は、タスクを作る周回が HEADERS の周回と同じなので今のままでよい。
- HTTP/3: メインループのストリームの状態の、書き込みだけで読まれていない欄（優先度等）を置き換えて時刻に使えないか調べる。
  `Option<(Rc<WorkerEngine>, Instant)>` のようにニッチに載せて大きさを増やさない形も候補。
- HTTP/1.1: 頭の最初の読み取りの周回の `coarse_now` は、読み取りのループが既に持つ時刻（ヘッダの期限）があれば借りる。
- どれも交互 A/B（`tools/perf/proxy_ab.py`）で Wasm の無いルートの命令数が A/A の揺れの中に収まることを確かめる。

## 関連

- [B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)（分けた元）・[F-347](../features/F-347-wasm-envoy-attributes-missing.md)
  （`request.duration`）

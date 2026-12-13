# F-360: HTTP/3 の応答の優先度（RFC 9218）を扱う

**状態: 未着手（2026-12-12 起票。第 11 波の見直しで、[B-617](../bugs/B-617-h3-canned-error-dropped-when-stream-blocked.md) の
「送れないままの期限が待つ時間の上限を決める」という誤った記述を直したときに分けた）**

## 現状

- veil の HTTP/3 は RFC 9218（Extensible Prioritization Scheme for HTTP）の優先度を見ない:
  - 要求の `priority` ヘッダを読まない（`src/http3_server/mod.rs` の `classify` は `:method`・`:path`・`:authority`・
    `:protocol`・`accept-encoding`・`user-agent` だけを読む）。
  - PRIORITY_UPDATE フレームは受けて捨てる（`process_h3_events` の `Ok((_, h3::Event::PriorityUpdate)) => did_work = true`）。
  - quiche の `send_response_with_priority`・`stream_priority` を使わない（全部のストリームが quiche の既定の優先度）。
- 接続の送信の枠（MAX_DATA）・輻輳窓が足りないとき、どの応答が先に枠を使うかは、veil がストリームを駆動する順で決まる:
  `drive_proxy_streams`（`mod.rs`）は `proxy_streams`（`StreamMap` = ストリーム ID のハッシュの `HashMap`）を
  `iter_mut()` の順に回し、先に回ったストリームが空いた枠を使う。メインループの直接の応答（`partial_responses`）は
  `handle_writable_streams`・`flush_partial_responses` が quiche の `writable()` の順・表の順で送る。
- そのため、送り直しを待つ応答（[B-617](../bugs/B-617-h3-canned-error-dropped-when-stream-blocked.md) の決まった 413・502・504 を
  含む）は、同じ接続の大きな応答が枠を使い続ける間、表の順で後ろなら待ち続ける。送れないままの期限（B-487）は、接続の
  ほかのストリームが進んでいる間は数え直すので（`SendStallWatch::stalled_tick` の `conn_progress`）打ち切らない。待つ時間に
  上限は無い。

## 改修案

- 要求の `priority` ヘッダ（urgency・incremental）と PRIORITY_UPDATE を読み、quiche のストリームの優先度
  （`stream_priority`）に渡す。quiche の `send()` はストリームを優先度順に詰める。
- veil がストリームを駆動する順（接続の枠を取り合う順）も優先度に合わせる。少なくとも、小さな応答（決まった応答・見出しだけの
  応答）を大きな本文の前に回す（ストリームの表を回すたびに並べ替えない形で。要求ごとの確保・並べ替えを足さない）。
- 受け入れ条件: 同じ接続で大きな応答が枠を使い続けている間に、urgency の高い（または小さな）応答が先に届く自己完結型 E2E。
  `h3_proxy_3b`・`h3_proxy_54k`・`h3_file_3b` の命令数/要求が増えない。

## 依存・リスク

- quiche の優先度の実装（`priority_key`）に頼る。HTTP/2 の優先度（RFC 9218 の HTTP/2 の側・RFC 7540 の木）は別。

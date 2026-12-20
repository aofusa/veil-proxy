# F-370: HTTP/2 の応答の優先度（RFC 9218）を設計する（設計だけ）

**状態: 未着手（2026-12-14 起票。[F-360](F-360-h3-response-priority-rfc9218.md)〈HTTP/3 の応答の優先度〉で範囲の外にした HTTP/2 の
側を分けた。このチケットは設計の文書だけを作る。コードは変えない）**

## 現状（2026-12-14、main 42c7ee4d で読んだ）

- veil の HTTP/2 のサーバは応答の優先度を使わない:
  - 要求の `priority` ヘッダ（RFC 9218 §5）を読まない。
  - PRIORITY_UPDATE フレーム（RFC 9218 §7.1、型 0x10）は知らない型のフレームとして捨てる（`src/http2/frame/decoder.rs` の
    `Frame::Unknown`、`src/http2/connection.rs` の `process_frame`）。
  - RFC 7540 の優先度（HEADERS の優先度・PRIORITY フレーム）は読んでストリームに置く（`handle_headers`・`handle_priority` が
    `dependency`・`weight`・`exclusive` を書く）が、送る順には使わない。`StreamManager::get_streams_by_priority`
    （`src/http2/stream.rs`。要求ごとに `Vec` を作って並べ替える）・`update_priority` はデータプレーンから呼ばれていない。
  - SETTINGS_NO_RFC7540_PRIORITIES（RFC 9218 §2.1、0x9）を送らない。
- 接続の送信の窓（`conn_send_window`）を取り合うとき、どの応答の DATA が先に窓を使うかは、応答を書く側（ストリームごとの
  中継・`send_data`・`queue_data_frames`）が呼ばれた順で決まる（F-116 のアクターモデル）。

## 設計で決めること

- 信号: `priority` ヘッダと PRIORITY_UPDATE（0x10）の読み方。値の読み取りは F-360 の `h3_priority_parse`（`src/h3_fields.rs`。
  確保なし）をそのまま使えるか。PRIORITY_UPDATE がまだ開いていないストリームを指すときの扱い（RFC 9218 §7.1・§7: 開いたら
  当てる。溜める数の上限は同時ストリーム数で決まるか）。RFC 7540 の優先度を捨ててよいか（RFC 9113 §5.3.2 は非推奨。
  SETTINGS_NO_RFC7540_PRIORITIES を送るか）。
- 送る順: HTTP/2 の接続の窓を、どの段で urgency の順に分けるか。HTTP/3 は `drive_proxy_streams` が表を urgency ごとに回すことで
  足りた（quiche がパケットに詰める順も優先度で決まる）。HTTP/2 は書き手がストリームごとのタスクで、表を回す 1 か所が無い。
  候補（どれも要求ごとの確保・並べ替えを足さない）: 窓が足りないときだけ urgency ごとの待ち行列で窓を配る、書き込みの束
  （`flush_write_buf`）の中のフレームの順だけを変える、など。窓が足りている接続の経路（普通の要求）の命令数を増やさない形。
- 内部の urgency 0: veil が返す決まった応答（413・502・504）と、窓を待つ見出しを先にするか（HTTP/3 の F-360 と同じ扱いにするか）。
- 費用: 優先度の信号を送らない要求の経路に足すもの（フィールド名の比較 1 回・数の更新など）と、計測の行（`h2_proxy_3b`・
  `h2_file_3b`・`h2_proxy_54k`、io_uring・epoll）。
- 試験: 単体（決まった順で窓が配られる）と自己完結型 E2E（小さい窓のクライアントで、大きな応答の後ろの `priority: u=0` の
  応答が先に届く。F-360 の `f360_h3_urgent_response_goes_ahead_of_a_big_one` と同じ形）。

## 受け入れ条件（この設計チケットの）

- 上の各項の決めた内容と、実装のチケット（分けて起票する）の範囲・費用の見積り・試験の計画を、このファイルに書いてある。
- コードは変えない。

## 関連

- [F-360](F-360-h3-response-priority-rfc9218.md): HTTP/3 の側（実装済み）。
- F-116: HTTP/2 の多重化のアクターモデル（書き手の構造）。

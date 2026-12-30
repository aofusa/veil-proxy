# B-1202: HTTP/1.1: ディスクへ溜めた応答を、丸ごとメモリへ読み戻す

**状態: 未着手（2026-12-27 起票。読みだけ・要確認。再現が先）**。優先度 P2（安全性。2026-12-29 に P3 から上げた）。

2026-12-29 に P3 から P2 へ上げた理由: [B-598](B-598-h1-http10-client-may-receive-chunked-response.md) の 3 巡目で、同じ形を
HTTP/1.0 の送る段で再現した（読まないクライアント 6 本 × 24 MiB で RSS +287 MiB。直した後は +2〜5 MiB）。受ける段も同じで、
`buffer_response_body_with_spillover` は `max_disk_buffer`（既定 100 MB）まで全部をメモリに溜めてから `write_to_disk` する =
`max_memory_buffer` が要求あたりのメモリの上限になっていない。HTTP/1.1 の送る段 `send_disk_buffer_to_client` は
`std::fs::read` で全部を読み戻す。HTTP/1.0 の送る段だけは断片読み（`SpillPieces`・256 KiB）に直したので、同じ形で直せる。
設定の上限が意味どおりに効かず、要求の数 × 本文の大きさのメモリを外から使わせられる。

- 場所・領域: HTTP/1.1

## 事実

ディスクへ溜めた応答をクライアントへ送る時、ファイルを丸ごとメモリへ読み戻す（`src/proxy/buffered.rs:779` `send_disk_buffer_to_client` が offload の中で `std::fs::read`。`max_disk_buffer` まで = 設定例は 100 MiB）。メモリを守るためにディスクへ溜めた応答が、送る間は 1 接続につき丸ごとメモリに載る（読まないクライアントは送信の期限まで抱えられる）。静的配信の外。追記文 `addenda/F-408-stage3.md` の 5 の 5

## 直す時の注意（2026-12-29。B-598 の 3 巡目の独立の見直し）

HTTP/1.1 の送る段を断片の道へ移すと、書きの期限も断片ごと（進み）になり、遅い読み手が持てる時間が伸びる。資源の持ち方
（[B-1394](B-1394-h1-disk-buffer-holds-resources-for-slow-readers.md)）と同じ単位で設計する。

## 仕分け

v0.12.0。理由 = 安全性（上限が意味どおりに効かない。ディスクへ溜める設定のルートだけ）

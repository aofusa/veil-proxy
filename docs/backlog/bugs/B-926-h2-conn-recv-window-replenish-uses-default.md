# B-926: HTTP/2 の受信の接続ウィンドウの補充が、設定の値でなく既定の 65,535 を基準にする

- 優先度: P2
- 状態: 修正済み（確かめは統合の際に完了させる）

## 事象

`[http2] connection_window_size` を 65,535 より大きくしても、接続の開始時に一度広がるだけで、使い切った後の補充は 65,535
までしか戻らなかった。接続の全ストリームの要求の本文が、1 往復あたり 64 KiB ほどに絞られた。TOML の既定は 1 MiB なので、
**設定を書かない構成も対象**（起票時の「既定なら影響なし」は `Http2Settings::default()` の値で、TOML の既定ではない）。

## 原因

`src/http2/connection.rs` の `replenish_recv_window`（中継の経路）と `maybe_send_window_update`（溜める経路・読み捨て）が、
目標としきい値に `defaults::CONNECTION_WINDOW_SIZE` を使っていた。ストリームの側は設定の値を使っていた。

## 直し

- 2 つの関数の目標を `local_settings.connection_window_size`、しきい値をその半分にした。
- 接続の生成時に、値を 65,535〜2^31-1 へ丸める。65,535 未満では veil が小さい値で数える一方、相手は SETTINGS で接続の
  ウィンドウを縮められないので 65,535 まで送ってよく（RFC 9113 §6.9.2）、正しいクライアントに FLOW_CONTROL_ERROR を返していた。
  2^31-1 超は `as i32` で負になり、同じく全部の DATA を断っていた。起動を断らずに丸めるのは、今まで起動できた設定を
  起動できなくしないため。
- ホットパスに足したもの: 定数の代わりの欄の読み（関数ごとに 1 回）。確保・分岐の追加なし。丸めは接続の生成時だけ。
- 上流の側（`upstream_mux.rs` は固定の 4 MiB で広げて同じ値で返す。Wasm の gRPC の呼び出しは 65,535 を広告して受けた分を
  返す）には、同じ形は無い。

## 試験

- 単体（`src/http2/connection.rs`）: `b926_replenish_restores_the_configured_connection_window`・
  `b926_handle_data_restores_the_configured_connection_window`・`b926_connection_window_stays_in_the_protocol_range`。
- E2E（`tests/standalone/b926_h2_conn_window_tests.rs`）: h2c で接続のウィンドウ 1 MiB に 4 MiB を上げ、補充の増分が
  64 KiB を超えること。直す前は最大 65,535（65 回・合計 3,211,263）で赤。

# B-535: Windows で上流への接続のたびに、ワーカーが約 15 ms 止まることがある（接続の結果を読む `getsockopt(SO_ERROR)`）

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。[B-532](B-532-windows-b497-burst-test-connect-timeout.md) の調べで見つけた）**

## 事象

- reactor の Windows の接続（`src/runtime/reactor/tcp/windows.rs` の `Connect`）は、WSAPoll で書き込み可能を見てから
  `getsockopt(SO_ERROR)` で接続の結果を読む。Windows のこの `getsockopt` は、非ブロッキングの connect を終えたソケットで 3〜7 割が
  スケジューラの刻み（約 15 ms）戻らない（B-532 の測定）。ワーカーのスレッドで呼ぶので、その間ワーカーの全部の接続が止まる
  （データプレーンのブロッキング呼び出し）。
- 上流への新しい TCP 接続（プールに無いとき。HTTP/1.1・h2c・gRPC・WebSocket・`[[l4]]` 等、reactor の `TcpStream::connect` を
  通る全部）のたびに起きる。
- aofish（Windows 10.0.26300）で、veil の `TcpStream::connect` を受理する std の待ち受けへ 100 本続けて張った（自己完結型 E2E の
  一時的な計測の試験。`docs/artifacts/v0120-backlog/windows-fixes/m11/`）:

  | | 100 本の合計 | 1 本の中央値・90%・最大 | 10 ms 以上 |
  |---|---|---|---|
  | 直す前（6 回） | 975.9〜1,119.5 ms | 14.70〜15.08・15.73〜15.89・16.14〜24.85 ms | 62〜72 本 |
  | 直した後（6 回） | 13.6〜14.8 ms | 0.131〜0.137・0.141〜0.177・0.259〜0.609 ms | 0 本 |

## 原因

- 接続できたかを `getsockopt(SO_ERROR)` で確かめていた。Windows では、非ブロッキングの connect の後のこの呼び出しが
  スケジューラの刻みまで戻らないことがある（ブロッキングの connect の後は 0.000〜0.005 ms。B-532）。

## 修正

- WSAPoll が書き込み可能だけを返した（`POLLERR`・`POLLHUP` が無い）ら接続できているので、`SO_ERROR` を読まずにストリームを返す。
  `POLLERR`・`POLLHUP` のときだけ読んで誤りを返す（今までどおり）。接続ごとの syscall が 1 本減る。unix は変えていない。
- 断られた接続は今までどおり誤りになる: 誰も待ち受けていないポートへの接続は、直す前も後も約 2.03〜2.05 秒で
  `ConnectionRefused`（10061）を返した（Windows は断られた SYN を送り直してから諦める）。
- 試験 `runtime::reactor::tcp::windows::tests::connect_returns_the_stream_or_the_refusal`: つながった接続はストリームを返し（相手の
  受理したアドレスと自分のアドレスが一致する）、誰も待ち受けていないポートへの接続は `ConnectionRefused` を返す。

## 確認

記録は `docs/artifacts/v0120-backlog/windows-fixes/m11/`・`fv/`・`fv2/`。

- Windows（aofish）: 上の表（直す前と後を同じ機械で続けて測った）。`connect_returns_the_stream_or_the_refusal` が通る（単体試験
  1,334 件の中で 2 回）。上流へ接続する自己完結型 E2E（プロキシ・gRPC・WebSocket・L4 等）は 72 件が通る（`--skip vds`）。
- Linux: このファイルは Windows でだけコンパイルされる（unix の `Connect` は変えていない）。WSL2 の clone で clippy（`full`・`full,epoll`）・単体試験・B-497 の試験が通る。

## 残り

- 失敗の知らせ方（`POLLERR`・`POLLHUP`）は aofish（Windows 10.0.26300）でだけ確かめた。
- データプレーンの外の同じ呼び出し（`upstream::tcp_connect_timeout`・`ctrl_http`）は変えていない（B-532）。ライブラリ用の tokio 互換層の
  `TcpStream::connect` の同じ止まりは [B-536](B-536-windows-tokio-compat-connect-so-error-stall.md) で直した（利用者が呼ぶ `take_error` は変えていない）。
- 上流の接続の時間を Windows で計測（`tools/perf`）したことはまだ無い。

## 関連

- [B-532](B-532-windows-b497-burst-test-connect-timeout.md)（見つけた調べ）・[B-534](B-534-windows-listen-backlog-capped-at-200.md)・[F-125](../features/F-125-windows-macos.md)（Windows の reactor）

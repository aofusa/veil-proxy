# B-534: Windows で待ち受けの列が 200 本で頭打ちになり、受理を待つ接続が 200 本を超えると溢れた分が約 2 秒待たされるか失敗する

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。[B-532](B-532-windows-b497-burst-test-connect-timeout.md) の調べで見つけた）**

## 事象

- veil は待ち受けを `listen(sock, 1024)` で作る（unix と同じ長さ。`src/runtime/reactor/tcp/windows.rs` の `listen_exclusive`）。
  Windows は普通に渡した長さを 200 本で切る。受理を待つ接続が 200 本を超えると、溢れた分の SYN に RST が返る。
- Windows のクライアントは RST を受けると約 0.5・1・2 秒後に SYN を送り直し、約 2.05 秒で `ConnectionRefused`（10061）で諦める。
  その間に veil が受理して列が空けば、送り直した SYN でつながる（最初の応答が 0.5〜2 秒遅れる）。
- 一度に多数の接続が来る構成（ワーカーが少ない・接続の集約〈F-303〉で少数のワーカーへ寄せる・再起動の直後に接続が戻る）で、
  ワーカーが 200 本を受理し切る前に次が来ると起きる。v0.11.0 にもある（B-460 の前も `listen(sock, 1024)`）。
- ガイド（`performance.md`）は「veil は 1024 で listen し、カーネルが上限で切る」として BSD の上げ方だけを書いていた。
  Windows には上げる設定が無い。

## 原因

- Winsock の `listen` は `backlog` を 200 で頭打ちにする（`SOMAXCONN` を渡しても同じ）。200 より長い列は `SOMAXCONN_HINT(n)`
  （= `-n`。Windows 8 以降）で求める。
- aofish（Windows 10.0.26300）で、受理しない待ち受け（Python の socket に `ws2_32.listen` を ctypes で呼ぶ。veil は使わない）へ
  ブロッキングの connect を続けて張り、すぐにつながった本数を数えた（`docs/artifacts/v0120-backlog/windows-fixes/m1/01-bl.log`）:

  | `listen` に渡した値 | すぐにつながった本数 | 次の 1 本 |
  |---|---|---|
  | 100 | 100 | 2.037 秒で `ConnectionRefusedError` |
  | 200・201・300・1024 | 200 | 2.056〜2.069 秒で同じ |
  | `SOMAXCONN`（2147483647） | 200 | 2.051 秒で同じ |
  | -300（`SOMAXCONN_HINT(300)`） | 300 | 2.056 秒で同じ |
  | -1024（`SOMAXCONN_HINT(1024)`） | 1024 | 2.067 秒で同じ |

- 列を 200 本で埋めてから 1 本足し、0.1・0.7・1.7 秒後に受理を始めると、足した 1 本はそれぞれ 0.51・1.04・2.04 秒でつながった
  （SYN の送り直しの時刻）。

## 修正

- `listen_exclusive` は `listen(sock, -1024)`（`SOMAXCONN_HINT(1024)`）で列を作る。断られたら（負の値を知らない Windows）
  `listen(sock, 1024)` で作り直す。起動のときに 1 回だけ通る経路で、接続ごとの処理は変えていない。unix は変えていない。
- 試験 `runtime::reactor::tcp::windows::tests::listener_queues_more_than_200_connections`: veil の待ち受けを作り、受理しないまま
  300 本のブロッキングの connect がどれも成功することを確かめる。
- ガイド: `performance.md`（英日）の System Configuration に、Windows は設定が要らないこと（`SOMAXCONN_HINT` で 1024 を求める・普通の
  長さは 200 で切られ、溢れた SYN はリセットされる）を書いた。

## 確認

記録は `docs/artifacts/v0120-backlog/windows-fixes/m11/`・`fv/`。

- Windows（aofish）: `listener_queues_more_than_200_connections` が通る（単体試験 1,334 件の中で 2 回）。`listen` を `-LISTEN_BACKLOG`
  から `LISTEN_BACKLOG` に戻すと、同じ試験が `connection 200 was not queued: ... (os error 10061)` で落ちる（2.08 秒）。
- Linux: unix の `listen` は変えていない（このファイルは Windows でだけコンパイルされる）。WSL2 の clone で clippy（`full`・`full,epoll`）・単体試験・B-497 の試験が通る。

## 残り

- Windows 7 以前（負の値を知らない）での動きは確かめていない（Rust の Windows の対象は 10 以降）。
- 1024 を超える列（unix の `somaxconn` を上げた構成と同じ長さ）を Windows で求める設定は作っていない。

## 関連

- [B-532](B-532-windows-b497-burst-test-connect-timeout.md)（見つけた調べ）・[B-460](B-460-listen-sockets-reuseaddr-cobind.md)（`listen_exclusive`）・
  [B-497](B-497-h2-p99-stuck-at-run-length.md)（受理の一括化）・F-303

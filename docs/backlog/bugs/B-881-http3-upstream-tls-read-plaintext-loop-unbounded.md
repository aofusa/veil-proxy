# B-881: HTTP/3 の下流 → HTTPS の上流の読み（`TlsBackend::read_into`）が、平文の出ないレコードの列で実行器へ戻らない

**状態: 直した（2026-12-23）**。優先度 P2（セキュリティ。送れるのは設定した上流〈TLS のサーバ側〉だけ）。

## 事象と範囲

- `src/http3_stream.rs` の `TlsBackend::read_into`（ユーザー空間の rustls）は、平文が出るまで「生の `read(2)` → rustls へ渡す」を
  回り、待つのは `WouldBlock` の時だけだった。上流が平文の出ないレコード（KeyUpdate と空のデータの交互）を途切れずに送る間、
  タスクが 1 度も `Pending` を返さず、同じワーカーのほかの接続・タイマー・QUIC の処理が止まる。
- B-880 と違い、**両方のランタイム**で起きる（reactor の協調の予算〈B-816〉も、この輪は数えていなかった）。試験で再現した。
- kTLS へ移った接続（`read_ktls`）と平文の上流は対象外（コードの読み）: 読みは毎周 `TcpStream::read` を待つ。io_uring は RECV の完了を
  待って戻る。reactor は `ReadFuture` が予算を数える。制御のレコードの `continue` も次の周で同じ読みを通る。

## 直し（`read_into` の輪の中だけ。形は B-880 と同じ）

- reactor: 生の読みの前に `CoopTick` を待つ（予算を使い切った時だけ `Pending`）。
- io_uring: 平文の出なかった読みの後、短い読み（受信の列を読み切った）で close_notify も無ければ可読を待つ（輪に戻って空振りの
  `read(2)` をしない）。満杯の読みか close_notify なら `yield_now` で 1 回譲る。
- その後 [B-900](B-900-http3-upstream-tls-unbounded-run-without-yield.md) で、「満杯・close_notify で 1 回譲る」を、続けた生の読み書き
  16 回ごとに譲る規則へまとめた（短い読みで可読を待つ形は、close_notify の時を除いて同じ）。
- `RefCell` の借用とスクラッチは、待つ前に返している。新しいオペコード・システムコール・`unsafe` は無い。

成功の経路（最初の生の読みで平文が出る）に足した命令（コードの行で数えた。計測はしていない）:

| ビルド | 足したもの（生の読み 1 回ごと） |
|---|---|
| io_uring | 分岐 1 つ（`if quiet`）。ほかに局所の `quiet` の初期化 1 つと、`read_tls` 1 回（最大 4 KiB）ごとに `drained` が空かの読み込みと代入 1 つ |
| reactor | `CoopTick` 1 つ（スレッドローカルの予算の読み込み・0 との比べ・減算） |
| io_uring、最大の大きさ（16 KiB）のレコードが 1 つずつ届く場合 | 1 つのレコード（暗号文 16,406 バイト）が 1 回の読み（16,384 バイト）に収まらず、最初の満杯の読みで平文が出ないので、レコードごとに 1 回譲る（実行器への 1 往復）。[B-900](B-900-http3-upstream-tls-unbounded-run-without-yield.md) で消した |

## 平文が続けて出る場合（`read_into` を呼ぶ 7 か所。コードの読み）

reactor は、どの輪も `read_into` の `CoopTick` で数えるようになった。io_uring は、平文の出る読みでは譲らないので、呼ぶ側の輪による:

| 呼ぶ所 | io_uring で実行器へ戻るか |
|---|---|
| 流す応答の本文（長さ・EOF の 2 か所） | 戻る。`send_body_bytes` のチャネル（容量 8）が満ちると待つ |
| 流す応答の本文（chunked。`stream_body_chunked`・`drain_chunked`） | データのチャンクなら上と同じく戻る。チャンクの拡張・トレーラを送り続ける間はチャネルへ送らないので**戻らない**（30 秒の期限まで） |
| 圧縮する応答の本文（`stream_response_compressed`） | **戻らない**。溜めるだけ（最大 64 MiB = `MAX_COLLECTED_RESPONSE_BODY`、または 30 秒の期限。chunked の拡張・トレーラは溜める量に数えないので、64 MiB は効かず期限だけ） |
| 溜める応答の本文（`buffered_round_trip`） | **戻らない**（同上） |
| 応答の見出し（`stream_response`・`buffered_round_trip` の 2 か所） | 見出しは 256 KiB で切れるが、1xx の中間応答は数えずに読み捨てるので、**1xx が続く間は戻らない**（期限まで） |

「戻らない」は、上流が veil の復号より速く送り続ける間のこと（列が空になれば可読を待つ）。

書きの輪（`TlsBackend::write_all`・`flush_tls`）も、上流が遅れずに受け取る間は戻らない。こちらは**両方のランタイム**で数えていない。

どちらもこの票では直していない。[B-900](B-900-http3-upstream-tls-unbounded-run-without-yield.md) で直した。

## 試験（`src/http3_stream.rs` の `mod tests`）

| 試験 | 見るもの |
|---|---|
| `b881_read_without_plaintext_lets_the_neighbor_run` | 平文の出ないレコード約 96 KiB と `end` を先に書き終え、`read_into` が `end` を返す前に、隣のタスクが 64 KiB 以内で走る（`FIONREAD` で見る。実時間に頼らない）。`end` は欠けない |
| `b881_close_notify_after_records_without_plaintext_is_eof` | 同じレコードの後の close_notify が、TCP を開けたままでも EOF になる（1 回の短い読みで届く量と、約 96 KiB） |
| `b881_short_read_waits_for_readable`（io_uring だけ） | レコードの途中までの短い読みの後、最初の poll の生の読みは 1 回で、自分を起こさずに待つ。読み終えるまでに 2 回 |

## 確かめ（dev-check）

| 何を | 番号 | 結果 |
|---|---|---|
| 直す前（試験だけの木 `probe/b881-before`、`full`） | 51259894352 | 赤 2 件: 「the neighbor did not run within 65536 bytes (ran after None of 98368)」、短い読みの生の読みが (0, 2, 3)（期待は (0, 1, 2)） |
| 直す前（同、`full,epoll`） | 51258772067 | 赤 1 件（同じ「the neighbor did not run」） |
| 直した後 × 20（`b881_`・`http3_stream::`。`full`・`full,epoll`） | 51259438846・51259443537 | 緑 |
| 変異: `yield_now` と `CoopTick` の両方を外した木（e026bcb7）を `full` で | 51259847807 | 赤 1 件（the neighbor did not run） |
| 同じ木（e026bcb7）を `full,epoll` で | 51259852796 | 赤 1 件（同上） |
| 変異: 短い読みでも譲る（`full`） | 51259858315 | 赤 1 件（短い読み。(1, 1, 2)） |
| 変異: 短い読みで close_notify を見ない（`full`） | 51260279509 | 赤 1 件（「1024 bytes before the close_notify」で EOF が来ない） |
| 単体の全部（`full`・`full,epoll`） | 51260284662・51260611993 | 緑 |
| 自己完結型 E2E（上流が TLS の HTTP/3 を含む `b661_`・`b691_`・`b616_h3`・`b282_`。`full`） | 51260640218 | 緑（4 件） |
| clippy（`full`・`full,epoll`・1.96.0 の `full`）、doc | 51259448906・51260339101・51260645168・51260975317 | 緑 |
| macOS の単体（`full-macos`。`b881_`・`http3_stream::`） | 51260996177 | 緑（24 件。`b881_*` の 2 件を含む） |

## 確かめていないこと

- 性能（命令数の A/B）・BSD・Windows・aarch64 の実機・攻撃に要る帯域。
- kTLS の接続と、平文が続く場合は、コードの読みだけ。
- 平文の出ないレコードを流し続ける上流での E2E は足していない（単体試験だけ）。

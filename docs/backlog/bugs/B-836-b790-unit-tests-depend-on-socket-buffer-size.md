# B-836: B-790 の単体が、unix ソケットのバッファの小さい OS（macOS・BSD）で落ちる

**状態: 修正済み（2026-12-22、test/v0120-b836-h2-upstream-tests-socket-buffer。試験だけの変更。macOS・BSD の実行の結果は
まだ確かめていない）**。優先度 P1（未リリースの退行。製品の動きは変わらない）。

## 事象

`src/http2/upstream_mux.rs` の試験は、偽の上流と `socketpair(AF_UNIX)` で話す。バッファは Linux が約 208 KiB、macOS・FreeBSD が
8,192 バイト。

| 試験 | macOS（GitHub の unit） | FreeBSD 15（ゲスト。5 回） |
|---|---|---|
| `b790_connection_overrun_still_delivers_a_complete_response` | 失敗（偽の上流の書き込みが `BrokenPipe`） | 5/5 失敗 |
| `b790_connection_overrun_ends_the_actor_during_an_upload` | 失敗（本文が止まらないと判定） | 5/5 失敗 |
| `b790_padding_is_returned_to_the_window` | 失敗（10,143 バイトで止まる） | 5/5 成功 |

## 原因（コードの読み。小さいバッファの OS での再現は上の表の記録だけ）

- 1 本目: veil は超過に気づいた所で GOAWAY を送って閉じる。偽の上流は「受け終える応答 + ウィンドウを超える DATA」を 1 回の
  `write_all` で書くので、バッファが小さいと末尾を書く前に閉じられて `EPIPE` になる。
- 2 本目: 偽の上流が 4 MiB を書く間、veil は要求の本文（最大 65,535 バイト）を書く。偽の上流はその間は読まず、veil は
  書き込みを待つ間は読まない（B-833）ので、両側が書き込みで止まる。
- 3 本目: veil は詰め物の分の WINDOW_UPDATE をフレームごとに返し、偽の上流は必要な分しか読まない。読まれない分が
  バッファに溜まると veil の書き込みが止まり、偽の上流が大きい塊を書くと両側が止まる。FreeBSD で通る理由は調べていない。

## 直し方（試験だけ）

- 2・3 本目: 偽の上流の読み取りを別のスレッドで回す接続（`B836Pumped`）にした。veil の書き込みが止まらないので、バッファの
  大きさに依らない。2 本目も下の広げ方には頼らない。
- 1 本目: 偽の上流の書き込みの `BrokenPipe`・`ConnectionReset` を許す（GOAWAY と veil の側の結果は今までどおり確かめる）。
- `pair()`: Linux・Android 以外では両端の `SO_SNDBUF`・`SO_RCVBUF` を 212,992（断られたら半分ずつ）にする。ほかの試験の
  備え。`b793_` は書き込みの失敗・停止を `B793Io` で作るので影響しない。

## 同じ作りの試験の点検

| 場所 | 危ないか | 直したか |
|---|---|---|
| `upstream_mux.rs` の上の 3 本 | 危ない（落ちた） | 直した |
| 同 `b790_window_updates_reopen_the_window` | 低い（詰め物が無く、WINDOW_UPDATE は半ウィンドウごとの数個） | 変えていない |
| 同 `b790_connection_window_overrun_closes_the_connection`・`b790_cancelled_stream_counts_for_the_connection_window` | 低い（大きい塊の間は veil が閉じない。閉じさせる書き込みは 1 回の小さい塊） | 変えていない |
| 同 ほかの `b790_`・`b791_` | 低い（veil の出力が小さい） | 変えていない |
| 同 `b771_` | 低い（veil は出力を溜めない。`b771_queued_reset_keeps_its_retryable_flag` は GOAWAY と PING が別の読み取りに分かれると理屈の上では競合し得るが、FreeBSD 5 回で成功） | 変えていない |
| 同 `b793_` | 無い（偽の上流の大きい書き込みは結果を捨て、veil の失敗・停止は `B793Io`。`b793_received_response_survives_a_tcp_reset` は Linux だけの TCP） | 変えていない |
| 同 `f174_`・`b691_`・`b769_`・`upstream_rejects_out_of_range_max_frame_size` | 低い（塊が小さいか、読みながら書く） | 変えていない |
| `proxy/h1.rs` の `pair()`・`pool.rs` の `plain_pair()` | 無い（既にバッファを広げている） | - |
| `http3_stream.rs` の socketpair の 3 か所（大きい書き込み） | 無い（書き込みは別スレッド。veil の側は書き返さない） | 変えていない |
| `tls_writev.rs` | 無い（送信バッファを自分で絞る・満杯を作る試験） | 変えていない |
| `runtime/`・`pool.rs` のほか | 無い（数バイト） | 変えていない |

## 確かめ

dev-check の番号と結果は追記文（`docs/artifacts/v0120-backlog/addenda/B-836.md`）。

## 確かめていないこと

- macOS・FreeBSD・NetBSD・OpenBSD で直した後の試験が通ること（`setsockopt` の値が通ることを含む）。

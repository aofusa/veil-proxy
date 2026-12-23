# B-879: B-816 の E2E（`tests/standalone/coop_budget_tests.rs`）が遅いホスト（BSD のゲスト）で落ちる = 試験の長さが veil の期限と競る: (1) `h1/upload-sink`・`h1/upload-proxy` は、要求の見出しの後の `encrypt_records`（300 万レコード）が 30 秒を超え、veil が本文の期限で閉じて A の送信が `Broken pipe`（Linux で 35 秒の間を入れると同じ形 = 51232018650・51232022894）。(2) `upstream/ignored` は、応答の見出しの後、暗号化 + 送信が上流の応答の本文の期限（`READ_TIMEOUT` 30 秒）とその後の接続のアイドルの期限を超え、veil が上流の接続を閉じて `Broken pipe`（Linux で送信の途中に 70 秒の間を入れると同じ形 = 51235801701。45 秒の間 = 51232809497 は通る）。(3) `server/ignored` は B-862 の待ちが 2 秒の上限を超える（試験でなく製品の側 = B-862）

**状態: 完了（2026-12-23。試験だけ。下の「直し」）**。優先度 P2。

## 内容

- B-816 の E2E（`tests/standalone/coop_budget_tests.rs`）が遅いホスト（BSD のゲスト）で落ちる = 試験の長さが veil の期限と競る: (1) `h1/upload-sink`・`h1/upload-proxy` は、要求の見出しの後の `encrypt_records`（300 万レコード）が 30 秒を超え、veil が本文の期限で閉じて A の送信が `Broken pipe`（Linux で 35 秒の間を入れると同じ形 = 51232018650・51232022894）。(2) `upstream/ignored` は、応答の見出しの後、暗号化 + 送信が上流の応答の本文の期限（`READ_TIMEOUT` 30 秒）とその後の接続のアイドルの期限を超え、veil が上流の接続を閉じて `Broken pipe`（Linux で送信の途中に 70 秒の間を入れると同じ形 = 51235801701。45 秒の間 = 51232809497 は通る）。(3) `server/ignored` は B-862 の待ちが 2 秒の上限を超える（試験でなく製品の側 = B-862）

## 原因の確定と、B-862 との切り分け（2026-12-23）

- FreeBSD の 4 本の赤のうち 3 本は、試験の長さが veil の期限と競る形（製品は正しく切っている）: 表の行の (1)(2)。Linux の CI で同じ間を
  入れて 3 本とも同じ形（228 行の `A: Err(BrokenPipe)`）を再現した。残りの 1 本（`server/ignored`。234 行）は B-862。
- `upstream/ignored` の仕組み: 偽の上流は、応答の HEADERS を送ってから暗号化し、読み捨てられるフレームを流し、最後に END_STREAM の DATA を送る。
  veil は応答の本文の待ち（`src/proxy/forward.rs` の `timeout(READ_TIMEOUT, stream.resp_rx.recv())`。30 秒）でストリームを切り、ストリームの無い
  上流の接続をアイドルの期限で閉じる（読み捨てるフレームはアイドルを延ばさない。B-769）。FreeBSD は送信だけで 64 秒かかる。
  = **試験は、送信の長さを「数」でなく「時間」で決める形に直す**（指示書 `briefs/T1-b879-coop-tests-slow-hosts.md`）。
- 単独の繰り返し（`b816sax5` の 1 回目。9 本で 962 秒）でも同じ 4 本 = ほかの E2E と並べたせいではない。
- 担当は分ける: B-862 = 実行器（opus。`briefs/RT1-b862-coop-event-poll.md`）、B-879 = 試験のファイルだけ（sonnet）。

## 直し（2026-12-23。`tests/standalone/coop_budget_tests.rs` だけ）

遅いホスト（FreeBSD のゲスト）では、300 万レコードの暗号化と送信が本文の期限・上流の応答の待ち（30 秒）を超え、veil が正しく接続を
閉じて試験が落ちていた。読み捨てられるフレームの筋書き（server/ignored・upstream/ignored）は 16 KiB のレコードに詰めて送りながら
暗号化し、6 秒で止める。レコードの数が要点の筋書きは先の暗号化のまま、試験の veil の本文の期限を 600 秒にする。upstream/ignored は
応答が最後まで届いたこと（本文 `ok` と終わり）も確かめる。`B816` の行に準備の時間と送った数を足す。

## 確かめ

| 実行 | 内容 | 結果 |
|---|---|---|
| 51251132425 | `b816_` × 5、`full`（io_uring） | 緑 |
| 51251138173 | `b816_` × 5、`full,epoll` | 緑 |
| 51251732493・51251143769 | clippy `full`・`full,epoll` | 緑 |
| 51251227124 | 遅いホストの代わり（`probe/b879-slow`。`full,epoll`）: 本文の送信の前に 35 秒の眠り、フレームの送り手はレコードごとに 5 ms の眠り | 緑 |
| 51251707515 | 変異 `probe/b879-mut`（`ktls_rustls.rs`・`simple_tls.rs` の 4 つの `read_plaintext` の `CoopTick` を外す。`full,epoll`） | 赤 3 本（6 本は緑） |
| 51251712240 | 変異 `probe/b879-mut2`（上に加え `proxy/h1.rs` の `DRAIN_YIELD_READS` を `u32::MAX`。`b816_h1_`） | `h1/upload-sink` が赤 |

落ちた断言はどれも 277 行（B の待ちの上限）:
- `server/ignored`: 6.007 s 待ち（送信 6.02 s）
- `server/body`: 3.20 s 待ち（送信 9.72 s）
- `upstream/ignored`: 6.004 s 待ち（送信 6.02 s）
- `h1/upload-sink`（mut2）: 3.89 s 待ち（送信 3.91 s）

直した後の値（送信の時間 / A の送信中の B の最大。io_uring → epoll）:

| 筋書き | io_uring | epoll | 準備（先の暗号化） |
|---|---|---|---|
| server/ignored | 6.02 s / 0.66 ms | 6.02 s / 102 ms | なし |
| upstream/ignored | 6.01 s / 1.1 ms | 6.01 s / 89 ms | なし |
| server/body | 5.6 s / 0.96 ms | 7.5 s / 503 ms | 4.4〜5.5 s |
| h1/upload-sink | 3.8 s / 5.7 ms | 5.0 s / 8 ms | 4.4〜5.5 s |
| h1/upload-proxy | 4.0 s / 1.1 ms | 5.2 s / 244 ms | 4.3〜5.5 s |

直す前の形の送信の時間は 3.5〜9.5 秒（B-816 の票の記録）。直す前の試験が遅い準備で落ちることは、起票の時の再現（51232018650・
51232022894・51235801701）で、この作業では流し直していない。

- macOS（kqueue）の実行 51251232408 は成功（9 本）。
- ゲスト g16 の NetBSD（p12）の `sa` でも同じ 4 本が赤（B-879 ×3・B-862 ×1）。
- `h1/upload-proxy` はどちらの変異でも赤にならない（B-816 の直す前から止まらない経路で、守りになっていない）。

## 確かめていないこと・残り

- FreeBSD などの BSD のゲストでの実行。そこでの `server/body`・`h1/upload-*` の送信の時間（レコードの数は 300 万のまま。veil の期限には
  掛からないはずだが、試験は長くなる）。
- Windows は投げていない。
- 指示書の (ii)「上流の送信の前に 35 秒の眠り」は、そのままの形では流していない。直した後は応答の見出しの後に準備が無く、そこに 35 秒を
  入れると veil の応答の本文の待ち（30 秒）で切るのが正しい動きになる（見出しの前に入れても応答の見出しの待ちに掛かる）。代わりに、
  遅い送り手（レコードごとに 5 ms）で緑を確かめた。
- `server/ignored` の B の待ちは、B-862 が入るまで遅いホストで落ち得る（`STALL` は変えていない）。
- `h1/upload-proxy` は B-816 の直しを外しても赤にならない（mut・mut2 とも緑。B-816 の票のとおり、直す前から止まらない経路）。
- `h1/upload-sink` は B-816 の直し（`CoopTick`）を外すだけでは赤にならない（`drain_loop!` の譲りが残るため）。

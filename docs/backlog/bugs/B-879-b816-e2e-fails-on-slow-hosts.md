# B-879: B-816 の E2E（`tests/standalone/coop_budget_tests.rs`）が遅いホスト（BSD のゲスト）で落ちる = 試験の長さが veil の期限と競る: (1) `h1/upload-sink`・`h1/upload-proxy` は、要求の見出しの後の `encrypt_records`（300 万レコード）が 30 秒を超え、veil が本文の期限で閉じて A の送信が `Broken pipe`（Linux で 35 秒の間を入れると同じ形 = 51232018650・51232022894）。(2) `upstream/ignored` は、応答の見出しの後、暗号化 + 送信が上流の応答の本文の期限（`READ_TIMEOUT` 30 秒）とその後の接続のアイドルの期限を超え、veil が上流の接続を閉じて `Broken pipe`（Linux で送信の途中に 70 秒の間を入れると同じ形 = 51235801701。45 秒の間 = 51232809497 は通る）。(3) `server/ignored` は B-862 の待ちが 2 秒の上限を超える（試験でなく製品の側 = B-862）

**状態: 未着手（2026-12-23 起票。p12 の FreeBSD のゲストで発覚。`briefs/T1-b879-coop-tests-slow-hosts.md`。sonnet）**。優先度 P2。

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

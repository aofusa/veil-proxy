# B-808: BSD のゲスト（QEMU/KVM）で、時間に敏感な単体・E2E が 1〜2 本ずつ落ちる（毎回ちがう組。Linux の CI では出ない）

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P2。

## 内容

- 見つけた所: 統合の枝 p4（66ac0cea）の BSD のゲスト試験（2026-12-22。この端末は 4 CPU・11 GB で、別プロジェクトのビルドと
  同居。ゲストは 4 vCPU）。落ちた試験は、どれも main に前からある（p4 が足した試験は全部通った）。
  1. FreeBSD・負荷 10〜12: `wasm::tests::instance_reuse_tests::request_body_phase_sees_path_and_can_answer_or_rewrite`
     （`src/wasm/tests.rs`。ローカル応答の本文が空）と、E2E `b189_wasm_body_phase_sends_100_continue_for_chunked`
     （起動した veil への connect が 2 秒で `Connection refused`）。負荷 4〜7 でのやり直しは、単独 20/20・`wasm::` 4/4・E2E 3/3
  2. FreeBSD・負荷 6〜7: `proxy::h1::b186_overflow_tests::b707_body_readers_use_an_idle_timeout`（`ClientStalled` ≠ `Done`。
     2 回のうち 1 回）。この試験は、間隔 250ms・期限 1.5 秒（余裕 1.25 秒）
  3. NetBSD・負荷 3: `b707_body_readers_use_an_idle_timeout`（`Err(408)`）と
     `vds::tests::initial_wait_distinguishes_applied_timeout_and_stop`（50ms 後の停止の合図で抜けるはずの待ちが 5 秒を超えた。
     veil のランタイムを使わない、std の `Condvar` とスレッドだけの試験）が、**同じ時に**落ちた（結果の行が隣り合う）
- 見立て: 3 は、ゲストの全体が数秒止まった（か、ゲストの時計が飛んだ）ときの形（ランタイムと無関係の試験が一緒に落ちる）。
  2 も同じ原因で説明できるが、**kqueue の経路で読み取りの起床を取りこぼしている**可能性を、この票で否定する
  （最後の 1 片の起床を落とすと同じ形になる）。
- すること: (a) main と統合の枝で、同じゲスト・同じ条件で単体の全部を 4 回ずつ回し、落ち方を比べる（ゲストの中で 1 秒ごとの
  時刻を記録して、止まり・時計の飛びと失敗の時刻を突き合わせる。2026-12-22 に実施。結果は下の「確かめ」に足す）。
  (b) 取りこぼしでないと分かったら、試験の側を直す: 実時間の余裕に頼る試験（上の 4 本と、`grep` で拾える同じ形）を、
  ゲストが数秒止まっても落ちない形にする（期限の側を長くするのでなく、「届いたのに期限で終わった」を見分ける形か、
  試験用の時計）。製品のコードの期限の既定値は変えない。(c) 取りこぼしなら P1 に上げて別の票に分ける。
- 関係: B-713（B-610 の試験のフレーキー）・`docs/dev` の「時間に敏感な試験」の項。

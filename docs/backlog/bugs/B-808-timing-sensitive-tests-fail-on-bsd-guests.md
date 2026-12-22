# B-808: BSD のゲスト（QEMU/KVM）で、時間に敏感な単体・E2E が 1〜2 本ずつ落ちる（毎回ちがう組。Linux の CI では出ない）

**状態: 直した（2026-12-22。試験だけ。BSD のゲストでの確かめは未）**。優先度 P2。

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

## 確かめ

- 2026-12-22・FreeBSD のゲスト・main（7e576708）: 時間に敏感な 3 本だけを 10 回 = 10/10、単体の全部を 4 回 = 4/4。
  ゲストの中の 0.2 秒ごとの時刻の記録に、2 秒の飛び（1 秒を超える止まり）が 4 回（1 回の実行に 1 つずつ）。= 単体の束の
  実行そのものが、ゲストの全体を 1〜2 秒止める時がある（原因は未調査。この記録はファイルへの追記なので、ディスクの待ちで
  止まった可能性もある）。`b707` の余裕は 1.25 秒。

## 直し（2026-12-22。`#[cfg(test)]` と `tests/` の中だけ。製品のコードは変えていない）

- 道具: `src/test_timing.rs` の `retry_on_stall(閾値, 本体)`。試行ごとに新しいスレッドで本体を走らせ、見張りのスレッドが
  20ms ごとに時刻の間隔を測る。本体が panic し、**閾値以上の間隔を見たときだけ**やり直す（合わせて 3 回）。見ていない失敗は
  そのまま落とす。出す行は標準エラーへ直接書く（`eprintln!` は成功した試験では libtest が捕まえて出さない）。
- `b707_body_readers_use_an_idle_timeout`: 期限は延ばさず道具で包む（閾値 600ms = 寝過ごしの余裕 1.25 秒の約半分）。
- `request_body_phase_sees_path_and_can_answer_or_rewrite`: 道具で包む（500ms）。コードからの読み（再現はしていない）:
  既定の `clock` の計り方は 1 回のコールバックに実時間 1 秒の上限（設定で延ばせない）を持つ。止まりが越えると時間切れで
  トラップし、`fail_closed` の本文の無い 503 になる = 「ローカル応答の本文が空」。
- `initial_wait_distinguishes_applied_timeout_and_stop`: 5 秒の上限をやめた。停止の印は期限切れより先に見るので、期限を
  過ぎて抜けても `StopRequested` が返り、**返った種類だけでは見分けられない**。待ちの期限を 120 秒にして「期限より前に
  戻った」を見る。同じ形の `initial_wait_ends_when_the_vds_thread_stops` も同じに直した。
- E2E `b189_…`（`b186_…`・`b188_…` も同じ起動の道具）: ポートが受けるまででなく、veil が要求に `200` で答えるまで待つ
  （veil が終われば待たずに落とす）。接続と読み取りの期限は 30 秒。接続の失敗は veil のログを添える。
  **拒否された原因は分かっていない**（ポートを受けるのを見た直後の connect が拒否された）。
- ほかに直した 4 か所: `an_endless_guest_yields_and_is_cut_by_the_cpu_budget`（道具・500ms）・
  `abandoned_exporter_stops_without_a_final_export`（2 → 60 秒）・
  `test_forward_direction_wasm_stops_before_read_when_close_already_requested`（受け取りの待ち 2 → 60 秒）・
  `f272_static_cache_follows_disk_changes`（反映の待ち 2 → 60 秒。有効期限は 600 秒なので見分けは変わらない）。


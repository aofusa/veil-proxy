# B-641: NetBSD・OpenBSD で単体試験 `b173_other_calls_do_not_consume_an_armed_deadline` が、ほかの Wasm の試験と並べると `interrupt` で落ちる

**状態: 未着手（2026-12-09。B-634 の確かめの中で見つけた。試験の側〈製品の誤りの証拠は無い〉。NetBSD 10.1・OpenBSD 7.9 x86_64 のゲスト）**

## 事象

- `src/wasm/engine.rs` の `exec_smoke_tests::b173_other_calls_do_not_consume_an_armed_deadline` が、NetBSD のゲストで
  ほかの Wasm の単体試験と同じプロセスで並べて走らせると毎回落ちる（`wasm trap: interrupt`。
  `a callback must not trap because other requests ran WASM in between (B-173)`）。単独なら通る。
  - `cargo test --lib -- wasm::engine::exec_smoke_tests`（5 件だけ。全体 2.43 秒）: 2 回とも落ちた。
  - `-- wasm::`・`-- wasm:: --skip wasm::exports`・`-- wasm::engine::exec_smoke_tests wasm::exports`: 6 回とも落ちた。
  - `-- --exact wasm::engine::exec_smoke_tests::b173_other_calls_do_not_consume_an_armed_deadline`: 通った。
  - 以前の検証（コミット 2d8701c7）の NetBSD の `cargo test --lib` 全体の 1 回では通っていた。
  - OpenBSD 7.9（常に Pulley）でも、`-- wasm::`（261 件）と `cargo test --lib` 全体（1449 件）で同じく落ちた
    （`round2/openbsd/o1-wasm.log`・`o1-lib.log`）。単独なら通った（`o2-b173.log`。以前の検証の 1 件ずつの実行でも通っていた）。
    FreeBSD・Linux（ネイティブのコード）は通る。
  - 記録: `docs/artifacts/v0120-backlog/other-os/round2/netbsd/`（NetBSD: `r2-lib.log`・`r3-lib.log`・`x1-*.log`・`x2-eng.log`・`r3-b173.log`）。
- B-634 の変更（`wasm::exports`・`wasm::metering` の試験のエンジン）とは関係しない（変更の無い `exec_smoke_tests` の 5 件だけでも
  落ちる）。

## 原因（読みと上の結果から。計っていない）

- 試験は、要求のセッションを開いて（`open_session` が最後に `arm_store` で締切を入れる。`fuel` の方式では
  `fuel_ticks` = 10 ティック × 100 ms = 約 1 秒の実時間）から、4 スレッドで合わせて 32 回、ほかの要求のフィルタを走らせ、
  その後で開いておいたセッションのコールバックを呼ぶ（呼ぶ前に締切を入れ直さない）。
- B-173 の後のエポックは専用スレッドが時計で進めるので、「ほかの呼び出しが締切を減らさない」ことは、実際には「32 回の
  呼び出しが約 1 秒以内に終わる」ことを確かめている。NetBSD・OpenBSD は常に Pulley で、同じ試験のモジュールのほかの 4 件
  （それぞれ Pulley でインスタンスを作り、ライフサイクルを走らせる）と CPU を取り合うと 1 秒を超え、締切に掛かる。
- 製品では、コールバックの前に必ず締切を入れ直す（`prepare_pooled`・新しいインスタンスは開いた直後に呼ぶ）ので、
  開いたセッションを 1 秒以上置いてから呼ぶ形は無い。製品の誤りの証拠は無い。

## 影響

- 試験だけ。NetBSD・OpenBSD で `cargo test --lib` を回すと（リリースの `tools/release/bsd-guest-build.sh` も回す）、並べ方と機械の
  混み方しだいで落ちる。

## 案

- 試験が確かめたいこと（ほかの呼び出しがエポックを進めない）を時間に依らずに確かめる: ほかの呼び出しの前後でエンジンの
  エポック（専用スレッドを止めた状態、または `increment_epoch` を呼ぶ回数）を比べる。または、ほかの呼び出しに掛かった
  実時間を測り、締切の窓（1 秒）を超えたら判定できない回として数え直す。
- 少なくとも、ほかの呼び出しの数を Pulley の構成では減らす。

## 関連

- B-173・B-634・[B-637](B-637-netbsd-standalone-timeouts-too-tight-for-pulley.md)（Pulley の遅さ）

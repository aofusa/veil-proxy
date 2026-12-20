# B-680: B-173 の単体試験が実時間に頼り、遅い機械で B-173 の退行として失敗する

**状態: 修正済み（2026-12-14、未リリース。Linux〈aofish〉で確かめた。OpenBSD・FreeBSD の VM での繰り返しは未確認）**

## 事象

`src/wasm/engine.rs` の `exec_smoke_tests::b173_other_calls_do_not_consume_an_armed_deadline` が、OpenBSD の VM（Pulley の
インタープリタ）で単体の全部を並列に回したときに失敗した。libtest が「has been running for over 60 seconds」と出したあと、最後の
`a callback must not trap because other requests ran WASM in between (B-173)` で落ちた。FreeBSD の VM でも並列の 1 回で落ち、
次の回は通った（1529 件）。Linux では落ちたことが無い。

## 原因

- 試験は store を開いて 1 回のコールバックの締切を入れ（`metering = "fuel"`: エポックの締切 10 ティック）、4 本のスレッドで
  合わせて 32 回の要求（`Window::Callback.fuel_ticks() * 3 / 4 + 1` 回ずつ。毎回新しいインスタンスのライフサイクルを走らせる）を
  流してから、その store のコールバックを呼ぶ。
- fuel の方式のエポックは専用スレッドが 100 ms（`FUEL_EPOCH_TICK`）ごとに進める（B-173 の修正）。締切は入れてから 10 回
  進んだときで、最初の 1 回は入れてから 0〜100 ms 後に来るので、実時間の窓は約 0.9〜1.0 秒（眠りが延びればその分長い）。
- 遅い機械で並列に走る他の試験の中では、32 回の要求が窓より長くかかる。締切は正しい理由（時間が経った）で過ぎ、コールバックは
  `interrupt` でトラップし、試験は B-173 の退行（他の呼び出しが締切を減らした）と区別できない失敗を報告していた。

## 修正

- 試験のビルドだけ、エンジンごとの専用スレッドを止められるようにした（`metering::Ticker::hold`。`#[cfg(test)]` の印 1 つで、
  試験でないビルドのコードは変わらない）。止めている間、専用スレッドはエポックを進めない（止めた時点で進めかけていた 1 回は
  進むことがある。窓は 10 ティック）。それ以外の `increment_epoch` は止めない。
- B-173 の試験はエンジンを作った直後に止める。止めている間に締切を減らせるのは他の呼び出し（B-173 の退行）だけなので、実時間に
  関係なく、言えることだけを言う。
- 試験の最後に、窓の分だけ手でエポックを進めると同じ store の次のコールバックが `interrupt` でトラップすることを確かめる（締切は
  入っていて、止めたことで試験が空振りしていない）。
- 他の呼び出しにかかった実時間を `b173: …` の行で出す（`--nocapture` で見える）。

## 確認（aofish、Linux、`--features full`、io_uring のビルド、2026-12-14）

- `cargo fmt --check`・`cargo clippy --all-targets --features full -- -D warnings` が通る。
- 試験だけを 20 回続けて回し、20 回通った。他の呼び出し（32 回）にかかった時間は 3.5〜5.7 ms（中央値 約 4.0 ms）。単体の全部を
  並列に回した中（`cargo test --lib --features full`、1629 件通過）では 12.3 ms。窓（約 0.9〜1.0 秒）の 1〜2% で、Linux で
  落ちなかったのはこのため。
- 変異（環境変数で切り替える 1 つのビルド。それぞれ 3 回）:
  - B-173 の修正を戻す（`metering::arm` で fuel の締切を入れるたびに `increment_epoch()`。修正前は各コールバックの前に 1 進めて
    いた）→ 3 回とも `wasm trap: interrupt` で `… other requests ran WASM in between (B-173)` が落ちる。止めても、試験は B-173 の
    退行を見つける。
  - 他の呼び出しの後に 1.5 秒眠る（遅い機械のふり）→ 止めた試験は 3 回とも通る。止めない試験（修正前の形）は 3 回とも同じ
    B-173 の言葉で落ちる（BSD の VM の失敗を Linux で再現）。
  - 止めない・眠らない → 3 回とも通る（Linux の段は窓に収まる）。

## 関連

- [B-173](B-173-wasm-epoch-counts-calls-across-threads.md)（試験の元）
- [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)（見つけた作業の回）

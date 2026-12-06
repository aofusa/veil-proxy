# B-542: 統合試験 `test_cert_mtime_changes_after_update` が、壁時計が戻るホストで落ちる

**状態: 修正済み（2026-12-06、perf/v0120-fixed-cost-reactor。16 コアの WSL2 の検証機の全検証で 1 回落ちて見つけた）**

## 事象

- `cargo test --test integration_tests --features full` の `test_cert_mtime_changes_after_update` が、検証機（WSL2）で
  `mtime should increase after file update`（`tests/integration_tests.rs`）で落ちた（b3624424 の全検証。62 件成功・1 件失敗。
  同じ日のそれまでの 14 回の全検証では通っていた）。
- 試験は証明書のファイルを作り、1.1 秒待ってから追記して、mtime が前より**大きい**ことを確かめていた。

## 原因

- 検証機の壁時計は約 32 秒ごとに約 1 秒（0.89〜1.45 秒）戻る（[B-526](B-526-http3-session-ticket-wall-clock-step.md) の計測）。
  待っている 1.1 秒の間に時計が戻ると、後から書いたファイルの mtime が前の mtime 以下になる。
- 製品の側は mtime の大小に頼っていない。証明書のリロードは、ファイルの印（mtime・大きさ・実体）が前回と**違う**かを見る
  （`tls_reload`）。試験だけが「増える」を仮定していた。

## 修正

- 試験の検査を「増える」から「変わる」（`assert_ne!`）にした。理由をコメントに書いた。

## 確認

- 手元ではコンパイルしていない（この端末のビルドの枠が空いていなかった）。検証機の全検証（`cargo test --test integration_tests
  --features full`）で確かめる。

## 残り

- 壁時計が、待った時間とちょうど同じだけ戻ると mtime が同じ値になり得る（ナノ秒まで一致する必要があり、起きないとみなす）。

## 関連

- [B-526](B-526-http3-session-ticket-wall-clock-step.md)・[B-357](B-357-wrk-rps-wall-clock-jump.md)（同じ検証機の壁時計の戻り）

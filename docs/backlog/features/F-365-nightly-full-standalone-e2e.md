# F-365: nightly で自己完結型 E2E の全部を回す

**状態: 実装済み（2026-12-13）**

## 背景

- 自己完結型 E2E（`tests/standalone_e2e.rs`・`tests/standalone/`。試験ごとに veil を起動する。150 件あまり）は、プロトコルの
  経路ごとの動き（中継・静的配信・Proxy-Wasm・VDS・リロードなど）の試験の大半を持つ。新しい修正の試験もここに足している。
- GitHub では、`ci.yml` は E2E の類を回さず、`container-security-nightly.yml` の `privileged-e2e` は名前が `privileged_` で
  始まる試験だけを回す。**ほかの自己完結型 E2E は、どの workflow でも走っていなかった**（手元と共有の計測機でだけ回して
  いた。回し忘れて v0.11.0 から 1 件落ちていたのが B-347）。
- 2026-12-13、main へ入れる前の枝の検査を GitHub へ移した（F-364）ときに、nightly の `e2e` のジョブ（`tests/e2e_setup.sh`）が
  自己完結型 E2E を含むと思い込んでいた。見直しの指摘で、含んでいないと分かった。

## 変更

- `container-security-nightly.yml` に `standalone-e2e` のジョブを足す（io_uring = `--features full`、epoll =
  `--features full,epoll`）。毎日の実行と、手動の実行（枝に対しても）で走る。走った試験が 0 件なら失敗にする。失敗したら
  試験の出力を artifact に残す。
- ランナーで落ちた VDS の試験 5 件は試験の側の環境への依存だった（[B-662](../bugs/B-662-standalone-vds-tests-need-bindgen-cli.md)。
  同じ変更で直した）。
- `docs/dev/workflow-and-testing.md` の「CI は E2E の類を回さない」の記述を、nightly が自己完結型 E2E を回すことに合わせた。

## 確認

- 枝 `ci/v0120-standalone-nightly` に対する手動の実行（2026-12-13）:
  - 1 回目（B-662 の修正の前。実行 49079060524）: io_uring・epoll とも 147 passed・5 failed（VDS の 5 件）、試験の実行は約 117 秒。
  - 2 回目（B-662 の修正の後。実行 49080049244）: io_uring・epoll とも **152 passed・0 failed**（138 秒・142 秒）。同じ枝の
    `ci.yml`（実行 49080090602）も成功。

## 関連

- F-364（`ci.yml` の手動の実行）・F-346（nightly の Windows・macOS の単体試験）・B-347（回していなかった自己完結型 E2E の失敗）

# F-393: `dev-check.yml` に macOS・Windows のランナーと、ツールチェーンの版の入力を足す

**状態: 実装済み（2026-12-22）**

## 背景

- `dev-check.yml`（F-387）は Linux だけだった。macOS・Windows の確かめは `bindings.yml`（ライブラリのビルドと API の E2E）と
  実機しか無く、単体と自己完結型の E2E は、この 2 つの OS では手直しの途中に GitHub の上で回せなかった（ファイルの操作や
  上流の TLS の終わり方は OS で動きが変わり得る）。
- BSD のゲストの clippy（1.96.0）は、GitHub の stable の clippy が出さない指摘を出した。ゲスト試験は 1 巡が数時間かかるので、
  同じ版の clippy を先に GitHub で回せるようにする。

## 変更

- 入力 `os`（`linux`〈既定〉・`macos`・`windows`）。ランナーの名前へは式で写し、`dev-check.sh plan` も値を検査する。
  macOS・Windows は `no_default_features=true` が要り（既定の feature は Linux の io_uring 前提）、`quiche-lib` は使えない。
  feature の並びに語 `full`（Linux 向けの組）があるときも `plan` が断る（`full-macos`・`full-windows` を使う）。
- 入力 `toolchain`（既定 `stable`。`stable`・`1.NN`・`1.NN.P` の形だけ）。`plan` が検査した値を出力にして、
  `dtolnay/rust-toolchain`（SHA の固定は変えない）へ渡す。
- 依存の導入は `bindings.yml` と同じ内容。kTLS のモジュールの読み込みと `VEIL_E2E_REQUIRE_*` は Linux だけ。全部の段は bash。
- `dev-check.sh` を bash 3.2・Git Bash で動く形にした（空になり得る配列の展開）。
- キャッシュは読むだけ。macOS・Windows は `bindings.yml` のジョブの鍵（`shared-key: bindings`）を読む。
  `stable` 以外の版は鍵が合わないので、毎回初回のビルドになる。
- 時間の上限は 150 分。

```bash
gh workflow run dev-check.yml --ref <枝> -f os=macos -f command=test-lib -f features=full-macos \
  -f no_default_features=true -f filter='cache:: config::'
gh workflow run dev-check.yml --ref <枝> -f command=clippy -f toolchain=1.96.0
```

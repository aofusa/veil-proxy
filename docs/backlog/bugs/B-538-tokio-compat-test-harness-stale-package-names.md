# B-538: tokio 互換層の試験（`tools/tokio-compat/run_tokio_tests.py`）が、どの試験もビルドできず全部失敗になる（F-238 の名前の変更の取り残し）

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。[B-536](B-536-windows-tokio-compat-connect-so-error-stall.md) を tokio 自身の試験で確かめようとして見つけた）**

## 事象

- `python tools/tokio-compat/run_tokio_tests.py` が、全部の試験ファイルを「ビルド失敗」として数え、合格 0 件を出す（aofish の
  Windows で `net` の分類が 0 / 101）。ビルドのエラーは
  `patch location ...\third_party\quiche does not contain packages matching quiche` の 1 行で、試験は 1 件も走らない。
- スクリプトは終了コード 0 で終わり、結果の Markdown を書くので、表だけを見ると「全部落ちた」に見え、ビルドが壊れていることは
  末尾の「ビルドエラー」の節を読むまで分からない。

## 原因

- F-238（crates.io に出す名前。6ed86a4d）で、veil のパッケージ名を `veil-proxy`、vendoring の quiche を `veil-proxy-quiche` にした。
  同じコミットで `tools/tokio-compat/ecosystem/Cargo.toml` と `crates/veil-tokio/tokio-shim/Cargo.toml` は
  `veil = { package = "veil-proxy", ... }` に直したが、このスクリプトが作る試験用のクレートの `Cargo.toml` は古いまま残った:
  - `[patch.crates-io] quiche = { path = ".../third_party/quiche" }`: そのパスに `quiche` という名前のパッケージはもう無い
    （veil は `veil-proxy-quiche` をパス依存で直接使うので、この patch はもともと要らない）。
  - `veil = { path = ... }`: パッケージ名が `veil-proxy` なので `package = "veil-proxy"` が要る。

## 修正

- 試験用のクレートの `Cargo.toml` から quiche の patch を外し、veil の依存に `package = "veil-proxy"` を足した（ecosystem・shim と同じ
  書き方）。
- 終了コードを直した（2026-12-06）。`exit_status` が、1 件も走らなかったとき（選んだファイルが全部ビルドできない・対象が空）に 1 を
  返し、`--fail-on-build-error` を付けたときは対象のファイル（対象外を除く）が 1 つでもビルドできなければ 1 を返す。試験が落ちるだけ
  なら 0 のまま。結果の Markdown を書いた後に、ビルドエラーの先頭 20 行と 1 行の理由を標準エラーへ出す。

## 確認

記録は `docs/artifacts/v0120-backlog/windows-fixes/` の `tk/`・`tkb2/`・`fv3/`。

- Windows（aofish）: 直す前（27abfead）は `net` の分類の 22 ファイルが全部「ビルド失敗」（試験 101 件を失敗と数えた。`tk/before.md`）。
  直した後は `net` が 79 / 79 で、F-204 の記録と同じ（B-536 を当てる前と後の両方。`tkb2/`・`fv3/`）。
  - 依存の取得をしないように `CARGO_NET_OFFLINE=true` で回した。`net` の分類（`^(net_|tcp_|udp$|uds_)`）のファイルだけをビルドする
    一時的な包み（スクリプトは変えずに、作ったクレートから対象外の試験ファイルを消す）を使った。
  - aofish では `rustc` の起動がときどき `0xc0000142`（`STATUS_DLL_INIT_FAILED`）で落ち、その回はビルドの途中のファイルが
    「ビルド失敗」になる（このスクリプトに繰り返しは無い）。そうなった回は数えず、回し直した。
- 終了コードの確かめ（ビルドはしていない）: `python3 -I -m py_compile`・`--help` が通る。`exit_status` に作ったデータを渡すと、全部ビルド
  失敗は 1、空は 1、一部のビルド失敗と試験の失敗は 0、同じものに `fail_on_build_error` を付けると 1、対象外のビルド失敗だけなら 0。
  スクリプトを実際に回してはいない。

## 残り

- Linux（WSL2 の clone）では tokio 1.53.2 のソースと試験の依存（mockall・futures-concurrency・tokio-test 等）が手元に無く、
  取得が要るので回していない。

## 関連

- [F-198](../features/F-198-tokio-free-compat-layer.md)（tokio 互換層と、この試験）・[F-204](../features/F-204-tokio-compat-windows-net.md)
  （Windows の `veil::tokio::net`）・[F-238](../features/F-238-publish-crates-and-pypi.md)（名前の変更）

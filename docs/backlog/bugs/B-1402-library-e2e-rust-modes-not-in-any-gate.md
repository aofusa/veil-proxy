# B-1402: Rust のライブラリの E2E（`library_e2e.sh` の `rust` ほか）が、どの門にも入っていない

**状態: 完了（2026-12-31、ci/v0120-b1402-library-e2e-gate、integ/v0120-p45）**。bindings.yml に Linux の 3 行
（`linux-x86_64-rust` = `nonregression rust`、`linux-x86_64-server` = `grpc upgrade websocket kit`、
`linux-x86_64-python` = `python production`）を足し、今の `linux-x86_64`（`c c-kit`）と合わせて、Linux で `all` に当たる
全部のモードが回る。足した行は Actions のキャッシュを保存しない。確かめ: bindings 52968861927（足した行だけ）・
52969478025（全部の行）。優先度 P2（試験・CI・道具）。

- 場所・領域: `tests/api/library_e2e.sh`、`.github/workflows/bindings.yml`

## 事実

1. `tests/api/library_e2e.sh` の `rust`・graphql・grpc・upgrade・websocket・kit・production・nonregression は、ci・nightly・bindings のどの門にも入っていない（bindings.yml は `c`・`c-kit`・`python` だけ。Linux は `c`・`c-kit`）。`rust` は `tests/l4_handler_shutdown.rs` を `full,l4-handler` で回す。
2. 2026-12-22 にビルドと試験を GitHub へ移してから、`veil::api` の Rust の経路の E2E は 1 度も回っていない。
3. [B-507](B-507-privileged-port-bind-after-privilege-drop.md) の残りの箱（ライブラリの E2E。l4-handler の引数の変更）は、この入口ができてから確かめる。

## 確かめ方と案

- 先に、どのモードが GitHub の実行機で回るか（`production`・`nonregression` の前提）を読みで確かめる。
- bindings.yml の Linux の行にモードを足すか、手動の入力でモードを選べる入口を作る（入力は決まった一覧と照らす・権限は読み取りだけ）。

## 結果

2026-12-31 にログで確かめた。

- bindings 52969478025（枝の先頭 d356271e。6 行とも成功）。足した行のモードごとの `ok` の数（FAIL は 0）:
  - `linux-x86_64-rust` = nonregression 16・rust 101（`tests/library_startup.rs`・`tests/l4_handler_shutdown.rs` の `ok` を含む）
  - `linux-x86_64-server` = grpc 71・upgrade 6・websocket 168・kit 140（`tcp_available_ulp` に `tls` 在り）
  - `linux-x86_64-python` = python 176・production 29
  - 今の `linux-x86_64` = c 108・c-kit 83
- `skip` の行は Autobahn の 2 行だけ（docker の像が無い。想定どおり）。
- 1 行あたり 4〜10 分。ディスクの空きは 84G → 76G。足した行は、今の Linux の行のキャッシュ（鍵 `v0-rust-bindings-Linux-x64-…`）を読むだけで保存しない（ログの `save-if: false`）。今の行の鍵は変わっていない（`Cache up-to-date.`）。
- bindings 52968861927（探りの枝。足した 3 行だけ）も成功。
- 入れなかった物 = macOS・Windows の行へ Rust のモード（今までどおり `c`・`c-kit`・`python`）・`autobahn`・`external`。
- 起動の `paths` に `tests/library_startup.rs`・`tests/l4_handler_shutdown.rs` を足した（integ/v0120-p45）。

## 仕分け

v0.12.0。理由 = v0.12.0 の票を確かめるために要る試験・CI（B-507 の箱）。

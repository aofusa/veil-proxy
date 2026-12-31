# B-1402: Rust のライブラリの E2E（`library_e2e.sh` の `rust` ほか）が、どの門にも入っていない

**状態: 未着手（2026-12-31 起票）**。優先度 P2（試験・CI・道具）。

- 場所・領域: `tests/api/library_e2e.sh`、`.github/workflows/bindings.yml`

## 事実

1. `tests/api/library_e2e.sh` の `rust`・graphql・grpc・upgrade・websocket・kit・production・nonregression は、ci・nightly・bindings のどの門にも入っていない（bindings.yml は `c`・`c-kit`・`python` だけ。Linux は `c`・`c-kit`）。`rust` は `tests/l4_handler_shutdown.rs` を `full,l4-handler` で回す。
2. 2026-12-22 にビルドと試験を GitHub へ移してから、`veil::api` の Rust の経路の E2E は 1 度も回っていない。
3. [B-507](B-507-privileged-port-bind-after-privilege-drop.md) の残りの箱（ライブラリの E2E。l4-handler の引数の変更）は、この入口ができてから確かめる。

## 確かめ方と案

- 先に、どのモードが GitHub の実行機で回るか（`production`・`nonregression` の前提）を読みで確かめる。
- bindings.yml の Linux の行にモードを足すか、手動の入力でモードを選べる入口を作る（入力は決まった一覧と照らす・権限は読み取りだけ）。

## 仕分け

v0.12.0。理由 = v0.12.0 の票を確かめるために要る試験・CI（B-507 の箱）。

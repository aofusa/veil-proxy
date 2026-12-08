# B-576: `serde_json` の勧告（RUSTSEC-2026-0649・RUSTSEC-2026-0650）で nightly の依存の検査が落ちる

**状態: 修正済み（2026-12-08、fix/v0120-b576-serde-json。2026-12-07 の nightly の `cargo_audit`・`cargo_deny` の失敗で見つけた）**

## 事象

- 2026-12-07 に `serde_json` の勧告が 2 件出て、container_security の `cargo_audit`・`cargo_deny` の段が失敗するようになった
  （作業ブランチの手動実行 47762779798 の `run.sh (musl)` の再実行で見つけた。main の定期の nightly も同じ理由で落ちる）。
  - RUSTSEC-2026-0649: Deserializing RawValue from Map skips JSON validation
  - RUSTSEC-2026-0650: Parsing Value from untrusted input can overflow stack
  - どちらも直した版は 1.0.157 以上。
- リポジトリの lock は 1.0.150（ルート）・1.0.154（`examples/api/*`・`tools/api-bench/*`・`tools/tokio-compat/ecosystem`・
  `tools/vds/server`）・1.0.147（`examples/wasm-filters` の cache・jwt・lua・waf）だった。

## veil への影響（コードの読み。再現は試していない）

- veil の本体が外から届いた JSON を `serde_json` で読む箇所: JWT の検証（`src/jwt_verify.rs`・`src/mesh/jwt.rs`。トークンの
  ヘッダとクレーム）、API ライブラリの要求本文（`src/api/extract.rs`・`src/api/schema.rs`・`src/api/request.rs`・WebSocket）。
  管理された相手の JSON を読む箇所: ACME（`src/acme/`）・VDS（`src/vds*.rs`）・メッシュのブートストラップ。
- RUSTSEC-2026-0650（スタックの溢れ）は、当たればワーカーのスレッドのスタックを溢れさせてプロセスを落とし得る。当たる条件
  （`Value` への読み方）が veil の使い方に当てはまるかは確かめていない。当てはまるかどうかに関わらず、直した版へ上げる。

## 修正

- リポジトリの中の、`serde_json` を含む 17 個の `Cargo.lock` を全部 1.0.157 へ上げた（`cargo update -p serde_json`。ルートは
  `serde_json` だけ、Wasm のフィルタの例は `serde_json` の依存の `zmij` も上がる）。
- マニフェストの下限も 1.0.157 にした（ルートの `Cargo.toml` と `crates/veil-capi-core`・`veil-kit`・`veil-capi-helpers`・
  `veil-python`）。crates.io から veil を使う側が、直る前の版に解決されないようにする。

## 残り

- `tests/fixtures/wasm/` の作り置きの `.wasm`（試験用。古い `serde_json` で作ったフィルタを含む）は作り直していない。Wasm の
  中の溢れはゲストのトラップで、ホストのプロセスは落ちない。
- 定期の nightly（main）で `cargo_audit`・`cargo_deny` が通ることを確かめる。

## 関連

- B-158（直す版の無い脆弱性も失敗にする・全部の lock を見る）・B-502（`url` の勧告で nightly が落ちた）

# F-387: 手直しの確かめ用の、手動で回す 1 ジョブの workflow（`dev-check.yml`）

**状態: 実装済み（2026-12-22）**

## 背景

- main へ入れる前の枝は、`ci.yml`・`container-security-nightly.yml`・`bindings.yml` を手動で回して確かめられる（F-364・F-365）。
  どれも全部のジョブを回すので、1 回で 10 以上のランナーを 15〜40 分使う。担当が途中の手直し（コンパイルが通るか・足した
  試験が通るか・新しい試験を両バックエンドで 20 回）を確かめるたびに全部を回すのは無駄が大きい。
- この端末では cargo を回さない運用（ビルド・clippy・試験は GitHub で行い、手元は `cargo fmt` と文書の検査だけ）にしたので、
  feature と試験名を指定して 1 種類の cargo の呼び出しだけを回す入口が要る。

## 変更

- `.github/workflows/dev-check.yml`（`workflow_dispatch` だけ。1 ジョブ）と、その中身の `tools/release/dev-check.sh`。

  ```bash
  gh workflow run dev-check.yml --ref <枝> -f command=clippy -f features=full,epoll
  gh workflow run dev-check.yml --ref <枝> -f command=test-lib -f features=full -f filter='proxy::h1::tests::'
  gh workflow run dev-check.yml --ref <枝> -f command=test-target -f target=standalone_e2e \
    -f features=full,epoll -f filter='b749_ route_preview' -f repeat=20
  ```

  | 入力 | 中身 |
  |---|---|
  | `command` | `test-lib`（`cargo test --lib`）・`test-target`（`cargo test --test <target>`）・`clippy`（`--all-targets … -- -D warnings`）・`build`・`doc`（`RUSTDOCFLAGS=-D warnings cargo doc --no-deps`） |
  | `features` | feature の並び（コンマ区切り。空 = 既定の feature。既定値は `full`）。`none` = feature を渡さない（手動実行は空の入力を既定値に置き換えるので、空は渡せない。既定の feature だけなら `none`、feature なしなら `none` と `no_default_features=true`） |
  | `no_default_features` | `--no-default-features` を付ける |
  | `target` | `test-target` のときの試験ターゲット（`tests/<名前>.rs`） |
  | `filter` | 試験名の絞り込み（空白区切りで複数。空 = 全部） |
  | `repeat` | 試験を繰り返す回数（1〜50。最初の失敗で止まる） |

- **権限は読み取りだけ**（`permissions: contents: read`。秘密を使わない）。
- **入力をシェルの文へ直接展開しない。** 入力は段階の `env:` で環境変数として渡し、`dev-check.sh` が文字の種類を検査して
  から cargo の引数（配列）にする。検査を通らない入力（空白・改行・シェルの記号・`-` で始まる語・ASCII でない文字）では
  cargo を呼ばない。検査は C ロケールで行う（文字の範囲はロケールに依る。UTF-8 のロケールでは全角の数字が `[0-9]` に
  当たる）。cargo と試験には元のロケールを渡す。
- checkout は `persist-credentials: false`（読み取りだけのトークンも、枝のビルドの台本・試験から読める場所に残さない）。
- **キャッシュは main のものを読むだけで、保存しない。** `Swatinem/rust-cache` の `shared-key` に、同じ種類のビルドを main で
  回している `ci.yml` のジョブの id（`test`・`clippy`・`mesh`・`feature-sets`・`docs`）を渡すと、そのジョブが main で保存した
  キャッシュと同じ鍵になる（鍵は `v0-rust-<ジョブの id>-<OS>-<アーキ>-<環境変数のハッシュ>-<lock のハッシュ>`）。
  `save-if: "false"` で保存を止める。workflow の `env:` は `ci.yml` と同じ値にする（鍵のハッシュに入る）。
- 試験の命令では、絞り込みに当たる試験が 1 件も無いまま緑にしない（`test result: ok. [1-9]… passed` を確かめる）。
  絞り込みの語が複数のときは、語ごとに `--list` で当たる試験を数え、1 件にも当たらない語があれば止める（綴りの違う語が
  あっても、ほかの語の試験だけで緑になるのを防ぐ）。
  Landlock・kTLS の前提を満たさない試験は、飛ばさずに失敗させる（`ci.yml`・nightly と同じ）。
- `docs/dev/workflow-and-testing.md` の「ビルド・テスト」に使い方を書いた。

## 確認

- `dev-check.sh` を、cargo を差し替えた場で回して確かめた: 受け付ける入力は意図した cargo の引数になる。断る入力
  （`full;id`・`$(id)`・改行つき・`--nocapture`・`../x`・無い試験ターゲット・範囲の外の回数・試験でない命令への絞り込み）は
  終了コード 2 で、cargo を呼ばない。失敗した回・1 件も走らない回は失敗になる。
- main に入れた後に起動して確かめた（実行 50964033538。`command=test-lib`・`features=full`・絞り込み 2 語・2 回）: main の
  `test` のジョブのキャッシュに完全に一致して当たり（`Restored from cache key "v0-rust-test-Linux-x64-01745fb9-2b64e81d" full
  match: true`）、保存の段階は何も保存せず、46 件の試験が 2 回走った。全体で 1 分 46 秒（ビルド 47 秒）。
- 独立の見直し（2026-12-22。入力からの注入・権限とキャッシュ・動きの誤りの 3 観点）: 止めるものは無し。直したもの 4 件 =
  語ごとの当たりの確かめ（上）・C ロケールでの検査（UTF-8 のロケールで回数に全角の「１」を渡すと、検査を通って試験を
  1 件も回さずに成功した）・feature の語が `-` で始まるのを断る・`persist-credentials: false`。
- 2026-12-22: 空の入力が既定値に置き換わることが担当の実行（50967737947 の前後）で分かり、`none` を足した。
- 2026-12-22: `-f features=none -f no_default_features=true` の実行 50972092663 が `--no-default-features` だけ（`--features` なし）でビルドして成功

## 関連

- F-364（`ci.yml` を枝に対して手動で回す）・F-365（自己完結型 E2E の全部を nightly で回す）・F-376（メッシュの E2E）

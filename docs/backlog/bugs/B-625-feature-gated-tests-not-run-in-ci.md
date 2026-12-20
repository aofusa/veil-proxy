# B-625: `full` に無い feature の組み合わせでだけ作られる単体試験を、どの CI のジョブも走らせない

**状態: 修正済み（2026-12-20。B-594 の作業で見つけた〈N12〉。CI の定義の読みで確かめた。GitHub のランナーで確かめた）**

## 事象

- CI（`.github/workflows/ci.yml`）の単体試験は `cargo test --lib --features full` と `--features full,mesh-istio,mesh-linkerd`
  だけを走らせる。`--no-default-features` は `cargo clippy --all-targets` でコンパイルするだけで、試験は走らせない。
- そのため次の試験は、コンパイルされても走らない（または `handler` を含む組み合わせではどのジョブもコンパイルしない）:
  - `src/cache/mod.rs` の `nocache_file_info_tests`（`cfg(all(test, not(feature = "cache")))`。B-14 の回帰の試験。`cache` の
    無いビルドの静的配信が名前を解決できること）
  - `src/runtime/offload.rs` の `cfg(all(test, feature = "handler-pool"))` の試験（2 つのモジュール）
  - `src/http3_server/request_task.rs` の `cfg(all(test, feature = "handler"))` の試験
- B-594 の最初の修正（取り下げた）は、`cache` の無いビルドだけの単体試験で確かめていたので、CI では一度も走らなかった。
  B-621 では封じ込めの試験（`cache::resolve`・`cache::root`）を feature によらずに作るようにしたので `full` で走る。
- B-607: `--no-default-features --features http2` の単体試験は、圧縮の試験 5 件が落ちる（その組み合わせを走らせていない間に
  壊れた例）。

## 影響

- `full` 以外の feature の組み合わせ（既定の feature だけのビルド、ライブラリの `handler` のビルド）の退行を CI が見逃す。
  配布のバイナリは `full*` なので、当たるのは自前でビルドする利用者とライブラリの利用者。

## 案

- CI の単体試験に `cargo test --lib --no-default-features --features http2`（B-607 を直してから）と、
  `cargo test --lib --no-default-features --features handler` 相当（ライブラリの feature）のジョブを足す。時間が掛かるなら
  nightly へ（F-346 と同じ置き場所）。
- `cfg(all(test, not(feature = …)))` の試験を新しく足すときは、走らせるジョブを同じ変更で足すことを `docs/dev/` に書く。

## 対応（2026-12-20）

- 3 つの試験を全部走らせる最小の feature の組み合わせを aofish の WSL2 で測った（`cargo test --lib --no-default-features --features …`。
  空の target から。ビルド時間は cargo の `Finished` の値、試験の時間は括弧）:
  - `http2`: 978 件が通る（ビルド 57 秒、試験 2.8 秒）。`nocache_file_info_tests` が走る。B-607 の圧縮の試験 5 件の失敗はもう無い
  - `handler`: 1082 件が通る（ビルド 16 秒〈上の続きで依存の一部が済み〉、2.9 秒）。`nocache_file_info_tests`・`handler-pool` の 2 つの
    モジュール（`b467_tests`・`inbox_tests`）が走る。`request_task` は `http3_server` の中にあるので走らない
  - `handler,http3`: 1188 件が通る（ビルド 27 秒、3.1 秒）。3 つの試験が全部走る（`request_task::tests` の 2 件を含む）
  - 参考 `full,handler`（`full` に足すだけ）: 1788 件が通る（ビルド 1 分 15 秒、8.8 秒）。`cache` が有効なので `nocache_file_info_tests` は走らない
  - 失敗した組み合わせは無く、試験・製品のコードは変えていない。
- ci.yml に `feature-sets` のジョブを足した（`http2` と `handler,http3` の 2 回。空のキャッシュでも数分）。対象の試験の名前が出力に
  あることを `grep` で確かめ、`cfg` の変更で黙って 0 件にならないようにした。`cargo test` に名前の絞り込みは使っていないので、
  0 件の防止は `test result: ok. [1-9]… passed` と名前の確かめの両方。
- `cfg(all(test, not(feature = …)))`・`full` 外の feature の試験には、走らせるジョブを同じ変更で足す規則を
  `docs/dev/workflow-and-testing.md` に書いた。

## GitHub での確かめ（2026-12-20）

- 枝の ci（実行 50563655654）の `feature-sets`（unit (feature sets outside full)）: `http2` は 978 passed、`handler,http3` は
  1,188 passed。対象の試験の名前の確かめも通った。ジョブの長さは約 3 分。

## 関連

- [B-607](B-607-compression-unit-tests-fail-without-compression-feature.md)・[B-594](B-594-nocache-static-reopen-by-name-after-containment-check.md)・
  [B-621](B-621-static-root-handles-owned-by-routes.md)・F-346

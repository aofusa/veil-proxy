# B-625: `full` に無い feature の組み合わせでだけ作られる単体試験を、どの CI のジョブも走らせない

**状態: 未着手（2026-12-09。B-594 の作業で見つけた〈N12〉。CI の定義の読みで確かめた）**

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

## 関連

- [B-607](B-607-compression-unit-tests-fail-without-compression-feature.md)・[B-594](B-594-nocache-static-reopen-by-name-after-containment-check.md)・
  [B-621](B-621-static-root-handles-owned-by-routes.md)・F-346

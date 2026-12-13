# B-662: 自己完結型 E2E の VDS の試験が、bindgen の CLI の入っていない機械で落ちる

**状態: 修正済み（2026-12-13。[F-365](../features/F-365-nightly-full-standalone-e2e.md) の試行で見つけた。試験の側）**

## 事象

- GitHub のランナーで `cargo test --test standalone_e2e --features full`（と `full,epoll`）を回すと、VDS の試験 5 件
  （`f199_vds_rest_on_rust_control_plane`・`f199_vds_grpc_stream_h2c`・`f199_vds_grpc_stream_tls`・
  `f211_vds_failover_status_metrics_admin`・`f211_vds_initial_fetch_wait`）が `failed to build tools/vds/server` で落ちる。
  ほかの 147 件は通る。
- 参照制御プレーン（`tools/vds/server`）のビルドの中で、aws-lc-sys のビルドスクリプトが
  `Failure invoking external bindgen! External bindgen command failed.` で止まる。

## 原因

- 本体の `.cargo/config.toml` の `[env]` は、Linux のターゲットで `AWS_LC_SYS_NO_PREFIX_<ターゲット> = 1` を強制する
  （`force = true`。quiche と aws-lc-sys を共有するため、接頭辞なしのシンボルが要る）。cargo は設定を作業ディレクトリから
  探すので、試験が本体のディレクトリから `cargo build --manifest-path tools/vds/server/Cargo.toml` を呼ぶと、参照制御
  プレーンのビルドにも同じ設定が効く。
- 接頭辞なしでは aws-lc-sys の既製の束縛が使えず、束縛を作り直す。本体は aws-lc-rs の `bindgen` の feature を入れている
  （libclang で作る）が、参照制御プレーンは入れていない（`tonic` の `tls-aws-lc` 経由）ので、bindgen の CLI を外部の
  コマンドとして呼ぶ。CLI が入っている機械（開発の機械・共有の計測機）では通り、入っていない機械では落ちる。
- 参照制御プレーンは quiche を使わないので、接頭辞なしにする理由が無い。

## 修正

- 試験が参照制御プレーンをビルドする cargo に、`--config env.AWS_LC_SYS_NO_PREFIX_<Linux のターゲット>.value="0"` を足す
  （`tests/standalone_e2e.rs` の `vds_server_cargo_config`。4 つの Linux のターゲット）。そのビルドだけ既製の束縛を使う。
  Linux 以外は元から 0 なので変わらない。製品のコードとロックファイルは変えていない。

## 確認

- GitHub のランナー（bindgen の CLI は入っていない）の `standalone-e2e` のジョブ: 修正の前は io_uring・epoll とも VDS の 5 件が
  落ち（147 passed・5 failed。実行 49079060524）、修正の後は 152 passed・0 failed（実行 49080049244）。

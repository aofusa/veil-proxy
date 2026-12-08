# B-587: VDS の参照制御プレーンが、書き換え中のスナップショット（空・書きかけ）を配信し得る

**状態: 修正済み（2026-12-08、fix/v0120-b587-small。原因は読み。再現はしていない）**

## 事象

2026-12-08、aofish（WSL2）のフルビルドの直後の `cargo test --test standalone_e2e --features full`（io_uring）で、Rust の参照制御プレーンを使う
3 つの試験（`f199_vds_rest_on_rust_control_plane`・`f199_vds_grpc_stream_h2c`・`f199_vds_grpc_stream_tls`）が同時に
`tests/standalone_e2e.rs` の "previous snapshot must stay after NACK"（NACK の直後の `body_is("B")`）で落ちた。同じ木は、その後の
個別の 6 回と全体の 4 回、epoll のビルドで通った。**再現していない**（下の原因は、コードの読みからの推定）。

## 原因（読み。再現はしていない）

- 試験の `vds_scenario` は、配信中の `snapshot.toml` を `std::fs::write`（切り詰めてから書く）で書き換えていた。
- 参照制御プレーンの監視（`tools/vds/server/src/main.rs` の監視のタスク。0.5 秒ごとにファイルを読み、内容が変わったら新しい版を配信する）が
  切り詰めと書き込みの間に読むと、空の内容を読む。`load` は空の内容を **有効なスナップショット**（資源 0 件）として返す
  （空の TOML は空のテーブルとして解析でき、`route`・`upstreams` が無いだけ）。`tools/vds/vds_server.py` の `Store.reload` も同じ
  （`tomllib.loads("")` が通り、資源 0 件の版になる。ファイルの `(mtime, size, inode)` が変わったので読み直す）。
- 空の版は配信され、veil は適用する（資源 0 件は有効な版で、基本の設定のルートが `base` を返す）。その後に不正な版（存在しない
  ディレクトリ）が来て NACK されても、NACK の直後の確認は `B` でなく `base` を見る。
- 切り詰めと書き込みの間が止まる（フルビルドの直後のダーティページの書き戻しの抑制等）と、3 つの試験が一緒に当たる。
- 運用でも、人や別のツールがその場でファイルを書き換えれば、同じことが起きる（空や途中までの内容が、解析できれば配信される）。

## 修正

- 参照制御プレーン 2 つ（`tools/vds/server/src/main.rs`・`tools/vds/vds_server.py`）: 配信済みと違う内容は、**同じ内容を 2 回続けて読めたときだけ**
  配信する（`Settle::accept` / `settle_accept`。純粋な関数）。変更の配信は監視の間隔（0.5 秒）の分だけ遅れる。解析エラーのときは前の版を保つ
  （これまでどおり）。解析エラーの出力は、同じ文のとき 1 回だけにした（Python）。
  起動時の最初の読み取りも同じ規則で、待ち受ける前に（Rust は 50ms おきに最長 1 秒、Python は 50ms 空けて 2 回）済ませる。監視に任せると、
  最初の版が出るまでの 0.5 秒の間に版 "" の空の応答を返し、veil がそれを受理して `updates_acked` が 1 つ増えた（`f211_vds_failover_status_metrics_admin`
  が epoll のビルドで落ちて見つかった。原因は読み）。
- 試験: `vds_scenario` の書き換えを、同じディレクトリの一時ファイルに書いて `rename` する `replace_file_atomically` にした
  （Windows で読み手が開いていると `rename` が失敗し得るので、短い待ちで数回やり直す）。制御プレーンの起動前の最初の書き込みはそのまま。
- 単体試験: `tools/vds/server` に `changed_snapshot_is_published_after_two_identical_reads`。`tools/vds` に Python の試験は無い。
- `docs/guide/vds.md`・`docs/guide/ja/vds.md`: ファイルを 2 回続けて同じ内容で読めてから配信すること、ファイルは `rename` で置き換えることを書いた。

## 確認

- 木の中の確認は下の「確認の結果」に書く。
- 元の事象は再現していないので、この修正で直ったかどうかは、同じ試験を繰り返して落ちないことでしか見えない。再発したら、制御プレーンの
  ログ（`snapshot version ... (0 resources)`）の有無で、空の版が配信されたかを最初に見る。

## 確認の結果

aofish（WSL2）で確かめた。

- `cargo test --manifest-path tools/vds/server/Cargo.toml`: 4 件通る（新しい `changed_snapshot_is_published_after_two_identical_reads` を含む）。
  `cargo clippy --manifest-path tools/vds/server/Cargo.toml --all-targets -- -D warnings` は修正の前も後も通る。
- Python の `settle_accept` は手元で呼んで確かめた（空 → 途中 → 完成が 2 回続くまで配信しない）。
- 最初の実装（起動時の読み取りも監視に任せる）は `f211_vds_failover_status_metrics_admin` を epoll のビルドで繰り返し落とした
  （`updates_acked` が 3。修正の前は 6 回通る）。起動時の最初の読み取りを待ち受けの前に済ませる形に直した。
- `cargo test --test standalone_e2e --features full -- vds`（7 件）を 15 回: 15 回通る。`--features full,epoll` を 15 回: 14 回通り、
  1 回 `f211_vds_initial_fetch_wait`（`listener opened before the initial snapshot`）が落ちた。この試験は制御プレーンを起動する前の確認で、
  この修正の経路を通らない。試験は並列で走るので、`free_port` が返した番号を別の試験の制御プレーンが使っていたことによる偽の失敗と読んでいる（未確認。修正の前の木では
  繰り返していない）。
- main の crate: `cargo clippy --all-targets --features full -- -D warnings`・`--no-default-features -- -D warnings` が通る。`cargo fmt --all -- --check` の差分は
  `tests/standalone/privilege_tests.rs` の既知の 1 件だけ。

## 関連

- F-199（参照制御プレーンの試験）・B-456・B-470

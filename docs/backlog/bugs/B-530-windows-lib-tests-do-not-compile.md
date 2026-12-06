# B-530: Windows で単体試験（`cargo test --lib`）がコンパイルできない。通すと、unix の時刻の刻みを前提にした試験が 1 件落ちる

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。72e53b96 の Windows の検証〈aofish〉で見つけた）**

## 事象

- Windows（`--no-default-features --features full-windows`、rustc 1.99.1 の msvc）で `cargo test --lib` が
  `E0599: no method named insert_with_config`（`src/cache/file_cache.rs` の `test_insert_with_config_small_and_zero_limits`）で
  コンパイルできない。`cargo clippy --all-targets` も同じ誤りで止まる。
- `OpenFileCache::insert_with_config` は、呼び出し元（静的配信の高速経路）と同じく `cfg(any(target_os = "linux", target_os = "freebsd"))`
  にしてある。B-495（717c86d0、2026-11-25）で足した試験に cfg が無かった。それから Windows では単体試験が 1 件も動いていない。
- CI（`ci.yml`）は Linux だけで単体試験と clippy を回す。Windows は配布物のクロスビルドと起動の確かめ（`dist.yml`）だけなので、
  試験のターゲットは誰もコンパイルしていなかった。
- コンパイルを通すと、2 件が落ちた（下で足した試験を含めて 1,332 件のうち 1,330 件は通る）。
  - `cache::content_cache::tests::reinsert_same_version_keeps_compressed_cache`（B-496 の試験）: 更新時刻を 1 ns 進めた版を
    「違う版」として入れるが、前の版の圧縮結果（`c1`）が返る。
  - `wasm::metering::tests::an_endless_guest_yields_and_is_cut_by_the_cpu_budget`: 製品の不具合。[B-533](B-533-windows-wasm-epoch-ticker-park-resolution.md)。

## 原因

- `test_insert_with_config_small_and_zero_limits`: 試験だけ cfg を付け忘れた。
- `reinsert_same_version_keeps_compressed_cache`: Windows の `SystemTime` は FILETIME の 100 ns 刻みで、1 ns を足しても同じ時刻になる
  （std は足す `Duration` を 100 ns 単位に切り捨てる）。版が変わらないので、前の圧縮結果を使うのが正しい。試験の前提が unix
  （ナノ秒の刻み）のものだった。NTFS の更新時刻も 100 ns 刻みなので、製品の版の比べ方はこのままでよい。

## 修正

- `test_insert_with_config_small_and_zero_limits` に `insert_with_config` と同じ cfg を付けた。
- どの OS にもある挿入の経路（`get_or_fetch_with_config`。古いエントリを消す `evict_oldest` は `insert_with_config` と同じ）で、
  上限 0 は何も入れない・上限 5 を超えないことを確かめる試験 `test_get_or_fetch_with_config_small_and_zero_limits` を足した。
  Windows・macOS 等でも B-495 の上限の試験が動く。
- `reinsert_same_version_keeps_compressed_cache`: 版を変える刻みを unix は 1 ns、Windows は 100 ns にした。その刻みで時刻が
  変わることも確かめる。

## 確認

72e53b96 に修正（B-530〜B-535 の全部）を当てて確かめた。記録は `docs/artifacts/v0120-backlog/windows-fixes/fv/`・`fv2/`。

- Windows（aofish、Windows 10.0.26300、rustc 1.99.1 の msvc）:
  - `cargo test --lib --no-default-features --features full-windows`: 1,334 件が通る（落ちる 0 件。B-534・B-535 の試験 2 件を含む）。
    `test_get_or_fetch_with_config_small_and_zero_limits`・`reinsert_same_version_keeps_compressed_cache`・
    `an_endless_guest_yields_and_is_cut_by_the_cpu_budget`、HTTP/3 の `test_b526_never_backwards_holds_the_largest_value`・
    `test_b526_h3_session_clock_never_goes_backwards`・`test_b526_session_tickets_use_the_h3_session_clock` も通る。
  - `cargo test --test integration_tests`（同じ feature）: 57 件が通る。
- Linux（WSL2 の clone、72e53b96 に同じ修正）: `cargo fmt --all -- --check` が通る。`cargo test --lib --features full` は 1,556 件、`--features full,epoll` は 1,514 件が通る（落ちる 0 件）。

## 残り

- macOS・OpenBSD・NetBSD でも同じ cfg なので単体試験はコンパイルできなかったはず。この修正の後に、それらで単体試験を回していない。
- Windows の単体試験・clippy を CI に入れるかは決めていない（[B-531](B-531-windows-clippy-warnings.md) も同じ理由で見つからなかった）。

## 関連

- [B-495](B-495-performance-section-default-zero-ofc.md)・[B-496](B-496-content-cache-reinsert-drops-compressed.md)（試験を足したチケット）・
  [B-531](B-531-windows-clippy-warnings.md)・[B-533](B-533-windows-wasm-epoch-ticker-park-resolution.md)

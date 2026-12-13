# B-607: `compression` の feature の無いビルドで、圧縮の単体テスト 5 件が落ちる

**状態: 修正済み（2026-12-13、fix/v0120-startup-sandbox。2026-12-09 起票。B-594 の検証（2026-12-08、aofish）で見つけた。基点の c010abca でも同じ 5 件が落ちる）**

## 事象

- `cargo test --lib --no-default-features --features http2` で 5 件が落ちる（938 passed・5 failed）:
  - `legacy_bin_tests::compression_config_tests` の 3 件
  - `static_response::tests::compression_wins_over_range`
  - `static_response::tests::conditional_requests_use_the_representation_etag`
- どれも圧縮が効くことを前提にした試験で、`#[cfg(feature = "compression")]` が付いていない。`compression` の無いビルドでは
  `CompressionConfig::validate` が `enabled = true` を拒み（`src/config/compression.rs`）、`should_compress` は常に
  圧縮しないと答えるので、期待と合わない。
- CI は単体テストを `--features full`（と各 OS の feature セット）でしか回さないので、見つからなかった。

## 影響

- 試験だけ（製品の動きは正しい: feature が無ければ圧縮の設定を拒む）。feature を絞ったビルドで `cargo test` を回す人
  （パッケージャ・移植の作業）には、退行に見える。

## 案

- 5 件に `#[cfg(feature = "compression")]` を付ける（`compression_config_tests` は、feature に依らない既定値の試験と、
  feature が要る試験に分ける）。
- `compression` の無いビルドで `enabled = true` が拒まれること・`should_compress` が圧縮しないことを確かめる試験を、
  `#[cfg(not(feature = "compression"))]` で 1 つ足す（今は試験が無い）。
- 他にも feature の前提が抜けた試験が無いか、`--no-default-features`・`--no-default-features --features http2`・
  `--no-default-features --features http2,http3` で `cargo test --lib` を回して確かめる（CI に足すかは費用を見て決める。
  足すなら nightly）。

## 関連

- F-350（CI で E2E でない残りの試験ターゲットを回す）・B-585（`--no-default-features` の clippy）

## 起票の記述の訂正（2026-12-13）

- 「`compression` の無いビルドでは `CompressionConfig::validate` が `enabled = true` を拒む」は誤り。`validate` は feature を見ない
  （`src/config/compression.rs` の `validate`）。feature の無いビルドで `enabled = true` を書くと、設定は通り、起動時に
  `warn_if_unbuilt`（`src/config/loaded.rs` の `load_config` から）が
  `compression is enabled in the configuration but this build lacks the `compression` feature; responses are sent uncompressed`
  を出し、`should_compress` は常に `None`（圧縮しない）を返す。5 件が落ちる理由は後者だけ。製品の動き（受け付けて警告し、圧縮しない）は
  文書（`examples/config.toml` の `[compression]`）のとおりで、変えていない。

## 修正（試験だけ）

- `src/legacy_bin_tests.rs` の `compression_config_tests`: 圧縮が効くことを前提にする 3 件（`test_should_compress_text_html`・
  `test_should_compress_json`・`test_should_compress_skips_event_stream_and_huge_bodies`）を、同じモジュールの中の
  `#[cfg(feature = "compression")] mod compression_enabled_tests` へ移した。既定値・圧縮しない側の試験は feature に依らないので残した。
- 同じ所に `#[cfg(not(feature = "compression"))] mod compression_unbuilt_tests` の
  `enabled_compression_is_accepted_but_never_applied` を足した（`enabled = true` を `validate` が受け付け、`should_compress` が
  gzip・br・複数の Accept-Encoding のどれにも `None` を返す）。
- `src/static_response.rs` の `conditional_requests_use_the_representation_etag`・`compression_wins_over_range` に
  `#[cfg(feature = "compression")]` を付けた（`comp()` の助けは他の試験も使うので残る）。
- `cargo test --lib --no-default-features`（`http2` も無い）では、ほかに 28 件が落ちた（基点でも同じ。`compression` とは別の原因）。
  どれも平文のリスナー（`listen_cleartext` など）で設定を組む試験で、`http2` の無いビルドは平文のリスナーを設定の検証で拒む
  （`plaintext listeners need a build with the http2 feature`。製品の制限で、文書に無いことは [B-660](B-660-plaintext-listener-requires-http2-feature.md)）。
  試験の側に `#[cfg(feature = "http2")]` を付けた:
  - 試験ごと: `config::cli::tests` の 2 件、`config::f200_listener_tests` の 1 件、`config::listeners::tests` の 7 件、
    `config::loaded::b516_route_resolution_tests` の 7 件（と、それだけが使う `BASE`・`FALLBACK`・`write_config`・`assert_rejected`。
    `toml_path` は `any(unix, feature = "http2")`、キャッシュの試験は `all(feature = "cache", feature = "http2")`）、
    `config::loaded::b520_route_mtls_ktls_tests` の 1 件（と `secret_extraction`）
  - モジュールごと（中の試験が全部当たる）: `config::loaded` の `b516_upstream_group_tests`・`f259_reload_tests`、
    `config` の `shipped_config_tests`、`config::validate` の `b422_tests`・`b516_tests`・`b550_tests`・`sandbox_namespace_tests`
  - 今の動きを確かめる `#[cfg(not(feature = "http2"))]` の `config::listeners::tests::plaintext_listeners_need_the_http2_feature` を足した。
- `docs/dev/workflow-and-testing.md` の「ビルド・テスト」に、feature に依る単体テストの `cfg` と、3 つのコマンドを足した。

## 確認

aofish（WSL2 Ubuntu）、2026-12-13。どれも `cargo test --lib`。

| feature | 修正前 | 修正後（この木） | かかった時間（修正後。依存をビルド済みの target、ビルド + 実行） |
|---|---|---|---|
| `--no-default-features --features http2` | 937 passed・5 failed（基点 59064655 で実行。起票の 5 件） | 942 passed・0 failed | 15 秒（ビルド 12.8 秒・実行 2.6 秒） |
| `--no-default-features --features http2,http3` | （基点では回していない） | 1025 passed・0 failed | 20 秒（ビルド 18.7 秒・実行 2.6 秒） |
| `--no-default-features` | 746 passed・28 failed（圧縮の 5 件を直した木で実行。28 件は平文のリスナーの試験で、この修正では触っていないので基点でも落ちる。基点はこれに圧縮の 5 件を足した 33 件と見られるが、基点では回していない） | 747 passed・0 failed（平文のリスナーの試験は `http2` の `cfg` で外れ、`config::listeners::tests::plaintext_listeners_need_the_http2_feature` と `legacy_bin_tests::compression_unbuilt_tests::enabled_compression_is_accepted_but_never_applied` が走る） | 11 秒（ビルド 9.4 秒・実行 1.6 秒） |

- `cargo clippy --all-targets --no-default-features -- -D warnings`（`cfg` を付けたことで使われなくなる助けが無いか）と
  `--features full` も通った（`--no-default-features` の 1 回目は、`cfg` を付けた試験だけが使う `config::listeners::tests` の
  定数 `ARENA` が dead code で落ちた。同じ `cfg` を付けて通った）。`cargo fmt --all -- --check` も通った。
- `--features full` では、移した 5 件はそのまま走る（`cargo test --lib --features full -- legacy_bin_tests:: static_response:: …` で通った）。
- CI には足していない（持ち主への提案: 単体テストだけなので、3 つで 1 分ほど〈依存のビルドを除く〉。nightly か、`--features full` の
  単体テストのジョブの後に足す）。
- 2 回目の見直し（2026-12-13）: `http2` の無い 1 つの feature だけのビルドで組めない試験に、同じく `http2` の `cfg` を足した:
  `config::loaded::b185_reload_tests`（`all(feature = "cache", feature = "http2")`）、`legacy_bin_tests` の
  `b409_startup_test_runs_wasm_module_startup`（`wasm`）、`acme_challenge_listener_conflicts`（`acme`）、`config::validate::b383_tests`
  （`wasm`。`--features wasm` で回して見つけた）。aofish で `cargo test --lib --no-default-features --features` の `http2`（943 passed）・
  `http2,http3`（1026 passed）・`cache`（851 passed）・`acme`（768 passed）が通り、`wasm` は `b383_tests` の 1 件が平文のリスナーの
  誤りで落ちた（994 passed・1 failed）ので `cfg` を足して回し直した。

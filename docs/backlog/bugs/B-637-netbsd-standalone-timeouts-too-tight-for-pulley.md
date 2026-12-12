# B-637: NetBSD の自己完結型 E2E で、Wasm の試験の待ちが足りずに落ちる・遅い VM で数件が不安定

**状態: 修正済み（2026-12-09、fix/v0120-bsd-tests）**

（2026-12-09 起票。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。試験の側）

## 事象

NetBSD 10.1 のゲスト（Wasm は常に Pulley。読み込みが遅い）で、自己完結型 E2E の 98 件のうち:

- **毎回落ちる**: `protocol_parity_tests::f313_wasm_trailer_phases_on_http2_and_http3`（単独でも 2 回とも。約 31 秒）。
  `tests/standalone/parity.rs` の `spawn_config` が平文のポートが開くのを 30 秒しか待たない。
- **ときどき落ちる**: `f260_multiple_listeners_in_one_process`（起動のログの行 `listener "redirect"` が、ポートが開いた後に
  出る競合に見える。未確認）、`blocked_ips_apply_to_http3_and_l4`。
- **機械が混んでいるときだけ落ちる**（単独では通る）: `l4_shutdown_tests::b518_*` の 2 件、`b487_*` の 3 件、
  `http3_group_tests::b524_http3_graceful_shutdown_keeps_requests_on_other_workers`、
  `f271_wasm_respond_body_phase_reuse_and_data_files`。

製品の誤りの証拠は無い（単独で通る・ログに異常が無い）。FreeBSD・OpenBSD は 2 回とも全部通った。

## 影響

- NetBSD の検証のたびに、偽の失敗を単独で回し直して確かめる手間が掛かる。本物の退行が紛れる。

## 案

- `spawn_config` の待ちを、Wasm を読むルートのある構成では長くする（NetBSD・Pulley で 120 秒など。B-58・B-110 と同じ扱い）。
- `f260` は、ログの行を待つ形にする（ポートが開いたことだけで先へ進まない）。
- 混んだ機械での不安定は、検証の手順（`tools/qemu/`）で、E2E の間はゲストの中のビルドを走らせないことを書く。

## 原因

- `f313`: `tests/standalone/parity.rs` の `spawn_config` は平文のポートを固定の 30 秒しか待たなかった。f313 は gRPC の
  トレーラのフィルタ（`tests/fixtures/wasm/grpc_trailer_filter.wasm`）を読み、NetBSD は常に Pulley なので読み込みに 30 秒を
  超える。落ちた所は `spawn_config` の待ちの `assert!`（`netbsd-x86_64/23-detail.log`: `panicked at tests/standalone/parity.rs:80:5`・
  `finished in 31.07s`。ログは Pulley の警告の後に何も無く、veil は読み込みの途中だった）。ほかの Proxy-Wasm を読む
  試験（`f271`・`f329`・`wasm_on_log_tests`）は既に `WASM_STARTUP`（120 秒）で待っていた。
- `f260`: ログの行の読み方の誤り。[B-638](B-638-f260-reads-listener-log-lines-once.md) に分けた。
- `blocked_ips_apply_to_http3_and_l4` と「混んだ機械でだけ落ちる」試験: 単独では通る（`23-detail.log` でも 13.96 秒で通った）。
  ゲストの中で E2E とビルドを並べた負荷によるもので、試験・製品の誤りの証拠は無い。

## 修正

- `spawn_config` の待ちを、`wasm` の feature のある構成では `WASM_STARTUP`（120 秒）にした（`STARTUP`）。ポートが開いた所で
  待ちは終わるので、速い機械では遅くならない。`wasm` の無い構成は 30 秒のまま。
- ほかの補助の固定の期限を見直した: 自己完結型 E2E で Proxy-Wasm を読んで起動する試験の最初のポートの待ちは、どれも既に
  `WASM_STARTUP`（`f271`・`f329`・`wasm_on_log_tests::run`・`standalone_e2e.rs` の `WASM_STARTUP` の 2 か所）。30 秒の固定の
  待ち（`privilege_tests`・`l4_shutdown_tests`・`static_root_reload_tests`・`http3_group_tests`・`b192`・`b232`）は Proxy-Wasm を
  読まない。`b383_wasm_filter_added_by_reload_runs` はリロードで小さな WAT のフィルタを足して 10 秒待つ（`wait_until`）。
  NetBSD の以前の 2 回とも通っていたので変えていない。
- 混んだ機械での不安定は、検証の手順で E2E の間にゲストの中で別のビルドを走らせない（下の「確認」はそうした）。
- `docs/dev/workflow-and-testing.md` に、起動の待ちはポートが開いたら終わる待ちにして期限を長めに取ることを書いた。

## 確認

（2026-12-09。記録は `docs/artifacts/v0120-backlog/other-os/round2/`）

- 修正の前: NetBSD 10.1 で `f313_wasm_trailer_phases_on_http2_and_http3` が単独でも 2 回とも `spawn_config` の待ちで失敗
  （`other-os/netbsd-x86_64/23-detail.log`: `panicked at tests/standalone/parity.rs:80:5`・`finished in 31.07s`）。
- 修正の後:
  - NetBSD 10.1: `cargo test --test standalone_e2e --no-default-features --features full-netbsd -- f313_ f260_` を 5 回続けて
    走らせ、5 回とも f313・f260 が通った（各回 14.8〜20.9 秒。`round2/netbsd/r2-sa-1.log`〜`r2-sa-5.log`。E2E の間、ゲストの中で
    ほかのビルドは走らせていない）。
  - この 5 回は全体で 21 秒以内に終わっていて、Wasm の読み込みはどの回も 30 秒に届いていない（以前の 31 秒はホストの
    混み方の差もある）。期限を 120 秒にしたことが効いたことまでは、この回では示せていない（ポートが開いた所で待ちは
    終わるので、遅い回だけが救われる）。
  - Linux（aofish）: `-- f260_ f313_` が io_uring・epoll の両方で通った（最終の木。aofish の `~/vv/w4/bsdt-logs/r3/`）。

## 関連

- B-58・B-110（Pulley の遅さと待ち）・B-571（OS ごとの受理の数）・`tools/qemu/README.md`

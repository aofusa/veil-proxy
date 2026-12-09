# B-637: NetBSD の自己完結型 E2E で、Wasm の試験の待ちが足りずに落ちる・遅い VM で数件が不安定

**状態: 未着手（2026-12-09。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。試験の側）**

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

## 関連

- B-58・B-110（Pulley の遅さと待ち）・B-571（OS ごとの受理の数）・`tools/qemu/README.md`

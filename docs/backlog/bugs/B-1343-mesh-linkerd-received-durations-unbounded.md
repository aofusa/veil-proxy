# B-1343: メッシュ（Linkerd）: 制御プレーンから受けた期限に上限が無い

**状態: 完了（2026-12-28。F-431 の U5-6。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P4（バグ）。

- 場所・領域: メッシュ

## 事実

`dur()` に上限が無く、極端な値（`i64::MAX` 秒）で時刻の加算が溢れ得た。コードの読みでは、再試行の `per_try_timeout` が `crate::runtime::timeout` から `Sleep::new`（`now + duration`）へ行き、溢れると panic する道だった（落とす再現はしていない）。相手は mTLS の制御プレーン。

## 直し

`src/mesh/linkerd/discovery.rs` の `dur()` は、1 年（`MAX_DURATION`）を超える値を切って警告する。

試験: `f431_u5c_a_duration_is_cut_at_one_year`・`f431_u5c_the_translated_policy_holds_the_cut_durations`（`src/mesh/linkerd/visibility_tests.rs`）。

ランタイムと Istio の側の同じ形は B-1344。

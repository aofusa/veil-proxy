# B-1344: 極端な長さで、時刻の計算が溢れて panic し得る残りの所

**状態: 未着手（2026-12-28 起票）**。起票 2026-12-28。優先度 P4（安全性）。

- 場所・領域: ランタイム・メッシュ

## 事実

（U5-6 の担当と R-m30。コードの読みだけ・未実証）

1. `Sleep::new`（`src/runtime/uring/timer.rs`・`src/runtime/reactor/timer.rs`）の `now + duration`。根で、飽和させればどの呼び手も落ちない（速い道の費用は同じ。std の加算も中で `checked_add`）。
2. Istio の側の `src/mesh/xds/translate.rs` の `dur`（上限なし。再試行の `per_try_timeout` が同じ道へ行く）。
3. `src/mesh/linkerd/identity.rs` の、`valid_until` が極端に大きい時の `left * 7`。
4. `src/mesh/linkerd/env.rs` の `duration`（`n * 60`・`n * 3600` に溢れの確かめが無い。値は注入器の環境変数で、利用者の注釈から来るものを含む）。

1〜3 の相手は mTLS の制御プレーン（利用者の設定からは、検証で届かない長さ）。Linkerd の `dur` は B-1343 で済み。

## 直しの向き

`Sleep::new` の加算を飽和させる。Istio の `dur` に上限を付ける。`left * 7` と `env.rs` の掛け算は溢れを確かめる。小さい 1 単位。

## 優先度の理由

極端な値でしか起こらず、相手は mTLS の制御プレーン = 堅牢化なので P4。安全性の分類なので v0.12.0。

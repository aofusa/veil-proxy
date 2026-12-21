# B-698: サーキットブレーカーの `success_threshold` が `half_open_probes` より多いと、開いたブレーカーが閉じない

**状態: 修正済み（2026-12-20。W17a の 4 段目。B-651 の作業で、担当がコードを読んで見つけた）**

**優先度: P3**

## 事象

- HalfOpen のサーキットブレーカーは `half_open_probes` 個のプローブだけを許し、記録された成功が `success_threshold` に達すると
  Closed へ戻る（`src/resilience.rs`）。成功の数は許したプローブの数を超えられないので、`success_threshold > half_open_probes`
  （または `half_open_probes = 0`）の設定では、一度開いたブレーカーは閉じられない。
- 設定の検査はこの組み合わせを見ていなかった。v0.11.0（B-651 の前）は HalfOpen のままそのサーバが二度と選ばれない。
  B-651 の HalfOpen の時計の後は、W17a の 2〜4 段目の形（時計が切れたら Open へ戻す）では Open と HalfOpen を繰り返して戻らず、
  5 段目の形（HalfOpen のまま新しいプローブを配り、成功の数を残す）では、閉じるまで `open_duration_secs` の待ちを余計に重ねる
  （プローブ 0 は待ちごとに 1 つ）。どちらでも、値の意味（1 回分のプローブの成功で閉じる）に合わない。

## 修正

- 設定の検査（`validate_config`〈`src/config/validate.rs`〉。起動・リロード〈SIGHUP・管理 API・VDS〉・`veil -t` が通る）で、
  `enabled = true` のグループの `half_open_probes = 0`・`success_threshold > half_open_probes` を誤りにする。黙って直さない
  （利用者の判断。2026-12-20）。メッセージ（英語）: `Upstream '<名前>': circuit_breaker.success_threshold (<値>) must be at most
  circuit_breaker.half_open_probes (<値>), and half_open_probes must be at least 1 (otherwise one round of probes cannot close
  an open breaker)`（4 段目は `(otherwise an open breaker can never close)`。5 段目の時計の形では閉じ得るので直した）。
- 無効なブレーカー（`enabled = false`）の値は見ない（効かない設定を誤りにしない）。
- 利用者の文書（`docs/guide/load-balancing.md`・日本語版の Configuration Options の表の後）と設定の例（`examples/config.toml`）に
  書いた。

## 振る舞いの変化

- 以前は読み込めた設定（`enabled = true` で `success_threshold > half_open_probes`、または `half_open_probes = 0`）が、起動・
  リロード・`veil -t` で誤りになる。リロードは拒まれて前の設定のまま動く（ほかの設定の誤りと同じ）。F-339 の表に書いた。

## 確認

- この票の自己完結型 E2E は Unix だけ（`#[cfg(unix)]`。リロードを SIGHUP で確かめる）。設定の検査そのものは単体
  `b698_tests::breaker_that_one_round_of_probes_cannot_close_is_refused`（`src/config/validate.rs`。5 段目で足した）が全部の
  OS で確かめる（誤りの 2 つ・正しい 3 つ〈プローブ 3・成功 1 を含む〉）。
- 自己完結型 E2E `b698_breaker_that_can_never_close_is_refused`（`tests/standalone/route_preview_tests.rs`）: 2 つの誤りの設定
  （プローブ 1・成功 2、プローブ 0・成功 0）で `veil -t` が終了コード 1 と理由を出し、起動も終了コード 1 で `Config load error` の行に
  理由を出す。正しい設定（プローブ 2・成功 2、無効なブレーカーのプローブ 1・成功 5）は `veil -t` が通る。動いている veil を誤りの
  設定にして SIGHUP するとリロードが拒まれて前の応答のまま、その後の正しい設定のリロードは通る。
- W17a の検証（全体の試験・20 回・計測・戻し）は B-627 の票の「W17a の検証（共通）」。

## 関連

- B-651（HalfOpen のプローブの返しと時計）

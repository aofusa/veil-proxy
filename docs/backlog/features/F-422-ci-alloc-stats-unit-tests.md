# F-422: 確保の回数を縛る単体（`alloc-stats`）を CI で回す

**状態: nightly にジョブを足した（2026-12-24、ci/v0120-ci-bundle-f422-f423-b953。1 スレッドの実行の確かめは枝の nightly で）**。優先度 P3（試験・CI）。

## 事実

確保の回数を縛る単体（`alloc-stats` の feature を足した時だけ働く断言。F-202 のハンドラの経路・B-936・B-948 の静的配信など）が、CI のどの組でも走らない（`.github` に `alloc-stats` が無い）。ホットパスの「確保を足さない」規則の退行を、手で流した時しか見つけられない。

## 案

nightly（`container-security-nightly.yml`）に `cargo test --lib --features full,alloc-stats` の段（確保の単体に絞るか、lib の全部）を足す。先に、いま在る `alloc-stats` の単体の一覧と所要を数える。

## 併せて

B-948 の独立の見直しの小さい物 4。

## `alloc-stats` の単体の一覧（2026-12-24）

`alloc-stats` を足した時だけコンパイルされる試験・断言。`crates/` には無い。F-202 のハンドラの経路の断言は、今は無い
（`src/metrics.rs` はゲージだけで、試験は無い）。

| 所 | 中身 | 数え方 |
|---|---|---|
| `src/alloc_stats.rs` の `tests`（3 件） | 数えの増減・`reset`・`live_bytes` | プロセス全体（`snapshot`）。`TEST_LOCK` はこの 3 件の間だけ直列にする |
| `src/proxy/h2/static_tests.rs` の `b948_h2_*` | 兄弟を返す時の確保の差の上限 | スレッドごと（`allocs_here`） |
| `src/http3_server/request_task.rs` の `b948_h3_*` | 同上 | スレッドごと（`allocs_here`） |

確保の断言は、offload の回数が基準と同じ時だけ働く（違う実行では黙って比べない）。

## ジョブ（2026-12-24）

`container-security-nightly.yml` の `unit (alloc-stats)`。lib の全部（2,174 件）を `full,alloc-stats` で、`--test-threads=1` で回す。

- 名前で絞らない: 後から足した確保の断言も拾う。
- 1 スレッド: 並べて回すと揺れる（下の表）。
- キャッシュは `ci.yml` の `test` のジョブのものを読むだけ（`shared-key: test`・`save-if: false`。Actions のキャッシュは
  確かめた時点で約 11.6 GB で上限の 10 GB を超えている）。`alloc-stats` は veil 本体だけの feature で、依存は同じ物が使える。
- 権限は workflow の読み取りだけ。`timeout-minutes: 60`。

## 確かめ

| dev-check | 内容 | 結果 |
|---|---|---|
| 51493216478 | `test-lib`・`full,alloc-stats`・filter なし（並べて実行） | 失敗。2170 passed・3 failed・1 ignored、35.5 秒 |
| 51493221089 | `b948_h2_…_same_job`・`b948_h3_…_same_job`・`alloc_stats::tests::` を `repeat=5` | 成功（5 件を 5 回） |
| 51492815512 | 別の枝 7d8cfb87（p23 + B-934。親の実行）で filter なし | 失敗（2,177 件中 2 件） |

並べて実行して落ちた試験:

- `alloc_stats::tests::live_bytes_return_after_free`（`src/alloc_stats.rs:255`・`:256`）: プロセス全体の数えに、ほかの試験の確保・解放が混ざる。
- `alloc_stats::tests::reset_zeroes_all_counters`（`:227`）: 上の失敗で `TEST_LOCK` が毒になった巻き添え（`PoisonError`）。
- `proxy::h2::static_tests::b948_h2_siblings_are_looked_up_in_the_same_job`（`static_tests.rs:324`、`app.js: 20 more`）:
  確保の数えはスレッドごと（`allocs_here`）なので、ほかのスレッドの確保そのものは混ざらない。原因は未確認（プロセスで共有する
  状態がほかの試験で変わることが考えられる）。1 スレッドでも出るかは、nightly で見る。

試験の側は `src/` なので、この票では直していない。

枝の nightly（51493670626）では、足した job が B-960（別の単体が立てるプロセスに 1 つの旗）で赤だった。B-960 の直しと同じ統合で入れた。

## 確かめていないこと

`--test-threads=1` で lib の全部が通ることと所要（dev-check にこの引数の入力が無い。枝の nightly のジョブで見る）。

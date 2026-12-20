# B-658: gRPC の VDS の TLS の準備に失敗すると、起動が `initial_fetch_timeout_ms` いっぱい待ってから「期限切れ」で始まる

**状態: 修正済み（2026-12-13 起票。B-597 の修正〈fix/v0120-startup-sandbox〉で、最初のスナップショットの待ちの出口を確かめていて見つけた。2026-12-20 に案の両方で直した。下の「修正」）**

## 事象

- `[vds] transport = "rest"` は、TLS の準備（CA・クライアント証明書・鍵の読み込み）を main がスレッドを作る前に行い、失敗すると
  `[VDS] TLS setup failed: …` を `error!` で出して、待たずに起動を続ける（`src/vds.rs` の `spawn_if_enabled`、`HttpClient::new` の失敗）。
- `transport = "grpc"`（既定）は、同じ準備を VDS のスレッドの中で行う（`src/vds_grpc.rs` の `run_async`、`connector`）。失敗すると
  `warn!` を出してスレッドが終わるが、main は `initial_fetch_timeout_ms` が過ぎるまで待ち、その後に
  `[VDS] no snapshot within initial_fetch_timeout_ms (… ms); starting with the file configuration` を出して起動する。
  VDS のスレッドが panic で終わったときも同じ（期限まで待つ）。
- どちらも VDS はその後動かない（作り直さない）。

## 影響

- 設定の誤り（鍵のパスの誤り等）で、gRPC だけ起動が最大 `initial_fetch_timeout_ms` 遅れ、最後の警告は原因（TLS の準備の失敗）ではなく
  期限切れを示す。ログの水準も REST（error）と gRPC（warn）で違う。

## 案

- gRPC も、TLS の準備（`connector`）を main がスレッドを作る前に行い、失敗したら REST と同じく `error!` を出して待たずに起動する
  （準備は起動のコールドパスで、制御プレーンのスレッドの外へ出しても要求の経路には載らない）。
- または、VDS のスレッドが終わったら待ちを抜ける（`InitialSnapshot` に「VDS が止まった」を足す）。
- 試験: 存在しない `client_key` で gRPC の VDS を `initial_fetch_timeout_ms = 60000` で起動し、すぐに待ち受けが開くこと。

## 関連

- B-597（最初のスナップショットの待ちの出口）・F-211

## 修正（2026-12-20）

- gRPC も TLS の準備（`vds_grpc::connector`。CA・クライアント証明書・鍵を読む）を、REST と同じく `vds::spawn_if_enabled` の中で
  main が VDS のスレッドを作る前に行う。制御プレーンの URL のどれかが `https://` のときだけ（前と同じ）。失敗したら
  `error!("[VDS] TLS setup failed: …")` を出して `NotWaited`（待たずにファイルの設定で起動を続ける。REST と同じ）。準備した
  コネクタは `vds_grpc::run`・`run_async` へ渡す（`run_async` の始めの準備は消した）。
- 準備を行うスレッドと身元: main で、ファイルの手伝いのスレッド（`FileHelper::spawn`。降格先の身元のやり取り）と名前解決の
  スレッド（`ctrl_http::start_resolver`）を作った後、VDS のスレッドを作る前。降格とサンドボックス（Landlock の各スレッド
  を含む）の前なので、起動の身元で読む。REST の `HttpClient::new` と同じ所・同じ身元で、前の gRPC（VDS のスレッドの
  始め。降格の前に作られるので起動の身元。`initial_fetch_timeout_ms = 0` では main の降格と競い、どちらの身元か決まら
  なかった）より悪くない。読むのは運用者が `[vds]` に書いたファイルだけで、スナップショットは指せない。
- 待ちの間に VDS のスレッドが終わったら、待ちを抜ける: `InitialSnapshot::ThreadStopped { panicked }` を足した。VDS の
  スレッドは `vds::spawn_vds_thread` で作り、本体の始めに作る `ThreadEndNotice` が、本体が返っても panic で巻き戻っても
  `Drop` で待ちの状態（`INITIAL`。`applied`・`thread_ended` を持つ）へ知らせる。待ちは停止の要求（B-597。いちばん先）・
  適用（`Applied`。適用してから終わったスレッドも）・スレッドの終わり（`ThreadStopped`）・期限切れの順に見る。終わりは
  `error!` で原因（panic か、ログに出した理由か）を出してファイルの設定で始める。スレッドを作るたびに世代を進めるので、
  同じプロセスの前の起動（ライブラリ）のスレッドの終わりを後の起動の待ちが数えない。`InitialSnapshot::Failed`（手伝いの
  スレッドが身元になれない）は変わらない（スレッドを作る前に返る）。
- 試験:
  - 単体 `vds::tests::initial_wait_ends_when_the_vds_thread_stops`: `spawn_vds_thread_on` で作ったスレッドが panic・return
    すると、待ち（期限 30 秒）がすぐに `ThreadStopped { panicked }` で抜ける。適用してから終わったら `Applied`、停止の
    要求が先、前の世代のスレッドの終わりは数えない。
  - 自己完結型 E2E `b658_vds_tls_setup_failure_does_not_wait`（vds。gRPC・REST）: 在る `client_cert` と無い `client_key`、
    `initial_fetch_timeout_ms = 60000` で、待ち受けが 20 秒以内に開き、ログに `[VDS] TLS setup failed` と鍵のパスがあり、
    待ち（`waiting up to`・`no snapshot within`）が無い。

## 結果（2026-12-20）

- 確かめた環境: aofish（WSL2 6.6、Landlock・kernel の tls ULP あり）。`cargo` は共有のロックと時間の上限の中で、
  `CARGO_INCREMENTAL=0`。単体・E2E は `VEIL_E2E_REQUIRE_LANDLOCK=1`（E2E は `VEIL_E2E_REQUIRE_KTLS=1` も）で、飛ばした試験は
  無い（出力に `skipped`・`landlock unavailable` が無い）。
- fmt は差分なし。clippy `--all-targets -D warnings`（full・full,epoll・`--no-default-features`・full,api）と rustdoc
  `-D warnings`（`--no-default-features --features full,api`）は通った。3 つの差分（リロード〈B-622・B-696〉・B-682・B-658）は
  それぞれ 5ffb6a0f に単独で当てて clippy（full・`--no-default-features`）が通り、どの順で当てても同じ木になる。
- 単体の全体: full 1705・full,epoll 1659・full,api 1875 件がすべて通った。変えた・新しい単体試験 8 件
  （下の試験と B-185・B-682・B-658 の分）を 3 つの構成でそれぞれ 20 回: 20/20。
- 自己完結型 E2E `b658_vds_tls_setup_failure_does_not_wait` は io_uring・epoll の両方で、組の 1 回と 20 回の繰り返しで
  通った。
- 直したものを戻して確かめた:
  - 5ffb6a0f に試験だけを足した木: `b658_vds_tls_setup_failure_does_not_wait` が「grpc: 20 秒以内に待ち受けが開かな
    かった（最初のスナップショットを待った）」で落ちた（REST は前から待たない）。
  - `ThreadEndNotice` が何も知らせない: 単体試験 `initial_wait_ends_when_the_vds_thread_stops` が 30 秒の期限の後
    `TimedOut`（望みは `ThreadStopped { panicked: true }`）で落ちた。
- `InitialSnapshot` の新しい型（`ThreadStopped`）の利用者への影響: `InitialSnapshot` と `spawn_if_enabled` は
  `veil::vds`（feature `vds`）にあり、モジュールは `#[doc(hidden)]`（文書にした API ではない）。列挙は
  `#[non_exhaustive]` ではない。v0.11.0 の `spawn_if_enabled` は `()` を返し、`InitialSnapshot` は無かった（B-597 で
  この版に足した）ので、公開した版の利用者の `match` は壊れない。F-339 の表には足さない。

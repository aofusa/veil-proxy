# B-545: 自己完結型 E2E が、まれに別の試験とポートを取り合って落ちる（`free_port` の番号がエフェメラルの範囲にある）

**状態: 修正済み（2026-12-06、fix/v0120-startup-config）**

## 事象

`cargo test --test standalone_e2e` で、毎回別の試験が、単独では再現せずに落ちる。

- この機械: `f271_...` が 1 回、veil のログに `Bind error ... Address already in use`。
- 16 CPU の検証機（約 50 回の全体の実行）: `f211_vds_failover_status_metrics_admin`（2 つ目のコントロールプレーンのポートが接続のリセットを返す）、
  `b210_expect_continue_waits_for_route_body_limit`（`wait_for_port` が通った後の接続が拒否された）、
  `b189_wasm_body_phase_sends_100_continue_for_chunked`。15〜25 回の実行に 1 件ほど。

## 原因

`tests/standalone/mod.rs::free_port` は `bind(0)` でカーネルに番号を選ばせ、UDP も確かめて、両方のソケットを閉じてから番号を返していた。
試験対象のプロセスが bind するまでの間、その番号は空きに戻っており、しかもエフェメラルの範囲（Linux の既定 32768-60999。この機械で
`/proc/sys/net/ipv4/ip_local_port_range` を読んで確認）にある。並列に走る約 100 本の試験が張る外向きの接続と `bind(0)` が同じ番号を
受け取ることがあり、接続のローカルポートになった番号へは listen できない。`GIVEN` が防いでいたのは同じプロセス内の二重の払い出しだけ。
（この分析は調べて確かめたのではなく、コードと範囲の設定を読んで裏付けた。実機の取りこぼしを 1 件ずつ再現してはいない。）

## 修正

`free_port` を、エフェメラルの範囲より下の 20000 以上から探す方式にした（`tests/standalone/mod.rs`）。上限は 32000 と、Linux では実行時に
読む `ip_local_port_range` の下限のうち小さい方（BSD・macOS・Windows の 49152 以上より下でもある）。候補が 2000 に満たなければ従来の
`bind(0)` へ戻る。起点はプロセス番号から決め、プロセス共有のカーソル（`AtomicU32`）で進める。候補は 127.0.0.1 の TCP と UDP の両方で
bind できて、このプロセスで払い出していないものだけを採る（Windows の UDP の予約範囲は bind の失敗で読み飛ばす）。範囲を使い切ると
panic する。署名と保証（TCP・UDP とも空き、同じプロセスで二重に返さない）は変えていない。`Ports::alloc` は `free_port` を通る。
単体試験 `b545_free_port_is_distinct_and_outside_ephemeral_range`（500 回で 500 個が互いに異なり範囲内）を足した。

他の `bind(0)` を調べた結果:

- 受け口を持ち続ける試験内の待ち受け（上流のスタブ・エコー等。`standalone/*`・`common/mod.rs`・`e2e_tests`）は競合しないので、そのまま。
- クライアント側の `Endpoint::client("127.0.0.1:0")`・`UdpSocket::bind("127.0.0.1:0")` はポートを渡さないので、そのまま。
- `tests/integration_tests.rs` の `b115_shutdown_signals`（別の試験バイナリ。`bind(0)` で選んで子プロセスへ渡す）は同じ形だが、
  起動に失敗したときの再試行（5 回）があるので、今回は手を入れていない。h2c 用の `free_port`（同ファイル）には再試行が無い。
  この 2 点は別のバイナリで、報告された失敗は standalone_e2e だけなので範囲外とした。
- `tests/api/library_e2e.sh` の Python の補助は指示により触らない。

## 確認

- この端末（4 CPU。別の作業のビルドが同時に走っていた）で、この変更を含む作業ツリーの `cargo clippy --all-targets`（`full`・`full,epoll`）が
  通った（試験のクレートを含めてコンパイルできる）。
- 同じ作業ツリーで自己完結型 E2E の全体を 4 回回した（[B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md) の
  確かめの中。`--features full` と `full,epoll` を 2 回ずつ）: 4 回とも 109 件が通った（単体試験
  `b545_free_port_is_distinct_and_outside_ephemeral_range` を含む）。ポートの取り合いの失敗は出ていない。
- 16 CPU の検証機（WSL2）で、この変更を含む版（dfac614e）の自己完結型 E2E を 20 回（`--features full` と `full,epoll` を 10 回ずつ）
  繰り返した: 20 回とも 109 件が通り、失敗は 0 件（変更の前は、同じ機械の 16 回の繰り返しで 1 件、約 50 回で 3 件）。

## 残り

- 他の OS では実行していない（Windows・BSD は読み飛ばしの論理を読んだだけ）。

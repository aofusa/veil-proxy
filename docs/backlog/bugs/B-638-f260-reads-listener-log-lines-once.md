# B-638: 自己完結型 E2E `f260_multiple_listeners_in_one_process` が、起動のログの行をポートが開いた直後に 1 度だけ読んで落ちる

**状態: 修正済み（2026-12-09、fix/v0120-bsd-tests）**

（2026-12-09 起票。BSD x86_64 の検証〈コミット 2d8701c7〉の NetBSD で 2 回に 1 回・単独で 1 回落ち、第 11 波の aofish の検証
〈Linux の io_uring・混んだ機械〉でも 6 回に 1 回落ちた。[B-637](B-637-netbsd-standalone-timeouts-too-tight-for-pulley.md) から分けた。試験の側）

## 事象

- `tests/standalone_e2e.rs` の `f260_multiple_listeners_in_one_process` は、5 つのリスナーのポートが開くのを待ったあと、
  起動のログ（`veil.log()`）に `listener "<名前>"` の行が 5 つともあることを **1 度だけ** 読んで確かめていた。
- NetBSD 10.1 のゲストで落ちた回のログは、5 つのポートが全部開いた時点で 1 行（`RLIMIT_NOFILE: ...`）しか無かった
  （`docs/artifacts/v0120-backlog/other-os/netbsd-x86_64/05-standalone-1.log`・`21-rerun-alone.log`・`23-detail.log`。
  `plain: 2026-12-09 03:54:33.561+00 ... RLIMIT_NOFILE: soft limit already at hard limit (3404)` で終わる）。

## 原因

試験の読み方の誤り（製品の不具合ではない）。

- veil は待ち受けを全部 bind・listen してから（`src/entry.rs` の「INET のリスナーの bind（B-507）」。ここでポートに接続
  できるようになる）、特権の降格・サンドボックスなどを経て、ワーカーを起こすときに `listener_workers::spawn_tcp_listener` が
  `info!("{}", spec.describe(workers))` で `listener "<名前>" ...` の行を積む。ポートが開くのは行を積むより前。
- ログは ftlog の非同期のロガーで、行はロガーのスレッドが後から書き出す（データプレーンでログを同期で書かない。設計どおり）。
  機械が混んでいるとロガーのスレッドが遅れ、ポートが開いた時点でファイルにまだ無い。
- 接続はリスナーのバックログで待つので、ワーカーが起きる前に開いたポートへ繋いでも要求は失われない（同じ試験の後の要求は
  通っていた）。起動の順序もログの非同期も製品の契約どおり。

## 修正

- `f260_multiple_listeners_in_one_process`: 各リスナーの行を `wait_until(Duration::from_secs(20), ..)` で待つ（行が出た所で
  待ちは終わるので、速い機械では遅くならない）。
- `docs/dev/workflow-and-testing.md` に、起動のログの行は `wait_until` で待つことを書いた。

## 確認

（2026-12-09。記録は `docs/artifacts/v0120-backlog/other-os/round2/`・aofish の `~/vv/w4/bsdt-logs/r2/`）

- 修正の前: NetBSD 10.1 で 2 回の全体の実行のうち 1 回と単独の 1 回で失敗（`other-os/netbsd-x86_64/05-standalone-1.log`・
  `21-rerun-alone.log`・`23-detail.log`。ログは `RLIMIT_NOFILE` の 1 行だけ）。第 11 波の aofish（io_uring）で 6 回に 1 回。
- 修正の後:
  - NetBSD 10.1: 5 回続けて通った（`round2/netbsd/r2-sa-1.log`〜`r2-sa-5.log`）。
  - Linux（aofish）: `--exact f260_multiple_listeners_in_one_process` を io_uring（`--features full`）で 20 回・epoll
    （`--features full,epoll`）で 20 回、ほかに `-- f260_ f313_` を各 1 回: io_uring 21/21・epoll 21/21 が通った。

## 残り

- 同じ「ポートが開いた後に起動のログを 1 度だけ読む」形が他に 4 か所ある（`tests/standalone_e2e.rs` の VDS の
  `initial_fetch_timeout_ms`、`tests/standalone/admin_reload_tests.rs` の `TLS certificate reload on SIGHUP enabled`、
  `tests/standalone/protocol_parity_tests.rs` の `Landlock filesystem restrictions applied`、`tests/standalone/privilege_tests.rs` の
  `Security restrictions applied successfully`）。どれも読む前に秒単位の操作（要求・リロードの待ち）を挟むので、まだ落ちたことは
  無い。直していない（落ちたら同じ形で直す）。

## 関連

- [B-637](B-637-netbsd-standalone-timeouts-too-tight-for-pulley.md)・F-260・B-507（bind の段）

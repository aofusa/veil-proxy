# B-537: 自己完結型 E2E の `free_port` が、Windows の UDP だけの除外範囲に入ると `no port is free for both TCP and UDP` で落ちる

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。[B-532](B-532-windows-b497-burst-test-connect-timeout.md) の確かめで見つけた）**

## 事象

- aofish で自己完結型 E2E（`--skip vds`）を回すと、3 件（`f217_toml_mtls_server_client_auth_and_upstream_client_cert`・
  `matrix_tests::feature_protocol_matrix`・`parity_tests::b266_f286_f287_static_responses_match_across_protocols`）が
  `no port is free for both TCP and UDP` で落ちることがあった（B-532 の 1 回目。続けて回すと通った）。
- 試験の補助関数（`tests/standalone/mod.rs` の `free_port`）の問題で、製品のコードではない。

## 原因

- `free_port` は TCP の `bind(0)` で番号を取り、同じ番号の UDP も `bind` できるかを 64 回まで試す（B-352。失敗した TCP のソケットは
  持ったままにして、同じ番号を引かないようにする）。
- Windows の `bind(0)` は、プロトコルごとに番号を 1 つずつ順に配る（aofish で TCP・UDP とも 800 回続けて取ると 799 回が前の番号 + 1。
  閉じた後の次の `bind(0)` も続きの番号）。そのプロトコルの除外範囲は飛ばすが、ほかのプロトコルの除外範囲は飛ばさない。
- aofish には UDP だけの除外範囲 52610〜53209（600 番）がある（TCP だけの範囲は 61884〜62483）。TCP の配る番号がこの範囲に入ると、
  64 回の試行は全部 UDP の `bind` で断られ（`WSAEACCES`）、番号が範囲を抜けるまで（600 番を配り終えるまで）どの呼び出しも落ちる。

## 修正

- TCP で取った番号を UDP で `bind` できなければ、同じ周回で逆に UDP の `bind(0)` で取った番号を TCP でも試す。UDP の `bind(0)` は
  UDP の除外範囲を返さないので、TCP の番号が UDP の除外範囲にある間も見つかる（逆も同じ）。失敗した TCP・UDP のソケットは持った
  ままにする。返す番号の約束（127.0.0.1 の TCP と UDP の両方で空いている・1 つのプロセスで 2 回返さない）は変えていない。
- unix では最初の試行（TCP で取った番号）で見つかるので、動きは変わらない。
- `tests/api/library_e2e.sh` の `free_port`（Python）も同じ作りだったので、同じ考えに直した（TCP で取った番号が UDP で使えなければ、
  UDP の `bind(0)` で取った番号を TCP で試す。失敗したソケットは持ったまま 64 周まで）。UDP も要る（L4 の UDP エコー・HTTP/3）ので
  UDP の確認は外さない。`$PY3 -c` で呼ぶ作りと標準ライブラリだけの Python は変えていないので、Git Bash・macOS・BSD でも同じに動く。

## 確認

記録は `docs/artifacts/v0120-backlog/windows-fixes/` の `tk/`・`fv3/`・`wsl-fv3/`。

- Windows（aofish）: 毎回、試験を走らせる前に TCP の配る番号を UDP の除外範囲の先頭へ進めた（`bind(0)` を 52615 が出るまで
  繰り返して全部閉じる。次の `bind(0)` は 52616）。
  - 直す前（27abfead）: 落ちた 3 件だけを 2 回回すと、2 回とも 3 件全部が `no port is free for both TCP and UDP` で落ちた。
  - 直した後: 同じ条件で 3 件が 4 回とも通る。自己完結型 E2E 全体（`--no-default-features --features full-windows -- --skip vds`、
    `PYTHON3=python`）を同じ条件で 3 回回し、3 回とも 72 件が通った（落ちる 0 件）。
- `tests/api/library_e2e.sh`（2026-12-06、作業機の Linux・python3）: `bash -n` が通る。スクリプトから `free_port` を取り出して 50 回呼ぶと、
  50 回とも番号を返し、全部異なった（異なることを約束してはいない。呼び出しごとに別プロセスで、約束は呼んだ時点で TCP・UDP の
  両方が空いていること）。UDP の `bind` を必ず失敗させた版でも、逆向きの経路で番号を返した。E2E の各モードは回していない。
- Linux（WSL2 の clone）: 3 件が通る（`--features full`）。自己完結型 E2E を含む clippy（`--all-targets`、`full`・`full,epoll`）が通る。

## 残り

- `tests/api/library_e2e.sh` の直しは Windows では回していない（E2E そのものを回していない）。

## 関連

- [B-352](B-352-free-port-tcp-only.md)（UDP も確かめるようにした）・[B-403](B-403-standalone-free-port-duplicate-on-windows.md)（同じ番号を
  2 回返さない）・[B-532](B-532-windows-b497-burst-test-connect-timeout.md)（見つけた確かめ）

# B-532: Windows で B-497 の試験が落ちる。試験の接続の補助関数が、接続ごとに約 15 ms 止まる `getsockopt(SO_ERROR)` を呼んでいた

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。72e53b96 の Windows の検証〈aofish〉で見つけた）**

## 事象

- Windows（`--no-default-features --features full-windows`、aofish）で、自己完結型 E2E の
  `accept_burst_tests::b497_burst_of_connections_is_accepted_while_busy` が落ちる。300 本の接続の全部に応答は届くが、最後の応答まで
  1.6〜2.8 秒かかる（上限は 500 ms）。Linux では通る。
- 試験は、ワーカー 1 本の veil を HTTP/1.1 のパイプラインで忙しくした上で 300 本を続けて張り、張り終えてから全部に要求を書き、
  張り始めから最後の応答までの時間を見る。

## 調べたこと

測った値はどれも aofish（Windows 10.0.26300）。記録は `docs/artifacts/v0120-backlog/windows-fixes/`（m1〜m11）。

- 張るのに掛かる時間を分けて出すと、最後の応答の時間のほとんどは張っている時間だった（張り終えてから最後の応答までは 11〜46 ms）。

  | 条件（試験の `connect_local` で張る） | 張り終えるまで | 最後の応答 |
  |---|---|---|
  | 300 本・忙しい負荷あり | 1,584・2,453・2,467・2,605 ms | 1,609・2,482・2,496・2,633 ms |
  | 300 本・忙しい負荷なし | 2,683・2,789・2,736・2,731 ms | 2,694・2,804・2,752・2,748 ms |
  | 100 本・200 本・600 本（負荷あり） | 975〜1,139・1,954〜2,016・3,779 ms | 984〜1,150・1,976〜2,042・3,825 ms |
  | 300 本・待ち受けの列を 100・200・`SOMAXCONN`・`SOMAXCONN_HINT(1024)` | 2,127〜2,701 ms | 2,157〜2,733 ms |

- 疑った 3 つ:
  - 待ち受けの列: Windows は `listen(sock, 1024)` を 200 本で切る（[B-534](B-534-windows-listen-backlog-capped-at-200.md)）。ただしこの
    試験では溢れていない（どの connect も 50 ms 未満で、溢れたときの SYN の送り直し〈0.5 秒〜〉が無い）。列の長さを変えても変わらない（上の表）。
  - veil の受理（`accept_batch`）: 忙しい負荷を止めても速くならない（上の表）。ブロッキングの `connect` で張ると、同じ veil・同じ負荷で
    300 本を 41〜46 ms で張り、最後の応答まで 59.6〜64.8 ms（6 回）。600 本は 80〜85 ms で張り、111.8〜113.8 ms（4 回。列が 200 本でも
    `SOMAXCONN_HINT(1024)` でも同じ）。受理は遅れていない。
  - クライアント: 張る時間が本数に比例する（上の表）。1 本の時間は中央値 14.14 ms・90% 15.57 ms・最大 16.23 ms で、300 本のうち
    168 本が 10 ms 以上（スケジューラの刻みの 15.6 ms）。
- 1 本の時間を分けた:
  - std の `connect_timeout`（非ブロッキングの connect と `select`）だけなら、veil・同じプロセスの std の待ち受け・別のプロセスの
    待ち受け（Python）のどれでも 1 本 0.12〜0.15 ms、10 ms 以上は 0 本（100〜300 本）。
  - 試験の補助関数 `connect_local`（`tests/standalone/mod.rs`）は、`connect_timeout` の後に `take_error()`（`getsockopt(SO_ERROR)`）を
    呼ぶ（NetBSD のため。B-91）。この `getsockopt` だけを測ると、非ブロッキングの connect を終えたソケットで 100 本のうち 30〜72 本が
    10 ms 以上（受理しない std の待ち受けで中央値 14.2〜14.6 ms・最大 17.1 ms、veil で 90% 13.8〜14.8 ms・最大 25.2 ms）。
    ブロッキングの connect の後は 0.000〜0.005 ms。
  - 同じ試験（忙しい負荷なし・300 本）で `take_error` だけを外すと、張るのに 50.8・52.3 ms、最後の応答まで 59.5・61.1 ms
    （外さないと 2,736・2,731 ms と 2,752・2,748 ms）。

## 原因

- 試験の前提（ループバックの接続とその確かめは 1 本 0.1 ms ほど）が Windows では成り立たない。`connect_local` の
  `getsockopt(SO_ERROR)` が、非ブロッキングの connect の後に半分ほどスケジューラの刻み（約 15 ms）戻らない。veil の受理・応答は
  遅れていない。
- 同じ `getsockopt(SO_ERROR)` を veil の上流への接続も呼んでいた（製品の不具合。[B-535](B-535-windows-connect-so-error-blocks-worker.md)）。

## 修正

- `connect_local`: Windows では `take_error` を呼ばない。std の `connect_timeout` は Windows では `select` の例外の集合で拒否を誤りとして
  返す（`take_error` が要るのは NetBSD）。自己完結型 E2E の接続はどれもこの関数を通るので、Windows では他の試験も 1 本あたり最大
  約 15 ms 速くなる。unix は変えていない。
- B-497 の試験: 張り終えるまでの時間を出力と失敗の文に入れた（張るのが遅い OS で、応答の遅れと区別するため）。本数・上限は変えていない。

## 確認

72e53b96 に修正（B-530〜B-535 の全部）を当てて確かめた。記録は `docs/artifacts/v0120-backlog/windows-fixes/m11/`・`fv/`・`fv2/`。

- Windows（aofish）:
  - B-497 の試験だけを 8 回: 全部通る。最後の応答まで 57.8〜71.4 ms、張り終えるまで 38.8〜51.0 ms（上限 500 ms）。
  - `cargo test --test standalone_e2e --no-default-features --features full-windows -- --skip vds`（`PYTHON3=python`）: 1 回目は
    3 件（`f217_toml_mtls_server_client_auth_and_upstream_client_cert`・`matrix_tests::feature_protocol_matrix`・
    `parity_tests::b266_f286_f287_static_responses_match_across_protocols`）が `no port is free for both TCP and UDP` で落ち、69 件が通った。
    試験の空きポートの探し方（TCP で空いた番号が UDP でも空いているか 64 回まで試す）が、この機械の UDP の除外範囲
    （52610〜53209 の 600 番。TCP には無い）に当たると抜けられない（環境と試験の補助関数。修正とは関係しない。[B-537](B-537-standalone-free-port-udp-excluded-range.md)
    で直した）。続けて 2 回回すと
    72 件が通り、落ちる 0 件。3 件だけを回しても通る。`--skip vds` は名前に `vds` を含む 6 件を外す（protoc が要る VDS の 5 件を含む）。
- Linux（WSL2 の clone、72e53b96 に同じ修正）: `cargo test --test standalone_e2e --features full -- accept_burst` と `--features full,epoll` が通る（`connect_local` は unix では変えていない）。

## 残り

- `getsockopt(SO_ERROR)` が止まる仕組み（Winsock の内部）は調べていない。
- 同じ呼び出しが、データプレーンの外の `upstream::tcp_connect_timeout`（ヘルスチェック等の専用スレッド。NetBSD のため）・`ctrl_http`
  （VDS・ACME の専用スレッド）・ライブラリ用の tokio 互換層（`src/tokio/net/sys_windows.rs` の `sock_err`）にもある。前の 2 つは
  変えていない。tokio 互換層の `TcpStream::connect` は [B-536](B-536-windows-tokio-compat-connect-so-error-stall.md) で直した。

## 関連

- [B-497](B-497-h2-p99-stuck-at-run-length.md)（試験を足したチケット）・[B-91](B-91-netbsd-connect-timeout-refused-ok.md)（`take_error` の理由）・[B-534](B-534-windows-listen-backlog-capped-at-200.md)・
  [B-535](B-535-windows-connect-so-error-blocks-worker.md)

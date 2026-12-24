# B-821: E2E の `free_port` の範囲が、FreeBSD・OpenBSD のエフェメラルの範囲と重なる

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた経緯: 2026-12-22、B-808 の担当の点検。`tests/standalone/mod.rs` の `port_pool_range` は Linux の `/proc` だけを読み、
  ほかの OS は 20000〜32000 を使う。FreeBSD・OpenBSD の既定のエフェメラルの範囲はこれを含む（一般の知識。ゲストでは未確認）。
  空きを確かめた後・veil が bind する前に、ほかの接続（試験の相手への接続）が同じ番号を取り得る。
- 案: BSD では `sysctl`（`net.inet.ip.portrange.*`）を読んで、その外を使う。読めなければ今の範囲。
- 確認: ゲストで、E2E を並列（`--test-threads` 既定）で 5 回。b189 の拒否（B-808 の確かめで見た起動の待ち）との関係も見る。

## 追加の事実（2026-12-24。B-1039 を併合）

FreeBSD のゲストの `net.inet.ip.portrange.first=10000`・`last=65535`・`randomized=1`。試験の `free_port` の候補（20000〜）は、エフェメラルの範囲の中。同日、E2E の 1 件（`b724_b725_plugin_reply_fields_and_status_on_http1`）がこの衝突で 1 回赤（同じ試験の 10 回は全部通った）。

# B-678: `b619_h3_connection_close_after_head_is_logged_once` が、クライアントが閉じた HTTP/3 接続の行を 5 秒しか待たない

**状態: 修正済み（2026-12-14。FreeBSD の 4 vCPU のゲストで自己完結型 E2E の 167 本を並べた実行〈main 42c7ee4d と静的配信の別の
変更〉で 1 回落ちた。同じゲスト・同じビルドで単独なら 8/8 通った。試験の側）**

## 事象

- `tests/standalone/route_preview_tests.rs` の `b619_h3_connection_close_after_head_is_logged_once`（B-619）は、応答の見出しと本文の
  一部を受けた後にクライアントが接続ごと閉じ（`endpoint.close(0)` + `wait_idle`）、アクセスログにその要求の行が 1 行出るまで
  5 秒待つ。並べた実行で、5 秒の内に行が出なかった（`[]`）。veil のログには関係の無い TLS のハンドシェイクの警告だけがあった。

## 原因

- 行は、veil が接続を片付けたとき（`Http3Handler` の後始末。B-588）に書かれる。片付ける時刻は次のどちらか:
  - CONNECTION_CLOSE を受けたら draining の後。quiche は受けた時刻から 3×PTO の間 draining に置き（RFC 9000 §10.2.2。
    `draining_timer = now + pto * 3`）、veil はその期限で接続を外す。PTO は平滑化した RTT + 4×RTT の揺れ + max_ack_delay（25 ms）で、
    ハンドシェイクの間の RTT の標本で伸びる。混んだ機械で標本が数百 ms になれば、3×PTO は数秒になる。
  - CONNECTION_CLOSE を取りこぼしたら（quinn は 1 回だけ送り、veil から何か届いたときにしか送り直さない）アイドルの期限の後
    （既定 30 秒）。
- 5 秒の待ちは、どちらの上限も覆っていなかった。
- aofish（WSL2・16 vCPU）で直した試験が出す時間（閉じてから行が出るまで）は 141〜500 ms で、クライアントの RTT に沿って伸びた
  （RTT 1 ms で約 190 ms、26 ms で 500 ms）。3×PTO にアクセスログの書き出しの間隔（100 ms）を足した値と合う。FreeBSD で
  どちらだったか（draining が 5 秒を越えたか、CONNECTION_CLOSE を取りこぼした・処理しなかったか）は、落ちた回の記録からは
  分からない。reactor の UDP の受信（`recv_gro_async` が先に読み、読めなければ kqueue の直近の印か `poll(2)` で確かめてから
  待ちに入る）は、読みでは可読の知らせを失わない。epoll で 16 本の CPU のループを並べた実行でも、時間は io_uring と同じだった。

## 修正

- この試験だけ `[http3] max_idle_timeout = 5000` にし、行を最大 30 秒待つ（出た所で待ちは終わる）。どちらの場合でも上限の内に
  出る。要求の間はクライアントの PING（期限の 1/5 ごと）で接続を保ち、短い期限で要求の途中に閉じない。
- 行が出た後、書き出しの間隔の何倍か（500 ms）待っても 1 行のままであることを確かめる。
- 閉じてから行が出るまでの時間・アイドルの期限・クライアントの RTT を標準エラーに出す（`--nocapture`。アイドルの期限に近ければ、
  veil は CONNECTION_CLOSE を受けていない）。

## 確かめ

- aofish: `cargo fmt --check`、`cargo test --test standalone_e2e --features full b619_` を 5 回（何も並べない）と、CPU を回す
  ループ 16 本を並べて 5 回、`--features full,epoll` を同じループを並べて 5 回。15 回とも通った（行は閉じてから 141〜500 ms）。
- FreeBSD の並べた実行での確かめは統合の担当に頼む。

## 関連

- B-619・B-588（接続の後始末で記録する）・[B-609](B-609-h3-proxy-3b-connection-stalls-about-30s-under-load.md)
  （混んだ機械で HTTP/3 の接続がアイドルの期限まで止まる形。こちらは再現しなかった）

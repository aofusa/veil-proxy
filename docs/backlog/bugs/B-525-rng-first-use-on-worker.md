# B-525: 乱数生成器の最初の利用（暗号ライブラリが種を集める約 150ms〜1 秒）が、`session_resumption = "off"` では待ち受けを開いた後のワーカーで起き、最初の TLS ハンドシェイクの間ワーカーが止まる

**状態: 修正済み（2026-12-01 起票・修正。fix/v0120-startup-config。自己完結型 E2E の時間切れ〈`f314_…`、io_uring〉を調べて見つけ、
release ビルドの計測で確かめた）**

## 事象

- AWS-LC（rustls の aws_lc_rs のプロバイダと、Linux の quiche が使う）は、プロセスで最初に乱数を引くときに CPU のジッタから種を
  集める。release ビルド・空いた機械で約 145ms 掛かり、CPU の混んだ機械ではもっと長い（並列に回した自己完結型 E2E で 1.03 秒）。
  2 回目からと、ほかのスレッドの最初の利用は速い。
- 既定の構成（セッションチケット有効）では、設定の読み込みで rustls がチケットの鍵を作るときに乱数を引くので、起動のスレッドで、
  待ち受けを開く前に済んでいた。
- `[tls] session_resumption = "off"`（チケットの鍵を作らない）では、設定の読み込みで乱数を引かない。最初の利用は、待ち受けを開いた
  後のワーカーのスレッドで起きる。
  - TCP の TLS: 最初のハンドシェイクを受けたワーカーが、その間（約 150ms〜）止まる。そのワーカーが受け持つほかの接続も待たされる
    （ホットパスのブロッキング）。
  - HTTP/3: ワーカーが起動の途中（接続 ID の鍵・Retry のトークンの鍵を作る所）で止まる。UDP のポートは開いているので、その間に
    届いた Initial は、ワーカーが動き出すまで待たされる。
  - 平文のリスナーだけの構成でも、上流への最初の TLS 接続（ClientHello の乱数）で同じことが起きる見込み（計測していない）。
- 見つけた経緯: B-513 の検証の自己完結型 E2E（io_uring）で、`protocol_parity_tests::f314_http3_session_resumption_across_workers` が
  「off, connection 0: timed out」で落ちた（繰り返しで 14 回に 1 回・30 回に 5 回・60 回に 1 回。必ず `session_resumption = "off"` の
  veil を起動した直後の最初の HTTP/3 の接続）。
  - 試験のクライアントに「どの段で時間切れになったか」を出させると、要求は 1.1 秒で成功していて、接続を閉じた後の待ちで止まっていた
    （`stage: closing`。クライアントの RTT の見積もりは 520ms）。quinn は閉じた後に PTO の 3 倍のあいだ接続を残すので、RTT の見積もりが
    0.5 秒を超えると 9 秒ほど待ち、試験の 10 秒の上限に当たる。
  - その回の veil の debug のログでは、HTTP/3 のワーカーが「Server listening」を出してから「UDP receive backend」を出すまで 1.03 秒
    掛かっていた（間にあるのは接続 ID の鍵・Retry のトークンの鍵の生成＝そのプロセスの最初の乱数）。
  - [B-507](B-507-privileged-port-bind-after-privilege-drop.md) で TCP のポートが起動の早い段で開くようになり、クライアントが
    ワーカーの動き出す前に最初のパケットを送るようになって、表に出やすくなった（不具合そのものは F-314〈`session_resumption`〉から）。

## 確かめたこと（2026-12-01）

- 最初の TLS ハンドシェイクの時間（`threads = 1`、空いた機械。`docs/artifacts/v0120-backlog/b525/first_handshake.py`）:

  | ビルド・構成 | ポートが開くまで | 1 回目 | 2 回目 | 3 回目 |
  |---|---|---|---|---|
  | release・既定（チケット有効） | 159〜171ms | 4.6〜4.8ms | 4.3〜5.8ms | 4.1〜5.7ms |
  | release・`session_resumption = "off"` | 13ms | **147〜151ms** | 4.1〜5.8ms | 4.2〜4.7ms |
  | debug・`session_resumption = "off"`（直す前） | 25〜28ms | **147〜160ms** | 5.0〜5.1ms | 5.0〜6.5ms |
  | debug・`session_resumption = "off"`（直した後） | 175〜179ms | 5.6〜6.4ms | 4.8〜6.1ms | 5.1〜5.3ms |

- 記録（計測の出力・失敗した回のログ・繰り返しの結果）は `docs/artifacts/v0120-backlog/b525/`。

## 修正

- 起動のスレッドが、待ち受けを bind する前に乱数を 1 回引く（`tls_provider::warm_up_rng`。`src/entry.rs` の「乱数生成器の最初の
  利用」）。掛かった時間を info のログに出す（`Random number generator ready (N ms)`）。どの構成でも、待ち受けが開いた時点で
  ワーカーはすぐ応答できる。`session_resumption = "off"` の構成は、待ち受けが開くのが約 150ms 遅くなる（既定の構成と同じになる）。
- `veil -t`（設定の検証だけ）では呼ばない。
- メッシュのデータプレーンの入口（Envoy・Linkerd の置き換えのモード）も同じ予熱を呼ぶ。
- 試験のクライアント（`h3_get_tls`）: 接続を閉じた後の待ちに 1 秒の上限を付け、時間切れのときにどの段まで進んでいたかを出す。

## 確認

- 自己完結型 E2E `privilege_tests::b525_rng_is_ready_before_the_listeners_open`: 起動のログで、乱数生成器の行が `Listening sockets bound`（INET のリスナーを bind した直後に出る行）より前にあること。掛かる時間は機械の混み具合で変わるので、時間では確かめない。
- 上の表の「直した後」。
- `protocol_parity_tests::f31` の束の繰り返しで、時間切れが出ないこと。

## 残り

- AWS-LC のジッタのエントロピーを使わないビルド（`AWS_LC_SYS_NO_JITTER_ENTROPY`）にすれば起動が約 150ms 速くなるが、暗号ライブラリの
  種の取り方を変える判断になる。ここでは変えない。
- FreeBSD・macOS・Windows も aws-lc-rs を使うので同じ（同じ修正が効く）。OpenBSD・NetBSD（ring）は OS の乱数を読むだけ。

## 関連

- F-314（`[tls] session_resumption`）・[B-507](B-507-privileged-port-bind-after-privilege-drop.md)・
  [B-523](B-523-http3-initial-during-reuseport-bind-loop.md)（同じ時間切れの調べで見つけた別の不具合）

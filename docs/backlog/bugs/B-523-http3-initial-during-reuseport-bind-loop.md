# B-523: HTTP/3 のワーカーの UDP ソケットを続けて bind する間に届いた QUIC の Initial の接続が、ハンドシェイクの途中で止まる

**状態: 修正済み（2026-11-30 起票・修正。fix/v0120-startup-config。自己完結型 E2E の時間切れ〈`f314_…`〉の原因を調べる中でコードから
見つけ、bind の間に遅延を入れた実験で確かめた。その時間切れ自体の原因は別〈[B-525](B-525-rng-first-use-on-worker.md)〉）**

## 事象

- [B-402](B-402-http3-udp-bind-race-at-startup.md) は、各ワーカーが別々の時点で bind していたのを「ワーカーを起こす前に続けて bind する」
  形に直したが、続けて bind する周回の間（1 本目を bind してから最後の 1 本を bind するまで）にも、同じことが起きる。
  - UDP の `SO_REUSEPORT` は、データグラムが届くたびに、その時点でグループにいるソケットの数で振り分け先を決める。
  - グループが揃う前に届いた Initial は、その時点のソケットのワーカーが受けて応答する。同じ接続の続きのパケット（クライアントの
    Handshake・ACK）は、揃った後の数で決まる別のソケットへ届くことがあり、接続を知らないワーカーに捨てられる。クライアントは時間切れ
    まで待つ。
  - 窓は bind の周回の長さ（ふつうは数十マイクロ秒）で、起動のスレッドが途中で止められると（負荷の高い機械・ワーカーの多い構成）
    広がる。待ち受けの TCP のポートは UDP より先に開くので、TCP のポートが開くのを待ってすぐ HTTP/3 で繋ぐクライアント（試験・
    ヘルスチェック・再起動の直後の再接続）がここに落ち得る。実際の運用で起きる見込みは低い（窓が短い）。
- B-402 の前から同じ窓はあった（B-507 で TCP の bind も起動のスレッドへ移したので、TCP のポートが開いてから UDP のソケットが揃うまでの
  間が、必ずこの窓に重なるようになった）。
- 見つけた経緯: B-513 の検証で `protocol_parity_tests::f314_http3_session_resumption_across_workers` が「off, connection 0: timed out」で
  落ち、起動の直後の HTTP/3 の接続が止まる理由としてこの窓を疑った。窓は実験で確かめられたが、その試験の時間切れの原因は別だった
  （乱数生成器の最初の利用でワーカーが止まる。[B-525](B-525-rng-first-use-on-worker.md)）。この修正の後も、その試験は同じ割合で落ちた。

## 確かめたこと（2026-11-30）

- 直す前のビルドに、UDP のソケットの bind の間に 40ms の遅延を入れる一時的な環境変数を足して（コミットしていない）、`threads = 4` の veil へ、
  TCP のポートが開いた直後から 10ms おきに 16 本の HTTP/3 の接続を張った。
  - 遅延 40ms: 16 本中 9 本が成功。グループが揃う前（10〜82ms）に始めた 8 本のうち 7 本が 10 秒で時間切れ（残る 1 本は、たまたま
    揃った後も同じソケットへ振り分けられた）。揃った後に始めた 8 本は全部成功。
  - 遅延 0ms: 16 本とも成功。
- 記録は `docs/artifacts/v0120-backlog/b523-b524/`。

## 修正

- `listener_workers::bind_http3_sockets` が、全ワーカーのソケットを bind した後に、溜まっているデータグラムを読み捨てる
  （`discard_pending_datagrams`。ソケットは非ブロッキングで、空になれば終わる。ソケット全体で合わせて 65,536 個か 100ms のどちらか早い方まで）。揃う前に届いた Initial は
  無かったことになり、クライアントは PTO（1 秒ほど）で送り直す。送り直した分は、揃ったグループで最後まで同じワーカーへ行く。
  捨てたときは、リスナーごとに info を 1 行出す。
- ワーカーが 1 本のリスナー（Windows は常に 1 本）は、グループが無いので何もしない。

## 確認

- 単体: `listener_workers::http3_worker_tests::datagrams_received_while_binding_are_discarded`（1 本目だけの間に届いた 20 個が
  捨てられ、両方のソケットが空になり、捨てた後に届いた分は残る）。
- 上の実験を直した後のビルドで回した: 遅延 40ms で 16 本とも成功（揃う前に始めた 11 本は、読み捨てられて 1.02 秒で繋がる。
  veil は「discarded 11 datagram(s) that arrived while the worker sockets were being bound」を出す）。遅延 0ms も 16 本とも成功。
- 実験に使った一時的な環境変数と試験はコミットしていない（試験の写しは `docs/artifacts/v0120-backlog/b523-b524/tmp_b523.rs.txt`）。

## 関連

- [B-402](B-402-http3-udp-bind-race-at-startup.md)（各ワーカーが別々に bind していた）・
  [B-507](B-507-privileged-port-bind-after-privilege-drop.md)（bind を起動のスレッドへ）・
  [B-524](B-524-http3-graceful-shutdown-closes-reuseport-sockets-early.md)（停止のときにグループが縮む）

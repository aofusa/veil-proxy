# B-751: vendoring の quiche の試験は、TLS ライブラリの既定の鍵共有グループ（ClientHello が 2 つの Initial に分かれる握手）での Retry・Initial の損失・0-RTT を確かめていない

**状態: 未着手（2026-12-22 起票。[B-742](B-742-vendored-quiche-lib-tests-fail-and-no-ci-job.md) の見直しで見つかった。チケットだけ）**

## 見つけたこと

- B-742 で、quiche の lib の試験のビルドだけ、鍵共有のグループを古典のもの（`X25519:P-256:P-384`）に絞った。upstream の
  試験の期待値（パケットの数・番号・大きさ）が、ClientHello が 1 つの Initial に収まる握手を前提にしているため。
- 製品（veil の HTTP/3 のサーバ）は aws-lc の既定のまま（ポスト量子のハイブリッド `X25519MLKEM768` が先頭）で動く。
  今のブラウザの ClientHello は 2 つの Initial に分かれる。
- 既定のグループで走る quiche の試験は `b742_default_groups_handshake_with_two_initials`（基本の握手と 1 回の送受）だけ。
  Retry・0-RTT・2 つの Initial の片方の損失や順の入れ替わり・増幅の上限（受け取った量の 3 倍）との重なりは、quiche の
  試験では確かめていない。veil の E2E は実物のクライアントで握手を通すが、損失や順の入れ替わりは作らない。
- veil が quiche に足した直し（STREAM フレームの詰め合わせ・流量制御・ストリームの片付け）は握手の経路を変えていない。
  upstream の試験も古典のグループだけで走っている。退行ではなく、試験の網羅の穴。

## 案

`tls::with_default_groups` を使う試験を足す（製品のコードは変えない）:

- Retry 付きの握手が、2 つの Initial で通る
- 2 つの Initial の順を入れ替えて渡す・片方を落として再送させる
- 0-RTT（セッションの再開）が既定のグループで通る
- サーバの増幅の上限が、2 つの Initial を受けた後の最初の送信で守られる

## 確認

- dev-check の `command=quiche-lib` で、足した試験を 20 回。変異（該当する処理を 1 行壊す）で赤になること。

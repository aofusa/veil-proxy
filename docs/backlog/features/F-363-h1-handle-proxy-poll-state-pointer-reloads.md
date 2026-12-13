# F-363: `handle_proxy` の `poll` がフューチャの状態のポインタをスタックから読み直すのを無くす（HTTP/1.1 の修正で増えた約 29 命令）

**状態: 未着手（2026-12-13。B-602 の 4 回目の計測で残った差を分けた）**

**優先度: P3**

## 背景

- B-600〜B-602・B-626 の修正の後、HTTP/1.1 のプロキシの要求あたりの命令数が、修正の前（49f2eb99）より `--profile dist` で
  平文 +21〜26（約 0.1%）・TLS +26〜50 多い。システムコールの数は同じ。数は
  [B-602](../bugs/B-602-h1-buffering-507-followed-by-502.md) の「4 回目の木の計測」。
- 関数ごとに分けると、増えは `proxy::h1` の `handle_proxy` の `poll` の +29〜31 で、ほぼ全部がスタックから読む `mov`。修正の
  前はフューチャの状態のポインタを callee-saved のレジスタ（`%rbx`・`%r13`）に置いたまま読み、後の木では `(%rsp)` から読み直す。
  fat LTO・codegen-units 1 でも残る。ほかの関数は合わせて 0 か減っている（`proxy_http_pooled` は -14〜15）。
- 修正そのもの（キャッシュに当たった要求の本文の残りの判定・`Relay` の戻り値・パイプラインの受け渡し）が毎回実行する命令では
  なく、`poll` に展開される枝が増えてレジスタの割り当てが変わった結果。B-602 の見直しで、まれな枝を `#[inline(never)]` の
  関数へ出す・閉じる経路を `poll` の外へ出す（`CloseDrain`）まではやり、io_uring のリリースでは +37 から +2 まで消えたが、
  dist と epoll では残った。

## やること（案。測って選ぶ）

- `handle_proxy` の本体を、受け付けた要求が毎回通る部分（上流の選択・`proxy_http_pooled` の呼び出し・結果の受け渡し）と、
  まれな枝（キャッシュの当たり・ローカル応答・リダイレクト・エラー応答など）に分け、まれな枝は別の async fn
  （`#[inline(never)]`。大きければ箱に入れる）にして、`handle_proxy` の `poll` の状態と、`await` をまたいで生きている値を減らす。
- 状態のポインタを読み直す箇所を命令の並びで特定し（B-602 の道具: 1 命令ずつ進めて関数ごとに数える）、その間で生きている値
  （引数の束・借用）を減らす。
- HTTP/1.1 の残りの修正（B-627・B-629・B-630・B-651・B-606）は同じ関数を触る。その作業の中で一緒に測る（別々に測ると差が
  混ざる）。

## 確かめること

- `tools/perf/proxy_ab.py` の `insn_per_req`、`--profile dist`、1 要求ずつ。`h1_proxy_3b`・`h1_proxy_54k`・`h1tls_proxy_3b`・
  `h1tls_proxy_54k` が、修正の前（49f2eb99）の dist と同じか下（A/A の幅の内）。リリースの数を横に並べる。システムコールの数は
  変えない。

## 関連

- [B-602](../bugs/B-602-h1-buffering-507-followed-by-502.md)・[B-600](../bugs/B-600-h1-cache-hit-leaves-request-body-unread.md)・
  [B-626](../bugs/B-626-h1-relay-drops-pipelined-bytes-after-request-body.md)

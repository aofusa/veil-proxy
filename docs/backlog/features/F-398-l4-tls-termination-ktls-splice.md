# F-398: L4 の TLS 終端（kTLS）の中継で `splice(2)` を使う

**状態: 未着手（2026-12-22 起票。B-774 の担当の案。チケットだけ）**。優先度 P3。

## 内容

- 背景: B-774 で作り直した L4 の TLS 終端の中継（`src/l4/tls_relay.rs`）は、kTLS の接続でも、ユーザー空間のバッファへ読んでから書く
  （カーネルが復号した平文を RECV → 上流へ SEND）。kTLS ならクライアントの fd は平文の fd と同じに扱えるので、平文の L4 と同じ
  `splice(2)`（パイプ経由）でコピーを無くせる。
- 先に確かめること: kTLS の受信で、平文以外のレコード（NewSessionTicket・KeyUpdate・close_notify）が来た時の `splice` の戻り
  （`EIO`／`EINVAL`。`read` と同じに `consume_control_record` で取り出せるか）。送信の側（上流 → クライアント）の `splice` と
  kTLS の `MSG_MORE`（B-25 の罠）。Proxy-Wasm のフィルタの有る接続は対象外（データを見る）。FreeBSD の kTLS には `splice` が無い。
- 確認: F-397 の L4 の場合（`--ktls`）で命令数の A/B。B-774 の試験が kTLS の組で通る。

B-774 の後、カウンタ付きの計測で 54 KiB の kTLS が CPU +2.4%。調べは F-403。

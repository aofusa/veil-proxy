# B-883: FreeBSD の `aio` のビルドで、上流の HTTP/2 の接続の受信ウィンドウの超過の GOAWAY が出ないことがある（単体 `b790_connection_overrun_ends_the_actor_during_an_upload` が g16 の fb18 で 20 回中 1 回赤。偽の上流が GOAWAY を見ずに EOF）。親のコードの読みの仮説: `aio` では書き込みが必ず 1 回は park をまたぐので、小さい書き込み（WINDOW_UPDATE など）の途中でも「書き込みを待つ間の読み」（`attend` → `read_beside`）が超過を読み、「待つ間に閉じると決まったら、その場で書き込みを諦める」で GOAWAY を捨てる（可読の待ち型の reactor と io_uring では、小さい書き込みは同じ poll で終わるので起きない）。接続は閉じ、ストリームは再送不可で断られる（試験のクライアント側の断言は通っている）

**状態: 未着手（2026-12-23 起票。先にゲストで再現: `aio` のビルドで この 1 本 ×200・`RUST_BACKTRACE=1` で、偽の上流がどの輪で EOF を見たかを取る。直しの案 = 閉じると決まった時に、止まっていない書き込みは見張りの期限まで待ってから GOAWAY を書く／試験だけ直す。p12 の退行ではない = p12 は多重化の製品コードを変えていない・main は `aiomuxx20` 5/20）**。優先度 P3。

## 内容

- FreeBSD の `aio` のビルドで、上流の HTTP/2 の接続の受信ウィンドウの超過の GOAWAY が出ないことがある（単体 `b790_connection_overrun_ends_the_actor_during_an_upload` が g16 の fb18 で 20 回中 1 回赤。偽の上流が GOAWAY を見ずに EOF）。親のコードの読みの仮説: `aio` では書き込みが必ず 1 回は park をまたぐので、小さい書き込み（WINDOW_UPDATE など）の途中でも「書き込みを待つ間の読み」（`attend` → `read_beside`）が超過を読み、「待つ間に閉じると決まったら、その場で書き込みを諦める」で GOAWAY を捨てる（可読の待ち型の reactor と io_uring では、小さい書き込みは同じ poll で終わるので起きない）。接続は閉じ、ストリームは再送不可で断られる（試験のクライアント側の断言は通っている）
- **追加の事実**: FreeBSD のゲスト（p16 の木 7b59d6fa・`aio` のビルド。2026-12-23）: この 1 本（`b790_connection_overrun_ends_the_actor_during_an_upload`）だけを 200 回 = 200/200 緑。多重化の単体の全部（64 本）を 40 回 = 38/40（落ちたのは別の 2 本 `b790_connection_window_overrun_closes_the_connection`・`b790_cancelled_stream_counts_for_the_connection_window`。どちらも偽の上流が `read_exact` で EOF = 同じ形）。1 本だけでは出ず、並べて回すと出る。対象は `b790_` の 3 本。
- 2026-12-23 の p16 の木（fb19）: `aio` のビルドの多重化の試験 40 回のうち 2 回が赤（`b790_connection_window_overrun_closes_the_connection`・`b790_cancelled_stream_counts_for_the_connection_window`。偽の上流の `read_exact` が `UnexpectedEof`）。同じ試験 1 本だけの 200 回は全部緑 = 並べて回した時だけ出る。
- 見つけた所: p12 の確かめ（g16 の fb18。2026-12-23）。

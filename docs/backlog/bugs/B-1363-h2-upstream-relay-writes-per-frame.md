# B-1363: HTTP/2 の上流の応答を流す道が、DATA フレーム 1 個ごとに 1 回書く

**状態: 進行中（第 1 段〈HTTP/1.1 の下流〉は完了 2026-12-29。第 2 段〈HTTP/2 の下流〉は未着手）**。起票 2026-12-29。優先度 P2（性能。v0.12.0 の中の退行）。

- 場所・領域: `src/proxy/open_response.rs` の `h1_relay_open_response`・`h2_relay_open_response`

## 事象

B-1353 の流す中継は、上流の DATA フレーム 1 個ごとに下流へ書いていた（1 MiB で約 64 回）。前は全部を集めて 1 回で書いていた（= [B-1353](B-1353-h2-upstream-get-buffers-whole-response.md) の穴）。
h2c の上流・1 MiB の応答の計測で、rps が約 2 割下がり、カーネル時間が 39〜54% 増えた。

## 第 1 段（HTTP/1.1 の下流。完了）

もうチャネルに在る断片だけを、8 個・128 KiB までまとめて 1 回のベクタの書き（`write_all_batch`）にする。待って集めない。chunked の塊はその書きで閉じる。
平文と kTLS はソケットへの 1 回の SENDMSG、rustls は 1 つの平文の列として送る。B-1353 の溜める上限は広げていない。

計測（aofish の `p45b1363m`。基準 = B-1354 の先頭。HTTP/1.1 の下流・h2c の上流・1 MiB の応答 `h1_h2cup_1m`）:
rps 567 → 803（+42%）・CPU 7,199 → 4,044 µs/要求（−44%）。B-1353 の前（596・5,391）より速い。

## 第 2 段（HTTP/2 の下流。未着手）

`h2_relay_open_response` は直していない。HTTP/2 の下流（`h2c_h2cup_1m`）は変わらない。メインループは起きるたびに各ストリームのチャネルを引いて連結してから
書くので、中継の側でまとめても書きの回数は変わらない（コードの読み）。設計から。案は、チャネルの容量を増やす・大きい応答の時だけ flush の前に一度譲る、など（どれも計測が先）。

## 試験

`tests/standalone/b1363_open_response_relay_tests.rs`、単体 `b1363_*`（`src/runtime/buf.rs`・`src/runtime/uring/tcp.rs`）。

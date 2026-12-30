# B-1354: HTTP/2 の上流の少しずつ届く応答が、終わるか 256 KiB たまるまで届かない

**状態: 完了（2026-12-29。v0.12.0・未リリース）**。起票 2026-12-29。優先度 P1（退行。起票時は P2 のバグで、2026-12-29 にコードで確かめて上げた）。

- 場所・領域: HTTP/2 の上流の応答を集める道（`src/http2/upstream_mux.rs` の `collect_up_to`）

## 事象

本文の揃った要求（普通の GET・unary の形の gRPC）が HTTP/2 の上流（h2c・TLS の h2）へ行くと、応答を END_STREAM か
256 KiB（[B-1353](B-1353-h2-upstream-get-buffers-whole-response.md) の前は 64 MiB）まで集めてから送っていた（見出しも送らない）。
SSE と gRPC の server streaming は、終わるまで 1 バイトも届かなかった。gRPC の形は F-298（本文の揃った要求を溜める道で
起動する。v0.11.0 の後）で入った退行で、GET は前から同じ。HTTP/1.1 → h2c も同じ。上流が HTTP/1.1 の時と、要求の本文が
続く時は流れていた。

## 直し方

見出しの後の断片を待つ事になり、応答に `content-length` が無く、本文の全体が要らない（`buffering = "full"`・Wasm の
応答本文の段・圧縮の対象でない）なら、集めた分を開いた応答として返して流す（`collect_up_to` の `open_before_wait`）。
全部が届いている応答と `content-length` の在る応答は変えない。HTTP/1.1 の流す道は、上流を待つ前に見出しを送る。
F-298 は戻していない。

独立の見直し（B-1363 と 1 回。止める 0・直す 4・提案 8）の直し:

- 流す道が 1 バイトも書かないうちに上流が失敗したら、空の応答で閉じずに 502（保存した応答が在ればそれ）。
- HTTP/1.1 のクライアントへのネイティブの gRPC（h2c の上流）は、終わりの前に返さない（早く返すと `grpc-status` が応答
  ヘッダから消える）。
- HEAD の要求・204・304 は、終わりの前に返さない（本文の無い応答で、要求ごとに RST_STREAM を送っていた）。

2 回目の独立の見直しでは、この直しに新しい問題は無かった。

## 試験

- `tests/standalone/b1354_h2_upstream_progressive_tests.rs`（偽の上流はフレームを直接書き、続きは試験の合図まで送らない）。
- 単体 `b1354_*`（`src/http2/upstream_mux.rs`）。

## 確かめ

- dev-check: 修正の前の再現 52436984487（意図した赤）、lib の全部 52438304925、2 巡目の後の lib の全部 52473265916・
  E2E の全部 52473270999。
- 性能（命令数/要求）: aofish の `p44b1354`・`p44b1354m`・`p47r2` で合格。

## 残り（別の票）

- HTTP/3 の下流で、溜める道へ入る組の SSE・gRPC の server streaming（[B-1364](B-1364-h3-wasm-route-grpc-stream-buffered.md)）。
- HTTP/1.0 のクライアントへ chunked を返す組が広がった分は [B-598](B-598-h1-http10-client-may-receive-chunked-response.md) で直した。

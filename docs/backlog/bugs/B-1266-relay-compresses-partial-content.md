# B-1266: 中継の圧縮が、206（`Content-Range`）の応答も圧縮する

**状態: 完了（2026-12-29。v0.12.0・未リリース。2026-12-27 起票）**。優先度 P2（バグ）。

- 場所・領域: HTTP/1・2・3 の中継の圧縮

## 事実

`should_compress` は状態を見ず、呼び出し側が除くのは 1xx・204・304・HEAD だけなので、206 の応答も圧縮する。範囲を組み立てるクライアントの本文が壊れ得る（RFC 9110）。

再現（probe の枝。下流 HTTP/1.1・h2c・HTTP/2・HTTP/3、上流 HTTP/1.1・TLS・h2c・TLS の h2・`buffering = "full"`）: 206 と `Content-Range` 付き 200 の全 40 組に `content-encoding: gzip`（dev-check 52401912091）。

## 原因

中継と静的配信の判定 `should_compress` が、ステータスと応答ヘッダを受け取らなかった。

## 直し

`should_compress` がステータスと応答ヘッダの組を引数に取る。`status_forbids_compression`・`header_forbids_compression`（`src/config/compression.rs`。ハンドラの応答と共有する）。足した判定は、ほかの条件を全部通って圧縮すると決まった後だけに走る（圧縮の無いルート・圧縮しない応答に、分岐もヘッダの走査も足していない）。

## 試験・確かめ

- E2E `b1266_partial_content_is_relayed_uncompressed`・`b1266_wasm_body_path_follows_the_same_rules`（`tests/standalone/b1266_compression_eligibility_tests.rs`）、単体 `b1266_status_and_headers_forbid_compression`。直しすぎの見張りは `b1266_plain_responses_are_still_compressed`（普通の 200 と、似た名前の指示は圧縮される）。
- 直しを外すと再現と同じ組が落ちる（52403504204）。clippy（full・feature なし）、lib の全部、E2E ×10（full・full,epoll）、自己完結型 E2E の全部、macOS・Windows の lib は緑。
- BSD と性能（命令数）は測っていない。

## 仕分け

v0.12.0。理由 = P2 のバグ（本文が壊れ得る）。

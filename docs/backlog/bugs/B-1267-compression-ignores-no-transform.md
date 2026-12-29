# B-1267: 中継と静的配信の圧縮が、`Cache-Control: no-transform` を見ない

**状態: 完了（2026-12-29。v0.12.0・未リリース。2026-12-27 起票）**。優先度 P3（バグ）。

- 場所・領域: 中継・静的配信の圧縮

## 事実

中継と静的配信の圧縮が `Cache-Control: no-transform` を見ない（RFC 9110 §7.7 の MUST NOT。ハンドラの応答だけが見る）。

再現: `no-transform`（大文字小文字・並び・複数行）を付けた上流の応答は、全 40 組が圧縮された（dev-check 52401912091）。

## 直し

中継は、上流が `Cache-Control: no-transform` を付けた応答を圧縮しない（[B-1266](B-1266-relay-compresses-partial-content.md) と同じ `should_compress` の引数と、`header_forbids_compression`）。指示は部分一致でなく指示の単位で見る。

静的配信は veil がオリジンで、`no-transform` は中継者への指示（RFC 9111 §5.2.2.6）。`add_response_headers` で付けた `no-transform` は、veil 自身の圧縮を止めない（中継のルートも同じ = 上流の指示だけを見る）。圧縮を止めるのは、ルートの圧縮の設定。

## 試験・確かめ

- E2E `b1267_no_transform_is_relayed_uncompressed`、単体 `b1266_status_and_headers_forbid_compression`。
- 直しを外すと再現と同じ組が落ちる（52403504204）。確かめの全体は [B-1266](B-1266-relay-compresses-partial-content.md) と同じ。

## 仕分け

v0.12.0（B-1266 と一緒に直す）。

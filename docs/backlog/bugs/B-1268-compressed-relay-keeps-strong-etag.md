# B-1268: 圧縮した中継の応答に、上流の強い ETag をそのまま付ける

**状態: 完了（2026-12-29。v0.12.0・未リリース。2026-12-27 起票）**。優先度 P3（バグ）。

- 場所・領域: 中継の圧縮

## 事実

圧縮した中継の応答に、上流の強い ETag をそのまま付ける（`W/` にする。RFC 9110 §8.8.3）。

再現: 強い ETag の全 20 組が強いまま（`W/` で来た物は元から正しい。dev-check 52401912091）。

## 直し

圧縮した応答の強い ETag を弱くする（`weaken_etags` = `src/config/compression.rs`。ハンドラの `encoded_headers` も使う。`build_compressed_headers`・`weaken_h1_etags` = `src/proxy/compress.rs`）。確保は、圧縮する応答の強い ETag の値を作り直す 1 回だけ。

静的配信の ETag は元から表現ごとの弱い値（`Validators::etag_for`）で、触っていない。

利用者への影響: 弱い ETag を `If-Match`・`If-Range` に入れて送ると、強い比較をする上流は 412・全体の応答を返す（RFC 9110 §13.1.1・§13.1.5）。`If-Match` を楽観的な排他に使う API のルートは、圧縮を無効にする（ガイドに書いた）。

## 試験・確かめ

- E2E `b1268_compressed_relay_carries_a_weak_etag`、単体 `b1268_only_strong_etags_are_weakened`・`b1268_compressed_head_weakens_strong_etags_only`。
- 直しを外すと再現と同じ組が落ちる（52403504204）。確かめの全体は [B-1266](B-1266-relay-compresses-partial-content.md) と同じ。

## 仕分け

v0.12.0（B-1266 と一緒に直す）。

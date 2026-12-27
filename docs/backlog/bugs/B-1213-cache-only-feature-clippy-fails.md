# B-1213: 道具: `cache` だけの feature の組の clippy が落ちる

**状態: 完了（2026-12-27。B-1198 の単位）**。優先度 P4（試験・CI・道具・**次の版**）。

- 場所・領域: キャッシュ・静的配信

## 事実

`--no-default-features --features cache`（`http2`・`http3` 無し）の clippy が落ちる: `src/cache/mod.rs:115` の `global_max_entries as open_file_cache_global_max_entries` の取り込みと `src/cache/file_cache.rs:66` の `global_max_entries` が、この組で使われない。基点（p33b 6bdea88c・dev-check 52063894598）は 3 件（`src/cache/static_file.rs:32` の `Encodings` も）、F-408 の第 3 段（52063891123）は 2 件に減った。CI の feature の組に無い（ビルドは通る・警告だけ）

## 仕分け

次の版。理由 = 次の版（P4・道具）。B-1198 の単位（S14）で小さく直せれば一緒に閉じる

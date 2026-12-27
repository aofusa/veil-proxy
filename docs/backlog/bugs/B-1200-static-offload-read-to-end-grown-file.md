# B-1200: 静的配信: offload の読みが、伸びたファイルも読む

**状態: 完了（2026-12-27。B-1198 の単位）**。優先度 P4（バグ・**次の版**）。

- 場所・領域: キャッシュ・静的配信

## 事実

offload の読みが `read_to_end`（`src/cache/static_file.rs:446` `read_into_bytes`・`src/cache/mod.rs:663` `read_to_bytes`）で、`fstat` の後に伸びたファイルは伸びた分も読む（大きさの判定・content-length と、読んだ量がずれ得る）。起こせるのはローカルでファイルを書ける者だけ。追記文 `addenda/F-408-stage3.md` の 5 の 2

## 仕分け

次の版。理由 = 次の版（P4・安全性でない・退行でない）。B-1198 の単位で小さく直せれば一緒に閉じる

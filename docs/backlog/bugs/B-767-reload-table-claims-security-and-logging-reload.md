# B-767: `[security] max_concurrent_connections` と `[logging]` はリロードで変わらないのに、文書の表は「変わる」と書いている

**状態: 未着手（2026-12-22 起票。F-211 の 7・8 の設計の下書きで、コードの読みで見つけた。チケットだけ）**。優先度 P3。

## 見つけた所

同じ設計の下書き（コードの読みだけ）。`max_concurrent_connections` は起動で 1 回読むだけ（`src/entry.rs:1302`
あたり）。`[logging]` も `init_logging` の 1 回だけ。`docs/guide/running.md` のリロードの表は「Security configuration ✅」。

## 案

- 案: 表を、キーごとに正しく書き直す（英日）。`logging.level` は F-391 の R5 でリロードで効くようにする。
  `max_concurrent_connections` は、リロードで効くようにする（プロセス全体のアトミックの入れ替え。要求の経路の読みは今と同じ）
  か、「再起動が要る」と書くかを決める。ほかの「✅」の行も、実際に効くかを 1 つずつ確かめる。

## 確認

表の行ごとに、リロードで効く・効かないを見る表駆動の試験（効くと書いた値が効くこと）。

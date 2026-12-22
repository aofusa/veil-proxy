# B-843: メッシュの `per_try_timeout` は、HTTP/1.1 → HTTP/1.1 でしか効かない

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 事象: `per_try_timeout` が HTTP/1.1 → HTTP/1.1 でしか効かない。
  `per_try_timeout` には `checked_add` に当たる守りが無く、表せない大きさの値なら `Sleep::new` で panic し得る（前から）。
- 見つけた経緯: 2026-12-22、[B-777](B-777-mesh-route-timeout-counts-request-body-time.md) の担当の報告。

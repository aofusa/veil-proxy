# F-440: メッシュ（Linkerd）: `HTTPLocalRateLimitPolicy` に対応する

**状態: 次の版（2026-12-28 起票）**。起票 2026-12-28。優先度 P3（機能の追加）。

- 場所・領域: メッシュ（inbound の `HttpLocalRateLimit`）

## 事実

U5 では警告まで（`ignoring unsupported field …: this rate limit is not enforced`。黙って読み飛ばさない）で、上限は効かない。

## 仕分け

次の版。理由 = 新しい対応（機能の追加）。断るか読むかの種類の決めは B-1257（両方のメッシュの「負荷を絞る設定」）。

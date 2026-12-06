# B-553: HTTP/3 でトラフィック制御とキャッシュのあるルートの要求は、HEADERS と本文の終わりの間のリロードで、引き直した新しいルートの `[route.security]` を通らない

**状態: 未着手（2026-12-06、[B-550](B-550-h2-streaming-preview-matches-pseudo-header-conditions.md) の修正の調べで見つけた。コードを読んだだけで、動かしていない）**

## 事象

- HTTP/3 の `classify`（HEADERS を受けたとき）は、バッファ経路へ回す要求に引いたルートを渡す（F-324）が、渡すのはワーカーの表の
  値（`RouteMatch::Worker`）だけ。トラフィック制御（`[route.traffic]` の分割・CORS 等）が選んだ値（`RouteMatch::Owned`）の要求は、
  タスク（本文が揃ったときに作る）が `CURRENT_CONFIG` を読み直して経路を解決し直す。
- `classify` がキャッシュを引いた要求（`[route.cache]` のあるルートのキャッシュ対象の要求。当たり・外れの両方）は、`classify` で
  `check_security` を通っているので、タスクは検査をせず本文の長さだけを見る（`self.cache.is_some()`。レート制限を 2 回数えない。F-257）。
- そのため、HEADERS（`END_STREAM` 無し）と本文の終わりの間に設定のリロードがあり、タスクの解決し直しが別のルートを選ぶと、その
  ルートの IP 制限・`allowed_methods`・レート制限を通らずに、`classify` が引いたキャッシュの当たりを返すか、新しいルートの上流へ
  送る。本文の終わりを送る時期はクライアントが決められる。
- v0.11.0 には無い（`classify` のキャッシュは F-257〈2026-11-22〉から。`git show v0.11.0:src/http3_server/request_task.rs` に
  `self.cache.is_some()` は無い）。

## 案

- `classify` が検査したルートを、`Owned` の値も含めてタスクへ渡し、タスクは解決し直さない（B-550 の HTTP/2 と同じ形）。フォルトの
  中断の可能性があって中断の応答を選んだ要求（`draw = false`）だけは、今どおりタスクが引き直す（その要求はキャッシュを引かない）。
- または、タスクが解決し直したときは `cache` を捨てて検査する。

## 関連

- [B-550](B-550-h2-streaming-preview-matches-pseudo-header-conditions.md)・F-257（HTTP/3 の `classify` がキャッシュを引く）・
  F-324（`classify` のルートをタスクへ渡す）・B-494（キャッシュは全ルートで共有）

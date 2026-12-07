# B-553: HTTP/3 でトラフィック制御とキャッシュのあるルートの要求は、HEADERS と本文の終わりの間のリロードで、引き直した新しいルートの `[route.security]` を通らない

**状態: 修正済み（2026-12-06、fix/v0120-b550。[B-550](B-550-h2-streaming-preview-matches-pseudo-header-conditions.md) の修正の調べで見つけた。修正の前の木で、リロードの後に断るはずのルートの上流から 200 になることを自己完結型 E2E で確かめた）**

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

## 原因

- 「`classify` がこのルートで検査した」という印を、検査したルートと一緒に渡していなかった。印の代わりに使っていたのはキャッシュの
  結果（`H3BufferedTask::cache` が `Some` なら検査済みとみなす。F-257）で、ルートの方は `Worker` の値だけ渡していた（F-324）。
  `Owned` のルートの要求は、タスクが `CURRENT_CONFIG` を読み直して解決し直すので、キャッシュの結果（印）と中継するルートが
  別の設定のものになり得た。
- `classify` がキャッシュの結果を持ったままバッファ経路へ回すのは、当たり・上流を選べなかった外れ（502 になる）・http2 feature の
  無いビルドの h2c の上流・HTTP/1.1 しか話さないと分かった HTTPS の上流への gRPC。

## 修正

不変条件: 要求の `[route.security]` は 1 回だけ、中継するルートで検査する。検査の印はそのルートと一緒にだけ渡し、ルートを
解決し直す側は、そのルートを必ず検査する。

- `ClassifiedRoute`（`src/http3_server/request_task.rs`）は `target: Option<RouteMatch>`（`Owned` も持てる）・`checked: bool`・
  `cache: Option<CacheLookup>` を持つ。作れるのは 2 つの関数だけ（フィールドはモジュールの外から書けない）:
  - `ClassifiedRoute::checked(config, route, cache)`: `classify` が検査を通した後にバッファ経路へ回す要求。ルートは `Owned` も
    複製せずに移す（確保しない）。キャッシュの結果を持てるのはこちらだけ。
  - `ClassifiedRoute::unchecked(config, Option<Rc<RouteTarget>>)`: 検査の前にバッファ経路へ回す要求（ハンドラ・Proxy 以外・
    `buffering = "full"`・Wasm）と「ルートが無い」。従来どおりワーカーの表の値だけ。
- `classify`（`src/http3_server/mod.rs`）は、ルートを引いた後のバッファ経路への分岐を全部 `classify_buffer` に通す。検査の後の
  分岐（gRPC を HTTP/2 で中継しない上流・http2 feature の無いビルドの h2c・キャッシュの当たり・上流を選べない・HTTP/1.1 と
  分かった HTTPS の上流への gRPC）は `checked` で、検査の前の分岐は `unchecked`。検査していない `Owned` のルートは渡さない
  （下見ではフォルトの中断を引いていないので、中断の応答の代わりの値かもしれない。タスクが `draw = true` で引き直して検査する）。
  `classify_cache`（接続のフィールド）と `BufferedReq::cache` は消した（キャッシュの結果は `ClassifiedRoute` の中だけ）。
- タスクは渡されたルートを取り出して使い（解決し直さない）、`checked` のときだけ本文の長さだけを見る（[B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md)）。
  自分でルートを解決した要求は、`classify` のキャッシュの結果を持てない（`self.routed` が無い）ので、必ず `check_security` を通す。
  `H3BufferedTask::cache` は消した（`handle_proxy` は `self.routed` の中の結果を取る）。
- フォルトの中断の扱い（`classify` は中断を引かない）は変えていない。

### リロードとの関係

- HEADERS と本文の終わりの間に設定を読み直しても、`classify` が検査を通してバッファ経路へ回した要求は、`classify` が検査した
  ルート（読み直す前の設定のもの）で終わる。HTTP/2 の本文が後から届く要求（[B-550](B-550-h2-streaming-preview-matches-pseudo-header-conditions.md)）、
  HTTP/3 のストリーミングの要求と同じ。検査の前にバッファ経路へ回した `Owned` の要求は、今どおりタスクが新しい設定で解決し直して、
  そのルートを検査する。

## 確認

自己完結型 E2E `b553_h3_reload_after_classify_keeps_the_checked_route`（`tests/standalone/route_preview_tests.rs`。SIGHUP で
読み直すので unix だけ）を足した。aofish の WSL（16 CPU）の、この作業ツリーの写しで回した（2026-12-07）。

- 読み直す前の設定: `/b553/*` のルートに `[route.traffic] split = [{ upstream = "old", weight = 100 }]`（`Owned` の値になる）と
  `[route.cache]`。`old` の上流はヘルスチェック（`/health` に 503）で不健全にして選べなくする（HTTP/1.1 のプローブが 502 に
  なるまで待つ）。
- HTTP/3 の GET を HEADERS だけ（FIN 無し）送り、キャッシュの外れの数（`veil_proxy_cache_misses_total`）が増えた
  （`classify` が検査を通してキャッシュを引き、上流を選べずにバッファ経路へ回した）のを確かめてから、同じパスを
  `denied_ips`（127.0.0.0/8・::1）の別の上流のルートへ替えて SIGHUP（HTTP/1.1 のプローブが 403 になるまで待つ）。その後に FIN を送る。

| 木（`--features full`） | 結果 |
|---|---|
| 修正の前（9fa7b420 + 試験だけ） | **失敗**: `(200, "upstream-2", ["GET /inflight HTTP/1.1 ..."])`（読み直した後の、クライアントを断るはずのルートの上流へ、検査無しで中継した） |
| 修正の全部 | ok: `(502, "Bad Gateway", [])`（`classify` が検査したルートで終わり、上流を選べないので 502。新しいルートの上流には届かない） |

確認のコマンドの一覧（fmt・clippy・各 feature の check・単体・統合・自己完結型 E2E）と確保の回数は
[B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md) の「確認」「ホットパス」（同じ変更で回した）。

## ホットパス

- 要求ごとの確保・ロック・アトミック・ログ、経路の解決・設定の読み込みは増やしていない。検査したルートは `Owned` の値も
  複製せずに移す。`Worker` の値は、以前は `classify` がストリーミングにする要求も含めて `Rc` を複製して渡す値を作っていたが、
  今はバッファ経路へ回すときに引いた値をそのまま移す（参照カウントの増減が 1 組減る）。
- 型の大きさ（`full`、x86_64。バイト）:

| 型 | 修正の前 | 修正の後 |
|---|---|---|
| `H3BufferedTask` | 272 | 376 |
| `BufferedReq` | 200 | 304 |
| `ClassifiedRoute` | 16 | 208 |
| `Option<ClassifiedRoute>` | 24 | 208 |
| `RouteMatch` | 112 | 112 |
| `Option<CacheLookup>` | 80 | 80 |

  `H3BufferedTask`・`BufferedReq` の +104 は、ルートを `Rc`（8）でなく `RouteMatch`（112。`Owned` の値をその場に持つ）で持つ分
  （キャッシュの結果〈80〉は `ClassifiedRoute` の中へ移しただけ）。`Owned` の値を確保も複製もせずに運ぶための大きさ。
  接続ごとの `Http3Handler` も同じく +104（`classify_cache` と `classify_routed` が `classify_routed` 1 つになった）。

## 残り

- 確かめたのは Linux だけ（[B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md) の「残り」と同じ）。試験は SIGHUP を使うので
  unix だけで動く。
- `H3BufferedTask` が 104 バイト大きくなった分のサイクルへの影響は測っていない（確保の回数は変わらない）。

## 関連

- [B-550](B-550-h2-streaming-preview-matches-pseudo-header-conditions.md)・F-257（HTTP/3 の `classify` がキャッシュを引く）・
  F-324（`classify` のルートをタスクへ渡す）・B-494（キャッシュは全ルートで共有）

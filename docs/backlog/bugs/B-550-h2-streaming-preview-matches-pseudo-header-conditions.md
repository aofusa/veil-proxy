# B-550: HTTP/2 の本文が後から届く要求で、下見と本番が別のルートを選び、本番のルートの `[route.security]` を通らない（疑似ヘッダの名前の `header` 条件）

**状態: 修正済み（2026-12-06、fix/v0120-b550。2026-12-06 起票。F-337 の作業で見つけた。HEAD〈7d6580d5〉と F-337 の後の両方で再現）**

## 事象

- 本文が HEADERS の後から届く HTTP/2 の要求（`h2_route_streaming_plan` の下見を通る要求）だけ、経路の解決が疑似ヘッダ
  （`:method`・`:path`・`:authority`・`:scheme`）もヘッダとして見る。溜める経路（`h2_dispatch`）とストリーミングの本番
  （`h2_serve_streaming`）、HTTP/1.1・HTTP/3 は疑似ヘッダを除く。
- そのため `[route.conditions.header]` に疑似ヘッダの名前（例: `":method" = "POST"`）を書いたルートは、下見でだけ当たる。
  下見がそのルートでストリーミングに決めると、本番は疑似ヘッダを除いて解決し直して別のルートで上流へ送る。
  ストリーミングの本番は `check_security` を呼ばない（検査は下見だけ）ので、本番のルートの IP 制限・`allowed_methods`・
  レート制限を通らない。本文の上限と受信の打ち切りの秒数も下見のルートのものになる。
- 設定の検査（`veil -t`）は疑似ヘッダの名前の `header` 条件を受け付ける。

## 再現（aofish の WSL、`--release --features full,alloc-stats` の HEAD と F-337 の後の両方）

```toml
[[route]]
[route.conditions]
path = "/b550/*"
[route.conditions.header]
":method" = "POST"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:47191/"   # Respond "upstream-1"

[[route]]
[route.conditions]
path = "/b550/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:47192/"   # Respond "upstream-2"
[route.security]
denied_ips = ["127.0.0.0/8", "::1"]
```

| 要求（127.0.0.1 から） | 結果 |
|---|---|
| HTTP/1.1 POST 1 MB（curl） | 403 |
| h2c POST 1 KB（nghttp。本文が HEADERS と同じ読み取りに入り溜める経路） | 403 |
| h2c GET（nghttp） | 403 |
| h2c POST 1 MB（nghttp。本文が後から届き下見を通る） | **200、本文 `upstream-2`**（拒否するはずの 2 つ目のルートが、検査無しで応えた） |

## 案

- 下見も疑似ヘッダを除いて解決する（`h2_dispatch`・`h2_serve_streaming` と同じ `h2_regular_headers`）。下見と本番が同じルートを選ぶ。
- 疑似ヘッダの名前の `header` 条件は、どのプロトコルでも当たらなくなるので、設定の検査で誤りにする（または警告する）。
  文書（英日）と `examples/config.toml` に書く。
- 守りを重ねるなら、`h2_serve_streaming` で本番のルートの `check_security` を見る（今は下見の結果だけに頼っている）か、下見で選んだ
  ルートを本番へ渡して解決し直さない。

## 原因（2026-12-06 に確かめた）

- 根は「検査したルート」と「中継するルート」を別々に解決していたこと。ストリーミングの要求の検査は下見（`h2_route_streaming_plan`）
  だけが行い（B-317）、本番（`h2_serve_streaming`）は経路を解決し直して、その結果を検査せずに使っていた。両者の入力が少しでも
  違えば別のルートになる。今回の違いは疑似ヘッダ（下見は `stream.request_headers` をそのまま、本番は `h2_regular_headers`）。
- v0.11.0 にもある（`git show v0.11.0:src/proxy/h2.rs`: 下見は `stream.request_headers` の全部を `resolve_route` に渡し、
  `h2_serve_streaming` は `starts_with(b":")` を除いて解決し直し、`check_security` を呼ばない）。`veil -t` も受け付けた
  （`git show v0.11.0:src/config/validate.rs` に検査は無い）。
- 疑似ヘッダの名前の条件が当たるのは HTTP/2 の下見だけ。HTTP/1.1 には疑似ヘッダが無く、HTTP/2 の溜める経路・HTTP/3・拡張 CONNECT
  （`ws_tunnel::serve`）は疑似ヘッダを除いて解決する。

## 修正

- 本番は解決し直さない。下見がストリーミングに決めたときは、そのとき選んで検査したルート（`RouteMatch`）を `H2StreamPlan::route` →
  `H2RequestCtx::route` で要求のタスクへ渡し、`h2_serve_streaming` はそのルートで中継する（`src/proxy/h2.rs`）。ワーカーの表の値は
  `Rc` の複製を移すだけ、トラフィック制御の選んだ値（`Owned`）はそのまま移す（確保は増えない）。溜める要求・トンネル・メッシュは `None`。
  本番の `Backend::Respond` の分岐（下見の後で JWT の期限が切れた場合）は来なくなったので消した。
- 下見も疑似ヘッダを除いて解決する（`h2_regular_headers`。溜める経路・HTTP/1.1・HTTP/3 と同じ入力）。
- 重み付き分割は下見でも引く（下見のルートで中継すると、以前の「下見は最初の分割先」が全部の要求に効いてしまう。HTTP/3 では
  既にそうなっていた → [B-551](B-551-traffic-split-not-drawn-in-preview.md)）。フォルトの中断は今どおり下見では引かない（中断の
  可能性があれば中断の応答を返して溜める経路にする）。
- `[route.conditions.header]` の名前が `:` で始まる設定は誤りにする（`validate_route_config`。`veil -t`・起動・リロード〈SIGHUP・
  管理 API・VDS〉が同じ検査を通る）。文は `route 'route[0]' conditions.header: ":method" is a pseudo-header, which never matches;
  header conditions see regular request headers only (use conditions.method, conditions.path or conditions.host instead)`。
  - 警告でなく誤りにする理由: 修正の後はどのプロトコルでも当たらない条件で、書いた人の意図（メソッド・パス・ホストで分ける）は
    黙って外れる。警告では起動のログに 1 行出るだけで、前のルートが当たらずに後ろのルート（受け皿や別の `[route.security]` の
    ルート）へ要求が流れる設定がそのまま動く。B-516（組み立てられないルートを誤りにした）と同じく、黙って別のルートへ流れる設定は
    読み込みで止める。疑似ヘッダの名前を正しく使う方法は無く（同じことは method・path・host の条件で書ける）、誤りにして失うものが無い。
- 利用者向け: `docs/guide/routing.md`・`docs/guide/ja/routing.md` の `header` の項目と `examples/config.toml` の `header` の説明に 1 文ずつ。
  F-339 の「修正として書くもの」に行を足した。

### リロードとの関係

- HEADERS（下見）と本文の終わりの間に設定を読み直しても、要求は下見で検査したルート（読み直す前の設定のもの）で最後まで中継する。
  `Rc` が前の設定の `RouteTarget` を生かしておく（ワーカーの表は次の世代で空になるが、渡したルートは要求が終わるまで残る）。
  上流への見出しは HEADERS の時点で送り始めているので、途中でルートを替えることはできない。HTTP/1.1 の本文を受けている途中の要求、
  HTTP/3 のストリーミングの要求と同じ扱い。以前は本番が新しい設定で解決し直して、検査していないルートで中継し得た（下の E2E で、
  修正の後は検査を通った前のルートで終わり、読み直した後の新しい要求は新しいルートの `denied_ips` で 403 になることを確かめた）。

## ホットパス

- ストリーミングにする HTTP/2 の要求ごとに、本番の経路の解決 1 回分が減る: `CURRENT_CONFIG.load()`（約 100 命令）、ルートの
  キャッシュの引き当て（xxh3 の鍵・LRU）、`matches_conditions`、ワーカーの表の借用と `Rc` の加算・減算。トラフィック制御のルートは
  `Owned` の 2 回目の組み立て（`Arc` の加算・減算 約 8 回）も減る。下見の経路の解決に渡すヘッダの配列は疑似ヘッダの分だけ短い。
- 増えるもの: 分割のあるルートの下見でスレッドローカルの乱数 1 個（アトミックではない）。`H2RequestCtx` が `Option<RouteMatch>` の
  分（推定 約 112 バイト）大きくなり、ストリームのフューチャ（約 12 KiB）の初期状態に入る。本番の局所変数の `RouteMatch` は参照に
  なる。確保・ロック・アトミックの読み書き・ログは増えない。
- 確保の回数（aofish、`--release --features full,alloc-stats` の修正の前〈5002666f〉と修正の後を交互に 2 回ずつ、h2load で
  `veil_alloc_allocs_total` の差を要求の数で割る。上流は別の veil の固定応答）。変わらない（揺れの幅の中）:

  | 経路 | 修正の前 | 修正の後 |
  |---|---|---|
  | h2c GET（溜める経路・対照） | 15.22〜15.27 | 15.25〜15.28 |
  | h2c POST 1 KB・IP 制限あり（溜める経路・対照） | 23.02〜23.23 | 23.08〜23.12 |
  | h2c POST 100 KB（ストリーミング） | 45.80〜46.10 | 46.03〜46.13 |
  | h2c POST 100 KB・IP 制限あり（ストリーミング） | 46.03〜46.10 | 45.84〜46.09 |
  | TLS の h2 POST 100 KB・IP 制限あり（ストリーミング） | 57.57〜57.71 | 57.53〜57.70 |

## 確認

自己完結型 E2E `tests/standalone/route_preview_tests.rs`（`standalone_e2e` の `route_preview_tests`）を足した。aofish の WSL（16 CPU）の、
この作業ツリーの写しで回した（2026-12-06〜07）。

- `b550_pseudo_header_condition_does_not_route_around_security`: 上の再現の設定（`denied_ips` の 2 つ目のルート）で、全プロトコル
  （HTTP/1.1・h2c・TLS の h2・HTTP/3）の GET と本文を一緒に送る POST、h2c と TLS の h2 で HEADERS の後から本文を送る POST が 403 で、
  どちらの上流にも要求が届かない。設定の検査が断るようになった後は `veil -t` の誤り（ルートと名前と `pseudo-header`）を確かめる。
- `b550_pseudo_header_conditions_are_rejected`: `":method"`・`":path"`・`":authority"`・`":scheme"` で `veil -t` が終了コード 1、
  起動が終了コード 1（`Config load error` の行に理由）、動いている veil の SIGHUP は `Failed to reload configuration` で拒まれ前の
  ルートのまま。普通のヘッダの名前の条件は通る。
- `b550_reload_between_headers_and_body_keeps_the_checked_route`: h2c と TLS の h2 で、上流が見出しを受けた後（本文を送る前）に、
  同じパスのルートを `denied_ips` の別の上流へ替えて SIGHUP。処理中の要求は前のルートの上流が本文の全部を受けて 200、
  読み直した後の新しい要求は 403、新しいルートの上流には何も届かない。
- `b551_split_is_drawn_for_requests_relayed_before_the_body`（[B-551](B-551-traffic-split-not-drawn-in-preview.md)）。
- 単体試験 `config::validate::b550_tests::pseudo_header_names_in_header_conditions_are_rejected`（`:protocol` も）と
  `route_traffic::tests::split_follows_weights`（`draw` の真偽の両方）。

| 木（`--features full`） | route_around_security | are_rejected | reload | b551 |
|---|---|---|---|---|
| 修正の前（5002666f + 試験だけ） | **失敗**: `split POSTs (tls, status, body): [(false, 200, "upstream-2"), (true, 200, "upstream-2")]`（h2c・TLS の h2 とも、拒否するはずのルートの上流が 200） | 失敗: `veil -t` が成功（`test is successful`） | ok | 失敗: `HTTP/3 GET: A 24, B 0` |
| 修正から設定の検査だけを除いた木 | ok（`veil -t` が通り、上の要求が全部 403） | 失敗（検査が無いので想定どおり） | ok | ok |
| 修正の全部 | ok | ok | ok | ok |
| 修正の全部（`--features full,epoll`） | ok | ok | ok | ok |

検証の一覧（修正の全部、aofish）:

- `cargo fmt --all -- --check`: 0。`cargo clippy --all-targets --features full -- -D warnings`・`--features full,epoll`: 0（1 回目は
  試験の `iter().any(..)` が `manual_contains` で落ち、直して両方 0）。
- `cargo check`: `--no-default-features`・`--no-default-features --features http2`・`--no-default-features --features http3`・
  `--features full`・`--features full,epoll` のすべて 0。
- `cargo test --lib --features full`: 1582 passed。`cargo test --test integration_tests --features full`: 63 passed。
- `cargo test --test standalone_e2e --features full`: 107 passed。`--features full,epoll`: 107 passed。
- `tools/lint/check-messages.py`: 0。`tools/lint/check-user-docs.py`: 厳しい検査はすべて 0。変更した md のリンクの検査: 0。

## 残り

- FreeBSD・OpenBSD・NetBSD（kqueue）・macOS・Windows では回していない（変えたのはプロトコルの層とルートの選び方で、OS ごとの
  分岐は無い）。
- 同じ調べで見つけた別の問題: [B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md)（下見で検査した後に溜める経路へ
  回る要求はレート制限を 2 回数える）・[B-553](B-553-h3-cached-traffic-route-reload-skips-security.md)（HTTP/3 でトラフィック制御と
  キャッシュのあるルートの要求は、HEADERS と本文の終わりの間のリロードで検査を飛ばし得る）。
- 調べて問題の無かったもの: HTTP/1.1（疑似ヘッダが無く、経路を 1 回解決して同じルートを検査する）、拡張 CONNECT（HTTP/2・HTTP/3。
  `ws_tunnel::serve` が疑似ヘッダを除いて 1 回解決し、そのルートを検査する）、HTTP/3 のストリーミング（`classify` が疑似ヘッダを除いて
  解決・検査したルートで中継する。分割は B-551）、ルートのキャッシュ（鍵にヘッダは入らず、当たっても header・query の条件を照合し直す。
  全部の呼び出しが同じヘッダの集合を渡すようになり、下見の結果が溜める経路の照合に混ざることも無い）、header・query・source_ip の
  条件（下見と本番の入力の差は疑似ヘッダだけだった）。

## 関連

- F-337（下見のヘッダの持ち方を直したときに、挙動を変えない約束で疑似ヘッダを含むまま写した）・B-317（ストリーミングの経路の
  検査を下見で行う）・B-481（下見で上流を選ばない）・B-516（組み立てられないルートを設定の誤りにした）・
  [B-551](B-551-traffic-split-not-drawn-in-preview.md)・[B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md)・
  [B-553](B-553-h3-cached-traffic-route-reload-skips-security.md)

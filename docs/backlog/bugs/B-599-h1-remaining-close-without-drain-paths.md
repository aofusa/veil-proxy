# B-599: 応答を書いて閉じる経路のうち、まだ本文を読み捨てていないもの（Proxy-Wasm のローカル応答・メトリクス・管理 API・平文の 301・上流の 502/504）と、読み捨ての失敗の理由を区別しない 400

**状態: 修正済み（2026-12-09、fix/v0120-b600-h1-followups）**

（2026-12-09 に [B-593](B-593-h1-drain-failure-400-recorded-but-not-sent.md) の作業と、B-590〜B-593 の見直しで見つけた。
修正の前の木で、自己完結型 E2E で確かめた）

## 事象

AGENTS.md（B-102）: 未読のデータを残して close しない（RST になり、相手は応答を読めない）。B-555・B-580・B-592・B-593 で
HTTP/1.1 の断りの経路は直したが、次が残っていた。

1. **Proxy-Wasm の要求ヘッダの段のローカル応答**（`src/proxy/h1.rs` の `handle_requests`）: 応答を書いた後、残りの本文の読み捨て
   （`drain_request_body`）に失敗すると、それ以上読み捨てずに閉じた（応答は書いてあり、記録も正しい。書いた応答が RST で消え得る）。
2. **メトリクス・管理 API の応答**（`h1_management_response`）: 本文を読まずに応答して閉じた。
3. **平文の 301**（`enable_secure_redirect`。`src/config/cli.rs` の `handle_http_redirect`）: 最初の空行か 4096 バイトまで
   しか読まず、301 を書いてそのまま閉じた（半クローズも読み捨ても無い）。
4. **上流の 502・504**（`write_gateway_error`。`src/proxy/forward.rs`）: 本文を読む前・途中で応えて閉じるが、閉じる箇所は
   読み捨てなかった。
5. **Proxy-Wasm のローカル応答で `client_wants_close` のとき**: 閉じる条件が `client_wants_close || … || !drain_request_body(..)`
   なので、先頭が真だと本文を読み捨てずに閉じた。B-590 から `keep-alive` の無い HTTP/1.0 の要求も全部この形を通る。
6. **`unread_body_may_follow`（B-592）がパイプラインを見ない**: 断った要求自身に本文が無ければ偽を返すので、後ろに次の要求が
   届いている・届く途中でも、読み捨てずに閉じた。`[route.security]` の断りとハンドラの本文の上限の 413 の条件
   （`content_length > accumulated.len()`）も同じ。
7. **読み捨ての失敗の理由を区別しない**: `drain_request_body` は成否だけを返すので、本文を読まないルート（File・Respond 等）へ
   `MAX_BODY_SIZE`（10 MiB）を超える chunked の本文を送ると、413 でなく 400 になった（中継のルートは B-555 で 413）。

### 確かめたこと

- 2（管理 API・メトリクス）: 応答は常に `Connection: close` を付け（`build_metrics_response`・`admin_h1_response`・
  `ERR_MSG_FORBIDDEN`）、`return` で接続を閉じる。本文を読まずに接続を続ける経路は無い（要求の密輸の種にはならない。
  [B-600](B-600-h1-cache-hit-leaves-request-body-unread.md) とは違う）。RST で応答が消えることだけが問題だった。
- 4: 本文が残り得るのは、上流を選べない・接続できない（本文を読む前）と、中継の途中の失敗（splice の経路の本文の転送の
  途中の 502、上流へ書けない等）。HTTP/2 の上流（揃った本文だけが行く）・h2c の上流（中継の前に読み切る。B-420）は残らない。

## 修正

どれも断る・閉じる枝の中だけで、受け付けた要求の経路は変わらない。

1. **Proxy-Wasm のローカル応答**（1・5）: 閉じるとき（`Connection: close`・HTTP/1.0・WebSocket・本文を待たせた `Expect` の要求、
   または読み捨ての失敗）、溜めた応答を送った後、次のどれかなら `lingering_drain_before_close` を通す: 読み捨てに失敗した・
   本文の段を呼んでおらず本文が届き切っていない・後ろに次の要求が届いている。足した `await` は、すぐ前の
   `flush_held_before_close` の `await` と同じ区画にあり、そこで生きている局所変数は増えない（足したのは `bool` 2 つ）。
2. **メトリクス・管理 API**（2）: 応答と記録の後、`unread_body_may_follow` が真なら読み捨ててから閉じる（ルートの無い 404 と同じ形。
   その `await` で生きている局所変数は、すぐ前の応答の書き込みの `await` で生きているものに含まれる）。
3. **平文の 301**（3）: 記録の後、後ろに未読のバイトが続き得るとき（見出しを読み終えていない〈4KiB で読むのをやめた〉・
   `Transfer-Encoding` がある・`Content-Length` が読めないか食い違う・宣言した本文の長さが見出しの後ろの読み取り済みのバイト数と違う。
   新しい `redirect_leftover_may_follow`）だけ、送信側を閉じて（`shutdown(Write)`。426 の `reject_plain_http1` と同じ）から、
   無通信 200ms・全体 2 秒で読み捨てる（新しい `drain_redirected_request`。要求を読んだバッファを使い回す）。
   - この関数は `http2` の feature 無しでもコンパイルされるので、`http2` の下にある `detect.rs` の関数は使わない。
   - 読み捨ての上限は 426（64 KiB・500ms）でなく、HTTP/1.1 の断りの読み捨てと同じ時間の上限にした: 301 は本文を付けた POST にも
     返す（426 は平文の HTTP/1.1 を受けないリスナーで、本文を送る相手を想定しない）。平文の読み取りは 1 回ごとに完了を待つので、
     バイト数の上限が無くてもワーカーを止めない（B-601）。
   - 本文の無い要求に足したのは、解析済みのヘッダ（32 個まで）の名前の比較だけ。
4. **上流の 502・504**（4）: `write_gateway_error` に `body_unread` を足し、真なら `defer_body_drain`（B-600 の印）を付ける。
   要求の処理のループが閉じる箇所で、記録の後に読み捨てる。呼び出し側は、本文が残り得る経路（上流を選べない・接続の失敗と
   期限切れ・中継の失敗。`handle_proxy`・`proxy_http_pooled`・`proxy_https_pooled`）で `request_body_unread`（B-600。本文が見出しと
   一緒に届き切っていない）を渡し、本文が揃っている経路（HTTP/2 の上流・h2c の上流）は `false` を渡す。中継の途中の失敗で本文を
   送り切っていた要求も、見出しと一緒に届き切っていなければ読み捨てる（クライアントが 502 を読んで閉じれば EOF ですぐ終わる。
   何も送らなければ無通信 200ms）。
5. **パイプライン**（6）: `unread_body_may_follow` は、`Transfer-Encoding` がある・`Content-Length` が読めないか食い違う・宣言した本文の
   長さ（`Content-Length` が無ければ 0）が読み取り済みのバイト数と**違う**とき真（以前は「大きい」とき）。少なければ本文の残り、
   多ければ次の要求が届いている。`[route.security]` の断りとハンドラの 413 の条件も `!=` にした。
6. **413**（7）: `drain_request_body` は `BodyDrain`（`Done`・`TooLarge`・`Failed`）を返す。`handle_backend` の読み捨ての失敗は、
   `TooLarge` なら 413、`Failed` なら 400 を書く。Proxy-Wasm のローカル応答は応答を書いた後なので、どちらも読み捨てて閉じるだけ。

### 見直しの訂正（B-592・B-593）

- **(i) 記録の順**: B-593 の枝（`handle_backend` の読み捨ての失敗）は、400 を書いて読み捨ててから戻っていたので、記録が読み捨ての
  後（最長 2 秒後）になっていた。今は応答を書いて `defer_body_drain` を付けて戻り、要求の処理のループが 1 回だけ記録してから、
  閉じる箇所で読み捨てる。
- **(ii) B-592 の試験の「要求行の前の空行（TLS）」**: TLS の接続は veil が空行を読み切ってしまい、読み捨てが無くても通っていた
  （[B-592](B-592-h1-400-404-close-without-draining-body.md) の票にもそう書いてあった）。平文の接続の最初には置けない（要求行の形に
  見えない先頭は h2c の誤りとして断る）ので、普通の要求（200）の後ろに 128 KiB の空行を続ける場合に替えた。veil は 1 回に 64 KiB まで
  読み、空行が 8 KiB を超えたところで断るので、未読の空行が必ず残る。その枝の読み捨てを外した木で失敗することを確かめた（下の表）。
- **(iii) B-593 の試験**: 以前は見出しだけを先に送り、300ms 待ってから壊れたチャンクを送っていた。veil が見出しと壊れたチャンクを
  一緒に読むと、見出しの段のチャンクの検査（同じ 400・同じ記録）が答えても通るので、どちらの枝が答えたかを区別できなかった。
  今は 64 KiB のチャンクの後ろに壊れたチャンクを置いて一度に送る（見出しの段の検査は最初の読み取り〈64 KiB まで〉しか見ないので
  届かない）。B-593 の枝の書き込みを外した木で失敗することを確かめた。読み捨ての間も 1 秒ほど送り続け、その途中で 400 がもう記録
  されていること（(i)）も確かめる。

## 確認

自己完結型 E2E（`tests/standalone/route_preview_tests.rs`）。B-592 と同じ形（見出しと続き〈本文 64 KiB・次の要求 64 KiB 等〉を
一度に書き、応答を読まずに 300ms 待ってから接続の終わりまで読む。応答のステータスの並びが期待どおりで、最後まで読める〈RST に
ならない〉こと）。

- `b599_h1_closing_answers_are_delivered_while_the_rest_is_sent`: メトリクスへの本文付きの要求（200）・接続できない上流（502）・
  次の要求が続くルートの無い要求（404）・次の要求が続く `[route.security]` の断り（405）・Respond のルートへの 10 MiB を超える
  チャンク（413）。各ステータスが 1 回ずつ記録され、400 は記録されない。
- `b599_h1_cleartext_301_is_delivered_while_the_rest_is_sent`: `enable_secure_redirect = true` の平文のリスナーへ、本文付きの POST・
  4 KiB を超える見出し・次の要求が続く GET（どれも 301）。
- `b599_h1_wasm_local_response_is_delivered_while_the_body_is_sent`（`wasm`）: 要求ヘッダの段で 403 を返すモジュールのルートへ、
  最初の読み取りより後ろに壊れたチャンクがある本文・10 MiB を超えるチャンク（読み捨ての失敗）・`Connection: close`・HTTP/1.0。
- `b592_h1_closing_errors_deliver_the_answer_while_the_body_is_sent`（(ii) の場合を替えた）・`b593_h1_failed_body_drain_answers_400`
  （(i)・(iii)）。
- 単体: `drain_request_body_returns_pipelined_bytes`（`TooLarge`・`Failed` を足した）・
  `unread_body_may_follow_sees_the_body_and_pipelined_requests`・`redirect_leftover_may_follow_sees_the_body_and_pipelined_requests`。

aofish の WSL、debug ビルド、2026-12-09。「修正の前」は B-600・B-601 の修正と B-599 の試験を入れ、B-599 の修正（`src/` の差分）
だけを戻した木。

| 試験 | 修正の前（`full`） | 修正の後（`full`） | 修正の後（`full,epoll`） |
|---|---|---|---|
| `b599_h1_closing_answers_…` | **失敗**: メトリクス・502・404・405 は応答の後 `Connection reset by peer`。10 MiB を超えるチャンクは 400 | ok | ok |
| `b599_h1_cleartext_301_…` | **失敗**: 3 つとも 301 の後 `Connection reset by peer` | ok | ok |
| `b599_h1_wasm_local_response_…` | **失敗**: 4 つとも 403 の後 `Connection reset by peer` | ok | ok |
| `b593_h1_failed_body_drain_answers_400` | **失敗**: 読み捨ての途中の 400 の記録が 0（(i)） | ok | ok |
| `b592_h1_closing_errors_…` | ok（B-592 の修正は入っている） | ok | ok |

試験が枝を区別することの確認（修正の後の木から 1 か所だけ外す）:

| 外したもの | 結果 |
|---|---|
| 要求行の前の空行の枝の読み捨て（(ii)） | `b592_…` が**失敗**: 「leading newlines after a request」で `Connection reset by peer` |
| B-593 の枝の 400 の書き込み（(iii)） | `b593_…` が**失敗**: 400 が書かれない（見出しの段の検査は答えない） |

修正の後の木で、単体 3 件と `cargo test --test standalone_e2e --features full -- b555 b557 b579 b580 b590 b591 b592 b593 b599 b600 b601`
（15 passed）。

### 確認（見直しの後。2026-12-09、fix/v0120-wave10-review-fixes）

- 接続できない上流のポートは、bind だけして listen しないソケットで持っておく（`RefusingPort`、`tests/standalone/mod.rs`。以前は
  `free_port` の番号を空けておくだけで、同じ機械の別の試験のプロセスの veil がそのポートで待ち受け得た）。B-626 の見直し 5:
  bind だけのソケット宛ての SYN に RST を返すのは Linux・FreeBSD で、OpenBSD・NetBSD は黙って捨てる（接続は拒まれず、veil は
  接続の期限〈10 秒〉の後に 504 を返し、この試験の 3 つの「上流へつながらない」場合が OpenBSD・NetBSD のゲストで毎回 502 でなく
  504 で落ちた。NetBSD では veil のログにその番号への `Proxy connect timeout` が 10 秒おきに 3 回出ていた）。
  `RefusingPort::reserve` は bind の後に 1 回つないでみて（300ms の内）、拒まれたときだけソケットを持ち、拒まれなければ閉じて
  空いている番号を閉じたまま返す（unix 以外と同じ。その OS では番号を持っておけない）。
- `b599_h1_closing_answers_…` に TLS の上流（`https://`）へつながらない 502 を足した（`proxy_https_pooled` の接続の失敗の
  `write_gateway_error`）。メトリクスの 502 は 2。
- `b599_h1_silent_upstream_answers_exactly_one_504`（新しい試験）: 接続を受けて応答しない上流（見出しを受けたら 20 秒黙る記録の上流）
  へ、平文の上流・TLS の上流・HTTPS のクライアントの 3 つを並べて送り、応答の見出しを待つ上限（`BACKEND_HEADER_TIMEOUT`、10 秒。
  設定は無い）の後に 504 がちょうど 1 つ返り、接続が終わりで閉じ、メトリクスの 504 が 3・502 が 0（以前の共通の E2E は「502 か 504」を
  受け入れていた）。上限が設定できないので約 10 秒掛かる。
- `b593_h1_failed_body_drain_answers_400` の書き手は、回数でなく印で止める（記録を見終えたら止める。回数で止めると、書き手が遅れた
  ときに veil の読み捨ての上限〈200ms・2 秒〉と行き違い、閉じた接続へ書いて RST になり得た）。
- `unread_body_may_follow_sees_the_body_and_pipelined_requests` を unix だけの試験のモジュールから出した（`body_predicate_tests`。
  Windows の nightly の単体試験でも走る）。単体 `body_drain_refusal_maps_each_outcome`（読み捨ての結果の写し方: 読み切った・413・400）を
  足した（`handle_backend` の写しを `body_drain_refusal` に切り出した）。

### 確認の結果

aofish の WSL、debug ビルド、2026-12-09。見直しの後の木（64bf1fa8 + 見直しの変更）。

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`cargo check --no-default-features --features http2`、`cargo doc --no-deps --no-default-features
  --features full,api`（`RUSTDOCFLAGS=-Dwarnings`）が通った。
- 単体（`--lib`）は `full` で 1615・`full,epoll` で 1573、`integration_tests` は 63、`standalone_e2e` は `full`・`full,epoll` とも 162、
  どれも通った。
- 新しい・変えた試験（`standalone_e2e` の `b592 b593 b599 b600 b601 b602 b626 b628 b632`）を io_uring で 20 回・epoll で 10 回、どれも
  通った。
- 修正を外した木で、試験が落ちることを確かめた（見直しの後の木から、表の箇所だけを戻した。E2E は io_uring、`--test-threads 3`）:

| 戻したもの | 落ちた試験と様子 |
|---|---|
| `write_gateway_error` の `defer_body_drain()` | `b599_h1_closing_answers_…`: つながらない上流（平文・TLS）の 502 を最後まで読めない（66 バイトの後に `ECONNRESET`） |
| `write_gateway_error` の 504 の応答（504 を 502 の応答にする） | `b599_h1_silent_upstream_answers_exactly_one_504`: 平文の上流・TLS の上流・HTTPS のクライアントの 3 つとも 502 |
| `handle_backend` の断りの応答を書く 1 行（B-593） | `b593_h1_failed_body_drain_answers_400`（400 が書かれない）、`b599_h1_closing_answers_…` の上限を超える chunked（413 が届かない） |
| `body_drain_refusal` の `Failed` を 413 に | 単体 `body_drain_refusal_maps_each_outcome` |

## ホットパス

受け付ける要求の経路は変わらない。

- 足した読み捨て・記録・印は全部、断る・閉じる枝の中（メトリクス・管理 API の応答、ルートの無い 404、`[route.security]` の断り、
  ハンドラの 413、Proxy-Wasm のローカル応答で閉じる枝、`handle_backend` の読み捨ての失敗、`write_gateway_error`、301）。
- 平文の 301 は、本文の無い要求も通る経路（リダイレクトのリスナーの全部の要求）なので、足したのは解析済みのヘッダの名前の比較だけ。
- `drain_request_body` の戻り値は `bool` から 3 つの値の列挙になっただけ（本文を読まないルートの読み捨ての繰り返しは同じ）。

## 関連

- B-102・B-555・B-580・B-590・B-592・B-593・B-600（`defer_body_drain`）・B-601（読み捨てが譲る）

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。

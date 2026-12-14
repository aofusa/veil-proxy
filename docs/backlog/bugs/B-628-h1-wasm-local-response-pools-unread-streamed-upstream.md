# B-628: HTTP/1.1 で、溜めない上流の応答を Proxy-Wasm が応答ヘッダの段で置き換えると、本文を読んでいない上流の接続をプールへ戻す

**状態: 修正済み（2026-12-09、fix/v0120-wave10-review-fixes）**

（2026-12-09 に B-600〜B-602 の見直しで報告された。修正の前の木で、自己完結型 E2E で再現した）

## 事象

- `proxy_request_buffered`（`src/proxy/buffered.rs`）は、`buffering = "adaptive"` で応答の `Content-Length` が `adaptive_threshold` を
  超える（chunked・長さ不明を含む）と、本文を溜めずに流す（`BufferedBodyResult::Stream`。B-296）。このとき上流の本文は、最初の
  読み取りに入った分のほかは、まだ読んでいない。
- 応答ヘッダの段の Proxy-Wasm のローカル応答（`send_local_response`。B-300）は、溜めた応答と同じく `backend_wants_keep_alive`
  （上流が `Connection: close` を付けていないか）で上流の接続をプールへ戻していた。`Stream` のときは本文の残りが接続に残ったまま
  戻った。
- 同じワーカーの次の要求がその接続を取り出すと、本文の残りを応答の見出しとして読み、502 になる。冪等な要求は F-177 で新しい
  接続へ送り直すので、クライアントには見えにくい（`veil_retry_total{result="stale_connection"}` が増える）。冪等でない要求
  （POST 等）は 502 になる。
- 平文の上流では、取り出すときに 1ms 以上アイドルなら `MSG_PEEK` で未読のデータを見て捨てる（B-93）ので、すぐ次の要求が来た
  ときだけ当たる。TLS の上流は未読のデータで捨てない（NewSessionTicket が残り得る）ので、いつでも当たる。

## 規則（ほかの出口の見直し）

上流の接続をプールへ戻すのは、応答を区切り（`Content-Length`・chunked の終端・本文の無い応答）まで読んだときだけ。HTTP/1.1 の
中継の出口を見直した（修正の後の木）:

| 出口 | 応答の本文 | プールへ戻すか |
|---|---|---|
| `proxy_request_buffered` の応答ヘッダの段のローカル応答（溜めた応答） | メモリ・ディスクへ区切りまで読んだ | 戻す（B-244 の `reusable`） |
| 同（溜めない応答 `Stream`） | 読んでいない | **直した**: 戻さない |
| `proxy_request_buffered` の応答本文の段のローカル応答（Wasm の本文の段は常に溜める） | 区切りまで読んだ | 戻す |
| `proxy_request_buffered` の最後（溜めた・流した応答を書いた） | 区切りまで読んだ（流した応答は区切りどおりに流し終えたときだけ） | 区切りまで読めたときだけ戻す（B-244） |
| 溜めた応答をクライアントへ書けなかった（B-602 の見直しで `Answered(…, backend_wants_keep_alive, true)` に戻した） | 区切りまで読んだ | 戻す |
| `transfer_response_with_compression`・`transfer_https_response_with_compression` の応答ヘッダの段のローカル応答 | 読んでいない | 戻さない（以前から `false`） |
| `transfer_compressed_response` の Wasm のローカル応答 | 区切りまで読んだ（本文を集めてから段を呼ぶ） | 区切りまで読めたときだけ。`UntilClose`・余分なバイトは戻さない |
| splice の経路 | 区切りまで送った | `complete && !extra` のときだけ |
| 書き込みの失敗・期限切れ・上限（507）で途中でやめた | 途中まで | 戻さない |

## 修正

- `proxy_request_buffered` の応答ヘッダの段のローカル応答は、`backend_wants_keep_alive && !matches!(body_result, BufferedBodyResult::Stream { .. })`
  のときだけ上流の接続を戻す。

## ホットパス

ローカル応答の枝の中の判別 1 つだけ。受け付けた要求の経路は変わらない。

## 確認

自己完結型 E2E `b628_h1_wasm_local_response_on_a_streamed_answer_does_not_pool_the_upstream`（`tests/standalone/route_preview_tests.rs`、
`wasm` feature）。`threads = 1`、`buffering = "adaptive"`・`adaptive_threshold = 1024` のルートに、応答ヘッダに `x-deny` があれば 403 の
ローカル応答に置き換える WAT のモジュール。TLS の上流は `/w/big` に 32 MiB の本文と `x-deny`、`/w/small` に溜める小さな本文を返す。
`/w/big` が 403、続く `/w/small` が 200 `small` で、`veil_retry_total` が増えない（その接続を使わなかった）こと、上流が `/w/small` を
1 回だけ受けること。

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
| `proxy_request_buffered` の、溜めない本文（`Stream`）の上流の接続を戻さない条件 | `b628_…`: 続く `/w/small` を、本文を読み残した接続へ先に送った（`veil_retry_total{result="stale_connection"}` が 1） |

## 見直し: ディスクへ溢れた応答のファイル（2026-12-13、fix/v0120-wave10-review-fixes）

- 同じ枝（応答ヘッダの段のローカル応答）は、ディスクへ溢れた溜めた応答（`BufferedBodyResult::Disk`。`disk_buffer_path` があり、本文が
  `max_memory_buffer` を超えた）のファイルを消さずに返していた。stale-if-error で保存した応答を返す枝（上流の 502・504 の本文が溢れた）も
  同じ。ほかの出口（送った・書けなかった）だけが `remove_file` を呼んでいた（以前から）。1 回ごとに最大 `max_disk_buffer` のファイルが
  残り、繰り返すとディスクを埋める。v0.11.0 にも Proxy-Wasm の枝がある（`git show v0.11.0:src/proxy/buffered.rs` の `Err(resp)`）。
  stale-if-error の枝は B-492 で v0.11.0 の後に足したもの。
- ファイルの持ち主を 1 つにした: `write_to_disk` は `SpillFile`（`src/buffering/handler.rs`）を返し、落とすとファイルを消す（FS の
  プールへ投げて待たない〈`offload_detached`。`Drop` の中でもイベントループを塞がない〉）。`Disk` は `SpillFile` を持つので、どの経路で
  捨てても消える。出口ごとの `remove_file` は無くした（送った後も `file` を落として消す。以前は消し終えるまで待っていた）。書き込みの
  途中で失敗したファイルも消す（以前は作りかけが残った）。
- ホットパス: 溢れた応答（ディスクへ書く経路）だけ。メモリの応答は変わらない。
- 試験 `b628_h1_spilled_response_file_is_removed_when_the_body_is_not_sent`（`wasm`・`cache` feature）: `buffering = "full"`・
  `max_memory_buffer = 1024`・`disk_buffer_path` のルートで、4096 バイトの本文を Proxy-Wasm が 403 に置き換える場合と、保存した応答の期限を
  切らして上流が 4096 バイトの 502 を返す場合（`x-cache: STALE`）。退避先にディレクトリが作られた（溢れた）うえで、5 秒以内に `.buf` が
  無くなること。
- 確認の結果は B-626 の票の「確認の結果（2 回目）」。

## 見直し 2: 停止の前に削除を待つ（2026-12-13、fix/v0120-wave10-review-fixes の 3 回目の見直し）

- 上の見直しで削除を待たなくした（`offload_detached`）ので、ふつうの停止（SIGTERM）でも、最後に落とした `SpillFile` の削除が FS の
  プールの列に残ったままプロセスが終わり得た（`run_server` はワーカーを join し、アクセスログを書き切って戻る。FS のプールは名前
  解決も受け持つので、止まった名前解決があると列が数秒進まない）。起動時に退避先を掃除はしないので、上流の応答の本文を持った
  `.buf` が残り続けた。以前（削除を待っていた）は、停止の猶予の間に終わった接続のファイルは消えていた。
- `offload_detached` で投げて、まだ終わっていない仕事を数え（`runtime::offload` の `DETACHED_JOBS`。ハンドラ用プールの
  `HANDLER_JOBS`〈B-467〉と同じ形: 閉包へ移した印を落とすと減らす。実行せずに捨てた閉包も数え終わる）、`run_server` がワーカーを
  join した後に `wait_detached` で 0 になるのを最長 2 秒待つ（2 ミリ秒ずつ眠って数を見る。待ち切れなければ警告を 1 行出して進む）。
- 費用: 投げるたびに共有の数への加算・減算が 1 回ずつ（投げるのは溢れた応答のファイルの削除だけで、要求ごとには通らない）。停止の
  最後に最長 2 秒。
- 試験: 単体 `wait_detached_waits_for_queued_and_running_jobs`（`src/runtime/offload.rs` の `b628_tests`）: 300ms 眠る仕事を投げ、
  20ms の上限では `false`、待てば `true` で仕事が終わっている。panic した仕事も終わりとして数える。
- 確認の結果は B-626 の票の「確認の結果（3 回目）」。

## 見直し 3: capability mode で眠る（2026-12-13、fix/v0120-wave10-review-fixes の 4 回目の見直し）

- 見直し 2 の `wait_detached`（`src/runtime/offload.rs`）は `std::thread::sleep` で眠った。FreeBSD の capability mode（`cap_enter`）
  では std の `sleep` が使う `clock_nanosleep` が `ECAPMODE` で失敗し、std の中で panic する（F-123。背景のスレッドは
  `server::cap_safe_sleep` で眠る規則。[docs/dev/runtime-and-platforms.md](../../dev/runtime-and-platforms.md)）。停止の最後に、
  溢れたファイルの削除が残っていると `run_server` のスレッドが panic する（数が 0 なら眠らないので、残っていたときだけ）。投げる
  のは溢れたファイルの削除だけで、capability mode では今はそのファイルを作れない（B-672）ので、まだ当たらない（B-672 を直すと
  当たる）。
- 待つループを `runtime` から外し、`run_server`（`src/entry.rs`）に置いた: `offload::detached_jobs()`（数を読むだけ）が 0 になるまで、
  2 ミリ秒ずつ `server::cap_safe_sleep` で眠る（最長 2 秒。待ち切れなければ今までどおり警告を 1 行出して進む）。`src/runtime/` は
  `crate::server` に依存していない（`grep` で確かめた）ので、`runtime` から `server` を呼ぶ形にはしなかった。
- 試験: 単体 `detached_jobs_counts_queued_and_running_jobs`（`src/runtime/offload.rs` の `b628_tests`。`wait_detached_waits_…` を
  置き換えた）: 投げた仕事は投げた直後と実行中に数に入り、終わると外れる（panic した仕事も）。待つループそのものは FreeBSD の
  ゲストで確かめていない（capability mode の停止の試験は無い）。
- 同じ読みで、capability mode では溢れた応答をディスクへ書けないことにも気づいた（`write_to_disk` が退避先を絶対パスで開く）。
  B-672 に起票した（ここでは直さない）。

## 関連

- B-244（区切りまで読んだ接続だけ戻す）・B-296（adaptive の `Stream`）・B-300（応答ヘッダの段のローカル応答）・B-93（プールの生存確認）・
  F-177（再送）・B-615（同じローカル応答が上流のステータスで記録される）・B-602

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。

# B-619: B-588・B-589 の追い: 記録の材料のヘッダの表を 4 項目に絞る・試験の無い出口を試験する

**状態: 修正済み（2026-12-09、fix/v0120-h3-followups）**

（2026-12-09 起票。B-588・B-589 の見直しの確認済みの指摘。動きの誤りは無い。3 の CI への追加はこの作業の範囲外で、どこで
回せるかだけを書いた）

## 内容

1. **記録の材料を絞る**（`src/http3_server/mod.rs` の `StreamedLog` を作る箇所）。B-588 は `classify` が読んだ要求の
   ヘッダの表を丸ごとストリームの状態へ移して、ストリームが終わるまで持つ。記録が読むのは `:method`・`:path`・
   `:authority`・`user-agent` の 4 つだけ（メトリクスだけなら `:method` と `:authority`）。大きなヘッダ（上限 8,192 バイト・
   64 項目）を持つ長いストリームが多い接続では、読まれないヘッダを 1 ストリームあたり最大約 8 KB 持ち続ける
   （`initial_max_streams_bidi = 100` で 1 接続あたり約 1.1〜1.4 MB）。移すときに 4 項目だけを残す
   （`Vec::retain`。確保は無い。ほかのヘッダの解放は B-588 の前と同じ時点に戻る。記録のときの走査も 4 項目になる）。
   要求ごとの経路なので、交互 A/B（HTTP/3 の中継 3B・54KB、アクセスログあり・無し）と確保の数で差が無いことを確かめる。
2. **試験の無い出口**（`tests/standalone/route_preview_tests.rs`）。B-588 のコミットが挙げた 4 つの出口のうち、
   「接続の終わり」と「送れないままの期限」を通る試験が無い（利用者向けの文書は、接続を閉じられた要求も 1 回記録すると
   書いている）。「見出しの前に終わった要求は記録しない」を確かめる試験も無い。
   - HTTP/3 で見出しと本文の一部を受けた後、クライアントが接続を閉じる（`endpoint.close` → `wait_idle`）: 1 行
     （送ったステータス・そこまでの大きさ）。
   - h2c・HTTP/3 で、応答の見出しの前にリセット: その経路の行が増えない・メトリクスが増えない。
   - 送れないままの期限（B-487 の流量制御の試験）にアクセスログの確認を足す。
   - HTTP/3 のハンドラの流す応答（`send_api_stream`）の試験は `handler` の feature の単体テストだけで、CI のどのジョブも
     コンパイルしない → `tests/api/library_e2e.sh` に足すか、CI の `handler` の試験に入れる。
3. **大きさの確認を厳密にする**。新しい試験の `"resp_body_size":5` のような確認は前方一致で、50〜59 も通る。数として
   読んで比べる（同じ試験の `req_body_size` は既にそうしている）。

## 修正

（この節の行番号は f483b4a1〈第 1 回の修正を入れた木〉のもの。2026-12-12〜13 の見直しの変更で動いている）

1. **記録の材料を絞る**: `StreamedLog::new`（`src/http3_server/streaming.rs:185`）が、`classify` から移した要求のヘッダの表を
   `Vec::retain` で `:method`・`:path`・`:authority`・`user-agent`（大文字小文字を区別しない）の 4 つにしてから持つ
   （`mod.rs:1905` が呼ぶ）。確保は無い（`retain` は詰めるだけで、外したヘッダの名前と値の `Vec` をここで解放する。B-588 の前と
   同じ時点）。記録（`log_streamed_request`）の走査も 4 項目になる。
2. **試験の無い出口**（自己完結型 E2E。`tests/standalone/route_preview_tests.rs`・`protocol_parity_tests.rs`）:
   - `b619_h3_connection_close_after_head_is_logged_once`: HTTP/3 の POST（本文 `part`）の応答の見出しと `hello` を受けた後、
     クライアントが接続ごと閉じる（`endpoint.close` → `wait_idle`。ストリームは開いたまま）。アクセスログに 1 行（200・
     要求の本文 4・応答の本文 5・method・user_agent）、`veil_proxy_http_requests_total` の 200 が 1。`Drop for Http3Handler` の出口。
   - `b619_reset_before_head_is_not_logged`: 本文の終わりまで応えない上流へ、h2c（本文 `part` の後）と HTTP/3（本文 `part` の後・
     本文を何も送らずに〈B-616 の経路〉）の POST を送って 700ms 後にリセットし、後から送る HTTP/1.1 の要求がアクセスログに出るのを
     待ってから、リセットした要求の行が無いこと・メトリクスに数えたのが後の要求の 1 つだけであることを確かめる。
   - `b487_stalled_clients_release_upstream_after_write_timeout`（`protocol_parity_tests.rs:1161`）にアクセスログを足し、送れない
     ままの期限で打ち切った HTTP/3 の要求（`/b487/h3`）が 200・GET・送った本文（0 より大きい）で 1 行載ることを確かめる
     （`check_stalled_bodies` の出口）。
   - 送り直しの状態を通った決まった応答・見出しの記録は B-617 の E2E（`b617_blocked_responses_reach_the_client_after_credit_returns`）。
3. **ハンドラの流す応答の単体試験**（`src/http3_server/request_task.rs` の `api_stream_closed_after_head_returns_sent_bytes`。
   `cfg(feature = "handler")`）を回せる所（CI は変えていない）: `handler` を入れて lib の試験をコンパイルするジョブは今は無い
   （ci.yml の lib の試験は `--features full`、mesh のジョブは `full,mesh-istio,mesh-linkerd`、docs のジョブは `full,api` で
   `cargo doc` と `cargo test --doc` だけ。`tests/api/library_e2e.sh` は `--features "$FULL,handler"` で `--test library_startup` だけ）。
   足すなら (a) `library_e2e.sh` の `library_startup` の隣に `cargo test $NODEF --features "$FULL,handler" --lib -- api_stream_`
   （同じ feature の組で依存のビルドを共有する。リリース前に手元で回す）か、(b) ci.yml の docs のジョブ（`full,api` を既に
   コンパイルしている）に `cargo test --lib --no-default-features --features full,api -- http3_server::request_task` を足す。
   この作業では aofish で (a) の形で 1 回回した（下の「確認」）。
4. **大きさの確認を厳密にする**: アクセスログの JSON の数の項目を読む `access_log_u64`（`tests/standalone/parity.rs:76`）と、
   ステータス・要求の本文・応答の本文の 3 つを数として比べる `assert_access_log_sizes`（`route_preview_tests.rs:2789`。2026-12-12 に誤った行〈3444〉を直した）を足し、
   `b588_h3_streamed_requests_are_logged_once`・`b589_reset_after_head_is_logged_once` の `"resp_body_size":5` のような前方一致を
   置き換えた（新しい試験も同じ形）。

## ホットパス

- `StreamedLog::new` の `retain`: 本文を待たずに中継する要求ごとに 1 回、アクセスログかメトリクスが有効なときだけ（どちらも
  無効〈既定〉なら以前どおり表をここで捨てる）。ヘッダの数（上限 64、普通は 5〜15）の名前の比較と詰め。確保は無く、外した
  ヘッダの解放（名前と値の `Vec`。B-588 の前と同じ数で、時点も同じ）をここで行う。記録のときの走査は 4 項目になる。
- 試験だけの変更（2〜4）はデータプレーンに触れない。

## 確認（2026-12-09、aofish〈Windows の WSL2〉。io_uring と epoll）

- 修正を戻した最終の木（`retain` をやめる・記録の `resp_status == 0` の除外を外す・応答の本文の大きさを 10 倍に数える・`Drop`
  と `check_stalled_bodies` の記録の呼び出しを外す）で、試験がそれぞれの所で失敗した:
  - 単体 `b619_streamed_log_keeps_only_the_recorded_fields`: 残した表に `:scheme`・`cookie` 等が入る。
  - `b588_h3_streamed_requests_are_logged_once`: `/s/get` の (status, resp_body_size) が (200, 20)（正しくは 2）。
  - `b589_reset_after_head_is_logged_once`: (200, 4, 50)（正しくは応答の本文 5）。
  - `b617_blocked_responses_reach_the_client_after_credit_returns`: `/big/a` の応答の本文が 10485760（正しくは 1048576）。
  - `b619_reset_before_head_is_not_logged`: リセットした `/q/b619-h3-part` が status 0 で 1 行載る。
  - `b619_h3_connection_close_after_head_is_logged_once`: 行が無い（`Drop for Http3Handler` の出口）。
  - `b487_stalled_clients_release_upstream_after_write_timeout`: `/b487/h3` の行が無い（`check_stalled_bodies` の出口）。
- 基点の木: b619 の 2 つの自己完結型 E2E と b588・b589 は B-588・B-589 の動きの見張りなので基点でも通る（修正の前の証拠では
  ない。動きの誤りは無いチケット）。
- 修正の後: 通る。繰り返し（io_uring 20 回・epoll 10 回）は [B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)
  の「確認」と同じ組。`b487_stalled_clients_release_upstream_after_write_timeout` は io_uring 5 回・epoll 3 回通った。
- ハンドラの単体試験: aofish で `cargo test --lib --features full,handler -- api_stream_` を 1 回、
  `api_stream_closed_after_head_returns_sent_bytes` が通った（1 passed）。CI には足していない（上の 3）。
- 性能（アクセスログを有効にした回を含む）: [B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md) の「確認」。

## 関連

- [B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md)・
  [B-589](B-589-requests-reset-after-response-head-not-logged.md)・
  [B-606](B-606-requests-ending-before-response-head-recorded-inconsistently.md)（方針）

# B-619: B-588・B-589 の追い: 記録の材料のヘッダの表を 4 項目に絞る・試験の無い出口を試験する

**状態: 未着手（2026-12-09。B-588・B-589 の見直しの確認済みの指摘。動きの誤りは無い）**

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

## 関連

- [B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md)・
  [B-589](B-589-requests-reset-after-response-head-not-logged.md)・
  [B-606](B-606-requests-ending-before-response-head-recorded-inconsistently.md)（方針）

# B-596: gRPC のヘルスチェックが、完結した応答の後の RST_STREAM(NO_ERROR) を不健全と数える

**状態: 修正済み（2026-12-09、ブランチ `fix/v0120-b596-grpc-health-rst`）**

## 事象

単体試験 `upstream::tests::grpc_health_check_over_tls_follows_alpn`（`src/upstream.rs`）が、CI で間欠的に落ちた。
落ち方はいつも同じで、`assert_eq!(perform_grpc_health_check(..), serving, "ALPN h2 serving true")`
（`left: false`・`right: true`。最初の組の ALPN `h2`・`serving = true`）。

- 2026-12-08 の nightly（run 47999109965、コミット 3dd04ff3、ジョブ `unit (macos)`）。同じコミットの再実行は通った。
- 次の統合ブランチの nightly の `unit (macos)` で 1 回。
- 2026-12-09 の main の CI（run 48253535807、ジョブ `mesh features (unit + xDS fixtures)`、Linux）で 1 回。

当初は、macOS のランナーの遅さ（TLS のハンドシェイクが 5 秒の期限に掛かる）か試験のサーバの準備の待ちと見て、
原因を特定できなかった。

## 原因

試験のせいだけではなく、製品の不具合だった。

- `grpc_health_check_over_h2`（`src/upstream.rs`。TLS の ALPN `h2` と h2c の両方が使う、ヘルスチェック用の最小の
  ブロッキングな HTTP/2 クライアント）は、プリフェース・SETTINGS・HEADERS・DATA(END_STREAM) を別々に書いてから、
  フレームを読むループで応答を待つ。応答の END_STREAM を見ると `end = true` にするが、内側のフレームのループは
  バッファに溜まっている後ろのフレームを見続け、`GoAway`・`RstStream` で `Ok(false)`（不健全）を返していた。
- サーバは、要求の本文（DATA）を読み終える前に応答を終えてよい。その場合は応答の後に RST_STREAM(NO_ERROR) を送って
  「要求の残りは送らなくてよい」と伝える（RFC 9113 8.1.1）。`h2` クレート（0.4.19）の `maybe_cancel`
  （`src/proto/streams/streams.rs`）はこのとおりに送る。試験のサーバ（`spawn_tls_grpc_health_server`）は要求の HEADERS が
  届いた時点で応答を始めるので、クライアントの DATA をまだ処理していないと、線の上は
  HEADERS・DATA・トレーラ(END_STREAM)・RST_STREAM(NO_ERROR) の並びになる。RST_STREAM がトレーラと同じ `read` で届くと、
  ヘルスチェックは完結した SERVING の応答を不健全にしていた。
- 失敗するのは「h2 かつ serving = true」の組だけ（`serving = false` は `saw_not_serving` で元から false）で、観測した
  全件と合う。
- 影響: 完結した応答の後の合法な RST_STREAM(NO_ERROR) が同じ読み取りで届くと、健全な gRPC のバックエンド（または、
  早く応える前段）が不健全と報告される。TLS の経路と h2c の経路（`perform_grpc_health_check_h2c`）の両方。

## 修正

`grpc_health_check_over_h2` の内側のフレームのループで、フレームを処理して `offset` を進めた直後に、`end` なら
`break` する。応答のストリームが終わった後のフレームは見ず、判定は完結した応答だけで行う。応答の前（END_STREAM の前）の
RST_STREAM・GOAWAY は従来どおり不健全。割り当て・待ち時間・関数の署名は変えない。

## 試験

`src/upstream.rs` の試験モジュールに足した（台本どおりに 1 回の書き込みで応える h2c のサーバ
`spawn_h2c_scripted_server`。受理・読み取りは期限付きで、スレッドは join する）。

- `grpc_health_check_h2c_ignores_rst_stream_after_complete_response`: SETTINGS・応答 HEADERS・DATA(SERVING)・
  トレーラ(END_STREAM、`grpc-status: 0`)・RST_STREAM(NO_ERROR) を 1 回の書き込みで返し、健全になること。
  修正を外すと `false` になって落ちる（確認した）。
- `grpc_health_check_h2c_rst_stream_before_response_end_is_unhealthy`: SETTINGS・応答 HEADERS の後、END_STREAM の前に
  RST_STREAM(CANCEL) を返し、不健全になること（修正の前後で通る。応答の前の RST_STREAM の挙動を固定する）。
- 既存の `grpc_health_check_over_tls_follows_alpn` は変えていない。

## 確かめていないこと

- macOS の実機・CI での再現の確認（原因は Linux の試験とコードの読みで特定した。macOS の nightly で落ちなくなることは、
  今後の nightly で見る）。
- 本物の `h2` クレートのサーバが RST_STREAM を同じ読み取りに載せる並びの再現そのもの（タイミング依存。決定的な試験は
  同じ並びを台本で作っている）。

## 関連

- B-486（TLS の gRPC のヘルスチェックの ALPN）・F-346（nightly の Windows・macOS の単体試験）・F-339（v0.12.0 の挙動の変更の表）

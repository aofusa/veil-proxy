# B-687: HTTP/2 の GOAWAY の後の読み捨て（`close_with_goaway`）が、close_notify を送った後の rustls へ受信を渡す

**状態: 未着手（2026-12-14。B-626 の見直し 5〈fix/v0120-wave10-review-fixes〉の差分のレビューで、コードの読みで見つけた。再現はしていない。v0.10.0 から）**

## 事象（コードの読み）

- `Http2Connection::close_with_goaway`（`src/http2/connection.rs`）は、GOAWAY を送り、`self.stream.shutdown()`（ユーザー空間の
  TLS〈rustls〉では close_notify を送って送信側を閉じる）を呼んだ後、500ms・64 KiB の上限で `fill_read_buf` を繰り返して
  読み捨てる（未読のデータを残して閉じると RST になり、相手が GOAWAY を読む前に捨てられ得る。B-102）。`fill_read_buf` は
  ストリームの `read` を呼ぶので、ユーザー空間の TLS の接続では受信が rustls の復号へ渡る。
- 呼ぶのは、アイドルタイムアウトと graceful shutdown（`src/proxy/h2.rs` の `timeout_idle` の満了。B-119・F-187）と、不正な
  プリフェースの拒否（`Http2Connection::handshake` → `reject_invalid_preface`。RFC 9113 §3.4。h2spec 3.5/2）。
- rustls 0.23 は close_notify を送ると「致命的なアラートを送った」印を立て（`send_close_notify` が `sent_fatal_alert` を立てる）、
  その後に壊れたレコード（復号できない・種類の不正・長すぎる）を受けると `send_fatal_alert` の
  `debug_assert!(!self.sent_fatal_alert)` で panic する。HTTP/1.1 の閉じる前の読み捨て（`CloseDrain::run` →
  `lingering_drain_before_close`）で同じ形を直した（B-626 の見直し 4 の 3: ユーザー空間の TLS の接続は復号せずに生のソケットを
  読み捨てる）が、HTTP/2 のこの読み捨ては直していない。

## 影響（読みからの推定）

- debug ビルドだけ: GOAWAY の後に相手が壊れたレコードを送ると、その接続のタスクが panic する（`CatchUnwindFuture` が捕まえて
  そのタスクだけが終わり、ワーカーは残る見込み。ログに panic が残る）。HTTP/1.1 の場合は修正を外した木でそうなった
  （B-626 の票の「確認の結果（4 回目）」）。
- release ビルド: panic しない（`debug_assert!`）。捨てるデータを復号する手間が無駄になるだけ（上限 64 KiB）。
- 平文（h2c）と kTLS の受信は rustls を通らないので関係しない。

## 直す向き

- `shutdown()` の後の読み捨ては、ストリームがユーザー空間で復号する（`decrypts_in_user_space`）ときは生のソケットを読む
  （`lingering_drain_before_close` と同じ形。`ServerTls::get_mut()` の `TcpStream` を読む。見るのは EOF だけ）。
- 平文（h2c）と kTLS はストリームの `read` のまま（kTLS は制御のレコードで EIO を返すので TLS を知る読み取りが要る）。
- 上限（500ms・64 KiB）は変えない。
- h2spec 3.5/2（不正なプリフェースに GOAWAY）が今までどおり GOAWAY を受けること。
- `Http2Connection<S>` はストリームの型について汎用なので、生のソケットへの道をストリームの trait に足す（ユーザー空間の TLS
  だけが生のソケットを返し、ほかは今までどおりストリームを読む）か、呼び出し側で読み捨てる。読み捨ては `read_buf`
  （`buf_start`・`buf_end` を毎回 0 に戻している）を使わず、プールのバッファで読めばよい。
- 試験は HTTP/1.1 の `b626_h1_garbage_after_a_tls_close_does_not_take_the_worker_down` と同じ形にできる見込み: TLS（ALPN h2）で
  不正なプリフェースを送り、GOAWAY と close_notify を読んでから、閉じずに生のソケットへ壊れたレコードを書く。debug ビルドの
  veil のログに panic が無いこと・同じワーカー（`threads = 1`）が次の接続に答えること・閉じずに待っても RST が届かないこと。

## 関連

- B-626（見直し 4 の 3: HTTP/1.1 の読み捨てで同じ形を直した）・B-102（閉じる前の読み捨て）・B-119・F-187（アイドルタイムアウトと
  graceful shutdown の GOAWAY）・B-601（読み捨てが譲ること）

## メタ

- 実装・仕様変更時は README と利用者向けドキュメントを同じ変更単位で更新する。規則・教訓は [docs/dev/](../../dev/README.md) へ書く（[AGENTS.md](../../../AGENTS.md) は不変の憲章で、書き換えない）。
- AI が生成する作業ログ・レポートは **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。

# B-687: HTTP/2 の GOAWAY の後の読み捨て（`close_with_goaway`）が、close_notify を送った後の rustls へ受信を渡す

**状態: 修正済み（2026-12-22、fix/v0120-b687-h2-goaway-drain。B-626 の見直し 5〈fix/v0120-wave10-review-fixes〉の差分のレビューで、コードの読みで見つけた。v0.10.0 から）**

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

## 影響（起票のときの読み。変異の実行で、そのとおりだった）

- debug ビルドだけ: GOAWAY の後に相手が壊れたレコードを送ると、その接続のタスクが panic する（`CatchUnwindFuture` が捕まえて
  そのタスクだけが終わり、ワーカーとほかの接続は残る。ログに panic が残る）。HTTP/1.1 の場合は修正を外した木でそうなった
  （B-626 の票の「確認の結果（4 回目）」）。
- release ビルド: panic しない（`debug_assert!`）。捨てるデータを復号する手間が無駄になるだけ（上限 64 KiB）。直した後に変わる
  動きは、壊れたレコードの後も上限まで読み捨てる点だけ（直す前は復号の誤りでそこで閉じた）。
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

## 直し方（2026-12-22）

- ストリームの trait（`runtime::io::AsyncReadRent`）に `socket_under_user_space_tls()` を足した。既定は `None`（今までどおり
  `read` で読み捨てる）。`KtlsServerStream`・`SimpleTlsServerStream` は、HTTP/1.1 の読み捨てと同じ述語
  （`decrypts_in_user_space`）が `true` のときだけ中の `TcpStream` を返す。`BufferedStream` は中の接続に渡す。
- `close_with_goaway` は、`shutdown()` の後、これがソケットを返せばそのソケットを、返さなければストリームを読み捨てる
  （`discard_input`）。読み捨ては、もう読み込みに使わない接続の `read_buf` で読む（プールからもう 1 本借りない）。上限（500ms・
  64 KiB）は同じ。
  ユーザー空間の TLS では、64 KiB は復号する前のバイト数で数える。
- 要求の経路（フレームの読み書き）には何も足していない。
- `Http2Connection` を使うメッシュ（`src/mesh/`）の受け口も同じ経路で直る。

## 試験

- 自己完結型 E2E（`tests/standalone/route_preview_tests.rs`。どちらも 2 種類の壊れたレコードを送り、veil のログに `panicked` が
  無いことを見る）:
  - `b687_h2_garbage_after_an_invalid_preface_goaway_does_not_panic`: 不正なプリフェースの GOAWAY（PROTOCOL_ERROR）の後。同じ
    ワーカーが次の接続に答えること・閉じずに 800ms 待っても RST が届かないことも見る。
  - `b687_h2_garbage_after_an_idle_goaway_does_not_panic`: 次の要求を待つ接続の GOAWAY（NO_ERROR）の後。アイドルタイムアウトは
    60 秒の定数なので、同じ待ちの満了で同じ GOAWAY を送る graceful shutdown（SIGTERM）で出させる。
    終了コード 0 も見る。RST は合否にしない（GOAWAY の時刻が揺れ、混んだ機械では壊れたレコードが読み捨ての後に届き得る。届か
    なかった回は veil を起動し直してやり直す。5 回まで）。
- 単体 `b687_goaway_drain_reads_the_stream_up_to_the_limit`: 生のソケットを返さないストリームは、送信側を閉じた後にストリームの
  `read` で読み捨て、64 KiB を超えたところでやめる。

## 確認の結果

- 直す前の形（`socket_under_user_space_tls` の枝を外してストリームの `read` で読み捨てる。dev-check 50973748589、debug ビルド）では、
  E2E の 2 本とも veil のログの `panicked`（試験の `a task panicked`）で落ちた。panic は rustls 0.23.46 の `common_state.rs:638` の
  `assertion failed: !self.sent_fatal_alert` で、2 種類のレコードのどちらでも起きた（4 接続で 4 回）。読みからの推定のとおり、
  接続のタスクだけが落ち、同じワーカーは次の接続に答えた。
- 直した木: E2E の 2 本と HTTP/1.1 の `b626_h1_garbage_after_a_tls_close_does_not_take_the_worker_down` は `full`（50973316756）・
  `full,epoll`（50973324124）とも 20 回続けて成功。`http2::` の単体 117 件は `full`（50973741654）・`full,epoll` の 20 回
  （50974052913）・`http2` だけ（50974565785）で成功。
- clippy: `full`（50973309574）・`full,epoll`（50974038377）・`full,mesh-istio,mesh-linkerd`（50973733757）・feature なし
  （50974572130）は成功。`http2` だけ（50974044997）は、この変更と関係の無い `src/proxy/h2.rs` の `unreachable call` 4 件
  （B-752）で落ちる。
- 見直しの後（923bbb31。`read_buf` で読み捨てる・試験のやり直し）: E2E の 3 本は `full`（50985487960）・`full,epoll`（50985495286）とも
  20 回続けて成功。`http2::` の単体 117 件（50986328976）、clippy の `full`（50986437420）・`full,epoll`（50985480962）も成功。
  生のソケットを読む枝を外した木（50986313718）では、新しい E2E の 2 本とも同じ `a task panicked` で落ちた（4 接続で 4 回の
  `assertion failed: !self.sent_fatal_alert`）。
- 確かめていないこと: h2spec 3.5/2（nightly で見る）・FreeBSD / macOS / Windows の実機・アイドルタイムアウト 60 秒の満了そのもの。

## 関連

- B-626（見直し 4 の 3: HTTP/1.1 の読み捨てで同じ形を直した）・B-102（閉じる前の読み捨て）・B-119・F-187（アイドルタイムアウトと
  graceful shutdown の GOAWAY）・B-601（読み捨てが譲ること）
- B-772（平文の h2c の読み捨てが効いていない: `TcpStream` の `shutdown` が `SHUT_RDWR`）
- B-773（HTTP/2・HTTP/3 の WebSocket のトンネルが、上流へ close_notify を送った後も復号を続ける。同じ panic の形。debug ビルドだけ）

## メタ

- 実装・仕様変更時は README と利用者向けドキュメントを同じ変更単位で更新する。規則・教訓は [docs/dev/](../../dev/README.md) へ書く（[AGENTS.md](../../../AGENTS.md) は不変の憲章で、書き換えない）。
- AI が生成する作業ログ・レポートは **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。

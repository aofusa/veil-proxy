# B-769: 上流の HTTP/2 の接続は、平文の出ない TLS のレコード（NewSessionTicket・KeyUpdate）だけを受けると、次の平文が届くまで新しい要求を書かない（HTTP/2 のサーバの側も、クライアントの KeyUpdate だけで応答の送信が止まる形）

**状態: 修正済み（2026-12-22、fix/v0120-b769-h2-tls-records-without-plaintext。ユーザー空間の TLS の接続。上流の側・サーバの側の
両方を、直す前の木で単体試験が落ちることで再現した。kTLS で受信する上流の接続の同じ形は、コードの読みで見つけただけで直して
いない〈下の「残り」〉。命令数の計測は統合のときに行う）**

**優先度: P2**

## 事象

HTTP/2 の接続のループ（上流のアクター `run_actor`〈`src/http2/upstream_mux.rs`〉と、クライアントの側の
`handle_http2_requests_with`〈`src/proxy/h2.rs`〉）は、ソケットの可読・通知・期限を同時に待ち、可読なら読み取りだけを `await`
する。ユーザー空間の TLS の `read` は平文が出るまで戻らず、受信の列が空になると**読み取りの中で**次の可読を待つ。届いたのが
平文の出ないレコードだけだと、その間は書き込み・通知・期限のどれも進まない。

再現（直す前の木。相手は rustls。順序は合図で決め、壊れているときだけ 10 秒の上限で落ちる）:

| 側 | 届くもの | 直す前 |
|---|---|---|
| 上流 | SETTINGS のやり取りの済んだアイドルの接続へ KeyUpdate だけ。その後に要求 | HEADERS が上流に届かず、要求は見出しの期限で失敗 |
| 上流 | 握手の直後の NewSessionTicket だけ（SETTINGS はまだ）。その後に要求 | 同上 |
| 上流 | NewSessionTicket と KeyUpdate だけ（要求なし） | アイドルの期限を過ぎても接続が閉じない |
| サーバ | 要求の処理中に、クライアントの KeyUpdate だけ。その後に応答ができる | 応答がクライアントに届かない |

止まりは相手が次の平文（どのフレームでも）を送ると解ける。途中までのレコード（大きなレコードの前半）で可読になったときも、
残りが届くまで同じ所で待っていた。

## 直し方

- 読み取りのトレイト（`AsyncReadRent`、`src/runtime/io.rs`）に `read_ready`（可読を見た後の読み取り）を足した。既定は `read`
  そのもの。ユーザー空間の TLS のストリーム 4 つ（`ktls_rustls`・`simple_tls` の両側）だけが、受信の列を空まで読んでも平文が
  出なければ、次の可読を待たずに `WouldBlock` を返す。`read` と `read_ready` の本体は定数の引数で分けた 1 つの関数で、違いは
  受信の列が空だったときの腕だけ。HTTP/1.1 などの `read` は変わらない。
- HTTP/2 の 2 つのループは `read_ready` で読む。`WouldBlock` は前から「読めなかった」として待ちへ戻る扱いなので、ループの側は
  呼ぶ関数だけを替えた。接続の始めの、プリフェースを待つ読み取りは `read` のまま（ほかに待つものが無い）。
- 先読みのある接続（`BufferedStream`）とメッシュの上流（`UpIo`）は、中の接続の `read_ready` へ渡す。
- **KeyUpdate への返事**: rustls は返事を次の書き込みの前まで手元に持つ。RFC 8446 §4.6.3 が求めるのは「次のアプリケーション
  データより前」なので、書かなくても相手は止まらず、準拠の誤りではない。ただし送るもののない接続では veil の鍵がいつまでも
  替わらないので、平文が出ずに戻るときに待たずに書く（`tls_writev::answer_records_now`。空の書き込みで送信待ちへ移し、
  `MSG_DONTWAIT` で書けるだけ書く。残りは次の書き込みが先に送る）。
  **送信待ちが残っている間は、次の返事を移さない。** 移すと、veil からの送信を読まないクライアントが KeyUpdate を送り続ける
  だけで送信待ちが上限なく伸びる（見直しで見つけた。rustls の送信待ちの上限は平文の書き込みにしか掛からず、KeyUpdate の回数の
  制限〈返事を求めないものも数え、32 回〉は空のアプリケーションデータ 1 つで戻るので、どちらも歯止めにならない）。rustls が
  手元に持つ返事は 1 つだけで、その間の KeyUpdate には返事を増やさない（まとめて 1 つで答えてよい。RFC 8446 §4.6.3）。
- **`WouldBlock` の後は、待ちへ直接戻る。** 平文が出ていなければストリームの状態は変わっていないので、2 つのループとも、
  フレームの処理・ストリームの走査・書き出し・アイドルの判定を通らずに、可読・通知・期限の待ちへ戻る。ただし待ちは可読を
  先に見るので、相手が途切れずに送り続けると通知・期限を見る番が来ない。平文の出ない読み取り 16 回に 1 回は 1 周を通す
  （`http2::QUIET_READS_PER_LAP`）。
  サーバの側（`proxy/h2.rs`）でこの 1 周が効くのは通知（応答の送信）だけで、アイドルの期限と見回りは待ちの中でしか見ない（平文を送り続ける相手でも同じ）。

### 空回りしない理由

`read_ready` が `WouldBlock` を返すのは、`read(2)` が `EAGAIN` を返した（受信の列が空になった）直後だけ。次の待ちは
`wait_readable_fd` で、どのバックエンドも待ち始めにその時点の状態を見る:

| バックエンド | 待ちの意味論 | 空の列での待ち |
|---|---|---|
| io_uring | 待ちごとに新しい `POLL_ADD`（1 回きり） | 新しいデータまで完了しない |
| epoll（水準の引き金）・WSAPoll | 待ち始めに `poll(2)` で確かめ、可読でなければ登録する | 可読でないので眠る |
| kqueue | 直近のイベントのヒント（1 回で使い切る）があれば `poll(2)` を省く | 古いヒントで余分に 1 周し得るが、`EAGAIN` の後の 2 回目は `poll(2)` で確かめて眠る |

### どの経路に何を足したか

| 経路 | 足したもの |
|---|---|
| 平文（h2c。`TcpStream`） | なし。`read_ready` は `read` が返すフューチャをそのまま返す |
| kTLS（受信をカーネルが復号） | なし。関数の本体は `read` と同じで、違う腕（ユーザー空間の TLS の `EAGAIN`）を通らない |
| ユーザー空間の TLS、読み取りで平文が出る（普通） | なし（`read(2)` 1 回で戻るのは同じ） |
| ユーザー空間の TLS、平文が出ない（途中までのレコードを含む） | 読み取りの中で待つ代わりに、送信待ちの確かめと空の書き込み 1 回、待ちの組み立て（上流は待つ前に全部のストリームへ起床を登録する）。16 回に 1 回はループの 1 周。返事があるときだけ送信 1 回。`read(2)`・待ちの回数は同じ |

reactor では、読み取りの中の待ち（`TcpStream::readable`）が数えていた協調の予算（`coop_proceed`）を、途中までのレコードの
待ちが数えなくなる（全部そろったレコードの読み取りは前から数えていない）。

HTTP/2 のサーバの `fill_read_buf` は、2 つの読み取りで共有するために前後の処理を小さな関数へ分けた（中身は同じ）。

## 確かめ

| 内容 | 結果 |
|---|---|
| 直す前の木（試験だけのコミット）、`full` / `full,epoll` | 4 本とも赤（51045674927 / 51045680909）。`[(0, true, true, Err("Timeout"))]`・`the idle connection was not closed at its idle timeout`・`[(0, true, true, false)]` |
| 直した後、足した 5 本 × 20 回、`full` / `full,epoll` | 緑（51046328652 / 51046335891） |
| 同、kTLS 無しの構成（`http2,mimalloc`。`simple_tls` の側）× 20 回 | 緑（51046756629） |
| 変異: `read_ready` が `read` と同じく待つ | 5 本とも赤（51046889018。読み取りの試験は `left: Err(TimedOut)` / `right: Err(WouldBlock)`） |
| 変異: KeyUpdate への返事を書かない | 読み取りの試験だけ赤（51047402893。`upstream side: the key update was not answered`） |
| clippy `full` / `full,epoll`、`doc`〈`full,api`〉 | 緑（51046341959 / 51047155170、51046649919） |
| clippy `full,mesh-istio,mesh-linkerd` / feature なし / `full` + 1.96.0 | 緑（51047464996 / 51048183705 / 51048189739） |
| 触った領域の単体（`http2::`・`proxy::`・`pool::`・`tls_writev::`・`ktls_rustls::`・`api::`）、`full` / `full,epoll` | 緑、304 件ずつ（51047458559 / 51048713071） |
| メッシュの単体（`mesh::`）と足した試験、`full,mesh-istio,mesh-linkerd` | 緑、198 件（51048719915） |
| 自己完結型 E2E（`b691_`・`b771_`・`h2` に当たるもの）、`full,epoll` | 緑、28 件（51048197215） |

上の表は最初の直しのもの。見直しの直し（返事を溜めない・待ちへ直接戻る）の後にやり直したもの:

| 内容 | 結果 |
|---|---|
| 足した 7 本 × 20 回、`full` / `full,epoll` | 緑（51053798144 / 51053806837） |
| 変異: 送信待ちが残っていても次の返事を移す・上限なしで待ちへ戻る | 狙った 2 本だけ赤（51053792120。`8100 bytes of answers are waiting to be written after 300 key updates`・`the request was not written while the reads kept returning no plaintext`） |
| 触った領域の単体（上と同じ範囲）、`full` / `full,epoll` | 緑、306 件ずつ（51054257240 / 51054263906） |
| 自己完結型 E2E（上と同じ範囲）、`full,epoll` | 緑、28 件（51054270551） |
| clippy `full,epoll` / feature なし / `full` + 1.96.0、`doc`〈`full,api`〉 | 緑（51054628849 / 51054634813 / 51054990925、51054996150） |
| clippy `full` / `full,mesh-istio,mesh-linkerd` | 緑（51055543525 / 51055550194） |
| 足した 7 本 × 20 回、`http2,mimalloc`（`simple_tls` の側） | 緑（51055620678） |

試験: `b769_request_is_written_after_a_key_update`・`b769_request_is_written_after_session_tickets`・
`b769_idle_timeout_applies_after_records_without_plaintext`（`http2::upstream_mux`）、
`b769_response_is_written_after_a_client_key_update`（`proxy::h2`）、`b769_read_ready_does_not_wait_for_plaintext`（`pool`。
両側のストリームを直に。返事・新しい鍵での両方向・途中までのレコード・close_notify）。KeyUpdate の試験は、同じ接続で
KeyUpdate と要求を 2 回くり返す。見直しの後の 2 本は `unread_key_update_answers_do_not_pile_up`（`tls_writev`。読まない相手が
KeyUpdate と 1 バイトの平文を 300 回送っても送信待ちが増えず、読み始めれば続きが復号できる）と
`b769_endless_records_without_plaintext_do_not_starve_a_request`（`http2::upstream_mux`。読み取りが `WouldBlock` を返し続ける
接続の代わりで、要求が、1 周を通す間隔のうちに書かれる）。後者に当たるサーバの側の試験は無い。

2026-12-22、aofish で、p6（6eb913bb）→ p7 の最初の先頭（53b9e91d。この票の最終の形を含む）の命令数/要求の A/B を取った。Wasm つきの
構成は h1・h2・h3 とも ±0.1% 以内。Wasm なしの中継: `h2_proxy_3b`（TLS）0.9958（5 回）・0.9978（9 回。A/A 1.0021）、
`h2c_proxy_3b`（平文）1.0040（5 回）・0.9953（9 回。A/A 1.0049）、54 KB の 2 つは 1.0000・1.0001。見直しの前の形（ec4f5bd6）では
`h2_proxy_3b` が +1.5% だった（途中までのレコードごとに外側の輪が 1 周増えていた）。最終の形（`WouldBlock` の後は待ちへ直接戻る）で
消えた。

## 確かめていないこと

- 命令数・スループット（統合のときに測る）。
- macOS・Windows・BSD・aarch64。上の表の kqueue・WSAPoll の行はコードの読み。
- サーバの側のアイドルの期限と graceful shutdown は、コードの読みだけ。以前は同じ読み取りの中で止まり、KeyUpdate 1 つ・
  途中までのレコード 1 つを送って黙るクライアントの接続には、どちらも働かなかった（接続をいつまでも保てた）。今は、最後の
  レコードからアイドルの期限で閉じる。平文の出ないレコードを期限より短い間隔で送り続ければ保てるが、PING を送り続けるのと
  同じで、直す前より緩んではいない。
- 本物の上流（nginx・Envoy など）が送る KeyUpdate では試していない。

## 残り（直していない）

- **kTLS で受信する上流の接続も、NewSessionTicket だけが届くと止まる形**（起票のときの「kTLS の接続では起きない」は誤り。
  コードの読みで、再現していない）。カーネルが `EIO` で返した制御のレコードを `ktls::consume_control_record` で取り出した後、
  `Skipped` の腕が `continue` で読み直し、次の平文まで待つ（`src/ktls_rustls.rs` の `KtlsClientStream::read_plaintext`）。
  直す案: `read_ready` の側だけ、その腕で `WouldBlock` を返す（`EIO` の後の冷たい腕なので、平文の読み取りには何も足さない）。
  サーバの側はクライアントから NewSessionTicket が来ないので起きず、kTLS の KeyUpdate は今も接続の誤りになる。
- 平文と close_notify が 1 回の読み取りに入ったときの見落とし（B-770）は変わらない。

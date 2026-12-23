# B-869: メッシュの L4 の中継（`src/mesh/tcp.rs` の `relay`）: A を先に見るので、A が送り続ける間は B→A が進まない。`pump` の `write_all` を待つ間は反対側を読まず、アイドルの期限も見ない = 両端が書き込みで詰まると止まったままになり得る（`src/l4` の B-774 と同じ型。B-774 の全二重化はここに及ばない）

**状態: 直した（2026-12-23）**。優先度 P2。

## 内容

- 見つけた所: B-857・B-858 の独立の見直し（opus。2026-12-23）の「別の票の案」。以前から在る形（再現はしていない）。
- 筋書き 1（片寄り）: `relay` は毎周 `a.pending_read()` → `b.pending_read()` → `wait_either`（A を先に poll）の順に見る。A が途切れずに
  送る間、B の側は可読でも選ばれない = B→A が進まない。
- 筋書き 2（詰まり）: `pump` は `w.write_all(buf).await` が終わるまで戻らない。その間は反対側を読まず、アイドルの期限（1 秒ごとの `Ready::Idle`）も
  見ない。A→B の書き込みが相手の受信窓で止まり、相手は B→A の応答を読まれるまで読まない、という並びで両方向が止まる（`src/l4` の B-774 と同じ型）。
- 案: `src/l4/tls_relay.rs`（B-774）の全二重の中継の型（方向ごとの状態機械・書き込みの待ちの間も反対側を読む・期限）を、メッシュの
  `DownStream`・`UpIo` に当てる。F-399・B-866 と 1 つの作り直しにまとめてよい（計測の道具が先）。先に再現の試験（B-774・B-836 の型:
  「片方向の書き込みが止まるまで送り、その間にもう片方向が流れることを見る」）。
- 担当の型: opus（並行性）。メッシュのレーン。B-774 が main に入った後。

## 再現の結果（2026-12-23。直す前の木）

`src/mesh/tcp.rs` の単体の試験。dev-check 51299417090（`full,mesh-istio,mesh-linkerd`）・51299423061（同 `,epoll`）で、両バックエンドとも同じ結果。

| 試験（`b869_`） | 形 | 結果 |
|---|---|---|
| `a_flooding_downstream_does_not_starve_the_upstream` | 下流が常に可読の偽の端。上流の応答は始めから届いている | **赤**。安全弁の 10,000 回の読みが終わるまで、応答が 1 バイトも渡らない |
| `a_flooding_upstream_does_not_starve_the_downstream` | 上の逆向き（対照） | 緑（`relay` は下流を先に見る） |
| `a_stalled_upstream_write_does_not_hold_the_response` | 平文どうし。書けなくなるまで上流へ送り、上流は応答が読まれるまで読まない | **赤**。5 秒待っても応答が届かない。上流が読み始めると、送った全部が渡る |
| `a_stalled_tls_downstream_write_does_not_hold_the_request` | 下流がユーザー空間の TLS。上流 → 下流が止まっている間にクライアントが送る | **赤**。同上 |
| `a_stalled_write_still_hits_the_idle_timeout` | 書き込みが止まり、どちらも進まない。`idle_timeout` 3 秒 | **赤**。12 秒たっても閉じない |

## 直し（2026-12-23）

`src/mesh/tcp.rs` の `relay` を全二重に書き直した。`src/l4/tls_relay.rs`（B-774）は汎用にせず、メッシュ専用に書いた: あちらは `l4-proxy` の
feature の中で、上流は平文だけ・TLS は `ServerConnection` だけ・バッファを接続の寿命の間持つ。

- 方向ごとの `one_way` を、1 つのタスクの中で起きるたびに両方とも poll する。方向ごとの Waker・`Arc`・接続ごとの確保は無い。
- **先に poll する側は毎回入れ替える**。reactor では先の側が協調の予算（16 回）を毎回使い切り得るので、順を固定すると片寄りが残る
  （固定した変異が epoll で赤）。
- 可読を見てから、待たずに読む（平文と kTLS は `recv(MSG_DONTWAIT)` でプールのバッファへ直接、ユーザー空間の TLS は今までの
  `fill_plaintext_nonblocking`）。受信の操作を待ちに残さない。kTLS の受信で制御レコード（NewSessionTicket）だけが届いた側も、反対方向を
  止めない（偽の端の単体。本物の kTLS では試していない）。
- 無通信の期限は、接続に 1 つの 1 秒のタイマーの満了で数える。転送は印（`Cell<bool>`）を立てるだけで、タイマーと時計に触らない。書き込みの
  途中の進み（部分書き込み）も数える。閉じるのは、最後に進んでから `idle_timeout` 〜 `idle_timeout` + 約 2 秒（以前は + 約 1 秒）。
- 停止の印（`draining`・`SHUTDOWN_FLAG`）も同じタイマーで見る（以前は転送のたびにも見た。遅れは 1 秒まで）。
- 変えていないもの: 片側の終わりと接続の誤り（RST など）は、反対側への FIN（close_notify は送らない）で伝え、もう片方の方向を続ける。

試験: 第 1 段の 5 本が緑。足した 3 本 = `b869_a_stalled_tls_upstream_write_does_not_hold_the_response`（`UpIo::Tls` と Linkerd の `Tracked`）・
`b869_one_way_traffic_keeps_the_relay_open`（片方向だけが進む間は閉じず、止まれば閉じる）・`b869_control_records_on_one_side_do_not_hold_the_other`。

| 変異 | 赤になった試験 |
|---|---|
| poll の順を固定（epoll。51303225524） | `a_flooding_downstream_…` |
| 片方向の書き込みの間、もう片方を poll しない（51303233848） | `a_flooding_downstream_…`・`a_stalled_upstream_…`・`a_stalled_tls_downstream_…`・`a_stalled_tls_upstream_…` |
| 期限で閉じない（51303241226） | `a_stalled_write_…`・`one_way_traffic_…` |

確かめていないこと: メッシュの実機（kind）・本物の kTLS・性能（計測していない）。

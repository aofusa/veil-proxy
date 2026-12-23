# B-921: NetBSD: `l4_tls_relay_tests` の B-774 の中継の試験 2 本が、偽の上流の 300 KiB の書き込みの期限切れで赤になる

**状態: 試験を直した（2026-12-23。偽の上流の 300 KiB の書き込みと、クライアントの読みを並行に回す。断言・期限は同じ）。NetBSD での確かめ待ち（直した試験が NetBSD で緑なら、試験の作りの問題として閉じる。赤なら、kqueue の中継の停止として製品を調べる）**。優先度 P2。

## 内容

- NetBSD: `l4_tls_relay_tests::b774_buffered_plaintext_is_not_left_behind`・`b774_filtered_relay` が、`tests/standalone/l4_tls_relay_tests.rs` 703 行の `up.write_all(&pattern_chunk(0, BLOCK))`（偽の上流が 300 KiB を書く。クライアントはまだ読んでいない）で `WouldBlock`（書き込みの期限。60 秒超）になって赤。FreeBSD（fb19）・Linux・macOS は緑、同じファイルのほかの 14 本は NetBSD でも緑。**試験の作りの見込み**: クライアントが読む前に 300 KiB を書き切るには、途中のソケットのバッファ（上流の送信・veil の受信・veil の 64 KiB・veil の送信・クライアントの受信）で吸えることが要る。NetBSD の既定は 32 KiB ずつ（自動の拡大が効かなければ合計 約 190 KiB）。**製品（kqueue の L4 の TLS 終端の中継）が止まっている可能性は、まだ消えていない。**
- 見つけた所: 2026-12-23 起票。g17 の NetBSD〈nb15・p16 の木〉の `sa`。この 2 本が NetBSD で回ったのは初めて = B-774 の試験は p13 で入った
- 直し案: 試験を、ソケットのバッファの大きさに頼らない形へ（上流の書き込みを別スレッドにして、クライアントが並行に読む。見る性質〈可読で通知されないデータを残さない〉は変えない）→ NetBSD のゲストで緑になれば試験の作り。まだ止まるなら製品（P1 に上げて調べる）。

## 直し（2026-12-23）

直し: `run_buffered` の上流の 300 KiB の書き込みと、
`run_full_records` の往復（片道最大 64 KiB。NetBSD では緑だった同じ形）を、書く側と読む側が並行に回る形にした
（`std::thread::scope`）。断言・期限の値は変えていない。製品のコードは変えていない。

## 確かめ

| 対象（a1a43a86） | 実行（dev-check） | 結果 |
|---|---|---|
| `b774_` × 5（`full`） | 51330115925 | 成功（16 件） |
| `b774_` × 5（`full,epoll`） | 51330121590 | 成功（16 件） |
| clippy（`full`） | 51331155663 | 未完（投げた） |
| 変異 `probe/b921-mut-unread`（`b774_buffered`・`full`） | 51331189189 | 未完（投げた。赤が期待。落ちた断言は未確認） |
| macOS `b774_` × 3 | 未投入 | 同時 2 本の上限と待ちの上限のため |

直した後の試験が「中継がデータを残す」不具合を捕まえる根拠（読み）:

- クライアントの側の残り（Finished と同じ便・close_notify と同じ便）の筋は変えていない。`data and close_notify in one flight`
  の `unwrap_or_else`、`bytes with Finished` の `read_exact`、`got.len() == early`・`check_pattern` が捕まえる。
- 上流 → クライアントの塊は、`run_until("a block from the upstream")` の 60 秒の期限（全部が届かなければ panic）と
  `check_pattern` が捕まえる。上流は塊の後に何も送らず閉じないので、中継が末尾を残せば後から押し出されない。
- 満杯のレコードは、`run_until` の期限と `read_exact`（60 秒）が捕まえる。並行にしても、長さごとに相手の次の送りが
  始まるのは全部が届いた後なので、「続きを待って止まる」中継は同じく時間切れになる。
- 変異の枝 `probe/b921-mut-unread`（`read_tls` が復号済みの平文を見ずに可読を待つ。B-774 の mut2 を今のコードに当てた形）。

同じ形の一覧（`tests/standalone/l4_tls_relay_tests.rs`。行は基点 6c4fc086）:

| 行 | 書く側・大きさ | 扱い |
|---|---|---|
| 703 | 上流・300 KiB | 直した |
| 931-935 | クライアント・最大 64 KiB | 直した |
| 937-938 | 上流・最大 64 KiB | 直した |
| 413（695 から）・601・609-614・632-643・709-713 | 大きい塊 | 既に並行 |
| 805・834（300 KiB） | 上流 | 既に並行 |

ほかの L4・メッシュの中継の試験（`git grep`。`l4_shutdown_tests`・`coop_budget_tests` の `f400_`・`b857_`、
`e2e_tests` の L4、`integration_tests` の `test_f18_l4_*`、`l4_handler_shutdown`）には、同じ形は見つからなかった
（小さい往復か、書く側と読む側が並行）。`b853_`・`b859_` という名前の試験は `tests/`・`src/` に無い。

## 確かめていないこと・残り

- NetBSD（親が段 `b774sax3` で回す）
- macOS: `gh workflow run dev-check.yml --ref test/v0120-b921-b774-tests-small-buffers -f os=macos -f command=test-target -f target=standalone_e2e -f features=full-macos -f no_default_features=true -f filter='b774_' -f repeat=3`

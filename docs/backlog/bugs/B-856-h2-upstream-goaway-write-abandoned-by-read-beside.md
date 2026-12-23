# B-856: 上流の HTTP/2 で、接続を閉じる GOAWAY の書き込みを、待つ間の読みが捨てる

**状態: 修正済み（2026-12-22、fix/v0120-b856-goaway-write-not-abandoned）**。優先度 P1（B-833 の未リリースの退行）。

## 事象

接続の受信ウィンドウの超過で積んだ GOAWAY(FLOW_CONTROL_ERROR) が、上流に届かずに接続が閉じることがある。単体
`b790_connection_overrun_still_delivers_a_complete_response` などが、reactor のビルド（Linux の epoll・macOS）で約 6% の
割合で落ちる（偽の上流が GOAWAY の前に EOF を読む）。io_uring では 50 回とも通った。main（B-833 より前）では起きない。

## 原因

超過は通常の経路（`pump_streams` → `refuse_connection`）で見つかり、`closing` を立てて GOAWAY を送信キューに積み、次の
`WriteWatch::write_all` がそれを運ぶ。この書き込みが 1 回目の poll で終わらず（reactor の協調の予算切れは 16 回に 1 回）、印が
立っていると、`attend` が接続を読む。`read_beside` の末尾の「`closing` なら `WriteEnd::Unwritable`」は、書き込みの後ろに
積まれた GOAWAY を想定した決まりだが、GOAWAY 自身を運ぶ書き込みにも当たり、それを捨てていた。

## 直し方

決まりを 1 つにする: 書き込みを待つ間に閉じると決まったら、その場で終える（後ろの GOAWAY は書けない。B-833 のまま）。閉じると
決まってから始めた書き込みは、読まずに、完了か見張りの期限を待つ。

- `attend` の入口（見張りの満了の確かめの後）: `closing` なら何もせず `Attended::Wait`。
- `attend` の「読まずに駆動する」枝でも、駆動で閉じると決まったら `Attended::End(WriteEnd::Unwritable)`（`drive_beside` が
  `closing` を返す。`read_beside` も同じ値を使う）。
- 読まずに駆動する枝で気づいたときは、GOAWAY は出ない。直す前は、止まりが解けて書き込みが進めば後から出ていた（見張りの期限まで
  接続が残った）。待つ間に閉じると決まったらその場で終える B-833 の決まりに、読む枝とそろえた。
- 足したのは `#[cold]` の `attend` と、そこからだけ呼ぶ関数の中だけ。`write_all` の通常の経路は変えていない。
- 起床: `Wait` を返した後は、書き込みのフューチャ自身と見張りのタイマーが起こす。可読の待ちは張り直さないので、前に張った
  待ちが終わっても 1 回起きるだけで回り続けない（コードの読み）。

## 試験

`src/http2/upstream_mux.rs`:

- `b856_goaway_is_written_when_its_write_has_to_wait`: 超過の GOAWAY の書き込みを止め、その間に上流が PING を送る。接続は
  生きたまま書き込みが待ち、解くと GOAWAY(FLOW_CONTROL_ERROR) が出て終わる。
- `b856_overrun_found_while_driving_ends_a_stalled_connection`: 超過の 1 バイトを `pump_streams` の走査の順で最後のストリームに
  送り、超過に気づくのを次の駆動（読まずに駆動する枝）にする。接続は止まりが解けないまま終わる。

直す前の版では、`full` と `full,epoll` の両方で 2 本とも落ちる。

## 確かめ

- 赤（試験だけ）: `full,epoll` 51196205044・`full` 51196210457。2 本とも失敗
  （`the write of the GOAWAY was abandoned`・`the connection stays open`）。
- 緑（`b856_ b790_ b793_ b832_ b833_` を 20 回）: `full` 51197390495・`full,epoll` 51197397136。
- 元の 3 本を 50 回: `full,epoll` 4 回（51197863868・51198260334・51198938833・51199354755）、macOS 1 回（51200581483）。全て成功。
- 単体の全部: `full` 51199361211・`full,epoll` 51199763629・Windows 51200598795（`upstream_mux` の試験は unix だけ）。
- clippy: `full` 51200764837・`full,epoll` 51200771435・1.96.0 の `full` 51200786440。
- 変異: 入口の確かめを外すと 1 本目が失敗（51198357343）。駆動の枝の終了を外すと 2 本目が失敗（51198930928）。
- macOS の 20 回（51197404218）は 13 回目で `b790_connection_overrun_still_delivers_a_complete_response` が失敗した。偽の上流の
  書き込みが `ENOTCONN` で落ちた（試験の側の許す誤りの種類の漏れ。GOAWAY の欠けではない）。
- この版を書いた時点で未完: macOS の clippy 51200779505・3 本を 50 回 51202072744・20 回の投げ直し 51202078690。
- 独立の見直し（opus）: 止める指摘 0。macOS の 20 回の 13 回目（51197404218）の失敗は、偽の上流の書き込みの
  `ENOTCONN`（試験の許す誤りの漏れ）で、同じコミットで `NotConnected` を足した。

## 確かめていないこと

- FreeBSD・NetBSD・OpenBSD のゲストと、FreeBSD の `aio`。

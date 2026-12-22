# B-753: 静的配信で、`openat2` の EAGAIN（`..` の確かめの競合）をやり直さず、まれに開けない

**状態: 修正済み（2026-12-22、fix/v0120-b753-openat2-eagain。offload の側の `openat2` の EAGAIN をその場で 8 回までやり直し、
続けば fd からリンクを解決する経路で開く）**

## 事象

- F-379 の枝で単体試験の全部を 1 回回したとき（dev-check 50968045395）、`src/cache` に触れていないのに 1 件落ちた:

  ```
  cache::resolve::tests::link_shapes_resolve_beneath_the_root_only … panicked at src/cache/resolve.rs:1372:26:
  .. inside the root ("sub/up.txt") via open_file: want Serves("x"), got Err(Os { code: 11, kind: WouldBlock, … })
  ```

- 利用者から見ると、`..` を含むシンボリックリンク（`sub/up.txt -> ../x.txt`）を通るファイルの要求が、同じ機械のどこかの
  rename・mount と重なったとき、まれにファイルが有るのに失敗する。応答はコードで確かめた（E2E では見ていない）:
  - ファイルの要求: どのプロトコルも **404**（開けない理由は `.ok()?` で落ち、「無い」と同じになる）。
  - ディレクトリの要求の索引（`index.html` がそのようなリンク）: HTTP/1.1・HTTP/2・HTTP/3 とも **403**（索引が無いときと同じ）。
  - 事前圧縮の兄弟（`app.js.br` がそのようなリンク）: 兄弟が無いものとして表に残り、open_file_cache の有効期間の間、圧縮して
    いない（またはその場で圧縮した）応答になる。
  - 設定の読み込みの 1 つのファイルのルートの確かめ: 「読めない」の警告が出る（起動は続く）。
- 中身の誤り・ルートの外のファイルを返すことは無い（開けないだけ）。
- v0.11.0 も同じ（`EXDEV`・`ELOOP` だけを回り道へ回していた）。

## 原因

`RESOLVE_BENEATH` の解決は、始めにシステムに 1 つの `rename_lock` と `mount_lock` の世代を覚え、`..` を 1 つ通るたびに
変わっていないかを見る。変わっていれば「ルートの上へ出ていない」と言い切れないので EAGAIN を返す（Linux v6.8 の
`fs/namei.c` の `handle_dots`。コメントに "userspace should retry or use some fallback" とある。`openat2(2)` の man も同じ）。
世代はシステムに 1 つなので、静的ルートと関係の無いディレクトリの rename・別の名前空間の mount でも起きる。

`cache::resolve` の `open_beneath`（offload の側。`RESOLVE_CACHED` 無し）は、この EAGAIN をそのまま失敗として返していた。
ワーカーの側（`open_cached`。`RESOLVE_CACHED` 付き）の EAGAIN は「offload へ回す」の意味で、同じ競合もそこへ含まれる。

## 直し方

- `linux::retry_races`: `RESOLVE_CACHED` の無い `openat2` が EAGAIN を返したときだけ、その場で 8 回まで（最初の 1 回を入れて 9 回まで）
  やり直す。待たない。ほかの誤りと成功ではやり直さないので、成功する経路のシステムコールは 1 回のまま。
- それでも EAGAIN なら、`EXDEV`・`ELOOP` と同じく `is_retry_hint` として、`RootDir::open_file` が fd からリンクを解決する経路
  （`resolve_beneath`）で開き直す。その経路は `..` を自分の fd の積み重ねで戻し、`openat2` を使わないので、この競合が無い。
- ワーカーの上（`open_cached`）は変えない。新しいシステムコール・io_uring のオペコード・seccomp の変更は無い。

## 点検した所

- `openat2`・`RESOLVE_BENEATH`・`RESOLVE_IN_ROOT`・`RESOLVE_CACHED` を `src/`・`crates/`・`tests/`・`examples/`・`third_party/` で
  grep した。`openat2` を呼ぶのは `src/cache/resolve.rs` の `open_beneath` と `open_cached` の 2 か所だけ。`RESOLVE_IN_ROOT` は
  どこにも無い。`src/security.rs` は seccomp の一覧とその試験だけ。キャッシュのディスクの層・ディスクのバッファは使っていない。
- `RootDir::open_file` を呼ぶ所（open_file_cache・本体のキャッシュと更新時刻の確かめ・事前圧縮の兄弟・`cache` の feature の無い
  配信・設定の読み込みの確かめ）は、どれも `open_file` の中の直しで済む。
- FreeBSD の `O_RESOLVE_BENEATH`（`resolve.rs` と `src/security.rs`）: 14.3 の `sys/kern/vfs_lookup.c` を読んだ。`..` は、解決が
  通ったディレクトリの並びに戻り先が有るかで確かめ、無ければ `ENOTCAPABLE`（一時的な誤りは返さない）。付け替えと重なって
  並びから外れても `ENOTCAPABLE` で、`open_file` は前から fd の経路で開き直す。`vfs_cache.c` の速い引き方の中の EAGAIN は、
  遅い引き方へ戻る合図として読んだ範囲では外へ出ない。実機では確かめていない。
- macOS・OpenBSD・NetBSD は 1 段ずつ `O_NOFOLLOW` で開き、`..` をカーネルに渡さないので、この確かめが無い（コードで確かめた。
  カーネルのソースと実機では確かめていない）。Windows は `canonicalize` の経路で当たらない。

## 試験

- `openat2_races_are_retried_a_bounded_number_of_times`: 0〜8 回の EAGAIN の後の成功・EAGAIN が続いたときの回数（9 回）と
  回り道の判定・ほかの誤りでやり直さないこと。
- `dot_dot_links_open_while_unrelated_names_are_renamed`（Linux）: ルートの外の関係の無いディレクトリで 2 つのスレッドが rename を
  往復する間、短いリンク（`..` 1 回）と長いリンク（`..` 101 回）を `open_file` で開き続け、1 回も失敗しないこと。生の `openat2` の
  EAGAIN を数え、20 秒で 1 回も起こせなければ失敗にする（通ったことにしない）。`open_beneath` は、続いた競合を回り道へ渡す
  EAGAIN だけを返してよい（長いリンクでそこを踏む）。`openat2` の無い環境では飛ばす（標準エラーに `skipped` を出す）。
  同じ競合の中で、ルートの外へ出るリンク（`sub/esc.txt -> ../../secret.txt` と、`..` を多く通る長いもの）が毎回
  「ルートの外へ出る」として断られることも断言する。

## 確かめ（dev-check。`ubuntu-latest`）

| 実行 | 内容 | 結果 |
|---|---|---|
| 50972080751 | clippy `full` | 成功 |
| 50973296761 | clippy `full,epoll` | 成功 |
| 50972085252 | 足した 2 件と `link_shapes_resolve_beneath_the_root_only`、`full`、20 回 | 20 回とも成功 |
| 50972089782 | 同じ 3 件、`full,epoll`、20 回 | 20 回とも成功 |
| 50972934094 | 競合の試験の数え（`probe/b753-count`。直した木に出力を足しただけ）、`full,epoll`、20 回 | 1 回に 2,000 回開き（0.53〜0.65 秒）、生の EAGAIN 1,072〜1,155 回、やり直しを使い切って回り道へ 956〜996 回、`open_file` の失敗 0 回 |
| 50973302600 | 単体試験の全部、`full`、1 回 | 1,791 件成功・失敗 0 |
| 50976490618 | 見直しの手直し（1bf06b3f。外へ出るリンクの確かめを足した）の clippy `full` | 成功 |
| 50976500627・50976509254 | 同じ手直しの 3 件、`full`・`full,epoll`、各 20 回 | どちらも 20 回とも成功 |

変異（手直しの前の木から作った。入れない枝。失敗しても 20 回を回し切って数えた）:

| 枝・実行 | 変異 | 赤 | 落ちた断言 |
|---|---|---|---|
| `probe/b753-mut` 50972637458 | やり直しも回り道も外す（直す前の動き） | 20 / 20 | `dot_dot_links_…` 20 回（`open_beneath: Resource temporarily unavailable` が 17 回、`open_file failed during unrelated renames: Err(… WouldBlock …)` が 3 回）、`openat2_races_…` 20 回（`a race that does not end must go to the descriptor walk`）。既存の `link_shapes_…` は 20 回とも通った（この試験だけでは不具合はまれにしか見えない） |
| `probe/b753-mut2` 50972641950 | やり直しの輪だけを外す（回り道は残す） | 20 / 20 | `openat2_races_…` 20 回（1 回の EAGAIN で失敗が返る）。`dot_dot_links_…` は通る（回り道だけでも必ず開けるため） |

## 残り・別の問題

- `O_NONBLOCK` の open は、ほかのプロセスがそのファイルに書き込みのリース（`fcntl(F_SETLEASE)`。Samba の oplock など）を持つときも
  EAGAIN（`EWOULDBLOCK`）を返す（Linux v6.8 の `fs/locks.c` の `__break_lease`）。これは競合ではなく、fd からリンクを解決する経路の
  最後の open も `O_NONBLOCK` なので同じ誤りになり、前と同じく 404 になる（このチケットでは直していない。やり直しの 8 回と
  回り道の分だけ offload の上のシステムコールが増える）。コードの読みだけで、再現していない。
- 回り道（fd からリンクを解決する経路）が開いたままにするディレクトリは 128 段（`MAX_DEPTH`）まで。それより深い木では、競合が
  続くと今までどおり開けない。
- HTTP の応答（404・403）とほかの OS は、コードを読んだだけで動かしていない。

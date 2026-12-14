# F-369: ファイルを開けなくした制御のスレッドで、権限・時刻・拡張属性の変更も拒む（スレッドごとの seccomp）

**状態: 未着手（2026-12-14 起票。[F-345](F-345-landlock-narrow-ruleset-for-outside-threads.md) の見直しで、Landlock が見ないものを分けた）**

## 背景

- F-345 で、遠くのサーバの応答を解析する制御のスレッド（VDS の `veil-vds`・ACME の発行の `veil-acme`）に、FS の権利を全部扱い規則が 0 個の
  Landlock の ruleset を掛けた。これで止まるのは、ファイルを開く（読む・書く・実行・ディレクトリの一覧）・作る・消す・名前を変える・
  切り詰めること。
- Landlock は次を見ない（カーネルの仕様）: パスで指す権限・時刻・拡張属性の変更（`chmod`・`fchmodat`・`utimensat`・`utimes`・`setxattr`・
  `removexattr` の類）、`stat`・`readlink`、スレッドが既に持っている記述子への操作（`fchmod`・`futimens`・`fsetxattr`）。所有者の変更
  （`chown` の類）は特権の降格の後は `CAP_CHOWN` が無いので通らないが、root のまま動かす構成では通る。
- 全体の seccomp の許可には `chmod`・`fchmod`・`fchmodat` がある（ACME の証明書の保存と設定のリロードが使う。B-219）。そのため、この 2 本の
  スレッドが乗っ取られると、veil を動かす利用者のファイルの権限と時刻を変えられる（中身は読めない・書けない）。例: 秘密鍵を
  他の利用者から読める権限にする、置き場所のディレクトリを誰でも書ける権限にする。

## 案

- 全体の seccomp（`apply_seccomp`、TSYNC）の後に、この 2 本のスレッドだけが自分に 2 つ目のフィルタを足す。`prctl(PR_SET_SECCOMP,
  SECCOMP_MODE_FILTER, …)` を TSYNC 無しで呼ぶと、呼んだスレッド（とその後にそのスレッドが作るスレッド）にだけ掛かる。seccomp の
  フィルタは重なり、どれか 1 つが拒めば拒まれる。`prctl` は全体の許可にあり、`no_new_privs` は Landlock を掛けるときに立てている。
- 拒む syscall（`EPERM`）: `chmod`・`fchmod`・`fchmodat`・`fchmodat2`・`utimensat`・`utimes`・`utime`・`futimesat`、拡張属性の
  `setxattr`・`lsetxattr`・`fsetxattr`・`removexattr`・`lremovexattr`・`fremovexattr`、所有者の `chown`・`fchown`・`lchown`・`fchownat`。
  aarch64 には `*at` 系だけがある（番号を `libc::SYS_*` で確かめる。B-103 の規則）。アーキテクチャの確かめを先頭に置く（全体のフィルタと同じ）。
- 掛ける所: `security::landlock_deny_files_current_thread` の後（同じスレッドで 1 回だけ）。Landlock だけを有効にした構成（全体の seccomp が
  無い）でも掛ける（このフィルタだけで成り立つ）。Landlock も seccomp も無い構成では何もしない。
- 掛けたスレッドが後で作るスレッドもフィルタを継ぐ。今は 2 本とも子のスレッドを作らない（名前解決は `veil-ctrl-dns`、ファイルの仕事は
  手伝いのスレッドで、どれもサンドボックスの前に作る）。新しく作るなら、F-345 の `offload::warmup` と同じく、掛ける前に作る。

## 決めること・未解決

- フィルタの作り方: 全体のフィルタの組み立て（`build_seccomp_filter`）とは別の、小さな拒否の一覧（既定は許可）。全体の seccomp が
  `log` モードのときに合わせて `SECCOMP_RET_LOG` にするか、常に拒むか。
- 費用: この 2 本のスレッドの syscall ごとにフィルタが 1 つ増える（データプレーンには載らない）。
- 試験: `src/security.rs` の子プロセスの試験（`landlock_child::run`）で、掛けたスレッドの `chmod`・`utimensat`・`setxattr` が `EPERM`、
  掛けていないスレッドは通ること。自己完結型 E2E で `/proc/<pid>/task/<tid>/status` の `Seccomp_filters` が 2 本のスレッドだけ 1 多いこと。
- macOS・BSD は F-345 の対象外（Landlock が無い）なので、ここも Linux だけ。

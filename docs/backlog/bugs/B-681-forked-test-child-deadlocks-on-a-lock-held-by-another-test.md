# B-681: fork した試験の子が、ほかの試験のスレッドが持っていた錠で止まり、`cargo test --lib` 全体が止まる

**状態: 修正済み（2026-12-14、fix/v0120-static-root-rework。B-621 の 3 回目の木を FreeBSD 14.3 のゲストで確かめたとき、
`cargo test --lib` が 1 時間止まって見つけた。試験の側だけで、製品の関数は変えていない。FreeBSD のゲストで繰り返し回して
確かめるのはこの後）**

## 事象

- FreeBSD の単体試験 `security::capsicum::named_file_dir_tests::log_file_dir_opens_the_next_day_file_in_capability_mode`
  が終わらず、`cargo test --lib` が 1 時間止まった。
- lldb で見ると、fork した子は 1 スレッドで `Mutex::lock_contended` ← `open_log_file_append` の中（`umtxq_sleep`）で
  止まっていた。親は `waitpid` を上限なしで待っていた。

## 原因

- 試験は `cap_enter` を戻せないので fork した子で確かめる。子は `open_log_file_append` を呼び、その中で `LOG_FILE_DIRS`
  （`std::sync::Mutex`）の錠を取る。
- 単体試験のプロセスは多スレッドで、fork で子に写るのは fork したスレッドだけ。ほかの試験のスレッドがその瞬間に
  `LOG_FILE_DIRS` を持っていると（同じモジュールの `log_file_dir_opens_dated_files_in_the_registered_dir`・FreeBSD では
  `logging` の日ごとのファイルの試験も `open_log_append` → `open_log_file_append` で取る）、子の写しの錠は持ち主のいない
  まま閉じていて、子は永久に待つ。
- 親は `waitpid(pid, _, 0)` で上限なしに待つので、試験の全体が止まる（失敗にならない）。

## 影響

- 試験だけ。FreeBSD の単体試験（`cargo test --lib`）がまれに止まる。製品は fork しない（ログのディレクトリの表は
  起動時に作り、要求の経路は取らない）。

## 修正

- `log_file_dir_opens_the_next_day_file_in_capability_mode`: fork の間、試験のスレッドが `LOG_FILE_DIRS` を持つ（ほかの
  スレッドが持ったまま子へ写らない）。fork の直後に、親と子のそれぞれが自分の写しを手放す（`std::sync::Mutex` は FreeBSD
  では futex〈`_umtx_op`〉で、子の写しを手放すのは子に写ったこのスレッド自身）。子が取る錠はこれだけ（ログ・`eprintln!`・
  panic には行かず、結果は `_exit` の終了コードで返す。割り当ては、FreeBSD の libc の malloc と veil-alloc が fork の前後で
  自分の錠を取り直す。ゲストのビルド〈`full-freebsd`〉は libc の malloc）。
- 親の待ちに上限をつけた: `security::wait_forked_child(pid)`（試験専用）が `waitpid(WNOHANG)` を 60 秒まで回し、過ぎたら
  子を SIGKILL して試験を失敗させる（刈り取りも上限つき）。fork する 5 か所の待ちを全部これにした。
- `wait_forked_child` の `cfg` は使う試験と同じ（Linux x86_64 と FreeBSD）。ほかの OS で使われない関数が残ると clippy の
  `dead_code` で落ちる。
- 規則を [docs/dev/workflow-and-testing.md](../../dev/workflow-and-testing.md) へ書いた（`exec` しない子で触ってよいもの・
  上限つきの待ち）。

## fork する 5 か所（src/security.rs の試験）

| 試験 | OS | 子が呼ぶもの | 子が取り得る錠 | 直す前の待ち | 結論 |
|------|----|--------------|----------------|--------------|------|
| `capsicum::named_file_dir_tests::log_file_dir_opens_the_next_day_file_in_capability_mode` | FreeBSD | `cap_enter`・`open`・`open_log_file_append`・`File::write_all`・`_exit` | `LOG_FILE_DIRS`（ほかの試験が取る）・割り当ての錠（アロケータが fork の前後で取り直す） | 上限なし | **該当**（止まった）。錠を fork の間持ち、待ちに上限 |
| `tests::test_seccomp_prot_exec_argument_filter` | Linux x86_64 | `mmap`・`mprotect`・`munmap`・`prctl`・`_exit` | 無し（libc を直に呼ぶだけ。フィルタは fork の前に作る） | 上限なし | 錠は該当しない。待ちだけ上限をつけた |
| `tests::test_seccomp_argument_filters`（2 回 fork） | Linux x86_64 | `prctl`・`socket`・`ioctl`・生の `clone`・`clone3`・`tgkill`・`pthread_create`/`pthread_join`・`_exit` | libc の中の錠だけ（`pthread_create` のスタック・TLS。glibc・musl は fork の子でそれを戻す）。Rust の錠・割り当て・ログは無い | 上限なし | 同上 |
| `tests::test_seccomp_denies_disallowed_syscall`（`fork_apply_call`。2 回 fork） | Linux x86_64 | `prctl`・生の `ptrace`・`_exit` | 無し | 上限なし | 同上 |
| `tests::test_seccomp_strict_kills_whole_process_from_other_thread` | Linux x86_64 | `prctl`・`pthread_create`・`pthread_join`・`_exit` | libc の中の錠だけ（同上） | 上限なし | 同上 |

- `src/` と `tests/` で `libc::fork()` を呼ぶのはこの 5 か所だけ（2026-12-14 に検索した）。

## 確認

- Linux（aofish の WSL2）: `cargo test --lib`（`full`・`full,epoll`）の `security::` を含む単体が通り、seccomp の試験を含む
  新しい・変えた試験を 20 回ずつ回して 20/20（seccomp の 4 つはどれも上限つきの待ちを通る）。clippy（`full`・`full,epoll`、
  `--all-targets -D warnings`）・`cargo fmt --check`。
- FreeBSD の試験は aofish ではコンパイルできない（x86_64 の Linux のターゲットだけ）。コードの読みで確かめた（`LOG_FILE_DIRS` は
  `std::sync::Mutex`、FreeBSD の std は futex〈`_umtx_op`〉の錠で、子が自分の写しを手放せる）。ゲストでこの試験を輪で回して
  確かめるのはこの後。直す前の止まり方は Linux では起きない（この試験は FreeBSD だけ）。

## 関連

- B-344（ログのディレクトリの fd の登録と、この試験）・B-621（見つけた検証）

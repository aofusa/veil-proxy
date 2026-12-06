# B-541: UDS のリスナーの bind がプロセスの umask を一時的に狭め、同時に呼ぶと狭いまま残す（単体試験の 44 件の EACCES）。umask(2) は seccomp の許可リストに無く、strict では起動が SIGSYS で終わる

**状態: 修正済み（2026-12-06、fix/v0120-b544。16 コアの検証機で単体試験を繰り返して見つけた）**

## 事象

- 16 コアの検証機（aofish の WSL2）で 52020e45 の `cargo test --lib --features full` を 40 回繰り返すと、39 回が全部通り、1 回（18 回目）で
  無関係な 44 件が一緒に落ちた。どれも一時ディレクトリの中での `std::fs::write`・`File::create`・`create_dir` の
  `Permission denied (os error 13)` で、モジュールは `static_response`・`acme`・`tls_reload`・`trust_store`・`wasm::*`
  （例: `acme::tests::hand_over_reports_a_failed_chown` の `create /tmp/veil-acme-b513c-34800/storage: Permission denied (os error 13)`）。
  その回のログ（終わった順）では、`bind_unix_listener` を呼ぶ `server::uds_tests` の 3 件（`refuses_regular_file`・
  `replaces_stale_socket`・`dup_and_accept`）が 1159〜1164 行目で終わり、その約 30 件後の
  `static_response::tests::memory_sibling_selected_and_varies` から失敗が始まる（それより前に落ちた試験は無い）。
  古いコミットでの繰り返しでも 2 回、同じモジュールの 43 件が一緒に落ちていた（文面は取っていない。B-544 の「残り」）。
- 調べる途中で別の現れ方も見つけた: `[security] enable_seccomp = true`・`seccomp_mode = "strict"` で `unix:<path>` のリスナーを持つ
  veil は、起動の途中で SIGSYS で終わる（終了コード 159、ソケットのファイルは作られない）。修正の前のバイナリ（52020e45）で確かめた。

## 原因

- `server::bind_unix_listener` は、ソケットのファイルが最初から `mode`（`unix_socket_permissions`）以下で作られるよう、`bind(2)` の前後で
  プロセスの umask を `0o777 & !mode` に狭めて戻していた（F-164 から。v0.11.0 も同じコード）。umask はプロセス全体の値なので次の 2 つが起きる。
  - (1) 狭めている間に他のスレッドが作るファイル・ディレクトリも狭いモードになる（`mode = 0o660` なら umask は 0o117 で、
    新しいディレクトリは 0660＝検索のビットが無く、中に何も作れない）。
  - (2) 2 本のスレッドが同時に呼ぶと、片方が他方の狭めた値を「元の値」として保存し、最後に戻すことがある。すると狭い umask が
    そのまま残り、以後にプロセスが作るディレクトリが全部使えなくなる。単体試験は 1 つのプロセスの中で並列に走り、上の 3 件のうち
    umask まで進むのは 2 件（合わせて 3 回。`refuses_regular_file` は bind の前に返る）。44 件の一斉の失敗はこの (2) の形と合う
    （18 回目に何が起きたかはログに無く、推定。下の再現の試験では (2) を毎回起こせた）。
- umask(2) は seccomp の許可リスト（x86_64・aarch64 の 4 つ）に無い。起動は seccomp を掛けた後に UDS のリスナーを bind する
  （`entry.rs` の `apply_security_restrictions` の後の `spawn_tcp_listener`）ので、strict（`SECCOMP_RET_KILL_PROCESS`）では最初の
  `umask` でプロセスが落ちる。filter では `umask` が `EPERM` で効かず、ファイルはいつもの umask で作られて直後の `chmod` で直る
  （その間は `mode` より緩い。listen の前なので接続はできない）。filter の動きはコードから読んだ（起動して 660 になることは確かめた）。

## 修正

- `src/server.rs`: bind の部分を `bind_socket_file` に分けた。
  - Linux はプロセスの umask に触れない。bind の前にソケットへ `fchmod(fd, mode)` を掛ける。bind(2) が作るファイルのモードは
    「ソケットの inode のモード & ~umask」（`net/unix/af_unix.c` の `unix_bind_bsd`: `SOCK_INODE(sock)->i_mode & ~current_umask()`。
    inode の既定は 0777）なので、ファイルは作られた瞬間から `mode & ~umask`＝`mode` 以下になる。その後の `chmod(path, mode)` は
    そのままで、umask が落としたビットを戻して `mode` ちょうどにする。`fchmod(2)` は seccomp の許可リストにある。
  - 他の Unix（FreeBSD・OpenBSD・NetBSD・macOS）は、bind の前のソケットへの `fchmod(2)` がファイルのモードを決めるのが Linux の実装で
    移植性が無いので、umask を狭める方法を残し、保存・変更・復元をプロセス内のロック（`static Mutex`）で 1 つにまとめた。同時に
    呼んでも狭めた値は残らない（(2) は無くなる）。(1) は bind(2) 1 回の間だけ残る。ロックを通らない `umask(2)`（組み込んだアプリ等）とは
    並び得る。
  - エラーの扱い（失敗したら fd を閉じて返す）と関数の他の部分は変えていない。起動時だけの経路（データプレーンではない）。
- 試験（`server::uds_tests`。どれも自分を `--exact <名前> --nocapture --test-threads=1` と環境変数付きの子プロセスとして起動して
  本体を子で走らせる。umask・seccomp はプロセス全体に効くため。子が 1 件を実際に走らせたことも `1 passed` で確かめる）:
  - `test_bind_unix_listener_keeps_the_process_umask`（全 Unix）: umask 022 の子で、4 本のスレッドがそれぞれ 0600・0640・0660・0700 で
    `bind_unix_listener` を 1,000 回ずつ呼ぶ間、もう 1 本がディレクトリを作ってはモードを確かめる。最後の umask が 022 のままであること
    （全 Unix）と、狭いモードのディレクトリが 0 個であること（Linux だけ）を見る。
  - `test_socket_file_is_created_no_looser_than_mode`（Linux）: umask 022・077・002・000 と `mode` 0600・0640・0660・0666・0700・0777 の
    組み合わせごとに、`bind_socket_file` の直後（chmod の前）のファイルが `mode & ~umask` であること、`bind_unix_listener` の後が
    `mode` ちょうどであること、umask が変わらないことを見る（カーネルの振る舞いに頼る性質なので、試験で押さえる）。
  - `test_bind_unix_listener_under_strict_seccomp`（Linux x86_64・aarch64）: 子で strict の seccomp を掛けてから
    `bind_unix_listener` を呼ぶ。
- `src/config/mod.rs`: `unix_socket_permissions` の rustdoc の「bind の前後で umask と chmod」を今の方法に直した。
- ガイド: `library.md`（英日）の Platforms に、macOS と BSD では `unix:<path>` のリスナーのソケットファイルを作る `bind(2)` 1 回の間だけ
  プロセスの umask を狭める（その瞬間に組み込んだアプリの他のスレッドが作るファイル・ディレクトリは狭いモードになる。Linux は変えない）
  と 1 文足した。他のガイドの文（`configuration.md` の `unix_socket_permissions`、`security.md` の許可する syscall の表の
  「`chmod`・`fchmod(at)`: Unix ソケットのリスナー」）は今の動きのとおりで、変えていない。

## 製品への影響

- veil のバイナリ（ライブラリの `run` も同じ `entry::run_server`）では、UDS のリスナーは起動のスレッドがリスナーの順に 1 本ずつ
  bind する（リロードでリスナーは変わらない）。そのため (2) は起きない。
- (1) は起き得た（推論。起きたことは観測していない）: bind の間に、既に動いているスレッド（ログ、設定・証明書のリロード、VDS、ACME の発行、先に起動したリスナーの
  ワーカー）と、ライブラリとして組み込んだプログラムではアプリのスレッドが作るファイル・ディレクトリが狭いモードになる。
  窓は bind(2) 1 回で、起動時だけ。Linux では修正で無くなった。他の Unix は 1 回の bind(2) の間だけ残る。
- strict の seccomp と UDS のリスナーの組み合わせは、v0.11.0 まで起動できなかった（v0.11.0 の `bind_unix_listener` は 52020e45 と
  同じ、seccomp を掛けた後に bind する順も、許可リストに umask が無いのも同じであることをコードで確かめた。v0.11.0 のバイナリは
  動かしていない）。`seccomp_mode = "log"` では違反として記録されるはず（確かめていない）。

## 確認

- カーネルの振る舞い（Python で socket → `fchmod` → umask を変えて `bind` → `stat`）: この端末の Linux 6.8.0-149-generic と
  aofish の WSL2 の 6.6.87.2-microsoft-standard-WSL2 の両方で、umask 022・077・000・002・117 × `mode` 0600・0660・0666・0700・0755・
  0777・0000 の 35 通りが全部「`mode` & ~umask」になった（不一致 0）。`fchmod` しないと 0777 & ~umask（umask 022 で 755）。bind の後の
  `fchmod` はパスのファイルを変えない（755 のまま、fd の inode だけ 600）。
- 修正の前（試験だけを 52020e45 に当てた。aofish）:
  - `test_bind_unix_listener_keeps_the_process_umask` を 20 回: 20 回とも落ちた。狭いモードのディレクトリは作った 4,319〜8,045 個の
    うち 4,296〜8,039 個、最後の umask は 077・117・137・177（022 に戻らない）。
  - 一時的に bind するスレッドを 1 本（0660、4,000 回）にした変形を 5 回: 最後の umask は 5 回とも 022 のままで、狭いモード（0660）の
    ディレクトリが 7,309〜7,735 個のうち 508〜703 個（(1) だけの形）。
  - `test_bind_unix_listener_under_strict_seccomp`: 子が `signal: 31 (SIGSYS) (core dumped)` で終わって落ちた。
- 修正の後（aofish）:
  - 上の 20 回: 20 回とも通った（狭いモード 0 個、最後の umask 022）。
  - `server::uds_tests` の 6 件（既存の 3 件を含む）が `--features full` と `--features full,epoll` で通った。
    `cargo test --lib --features full,epoll` は 1,534 件が通った。
  - Linux 以外の枝（ロック + umask）を一時的に Linux で走らせた変形で 10 回: 最後の umask は 10 回とも 022、狭いモードの
    ディレクトリは 4,060〜5,692 個のうち 2,125〜3,309 個（(1) は残る。試験は Linux 以外ではこれを見ない）。
- 製品のバイナリ（`cargo build --features full`、TLS と平文の 2 本の `unix:` のリスナー、ワーカー 1 本）を起動して、ソケットの
  ファイルのモードと、両方のソケットへの HTTP/1.1 の `GET`（TLS の方は TLS 越し）を見た:

  | 起動の条件 | 修正の前（52020e45） | 修正の後（io_uring） | 修正の後（epoll） |
  |---|---|---|---|
  | umask 022、`"0660"` | 660・660、200 | 660・660、200 | 660・660、200 |
  | umask 077、`"0666"` | 666・666、200 | 666・666、200 | 666・666、200 |
  | umask 000、`"0600"` | 600・600、200 | 600・600、200 | 600・600、200 |
  | umask 022、`"0660"`、seccomp strict | SIGSYS で終了（159）、ファイル無し | 660・660、200 | 660・660、200 |
  | umask 022、`"0660"`、seccomp filter | 660・660、200 | 660・660、200 | 660・660、200 |

- `cargo test --lib --features full` を修正の後に 60 回（aofish）: 60 回とも全部通った（毎回 1,576 件）。
- `cargo fmt --all -- --check`、`cargo clippy --all-targets --features full -- -D warnings`、`--features full,epoll`、
  `cargo check --no-default-features` は警告なし。`tools/lint/check-messages.py`・`tools/lint/check-user-docs.py` は 0 件。
- E2E（`tests/e2e_setup.sh` の UDS の上流の試験 `test_e2e_uds_backend_*`）は回せなかった。検証機の cargo のキャッシュに
  `tests/grpc_server` の依存が無く、取得しない約束なので、ビルドで止まった。上の製品のバイナリの確認で代えた。

## 残り

- FreeBSD・OpenBSD・NetBSD・macOS では動かしていない（ロックの枝のコンパイルと試験を含む）。その枝の呼び出しは修正の前と同じ
  `libc::umask`・`libc::bind` で、足したのは `std::sync::Mutex` だけ。BSD の VM・macOS で `cargo test --lib` を回すときに
  `test_bind_unix_listener_keeps_the_process_umask` を見る。
- 他の Unix では (1) が bind(2) 1 回の間だけ残る（ガイドの `library.md` に書いた）。無くすには別の方法が要る（例: 持ち主だけが
  入れる一時ディレクトリの中で bind してから rename する。確かめていない）。
- プロセス全体の状態を変える箇所の監査（`src/`・`crates/` の試験を含む。`tests/` も見た）。同じ種類の誤り（変えて戻す・並列の
  試験を壊す）は他に無かった。変えていない:
  - `umask`: この関数だけ。
  - `std::env::set_var`・`remove_var`・`set_current_dir`: 無い。
  - `chdir`: `security::netbsd::chroot_to`（NetBSD の `chroot_dir`。起動時に 1 回、単体試験は呼ばない）。
  - `setrlimit`: `system::raise_nofile_limit`（起動時と 2 つの単体試験。soft を hard まで上げるだけで、並列の試験を壊さない）、
    `connect_broker::harden`（FreeBSD の接続ブローカーの子プロセスの中だけ）、`tests/standalone/mod.rs` の `raise_nofile_limit`
    （`Once` で 1 回上げるだけ）。
  - `signal`・`sigaction`: `api::App::run` の `SIGPIPE` の無視（ガイドに書いてある意図した動き）、`connect_broker::harden` の
    `SIGPIPE`（子プロセス）、`security::caps::drop_on_all_threads` の `SIGRTMIN+3` の処理（起動時の capability の削除だけ。単体試験は
    子プロセスの中だけ）、`server::setup_signal_handler`・`mesh::envoy::spawn_signal_thread` の signal-hook（起動時。単体試験は呼ばない）、
    `veil::tokio::signal`（利用者が求めたときの signal-hook の登録。足すだけ）。

## 関連

- [F-164](../features/F-164-unix-domain-socket-listener.md)（UDS のリスナー。umask の方法を入れた）
- [B-544](B-544-uring-unit-test-reuses-fd-number-in-shared-process.md)（同じ繰り返しで見つけた。「残り」の 43 件の失敗がこれ）
- [B-254](B-254-seccomp-strict-kills-only-thread.md)（strict はプロセスごと落とす）
- [B-507](B-507-privileged-port-bind-after-privilege-drop.md)（UDS は降格の後に bind する）

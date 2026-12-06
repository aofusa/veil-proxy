# B-522: 静的配信のルートがシンボリックリンクを指すとき、リンクの先を切り替えて SIGHUP しても古い先を配信し続ける

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。Linux。2026-11-30 起票。[B-516](B-516-route-backend-build-failure-falls-through.md) の計画の
「リロードをまたいで残るメモ」の推測を、release ビルドの実験で確かめた。FreeBSD の残りは [B-547](B-547-freebsd-static-root-dirfd-not-reopened-on-reload.md)）**

## 事象

- File のルートの `path` に、リリースごとのディレクトリを指すシンボリックリンク（`current -> releases/1`）を書き、リンクの先を
  `releases/2` へ切り替えてから SIGHUP で設定を読み直しても、veil は `releases/1` の内容を返し続ける。再起動するまで変わらない。
  `ln -sfn` でリンクを付け替えてリロードする配置（よくあるデプロイの形）が効かない。
- 実験（2026-11-30、2026-11-26 の release ビルド、`threads = 2`、キャッシュの設定なし）:
  1. `path = "<dir>/current"`（`current -> rel1`）で起動 → `release-1`
  2. `ln -sfn rel2 current` → `release-1`（リロード前。起動時に解決した先を使うので、ここまでは想定どおり）
  3. SIGHUP（「Configuration reloaded successfully」が出る）→ 4 回とも `release-1`
  4. もう一度 SIGHUP → `release-1`
- 原因の候補（どれが効いているかは直すときに確かめる）:
  - `canonical_base_memoized`・`is_dir_memoized` のメモ（`src/config/loaded.rs` の `CANONICAL_BASE_MEMO`・`IS_DIR_MEMO`）は
    スレッドローカルで、消すのは NetBSD の chroot の後だけ。設定のリロードのスレッドは、最初に解決した結果を次のリロードでも使う。
  - 静的ルートの dirfd の登録（`cache::resolve::register_static_roots`）が、同じパスの文字列では開き直されない。
- nginx は要求ごとに `root` を辿るので、リンクの付け替えはリロード無しで効く。veil は起動・リロードの時に解決した先を使う作り
  （要求ごとに辿らない。F-153）なので、少なくともリロードでは新しい先を見るべき。

## 改修案

- 設定の読み込み（起動・リロード）のたびに、メモを捨ててから解決する（読み込みは要求の経路ではないので、費用は問題にならない）。
- 静的ルートの dirfd も、リロードで解決し直した先が変わっていれば開き直す（FreeBSD の capability mode では、登録済みの
  ディレクトリの外へは変えられない。その場合は今までどおり拒否する）。
- 文書: `routing.md` か `running.md`（英日）に、シンボリックリンクの先は起動・リロードの時に解決することを書く。
- 試験: 自己完結型 E2E で、上の手順の 3 が `release-2` になること（io_uring と epoll。`open_file_cache`・`static_file_cache` の
  有無の両方）。

## 原因（2026-12-06 に確かめた）

自己完結型 E2E（下の「確認」）を修正の前の木で回して再現し、修正の各部分を環境変数で外せる一時的なビルド（確かめた後に消した）で、
どれがどの場合に効いているかを分けた（記録: `docs/artifacts/v0120-backlog/b-522/01-repro-before-fix.txt`・`02-attribution.txt`）。
原因は 3 つあり、場合によって効くものが違う。

1. **起動時に開いた静的ルートの dirfd（Linux の `cache::resolve` の `LINUX_ROOTS`、`OnceLock`）**。起動時に登録したルートの下の
   ファイルは、全プロトコル・キャッシュの有無を問わず、この dirfd に対する `openat2(RESOLVE_BENEATH)` で開く。dirfd はリンクを辿った
   起動時の先（`releases/1`）を指したまま開き直されないので、リロードしても再起動まで古い先を返した。修正の前の木では、キャッシュ無し・
   キャッシュ有り・seccomp と Landlock の下のどれも、リロードの後に `release-1` を返した。開き直しだけを外したビルドでも同じ 3 件が落ちた。
2. **リロードのスレッドのメモ（`config::loaded` の `CANONICAL_BASE_MEMO`、スレッドローカル）**。リロードはいつも同じスレッドで走るので、
   最初のリロードで解決した canonical 形を以後のリロードでも使った。これは封じ込めの検査の基準（`sendfile_base_contains`）で、
   dirfd を使わないルート（リロードで足したルート・dirfd の無い OS〈macOS・OpenBSD・NetBSD・Windows〉・openat2 の無いカーネル）で効く。
   リロードで足したルートは、2 回目の付け替えのリロードの後に 403 を返した（名前で開いたファイルの正規化したパスが新しい先で、
   基準が古い先）。メモを捨てないビルドではこの 1 件だけが落ちた。起動時の読み込みは別のスレッド（メイン）なので、起動時に dirfd を
   開いたルートの最初のリロードには効いていなかった（そこでは 1. が効く）。
3. **パスをキーにする静的配信のキャッシュ（`open_file_cache`・`static_file_cache`・圧縮の結果）**。リロードはこれらを捨てていなかった
   （捨てるのは登録されていないルートの集合が変わったときだけ。B-431）ので、`valid_duration_secs`（既定 60 秒）の間、古い先のエントリを
   返した（登録済みのルートは `release-1`、リロードで足したルートは古い先の正規化したパスが新しい基準の外になって 403）。キャッシュを
   捨てないビルドでは、キャッシュ有りの 3 件（seccomp と Landlock の下を含む）が落ちた。

効いていなかったもの: `IS_DIR_MEMO`（ディレクトリかどうかしか持たないので、リンクがファイルとディレクトリの間で付け替わらない限り
値は同じ）、`mode = "memory"`（読み込みのたびにファイルを読むので前から追従していた。修正の前の木でも通った）、ディスクの監視
（`watch = true` の inotify はルートの差し替えで付け直すが、作り直すエントリも 1. の dirfd から開く。リロード無しでは追従しない
ことを確かめたので [B-546](B-546-watch-symlink-switch-without-reload-linux.md) に分けた）。

## 修正

- `config::loaded::resolve_routes`（起動・リロード・`veil -t` の読み込み）の最初でメモ（`CANONICAL_BASE_MEMO`・`IS_DIR_MEMO`）を捨てる
  （`clear_file_root_memos`。chroot の後の解決し直しも同じ関数を使う）。メモは 1 回の読み込みの中でだけ使う。要求の経路はメモを
  読まない（B-516）ので費用は読み込みにしか掛からない。副作用として、`path` が無くなった（リンクの先が消えた）File のルートの
  リロードは、起動と同じく設定の誤りで拒まれる（以前はリロードのスレッドのメモに残っていれば通った）。
- `cache::resolve::set_configured_roots`（設定の読み込みのたび。起動は `register_static_roots`、リロードは `reload_config` の確定の
  ところから呼ぶ）で:
  - Linux: 登録済みの全部のルート（設定から外れたものも。入れ子の外側のルートの要求が内側の dirfd を使うことがある）のパスを
    `open(O_DIRECTORY)` で開き直し、`fstat` のデバイス・inode が dirfd と違えば `dup3(新しい fd, dirfd, O_CLOEXEC)` で dirfd の指す先を
    原子的に替える（`linux_impl::reopen_replaced`）。dirfd の番号は変えずプロセスの終わりまで閉じないので、要求の経路は今までどおり
    表の番号を読むだけ（読むもの・syscall・ロック・確保は増えない）。`openat2` を発行中の要求はカーネルがその呼び出しの間だけ古い
    ディレクトリの参照を持ち、差し替えの前に開いたファイルで応えている要求はそのファイルを最後まで使う。古いディレクトリは参照が
    無くなったときにカーネルが閉じる。開けないルートは前の dirfd のまま（設定のルートなら warn）。同時のリロード（SIGHUP と VDS）は
    Mutex で順に行う。
  - unix: 各ルートのパスが指すもの（`metadata` のデバイス・inode）を覚え、前の読み込みと変わったら `true` を返す
    （`note_root_identities`。dirfd の無いルート・OS のキャッシュも捨てるため）。
- `reload_config`: `set_configured_roots` が `true` なら `open_file_cache`・静的コンテンツキャッシュ（圧縮の結果を含む）を捨て、ディスクの
  監視の世代も全部進める（`cache::watch::invalidate_all`。差し替えの前に古い先で開き、捨てた後に入れられたエントリを、監視するルート
  では使わせない）。
- seccomp: リロードのスレッドが新たに使う syscall は `open`/`openat`・`fstat`/`statx`/`newfstatat`・`dup3`・`close` で、4 つの許可リスト
  （x86_64・aarch64 × io_uring・reactor）に元から入っている（追加なし）。Landlock: リロードのスレッドは Landlock の前に作られるので
  新しい先を開けるが、ワーカーが新しい先を読めるのは `landlock_read_paths` の中だけ。リンクに付けた規則は起動時の先にしか効かない
  （2026-12-06 に手で確かめた: 規則がリンク → リロードの後 404、親のディレクトリ → `release-2`。`03-manual-checks.txt`）。
- FreeBSD は変えていない。capability mode では、起動時に登録したパスの文字列のルートは `check_capability_mode_reload` を通る
  （`is_registered_static_root` はパスの文字列で照合する）のでリロードは成功し、起動時に開いた dirfd から古い先を配信し続ける。
  capability mode の外も同じ dirfd（`STATIC_DIRS`）を使うので再起動まで古い先（[B-547](B-547-freebsd-static-root-dirfd-not-reopened-on-reload.md)）。
- 文書: `routing.md`「Symbolic Links in `path`」（新設。読み込み時に解決すること、付け替えたら SIGHUP か管理 API、リロードまでの
  振る舞い、Landlock は親のディレクトリを許可する、FreeBSD は再起動）、`running.md` の Graceful Reload の対応表と capability mode の
  段落（英日）、`examples/config.toml` の File のルートの `path` の 1 行。

## 確認（2026-12-06、この機械〈Linux 6.8、4 CPU〉）

- 自己完結型 E2E `tests/standalone/static_root_reload_tests.rs`（新設、`cfg(unix)`）: `current -> releases/1` で起動し、HTTP/1.1・h2c・
  HTTP/2・HTTP/3 で `release-1`、付け替えてリロードの前は新しい先を返さない（Linux は起動時の先を返す）、SIGHUP の後は `release-2`、
  もう一度付け替えて `release-3`。組み合わせは キャッシュ無し・`open_file_cache` と `static_file_cache` 有り・`mode = "memory"`・
  リロードで足したルート（キャッシュ無し・有り）・seccomp（`filter`）と Landlock（許可は試験のディレクトリ、書き込みの許可は空）の下。
  Linux では dirfd を開き直したログが 2 回出ることも見る。
  - 修正の前の木（`--features full`）: 5 件中 4 件が落ちた（メモリのモードだけ通った）。
  - 修正の後: `--features full`・`--features full,epoll` とも 5 件すべて通った。
- 単体試験 `config::loaded::b522_file_root_tests::b522_each_load_resolves_the_symlink_again`（同じスレッドで 2 回読み込み、
  2 回目の canonical 形が付け替えた先になる）。
- `cargo fmt --all -- --check`、`cargo clippy --all-targets --features full -- -D warnings`、同 `--features full,epoll`、
  `cargo check --no-default-features`: 通った。`cargo test --lib --features full`: 1578 件通った。
- 自己完結型 E2E 全体: `--features full` 109 件、`--features full,epoll` 109 件、すべて通った（この後に試験の中の Landlock の
  待ち方と FreeBSD の期待値だけを書き換え、B-522 の 5 件を両方のバックエンドで回し直して通った）。
- 共有の E2E（`./tests/e2e_setup.sh test`、`full`、io_uring）: 597 件通った。

## 残り

- FreeBSD（capability mode の内外）・OpenBSD・NetBSD・macOS では E2E を回していない（この機械では作れない）。FreeBSD は B-547 の
  挙動（再起動まで古い先）を試験が期待するように書いた。macOS・OpenBSD・NetBSD は名前で開く経路なので、メモを捨てたことで
  リロードの後に新しい先になるはずだが未確認。Windows は試験の対象外（`cfg(unix)`）で、ルートの同一性の比較（キャッシュを捨てる）も
  unix だけ。
- キャッシュを捨てた直後に、差し替えの前に古い先で開いた要求がエントリを入れると、`watch` の無いルートではそのエントリが
  `valid_duration_secs` まで残り得る（捨てる時と入れる時の間の短い窓。`watch` のルートは世代を進めるので残らない）。閉じるには
  要求の経路で世代を読む必要があり、今回は入れていない。
- 共有の E2E の epoll 版（`VEIL_E2E_FEATURES="full,epoll"`）は回していない（自己完結型 E2E は両方で回した）。
- `watch = true` でリロード無しの付け替えに追従しない件は [B-546](B-546-watch-symlink-switch-without-reload-linux.md)。

## 関連

- F-153（静的配信のパスの解決）・B-64（メモ化）・[B-516](B-516-route-backend-build-failure-falls-through.md)

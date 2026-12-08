# B-546: `watch = true` でも、File のルートの `path` のシンボリックリンクを付け替えただけ（リロード無し）では新しい先を配信しない（Linux）

**状態: 修正済み（2026-12-07、fix/v0120-b546-watch-root。Linux。2026-12-06 起票。[B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md) の確認で見つけた。
FreeBSD は [B-547](B-547-freebsd-static-root-dirfd-not-reopened-on-reload.md)、他の OS は下の「OS ごとの動き」）**

## 事象

- `docs/guide/compression-cache.md` の「Static File Caches Follow Disk Changes」（英日）は、`watch = true` なら「ルートの `path` の
  `mv`・シンボリックリンクの付け替え」でもキャッシュを作り直して追従すると書いている。
- Linux で試すと追従しない（2026-12-06、B-522 を直した木の debug ビルド、`open_file_cache_watch = true`・`[static_file_cache] watch = true`、
  `threads = 1`）:
  1. `path = "<dir>/current"`（`current -> releases/1`）で起動 → `release-1`
  2. `ln -sfn releases/2 current.tmp && mv -T current.tmp current`、2 秒待つ → `release-1`（2 回とも）
- 記録: `docs/artifacts/v0120-backlog/b-522/03-manual-checks.txt`

## 原因（2026-12-07 に確かめた）

1. **起動時に開いた静的ルートの dirfd（`cache::resolve` の `LINUX_ROOTS`）**。起票の読みどおり。inotify の監視は親ディレクトリの
   通知でルートの差し替えを捉え、監視を付け直して世代を進める（`cache::watch` の `Owner::Parent`・`reattach`）が、作り直すエントリは
   古いディレクトリを指したままの dirfd に対する `openat2` で開いていた。修正の前の木（試験だけを当てた木）で、監視の試験は 20 秒
   待っても全プロトコルで `release-1` を返した（下の「確かめたこと」）。
2. **版の比較が大きさと更新時刻だけ（キャッシュの使い回し。設計の「dirfd を開き直してから世代を進める」だけでは足りなかった部分）**。
   1. だけを直した木（下の「開き直しだけ」）では、新しいリリースのファイルの大きさと更新時刻が前のリリースと同じとき、付け替えを
   捉えて dirfd を開き直した（dirfd は `releases/2` を指していた。`/proc/<pid>/fd` で確かめた）後も、`release-1` を返し続けた。
   - 静的コンテンツキャッシュの本体（B-496）: 同じ版（大きさ・更新時刻）の本体を入れ直すときは、前の本体と圧縮結果を残して時刻と
     世代だけを新しくする。世代が進んだ後の最初の要求は新しいファイル（`release-2`）を読んでそれを返すが、入れ直しで前の本体
     （`release-1`）が新しい世代で残り、次の要求からは（open_file_cache のエントリと同じ版なので B-349 の照合も通って）`release-1` を
     返した。入れ直すたびに時刻も新しくなるので、`valid_duration_secs` でも直らない。HTTP/1.1 の圧縮・rustls の経路
     （`load_file_bytes`）も同じ。
   - open_file_cache の fd（B-348）: 本体だけを読み直すとき、開き直したファイルが前のエントリと同じ版なら前のエントリの fd を使い回す。
     付け替えと重なった要求がこれを通ると、新しい世代のエントリが古いファイルの fd を持つ（HTTP/1.1 はその fd を `sendfile` で送る）。
   - 大きさと更新時刻が揃うのは珍しくない。カーネルのファイルの時刻は粗い時計の刻み（このカーネルで数 ms）なので、続けて書いた
     ファイルは同じ更新時刻になる。更新時刻を固定する再現可能なビルド（Nix のストアは 1 秒）のリリースも、大きさが同じファイルは
     見分けが付かない。最初の試験の実行で seccomp・Landlock の試験 2 件だけが落ちたのは、その実行でたまたま `index.html` の更新時刻が
     揃ったからで、サンドボックスとは関係なかった（同じ手順を `touch -r` で揃えると seccomp も Landlock も無しで `release-1` のまま、
     `touch -d 2020-01-01` でずらすと `release-2` になった）。
   - 付け替えと重なった要求の残すエントリも同じ形になる。HTTP/1.1 の本体の登録（`insert_bytes`）は読んだ後に世代を読むので、
     付け替えの前に古いファイルから読んだ本体が新しい世代で入ることがある。版が大きさと更新時刻だけなら、それが新しいファイルの
     エントリと同じ版として使われ、上の入れ直しで残り続ける。
3. **リロードで初めて監視を付けたときの監視のスレッドが Landlock の外**。監視のスレッドは最初の `register` が作る。起動時はサンドボックスの
   後にメインスレッドが作るので中だが、リロードで初めて `watch` を有効にしたときはリロードのスレッド（Landlock の外）が作り、
   `docs/guide/security.md` の表（「静的配信の監視は中」）と違っていた。監視のスレッドがルートを開き直すようにすると、Landlock の
   外の先へも切り替えられてしまう（ワーカーはそこを読めないので 404）。
4. **付け直しが親ディレクトリの監視も外していた**（`reattach` が `remove_root`）。付け直しの `attach` はルートを開けないと親を付ける
   前に失敗するので、まだ無い先へ付け替えると親の監視ごと無くなり、以後の付け替えを捉えなかった（`register` は `active` のルートを
   付け直さない）。外して付け直すと wd が変わり、その間に届いていた次の付け替えの通知を捨てることもあった。

## 修正

- `cache::resolve`（Linux）: B-522 の開き直しをルート 1 つの関数（`linux_impl::reopen`）に分け、リロード（`reopen_replaced`）と監視
  （`reopen_static_root`。表に無いルートは `None`）の両方から呼ぶ。開くフラグは起動時の登録と同じ定数（`ROOT_OPEN_FLAGS`）、比べるのは
  デバイス・inode、差し替えは `dup3(新しい fd, dirfd, O_CLOEXEC)`。リロード・監視の同時の開き直しは 1 つの Mutex で順に行う。
- `cache::watch`（Linux の inotify）:
  - 親ディレクトリでルートの名前が作られた・移されてきた（`IN_CREATE`・`IN_MOVED_TO`）ら、`follow_root` が dirfd を開き直してから
    配下の監視を付け直し、最後に世代を進める（開き直しの後に進めるので、進んだ世代を読んで作るエントリは新しいディレクトリから開く）。
  - 開けない（先が無い・ディレクトリでない・Landlock の外）ときは dirfd・監視・世代を変えず、付け替え 1 回につき 1 回 warn する
    （`Static file watch: <path> was switched to a target that cannot be opened as a directory (...); still serving the previous directory ...`）。
    リンクを辿った先へ向かう途中にある最も深い既存のディレクトリ（`pending_anchor`。`releases/4` なら `releases`）に `Owner::Pending`
    の監視を付け、そこで名前が作られた・移されてきた・属性が変わったら開き直しをやり直す（警告はしない）。見始める前に先が現れた
    場合のために、付けた直後にもう一度確かめる。次の付け替え・リロード（`invalidate_all` から `after_reload`）でもやり直す。
  - 通知が溢れた（`IN_Q_OVERFLOW`）ら、全ルートの dirfd を今のパスと比べてから全部の世代を進める（溢れた分に付け替えがあったかも
    しれない）。
  - `reattach` は配下（`Owner::Dir`）と待ち（`Owner::Pending`）だけを外し、親の監視は残す（wd が変わらない）。
  - 監視のスレッドは最初に `security::landlock_restrict_current_thread` を呼ぶ（リロードのスレッドが作ったときも Landlock の中。
    起動時に作ったときは同じルールセットをもう 1 層掛けるだけ。Landlock が無ければ何もしない）。
- `cache`（全 OS の版の比較）: `FileVersion` と open_file_cache の使い回しの判定（`ReusableFileInfo::same_version`）に、どのファイルか
  （`FileId` = 装置と inode の番号）を足した。本体（B-496）・fd（B-348）・B-349 の照合は、同じファイルの同じ大きさ・更新時刻のときだけ
  使い回す。値は開いたファイルの `Metadata`（`dev()`・`ino()`）か、F-304 の `statx`（`STATX_INO` を足し、装置の番号は `makedev` で
  `st_dev` と同じ形にする。2 つの経路で作ったエントリが同じファイルで同じ値になる）から取る。syscall は増えない。エントリが 16 バイト
  増え、本体のキャッシュに当たった要求の版の照合が 16 バイト増えるだけ。inode の番号の無い OS（Windows）は 0 のまま（以前と同じ）。
- 文書（英日）: `compression-cache.md` の「Static File Caches Follow Disk Changes」に **Swapping `path`**（OS ごと、Landlock）、
  `routing.md` の「Symbolic Links in `path`」、`security.md` のスレッドの表（静的配信の監視を 1 行に分けた）と seccomp の段落、
  `running.md` の Graceful Reload の表、`examples/config.toml`（`open_file_cache_watch`・File のルートの `path`）。

## 差し替えと重なった要求が見るもの（Linux）

- ファイルを開く 1 回の `openat2` は、カーネルがその呼び出しの間だけ古いディレクトリの参照を持つので、古いディレクトリか新しい
  ディレクトリのどちらか一方で解決する（1 回の open の中で混ざらない）。開いたファイルで応えている要求は、そのファイルを最後まで送る。
- 世代を進める前に読んだ世代で作ったエントリは、進んだ後は使われない。進んだ後に読んだ世代で作るエントリは新しいディレクトリから
  開く。重なった要求が古いファイルから読んだ本体・fd をキャッシュに残しても、どのファイルかが違うので新しいファイルのエントリとは
  照合が合わず、次の要求で読み直して置き換える。
- 事前圧縮の兄弟（`app.js.br`）は元のファイルとは別に開くので、重なった 1 つの応答で、元のファイルの検証子と兄弟の本体が別の
  ディレクトリのものになることはあり得る（世代が進んだ後は両方とも新しいディレクトリ）。
- 圧縮の結果のキャッシュは、圧縮の前（本体を読んだ後）に世代を読む（F-272 からの順序）。重なった要求が古い本体を圧縮した結果が
  新しい世代で入ることがあり、元のファイルの大きさと更新時刻（秒）が同じなら、`valid_duration_secs` までか、そのパスの本体が
  入れ替わるまでその圧縮結果を返す。付け替えに限らない F-272 の順序の問題として残す（下の「残り」）。

## OS ごとの動き

- Linux: 上のとおり、リロード無しで追従する（io_uring・epoll とも。監視と開き直しはランタイムに依らない同じコード）。
- FreeBSD（実行していない。コードの読み）: kqueue の監視は付け替えを捉えて世代を進めるが、作り直すエントリも起動時に開いた
  ディレクトリ（`security::capsicum` の `STATIC_DIRS`）から開くので、再起動まで古い先を返す。`watch` の有無を問わない。
  [B-547](B-547-freebsd-static-root-dirfd-not-reopened-on-reload.md)（リロードでも開き直さない）と同じ形で、直すならそちらで一緒に直す。
- macOS・OpenBSD・NetBSD（kqueue）・Windows（`ReadDirectoryChangesW`）（実行していない。コードの読み）: 静的配信はファイルを名前で
  開き（`canonicalize`）、最後の読み込みで解決した `path` の正規化したパス（`canonical_base`）で封じ込めを検査する。別のディレクトリを
  `path` の名前へ移す（`mv`）のは正規化したパスが変わらないのでリロード無しで追従する。シンボリックリンクを付け替えると正規化した
  パスが新しい先になって基準の外になるので、リロードまでリンクの下の要求を 403 で拒む（監視は世代を進めるだけ）。Linux のリロードで
  足したルート（dirfd の表に無く名前で開く）も同じ 403 で、これは試験で確かめた。
- `watch` が無ければ、どの OS も付け替えはリロードで反映する（B-522。FreeBSD は再起動）。

## 確かめたこと（2026-12-07、aofish の WSL2〈Linux 6.6、16 CPU〉、debug ビルド）

自己完結型 E2E（`tests/standalone/static_root_reload_tests.rs`。どの試験も `releases/<n>/index.html` の大きさと更新時刻を揃える〈大きさと
更新時刻では見分けられないリリース〉。付け替えは `ln -sfn` と同じ名前の差し替え、全プロトコル〈HTTP/1.1・h2c・TLS の HTTP/2・HTTP/3〉で
20 秒まで待つ）を `cargo test --test standalone_e2e --features full -- b546 b522` で回した:

| 試験 | 修正前（試験だけ。8ec43b36） | 開き直しだけ（どのファイルかの比較を外した一時的なビルド） | 修正後 |
|---|---|---|---|
| `b546_watch_follows_symlink_switch_without_reload`（両キャッシュ・`watch`。2 → 1 → 消して 3 → 無い 4〈警告 1 回、3 のまま〉→ 4 を作る → ディレクトリを `current` へ移して 5） | 失敗（全プロトコル `release-1`） | 失敗（全プロトコル `release-1`） | 通る |
| `..._without_file_caches`（キャッシュ無し・`watch`） | 失敗 | 通る | 通る |
| `b546_watch_under_seccomp_and_landlock`（2 へ追従、許可の外へは切り替えず `Permission denied` の警告、リロードの後は 404） | 失敗 | 失敗 | 通る |
| `b546_watch_added_by_reload_runs_inside_landlock`（同じ手順で、`watch` をリロードで有効にする） | 失敗 | 失敗 | 通る |
| `b546_without_watch_symlink_switch_waits_for_reload`（`watch` 無し。キャッシュ有り・無し。2 秒 `release-1` のまま、リロードで 2） | 通る | 通る | 通る |
| `b546_watch_on_a_route_added_by_reload_needs_a_reload`（リロードで足したルート。付け替えで 403、リロードで 2） | 通る | 通る | 通る |
| B-522 の 5 件 | 通る | 通る | 通る |

- 監視のスレッドが自分に Landlock を掛ける 1 行だけを外した一時的なビルドでは、`b546_watch_added_by_reload_runs_inside_landlock` が落ちた
  （リロードのスレッドが作った監視のスレッドが Landlock の外で許可の外の先を開き直し、`reopened` が出て警告が出ない）。
  `b546_watch_under_seccomp_and_landlock`（起動時に作った監視のスレッド）は通った。Landlock の中でも `landlock_read_paths` の中の先
  （`releases/2`）は開き直せる（両方の試験の最初の付け替え）。
- 修正後の B-546 の 6 件を 20 回続けて回した: 6 件とも 20 回中 20 回通った（落ちた回は無い）。
- 単体試験: `pending_anchor`（相対・途中の段が無い・リンクの先がリンク・先がファイル）、静的コンテンツキャッシュの入れ直し（大きさと
  更新時刻が同じ別のファイルは前の本体を残さず圧縮し直す）と B-349 の照合（別のファイルの版はミス）。
- `cargo fmt --all -- --check`・`cargo clippy --all-targets -- -D warnings`（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`）・
  `cargo check --no-default-features`・`cargo check --no-default-features --features http2`: すべて成功。
- `RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --no-default-features --features full,api`: 8ec43b36 の上では `CacheConfig::store` の
  説明のリンク（main の 5ed5adf3 で直した B-494 の 1 行）だけで失敗し、その 1 行を当てると成功（この変更の文書のエラーは無い）。
- `cargo test --lib --features full`（1603 件）・`cargo test --test integration_tests --features full`（63 件）・
  `cargo test --test standalone_e2e --features full`（135 件）・同 `--features full,epoll`（135 件）: すべて通った。

## 残り

- リロードで足したルート（Linux でも dirfd の表に無い）は、付け替えると次のリロードまで 403（上の「OS ごとの動き」）。表に足すには
  リロードで dirfd を開いて `OnceLock` の表を作り直す仕組みが要る。
- 監視するのは `path` の最後の段だけ。それより上の段のリンク（`/var/www/current/public` の `current`）の付け替えはリロードで反映する。
- 監視の開き直しは B-522 の「ルートが指すもの」の記録（`note_root_identities`）を更新しない。付け替えの後の最初のリロードは、先が
  変わったとみなして静的配信のキャッシュをもう 1 度捨て、info の行を 1 本出す（中身は正しい。作り直しが 1 回増えるだけ）。
- 圧縮の結果のキャッシュの世代の読み取りが本体を読んだ後（上の「重なった要求が見るもの」）。`get_or_compress` に本体を読む前の
  世代を渡すか、`file_ident` にどのファイルかを足すと閉じる（HTTP/2・HTTP/3 の `build_bytes_response` まで値を渡す変更になるので、
  ここではしていない）。
- FreeBSD は B-547。macOS・OpenBSD・NetBSD・Windows の上の動きは実行して確かめていない。
- 起動時に作った監視のスレッドは Landlock の同じルールセットを 2 層持つ（害は無い）。

## 関連

- [B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md)・[B-547](B-547-freebsd-static-root-dirfd-not-reopened-on-reload.md)・
  F-272（`watch`）・F-153（dirfd）・F-304（`statx`）・B-348（fd の使い回し）・B-349（版の照合）・B-496（同じ版の入れ直し）・B-219（Landlock の
  スレッド）

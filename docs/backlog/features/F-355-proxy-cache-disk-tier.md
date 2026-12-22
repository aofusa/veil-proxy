# F-355: プロキシのキャッシュのディスクの層を使えるようにする

**状態: 第 1 段・第 1b 段 実装済み（2026-12-22。層の核と、配線する前の核の直し。Linux の試験のビルドだけにあり、データプレーンは B-494 の警告のまま〈`disk_path` を書いた
ルートは警告してメモリに置く〉）。第 2〜4 段は未着手（2026-12-07 起票。[B-494](../bugs/B-494-proxy-cache-storage-settings-not-applied.md)
の作業で、ディスクの層をデータプレーンに出さずに警告にしたので分けた）**

設計の検討と決めたこと: `docs/artifacts/v0120-backlog/designs/F-355-design-proposal.md`（main f35b9751 を読んだ検討）と
`F-355-decisions.md`（決めたこと。書いていないところは検討のとおり）。この票は両方から書いた。

## 背景

- `[route.cache] disk_path`・`max_disk_size`・`memory_threshold`（と `use_async_io`）は、v0.11.0 まで一度も効いていなかった
  （全体のマネージャーは `disk_path = None` で作っていた）。B-494 でストアをルートの `max_memory_size` ごとにしたとき、ディスクの層は
  データプレーンのストアに付けず、`disk_path` を書いたルートは設定の読み込みのたびに警告するようにした（応答はメモリに置く）。
- 前の `src/cache/disk.rs`（`DiskCache`）とマネージャーのディスクの経路は、そのままでは出せなかった: 本番の名前へ直接書く
  （書きかけが見える）、umask のままの権限、起動のたびに 0 から数える大きさ、同じキーの書き直しで二重に数える、索引と
  ファイルを別々に消す（消したファイルを指すエントリ・数えたままのファイル）、ワーカーの上の同期のファイル操作
  （`invalidate` の `remove_file`・PURGE の `remove_dir_all`）、サンドボックスの許可が無い。

## 決めたこと（`F-355-decisions.md` の要約）

- `disk_path`（正規化したディレクトリ）ごとに 1 つの層。起動時だけ作り、プロセスの終わりまで生きる。ファイルを作る・書く・
  名前を変える・消すのは層ごとの 1 本のスレッドだけ。ワーカーは外れの経路でディスクを待たない（列に上限。進めない保存は
  やめる）。ファイルは chunked の枠を解いた生の本文を先頭から。名前はプロセスごとの乱数の世代のディレクトリの下の数え上げ。
  メタデータはメモリ。ファイル 0600・ディレクトリ 0700・`O_EXCL|O_NOFOLLOW`。エントリが見えるのは書き終えて索引へ入れた後。
- 厳密な数え方: 作る前に予約し、溢れたら戻し、消し終えてから返す。`max_disk_size` とファイルの数は超えない。メモリの上限も
  同じ段で厳密にする（読んでから入れるのでなく、予約してから入れる）。
- 当たり: 層のディレクトリの fd の下で開き、開くたびに（装置, inode, 大きさ）を確かめる。頭を送る前の失敗は上流から取り直し
  （`refill`）、頭を送った後の失敗は応答を切る（HTTP/1.1 は閉じる・HTTP/2 は RST_STREAM・HTTP/3 は reset。短い本文で普通に
  終えない）。
- 再起動: 空から始める。前の世代は層を使う前に消す。ファイルを拾い直さない。
- 新しい io_uring の opcode・seccomp の syscall を足さない（基本の設計で）。Landlock は層のルートを fd で許す。FreeBSD は
  権利を絞った dirfd を層が持つ。リロードで初めて現れた `disk_path` は許可しない（警告して再起動までメモリ）。
- `use_async_io` は非推奨にして警告して無視する。ディスクのエントリの追い出しは作った順（当たりで新しさを書かない）。
- 使えないディレクトリは起動の誤り（終了の状態 1。`veil -t` も同じ行）。リロードでは警告してそのルートはメモリ。
- 1 エントリの上限は `max_disk_size / 8`（新しいキーは無い。置かなかった理由 `too_large` を数える）。
- 止めるとき、層のスレッドは `run_server` が切り離した仕事に使う期限の中でこの世代のファイルを消す。残りは次の起動が消す。
- 1 つのディレクトリを 2 つのプロセスで使うのは、起動時に `<disk_path>/.lock` の `flock` で断る（`veil -t` は錠を取らない）。
- キャッシュしたエントリへの Range と HEAD は F-355 に入れない（票も作らない。下の「しないこと」）。

## 段（それぞれ単独で入れる）

| 段 | 中身 | OS |
|---|---|---|
| 1（済み） | `src/cache/disk.rs` の層の核（準備の検査・錠・層のスレッド・予約・書き込みの仕事・`DiskBody`）、メモリの上限を厳密に。試験からだけ使う。[B-715](../bugs/B-715-cacheable-statuses-accepts-206.md) | 切り替え無し（B-494 の警告のまま） |
| 1b | 第 1 段の核の直し（製品へ配線する前の条件。[下の節](#第-1b-段核の直し製品へ配線する前の条件)）。まだ試験のビルドだけ。実装済み | 切り替え無し |
| 2 | Linux のデータプレーン（io_uring・epoll）: 取り込みの状態機械・早めの方針の確かめ・chunked の逐次の解き・PURGE の世代・`admit_disk`・HTTP/1.1（平文・kTLS・ユーザー空間の TLS）・HTTP/2・HTTP/3 の当たり・古いエントリの経路・誤りの扱い・起動の順・Landlock を fd で・seccomp の写しを全部見直す。ワーカーを塞がないファイルの送り方（静的配信も使えるところに置く。[B-714](../bugs/B-714-static-file-body-send-blocks-worker-on-cold-pages.md)）。決めたことの問 3 の計測 | Linux で有効 |
| 3 | FreeBSD・OpenBSD・NetBSD・macOS・Windows を 1 つずつ（それぞれのゲスト・ホストで試験とセキュリティの E2E）。[B-717](../bugs/B-717-openbsd-unveil-rwc-dirs-created-root-owned.md) は OpenBSD と一緒 | OS ごと |
| 4 | リロードの規則・検査の文・`veil -t`・メトリクス・`use_async_io`・ガイド（英日）・`examples/config.toml`・docs/dev の規則・B-494 の警告を消す | 全部 |

その後: [F-380](F-380-proxy-cache-hit-path-per-worker-index.md)（プロキシのキャッシュの当たりの経路を F-361 の形に）。
[B-716](../bugs/B-716-proxy-cache-not-invalidated-by-unsafe-requests.md) は第 2 段の後に単独で。

## 第 1b 段（核の直し。製品へ配線する前の条件）

2026-12-22 の第 1 段の見直しの後に決め（`F-355-decisions.md` の最後の節）、同じ日に直した。まだ試験のビルドだけで、製品の
ビルドと要求の経路には何も足していない。上の「決めたこと」・下の「第 1 段で入れたもの」と食い違うところは、この節が優先する。

1. **起動の掃除は、自分が作った名前だけを消す**（`sys::Walk`・`sys::scan`）。消すのは `live-<16 進 16 桁>` のディレクトリと、その
   中のシャード（2 桁のディレクトリ）と、その中の `<16 桁>`・`.w-<16 桁>` の普通のファイルだけで、開いた fd の `st_dev` が
   ルートと同じもの。知らない名前（形が同じでも種類が違うもの・リンクを含む）が 1 つでもあれば、何も消さず、錠のファイルも作らずに
   準備で断る: `holds "notes.txt", which veil did not create; use a directory of its own, because veil deletes what an earlier
   start left in it`。例外は root の持ち物のディレクトリ `lost+found`。準備の後に現れた名前も消さない（消す側も同じ形の検査を
   通る。あるうちは 4 で使わない）。
   - 準備は前の世代の全部の名前を読む（`readdir` だけ。種類を教えないファイルシステムでは 1 つずつ `fstatat`）。普通に止めた後は
     世代が残らないので、ファイルの数に比例する時間が掛かるのは異常終了の後の起動だけ（測っていない）。
   - 同じファイルシステムの bind mount は `st_dev` が同じなので見分けない（形の合う名前の中だけの話）。
2. **親の持ち主・権限を見ない**（`sys::open_root`）。親を `O_PATH|O_DIRECTORY` で 1 回だけ開き、`disk_path` の最後の成分は、
   その fd の下で作り（`mkdirat`）、`O_DIRECTORY|O_NOFOLLOW` で開く（パスで 2 回解決すると、途中のディレクトリに書ける利用者が、
   作ってから開くまでの間に別の場所へ向けられる）。開いた fd の `fstat` で持ち主（実行時の利用者）と `mode & 0o077 == 0` を確かめる。以後は全部その fd から相対。`canonicalize` は使わない。
   - 無ければ最後の成分だけ 0700 で作り、開いた fd で、作った利用者の持ち物・0700・空であることを確かめてから（`check_created`）
     降格先へ `fchown` し、同じ規則で確かめ直す。
   - `..` のある `disk_path` は断る。
   - 許可がちょうど 02770 で、持ち主が自分のときだけ、`fchmod` で 0700 に落として続ける（警告を 1 回）。kubelet が `fsGroup` を
     付けたボリュームをマウントするたびに 0700 のディレクトリへ足す形で、直さないと Pod を作り直した後に起動を断る。ほかの許可
     （0750・0755・0770・0777・02775 など）は、書き間違えた `disk_path` のほかの者の許可を壊さないように、今までどおり断る。
     順は「全部の層の中を調べる → `fchmod` → `fstat` で確かめ直す → もう一度中を調べる → 錠」。実機の kubelet では確かめていない。
   - 層どうしの重なりは、全部の層を開いてから見る（`DiskTier::prepare_all`。第 2 段はこれを 1 回だけ呼ぶ）: ルートの
     （`st_dev`, `st_ino`）が同じなら断り、入れ子は 1 の知らない名前か、辿ったディレクトリの番号の一致で断る。
   - ガイドに書くこと（第 4 段）: 専用のサブディレクトリを指定する（例 `/var/cache/veil/proxy`。k8s ではマウントした場所の下）。
     veil が 0700 で作る。veil が信用するのはそのディレクトリ自身だけで、親に書ける別の利用者はキャッシュを使えなくできる（中身は
     読めない・差し替えられない）。
3. **前の世代を消してから新しい世代を作る**（`Worker::start`）。失敗したら `retry`（1 秒）の間隔でやり直し、60 回の後は 60 倍の
   間隔にする（諦めない: 場所が空けば、起動し直さなくても使える）。使えるようになったら `info` を 1 回出す。途中まで作った世代は足りないものだけを作る。
4. **残り物があれば READY にしない**。前の世代の読めないもの・消せないもの・知らない名前が 1 つでも残る間は使わず、消せるものは
   消し、残ったものの名前と理由を、理由（操作と errno）ごとに 1 回だけ警告してやり直す。消せない残りを数えて使い始める形（第 1 段の `orphans`・
   `orphan_bytes`）は消したので、使った量は、超えて数えることが無くなり、いつも上限の中。検討の 7 節のメトリクス
   `veil_proxy_cache_disk_orphan_bytes` は出すものが無い（第 4 段で落とす）。
5. **列の上限をバイトと件数の両方で持つ**。`Create`・`Append`・`Commit`・`Abort` を `queue_jobs`（16384）で数え、終わりの 1 つは始める
   ときに一緒に取る（終わりは断れない）。`append(data, held)` の `held` は切れ端が掴む元の実体の大きさ（`Bytes` からは分からない
   ので呼び出し側が言う）で、バイトは長さとの大きい方で数える。ワーカーの側に確保は足していない。`Unlink` は公開した
   ファイル 1 つに 1 つなので、ファイルの数の上限の中。
6. **試験**: 層のスレッドの panic（`a_panic_on_the_tier_thread_turns_the_tier_off`）、`readdir` の途中の誤り
   （`a_readdir_error_is_not_the_end_of_the_directory`。誤りを返す `readdir` を渡す）、上の 1〜5。
7. **小さな直し**:
   - backoff は状態に混ぜず、終わりの時刻だけで持つ（戻す操作が無いので、同時に起きた次の誤りの分を消さない）。
   - `ThreadFs` を作るのは失敗しない（世代を作るのは 3 の段で、fd と錠を持ったままやり直す）ので、`root` を -1 にするのは
     スレッドが終わるときの 1 か所だけになった。
   - この起動のファイルの消し直しも、1 巡の件数に上限（1024）があり、1 つも消せない巡が 60 回続けば 60 倍の間隔にする（読み取り
     専用に変わったファイルシステムに何十万件が残ると、毎秒全部を試して層のスレッドが 1 コアを使い続けた）。警告は理由ごとに 1 回。
     1 巡の全部を消せたら、残りは間を置かずに続ける。
   - 層のスレッドが panic したら、`disk_path` の付いた 1 行を記録に出す。
   - `stop` を呼んだ後は、列に残った仕事をせずに落とす（書いてもすぐ消す）。前の世代を消している途中でもやめる。
   - 動いている層の下のシャード・世代を運用者が消したら、次の書き込みで作り直す。ルートそのもの（`disk_path`）を消したときは、
     起動し直すまで書けない（パスを解決し直さない。10 秒ごとに 1 回試して失敗する）。
   - **本文を送り終えるまで `Arc<DiskBody>` を持つ**（`DiskBody` のコメント）。開いた fd だけを残して先に落とすと、名前が消えて予約も
     返るのに、ディスクの場所は fd を閉じるまで空かないので、上限より多く使い得る。第 2 段の送る側が守る。
   - 層のスレッドで落ちた `DiskBody` は、今のまま列へ入れて後で消す（その場で消して返す形にしない）。その場で消すには、スレッドの fd と
     消し直しの表をスレッドローカルに置いて借りる形が要る。止める途中のものは世代ごと消えるので、残らない。

### 要るシステムコールと Landlock（第 2 段の配線のため）

seccomp の一覧は、イメージの `docker/assets/security/seccomp.json`・`seccomp-epoll.json` と組み込みの `ALLOWED_SYSCALLS`
（`src/security.rs`。x86_64・aarch64）。どちらにも在ることを読んで確かめた。

| いつ・どこ | システムコール | 一覧 |
|---|---|---|
| 準備（起動のスレッド。組み込みの seccomp・Landlock の前） | `openat`（親は `O_PATH`）・`mkdirat`・`fchmod`（02770 を直すときだけ）・`fstat`・`fcntl(F_DUPFD_CLOEXEC)`・`lseek`・`getdents64`・`newfstatat` | イメージの 2 つに在る |
| 準備（同じ） | `fchown`（root で作って渡すときだけ）・`flock` | **イメージの 2 つに無い**。組み込みの一覧は準備の後に掛かるので要らない |
| 層のスレッド | `openat`・`mkdirat`・`unlinkat`・`renameat`・`pwrite64`・`fstat`・`statx`・`newfstatat`・`fcntl(F_DUPFD_CLOEXEC)`・`lseek`・`getdents64`・`close`・`futex` | 全部に在る |
| 当たり（`DiskBody::open`） | `openat2`（無ければ `openat`）・`statx`・`close` | 全部に在る |

- **第 2 段の宿題**: イメージの 2 つに `flock` を足さないと、その seccomp を掛けたコンテナで準備が断る（`fchown` は root で起動して
  降格するときに要る）。新しい io_uring のオペコードは無い。
- Landlock（ルートの fd で許す。ABI 1 で足りる）: `READ_FILE`・`READ_DIR`・`WRITE_FILE`・`MAKE_REG`・`MAKE_DIR`・`REMOVE_FILE`・
  `REMOVE_DIR`。名前の変更は同じシャードの中なので `REFER` は要らず、切り詰めないので `TRUNCATE` も要らない。

### 第 1b 段の試験と変異

足した試験（`src/cache/disk_tests.rs`）: `prepare_accepts_a_parent_writable_by_others`・`prepare_refuses_parent_components`・
`a_created_directory_is_checked_before_it_is_handed_over`・`prepare_refuses_a_directory_with_names_veil_did_not_create`・
`prepare_refuses_links_with_the_names_of_the_tier`・`only_the_lost_and_found_of_root_is_ignored`・`another_file_system_is_not_entered`・
`prepare_all_refuses_overlapping_directories`・`a_readdir_error_is_not_the_end_of_the_directory`・`start_deletes_earlier_generations`・
`start_frees_the_disk_before_it_creates_anything`・`start_retries_to_create_the_generation`・`retries_slow_down`・
`start_stays_off_while_an_earlier_generation_remains`・`a_name_that_appears_after_the_checks_is_not_deleted`・
`directories_deleted_under_a_running_tier_are_created_again`・`a_later_failure_starts_the_backoff_again`・`the_queue_is_bounded_in_jobs`・
`the_queue_counts_the_memory_a_slice_keeps_alive`・`stop_does_not_wait_for_a_busy_thread`・`stop_drops_the_queued_writes`・
`a_panic_on_the_tier_thread_turns_the_tier_off`。独立の見直しの後に足した試験: `a_parent_swapped_while_creating_does_not_redirect_the_tier`・
`a_directory_swapped_while_creating_is_refused`・`only_the_mode_a_kubernetes_fs_group_sets_is_repaired`・
`names_added_before_the_mode_was_repaired_are_found`・`unlinks_that_keep_failing_are_bounded_and_slow_down`・
`a_new_reason_is_warned_about_again`。消した試験は、取り下げた親の検査の 2 つと、消せない残りを数えて使う 1 つ。
実時間に頼っていた 2 本（`unlink_is_retried_without_new_jobs`、`stop_keeps_to_its_deadline` → `stop_after_its_deadline_deletes_nothing`）は、
層のスレッドの知らせと門（チャネル）で順を決める形にした。遅い機械で落ちる向きだった 2 本（`concurrent_reservations_…` の見張りの
回数、`failed_writes_release_everything_and_back_off` の 60 秒）も直した。

変異（書いていない行は `probe/f355s1b-mut-a`・`-b`、`full`。どれも赤。落ちた断言はログの行で確かめた）:

| 変異 | 落ちた試験（断言） |
|---|---|
| ルートの知らない名前で断らない（1） | `prepare_refuses_a_directory_with_names_veil_did_not_create`・`prepare_refuses_links_with_the_names_of_the_tier`（断らなかった）・`prepare_all_refuses_overlapping_directories` |
| 持ち主の検査を外す（2） | `prepare_refuses_a_directory_of_another_user`（持ち主の文でなく、錠のファイルを渡す段の誤りになった） |
| 新しい世代を先に作る（3） | `start_frees_the_disk_before_it_creates_anything`（使えるようにならない）・`start_stays_off_while_an_earlier_generation_remains` |
| 件数の上限を外す（5） | `the_queue_is_bounded_in_jobs`（`Busy` のはずが通った） |
| 切れ端の元の大きさを数えない（5） | `the_queue_counts_the_memory_a_slice_keeps_alive`（65536 のはずが 10） |
| `readdir` の誤りを終わりと読む（6） | `a_readdir_error_is_not_the_end_of_the_directory` |
| スレッドが終わるときに `root` を -1 にしない（6） | `a_panic_on_the_tier_thread_turns_the_tier_off`（-1 のはずが 6） |
| 作った後、親の fd でなくパスで開き直す（2。`probe/f355s1b-mut-c`） | `a_parent_swapped_while_creating_does_not_redirect_the_tier`（別の場所のディレクトリに錠のファイルを作った） |
| 作ったものの検査（`check_created`）を呼ばない（2。`probe/f355s1b-mut-e`） | `a_directory_swapped_while_creating_is_refused`（断らなかった） |
| グループ・その他に開いた許可を全部直す（2。`probe/f355s1b-mut-d`） | `only_the_mode_a_kubernetes_fs_group_sets_is_repaired`（0750 を断らなかった）・`prepare_refuses_a_mode_open_to_others` |
| 止め始めても列の書き込みをする（7） | `stop_drops_the_queued_writes`（誤りの数 0 のはずが 1） |

確かめていないこと: root で起動して降格する経路（`fchown`・root の `lost+found`）は、試験が root でないので関数ごとにしか見ていない。
本物の満杯のディスク・別のファイルシステムのマウント（どちらも試験の注入・ずらした番号で見た）。性能。Linux 以外では層を
コンパイルしない（第 1 段と同じ。第 3 段で OS ごとに足す）。

## 第 1 段で入れたもの（2026-12-22）

準備の検査（親）・起動の掃除と残りの数え方・列の上限・試験の表の一部は、[第 1b 段](#第-1b-段核の直し製品へ配線する前の条件)で変わった。

- **`src/cache/disk.rs` を作り直した**（前の `DiskCache`・`CacheManager::with_disk`・`insert_disk`・`evict_disk`・
  `CacheKey::to_path_components`・`CacheEntry::disk_path` は消した。`hit_body` のディスクの枝も消した）。**試験からしか
  届かないので、モジュールと `CacheStorage::Disk` は `cfg(all(test, feature = "cache", target_os = "linux"))`** にした（`allow(dead_code)` は
  使わず、型を `cache` から公開もしない。製品のビルドには 1 行も入らない）。第 2 段で `test` を外して配線する。
  - `DiskTier::prepare(path, run_as, limits)`: 起動の準備（特権のあるうち・サンドボックスの前に呼ぶ想定）。正規化した
    ディレクトリを `O_NOFOLLOW|O_DIRECTORY` で開き（無ければ最後の段だけ 0700 で作り、降格先へ渡す）、確かめる: シンボリック
    リンクでない・ディレクトリである・持ち主が実行（降格先）の利用者・グループとほかに書けない・親が root か実行の利用者の
    持ち物でほかに書けない。`<disk_path>/.lock`（0600・`O_NOFOLLOW`）を `flock(LOCK_EX|LOCK_NB)` で取る（取れなければ
    「already in use by another veil process」）。誤りの文は `[route.cache] disk_path "…": …`。
  - `DiskTier::spawn`: 層のスレッド（`veil-cache-disk-N`）を起こす。最初の仕事は前の世代・書きかけ・ルートの中のほかの
    名前を消すこと（リンクは辿らない）で、消し終えるまで層は使えない（`not_ready`）。消せなかった分は数え（上限から引かれる）、
    間隔ごとに消し直す（数え直しは差だけを足し引きする）。ルートを調べられなければ、使えるようにせずに調べ直す。
    数えられないもの（中を読めないディレクトリ・4 段より深いディレクトリ）は、大きさに入れずに消し直す。
  - 世代のディレクトリ `live-<16 桁>`（OS の乱数）と 256 のシャード `ab/`。公開の名前 `live-…/ab/<16 桁>`・書きかけ
    `ab/.w-<16 桁>`。名前は層の数え上げで、要求のデータから作らない。
  - 層のスレッドの仕事: `Create`・`Append`・`Commit`・`Abort`・`Unlink`・`Drop`（索引から外したエントリをまとめて落とす）・
    `DeleteOld`・`Stop`。層のスレッドだけがファイルを作る・書く・名前を変える・消す。fd も層のスレッドが持つ。
  - 予約: 大きさ（4 KiB に切り上げ）とファイルの数を、比べて交換して予約する（数そのものが上限を超える瞬間も無い）。長さの
    分からない本文は 1 MiB ずつ予約する。上限に入らなければ書き込みをやめて全部返す。公開すると使わなかった分を返し、
    ファイルの数とファイルの分は消し終えてから返す。消せなければ数えたまま消し直す。
  - `DiskWrite`（外れの経路の取り込みが持つ。第 2 段）: `append` は層のスレッドへ渡して戻る（列に溜まったバイトが上限
    〈64 MiB〉に達したら `busy` でやめる）。`commit` は書いた長さを確かめ、閉じて名前を変えてから受け取る先へ `DiskBody` を
    渡す（書きかけは受け取る先へ渡らない）。落とせばやめる。同じキーの書き込みは 1 つ（`in_flight`）。`append` が 1 度でも
    断ったら、その書き込みは終えても公開しない（長さの分からない本文は、途中が抜けても渡した分の合計が合ってしまう）。
  - 書き込み・名前の変更の誤りの後は 10 秒ディスクを使わない（`backoff`）。誤りと置かなかった理由は層ごとに数える
    （メトリクスへは第 4 段）。
  - `DiskBody`: 公開したファイル。開くたびに層のルートの fd の下で `O_NOFOLLOW` で開き、（装置, inode, 大きさ）を
    公開したときの値と比べる（切り詰め・差し替え・ほかの者が置いたファイル・リンクは開かない）。最後の参照が落ちると、
    層のスレッドが名前を消し、消し終えてから予約を返す（当たりが持っている間は消えない）。
  - `DiskTier::stop(deadline)`: 書きかけを消し、期限までにこの世代のファイルを消して抜ける（錠だけ残る。期限を過ぎた分は
    次の起動が消す）。
  - 層のスレッドが終わるとき（panic でも）、新しい保存を断り、当たりがルートの fd を使わないようにしてから fd を閉じる。
  - ファイルの操作（`sys`）は Linux だけ。ほかの OS は第 3 段で 1 つずつ足す。
- **メモリの上限を厳密にした**（`CacheIndex`）: 入れる前に `max_memory_size` の中で予約し（比べて交換）、入らなければ
  入れない。同時に入れる応答があっても、使う量が上限を超える瞬間は無い（前は読んでから入れたので、同時に入れたワーカーの
  数だけ超え得た。B-570）。件数も入れる前に足し、`clear` は消した分だけ引く（数が 0 の下へ回らない）。
  - **置き換えは新しいエントリの全部を先に予約する**（古い分は入れた後に引く）。古い分を先に引くと、断ったときに戻す空きが
    あるとは限らない。断られた置き換えは古いエントリ（ディスクならそのファイルも）と数に触らない: 古いエントリは期限まで
    返り続け、断った分は `reason="full"` に数えて掃除を頼む。置き換えに要る空きは基点 `dad65dba` と同じ（基点の `insert` も、
    古いエントリを見る前に「使用量 + 新しいエントリの全部 > 上限」で断っていた）。v0.11.0 の `insert` には上限が無かったので、
    v0.11.0 と比べると、満ちたストアでは置き換えが断られるようになる。
- **clippy の `disallowed-methods` に足した**: `std::fs::{rename, create_dir, create_dir_all, remove_dir_all}` と
  `std::fs::OpenOptions::open`。今ある呼び出し（起動・リロード・書き込みのスレッド・offload の中・試験）には理由付きの
  `allow` を最小の項目に付けた（下の一覧）。
- **[B-715](../bugs/B-715-cacheable-statuses-accepts-206.md)**: `cacheable_statuses` の 206 を検査で断る。

### 試験（`src/cache/disk_tests.rs`、Linux。開く fd は 1 つの試験で 64 未満）

| 試験 | 見るもの |
|---|---|
| `names_are_a_counter_under_the_generation` | 名前は世代の下の数え上げで、キーから作らない |
| `files_are_0600_and_directories_0700` | ファイル 0600、ルート・世代・シャードのディレクトリ 0700（開いた fd の `fstat`） |
| `prepare_creates_the_directory_and_the_lock` | 無いディレクトリは最後の段だけ 0700 で作り、錠を 0600 で作る |
| `prepare_refuses_*`（symbolic link・mode open to others・directory of another user・parent writable by others・parent of another user・file・linked lock file） | 準備の検査が 1 つずつ、それぞれの文で断る（ほかの利用者の持ち物は、降格先の uid をずらして見る。親の試験と、消せない書きかけ・残りの試験は root では飛ばす） |
| `a_second_tier_on_the_directory_is_refused_by_the_lock` | 1 つのディレクトリに層は 1 つ（錠）。止めれば錠は空く |
| `start_deletes_earlier_generations_and_leftovers`・`start_charges_what_it_cannot_delete_and_retries`・`start_is_not_ready_until_the_directory_was_listed` | 起動は前の世代・書きかけ・ほかの名前を消してから使える。消せない分は数え、消せたら返す |
| `concurrent_reservations_stay_within_the_limits_and_return_to_zero` | 8 本のスレッドが予約・書き込み・公開・やめる・落とす・書き込みの失敗（注入）を重ねても、見張りのスレッドが見る予約の数は上限を一度も超えず、全部を落とせば 0 に戻り、ファイルも残らない |
| `a_refused_reservation_never_moves_the_count`・`racing_reservations_never_pass_the_limit`（`cache::disk` と `cache::index`） | 断られる予約は数を一瞬も動かさない・競い合う予約でも一瞬も超えない（足してから戻す 2 つの形を、4 本のスレッドで回し続けて見つける。上の試験の見張りは、先に読んで確かめてから足す形の窓〈数 ns〉を見つけられなかった） |
| `refused_reservations_roll_back`・`abort_releases_the_reservation_and_deletes_the_temp`・`failed_writes_release_everything_and_back_off`・`a_failed_unlink_stays_charged_until_retried`・`a_failed_write_that_cannot_be_deleted_stays_charged`・`unlink_is_retried_without_new_jobs` | どの経路の後も数えた量が合う |
| `no_partial_file_is_ever_visible`・`a_wrong_length_is_not_published`・`a_body_with_a_refused_chunk_is_never_published`・`create_never_writes_through_a_planted_name` | 書きかけは見えない・長さの違う本文は公開しない・書きかけの名前に置かれたファイルやリンクに書かない |
| `open_refuses_a_truncated_file`・`open_refuses_a_replaced_or_foreign_file`・`open_refuses_a_symbolic_link` | 同一性の確かめ |
| `single_flight_and_skip_reasons` | 同じキーの書き込みは 1 つ・置かなかった理由ごとの数 |
| `labels_and_settings` | 置かなかった理由と誤りの操作の番号とラベル・層に渡した設定（パスの末尾の `/` と途中の `.` を除く・上限・閾値・列と間隔の既定） |
| `every_store_lifecycle_path_releases_the_file`・`release_entries_drops_them_on_the_tier_thread` | ストアのどの消え方（置き換え・期限切れ・上限での追い出し・PURGE・取り直し・ストアの破棄）でも、最後の参照が落ちたところでファイルを消して予約を返す |
| `stop_deletes_this_generation`・`stop_keeps_to_its_deadline` | 止めるとこの世代を消し、期限を守る |
| `cache::index` の `concurrent_inserts_never_exceed_the_limit`・`a_refused_replacement_keeps_the_old_entry` | メモリの上限を同時の挿入で超えない・断られた置き換えは古いエントリを残す（ディスクのエントリは `every_store_lifecycle_path_releases_the_file` が見る） |
| `cache::manager` の `store_async_keeps_large_bodies_in_memory` | データプレーンのストアは大きい本文もメモリに置く（層はまだ付かない） |
| `config::validate` の `b715_tests::cacheable_statuses_reject_206` | B-715 |

### 第 1 段の見直しで直したもの（2026-12-22。前の担当の途中の差分から）

| 直したもの | 前の形で起きたこと |
|---|---|
| 書き込みの失敗で、書こうとした分まで数える | 途中まで書いて失敗した書きかけを消せないと、実際より小さく数えた |
| `append` を断られた書き込みは公開しない | 呼び出し側が続けて渡して終えると、途中の抜けた本文を公開した |
| 前の世代の残りの数え直しは差だけ | 全部返してから数え直す間に入った予約の分だけ上限を超え得た |
| ルートを調べられないうちは `not_ready`・`readdir` の誤りと終わりを errno で見分ける | 警告だけして、数えていない前の世代の上で使い始めた |
| スレッドを起こせなかった・スレッドが panic したときも終わりの印を立てる | `stop` が期限まで待ち、閉じた fd の番号が残った |
| `CacheIndex::insert` は件数も入れる前に足す | 入れた直後に消されると、件数が 0 の下へ回った |

### 要求の経路で触れたところ（計測はしていない）

- `CacheIndex::insert`（外れで保存するとき。当たりは通らない）: 使用量を読んで足していたのが、比べて交換で予約する形になった。
  新しいキーは 読み 1 + CAS 1 + 足し算 1（件数）で、共有の書き込みは基点と同じ 2 回。置き換えは 読み 1 + CAS 1 + 足し引き 3
  （件数を足して引く・古い大きさを引く）で、基点（読み 1 + 足し引き 1）より共有の書き込みが 3 回多い。
- `CacheStorage`: 製品のビルドではメモリだけの列挙になった（`Disk { PathBuf, u64 }` が消えて小さくなる）。
- `hit_body`（当たり）: 届かなかったディスクの枝（`offload` で全部を読む）を消した。

### 変異（`probe/f355s1-mut-*`、`full`）

1 つの枝に 1 つの変異。どれも赤になった（落ちた断言はログの行で確かめた）。

| 変異 | 落ちた試験（断言） |
|---|---|
| 予約を「足してから比べ、超えたら戻す」に（層・索引） | `a_refused_reservation_never_moves_the_count`（90 のはずが 110） |
| 予約を「先に読んで確かめ、足してから比べて戻す」に（層・索引） | 層は `racing_reservations_never_pass_the_limit`（上限 100 で 120。この試験を足す前は通ってしまった）、索引は `concurrent_inserts_never_exceed_the_limit`（24201 > 23480） |
| 大きさの予約に断られたとき、ファイルの数の予約を戻さない | `refused_reservations_roll_back`（ファイル 8 のはずが 9） |
| 公開したときに予約の全部を返す（`Unlink` でもう一度返す） | `a_failed_unlink_stays_charged_until_retried`（8192 のはずが 0）ほか 6 件 |
| 消す前に予約を返す | `a_failed_unlink_stays_charged_until_retried`（8192 のはずが 0）ほか 1 件 |
| 名前を変える前に受け取る先へ渡す | `no_partial_file_is_ever_visible`（公開の名前が無く、書きかけの名前がある）ほか 3 件 |
| `O_EXCL` を外す | `create_never_writes_through_a_planted_name`（置かれたファイルに書いて公開した） |
| 開くときの同一性の検査を外す | `open_refuses_a_truncated_file`・`open_refuses_a_replaced_or_foreign_file`（開けた） |
| 許可のビットの検査を外す | `prepare_refuses_a_mode_open_to_others`（断らなかった） |
| 途中を断られた本文を公開する | `a_body_with_a_refused_chunk_is_never_published`（`publish` に本文が渡った） |
| 書けなかった分を数えない | `a_failed_write_that_cannot_be_deleted_stays_charged`（16384 のはずが 8192） |
| 索引の上限を「読んで比べてから足す」に（B-570 の前の形） | `concurrent_inserts_never_exceed_the_limit`（23974 > 23480） |
| 206 の検査を外す | `cacheable_statuses_reject_206`（206 の設定が通った） |
| ルートを調べられなくても使えるようにする | `start_is_not_ready_until_the_directory_was_listed`（使えるようになった） |

- 等価な変異: 書きかけを作るときの `O_NOFOLLOW` を外す（`O_CREAT|O_EXCL` は最後の段のリンクを辿らず EEXIST になる）。
- 未実施: `RESOLVE_NO_SYMLINKS` を外す（同一性の検査が通る同じ inode のリンクで見る試験 `open_refuses_a_symbolic_link` はある）、
  持ち主・親・錠の検査を外す（それぞれを断る試験はある）、`readdir` の誤りを終わりと読む（誤りを起こす手段が無く、試験も無い）、
  層のスレッドの panic の後始末（試験が無い。どちらも第 1b 段で試験を足した）。

### `disallowed-methods` の 5 つに付けた `allow`（48 か所。呼び出しは 59 か所ほど）

ワーカーの上で走るものは無かった（製品のコードの行は、呼び出し元を辿って確かめた）。

| 場所 | どこで走るか |
|---|---|
| `access_log::open_log_file` | アクセスログの書き込みのスレッド（開く・開き直す） |
| `logging::open_log_append` | ログの書き込みのスレッド（日付の切り替え）・起動 |
| `api::multipart::temp_file_in`・`windows_delete_on_close` | `offload` の閉包 |
| `runtime::io::OpenOptions::open` | `offload` の閉包 |
| `config::sandbox_paths::open_served_file` | 起動・リロードの設定の読み込み |
| `entry::run_server`（OpenBSD の `create_dir_all`） | 起動（unveil と降格の前） |
| `security::apply_{bind,tmpfs,proc,dev}_mount` | 起動（ワーカーを起こす前） |
| `mesh::accesslog::writer` | 書き込みのスレッド（veil-accesslog） |
| `mesh::xds::translate::open_crl_file` | xDS・SDS の制御のスレッド |
| `cache::disk` の `check_parents`・`disk_tests.rs` | 起動の準備（第 1 段では試験だけ）・試験 |
| 試験（`cache::static_file` 5・`config::loaded` 2・`config::sandbox_paths` 1・`security` 5・`static_response` 1・`tls_reload` 1・`vds` 4・`wasm::tests` 12） | 試験の準備・後片付け |
| 試験（`mesh::wasm` の 2） | 試験の準備・後片付け |

### 第 1 段でしていないこと

- データプレーンへの配線（第 2 段）、Linux 以外の OS（第 3 段）、リロードの規則・メトリクス・`veil -t`・文書（第 4 段）。
- キャッシュしたエントリへの **Range**（キャッシュした 200 が Range の要求に全体の 200 を返すのは RFC 9110 が許す）と
  **HEAD**（上流へ行く）は F-355 に入れない。票も作らない（どちらも最適化）。
- `readdir` の誤り（途中の誤りと終わりを errno で見分ける）と、層のスレッドの panic の後始末の試験（第 1b 段で足した）。

## 決めていないこと

- 熱いディスクのエントリの fd をワーカーごとに持つか（検討の第 5 段）: 第 2 段の数字で決める（今はディスクの当たり 1 回に
  open・statx・close の 3 つの syscall）。
- 静的配信の B-714 の最後の形（ワーカーで確かめて `sendfile` か、いつも詰め替えか）: 同じ数字で決める。

## 関連

- [B-494](../bugs/B-494-proxy-cache-storage-settings-not-applied.md)・[B-570](../bugs/B-570-proxy-cache-memory-limit-only-enforced-by-sweep.md)・
  [B-491](../bugs/B-491-proxy-cache-ignores-route-store-settings.md)・[F-361](F-361-per-worker-static-caches.md)
- この設計が番号を取った票: [B-714](../bugs/B-714-static-file-body-send-blocks-worker-on-cold-pages.md)・
  [B-715](../bugs/B-715-cacheable-statuses-accepts-206.md)・[B-716](../bugs/B-716-proxy-cache-not-invalidated-by-unsafe-requests.md)・
  [B-717](../bugs/B-717-openbsd-unveil-rwc-dirs-created-root-owned.md)・[F-380](F-380-proxy-cache-hit-path-per-worker-index.md)

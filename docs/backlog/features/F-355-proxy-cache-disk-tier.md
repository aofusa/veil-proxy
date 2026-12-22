# F-355: プロキシのキャッシュのディスクの層を使えるようにする

**状態: 第 1 段 実装済み（2026-12-21。層の芯。試験からだけ使い、データプレーンは B-494 の警告のまま〈`disk_path` を書いた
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
| 1（済み） | `src/cache/disk.rs` の層の芯（準備の検査・錠・層のスレッド・予約・書き込みの仕事・`DiskBody`）、メモリの上限を厳密に。試験からだけ使う。[B-715](../bugs/B-715-cacheable-statuses-accepts-206.md) | 切り替え無し（B-494 の警告のまま） |
| 2 | Linux のデータプレーン（io_uring・epoll）: 取り込みの状態機械・早めの方針の確かめ・chunked の逐次の解き・PURGE の世代・`admit_disk`・HTTP/1.1（平文・kTLS・ユーザー空間の TLS）・HTTP/2・HTTP/3 の当たり・古いエントリの経路・誤りの扱い・起動の順・Landlock を fd で・seccomp の写しを全部見直す。ワーカーを塞がないファイルの送り方（静的配信も使えるところに置く。[B-714](../bugs/B-714-static-file-body-send-blocks-worker-on-cold-pages.md)）。決めたことの問 3 の計測 | Linux で有効 |
| 3 | FreeBSD・OpenBSD・NetBSD・macOS・Windows を 1 つずつ（それぞれのゲスト・ホストで試験とセキュリティの E2E）。[B-717](../bugs/B-717-openbsd-unveil-rwc-dirs-created-root-owned.md) は OpenBSD と一緒 | OS ごと |
| 4 | リロードの規則・検査の文・`veil -t`・メトリクス・`use_async_io`・ガイド（英日）・`examples/config.toml`・docs/dev の規則・B-494 の警告を消す | 全部 |

その後: [F-380](F-380-proxy-cache-hit-path-per-worker-index.md)（プロキシのキャッシュの当たりの経路を F-361 の形に）。
[B-716](../bugs/B-716-proxy-cache-not-invalidated-by-unsafe-requests.md) は第 2 段の後に単独で。

## 第 1 段で入れたもの（2026-12-21）

- **`src/cache/disk.rs` を作り直した**（前の `DiskCache`・`CacheManager::with_disk`・`insert_disk`・`evict_disk`・
  `CacheKey::to_path_components`・`CacheEntry::disk_path` は消した。`hit_body` は `DiskBody` を offload で読む形にした）。
  - `DiskTier::prepare(path, run_as, limits)`: 起動の準備（特権のあるうち・サンドボックスの前に呼ぶ想定）。正規化した
    ディレクトリを `O_NOFOLLOW|O_DIRECTORY` で開き（無ければ最後の段だけ 0700 で作り、降格先へ渡す）、確かめる: シンボリック
    リンクでない・ディレクトリである・持ち主が実行（降格先）の利用者・グループとほかに書けない・親が root か実行の利用者の
    持ち物でほかに書けない。`<disk_path>/.lock`（0600・`O_NOFOLLOW`）を `flock(LOCK_EX|LOCK_NB)` で取る（取れなければ
    「already in use by another veil process」）。誤りの文は `[route.cache] disk_path "…": …`。
  - `DiskTier::spawn`: 層のスレッド（`veil-cache-disk-N`）を起こす。最初の仕事は前の世代・書きかけ・ルートの中のほかの
    名前を消すこと（リンクは辿らない）で、消し終えるまで層は使えない（`not_ready`）。消せなかった分は数え（上限から引かれる）、
    間隔ごとに消し直す。
  - 世代のディレクトリ `live-<16 桁>`（OS の乱数）と 256 のシャード `ab/`。公開の名前 `live-…/ab/<16 桁>`・書きかけ
    `ab/.w-<16 桁>`。名前は層の数え上げで、要求のデータから作らない。
  - 層のスレッドの仕事: `Create`・`Append`・`Commit`・`Abort`・`Unlink`・`Drop`（索引から外したエントリをまとめて落とす）・
    `DeleteOld`・`Stop`。層のスレッドだけがファイルを作る・書く・名前を変える・消す。fd も層のスレッドが持つ。
  - 予約: 大きさ（4 KiB に切り上げ）とファイルの数を、比べて交換して予約する（数そのものが上限を超える瞬間も無い）。長さの
    分からない本文は 1 MiB ずつ予約する。上限に入らなければ書き込みをやめて全部返す。公開すると使わなかった分を返し、
    ファイルの数とファイルの分は消し終えてから返す。消せなければ数えたまま消し直す。
  - `DiskWrite`（外れの経路の取り込みが持つ。第 2 段）: `append` は層のスレッドへ渡して戻る（列に溜まったバイトが上限
    〈64 MiB〉に達したら `busy` でやめる）。`commit` は書いた長さを確かめ、閉じて名前を変えてから受け取る先へ `DiskBody` を
    渡す（書きかけは受け取る先へ渡らない）。落とせばやめる。同じキーの書き込みは 1 つ（`in_flight`）。
  - 書き込み・名前の変更の誤りの後は 10 秒ディスクを使わない（`backoff`）。誤りと置かなかった理由は層ごとに数える
    （メトリクスへは第 4 段）。
  - `DiskBody`: 公開したファイル。開くたびに層のルートの fd の下で `O_NOFOLLOW` で開き、（装置, inode, 大きさ）を
    公開したときの値と比べる（切り詰め・差し替え・ほかの者が置いたファイル・リンクは開かない）。最後の参照が落ちると、
    層のスレッドが名前を消し、消し終えてから予約を返す（当たりが持っている間は消えない）。
  - `DiskTier::stop(deadline)`: 書きかけを消し、期限までにこの世代のファイルを消して抜ける（錠だけ残る。期限を過ぎた分は
    次の起動が消す）。
  - Linux だけがファイルを扱う。ほかの OS では `prepare` が「the disk cache is not available on this operating system yet」で
    断る（層を作れない。中途半端に動く形を残さない。第 3 段で OS ごとに足す）。型は全部の OS・feature のビルドで
    コンパイルする（`cache` から公開する。`allow(dead_code)` を使わない）。
- **メモリの上限を厳密にした**（`CacheIndex`）: 入れる前に `max_memory_size` の中で予約し（比べて交換）、入らなければ
  入れない。同時に入れる応答があっても、使う量が上限を超える瞬間は無い（前は読んでから入れたので、同時に入れたワーカーの
  数だけ超え得た。B-570）。
- **clippy の `disallowed-methods` に足した**: `std::fs::{rename, create_dir, create_dir_all, remove_dir_all}` と
  `std::fs::OpenOptions::open`。今ある呼び出し（起動・リロード・書き込みのスレッド・offload の中・試験）には理由付きの
  `allow` を付けた。
- **[B-715](../bugs/B-715-cacheable-statuses-accepts-206.md)**: `cacheable_statuses` の 206 を検査で断る。

### 試験（`src/cache/disk_tests.rs`、Linux。開く fd は 1 つの試験で 64 未満）

| 試験 | 見るもの |
|---|---|
| `names_are_a_counter_under_the_generation` | 名前は世代の下の数え上げで、キーから作らない |
| `files_are_0600_and_directories_0700` | ファイル 0600、ルート・世代・シャードのディレクトリ 0700（開いた fd の `fstat`） |
| `prepare_creates_the_directory_and_the_lock` | 無いディレクトリは最後の段だけ 0700 で作り、錠を 0600 で作る |
| `prepare_refuses_*`（symbolic link・mode open to others・directory of another user・parent writable by others・parent of another user・file・linked lock file） | 準備の検査が 1 つずつ、それぞれの文で断る（ほかの利用者の持ち物は root で走るときだけ作れる） |
| `a_second_tier_on_the_directory_is_refused_by_the_lock` | 1 つのディレクトリに層は 1 つ（錠）。止めれば錠は空く |
| `start_deletes_earlier_generations_and_leftovers`・`start_charges_what_it_cannot_delete_and_retries` | 起動は前の世代・書きかけ・ほかの名前を消してから使える。消せない分は数え、消せたら返す |
| `concurrent_reservations_stay_within_the_limits_and_return_to_zero` | 8 本のスレッドが予約・書き込み・公開・やめる・落とす・書き込みの失敗（注入）を重ねても、見張りのスレッドが見る予約の数は上限を一度も超えず、全部を落とせば 0 に戻り、ファイルも残らない |
| `refused_reservations_roll_back`・`abort_releases_the_reservation_and_deletes_the_temp`・`failed_writes_release_everything_and_back_off`・`a_failed_unlink_stays_charged_until_retried`・`unlink_is_retried_without_new_jobs` | どの経路の後も数えた量が合う |
| `no_partial_file_is_ever_visible`・`a_wrong_length_is_not_published`・`create_never_writes_through_a_planted_name` | 書きかけは見えない・長さの違う本文は公開しない・書きかけの名前に置かれたファイルやリンクに書かない |
| `open_refuses_a_truncated_file`・`open_refuses_a_replaced_or_foreign_file`・`open_refuses_a_symbolic_link` | 同一性の確かめ |
| `single_flight_and_skip_reasons` | 同じキーの書き込みは 1 つ・置かなかった理由ごとの数 |
| `every_store_lifecycle_path_releases_the_file`・`release_entries_drops_them_on_the_tier_thread` | ストアのどの消え方（置き換え・期限切れ・上限での追い出し・PURGE・取り直し・ストアの破棄）でも、最後の参照が落ちたところでファイルを消して予約を返す |
| `stop_deletes_this_generation`・`stop_keeps_to_its_deadline` | 止めるとこの世代を消し、期限を守る |
| `cache::index` の `concurrent_inserts_never_exceed_the_limit` | メモリの上限を同時の挿入で超えない |
| `cache::manager` の `store_async_keeps_large_bodies_in_memory` | データプレーンのストアは大きい本文もメモリに置く（層はまだ付かない） |
| `config::validate` の `b715_tests::cacheable_statuses_reject_206` | B-715 |

### 第 1 段でしていないこと

- データプレーンへの配線（第 2 段）、Linux 以外の OS（第 3 段）、リロードの規則・メトリクス・`veil -t`・文書（第 4 段）。
- キャッシュしたエントリへの **Range**（キャッシュした 200 が Range の要求に全体の 200 を返すのは RFC 9110 が許す）と
  **HEAD**（上流へ行く）は F-355 に入れない。票も作らない（どちらも最適化）。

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

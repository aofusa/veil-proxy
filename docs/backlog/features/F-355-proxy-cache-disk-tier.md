# F-355: プロキシのキャッシュのディスクの層を使えるようにする

**状態: 未着手（2026-12-07 起票。[B-494](../bugs/B-494-proxy-cache-storage-settings-not-applied.md) の作業で、ディスクの層を
データプレーンに出さずに警告にしたので分けた）**

## 背景

- `[route.cache] disk_path`・`max_disk_size`・`memory_threshold`（と `use_async_io`）は、v0.11.0 まで一度も効いていなかった
  （全体のマネージャーは `disk_path = None` で作っていた）。B-494 でストアをルートの `max_memory_size` ごとにしたとき、ディスクの層は
  データプレーンのストアに付けず（`CacheManager::new` はメモリだけ。ディスクの層を持つストアは試験だけが作れる）、`disk_path` を
  書いたルートは設定の読み込みのたびに警告するようにした（応答はメモリに置く）。
- `src/cache/disk.rs`（`DiskCache`）とマネージャーのディスクの経路（`insert_disk`・`evict_disk`・`invalidate` のファイルの削除）・
  その試験は残っている。そのまま出せない理由は下の「足りないもの」。

## 足りないもの（2026-12-07 にコードを読んで確かめた）

### ファイルの書き方・持ち主

- 書き込みが原子的でない（`DiskCache::write_sync` は `std::fs::write` で本番の名前へ直接書く）。書いている途中で読む・落ちると
  途中までのファイルが残る。一時ファイル + `rename` にする。
- 作るファイル・ディレクトリの権限がプロセスの umask のまま（既定で 0644・0755。応答に利用者ごとの内容が入り得る）。0600・0700 で
  作り、`O_NOFOLLOW` で開き、既にあるディレクトリは持ち主と権限を確かめる（ほかの利用者が先に作ったディレクトリ・シンボリックリンクを
  使わない）。

### 大きさ・索引とファイルの対応

- `current_size` は起動のたびに 0 から数える（前のプロセスのファイルを数えない）。起動時にディレクトリを空にするか、走査して数える
  （索引に載せないファイルは消す）かを決める。
- 同じキーへ書き直すと `current_size` を二重に足す（前のファイルの大きさを引かない）。
- 索引の LRU・期限切れ（`CacheIndex::evict_lru_to`・`evict_expired`）はディスクのエントリのファイルを消さない（ファイルが残り、
  `current_size` も減らない）。
- `DiskCache::evict_to_size` はファイルを消すが索引のエントリを消さない（消したファイルを指すエントリが残り、当たると読めない）。
- `CacheManager::invalidate` は `std::fs::remove_file` を直接呼び `current_size` を引かない。上限で断ったとき（`insert_disk` の
  `admit` の失敗）に消すファイルは、同じキーで先に保存したエントリのファイルと同じパスなので、そのエントリのファイルも消す。
- 索引とファイルの生き死にを 1 か所で決める（エントリを消したらファイルも消す・ファイルを消したらエントリも消す）。

### ワーカーでのブロック

- `invalidate`（当たりの取り直し〈`refill`〉が呼ぶ）の `remove_file`、管理 API の PURGE の `purge_all` の `disk.clear()`
  （`remove_dir_all`）はワーカーの上の同期のファイル操作。`offload` へ移すか、掃除のスレッドへ任せる。
- ディスクのエントリを返すとき（`proxy::cache_lookup::hit_body`）は `offload` で `std::fs::read` してから送る（全体をメモリへ読む）。
  `sendfile(2)`・`splice(2)` の経路は無い（平文の HTTP/1.1 なら静的配信と同じ送り方にできる。TLS・HTTP/2・HTTP/3 は読んでから
  送る）。

### サンドボックス

- Linux の Landlock: 書き込みの許可は `landlock_write_paths` だけで、`disk_path` を足していない。許可は起動時に決まるので、リロードで
  初めて現れた `disk_path` は使えない（起動時に無かったものは警告してメモリだけにする）。
- FreeBSD の capability mode: 静的配信の dirfd の表（F-123）は読み取り専用。ディスクの層には書き込み・`unlink`・`mkdir`・`rename`
  の権利を持つ dirfd を起動時に開いて登録し、`openat` 等で使う。
- OpenBSD の unveil・macOS の Seatbelt: `config::sandbox_paths` が起動時の設定の `disk_path` を書き込みの許可へ足している（今は
  使わないディレクトリの許可）。どちらも起動時だけ（リロードで現れたものは使えない）。
- seccomp: `rename`・`unlinkat`・`mkdirat` 等の許可を確かめる。

### ストアの見分け

- 今のストアは `max_memory_size` だけで見分ける。ディスクの層を足すときは、見分けに正規化したディレクトリ（と `max_disk_size`・
  `memory_threshold`）を入れる。同じディレクトリを違う設定の 2 つのストアが使う設定は誤りにする（`veil -t`・起動・リロード）。

## 試験

- `memory_threshold` を超える応答がディスクから返る（4 プロトコル）。上限・期限切れ・PURGE でファイルと索引が一緒に消える。
- 再起動の後の大きさ・残ったファイルの扱い。原子的な書き込み（途中のファイルを返さない）。権限と持ち主。
- Linux の Landlock・FreeBSD の capability mode・OpenBSD の unveil の下で書けて読める（リロードで現れた `disk_path` は警告）。
- 要求の経路でブロックするファイル操作が無い（clippy の `disallowed-methods` と、ディスクの層の経路の試験）。

## 関連

- [B-494](../bugs/B-494-proxy-cache-storage-settings-not-applied.md)・[B-570](../bugs/B-570-proxy-cache-memory-limit-only-enforced-by-sweep.md)・
  [B-491](../bugs/B-491-proxy-cache-ignores-route-store-settings.md)

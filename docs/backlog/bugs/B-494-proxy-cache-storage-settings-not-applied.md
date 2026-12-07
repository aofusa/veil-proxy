# B-494: `[route.cache]` の保存先の設定（`max_memory_size`・`disk_path`・`max_disk_size`・`memory_threshold`）が効かない

**状態: 修正済み（メモリの分。2026-12-07、fix/v0120-b494-cache-stores。2026-11-22 起票。F-257・B-491 の作業で見つけた）。
ディスクの層（`disk_path`・`max_disk_size`・`memory_threshold`）は使えるようにせず警告にし、作るのは
[F-355](../features/F-355-proxy-cache-disk-tier.md) へ分けた。入れるときに上限を見ない不具合は [B-570](B-570-proxy-cache-memory-limit-only-enforced-by-sweep.md)**

## 事象

- データプレーンは起動時に作る全体のキャッシュのマネージャー 1 つ（`entry.rs`。メモリ 100 MB・`disk_path = None`）へ
  保存する。ルートの `max_memory_size`・`disk_path`・`max_disk_size`・`memory_threshold` はそのマネージャーに渡らない。
  - ディスクのキャッシュは一度も使われない（`disk_path` を設定しても大きい応答はメモリへ置く）。
  - メモリの上限は全ルートで 100 MB を共有する（ルートの `max_memory_size` を大きくしても増えない）。
  - ルートの `max_memory_size` は、保存する応答 1 つの取り込みの上限（最大 10 MB）にだけ使う。
- 文書（`compression-cache.md`）・`examples/config.toml` は、これらの設定がルートごとに効く書き方だった
  （「Disk Cache: monoio の非同期 I/O」等）。2026-11-22 に今の挙動を書いた（F-257 の文書の更新と一緒に）。
- 一方でサンドボックス（`config::sandbox_paths`）は、ルートの `disk_path` を Landlock の読み書きの許可へ足している。

## 案

- 保存先の設定の組（`max_memory_size`・`disk_path`・`max_disk_size`・`memory_threshold`）ごとにマネージャーを作り、設定の
  読み込みでルートの解決済みのフィールド（`#[serde(skip)]`）へ `Arc` で持たせる（要求ごとはルートの `Arc` を引くだけ）。
  リロードでは同じ組のマネージャーを引き継ぐ（エントリを捨てない）。
- 引き当て・保存・裏の取り直し・stale-if-error・管理 API の PURGE・掃除・メトリクスを、全体のマネージャーからルートの
  マネージャー（掃除・PURGE・メトリクスは全マネージャー）へ替える。
- ディスクの書き込み・読み出しはプラットフォームのサンドボックスに合わせる: FreeBSD の capability mode では `disk_path` を
  起動時に開いた dirfd からの `openat` にする（静的配信の F-123 と同じ）、OpenBSD は unveil、リロードで新しく現れた
  `disk_path` は Landlock の許可に無いので、起動時に無かったパスは警告してメモリだけにする。
- 試験: ルートごとのメモリの上限、`memory_threshold` を超える応答がディスクから返ること（4 プロトコル）、リロードで
  エントリが残ること。

## 対応（2026-12-07）

起票の時の案のうち、メモリの分だけを直した。ディスクの層は、案に書いたサンドボックスの対応のほかにも足りないものが多い
（書き込みが原子的でない・起動の後の大きさを知らない・索引とファイルの片付けが合わない等。[F-355](../features/F-355-proxy-cache-disk-tier.md)）
ので、このチケットでは使えないことを利用者に知らせるだけにした。

- **ストアの見分けは `max_memory_size` だけ**（`cache::StoreLimits`）。設定の読み込みの `build_backend` が、キャッシュを有効にした
  Proxy のルート（`url`・`upstream` の両方。トラフィック制御の分割先も同じ関数を通る）の `CacheConfig` の `#[serde(skip)]` の
  `store`（`CacheStoreRef`。`Option<Arc<CacheManager>>` を包み、`Debug`・`Default` を手で書いた）に、同じ値のストアを入れる
  （`cache::store_for`）。値が同じルート（既定のままのルートを含む）は 1 つのストアと上限を分け合う。キャッシュの無いルートと
  File のルートはストアを持たず、どのルートもキャッシュを使わない設定ではストアを 1 つも作らない。プロキシのキャッシュが
  使うメモリの合計の上限は、ルートに書いた値の種類ごとの合計（文書に書いた）。`Backend::Proxy` に枠は足していない。
- **ストアは自分の設定を持たない**。マネージャーが持つのは上限（`StoreLimits`）・索引・（試験だけ）ディスクの層・断った数だけで、
  保存の判定（状態・TTL・`Vary`・`key_headers`）は前から（B-491）要求のルートの `CacheConfig` で行う。ルートの `CacheConfig` が
  ストアを持ち、ストアは `CacheConfig` を持たないので、参照の輪は無い。
- **ストアの表**（`manager::STORES`）はプロセスで 1 つの `Mutex<Vec<Weak<CacheManager>>>`。取るのは設定の読み込み
  （`store_for`）・掃除のスレッド・管理 API の PURGE（`live_stores` で `Arc` の写しを取る間だけ）で、要求の経路では取らない。
  表は `Weak` だけを持つので、
  - リロードは、上限の変わらないルートのストアを引き継ぐ（新しい設定を組み立てる間、動いている設定がストアを持っている）。
    上限を変えたルートは新しいストアになり、前のストアのエントリはそのルートからは引けない（前の設定と処理中の要求が落ちると
    ストアごと消える）。条件を変えたルート（`route_ns` が変わる）は、同じストアのままでも前のエントリを引けず、期限か LRU で消える。
  - 失敗したリロードと `veil -t` が作ったストアは、組み立てた設定が落ちたときに消える（表からは次の `store_for`・`live_stores` で除く）。
- **要求の経路はルートのストアを借りる**。引き当て（`proxy::cache_lookup::lookup`）・当たりの取り直しの無効化（`refill`）・
  stale-if-error（`stale_fallback`）・保存（`CacheSaveContext::save_to_cache`）・裏の取り直し（`spawn_background_revalidation`）は、
  要求が持つ `Arc<CacheConfig>`（`RouteMatch` から借りたもの）の `store.get()` を使う。全体のマネージャー（`entry.rs` の
  `init_global_cache`・`get_global_cache`・`GLOBAL_CACHE`）は消した。`store_async` は `self: &Arc<Self>` で受け、`Arc` を複製するのは
  ディスクの層の `offload` へ移すときだけ（データプレーンのストアはディスクの層を持たないので複製しない）。
- **掃除・PURGE・メトリクスは全部のストア**。管理 API の PURGE（`all`・`prefix`・`pattern`・`key`・PURGE メソッド）は
  `cache::purge_stores` で全部のストアに同じ規則で当て、消した数を足す。ストアが無ければ `{"purged":0}`（以前は全体の
  マネージャーが無ければ 503。実際には起動で必ず作っていたので 200 だった）。掃除のスレッドは周回ごとに全部のストアで期限切れ・
  LRU を行い、`veil_proxy_cache_size_bytes`・`veil_proxy_cache_entries` は全部のストアの合計を周回の終わりに書く（名前とラベルは
  そのまま）。
- **ディスクの層は作らない**。データプレーンのストアは `CacheManager::new(limits)`（メモリだけ）で作り、ディスクの層を持つ
  ストアは試験だけが作れる（`#[cfg(test)] with_disk`）。`disk_path` を書いたルートは、設定の読み込みのたびにルートごとに 1 回
  警告する（起動・リロードは `warn!`、`veil -t` は標準エラーへ `veil: warning: route[N] (...): [route.cache] disk_path "..." is not
  used: the disk cache is not available in this version, so cached responses stay in memory (up to max_memory_size)`）。設定は拒まない。
  `max_disk_size`・`memory_threshold` だけでは警告しない。ディレクトリは作らない（以前もルートの `disk_path` は使われず作られて
  いなかった）。`src/cache/disk.rs` とその試験は残した。
  - 当たりの取り直し（`refill`）の `invalidate` と管理 API の PURGE は、ディスクの層の無いストアではファイルに触れない
    （`invalidate` の `remove_file` はディスクの層を持つストアのディスクのエントリだけ、`purge_all` の `disk.clear()` もディスクの層が
    あるときだけ）。ワーカーの上でブロックするファイルの呼び出しには届かない。
  - サンドボックス（`config::sandbox_paths`）は今も `disk_path` を OpenBSD の unveil（`rwc`）と macOS の Seatbelt の書き込みの許可へ
    足す（使わないディレクトリの許可が残る。外すか残すかは F-355 で決める）。Landlock には足していない（起票の時の「Landlock の
    読み書きの許可へ足している」は誤り。Landlock の書き込みは `landlock_write_paths` だけ）。
- 使われなくなった `MemoryCache`（`src/cache/memory.rs`。マネージャーの中に作るだけで、保存も引き当ても索引だけを使っていた）は
  マネージャーから外した。型と試験は残した（公開の型なので警告は出ない）。
- 外したマネージャーの関数: `is_enabled`・`config`・`is_request_cacheable`（データプレーンでは使っていない。試験は
  `CachePolicy::request_bypasses_cache` の試験へ移した）・`store_with_vary`。

### 要求の経路の前後（キャッシュを有効にしたルート）

| | 前 | 後 |
|---|---|---|
| 引き当て（`lookup`） | `cache::get_global_cache()`: `OnceLock` を読み、`Arc<CacheManager>` を複製（全ワーカーが共有する参照カウントへの加算）。使い終わりに減算 | `cfg.store.get()`: 要求が持つ `CacheConfig` の `Option<Arc<_>>` を借りる（共有の書き込み無し） |
| 当たりの取り直しの無効化（`refill`） | 同上（もう 1 回の複製） | 同上（借りるだけ） |
| stale-if-error | 同上 | 同上 |
| 保存（外れ） | 同上 + 索引への挿入 | 借りるだけ + 索引への挿入の前に使用量を 1 回読む（`Relaxed` の load。上限の検査。B-570） |
| キャッシュの無いルート | 変わらない（`enabled` を見て戻る） | 変わらない |

要求ごとの確保・ロック・ログは足していない（上限で断ったときの数は `#[cold]` の関数でストアのアトミックへ足す。B-570）。

## 確認（2026-12-07、aofish の WSL2〈Linux〉）

- 単体試験（`src/cache`）: 同じ上限は同じストア・違う上限は別のストア、最後の持ち主が落ちたストアは消えて表から除かれる
  （`store_registry_shares_by_limits_and_prunes_dropped_stores`）、PURGE とメトリクスの合計が全部のストアに当たる
  （`purge_and_stats_cover_every_store`）。要求の no-cache の判定の試験は `policy.rs` へ移した。
- 自己完結型 E2E（`tests/standalone/cache_store_tests.rs`。修正の前〈6e355e83 に試験のファイルだけを足したもの〉と後で回した）:

  | 試験 | 前 | 後 |
  |---|---|---|
  | `b494_route_max_memory_size_bounds_its_store_on_every_protocol`（256 KiB のルートに 16 KiB の応答 48 個。4 プロトコル） | 失敗（H1 で 48 個全部が当たった） | 通る（17 個以下） |
  | `b570_store_limit_is_enforced_at_insert`（`b570` は B-570） | 失敗（64 個全部が当たった） | 通る |
  | `b494_reload_keeps_the_store_of_an_unchanged_route`（Unix だけ） | 失敗（上限を変えたルートが前の応答を返した） | 通る |
  | `b494_admin_purge_reaches_every_store`（`admin`） | 通る（全体の 1 つのストア） | 通る |
  | `b570_full_store_accepts_new_responses_again` | 通る（上限が無い） | 通る |
  | `b494_disk_path_is_warned_and_responses_stay_in_memory` | 失敗（`veil -t` が警告しない） | 通る |

- `cargo test --test standalone_e2e` の全部（122 件）を `--features full` と `full,epoll` で 2 回ずつ: 全部通った（既存の
  `f257_proxy_cache_on_every_protocol`・`f257_cache_skips_non_utf8_host`・`b492_stale_responses_on_every_protocol`・
  `matrix_tests::feature_protocol_matrix` を含む）。`cargo test --lib --features full`（1592 件）・`full,mesh-istio,mesh-linkerd`（1654 件）・
  `--test integration_tests --features full`（63 件）も通った。
- clippy（`--all-targets -D warnings`）は `full`・`full,epoll`・`full,mesh-istio,mesh-linkerd` で警告なし。`cargo check` は
  `--no-default-features`・`--no-default-features --features http2`・`--no-default-features --features cache`・`--features full,handler` で
  警告なし。`cargo fmt --check` 通過。
- 要求ごとの確保の数（`alloc-stats` の debug のビルド、平文の HTTP/1.1 と h2c、curl 1 回で 100 要求ずつ 400 要求。2 回ずつ）:
  当たりは前後とも HTTP/1.1 9.13・h2c 26.38〜26.40、外れ+保存は HTTP/1.1 46.74〜46.76・h2c 66.48〜67.22 で、前後の差は
  回ごとの揺れの内（増えていない）。
- 確かめていないこと: FreeBSD の capability mode での掃除のスレッドの眠り（`cap_safe_sleep` は前から使っている）、Windows・
  macOS・BSD での自己完結型 E2E（`b494_reload_keeps_the_store_of_an_unchanged_route` は Unix だけ）。

## 関連

- [B-491](B-491-proxy-cache-ignores-route-store-settings.md)・[F-257](../features/F-257-proxy-cache-h2-h3.md)・
  [B-570](B-570-proxy-cache-memory-limit-only-enforced-by-sweep.md)・[F-355](../features/F-355-proxy-cache-disk-tier.md)

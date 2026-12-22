# B-570: プロキシのキャッシュのメモリの上限を 60 秒ごとの掃除でしか守らない

**状態: 修正済み（2026-12-07、fix/v0120-b494-cache-stores。2026-12-07 起票。[B-494](B-494-proxy-cache-storage-settings-not-applied.md) の作業で
見つけた）**

## 事象

- 応答を保存するとき（`CacheIndex::insert`）は上限を見ず、上限（全体のマネージャーの 100 MB）を超えた分は掃除のスレッドが
  60 秒ごとに `evict_lru` で減らすだけだった。
  - 60 秒の間、ストアの大きさに上限が無い。応答 1 つは最大 10 MB（取り込みの上限）なので、クエリを変えた要求を続けて送る
    だけで（`include_query = true` が既定）、60 秒の間に「要求のレート × 応答の大きさ」だけメモリを使わせられる。
  - 掃除の `evict_lru` は、並べたときのエントリの大きさを使用量から引いていた。並べてから消すまでの間に同じキーへ入れ直された
    エントリは、消したエントリと引いた大きさが違い、使用量の数がずれた。
  - `CacheIndex::remove` はハッシュで消してからキーを比べ、違うキー（ハッシュの衝突）のエントリを消したときは使用量を引かずに
    落としていた（使用量が実際より大きいまま残る）。
- 使用量は応答（ヘッダと本文）だけを数え、キーの文字列（ホスト・パス・クエリ・`Vary` の値）と索引の要素を数えていなかった。
  小さい応答にクエリの長い要求が続くと、本文よりキーの方が大きい。

## 修正（2026-12-07）

- **入れるときに上限を守る**。`CacheIndex::insert(key, entry, max_memory)` は、入れた後の使用量（概算）が上限を超えるなら入れずに
  入れようとしたエントリの大きさを返す（`Err(need)`。シャードのロックを取る前に使用量を `Relaxed` で 1 回読むだけで、確保・ロックは
  足していない）。ストア（`CacheManager::admit`）は、断った応答を数え（ストアの `AtomicU64`。`#[cold]` の関数）、断った最大の大きさ
  （`fetch_max`）を覚え、掃除のスレッドへ減らす周回を頼む（プロセスで 1 つの `AtomicBool`。立っていなければ `Relaxed` で立てるだけ）。
  応答はクライアントへは返す（保存しないだけ）。
  - 同時に入れるワーカーは、それぞれ使用量を読んでから入れるまでに応答 1 つ分まで超え得る。ストアの大きさは最大で
    「上限 + ワーカー数 × 応答 1 つ」（文書に書いた）。→ F-355 の第 1 段（2026-12-22）で、予約してから入れる形にして
    超えないようにした。
  - 空のストアにも入らない応答（エントリが上限より大きい）は断って数えるだけで、減らす周回は頼まない（送られるたびにストアを
    空にしない）。取り込みの上限（`max_memory_size` と 10 MB の小さい方）があるので、本文だけでは上限を超えない。
- **断った数を `veil_proxy_cache_evictions_total{reason="full"}` に数える**（既存のカウンタの新しい `reason`。文書の
  `veil_proxy_cache_evictions_total` は `reason` の値を挙げていなかったので、`expired`・`lru`・`purge`・`full` を書いた）。Prometheus の
  `with_label_values` はロックを取るので、要求の経路では呼ばず、掃除のスレッドが周回ごとにストアの数を取り出して足す。
- **掃除のスレッド**は 60 秒の周回を保ち、待ちを 500 ms ずつ `server::cap_safe_sleep` で区切って、停止の印と減らす周回の頼みを
  見る（`park_timeout`・条件変数は使わない。FreeBSD の capability mode でも動く眠り方）。頼まれていれば待ちを切り上げて回る
  （頼みを見るのは待ちの 2 区切り目から。前の周回から最低 500 ms 空け、断り続ける間に周回を続けて回さない）。停止の印を
  500 ms ずつ見る形は B-560（停止に早く気づく）と同じで、このループは B-560 の待ちの形に頼みの確かめを足したもの。周回は
  全部のストア（B-494）で、断った数の取り出し・期限切れ・LRU・メトリクスの更新（周回の終わりに全部のストアの合計）を行う。
- **LRU は満ちたストアも減らす**。入れるときに断るのでストアは上限を超えず、以前の「上限を超えたら 90 % まで」だけでは満ちたストアは
  期限切れで空くまで新しい応答を保存しなかった。`CacheManager::evict_lru` は、上限を超えたときと前回の周回から断ったときに、
  上限の 90 % と「上限 − 断った最大の大きさ」の小さい方まで、最後に引かれたのが古い順に減らす（`CacheIndex::evict_lru_to`）。
  消した分は消したエントリの今の大きさで引く。
- **使用量の数え方**: エントリの大きさにキーの文字列（`CacheKey::heap_size`）と索引の要素（`size_of::<IndexEntry>()`）を足した
  （挿入・入れ直し・削除・期限切れ・無効化・LRU の全部で同じ `IndexEntry::memory`）。`CacheIndex::remove` はキーの一致するときだけ
  消す（`DashMap::remove_if`）。

## 確認（2026-12-07、aofish の WSL2〈Linux〉）

- 単体試験: 上限を超える挿入は入れずに数えて減らす周回を頼む（`insert_over_the_limit_is_rejected_and_requests_eviction`）、満ちた
  ストアは周回の後にまた保存し、上限の 10 % より大きい応答も断られた後の周回で入る、空のストアにも入らない応答は減らす周回を
  頼まない（`eviction_pass_makes_a_full_store_accept_again`）、使用量にキーを数えて入れ直し・削除・LRU で合う
  （`memory_accounting_counts_keys_and_bounds_inserts`）。
- 自己完結型 E2E: `b570_store_limit_is_enforced_at_insert`（ワーカー 2 本・クライアント 4 本で 512 KiB の上限に 32 KiB の応答 64 個を
  2 周。2 回目の当たりは 18 個以下、`veil_proxy_cache_evictions_total{reason="full"}` が増え、`veil_proxy_cache_size_bytes` が上限 +
  ワーカー分以下）は修正の前に失敗（64 個全部が当たった）、後に通る。`b570_full_store_accepts_new_responses_again` は前後とも通る
  （前は上限が無いので通る）。ほかの検証は [B-494](B-494-proxy-cache-storage-settings-not-applied.md) の「確認」と同じ回。
- 確かめていないこと: FreeBSD の capability mode での 500 ms の眠り（`cap_safe_sleep` の select の経路）、Windows。

## 関連

- [B-494](B-494-proxy-cache-storage-settings-not-applied.md)（ルートごとのストア。上限はストアごと）

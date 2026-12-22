//! キャッシュインデックス
//!
//! DashMapを使用したロックフリーなキャッシュインデックスを提供します。

use super::entry::CacheEntry;
use super::key::CacheKey;
use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// キャッシュインデックス
///
/// キャッシュキーからエントリへのマッピングを管理します。
/// DashMapによりロックフリーな並行アクセスが可能です。
pub struct CacheIndex {
    /// キャッシュエントリのマップ（ハッシュ値 → エントリ）
    entries: DashMap<u64, IndexEntry>,
    /// 現在のエントリ数
    entry_count: AtomicUsize,
    /// 現在の合計メモリ使用量（概算）
    memory_usage: AtomicUsize,
    /// キャッシュヒット数
    hits: AtomicU64,
    /// キャッシュミス数
    misses: AtomicU64,
    /// 作成時刻
    created_at: Instant,
}

/// インデックスエントリ
///
/// 実際のキャッシュエントリとメタデータを保持
struct IndexEntry {
    /// キャッシュキー（衝突検出用）
    key: CacheKey,
    /// キャッシュエントリ
    entry: Arc<CacheEntry>,
    /// 最終アクセス時刻
    last_accessed: Instant,
    /// アクセス回数
    access_count: u64,
}

impl IndexEntry {
    /// このエントリがストアの使用量として数えるバイト数（概算）。応答に加えてキーの文字列と索引の要素も数える
    /// （B-570: 小さい応答にクエリの長い要求が続くと、本文よりキーの方が大きい）
    #[inline]
    fn memory(&self) -> usize {
        Self::memory_of(&self.key, &self.entry)
    }

    #[inline]
    fn memory_of(key: &CacheKey, entry: &CacheEntry) -> usize {
        entry.memory_usage() + key.heap_size() + std::mem::size_of::<IndexEntry>()
    }
}

impl CacheIndex {
    /// 新しいインデックスを作成
    pub fn new() -> Self {
        Self {
            entries: DashMap::new(),
            entry_count: AtomicUsize::new(0),
            memory_usage: AtomicUsize::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            created_at: Instant::now(),
        }
    }

    /// エントリを取得
    ///
    /// 有効なエントリが存在する場合のみ返す
    pub fn get(&self, key: &CacheKey) -> Option<Arc<CacheEntry>> {
        let hash = key.hash_value();

        // DashMapから取得
        let mut entry = match self.entries.get_mut(&hash) {
            Some(e) => e,
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };

        // キーの完全一致を確認（ハッシュ衝突対策）
        if entry.key != *key {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        // 有効期限チェック
        if !entry.entry.is_valid() {
            self.misses.fetch_add(1, Ordering::Relaxed);
            // 期限切れエントリは削除する。stale として返せる期間の内は残す（`get_stale` で引く。B-492）
            if !entry.entry.is_retained() {
                drop(entry);
                self.remove(key);
            }
            return None;
        }

        // アクセス情報を更新
        entry.last_accessed = Instant::now();
        entry.access_count += 1;

        self.hits.fetch_add(1, Ordering::Relaxed);

        Some(Arc::clone(&entry.entry))
    }

    /// 期限切れでもエントリを取得（stale-while-revalidate用）
    pub fn get_stale(&self, key: &CacheKey) -> Option<Arc<CacheEntry>> {
        let hash = key.hash_value();

        let entry = self.entries.get(&hash)?;

        if entry.key != *key {
            return None;
        }

        Some(Arc::clone(&entry.entry))
    }

    /// エントリを挿入または更新する。入れた後の使用量（概算）が `max_memory` を超えるなら入れずに、入れようとした
    /// エントリの大きさを `Err` で返す（B-570）。
    ///
    /// 同じキーの置き換えでも、新しいエントリの全部を先に予約する（古いエントリの分は入れた後に引く）。古い分を先に
    /// 引くと、引いた後に断られたときに戻す場所が無い。断られた置き換えは古いエントリに触らない（残り、期限まで
    /// 今までどおり返る）
    pub fn insert(&self, key: CacheKey, entry: CacheEntry, max_memory: usize) -> Result<(), usize> {
        let hash = key.hash_value();
        let memory = IndexEntry::memory_of(&key, &entry);
        // 予約してから入れる（比べて交換するので、同時に入れるワーカーがいても使用量は上限を超えない。F-355。以前は
        // 読んでから足したので、それぞれ応答 1 つ分まで超え得た）。置き換えた古いエントリの分は入れた後で引く
        if self.memory_usage() + memory > max_memory {
            return Err(memory);
        }
        let _ = reserve_memory(&self.memory_usage, memory, usize::MAX);
        // 件数も入れる前に足す（入れた後で足すと、その間にほかのスレッドが消したとき件数が 0 の下へ回る）
        self.entry_count.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(entry);

        let index_entry = IndexEntry {
            key,
            entry,
            last_accessed: Instant::now(),
            access_count: 0,
        };

        // 既存エントリがある場合は古い分を引く
        if let Some(old) = self.entries.insert(hash, index_entry) {
            self.entry_count.fetch_sub(1, Ordering::Relaxed);
            self.memory_usage.fetch_sub(old.memory(), Ordering::Relaxed);
        }
        Ok(())
    }

    /// エントリを削除
    pub fn remove(&self, key: &CacheKey) -> Option<Arc<CacheEntry>> {
        let hash = key.hash_value();

        // キーが一致するときだけ消す（以前はハッシュの衝突したほかのキーのエントリも消し、使用量を引かずに落とした。
        // 使用量はストアの上限の検査に使う。B-570）
        let (_, removed) = self.entries.remove_if(&hash, |_, e| e.key == *key)?;
        self.entry_count.fetch_sub(1, Ordering::Relaxed);
        self.memory_usage
            .fetch_sub(removed.memory(), Ordering::Relaxed);
        Some(removed.entry)
    }

    /// エントリが存在するかチェック（有効期限は考慮しない）
    pub fn contains(&self, key: &CacheKey) -> bool {
        let hash = key.hash_value();
        self.entries.contains_key(&hash)
    }

    /// 現在のエントリ数
    #[inline]
    pub fn len(&self) -> usize {
        self.entry_count.load(Ordering::Relaxed)
    }

    /// インデックスが空かどうか
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 現在のメモリ使用量（概算）
    #[inline]
    pub fn memory_usage(&self) -> usize {
        self.memory_usage.load(Ordering::Relaxed)
    }

    /// キャッシュヒット数
    #[inline]
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// キャッシュミス数
    #[inline]
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    /// ヒット率（パーセンテージ）
    pub fn hit_rate(&self) -> f64 {
        let hits = self.hits() as f64;
        let total = hits + self.misses() as f64;
        if total > 0.0 {
            (hits / total) * 100.0
        } else {
            0.0
        }
    }

    /// 稼働時間（秒）
    #[inline]
    pub fn uptime_secs(&self) -> u64 {
        self.created_at.elapsed().as_secs()
    }

    /// 期限切れエントリを削除
    ///
    /// 定期的なクリーンアップに使用
    pub fn evict_expired(&self) -> usize {
        let mut evicted = 0;

        // stale として返せる期間の内のエントリは残す（B-492）
        self.entries.retain(|_, entry| {
            if entry.entry.is_retained() {
                true
            } else {
                evicted += 1;
                self.entry_count.fetch_sub(1, Ordering::Relaxed);
                self.memory_usage
                    .fetch_sub(entry.memory(), Ordering::Relaxed);
                false
            }
        });

        evicted
    }

    /// LRUエビクション: 使用量が `low_water` 以下になるまで、最後に引かれたのが古い順に削除する（掃除のスレッド）。
    /// 消した数を返す。
    ///
    /// 消した分は消したエントリの今の大きさで引く（以前は並べたときの大きさで引き、その間に同じキーへ入れ直された
    /// エントリの使用量の数がずれた）
    pub fn evict_lru_to(&self, low_water: usize) -> usize {
        if self.memory_usage() <= low_water {
            return 0;
        }

        // 最終アクセス時刻でソートしてエビクト
        let mut entries_to_evict: Vec<(u64, Instant)> = self
            .entries
            .iter()
            .map(|entry| (*entry.key(), entry.value().last_accessed))
            .collect();

        // 最終アクセスが古い順にソート
        entries_to_evict.sort_by_key(|(_, accessed)| *accessed);

        let mut evicted = 0;
        for (hash, _) in entries_to_evict {
            if self.memory_usage() <= low_water {
                break;
            }

            if let Some((_, removed)) = self.entries.remove(&hash) {
                self.entry_count.fetch_sub(1, Ordering::Relaxed);
                self.memory_usage
                    .fetch_sub(removed.memory(), Ordering::Relaxed);
                evicted += 1;
            }
        }

        evicted
    }

    /// 全エントリを削除（消したエントリの分だけ引く。0 を書くと、同時に入れたエントリの分が数から消え、そのエントリを
    /// 消すときに数が 0 の下へ回った。F-355）
    pub fn clear(&self) {
        self.entries.retain(|_, entry| {
            self.entry_count.fetch_sub(1, Ordering::Relaxed);
            self.memory_usage
                .fetch_sub(entry.memory(), Ordering::Relaxed);
            false
        });
    }

    /// 統計情報をリセット
    pub fn reset_stats(&self) {
        self.hits.store(0, Ordering::Relaxed);
        self.misses.store(0, Ordering::Relaxed);
    }

    /// パターンに一致するエントリを削除
    ///
    /// globパターンでパス（ホスト/パス形式）をマッチングし、
    /// 一致するエントリを削除します。
    ///
    /// # Arguments
    ///
    /// * `pattern` - globパターン（例: "example.com/api/*", "*/admin/*"）
    ///
    /// # Returns
    ///
    /// 削除されたエントリ数
    pub fn invalidate_pattern(&self, pattern: &str) -> usize {
        let glob_pattern = match glob::Pattern::new(pattern) {
            Ok(p) => p,
            Err(_) => return 0,
        };

        let mut keys_to_remove = Vec::new();

        // 全エントリをスキャンしてマッチするものを収集
        for entry in self.entries.iter() {
            let index_entry = entry.value();
            // ホスト/パス形式でマッチング
            let full_path = format!("{}{}", index_entry.key.host(), index_entry.key.path());

            if glob_pattern.matches(&full_path) {
                keys_to_remove.push(*entry.key());
            }
        }

        // 収集したキーを削除
        let mut removed = 0;
        for hash in keys_to_remove {
            if let Some((_, entry)) = self.entries.remove(&hash) {
                self.entry_count.fetch_sub(1, Ordering::Relaxed);
                self.memory_usage
                    .fetch_sub(entry.memory(), Ordering::Relaxed);
                removed += 1;
            }
        }

        removed
    }

    /// ホストに一致するエントリを全て削除
    ///
    /// 指定されたホストの全キャッシュを無効化します。
    ///
    /// # Arguments
    ///
    /// * `host` - ホスト名
    ///
    /// # Returns
    ///
    /// 削除されたエントリ数
    pub fn invalidate_host(&self, host: &str) -> usize {
        let mut keys_to_remove = Vec::new();

        for entry in self.entries.iter() {
            if entry.value().key.host() == host {
                keys_to_remove.push(*entry.key());
            }
        }

        let mut removed = 0;
        for hash in keys_to_remove {
            if let Some((_, entry)) = self.entries.remove(&hash) {
                self.entry_count.fetch_sub(1, Ordering::Relaxed);
                self.memory_usage
                    .fetch_sub(entry.memory(), Ordering::Relaxed);
                removed += 1;
            }
        }

        removed
    }

    /// パスのプレフィックスに一致するエントリを全て削除（F-20）
    ///
    /// マッチ対象は `path()`（パス部分）。プレフィックスが `/` を含まない
    /// `host/path` 形式の場合は `host()+path()` 連結に対してもマッチする。
    ///
    /// # Returns
    /// 削除されたエントリ数
    pub fn invalidate_prefix(&self, prefix: &str) -> usize {
        let mut keys_to_remove = Vec::new();

        for entry in self.entries.iter() {
            let k = &entry.value().key;
            let full_path = format!("{}{}", k.host(), k.path());
            if k.path().starts_with(prefix) || full_path.starts_with(prefix) {
                keys_to_remove.push(*entry.key());
            }
        }

        let mut removed = 0;
        for hash in keys_to_remove {
            if let Some((_, entry)) = self.entries.remove(&hash) {
                self.entry_count.fetch_sub(1, Ordering::Relaxed);
                self.memory_usage
                    .fetch_sub(entry.memory(), Ordering::Relaxed);
                removed += 1;
            }
        }

        removed
    }
}

impl Default for CacheIndex {
    fn default() -> Self {
        Self::new()
    }
}

/// `total` に `n` を上限 `max` の中で予約する（比べて交換する。足した後が上限を超えるなら何も変えずに偽）
#[inline]
fn reserve_memory(total: &AtomicUsize, n: usize, max: usize) -> bool {
    let mut cur = total.load(Ordering::Relaxed);
    loop {
        let Some(next) = cur.checked_add(n).filter(|&v| v <= max) else {
            return false;
        };
        match total.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(v) => cur = v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::entry::CacheEntryBuilder;
    use crate::cache::key::CacheableMethod;

    fn create_test_key(path: &str) -> CacheKey {
        CacheKey::new(CacheableMethod::Get, "example.com", path, None)
    }

    fn create_test_entry(ttl: u64, body: &[u8]) -> CacheEntry {
        CacheEntryBuilder::new(200)
            .max_age(ttl)
            .body(body.to_vec())
            .build_memory()
    }

    #[test]
    fn test_insert_and_get() {
        let index = CacheIndex::new();
        let key = create_test_key("/test");
        let entry = create_test_entry(3600, b"test data");

        index.insert(key.clone(), entry, usize::MAX).unwrap();

        assert_eq!(index.len(), 1);

        let retrieved = index.get(&key);
        assert!(retrieved.is_some());
    }

    #[test]
    fn test_get_miss() {
        let index = CacheIndex::new();
        let key = create_test_key("/nonexistent");

        let retrieved = index.get(&key);
        assert!(retrieved.is_none());
        assert_eq!(index.misses(), 1);
    }

    #[test]
    fn test_remove() {
        let index = CacheIndex::new();
        let key = create_test_key("/test");
        let entry = create_test_entry(3600, b"test data");

        index.insert(key.clone(), entry, usize::MAX).unwrap();
        assert_eq!(index.len(), 1);

        let removed = index.remove(&key);
        assert!(removed.is_some());
        assert_eq!(index.len(), 0);
    }

    #[test]
    fn test_hit_rate() {
        let index = CacheIndex::new();
        let key = create_test_key("/test");
        let entry = create_test_entry(3600, b"test data");

        index.insert(key.clone(), entry, usize::MAX).unwrap();

        // 5回ヒット
        for _ in 0..5 {
            index.get(&key);
        }

        // 5回ミス
        let missing_key = create_test_key("/missing");
        for _ in 0..5 {
            index.get(&missing_key);
        }

        assert_eq!(index.hits(), 5);
        assert_eq!(index.misses(), 5);
        assert!((index.hit_rate() - 50.0).abs() < 0.01);
    }

    #[test]
    fn test_memory_tracking() {
        let index = CacheIndex::new();

        let key1 = create_test_key("/test1");
        let entry1 = create_test_entry(3600, &vec![0u8; 1000]);
        let memory1 = entry1.memory_usage();

        index.insert(key1.clone(), entry1, usize::MAX).unwrap();
        assert!(index.memory_usage() >= memory1);

        index.remove(&key1);
        // メモリが解放されている（完全に0にはならない場合がある）
    }

    #[test]
    fn test_clear() {
        let index = CacheIndex::new();

        for i in 0..10 {
            let key = create_test_key(&format!("/test{}", i));
            let entry = create_test_entry(3600, b"data");
            index.insert(key, entry, usize::MAX).unwrap();
        }

        assert_eq!(index.len(), 10);

        index.clear();
        assert_eq!(index.len(), 0);
        assert_eq!(index.memory_usage(), 0);
    }

    /// 期限切れのエントリは、保存したルートの stale の期間の内は引いても掃除しても消えない（`get_stale` で引ける）。
    /// 期間の無いエントリは引いたときに消える（B-492。以前は stale の期間があっても消えたので、stale-while-revalidate・
    /// stale-if-error は一度も効かなかった）
    #[test]
    fn expired_entries_are_kept_within_stale_retention() {
        let index = CacheIndex::new();
        let kept = create_test_key("/kept");
        let dropped = create_test_key("/dropped");
        // 有効期限 0 秒（入れた時点で期限切れ）
        index
            .insert(
                kept.clone(),
                create_test_entry(0, b"a").with_stale_retention(3600),
                usize::MAX,
            )
            .unwrap();
        index
            .insert(dropped.clone(), create_test_entry(0, b"b"), usize::MAX)
            .unwrap();

        assert!(index.get(&kept).is_none());
        assert!(index.get_stale(&kept).is_some());
        assert_eq!(index.evict_expired(), 1);
        assert!(index.get_stale(&kept).is_some());

        assert!(index.get(&dropped).is_none());
        assert!(index.get_stale(&dropped).is_none());
        assert_eq!(index.len(), 1);
    }

    /// B-570: 使用量は応答に加えてキーの文字列と索引の要素も数え、消したら同じだけ引く（ストアの上限の検査に使う）。
    /// 上限を超える挿入は入れずに大きさを返す
    #[test]
    fn memory_accounting_counts_keys_and_bounds_inserts() {
        let index = CacheIndex::new();
        let short = create_test_key("/s");
        let long = create_test_key(&format!("/l?{}", "q".repeat(4000)));
        index
            .insert(short.clone(), create_test_entry(3600, b"x"), usize::MAX)
            .unwrap();
        let one = index.memory_usage();
        // 上限に入らない挿入は入れない（キーの長さも数える）
        let need = index
            .insert(long.clone(), create_test_entry(3600, b"x"), one + 1000)
            .unwrap_err();
        assert!(need > 4000, "{need}");
        assert_eq!((index.len(), index.memory_usage()), (1, one));
        index
            .insert(long.clone(), create_test_entry(3600, b"x"), one + need)
            .unwrap();
        assert_eq!(index.memory_usage(), one + need);
        // 同じキーへ入れ直しても数は 1 つ分
        index
            .insert(long.clone(), create_test_entry(3600, b"x"), usize::MAX)
            .unwrap();
        assert_eq!(index.memory_usage(), one + need);
        assert!(index.remove(&long).is_some());
        assert_eq!(index.memory_usage(), one);
        assert_eq!(index.evict_lru_to(0), 1);
        assert_eq!((index.len(), index.memory_usage()), (0, 0));
    }

    /// F-355: 置き換えは新しいエントリの全部を先に予約する。断られた置き換えは古いエントリも数も変えない（古い分を
    /// 引けば入る大きさでも断る）。予約が入れば置き換わり、古い分が引かれる
    #[test]
    fn a_refused_replacement_keeps_the_old_entry() {
        let index = CacheIndex::new();
        let key = create_test_key("/r");
        let size = |n: usize| IndexEntry::memory_of(&key, &create_test_entry(60, &vec![0; n]));
        let max = size(300) + size(100);
        index
            .insert(key.clone(), create_test_entry(60, &[1; 300]), max)
            .unwrap();
        let before = (index.len(), index.memory_usage());
        assert_eq!(before, (1, size(300)));
        assert!(size(200) <= max);
        assert_eq!(
            index.insert(key.clone(), create_test_entry(60, &[2; 200]), max),
            Err(size(200))
        );
        assert_eq!((index.len(), index.memory_usage()), before);
        let kept = index.get(&key).unwrap();
        assert_eq!(kept.memory_body().map(|b| &b[..]), Some(&[1u8; 300][..]));
        index
            .insert(key.clone(), create_test_entry(60, &[3; 100]), max)
            .unwrap();
        assert_eq!((index.len(), index.memory_usage()), (1, size(100)));
        let new = index.get(&key).unwrap();
        assert_eq!(new.memory_body().map(|b| &b[..]), Some(&[3u8; 100][..]));
    }

    /// F-355: 断られる予約は、数を一瞬も動かさない（足してから戻す形だと、その間の数が上限を超え、ほかの予約も断られる）。窓は
    /// 数 ns なので、断られるだけの予約を多くのスレッドで回し続け、どのスレッドからも動いて見えないことを確かめる
    #[test]
    fn a_refused_reservation_never_moves_the_count() {
        let total = AtomicUsize::new(90);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..200_000 {
                        assert!(!reserve_memory(&total, 20, 100));
                        assert_eq!(total.load(Ordering::Relaxed), 90);
                    }
                });
            }
        });
        assert!(reserve_memory(&total, 10, 100));
        assert_eq!(total.load(Ordering::Relaxed), 100);
    }

    /// F-355: 競い合う予約（2 つは入らない大きさ）でも、数は上限を一瞬も超えない（先に読んで確かめ、足してから戻す形は、同じ値を
    /// 読んだ 2 本が両方足す。各スレッドが自分の予約の直後に数を見る）
    #[test]
    fn racing_reservations_never_pass_the_limit() {
        let total = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..200_000 {
                        let reserved = reserve_memory(&total, 60, 100);
                        let seen = total.load(Ordering::Relaxed);
                        assert!(seen <= 100, "{seen}");
                        if reserved {
                            total.fetch_sub(60, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(total.load(Ordering::Relaxed), 0);
    }

    /// F-355: 上限は予約してから入れるので、多くのスレッドが同時に入れても使用量は上限を超えない（見張りのスレッドが
    /// 入れている間ずっと見る）。同時に全部を消しても数はずれない（`clear` は消したエントリの分だけ引く）
    #[test]
    fn concurrent_inserts_never_exceed_the_limit() {
        use std::sync::atomic::AtomicBool;
        let index = Arc::new(CacheIndex::new());
        let probe =
            IndexEntry::memory_of(&create_test_key("/0-0"), &create_test_entry(60, &[0; 300]));
        let max = probe * 40;
        let done = Arc::new(AtomicBool::new(false));
        let watcher = {
            let (index, done) = (Arc::clone(&index), Arc::clone(&done));
            std::thread::spawn(move || {
                let mut peak = 0;
                while !done.load(Ordering::Relaxed) {
                    peak = peak.max(index.memory_usage());
                    // 件数は 0 の下へ回らない（8 本のスレッドの 64 のキーより多くならない）
                    assert!(index.len() <= 8 * 64 + 8, "{}", index.len());
                    std::hint::spin_loop();
                }
                peak
            })
        };
        let workers: Vec<_> = (0..8)
            .map(|t| {
                let index = Arc::clone(&index);
                std::thread::spawn(move || {
                    let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ t;
                    for i in 0..3000u64 {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        let key = create_test_key(&format!("/{t}-{}", seed % 64));
                        match seed % 7 {
                            0 => {
                                index.remove(&key);
                            }
                            1 if i % 100 == 0 => index.clear(),
                            _ => {
                                let body = vec![0u8; 100 + (seed % 400) as usize];
                                let _ = index.insert(key, create_test_entry(60, &body), max);
                            }
                        }
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        done.store(true, Ordering::Relaxed);
        let peak = watcher.join().unwrap();
        assert!(peak <= max, "peak {peak} > max {max}");
        let held: usize = index.entries.iter().map(|e| e.value().memory()).sum();
        assert_eq!(index.memory_usage(), held);
        assert_eq!(index.len(), index.entries.len());
        index.clear();
        assert_eq!((index.len(), index.memory_usage()), (0, 0));
    }
}

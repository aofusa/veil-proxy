//! キャッシュマネージャー（ストア）
//!
//! プロキシのキャッシュの応答を保存する 1 つのストア。設定ロードが同じ上限（[`StoreLimits`]）のルートに同じストアを
//! 配り（[`store_for`]）、要求の経路はルートの `[route.cache]` から借りて使う（B-494）。

use super::config::CacheConfig;
use super::disk::DiskCache;
use super::entry::CacheEntry;
use super::index::CacheIndex;
use super::key::CacheKey;
use super::policy::CachePolicy;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

/// ストアの上限。ストアはこの値で見分ける（同じ値のルートは 1 つのストアと上限を分け合う。B-494）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreLimits {
    /// メモリに置く応答の合計の上限（概算のバイト数。`[route.cache] max_memory_size`）
    pub max_memory_size: usize,
}

/// キャッシュマネージャー（ストア）
///
/// インデックスと（試験だけで）ディスクキャッシュを持ちます。
/// スレッドセーフで、複数のワーカーから同時にアクセス可能です。
pub struct CacheManager {
    /// 上限（ストアの見分け）
    limits: StoreLimits,
    /// キャッシュインデックス
    index: CacheIndex,
    /// ディスクキャッシュ（試験だけが作る。データプレーンのストアは持たない。F-355）
    disk: Option<DiskCache>,
    /// これより大きい本文をディスクへ置く（ディスクの層があるときだけ使う）
    memory_threshold: usize,
    /// 上限で保存を断った応答の数（掃除の周回が取り出してメトリクスへ足す。B-570）
    rejected: AtomicU64,
    /// 上限で断った応答のうち最大の大きさ（掃除の周回はこれが入るところまで減らす。B-570）
    rejected_need: AtomicUsize,
    /// 作成時刻
    created_at: Instant,
}

/// 上限で保存を断ったストアがある（掃除のスレッドへ、次の 60 秒を待たずに減らす周回を頼む。B-570）
static EVICTION_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 動いているストア（設定ロード・掃除・管理 API の PURGE だけが触る。要求の経路では取らない）
static STORES: Mutex<Vec<Weak<CacheManager>>> = Mutex::new(Vec::new());

/// `limits` のストア。同じ上限のストアが動いていればそれを返し、無ければ作って覚える（設定ロードで呼ぶ）。
///
/// 覚えるのは `Weak` だけで、ストアを持つのはルートの設定（と処理中の要求）。最後のルートが消えた設定と要求が
/// 落ちればストアも消え、消えたものは次の呼び出しで表から除く（失敗したリロード・`veil -t` が作ったストアも残らない）
pub fn store_for(limits: StoreLimits) -> Arc<CacheManager> {
    let mut stores = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    stores.retain(|w| w.strong_count() > 0);
    if let Some(store) = stores
        .iter()
        .filter_map(Weak::upgrade)
        .find(|s| s.limits == limits)
    {
        return store;
    }
    let store = Arc::new(CacheManager::new(limits));
    stores.push(Arc::downgrade(&store));
    store
}

/// 動いている全部のストアの写し（掃除・管理 API の PURGE・メトリクス。表のロックは写す間だけ持つ）
pub fn live_stores() -> Vec<Arc<CacheManager>> {
    STORES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .collect()
}

/// 上限で保存を断ったストアがあったか（掃除のスレッドだけが呼ぶ。印は下ろす）
pub fn take_eviction_request() -> bool {
    EVICTION_REQUESTED.swap(false, Ordering::Relaxed)
}

/// 動いている全部のストアに `purge` を当て、消した数の合計を返す（管理 API の PURGE。どのストアにも同じ規則で当てる）
pub fn purge_stores(purge: impl Fn(&CacheManager) -> usize) -> usize {
    live_stores().iter().map(|s| purge(s)).sum()
}

impl CacheManager {
    /// メモリだけのストアを作る（データプレーンのストアはこれだけ。[`store_for`] が呼ぶ）
    pub fn new(limits: StoreLimits) -> Self {
        Self {
            limits,
            index: CacheIndex::new(),
            disk: None,
            memory_threshold: usize::MAX,
            rejected: AtomicU64::new(0),
            rejected_need: AtomicUsize::new(0),
            created_at: Instant::now(),
        }
    }

    /// ディスクの層を持つストア（試験だけ。ディスクの層はまだ本番に出せない。F-355）
    #[cfg(test)]
    pub(crate) fn with_disk(config: &CacheConfig) -> io::Result<Self> {
        let mut store = Self::new(StoreLimits {
            max_memory_size: config.max_memory_size,
        });
        if let Some(ref disk_path) = config.disk_path {
            store.disk = Some(DiskCache::new(super::disk::DiskCacheConfig {
                base_path: disk_path.clone(),
                max_size: config.max_disk_size as u64,
                extension: "cache".to_string(),
                use_async_io: config.use_async_io,
            })?);
            store.memory_threshold = config.memory_threshold;
        }
        Ok(store)
    }

    /// 上限
    #[inline]
    pub fn limits(&self) -> StoreLimits {
        self.limits
    }

    /// キャッシュからエントリを取得
    pub fn get(&self, key: &CacheKey) -> Option<Arc<CacheEntry>> {
        self.index.get(key)
    }

    /// stale-while-revalidate用にstaleなエントリを取得
    pub fn get_stale(&self, key: &CacheKey, max_stale_secs: u64) -> Option<Arc<CacheEntry>> {
        let entry = self.index.get_stale(key)?;

        // stale期間チェック
        if entry.stale_duration() <= max_stale_secs {
            Some(entry)
        } else {
            None
        }
    }

    /// 応答を `policy` の設定で判定して保存する（試験用。ディスクへ置く本文は呼び出したスレッドで書く。データプレーンは
    /// [`CacheManager::store_async`]）
    #[cfg(test)]
    pub(crate) fn store(
        &self,
        policy: &CacheConfig,
        key: CacheKey,
        status_code: u16,
        headers: Vec<(Box<[u8]>, Box<[u8]>)>,
        body: Vec<u8>,
    ) -> bool {
        let Some(prepared) = self.prepare(policy, status_code, headers, body, None) else {
            return false;
        };
        if prepared.disk {
            self.insert_disk(key, prepared)
        } else {
            self.insert_memory(key, prepared)
        }
    }

    /// データプレーンから応答を保存する。保存するか（状態・`Cache-Control`・`Vary`）は `route`（ルートの
    /// `[route.cache]`）の設定で決め、ディスクへ置く本文は `offload` で書く（ワーカーのスレッドで同期の書き込みを
    /// しない）。保存したら保存先（`"memory"`・`"disk"`。`veil_proxy_cache_stores_total` の `storage`）。ストアの上限に
    /// 入らない応答は保存しない（`None`。B-570）。
    ///
    /// B-491: 以前は全体のマネージャーの既定（`cacheable_statuses = [200, 301, 302, 304]`・`default_ttl_secs = 300`・
    /// 空の `key_headers`）で判定し、ルートの設定を見ていなかった。
    pub async fn store_async(
        self: &Arc<Self>,
        route: &CacheConfig,
        key: CacheKey,
        status_code: u16,
        headers: Vec<(Box<[u8]>, Box<[u8]>)>,
        body: Vec<u8>,
        vary_headers: Option<Vec<String>>,
    ) -> Option<&'static str> {
        let prepared = self.prepare(route, status_code, headers, body, vary_headers)?;
        if !prepared.disk {
            return self.insert_memory(key, prepared).then_some("memory");
        }
        // ディスクの層は試験のストアだけが持つ（offload の閉包へ移すためにここでだけ複製する）
        let store = Arc::clone(self);
        crate::runtime::offload::offload(move || store.insert_disk(key, prepared))
            .await
            .then_some("disk")
    }

    /// 保存してよい応答かを `policy` で判定し、保存する形に整える（[`normalize_for_store`]）。
    fn prepare(
        &self,
        policy: &CacheConfig,
        status_code: u16,
        headers: Vec<(Box<[u8]>, Box<[u8]>)>,
        body: Vec<u8>,
        vary_headers: Option<Vec<String>>,
    ) -> Option<Prepared> {
        // ステータスコードチェック
        if !policy.is_cacheable_status(status_code) {
            return None;
        }

        // Cache-Controlチェック
        let ttl = CachePolicy::check_response(
            status_code,
            &headers,
            &policy.cacheable_statuses,
            policy.default_ttl_secs,
        )?;

        // Set-Cookie を持つ応答は利用者ごとのものなので共有キャッシュに置かない（F-236 の F7）
        if headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(b"set-cookie"))
        {
            return None;
        }

        // Varyチェック（Vary: * はキャッシュ不可）
        use super::policy::VaryResult;
        let vary_result = CachePolicy::parse_vary_ex(&headers);

        if policy.respect_vary {
            // Vary: * の場合はキャッシュしない
            if !vary_result.is_cacheable() {
                return None;
            }
            // キャッシュのキーは `key_headers` の値だけで作る。Vary が挙げるヘッダがキーに無いと、
            // 別の値の要求（例: Accept-Encoding の違い）へこの応答を返してしまうので保存しない（F-236 の F7）
            if let VaryResult::Headers(ref names) = vary_result {
                let covered = names
                    .iter()
                    .all(|n| policy.key_headers.iter().any(|k| k.eq_ignore_ascii_case(n)));
                if !covered {
                    return None;
                }
            }
        }

        // レスポンスから取得したVaryヘッダー、または渡されたVaryヘッダーを使用
        let vary = vary_headers.or(match vary_result {
            VaryResult::Headers(h) => Some(h),
            VaryResult::NotPresent => None,
            VaryResult::Uncacheable => None,
        });

        let (headers, body) = normalize_for_store(headers, body)?;
        // ストレージ選択（ディスクはこのストアにあるときだけ。無ければメモリに）
        let disk = self.disk.is_some() && body.len() > self.memory_threshold;
        Some(Prepared {
            status_code,
            headers,
            body,
            ttl,
            vary,
            disk,
            stale_retention: policy.stale_retention_secs(),
        })
    }

    /// メモリに置く。上限に入らなければ置かない（偽）
    fn insert_memory(&self, key: CacheKey, p: Prepared) -> bool {
        use super::entry::CacheStorage;
        let entry = CacheEntry::with_vary(
            p.status_code,
            p.headers,
            CacheStorage::Memory(p.body.into()),
            p.ttl,
            p.vary,
        )
        .with_stale_retention(p.stale_retention);
        self.admit(key, entry)
    }

    /// 本文をディスクへ書いてから索引に載せる（同期の書き込み。データプレーンからは `offload` の中で呼ぶ）
    // 理由付き allow: 索引の上限に入らなかった本文のファイルを消す（offload の閉包の中か試験。ディスクの層は試験だけ）
    #[allow(clippy::disallowed_methods)]
    fn insert_disk(&self, key: CacheKey, p: Prepared) -> bool {
        use super::entry::CacheStorage;
        let Some(ref disk) = self.disk else {
            return false;
        };
        let path = match disk.write_sync(&key, &p.body) {
            Ok(path) => path,
            Err(_) => return false,
        };
        let size = p.body.len() as u64;
        let entry = CacheEntry::with_vary(
            p.status_code,
            p.headers,
            CacheStorage::Disk {
                path: path.clone(),
                size,
            },
            p.ttl,
            p.vary,
        )
        .with_stale_retention(p.stale_retention);
        let admitted = self.admit(key, entry);
        if !admitted {
            let _ = std::fs::remove_file(path);
        }
        admitted
    }

    /// 索引へ入れる。入れるとストアの上限（`max_memory_size`）を超えるなら入れずに、断った数と大きさを記録して掃除の
    /// スレッドへ減らす周回を頼む（偽）。B-570: 以前は入れるときに上限を見ず、60 秒ごとの掃除までストアは際限なく
    /// 大きくなった（クエリを変えた要求を送り続けるだけで増える）。同時に入れるワーカーは、それぞれ応答 1 つ分まで
    /// 上限を超え得る
    fn admit(&self, key: CacheKey, entry: CacheEntry) -> bool {
        match self.index.insert(key, entry, self.limits.max_memory_size) {
            Ok(()) => true,
            Err(need) => {
                self.reject(need);
                false
            }
        }
    }

    /// 上限で保存を断った（[`CacheManager::admit`]）。数は掃除の周回が取り出す
    #[cold]
    fn reject(&self, need: usize) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
        // 空のストアにも入らない応答のためには減らさない（減らしても入らないのに、送られるたびにストアを空にする）
        if need > self.limits.max_memory_size {
            return;
        }
        self.rejected_need.fetch_max(need, Ordering::Relaxed);
        // 立っていれば書かない（全ワーカーが共有する行へ断るたびに書かない）
        if !EVICTION_REQUESTED.load(Ordering::Relaxed) {
            EVICTION_REQUESTED.store(true, Ordering::Relaxed);
        }
    }

    /// 前回からこのストアが上限で保存を断った応答の数（掃除のスレッドが取り出す。`veil_proxy_cache_evictions_total` の
    /// `reason = "full"`）
    pub fn take_rejected(&self) -> u64 {
        self.rejected.swap(0, Ordering::Relaxed)
    }

    /// エントリを削除
    // 理由付き allow: キャッシュ無効化（purge 管理 API / 失効時）のコールドパス。ファイルを消すのはディスクの層を持つ
    // ストア（試験だけ）のディスクのエントリだけで、データプレーンのストア（メモリだけ）は触らない
    #[allow(clippy::disallowed_methods)]
    pub fn invalidate(&self, key: &CacheKey) {
        // インデックスから削除
        if let Some(entry) = self.index.remove(key) {
            // ディスクファイルも削除
            if let Some(path) = entry.disk_path() {
                if self.disk.is_some() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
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
        // ディスクキャッシュのクリーンアップは別途実行される
        // (エントリ削除時にパスが失われるため、ここでは行わない)

        self.index.invalidate_pattern(pattern)
    }

    /// ホストの全エントリを削除
    ///
    /// 指定されたホストの全キャッシュを無効化します。
    pub fn invalidate_host(&self, host: &str) -> usize {
        self.index.invalidate_host(host)
    }

    /// 期限切れエントリを削除
    pub fn evict_expired(&self) -> usize {
        self.index.evict_expired()
    }

    /// LRUエビクションを実行（掃除のスレッド）。上限を超えたストアと、前回から上限で保存を断ったストアを、上限の
    /// 90 % と「断った最大の応答が入る大きさ」の小さい方まで、最後に引かれたのが古い順に減らす。
    ///
    /// B-570: 入れるときに上限で断るようになったので、ストアは上限を超えない。超えたときだけ減らすと、満ちたストアは
    /// 期限切れで空くまで新しい応答を保存しなかった
    pub fn evict_lru(&self) -> usize {
        let max = self.limits.max_memory_size;
        let need = self.rejected_need.swap(0, Ordering::Relaxed);
        if need == 0 && self.index.memory_usage() <= max {
            return 0;
        }
        let low_water = (max - max / 10).min(max.saturating_sub(need));
        self.index.evict_lru_to(low_water)
    }

    /// ディスクエビクションを実行
    pub fn evict_disk(&self) -> io::Result<usize> {
        if let Some(ref disk) = self.disk {
            let target = disk.max_size() * 9 / 10; // 90%
            disk.evict_to_size(target)
        } else {
            Ok(0)
        }
    }

    /// 全エントリを削除
    pub fn clear(&self) -> io::Result<()> {
        self.index.clear();
        if let Some(ref disk) = self.disk {
            disk.clear()?;
        }
        Ok(())
    }

    // ====================
    // F-20: キャッシュ Purge 機能
    // ====================

    /// キャッシュエントリを即座に無効化（完全一致）
    ///
    /// # Returns
    /// 該当エントリが存在し削除された場合 true
    pub fn purge_exact(&self, key: &CacheKey) -> bool {
        let existed = self.index.contains(key);
        self.invalidate(key);
        if existed {
            crate::metrics::record_cache_eviction("purge", 1);
        }
        existed
    }

    /// プレフィックスでキャッシュを無効化（F-20）
    ///
    /// パス（または host+path）が `prefix` で始まるエントリを削除する。
    ///
    /// # Returns
    /// 削除されたエントリ数
    pub fn purge_by_prefix(&self, prefix: &str) -> usize {
        let n = self.index.invalidate_prefix(prefix);
        if n > 0 {
            crate::metrics::record_cache_eviction("purge", n);
        }
        n
    }

    /// ワイルドカードパターン（glob）でキャッシュを無効化（F-20）
    ///
    /// 例: `"/static/*.css"`, `"example.com/api/*"`
    ///
    /// # Returns
    /// 削除されたエントリ数
    pub fn purge_by_pattern(&self, pattern: &str) -> usize {
        let n = self.index.invalidate_pattern(pattern);
        if n > 0 {
            crate::metrics::record_cache_eviction("purge", n);
        }
        n
    }

    /// 全キャッシュをクリア（F-20）
    ///
    /// # Returns
    /// 削除されたエントリ数
    pub fn purge_all(&self) -> usize {
        let n = self.index.len();
        self.index.clear();
        if let Some(ref disk) = self.disk {
            let _ = disk.clear();
        }
        if n > 0 {
            crate::metrics::record_cache_eviction("purge", n);
        }
        n
    }

    /// 統計情報を取得
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            entries: self.index.len(),
            memory_usage: self.index.memory_usage(),
            disk_usage: self.disk.as_ref().map(|d| d.current_size()).unwrap_or(0),
            hits: self.index.hits(),
            misses: self.index.misses(),
            hit_rate: self.index.hit_rate(),
            uptime_secs: self.created_at.elapsed().as_secs(),
        }
    }
}

/// 保存すると決めた応答（[`CacheManager::prepare`] の結果）
struct Prepared {
    status_code: u16,
    headers: Vec<(Box<[u8]>, Box<[u8]>)>,
    body: Vec<u8>,
    ttl: u64,
    vary: Option<Vec<String>>,
    /// 本文をディスクへ置く
    disk: bool,
    /// 期限が切れてから残しておく期間（秒。B-492）
    stale_retention: u64,
}

/// 保存する応答を、どのプロトコルのクライアントへもそのまま返せる形にする（F-257）。
///
/// hop-by-hop のヘッダ（`Connection` が挙げるものを含む）と `Content-Length` を除いて、本文の長さの
/// `content-length` を足す。`Transfer-Encoding: chunked` の本文（HTTP/1.1 の上流から読んだままの本文）は枠を解く。
/// 枠が壊れている・終端が無い・chunked 以外の転送符号・本文が空の応答は保存しない（`None`）。
///
/// 以前は HTTP/1.1 の上流の応答のヘッダ（`Transfer-Encoding`・`Connection` を含む）と chunked の枠をそのまま保存し、
/// 当たったら HTTP/1.1 のクライアントへそのまま書いていた（`Connection` が 2 行になり得た）。
fn normalize_for_store(
    headers: Vec<(Box<[u8]>, Box<[u8]>)>,
    body: Vec<u8>,
) -> Option<(Vec<(Box<[u8]>, Box<[u8]>)>, Vec<u8>)> {
    let mut chunked = false;
    for (name, value) in &headers {
        if name.eq_ignore_ascii_case(b"transfer-encoding") {
            for coding in value.split(|&b| b == b',') {
                let coding = coding.trim_ascii();
                if coding.is_empty() {
                    continue;
                }
                // 解けるのは 1 回の chunked だけ（ほかの転送符号は保存しない）
                if chunked || !coding.eq_ignore_ascii_case(b"chunked") {
                    return None;
                }
                chunked = true;
            }
        }
    }
    let body = if chunked {
        crate::http_utils::decode_complete_chunked(&body)?
    } else {
        body
    };
    if body.is_empty() {
        return None;
    }
    // 除く行の印を先に作る（`Connection` が挙げる名前は全部の行を見て決める。行の写しは作らない）
    let drop: Vec<bool> = headers
        .iter()
        .map(|(name, _)| {
            crate::http_utils::is_hop_by_hop_header(name)
                || name.eq_ignore_ascii_case(b"content-length")
                || crate::http_utils::connection_lists(&headers, name)
        })
        .collect();
    let mut drop = drop.into_iter();
    let mut kept = headers;
    // `retain` は先頭から順に 1 回ずつ見る
    kept.retain(|_| !drop.next().unwrap_or(false));
    let mut len = itoa::Buffer::new();
    kept.push((
        Box::from(&b"content-length"[..]),
        Box::from(len.format(body.len()).as_bytes()),
    ));
    Some((kept, body))
}

/// キャッシュ統計情報
#[derive(Debug, Clone, Default)]
pub struct CacheStats {
    /// エントリ数
    pub entries: usize,
    /// メモリ使用量
    pub memory_usage: usize,
    /// ディスク使用量
    pub disk_usage: u64,
    /// ヒット数
    pub hits: u64,
    /// ミス数
    pub misses: u64,
    /// ヒット率
    pub hit_rate: f64,
    /// 稼働時間（秒）
    pub uptime_secs: u64,
}

impl CacheStats {
    /// ほかのストアの統計を足す（メトリクスのゲージは全部のストアの合計。B-494）
    pub fn accumulate(&mut self, other: &CacheStats) {
        self.entries += other.entries;
        self.memory_usage += other.memory_usage;
        self.disk_usage += other.disk_usage;
        self.hits += other.hits;
        self.misses += other.misses;
        let total = self.hits + self.misses;
        self.hit_rate = if total > 0 {
            self.hits as f64 * 100.0 / total as f64
        } else {
            0.0
        };
        self.uptime_secs = self.uptime_secs.max(other.uptime_secs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::key::CacheableMethod;
    use tempfile::tempdir;

    fn create_test_config() -> CacheConfig {
        CacheConfig {
            enabled: true,
            max_memory_size: 1024 * 1024, // 1MB
            disk_path: None,
            ..Default::default()
        }
    }

    fn create_test_key(path: &str) -> CacheKey {
        CacheKey::new(CacheableMethod::Get, "example.com", path, None)
    }

    /// 試験のストア（上限は `create_test_config` の 1MB）
    fn create_test_manager() -> CacheManager {
        CacheManager::new(StoreLimits {
            max_memory_size: create_test_config().max_memory_size,
        })
    }

    #[test]
    fn test_manager_creation() {
        let manager = create_test_manager();

        assert_eq!(manager.limits().max_memory_size, 1024 * 1024);
        assert_eq!(manager.stats().entries, 0);
    }

    /// F-236 の F7: Set-Cookie の応答と、キーに無いヘッダで Vary する応答は共有キャッシュに置かない
    #[test]
    fn test_store_rejects_per_user_responses() {
        let h = |n: &str, v: &str| {
            (
                n.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        };
        let manager = create_test_manager();
        assert!(!manager.store(
            &create_test_config(),
            create_test_key("/c"),
            200,
            vec![h("set-cookie", "sid=1")],
            b"x".to_vec()
        ));
        assert!(!manager.store(
            &create_test_config(),
            create_test_key("/v"),
            200,
            vec![h("vary", "Accept-Encoding")],
            b"x".to_vec()
        ));
        let mut cfg = create_test_config();
        cfg.key_headers = vec!["accept-encoding".to_string()];
        assert!(manager.store(
            &cfg,
            create_test_key("/v"),
            200,
            vec![h("vary", "Accept-Encoding")],
            b"x".to_vec()
        ));
        assert!(!manager.store(
            &cfg,
            create_test_key("/w"),
            200,
            vec![h("vary", "Accept-Encoding, Cookie")],
            b"x".to_vec()
        ));
    }

    #[test]
    fn test_store_and_get() {
        let config = create_test_config();
        let manager = create_test_manager();

        let key = create_test_key("/test");
        let headers = vec![(
            b"content-type".to_vec().into_boxed_slice(),
            b"text/plain".to_vec().into_boxed_slice(),
        )];

        let stored = manager.store(&config, key.clone(), 200, headers, b"test data".to_vec());
        assert!(stored);

        let entry = manager.get(&key);
        assert!(entry.is_some());
        assert_eq!(entry.unwrap().status_code, 200);
    }

    #[test]
    fn test_store_non_cacheable_status() {
        let config = create_test_config();
        let manager = create_test_manager();

        let key = create_test_key("/test");
        let headers = vec![];

        // 201は通常キャッシュ対象外
        let stored = manager.store(&config, key.clone(), 201, headers, b"test".to_vec());
        assert!(!stored);
    }

    #[test]
    fn test_store_no_store() {
        let config = create_test_config();
        let manager = create_test_manager();

        let key = create_test_key("/test");
        let headers = vec![(
            b"cache-control".to_vec().into_boxed_slice(),
            b"no-store".to_vec().into_boxed_slice(),
        )];

        let stored = manager.store(&config, key.clone(), 200, headers, b"test".to_vec());
        assert!(!stored);
    }

    #[test]
    fn test_invalidate() {
        let config = create_test_config();
        let manager = create_test_manager();

        let key = create_test_key("/test");
        let headers = vec![];

        manager.store(&config, key.clone(), 200, headers, b"test".to_vec());
        assert!(manager.get(&key).is_some());

        manager.invalidate(&key);
        assert!(manager.get(&key).is_none());
    }

    #[test]
    fn test_with_disk_cache() {
        let dir = tempdir().unwrap();
        let config = CacheConfig {
            enabled: true,
            // 索引（ディスクのエントリのメタデータも数える。B-570）が入る大きさ。本文は memory_threshold でディスクへ
            max_memory_size: 64 * 1024,
            memory_threshold: 10,
            disk_path: Some(dir.path().to_path_buf()),
            max_disk_size: 1024 * 1024,
            ..Default::default()
        };

        let manager = CacheManager::with_disk(&config).unwrap();

        let key = create_test_key("/large");
        let headers = vec![];
        let large_body = vec![0u8; 1000]; // memory_thresholdより大きい

        let stored = manager.store(&config, key.clone(), 200, headers, large_body);
        assert!(stored);

        let entry = manager.get(&key);
        assert!(entry.is_some());
    }

    #[test]
    fn test_stats() {
        let config = create_test_config();
        let manager = create_test_manager();

        let key = create_test_key("/test");
        let headers = vec![];
        manager.store(&config, key.clone(), 200, headers, b"test".to_vec());

        // ヒット
        manager.get(&key);

        // ミス
        let missing_key = create_test_key("/missing");
        manager.get(&missing_key);

        let stats = manager.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
        assert!((stats.hit_rate - 50.0).abs() < 0.01);
    }

    // ====================
    // F-20: キャッシュ Purge のテスト
    // ====================

    fn store_entry(manager: &CacheManager, path: &str) {
        let key = create_test_key(path);
        manager.store(&create_test_config(), key, 200, vec![], b"body".to_vec());
    }

    #[test]
    fn test_purge_exact() {
        let manager = create_test_manager();
        let key = create_test_key("/exact");
        manager.store(
            &create_test_config(),
            key.clone(),
            200,
            vec![],
            b"body".to_vec(),
        );
        assert!(manager.get(&key).is_some());

        assert!(manager.purge_exact(&key));
        assert!(manager.get(&key).is_none());
        // 既に削除済みなら false
        assert!(!manager.purge_exact(&key));
    }

    #[test]
    fn test_purge_by_prefix() {
        let manager = create_test_manager();
        store_entry(&manager, "/api/users");
        store_entry(&manager, "/api/orders");
        store_entry(&manager, "/static/app.css");

        let purged = manager.purge_by_prefix("/api/");
        assert_eq!(purged, 2);
        assert!(manager.get(&create_test_key("/api/users")).is_none());
        assert!(manager.get(&create_test_key("/static/app.css")).is_some());
    }

    #[test]
    fn test_purge_by_pattern() {
        let manager = create_test_manager();
        store_entry(&manager, "/static/app.css");
        store_entry(&manager, "/static/theme.css");
        store_entry(&manager, "/static/app.js");

        // host+path 形式に対する glob
        let purged = manager.purge_by_pattern("example.com/static/*.css");
        assert_eq!(purged, 2);
        assert!(manager.get(&create_test_key("/static/app.js")).is_some());
    }

    fn hv(n: &str, v: &str) -> (Box<[u8]>, Box<[u8]>) {
        (
            n.as_bytes().to_vec().into_boxed_slice(),
            v.as_bytes().to_vec().into_boxed_slice(),
        )
    }

    fn header<'a>(entry: &'a CacheEntry, name: &str) -> Option<&'a [u8]> {
        entry
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))
            .map(|(_, v)| &v[..])
    }

    /// F-257: HTTP/1.1 の上流の生の応答（chunked の枠・hop-by-hop のヘッダ）は、枠を解いて `content-length` を付けた形で
    /// 保存する（どのプロトコルのクライアントへもそのまま返せる）
    #[test]
    fn store_normalizes_chunked_and_hop_by_hop() {
        let manager = create_test_manager();
        let key = create_test_key("/chunked");
        assert!(manager.store(
            &create_test_config(),
            key.clone(),
            200,
            vec![
                hv("Content-Type", "text/plain"),
                hv("Transfer-Encoding", "chunked"),
                hv("Connection", "keep-alive, X-Hop"),
                hv("Keep-Alive", "timeout=5"),
                hv("X-Hop", "1"),
                hv("ETag", "\"v1\""),
            ],
            b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nx-trailer: 1\r\n\r\n".to_vec(),
        ));
        let entry = manager.get(&key).unwrap();
        assert_eq!(entry.memory_body().unwrap().as_ref(), b"hello world");
        assert_eq!(header(&entry, "content-length"), Some(&b"11"[..]));
        for gone in ["transfer-encoding", "connection", "keep-alive", "x-hop"] {
            assert_eq!(header(&entry, gone), None, "{gone}");
        }
        assert_eq!(header(&entry, "content-type"), Some(&b"text/plain"[..]));
        assert_eq!(entry.etag.as_deref(), Some("\"v1\""));

        // 上流の Content-Length は本文の長さで置き換える
        let key = create_test_key("/cl");
        assert!(manager.store(
            &create_test_config(),
            key.clone(),
            200,
            vec![hv("Content-Length", "4")],
            b"abcd".to_vec()
        ));
        let entry = manager.get(&key).unwrap();
        let cls: Vec<_> = entry
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(b"content-length"))
            .collect();
        assert_eq!(cls.len(), 1);
        assert_eq!(&cls[0].1[..], b"4");
    }

    /// 枠の壊れた・終端の無い chunked、chunked 以外の転送符号、空の本文は保存しない
    #[test]
    fn store_rejects_unusable_bodies() {
        let manager = create_test_manager();
        let te = || vec![hv("Transfer-Encoding", "chunked")];
        assert!(!manager.store(
            &create_test_config(),
            create_test_key("/a"),
            200,
            te(),
            b"zz\r\nabc".to_vec()
        ));
        assert!(!manager.store(
            &create_test_config(),
            create_test_key("/b"),
            200,
            te(),
            b"3\r\nabc\r\n".to_vec()
        ));
        assert!(!manager.store(
            &create_test_config(),
            create_test_key("/c"),
            200,
            vec![hv("Transfer-Encoding", "gzip, chunked")],
            b"3\r\nabc\r\n0\r\n\r\n".to_vec()
        ));
        assert!(!manager.store(
            &create_test_config(),
            create_test_key("/d"),
            200,
            te(),
            b"0\r\n\r\n".to_vec()
        ));
        assert!(!manager.store(
            &create_test_config(),
            create_test_key("/e"),
            200,
            vec![],
            Vec::new()
        ));
    }

    /// B-491: データプレーンの保存はルートの設定（状態・既定の TTL・`key_headers`）で判定する（以前は全体の既定）
    #[test]
    fn store_async_uses_route_policy() {
        let manager = Arc::new(create_test_manager());
        let store = |route: &CacheConfig, path: &str, status: u16, headers| {
            futures::executor::block_on(manager.store_async(
                route,
                create_test_key(path),
                status,
                headers,
                b"x".to_vec(),
                None,
            ))
        };
        let route = CacheConfig {
            enabled: true,
            cacheable_statuses: vec![200],
            default_ttl_secs: 7,
            key_headers: vec!["accept-encoding".to_string()],
            ..Default::default()
        };
        // マネージャーの既定（301 を保存する・key_headers が空）ではなくルートの設定で決まる
        assert_eq!(store(&route, "/301", 301, vec![]), None);
        assert_eq!(
            store(&route, "/vary", 200, vec![hv("vary", "Accept-Encoding")]),
            Some("memory")
        );
        assert_eq!(store(&route, "/ttl", 200, vec![]), Some("memory"));
        let entry = manager.get(&create_test_key("/ttl")).unwrap();
        assert_eq!(entry.max_age_secs, 7);
        // stale の無いルートの応答は期限が切れたら消す
        assert_eq!(entry.stale_retention_secs, 0);
        // B-492: stale-if-error・stale-while-revalidate のルートの応答は期限が切れた後も残す（返せる期間だけ）
        for (swr, sie, secs) in [(true, false, 60), (false, true, 3600), (true, true, 3600)] {
            let stale_route = CacheConfig {
                stale_while_revalidate: swr,
                stale_if_error: sie,
                ..route.clone()
            };
            assert_eq!(store(&stale_route, "/stale", 200, vec![]), Some("memory"));
            let entry = manager.get(&create_test_key("/stale")).unwrap();
            assert_eq!(entry.stale_retention_secs, secs);
        }
    }

    /// ディスクへ置く応答も `store_async` で保存できる（書き込みは offload。テストではその場で走る）
    #[test]
    fn store_async_writes_disk_entries() {
        let dir = tempdir().unwrap();
        let config = CacheConfig {
            enabled: true,
            disk_path: Some(dir.path().to_path_buf()),
            memory_threshold: 4,
            ..Default::default()
        };
        let manager = Arc::new(CacheManager::with_disk(&config).unwrap());
        let key = create_test_key("/big");
        let stored = futures::executor::block_on(manager.store_async(
            &config,
            key.clone(),
            200,
            vec![],
            b"0123456789".to_vec(),
            None,
        ));
        assert_eq!(stored, Some("disk"));
        let entry = manager.get(&key).unwrap();
        let path = entry.disk_path().unwrap();
        // 理由付き allow: テストの検証（データプレーンの外）
        #[allow(clippy::disallowed_methods)]
        let written = std::fs::read(path).unwrap();
        assert_eq!(written, b"0123456789");
        assert_eq!(header(&entry, "content-length"), Some(&b"10"[..]));
    }

    #[test]
    fn test_purge_all() {
        let manager = create_test_manager();
        store_entry(&manager, "/a");
        store_entry(&manager, "/b");
        store_entry(&manager, "/c");

        let purged = manager.purge_all();
        assert_eq!(purged, 3);
        assert_eq!(manager.stats().entries, 0);
    }

    /// 4KB の本文の応答を `path` に保存する（試験の既定の設定で判定する）
    fn store_4k(manager: &CacheManager, path: &str) -> bool {
        manager.store(
            &create_test_config(),
            create_test_key(path),
            200,
            vec![],
            vec![b'x'; 4096],
        )
    }

    /// B-494: 同じ上限のルートは同じストアを使い、違う上限のルートは別のストアを使う。表はストアを持たない（最後の
    /// 持ち主が落ちたストアは消え、次の呼び出しで表から除く）
    #[test]
    fn store_registry_shares_by_limits_and_prunes_dropped_stores() {
        // ほかの試験と同じプロセスで同時に走るので、上限はこの試験だけの値にする
        let limits = |n: usize| StoreLimits {
            max_memory_size: 7_340_000 + n,
        };
        let a1 = store_for(limits(33));
        let a2 = store_for(limits(33));
        let b = store_for(limits(34));
        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b));
        assert!(live_stores().iter().any(|s| Arc::ptr_eq(s, &b)));

        let weak = Arc::downgrade(&b);
        drop(b);
        // 同じプロセスで同時に走るほかの試験が `store_for`・`live_stores` で表を引くと、引いている間だけ全部のストアに
        // 一時的な強い参照ができる。それが落ちるまで待つ（表が持ち続けていれば期限まで消えない。B-647）
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while weak.strong_count() > 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(
            weak.strong_count(),
            0,
            "the registry kept the store alive"
        );
        assert!(!live_stores().iter().any(|s| s.limits() == limits(34)));
        // 次の呼び出しで消えたストアを表から除く
        let _c = store_for(limits(35));
        assert!(!STORES
            .lock()
            .unwrap()
            .iter()
            .any(|w| Weak::ptr_eq(w, &weak)));
        // 同じ上限でもう一度引くと新しいストア（前のエントリは無い）
        let b2 = store_for(limits(34));
        assert_eq!(b2.stats().entries, 0);
        assert!(Arc::ptr_eq(&store_for(limits(33)), &a1));
    }

    /// B-570: 入れると上限を超える応答は保存しない。断った数を数え、掃除のスレッドへ減らす周回を頼む（以前は 60 秒ごとの
    /// 掃除まで際限なく入れた）
    #[test]
    fn insert_over_the_limit_is_rejected_and_requests_eviction() {
        let limit = 64 * 1024;
        let manager = CacheManager::new(StoreLimits {
            max_memory_size: limit,
        });
        let mut stored = 0u64;
        for i in 0..64 {
            if store_4k(&manager, &format!("/r{i}")) {
                stored += 1;
            }
            let used = manager.stats().memory_usage;
            assert!(used <= limit, "{used} > {limit} after {i}");
        }
        // 4KB の応答 64 個（256KB）のうち、64KB に入る分だけ
        assert!((12..16).contains(&stored), "{stored}");
        assert_eq!(manager.stats().entries as u64, stored);
        assert_eq!(manager.take_rejected(), 64 - stored);
        assert_eq!(manager.take_rejected(), 0);
        // この印を下ろすのはこの試験だけ（ほかの試験は立てるだけ）
        assert!(take_eviction_request());
    }

    /// B-570: 満ちたストアは掃除の周回の後にまた保存する。周回は上限の 90 % と、断った最大の応答が入る大きさの小さい方
    /// まで、最後に引かれたのが古い順に減らす（以前の掃除は上限を超えたときだけ減らし、入れるときに断るストアは
    /// 上限を超えないので、期限切れで空くまで保存しなかった）
    #[test]
    fn eviction_pass_makes_a_full_store_accept_again() {
        let limit = 64 * 1024;
        let manager = CacheManager::new(StoreLimits {
            max_memory_size: limit,
        });
        let mut n = 0;
        while store_4k(&manager, &format!("/e{n}")) {
            n += 1;
        }
        let used = manager.stats().memory_usage;
        assert!(used <= limit && used > limit - 8192, "{used}");
        // 最初に入れたエントリを引いておく（最後に引かれたのが新しいので残る）
        assert!(manager.get(&create_test_key("/e0")).is_some());
        let evicted = manager.evict_lru();
        assert!(evicted > 0);
        assert_eq!(manager.stats().entries, n - evicted);
        let used = manager.stats().memory_usage;
        assert!(used <= limit - limit / 10, "{used}");
        assert!(manager.get(&create_test_key("/e0")).is_some());
        assert!(store_4k(&manager, "/after"));
        // 断るものが無くなるまで掃除は減らさない
        assert_eq!(manager.evict_lru(), 0);

        // 上限の 10 % より大きい応答も、断られた後の周回の後には入る
        while store_4k(&manager, &format!("/f{n}")) {
            n += 1;
        }
        let big = || {
            manager.store(
                &create_test_config(),
                create_test_key("/big"),
                200,
                vec![],
                vec![b'y'; limit / 4],
            )
        };
        assert!(!big());
        assert!(manager.evict_lru() > 0);
        assert!(big());
        assert!(manager.stats().memory_usage <= limit);

        // 空のストアにも入らない応答は断るだけで、ストアを減らさない
        let entries = manager.stats().entries;
        assert!(!manager.store(
            &create_test_config(),
            create_test_key("/huge"),
            200,
            vec![],
            vec![b'z'; limit + 1],
        ));
        assert_eq!(manager.evict_lru(), 0);
        assert_eq!(manager.stats().entries, entries);
    }

    /// B-494: 管理 API の PURGE は全部のストアに同じ規則で当てて消した数を足し、メトリクスのゲージは全部のストアの
    /// 合計
    #[test]
    fn purge_and_stats_cover_every_store() {
        let a = store_for(StoreLimits {
            max_memory_size: 7_340_041,
        });
        let b = store_for(StoreLimits {
            max_memory_size: 7_340_042,
        });
        for (store, n) in [(&a, 2), (&b, 3)] {
            for i in 0..n {
                assert!(store.store(
                    &create_test_config(),
                    create_test_key(&format!("/b494-purge/{i}")),
                    200,
                    vec![],
                    b"body".to_vec()
                ));
            }
        }
        let mut total = CacheStats::default();
        for store in [&a, &b] {
            total.accumulate(&store.stats());
        }
        assert_eq!(total.entries, 5);
        assert_eq!(
            total.memory_usage,
            a.stats().memory_usage + b.stats().memory_usage
        );
        // ほかの試験のストアにこのパスは無い
        assert_eq!(purge_stores(|s| s.purge_by_prefix("/b494-purge/")), 5);
        assert_eq!(a.stats().entries + b.stats().entries, 0);
    }
}

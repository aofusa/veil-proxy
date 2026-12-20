//! 静的配信の圧縮結果キャッシュ（F-169）
//!
//! `src/proxy.rs`（HTTP/2）・`src/http3_server.rs`（HTTP/3）の File ルート静的配信は、
//! 本体（非圧縮）こそ `content_cache`（F-146/F-157）で `Bytes` 参照カウントクローンに
//! なっているものの、圧縮（zstd/br/gzip/deflate）は毎リクエスト同じ内容を再圧縮していた。
//! 54KB の静的ファイルで実測した結果、対 nginx でスループットが 0.3〜0.4× まで劣化する
//! 支配的要因であることが判明した
//! （詳細は `docs/backlog/features/F-169-static-compressed-variant-cache.md`）。
//!
//! 本モジュールは `(パス, エンコーディング, 圧縮レベル)` をキーに圧縮済み `Bytes` を
//! 保持し、静的配信の圧縮をキャッシュヒット時ゼロコストにする。**プロキシ応答は
//! 対象外**（毎回内容が異なるためキャッシュしてはならない）。呼び出し元がパスを
//! 把握している静的配信の呼び出しだけがこのキャッシュを使う。
//!
//! 圧縮レベルをキーに含めるのは、設定リロードで圧縮レベルが変わったときに
//! 古い（別レベルで圧縮した）結果を返さないようにするため。
//!
//! ## 有効化条件
//!
//! `static_file_cache`（本体キャッシュ、[`super::StaticContentCacheConfig`]）が
//! 有効なときのみ効く。本体キャッシュが無効なら本モジュールは一切キャッシュせず、
//! 呼び出し元が渡した圧縮クロージャを毎回そのまま実行する（F-157 で踏んだ
//! 「メタデータキャッシュと本体キャッシュはセットで有効にしないと素通りする」教訓を
//! 繰り返さないよう、依存関係を「本体キャッシュが唯一のスイッチ」という単純な形に
//! 保つ）。上限（`max_entries`/`max_total_bytes`）・TTL（`valid_duration_secs`）も
//! 本体キャッシュと同じ設定値をそのまま使う。
//!
//! ## 無効化の連動（最重要）
//!
//! `content_cache::invalidate(path)` および `content_cache::ContentCache::try_insert`
//! （本体が新規挿入・上書きされる全経路）から、同じパスの圧縮結果もまとめて
//! 破棄するよう配線されている（`content_cache.rs` 参照）。mtime 再検証や TTL 失効で
//! 本体が入れ替わったのに古い圧縮結果を返す、という不整合を防ぐ。
//!
//! ## ホットパス（キャッシュヒット時）
//!
//! パスをキーに外側の `DashMap` を引き、ヒットしたパスエントリの内側の
//! `DashMap`（エンコーディング・レベルの組で引く、両方とも `Copy`）を引く。
//! いずれも `Path`/`(AcceptedEncoding, i32)` の**借用**で引けるため、ヒット時は
//! `PathBuf` の確保が一切発生しない。TTL 判定の上で `Bytes::clone()`
//! （参照カウント増加のみ）で返す。
//!
//! ## キャッシュミス時・容量超過時
//!
//! 呼び出し元から渡された圧縮クロージャを実行し、結果を返す。上限
//! （`max_entries`/`max_total_bytes`）に収まる場合のみ挿入する。収まらない場合は
//! 挿入せず、以降も毎回再圧縮にフォールバックし続ける（安全側・キャッシュ本体は
//! 破損しない。`content_cache` の admission control と同じ方針）。

use crate::config::{AcceptedEncoding, CompressionConfig};

/// エンコーディングに対応する圧縮レベルを取り出す（キャッシュキーの一部として使う。
/// `CompressionConfig` はエンコーディングごとに異なる型（`zstd_level: i32` /
/// `gzip_level/brotli_level: u32`）でレベルを保持するため、キャッシュキー用に
/// `i32` へ統一する）。
///
/// `Identity` は呼び出し元（`should_compress`）が圧縮対象外と判定した時点で
/// このモジュールに到達しない想定だが、安全側に `0` を返す。
#[inline]
pub fn compression_level(encoding: AcceptedEncoding, compression: &CompressionConfig) -> i32 {
    match encoding {
        AcceptedEncoding::Zstd => compression.zstd_level,
        AcceptedEncoding::Brotli => compression.brotli_level as i32,
        AcceptedEncoding::Gzip | AcceptedEncoding::Deflate => compression.gzip_level as i32,
        AcceptedEncoding::Identity => 0,
    }
}

/// The file a compressed body was made from (size, modification time in seconds, device and inode), compared exactly
/// on every hit.
// 圧縮の元にしたファイルの同一性（B-304）。キャッシュのキーはパスなので、監視していないルートで中身が置き換わっても
// 古い圧縮結果を返さないよう、ヒット時にこれを比べる。更新時刻の精度は ETag と同じ（秒）。
// B-584: どのファイルか（装置と inode。`cache::FileId`）も比べる。以前は大きさと更新時刻のハッシュだけで、`path` の
// シンボリックリンクを付け替えた先の同じ名前のファイルが同じ大きさ・同じ更新時刻（再現可能なビルド）だと、本体が
// 静的コンテンツキャッシュに無いとき（`max_file_size_bytes` を超える等）前のリリースの圧縮結果を返した
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileIdent {
    size: u64,
    mtime_secs: Option<u64>,
    id: super::FileId,
}

/// The identity of the file a body is read from (see [`FileIdent`]).
#[inline]
pub fn file_ident(size: u64, mtime_secs: Option<u64>, id: super::FileId) -> FileIdent {
    FileIdent {
        size,
        mtime_secs,
        id,
    }
}

#[cfg(feature = "cache")]
mod enabled {
    use super::{AcceptedEncoding, FileIdent};
    use crate::cache::local::{self, Dead, Grave, Held, Local, LocalAccess, ThisThread};
    use crate::cache::{KeyHash, ReadStamp, StaticContentCacheConfig};
    use bytes::Bytes;
    use dashmap::mapref::entry::Entry;
    use dashmap::DashMap;
    use once_cell::sync::Lazy;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// 圧縮結果キャッシュのバリアントキー（パスは外側の `DashMap` のキーで
    /// 表現するため、内側のキーはエンコーディング・レベルの組のみで済む
    /// = `Copy`、ヒット時のアロケーションが発生しない）。
    type VariantKey = (AcceptedEncoding, i32);

    #[cfg(test)]
    thread_local! {
        /// 試験用: 真なら、どの符号化・レベルのバリアントの鍵も元の名前のハッシュのまま（同じ索引の位置にぶつける）
        static SAME_VARIANT_HASH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// ワーカーの索引の鍵（元の名前のハッシュに符号化とレベルを混ぜる。F-361）
    #[inline]
    fn variant_hash(h: KeyHash, key: VariantKey) -> KeyHash {
        #[cfg(test)]
        if SAME_VARIANT_HASH.with(std::cell::Cell::get) {
            return h;
        }
        let enc: u64 = match key.0 {
            AcceptedEncoding::Identity => 0,
            AcceptedEncoding::Gzip => 1,
            AcceptedEncoding::Deflate => 2,
            AcceptedEncoding::Brotli => 3,
            AcceptedEncoding::Zstd => 4,
        };
        local::mix(h, (enc << 32) | u64::from(key.1 as u32))
    }

    /// 圧縮結果 1 つ（入れる値）
    struct CachedVariant {
        data: Bytes,
        len: u64,
        cached_at: Instant,
        /// 元のファイルを開く前に読んだ監視の世代（F-272。B-584: 以前は本体を読んだ後に読んでいた）
        stamp: Option<crate::cache::watch::Stamp>,
        /// 圧縮の元にしたファイルの同一性（大きさ・更新時刻・どのファイルか。B-304・B-584）。監視・TTL より先に、
        /// 置き換わったファイルへ古い圧縮結果を返さない
        ident: FileIdent,
    }

    impl CachedVariant {
        #[inline]
        fn usable(&self, now: Instant, ident: FileIdent, cfg: &StaticContentCacheConfig) -> bool {
            self.ident == ident
                // F-272: 監視しているルートが作った後に変わっていたら圧縮し直す
                && crate::cache::watch::fresh(self.stamp, cfg.watch_gen)
                && now.saturating_duration_since(self.cached_at)
                    < Duration::from_secs(cfg.valid_duration_secs)
        }
    }

    /// 共有の表に入れた圧縮結果（F-361: 入れた後は変わらない。変わるのは表から除いたときに立てる `dead` だけ）
    pub(crate) struct StoredVariant {
        v: CachedVariant,
        /// どの符号化・レベルか
        variant: VariantKey,
        /// 元の名前の共有の表のキー（ワーカーの索引がハッシュの同じ別の名前を引かないよう比べる）
        key: Arc<[u8]>,
        /// 共有の表から除いた（F-361）
        dead: Dead,
    }

    /// ワーカーの索引に置くもの（共有の表のバリアントと、このワーカーが要求に貸す本体。F-361）
    pub(crate) struct LocalVariant {
        e: Arc<StoredVariant>,
        data: Bytes,
    }

    #[cfg(test)]
    impl LocalVariant {
        /// 試験用: 中身の無いバリアント
        pub(crate) fn for_test() -> Self {
            let data = Bytes::new();
            let e = Arc::new(StoredVariant {
                v: CachedVariant {
                    data: data.clone(),
                    len: 0,
                    cached_at: Instant::now(),
                    stamp: None,
                    ident: FileIdent::default(),
                },
                variant: (AcceptedEncoding::Gzip, 1),
                key: Arc::from(&b"t"[..]),
                dead: Dead::default(),
            });
            Self { e, data }
        }

        /// 試験用: 共有の表から除いたことにする
        pub(crate) fn kill_for_test(&self) {
            self.e.dead.set();
        }
    }

    impl Held for LocalVariant {
        #[inline]
        fn dead(&self) -> bool {
            self.e.dead.get()
        }
        #[inline]
        fn bytes(&self) -> u64 {
            self.e.v.len
        }
        fn retire(self, grave: &mut Grave) {
            // このワーカーが作った本体を先に手放す（バリアントが本体を持っているので、ここで本体は解放されない）
            drop(self.data);
            if let Some(v) = Arc::into_inner(self.e) {
                grave.variants.push(v);
            }
        }
    }

    /// 圧縮結果の共有の表。パスごとのバリアントを小さな並びで持ち、`invalidate(path)` がパスを丸ごと除くだけで、
    /// そのパスの全エンコーディング・全レベルの結果をまとめて破棄する（F-361: ミスの経路・掃除・統計だけが触る）
    struct CompressedCache {
        entries: DashMap<Arc<[u8]>, Vec<Arc<StoredVariant>>>,
        /// 全パス・全バリアントの `data` 合計バイト数（admission control 用）
        total_bytes: AtomicU64,
        /// 全パス・全バリアントの件数（`max_entries` 判定用。`DashMap::len()` は
        /// シャード横断の read ロックを取るため使わない）。
        ///
        /// B-690: 2 つの数は、バリアントを入れる・置き換える・除くのと同じ表の錠の中で上限と比べて足し引きする（以前は
        /// 置き換える大きさを錠の外で読んで引き、同時に除かれると両方が引いて数が回った。同時の初めての挿入はどれも足して
        /// 表には 1 つだけ残った）
        entry_count: AtomicUsize,
        /// 当たり・外れの数（F-321: スレッドごとに行を分けて数える）
        hits: crate::striped::StripedCounter,
        misses: crate::striped::StripedCounter,
    }

    /// `n` を上限 `max` の中で予約する（足した後が上限を超えれば戻して偽）
    #[inline]
    fn reserve_u64(total: &AtomicU64, n: u64, max: u64) -> bool {
        let before = total.fetch_add(n, Ordering::Relaxed);
        if before.saturating_add(n) > max {
            total.fetch_sub(n, Ordering::Relaxed);
            return false;
        }
        true
    }

    impl CompressedCache {
        fn new() -> Self {
            Self {
                entries: DashMap::with_capacity(64),
                total_bytes: AtomicU64::new(0),
                entry_count: AtomicUsize::new(0),
                hits: crate::striped::StripedCounter::new(),
                misses: crate::striped::StripedCounter::new(),
            }
        }

        /// 共有の表のバリアント
        fn stored(&self, path: &[u8], key: VariantKey) -> Option<Arc<StoredVariant>> {
            let vs = self.entries.get(path)?;
            vs.iter().find(|v| v.variant == key).cloned()
        }

        /// ヒット判定のみ（ロード・圧縮は一切行わない）。ワーカーは自分の索引を引き（このワーカーの参照カウントの加算
        /// だけ）、無ければ共有の表を引いてそのバリアントを索引に入れる。ほかのスレッドは共有の表だけを引く
        fn hit(
            &self,
            l: &Local,
            at: crate::cache::At<'_>,
            key: VariantKey,
            ident: FileIdent,
            cfg: &StaticContentCacheConfig,
        ) -> Option<Bytes> {
            if !cfg.enabled {
                return None;
            }
            let now = crate::runtime::time::coarse_now();
            if !l.is_worker() {
                let v = at.with_key(|path| self.stored(path, key))?;
                if !v.v.usable(now, ident, cfg) {
                    return None;
                }
                self.hits.incr();
                return Some(v.v.data.clone());
            }
            l.tick(now);
            let h = variant_hash(l.key_of(at), key);
            let (hit, stale) = {
                let idx = l.variants.borrow();
                match idx.get(h) {
                    Some(c) if c.e.variant == key && at.matches(&c.e.key) => {
                        if !c.dead() && c.e.v.usable(now, ident, cfg) {
                            (Some(c.data.clone()), false)
                        } else {
                            (None, true)
                        }
                    }
                    _ => (None, false),
                }
            };
            if let Some(data) = hit {
                self.hits.incr();
                return Some(data);
            }
            if stale {
                // 借用を終えてから手放す（最後の参照ならプールが解放する）
                let old = l.variants.borrow_mut().remove(h);
                if let Some(old) = old {
                    l.retire(old);
                }
            }
            let v = at.with_key(|path| self.stored(path, key))?;
            if v.dead.get() || !v.v.usable(now, ident, cfg) {
                return None;
            }
            self.hits.incr();
            if cfg.max_entries == 0 || cfg.max_total_bytes == 0 {
                // このルートは入れない（索引に入れず、ほかのルートの索引も外さない）
                return Some(v.v.data.clone());
            }
            Some(adopt(l, h, v))
        }

        /// 試験用: 共有の表だけを引く当たり（キーのバイト列で）
        #[cfg(test)]
        fn try_hit(
            &self,
            path: &[u8],
            key: VariantKey,
            ident: FileIdent,
            cfg: &StaticContentCacheConfig,
        ) -> Option<Bytes> {
            if !cfg.enabled {
                return None;
            }
            let v = self.stored(path, key)?;
            if !v.v.usable(crate::runtime::time::coarse_now(), ident, cfg) {
                return None;
            }
            self.hits.incr();
            Some(v.v.data.clone())
        }

        /// 上限を満たす場合のみ挿入する（admission control）。件数と大きさは表の錠の中で上限と比べて足し、超えるなら足した
        /// 分を戻して入れない（並行して入れても上限を超えない。B-690）。入れたバリアント
        ///
        /// **`self.entries.entry()` を保持したまま `self.entries` へ他の操作を呼ばないこと**（`DashMap::entry()` は
        /// 該当シャードの write ロックを取得し、`Entry` が生きている間はそれを保持し続けるため、同一シャードへの再入で
        /// 自己デッドロックする）
        fn try_insert(
            &self,
            path: &[u8],
            key: VariantKey,
            content: CachedVariant,
            cfg: &StaticContentCacheConfig,
        ) -> Option<Arc<StoredVariant>> {
            let new_len = content.len;
            let path: Arc<[u8]> = Arc::from(path);
            let new = Arc::new(StoredVariant {
                v: content,
                variant: key,
                key: Arc::clone(&path),
                dead: Dead::default(),
            });
            let old = match self.entries.entry(path) {
                Entry::Occupied(mut o) => {
                    let vs = o.get_mut();
                    match vs.iter().position(|v| v.variant == key) {
                        Some(i) => {
                            let old_len = vs[i].v.len;
                            if new_len > old_len
                                && !reserve_u64(
                                    &self.total_bytes,
                                    new_len - old_len,
                                    cfg.max_total_bytes,
                                )
                            {
                                return None;
                            }
                            let old = std::mem::replace(&mut vs[i], Arc::clone(&new));
                            if old_len > new_len {
                                self.total_bytes
                                    .fetch_sub(old_len - new_len, Ordering::Relaxed);
                            }
                            old.dead.set();
                            Some(old)
                        }
                        None => {
                            if !self.reserve_one(new_len, cfg) {
                                return None;
                            }
                            vs.push(Arc::clone(&new));
                            None
                        }
                    }
                }
                Entry::Vacant(v) => {
                    if !self.reserve_one(new_len, cfg) {
                        return None;
                    }
                    v.insert(vec![Arc::clone(&new)]);
                    None
                }
            };
            if old.is_some() {
                local::note_death();
            }
            drop(old);
            Some(new)
        }

        /// 新しいバリアント 1 つ分（件数 1 と大きさ `len`）を予約する（表の錠の中で呼ぶ）
        #[inline]
        fn reserve_one(&self, len: u64, cfg: &StaticContentCacheConfig) -> bool {
            if self.entry_count.fetch_add(1, Ordering::Relaxed) >= cfg.max_entries {
                self.entry_count.fetch_sub(1, Ordering::Relaxed);
                return false;
            }
            if !reserve_u64(&self.total_bytes, len, cfg.max_total_bytes) {
                self.entry_count.fetch_sub(1, Ordering::Relaxed);
                return false;
            }
            true
        }

        /// 除くパスのバリアントの数を引いて `dead` を立てる（表の錠の中で呼ぶ）
        #[inline]
        fn release(&self, vs: &[Arc<StoredVariant>]) {
            let freed: u64 = vs.iter().map(|v| v.v.len).sum();
            for v in vs {
                v.dead.set();
            }
            self.total_bytes.fetch_sub(freed, Ordering::Relaxed);
            self.entry_count.fetch_sub(vs.len(), Ordering::Relaxed);
        }

        /// 指定パスの全バリアント（全エンコーディング・全レベル）をまとめて破棄する。
        fn invalidate(&self, path: &[u8]) {
            let removed = self.entries.remove_if(path, |_, vs| {
                self.release(vs);
                true
            });
            if removed.is_some() {
                local::note_death();
            }
        }

        /// `keep` が偽のパスの全バリアントを破棄する。除いた分だけ数を引く（B-621 の 7 回目: 以前は空にした後に 0 を書いた。
        /// `DashMap` はシャードを 1 つずつ空にするので、空にした後のシャードへ並行して入ったバリアントの分まで数から消え、
        /// 後でそれを除くと数が回った）
        fn retain(&self, keep: &dyn Fn(&[u8]) -> bool) {
            let mut killed = false;
            self.entries.retain(|k, vs| {
                if keep(k) {
                    return true;
                }
                self.release(vs);
                killed = true;
                false
            });
            if killed {
                local::note_death();
            }
        }

        /// 全部のパスの全バリアントを破棄する
        fn clear(&self) {
            self.retain(&|_| false);
        }

        /// `dead` が真を返すキー（ルートの id）の全バリアントを破棄する（B-621。設定のリロード・監視のスレッドだけ）
        fn sweep(&self, dead: &dyn Fn(&[u8]) -> bool) {
            self.retain(&|k| !dead(k));
        }
    }

    /// 共有の表のバリアントをワーカーの索引に入れて、要求に貸す本体を返す（冷たい経路。索引の上限は本体のキャッシュと同じ
    /// プロセス全体の値〈`content_cache::index_bounds`〉。外したもの・置き換えたものは借用を終えてから手放す）
    fn adopt(l: &Local, h: KeyHash, e: Arc<StoredVariant>) -> Bytes {
        let data = Bytes::from_owner(e.v.data.clone());
        let len = e.v.len;
        let (max_entries, max_bytes) = crate::cache::content_cache::index_bounds();
        let mut out = Vec::new();
        let old = {
            let mut idx = l.variants.borrow_mut();
            if idx.get(h).is_none() {
                l.make_room(&mut idx, max_entries.max(1), max_bytes, len, &mut out);
            }
            idx.insert(
                h,
                LocalVariant {
                    e,
                    data: data.clone(),
                },
            )
        };
        l.retire_all(old.into_iter().chain(out));
        data
    }

    static COMPRESSED_CACHE: Lazy<CompressedCache> = Lazy::new(CompressedCache::new);

    /// 静的配信の圧縮結果をキャッシュ優先で取得する。
    ///
    /// `cfg.enabled`（= `static_file_cache` の有効状態）が `false` の場合は
    /// キャッシュを一切使わず、`compress` を毎回そのまま呼ぶ。
    ///
    /// `compress` はキャッシュミス時にのみ呼ばれる（`FnOnce`）。
    ///
    /// `at` は元のファイルを開いたルートのハンドルとその下の名前（B-621: キーはルートの id と名前。別のルートで開いた
    /// 結果を引かない）。`read` は元のファイルを開く（本体を読む）前に読んだルートの監視の世代で、入れる結果に付ける
    /// （B-584: 以前はここで読んでいたので、本体を読んだ後に差し替わると、古い本体の圧縮結果が新しい世代で残った）。
    pub fn get_or_compress<F>(
        at: crate::cache::At<'_>,
        encoding: AcceptedEncoding,
        level: i32,
        ident: FileIdent,
        read: ReadStamp,
        cfg: &StaticContentCacheConfig,
        compress: F,
    ) -> Bytes
    where
        F: FnOnce() -> Vec<u8>,
    {
        get_or_compress_in(ThisThread, at, encoding, level, ident, read, cfg, compress)
    }

    /// [`get_or_compress`] の、使う索引を選べる版
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_or_compress_in<L: LocalAccess, F>(
        l: L,
        at: crate::cache::At<'_>,
        encoding: AcceptedEncoding,
        level: i32,
        ident: FileIdent,
        read: ReadStamp,
        cfg: &StaticContentCacheConfig,
        compress: F,
    ) -> Bytes
    where
        F: FnOnce() -> Vec<u8>,
    {
        if !cfg.enabled {
            return Bytes::from(compress());
        }
        let key = (encoding, level);
        if let Some(hit) = l.with(|l| COMPRESSED_CACHE.hit(l, at, key, ident, cfg)) {
            return hit;
        }
        COMPRESSED_CACHE.misses.incr();
        // N7（B-584 の見直し）: 結果に付けるのは静的コンテンツキャッシュの監視の世代だけ（open_file_cache だけを監視する
        // ルートの世代を付けると、ルートの下の変更のたびに全部の圧縮結果を捨てて圧縮し直していた）。読むのは本体の前のまま
        let stamp = read.stamp.filter(|_| cfg.watch_gen.is_some());
        let data = Bytes::from(compress());
        // 退いたハンドル（切り替え・リロードの後）で作った結果は入れない（その id は掃除済み）
        if at.root.is_current() {
            let inserted = at.with_key(|path| {
                COMPRESSED_CACHE
                    .try_insert(path, key, variant(data.clone(), stamp, ident), cfg)
                    .is_some()
            });
            // B-621 の 2 回目: 入れた後にハンドルが退いていたら除く（圧縮の間に切り替え・リロードが退かせて掃除を済ませて
            // いた。掃除は退かせた後に走るので、入れた後に退いていなければ、残ったエントリは掃除が除く）。ミスの経路だけ
            if inserted && !at.root.is_current() {
                at.with_key(|path| COMPRESSED_CACHE.invalidate(path));
            }
        }
        data
    }

    /// 入れるバリアント
    fn variant(
        data: Bytes,
        stamp: Option<crate::cache::watch::Stamp>,
        ident: FileIdent,
    ) -> CachedVariant {
        CachedVariant {
            len: data.len() as u64,
            data,
            cached_at: crate::runtime::time::coarse_now(),
            stamp,
            ident,
        }
    }

    /// 試験用: キーのバイト列で引く [`get_or_compress`]（このスレッドの索引を使わない。`insert` が偽なら作った結果を
    /// 入れない）
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_or_compress_key<F>(
        path: &[u8],
        insert: bool,
        encoding: AcceptedEncoding,
        level: i32,
        ident: FileIdent,
        read: ReadStamp,
        cfg: &StaticContentCacheConfig,
        compress: F,
    ) -> Bytes
    where
        F: FnOnce() -> Vec<u8>,
    {
        if !cfg.enabled {
            return Bytes::from(compress());
        }
        let key = (encoding, level);
        let now = crate::runtime::time::coarse_now();
        if let Some(v) = COMPRESSED_CACHE.stored(path, key) {
            if v.v.usable(now, ident, cfg) {
                COMPRESSED_CACHE.hits.incr();
                return v.v.data.clone();
            }
        }
        COMPRESSED_CACHE.misses.incr();
        let stamp = read.stamp.filter(|_| cfg.watch_gen.is_some());
        let data = Bytes::from(compress());
        if insert {
            COMPRESSED_CACHE.try_insert(path, key, variant(data.clone(), stamp, ident), cfg);
        }
        data
    }

    /// 指定キー（ルートの id と名前）の圧縮結果キャッシュを無効化する（`content_cache` の本体無効化と
    /// 連動させるためのフック。詳細はモジュール doc 参照）。
    pub fn invalidate(path: &[u8]) {
        COMPRESSED_CACHE.invalidate(path);
    }

    /// 圧縮結果キャッシュを全クリアする。
    pub fn clear() {
        COMPRESSED_CACHE.clear();
    }

    /// 閉じたルートの id のエントリを捨てる（B-621。設定のリロード・監視のスレッドだけ）
    pub(crate) fn sweep_ids(ids: &[u64]) {
        COMPRESSED_CACHE.sweep(&|k| crate::cache::root::key_has_id(k, ids));
    }

    /// キャッシュヒット数（テスト・診断用）。
    pub fn hits() -> u64 {
        COMPRESSED_CACHE.hits.get()
    }

    /// キャッシュミス数（テスト・診断用）。
    pub fn misses() -> u64 {
        COMPRESSED_CACHE.misses.get()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::AtomicUsize;

        fn test_cfg() -> StaticContentCacheConfig {
            StaticContentCacheConfig {
                enabled: true,
                valid_duration_secs: 60,
                max_entries: 1024,
                max_file_size_bytes: 1024 * 1024,
                max_total_bytes: 64 * 1024 * 1024,
                revalidate_mtime: false,
                watch: false,
                watch_gen: None,
            }
        }

        #[test]
        fn hit_avoids_recompression() {
            let cache = CompressedCache::new();
            let cfg = test_cfg();
            let path = Vec::<u8>::from("/var/www/a.txt");
            let calls = AtomicUsize::new(0);

            let key = (AcceptedEncoding::Zstd, 3);
            let first = cache
                .try_hit(&path, key, FileIdent::default(), &cfg)
                .unwrap_or_else(|| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    let data = Bytes::from_static(b"compressed-once");
                    cache.try_insert(
                        &path,
                        key,
                        CachedVariant {
                            data: data.clone(),
                            len: data.len() as u64,
                            cached_at: Instant::now(),
                            stamp: None,
                            ident: FileIdent::default(),
                        },
                        &cfg,
                    );
                    data
                });
            assert_eq!(first, Bytes::from_static(b"compressed-once"));
            assert_eq!(calls.load(Ordering::Relaxed), 1);

            // 2回目はヒットするはず（同じ compress クロージャを呼ばない）。
            let second = cache.try_hit(&path, key, FileIdent::default(), &cfg);
            assert_eq!(second, Some(Bytes::from_static(b"compressed-once")));
        }

        /// B-621 の 7 回目: `clear` と並行して入れても、大きさと件数の数はいつも残ったバリアントの和で、残りを除いても
        /// 回らない（以前は空にした後に 0 を書いた）。B-690: 名前を使い回して、同じバリアントの大きさの違う置き換えも
        /// `clear` と競わせる（無効化と競う形・初めてのバリアントの同時の挿入は
        /// `counts_stay_exact_when_invalidate_races_a_replacement`・`concurrent_first_inserts_of_one_variant_count_once`）
        #[test]
        fn clear_keeps_the_counts_with_concurrent_inserts() {
            let cache = CompressedCache::new();
            let cfg = test_cfg();
            let stop = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|s| {
                for t in 0..4u8 {
                    let (cache, cfg, stop) = (&cache, &cfg, &stop);
                    s.spawn(move || {
                        let mut i = 0u32;
                        while !stop.load(Ordering::Relaxed) {
                            let path = format!("t{t}/f{}", i % 64);
                            let len = 1 + (i % 7) as usize;
                            cache.try_insert(
                                path.as_bytes(),
                                (AcceptedEncoding::Gzip, 1),
                                CachedVariant {
                                    data: Bytes::from(vec![t; len]),
                                    len: len as u64,
                                    cached_at: Instant::now(),
                                    stamp: None,
                                    ident: FileIdent::default(),
                                },
                                cfg,
                            );
                            i += 1;
                        }
                    });
                }
                let end = Instant::now() + Duration::from_millis(300);
                while Instant::now() < end {
                    cache.clear();
                    std::thread::yield_now();
                }
                stop.store(true, Ordering::Relaxed);
            });
            let (mut bytes, mut count) = (0u64, 0usize);
            for pe in cache.entries.iter() {
                bytes += pe.value().iter().map(|v| v.v.len).sum::<u64>();
                count += pe.value().len();
            }
            assert_eq!(cache.total_bytes.load(Ordering::Relaxed), bytes);
            assert_eq!(cache.entry_count.load(Ordering::Relaxed), count);
            let paths: Vec<Arc<[u8]>> = cache.entries.iter().map(|e| e.key().clone()).collect();
            for p in &paths {
                cache.invalidate(p);
            }
            assert_eq!(cache.total_bytes.load(Ordering::Relaxed), 0);
            assert_eq!(cache.entry_count.load(Ordering::Relaxed), 0);
        }

        /// 試験用: 大きさ `len` のバリアント
        fn variant(len: usize) -> CachedVariant {
            CachedVariant {
                data: Bytes::from(vec![b'v'; len]),
                len: len as u64,
                cached_at: Instant::now(),
                stamp: None,
                ident: FileIdent::default(),
            }
        }

        /// 地図に残ったバリアントの大きさの和と数
        fn held(cache: &CompressedCache) -> (u64, usize) {
            let (mut bytes, mut count) = (0u64, 0usize);
            for pe in cache.entries.iter() {
                bytes += pe.value().iter().map(|v| v.v.len).sum::<u64>();
                count += pe.value().len();
            }
            (bytes, count)
        }

        /// 数が地図の中身と合い、全部除くと 0 に戻ること
        fn assert_counts_match(cache: &CompressedCache, what: &str) {
            let (bytes, count) = held(cache);
            assert_eq!(
                (
                    cache.total_bytes.load(Ordering::Relaxed),
                    cache.entry_count.load(Ordering::Relaxed)
                ),
                (bytes, count),
                "{what}: the byte and entry counts are the sums of what the map holds"
            );
            let paths: Vec<Arc<[u8]>> = cache.entries.iter().map(|e| e.key().clone()).collect();
            for p in &paths {
                cache.invalidate(p);
            }
            assert_eq!(
                (
                    cache.total_bytes.load(Ordering::Relaxed),
                    cache.entry_count.load(Ordering::Relaxed)
                ),
                (0, 0),
                "{what}: removing everything brings the counts back to 0"
            );
        }

        /// B-690: 同じバリアントの置き換えと、そのパスの `invalidate` を並べて回しても、数は地図の中身の和のまま（以前は
        /// 置き換えが古い大きさを錠の外で引いた後にパスが除かれると、除いた側も古い大きさを引き、入れる側は入れずに新しい
        /// 大きさだけを足した）
        #[test]
        // 理由付き allow: 試験のスレッドを回す時間を待つ（データプレーンではない）
        #[allow(clippy::disallowed_methods)]
        fn counts_stay_exact_when_invalidate_races_a_replacement() {
            let cache = CompressedCache::new();
            let cfg = test_cfg();
            let stop = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|s| {
                for t in 0..3u32 {
                    let (cache, cfg, stop) = (&cache, &cfg, &stop);
                    s.spawn(move || {
                        let mut i = t;
                        while !stop.load(Ordering::Relaxed) {
                            let path = [b'p', b'0' + (i % 4) as u8];
                            cache.try_insert(
                                &path,
                                (AcceptedEncoding::Gzip, 1),
                                variant(1 + (i % 13) as usize),
                                cfg,
                            );
                            i = i.wrapping_add(7);
                        }
                    });
                }
                let (cache, stop) = (&cache, &stop);
                s.spawn(move || {
                    let mut i = 0u8;
                    while !stop.load(Ordering::Relaxed) {
                        cache.invalidate(&[b'p', b'0' + i % 4]);
                        i = i.wrapping_add(1);
                    }
                });
                std::thread::sleep(Duration::from_millis(300));
                stop.store(true, Ordering::Relaxed);
            });
            assert_counts_match(&cache, "replace racing invalidate");
        }

        /// B-690: 初めてのバリアントを複数のスレッドが同時に入れても、1 つとして数える（以前はどれも件数と大きさを足し、
        /// 地図には 1 つだけ残った）
        #[test]
        fn concurrent_first_inserts_of_one_variant_count_once() {
            const THREADS: usize = 4;
            const ROUNDS: u32 = 2000;
            let cache = CompressedCache::new();
            // 上限は全部入る大きさ（上限で断ったものと、数えすぎて断ったものを分ける）
            let cfg = StaticContentCacheConfig {
                max_entries: 2 * ROUNDS as usize,
                ..test_cfg()
            };
            let barrier = std::sync::Barrier::new(THREADS);
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    let (cache, cfg, barrier) = (&cache, &cfg, &barrier);
                    s.spawn(move || {
                        for r in 0..ROUNDS {
                            barrier.wait();
                            cache.try_insert(
                                format!("first-{r}").as_bytes(),
                                (AcceptedEncoding::Gzip, 1),
                                variant(10),
                                cfg,
                            );
                        }
                    });
                }
            });
            let stored = held(&cache);
            assert_counts_match(&cache, "concurrent first inserts");
            assert_eq!(
                stored,
                (10 * u64::from(ROUNDS), ROUNDS as usize),
                "every first insert is stored (the counts never filled the cache)"
            );
        }

        #[test]
        fn invalidate_drops_all_variants_for_path() {
            let cache = CompressedCache::new();
            let cfg = test_cfg();
            let path = Vec::<u8>::from("/var/www/b.txt");

            cache.try_insert(
                &path,
                (AcceptedEncoding::Zstd, 3),
                CachedVariant {
                    data: Bytes::from_static(b"zstd"),
                    len: 4,
                    cached_at: Instant::now(),
                    stamp: None,
                    ident: FileIdent::default(),
                },
                &cfg,
            );
            cache.try_insert(
                &path,
                (AcceptedEncoding::Gzip, 4),
                CachedVariant {
                    data: Bytes::from_static(b"gzip"),
                    len: 4,
                    cached_at: Instant::now(),
                    stamp: None,
                    ident: FileIdent::default(),
                },
                &cfg,
            );
            assert!(cache
                .try_hit(
                    &path,
                    (AcceptedEncoding::Zstd, 3),
                    FileIdent::default(),
                    &cfg
                )
                .is_some());
            assert!(cache
                .try_hit(
                    &path,
                    (AcceptedEncoding::Gzip, 4),
                    FileIdent::default(),
                    &cfg
                )
                .is_some());

            cache.invalidate(&path);

            assert!(cache
                .try_hit(
                    &path,
                    (AcceptedEncoding::Zstd, 3),
                    FileIdent::default(),
                    &cfg
                )
                .is_none());
            assert!(cache
                .try_hit(
                    &path,
                    (AcceptedEncoding::Gzip, 4),
                    FileIdent::default(),
                    &cfg
                )
                .is_none());
            assert_eq!(cache.total_bytes.load(Ordering::Relaxed), 0);
            assert_eq!(cache.entry_count.load(Ordering::Relaxed), 0);
        }

        #[test]
        fn different_encoding_is_separate_entry() {
            let cache = CompressedCache::new();
            let cfg = test_cfg();
            let path = Vec::<u8>::from("/var/www/c.txt");

            cache.try_insert(
                &path,
                (AcceptedEncoding::Zstd, 3),
                CachedVariant {
                    data: Bytes::from_static(b"zstd-body"),
                    len: 9,
                    cached_at: Instant::now(),
                    stamp: None,
                    ident: FileIdent::default(),
                },
                &cfg,
            );
            // gzip はまだ挿入していないのでミスのはず。
            assert!(cache
                .try_hit(
                    &path,
                    (AcceptedEncoding::Gzip, 4),
                    FileIdent::default(),
                    &cfg
                )
                .is_none());
            assert!(cache
                .try_hit(
                    &path,
                    (AcceptedEncoding::Zstd, 3),
                    FileIdent::default(),
                    &cfg
                )
                .is_some());
        }

        #[test]
        fn disabled_cfg_never_hits() {
            let cache = CompressedCache::new();
            let mut cfg = test_cfg();
            let path = Vec::<u8>::from("/var/www/d.txt");

            cache.try_insert(
                &path,
                (AcceptedEncoding::Zstd, 3),
                CachedVariant {
                    data: Bytes::from_static(b"x"),
                    len: 1,
                    cached_at: Instant::now(),
                    stamp: None,
                    ident: FileIdent::default(),
                },
                &cfg,
            );
            cfg.enabled = false;
            assert!(cache
                .try_hit(
                    &path,
                    (AcceptedEncoding::Zstd, 3),
                    FileIdent::default(),
                    &cfg
                )
                .is_none());
        }

        /// 同じパスでも元のファイルが変わったら（大きさ・更新時刻・どのファイルか）圧縮し直す（B-304・B-584）
        #[test]
        fn changed_file_identity_misses() {
            let cache = CompressedCache::new();
            let cfg = test_cfg();
            let path = Vec::<u8>::from("/var/www/ident.txt");
            let key = (AcceptedEncoding::Gzip, 6);
            let id = crate::cache::FileId::for_test(7);
            let old = super::super::file_ident(10, Some(100), id);
            cache.try_insert(
                &path,
                key,
                CachedVariant {
                    data: Bytes::from_static(b"old"),
                    len: 3,
                    cached_at: Instant::now(),
                    stamp: None,
                    ident: old,
                },
                &cfg,
            );
            assert!(cache.try_hit(&path, key, old, &cfg).is_some());
            let resized = super::super::file_ident(11, Some(100), id);
            let touched = super::super::file_ident(10, Some(101), id);
            assert!(cache.try_hit(&path, key, resized, &cfg).is_none());
            assert!(cache.try_hit(&path, key, touched, &cfg).is_none());
            // B-584: 大きさも更新時刻も同じ別のファイル（付け替えた先の同じ名前のファイル）。以前は大きさと更新時刻だけの
            // ハッシュを比べていたので当たり、前のファイルの圧縮結果を返した
            let other_file =
                super::super::file_ident(10, Some(100), crate::cache::FileId::for_test(8));
            assert!(cache.try_hit(&path, key, other_file, &cfg).is_none());
        }

        /// B-584: 入れる結果には、呼び出し側が元のファイルを開く前に読んだ世代を付ける。本体を読んだ後（圧縮する前）に
        /// ルートが差し替わって世代が進んだら、その結果は使わない。以前は `get_or_compress` の中で（本体を読んだ後に）
        /// 世代を読み直していたので、古い本体の圧縮結果が進んだ後の世代で残り、次の要求に当たった（この試験の 2 回目の
        /// 呼び出しが圧縮をせずに `old-body` を返した）
        #[test]
        #[serial_test::serial]
        fn stamp_read_before_the_body_is_kept_with_the_result() {
            let gen = crate::cache::watch::WatchGen::for_test();
            let cfg = StaticContentCacheConfig {
                watch: true,
                watch_gen: Some(gen),
                ..test_cfg()
            };
            let path = Vec::<u8>::from("/var/www/b584-stamp.txt");
            let ident = super::super::file_ident(8, Some(100), crate::cache::FileId::for_test(9));
            // 要求が元のファイルを開く前に読む
            let read = ReadStamp::of_route(None, &cfg);
            // 本体を読み終えた後・圧縮する前に、監視が差し替えを捉えて世代を進める
            gen.bump_for_test();
            let first = get_or_compress_key(
                &path,
                true,
                AcceptedEncoding::Gzip,
                6,
                ident,
                read,
                &cfg,
                || b"old-body".to_vec(),
            );
            assert_eq!(first, Bytes::from_static(b"old-body"));
            // 次の要求（差し替えの後に世代を読む）は古い結果に当たらず圧縮し直す
            let read = ReadStamp::of_route(None, &cfg);
            let calls = AtomicUsize::new(0);
            let second = get_or_compress_key(
                &path,
                true,
                AcceptedEncoding::Gzip,
                6,
                ident,
                read,
                &cfg,
                || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    b"new-body".to_vec()
                },
            );
            assert_eq!(second, Bytes::from_static(b"new-body"));
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            // 世代が変わらなければ当たる
            let read = ReadStamp::of_route(None, &cfg);
            let third = get_or_compress_key(
                &path,
                true,
                AcceptedEncoding::Gzip,
                6,
                ident,
                read,
                &cfg,
                || b"unexpected".to_vec(),
            );
            assert_eq!(third, Bytes::from_static(b"new-body"));
            invalidate(&path);
        }

        /// B-621 の 2 回目: 圧縮している間にルートのハンドルが退いた（付け替え・リロード。掃除はその直後に済む）ら、作った
        /// 結果をキャッシュに残さない（残すと退いたハンドルの id のエントリが次の掃除まで残り、前のハンドルを持つ要求が
        /// 引き続ける）
        #[cfg(unix)]
        #[test]
        #[serial_test::serial]
        // 理由付き allow: テストの準備の同期 FS
        #[allow(clippy::disallowed_methods)]
        fn a_result_made_while_the_root_was_retired_is_not_kept() {
            use crate::cache::root::Follow;
            use crate::cache::{At, RootKind, RootSlot};
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path();
            for n in ["1", "2"] {
                std::fs::create_dir_all(base.join(n)).unwrap();
                std::fs::write(base.join(n).join("a.txt"), n).unwrap();
            }
            let cur = base.join("cur");
            std::os::unix::fs::symlink("1", &cur).unwrap();
            let slot = RootSlot::opened_for_test(&cur, RootKind::Dir);
            let root = slot.latest().unwrap();
            let cfg = test_cfg();
            let calls = AtomicUsize::new(0);
            let compress = || {
                calls.fetch_add(1, Ordering::Relaxed);
                b"z".to_vec()
            };
            // 圧縮している間に付け替えを追う（前のハンドルが退く）
            let first = get_or_compress(
                At::new(&root, "a.txt"),
                AcceptedEncoding::Zstd,
                3,
                FileIdent::default(),
                ReadStamp::default(),
                &cfg,
                || {
                    std::fs::remove_file(&cur).unwrap();
                    std::os::unix::fs::symlink("2", &cur).unwrap();
                    assert!(matches!(slot.follow(), Follow::Switched));
                    compress()
                },
            );
            assert_eq!(first, Bytes::from_static(b"z"));
            assert!(!root.is_current());
            // 前のハンドルの要求がもう一度来る: 残っていなければ圧縮し直す
            let _ = get_or_compress(
                At::new(&root, "a.txt"),
                AcceptedEncoding::Zstd,
                3,
                FileIdent::default(),
                ReadStamp::default(),
                &cfg,
                compress,
            );
            assert_eq!(
                calls.load(Ordering::Relaxed),
                2,
                "a result made while the root handle was retired stayed in the cache"
            );
        }

        /// public API (`get_or_compress`/`invalidate`) の smoke test（グローバル
        /// シングルトン経由）。
        // グローバル `COMPRESSED_CACHE` をシングルトン経由で触るため、並列実行だと
        // `content_cache.rs` 側の同種テスト（`invalidate_also_drops_compressed_cache_variants`
        // 等）と衝突しうる。両ファイル共通の既定グループ（引数なし `#[serial]`）で
        // 直列化する。
        #[test]
        #[serial_test::serial]
        fn public_api_get_or_compress_smoke_test() {
            let path = Vec::<u8>::from("/var/www/e-smoke.txt");
            let cfg = test_cfg();
            let calls = AtomicUsize::new(0);

            let first = get_or_compress_key(
                &path,
                true,
                AcceptedEncoding::Zstd,
                3,
                FileIdent::default(),
                ReadStamp::default(),
                &cfg,
                || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    b"compressed".to_vec()
                },
            );
            assert_eq!(first, Bytes::from_static(b"compressed"));
            assert_eq!(calls.load(Ordering::Relaxed), 1);

            let second = get_or_compress_key(
                &path,
                true,
                AcceptedEncoding::Zstd,
                3,
                FileIdent::default(),
                ReadStamp::default(),
                &cfg,
                || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    b"compressed".to_vec()
                },
            );
            assert_eq!(second, Bytes::from_static(b"compressed"));
            assert_eq!(
                calls.load(Ordering::Relaxed),
                1,
                "2回目はキャッシュヒットし compress クロージャは呼ばれない"
            );

            invalidate(&path);
            let third = get_or_compress_key(
                &path,
                true,
                AcceptedEncoding::Zstd,
                3,
                FileIdent::default(),
                ReadStamp::default(),
                &cfg,
                || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    b"compressed".to_vec()
                },
            );
            assert_eq!(third, Bytes::from_static(b"compressed"));
            assert_eq!(
                calls.load(Ordering::Relaxed),
                2,
                "invalidate 後は再圧縮される"
            );

            // 無効時キャッシュを使わないこと。
            let mut disabled_cfg = cfg;
            disabled_cfg.enabled = false;
            let calls2 = AtomicUsize::new(0);
            let _ = get_or_compress_key(
                &path,
                true,
                AcceptedEncoding::Zstd,
                3,
                FileIdent::default(),
                ReadStamp::default(),
                &disabled_cfg,
                || {
                    calls2.fetch_add(1, Ordering::Relaxed);
                    b"no-cache".to_vec()
                },
            );
            let _ = get_or_compress_key(
                &path,
                true,
                AcceptedEncoding::Zstd,
                3,
                FileIdent::default(),
                ReadStamp::default(),
                &disabled_cfg,
                || {
                    calls2.fetch_add(1, Ordering::Relaxed);
                    b"no-cache".to_vec()
                },
            );
            assert_eq!(
                calls2.load(Ordering::Relaxed),
                2,
                "本体キャッシュ無効時は圧縮キャッシュも使わず毎回圧縮する"
            );
        }

        // ---- F-361: ワーカーの索引 ----

        fn worker(seed: u64) -> Local {
            let l = Local::new();
            l.make_worker(seed);
            l
        }

        fn body(data: &'static [u8], stamp: Option<crate::cache::watch::Stamp>) -> CachedVariant {
            CachedVariant {
                data: Bytes::from(data.to_vec()),
                len: data.len() as u64,
                cached_at: Instant::now(),
                stamp,
                ident: FileIdent::default(),
            }
        }

        /// 試験の間だけ、どの符号化・レベルのバリアントの鍵も元の名前のハッシュのままにする
        struct SameVariantHash;

        impl SameVariantHash {
            fn on() -> Self {
                SAME_VARIANT_HASH.with(|c| c.set(true));
                SameVariantHash
            }
        }

        impl Drop for SameVariantHash {
            fn drop(&mut self) {
                SAME_VARIANT_HASH.with(|c| c.set(false));
            }
        }

        /// 2 つの名前のハッシュが索引の同じ位置になっても、引いた名前と違う名前の圧縮結果を返さない。1 つの名前の 2 つの
        /// 符号化・レベルが同じ位置になっても、引いたものと違うバリアントを返さない（実際に引く関数で。F-361 の見直し 7）
        #[test]
        fn two_keys_on_one_index_hash_never_return_each_others_variant() {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let cache = CompressedCache::new();
            let cfg = test_cfg();
            let id = FileIdent::default();
            let h = KeyHash(42);
            let (a, b) = (
                crate::cache::At::with_hash(&root, "a.js", h),
                crate::cache::At::with_hash(&root, "b.js", h),
            );
            let gz6 = (AcceptedEncoding::Gzip, 6);
            let w = worker(31);
            // 名前の違う 2 つ
            cache
                .try_insert(&a.key(), gz6, body(b"A", None), &cfg)
                .unwrap();
            assert_eq!(cache.hit(&w, a, gz6, id, &cfg).as_deref(), Some(&b"A"[..]));
            assert_eq!(cache.hit(&w, b, gz6, id, &cfg), None, "b is not cached");
            cache
                .try_insert(&b.key(), gz6, body(b"B", None), &cfg)
                .unwrap();
            for _ in 0..2 {
                assert_eq!(cache.hit(&w, b, gz6, id, &cfg).as_deref(), Some(&b"B"[..]));
                assert_eq!(cache.hit(&w, a, gz6, id, &cfg).as_deref(), Some(&b"A"[..]));
            }
            assert_eq!(w.variants.borrow().len(), 1);

            // 1 つの名前の 2 つの (符号化, レベル) を同じ位置に置く
            let _same = SameVariantHash::on();
            let (gz1, br5) = ((AcceptedEncoding::Gzip, 1), (AcceptedEncoding::Brotli, 5));
            let w = worker(32);
            cache
                .try_insert(&a.key(), gz1, body(b"A-gz1", None), &cfg)
                .unwrap();
            assert_eq!(cache.hit(&w, a, gz6, id, &cfg).as_deref(), Some(&b"A"[..]));
            assert_eq!(cache.hit(&w, a, br5, id, &cfg), None, "br 5 is not cached");
            for _ in 0..2 {
                assert_eq!(
                    cache.hit(&w, a, gz1, id, &cfg).as_deref(),
                    Some(&b"A-gz1"[..])
                );
                assert_eq!(cache.hit(&w, a, gz6, id, &cfg).as_deref(), Some(&b"A"[..]));
            }
            assert_eq!(w.variants.borrow().len(), 1);
        }

        /// ワーカーの索引はルートに共通で、上限はプロセス全体の値（本体のキャッシュと同じ）。上限の小さいルートの要求は
        /// ほかのルートが入れた結果を外さず、上限 0 のルートの要求は索引に入れず、索引を空にもしない（F-361 の見直し 4）
        #[test]
        fn a_route_with_a_small_or_zero_limit_does_not_evict_another_routes_variants() {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let cache = CompressedCache::new();
            let big = test_cfg();
            let small = StaticContentCacheConfig {
                max_entries: 2,
                max_total_bytes: 20,
                ..test_cfg()
            };
            let none = StaticContentCacheConfig {
                max_entries: 0,
                ..test_cfg()
            };
            let id = FileIdent::default();
            let gz6 = (AcceptedEncoding::Gzip, 6);
            let names: Vec<String> = (0..52).map(|i| format!("v{i}")).collect();
            for n in &names {
                let at = crate::cache::At::new(&root, n);
                cache
                    .try_insert(&at.key(), gz6, body(b"0123456789", None), &big)
                    .unwrap();
            }
            let w = worker(33);
            for n in &names[..50] {
                let at = crate::cache::At::new(&root, n);
                assert!(cache.hit(&w, at, gz6, id, &big).is_some());
            }
            assert_eq!(w.variants.borrow().len(), 50);
            let at = crate::cache::At::new(&root, &names[50]);
            assert!(cache.hit(&w, at, gz6, id, &small).is_some());
            assert_eq!(
                w.variants.borrow().len(),
                51,
                "the small route evicted nothing"
            );
            let at = crate::cache::At::new(&root, &names[51]);
            assert!(cache.hit(&w, at, gz6, id, &none).is_some());
            assert_eq!(
                w.variants.borrow().len(),
                51,
                "the zero route left the index alone"
            );
        }

        /// ワーカーは自分の索引の結果（表の結果を持ち主にしたこのワーカーの `Bytes`。コピーしない）を返し、要求ごとの複製は
        /// 表のバリアントの参照カウントに触れない。別のワーカーは表のバリアントを自分の索引に入れる。符号化・レベルが違えば
        /// 別のバリアント
        #[test]
        fn a_worker_hits_its_own_variant_and_another_worker_adopts_it() {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let at = crate::cache::At::new(&root, "a.js");
            let cache = CompressedCache::new();
            let cfg = test_cfg();
            let (gz6, gz1) = ((AcceptedEncoding::Gzip, 6), (AcceptedEncoding::Gzip, 1));
            let id = FileIdent::default();
            let (w1, w2) = (worker(1), worker(2));
            assert!(cache.hit(&w1, at, gz6, id, &cfg).is_none());
            let e = cache
                .try_insert(&at.key(), gz6, body(b"gz6-a", None), &cfg)
                .unwrap();
            assert_eq!(Arc::strong_count(&e), 2);
            let first = cache.hit(&w1, at, gz6, id, &cfg).unwrap();
            assert_eq!(
                (&first[..], first.as_ptr()),
                (&b"gz6-a"[..], e.v.data.as_ptr())
            );
            assert_eq!(Arc::strong_count(&e), 3);
            let more: Vec<_> = (0..4)
                .map(|_| cache.hit(&w1, at, gz6, id, &cfg).unwrap())
                .collect();
            assert!(more.iter().all(|b| b.as_ptr() == e.v.data.as_ptr()));
            assert_eq!(Arc::strong_count(&e), 3, "hits share w1's reference");
            assert!(cache.hit(&w1, at, gz1, id, &cfg).is_none(), "another level");
            assert!(cache.hit(&w2, at, gz6, id, &cfg).is_some());
            assert_eq!(Arc::strong_count(&e), 4);
            assert_eq!(cache.hits.get(), 6);
            drop((first, more));
            drop(w1);
            drop(w2);
            assert_eq!(Arc::strong_count(&e), 2);
        }

        /// 別のワーカーが置き換えた・除いたバリアントは、次に引けば使わず、アイドル点で手放す。監視しているルートの世代が
        /// 進んだ結果も使わない
        #[test]
        fn a_replaced_or_removed_variant_is_not_used_and_is_released_at_the_idle_point() {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let at = crate::cache::At::new(&root, "r.js");
            let cache = CompressedCache::new();
            let gen = crate::cache::watch::WatchGen::for_test();
            let cfg = StaticContentCacheConfig {
                watch_gen: Some(gen),
                ..test_cfg()
            };
            let key = (AcceptedEncoding::Brotli, 4);
            let id = FileIdent::default();
            let w = worker(3);
            let stamp = crate::cache::watch::stamp(Some(gen));
            let old = cache
                .try_insert(&at.key(), key, body(b"old", stamp), &cfg)
                .unwrap();
            assert!(cache.hit(&w, at, key, id, &cfg).is_some());

            // 置き換え: 前のものは死に、引けば新しいものを使う
            let new = cache
                .try_insert(&at.key(), key, body(b"new", stamp), &cfg)
                .unwrap();
            assert!(old.dead.get());
            assert_eq!(&cache.hit(&w, at, key, id, &cfg).unwrap()[..], b"new");
            assert_eq!(
                Arc::strong_count(&old),
                1,
                "the stale reference was dropped"
            );

            // 除く: 引いても使わず、アイドル点で手放す
            cache.invalidate(&at.key());
            assert!(new.dead.get());
            assert_eq!(Arc::strong_count(&new), 2, "w still holds it");
            assert!(cache.hit(&w, at, key, id, &cfg).is_none());
            assert_eq!(Arc::strong_count(&new), 1);
            let again = cache
                .try_insert(&at.key(), key, body(b"again", stamp), &cfg)
                .unwrap();
            assert!(cache.hit(&w, at, key, id, &cfg).is_some());
            cache.clear();
            w.sweep_idle();
            assert_eq!(
                (Arc::strong_count(&again), w.variants.borrow().len()),
                (1, 0)
            );

            // 監視の世代が進むと使わない
            cache.try_insert(&at.key(), key, body(b"gen", stamp), &cfg);
            assert!(cache.hit(&w, at, key, id, &cfg).is_some());
            gen.bump_for_test();
            assert!(cache.hit(&w, at, key, id, &cfg).is_none());
        }

        /// 件数・大きさの上限で並行して入れても、表はちょうど上限まで入り、数は表と一致する
        #[test]
        fn limits_hold_exactly_when_threads_insert_at_the_limit_together() {
            for (max_entries, max_total_bytes) in [(16, u64::MAX), (usize::MAX, 160)] {
                let cache = CompressedCache::new();
                let cfg = StaticContentCacheConfig {
                    max_entries,
                    max_total_bytes,
                    ..test_cfg()
                };
                std::thread::scope(|s| {
                    for t in 0..8u8 {
                        let (cache, cfg) = (&cache, &cfg);
                        s.spawn(move || {
                            for i in 0..64u8 {
                                cache.try_insert(
                                    &[t, i],
                                    (AcceptedEncoding::Gzip, 1),
                                    variant(10),
                                    cfg,
                                );
                                cache.try_insert(
                                    &[t, i],
                                    (AcceptedEncoding::Zstd, 3),
                                    variant(10),
                                    cfg,
                                );
                            }
                        });
                    }
                });
                assert_eq!(held(&cache), (160, 16), "{max_entries} {max_total_bytes}");
                assert_counts_match(&cache, "limits");
            }
        }
    }
}

#[cfg(feature = "cache")]
pub use enabled::{clear, get_or_compress, hits, invalidate, misses};
#[cfg(feature = "cache")]
pub(crate) use enabled::{sweep_ids, LocalVariant, StoredVariant};

/// `cache` feature 無効時のスタブ: キャッシュ本体が無いため常に呼び出し元の
/// 圧縮クロージャをそのまま実行する（静的配信自体は成立させる。`content_cache`
/// の無効時挙動と同じ設計）。
#[cfg(not(feature = "cache"))]
pub fn get_or_compress<F>(
    _at: crate::cache::At<'_>,
    _encoding: AcceptedEncoding,
    _level: i32,
    _ident: FileIdent,
    _read: crate::cache::ReadStamp,
    _cfg: &crate::cache::StaticContentCacheConfig,
    compress: F,
) -> bytes::Bytes
where
    F: FnOnce() -> Vec<u8>,
{
    bytes::Bytes::from(compress())
}

#[cfg(not(feature = "cache"))]
pub fn invalidate(_path: &[u8]) {}

#[cfg(not(feature = "cache"))]
pub fn clear() {}

#[cfg(not(feature = "cache"))]
pub fn hits() -> u64 {
    0
}

#[cfg(not(feature = "cache"))]
pub fn misses() -> u64 {
    0
}

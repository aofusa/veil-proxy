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
    use crate::cache::{ReadStamp, StaticContentCacheConfig};
    use bytes::Bytes;
    use dashmap::DashMap;
    use once_cell::sync::Lazy;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// 圧縮結果キャッシュのバリアントキー（パスは外側の `DashMap` のキーで
    /// 表現するため、内側のキーはエンコーディング・レベルの組のみで済む
    /// = `Copy`、ヒット時のアロケーションが発生しない）。
    type VariantKey = (AcceptedEncoding, i32);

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

    /// パスごとの圧縮バリアント集合。`invalidate(path)` が外側キーを丸ごと
    /// 削除するだけで、そのパスの全エンコーディング・全レベルの結果を
    /// まとめて破棄できるようにするための入れ子構造。
    struct PathEntry {
        variants: DashMap<VariantKey, CachedVariant>,
    }

    impl PathEntry {
        fn new() -> Self {
            Self {
                variants: DashMap::new(),
            }
        }
    }

    struct CompressedCache {
        entries: DashMap<Box<[u8]>, PathEntry>,
        /// 全パス・全バリアントの `data` 合計バイト数（admission control 用）
        total_bytes: AtomicU64,
        /// 全パス・全バリアントの件数（`max_entries` 判定用。`DashMap::len()` は
        /// シャード横断の read ロックを取るため、ホットパスにもなり得る
        /// `try_insert` からは呼ばず、専用カウンタを都度更新する）
        entry_count: AtomicUsize,
        /// 当たり・外れの数（F-321: スレッドごとに行を分けて数える）
        hits: crate::striped::StripedCounter,
        misses: crate::striped::StripedCounter,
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

        /// ヒット判定のみ（ロード・圧縮は一切行わない）。ホットパス規則どおり
        /// `DashMap` ルックアップ × 2（借用キー、アロケーション無し）+ TTL 判定 +
        /// `Bytes::clone()` のみ。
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
            let path_entry = self.entries.get(path)?;
            let variant = path_entry.variants.get(&key)?;
            if variant.ident != ident {
                return None;
            }
            // F-272: 監視しているルートが作った後に変わっていたら圧縮し直す
            if !crate::cache::watch::fresh(variant.stamp, cfg.watch_gen) {
                return None;
            }
            let ttl = Duration::from_secs(cfg.valid_duration_secs);
            if variant.cached_at.elapsed() >= ttl {
                return None;
            }
            self.hits.incr();
            Some(variant.data.clone())
        }

        /// 上限を満たす場合のみ挿入する（admission control）。
        ///
        /// **`self.entries.entry()` を保持したまま `self.entries` へ他の操作を
        /// 呼ばないこと**（`content_cache.rs` の `try_insert` と同じ注意点。
        /// `DashMap::entry()` は該当シャードの write ロックを取得し、`Entry` が
        /// 生きている間はそれを保持し続けるため、同一シャードへの再入で
        /// 自己デッドロックする）。ここでは既存有無の確認を `get()`
        /// （即座に drop される読み取りロック）で済ませてから、必要な場合のみ
        /// 別途 `entry()` を呼ぶことでこれを避けている。
        fn try_insert(
            &self,
            path: &[u8],
            key: VariantKey,
            content: CachedVariant,
            cfg: &StaticContentCacheConfig,
        ) {
            let new_len = content.len;
            let existing_len = self
                .entries
                .get(path)
                .and_then(|pe| pe.variants.get(&key).map(|v| v.len));

            match existing_len {
                Some(old_len) => {
                    let current = self.total_bytes.load(Ordering::Relaxed);
                    let projected = current.saturating_sub(old_len).saturating_add(new_len);
                    if projected > cfg.max_total_bytes {
                        return;
                    }
                    self.total_bytes.fetch_sub(old_len, Ordering::Relaxed);
                    self.total_bytes.fetch_add(new_len, Ordering::Relaxed);
                    if let Some(pe) = self.entries.get(path) {
                        pe.variants.insert(key, content);
                    }
                }
                None => {
                    if self.entry_count.load(Ordering::Relaxed) >= cfg.max_entries {
                        return;
                    }
                    let projected = self
                        .total_bytes
                        .load(Ordering::Relaxed)
                        .saturating_add(new_len);
                    if projected > cfg.max_total_bytes {
                        return;
                    }
                    self.total_bytes.fetch_add(new_len, Ordering::Relaxed);
                    self.entry_count.fetch_add(1, Ordering::Relaxed);
                    self.entries
                        .entry(Box::from(path))
                        .or_insert_with(PathEntry::new)
                        .variants
                        .insert(key, content);
                }
            }
        }

        /// 指定パスの全バリアント（全エンコーディング・全レベル）をまとめて破棄する。
        fn invalidate(&self, path: &[u8]) {
            if let Some((_, removed)) = self.entries.remove(path) {
                let freed: u64 = removed.variants.iter().map(|e| e.value().len).sum();
                let count = removed.variants.len();
                self.total_bytes.fetch_sub(freed, Ordering::Relaxed);
                self.entry_count.fetch_sub(count, Ordering::Relaxed);
            }
        }

        /// 全部のパスの全バリアントを破棄する。除いた分だけ数を引く（B-621 の 7 回目: 以前は空にした後に 0 を書いた。
        /// `DashMap` はシャードを 1 つずつ空にするので、空にした後のシャードへ並行して入ったバリアントの分まで数から消え、
        /// 後でそれを除くと数が回った。`sweep` と同じ形）
        fn clear(&self) {
            self.entries.retain(|_, pe| {
                let freed: u64 = pe.variants.iter().map(|e| e.value().len).sum();
                self.total_bytes.fetch_sub(freed, Ordering::Relaxed);
                self.entry_count
                    .fetch_sub(pe.variants.len(), Ordering::Relaxed);
                false
            });
        }

        /// `dead` が真を返すキー（ルートの id）の全バリアントを破棄する（B-621。設定のリロード・監視のスレッドだけ）
        fn sweep(&self, dead: &dyn Fn(&[u8]) -> bool) {
            self.entries.retain(|k, pe| {
                if !dead(k) {
                    return true;
                }
                let freed: u64 = pe.variants.iter().map(|e| e.value().len).sum();
                self.total_bytes.fetch_sub(freed, Ordering::Relaxed);
                self.entry_count
                    .fetch_sub(pe.variants.len(), Ordering::Relaxed);
                false
            });
        }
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
        if !cfg.enabled {
            return Bytes::from(compress());
        }
        // 退いたハンドル（切り替え・リロードの後）で作った結果は入れない（その id は掃除済み）
        let insert = at.root.is_current();
        at.with_key(|key| {
            let (data, inserted) =
                hit_or_compress(key, insert, encoding, level, ident, read, cfg, compress);
            // B-621 の 2 回目: 入れた後にハンドルが退いていたら除く（圧縮の間に切り替え・リロードが退かせて掃除を済ませて
            // いた。掃除は退かせた後に走るので、入れた後に退いていなければ、残ったエントリは掃除が除く）。ミスの経路だけ
            if inserted && !at.root.is_current() {
                COMPRESSED_CACHE.invalidate(key);
            }
            data
        })
    }

    /// 試験用: キーのバイト列で引く [`get_or_compress`]（`insert` が偽なら作った結果を入れない）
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
        hit_or_compress(path, insert, encoding, level, ident, read, cfg, compress).0
    }

    /// [`get_or_compress`] の本体（キーのバイト列で引く。`insert` が偽なら作った結果を入れない）。結果と、キャッシュへ
    /// 入れようとしたか
    #[allow(clippy::too_many_arguments)]
    fn hit_or_compress<F>(
        path: &[u8],
        insert: bool,
        encoding: AcceptedEncoding,
        level: i32,
        ident: FileIdent,
        read: ReadStamp,
        cfg: &StaticContentCacheConfig,
        compress: F,
    ) -> (Bytes, bool)
    where
        F: FnOnce() -> Vec<u8>,
    {
        if !cfg.enabled {
            return (Bytes::from(compress()), false);
        }
        let key = (encoding, level);
        if let Some(hit) = COMPRESSED_CACHE.try_hit(path, key, ident, cfg) {
            return (hit, false);
        }
        COMPRESSED_CACHE.misses.incr();
        // N7（B-584 の見直し）: 結果に付けるのは静的コンテンツキャッシュの監視の世代だけ（open_file_cache だけを監視する
        // ルートの世代を付けると、ルートの下の変更のたびに全部の圧縮結果を捨てて圧縮し直していた）。読むのは本体の前のまま
        let stamp = read.stamp.filter(|_| cfg.watch_gen.is_some());
        let compressed = compress();
        let len = compressed.len() as u64;
        let data = Bytes::from(compressed);
        if insert {
            COMPRESSED_CACHE.try_insert(
                path,
                key,
                CachedVariant {
                    data: data.clone(),
                    len,
                    cached_at: Instant::now(),
                    stamp,
                    ident,
                },
                cfg,
            );
        }
        (data, insert)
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

        /// B-621 の 7 回目: `clear` と並行して（初めての名前を）入れても、大きさと件数の数はいつも残ったバリアントの和で、
        /// 残りを除いても回らない（以前は空にした後に 0 を書いた）。同じバリアントを並行して入れ直す形は見ない（`try_insert`
        /// は数を錠の外で増減するので、それだけで食い違う。B-621 の 7 回目の「残り」）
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
                            let path = format!("t{t}/f{i}");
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
                bytes += pe.variants.iter().map(|v| v.value().len).sum::<u64>();
                count += pe.variants.len();
            }
            assert_eq!(cache.total_bytes.load(Ordering::Relaxed), bytes);
            assert_eq!(cache.entry_count.load(Ordering::Relaxed), count);
            let paths: Vec<Box<[u8]>> = cache.entries.iter().map(|e| e.key().clone()).collect();
            for p in &paths {
                cache.invalidate(p);
            }
            assert_eq!(cache.total_bytes.load(Ordering::Relaxed), 0);
            assert_eq!(cache.entry_count.load(Ordering::Relaxed), 0);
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
    }
}

#[cfg(feature = "cache")]
pub(crate) use enabled::sweep_ids;
#[cfg(feature = "cache")]
pub use enabled::{clear, get_or_compress, hits, invalidate, misses};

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

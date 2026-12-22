//! キャッシュエントリ

use bytes::Bytes;
use std::sync::Arc;
use std::time::Instant;

/// キャッシュエントリ
///
/// キャッシュされたレスポンスのメタデータとボディを保持します。
#[derive(Debug, Clone)]
pub struct CacheEntry {
    /// レスポンスステータスコード
    pub status_code: u16,
    /// レスポンスヘッダー（名前-値ペアのリスト）。当たりの応答へ写さずに渡せるよう `Bytes` で持つ（F-257）
    pub headers: Arc<[(Bytes, Bytes)]>,
    /// ボディの格納場所
    pub storage: CacheStorage,
    /// キャッシュ作成時刻
    pub created_at: Instant,
    /// 有効期限（秒）
    pub max_age_secs: u64,
    /// ETag（条件付きリクエスト用）
    pub etag: Option<Box<str>>,
    /// Last-Modified
    pub last_modified: Option<Box<str>>,
    /// Content-Type
    pub content_type: Option<Box<str>>,
    /// Content-Encoding
    pub content_encoding: Option<Box<str>>,
    /// ボディサイズ
    pub body_size: u64,
    /// Varyヘッダーで指定されたヘッダー名のリスト
    /// キャッシュ取得時に同じヘッダー値のリクエストにのみ一致
    pub vary_headers: Option<Arc<[Box<str>]>>,
    /// 期限が切れてから残しておく期間（秒。保存したルートの stale-while-revalidate・stale-if-error で決まる。B-492）
    pub stale_retention_secs: u64,
}

impl CacheEntry {
    /// 新しいエントリを作成
    pub fn new(
        status_code: u16,
        headers: Vec<(Box<[u8]>, Box<[u8]>)>,
        storage: CacheStorage,
        max_age_secs: u64,
    ) -> Self {
        Self::with_vary(status_code, headers, storage, max_age_secs, None)
    }

    /// Varyヘッダー情報を含めてエントリを作成
    pub fn with_vary(
        status_code: u16,
        headers: Vec<(Box<[u8]>, Box<[u8]>)>,
        storage: CacheStorage,
        max_age_secs: u64,
        vary_headers: Option<Vec<String>>,
    ) -> Self {
        let body_size = storage.size();

        // ヘッダーから重要な値を抽出
        let mut etag = None;
        let mut last_modified = None;
        let mut content_type = None;
        let mut content_encoding = None;

        for (name, value) in &headers {
            if name.eq_ignore_ascii_case(b"etag") {
                if let Ok(s) = std::str::from_utf8(value) {
                    etag = Some(s.into());
                }
            } else if name.eq_ignore_ascii_case(b"last-modified") {
                if let Ok(s) = std::str::from_utf8(value) {
                    last_modified = Some(s.into());
                }
            } else if name.eq_ignore_ascii_case(b"content-type") {
                if let Ok(s) = std::str::from_utf8(value) {
                    content_type = Some(s.into());
                }
            } else if name.eq_ignore_ascii_case(b"content-encoding") {
                if let Ok(s) = std::str::from_utf8(value) {
                    content_encoding = Some(s.into());
                }
            }
        }

        // Varyヘッダーリストを変換
        let vary_headers_arc = vary_headers.map(|v| {
            v.into_iter()
                .map(|s| s.into_boxed_str())
                .collect::<Vec<_>>()
                .into()
        });

        // `Box<[u8]>` から `Bytes` へは写さずに移る
        let headers: Vec<(Bytes, Bytes)> = headers
            .into_iter()
            .map(|(n, v)| (Bytes::from(n), Bytes::from(v)))
            .collect();
        Self {
            status_code,
            headers: headers.into(),
            storage,
            created_at: Instant::now(),
            max_age_secs,
            etag,
            last_modified,
            content_type,
            content_encoding,
            body_size,
            vary_headers: vary_headers_arc,
            stale_retention_secs: 0,
        }
    }

    /// 期限が切れてから残しておく期間を設定する（B-492）
    #[inline]
    pub fn with_stale_retention(mut self, secs: u64) -> Self {
        self.stale_retention_secs = secs;
        self
    }

    /// 索引に残しておくエントリか（有効期限内か、期限切れでも stale として返せる期間の内）。以前は期限が切れたら
    /// 引いたときと掃除の周回で消していたので、期限切れの応答を返す stale-while-revalidate・stale-if-error は
    /// 一度も効かなかった（B-492）
    #[inline]
    pub fn is_retained(&self) -> bool {
        self.created_at.elapsed().as_secs()
            < self.max_age_secs.saturating_add(self.stale_retention_secs)
    }

    /// エントリが有効期限内かチェック
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.created_at.elapsed().as_secs() < self.max_age_secs
    }

    /// エントリの残りTTL（秒）を取得
    #[inline]
    pub fn remaining_ttl(&self) -> u64 {
        let elapsed = self.created_at.elapsed().as_secs();
        self.max_age_secs.saturating_sub(elapsed)
    }

    /// 期限切れ後の経過時間（秒）
    ///
    /// stale-while-revalidate や stale-if-error で使用
    pub fn stale_duration(&self) -> u64 {
        let elapsed = self.created_at.elapsed().as_secs();
        elapsed.saturating_sub(self.max_age_secs)
    }

    /// ストレージがメモリ内かどうか
    #[inline]
    pub fn is_memory(&self) -> bool {
        matches!(self.storage, CacheStorage::Memory(_))
    }

    /// メモリ内のボディを取得（`Bytes` は clone が O(1) のゼロコピー参照）
    #[inline]
    pub fn memory_body(&self) -> Option<&Bytes> {
        match &self.storage {
            CacheStorage::Memory(data) => Some(data),
            #[cfg(all(test, feature = "cache", target_os = "linux"))]
            CacheStorage::Disk(_) => None,
        }
    }

    /// ディスクに置いた本文（F-355 の第 1 段では Linux の試験のビルドだけにある）
    #[cfg(all(test, feature = "cache", target_os = "linux"))]
    #[inline]
    pub(crate) fn disk_body(&self) -> Option<&Arc<super::disk::DiskBody>> {
        match &self.storage {
            CacheStorage::Disk(body) => Some(body),
            CacheStorage::Memory(_) => None,
        }
    }

    /// 概算メモリ使用量を計算
    pub fn memory_usage(&self) -> usize {
        let mut size = std::mem::size_of::<Self>();

        // ヘッダーサイズ
        for (name, value) in self.headers.iter() {
            size += name.len() + value.len();
        }

        // ストレージサイズ（ディスクの本文は名前と同一性だけをメモリに持つ）
        match &self.storage {
            CacheStorage::Memory(data) => size += data.len(),
            #[cfg(all(test, feature = "cache", target_os = "linux"))]
            CacheStorage::Disk(_) => size += std::mem::size_of::<super::disk::DiskBody>(),
        }

        // オプショナルフィールド
        if let Some(s) = &self.etag {
            size += s.len();
        }
        if let Some(s) = &self.last_modified {
            size += s.len();
        }
        if let Some(s) = &self.content_type {
            size += s.len();
        }
        if let Some(s) = &self.content_encoding {
            size += s.len();
        }

        // Varyヘッダーサイズ
        if let Some(vary) = &self.vary_headers {
            for s in vary.iter() {
                size += s.len();
            }
        }

        size
    }

    /// Varyヘッダーリストを取得
    #[inline]
    pub fn vary_headers(&self) -> Option<&[Box<str>]> {
        self.vary_headers.as_deref()
    }
}

/// キャッシュストレージ
#[derive(Debug, Clone)]
pub enum CacheStorage {
    /// インメモリキャッシュ（小さいレスポンス用、bytes::Bytes で参照カウント共有・ゼロコピー配信）
    Memory(Bytes),
    /// ディスクの層に置いた本文（大きいレスポンス用。F-355。最後の参照が落ちると層のスレッドがファイルを消す）。
    /// 第 1 段では Linux の試験のビルドだけにある（第 2 段でデータプレーンへ配線するときに `cfg` を外す）
    #[cfg(all(test, feature = "cache", target_os = "linux"))]
    Disk(Arc<super::disk::DiskBody>),
}

impl CacheStorage {
    /// ストレージサイズを取得
    pub fn size(&self) -> u64 {
        match self {
            CacheStorage::Memory(data) => data.len() as u64,
            #[cfg(all(test, feature = "cache", target_os = "linux"))]
            CacheStorage::Disk(body) => body.len(),
        }
    }
}

/// キャッシュエントリビルダー
///
/// ビルダーパターンによる柔軟な`CacheEntry`の作成を提供します。
///
/// # 使用例
/// ```rust
/// let entry = CacheEntryBuilder::new(200)
///     .header(b"content-type", b"text/plain")
///     .body(b"Hello, World!".to_vec())
///     .max_age(3600)
///     .build_memory();
/// ```
///
/// # 注意
/// テストコードや将来の機能拡張で使用されることを想定しています。
// 単体テストのみで使用（キャッシュエントリ構築の公開 API）
#[cfg(test)]
pub struct CacheEntryBuilder {
    status_code: u16,
    headers: Vec<(Box<[u8]>, Box<[u8]>)>,
    body: Vec<u8>,
    max_age_secs: u64,
}
#[cfg(test)]
impl CacheEntryBuilder {
    /// 新しいビルダーを作成
    pub fn new(status_code: u16) -> Self {
        Self {
            status_code,
            headers: Vec::new(),
            body: Vec::new(),
            max_age_secs: 300, // デフォルト5分
        }
    }

    /// ヘッダーを追加
    pub fn header(mut self, name: &[u8], value: &[u8]) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// ボディを設定
    pub fn body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    /// TTLを設定
    pub fn max_age(mut self, secs: u64) -> Self {
        self.max_age_secs = secs;
        self
    }

    /// メモリストレージとしてビルド
    pub fn build_memory(self) -> CacheEntry {
        let storage = CacheStorage::Memory(self.body.into());
        CacheEntry::new(self.status_code, self.headers, storage, self.max_age_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_entry_validity() {
        let entry = CacheEntryBuilder::new(200)
            .max_age(60)
            .body(b"test".to_vec())
            .build_memory();

        assert!(entry.is_valid());
        assert!(entry.remaining_ttl() <= 60);
    }

    #[test]
    fn test_entry_with_headers() {
        let entry = CacheEntryBuilder::new(200)
            .header(b"content-type", b"application/json")
            .header(b"etag", b"\"abc123\"")
            .header(b"last-modified", b"Mon, 01 Jan 2024 00:00:00 GMT")
            .body(b"{}".to_vec())
            .build_memory();

        assert_eq!(entry.content_type.as_deref(), Some("application/json"));
        assert_eq!(entry.etag.as_deref(), Some("\"abc123\""));
        assert!(entry.last_modified.is_some());
    }

    #[test]
    fn test_storage_size() {
        let memory = CacheStorage::Memory(vec![1, 2, 3, 4, 5].into());
        assert_eq!(memory.size(), 5);
        // ディスクの本文の大きさは層の試験（`cache::disk`）が見る
    }

    #[test]
    fn test_memory_usage() {
        let entry = CacheEntryBuilder::new(200)
            .header(b"content-type", b"text/plain")
            .body(vec![0; 1000])
            .build_memory();

        let usage = entry.memory_usage();
        assert!(usage >= 1000); // ボディ + メタデータ
    }
}

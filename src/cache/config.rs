//! キャッシュ設定

#[cfg(feature = "cache")]
use glob;
use serde::Deserialize;
use std::path::PathBuf;

/// デフォルト値関数
fn default_max_memory_size() -> usize {
    100 * 1024 * 1024
} // 100MB
fn default_max_disk_size() -> usize {
    1024 * 1024 * 1024
} // 1GB
fn default_memory_threshold() -> usize {
    64 * 1024
} // 64KB
fn default_ttl() -> u64 {
    300
} // 5分
fn default_cacheable_methods() -> Vec<String> {
    vec!["GET".to_string(), "HEAD".to_string()]
}
fn default_cacheable_statuses() -> Vec<u16> {
    vec![200, 301, 302, 304]
}

/// キャッシュ設定
#[derive(Deserialize, Clone, Debug)]
pub struct CacheConfig {
    /// キャッシュを有効化
    ///
    /// デフォルト: false
    #[serde(default)]
    pub enabled: bool,

    /// このルートのストアのメモリの上限（バイト。応答・キー・索引の要素の概算）。同じ値のルートは 1 つのストアと
    /// 上限を分け合う（B-494）。上限は入れるときに守る（B-570）
    ///
    /// デフォルト: 100MB
    #[serde(default = "default_max_memory_size")]
    pub max_memory_size: usize,

    /// ディスクキャッシュパス
    ///
    /// まだ使わない（書いたルートは設定の読み込みで警告し、応答はメモリに置く。下の `max_disk_size`・`memory_threshold`・
    /// `use_async_io` も効かない。F-355）
    #[serde(default)]
    pub disk_path: Option<PathBuf>,

    /// ディスクキャッシュ最大サイズ（バイト）
    ///
    /// デフォルト: 1GB
    #[serde(default = "default_max_disk_size")]
    pub max_disk_size: usize,

    /// メモリキャッシュ閾値（バイト）
    ///
    /// これより大きいレスポンスはディスクへ保存
    ///
    /// デフォルト: 64KB
    #[serde(default = "default_memory_threshold")]
    pub memory_threshold: usize,

    /// デフォルトTTL（秒）
    ///
    /// Cache-Controlがない場合に使用
    ///
    /// デフォルト: 300秒（5分）
    #[serde(default = "default_ttl")]
    pub default_ttl_secs: u64,

    /// キャッシュ対象HTTPメソッド
    ///
    /// デフォルト: ["GET", "HEAD"]
    #[serde(default = "default_cacheable_methods")]
    pub methods: Vec<String>,

    /// キャッシュ対象ステータスコード
    ///
    /// デフォルト: [200, 301, 302, 304]
    #[serde(default = "default_cacheable_statuses")]
    pub cacheable_statuses: Vec<u16>,

    /// キャッシュ除外パスパターン（globパターン）
    ///
    /// 例: ["/api/user/*", "/api/session"]
    #[serde(default)]
    pub bypass_patterns: Vec<String>,

    /// Varyヘッダーを尊重するか
    ///
    /// trueの場合、Varyヘッダーに基づいて別々のキャッシュエントリを作成
    ///
    /// デフォルト: true
    #[serde(default = "default_true")]
    pub respect_vary: bool,

    /// ETag検証を有効化
    ///
    /// trueの場合、If-None-MatchによるETag検証を行う
    ///
    /// デフォルト: true
    #[serde(default = "default_true")]
    pub enable_etag: bool,

    /// stale-while-revalidateを有効化
    ///
    /// trueの場合、期限切れキャッシュを返しながらバックグラウンドで更新
    ///
    /// デフォルト: false
    #[serde(default)]
    pub stale_while_revalidate: bool,

    /// stale-if-errorを有効化
    ///
    /// trueの場合、バックエンドエラー時に期限切れキャッシュを返す
    ///
    /// デフォルト: false
    #[serde(default)]
    pub stale_if_error: bool,

    /// キャッシュキーにクエリパラメータを含めるか
    ///
    /// デフォルト: true
    #[serde(default = "default_true")]
    pub include_query: bool,

    /// キャッシュキーに含めるヘッダー
    ///
    /// 例: ["Authorization"]（ユーザーごとのキャッシュ）
    #[serde(default)]
    pub key_headers: Vec<String>,

    /// ディスクキャッシュで非同期I/Oを使用するかどうか（io_uring有効時のみ）
    ///
    /// - true: ランタイムの非同期ファイル I/O（offload）
    /// - false: 同期I/O（std::fs）
    ///
    /// デフォルト: true（パフォーマンス向上のため）
    ///
    /// 注意: Linux環境以外では自動的に同期I/Oにフォールバック
    #[serde(default = "default_use_async_io")]
    pub use_async_io: bool,

    /// キャッシュのキーに付けるルートの名前空間（設定ロード時に `build_backend` がルートの条件・
    /// アクションから決める。0 は付けない）。B-321: 全ルートで 1 つのキャッシュを共有するので、条件
    /// （source_ip・ヘッダ・クエリ）の違うルートの応答を別のルートの要求へ返していた（F23）
    #[serde(skip)]
    pub route_ns: u64,

    /// ルートの JWT を読むヘッダ（`authorization` 以外のとき。小文字。設定ロード時に `build_backend` が
    /// `[route.jwt] header` から決める）。B-390: `Authorization` と同じく、`key_headers` に無ければこのヘッダの
    /// 付いた要求でキャッシュを使わない（独自のヘッダで認証するルートで、利用者ごとの応答を別の利用者へ返していた）
    #[serde(skip)]
    pub credential_header: Option<Box<str>>,

    /// このルートが応答を保存するストア（設定ロード時に `build_backend` が `CacheConfig::resolve_store` で決める。
    /// キャッシュを有効にした Proxy のルートだけが持つ）。B-494: 同じ `max_memory_size` のルートは 1 つのストアと
    /// 上限を分け合う。要求の経路はルートの `Arc<CacheConfig>` から借りるだけで、ストアの `Arc` を複製しない
    #[serde(skip)]
    pub store: CacheStoreRef,

    /// `bypass_patterns` を設定ロード時に 1 回だけ組み立てた glob（`build_backend` が [`CacheConfig::resolve_bypass`] で
    /// 決める）。B-573: 以前は要求ごとに全パターンを組み立て直していた（解析とアロケーション）うえ、組み立てられない
    /// パターンを黙って無視していた
    #[cfg(feature = "cache")]
    #[serde(skip)]
    pub(super) bypass_globs: Vec<glob::Pattern>,
}

/// ルートのキャッシュのストアへの参照（[`CacheConfig::store`]）。
///
/// ストアは自分の上限（`StoreLimits`）だけを持ち、`CacheConfig` を持たない（ルートの設定とストアは循環しない）
#[derive(Clone, Default)]
pub struct CacheStoreRef(Option<std::sync::Arc<super::CacheManager>>);

impl CacheStoreRef {
    /// ストア（キャッシュの無いルートでは `None`）
    #[inline]
    pub fn get(&self) -> Option<&std::sync::Arc<super::CacheManager>> {
        self.0.as_ref()
    }
}

impl std::fmt::Debug for CacheStoreRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "CacheStoreRef(Some)"
        } else {
            "CacheStoreRef(None)"
        })
    }
}

/// use_async_ioのデフォルト値（true）
fn default_use_async_io() -> bool {
    true
}

fn default_true() -> bool {
    true
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_memory_size: default_max_memory_size(),
            disk_path: None,
            max_disk_size: default_max_disk_size(),
            memory_threshold: default_memory_threshold(),
            default_ttl_secs: default_ttl(),
            methods: default_cacheable_methods(),
            cacheable_statuses: default_cacheable_statuses(),
            bypass_patterns: Vec::new(),
            respect_vary: true,
            enable_etag: true,
            stale_while_revalidate: false,
            stale_if_error: false,
            include_query: true,
            key_headers: Vec::new(),
            use_async_io: default_use_async_io(),
            route_ns: 0,
            credential_header: None,
            store: CacheStoreRef::default(),
            #[cfg(feature = "cache")]
            bypass_globs: Vec::new(),
        }
    }
}

/// stale-while-revalidate（`stale_while_revalidate = true`）で期限切れの応答を返す期間（期限から。秒）
pub const STALE_WHILE_REVALIDATE_SECS: u64 = 60;
/// stale-if-error（`stale_if_error = true`）で期限切れの応答を返す期間（期限から。秒）
pub const STALE_IF_ERROR_SECS: u64 = 3600;

impl CacheConfig {
    /// `bypass_patterns` を組み立てる（設定ロードの `build_backend` から、キャッシュを有効にした Proxy のルートで
    /// `resolve_store` の前に呼ぶ。キャッシュを使わないルートは見ない）。組み立てられないパターンは設定の誤りにする（B-573。誤りのルートの名前は
    /// 呼び出し側が付ける）
    pub(crate) fn resolve_bypass(&mut self) -> std::io::Result<()> {
        #[cfg(feature = "cache")]
        if self.enabled {
            let mut globs = Vec::with_capacity(self.bypass_patterns.len());
            for pattern in &self.bypass_patterns {
                globs.push(glob::Pattern::new(pattern).map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("invalid cache bypass_patterns entry {pattern:?}: {e}"),
                    )
                })?);
            }
            self.bypass_globs = globs;
        }
        Ok(())
    }

    /// このルートのストアを決める（設定ロードの `build_backend` から、キャッシュを有効にした Proxy のルートで呼ぶ）。
    /// 同じ上限のストアが動いていればそれを使う（リロードで変えなかったルートのエントリを残す）。ディスクの層は
    /// 付けない（`disk_path` 等はまだ使わない。F-355）
    pub(crate) fn resolve_store(&mut self) {
        #[cfg(feature = "cache")]
        if self.enabled {
            self.store = CacheStoreRef(Some(super::manager::store_for(
                super::manager::StoreLimits {
                    max_memory_size: self.max_memory_size,
                },
            )));
        }
    }

    /// このルートで保存した応答を、期限が切れてから残しておく期間（秒）。stale-while-revalidate・stale-if-error で
    /// 返すため（B-492。どちらも無効なら 0 で、期限が切れたら消す）
    #[inline]
    pub fn stale_retention_secs(&self) -> u64 {
        if self.stale_if_error {
            STALE_IF_ERROR_SECS
        } else if self.stale_while_revalidate {
            STALE_WHILE_REVALIDATE_SECS
        } else {
            0
        }
    }

    /// メソッドがキャッシュ対象かチェック
    #[inline]
    pub fn is_cacheable_method(&self, method: &[u8]) -> bool {
        self.methods
            .iter()
            .any(|m| m.as_bytes().eq_ignore_ascii_case(method))
    }

    /// `Authorization`（とルートの JWT のヘッダ。B-390）の付いた要求でキャッシュを使わないか。`key_headers` に
    /// そのヘッダがあれば利用者ごとのキーになるので使う（RFC 9111 §3.5。F-236 の F7）
    ///
    /// `headers` は要求ヘッダの (名前, 値) の組（HTTP/1.1・HTTP/2・HTTP/3 で共有する。F-257）。
    #[inline]
    pub fn bypass_for_authorization<'h, I>(&self, headers: I) -> bool
    where
        I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
    {
        let keyed = |name: &str| {
            self.key_headers
                .iter()
                .any(|k| k.eq_ignore_ascii_case(name))
        };
        let has = |name: &[u8]| headers.clone().any(|(n, _)| n.eq_ignore_ascii_case(name));
        (has(b"authorization") && !keyed("authorization"))
            || self
                .credential_header
                .as_deref()
                .is_some_and(|h| has(h.as_bytes()) && !keyed(h))
    }

    /// ステータスコードがキャッシュ対象かチェック
    #[inline]
    pub fn is_cacheable_status(&self, status: u16) -> bool {
        self.cacheable_statuses.contains(&status)
    }

    /// パスがバイパスパターンにマッチするかチェック（パターンはパスだけに当て、クエリは見ない）
    pub fn should_bypass(&self, _path: &str) -> bool {
        #[cfg(feature = "cache")]
        {
            // B-428: キャッシュのキーはクエリの前のパス（と、`include_query` ならクエリ）で作るので、パターンも
            // クエリの前のパスに当てる。以前は要求の対象全体に当てていて、`/x?` は `/x` を除外するパターンに
            // 一致しないのに `/x` と同じキーで保存・応答された
            let path = _path.find('?').map_or(_path, |q| &_path[..q]);
            // 組み立て済みのパターンだけを見る（要求ごとの組み立ては無い。B-573）。組み立て忘れは試験で捕まえる
            debug_assert_eq!(
                self.bypass_globs.len(),
                self.bypass_patterns.len(),
                "bypass_patterns were not resolved"
            );
            if self.bypass_globs.iter().any(|g| g.matches(path)) {
                return true;
            }
        }
        false
    }

    /// ディスクキャッシュが使用可能かどうか
    #[inline]
    pub fn disk_available(&self) -> bool {
        self.disk_path.is_some()
    }

    /// レスポンスサイズに基づいてストレージを選択
    #[inline]
    pub fn select_storage(&self, size: usize) -> StorageType {
        if size <= self.memory_threshold {
            StorageType::Memory
        } else if self.disk_available() {
            StorageType::Disk
        } else {
            // ディスクが無い場合でもメモリに保存を試みる
            StorageType::Memory
        }
    }
}

/// ストレージタイプ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageType {
    Memory,
    Disk,
}

#[cfg(test)]
mod tests {
    use super::*;

    // B-390: ルートの JWT のヘッダも Authorization と同じく扱う（key_headers にあればキャッシュを使う）
    #[test]
    fn bypass_for_route_credential_header() {
        use bytes::Bytes;
        let h = |n: &'static str, v: &'static str| {
            (
                Bytes::from_static(n.as_bytes()),
                Bytes::from_static(v.as_bytes()),
            )
        };
        let bypass = |c: &CacheConfig, hs: &[(Bytes, Bytes)]| {
            c.bypass_for_authorization(crate::http_utils::header_pairs(hs))
        };
        let mut c = CacheConfig::default();
        assert!(bypass(&c, &[h("Authorization", "Bearer a")]));
        assert!(!bypass(&c, &[h("X-Access-Token", "a")]));
        c.credential_header = Some("x-access-token".into());
        assert!(bypass(&c, &[h("X-Access-Token", "a")]));
        assert!(bypass(&c, &[h("authorization", "Bearer a")]));
        assert!(!bypass(&c, &[h("accept", "*/*")]));
        c.key_headers = vec!["X-Access-Token".into()];
        assert!(!bypass(&c, &[h("x-access-token", "a")]));
        assert!(bypass(&c, &[h("authorization", "Bearer a")]));
    }

    /// 試験用: `bypass_patterns` を設定ロードと同じに組み立てた設定
    #[cfg(feature = "cache")]
    fn with_bypass(patterns: &[&str]) -> CacheConfig {
        let mut config = CacheConfig {
            enabled: true,
            bypass_patterns: patterns.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        config.resolve_bypass().unwrap();
        config
    }

    // B-573: 組み立てられないパターンは設定の誤りで、組み立て済みの設定は何も組み立て直さずに照合する
    #[test]
    #[cfg(feature = "cache")]
    fn invalid_bypass_pattern_is_a_load_error() {
        let mut config = CacheConfig {
            enabled: true,
            bypass_patterns: vec!["/ok/*".to_string(), "[z".to_string()],
            ..Default::default()
        };
        let e = config.resolve_bypass().unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        let msg = e.to_string();
        assert!(
            msg.contains("bypass_patterns")
                && msg.contains("\"[z\"")
                && msg.contains("Pattern syntax error"),
            "{msg}"
        );
        // 空・複数・クエリ付きも同じ照合
        let config = with_bypass(&[]);
        assert!(!config.should_bypass("/anything"));
        let config = with_bypass(&["/a/*", "/b"]);
        assert!(config.should_bypass("/a/x?q=1"));
        assert!(config.should_bypass("/b?"));
        assert!(!config.should_bypass("/c"));
    }

    #[test]
    fn test_default_config() {
        let config = CacheConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.max_memory_size, 100 * 1024 * 1024);
        assert!(config.is_cacheable_method(b"GET"));
        assert!(config.is_cacheable_method(b"get"));
        assert!(!config.is_cacheable_method(b"POST"));
        assert!(config.is_cacheable_status(200));
        assert!(!config.is_cacheable_status(201));
    }

    #[test]
    #[cfg(feature = "cache")]
    fn test_bypass_patterns() {
        let config = with_bypass(&["/api/user/*", "/api/session"]);

        assert!(config.should_bypass("/api/user/123"));
        assert!(config.should_bypass("/api/user/profile"));
        assert!(config.should_bypass("/api/session"));
        assert!(!config.should_bypass("/api/products"));
        // B-428: クエリは見ない（空のクエリ・付け足したクエリで除外を外れない）
        assert!(config.should_bypass("/api/session?"));
        assert!(config.should_bypass("/api/session?a=1"));
        assert!(config.should_bypass("/api/user/1?x=/y"));
        assert!(!config.should_bypass("/api/products?/api/session"));
    }

    #[test]
    fn test_select_storage() {
        let config = CacheConfig {
            memory_threshold: 1024,
            disk_path: Some(PathBuf::from("/tmp")),
            ..Default::default()
        };

        assert_eq!(config.select_storage(512), StorageType::Memory);
        assert_eq!(config.select_storage(1024), StorageType::Memory);
        assert_eq!(config.select_storage(2048), StorageType::Disk);
    }
}

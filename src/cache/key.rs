//! キャッシュキー

use std::hash::{Hash, Hasher};
use xxhash_rust::xxh3::xxh3_64_with_seed;

/// キャッシュのキーのハッシュのシード（プロセスごとの乱数。B-575）。
///
/// 固定シードだと、犠牲者のキー（ホスト・パス・クエリ）を知る者が、同じ 64 ビットのハッシュになる別の URL を手元で
/// 作れる。索引はハッシュごとに 1 件しか持たず、その URL を要求するたびに犠牲者のエントリが押し出されて、
/// 人気のエントリをキャッシュから外し続けられる（応答は取り違えない。`get` がキーを比べる）。
/// 保存と引き当ては同じプロセスの同じシードを使うので、スレッドや要求で値は変わらない。プロセスをまたぐと変わる
/// （キャッシュはメモリだけ。ディスクの層を使うとき〈F-355〉は、ファイル名をこのハッシュにせず、永続する別のキーか
/// 保存するシードから導く）。ルートの名前空間（`route_ns`）は設定から決まる値で、このシードに依らない
#[inline]
fn key_seed() -> u64 {
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        // `RandomState` の鍵は OS の乱数から作られる（`routing` のキャッシュのキーと同じ作り方）
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(0x6b65_795f_7365_6564);
        h.finish()
    })
}

/// キーのハッシュのシードを起動のスレッドで決める（ワーカーを起こす前に呼ぶ。最初の要求で決めない）
pub fn init_key_seed() {
    let _ = key_seed();
}

/// キャッシュ可能なHTTPメソッド
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheableMethod {
    Get,
    Head,
}

impl CacheableMethod {
    /// バイト列からパース
    // B-417: メソッドは大文字小文字を区別する（RFC 9110 §9.1）。`get` は上流へそのまま送られて GET とは別の応答に
    // なり得るので、GET のキーに保存しない
    pub fn from_bytes(method: &[u8]) -> Option<Self> {
        if method == b"GET" {
            Some(CacheableMethod::Get)
        } else if method == b"HEAD" {
            Some(CacheableMethod::Head)
        } else {
            None
        }
    }

    /// 文字列として取得
    pub fn as_str(&self) -> &'static str {
        match self {
            CacheableMethod::Get => "GET",
            CacheableMethod::Head => "HEAD",
        }
    }
}

/// キャッシュキー
///
/// リクエストを一意に識別するためのキー構造体。
/// ハッシュ計算に最適化されています。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheKey {
    /// HTTPメソッド
    method: CacheableMethod,
    /// ホスト名
    host: Box<str>,
    /// リクエストパス（クエリパラメータ含む場合あり）
    path: Box<str>,
    /// Varyヘッダーに基づく追加キー
    vary_key: Option<Box<str>>,
    /// 事前計算されたハッシュ値
    hash: u64,
}

impl CacheKey {
    /// 新しいキャッシュキーを作成
    pub fn new(method: CacheableMethod, host: &str, path: &str, vary_key: Option<&str>) -> Self {
        let hash = Self::compute_hash(method, host, path, vary_key, key_seed());

        Self {
            method,
            host: host.into(),
            path: path.into(),
            vary_key: vary_key.map(Into::into),
            hash,
        }
    }

    /// リクエスト情報からキャッシュキーを生成
    ///
    /// # Arguments
    ///
    /// * `method` - HTTPメソッド
    /// * `host` - Hostヘッダー
    /// * `path` - リクエストパス
    /// * `query` - クエリパラメータ（include_queryがtrueの場合に使用）
    /// * `include_query` - クエリパラメータを含めるか
    /// * `vary_headers` - Varyヘッダーに基づく追加キー値
    /// * `route_ns` - ルートの名前空間（`CacheConfig::route_ns`。0 なら付けない）
    pub fn from_request(
        method: &[u8],
        host: &str,
        path: &str,
        query: Option<&str>,
        include_query: bool,
        vary_headers: Option<&[(&str, &str)]>,
        route_ns: u64,
    ) -> Option<Self> {
        let method = CacheableMethod::from_bytes(method)?;

        // パスとクエリを結合
        let full_path = if include_query {
            match query {
                Some(q) if !q.is_empty() => format!("{}?{}", path, q),
                _ => path.to_string(),
            }
        } else {
            path.to_string()
        };

        // Varyキーを生成。
        // B-321: ルートの名前空間を付ける（条件の違うルートの応答を別のルートの要求へ返さない。F23）。
        // ヘッダは名前と値を長さ付きで書く（値に `;name:value` を入れて別の組み合わせのキーを作れた。F41）
        let mut vary_key = String::new();
        if route_ns != 0 {
            use std::fmt::Write as _;
            let _ = write!(vary_key, "route={:016x}", route_ns);
        }
        if let Some(headers) = vary_headers {
            let mut parts: Vec<String> = headers
                .iter()
                .map(|(name, value)| {
                    format!(
                        "{}:{}:{}:{}",
                        name.len(),
                        name.to_lowercase(),
                        value.len(),
                        value
                    )
                })
                .collect();
            parts.sort();
            if !vary_key.is_empty() {
                vary_key.push('|');
            }
            vary_key.push_str(&parts.join(";"));
        }
        let vary_key = (!vary_key.is_empty()).then_some(vary_key);

        Some(Self::new(method, host, &full_path, vary_key.as_deref()))
    }

    /// ハッシュ値を計算
    fn compute_hash(
        method: CacheableMethod,
        host: &str,
        path: &str,
        vary_key: Option<&str>,
        seed: u64,
    ) -> u64 {
        let mut data = Vec::with_capacity(host.len() + path.len() + 32);

        // メソッドを追加
        data.extend_from_slice(method.as_str().as_bytes());
        data.push(b'\x00');

        // ホストを追加
        data.extend_from_slice(host.as_bytes());
        data.push(b'\x00');

        // パスを追加
        data.extend_from_slice(path.as_bytes());

        // Varyキーを追加
        if let Some(vary) = vary_key {
            data.push(b'\x00');
            data.extend_from_slice(vary.as_bytes());
        }

        xxh3_64_with_seed(&data, seed)
    }

    /// メソッドを取得
    #[inline]
    pub fn method(&self) -> CacheableMethod {
        self.method
    }

    /// ホスト名を取得
    #[inline]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// パスを取得
    #[inline]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Varyキーを取得
    #[inline]
    pub fn vary_key(&self) -> Option<&str> {
        self.vary_key.as_deref()
    }

    /// ハッシュ値を取得
    #[inline]
    pub fn hash_value(&self) -> u64 {
        self.hash
    }

    /// キーの文字列がヒープで使うバイト数（ストアの使用量に数える。B-570）
    #[inline]
    pub fn heap_size(&self) -> usize {
        self.host.len() + self.path.len() + self.vary_key.as_deref().map_or(0, str::len)
    }

    /// ディスクキャッシュ用のファイルパス部分を生成
    pub fn to_path_components(&self) -> (String, String, String) {
        let dir1 = format!("{:02x}", (self.hash >> 56) as u8);
        let dir2 = format!("{:02x}", (self.hash >> 48) as u8);
        let filename = format!("{:016x}.cache", self.hash);
        (dir1, dir2, filename)
    }
}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // 事前計算されたハッシュ値を使用
        state.write_u64(self.hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cache_key_creation() {
        let key = CacheKey::new(CacheableMethod::Get, "example.com", "/api/users", None);

        assert_eq!(key.method(), CacheableMethod::Get);
        assert_eq!(key.host(), "example.com");
        assert_eq!(key.path(), "/api/users");
        assert!(key.vary_key().is_none());
    }

    #[test]
    fn test_cache_key_from_request() {
        let key = CacheKey::from_request(
            b"GET",
            "example.com",
            "/api/users",
            Some("page=1&limit=10"),
            true,
            None,
            0,
        )
        .unwrap();

        assert_eq!(key.path(), "/api/users?page=1&limit=10");
    }

    #[test]
    fn test_cache_key_from_request_without_query() {
        let key = CacheKey::from_request(
            b"GET",
            "example.com",
            "/api/users",
            Some("page=1"),
            false, // クエリを含めない
            None,
            0,
        )
        .unwrap();

        assert_eq!(key.path(), "/api/users");
    }

    #[test]
    fn test_cache_key_with_vary() {
        let vary_headers = vec![("accept-encoding", "gzip"), ("accept-language", "en-US")];

        let key = CacheKey::from_request(
            b"GET",
            "example.com",
            "/api/data",
            None,
            true,
            Some(&vary_headers),
            0,
        )
        .unwrap();

        let vary_key = key.vary_key().unwrap();
        assert!(vary_key.contains("accept-encoding:4:gzip"));
        assert!(vary_key.contains("accept-language:5:en-US"));
    }

    /// B-321: 値に区切りを入れても別のヘッダの組み合わせのキーにならない。ルートが違えばキーも違う
    #[test]
    fn test_cache_key_vary_is_injective_and_route_scoped() {
        let key = |h: &[(&str, &str)], ns: u64| {
            CacheKey::from_request(b"GET", "h", "/", None, true, Some(h), ns).unwrap()
        };
        let forged = key(&[("x-a", "1;x-b:2")], 0);
        let real = key(&[("x-a", "1"), ("x-b", "2")], 0);
        assert_ne!(forged, real);
        assert_ne!(forged.hash_value(), real.hash_value());
        assert_ne!(key(&[("x-a", "1")], 1), key(&[("x-a", "1")], 2));
        assert_eq!(key(&[("x-a", "1")], 7), key(&[("x-a", "1")], 7));
    }

    #[test]
    fn test_cache_key_hash_consistency() {
        let key1 = CacheKey::new(CacheableMethod::Get, "example.com", "/api/users", None);

        let key2 = CacheKey::new(CacheableMethod::Get, "example.com", "/api/users", None);

        assert_eq!(key1.hash_value(), key2.hash_value());
    }

    // B-575: シードが違えば（= プロセスが違えば）同じキーでもハッシュが違う。同じシードなら同じ
    #[test]
    fn hash_depends_on_the_seed() {
        let h = |seed| {
            CacheKey::compute_hash(
                CacheableMethod::Get,
                "example.com",
                "/api/users",
                None,
                seed,
            )
        };
        assert_eq!(h(1), h(1));
        assert_ne!(h(1), h(2));
        // キーが作るハッシュはプロセスのシードで計算したもの
        let key = CacheKey::new(CacheableMethod::Get, "example.com", "/api/users", None);
        assert_eq!(key.hash_value(), h(key_seed()));
        init_key_seed();
        assert_eq!(key.hash_value(), h(key_seed()));
    }

    #[test]
    fn test_cache_key_hash_difference() {
        let key1 = CacheKey::new(CacheableMethod::Get, "example.com", "/api/users", None);

        let key2 = CacheKey::new(CacheableMethod::Get, "example.com", "/api/products", None);

        assert_ne!(key1.hash_value(), key2.hash_value());
    }

    #[test]
    fn test_path_components() {
        let key = CacheKey::new(CacheableMethod::Get, "example.com", "/api/users", None);

        let (dir1, dir2, filename) = key.to_path_components();
        assert_eq!(dir1.len(), 2);
        assert_eq!(dir2.len(), 2);
        assert!(filename.ends_with(".cache"));
    }

    #[test]
    fn test_invalid_method() {
        let key = CacheKey::from_request(b"POST", "example.com", "/api/users", None, true, None, 0);

        assert!(key.is_none());
    }

    // B-417: メソッドは大文字小文字を区別する（`get` は上流へそのまま送られるので GET のキーに保存しない）
    #[test]
    fn method_is_case_sensitive() {
        for m in [&b"get"[..], b"Get", b"head", b"hEAD"] {
            assert!(CacheableMethod::from_bytes(m).is_none());
            assert!(CacheKey::from_request(m, "example.com", "/", None, true, None, 0).is_none());
        }
        assert_eq!(
            CacheableMethod::from_bytes(b"GET"),
            Some(CacheableMethod::Get)
        );
        assert_eq!(
            CacheableMethod::from_bytes(b"HEAD"),
            Some(CacheableMethod::Head)
        );
    }
}

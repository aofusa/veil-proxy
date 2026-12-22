//! kTLS の設定情報・IP 制限（CIDR）・WebSocket のポーリング設定
//!
//! F-233 で `src/config.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// kTLS設定情報
// ====================
//
// kTLSはrustls + ktls2経由でサポートされています。
// `cargo build --features ktls` でビルドしてください。
//

/// kTLS設定情報
#[derive(Clone, Debug, Default)]
pub struct KtlsConfig {
    /// kTLSを有効化するかどうか
    pub enabled: bool,
    /// TLS TX（送信）のkTLSを有効化
    pub enable_tx: bool,
    /// TLS RX（受信）のkTLSを有効化
    pub enable_rx: bool,
    /// kTLS有効化失敗時にrustlsへフォールバックするかどうか
    /// false: kTLS必須（失敗時は接続拒否）
    /// true: kTLS失敗時はrustlsで継続（デフォルト）
    pub fallback_enabled: bool,
    /// TCP_CORKを使用するかどうか
    /// kTLS設定中のパケット結合最適化を有効化
    pub tcp_cork_enabled: bool,
}
/// セキュリティ設定のデフォルト値関数
pub(super) fn default_max_body_size() -> usize {
    MAX_BODY_SIZE
}
pub(super) fn default_max_header_size() -> usize {
    MAX_HEADER_SIZE
}
pub(super) fn default_client_body_timeout() -> u64 {
    30
}
pub(super) fn default_backend_connect_timeout() -> u64 {
    10
}
pub(super) fn default_max_idle_connections() -> usize {
    BACKEND_POOL_MAX_IDLE_PER_HOST
}
pub(super) fn default_idle_connection_timeout() -> u64 {
    BACKEND_POOL_IDLE_TIMEOUT_SECS
}

// WebSocket ポーリング設定のデフォルト値
pub(super) fn default_websocket_poll_timeout_ms() -> u64 {
    1
}
pub(super) fn default_websocket_poll_max_timeout_ms() -> u64 {
    100
}
pub(super) fn default_websocket_backoff_multiplier() -> f64 {
    2.0
}
// ====================
// IP制限機能（CIDR対応）
// ====================
//
// allowed_ips と denied_ips でルートごとのIP制限を設定できます。
// CIDR記法（例: "192.168.1.0/24"）と単一IP（例: "10.0.0.1"）の両方をサポート。
//
// 評価順序: deny → allow（denyが優先）
// - denied_ips にマッチ → 拒否
// - allowed_ips が空 → 許可
// - allowed_ips にマッチ → 許可
// - それ以外 → 拒否
// ====================

/// CIDR範囲を表す構造体
#[derive(Clone, Debug)]
pub struct CidrRange {
    /// ネットワークアドレス（IPv4は32ビット、IPv6は128ビット）
    pub network: u128,
    /// プレフィックス長
    pub prefix_len: u8,
    /// IPv6かどうか
    pub is_ipv6: bool,
}

impl CidrRange {
    /// どのクライアントにも合わない範囲（`::/128`。送信元が未指定アドレスの接続は無い。B-322）
    pub const DENY_ALL: CidrRange = CidrRange {
        network: 0,
        prefix_len: 128,
        is_ipv6: true,
    };

    /// 設定の IP・CIDR の一覧の項目 1 つを読む。検査と適用はどちらもこれを使う（前後の空白は許す）。検査を通った
    /// 項目が、適用で黙って落ちないようにする
    // B-781: 以前は検査だけが空白を落としていて、`blocked_ips` の空白の付いた項目は通るのに遮断しなかった
    pub fn parse_entry(s: &str) -> Option<Self> {
        Self::parse(s.trim())
    }

    /// CIDR文字列をパース（例: "192.168.1.0/24" または "10.0.0.1"）
    ///
    /// 読み手で解釈が割れる書き方は読まない: IPv4 は std の [`std::net::Ipv4Addr`] の解析（10 進の 4 組。先頭の 0・
    /// 符号は誤り）、接頭辞の長さは ASCII の数字だけ（先頭の 0 なし）でアドレスの長さ以下。前後の空白も誤り
    /// （設定の項目は [`CidrRange::parse_entry`] で読む）。
    // B-781: 以前は `010.1.2.3` を 10 進、`+10.0.0.1` を `10.0.0.1`、`/255` を「接頭辞なし」として読んでいた。
    // 先頭の 0 は 8 進と読む実装があるので、黙って 1 つの読み方にそろえず、設定の誤りにする
    pub fn parse(s: &str) -> Option<Self> {
        let (ip_str, prefix) = match s.split_once('/') {
            Some((ip, prefix)) => (ip, Some(Self::parse_prefix_len(prefix)?)),
            // プレフィックスなし = 単一IP
            None => (s, None),
        };

        // IPv4をパース
        if let Ok(ipv4) = ip_str.parse::<std::net::Ipv4Addr>() {
            let prefix = prefix.unwrap_or(32);
            if prefix > 32 {
                return None;
            }
            // IPv4を128ビットの上位に配置（IPv6-mapped形式ではなく単純に格納）
            let network = u128::from(u32::from(ipv4)) & Self::mask_v4(prefix);
            return Some(CidrRange {
                network,
                prefix_len: prefix,
                is_ipv6: false,
            });
        }

        // IPv6をパース
        // std の解析だけを使う（正しい表記はすべて読める）。以前は失敗したら簡易の解析へ回し、区切りの多すぎる
        // 表記（`1:2:3:4:5:6:7::8:9`）で `8 - 左 - 右` が桁あふれしていた（デバッグビルドは panic、リリースは
        // でたらめな範囲として読んだ）
        if let Some(ipv6) = ip_str.parse::<std::net::Ipv6Addr>().ok().map(u128::from) {
            let prefix = prefix.unwrap_or(128);
            if prefix > 128 {
                return None;
            }
            // IPv4 射影の範囲（::ffff:0:0/96 より細かいもの）は IPv4 の範囲として持つ（照合側が IPv4 に直すため）
            if prefix >= 96 && (ipv6 >> 32) == 0xffff {
                let v4_prefix = prefix - 96;
                return Some(CidrRange {
                    network: (ipv6 & 0xffff_ffff) & Self::mask_v4(v4_prefix),
                    prefix_len: v4_prefix,
                    is_ipv6: false,
                });
            }
            let network = ipv6 & Self::mask_v6(prefix);
            return Some(CidrRange {
                network,
                prefix_len: prefix,
                is_ipv6: true,
            });
        }

        None
    }

    /// 接頭辞の長さ（`/` の後ろ）: ASCII の数字だけ・1〜3 桁・先頭の 0 なし（`0` そのものは可）。アドレスの長さとの
    /// 比較は呼び出し側
    fn parse_prefix_len(s: &str) -> Option<u8> {
        let digits = s.as_bytes();
        if !(1..=3).contains(&digits.len())
            || !digits.iter().all(u8::is_ascii_digit)
            || (digits.len() > 1 && digits[0] == b'0')
        {
            return None;
        }
        s.parse().ok()
    }

    /// IPv4用のネットマスクを生成
    #[inline]
    fn mask_v4(prefix: u8) -> u128 {
        if prefix == 0 {
            0
        } else if prefix >= 32 {
            0xFFFF_FFFF
        } else {
            ((1u128 << prefix) - 1) << (32 - prefix)
        }
    }

    /// IPv6用のネットマスクを生成
    #[inline]
    fn mask_v6(prefix: u8) -> u128 {
        if prefix == 0 {
            0
        } else if prefix >= 128 {
            u128::MAX
        } else {
            ((1u128 << prefix) - 1) << (128 - prefix)
        }
    }

    /// IPアドレスがこのCIDR範囲に含まれるかチェック
    pub fn contains(&self, ip: &str) -> bool {
        // IpAddr を経由して、IPv4 射影の IPv6（::ffff:a.b.c.d）を IPv4 として見る（F-236 の F8）。アドレスとして
        // 読めない文字列は含まない（以前は簡易の解析へ回し、区切りの多すぎる IPv6 で桁あふれしていた）
        ip.parse::<std::net::IpAddr>()
            .is_ok_and(|addr| self.contains_addr(addr))
    }

    /// `IpAddr` がこの CIDR 範囲に含まれるか（文字列を経由しないゼロアロケーション版）。
    ///
    /// accept ホットパスでの IP ブロックリスト判定に用いる（F-35）。`to_string()` を
    /// 介さないため接続ごとのヒープ確保が発生しない。
    #[inline]
    pub fn contains_addr(&self, ip: std::net::IpAddr) -> bool {
        // IPv4 射影の IPv6（デュアルスタックのソケットで受けた IPv4 のクライアント）は IPv4 として比べる。
        // そのままだと `10.0.0.0/8` の拒否を `::ffff:10.0.0.1` で素通りできた（F-236 の F8）
        match ip.to_canonical() {
            std::net::IpAddr::V4(v4) => {
                if self.is_ipv6 {
                    return false;
                }
                let addr = u32::from(v4) as u128;
                (addr & Self::mask_v4(self.prefix_len)) == self.network
            }
            std::net::IpAddr::V6(v6) => {
                if !self.is_ipv6 {
                    return false;
                }
                let addr = u128::from(v6);
                (addr & Self::mask_v6(self.prefix_len)) == self.network
            }
        }
    }
}

/// 一覧の全部の項目を読む。読めない項目が 1 つでもあれば誤り（黙って落とすと、遮断や制限が外れる）。
/// 誤りの文には何番目の項目か（1 始まり）だけを入れ、値は写さない
// B-801: 設定の値は誤りの文に出さない
pub(super) fn parse_ip_list(what: &str, list: &[String]) -> io::Result<Vec<CidrRange>> {
    list.iter()
        .enumerate()
        .map(|(i, s)| CidrRange::parse_entry(s).ok_or_else(|| invalid_ip_entry(what, i)))
        .collect()
}

/// 検査を通った一覧の項目を、文字列のまま持って別の読み手が解析する一覧（`conditions.source_ip`）向けの表記に
/// そろえる。[`CidrRange::parse_entry`] が読んだ範囲そのものを、標準の表記で書き直す（`/` の有無は保つので、
/// ルーターの完全一致の表と範囲の表の使い分けは変わらない）
// B-781: ルーターの照合は `IpAddr` の解析で読むので、IPv4 射影の CIDR の項目が、検査を通るのに一致しなかった。
// 照合の側は変えず、設定の読み込みで表記をそろえる（前後の空白・射影の範囲・ホストのビットの丸め）
pub(super) fn normalize_ip_list(what: &str, list: &mut [String]) -> io::Result<()> {
    for (i, entry) in list.iter_mut().enumerate() {
        let range = CidrRange::parse_entry(entry).ok_or_else(|| invalid_ip_entry(what, i))?;
        let network = if range.is_ipv6 {
            std::net::IpAddr::V6(std::net::Ipv6Addr::from(range.network))
        } else {
            // IPv4 の範囲は下位 32 ビットに持つ
            std::net::IpAddr::V4(std::net::Ipv4Addr::from(range.network as u32))
        };
        *entry = if entry.contains('/') {
            format!("{network}/{}", range.prefix_len)
        } else {
            network.to_string()
        };
    }
    Ok(())
}

fn invalid_ip_entry(what: &str, index: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{what}: invalid IP address or CIDR range at entry {} \
             (plain decimal octets and prefix length; no leading zeros or signs)",
            index + 1
        ),
    )
}

/// `[security] blocked_ips` の照合に使う形。IPv4・IPv6 を分け、両端を含む範囲を始まりの順に並べて、重なりと
/// 隣り合いをまとめてある（適用の時に作る。照合は二分探索で、確保しない）
// B-780: 以前は一覧を先頭から全部調べていて、受理ごと・UDP の新しいセッションごとの命令数が件数に比例した
#[derive(Debug)]
pub struct BlockedIps {
    /// 1 件も無い（照合を分岐 1 つで抜ける）
    empty: bool,
    v4: Box<[(u32, u32)]>,
    v6: Box<[(u128, u128)]>,
}

impl BlockedIps {
    /// 読んだ範囲の並びから作る（起動・リロードの時。要求の経路では呼ばない）
    pub fn from_ranges(ranges: &[CidrRange]) -> Self {
        let v6_len = ranges.iter().filter(|r| r.is_ipv6).count();
        let mut v4 = Vec::with_capacity(ranges.len() - v6_len);
        let mut v6 = Vec::with_capacity(v6_len);
        for r in ranges {
            if r.is_ipv6 {
                v6.push((r.network, r.network | !CidrRange::mask_v6(r.prefix_len)));
            } else {
                // IPv4 の範囲は下位 32 ビットに持つ
                let start = r.network as u32;
                v4.push((start, start | !(CidrRange::mask_v4(r.prefix_len) as u32)));
            }
        }
        Self {
            empty: ranges.is_empty(),
            v4: merge_ranges(v4, |end| end.saturating_add(1)),
            v6: merge_ranges(v6, |end| end.saturating_add(1)),
        }
    }

    /// `ip` がどれかの範囲に入るか。IPv4 射影の IPv6 は IPv4 として比べる（[`CidrRange::contains_addr`] と同じ）
    #[inline]
    pub fn contains(&self, ip: std::net::IpAddr) -> bool {
        if self.empty {
            return false;
        }
        match ip.to_canonical() {
            std::net::IpAddr::V4(v4) => in_ranges(&self.v4, u32::from(v4)),
            std::net::IpAddr::V6(v6) => in_ranges(&self.v6, u128::from(v6)),
        }
    }
}

/// 始まりの順に並べ、重なる・隣り合う範囲をまとめる。`next` は終わりの次の値（最大値はそのまま）
fn merge_ranges<T: Ord + Copy>(mut ranges: Vec<(T, T)>, next: fn(T) -> T) -> Box<[(T, T)]> {
    ranges.sort_unstable();
    ranges.dedup_by(|range, kept| {
        let joins = range.0 <= next(kept.1);
        if joins {
            kept.1 = kept.1.max(range.1);
        }
        joins
    });
    ranges.into_boxed_slice()
}

/// まとめた並び（[`merge_ranges`]）に `x` が入るか: 始まりが `x` 以下の最後の範囲の終わりと比べる
#[inline]
fn in_ranges<T: Ord + Copy>(ranges: &[(T, T)], x: T) -> bool {
    let after = ranges.partition_point(|&(start, _)| start <= x);
    // `after` が 0 のときは `usize::MAX` になり、`get` が `None` を返す
    ranges
        .get(after.wrapping_sub(1))
        .is_some_and(|&(_, end)| x <= end)
}

/// `[prometheus]`・`[admin]` の `allowed_ips`。項目は読み込みの時に範囲の並び（[`BlockedIps`] と同じ形）にして持ち、
/// 要求ごとには解析しない。読めない項目は `validate_config` が設定の誤りにする（ここでは範囲に入れない = 許可しない）。
/// 射影の項目（`::ffff:a.b.c.d`・`/96` 以上の射影の CIDR）は IPv4 の範囲として持つので、IPv4 のリスナー・UDS の接続元にも当たる
/// （以前は IPv6 と IPv4 の不一致で当たらなかった）
// B-822: 以前は検査が無く、要求ごとに項目を解析して、読めない項目を黙って捨てていた。接続元を `to_canonical` しないので、
// 二重スタックのリスナーでは IPv4 の項目が `::ffff:a.b.c.d` の接続元に当たらなかった
#[derive(Deserialize, Clone)]
#[serde(from = "Vec<String>")]
pub struct AllowedIps {
    /// 設定に書いたとおりの項目（ログ・管理 API の `/config` の表示と、検査に使う）
    entries: Vec<String>,
    set: Arc<BlockedIps>,
}

impl AllowedIps {
    /// 設定に書いたとおりの項目
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// 一覧が空か
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 接続元が許可されるか（確保しない）。空の一覧は loopback（UDS のリスナーの接続を含む）だけ（B-231）。
    /// IPv4 射影の IPv6 の接続元は IPv4 として比べる
    pub fn allows(&self, client_ip: &str) -> bool {
        if self.entries.is_empty() {
            return super::prometheus::is_loopback_ip(client_ip);
        }
        client_ip
            .parse::<std::net::IpAddr>()
            .is_ok_and(|addr| self.set.contains(addr))
    }
}

impl From<Vec<String>> for AllowedIps {
    fn from(entries: Vec<String>) -> Self {
        let ranges: Vec<CidrRange> = entries
            .iter()
            .filter_map(|s| CidrRange::parse_entry(s))
            .collect();
        Self {
            set: Arc::new(BlockedIps::from_ranges(&ranges)),
            entries,
        }
    }
}

impl Default for AllowedIps {
    fn default() -> Self {
        Self::from(Vec::new())
    }
}

impl std::fmt::Debug for AllowedIps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.entries.fmt(f)
    }
}

/// IPフィルター（許可/拒否リスト）
#[derive(Clone, Debug, Default)]
pub struct IpFilter {
    /// 許可するIP/CIDR範囲（空 = すべて許可）
    pub allowed: Vec<CidrRange>,
    /// 拒否するIP/CIDR範囲
    pub denied: Vec<CidrRange>,
}

impl IpFilter {
    /// 文字列リストからIpFilterを構築
    ///
    /// 読めない項目は閉じる側へ倒す: `denied_ips` に 1 つでもある、または `allowed_ips` の全部が読めないときは、
    /// どの接続元も拒否する（`allowed_ips` の一部が読めないときは、読めた範囲だけを許可する）
    pub fn from_lists(allowed_ips: &[String], denied_ips: &[String]) -> Self {
        let allowed: Vec<CidrRange> = allowed_ips
            .iter()
            .filter_map(|s| CidrRange::parse_entry(s))
            .collect();

        let denied: Vec<CidrRange> = denied_ips
            .iter()
            .filter_map(|s| CidrRange::parse_entry(s))
            .collect();

        // B-322: 許可リストを書いたのに 1 つも読めなければ全部拒否する（空＝全許可に倒さない。設定の検査が
        // 先に断るので、ここは検査を通らない経路の安全網。F46）。B-781: 拒否リストは 1 つでも読めなければ全部拒否する
        // （黙って落とすと、拒否したい接続元が通る）
        if denied.len() != denied_ips.len() || (allowed.is_empty() && !allowed_ips.is_empty()) {
            return Self {
                allowed: vec![CidrRange::DENY_ALL],
                denied,
            };
        }
        Self { allowed, denied }
    }

    /// IPアドレスが許可されているかチェック
    /// 評価順序: deny → allow（denyが優先）
    ///
    /// アドレスとして読めない文字列は、どの範囲にも含まれない（拒否リストには当たらず、許可リストがあれば拒否。
    /// [`CidrRange::contains`] と同じ）。F-337: 文字列は 1 回だけ読む（以前は範囲ごとに読み直していた）
    pub fn is_allowed(&self, ip: &str) -> bool {
        match ip.parse::<std::net::IpAddr>() {
            Ok(addr) => self.is_allowed_addr(addr),
            Err(_) => self.allowed.is_empty(),
        }
    }

    /// [`IpFilter::is_allowed`] の `IpAddr` 版（評価順序は同じ。確保も文字列の解析もしない）
    pub fn is_allowed_addr(&self, ip: std::net::IpAddr) -> bool {
        // denyリストにマッチしたら拒否
        if self.denied.iter().any(|cidr| cidr.contains_addr(ip)) {
            return false;
        }

        // allowリストが空なら許可。allowリストにマッチしたら許可。どちらにもマッチしない場合は拒否
        self.allowed.is_empty() || self.allowed.iter().any(|cidr| cidr.contains_addr(ip))
    }

    /// フィルターが設定されているか（空でないか）
    pub fn is_configured(&self) -> bool {
        !self.allowed.is_empty() || !self.denied.is_empty()
    }
}

// ====================
// WebSocket ポーリング設定
// ====================

/// WebSocketポーリングモード
///
/// - `Fixed`: 固定タイムアウト（低レイテンシ優先）
/// - `Adaptive`: バックオフ方式による動的調整（CPU効率優先）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WebSocketPollMode {
    /// 固定タイムアウト - 常に同じタイムアウト値を使用
    /// 低レイテンシが最優先の場合（リアルタイムゲームなど）に推奨
    Fixed,
    /// バックオフ方式 - アクティブ時は短く、アイドル時は長くなる
    /// CPU効率とレイテンシのバランスを取る場合（チャットなど）に推奨
    #[default]
    Adaptive,
}

impl<'de> serde::Deserialize<'de> for WebSocketPollMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.to_lowercase().as_str() {
            "fixed" => Ok(WebSocketPollMode::Fixed),
            "adaptive" => Ok(WebSocketPollMode::Adaptive),
            _ => Err(serde::de::Error::custom(
                "unknown websocket_poll_mode, expected 'fixed' or 'adaptive'",
            )),
        }
    }
}

/// WebSocketポーリング設定
///
/// この設定は、WebSocket双方向転送時のポーリング動作を制御します。
///
/// ## モード
///
/// - **Fixed**: 常に `initial_timeout_ms` でポーリング
/// - **Adaptive**: データ転送時は `initial_timeout_ms` を使用し、
///   アイドル時は `max_timeout_ms` まで徐々に延長
///
/// ## 設定例
///
/// ```toml
/// # リアルタイムゲーム（低レイテンシ最優先）
/// websocket_poll_mode = "fixed"
/// websocket_poll_timeout_ms = 1
///
/// # チャットアプリ（バランス重視）
/// websocket_poll_mode = "adaptive"
/// websocket_poll_timeout_ms = 1
/// websocket_poll_max_timeout_ms = 50
/// ```
#[derive(Clone, Debug)]
pub struct WebSocketPollConfig {
    /// ポーリングモード
    pub mode: WebSocketPollMode,
    /// 初期タイムアウト（ミリ秒）
    /// Fixedモード: この値を固定で使用
    /// Adaptiveモード: この値から開始
    pub initial_timeout_ms: u64,
    /// 最大タイムアウト（ミリ秒）- Adaptiveモードでのみ使用
    /// タイムアウトはこの値を超えて延長されない
    pub max_timeout_ms: u64,
    /// バックオフ倍率 - Adaptiveモードでのみ使用
    /// タイムアウト発生時に現在値に掛ける倍率
    pub backoff_multiplier: f64,
    /// どちらの向きにもデータが流れない時間の上限（`None` は無制限。F-282）
    pub idle_timeout: Option<std::time::Duration>,
}

impl Default for WebSocketPollConfig {
    fn default() -> Self {
        Self {
            mode: WebSocketPollMode::Adaptive,
            initial_timeout_ms: default_websocket_poll_timeout_ms(),
            max_timeout_ms: default_websocket_poll_max_timeout_ms(),
            backoff_multiplier: default_websocket_backoff_multiplier(),
            idle_timeout: None,
        }
    }
}

/// ルートごとのセキュリティ設定
/// ルートごとのセキュリティ設定
#[derive(Deserialize, Clone, Debug)]
pub struct SecurityConfig {
    /// リクエストボディ最大サイズ（バイト）
    #[serde(default = "default_max_body_size")]
    pub max_request_body_size: usize,

    /// Chunked転送時の累積最大サイズ（バイト）
    #[serde(default = "default_max_body_size")]
    pub max_chunked_body_size: usize,

    /// 使わない（B-274）。ヘッダを受け取るまではルートが決まらないので、ルートの設定にできない。
    /// 書かれていたら読み込み時に無視することを警告する（`validate::warn_unbuilt_sections`）。
    #[serde(default)]
    pub client_header_timeout_secs: Option<u64>,

    /// クライアントボディ受信タイムアウト（秒）
    #[serde(default = "default_client_body_timeout")]
    pub client_body_timeout_secs: u64,

    /// 許可するHTTPメソッド（空 = すべて許可）
    #[serde(default)]
    pub allowed_methods: Vec<String>,

    /// 分間リクエスト数上限（0 = 無制限）
    #[serde(default)]
    pub rate_limit_requests_per_min: u64,

    /// バックエンド接続タイムアウト（秒）
    #[serde(default = "default_backend_connect_timeout")]
    pub backend_connect_timeout_secs: u64,

    /// ホストごとの最大アイドル接続数
    #[serde(default = "default_max_idle_connections")]
    pub max_idle_connections_per_host: usize,

    /// アイドル接続の維持時間（秒）
    #[serde(default = "default_idle_connection_timeout")]
    pub idle_connection_timeout_secs: u64,

    /// リクエストヘッダー最大サイズ（バイト）
    #[serde(default = "default_max_header_size")]
    pub max_request_header_size: usize,

    /// 許可するIPアドレス/CIDR（空 = すべて許可）
    /// 例: ["192.168.1.0/24", "10.0.0.1"]
    #[serde(default)]
    pub allowed_ips: Vec<String>,

    /// 拒否するIPアドレス/CIDR（denyが優先）
    /// 例: ["192.168.1.100", "10.0.0.0/8"]
    #[serde(default)]
    pub denied_ips: Vec<String>,

    /// `allowed_ips`・`denied_ips` を解析したもの（[`SecurityConfig::ip_filter`]。設定のロードで作る。F-337）
    #[serde(skip)]
    pub ip_filter_resolved: std::sync::OnceLock<IpFilter>,

    // ====================
    // ヘッダー操作設定
    // ====================
    /// リクエストに追加するヘッダー（バックエンドへ転送前）
    /// 例: { "X-Real-IP" = "$client_ip", "X-Forwarded-Proto" = "https" }
    ///
    /// 特殊変数:
    /// - $client_ip: クライアントのIPアドレス
    /// - $host: リクエストのHostヘッダー
    /// - $request_uri: リクエストURI
    #[serde(default)]
    pub add_request_headers: HashMap<String, String>,

    /// リクエストから削除するヘッダー（バックエンドへ転送前）
    /// 例: ["X-Debug", "X-Internal-Token"]
    #[serde(default)]
    pub remove_request_headers: Vec<String>,

    /// 転送ヘッダ（`X-Forwarded-For`・`X-Real-IP`・`X-Forwarded-Proto`・`Forwarded`）の扱い（B-232）
    ///
    /// - `"append"`（既定）: `trusted_proxies` に入らないクライアントが送ったこれらは上流へ送らず、
    ///   `X-Forwarded-For` にクライアントの IP を入れる。`trusted_proxies` からの要求は受けた値を残し、
    ///   `X-Forwarded-For` にクライアントの IP を足す（別の行として。リストとしては末尾に連なる）。
    ///   `X-Real-IP` は足さない（必要なら `add_request_headers` に `$client_ip` で書く）。
    /// - `"passthrough"`: v0.10.0 より前の動き（受けた値をそのまま送り、何も足さない）。
    ///
    /// `add_request_headers` に同じ名前があればそちらを使う。
    #[serde(default)]
    pub forwarded_headers: ForwardedHeadersMode,

    /// 転送ヘッダを信頼する送信元（IP/CIDR）。前段のロードバランサ等（B-232）
    #[serde(default)]
    pub trusted_proxies: Vec<String>,

    /// `trusted_proxies` を解析したもの（初回に作る）
    #[serde(skip)]
    pub trusted_proxy_ranges: std::sync::OnceLock<Vec<CidrRange>>,

    /// レスポンスに追加するヘッダー（クライアントへ返送前）
    /// 例: { "X-Frame-Options" = "DENY", "Strict-Transport-Security" = "max-age=31536000" }
    #[serde(default)]
    pub add_response_headers: HashMap<String, String>,

    /// レスポンスから削除するヘッダー（クライアントへ返送前）
    /// 例: ["Server", "X-Powered-By"]
    #[serde(default)]
    pub remove_response_headers: Vec<String>,

    /// `add_response_headers` を HTTP/2・HTTP/3 のヘッダの形（小文字の名前の `Bytes`）にしたもの（初回に作る。
    /// 要求ごとに名前・値を複製しない。B-267）
    #[serde(skip)]
    pub add_response_header_bytes: std::sync::OnceLock<Vec<(bytes::Bytes, bytes::Bytes)>>,

    // ====================
    // WebSocket設定
    // ====================
    /// WebSocketポーリングモード
    ///
    /// - `"fixed"`: 固定タイムアウト（低レイテンシ優先）
    /// - `"adaptive"`: バックオフ方式による動的調整（CPU効率優先）
    ///
    /// デフォルト: `"adaptive"`
    #[serde(default)]
    pub websocket_poll_mode: WebSocketPollMode,

    /// WebSocketポーリング初期タイムアウト（ミリ秒）
    ///
    /// - fixedモード: この値を固定で使用
    /// - adaptiveモード: この値から開始し、アイドル時に徐々に延長
    ///
    /// デフォルト: `1`
    #[serde(default = "default_websocket_poll_timeout_ms")]
    pub websocket_poll_timeout_ms: u64,

    /// WebSocketポーリング最大タイムアウト（ミリ秒）
    ///
    /// adaptiveモードでのみ使用。
    /// タイムアウトはこの値を超えて延長されない。
    ///
    /// デフォルト: `100`
    #[serde(default = "default_websocket_poll_max_timeout_ms")]
    pub websocket_poll_max_timeout_ms: u64,

    /// WebSocketバックオフ倍率
    ///
    /// adaptiveモードでタイムアウト発生時に現在値に掛ける倍率。
    ///
    /// 例: `2.0` → 1ms → 2ms → 4ms → 8ms → ... → 100ms（最大値）
    ///
    /// デフォルト: `2.0`
    #[serde(default = "default_websocket_backoff_multiplier")]
    pub websocket_poll_backoff_multiplier: f64,

    /// アップグレード（101）の後のトンネルで、どちらの向きにもこの秒数データが流れなければ閉じる（F-282）。
    ///
    /// デフォルト: `0`（無制限）
    #[serde(default)]
    pub websocket_idle_timeout_secs: u64,

    /// 実際の応答（プリフライト以外）に足す CORS のヘッダ（F-273）。`[route.traffic.cors]` のあるルートで、
    /// 要求の `Origin` ごとに設定ロード時に作った `Backend` の写しだけが持つ（それ以外は `None`）
    #[serde(skip)]
    pub cors_actual: Option<Arc<crate::route_cors::CorsActual>>,

    /// レート制限の表の鍵（F-273）。0 ならこの設定のアドレス。CORS の写しは元の設定のアドレスを持ち、
    /// オリジンごとに枠が分かれないようにする
    #[serde(skip)]
    pub rate_limit_zone: usize,
}

/// 転送ヘッダの扱い（`[route.security] forwarded_headers`。B-232）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardedHeadersMode {
    /// 信頼しない送信元の転送ヘッダを捨て、クライアントの IP を入れる
    #[default]
    Append,
    /// 受けたまま送る（何も足さない）
    Passthrough,
}

impl SecurityConfig {
    /// 送信元が `trusted_proxies` に入るか（B-232）。リストが空なら解析もしない。
    #[inline]
    pub fn is_trusted_proxy(&self, client_ip: &str) -> bool {
        if self.trusted_proxies.is_empty() {
            return false;
        }
        let ranges = self.trusted_proxy_ranges.get_or_init(|| {
            self.trusted_proxies
                .iter()
                .filter_map(|s| CidrRange::parse_entry(s))
                .collect()
        });
        match client_ip.parse::<std::net::IpAddr>() {
            Ok(addr) => ranges.iter().any(|r| r.contains_addr(addr)),
            Err(_) => false,
        }
    }

    /// IP 制限（`allowed_ips`・`denied_ips`）を書いたか（どちらも空なら [`SecurityConfig::ip_filter`] を見ずに済む）
    #[inline]
    pub fn has_ip_rules(&self) -> bool {
        !self.allowed_ips.is_empty() || !self.denied_ips.is_empty()
    }

    /// IP制限フィルター（`allowed_ips`・`denied_ips` を解析したもの）
    ///
    /// F-337: 最初の呼び出しで 1 回だけ作り、以後は同じものを返す（以前は要求ごとに作り直し、IP 制限のあるルートでは
    /// 一覧の要素ごとに確保と解析をしていた）。設定のロード（`config::loaded::build_backend`）で作っておくので、
    /// 要求の経路は読むだけ（共有の `Arc` の中の `OnceLock` を最初の要求で作ると、同時に来たワーカーが作り終わるまで
    /// 待つ）。作るのは [`IpFilter::from_lists`] のまま（B-322 の全部拒否も同じ）。
    ///
    /// 不変条件: `allowed_ips`・`denied_ips` は最初に呼んだ後で書き換えない（作った値と食い違う）。リロードは
    /// `SecurityConfig` ごと作り直し、`clone` は作った値ごと写す。
    pub fn ip_filter(&self) -> &IpFilter {
        self.ip_filter_resolved
            .get_or_init(|| IpFilter::from_lists(&self.allowed_ips, &self.denied_ips))
    }

    /// `add_response_headers`・`remove_response_headers` のどちらかがあるか
    #[inline]
    pub fn has_response_header_ops(&self) -> bool {
        !self.add_response_headers.is_empty() || !self.remove_response_headers.is_empty()
    }

    /// `remove_response_headers` に入っている名前か（大文字小文字を区別しない）
    #[inline]
    pub fn removes_response_header(&self, name: &[u8]) -> bool {
        self.remove_response_headers
            .iter()
            .any(|h| name.eq_ignore_ascii_case(h.as_bytes()))
    }

    /// クライアントへ返す HTTP/2・HTTP/3 の応答ヘッダに `remove_response_headers`・`add_response_headers` をかける
    /// （HTTP/1.1 の `render_response_head` と同じ: 削除は受けたヘッダから、追加はすべての応答に。B-267）。
    /// どちらも空なら分岐 2 個で抜ける。追加は `Bytes` の参照カウントだけ。
    #[inline]
    pub fn apply_response_headers(&self, headers: &mut Vec<(bytes::Bytes, bytes::Bytes)>) {
        if !self.remove_response_headers.is_empty() {
            headers.retain(|(n, _)| !self.removes_response_header(n));
        }
        if !self.add_response_headers.is_empty() {
            headers.extend(self.add_response_header_bytes().iter().cloned());
        }
    }

    /// `add_response_headers` の小文字の名前・値の `Bytes`
    pub fn add_response_header_bytes(&self) -> &[(bytes::Bytes, bytes::Bytes)] {
        self.add_response_header_bytes.get_or_init(|| {
            self.add_response_headers
                .iter()
                .map(|(k, v)| {
                    (
                        bytes::Bytes::from(k.to_ascii_lowercase()),
                        bytes::Bytes::copy_from_slice(v.as_bytes()),
                    )
                })
                .collect()
        })
    }

    /// ヘッダー操作が設定されているかどうか
    pub fn has_header_operations(&self) -> bool {
        !self.add_request_headers.is_empty()
            || !self.remove_request_headers.is_empty()
            || !self.add_response_headers.is_empty()
            || !self.remove_response_headers.is_empty()
    }

    /// セキュリティチェックが設定されているかどうか
    ///
    /// ## パフォーマンス最適化
    ///
    /// セキュリティ設定が全てデフォルト値の場合、ホットパスでの
    /// 複数のチェックを完全にスキップできます。
    /// これにより、設定がないルートでは5-10%の高速化が期待できます。
    ///
    /// チェック対象:
    /// - IP制限（allowed_ips, denied_ips）
    /// - HTTPメソッド制限（allowed_methods）
    /// - レートリミット（rate_limit_requests_per_min）
    #[inline]
    pub fn has_security_checks(&self) -> bool {
        !self.allowed_ips.is_empty()
            || !self.denied_ips.is_empty()
            || !self.allowed_methods.is_empty()
            || self.rate_limit_requests_per_min > 0
    }

    /// WebSocketポーリング設定を構築
    ///
    /// SecurityConfigのWebSocket関連フィールドから
    /// WebSocketPollConfig構造体を生成します。
    #[inline]
    pub fn websocket_poll_config(&self) -> WebSocketPollConfig {
        WebSocketPollConfig {
            mode: self.websocket_poll_mode,
            initial_timeout_ms: self.websocket_poll_timeout_ms,
            max_timeout_ms: self.websocket_poll_max_timeout_ms,
            backoff_multiplier: self.websocket_poll_backoff_multiplier,
            idle_timeout: (self.websocket_idle_timeout_secs > 0)
                .then(|| std::time::Duration::from_secs(self.websocket_idle_timeout_secs)),
        }
    }
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            max_request_body_size: default_max_body_size(),
            max_chunked_body_size: default_max_body_size(),
            client_header_timeout_secs: None,
            client_body_timeout_secs: default_client_body_timeout(),
            allowed_methods: Vec::new(),
            rate_limit_requests_per_min: 0,
            backend_connect_timeout_secs: default_backend_connect_timeout(),
            max_idle_connections_per_host: default_max_idle_connections(),
            idle_connection_timeout_secs: default_idle_connection_timeout(),
            max_request_header_size: default_max_header_size(),
            allowed_ips: Vec::new(),
            denied_ips: Vec::new(),
            ip_filter_resolved: std::sync::OnceLock::new(),
            add_request_headers: HashMap::new(),
            remove_request_headers: Vec::new(),
            forwarded_headers: ForwardedHeadersMode::default(),
            trusted_proxies: Vec::new(),
            trusted_proxy_ranges: std::sync::OnceLock::new(),
            add_response_headers: HashMap::new(),
            remove_response_headers: Vec::new(),
            add_response_header_bytes: std::sync::OnceLock::new(),
            // WebSocket設定
            websocket_poll_mode: WebSocketPollMode::default(),
            websocket_poll_timeout_ms: default_websocket_poll_timeout_ms(),
            websocket_poll_max_timeout_ms: default_websocket_poll_max_timeout_ms(),
            websocket_poll_backoff_multiplier: default_websocket_backoff_multiplier(),
            websocket_idle_timeout_secs: 0,
            cors_actual: None,
            rate_limit_zone: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-322: 許可リストが 1 つも読めなければ全部拒否する。前後の空白は許す
    #[test]
    fn unparsable_allow_list_denies_all() {
        let f = IpFilter::from_lists(&["10.0.0.0/33".to_string(), "bogus".to_string()], &[]);
        for ip in ["10.0.0.1", "1.2.3.4", "::1", "::ffff:10.0.0.1"] {
            assert!(!f.is_allowed(ip), "{ip}");
        }
        let f = IpFilter::from_lists(&[" 10.0.0.0/8 ".to_string()], &[]);
        assert!(f.is_allowed("10.1.2.3"));
        assert!(!f.is_allowed("11.1.2.3"));
    }

    /// B-781: 読み手で解釈が割れる書き方（先頭の 0・符号・長すぎる接頭辞・`/255`）と、形の崩れた項目は読まない
    #[test]
    fn b781_ambiguous_and_malformed_entries_are_rejected() {
        for bad in [
            "010.1.2.3",
            "192.168.001.1",
            "010.0.0.0/8",
            "+10.0.0.1",
            "-10.0.0.1",
            "10.0.0.1/+8",
            "10.0.0.0/08",
            "10.0.0.0/00",
            "10.0.0.0/008",
            "10.0.0.0/255",
            "2001:db8::7/255",
            "2001:db8::/032",
            "10.0.0.0/256",
            "10.0.0.0/1000",
            "10.0.0.0/33",
            "::1/129",
            "::ffff:010.0.0.1",
            "::ffff:10.0.0.0/+104",
            "10.0.0.0 /8",
            "10.0.0.0/ 8",
            "10.0.0.0//8",
            "10.0.0.0/8/8",
            "10.0.0.0/",
            "/8",
            "1.2.3",
            "1.2.3.4.5",
            "0x0a.0.0.1",
            "",
            "   ",
        ] {
            assert!(CidrRange::parse_entry(bad).is_none(), "{bad:?}");
            assert!(CidrRange::parse(bad).is_none(), "{bad:?}");
        }
    }

    /// B-781: 通る書き方と、それが表す範囲（ネットワーク・接頭辞の長さ・IPv6 か）
    #[test]
    fn b781_accepted_entries_and_their_ranges() {
        let v4 = |a: [u8; 4]| u128::from(u32::from(std::net::Ipv4Addr::from(a)));
        let v6 = |s: &str| u128::from(s.parse::<std::net::Ipv6Addr>().unwrap());
        for (entry, network, prefix, is_ipv6) in [
            ("10.0.0.1", v4([10, 0, 0, 1]), 32, false),
            ("10.0.0.0/8", v4([10, 0, 0, 0]), 8, false),
            ("0.0.0.0/0", 0, 0, false),
            ("10.0.0.1/8", v4([10, 0, 0, 0]), 8, false),
            ("10.0.0.1/32", v4([10, 0, 0, 1]), 32, false),
            ("::1", v6("::1"), 128, true),
            ("::1/128", v6("::1"), 128, true),
            ("2001:db8::/32", v6("2001:db8::"), 32, true),
            ("::/0", 0, 0, true),
            ("::ffff:10.0.0.1", v4([10, 0, 0, 1]), 32, false),
            ("::ffff:10.0.0.0/104", v4([10, 0, 0, 0]), 8, false),
            // 射影の全体は IPv4 の /0（全部の IPv4）
            ("::ffff:0:0/96", 0, 0, false),
            // /96 より短いものは IPv6 の範囲のまま
            ("::ffff:0:0/95", v6("::fffe:0:0"), 95, true),
            (" 10.0.0.0/8 ", v4([10, 0, 0, 0]), 8, false),
            ("\t10.0.0.1\n", v4([10, 0, 0, 1]), 32, false),
            ("\u{3000}2001:db8::7\u{3000}", v6("2001:db8::7"), 128, true),
        ] {
            let r = CidrRange::parse_entry(entry).unwrap_or_else(|| panic!("{entry:?}"));
            assert_eq!(
                (r.network, r.prefix_len, r.is_ipv6),
                (network, prefix, is_ipv6),
                "{entry:?}"
            );
        }
    }

    /// B-781: 拒否リストに読めない項目が 1 つでもあれば、IPv4・IPv6 とも全部拒否する（許可リストがあっても）
    #[test]
    fn b781_unparsable_deny_entry_denies_all() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for allowed in [v(&[]), v(&["0.0.0.0/0", "::/0"])] {
            for bad in ["010.0.0.1", "veil-b781-marker", ""] {
                let f = IpFilter::from_lists(&allowed, &v(&["192.0.2.1", bad]));
                for ip in [
                    "10.0.0.1",
                    "192.0.2.2",
                    "::1",
                    "2001:db8::1",
                    "::ffff:10.0.0.1",
                ] {
                    assert!(!f.is_allowed(ip), "{allowed:?} {bad:?} {ip}");
                    assert!(
                        !f.is_allowed_addr(ip.parse().unwrap()),
                        "{allowed:?} {bad:?} {ip}"
                    );
                }
            }
        }
        // 対照: 全部読めれば、挙げた範囲だけを拒否する
        let f = IpFilter::from_lists(&[], &v(&[" 192.0.2.1 "]));
        assert!(f.is_allowed("192.0.2.2"));
        assert!(!f.is_allowed("192.0.2.1"));
    }

    /// 区切りの多すぎる IPv6 の表記は範囲として読まず、照合でも一致しない（以前は `8 - 左 - 右` が桁あふれした）
    #[test]
    fn malformed_ipv6_is_rejected_without_overflow() {
        for bad in [
            "1:2:3:4:5:6:7::8:9",
            "2001:db8:1:2:3:4:5::6:7/32",
            "::1::2",
            "1:2:3:4:5:6:7:8:9",
        ] {
            assert!(CidrRange::parse(bad).is_none(), "{bad}");
        }
        let r = CidrRange::parse("2001:db8::/32").unwrap();
        assert!(!r.contains("2001:db8:1:2:3:4:5::6:7"));
        assert!(r.contains("2001:db8:1:2:3:4:6:7"));
    }

    /// 以前の `IpFilter::is_allowed`（範囲ごとにクライアントの IP の文字列を読み直していた）。1 回だけ読む今の形と
    /// 結果が同じことを確かめる（F-337）
    fn is_allowed_per_range(f: &IpFilter, ip: &str) -> bool {
        if f.denied.iter().any(|c| c.contains(ip)) {
            return false;
        }
        f.allowed.is_empty() || f.allowed.iter().any(|c| c.contains(ip))
    }

    /// 照合に使うクライアントの IP（読めない文字列・空・射影・CIDR の境界を含む）
    const CLIENT_IPS: &[&str] = &[
        "10.0.0.0",
        "10.0.0.1",
        "10.0.1.5",
        "10.255.255.255",
        "11.0.0.0",
        "9.255.255.255",
        "0.0.0.0",
        "255.255.255.255",
        "127.0.0.1",
        "172.16.0.1",
        "172.16.0.2",
        "192.168.3.4",
        "192.169.0.1",
        "::",
        "::1",
        "2001:db8::1",
        "2001:db8::dead",
        "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff",
        "2001:db9::1",
        "::ffff:10.0.0.1",
        "::ffff:10.0.1.1",
        "::ffff:11.0.0.1",
        "::ffff:192.168.0.1",
        "::ffff:0:0",
        "",
        " 10.0.0.1",
        "10.0.0.1 ",
        "bogus",
        "10.0.0.1/8",
        "10.0.0.1:443",
        "1:2:3:4:5:6:7::8:9",
        "fe80::1%eth0",
    ];

    /// 試す一覧の組（許可・拒否）。B-322 の全部拒否・`/0`・`/32`・`/128`・射影の範囲・前後の空白を含む
    fn list_cases() -> Vec<(Vec<String>, Vec<String>)> {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        vec![
            (v(&[]), v(&[])),
            (v(&["10.0.0.0/8"]), v(&[])),
            (v(&[]), v(&["10.0.0.0/8"])),
            (
                v(&["10.0.0.0/8", "2001:db8::/32"]),
                v(&["10.0.1.0/24", "2001:db8::dead"]),
            ),
            (v(&["::ffff:192.168.0.0/112", " 172.16.0.1 "]), v(&[])),
            (v(&["0.0.0.0/0"]), v(&["::/0"])),
            (v(&["::/0"]), v(&["0.0.0.0/0"])),
            (v(&["10.0.0.1/32", "::1/128"]), v(&[])),
            (v(&["10.0.0.0/33", "bogus"]), v(&[])),
            (v(&["bogus"]), v(&["10.0.0.0/8"])),
            (v(&[]), v(&["bogus", "::ffff:10.0.0.0/104"])),
        ]
    }

    /// F-337: 1 回だけ読む `is_allowed`・`is_allowed_addr` は、範囲ごとに読み直していた以前の形と同じ結果を返す
    #[test]
    fn single_parse_matches_per_range_parse() {
        for (allowed, denied) in list_cases() {
            let f = IpFilter::from_lists(&allowed, &denied);
            for ip in CLIENT_IPS {
                let want = is_allowed_per_range(&f, ip);
                assert_eq!(f.is_allowed(ip), want, "{allowed:?} {denied:?} {ip:?}");
                if let Ok(addr) = ip.parse::<std::net::IpAddr>() {
                    assert_eq!(
                        f.is_allowed_addr(addr),
                        want,
                        "{allowed:?} {denied:?} {ip:?}"
                    );
                }
            }
        }
        // 読めない文字列は、許可リストが無ければ許可・あれば拒否（拒否リストには当たらない）
        let deny_only = IpFilter::from_lists(&[], &["0.0.0.0/0".to_string()]);
        assert!(deny_only.is_allowed("bogus"));
        assert!(!deny_only.is_allowed("10.0.0.1"));
        let allow_only = IpFilter::from_lists(&["0.0.0.0/0".to_string()], &[]);
        assert!(!allow_only.is_allowed("bogus"));
        assert!(!allow_only.is_allowed(""));
        // CIDR の境界と射影
        let f = IpFilter::from_lists(&["10.0.0.0/8".to_string()], &["10.0.1.0/24".to_string()]);
        assert!(f.is_allowed("10.255.255.255"));
        assert!(!f.is_allowed("11.0.0.0"));
        assert!(!f.is_allowed("10.0.1.255"));
        assert!(f.is_allowed("::ffff:10.0.2.1"));
        assert!(!f.is_allowed("::ffff:10.0.1.1"));
    }

    /// F-337: `ip_filter()` は最初の呼び出しで 1 回だけ作り、以後は同じものを返す。結果は `from_lists` と同じで、
    /// `clone` は作った値ごと写る。一覧の無い設定は IP 制限を持たない
    #[test]
    fn ip_filter_is_resolved_once() {
        for (allowed, denied) in list_cases() {
            let sec = SecurityConfig {
                allowed_ips: allowed.clone(),
                denied_ips: denied.clone(),
                ..Default::default()
            };
            assert_eq!(
                sec.has_ip_rules(),
                !allowed.is_empty() || !denied.is_empty()
            );
            assert!(sec.ip_filter_resolved.get().is_none());
            let unresolved_copy = sec.clone();
            let first = sec.ip_filter();
            assert!(std::ptr::eq(first, sec.ip_filter()));
            let fresh = IpFilter::from_lists(&allowed, &denied);
            assert_eq!(first.is_configured(), fresh.is_configured());
            let copy = sec.clone();
            assert!(copy.ip_filter_resolved.get().is_some());
            assert!(unresolved_copy.ip_filter_resolved.get().is_none());
            for ip in CLIENT_IPS {
                let want = fresh.is_allowed(ip);
                assert_eq!(first.is_allowed(ip), want, "{allowed:?} {denied:?} {ip:?}");
                assert_eq!(copy.ip_filter().is_allowed(ip), want, "{ip:?}");
                assert_eq!(unresolved_copy.ip_filter().is_allowed(ip), want, "{ip:?}");
            }
        }
        // B-322: 許可リストが 1 つも読めなければ全部拒否（作り置いても同じ）
        let bad = SecurityConfig {
            allowed_ips: vec!["10.0.0.0/33".to_string(), "bogus".to_string()],
            ..Default::default()
        };
        assert!(bad.ip_filter().is_configured());
        for ip in ["10.0.0.1", "1.2.3.4", "::1", "::ffff:10.0.0.1"] {
            assert!(!bad.ip_filter().is_allowed(ip), "{ip}");
        }
        let none = SecurityConfig::default();
        assert!(!none.has_ip_rules());
        assert!(!none.ip_filter().is_configured());
    }

    #[test]
    fn ipv4_mapped_ipv6_matches_ipv4_ranges() {
        let r = CidrRange::parse("10.0.0.0/8").unwrap();
        assert!(r.contains("::ffff:10.0.0.1"));
        assert!(r.contains_addr("::ffff:10.1.2.3".parse().unwrap()));
        assert!(!r.contains("::ffff:11.0.0.1"));
        let f = IpFilter::from_lists(&[], &["10.0.0.0/8".to_string()]);
        assert!(!f.is_allowed("::ffff:10.0.0.1"));
        // 射影の形で書いた範囲も IPv4 のクライアントに効く
        let m = CidrRange::parse("::ffff:192.168.0.0/112").unwrap();
        assert!(m.contains("192.168.3.4"));
        assert!(!m.contains("192.169.0.1"));
        // 通常の IPv6 は変わらない
        let v6 = CidrRange::parse("2001:db8::/32").unwrap();
        assert!(v6.contains("2001:db8::1"));
        assert!(!v6.contains("10.0.0.1"));
    }
}

#[cfg(test)]
mod blocked_ips_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn ranges<S: AsRef<str>>(list: &[S]) -> Vec<CidrRange> {
        list.iter()
            .map(|s| CidrRange::parse_entry(s.as_ref()).unwrap())
            .collect()
    }

    fn set<S: AsRef<str>>(list: &[S]) -> BlockedIps {
        BlockedIps::from_ranges(&ranges(list))
    }

    fn check(list: &[&str], inside: &[&str], outside: &[&str]) {
        let set = set(list);
        for (ips, expected) in [(inside, true), (outside, false)] {
            for ip in ips {
                assert_eq!(set.contains(ip.parse().unwrap()), expected, "{list:?} {ip}");
            }
        }
    }

    #[test]
    fn b780_boundaries_and_families() {
        check(&[], &[], &["0.0.0.0", "255.255.255.255", "::", "::1"]);
        check(
            &["192.0.2.64/26"],
            &["192.0.2.64", "192.0.2.127", "::ffff:192.0.2.64"],
            &["192.0.2.63", "192.0.2.128", "::192.0.2.64", "::1"],
        );
        check(
            &["192.0.2.7/32", "2001:db8::7/128"],
            &["192.0.2.7", "2001:db8::7"],
            &["192.0.2.6", "192.0.2.8", "2001:db8::6", "2001:db8::8"],
        );
        check(
            &["2001:db8:1::/48"],
            &["2001:db8:1::", "2001:db8:1:ffff:ffff:ffff:ffff:ffff"],
            &[
                "2001:db8:0:ffff:ffff:ffff:ffff:ffff",
                "2001:db8:2::",
                "192.0.2.1",
            ],
        );
        check(
            &["0.0.0.0/0"],
            &["0.0.0.0", "255.255.255.255", "::ffff:10.0.0.1"],
            &["::", "::1"],
        );
        // IPv6 の全体は、IPv4 射影のクライアント（IPv4 として比べる）には当たらない
        check(
            &["::/0"],
            &["::", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"],
            &["192.0.2.1", "::ffff:192.0.2.1"],
        );
        // `/96` 未満で射影の帯を含む項目は IPv6 の範囲に残る。射影の接続元は IPv4 として比べるので当たらない
        let list = ["::ffff:0:0/95"];
        check(&list, &["::fffe:0:1"], &["::ffff:10.0.0.1", "10.0.0.1"]);
        let (linear, set) = (ranges(&list), set(&list));
        for ip in ["::fffe:0:1", "::ffff:10.0.0.1", "10.0.0.1"] {
            let ip: IpAddr = ip.parse().unwrap();
            let expected = linear.iter().any(|r| r.contains_addr(ip));
            assert_eq!(set.contains(ip), expected, "{ip}");
        }
        check(
            &["::ffff:10.0.0.0/104"],
            &["10.0.0.0", "10.255.255.255", "::ffff:10.1.2.3"],
            &["9.255.255.255", "11.0.0.0"],
        );
    }

    #[test]
    fn b780_overlapping_and_adjacent_ranges_are_merged() {
        // 内包・重複・隣り合い（順不同）。後ろの小さい範囲が、前の大きい範囲の終わりを縮めない
        let list = [
            "10.0.1.0/24",
            "10.0.0.0/24",
            "10.0.0.5",
            "10.0.0.5",
            "10.1.0.0/16",
            "10.1.2.3",
            "10.3.0.0",
            "2001:db8::1",
            "2001:db8::",
            "2001:db8::2/127",
            "255.255.255.255",
            "255.255.255.254",
        ];
        let merged = set(&list);
        assert_eq!((merged.v4.len(), merged.v6.len()), (4, 1), "{merged:?}");
        check(
            &list,
            &[
                "10.0.0.0",
                "10.0.0.6",
                "10.0.1.255",
                "10.1.2.4",
                "10.1.255.255",
                "10.3.0.0",
                "255.255.255.255",
                "2001:db8::3",
            ],
            &[
                "9.255.255.255",
                "10.0.2.0",
                "10.0.255.255",
                "10.2.0.0",
                "10.3.0.1",
                "255.255.255.253",
                "2001:db8::4",
            ],
        );
    }

    #[test]
    fn b780_one_hundred_thousand_entries() {
        // 1 つおきのアドレス（まとまらない）
        let list: Vec<String> = (0..100_000u32)
            .map(|i| Ipv4Addr::from(0x0a00_0000 + i * 2).to_string())
            .collect();
        let set = set(&list);
        assert_eq!(set.v4.len(), 100_000);
        for i in [0u32, 1, 50_000, 99_999] {
            let start = 0x0a00_0000 + i * 2;
            assert!(set.contains(IpAddr::V4(start.into())), "{i}");
            assert!(!set.contains(IpAddr::V4((start + 1).into())), "{i}");
        }
        assert!(!set.contains("9.255.255.255".parse().unwrap()));
    }

    /// 乱数で作った一覧と問い合わせで、二分探索の答えが、先頭から順に調べる照合
    /// （[`CidrRange::contains_addr`]）と全部一致する
    #[test]
    fn b780_matches_the_linear_scan() {
        // xorshift64*（種は固定）
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        for round in 0..300 {
            let len = (rnd() % 40) as usize;
            let list: Vec<String> = (0..len)
                .map(|_| {
                    // 狭い範囲に集めて、重なりと隣り合いを作る。ときどき短い接頭辞と端の値
                    let low = (rnd() % 1024) as u32;
                    let short = rnd() % 16 == 0;
                    let top = rnd() % 8 == 0;
                    match rnd() % 3 {
                        0 => {
                            let base = if top { 0xffff_fc00 } else { 0x0a00_0000 };
                            let prefix = if short { rnd() % 33 } else { 22 + rnd() % 11 };
                            format!("{}/{prefix}", Ipv4Addr::from(base + low))
                        }
                        1 => {
                            let base = if top {
                                u128::MAX - 1023
                            } else {
                                0x2001_0db8u128 << 96
                            };
                            let prefix = if short { rnd() % 129 } else { 118 + rnd() % 11 };
                            format!("{}/{prefix}", Ipv6Addr::from(base + u128::from(low)))
                        }
                        _ => {
                            let prefix = if short {
                                96 + rnd() % 33
                            } else {
                                118 + rnd() % 11
                            };
                            format!("::ffff:{}/{prefix}", Ipv4Addr::from(0x0a00_0000 + low))
                        }
                    }
                })
                .collect();
            let linear = ranges(&list);
            let set = BlockedIps::from_ranges(&linear);

            let mut queries: Vec<IpAddr> = Vec::new();
            for r in &linear {
                if r.is_ipv6 {
                    let end = r.network | !CidrRange::mask_v6(r.prefix_len);
                    for a in [
                        r.network,
                        end,
                        r.network.wrapping_sub(1),
                        end.wrapping_add(1),
                    ] {
                        queries.push(IpAddr::V6(a.into()));
                    }
                } else {
                    let start = r.network as u32;
                    let end = start | !(CidrRange::mask_v4(r.prefix_len) as u32);
                    for a in [start, end, start.wrapping_sub(1), end.wrapping_add(1)] {
                        let v4 = Ipv4Addr::from(a);
                        queries.push(IpAddr::V4(v4));
                        queries.push(IpAddr::V6(v4.to_ipv6_mapped()));
                    }
                }
            }
            for _ in 0..50 {
                let low = (rnd() % 2048) as u32;
                queries.push(IpAddr::V4((0x0a00_0000 + low).into()));
                queries.push(IpAddr::V6(
                    ((0x2001_0db8u128 << 96) + u128::from(low)).into(),
                ));
                queries.push(IpAddr::V4((rnd() as u32).into()));
                let wide = u128::from(rnd()) << 64 | u128::from(rnd());
                queries.push(IpAddr::V6(wide.into()));
            }
            for ip in queries {
                let expected = linear.iter().any(|r| r.contains_addr(ip));
                assert_eq!(
                    set.contains(ip),
                    expected,
                    "round {round}: {ip} in {list:?}"
                );
            }
        }
    }
}

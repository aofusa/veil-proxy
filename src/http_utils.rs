use httparse::Status;
use memchr::memchr3;

// ====================
// HTTP/1.1 RFC準拠ヘルパー関数
// ====================

/// HTTP/1.1 100 Continue レスポンス
pub(crate) const HTTP_100_CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

// ====================
// スタックフォーマッタ（F-41: ホットパスのヒープ確保排除）
// ====================

/// IP アドレスをスタックバッファへフォーマットする（`to_string()` のヒープ確保排除）。
///
/// IPv6 の最大表記（39 文字）+ IPv4-mapped 形式（45 文字）を収める 46 バイト固定。
/// `as_str()` で `&str` として下流（`&str` を取る全 API）へ渡す。
#[derive(Clone, Copy)]
pub(crate) struct IpStr {
    buf: [u8; 46],
    len: u8,
}

impl IpStr {
    #[inline]
    pub(crate) fn new(ip: std::net::IpAddr) -> Self {
        use std::io::Write;
        let mut s = Self {
            buf: [0u8; 46],
            len: 0,
        };
        let mut cur = std::io::Cursor::new(&mut s.buf[..]);
        // 46 バイトは IpAddr の Display 最大長を常に満たすため write! は失敗しない。
        let _ = write!(cur, "{}", ip);
        s.len = cur.position() as u8;
        s
    }

    /// IP の文字列（`IpStr::as_str` が作ったもの）を写す。IP の表記に使わない文字・長すぎるものは `None`
    /// （B-232: 上流へのヘッダの値に使うので、解析し直さずに検査だけする）。
    #[inline]
    pub(crate) fn from_ip_text(text: &str) -> Option<Self> {
        let b = text.as_bytes();
        if b.is_empty()
            || b.len() > 46
            || !b
                .iter()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, b'.' | b':'))
        {
            return None;
        }
        let mut s = Self {
            buf: [0u8; 46],
            len: b.len() as u8,
        };
        s.buf[..b.len()].copy_from_slice(b);
        Some(s)
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: IpAddr の Display 出力は ASCII のみ。
        unsafe { std::str::from_utf8_unchecked(&self.buf[..self.len as usize]) }
    }

    /// [`Self::as_str`] の範囲の検査を省いた版。HTTP/2 の接続ごとの `H2Client` の IP（要求ごとに数回読む）だけが使う
    /// （B-562: 以前の `Rc<str>` に無かった比較と分岐が 1 回ごとに載っていた）。`as_str` を検査なしにすると、`as_str` を
    /// インライン化する HTTP/3 のイベントの処理（`process_h3_events`）のレジスタの割り当てまで変わり、`--profile dist` で
    /// Wasm のルートの要求が約 40 命令増えた（HTTP/2 の無いビルドには無い）
    #[cfg(feature = "http2")]
    #[inline]
    pub(crate) fn as_str_no_bounds_check(&self) -> &str {
        debug_assert!(self.len as usize <= self.buf.len());
        // SAFETY: `len` を置くのは `new`（46 バイトの `buf` の上の `Cursor` の位置。`buf` を超えて書けない）と
        // `from_ip_text`（46 バイト以下を確かめてから置く）だけなので、常に `buf.len()` 以下。中身は IpAddr の Display
        // 出力（ASCII のみ）か、`from_ip_text` が確かめた ASCII の文字だけ。
        unsafe { std::str::from_utf8_unchecked(self.buf.get_unchecked(..self.len as usize)) }
    }
}

/// `host:port` をスタックバッファへフォーマットする（`format!` のヒープ確保排除）。
///
/// ホスト名最大 253 文字 + ':' + ポート 5 桁 = 259 バイトを収める 260 バイト固定。
/// ホストが上限を超える場合のみ（実運用では発生しない）切り詰めずヒープへフォールバックする。
// clippy::large_enum_variant 許容理由: Stack バリアントのインライン 260B こそが本型の目的
// （F-41: リクエストごとの host:port 文字列ヒープ確保をスタック整形で排除）。Box 化すると
// ホットパスにアロケーションが戻り本末転倒になる。
#[allow(clippy::large_enum_variant)]
pub(crate) enum HostPortStr {
    Stack { buf: [u8; 260], len: u16 },
    Heap(String),
}

impl HostPortStr {
    #[inline]
    pub(crate) fn new(host: &str, port: u16) -> Self {
        let mut port_buf = itoa::Buffer::new();
        let port_str = port_buf.format(port);
        let need = host.len() + 1 + port_str.len();
        if need <= 260 {
            let mut buf = [0u8; 260];
            buf[..host.len()].copy_from_slice(host.as_bytes());
            buf[host.len()] = b':';
            buf[host.len() + 1..need].copy_from_slice(port_str.as_bytes());
            HostPortStr::Stack {
                buf,
                len: need as u16,
            }
        } else {
            HostPortStr::Heap(format!("{host}:{port_str}"))
        }
    }

    /// `unix:<path>` 形式（F-170: UDS バックエンドの接続先表記）。
    ///
    /// `ProxyTarget::unix_path` は `Arc<str>` で保持しているため、`Path` への往復
    /// （`to_str()` の `expect` パニック経路）を経由せず `&str` を直接受け取る
    /// （フェーズ1 レビュー指摘: `expect` はホットパスの panic 経路として不要に
    /// 危険なため、そもそも UTF-8 でない状態を型で作れないようにする）。
    #[inline]
    pub(crate) fn unix(path: &str) -> Self {
        let need = 5 + path.len(); // "unix:" (5 bytes)
        if need <= 260 {
            let mut buf = [0u8; 260];
            buf[..5].copy_from_slice(b"unix:");
            buf[5..need].copy_from_slice(path.as_bytes());
            HostPortStr::Stack {
                buf,
                len: need as u16,
            }
        } else {
            HostPortStr::Heap(format!("unix:{path}"))
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            // SAFETY: host は &str（UTF-8）、':' とポートは ASCII。UTF-8 境界で連結している。
            HostPortStr::Stack { buf, len } => unsafe {
                std::str::from_utf8_unchecked(&buf[..*len as usize])
            },
            HostPortStr::Heap(s) => s.as_str(),
        }
    }
}

/// `PoolKeyStr` のスタックバッファ容量。
const POOL_KEY_STACK_CAP: usize = 528;

/// バックエンドコネクションプールのキーをスタックバッファへフォーマットする
/// （`format!` のヒープ確保排除、F-168 P2）。
///
/// ホスト名最大 253 文字、ポート 5 桁、SNI（ホスト名相当、最大 253 文字）、
/// タグ（"insecure"/"verify"、最大 8 文字）を ':' 区切りで収める 528 バイト固定。
/// 上限を超える場合のみ（実運用では発生しない）ヒープへフォールバックする。
// clippy::large_enum_variant 許容理由: Stack バリアントのインライン 528B こそが本型の目的
// （F-168 P2: リクエストごとのプールキー文字列ヒープ確保をスタック整形で排除）。Box 化すると
// ホットパスにアロケーションが戻り本末転倒になる。
#[allow(clippy::large_enum_variant)]
pub(crate) enum PoolKeyStr {
    Stack {
        buf: [u8; POOL_KEY_STACK_CAP],
        len: u16,
    },
    Heap(String),
}

impl PoolKeyStr {
    /// 上限を超えない限りスタックへ、超えたらヒープへ ':' 区切りで連結する共通実装。
    ///
    /// 全コンストラクタがここを通るので、スタック版とヒープ版で結果がずれない
    /// （プールキーが 1 バイトでも変わると再利用が静かに止まる）。
    #[inline]
    fn join_colon(parts: &[&str]) -> Self {
        // ':' はパーツ数 - 1 個
        let need = parts.iter().map(|p| p.len()).sum::<usize>() + parts.len() - 1;
        if need > POOL_KEY_STACK_CAP {
            let mut s = String::with_capacity(need);
            for (i, p) in parts.iter().enumerate() {
                if i > 0 {
                    s.push(':');
                }
                s.push_str(p);
            }
            return PoolKeyStr::Heap(s);
        }
        let mut buf = [0u8; POOL_KEY_STACK_CAP];
        let mut pos = 0usize;
        for (i, p) in parts.iter().enumerate() {
            if i > 0 {
                buf[pos] = b':';
                pos += 1;
            }
            buf[pos..pos + p.len()].copy_from_slice(p.as_bytes());
            pos += p.len();
        }
        PoolKeyStr::Stack {
            buf,
            len: pos as u16,
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            // SAFETY: 各構成要素（host/sni/addr は &str = UTF-8、port は itoa の ASCII 数字、
            // tag は固定 ASCII 文字列）を ':' で連結しており UTF-8 境界を保っている。
            PoolKeyStr::Stack { buf, len } => unsafe {
                std::str::from_utf8_unchecked(&buf[..*len as usize])
            },
            PoolKeyStr::Heap(s) => s.as_str(),
        }
    }

    /// `addr` 形式（SNI なし、平文/HTTP プール用）。`addr` は接続先表記
    /// （`ProxyTarget::conn_addr()` の結果。TCP は `host:port`、UDS は `unix:<path>`）。
    ///
    /// F-170: 単一パーツの `join_colon` は区切り文字を追加しないため `addr` そのものと
    /// バイト単位で一致する（`plain(host, port)` との等価性は下の単体テストで保証）。
    #[inline]
    pub(crate) fn plain_addr(addr: &str) -> Self {
        Self::join_colon(&[addr])
    }

    /// `addr:sni:tag` 形式（TLS プール用、`tls_insecure` 設定毎に分離）。
    #[inline]
    pub(crate) fn tls_addr(addr: &str, sni: &str, tls: crate::upstream_tls::TlsProfile) -> Self {
        Self::join_colon(&[addr, sni, tls.tag()])
    }

    /// `addr:tag` 形式（TLS プール用、SNI なし）。
    #[inline]
    pub(crate) fn tls_addr_no_sni(addr: &str, tls: crate::upstream_tls::TlsProfile) -> Self {
        Self::join_colon(&[addr, tls.tag()])
    }

    /// `host:port` 形式（SNI なし、平文/HTTP プール用）。
    ///
    /// F-170: 本番コードは `plain_addr` へ移行済み（`target.conn_addr()` を渡す形）。
    /// この `host,port` ベースのコンストラクタは **F-170 以前の実装をそのまま凍結**した
    /// 単体テスト専用（`#[cfg(test)]`）で、`join_colon` を直接呼ぶ独立した経路として
    /// `plain_addr` と突き合わせることで不変条件（同じ入力で 1 バイトも変わらない）を
    /// 検証する。`plain_addr` に委譲すると「同じコードを 2 回呼ぶだけ」の空虚なテストに
    /// なるため、意図的に実装を重複させている。
    #[cfg(test)]
    #[inline]
    pub(crate) fn plain(host: &str, port: u16) -> Self {
        let mut port_buf = itoa::Buffer::new();
        Self::join_colon(&[host, port_buf.format(port)])
    }

    /// `host:port:sni:tag` 形式（TLS プール用、`tls_insecure` 設定毎に分離）。
    /// F-170: 単体テスト専用（上記 `plain` と同じ理由。旧実装を凍結）。
    #[cfg(test)]
    #[inline]
    pub(crate) fn tls(host: &str, port: u16, sni: &str, tls_insecure: bool) -> Self {
        let mut port_buf = itoa::Buffer::new();
        Self::join_colon(&[host, port_buf.format(port), sni, insecure_tag(tls_insecure)])
    }

    /// `host:port:tag` 形式（TLS プール用、SNI なし）。
    /// F-170: 単体テスト専用（上記 `plain` と同じ理由。旧実装を凍結）。
    #[cfg(test)]
    #[inline]
    pub(crate) fn tls_no_sni(host: &str, port: u16, tls_insecure: bool) -> Self {
        let mut port_buf = itoa::Buffer::new();
        Self::join_colon(&[host, port_buf.format(port), insecure_tag(tls_insecure)])
    }
}

/// プールキーの `tls_insecure` タグ（証明書検証設定の異なる接続の再利用を防ぐ、B-30）。
#[inline]
#[cfg(test)]
fn insecure_tag(tls_insecure: bool) -> &'static str {
    if tls_insecure {
        "insecure"
    } else {
        "verify"
    }
}

/// Via ヘッダーを追加 (RFC 7230 Section 5.7.1)
///
/// プロキシ経由のリクエスト/レスポンスにViaヘッダーを追加します。
/// 既存のViaヘッダーがある場合は値を追加します。
///
/// # Arguments
/// * `headers` - ヘッダーのリスト (name, value) ペア
/// * `hostname` - プロキシのホスト名
///
/// # 形式
/// `Via: 1.1 <hostname>`
// 単体テストのみで使用（実装済み RFC/ユーティリティヘルパー）
#[cfg(test)]
pub(crate) fn add_via_header(headers: &mut Vec<(Vec<u8>, Vec<u8>)>, hostname: &str) {
    let via_value = format!("1.1 {}", hostname).into_bytes();

    // 既存のViaヘッダーを検索
    if let Some(pos) = headers
        .iter()
        .position(|(n, _)| n.eq_ignore_ascii_case(b"via"))
    {
        // 既存のViaヘッダーに追加
        let existing = &headers[pos].1;
        let combined = format!("{}, 1.1 {}", String::from_utf8_lossy(existing), hostname);
        headers[pos].1 = combined.into_bytes();
    } else {
        // 新規Viaヘッダーを追加
        headers.push((b"via".to_vec(), via_value));
    }
}

/// HTTP/1.1 ヘッダー検証 (RFC 7230 Section 3.3.3)
///
/// Content-Length と Transfer-Encoding の競合をチェックします。
/// 両方が存在する場合はプロトコルエラーです。
///
/// # Returns
/// * `Ok(())` - ヘッダーが有効
/// * `Err(String)` - エラーメッセージ
// 単体テストのみで使用（実装済み RFC/ユーティリティヘルパー）
#[cfg(test)]
pub(crate) fn validate_http_headers(
    headers: &[(impl AsRef<[u8]>, impl AsRef<[u8]>)],
) -> Result<(), String> {
    let mut has_content_length = false;
    let mut has_transfer_encoding = false;

    for (name, _value) in headers {
        let name = name.as_ref();
        if name.eq_ignore_ascii_case(b"content-length") {
            has_content_length = true;
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            has_transfer_encoding = true;
        }
    }

    // RFC 7230 Section 3.3.3:
    // Content-Length と Transfer-Encoding が両方存在する場合はエラー
    if has_content_length && has_transfer_encoding {
        return Err("Both Content-Length and Transfer-Encoding headers present".to_string());
    }

    Ok(())
}

/// Expect: 100-continue ヘッダーをチェック (RFC 7231 Section 5.1.1)
///
/// # Returns
/// * `true` - 100 Continue レスポンスを送信すべき
/// * `false` - 通常のリクエスト処理を継続
pub(crate) fn check_expect_continue(headers: &[(impl AsRef<[u8]>, impl AsRef<[u8]>)]) -> bool {
    for (name, value) in headers {
        let name = name.as_ref();
        let value = value.as_ref();
        if name.eq_ignore_ascii_case(b"expect") && value.eq_ignore_ascii_case(b"100-continue") {
            return true;
        }
    }
    false
}

/// ヘッダー数の上限をチェックし、必要に応じて拡張
///
/// HTTP/1.1ではヘッダー数に明確な制限はありませんが、
/// DoS対策として上限を設けつつ、動的に拡張可能にします。
///
/// # Arguments
/// * `current_count` - 現在のヘッダー数
/// * `max_headers` - 最大ヘッダー数
///
/// # Returns
/// * `Ok(new_max)` - 拡張後の最大ヘッダー数
/// * `Err(String)` - 上限超過エラー
// 単体テストのみで使用（実装済み RFC/ユーティリティヘルパー）
#[cfg(test)]
pub(crate) fn check_header_count(
    current_count: usize,
    max_headers: usize,
) -> Result<usize, String> {
    const ABSOLUTE_MAX: usize = 1024;

    if current_count < max_headers {
        return Ok(max_headers);
    }

    // 上限に達した場合、倍に拡張（最大1024まで）
    let new_max = std::cmp::min(max_headers * 2, ABSOLUTE_MAX);
    if new_max > max_headers {
        Ok(new_max)
    } else {
        Err(format!(
            "Header count exceeds maximum limit of {}",
            ABSOLUTE_MAX
        ))
    }
}

// ====================
// RFC 7230-7233 準拠ヘルパー関数
// ====================

/// HTTP/1.1 Hostヘッダー必須チェック (RFC 7230 Section 5.4)
///
/// HTTP/1.1リクエストにはHostヘッダーが必須です。
/// 存在しない場合は400 Bad Requestを返すべきです。
///
/// # Arguments
/// * `headers` - ヘッダーのリスト
/// * `http_minor_version` - HTTPマイナーバージョン（1.0=0, 1.1=1）
///
/// # Returns
/// * `Ok(())` - Hostヘッダーが存在する、またはHTTP/1.0で任意
/// * `Err(&'static str)` - HTTP/1.1でHostヘッダーが存在しない
pub(crate) fn validate_host_header(
    headers: &[(impl AsRef<[u8]>, impl AsRef<[u8]>)],
    http_minor_version: u8,
) -> Result<(), &'static str> {
    // HTTP/1.0ではHostヘッダーは任意
    if http_minor_version < 1 {
        return Ok(());
    }

    let has_host = headers
        .iter()
        .any(|(name, _)| name.as_ref().eq_ignore_ascii_case(b"host"));

    if !has_host {
        return Err("Missing required Host header for HTTP/1.1");
    }

    Ok(())
}

/// HTTP/2・HTTP/3 の `:authority` と `Host` ヘッダが矛盾していないか検証する。
///
/// RFC 9110 / 9114: `Host` が存在する場合は `:authority` と一致すべき。
/// ポート付き/無しの差は許容し、ホスト部分のみを大文字小文字無視で比較する。
/// `host` が無い場合は不一致ではない（`:authority` のみで十分）。
///
/// # Returns
/// * `true` - 不一致（400 相当で拒否すべき）
/// * `false` - 一致、または Host 未指定
///
/// HTTP/3 ハンドラと単体テストからのみ参照（http3 feature 無効時はビルド対象外）。
#[cfg(any(feature = "http3", test))]
#[inline]
pub(crate) fn authority_host_mismatch(authority: &[u8], host: Option<&[u8]>) -> bool {
    let Some(host) = host else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    let a = strip_host_port(authority);
    let h = strip_host_port(host);
    if a.is_empty() || h.is_empty() {
        return false;
    }
    !a.eq_ignore_ascii_case(h)
}

/// `host:port` / `[ipv6]:port` からホスト部分を取り出す（アロケーションなし）。
#[cfg(any(feature = "http3", test))]
#[inline]
pub(crate) fn strip_host_port(value: &[u8]) -> &[u8] {
    let value = trim_ascii_whitespace(value);
    if value.is_empty() {
        return value;
    }
    // IPv6: [addr] or [addr]:port
    if value[0] == b'[' {
        if let Some(end) = value.iter().position(|&b| b == b']') {
            return &value[..=end];
        }
        return value;
    }
    // host:port — 最後の ':' 以降がすべて数字ならポートとして除去
    if let Some(i) = value.iter().rposition(|&b| b == b':') {
        if i > 0 && value[i + 1..].iter().all(|b| b.is_ascii_digit()) {
            return &value[..i];
        }
    }
    value
}

/// Hop-by-hopヘッダーリスト (RFC 7230 Section 6.1)
///
/// これらのヘッダーはプロキシで転送してはならない。
pub(crate) const HOP_BY_HOP_HEADERS: &[&[u8]] = &[
    b"connection",
    b"keep-alive",
    b"proxy-authenticate",
    b"proxy-authorization",
    b"proxy-connection", // 非標準だが一般的
    b"te",
    b"trailer",
    b"transfer-encoding",
    b"upgrade",
];

/// どれかの `name` ヘッダのカンマ区切りの値に `token` があるか（大文字小文字を区別しない。確保しない。B-307）
pub(crate) fn header_has_token<N: AsRef<[u8]>, V: AsRef<[u8]>>(
    headers: &[(N, V)],
    name: &[u8],
    token: &[u8],
) -> bool {
    headers
        .iter()
        .filter(|(n, _)| n.as_ref().eq_ignore_ascii_case(name))
        .any(|(_, v)| has_token(v.as_ref(), token))
}

/// カンマ区切りの値に `token` があるか（大文字小文字を区別しない）
#[inline]
pub(crate) fn has_token(value: &[u8], token: &[u8]) -> bool {
    value
        .split(|&b| b == b',')
        .any(|t| t.trim_ascii().eq_ignore_ascii_case(token))
}

/// `Connection` ヘッダに `name` が挙がっているか（そのヘッダはホップバイホップ。B-307）
pub(crate) fn connection_lists<N: AsRef<[u8]>, V: AsRef<[u8]>>(
    headers: &[(N, V)],
    name: &[u8],
) -> bool {
    header_has_token(headers, b"connection", name)
}

/// 指定されたヘッダーがHop-by-hopヘッダーかチェック (RFC 7230 Section 6.1)
///
/// # Arguments
/// * `name` - ヘッダー名
///
/// # Returns
/// * `true` - Hop-by-hopヘッダー（転送不可）
/// * `false` - End-to-endヘッダー（転送可）
#[inline]
pub(crate) fn is_hop_by_hop_header(name: &[u8]) -> bool {
    HOP_BY_HOP_HEADERS
        .iter()
        .any(|h| name.eq_ignore_ascii_case(h))
}

/// Hop-by-hopヘッダーを削除 (RFC 7230 Section 6.1)
///
/// プロキシ転送前にHop-by-hopヘッダーを削除します。
/// Connectionヘッダーで指定された追加ヘッダーも削除します。
///
/// # Arguments
/// * `headers` - ヘッダーのリスト（変更される）
// 単体テストのみで使用（実装済み RFC/ユーティリティヘルパー）
#[cfg(test)]
pub(crate) fn strip_hop_by_hop_headers(headers: &mut Vec<(Vec<u8>, Vec<u8>)>) {
    // Connectionヘッダーで指定された追加ヘッダーを収集
    // Connectionヘッダー値をトリムして収集（lowercase化は eq_ignore_ascii_case で不要）
    let connection_headers: Vec<Vec<u8>> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(b"connection"))
        .flat_map(|(_, value)| {
            value
                .split(|&b| b == b',')
                .map(|h| trim_ascii_whitespace(h).to_vec())
                .filter(|h| !h.is_empty())
                .collect::<Vec<_>>()
        })
        .collect();

    headers.retain(|(name, _)| {
        // 標準Hop-by-hopヘッダーをチェック（eq_ignore_ascii_caseで大文字小文字不問、アロケーションなし）
        if is_hop_by_hop_header(name) {
            return false;
        }
        // Connectionヘッダーで指定されたカスタムヘッダーもチェック（case-insensitive比較）
        if connection_headers
            .iter()
            .any(|h| name.eq_ignore_ascii_case(h))
        {
            return false;
        }
        true
    });
}

/// Range指定 (RFC 7233 Section 2.1)
#[derive(Debug, Clone, PartialEq)]
pub enum RangeSpec {
    /// bytes=start-end (両端含む)
    Bytes { start: u64, end: Option<u64> },
    /// bytes=-suffix (末尾からのバイト数)
    Suffix { suffix_length: u64 },
}

/// Rangeヘッダー解析結果
#[derive(Debug, Clone)]
pub struct ParsedRange {
    /// Range指定のリスト（複数レンジ対応だが、単一レンジのみ実装）
    pub ranges: Vec<RangeSpec>,
}

/// Rangeヘッダーをパース (RFC 7233 Section 2.1)
///
/// 形式: Range: bytes=start-end または bytes=-suffix または bytes=start-
///
/// # Arguments
/// * `range_header` - Rangeヘッダーの値
///
/// # Returns
/// * `Some(ParsedRange)` - 正常にパースできた場合
/// * `None` - 不正な形式の場合
pub(crate) fn parse_range_header(range_header: &[u8]) -> Option<ParsedRange> {
    // "bytes=" プレフィックスを確認
    if range_header.len() < 6 || !range_header[..6].eq_ignore_ascii_case(b"bytes=") {
        return None;
    }

    let range_str = std::str::from_utf8(&range_header[6..]).ok()?;
    let mut ranges = Vec::new();

    for range_part in range_str.split(',') {
        let range_part = range_part.trim();
        if range_part.is_empty() {
            continue;
        }

        if let Some(dash_pos) = range_part.find('-') {
            let start_str = range_part[..dash_pos].trim();
            let end_str = range_part[dash_pos + 1..].trim();

            if start_str.is_empty() {
                // bytes=-suffix 形式
                if let Ok(suffix) = end_str.parse::<u64>() {
                    if suffix > 0 {
                        ranges.push(RangeSpec::Suffix {
                            suffix_length: suffix,
                        });
                    }
                }
            } else if let Ok(start) = start_str.parse::<u64>() {
                // bytes=start- または bytes=start-end 形式
                let end = if end_str.is_empty() {
                    None
                } else {
                    end_str.parse::<u64>().ok()
                };

                // バリデーション: start <= end
                if let Some(e) = end {
                    if start > e {
                        return None; // 不正なレンジ
                    }
                }

                ranges.push(RangeSpec::Bytes { start, end });
            }
        }
    }

    if ranges.is_empty() {
        None
    } else {
        Some(ParsedRange { ranges })
    }
}

/// レンジが満足可能かチェック (RFC 7233 Section 4.4)
///
/// # Returns
/// * `Some((actual_start, actual_end))` - 満足可能なレンジ（0-indexed、両端含む）
/// * `None` - 416 Range Not Satisfiable を返すべき
pub(crate) fn normalize_range(spec: &RangeSpec, content_length: u64) -> Option<(u64, u64)> {
    if content_length == 0 {
        return None;
    }

    match spec {
        RangeSpec::Bytes { start, end } => {
            if *start >= content_length {
                return None; // 開始位置がコンテンツ長を超えている
            }
            let actual_end = end.map_or(content_length - 1, |e| e.min(content_length - 1));
            Some((*start, actual_end))
        }
        RangeSpec::Suffix { suffix_length } => {
            if *suffix_length == 0 {
                return None;
            }
            let start = content_length.saturating_sub(*suffix_length);
            Some((start, content_length - 1))
        }
    }
}

/// 206 Partial Content レスポンスヘッダーを構築 (RFC 7233 Section 4.1)
///
/// # Arguments
/// * `start` - 開始バイト位置
/// * `end` - 終了バイト位置（含む）
/// * `total_length` - コンテンツ全体の長さ
/// * `content_type` - Content-Type
/// * `close_connection` - Connection: close を追加するか
///
/// # Returns
/// 206レスポンスヘッダー（ボディなし）
// 単体テストのみで使用（実装済み RFC/ユーティリティヘルパー）
#[cfg(test)]
pub(crate) fn build_partial_response_header(
    start: u64,
    end: u64,
    total_length: u64,
    content_type: &str,
    close_connection: bool,
) -> Vec<u8> {
    let content_length = end - start + 1;
    let mut response = Vec::with_capacity(256);

    response.extend_from_slice(b"HTTP/1.1 206 Partial Content\r\n");
    response.extend_from_slice(b"Accept-Ranges: bytes\r\n");

    // Content-Range: bytes start-end/total
    response.extend_from_slice(b"Content-Range: bytes ");
    response.extend_from_slice(start.to_string().as_bytes());
    response.extend_from_slice(b"-");
    response.extend_from_slice(end.to_string().as_bytes());
    response.extend_from_slice(b"/");
    response.extend_from_slice(total_length.to_string().as_bytes());
    response.extend_from_slice(b"\r\n");

    // Content-Length
    response.extend_from_slice(b"Content-Length: ");
    response.extend_from_slice(content_length.to_string().as_bytes());
    response.extend_from_slice(b"\r\n");

    // Content-Type
    response.extend_from_slice(b"Content-Type: ");
    response.extend_from_slice(content_type.as_bytes());
    response.extend_from_slice(b"\r\n");

    // Connection
    if close_connection {
        response.extend_from_slice(b"Connection: close\r\n");
    } else {
        response.extend_from_slice(b"Connection: keep-alive\r\n");
    }

    response.extend_from_slice(b"\r\n");
    response
}

/// 416 Range Not Satisfiable レスポンスを構築 (RFC 7233 Section 4.4)
// 単体テストのみで使用（静的配信の 416 は `proxy::sendfile::build_h1_static_head` が作る。F-286）
#[cfg(test)]
pub(crate) fn build_range_not_satisfiable_response(content_length: u64) -> Vec<u8> {
    let mut response = Vec::with_capacity(128);
    response.extend_from_slice(b"HTTP/1.1 416 Range Not Satisfiable\r\n");
    response.extend_from_slice(b"Content-Range: bytes */");
    response.extend_from_slice(content_length.to_string().as_bytes());
    response.extend_from_slice(b"\r\n");
    response.extend_from_slice(b"Content-Length: 0\r\n");
    response.extend_from_slice(b"Connection: close\r\n\r\n");
    response
}

/// TE ヘッダー解析結果 (RFC 7230 Section 4.3)
#[derive(Debug, Clone, Default)]
pub struct TeHeader {
    /// trailers をサポートするか
    pub supports_trailers: bool,
    /// サポートする転送エンコーディング（chunked以外）
    pub encodings: Vec<String>,
}

/// TE ヘッダーをパース (RFC 7230 Section 4.3)
///
/// TE ヘッダーはHop-by-hopであり、クライアントがサポートする転送エンコーディングと
/// トレーラーのサポートを示します。
///
/// # Arguments
/// * `te_header` - TEヘッダーの値
///
/// # Returns
/// `TeHeader` 構造体
pub(crate) fn parse_te_header(te_header: &[u8]) -> TeHeader {
    let mut result = TeHeader::default();

    let te_str = match std::str::from_utf8(te_header) {
        Ok(s) => s,
        Err(_) => return result,
    };

    for part in te_str.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }

        // 品質値を除去 (e.g., "gzip;q=0.5" -> "gzip")
        let encoding = part.split(';').next().unwrap_or(part).trim();

        if encoding.eq_ignore_ascii_case("trailers") {
            result.supports_trailers = true;
        } else if !encoding.eq_ignore_ascii_case("chunked") {
            // chunkedはTE経由で指定すべきではないが、無害なのでスキップ
            result.encodings.push(encoding.to_string());
        }
    }

    result
}

/// リクエストからRangeヘッダーを取得
// 単体テストのみで使用（実装済み RFC/ユーティリティヘルパー）
#[cfg(test)]
pub(crate) fn get_range_header(headers: &[(impl AsRef<[u8]>, impl AsRef<[u8]>)]) -> Option<&[u8]> {
    headers
        .iter()
        .find(|(name, _)| name.as_ref().eq_ignore_ascii_case(b"range"))
        .map(|(_, value)| value.as_ref())
}

/// Accept-Ranges: bytes ヘッダーを追加するかチェック
///
/// 静的ファイル配信時にクライアントにRangeリクエストサポートを通知
// 単体テストのみで使用（実装済み RFC/ユーティリティヘルパー）
#[cfg(test)]
pub(crate) fn should_advertise_accept_ranges(method: &[u8]) -> bool {
    // GETとHEADでのみAccept-Rangesを通知
    method.eq_ignore_ascii_case(b"GET") || method.eq_ignore_ascii_case(b"HEAD")
}

/// Chunkedエンコードされたボディをデコードして生のデータを抽出
///
/// RFC 7230 Section 4.1に準拠した簡易的なChunkedデコーダ。
/// Transfer-Encoding: chunked 形式のボディから、生のデータを抽出します。
// HTTP/2 の上流への中継・ハンドラ・Wasm の本文フェーズとローカル応答が使う
// 圧縮する応答の本文（chunked の上流。B-244 の後）も使う
#[cfg(any(
    feature = "http2",
    feature = "handler",
    feature = "wasm",
    feature = "compression"
))]
pub(crate) fn decode_chunked_body(chunked_data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(chunked_data.len());
    let mut pos = 0;

    while pos < chunked_data.len() {
        // チャンクサイズを読み取り（16進数）
        let size_start = pos;
        while pos < chunked_data.len() && chunked_data[pos] != b'\r' {
            pos += 1;
        }

        if pos >= chunked_data.len() {
            break;
        }

        // チャンクサイズを解析
        let size_str = match std::str::from_utf8(&chunked_data[size_start..pos]) {
            Ok(s) => s.trim(),
            Err(_) => break,
        };

        // チャンク拡張（;以降）を除去
        let size_str = size_str.split(';').next().unwrap_or(size_str);

        // B-315: 長さは飽和させる（`ffffffffffffffff` で `pos + chunk_size` が折り返し、`end < pos` の切り出しで
        // panic していた。F55）
        let chunk_size = match u64::from_str_radix(size_str, 16) {
            Ok(s) => usize::try_from(s).unwrap_or(usize::MAX),
            Err(_) => break,
        };

        // 終端チャンク（サイズ0）
        if chunk_size == 0 {
            break;
        }

        // \r\n をスキップ
        pos += 2;
        if pos >= chunked_data.len() {
            break;
        }

        // チャンクデータをコピー
        let end = std::cmp::min(pos.saturating_add(chunk_size), chunked_data.len());
        result.extend_from_slice(&chunked_data[pos..end]);
        pos = end;

        // チャンク終端の \r\n をスキップ
        if pos + 2 <= chunked_data.len() {
            pos += 2;
        }
    }

    result
}

/// 終端まで揃った chunked の本文の枠を解く。枠が壊れている・終端が無ければ `None`（キャッシュへ保存する
/// 応答の本文。上流から中継するときと同じデコーダで読む。F-257）
#[cfg(feature = "cache")]
pub(crate) fn decode_complete_chunked(data: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = ChunkedDecoder::new_unlimited();
    let mut out = Vec::with_capacity(data.len());
    let mut input = data;
    while !input.is_empty() {
        let span = decoder.next_data_span(input);
        out.extend_from_slice(&input[span.data_start..span.data_start + span.data_len]);
        if span.complete {
            return Some(out);
        }
        if span.limit_exceeded {
            return None;
        }
        input = &input[span.consumed..];
    }
    None
}

// ====================
// HTTPヘッダー検証（Header Injection防止）
// ====================
//
// httparseがパースしたヘッダーを再検証し、不正な文字を含む
// ヘッダーを除外することで、HTTP Request Smuggling攻撃を防止します。
// 多層防御（Defense in Depth）の原則に基づく追加チェックです。
// ====================

/// ヘッダー名が有効か検証（RFC 7230 token準拠）
///
/// token = 1*tchar
/// tchar = "!" / "#" / "$" / "%" / "&" / "'" / "*" / "+" / "-" / "." /
///         "^" / "_" / "`" / "|" / "~" / DIGIT / ALPHA
#[inline]
pub(crate) fn is_valid_header_name(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(|&b| TCHAR[b as usize])
}

// 応答の 1 ヘッダごとに全バイトを見るので、1 バイトの判定は表引きにする
static TCHAR: [bool; 256] = {
    let mut table = [false; 256];
    let mut b = 0;
    while b < 256 {
        table[b] = matches!(b as u8,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' |
            b'^' | b'_' | b'`' | b'|' | b'~' |
            b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
        );
        b += 1;
    }
    table
};

#[cfg(test)]
mod header_name_tests {
    use super::*;

    /// 表が RFC 9110 の tchar と全バイトで一致すること。
    #[test]
    fn header_name_table_is_exactly_tchar() {
        let tchar: &[u8] =
            b"!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        for b in 0..=255u8 {
            assert_eq!(
                is_valid_header_name(&[b]),
                tchar.contains(&b),
                "byte {b:#x}"
            );
        }
        assert!(!is_valid_header_name(b""));
        assert!(is_valid_header_name(b"x-a"));
        assert!(!is_valid_header_name(b"x a"));
    }
}

/// ヘッダー値が有効か検証（Header Injection防止）
///
/// RFC 7230 field-value に基づき、以下を禁止:
/// - CR (\r): ヘッダーインジェクションの主要ベクトル
/// - LF (\n): ヘッダーインジェクションの主要ベクトル
/// - NUL (0x00): セキュリティ上の理由
///
/// obs-fold（折り返しヘッダー）は許容しない方針とする。
/// これにより、プロキシとバックエンド間の解釈の違いを悪用した
/// HTTP Request Smuggling攻撃を防止する。
///
/// ## 実装詳細
///
/// `memchr`クレートのSIMD最適化された`memchr3`関数を使用して、
/// 3つの禁止文字（CR, LF, NUL）を並列に検索します。
///
/// - AVX2対応CPUでは32バイト単位で並列検査
/// - SSE2対応CPUでは16バイト単位で並列検査
/// - 小さな入力では自動的に最適なフォールバックを選択
///
/// これにより、大きなヘッダー値（Cookie、Authorization等）の
/// 検証パフォーマンスが向上します。
#[inline]
pub(crate) fn is_valid_header_value(value: &[u8]) -> bool {
    // memchr3: 3つの文字を一度に検索（SIMD最適化）
    // いずれかの禁止文字が見つかった場合はSome(位置)を返す
    // 見つからなければNone -> 有効なヘッダー値
    memchr3(b'\r', b'\n', 0, value).is_none()
}

/// HTTP/1.1 の応答の head にそのまま書いてよいフィールドか（名前が token、値に CR・LF・NUL が無い）。
///
/// B-318: ハンドラ・Proxy-Wasm・上流の HTTP/2 の応答のヘッダは任意のバイトを持ち得るので、HTTP/1.1 へ書く
/// 直前に確かめて、満たさないものは書かない（応答の分割を防ぐ。F15・F30・F40）
#[cfg(any(feature = "handler", feature = "wasm"))]
#[inline]
pub(crate) fn is_writable_h1_field(name: &[u8], value: &[u8]) -> bool {
    is_valid_header_name(name) && is_valid_header_value(value)
}

/// HTTP/2・HTTP/3 のフィールドの値が RFC 9113 §8.2.1・RFC 9114 §4.2 の条件を満たすか:
/// NUL・LF・CR を含まず、空白（SP・HTAB）で始まらず終わらない。HPACK・QPACK は任意のバイトを運べるので、
/// HTTP/1.1 の上流へ渡すと要求の密輸になる（F-236 の F1・F2）。
///
/// 加えて HTAB 以外の制御文字（0x01〜0x1f・0x7f）も拒否する（RFC 9110 §5.5 の field-value に無い。HTTP/1.1 は
/// httparse が拒否していて、HTTP/2・HTTP/3 だけ ESC 等が上流とログへ届いていた。B-233）。
#[cfg(any(feature = "http2", feature = "http3"))]
#[inline]
pub(crate) fn is_valid_h2_field_value(value: &[u8]) -> bool {
    // 分岐の無い畳み込み（ベクトル化される。値は短いので早期脱出しない）
    let has_ctl = value.iter().fold(false, |acc, &b| {
        acc | ((b < 0x20) & (b != b'\t')) | (b == 0x7f)
    });
    !has_ctl
        && !matches!(value.first(), Some(b' ' | b'\t'))
        && !matches!(value.last(), Some(b' ' | b'\t'))
}

/// `:method` が token か（RFC 9110 §9.1）。
#[cfg(any(feature = "http2", feature = "http3"))]
#[inline]
pub(crate) fn is_valid_method(method: &[u8]) -> bool {
    is_valid_header_name(method)
}

/// Content-Length の値を厳密に読む（RFC 9110 §8.6: `1*DIGIT`。前後の SP・HTAB だけ許す）。
///
/// B-315: `str::parse` は `+5` を受け付け（`trim` は Unicode の空白も外す）、上流（`+5` を拒否する実装）と本文の
/// 長さの解釈が食い違って要求の密輸の足がかりになっていた（F17）。数字以外・空・桁あふれは `None`。
pub(crate) fn parse_content_length(value: &[u8]) -> Option<u64> {
    let v = trim_ascii_whitespace(value);
    if v.is_empty() || v.len() > 20 {
        return None;
    }
    let mut n: u64 = 0;
    for &b in v {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(n)
}

/// HTTP/2・HTTP/3 の要求の `content-length` のフィールドの値を読む（B-556。RFC 9110 §8.6）。値は `1*DIGIT`（前後の
/// SP・HTAB だけ許す）。同じ数を `,` で並べた値（`5, 5`。前段が重複したフィールドをつないだもの）は 1 つの数として
/// 受ける。数字以外・空の要素・異なる数の並び・u64 を超える値は `None`（不正な要求）。確保しない
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) fn parse_content_length_field(value: &[u8]) -> Option<u64> {
    let mut out = None;
    for part in value.split(|&b| b == b',') {
        let n = parse_content_length(part)?;
        if out.is_some_and(|prev| prev != n) {
            return None;
        }
        out = Some(n);
    }
    out
}

/// `Redirect` のルートの `Location` を作る（HTTP/1.1・HTTP/2・HTTP/3 で共通）。
///
/// - `$request_uri` は要求のパス全体、`$path` はルートの接頭辞を除いた残り。
/// - B-322: `$path` は空でなければ必ず `/` で始める。接頭辞が `/` で終わる（`path = "/"` のルート等）と残りが
///   `/` で始まらず、`/@evil.com` が `https://new.example.com@evil.com`（別のホスト）になっていた（F56）。
/// - `preserve_path` なら残りを後ろに足す（`/` を 1 つにまとめる）。
/// - B-387: 要求から取った値の先頭の `/`・`\` の並びは 1 つの `/` にし、設定がプロトコル相対（`//` で始まる）で
///   なければ結果も `//`・`/\` で始めない。`/legacy//evil.com` の残り `//evil.com` が `Location: //evil.com`
///   （別のホスト）になっていた。変数は 1 回の走査で置き換える（差し込んだ値の中の `$path` を置き換え直さない）。
pub(crate) fn build_redirect_url(
    redirect_url: &str,
    path_str: &str,
    prefix_str: &str,
    preserve_path: bool,
) -> String {
    let stripped = if !prefix_str.is_empty() && path_str.starts_with(prefix_str) {
        &path_str[prefix_str.len()..]
    } else {
        path_str
    };
    let sub_buf;
    let sub_path = if stripped.is_empty() {
        stripped
    } else if let Some(s) = single_leading_slash(stripped) {
        s
    } else {
        sub_buf = format!("/{}", stripped.trim_start_matches(['/', '\\']));
        &sub_buf
    };
    let uri_buf;
    let request_uri = match single_leading_slash(path_str) {
        Some(s) => s,
        None if path_str.is_empty() => path_str,
        None => {
            uri_buf = format!("/{}", path_str.trim_start_matches(['/', '\\']));
            &uri_buf
        }
    };
    let mut final_url = String::with_capacity(redirect_url.len() + request_uri.len());
    let mut rest = redirect_url;
    while let Some(i) = rest.find('$') {
        final_url.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(r) = tail.strip_prefix("$request_uri") {
            final_url.push_str(request_uri);
            rest = r;
        } else if let Some(r) = tail.strip_prefix("$path") {
            final_url.push_str(sub_path);
            rest = r;
        } else {
            final_url.push('$');
            rest = &tail[1..];
        }
    }
    final_url.push_str(rest);
    if preserve_path && !sub_path.is_empty() {
        if final_url.ends_with('/') {
            final_url.push_str(&sub_path[1..]);
        } else {
            final_url.push_str(sub_path);
        }
    }
    // 設定そのものがプロトコル相対でなければ、結果の先頭の `/`・`\` の並び（`/$path` 等で値と重なったもの）も
    // 1 つにする
    let template_protocol_relative =
        matches!(redirect_url.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..]);
    if !template_protocol_relative && single_leading_slash(&final_url).is_none() {
        let body = final_url.trim_start_matches(['/', '\\']);
        if body.len() + 1 < final_url.len() {
            final_url = format!("/{body}");
        }
    }
    final_url
}

/// `s` が `/` 1 つで始まり、その後ろが `/`・`\` でなければ `Some(s)`（B-387）。
fn single_leading_slash(s: &str) -> Option<&str> {
    match s.as_bytes() {
        [b'/', b'/' | b'\\', ..] => None,
        [b'/', ..] => Some(s),
        _ => None,
    }
}

/// 静的配信の要求のサブパス（先頭の `/` を外したもの）を、ドキュメントルートへそのまま足してよいか（B-396）。
///
/// Windows では `C:/...`・`C:\\...` が `PathBuf::push` でドキュメントルートを丸ごと置き換え、ルートの外のファイルの
/// 有無が 403 と 404 の違いで見えた。Windows ではドライブ・代替データストリームの `:` と `\\` を含むものを断る
/// （`/` で始まらず `:`・`\\` を含まなければ接頭辞・ルートの無い相対パスになる）。unix は `/` で始まらなければ相対。
/// `..` は呼び出し側が先に断っている。
#[inline]
pub(crate) fn is_plain_relative_subpath(sub: &str) -> bool {
    if cfg!(windows) {
        windows_plain_relative(sub)
    } else {
        !sub.starts_with('/')
    }
}

// B-419: ルートは `//` を潰さずに選ぶ（`path_normalization = "base"` の既定。`//admin/x` は `/admin/*` に当たらない）。
// 静的配信がファイルの解決で `//` を潰すと、狭いルートの制限（`[route.security]`・JWT・Wasm）を外れて来た要求に広いルートの
// 下の同じファイルを返した。空のセグメントのあるパスは配信しない（`merge_slashes` ならルートの前に潰れている）
/// Whether the path part of a request target (before `?`) has an empty segment (`//`).
#[inline]
pub(crate) fn path_has_empty_segment(target: &str) -> bool {
    let path = target.find('?').map_or(target, |q| &target[..q]);
    path.contains("//")
}

/// Windows のパスとして接頭辞（ドライブ・UNC）もルートも無い相対パスか（B-396）
#[inline]
fn windows_plain_relative(sub: &str) -> bool {
    !sub.starts_with('/') && !sub.bytes().any(|b| b == b':' || b == b'\\')
}

/// HTTP/1.1 の要求先を origin 形式の範囲にする（RFC 9112 §3.2）。
///
/// - origin 形式（`/` で始まる）: そのまま
/// - 絶対形式（`http://host/path`・`https://...`）: authority の後ろのパスの部分（パスの無い絶対形式は `None`）
/// - OPTIONS の `*`: そのまま
/// - それ以外と、CONNECT（要求先の形によらない）: `None`（呼び出し側は 400）
///
/// B-317: HTTP/1.1 の CONNECT のトンネルは持たないので、authority 形式（`host:443`・`x/admin`）を
/// 通常の要求として通さない（ルートの照合は catch-all にしか合わず、上流は `/admin` と読んでいた。F18）
///
/// B-941: パスの在る CONNECT（`CONNECT /path`・`CONNECT http://host/path`）も通さない（RFC 9112 §3.2.3: CONNECT の要求先は
/// authority 形式だけ）。以前は、認可とルートはパスで評価するのに、メッシュの HTTP/2 の上流へはパスの無い CONNECT を送った。
/// 上流の CONNECT への 2xx はトンネルの成立で、長さの無い応答として読むこともできない
///
/// B-373: `#` を含む要求先・UTF-8 でない要求先も `None`（[`request_target_is_clean`]）。
pub(crate) fn origin_form_target(method: &[u8], target: &[u8]) -> Option<std::ops::Range<usize>> {
    if method == b"CONNECT" || !request_target_is_clean(target) {
        return None;
    }
    if target.first() == Some(&b'/') || (target == b"*" && method.eq_ignore_ascii_case(b"OPTIONS"))
    {
        return Some(0..target.len());
    }
    let rest = if target.len() >= 7 && target[..7].eq_ignore_ascii_case(b"http://") {
        7
    } else if target.len() >= 8 && target[..8].eq_ignore_ascii_case(b"https://") {
        8
    } else {
        return None;
    };
    // authority の後ろの最初の `/`（クエリだけの `http://h?x` は不正として断る）
    let slash = target[rest..]
        .iter()
        .position(|&b| b == b'/' || b == b'?')?;
    if target[rest + slash] != b'/' {
        return None;
    }
    Some(rest + slash..target.len())
}

/// 要求先にフラグメント（`#`）が無く、UTF-8 として読めるか（B-373）。
///
/// `#` は要求先の文法に無い（RFC 9112 §3.2・RFC 9113 §8.3.1・RFC 9114 §4.3.1）。ルートの照合・メッシュの RBAC は
/// `/admin#x` を `/admin` と見ないのに、上流の多くは `#` から後ろを捨てて `/admin` として処理する（Envoy も断る）。
/// UTF-8 でない要求先は、ルートの照合が置換文字で読み、上流への要求・キャッシュのキーは `/` に置き換えていた。
#[inline]
pub(crate) fn request_target_is_clean(target: &[u8]) -> bool {
    !target.contains(&b'#') && std::str::from_utf8(target).is_ok()
}

/// `:path` に空白・制御文字（0x00〜0x20・0x7F）が無いか（要求行に書いたとき分割されない）。
/// `#` を含むもの・UTF-8 でないものも断る（[`request_target_is_clean`]。B-373）。
///
/// 1 回の走査で見る（HTTP/2・HTTP/3 の要求ごと。ASCII だけの要求先は UTF-8 として正しいので、0x80 以上の
/// バイトがあるときだけ UTF-8 を検査する。F-323）。
#[cfg(any(feature = "http2", feature = "http3"))]
#[inline]
pub(crate) fn is_valid_request_target(path: &[u8]) -> bool {
    let mut non_ascii = false;
    for &b in path {
        if b <= 0x20 || b == 0x7f || b == b'#' {
            return false;
        }
        non_ascii |= b >= 0x80;
    }
    !path.is_empty() && (!non_ascii || std::str::from_utf8(path).is_ok())
}

// ====================
// Transfer-Encoding: chunked 検出（改善版）
// ====================

/// ASCIIの空白（スペース・タブ）をアロケーションなしでトリムする
#[inline]
fn trim_ascii_whitespace(s: &[u8]) -> &[u8] {
    let start = s
        .iter()
        .position(|&b| b != b' ' && b != b'\t')
        .unwrap_or(s.len());
    let s = &s[start..];
    let end = s
        .iter()
        .rposition(|&b| b != b' ' && b != b'\t')
        .map(|i| i + 1)
        .unwrap_or(0);
    &s[..end]
}

/// リクエスト本文フレーミングの分類結果（B-23: スマグリング防御）
///
/// `Ok(is_chunked)` … 受理可能。`is_chunked` が真なら chunked 転送。
/// `Err(reason)` … RFC 7230 §3.3.3 違反 or 曖昧フレーミング。呼び出し側は 400 で拒否する。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RequestFraming {
    /// Content-Length ベース（または本文なし）
    ContentLength,
    /// Transfer-Encoding: chunked ベース
    Chunked,
}

/// リクエストのフレーミングを RFC 7230 §3.3.3 準拠で分類し、スマグリング要因を拒否する。
///
/// HTTP リクエストスマグリング（CL.TE / TE.CL）は、フロントエンド（Veil）とバックエンドが
/// 本文長を別々に解釈することで発生する。それを不可能にするため、曖昧・不正なフレーミングは
/// **転送前に一律 400 で拒否**する。検査項目:
///
/// - **複数 Content-Length** ヘッダー → 拒否（RFC 7230 §3.3.2）。
/// - **Content-Length と Transfer-Encoding の同時指定** → 拒否（CL の値に関わらず。
///   `Content-Length: 0` + `Transfer-Encoding: chunked` も含む＝B-23 で塞いだ取りこぼし）。
/// - **Transfer-Encoding があるが最終エンコーディングが chunked でない** → 本文長を確定
///   できずスマグリングの温床になるため拒否（リクエストで許可される TE は chunked のみ）。
///
/// ヘッダーは `(name, value)` のイテレータで受け取り、1 パス・ゼロアロケーションで判定する。
pub(crate) fn classify_request_framing<'a>(
    headers: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
) -> Result<RequestFraming, &'static str> {
    let mut content_length_count = 0usize;
    let mut has_transfer_encoding = false;
    // 全 Transfer-Encoding ヘッダーをカンマ区切りで走査したときの「最終の非空トークン」が
    // chunked かどうか（複数 TE ヘッダーは連結相当として扱う）。
    let mut last_te_token_is_chunked = false;

    for (name, value) in headers {
        if name.eq_ignore_ascii_case(b"content-length") {
            content_length_count += 1;
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            has_transfer_encoding = true;
            for part in value.split(|&b| b == b',') {
                let token = trim_ascii_whitespace(part);
                if !token.is_empty() {
                    last_te_token_is_chunked = token.eq_ignore_ascii_case(b"chunked");
                }
            }
        }
    }

    if content_length_count > 1 {
        return Err("multiple Content-Length headers");
    }
    if content_length_count == 1 && has_transfer_encoding {
        return Err("Content-Length and Transfer-Encoding both present");
    }
    if has_transfer_encoding {
        if !last_te_token_is_chunked {
            return Err("Transfer-Encoding without terminal chunked");
        }
        return Ok(RequestFraming::Chunked);
    }
    Ok(RequestFraming::ContentLength)
}

/// URLデコード（シンプルな実装）
///
/// %XX形式のエンコードされた文字をデコードします。
pub fn url_decode(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '%' {
            if let (Some(d1), Some(d2)) = (chars.next(), chars.next()) {
                if let (Some(n1), Some(n2)) = (d1.to_digit(16), d2.to_digit(16)) {
                    let byte = (n1 << 4 | n2) as u8;
                    result.push(byte as char);
                    continue;
                }
            }
            result.push(ch);
            if let Some(d1) = chars.next() {
                result.push(d1);
            }
            if let Some(d2) = chars.next() {
                result.push(d2);
            }
        } else if ch == '+' {
            result.push(' ');
        } else {
            result.push(ch);
        }
    }

    result
}

// ====================
// HTTPレスポンスパーサー（httparse使用）
// ====================

/// httparseを使用したレスポンス解析結果
pub(crate) struct ParsedResponse {
    /// ステータスコード
    pub(crate) status_code: u16,
    /// ヘッダー終端位置（ボディ開始位置）
    pub(crate) header_len: usize,
    /// Content-Length（存在する場合）
    pub(crate) content_length: Option<usize>,
    /// Transfer-Encoding: chunked かどうか
    pub(crate) is_chunked: bool,
    /// Connection: close かどうか（HTTP/1.1ではデフォルトはkeep-alive）
    pub(crate) is_connection_close: bool,
    /// 本文の長さを決められない・食い違う（B-246: 値の違う複数の Content-Length、数でない Content-Length、
    /// Transfer-Encoding と Content-Length の両方）。中継すると応答の分割になるので 502 にして上流接続を捨てる
    pub(crate) framing_invalid: bool,
    /// Transfer-Encoding があるが最後の符号化が chunked でない（RFC 9112 §6.3: 接続の終わりまでが本文）
    pub(crate) te_not_chunked: bool,
}

/// 上流の応答の本文の区切り方（RFC 9112 §6.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponseBody {
    /// 本文なし（HEAD の応答・1xx・204・304。Content-Length があっても読まない。B-245）
    None,
    /// Content-Length の長さ
    Length(usize),
    /// chunked の終端まで
    Chunked,
    /// 接続の終わりまで（長さの指定が無い）。上流接続は再利用できず、クライアントも閉じて終わりを伝える
    UntilClose,
}

impl ParsedResponse {
    /// 要求が HEAD だったか（`is_head`）とステータスから、本文の区切り方を決める（B-244・B-245）。
    /// `framing_invalid` の応答は呼び出し側が先に 502 にする。
    pub(crate) fn body(&self, is_head: bool) -> ResponseBody {
        if is_head
            || (100..200).contains(&self.status_code)
            || matches!(self.status_code, 204 | 304)
        {
            ResponseBody::None
        } else if self.is_chunked {
            ResponseBody::Chunked
        } else if self.te_not_chunked {
            ResponseBody::UntilClose
        } else if let Some(cl) = self.content_length {
            ResponseBody::Length(cl)
        } else {
            ResponseBody::UntilClose
        }
    }
}

/// 要求の先頭行が HEAD か（応答の本文の有無に使う。B-245）。
#[inline]
pub(crate) fn request_is_head(request: &[u8]) -> bool {
    request.starts_with(b"HEAD ")
}

/// Transfer-Encoding の値の最後の符号化が chunked か（応答の本文の区切り。RFC 9112 §6.3）。
fn te_final_is_chunked(value: &[u8]) -> bool {
    value
        .rsplit(|&b| b == b',')
        .map(trim_ascii_whitespace)
        .find(|t| !t.is_empty())
        .is_some_and(|t| t.eq_ignore_ascii_case(b"chunked"))
}

/// 上流の応答の Content-Length・Transfer-Encoding から本文の区切りを決める（B-246。HTTP/1.1 の各経路と
/// HTTP/3 の上流で共有する）。
#[derive(Default)]
pub(crate) struct FramingHeaders {
    content_length: Option<usize>,
    invalid: bool,
    has_te: bool,
    chunked: bool,
}

/// [`FramingHeaders::finish`] の結果。
pub(crate) struct Framing {
    /// Transfer-Encoding があれば `None`（RFC 9112 §6.3: TE が CL に優先する）
    pub(crate) content_length: Option<usize>,
    /// Transfer-Encoding の最後が chunked
    pub(crate) chunked: bool,
    /// Transfer-Encoding があるが最後が chunked でない（接続の終わりで区切る）
    pub(crate) te_not_chunked: bool,
    /// 区切りを決められない（Content-Length が数でない・値の違うものが複数ある・TE と CL の併記）
    pub(crate) invalid: bool,
}

impl FramingHeaders {
    /// Content-Length の値を 1 つ足す（全部見る。`+5` のような符号付きは数と認めない）。
    pub(crate) fn content_length(&mut self, value: &[u8]) {
        let v = trim_ascii_whitespace(value);
        let parsed = if !v.is_empty() && v.iter().all(u8::is_ascii_digit) {
            std::str::from_utf8(v)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
        } else {
            None
        };
        match (parsed, self.content_length) {
            (None, _) => self.invalid = true,
            (Some(n), Some(prev)) if n != prev => self.invalid = true,
            (Some(n), _) => self.content_length = Some(n),
        }
    }

    /// Transfer-Encoding の値を 1 つ足す（複数行は並べた順に連結したものとみなし、最後の行の最後が効く）。
    pub(crate) fn transfer_encoding(&mut self, value: &[u8]) {
        self.has_te = true;
        self.chunked = te_final_is_chunked(value);
    }

    pub(crate) fn finish(self) -> Framing {
        // 両方ある応答は応答の分割の試みであり得るので誤りとして扱う（上流の Content-Length で切ると、
        // 残りが次の要求の応答になる）
        let invalid = self.invalid || (self.has_te && self.content_length.is_some());
        Framing {
            content_length: if self.has_te {
                None
            } else {
                self.content_length
            },
            chunked: self.chunked,
            te_not_chunked: self.has_te && !self.chunked,
            invalid,
        }
    }
}

/// バックエンド応答バッファ先頭の 1xx 中間応答を読み捨てる（B-11）。
///
/// RFC 9110 §15.2: 1xx（情報）応答は最終応答に先行する中間応答で、ボディを持たない。
/// 本プロキシは `Expect: 100-continue` に対して自ら 100 を応答し、リクエストボディを
/// 無条件に転送するため、バックエンド由来の中間応答（100 Continue / 103 Early Hints 等）は
/// クライアントへ転送せず読み捨てる。101 Switching Protocols のみ最終応答として扱う
/// （WebSocket 等のアップグレード応答）。
///
/// 中間応答のヘッド（`\r\n\r\n` まで）を drain した後、呼び出し側は通常どおり
/// [`parse_http_response`] で最終応答を解析すればよい（中間応答のヘッドだけが先行到着した
/// 場合はバッファが空になり、呼び出し側の読み取りループが継続する）。
pub(crate) fn drain_interim_responses(accumulated: &mut Vec<u8>) {
    while let Some(parsed) = parse_http_response(accumulated) {
        if (100..=199).contains(&parsed.status_code) && parsed.status_code != 101 {
            accumulated.drain(..parsed.header_len);
        } else {
            break;
        }
    }
}

/// HTTPレスポンスをhttparseで解析
///
/// httparseを使用することで以下のメリットがある:
/// - RFC準拠の堅牢なパース
/// - \r\n と \n の両方に対応
/// - ヘッダー折り返し（obs-fold）の処理
/// - 不正なHTTPレスポンスの検出
pub(crate) fn parse_http_response(data: &[u8]) -> Option<ParsedResponse> {
    let mut headers_storage = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers_storage);

    match response.parse(data) {
        Ok(Status::Complete(header_len)) => {
            let status_code = response.code.unwrap_or(502);

            let mut framing = FramingHeaders::default();
            for h in response.headers.iter() {
                if h.name.eq_ignore_ascii_case("content-length") {
                    framing.content_length(h.value);
                } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
                    framing.transfer_encoding(h.value);
                }
            }
            let framing = framing.finish();

            // Connection: close をチェック（HTTP/1.1ではデフォルトはkeep-alive）
            let is_connection_close = response
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("connection"))
                .map(|h| {
                    // アロケーションなしでトリムして比較
                    trim_ascii_whitespace(h.value).eq_ignore_ascii_case(b"close")
                })
                .unwrap_or(false);

            Some(ParsedResponse {
                status_code,
                header_len,
                content_length: framing.content_length,
                is_chunked: framing.chunked,
                is_connection_close,
                framing_invalid: framing.invalid,
                te_not_chunked: framing.te_not_chunked,
            })
        }
        Ok(Status::Partial) => None, // データ不足
        Err(_) => None,              // パースエラー（`response_head_invalid` で見分ける）
    }
}

/// Whether the bytes received so far can never become a valid response head (malformed, or more headers than the
/// parser accepts).
///
/// `parse_http_response` returns `None` both for "not complete yet" and for these, so callers check this before
/// reading more; otherwise they waited for the header size limit or the read timeout (B-234). Only call it after
/// `parse_http_response` returned `None` (it parses again).
pub(crate) fn response_head_invalid(data: &[u8]) -> bool {
    let mut headers_storage = [httparse::EMPTY_HEADER; 64];
    httparse::Response::new(&mut headers_storage)
        .parse(data)
        .is_err()
}

// ====================
// Chunked Transfer Encoding パーサー（RFC 7230 Section 4.1 準拠）
// ====================
//
// Chunked-Bodyの構文:
//   chunked-body   = *chunk last-chunk trailer-part CRLF
//   chunk          = chunk-size [ chunk-ext ] CRLF chunk-data CRLF
//   chunk-size     = 1*HEXDIG
//   last-chunk     = 1*("0") [ chunk-ext ] CRLF
//   trailer-part   = *( header-field CRLF )
//
// トレーラーが存在する場合でも正確に終端を検出するために
// ステートマシンベースのパーサーを使用します。
// ====================

/// Chunkedデコーダの状態
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ChunkedState {
    /// チャンクサイズの16進数を読み取り中
    ReadingChunkSize,
    /// チャンク拡張（;以降）を読み取り中（サイズ行の終わりまでスキップ）
    ReadingChunkExtension,
    /// チャンクサイズ行の\r後、\nを期待
    ExpectingChunkSizeLF,
    /// チャンクデータを読み取り中（残りバイト数をchunk_remainingで追跡）
    ReadingChunkData,
    /// チャンクデータ後の\rを期待
    ExpectingChunkDataCR,
    /// チャンクデータ後の\nを期待
    ExpectingChunkDataLF,
    /// トレーラーヘッダーまたは終端の空行を読み取り中
    /// 空行（\r\n）で完了、それ以外はトレーラーヘッダー
    ReadingTrailerLine,
    /// トレーラー行または終端の\r後、\nを期待
    ExpectingTrailerLF,
    /// 転送完了
    Complete,
    /// サイズ制限超過（DoS対策）
    SizeLimitExceeded,
    /// フレーミングが RFC 9112 §7.1 に合わない（厳格モードのみ。F-236 の再走査の F5）
    Invalid,
}

/// Chunkedデコーダのフィード結果
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ChunkedFeedResult {
    /// まだ転送中
    Continue,
    /// 転送完了
    Complete,
    /// サイズ制限超過
    SizeLimitExceeded,
    /// フレーミングが不正（厳格モードのみ）
    Invalid,
}

/// [`ChunkedDecoder::next_data_span`] の戻り値。
///
/// 入力バッファ内に最初に現れた「連続したボディデータ範囲」と、フレーミングの進行状況を
/// スカラのみで表す（ヒープ確保なし・`Copy`）。ストリーミング転送（F-32）で、読み取り
/// バッファのサブスライスを中間 `Vec` なしに下流へそのまま送出するために使う。
// ストリーミング転送（F-32）の http2 / http3 経路と、本文を溜めるハンドラ・Wasm の経路（B-372）、
// キャッシュへ保存する応答の本文（F-257）
#[cfg(any(
    feature = "http2",
    feature = "http3",
    feature = "handler",
    feature = "wasm",
    feature = "cache"
))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkedSpan {
    /// 入力スライス内のボディデータ開始オフセット。
    pub(crate) data_start: usize,
    /// ボディデータ長。0 ならこの呼び出しではデータが出現しなかった（フレーミングのみ消費）。
    pub(crate) data_len: usize,
    /// 入力スライスから消費したバイト数（フレーミングバイトを含む）。
    /// 呼び出し側は `input[consumed..]` で再度呼び出してループする。
    pub(crate) consumed: usize,
    /// この呼び出しで終端（0 サイズチャンク + トレーラー終端）に達したか。
    pub(crate) complete: bool,
    /// `max_body_size` 設定時、累積ボディサイズが上限を超えたか。厳格モードの不正なフレーミングも
    /// ここに立てる（どちらも転送を打ち切る）。
    pub(crate) limit_exceeded: bool,
}

/// Chunked転送デコーダ（ステートマシン）
///
/// RFC 7230 Section 4.1に準拠し、トレーラーの有無にかかわらず
/// 正確に終端を検出します。
///
/// DoS対策として累積サイズの制限機能を持ちます。
#[derive(Debug, Clone)]
pub(crate) struct ChunkedDecoder {
    /// 現在の状態
    pub(crate) state: ChunkedState,
    /// 現在のチャンクの残りバイト数
    pub(crate) chunk_remaining: u64,
    /// チャンクサイズの解析中に蓄積する16進数値
    pub(crate) size_accumulator: u64,
    /// サイズに少なくとも1文字は含まれているか
    pub(crate) size_has_digit: bool,
    /// トレーラー行が空かどうか（終端検出用）
    pub(crate) trailer_line_empty: bool,
    /// 累積ボディサイズ（DoS対策）
    pub(crate) total_body_size: u64,
    /// 最大許容ボディサイズ（0の場合は制限なし）
    pub(crate) max_body_size: u64,
    /// 厳格モード（要求の本文。RFC 9112 §7.1 に合わないフレーミングを `Invalid` にする）。
    ///
    /// 要求の本文は veil が終端を決めて生のバイトを上流へ送るので、緩い解析だと上流と本文の境界の
    /// 解釈がずれ、後ろのバイトが上流で別の要求になる（要求の密輸。F-236 の再走査の F5）。
    /// 応答（上流から）は従来どおり緩く読む。
    pub(crate) strict: bool,
    /// チャンクサイズの後に空白（BWS）を読んだ（厳格モード。この後は `;` か CR だけ）
    pub(crate) size_ended: bool,
    /// 今のサイズの行の桁と空白の数（厳格モード。先頭の 0 も数える）
    pub(crate) size_line_len: u16,
    /// 本文全体のチャンク拡張のバイト数（厳格モード）
    pub(crate) ext_total: u32,
    /// 本文全体のトレーラの行のバイト数（厳格モード。行末の CRLF は数えない）
    pub(crate) trailer_total: u32,
}

/// 厳格モードのサイズの行（16 進の桁とその後の空白。先頭の 0 も数える）の上限。
/// B-372: 上限が無いと、本文を 1 バイトも数えないまま `0` の桁を送り続けられた
pub(crate) const MAX_CHUNK_SIZE_LINE: u16 = 64;
/// 厳格モードの本文全体のチャンク拡張の上限（hyper と同じ 16 KiB。B-372）
pub(crate) const MAX_CHUNK_EXTENSIONS: u32 = 16 * 1024;
/// 厳格モードの本文全体のトレーラの上限（B-372）
pub(crate) const MAX_CHUNK_TRAILERS: u32 = 16 * 1024;

impl ChunkedDecoder {
    /// 新しいChunkedDecoderを作成（サイズ制限付き）
    ///
    /// # Arguments
    /// * `max_body_size` - 最大許容ボディサイズ（0の場合は制限なし）
    pub(crate) fn new(max_body_size: u64) -> Self {
        Self {
            state: ChunkedState::ReadingChunkSize,
            chunk_remaining: 0,
            size_accumulator: 0,
            size_has_digit: false,
            trailer_line_empty: true,
            total_body_size: 0,
            max_body_size,
            strict: false,
            size_ended: false,
            size_line_len: 0,
            ext_total: 0,
            trailer_total: 0,
        }
    }

    /// 要求の本文用の厳格なデコーダ（[`ChunkedDecoder::strict`] 参照）
    pub(crate) fn new_request(max_body_size: u64) -> Self {
        Self {
            strict: true,
            ..Self::new(max_body_size)
        }
    }

    /// [`ChunkedDecoder::feed`] と同じだが、終端（または不正・上限超過）に達したとき、そのバイトまでの
    /// 消費バイト数も返す（`Continue` なら `data.len()`）。終端より後ろのバイトを上流へ送らないために使う。
    pub(crate) fn feed_counted(&mut self, data: &[u8]) -> (ChunkedFeedResult, usize) {
        let mut i = 0;
        while i < data.len() {
            if self.state == ChunkedState::ReadingChunkData && self.chunk_remaining > 0 {
                // チャンクのデータはまとめて読み進める（1 バイトずつ `feed_byte` に通すのと同じ結果。
                // B-369 でメッシュの要求の本文もこれで読むので、データの量に比例する費用を増やさない）
                let take = self.chunk_remaining.min((data.len() - i) as u64);
                self.chunk_remaining -= take;
                i += take as usize;
                if self.chunk_remaining == 0 {
                    self.state = ChunkedState::ExpectingChunkDataCR;
                }
                continue;
            }
            match self.feed_byte(data[i]) {
                ChunkedFeedResult::Continue => i += 1,
                result => return (result, i + 1),
            }
        }
        (ChunkedFeedResult::Continue, data.len())
    }

    #[inline]
    fn invalid(&mut self) -> ChunkedFeedResult {
        self.state = ChunkedState::Invalid;
        ChunkedFeedResult::Invalid
    }

    /// サイズに 16 進の 1 桁を足す（厳格モードでは桁あふれを不正にする）
    #[inline]
    fn push_size_digit(&mut self, d: u64) -> ChunkedFeedResult {
        if self.strict {
            self.size_line_len += 1;
            if self.size_ended
                || self.size_accumulator > (u64::MAX >> 4)
                || self.size_line_len > MAX_CHUNK_SIZE_LINE
            {
                return self.invalid();
            }
            self.size_accumulator = (self.size_accumulator << 4) | d;
        } else {
            self.size_accumulator = self.size_accumulator.saturating_mul(16).saturating_add(d);
        }
        self.size_has_digit = true;
        ChunkedFeedResult::Continue
    }

    /// 新しいChunkedDecoderを作成（制限なし - レスポンス用）
    pub(crate) fn new_unlimited() -> Self {
        Self::new(0)
    }

    /// 転送が完了したかどうかを確認（HTTP/3 の上流の経路と chunked_span_tests だけが使う）
    #[cfg(any(feature = "http3", all(test, feature = "http2")))]
    #[inline]
    pub(crate) fn is_complete(&self) -> bool {
        self.state == ChunkedState::Complete
    }

    /// データをフィードして状態を更新
    /// 完了またはサイズ制限超過の場合は適切な結果を返す
    pub(crate) fn feed(&mut self, data: &[u8]) -> ChunkedFeedResult {
        self.feed_counted(data).0
    }

    /// 1バイトを処理して状態を更新
    /// 完了またはサイズ制限超過の場合は適切な結果を返す
    #[inline]
    pub(crate) fn feed_byte(&mut self, byte: u8) -> ChunkedFeedResult {
        match self.state {
            ChunkedState::ReadingChunkSize => {
                match byte {
                    b'0'..=b'9' => return self.push_size_digit((byte - b'0') as u64),
                    b'a'..=b'f' => return self.push_size_digit((byte - b'a' + 10) as u64),
                    b'A'..=b'F' => return self.push_size_digit((byte - b'A' + 10) as u64),
                    b';' => {
                        if self.strict && !self.size_has_digit {
                            return self.invalid();
                        }
                        // チャンク拡張の開始
                        self.state = ChunkedState::ReadingChunkExtension;
                    }
                    b'\r' => {
                        self.state = ChunkedState::ExpectingChunkSizeLF;
                    }
                    b' ' | b'\t' if self.strict && self.size_has_digit => {
                        // chunk-ext の前の BWS（RFC 9112 §7.1.1）。この後は `;` か CR だけ
                        self.size_ended = true;
                        self.size_line_len += 1;
                        if self.size_line_len > MAX_CHUNK_SIZE_LINE {
                            return self.invalid();
                        }
                    }
                    _ => {
                        if self.strict {
                            return self.invalid();
                        }
                        // 不正な文字 - 回復のためスキップ（緩い解析）
                    }
                }
            }

            ChunkedState::ReadingChunkExtension => {
                // チャンク拡張はCRまでスキップ
                if byte == b'\r' {
                    self.state = ChunkedState::ExpectingChunkSizeLF;
                } else if self.strict {
                    self.ext_total += 1;
                    if byte == b'\n' || byte == 0 || self.ext_total > MAX_CHUNK_EXTENSIONS {
                        return self.invalid();
                    }
                }
            }

            ChunkedState::ExpectingChunkSizeLF => {
                if self.strict && (byte != b'\n' || !self.size_has_digit) {
                    return self.invalid();
                }
                self.size_ended = false;
                self.size_line_len = 0;
                if byte == b'\n' {
                    if !self.size_has_digit {
                        // サイズが解析できなかった場合、リセット
                        self.state = ChunkedState::ReadingChunkSize;
                    } else if self.size_accumulator == 0 {
                        // 最後のチャンク（サイズ0）- トレーラーセクションへ
                        self.state = ChunkedState::ReadingTrailerLine;
                        self.trailer_line_empty = true;
                    } else {
                        // 通常のチャンク - データセクションへ
                        // サイズ制限チェック（DoS対策）
                        if self.max_body_size > 0 {
                            let new_total =
                                self.total_body_size.saturating_add(self.size_accumulator);
                            if new_total > self.max_body_size {
                                self.state = ChunkedState::SizeLimitExceeded;
                                return ChunkedFeedResult::SizeLimitExceeded;
                            }
                            self.total_body_size = new_total;
                        }
                        self.chunk_remaining = self.size_accumulator;
                        self.state = ChunkedState::ReadingChunkData;
                    }
                    // 次のチャンクのためにリセット
                    self.size_accumulator = 0;
                    self.size_has_digit = false;
                } else {
                    // LFが来なかった - リセット（緩い解析）
                    self.state = ChunkedState::ReadingChunkSize;
                    self.size_accumulator = 0;
                    self.size_has_digit = false;
                }
            }

            ChunkedState::ReadingChunkData => {
                self.chunk_remaining = self.chunk_remaining.saturating_sub(1);
                if self.chunk_remaining == 0 {
                    self.state = ChunkedState::ExpectingChunkDataCR;
                }
            }

            ChunkedState::ExpectingChunkDataCR => {
                if byte == b'\r' {
                    self.state = ChunkedState::ExpectingChunkDataLF;
                } else if self.strict {
                    return self.invalid();
                } else {
                    // 不正な形式 - 次のチャンクを探す（緩い解析）
                    self.state = ChunkedState::ReadingChunkSize;
                }
            }

            ChunkedState::ExpectingChunkDataLF => {
                if byte == b'\n' {
                    self.state = ChunkedState::ReadingChunkSize;
                } else if self.strict {
                    return self.invalid();
                } else {
                    // 不正な形式 - リセット
                    self.state = ChunkedState::ReadingChunkSize;
                }
            }

            ChunkedState::ReadingTrailerLine => {
                match byte {
                    b'\r' => {
                        self.state = ChunkedState::ExpectingTrailerLF;
                    }
                    b'\n' | 0 if self.strict => return self.invalid(),
                    _ => {
                        // トレーラーヘッダーの内容
                        self.trailer_line_empty = false;
                        if self.strict {
                            self.trailer_total += 1;
                            if self.trailer_total > MAX_CHUNK_TRAILERS {
                                return self.invalid();
                            }
                        }
                    }
                }
            }

            ChunkedState::ExpectingTrailerLF => {
                if byte == b'\n' {
                    if self.trailer_line_empty {
                        // 空行 = 転送完了
                        self.state = ChunkedState::Complete;
                        return ChunkedFeedResult::Complete;
                    } else {
                        // トレーラーヘッダー行が完了、次の行へ
                        self.state = ChunkedState::ReadingTrailerLine;
                        self.trailer_line_empty = true;
                    }
                } else if self.strict {
                    return self.invalid();
                } else {
                    // 不正な形式だが、トレーラー読み取りを継続
                    self.state = ChunkedState::ReadingTrailerLine;
                    self.trailer_line_empty = false;
                }
            }

            ChunkedState::Complete => {
                return ChunkedFeedResult::Complete;
            }

            ChunkedState::SizeLimitExceeded => {
                return ChunkedFeedResult::SizeLimitExceeded;
            }

            ChunkedState::Invalid => {
                return ChunkedFeedResult::Invalid;
            }
        }
        ChunkedFeedResult::Continue
    }

    /// 入力バッファを処理し、最初に出現する「連続したボディデータ範囲」を 1 つだけ返す。
    ///
    /// ストリーミング転送（F-32）用のゼロコピー API。フレーミングバイト（チャンクサイズ・
    /// CRLF・トレーラー）は内部ステートマシンで消費し、`ReadingChunkData` 状態に入った
    /// 時点で、この入力スライス内に存在するデータの**連続 run** を 1 回の計算で求めて
    /// 返す（バイト単位ループや中間バッファを使わない）。返した [`ChunkedSpan`] の
    /// `data_start..data_start+data_len` は `input` のサブスライスなので、呼び出し側は
    /// それを下流へそのまま送出できる（コピーなし）。
    ///
    /// 呼び出し側は `consumed` バイトを処理済みとして `input[consumed..]` で再呼び出しし、
    /// `consumed == input.len()` になるまでループする。`complete`/`limit_exceeded` が立った
    /// 時点でループを終える。
    // ストリーミング転送（F-32）の http2 / http3 経路と、本文を溜めるハンドラ・Wasm の経路（B-372）、
    // キャッシュへ保存する応答の本文（F-257）
    #[cfg(any(
        feature = "http2",
        feature = "http3",
        feature = "handler",
        feature = "wasm",
        feature = "cache"
    ))]
    pub(crate) fn next_data_span(&mut self, input: &[u8]) -> ChunkedSpan {
        // 既に終端・制限超過に達していれば、これ以上入力を消費しない。
        match self.state {
            ChunkedState::Complete => {
                return ChunkedSpan {
                    data_start: 0,
                    data_len: 0,
                    consumed: 0,
                    complete: true,
                    limit_exceeded: false,
                };
            }
            ChunkedState::SizeLimitExceeded | ChunkedState::Invalid => {
                return ChunkedSpan {
                    data_start: 0,
                    data_len: 0,
                    consumed: 0,
                    complete: false,
                    limit_exceeded: true,
                };
            }
            _ => {}
        }

        let mut i = 0;
        while i < input.len() {
            if self.state == ChunkedState::ReadingChunkData {
                // データ run を一括で確定（ゼロコピー: スライス範囲のみ算出）。
                // chunk_remaining は ExpectingChunkSizeLF で >=1 が保証され、avail も >=1。
                let avail = input.len() - i;
                let take = (self.chunk_remaining as usize).min(avail);
                let data_start = i;
                self.chunk_remaining -= take as u64;
                i += take;
                if self.chunk_remaining == 0 {
                    self.state = ChunkedState::ExpectingChunkDataCR;
                }
                return ChunkedSpan {
                    data_start,
                    data_len: take,
                    consumed: i,
                    complete: false,
                    limit_exceeded: false,
                };
            }
            match self.feed_byte(input[i]) {
                ChunkedFeedResult::Continue => i += 1,
                ChunkedFeedResult::Complete => {
                    i += 1;
                    return ChunkedSpan {
                        data_start: 0,
                        data_len: 0,
                        consumed: i,
                        complete: true,
                        limit_exceeded: false,
                    };
                }
                ChunkedFeedResult::SizeLimitExceeded | ChunkedFeedResult::Invalid => {
                    i += 1;
                    return ChunkedSpan {
                        data_start: 0,
                        data_len: 0,
                        consumed: i,
                        complete: false,
                        limit_exceeded: true,
                    };
                }
            }
        }
        // 入力を使い切った（この呼び出しではデータ run が出現せず）。
        ChunkedSpan {
            data_start: 0,
            data_len: 0,
            consumed: i,
            complete: false,
            limit_exceeded: false,
        }
    }
}

// ====================
// キャッシュ応答ヘルパー関数
// ====================

/// ETagが一致するかチェック
///
/// weak比較をサポート（W/"..."形式）
#[inline]
pub(crate) fn etag_matches(client_etag: &str, cached_etag: &str) -> bool {
    // "*" は全てにマッチ
    if client_etag.trim() == "*" {
        return true;
    }

    // 複数のETagをカンマ区切りで指定可能
    for etag in client_etag.split(',') {
        let etag = etag.trim();
        // weak比較（W/プレフィックスを無視）
        let etag_value = etag.strip_prefix("W/").unwrap_or(etag);
        let cached_value = cached_etag.strip_prefix("W/").unwrap_or(cached_etag);

        if etag_value == cached_value {
            return true;
        }
    }

    false
}

/// If-Modified-Since 検証
///
/// クライアントのIf-Modified-SinceとキャッシュのLast-Modifiedを比較
#[inline]
pub(crate) fn last_modified_matches(client_ims: &str, cached_lm: &str) -> bool {
    // RFC 7232: If-Modified-Since は Last-Modified と同じ場合に 304 を返す
    // 日付比較は複雑なので、文字列完全一致で簡易判定
    // より正確な日付比較が必要な場合は chrono クレートを使用
    client_ims.trim() == cached_lm.trim()
}

/// `(Bytes, Bytes)` の要求ヘッダを (名前, 値) の組で読む（キャッシュの判定の関数へ渡す。HTTP/2・HTTP/3 は
/// それぞれのヘッダの型から同じ組を作って渡す。F-257）
#[inline]
pub(crate) fn header_pairs(
    headers: &[(bytes::Bytes, bytes::Bytes)],
) -> impl Iterator<Item = (&[u8], &[u8])> + Clone {
    headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref()))
}

/// key_headersに基づいてリクエストヘッダーからVaryキー用の値を抽出
///
/// # Arguments
/// * `request_headers` - リクエストヘッダー（(名前, 値) の組。[`header_pairs`]）
/// * `key_header_names` - キャッシュキーに含めるヘッダー名のリスト
///
/// # Returns
/// (ヘッダー名, ヘッダー値) のペアのリスト
pub(crate) fn extract_vary_headers_for_cache_key<'k, 'h, I>(
    request_headers: I,
    key_header_names: &'k [String],
) -> Vec<(&'k str, &'h str)>
where
    I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
{
    let mut result = Vec::new();

    for key_header in key_header_names {
        for (name, value) in request_headers.clone() {
            if name.eq_ignore_ascii_case(key_header.as_bytes()) {
                if let Ok(value_str) = std::str::from_utf8(value) {
                    result.push((key_header.as_str(), value_str));
                    break; // 最初にマッチしたものを使用
                }
            }
        }
    }

    result
}

/// `key_headers` の値をそのままキャッシュのキーにできるか。キーに挙げたヘッダが 2 つ以上ある・値が UTF-8 でないと、
/// キーは最初の値だけ（または値の無いもの）で作られる一方で上流は全部を受け取るので、別の要求の応答を共有し得る。
/// できなければその要求ではキャッシュを使わない
// B-425
pub(crate) fn cache_key_headers_usable<'h, I>(
    request_headers: I,
    key_header_names: &[String],
) -> bool
where
    I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
{
    key_header_names.iter().all(|k| {
        let mut seen = false;
        for (name, value) in request_headers.clone() {
            if name.eq_ignore_ascii_case(k.as_bytes()) {
                if seen || std::str::from_utf8(value).is_err() {
                    return false;
                }
                seen = true;
            }
        }
        true
    })
}

/// ステータスコードに対応する理由フレーズを返す
// HTTP/2 の上流への中継・ハンドラ・Wasm の本文フェーズとローカル応答が使う
#[cfg(any(feature = "http2", feature = "handler", feature = "wasm"))]
pub(crate) fn status_reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// HTTP/1.1 の応答の先頭（空行まで）のヘッダの行を（名前, 値）で返す。ステータスの行は飛ばす。確保しない。
/// 構文の検査はしないので、`httparse` を通った先頭にだけ使う
pub(crate) fn h1_head_fields(head: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    head.split(|&b| b == b'\n').skip(1).filter_map(|line| {
        let colon = line.iter().position(|&b| b == b':')?;
        Some((&line[..colon], line[colon + 1..].trim_ascii()))
    })
}

/// ヘッダーから特定のヘッダー値を抽出
pub(crate) fn extract_header_value<'a>(
    header_data: &'a [u8],
    header_name: &[u8],
) -> Option<&'a [u8]> {
    let mut headers_storage = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers_storage);

    if response.parse(header_data).is_ok() {
        for header in response.headers.iter() {
            if header.name.as_bytes().eq_ignore_ascii_case(header_name) {
                return Some(header.value);
            }
        }
    }
    None
}

/// HTTPステータスコードからリーズンフレーズを取得
pub(crate) fn status_code_to_reason(status_code: u16) -> &'static str {
    match status_code {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// chunked のチャンクサイズ行（`<hex>\r\n`）を `buf` へ追記する（`format!` を避ける）。
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) fn push_chunk_size_line(buf: &mut Vec<u8>, mut n: usize) {
    if n == 0 {
        buf.push(b'0');
    } else {
        let mut tmp = [0u8; 16];
        let mut i = tmp.len();
        while n > 0 {
            i -= 1;
            let d = (n & 0xf) as u8;
            tmp[i] = if d < 10 { b'0' + d } else { b'a' + (d - 10) };
            n >>= 4;
        }
        buf.extend_from_slice(&tmp[i..]);
    }
    buf.extend_from_slice(b"\r\n");
}

/// F-177: 冪等なメソッドか（RFC 9110 §9.2.2。同じ要求を再送しても結果が変わらない）。
///
/// プールから取り出した上流接続が応答の 1 バイト目より前に失敗したとき、新規接続で
/// 1 回だけ再送してよいかの判定に使う。POST / PATCH は対象外。
#[inline]
pub(crate) fn is_idempotent_method(method: &[u8]) -> bool {
    matches!(
        method,
        b"GET" | b"HEAD" | b"OPTIONS" | b"PUT" | b"DELETE" | b"TRACE"
    )
}

#[cfg(test)]
mod idempotent_method_tests {
    #[test]
    fn idempotent_methods_f177() {
        for m in [
            &b"GET"[..],
            b"HEAD",
            b"OPTIONS",
            b"PUT",
            b"DELETE",
            b"TRACE",
        ] {
            assert!(super::is_idempotent_method(m));
        }
        for m in [&b"POST"[..], b"PATCH", b"CONNECT", b"get"] {
            assert!(!super::is_idempotent_method(m));
        }
    }

    /// B-318: HTTP/1.1 の応答の head に書けるフィールド
    #[cfg(any(feature = "handler", feature = "wasm"))]
    #[test]
    fn writable_h1_field() {
        assert!(super::is_writable_h1_field(b"x-a", b"v 1"));
        assert!(!super::is_writable_h1_field(
            b"x-a",
            b"v\r\nSet-Cookie: a=b"
        ));
        assert!(!super::is_writable_h1_field(b"x-a", b"v\0"));
        assert!(!super::is_writable_h1_field(b"x a", b"v"));
        assert!(!super::is_writable_h1_field(b"x-a\r\n", b"v"));
    }

    /// B-322: `$path` は `/` で始まる（別のホストを指す Location を作らない）
    #[test]
    fn redirect_path_keeps_leading_slash() {
        use super::build_redirect_url as b;
        let t = "https://new.example.com$path";
        assert_eq!(
            b(t, "/@evil.com", "/", false),
            "https://new.example.com/@evil.com"
        );
        assert_eq!(
            b(t, "/.evil.com", "/", false),
            "https://new.example.com/.evil.com"
        );
        assert_eq!(b(t, "/old/a", "/old", false), "https://new.example.com/a");
        assert_eq!(b(t, "/old/a", "/old/", false), "https://new.example.com/a");
        assert_eq!(b(t, "/", "/", false), "https://new.example.com");
        assert_eq!(
            b("https://n.example$request_uri", "/x?y", "/", false),
            "https://n.example/x?y"
        );
        assert_eq!(
            b("https://n.example/", "/old/a", "/old", true),
            "https://n.example/a"
        );
        assert_eq!(
            b("https://n.example", "/old/a", "/old", true),
            "https://n.example/a"
        );
        assert_eq!(
            b("https://n.example/", "/a", "/", true),
            "https://n.example/a"
        );
    }

    /// B-387: 要求から取った値の先頭の `/`・`\` の並びで別のホストを指す `Location` を作らない
    #[test]
    fn redirect_never_becomes_protocol_relative() {
        use super::build_redirect_url as b;
        assert_eq!(b("/", "/legacy//evil.com", "/legacy", true), "/evil.com");
        assert_eq!(b("/", "/legacy/\\evil.com", "/legacy/", true), "/evil.com");
        assert_eq!(
            b("$path", "/legacy//evil.com", "/legacy", false),
            "/evil.com"
        );
        assert_eq!(
            b("/$path", "/legacy/evil.com", "/legacy", false),
            "/evil.com"
        );
        assert_eq!(b("$request_uri", "//evil.com", "/", false), "/evil.com");
        assert_eq!(b("$request_uri", "/\\evil.com", "/", false), "/evil.com");
        // 差し込んだ値の中の変数は置き換え直さない
        assert_eq!(
            b("https://n.example$request_uri", "/a$path", "/zzz", false),
            "https://n.example/a$path"
        );
        // 設定のプロトコル相対・絶対 URL は保つ
        assert_eq!(
            b("//cdn.example$path", "/old/a", "/old", false),
            "//cdn.example/a"
        );
        assert_eq!(
            b("https://n.example$path", "/old//a", "/old", false),
            "https://n.example/a"
        );
        // `$` だけ・未知の変数はそのまま
        assert_eq!(b("/a$b$", "/x", "/", false), "/a$b$");
    }

    /// B-396: Windows ではドライブ・UNC・代替データストリームのサブパスをドキュメントルートへ足さない
    #[test]
    fn static_subpaths_must_be_plain_relative() {
        use super::windows_plain_relative as w;
        assert!(w("css/style.css"));
        assert!(w("a/./b.txt"));
        assert!(!w("C:/Windows/win.ini"));
        assert!(!w("C:Windows"));
        assert!(!w("a\\b"));
        assert!(!w("\\\\server\\share"));
        assert!(!w("file.txt::$DATA"));
        assert!(!w("/abs"));
        assert!(super::is_plain_relative_subpath("css/style.css"));
        assert!(!super::is_plain_relative_subpath("/abs"));
    }

    /// B-425: キーに挙げたヘッダが 2 つ以上ある・値が UTF-8 でない要求はキャッシュを使わない
    #[test]
    fn cache_key_headers_must_be_single_utf8() {
        use super::cache_key_headers_usable;
        let h = |v: &[(&str, &str)]| -> Vec<(bytes::Bytes, bytes::Bytes)> {
            v.iter()
                .map(|(n, v)| {
                    (
                        bytes::Bytes::copy_from_slice(n.as_bytes()),
                        bytes::Bytes::copy_from_slice(v.as_bytes()),
                    )
                })
                .collect()
        };
        let usable = |hs: &[(bytes::Bytes, bytes::Bytes)], keys: &[String]| {
            cache_key_headers_usable(super::header_pairs(hs), keys)
        };
        let keys = vec!["Cookie".to_string()];
        assert!(usable(&h(&[("cookie", "a=1")]), &keys));
        assert!(usable(&h(&[("accept", "*/*")]), &keys));
        assert!(usable(&h(&[("cookie", "a=1")]), &[]));
        assert!(!usable(
            &h(&[("Cookie", "lang=en"), ("cookie", "session=x")]),
            &keys
        ));
        let bad = vec![(
            bytes::Bytes::from_static(b"cookie"),
            bytes::Bytes::from_static(b"session=x; z=\xff"),
        )];
        assert!(!usable(&bad, &keys));
    }

    /// B-419: 静的配信は空のセグメント（`//`）のあるパスを配信しない（クエリの中の `//` は見ない）
    #[test]
    fn static_path_empty_segment() {
        use super::path_has_empty_segment as e;
        for p in [
            "//admin/x",
            "/static//css/a.css",
            "/a/b//",
            "//",
            "/x//?q=1",
        ] {
            assert!(e(p), "{p}");
        }
        for p in [
            "/",
            "/admin/x",
            "/static/css/",
            "/a?u=http://x//y",
            "/a/b.css?x=//",
        ] {
            assert!(!e(p), "{p}");
        }
    }

    /// B-317: CONNECT の authority 形式は通さない（origin 形式・絶対形式・`OPTIONS *` だけ）
    #[test]
    fn origin_form_target_rejects_connect_authority_form() {
        assert_eq!(
            super::origin_form_target(b"CONNECT", b"x/admin/users"),
            None
        );
        assert_eq!(
            super::origin_form_target(b"CONNECT", b"example.com:443"),
            None
        );
        assert_eq!(super::origin_form_target(b"GET", b"/a"), Some(0..2));
        assert_eq!(super::origin_form_target(b"OPTIONS", b"*"), Some(0..1));
        assert_eq!(super::origin_form_target(b"GET", b"*"), None);
        assert_eq!(
            super::origin_form_target(b"GET", b"http://h/admin"),
            Some(8..14)
        );
    }

    /// B-941: CONNECT は、要求先にパスが在っても通さない（ほかのメソッドの同じ要求先は通る）
    #[test]
    fn b941_origin_form_target_rejects_connect_with_a_path() {
        for target in [&b"/admin"[..], b"/", b"http://h/admin", b"*", b"h:443"] {
            assert_eq!(super::origin_form_target(b"CONNECT", target), None);
        }
        // `connect` は CONNECT でない別のメソッド（大文字と小文字を区別する）。authority 形式はどのメソッドでも通らない
        assert_eq!(super::origin_form_target(b"connect", b"/admin"), Some(0..6));
        assert_eq!(super::origin_form_target(b"connect", b"h:443"), None);
        assert_eq!(super::origin_form_target(b"OPTIONS", b"/admin"), Some(0..6));
        assert_eq!(
            super::origin_form_target(b"PROPFIND", b"/admin"),
            Some(0..6)
        );
    }

    /// B-373: フラグメント（`#`）を含む要求先・UTF-8 でない要求先は通さない（UTF-8 の非 ASCII は通す）
    #[test]
    fn origin_form_target_rejects_fragment_and_invalid_utf8() {
        assert_eq!(super::origin_form_target(b"GET", b"/admin#x"), None);
        assert_eq!(super::origin_form_target(b"GET", b"/a?q=1#frag"), None);
        assert_eq!(super::origin_form_target(b"GET", b"http://h/admin#x"), None);
        assert_eq!(super::origin_form_target(b"GET", b"/admin\xff"), None);
        assert_eq!(super::origin_form_target(b"GET", b"/\xc3"), None);
        let utf8 = "/\u{65e5}\u{672c}".as_bytes();
        assert_eq!(super::origin_form_target(b"GET", utf8), Some(0..utf8.len()));
        assert_eq!(super::origin_form_target(b"GET", b"/a%23b"), Some(0..6));
    }

    /// B-373: HTTP/2・HTTP/3 の `:path` も同じ
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn request_target_rejects_fragment_and_invalid_utf8() {
        assert!(super::is_valid_request_target(b"/admin"));
        assert!(super::is_valid_request_target("/\u{65e5}".as_bytes()));
        assert!(!super::is_valid_request_target(b"/admin#x"));
        assert!(!super::is_valid_request_target(b"/admin\xff"));
        assert!(!super::is_valid_request_target(b"/a b"));
        // F-323: 1 回の走査にしても同じ判定
        assert!(!super::is_valid_request_target(b""));
        assert!(!super::is_valid_request_target(b"/a\x7f"));
        assert!(!super::is_valid_request_target(b"/a\x00"));
        assert!(!super::is_valid_request_target("/\u{65e5}#x".as_bytes()));
        assert!(!super::is_valid_request_target(b"/\xe6\x97"));
        assert!(!super::is_valid_request_target(b"/\xe6\x97 "));
        assert!(super::is_valid_request_target(b"/baseline2?a=1&b=1"));
    }
}

#[cfg(all(test, any(feature = "http2", feature = "http3")))]
mod chunked_span_tests {
    use super::*;

    /// `next_data_span` を入力バッファ列に対して駆動し、デコードされたボディを再構成する
    /// テストヘルパー。各バッファを `input[consumed..]` で繰り返し処理し、データ run を連結する。
    /// 戻り値: (再構成したボディ, 終端に達したか, 制限超過したか)。
    /// F-236 の再走査の F1・F5: 要求の本文は厳格に読み、終端の位置を正確に返す
    #[test]
    fn strict_request_decoder_rejects_lenient_framing_and_reports_end() {
        let ok = b"4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\nX-T: 1\r\n\r\nGET /admin HTTP/1.1\r\n";
        let mut d = ChunkedDecoder::new_request(0);
        let (r, k) = d.feed_counted(ok);
        assert_eq!(r, ChunkedFeedResult::Complete);
        assert_eq!(&ok[k..], b"GET /admin HTTP/1.1\r\n");
        let bad: [&[u8]; 9] = [
            b"4x\r\nWiki\r\n0\r\n\r\n", // 16 進でない文字
            b"4\nWiki\r\n0\r\n\r\n",    // 裸の LF
            b"4\r\nWikiXX0\r\n\r\n",    // データの後に CRLF が無い
            b"\r\n",                    // サイズが空
            b"10000000000000000\r\n",   // 桁あふれ
            b"4 5\r\n",                 // 空白の後の桁
            b"4;a\nb\r\n",              // 拡張の中の LF
            b"0\r\nX: 1\n\r\n",         // トレーラーの裸の LF
            b";x\r\n",                  // サイズの無い拡張
        ];
        for b in bad {
            let mut d = ChunkedDecoder::new_request(0);
            assert_eq!(
                d.feed(b),
                ChunkedFeedResult::Invalid,
                "{:?}",
                String::from_utf8_lossy(b)
            );
        }
        // BWS の後の拡張は通る
        let mut d = ChunkedDecoder::new_request(0);
        assert_eq!(
            d.feed(b"3 ;e\r\nabc\r\n0\r\n\r\n"),
            ChunkedFeedResult::Complete
        );
        // 応答用（緩い）は従来どおり
        let mut d = ChunkedDecoder::new_unlimited();
        assert_ne!(
            d.feed(b"4x\r\nWiki\r\n0\r\n\r\n"),
            ChunkedFeedResult::Invalid
        );
    }

    /// B-372: 厳格なデコーダは本文の上限が数えないフレーミング（サイズの先頭の 0・空白、チャンク拡張、トレーラ）に
    /// 上限を持つ。上限の範囲（先頭の 0 で幅をそろえたサイズ等）は通る
    #[test]
    fn strict_request_decoder_bounds_framing() {
        let mut zeros = vec![b'0'; usize::from(MAX_CHUNK_SIZE_LINE)];
        zeros.extend_from_slice(b"1\r\nx\r\n0\r\n\r\n");
        assert_eq!(
            ChunkedDecoder::new_request(0).feed(&zeros),
            ChunkedFeedResult::Invalid
        );
        let mut d = ChunkedDecoder::new_request(0);
        assert_eq!(
            d.feed(b"00000001\r\nx\r\n0000\r\n\r\n"),
            ChunkedFeedResult::Complete
        );
        let mut spaces = b"1".to_vec();
        spaces.extend_from_slice(&[b' '; 100]);
        spaces.extend_from_slice(b"\r\nx\r\n0\r\n\r\n");
        assert_eq!(
            ChunkedDecoder::new_request(0).feed(&spaces),
            ChunkedFeedResult::Invalid
        );
        // 拡張は本文全体で数える（チャンクごとに小さくても足し合わせる）
        let mut ext = Vec::new();
        let one = format!("1;{}\r\nx\r\n", "e".repeat(1000));
        for _ in 0..(MAX_CHUNK_EXTENSIONS as usize / 1000 + 1) {
            ext.extend_from_slice(one.as_bytes());
        }
        assert_eq!(
            ChunkedDecoder::new_request(0).feed(&ext),
            ChunkedFeedResult::Invalid
        );
        // トレーラは行の中身だけを数える（行末の CRLF は数えない）
        let line = b"X-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut trailers = b"0\r\n".to_vec();
        let mut counted = 0;
        while counted <= MAX_CHUNK_TRAILERS as usize {
            trailers.extend_from_slice(line);
            trailers.extend_from_slice(b"\r\n");
            counted += line.len();
        }
        trailers.extend_from_slice(b"\r\n");
        assert_eq!(
            ChunkedDecoder::new_request(0).feed(&trailers),
            ChunkedFeedResult::Invalid
        );
        // 応答用（緩い）は上限を持たない（従来どおり）
        assert_eq!(
            ChunkedDecoder::new_unlimited().feed(&trailers),
            ChunkedFeedResult::Complete
        );
    }

    /// B-369: `feed_counted` のデータの一括の読み進めは、1 バイトずつ `feed_byte` に通すのと同じ結果になる
    #[test]
    fn feed_counted_matches_bytewise_feeding() {
        let inputs: [&[u8]; 6] = [
            b"4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\nX-T: 1\r\n\r\nGET /next",
            b"a\r\n0123456789\r\n0\r\n\r\n",
            b"4\r\nWikiXX0\r\n\r\n",
            b"3\r\nabc\r\n1\r\n",
            b"10\r\n0123456789abcdef\r\n0\r\n\r\nrest",
            b"5\r\nab",
        ];
        for strict in [false, true] {
            for input in inputs {
                for limit in [0u64, 8] {
                    let new = || {
                        if strict {
                            ChunkedDecoder::new_request(limit)
                        } else {
                            ChunkedDecoder::new(limit)
                        }
                    };
                    let mut whole = new();
                    let got = whole.feed_counted(input);
                    let mut bytewise = new();
                    let mut want = (ChunkedFeedResult::Continue, input.len());
                    for (i, &b) in input.iter().enumerate() {
                        let r = bytewise.feed_byte(b);
                        if r != ChunkedFeedResult::Continue {
                            want = (r, i + 1);
                            break;
                        }
                    }
                    assert_eq!(got, want, "{:?}", String::from_utf8_lossy(input));
                    assert_eq!(whole.state, bytewise.state);
                    assert_eq!(whole.chunk_remaining, bytewise.chunk_remaining);
                    // 分けて渡しても同じ
                    let mut split = new();
                    let mut split_res = (ChunkedFeedResult::Continue, input.len());
                    let mut off = 0;
                    for part in input.chunks(3) {
                        let (r, k) = split.feed_counted(part);
                        if r != ChunkedFeedResult::Continue {
                            split_res = (r, off + k);
                            break;
                        }
                        off += part.len();
                    }
                    assert_eq!(split_res, want, "{:?}", String::from_utf8_lossy(input));
                }
            }
        }
    }

    fn drive(decoder: &mut ChunkedDecoder, buffers: &[&[u8]]) -> (Vec<u8>, bool, bool) {
        let mut out = Vec::new();
        let mut complete = false;
        let mut limit = false;
        for buf in buffers {
            let mut pos = 0;
            while pos < buf.len() {
                let span = decoder.next_data_span(&buf[pos..]);
                if span.data_len > 0 {
                    let start = pos + span.data_start;
                    out.extend_from_slice(&buf[start..start + span.data_len]);
                }
                pos += span.consumed;
                if span.complete {
                    complete = true;
                    break;
                }
                if span.limit_exceeded {
                    limit = true;
                    break;
                }
                // 防御: 非空入力なら必ず 1 バイト以上消費する
                assert!(span.consumed > 0, "next_data_span made no progress");
            }
            if complete || limit {
                break;
            }
        }
        (out, complete, limit)
    }

    #[test]
    fn test_span_single_chunk() {
        let mut d = ChunkedDecoder::new_unlimited();
        let (body, complete, limit) = drive(&mut d, &[b"5\r\nhello\r\n0\r\n\r\n"]);
        assert_eq!(body, b"hello");
        assert!(complete);
        assert!(!limit);
        assert!(d.is_complete());
    }

    #[test]
    fn test_span_multiple_chunks_one_buffer() {
        let mut d = ChunkedDecoder::new_unlimited();
        let (body, complete, _) = drive(&mut d, &[b"3\r\nfoo\r\n3\r\nbar\r\n0\r\n\r\n"]);
        assert_eq!(body, b"foobar");
        assert!(complete);
    }

    #[test]
    fn test_span_data_split_across_buffers() {
        // チャンクデータが 2 つの read バッファにまたがる
        let mut d = ChunkedDecoder::new_unlimited();
        let (body, complete, _) = drive(&mut d, &[b"a\r\nhel", b"loworld\r\n0\r\n\r\n"]);
        assert_eq!(body, b"helloworld");
        assert!(complete);
    }

    #[test]
    fn test_span_framing_split_across_buffers() {
        // チャンクサイズ行が境界で割れる（"1" | "0\r\n..."）
        let mut d = ChunkedDecoder::new_unlimited();
        let (body, complete, _) = drive(&mut d, &[b"1", b"0\r\n0123456789abcdef\r\n0\r\n\r\n"]);
        assert_eq!(body, b"0123456789abcdef");
        assert!(complete);
    }

    #[test]
    fn test_span_byte_by_byte() {
        // 1 バイトずつ供給しても正しく再構成できる
        let input = b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        let mut d = ChunkedDecoder::new_unlimited();
        let mut out = Vec::new();
        let mut complete = false;
        for &b in input.iter() {
            let span = d.next_data_span(&[b]);
            if span.data_len > 0 {
                out.push(b);
            }
            if span.complete {
                complete = true;
            }
        }
        assert_eq!(out, b"Wikipedia");
        assert!(complete);
    }

    #[test]
    fn test_span_empty_body() {
        // 即終端（ボディなし）
        let mut d = ChunkedDecoder::new_unlimited();
        let (body, complete, _) = drive(&mut d, &[b"0\r\n\r\n"]);
        assert!(body.is_empty());
        assert!(complete);
    }

    #[test]
    fn test_span_with_trailers() {
        // トレーラーはボディに含めない
        let mut d = ChunkedDecoder::new_unlimited();
        let (body, complete, _) = drive(&mut d, &[b"5\r\nhello\r\n0\r\nX-Trailer: val\r\n\r\n"]);
        assert_eq!(body, b"hello");
        assert!(complete);
    }

    #[test]
    fn test_span_chunk_extension() {
        // チャンク拡張（;以降）は無視される
        let mut d = ChunkedDecoder::new_unlimited();
        let (body, complete, _) = drive(&mut d, &[b"5;ext=foo\r\nhello\r\n0\r\n\r\n"]);
        assert_eq!(body, b"hello");
        assert!(complete);
    }

    #[test]
    fn test_span_size_limit_exceeded() {
        // max_body_size を超えると limit_exceeded
        let mut d = ChunkedDecoder::new(4);
        let (_body, complete, limit) = drive(&mut d, &[b"5\r\nhello\r\n0\r\n\r\n"]);
        assert!(!complete);
        assert!(limit);
    }

    /// B-315: 巨大なチャンク長で panic しない（`pos + chunk_size` の折り返し）
    #[cfg(feature = "http2")]
    #[test]
    fn decode_chunked_body_huge_size_does_not_panic() {
        assert_eq!(decode_chunked_body(b"ffffffffffffffff\r\nabc"), b"abc");
        assert_eq!(decode_chunked_body(b"fffffffffffffffff\r\nabc"), b"");
    }

    /// B-315: Content-Length は数字だけ（`+5`・`-1`・空・空白だけ・桁あふれ・Unicode の空白は不正）
    #[test]
    fn parse_content_length_is_strict() {
        assert_eq!(parse_content_length(b"5"), Some(5));
        assert_eq!(parse_content_length(b" 12\t"), Some(12));
        assert_eq!(parse_content_length(b"0"), Some(0));
        assert_eq!(
            parse_content_length(b"18446744073709551615"),
            Some(u64::MAX)
        );
        for bad in [
            &b"+5"[..],
            b"-1",
            b"",
            b"  ",
            b"5 5",
            b"0x10",
            b"18446744073709551616",
            "\u{3000}5".as_bytes(),
            b"5,5",
        ] {
            assert_eq!(parse_content_length(bad), None, "{:?}", bad);
        }
    }

    /// B-556: HTTP/2・HTTP/3 の `content-length` の値は数字だけ。同じ数の並びは 1 つの数として受ける
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn parse_content_length_field_accepts_identical_lists_only() {
        assert_eq!(parse_content_length_field(b"5"), Some(5));
        assert_eq!(parse_content_length_field(b"5, 5"), Some(5));
        assert_eq!(parse_content_length_field(b"5,5,5"), Some(5));
        assert_eq!(parse_content_length_field(b"0"), Some(0));
        assert_eq!(
            parse_content_length_field(b"18446744073709551615"),
            Some(u64::MAX)
        );
        for bad in [
            &b"abc"[..],
            b"1, 2",
            b"5,",
            b",5",
            b"5,,5",
            b"",
            b"+5",
            b"5 5",
            b"18446744073709551616",
            b"99999999999999999999999",
        ] {
            assert_eq!(parse_content_length_field(bad), None, "{:?}", bad);
        }
    }

    // decode_chunked_body は http2 feature でのみ提供されるため、比較テストも同 feature で gate する
    #[cfg(feature = "http2")]
    #[test]
    fn test_span_matches_decode_chunked_body() {
        // ゼロコピー span 経路が既存の decode_chunked_body と同一出力になることを保証。
        // さまざまな分割境界で同じ結果になることも確認する。
        let input: &[u8] = b"1a\r\nabcdefghijklmnopqrstuvwxyz\r\n5\r\n01234\r\n0\r\n\r\n";
        let expected = decode_chunked_body(input);

        for split in 0..=input.len() {
            let mut d = ChunkedDecoder::new_unlimited();
            let (first, second) = input.split_at(split);
            let (body, complete, _) = drive(&mut d, &[first, second]);
            assert_eq!(body, expected, "mismatch at split {}", split);
            assert!(complete, "not complete at split {}", split);
        }
    }

    // ====================
    // B-23: リクエストスマグリング分類（classify_request_framing）
    // ====================

    fn classify(headers: &[(&[u8], &[u8])]) -> Result<RequestFraming, &'static str> {
        classify_request_framing(headers.iter().map(|(n, v)| (*n, *v)))
    }

    #[test]
    fn framing_plain_content_length() {
        assert_eq!(
            classify(&[(b"host", b"x"), (b"content-length", b"5")]),
            Ok(RequestFraming::ContentLength)
        );
        // 本文なし（CL も TE も無し）も ContentLength 扱い。
        assert_eq!(
            classify(&[(b"host", b"x")]),
            Ok(RequestFraming::ContentLength)
        );
    }

    #[test]
    fn framing_plain_chunked() {
        assert_eq!(
            classify(&[(b"transfer-encoding", b"chunked")]),
            Ok(RequestFraming::Chunked)
        );
        // カンマ区切りで最終が chunked（`gzip, chunked`）は受理。
        assert_eq!(
            classify(&[(b"transfer-encoding", b"gzip, chunked")]),
            Ok(RequestFraming::Chunked)
        );
    }

    #[test]
    fn framing_rejects_cl_te_conflict_regardless_of_value() {
        // CL>0 + chunked（従来も拒否）。
        assert!(classify(&[
            (b"content-length", b"5"),
            (b"transfer-encoding", b"chunked")
        ])
        .is_err());
        // B-23 の核心: Content-Length: 0 + chunked（従来は取りこぼしていた CL.TE desync）。
        assert!(classify(&[
            (b"content-length", b"0"),
            (b"transfer-encoding", b"chunked")
        ])
        .is_err());
        // TE ヘッダーが chunked 以外でも CL と併存すれば拒否。
        assert!(classify(&[(b"content-length", b"5"), (b"transfer-encoding", b"gzip")]).is_err());
    }

    #[test]
    fn framing_rejects_multiple_content_length() {
        assert!(classify(&[(b"content-length", b"5"), (b"content-length", b"6")]).is_err());
    }

    #[test]
    fn framing_rejects_te_without_terminal_chunked() {
        // 最終エンコーディングが chunked でない（本文長を確定できない）→ 拒否。
        assert!(classify(&[(b"transfer-encoding", b"gzip")]).is_err());
        // chunked が最終でない（`chunked, gzip`）→ 拒否（TE.CL スマグリング対策）。
        assert!(classify(&[(b"transfer-encoding", b"chunked, gzip")]).is_err());
    }

    #[test]
    fn framing_multiple_te_headers_treated_as_concatenated() {
        // 複数 TE ヘッダーは連結相当。最終ヘッダーの最終トークンが chunked なら受理。
        assert_eq!(
            classify(&[
                (b"transfer-encoding", b"gzip"),
                (b"transfer-encoding", b"chunked")
            ]),
            Ok(RequestFraming::Chunked)
        );
        // 最終ヘッダーが chunked 以外（`chunked` の後に `identity`）→ 拒否。
        assert!(classify(&[
            (b"transfer-encoding", b"chunked"),
            (b"transfer-encoding", b"identity")
        ])
        .is_err());
    }
}

#[cfg(test)]
mod stack_fmt_tests {
    use super::*;

    #[test]
    fn ip_str_formats_v4_and_v6() {
        let v4: std::net::IpAddr = "192.168.1.100".parse().unwrap();
        assert_eq!(IpStr::new(v4).as_str(), "192.168.1.100");

        let v6: std::net::IpAddr = "2001:db8::1".parse().unwrap();
        assert_eq!(IpStr::new(v6).as_str(), "2001:db8::1");

        // 最長ケース（IPv4-mapped IPv6、45 文字）が収まる
        let long: std::net::IpAddr = "::ffff:255.255.255.255".parse().unwrap();
        let s = IpStr::new(long);
        assert_eq!(s.as_str(), long.to_string());
    }

    /// `as_str_no_bounds_check` は範囲の検査を省くので（B-562）、`from_ip_text` が置く長さは `buf` の 46 バイトを超えない
    #[test]
    fn ip_str_from_ip_text_keeps_len_within_buf() {
        let max = "0123456789abcdef:0123456789abcdef:0123456789a.";
        assert_eq!(max.len(), 46);
        assert_eq!(IpStr::from_ip_text(max).unwrap().as_str(), max);
        #[cfg(feature = "http2")]
        {
            assert_eq!(
                IpStr::from_ip_text(max).unwrap().as_str_no_bounds_check(),
                max
            );
            let v6: std::net::IpAddr = "::ffff:255.255.255.255".parse().unwrap();
            assert_eq!(
                IpStr::new(v6).as_str_no_bounds_check(),
                "::ffff:255.255.255.255"
            );
        }
        assert!(IpStr::from_ip_text(&format!("{max}1")).is_none());
        assert!(IpStr::from_ip_text("").is_none());
        assert!(IpStr::from_ip_text("10.0.0.1 ").is_none());
        assert_eq!(
            IpStr::from_ip_text("2001:db8::1").unwrap().as_str(),
            "2001:db8::1"
        );
    }

    #[test]
    fn host_port_str_stack_path() {
        let hp = HostPortStr::new("backend.example.com", 8443);
        assert_eq!(hp.as_str(), "backend.example.com:8443");
        assert!(matches!(hp, HostPortStr::Stack { .. }));

        let hp = HostPortStr::new("127.0.0.1", 80);
        assert_eq!(hp.as_str(), "127.0.0.1:80");
    }

    #[test]
    fn host_port_str_heap_fallback_for_oversized_host() {
        let host = "a".repeat(300);
        let hp = HostPortStr::new(&host, 65535);
        assert_eq!(hp.as_str(), format!("{host}:65535"));
        assert!(matches!(hp, HostPortStr::Heap(_)));
    }

    #[test]
    fn pool_key_str_plain_matches_format() {
        let k = PoolKeyStr::plain("backend.example.com", 8080);
        assert_eq!(k.as_str(), format!("{}:{}", "backend.example.com", 8080));
        assert!(matches!(k, PoolKeyStr::Stack { .. }));
    }

    #[test]
    fn pool_key_str_tls_matches_format() {
        let k = PoolKeyStr::tls("backend.example.com", 443, "sni.example.com", true);
        assert_eq!(
            k.as_str(),
            format!(
                "{}:{}:{}:{}",
                "backend.example.com", 443, "sni.example.com", "insecure"
            )
        );
        assert!(matches!(k, PoolKeyStr::Stack { .. }));

        let k = PoolKeyStr::tls("backend.example.com", 443, "sni.example.com", false);
        assert_eq!(
            k.as_str(),
            format!(
                "{}:{}:{}:{}",
                "backend.example.com", 443, "sni.example.com", "verify"
            )
        );
    }

    #[test]
    fn pool_key_str_tls_no_sni_matches_format() {
        let k = PoolKeyStr::tls_no_sni("backend.example.com", 443, false);
        assert_eq!(
            k.as_str(),
            format!("{}:{}:{}", "backend.example.com", 443, "verify")
        );
        assert!(matches!(k, PoolKeyStr::Stack { .. }));
    }

    #[test]
    fn pool_key_str_tls_addr_matches_format() {
        let k = PoolKeyStr::tls_addr(
            "backend.example.com:443",
            "sni.example.com",
            crate::upstream_tls::TlsProfile::Insecure,
        );
        assert_eq!(
            k.as_str(),
            format!(
                "{}:{}:{}",
                "backend.example.com:443", "sni.example.com", "insecure"
            )
        );
        assert!(matches!(k, PoolKeyStr::Stack { .. }));
    }

    /// F-170: `host,port` ベースの旧コンストラクタ（`plain`/`tls`/`tls_no_sni`。
    /// `join_colon` を直接呼ぶ独立した実装として本テスト内に凍結）と `addr` ベースの
    /// 新コンストラクタ（`plain_addr`/`tls_addr`/`tls_addr_no_sni`）が、TCP（`unix:` を
    /// 含まない `addr`）で完全に同じ文字列を生成することを突き合わせる。両者が同じ
    /// 実装に委譲していると「同じコードを 2 回呼ぶだけ」の空虚なテストになるため、
    /// 独立した 2 経路の一致を確認する不変条件テストとして維持する。
    #[test]
    fn pool_key_str_addr_based_matches_host_port_based_for_tcp() {
        let host = "backend.example.com";
        let port = 8443u16;
        let sni = "sni.example.com";
        let addr = HostPortStr::new(host, port);
        let addr = addr.as_str();

        assert_eq!(
            PoolKeyStr::plain(host, port).as_str(),
            PoolKeyStr::plain_addr(addr).as_str()
        );
        for insecure in [true, false] {
            assert_eq!(
                PoolKeyStr::tls(host, port, sni, insecure).as_str(),
                PoolKeyStr::tls_addr(
                    addr,
                    sni,
                    crate::upstream_tls::TlsProfile::from_insecure(insecure)
                )
                .as_str()
            );
            assert_eq!(
                PoolKeyStr::tls_no_sni(host, port, insecure).as_str(),
                PoolKeyStr::tls_addr_no_sni(
                    addr,
                    crate::upstream_tls::TlsProfile::from_insecure(insecure)
                )
                .as_str()
            );
        }
    }

    /// F-170: UDS 表記の `unix(path)` が `unix:<path>` を生成すること
    /// （プールキー・ノード ID の入力になる接続先表記の唯一の入口）。
    #[test]
    fn host_port_str_unix_formats_prefixed_path() {
        let hp = HostPortStr::unix("/run/app.sock");
        assert_eq!(hp.as_str(), "unix:/run/app.sock");
    }

    #[test]
    fn pool_key_str_heap_fallback_for_oversized_input() {
        let host = "a".repeat(600);
        let k = PoolKeyStr::tls(&host, 443, "sni.example.com", true);
        assert_eq!(
            k.as_str(),
            format!("{}:{}:{}:{}", host, 443, "sni.example.com", "insecure")
        );
        assert!(matches!(k, PoolKeyStr::Heap(_)));
    }

    // B-11: 1xx 中間応答の読み捨て
    #[test]
    fn drain_interim_skips_100_before_final_response() {
        let mut buf =
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        drain_interim_responses(&mut buf);
        let parsed = parse_http_response(&buf).expect("final response should parse");
        assert_eq!(parsed.status_code, 200);
        assert_eq!(parsed.content_length, Some(2));
    }

    #[test]
    fn drain_interim_skips_multiple_interims() {
        let mut buf = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: </s.css>; rel=preload\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n".to_vec();
        drain_interim_responses(&mut buf);
        let parsed = parse_http_response(&buf).expect("final response should parse");
        assert_eq!(parsed.status_code, 204);
    }

    #[test]
    fn drain_interim_handles_lone_interim_head() {
        // 中間応答のヘッドだけが先行到着 → バッファは空になり、最終応答は次の read を待つ。
        let mut buf = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
        drain_interim_responses(&mut buf);
        assert!(buf.is_empty());
        assert!(parse_http_response(&buf).is_none());
    }

    // B-233: HTTP/2・HTTP/3 のフィールドの値は HTAB 以外の制御文字を拒否する
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn h2_field_value_rejects_control_characters() {
        assert!(is_valid_h2_field_value(b"text/html; charset=utf-8"));
        assert!(is_valid_h2_field_value(b"a\tb"));
        assert!(is_valid_h2_field_value("caf\u{e9}".as_bytes()));
        for bad in [
            &b"a\x1bb"[..],
            b"a\x7fb",
            b"a\x00b",
            b"a\rb",
            b"a\nb",
            b"a\x01",
            b" a",
            b"a\t",
        ] {
            assert!(!is_valid_h2_field_value(bad), "{bad:?}");
        }
    }

    // B-234: ヘッダが 65 個以上・不正な応答は「データ不足」と区別できる（待たずに 502 にする）
    #[test]
    fn response_head_invalid_distinguishes_partial_from_too_many_headers() {
        let mut many = b"HTTP/1.1 200 OK\r\n".to_vec();
        for i in 0..65 {
            many.extend_from_slice(format!("Set-Cookie: c{i}=v\r\n").as_bytes());
        }
        many.extend_from_slice(b"\r\n");
        assert!(parse_http_response(&many).is_none());
        assert!(response_head_invalid(&many));

        let partial = b"HTTP/1.1 200 OK\r\nContent-Len";
        assert!(parse_http_response(partial).is_none());
        assert!(!response_head_invalid(partial));

        assert!(response_head_invalid(b"HTTX/1.1 200 OK\r\n\r\n"));
        assert!(!response_head_invalid(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
        ));
    }

    // B-246: 応答の本文の区切り（RFC 9112 §6.3）
    #[test]
    fn response_framing_te_overrides_and_conflicts_are_invalid() {
        let p =
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        assert!(p.is_chunked && !p.framing_invalid);
        assert_eq!(p.body(false), ResponseBody::Chunked);

        // TE と CL の両方は誤り（CL では切らない）
        let p = parse_http_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .unwrap();
        assert!(p.framing_invalid);
        assert_eq!(p.content_length, None);

        // 同じ値の CL の重複は採る、値が違えば誤り、数でなければ誤り
        let p = parse_http_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\n",
        )
        .unwrap();
        assert!(!p.framing_invalid);
        assert_eq!(p.body(false), ResponseBody::Length(5));
        let p = parse_http_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\n",
        )
        .unwrap();
        assert!(p.framing_invalid);
        let p = parse_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n").unwrap();
        assert!(p.framing_invalid);
        let p = parse_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\n\r\n").unwrap();
        assert!(p.framing_invalid);

        // 最後の符号化が chunked なら chunked、そうでなければ接続の終わりまで
        let p = parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n")
            .unwrap();
        assert_eq!(p.body(false), ResponseBody::Chunked);
        let p = parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, gzip\r\n\r\n")
            .unwrap();
        assert_eq!(p.body(false), ResponseBody::UntilClose);
        let p = parse_http_response(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        assert_eq!(p.body(false), ResponseBody::UntilClose);
    }

    // B-245: HEAD の応答・204・304・1xx は Content-Length があっても本文を持たない
    #[test]
    fn response_body_none_for_head_204_304() {
        let p = parse_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n").unwrap();
        assert_eq!(p.body(true), ResponseBody::None);
        assert_eq!(p.body(false), ResponseBody::Length(5));
        for head in [
            &b"HTTP/1.1 204 No Content\r\nContent-Length: 5\r\n\r\n"[..],
            b"HTTP/1.1 304 Not Modified\r\nContent-Length: 5\r\n\r\n",
            b"HTTP/1.1 304 Not Modified\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            assert_eq!(
                parse_http_response(head).unwrap().body(false),
                ResponseBody::None
            );
        }
        assert!(request_is_head(b"HEAD / HTTP/1.1\r\n"));
        assert!(!request_is_head(b"GET / HTTP/1.1\r\n"));
    }

    #[test]
    fn drain_interim_preserves_101_switching_protocols() {
        // 101 はアップグレードの最終応答として扱い読み捨てない。
        let mut buf = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n".to_vec();
        drain_interim_responses(&mut buf);
        let parsed = parse_http_response(&buf).expect("101 should remain");
        assert_eq!(parsed.status_code, 101);
    }

    #[test]
    fn drain_interim_noop_for_final_response() {
        let mut buf = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec();
        let before = buf.clone();
        drain_interim_responses(&mut buf);
        assert_eq!(buf, before);
    }

    #[test]
    fn drain_interim_noop_for_partial_head() {
        // ヘッダ未完（\r\n\r\n 未到着）は何もしない。
        let mut buf = b"HTTP/1.1 100 Continue\r\n".to_vec();
        let before = buf.clone();
        drain_interim_responses(&mut buf);
        assert_eq!(buf, before);
    }

    // F-97: :authority と Host の不一致検証
    #[test]
    fn authority_host_match_same() {
        assert!(!authority_host_mismatch(b"localhost", Some(b"localhost")));
        assert!(!authority_host_mismatch(
            b"localhost:443",
            Some(b"localhost")
        ));
        assert!(!authority_host_mismatch(
            b"Example.COM",
            Some(b"example.com")
        ));
        assert!(!authority_host_mismatch(b"localhost", None));
    }

    #[test]
    fn authority_host_mismatch_detected() {
        assert!(authority_host_mismatch(b"localhost", Some(b"evil.example")));
        assert!(authority_host_mismatch(
            b"a.example:443",
            Some(b"b.example:443")
        ));
    }

    #[test]
    fn strip_host_port_ipv6_and_port() {
        assert_eq!(strip_host_port(b"example.com:8443"), b"example.com");
        assert_eq!(strip_host_port(b"[::1]:443"), b"[::1]");
        assert_eq!(strip_host_port(b"[2001:db8::1]"), b"[2001:db8::1]");
    }
}

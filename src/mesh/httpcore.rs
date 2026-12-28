//! メッシュの HTTP で共有する小物（乱数・要求 ID・base64・時刻・ローカル応答）。

use bytes::{BufMut, Bytes, BytesMut};
use std::cell::Cell;

thread_local! {
    static RNG: Cell<u64> = Cell::new(seed());
}

fn seed() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let tid = std::thread::current().id();
    let h = {
        use std::hash::{Hash, Hasher};
        let mut s = std::collections::hash_map::DefaultHasher::new();
        tid.hash(&mut s);
        s.finish()
    };
    (t ^ h) | 1
}

/// スレッドローカルの xorshift64*（暗号用途ではない。LB・割合・要求 ID）。
#[inline]
pub fn rand_u64() -> u64 {
    RNG.with(|c| {
        let mut x = c.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        c.set(x);
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    })
}

#[inline]
pub fn rand_u32() -> u32 {
    (rand_u64() >> 32) as u32
}

/// UUID v4 の文字列（`x-request-id`）。
pub fn uuid_v4() -> Bytes {
    let a = rand_u64();
    let b = rand_u64();
    let mut raw = [0u8; 16];
    raw[..8].copy_from_slice(&a.to_le_bytes());
    raw[8..].copy_from_slice(&b.to_le_bytes());
    raw[6] = (raw[6] & 0x0f) | 0x40;
    raw[8] = (raw[8] & 0x3f) | 0x80;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = BytesMut::with_capacity(36);
    for (i, b) in raw.iter().enumerate() {
        if i == 4 || i == 6 || i == 8 || i == 10 {
            out.put_u8(b'-');
        }
        out.put_u8(HEX[(b >> 4) as usize]);
        out.put_u8(HEX[(b & 15) as usize]);
    }
    out.freeze()
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        })
    }
    let input: Vec<u8> = input
        .iter()
        .copied()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
        .collect();
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    for chunk in input.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
        if chunk.len() == 1 {
            return None;
        }
    }
    Some(out)
}

/// プロセス起動からの経過ミリ秒（単調）。
pub fn now_ms() -> u64 {
    static START: once_cell::sync::Lazy<std::time::Instant> =
        once_cell::sync::Lazy::new(std::time::Instant::now);
    START.elapsed().as_millis() as u64
}

pub fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// ステータスの理由句（HTTP/1.1 の応答行）。
pub fn reason(status: u16) -> &'static str {
    match status {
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
        414 => "URI Too Long",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// ホップバイホップのヘッダか（転送しない）。
pub fn is_hop_by_hop(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"connection")
        || name.eq_ignore_ascii_case(b"keep-alive")
        || name.eq_ignore_ascii_case(b"proxy-connection")
        || name.eq_ignore_ascii_case(b"transfer-encoding")
        || name.eq_ignore_ascii_case(b"upgrade")
        || name.eq_ignore_ascii_case(b"te")
        || name.eq_ignore_ascii_case(b"trailer")
        || name.eq_ignore_ascii_case(b"proxy-authenticate")
        || name.eq_ignore_ascii_case(b"proxy-authorization")
}

// B-1218: 制御プレーンから来て HTTP の先頭へ書く文字列の検査。設定の変換の時だけ呼ぶ（要求の経路からは呼ばない）。
// 読めない値は黙って落とさず、その値を持つ単位（ルート・仮想ホスト・ルート表・受け口）を閉じるか断る（消すはずの書き換えが
// 消えるのを避ける）。プロキシが自分で決めるヘッダへの操作だけは、その操作 1 つを落として警告する

/// プロキシが自分で決めるヘッダ（本文の切れ目と、接続ごとの管理）。制御プレーンの足し込み・上書きは当てない。
/// 通さないと決めたアップグレードを作る物・HTTP/1.1 と HTTP/2 で送る・捨てるが食い違う物（HTTP/2 の応答に入れると不正な形。
/// RFC 9113 §8.2.2）を含む
const PROXY_SET: [&str; 8] = [
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
];

/// [`PROXY_SET`] の名前か（大文字小文字を問わない）
pub(crate) fn is_proxy_set_header(name: &str) -> bool {
    PROXY_SET.iter().any(|n| name.eq_ignore_ascii_case(n))
}

/// 接続・TLS の誤りの文をログへ出す形（B-1246）。上流の証明書の名前が合わない時の rustls の文は、相手の SAN を生のまま
/// 含む（改行・制御文字でログの行を偽れる）。制御文字・行の区切り・双方向の制御文字をエスケープし、長さを切る。整形は
/// ログが書かれる時だけ（`debug!` が無効なら何もしない）
pub(crate) struct LogError<'a, E: ?Sized>(pub &'a E);

impl<E: std::fmt::Display + ?Sized> std::fmt::Display for LogError<'_, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::config::bounded_line(
            &self.0.to_string(),
            crate::config::MAX_LOAD_ERROR_BYTES,
        ))
    }
}

/// 本文の切れ目を決めるヘッダか。制御プレーンの削除の指定は当てない（枠付けの無い本文は、次の要求に見える）
// B-1242
pub(crate) fn is_framing_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("transfer-encoding")
}

/// 閉じたルートの応答の状態コードと本文
pub(crate) const CLOSED_ROUTE_STATUS: u16 = 500;
pub(crate) const CLOSED_ROUTE_BODY: &[u8] = b"invalid route configuration";

/// 1 つの資源の変換の間に集める、当てなかったヘッダの操作（警告）と、閉じた物（NACK の理由）。制御のスレッドだけで使う
#[derive(Debug, Default)]
pub(crate) struct ConfigNotes {
    ignored: Vec<String>,
    /// 通信が止まる物: 閉じた鎖・ルート・表
    closed: Vec<String>,
    /// 狭く閉じた物: 認可の規則の葉・効かせない CORS。通信そのものは止まらない
    leaves: Vec<String>,
    /// `leaves` に入らなかった文の数
    more_leaves: usize,
}

thread_local! {
    static NOTES: std::cell::RefCell<Option<ConfigNotes>> = const { std::cell::RefCell::new(None) };
}

/// 1 行に並べる指摘の数（超えた分は数だけ）
const NOTES_SHOWN: usize = 8;

/// 指摘の並びから、同じ文の 2 つ目以降を除く
fn unique(lines: &[String]) -> Vec<&str> {
    let mut seen = std::collections::HashSet::new();
    lines
        .iter()
        .map(String::as_str)
        .filter(|l| seen.insert(*l))
        .collect()
}

/// 指摘の並びを 1 行にする（同じ文は 1 つ。外から来た文字列の制御文字はエスケープする）
fn summary(lines: &[String]) -> Option<String> {
    let unique = unique(lines);
    if unique.is_empty() {
        return None;
    }
    let mut out = unique[..unique.len().min(NOTES_SHOWN)].join("; ");
    if unique.len() > NOTES_SHOWN {
        out.push_str(&format!(" (and {} more)", unique.len() - NOTES_SHOWN));
    }
    Some(crate::config::bounded_line(
        &out,
        crate::config::MAX_LOAD_ERROR_BYTES,
    ))
}

impl ConfigNotes {
    /// 当てなかった操作が在れば、資源 `what` の警告を 1 行出す
    pub(crate) fn warn_ignored(&self, what: &str) {
        if let Some(s) = self.ignored_summary() {
            let what = crate::config::bounded_line(what, crate::config::MAX_PART_BYTES);
            ftlog::warn!("{what}: {s}");
        }
    }

    pub(crate) fn ignored_summary(&self) -> Option<String> {
        summary(&self.ignored)
    }

    /// 閉じた物が在れば、その理由の 1 行。通信が止まる物を先に並べる（数と長さの上限で、葉の文に押し出されない）
    pub(crate) fn closed_summary(&self) -> Option<String> {
        match (summary(&self.closed), self.leaves_summary()) {
            (Some(a), Some(b)) => Some(crate::config::bounded_line(
                &format!("{a}; {b}"),
                crate::config::MAX_LOAD_ERROR_BYTES,
            )),
            (a, b) => a.or(b),
        }
    }

    /// 通信が止まる物（鎖・ルート・表）だけの 1 行
    pub(crate) fn stopped_summary(&self) -> Option<String> {
        summary(&self.closed)
    }

    /// 狭く閉じた物だけの 1 行
    pub(crate) fn leaves_summary(&self) -> Option<String> {
        let mut out = summary(&self.leaves)?;
        if self.more_leaves > 0 {
            out.push_str(&format!(" (and {} more not listed)", self.more_leaves));
        }
        Some(out)
    }

    /// 走査と変換が閉じた認可の葉の文（[`crate::mesh::wire::Unreads::closed`]）を足す
    pub(crate) fn add_leaves(&mut self, lines: Vec<String>, more: usize) {
        self.leaves.extend(lines);
        self.more_leaves = self.more_leaves.saturating_add(more);
    }

    /// 閉じた物の理由の全部の指紋。[`Self::closed_summary`] が数と長さの上限で落とす先の違いも見分ける
    // B-1253
    pub(crate) fn closed_digest(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&unique(&self.closed), &mut h);
        std::hash::Hash::hash(&unique(&self.leaves), &mut h);
        std::hash::Hash::hash(&self.more_leaves, &mut h);
        std::hash::Hasher::finish(&h)
    }
}

/// `f`（1 つの資源の変換）の間の指摘を集める
pub(crate) fn collect_notes<T>(f: impl FnOnce() -> T) -> (T, ConfigNotes) {
    let prev = NOTES.with(|n| n.replace(Some(ConfigNotes::default())));
    let out = f();
    let notes = NOTES.with(|n| n.replace(prev)).unwrap_or_default();
    (out, notes)
}

/// 指摘を 1 つ、`list` の選ぶ並びへ足す。集めていなければ、黙って落とさずにその場で警告する
fn note(list: fn(&mut ConfigNotes) -> &mut Vec<String>, line: String) {
    let left = NOTES.with(|n| match n.borrow_mut().as_mut() {
        Some(n) => {
            list(n).push(line);
            None
        }
        None => Some(line),
    });
    if let Some(line) = left {
        let line = crate::config::bounded_line(&line, crate::config::MAX_LOAD_ERROR_BYTES);
        ftlog::warn!("[mesh] {line}");
    }
}

/// 当てなかったヘッダの操作
pub(crate) fn note_ignored(line: String) {
    note(|n| &mut n.ignored, line);
}

/// 閉じた鎖・ルート・表（通信が止まる物）
pub(crate) fn note_closed(line: String) {
    note(|n| &mut n.closed, line);
}

/// 狭く閉じた物（認可の規則の葉・効かせない CORS）
pub(crate) fn note_closed_leaf(line: String) {
    note(|n| &mut n.leaves, line);
}

/// 今の指摘の位置（[`prefix_notes`] に渡す）
pub(crate) fn notes_mark() -> [usize; 3] {
    NOTES.with(|n| {
        n.borrow().as_ref().map_or([0; 3], |n| {
            [n.ignored.len(), n.closed.len(), n.leaves.len()]
        })
    })
}

/// `mark` より後の指摘の頭に、場所（仮想ホスト・ルート）を付ける。指摘が無ければ `at` は呼ばない
pub(crate) fn prefix_notes(mark: [usize; 3], at: impl FnOnce() -> String) {
    NOTES.with(|n| {
        let mut n = n.borrow_mut();
        let Some(n) = n.as_mut() else { return };
        if [n.ignored.len(), n.closed.len(), n.leaves.len()] == mark {
            return;
        }
        let at = at();
        for line in n.ignored[mark[0]..]
            .iter_mut()
            .chain(&mut n.closed[mark[1]..])
            .chain(&mut n.leaves[mark[2]..])
        {
            line.insert_str(0, &at);
        }
    });
}

/// ヘッダの値に書く文字列か（CR・LF・NUL が無い）
pub(crate) fn config_value(field: &str, v: &[u8]) -> Result<(), String> {
    if crate::http_utils::is_valid_header_value(v) {
        Ok(())
    } else {
        Err(format!("{field}: the value contains CR, LF or NUL"))
    }
}

/// `Host`・`:authority`・`location` のホストに書く文字列か（空白と制御文字が無い）
pub(crate) fn config_host(field: &str, v: &str) -> Result<(), String> {
    if v.bytes().all(|b| b > 0x20 && b != 0x7f) {
        Ok(())
    } else {
        Err(format!(
            "{field}: the value contains whitespace or a control character"
        ))
    }
}

/// 要求の行・`location` のパスに書く文字列か（空白・制御文字・`#` が無い。空は、指定なし・一致した所を消す指定なので通す）
pub(crate) fn config_path(field: &str, v: &str) -> Result<(), String> {
    if v.is_empty() || crate::http_utils::is_valid_request_target(v.as_bytes()) {
        Ok(())
    } else {
        Err(format!(
            "{field}: the value contains whitespace, a control character or '#'"
        ))
    }
}

/// 要求・応答に足し込むヘッダ。`:` で始まる名前は名前の形の検査で、`Host` は行き先の身元なので断る。プロキシが自分で決める
/// ヘッダ（[`is_proxy_set_header`]）も断る（呼び手は、その操作だけを落とすために呼ぶ前に外す。外し忘れた呼び手を通さない）
pub(crate) fn config_added_header(field: &str, name: &str, value: &[u8]) -> Result<(), String> {
    if !crate::http_utils::is_valid_header_name(name.as_bytes())
        || name.eq_ignore_ascii_case("host")
        || is_proxy_set_header(name)
    {
        return Err(format!(
            "{field}: header \"{}\" cannot be added",
            crate::config::shown(name)
        ));
    }
    if !crate::http_utils::is_valid_header_value(value) {
        return Err(format!(
            "{field}: the value of header \"{name}\" contains CR, LF or NUL"
        ));
    }
    Ok(())
}

/// Envoy の応答フラグ（`response_flags`。観測のラベル）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ResponseFlag {
    #[default]
    None,
    /// NR: ルートが無い
    NoRoute,
    /// UH: 健康な上流が無い
    NoHealthyUpstream,
    /// UF: 上流への接続失敗
    UpstreamConnectFailure,
    /// URX: リトライ上限
    UpstreamRetryLimit,
    /// UT: 上流のタイムアウト
    UpstreamTimeout,
    /// UC: 上流が接続を切った
    UpstreamConnectionTermination,
    /// DC: 下流が接続を切った
    DownstreamConnectionTermination,
    /// FI / DI: フォルト注入
    FaultInjected,
    /// UAEX: 認可の拒否（RBAC は RBAC フラグ）
    RbacDenied,
    /// NC: クラスタが無い
    NoCluster,
    /// UO: サーキットブレーカの上限（接続・保留・要求数）を超えた
    UpstreamOverflow,
    /// NFCF: ECDS のフィルタの設定が届いていない
    NoFilterConfigFound,
    /// DPE: 下流の要求がプロトコルに合わない（拒否するパス等）
    DownstreamProtocolError,
    /// IH: 認可（403）・ルート（400）の規則が見るヘッダの値を評価できない（UTF-8 でない値と正規表現・アドレスとして
    /// 読めない `X-Forwarded-For` の項目。B-1071・B-1072）
    UnevaluableValue,
}

impl ResponseFlag {
    pub fn as_str(self) -> &'static str {
        match self {
            ResponseFlag::None => "-",
            ResponseFlag::NoRoute => "NR",
            ResponseFlag::NoHealthyUpstream => "UH",
            ResponseFlag::UpstreamConnectFailure => "UF",
            ResponseFlag::UpstreamRetryLimit => "URX",
            ResponseFlag::UpstreamTimeout => "UT",
            ResponseFlag::UpstreamConnectionTermination => "UC",
            ResponseFlag::DownstreamConnectionTermination => "DC",
            ResponseFlag::FaultInjected => "FI",
            ResponseFlag::RbacDenied => "RBAC",
            ResponseFlag::NoCluster => "NC",
            ResponseFlag::NoFilterConfigFound => "NFCF",
            ResponseFlag::UpstreamOverflow => "UO",
            ResponseFlag::DownstreamProtocolError => "DPE",
            ResponseFlag::UnevaluableValue => "IH",
        }
    }
}

/// Envoy 風のローカル応答の本文（`no healthy upstream` 等）。
pub fn local_reply_body(status: u16, flag: ResponseFlag) -> &'static [u8] {
    match flag {
        ResponseFlag::NoHealthyUpstream => b"no healthy upstream",
        ResponseFlag::UpstreamConnectFailure | ResponseFlag::UpstreamRetryLimit => {
            b"upstream connect error or disconnect/reset before headers"
        }
        ResponseFlag::UpstreamTimeout => b"upstream request timeout",
        ResponseFlag::RbacDenied => b"RBAC: access denied",
        ResponseFlag::UnevaluableValue if status == 403 => b"RBAC: access denied",
        ResponseFlag::FaultInjected => b"fault filter abort",
        ResponseFlag::NoCluster => b"no cluster",
        ResponseFlag::UpstreamOverflow => {
            b"upstream connect error or disconnect/reset before headers. reset reason: overflow"
        }
        _ => match status {
            404 => b"",
            _ => b"",
        },
    }
}

/// メッシュが自分で作った応答（ローカル応答）の `content-length` の値。`None` は書かない（B-646 の第 6 段・B-701）。
///
/// 本文の段はローカル応答に無い（F-348）ので、書き手が本文を書く時点で本文は決まっている。長さは書き手が本文から決め、
/// フィルタが残した値は使わない（消した・違う値に替えた・2 つ置いたフィルタが枠付けを変えられない）。
/// - 1xx・204: 長さも本文も持たない（RFC 9110 §8.6）。最後の応答になるローカル応答は 1xx にならない（B-725: Wasm のホストは
///   500 にし、xDS の直接の応答・フォルトの注入は設定を拒否し、Linkerd のフォルトの注入は 500 にする）ので、1xx は守りのため
///   だけに残す。
/// - 304: 本文を持たない。長さは 200 の応答と同じ値のときだけ書けるが、メッシュはそれを知らないので書かない。
/// - ほか: 本文の大きさ。HEAD への応答も GET と同じ値（本文は送らない。[`local_sends_body`]）。
pub fn local_content_length(status: u16, body_len: usize) -> Option<usize> {
    match status {
        100..=199 | 204 | 304 => None,
        _ => Some(body_len),
    }
}

/// ローカル応答の本文を送るか（B-701）。HEAD への応答（RFC 9110 §9.3.2）と、本文を持たないステータス（1xx・204・304）は
/// 送らない。`head_req` はクライアントの要求が HEAD か（フィルタが書き換える前の値。クライアントはそれで応答を区切る）
pub fn local_sends_body(status: u16, body_len: usize, head_req: bool) -> bool {
    !head_req && body_len > 0 && local_content_length(status, body_len).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-1246: 上流の証明書の名前が合わない時の rustls の誤りの文は SAN を生のまま含む。ログへ出す形は 1 行で、制御文字が無い
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1246_name_mismatch_error_is_logged_on_one_line() {
        use crate::mesh::identity::{self, test_pki};
        let ca = test_pki::root("b1246-ca");
        let uri = "spiffe://a/x\r\nforged line\u{1b}[31m";
        let srv = test_pki::leaf(&ca, 1, "other.test", uri);
        identity::set_roots_pem("b1246-roots", ca.pem.as_bytes()).unwrap();
        let client =
            identity::client_config(None, Some("b1246-roots"), Vec::new(), &[], false).unwrap();
        let refused = test_pki::Pair::new(client, test_pki::stock_server(&srv, &[]), "srv.test")
            .handshake(false)
            .unwrap_err();
        let e = std::io::Error::new(std::io::ErrorKind::InvalidData, refused.error().clone());
        let raw = e.to_string();
        assert!(
            raw.contains('\n') && raw.contains('\u{1b}'),
            "the premise: {raw:?}"
        );
        let line = LogError(&e).to_string();
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(line.contains("forged line"), "{line:?}");
    }

    /// B-1218: プロキシが決めるヘッダは、呼び手が外し忘れても足し込めない
    #[test]
    fn b1218_added_header_refuses_the_proxy_set_names() {
        for name in PROXY_SET {
            for name in [name.to_string(), name.to_ascii_uppercase()] {
                let e = config_added_header("f", &name, b"v").unwrap_err();
                assert!(e.contains("cannot be added"), "{e}");
            }
        }
        assert_eq!(config_added_header("f", "x-a", b"v"), Ok(()));
    }

    #[test]
    fn base64_roundtrip() {
        for s in [
            &b""[..],
            b"a",
            b"ab",
            b"abc",
            b"hello world",
            &[0u8, 255, 1, 2],
        ] {
            let e = base64_encode(s);
            assert_eq!(base64_decode(e.as_bytes()).unwrap(), s);
        }
        assert_eq!(base64_encode(b"abc"), "YWJj");
    }

    #[test]
    fn uuid_shape() {
        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(u[14], b'4');
        assert_ne!(uuid_v4(), u);
    }
}

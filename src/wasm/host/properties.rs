//! Properties Host Functions

use crate::wasm::exports::GuestMemory;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wasmtime::{Caller, Linker};

use crate::wasm::constants::*;
use crate::wasm::context::HostState;

/// `get_property` の値。
///
/// B-178: 要求のパス・`plugin_data` 等は共有している `Arc` をそのまま持ち、ゲストのメモリへ 1 回写すだけにする
/// （以前は呼ぶたびに `Vec` へ複製していた。`data_files` は数 MB もあり得る）。
pub(crate) enum PropertyValue {
    /// 共有しているバイト列（`plugin_data.<name>`）
    Shared(Arc<[u8]>),
    /// 共有している文字列（パス・メソッド・クライアントの IP・プラグイン名）
    Str(Arc<str>),
    /// 共有している文字列の先頭の何バイトか（クエリ文字列を除いたパス。F-338）
    StrPrefix(Arc<str>, usize),
    /// 定数
    Static(&'static [u8]),
    /// 8 バイトのリトルエンディアンの整数（Envoy の int・uint・timestamp・duration の形。F-338: 確保しない）
    Num([u8; 8]),
    /// その場で書いたアドレス（`ip:port`。B-562: 確保しない）
    Addr(AddrText),
    /// その場で作った値
    Owned(Vec<u8>),
}

impl PropertyValue {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            PropertyValue::Shared(b) => b,
            PropertyValue::Str(s) => s.as_bytes(),
            PropertyValue::StrPrefix(s, n) => s.as_bytes().get(..*n).unwrap_or_default(),
            PropertyValue::Static(b) => b,
            PropertyValue::Num(n) => n,
            PropertyValue::Addr(a) => a.as_bytes(),
            PropertyValue::Owned(v) => v,
        }
    }
}

/// `ip:port`（IPv6 は `[ip]:port`。Envoy のアドレスの文字列と同じ形）をスタックのバッファに書いたもの（B-562）
pub(crate) struct AddrText {
    /// 最も長いものは IPv6 の `[` + 45 + `%` + 10（スコープ ID）+ `]:` + 5 = 64 バイト
    buf: [u8; 64],
    len: u8,
}

impl AddrText {
    /// IPv4 は書式化の機構（`core::fmt`）を通さずに 1 桁ずつ書く（`source.address` を要求ごとに読むフィルタの費用。
    /// `write!` は 1 回で千命令を超える）。IPv6 の省略（`::`）は標準の書式に任せる。ただし先頭の 6 語だけが 0 の IPv4 互換の
    /// アドレスは、Envoy が使う `inet_ntop`（glibc）と同じく `::a.b.c.d` と書く（標準の書式は `::c000:201`）。IPv6 のスコープ ID
    /// は 0 でなければ `%` と 10 進の番号で付ける（Envoy v1.36.0 の `Ipv6Instance::Ipv6Helper::makeFriendlyAddress` と同じ。
    /// インタフェースの名前にはしない）
    pub(crate) fn new(addr: std::net::SocketAddr) -> Self {
        let mut t = Self {
            buf: [0; 64],
            len: 0,
        };
        let mut n = match addr {
            std::net::SocketAddr::V4(a) => {
                let [a0, a1, a2, a3] = a.ip().octets();
                let mut n = push_octet(&mut t.buf, 0, a0);
                for o in [a1, a2, a3] {
                    t.buf[n] = b'.';
                    n = push_octet(&mut t.buf, n + 1, o);
                }
                n
            }
            std::net::SocketAddr::V6(a) => {
                use std::io::Write;
                t.buf[0] = b'[';
                let mut cur = std::io::Cursor::new(&mut t.buf[1..]);
                // 45 バイト（IPv6 の表記の最大）と `%` と 10 桁は 63 バイトに収まるので失敗しない
                let seg = a.ip().segments();
                if seg[..6] == [0; 6] && seg[6] != 0 {
                    let o = a.ip().octets();
                    let _ = write!(
                        cur,
                        "::{}",
                        std::net::Ipv4Addr::new(o[12], o[13], o[14], o[15])
                    );
                } else {
                    let _ = write!(cur, "{}", a.ip());
                }
                if a.scope_id() != 0 {
                    let _ = write!(cur, "%{}", a.scope_id());
                }
                let n = 1 + cur.position() as usize;
                t.buf[n] = b']';
                n + 1
            }
        };
        t.buf[n] = b':';
        n += 1;
        let mut port = itoa::Buffer::new();
        let port = port.format(addr.port()).as_bytes();
        t.buf[n..n + port.len()].copy_from_slice(port);
        t.len = (n + port.len()) as u8;
        t
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }
}

/// `buf[n..]` に 0〜255 を 10 進で書き、書いた後の位置を返す
fn push_octet(buf: &mut [u8; 64], mut n: usize, o: u8) -> usize {
    if o >= 100 {
        buf[n] = b'0' + o / 100;
        n += 1;
    }
    if o >= 10 {
        buf[n] = b'0' + (o / 10) % 10;
        n += 1;
    }
    buf[n] = b'0' + o % 10;
    n + 1
}

/// Envoy の int（64 ビット）の形（8 バイトのリトルエンディアン。F-338）
fn int(v: u64) -> PropertyValue {
    PropertyValue::Num(v.to_le_bytes())
}

/// `now` から `elapsed` だけ前の時刻を Unix エポックからのナノ秒にする（Envoy の timestamp の形。F-338）。
///
/// 壁時計が戻るホスト（NTP の step・VM の時刻同期・WSL2）でも panic しない: エポックより前は 0、i64 に収まらなければ
/// `i64::MAX` に飽和させる。戻った分だけ過去の時刻になる。
pub(crate) fn unix_nanos_before(now: SystemTime, elapsed: Duration) -> i64 {
    let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since_epoch.saturating_sub(elapsed).as_nanos()).unwrap_or(i64::MAX)
}

/// `request.time`: 要求の開始時刻（[`crate::wasm::RequestInfo::start`]）の Unix エポックからのナノ秒。要求の属性の無い
/// context（メッシュのデータプレーン・L4）は読んだ時刻（F-338）
fn request_time_nanos(start: Option<Instant>) -> i64 {
    // 経過を先に測ってから壁時計を読む（逆にすると、間の時間だけ開始より前の値になる）
    let elapsed = start.map_or(Duration::ZERO, |s| s.elapsed());
    unix_nanos_before(SystemTime::now(), elapsed)
}

/// 接続の両端（B-562）。HTTP の context は要求の属性のもの（ルートのどのモジュールも接続の属性を読めなければ `None`）、
/// 要求の属性の無い context は L4 のネットワークフィルタの接続のもの（メッシュ・試験は `None`）
fn conn(state: &HostState) -> Option<&crate::wasm::ConnAddrs> {
    match &state.http_ctx.request_info {
        Some(i) => i.conn.as_deref(),
        None => state.http_ctx.network_conn.as_deref(),
    }
}

/// 要求の属性の群 `group` の値が context にあるか（B-563・B-564）。群の値は群のあるルートでだけ段の始まりに置き直し、
/// 戻さない（[`crate::wasm::HttpContext::code_details`]）ので、群の無いルートでは置いていない（前の要求の）値を見せない。
/// 要求の属性の無い context（メッシュ・試験）は群を持たない（値は置いたものだけ）
fn has_group(state: &HostState, group: u8) -> bool {
    state
        .http_ctx
        .request_info
        .as_ref()
        .is_none_or(|i| i.attrs & group != 0)
}

/// Get property value by path
pub(crate) fn get_property_value(state: &HostState, path: &str) -> Option<PropertyValue> {
    use PropertyValue::{Owned, Shared, Static, Str, StrPrefix};
    // Check capability
    // B-1009: `plugin_root_id` は `allowed_properties` に関係なく読める（C++ SDK は root の context を作るときに必ず読み、
    // 失敗を abort にする。Envoy は常に読める。中身は運用者がこのプラグインに書いた設定の値だけ）。名前は断るときにだけ見る
    if !state.http_ctx.capabilities.is_property_allowed(path) && path != "plugin_root_id" {
        return None;
    }

    match path {
        // Request properties
        "request.path" => Some(Str(state.http_ctx.request_path.clone())),
        // Envoy と同じくクエリ文字列を除く（F-338。`request.path` は含む）
        "request.url_path" => {
            let path = &state.http_ctx.request_path;
            Some(StrPrefix(
                path.clone(),
                path.find('?').unwrap_or(path.len()),
            ))
        }
        // B-408: HTTP/2・HTTP/3 は `:authority`（以前は `host` ヘッダだけを見ていたので取れなかった）
        "request.host" => state
            .http_ctx
            .request_authority()
            .map(|v| Owned(v.to_vec())),
        "request.method" => Some(Str(state.http_ctx.request_method.clone())),
        // B-408: 以前は常に `https`・`HTTP/1.1` だった
        "request.scheme" => Some(Static(state.http_ctx.request_scheme().as_bytes())),
        "request.protocol" => Some(Static(state.http_ctx.request_protocol().as_bytes())),
        "request.query" => Some(Owned(state.http_ctx.request_query.as_bytes().to_vec())),
        // F-338: 数値と時刻は Envoy と同じ形（int は 64 ビット、timestamp は Unix エポックからのナノ秒の int64。どちらも
        // 8 バイトのリトルエンディアン）。以前は 10 進の文字列で、`request.time` は読んだときの秒だった
        "request.time" => Some(PropertyValue::Num(
            request_time_nanos(state.http_ctx.request_info.as_ref().map(|i| i.start)).to_le_bytes(),
        )),
        // B-563: 要求ヘッダの大きさ（名前と値の長さの和。擬似ヘッダを含む）と、その段までに受けた本文のバイト数の和（Envoy の
        // `bytesReceived` + `HeaderMap::byteSize`。要求ヘッダの段は 0、本文の段は受けた分、その後は本文の全体。段の始まりに
        // 要求の並びが決める）。要求の属性の無い context（メッシュ・L4）は今までどおり本文の段の本文の長さ
        "request.total_size" => Some(int(match &state.http_ctx.request_info {
            Some(info) if info.attrs & crate::wasm::attr_group::SIZES != 0 => {
                let sizes = state.http_ctx.request_sizes;
                u64::from(sizes.header).saturating_add(sizes.received)
            }
            Some(_) => 0,
            None => state.http_ctx.request_body.len() as u64,
        })),
        // B-563: 本文の大きさ（`Content-Length` があればその値、無ければその段までに受けたバイト数。Envoy と同じ）
        "request.size" => match &state.http_ctx.request_info {
            Some(info) if info.attrs & crate::wasm::attr_group::SIZES != 0 => {
                let sizes = state.http_ctx.request_sizes;
                Some(int(if sizes.content_length > 0 {
                    sizes.content_length
                } else {
                    sizes.received
                }))
            }
            Some(_) => Some(int(0)),
            None => None,
        },
        // 要求を受けてからの時間のナノ秒（Envoy の duration。値があるのは要求を終えた後のログの段だけ。Envoy と同じ）。
        // 読んだときに時計を読む（Wasm のフィルタが読んだときだけ）
        "request.duration" => match &state.http_ctx.request_info {
            Some(info) if state.http_ctx.log_phase => Some(PropertyValue::Num(
                i64::try_from(info.start.elapsed().as_nanos())
                    .unwrap_or(i64::MAX)
                    .to_le_bytes(),
            )),
            _ => None,
        },

        // Response properties
        // 応答がまだ無ければ値が無い（Envoy と同じ。以前は 0 を返していた。F-338）。応答ヘッダの段・ログの段は応答ヘッダの
        // 表のステータス、その後の段は要求の並びのステータス（F-336）
        "response.code" => match (state.http_ctx.response_status, state.http_ctx.response_code) {
            (0, 0) => None,
            (0, status) | (status, _) => Some(int(u64::from(status))),
        },
        // B-564: 応答の出どころ（上流の応答は `via_upstream`、フィルタのローカル応答は渡された details、veil 自身の応答は
        // Envoy の近い値）。応答がまだ無ければ値が無い（Envoy と同じ。以前は常に `via veil-proxy`）
        "response.code_details" => has_group(state, crate::wasm::attr_group::DETAILS)
            .then_some(state.http_ctx.code_details.as_ref())
            .flatten()
            .map(|d| match d {
                crate::wasm::types::CodeDetails::Static(s) => Static(s.as_bytes()),
                crate::wasm::types::CodeDetails::Local(b) => Shared(b.clone()),
            }),

        // Connection properties
        // B-562: 下流の接続の相手の `ip:port`（以前は IP だけ）。どの段でも同じ。Unix ドメインソケットの接続はリスナーの
        // ソケットの名前（Envoy の pipe）。要求の属性の無い context は L4 の接続の両端、それも無ければ（メッシュ）今までどおり
        // context のアドレス。要求の属性に接続の両端が無い（ルートのどのモジュールも `source.*`・`destination.*` を読めない）
        // ときも context のアドレス（ここまで来るモジュールは無い）
        "source.address" => Some(match conn(state) {
            Some(c) => match &c.pipe {
                Some(p) => Shared(p.clone()),
                None => PropertyValue::Addr(AddrText::new(c.peer)),
            },
            None => Str(state.http_ctx.client_ip.clone()),
        }),
        "source.port" => conn(state)
            .filter(|c| c.pipe.is_none())
            .map(|c| int(u64::from(c.peer.port()))),
        // B-562: 下流の接続の自分の側の `ip:port`（以前は常に `0.0.0.0:0`）。Unix ドメインソケットの接続はリスナーのソケットの
        // 名前で、ポートは無い。HTTP/3 のワーカーがワイルドカードのアドレスで受けているときは、そのアドレス（`0.0.0.0:443` 等。
        // Envoy はクライアントが送った宛先のアドレス。B-645）。分からない（メッシュ・自分の側を読めなかった）ときは以前と同じ
        // `0.0.0.0:0`（以前の版で読めていたフィルタが値の無さで止まらない）
        "destination.address" => Some(match conn(state) {
            Some(crate::wasm::ConnAddrs { pipe: Some(p), .. }) => Shared(p.clone()),
            Some(crate::wasm::ConnAddrs { local: Some(a), .. }) => {
                PropertyValue::Addr(AddrText::new(*a))
            }
            _ => Static(b"0.0.0.0:0"),
        }),
        "destination.port" => conn(state)
            .filter(|c| c.pipe.is_none())
            .and_then(|c| c.local)
            .map(|a| int(u64::from(a.port()))),

        // Plugin properties
        "plugin_name" => Some(Str(state.http_ctx.plugin_name.clone())),
        // F-347: Envoy の `vm_config.vm_id`。veil に VM の ID の設定は無いので、Envoy の既定（設定しないとき）と同じ空の文字列
        "plugin_vm_id" => Some(Static(b"")),
        // B-1008: 設定しないときは空の文字列（Envoy の既定。C++ SDK は `""` で登録したフィルタをこの名前で引く）
        "plugin_root_id" => Some(match &state.http_ctx.plugin_root_id {
            Some(r) => Str(r.clone()),
            None => Static(b"0"),
        }),

        // 起動時に読んだファイル（`[[wasm.modules]] data_files`。F-271）。複製しない（B-178）
        p if p.starts_with("plugin_data.") => state
            .http_ctx
            .plugin_data
            .get(&p["plugin_data.".len()..])
            .map(|d| Shared(d.clone())),

        // Check custom_properties for user-defined properties
        _ => state
            .http_ctx
            .custom_properties
            .get(path)
            .map(|v| Owned(v.clone())),
    }
}

/// Helper to read string from WASM memory
fn read_bytes(caller: &mut Caller<'_, HostState>, ptr: i32, len: i32) -> Option<Vec<u8>> {
    let memory = caller.guest_memory()?;
    let data = memory.data(caller);

    let start = ptr as u32 as usize;
    let end = start + len as u32 as usize;

    if end > data.len() {
        return None;
    }

    Some(data[start..end].to_vec())
}

/// `.` で繋いだプロパティのパス。短いものはスタックに置く（B-178: 呼ぶたびに確保しない）
pub(crate) struct PropertyPath {
    buf: [u8; 128],
    len: usize,
    heap: Option<String>,
}

impl PropertyPath {
    pub(crate) fn new() -> Self {
        Self {
            buf: [0; 128],
            len: 0,
            heap: None,
        }
    }

    fn push(&mut self, part: &[u8]) {
        if let Some(h) = &mut self.heap {
            h.push_str(&String::from_utf8_lossy(part));
            return;
        }
        if std::str::from_utf8(part).is_ok() && self.len + part.len() <= self.buf.len() {
            self.buf[self.len..self.len + part.len()].copy_from_slice(part);
            self.len += part.len();
        } else {
            let mut h = String::from(self.as_str());
            h.push_str(&String::from_utf8_lossy(part));
            self.heap = Some(h);
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0 && self.heap.as_ref().is_none_or(String::is_empty)
    }

    /// 空にする（バッファを 0 で埋め直さない。F-331）
    fn clear(&mut self) {
        self.len = 0;
        self.heap = None;
    }

    pub(crate) fn as_str(&self) -> &str {
        match &self.heap {
            Some(h) => h,
            // push は UTF-8 の要素だけを buf に入れる
            None => std::str::from_utf8(&self.buf[..self.len]).unwrap_or(""),
        }
    }
}

/// よく使うプロパティの、ゲストが渡す形（SDK の NUL 区切り）と `.` で繋いだ名前（F-331: [`parse_path_into`] で組み立てずに
/// バイト列のまま照合する。どれも長さ付きの形としては読めない〈先頭 4 バイトの要素の数がデータに収まらない〉ので、
/// [`parse_path_into`] と同じ名前になる）
const KNOWN_PROPERTIES: [(&[u8], &str); 14] = [
    (b"request\0path", "request.path"),
    (b"request\0url_path", "request.url_path"),
    (b"request\0method", "request.method"),
    (b"request\0host", "request.host"),
    (b"request\0scheme", "request.scheme"),
    (b"request\0protocol", "request.protocol"),
    (b"request\0query", "request.query"),
    (b"source\0address", "source.address"),
    (b"source\0port", "source.port"),
    (b"destination\0address", "destination.address"),
    (b"destination\0port", "destination.port"),
    (b"response\0code", "response.code"),
    (b"plugin_name", "plugin_name"),
    (b"plugin_root_id", "plugin_root_id"),
];

/// ゲストの渡したパスがよく使うプロパティ（[`KNOWN_PROPERTIES`]。最後の NUL 1 つは無視する）ならその名前
fn known_property(raw: &[u8]) -> Option<&'static str> {
    let raw = raw.strip_suffix(b"\0").unwrap_or(raw);
    KNOWN_PROPERTIES
        .iter()
        .find(|(k, _)| *k == raw)
        .map(|&(_, name)| name)
}

/// [`parse_path`] の確保しない版。読めたら true
pub(crate) fn parse_path_into(data: &[u8], out: &mut PropertyPath) -> bool {
    if parse_len_prefixed_into(data, out) {
        return true;
    }
    out.clear();
    for part in data.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        if !out.is_empty() {
            out.push(b".");
        }
        out.push(part);
    }
    !out.is_empty()
}

fn parse_len_prefixed_into(data: &[u8], out: &mut PropertyPath) -> bool {
    if data.len() < 4 {
        return false;
    }
    let num_parts = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if num_parts > (data.len() - 4) / 4 {
        return false;
    }
    let mut pos = 4;
    for i in 0..num_parts {
        if pos + 4 > data.len() {
            return false;
        }
        let part_len =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if part_len > data.len() - pos {
            return false;
        }
        if i > 0 {
            out.push(b".");
        }
        out.push(&data[pos..pos + part_len]);
        pos += part_len;
    }
    true
}

/// Parse property path from bytes
fn parse_path(data: &[u8]) -> Option<String> {
    // Proxy-Wasm の SDK（Rust・C++）と Envoy はパスの要素を NUL で区切る（`request\0path`）。
    // 従来の長さ付きの形式で読めなければ NUL 区切りとして読む（B-131）。
    parse_len_prefixed_path(data).or_else(|| {
        if data.is_empty() {
            return None;
        }
        let parts: Vec<String> = data
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect();
        (!parts.is_empty()).then(|| parts.join("."))
    })
}

fn parse_len_prefixed_path(data: &[u8]) -> Option<String> {
    // Path is serialized as: [num_parts:4][part1_len:4][part1]...
    if data.len() < 4 {
        return None;
    }

    let num_parts = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    // 要素の数はゲストが渡すバイト列の値。各要素は少なくとも長さの 4 バイトを持つので、それより多い数は
    // 長さ付きの形式ではない（NUL 区切りの `plug...` を数として読むと 17 億になり、`with_capacity` が 41GB を
    // 確保しようとして OpenBSD で abort した。Linux は overcommit で気付かない。Wasm のモジュールが
    // ホストを落とせる確保なので、確保の前に断る）
    if num_parts > (data.len() - 4) / 4 {
        return None;
    }
    let mut parts = Vec::with_capacity(num_parts);
    let mut pos = 4;

    for _ in 0..num_parts {
        if pos + 4 > data.len() {
            return None;
        }
        let part_len =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;

        if pos + part_len > data.len() {
            return None;
        }
        let part = String::from_utf8_lossy(&data[pos..pos + part_len]).to_string();
        pos += part_len;

        parts.push(part);
    }

    Some(parts.join("."))
}

/// Add properties functions to linker
pub fn add_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    // proxy_get_property
    // ゲストのアロケータを今のファイバーの上で呼ぶ同期のホスト関数（F-318。`exports::allocate_guest_memory`）
    linker.func_wrap(
        "env",
        "proxy_get_property",
        |mut caller: Caller<'_, HostState>,
         path_ptr: i32,
         path_size: i32,
         return_value_ptr: i32,
         return_value_size: i32|
         -> anyhow::Result<i32> {
            // Read path from WASM memory（B-178: 短いパスはスタックで組み立てる。F-331: よく使うプロパティは組み立てずに
            // 照合する）
            let mut parsed = None;
            let known = {
                let memory = match caller.guest_memory() {
                    Some(mem) => mem,
                    _ => return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS),
                };
                let data = memory.data(&caller);
                let (start, len) = (path_ptr as u32 as usize, path_size as u32 as usize);
                let raw = match start.checked_add(len).and_then(|end| data.get(start..end)) {
                    Some(r) => r,
                    None => return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS),
                };
                let known = known_property(raw);
                if known.is_none() {
                    let path = parsed.insert(PropertyPath::new());
                    if !parse_path_into(raw, path) {
                        return Ok(PROXY_RESULT_PARSE_FAILURE);
                    }
                }
                known
            };
            let path = known.unwrap_or_else(|| parsed.as_ref().map_or("", PropertyPath::as_str));

            // 権限は get_property_value が見る
            let value = match get_property_value(caller.data(), path) {
                Some(v) => v,
                None => return Ok(PROXY_RESULT_NOT_FOUND),
            };
            let value = value.as_bytes();

            // Allocate memory and write value
            let ptr = match crate::wasm::exports::allocate_guest_memory(&mut caller, value.len())? {
                Some(p) => p,
                None => return Ok(PROXY_RESULT_INTERNAL_FAILURE),
            };

            // 値と、その場所・長さを書く（ゲストのアロケータを呼んだ後なのでメモリを引き直す）。3 つの場所を全部
            // 確かめてから書く（どれかが外れていればゲストのメモリを変えない。以前は値を書いてから場所を見ていた）
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS),
            };
            let data = memory.data_mut(&mut caller);
            let len = data.len();
            let fits =
                |offset: usize, n: usize| offset.checked_add(n).is_some_and(|end| end <= len);
            let start = ptr as u32 as usize;
            let ptr_offset = return_value_ptr as u32 as usize;
            let size_offset = return_value_size as u32 as usize;
            if !fits(start, value.len()) || !fits(ptr_offset, 4) || !fits(size_offset, 4) {
                return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS);
            }
            data[start..start + value.len()].copy_from_slice(value);
            data[ptr_offset..ptr_offset + 4].copy_from_slice(&ptr.to_le_bytes());
            data[size_offset..size_offset + 4].copy_from_slice(&(value.len() as i32).to_le_bytes());

            Ok(PROXY_RESULT_OK)
        },
    )?;

    // proxy_set_property
    linker.func_wrap(
        "env",
        "proxy_set_property",
        |mut caller: Caller<'_, HostState>,
         path_ptr: i32,
         path_size: i32,
         value_ptr: i32,
         value_size: i32|
         -> i32 {
            // Read path from WASM memory
            let path_data = match read_bytes(&mut caller, path_ptr, path_size) {
                Some(d) => d,
                None => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            let path = match parse_path(&path_data) {
                Some(p) => p,
                None => return PROXY_RESULT_PARSE_FAILURE,
            };

            // Read value from WASM memory
            let value = if value_size > 0 {
                match read_bytes(&mut caller, value_ptr, value_size) {
                    Some(v) => v,
                    None => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
                }
            } else {
                Vec::new()
            };

            // Check capability
            let state = caller.data();
            if !state.http_ctx.capabilities.allow_property_write {
                ftlog::debug!("WASM: proxy_set_property - property write not allowed");
                return PROXY_RESULT_NOT_ALLOWED;
            }

            // Set the property
            let state = caller.data_mut();
            match path.as_str() {
                // Allow setting some request properties
                "request.path" => {
                    if let Ok(s) = String::from_utf8(value) {
                        state.http_ctx.request_path = std::sync::Arc::from(s);
                        state.http_ctx.request_line_overridden = true;
                        return PROXY_RESULT_OK;
                    }
                    PROXY_RESULT_PARSE_FAILURE
                }
                "request.method" => {
                    if let Ok(s) = String::from_utf8(value) {
                        state.http_ctx.request_method = std::sync::Arc::from(s);
                        state.http_ctx.request_line_overridden = true;
                        return PROXY_RESULT_OK;
                    }
                    PROXY_RESULT_PARSE_FAILURE
                }
                // For all other properties, store in custom_properties
                _ => {
                    state.http_ctx.custom_properties.insert(path.clone(), value);
                    ftlog::debug!("WASM: proxy_set_property '{}' set", path);
                    PROXY_RESULT_OK
                }
            }
        },
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        get_property_value, known_property, parse_len_prefixed_into, parse_len_prefixed_path,
        parse_path, parse_path_into, AddrText, PropertyPath, PropertyValue, KNOWN_PROPERTIES,
    };
    use crate::wasm::capabilities::ModuleCapabilities;
    use crate::wasm::context::{HostState, HttpContext};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn state_with(allowed: &[&str]) -> HostState {
        let caps = ModuleCapabilities {
            allowed_properties: allowed.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        HostState::new(HttpContext::new(1, caps))
    }

    /// B-178: `plugin_data.<name>` は読み込んだバイト列そのもの（`Arc`）を返し、複製しない
    #[test]
    fn plugin_data_is_shared_not_copied() {
        let data: Arc<[u8]> = Arc::from(&b"[1,2,3]"[..]);
        let mut map = HashMap::new();
        map.insert("dataset".to_string(), data.clone());
        let mut st = state_with(&["plugin_data.*", "request.path"]);
        st.http_ctx.plugin_data = Arc::new(map);
        st.http_ctx.request_path = Arc::from("/json/1?m=2");
        match get_property_value(&st, "plugin_data.dataset") {
            Some(PropertyValue::Shared(b)) => assert!(Arc::ptr_eq(&b, &data)),
            _ => panic!("plugin_data must be returned as the shared bytes"),
        }
        match get_property_value(&st, "request.path") {
            Some(PropertyValue::Str(p)) => {
                assert!(Arc::ptr_eq(&p, &st.http_ctx.request_path));
                assert_eq!(p.as_bytes(), b"/json/1?m=2");
            }
            _ => panic!("request.path must be returned as the shared string"),
        }
        assert!(get_property_value(&st, "plugin_data.missing").is_none());
        // 許可の無いプロパティは読めない
        assert!(
            get_property_value(&state_with(&["request.path"]), "plugin_data.dataset").is_none()
        );
    }

    /// B-408: `request.host`・`request.scheme`・`request.protocol` は要求の属性から（HTTP/2・HTTP/3 の `:authority`、
    /// 平文の `http`、プロトコルの版）。属性が無い context は `Host` ヘッダ・`https`・`HTTP/1.1`
    #[test]
    fn b408_request_host_scheme_protocol_follow_request_info() {
        let props = ["request.host", "request.scheme", "request.protocol"];
        let read = |st: &HostState| {
            props.map(|p| get_property_value(st, p).map(|v| v.as_bytes().to_vec()))
        };
        let mut st = state_with(&props);
        st.http_ctx.request_headers = vec![(b"Host".to_vec(), b"h1.example".to_vec())];
        assert_eq!(
            read(&st),
            [
                Some(b"h1.example".to_vec()),
                Some(b"https".to_vec()),
                Some(b"HTTP/1.1".to_vec())
            ]
        );
        st.http_ctx.request_headers.clear();
        st.http_ctx.request_info = Some(crate::wasm::RequestInfo {
            authority: Arc::from("h2.example:8080"),
            scheme: "http",
            protocol: "HTTP/2",
            start: std::time::Instant::now(),
            conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                "192.0.2.7:40000".parse().unwrap(),
                None,
                true,
            ))),
            attrs: crate::wasm::attr_group::ALL,
        });
        assert_eq!(
            read(&st),
            [
                Some(b"h2.example:8080".to_vec()),
                Some(b"http".to_vec()),
                Some(b"HTTP/2".to_vec())
            ]
        );
    }

    /// F-336・B-562: `source.address` はどの段でも要求の属性の接続の相手の `ip:port`（要求の属性の無い context〈メッシュ〉は
    /// 今までどおり context の IP）。`response.code` は応答ヘッダの表のステータスが無ければ要求の並びのステータス（応答本文の
    /// 段等）
    #[test]
    fn f336_source_address_and_response_code_outside_their_phases() {
        let read =
            |st: &HostState, p: &str| get_property_value(st, p).map(|v| v.as_bytes().to_vec());
        let mut st = state_with(&["*"]);
        assert_eq!(read(&st, "source.address"), Some(Vec::new()));
        st.http_ctx.request_info = Some(crate::wasm::RequestInfo {
            authority: Arc::from("a.example"),
            scheme: "https",
            protocol: "HTTP/2",
            start: std::time::Instant::now(),
            conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                "192.0.2.7:40000".parse().unwrap(),
                None,
                true,
            ))),
            attrs: crate::wasm::attr_group::ALL,
        });
        assert_eq!(
            read(&st, "source.address"),
            Some(b"192.0.2.7:40000".to_vec())
        );
        st.http_ctx.client_ip = Arc::from("198.51.100.1");
        assert_eq!(
            read(&st, "source.address"),
            Some(b"192.0.2.7:40000".to_vec())
        );
        st.http_ctx.request_info = None;
        assert_eq!(read(&st, "source.address"), Some(b"198.51.100.1".to_vec()));

        assert_eq!(read(&st, "response.code"), None);
        st.http_ctx.response_code = 503;
        assert_eq!(
            read(&st, "response.code"),
            Some(503u64.to_le_bytes().to_vec())
        );
        st.http_ctx.set_response(201, vec![]);
        assert_eq!(
            read(&st, "response.code"),
            Some(201u64.to_le_bytes().to_vec())
        );
    }

    /// F-338: 数値と時刻のプロパティは 8 バイトのリトルエンディアン（Envoy の形）で、その場の配列で返す（確保しない）。
    /// 許可の検査は文字列の値と同じ（パスそのもの・接頭辞・`*`。許していなければ値が無い）。応答の前の `response.code` は値が無い
    #[test]
    fn f338_numbers_are_8_byte_le_and_need_permission() {
        let props = ["request.time", "request.total_size", "response.code"];
        for allowed in [&["*"][..], &["request.*", "response.*"], &props] {
            let mut st = state_with(allowed);
            st.http_ctx
                .set_request_body(bytes::Bytes::from_static(b"hello"), true);
            // 応答の前: response.code は無い（以前は "0"）
            assert!(get_property_value(&st, "response.code").is_none());
            st.http_ctx.set_response(201, vec![]);
            for p in props {
                assert!(
                    matches!(get_property_value(&st, p), Some(PropertyValue::Num(_))),
                    "{p} with {allowed:?}"
                );
            }
            let read = |p: &str| get_property_value(&st, p).map(|v| v.as_bytes().to_vec());
            assert_eq!(
                read("request.total_size"),
                Some(5u64.to_le_bytes().to_vec())
            );
            assert_eq!(read("response.code"), Some(201u64.to_le_bytes().to_vec()));
            assert_eq!(read("request.time").map(|v| v.len()), Some(8));
        }
        // 許していないプロパティは、値があっても読めない
        for allowed in [
            &["request.path"][..],
            &["request.time.x"],
            &["response.code_details"],
            &[],
        ] {
            let mut st = state_with(allowed);
            st.http_ctx.set_response(200, vec![]);
            for p in props {
                assert!(get_property_value(&st, p).is_none(), "{p} with {allowed:?}");
            }
        }
    }

    /// F-338: `request.time` は要求の開始時刻（`RequestInfo::start`）の Unix ナノ秒。要求の属性の無い context は読んだ時刻。
    /// 壁時計が戻っても・エポックより前でも・開始時刻が先でも panic しない（飽和する）
    #[test]
    fn f338_request_time_is_the_request_start_and_saturates() {
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
        let nanos = |st: &HostState| {
            let v = get_property_value(st, "request.time").unwrap();
            i64::from_le_bytes(v.as_bytes().try_into().unwrap())
        };
        let wall = |t: SystemTime| t.duration_since(UNIX_EPOCH).unwrap().as_nanos() as i64;
        let tolerance = Duration::from_secs(1).as_nanos() as i64;
        let ago = Duration::from_secs(10);
        let mut st = state_with(&["request.time"]);
        // 要求の属性が無い: 読んだ時刻
        let before = wall(SystemTime::now());
        let t = nanos(&st);
        let after = wall(SystemTime::now());
        assert!(
            before - tolerance <= t && t <= after + tolerance,
            "{before} {t} {after}"
        );
        // 10 秒前に始まった要求: 10 秒前の時刻（読んだ時刻ではない）
        let start = Instant::now()
            .checked_sub(ago)
            .expect("monotonic clock older than 10s");
        st.http_ctx.request_info = Some(crate::wasm::RequestInfo {
            authority: Arc::from("a.example"),
            scheme: "https",
            protocol: "HTTP/1.1",
            start,
            conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                "192.0.2.7:40000".parse().unwrap(),
                None,
                true,
            ))),
            attrs: crate::wasm::attr_group::ALL,
        });
        let before = wall(SystemTime::now()) - ago.as_nanos() as i64;
        let t = nanos(&st);
        let after = wall(SystemTime::now()) - ago.as_nanos() as i64;
        assert!(
            before - tolerance <= t && t <= after + tolerance,
            "{before} {t} {after}"
        );
        // 開始時刻が今より後（単調時計では起きないが）: 読んだ時刻
        if let Some(i) = st.http_ctx.request_info.as_mut() {
            i.start = Instant::now() + Duration::from_secs(3600);
        }
        let before = wall(SystemTime::now());
        let t = nanos(&st);
        assert!(t >= before - tolerance, "{before} {t}");

        // 飽和: 壁時計がエポックより前・経過がエポックからの時間より長い・i64 に収まらない
        if let Some(pre_epoch) = UNIX_EPOCH.checked_sub(Duration::from_secs(5)) {
            assert_eq!(super::unix_nanos_before(pre_epoch, Duration::ZERO), 0);
            assert_eq!(super::unix_nanos_before(pre_epoch, Duration::MAX), 0);
        }
        let soon = UNIX_EPOCH + Duration::from_secs(5);
        assert_eq!(super::unix_nanos_before(soon, Duration::from_secs(10)), 0);
        assert_eq!(
            super::unix_nanos_before(SystemTime::now(), Duration::MAX),
            0
        );
        assert_eq!(
            super::unix_nanos_before(soon, Duration::from_secs(2)),
            3_000_000_000
        );
        if let Some(far) = UNIX_EPOCH.checked_add(Duration::from_secs(1 << 40)) {
            assert_eq!(super::unix_nanos_before(far, Duration::ZERO), i64::MAX);
        }
    }

    /// F-338: `request.url_path` はクエリ文字列を除いたパス（Envoy と同じ）。`request.path` はクエリを含む。複製しない
    #[test]
    fn f338_url_path_has_no_query() {
        let mut st = state_with(&["request.*"]);
        for (path, url_path) in [
            ("/api/items?id=7&x=1", "/api/items"),
            ("/api/items", "/api/items"),
            ("/?", "/"),
            ("/a?b?c", "/a"),
            ("", ""),
        ] {
            st.http_ctx
                .set_request_line(Arc::from("GET"), Arc::from(path));
            let v = get_property_value(&st, "request.url_path").expect("request.url_path");
            let PropertyValue::StrPrefix(s, _) = &v else {
                panic!("request.url_path must be a prefix of the shared path");
            };
            assert!(Arc::ptr_eq(s, &st.http_ctx.request_path));
            assert_eq!(v.as_bytes(), url_path.as_bytes(), "{path}");
            assert_eq!(
                get_property_value(&st, "request.path").map(|v| v.as_bytes().to_vec()),
                Some(path.as_bytes().to_vec())
            );
        }
    }

    fn info(peer: &str, local: Option<&str>) -> crate::wasm::RequestInfo {
        crate::wasm::RequestInfo {
            authority: Arc::from("a.example"),
            scheme: "https",
            protocol: "HTTP/2",
            start: std::time::Instant::now(),
            conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                peer.parse().unwrap(),
                local.map(|l| l.parse().unwrap()),
                true,
            ))),
            attrs: crate::wasm::attr_group::ALL,
        }
    }

    /// B-562: `AddrText` の書き方（IPv4 は 1 桁ずつ、IPv6 は標準の書式）は標準の `SocketAddr` の表記と同じ（スコープ ID は
    /// 0 でなければ `%` と 10 進の番号。Envoy v1.36.0 の `Ipv6Instance::Ipv6Helper::makeFriendlyAddress` も同じ形）。桁の境目
    /// （0・9・10・99・100・255）とポートの端（0・65535）
    #[test]
    fn b562_addr_text_matches_the_standard_format() {
        let octets = [0u8, 1, 9, 10, 99, 100, 199, 200, 255];
        for a in octets {
            for b in octets {
                for port in [0u16, 7, 80, 443, 9999, 10000, 65535] {
                    let addr = std::net::SocketAddr::from(([a, b, 255 - a, 10], port));
                    assert_eq!(
                        AddrText::new(addr).as_bytes(),
                        addr.to_string().as_bytes(),
                        "{addr}"
                    );
                }
            }
        }
        for ip in [
            "::",
            "::1",
            "2001:db8::7",
            "fe80::1:2:3:4",
            "::ffff:192.0.2.1",
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        ] {
            for port in [0u16, 65535] {
                for scope in [0u32, 1, 9, 10, u32::MAX] {
                    let addr = std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                        ip.parse().unwrap(),
                        port,
                        0,
                        scope,
                    ));
                    assert_eq!(
                        AddrText::new(addr).as_bytes(),
                        addr.to_string().as_bytes(),
                        "{addr}"
                    );
                }
            }
        }
        // IPv4 互換（先頭の 6 語だけが 0）は glibc の `inet_ntop`（Envoy）と同じくドット区切り。7 語が 0 なら標準の書式と同じ
        for (ip, want) in [
            ("::192.0.2.1", "[::192.0.2.1]:1"),
            ("::1:0", "[::0.1.0.0]:1"),
            ("::ffff:0", "[::255.255.0.0]:1"),
            ("::2", "[::2]:1"),
            ("::1:2:3", "[::1:2:3]:1"),
        ] {
            let addr = std::net::SocketAddr::new(ip.parse().unwrap(), 1);
            assert_eq!(AddrText::new(addr).as_bytes(), want.as_bytes(), "{ip}");
        }
        // 最も長い形（64 バイトに収まる）
        let longest = std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
            "ffff:ffff:ffff:ffff:ffff:ffff:255.255.255.255"
                .parse()
                .unwrap(),
            65535,
            0,
            u32::MAX,
        ));
        assert_eq!(
            AddrText::new(longest).as_bytes(),
            longest.to_string().as_bytes()
        );
        assert_eq!(
            AddrText::new(longest).as_bytes(),
            b"[ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff%4294967295]:65535"
        );
    }

    /// B-562: `source.*` は接続の相手、`destination.*` は接続の自分の側。アドレスは `ip:port`（IPv6 は `[ip]:port`、スコープ ID は
    /// 0 でなければ `%番号`）をその場のバッファで返し（確保しない）、ポートは 8 バイトのリトルエンディアンの int。IPv4 射影の
    /// アドレス（`[::]` のリスナーが IPv4 のクライアントから受けた接続）は IPv4 にする（Envoy と同じ）。ワイルドカードの自分の側
    /// （HTTP/3 のワーカーのソケット）はそのまま返す。自分の側が分からない・要求の属性も L4 の接続も無い context（メッシュ）の
    /// `destination.address` は以前と同じ `0.0.0.0:0`、`source.port`・`destination.port` は無い
    #[test]
    fn b562_source_and_destination_are_ip_port_and_ports_are_ints() {
        let read =
            |st: &HostState, p: &str| get_property_value(st, p).map(|v| v.as_bytes().to_vec());
        let mut st = state_with(&["*"]);
        for p in ["source.port", "destination.port"] {
            assert_eq!(read(&st, p), None, "{p} without request info");
        }
        assert_eq!(
            read(&st, "destination.address"),
            Some(b"0.0.0.0:0".to_vec())
        );
        st.http_ctx.request_info = Some(info("192.0.2.7:51234", Some("198.51.100.2:8443")));
        assert!(matches!(
            get_property_value(&st, "source.address"),
            Some(PropertyValue::Addr(_))
        ));
        assert_eq!(
            read(&st, "source.address"),
            Some(b"192.0.2.7:51234".to_vec())
        );
        assert_eq!(
            read(&st, "source.port"),
            Some(51234u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            read(&st, "destination.address"),
            Some(b"198.51.100.2:8443".to_vec())
        );
        assert_eq!(
            read(&st, "destination.port"),
            Some(8443u64.to_le_bytes().to_vec())
        );
        // スコープ ID の付いた IPv6（最も長い形）
        let v6 = |ip: &str, port: u16, scope: u32| {
            std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                ip.parse().unwrap(),
                port,
                0,
                scope,
            ))
        };
        let mut i = info("192.0.2.7:1", None);
        i.conn = Some(Arc::new(crate::wasm::ConnAddrs::new(
            v6("fe80::7", 443, 3),
            Some(v6(
                "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                65535,
                u32::MAX,
            )),
            true,
        )));
        st.http_ctx.request_info = Some(i);
        assert_eq!(
            read(&st, "source.address"),
            Some(b"[fe80::7%3]:443".to_vec())
        );
        assert_eq!(
            read(&st, "destination.address"),
            Some(b"[ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff%4294967295]:65535".to_vec())
        );
        // `[::]` のリスナーに IPv4 のクライアントが繋いだ接続（両端が IPv4 射影で届く）: どちらも IPv4
        st.http_ctx.request_info = Some(info(
            "[::ffff:192.0.2.1]:40000",
            Some("[::ffff:198.51.100.2]:443"),
        ));
        assert_eq!(
            read(&st, "source.address"),
            Some(b"192.0.2.1:40000".to_vec())
        );
        assert_eq!(
            read(&st, "destination.address"),
            Some(b"198.51.100.2:443".to_vec())
        );
        // IPv4 互換（`::a.b.c.d`）・ふつうの IPv6 は変えない
        st.http_ctx.request_info = Some(info("[::192.0.2.1]:1", Some("[2001:db8::1]:443")));
        assert_eq!(
            read(&st, "source.address"),
            Some(b"[::192.0.2.1]:1".to_vec())
        );
        assert_eq!(
            read(&st, "destination.address"),
            Some(b"[2001:db8::1]:443".to_vec())
        );
        // ワイルドカードで受けている（HTTP/3 のワーカーのソケット）: そのアドレス
        st.http_ctx.request_info = Some(info("192.0.2.7:1", Some("0.0.0.0:443")));
        assert_eq!(
            read(&st, "destination.address"),
            Some(b"0.0.0.0:443".to_vec())
        );
        assert_eq!(
            read(&st, "destination.port"),
            Some(443u64.to_le_bytes().to_vec())
        );
        // 自分の側が分からない: 以前と同じ `0.0.0.0:0`、ポートは無い
        st.http_ctx.request_info = Some(info("192.0.2.7:1", None));
        assert_eq!(
            read(&st, "destination.address"),
            Some(b"0.0.0.0:0".to_vec())
        );
        assert_eq!(read(&st, "destination.port"), None);
        // 許可は名前ごと・接頭辞ごと（`source.*` は `destination.*` を許さない。`source.address` は `source.port` を許さない）
        st.http_ctx.request_info = Some(info("192.0.2.7:1", Some("192.0.2.9:2")));
        for (allowed, yes, no) in [
            (
                &["source.*"][..],
                &["source.address", "source.port"][..],
                &["destination.port"][..],
            ),
            (&["source.address"], &["source.address"], &["source.port"]),
            (
                &["destination.*"],
                &["destination.address", "destination.port"],
                &["source.address"],
            ),
        ] {
            let mut t = state_with(allowed);
            t.http_ctx.request_info = st.http_ctx.request_info.clone();
            for p in yes {
                assert!(get_property_value(&t, p).is_some(), "{p} with {allowed:?}");
            }
            for p in no {
                assert!(get_property_value(&t, p).is_none(), "{p} with {allowed:?}");
            }
        }
    }

    /// B-562: Unix ドメインソケットの接続は Envoy v1.36.0 の pipe と同じく、`source.address`・`destination.address` が
    /// どちらもリスナーのソケットの名前（抽象名前空間は NUL を `@` に）で、`source.port`・`destination.port` は無い
    #[test]
    fn b562_unix_socket_connections_read_as_pipes() {
        let read =
            |st: &HostState, p: &str| get_property_value(st, p).map(|v| v.as_bytes().to_vec());
        let mut st = state_with(&["*"]);
        for (sun_path, name) in [
            (&b"/run/veil.sock\0"[..], &b"/run/veil.sock"[..]),
            (b"/run/veil.sock", b"/run/veil.sock"),
            (b"\0veil\0x", b"@veil@x"),
            (b"", b""),
        ] {
            let mut i = info("127.0.0.1:0", None);
            let mut c = crate::wasm::ConnAddrs::new("127.0.0.1:0".parse().unwrap(), None, true);
            c.pipe = Some(crate::wasm::context::pipe_name(sun_path));
            i.conn = Some(Arc::new(c));
            st.http_ctx.request_info = Some(i);
            for p in ["source.address", "destination.address"] {
                assert_eq!(read(&st, p).as_deref(), Some(name), "{p} {sun_path:?}");
            }
            for p in ["source.port", "destination.port"] {
                assert_eq!(read(&st, p), None, "{p} {sun_path:?}");
            }
        }
    }

    /// B-562: 受け付けた接続の fd から両端を作る（`ConnAddrs::accepted`）。Unix ドメインソケットのリスナーが受けた接続
    /// （相手は仮の `127.0.0.1:0`）は、`getsockname` の族を見てソケットの名前（パス名・抽象名前空間）の pipe にする。TCP の
    /// 接続は、自分の側を読むと頼んだときだけ `getsockname` の自分の側
    #[cfg(unix)]
    #[test]
    fn b562_accepted_connections_read_their_local_names() {
        use std::os::fd::AsRawFd;
        let read =
            |st: &HostState, p: &str| get_property_value(st, p).map(|v| v.as_bytes().to_vec());
        let placeholder: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut st = state_with(&["*"]);
        let mut check_pipe = |c: crate::wasm::ConnAddrs, name: &[u8]| {
            assert_eq!(c.pipe.as_deref(), Some(name));
            let mut i = info("127.0.0.1:0", None);
            i.conn = Some(Arc::new(c));
            st.http_ctx.request_info = Some(i);
            for p in ["source.address", "destination.address"] {
                assert_eq!(read(&st, p).as_deref(), Some(name), "{p}");
            }
            for p in ["source.port", "destination.port"] {
                assert_eq!(read(&st, p), None, "{p}");
            }
        };
        // パス名のソケット（`sun_path` の最初の NUL まで）
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.sock");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let (s, _) = l.accept().unwrap();
        check_pipe(
            crate::wasm::ConnAddrs::accepted(placeholder, Some(s.as_raw_fd()), false),
            std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()),
        );
        // 抽象名前空間（NUL を `@` に）
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            #[cfg(target_os = "android")]
            use std::os::android::net::SocketAddrExt;
            #[cfg(target_os = "linux")]
            use std::os::linux::net::SocketAddrExt;
            let name = format!("veil-b562-{}", std::process::id());
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
            let l = std::os::unix::net::UnixListener::bind_addr(&addr).unwrap();
            let _client = std::os::unix::net::UnixStream::connect_addr(&addr).unwrap();
            let (s, _) = l.accept().unwrap();
            check_pipe(
                crate::wasm::ConnAddrs::accepted(placeholder, Some(s.as_raw_fd()), false),
                format!("@{name}").as_bytes(),
            );
        }
        // TCP: 自分の側は頼んだときだけ読む。相手は受理のアドレスのまま
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        // 理由付き allow: 試験の中の接続（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        let client = std::net::TcpStream::connect(addr).unwrap();
        let (s, peer) = l.accept().unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
        let c = crate::wasm::ConnAddrs::accepted(peer, Some(s.as_raw_fd()), true);
        assert_eq!((c.peer, c.local, c.local_read), (peer, Some(addr), true));
        assert!(c.pipe.is_none());
        let c = crate::wasm::ConnAddrs::accepted(peer, Some(s.as_raw_fd()), false);
        assert_eq!((c.peer, c.local, c.local_read), (peer, None, false));
        // fd が無ければ（接続を終えた後）自分の側は無い
        let c = crate::wasm::ConnAddrs::accepted(placeholder, None, true);
        assert_eq!((c.local, c.pipe.is_none()), (None, true));
    }

    /// B-562: L4 のネットワークフィルタの context（要求の属性が無い）は、置かれた接続の両端を読む
    #[test]
    fn b562_network_filters_read_the_connection_ends() {
        let read =
            |st: &HostState, p: &str| get_property_value(st, p).map(|v| v.as_bytes().to_vec());
        let mut st = state_with(&["*"]);
        st.http_ctx.network_conn = Some(Arc::new(crate::wasm::ConnAddrs::new(
            "[::ffff:192.0.2.7]:40000".parse().unwrap(),
            Some("[::ffff:198.51.100.2]:9000".parse().unwrap()),
            true,
        )));
        assert_eq!(
            read(&st, "source.address"),
            Some(b"192.0.2.7:40000".to_vec())
        );
        assert_eq!(
            read(&st, "source.port"),
            Some(40000u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            read(&st, "destination.address"),
            Some(b"198.51.100.2:9000".to_vec())
        );
        assert_eq!(
            read(&st, "destination.port"),
            Some(9000u64.to_le_bytes().to_vec())
        );
    }

    /// B-563: `request.total_size` は要求ヘッダの大きさと、その段までに受けた本文のバイト数の和、`request.size` は
    /// `Content-Length` があればその値、無ければ受けた本文のバイト数（Envoy と同じ。以前は本文の段の本文の長さだけ）。
    /// `request.duration` はログの段だけ（Envoy と同じく要求を終える前は値が無い）で、ナノ秒の int64
    #[test]
    fn b563_sizes_in_every_phase_and_duration_only_when_logging() {
        let read =
            |st: &HostState, p: &str| get_property_value(st, p).map(|v| v.as_bytes().to_vec());
        let mut st = state_with(&["request.*"]);
        assert_eq!(read(&st, "request.size"), None);
        assert_eq!(read(&st, "request.duration"), None);
        let mut i = info("192.0.2.7:1", None);
        i.start = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(1500))
            .expect("monotonic clock older than 1.5s");
        st.http_ctx.request_info = Some(i);
        let int = |n: u64| Some(n.to_le_bytes().to_vec());
        // 要求ヘッダの段（本文はまだ受けていない）: ヘッダだけ。`request.size` は `Content-Length` があればその値
        for (content_length, size) in [(0, 0), (5, 5)] {
            st.http_ctx.request_sizes = crate::wasm::RequestSizes {
                header: 40,
                content_length,
                body: 5,
                received: 0,
            };
            assert_eq!(read(&st, "request.total_size"), int(40));
            assert_eq!(read(&st, "request.size"), int(size));
        }
        // 本文の段・その後の段（受けた分）
        for (content_length, size) in [(0, 5), (5, 5)] {
            st.http_ctx.request_sizes = crate::wasm::RequestSizes {
                header: 40,
                content_length,
                body: 5,
                received: 5,
            };
            assert_eq!(read(&st, "request.total_size"), int(45));
            assert_eq!(read(&st, "request.size"), int(size));
        }
        assert_eq!(read(&st, "request.duration"), None);
        // ルートのどのモジュールも大きさを読めない（群が無い）要求では、context に残った前の要求の値を見せない
        if let Some(i) = st.http_ctx.request_info.as_mut() {
            i.attrs = crate::wasm::attr_group::ALL & !crate::wasm::attr_group::SIZES;
        }
        assert_eq!(read(&st, "request.size"), Some(0u64.to_le_bytes().to_vec()));
        assert_eq!(
            read(&st, "request.total_size"),
            Some(0u64.to_le_bytes().to_vec())
        );
        if let Some(i) = st.http_ctx.request_info.as_mut() {
            i.attrs = crate::wasm::attr_group::ALL;
        }
        st.http_ctx.log_phase = true;
        let d = read(&st, "request.duration").expect("request.duration in the log phase");
        let ns = i64::from_le_bytes(d.try_into().unwrap());
        assert!((1_500_000_000..60_000_000_000).contains(&ns), "{ns} ns");
        // 許していなければ値が無い
        let mut t = state_with(&["request.path"]);
        t.http_ctx.request_info = st.http_ctx.request_info.clone();
        t.http_ctx.log_phase = true;
        for p in ["request.size", "request.total_size", "request.duration"] {
            assert_eq!(read(&t, p), None, "{p}");
        }
    }

    /// B-564: `response.code_details` は応答がまだ無ければ値が無く（以前は常に `via veil-proxy`）、veil の値は共有の定数、
    /// フィルタの details は置いたバイト列（写さない）
    #[test]
    fn b564_code_details_is_not_found_until_set() {
        use crate::wasm::types::CodeDetails;
        let read =
            |st: &HostState, p: &str| get_property_value(st, p).map(|v| v.as_bytes().to_vec());
        let mut st = state_with(&["response.*"]);
        assert_eq!(read(&st, "response.code_details"), None);
        st.http_ctx.code_details = Some(CodeDetails::Static("via_upstream"));
        assert_eq!(
            read(&st, "response.code_details"),
            Some(b"via_upstream".to_vec())
        );
        let local: Arc<[u8]> = Arc::from(&b"denied_by_waf"[..]);
        st.http_ctx.code_details = Some(CodeDetails::Local(local.clone()));
        match get_property_value(&st, "response.code_details") {
            Some(PropertyValue::Shared(b)) => assert!(Arc::ptr_eq(&b, &local)),
            _ => panic!("the filter's details must be returned as the shared bytes"),
        }
        let mut t = state_with(&["response.code"]);
        t.http_ctx.code_details = Some(CodeDetails::Static("via_upstream"));
        assert_eq!(read(&t, "response.code_details"), None);
        // ルートのどのモジュールも応答の出どころを読めない（群が無い）要求では、context に残った前の要求の値を見せない
        let mut i = info("192.0.2.7:1", None);
        i.attrs = crate::wasm::attr_group::ALL & !crate::wasm::attr_group::DETAILS;
        st.http_ctx.request_info = Some(i);
        assert_eq!(read(&st, "response.code_details"), None);
        if let Some(i) = st.http_ctx.request_info.as_mut() {
            i.attrs = crate::wasm::attr_group::DETAILS;
        }
        assert_eq!(
            read(&st, "response.code_details"),
            Some(b"denied_by_waf".to_vec())
        );
    }

    /// B-564: フィルタの details は Envoy の `StringUtil::replaceAllEmptySpace` と同じく空白 6 種を 1 文字ずつ `_` にする
    #[test]
    fn b564_filter_details_replace_whitespace_like_envoy() {
        use crate::wasm::types::CodeDetails;
        assert_eq!(
            CodeDetails::from_filter(b"denied by\tthe\nwaf\r\x0b\x0c  x").as_bytes(),
            b"denied_by_the_waf_____x"
        );
        assert_eq!(CodeDetails::from_filter(b"").as_bytes(), b"");
        assert!(matches!(
            CodeDetails::from_filter(b""),
            CodeDetails::Static("")
        ));
        assert_eq!(
            CodeDetails::from_filter("ü-ok_1".as_bytes()).as_bytes(),
            "ü-ok_1".as_bytes()
        );
        use crate::wasm::types::code_details::for_own_response;
        for (status, want) in [
            (0, None),
            (502, Some("upstream_reset_before_response_started")),
            (503, Some("no_healthy_upstream")),
            (504, Some("response_timeout")),
            (413, Some("request_payload_too_large")),
            (408, Some("request_overall_timeout")),
            (200, Some("direct_response")),
            (404, Some("direct_response")),
        ] {
            assert_eq!(for_own_response(status), want, "{status}");
        }
    }

    /// B-178: 確保しない版のパスの解析は従来の [`parse_path`] と同じ結果になる
    #[test]
    fn parse_path_into_matches_parse_path() {
        let mut lp = Vec::new();
        lp.extend_from_slice(&2u32.to_le_bytes());
        lp.extend_from_slice(&7u32.to_le_bytes());
        lp.extend_from_slice(b"request");
        lp.extend_from_slice(&4u32.to_le_bytes());
        lp.extend_from_slice(b"path");
        let long = [b"plugin_data\0".as_slice(), &[b'x'; 200]].concat();
        let bad = u32::MAX.to_le_bytes();
        let cases: [&[u8]; 8] = [
            &bad,
            b"plugin_root_id",
            b"request\0path",
            b"request\0path\0",
            b"plugin_data\0dataset",
            b"",
            &lp,
            &long,
        ];
        for c in cases {
            let mut p = PropertyPath::new();
            let ok = parse_path_into(c, &mut p);
            assert_eq!(ok.then(|| p.as_str().to_string()), parse_path(c), "{:?}", c);
        }
    }

    /// F-331: よく使うプロパティの照合は [`parse_path_into`] と同じ名前になる（最後の NUL も同じ）。照合しない形は今までどおり
    #[test]
    fn known_properties_match_the_parsed_names() {
        for (raw, name) in KNOWN_PROPERTIES {
            for raw in [raw.to_vec(), [raw, b"\0"].concat()] {
                let mut p = PropertyPath::new();
                assert!(parse_path_into(&raw, &mut p), "{raw:?}");
                assert_eq!(p.as_str(), name);
                assert_eq!(known_property(&raw), Some(name));
            }
        }
        for raw in [
            &b"request\0path\0\0"[..],
            b"\0request\0path",
            b"request.path",
            b"request\0pat",
            b"plugin_data\0dataset",
            b"",
        ] {
            assert_eq!(known_property(raw), None, "{raw:?}");
        }
    }

    /// F-331: ヒープへ移った後も `clear` で空に戻り、次のパスはスタックのバッファで組み立てる。長さ付きの形の途中で読めなく
    /// なったときも、組み立てかけた分（ヒープへ移ったもの）を残さずに NUL 区切りとして読み直す
    #[test]
    fn property_path_is_cleared_after_spilling() {
        let mut p = PropertyPath::new();
        p.push(&[b'x'; 200]);
        assert!(p.heap.is_some());
        assert_eq!(p.as_str().len(), 200);
        p.clear();
        assert!(p.is_empty() && p.as_str().is_empty() && p.heap.is_none());
        for part in [&b"request"[..], b".", b"path"] {
            p.push(part);
        }
        assert!(p.heap.is_none());
        assert_eq!(p.as_str(), "request.path");

        // 3 つの要素のうち 2 つ目でヒープへ移り（100 + 1 + 100 バイト）、3 つ目の長さがデータに収まらない
        let mut bad = Vec::new();
        bad.extend_from_slice(&3u32.to_le_bytes());
        bad.extend_from_slice(&100u32.to_le_bytes());
        bad.extend_from_slice(&[b'x'; 100]);
        bad.extend_from_slice(&100u32.to_le_bytes());
        bad.extend_from_slice(&[b'y'; 100]);
        bad.extend_from_slice(&127u32.to_le_bytes());
        let mut p = PropertyPath::new();
        assert!(!parse_len_prefixed_into(&bad, &mut p));
        assert!(p.heap.is_some());
        let want = format!("\u{3}.d.{}d.{}\u{7f}", "x".repeat(100), "y".repeat(100));
        let mut p = PropertyPath::new();
        assert!(parse_path_into(&bad, &mut p));
        assert_eq!(p.as_str(), want);
        assert_eq!(parse_path(&bad).as_deref(), Some(want.as_str()));
    }

    /// B-1008: `root_id` を設定していないモジュールの `plugin_root_id` は空の文字列（Envoy の既定。以前は `"0"`）
    #[test]
    fn b1008_plugin_root_id_is_empty_unless_set() {
        let mut st = state_with(&["*"]);
        let read = |st: &HostState| {
            get_property_value(st, "plugin_root_id").map(|v| v.as_bytes().to_vec())
        };
        assert_eq!(read(&st), Some(Vec::new()));
        st.http_ctx.plugin_root_id = Some(Arc::from("r"));
        assert_eq!(read(&st), Some(b"r".to_vec()));
    }

    /// B-1009: `plugin_root_id` は `allowed_properties` に関係なく読める。ほかのパスは今までどおり許可が要る
    #[test]
    fn b1009_only_plugin_root_id_needs_no_permission() {
        for allowed in [&[][..], &["request.method"][..]] {
            let mut st = state_with(allowed);
            st.http_ctx.plugin_root_id = Some(Arc::from("r"));
            st.http_ctx
                .set_request_line(Arc::from("GET"), Arc::from("/p"));
            let path = known_property(b"plugin_root_id").unwrap();
            assert_eq!(
                get_property_value(&st, path).map(|v| v.as_bytes().to_vec()),
                Some(b"r".to_vec()),
                "{allowed:?}"
            );
            for denied in [
                "plugin_name",
                "plugin_vm_id",
                "plugin_data.x",
                "plugin_root_id.x",
                "request.path",
                "source.address",
            ] {
                assert!(
                    get_property_value(&st, denied).is_none(),
                    "{denied} with {allowed:?}"
                );
            }
        }
    }

    /// 照合した近道も権限を見る（許していないプロパティは NOT_FOUND と同じく値が無い）
    #[test]
    fn known_properties_still_need_permission() {
        let caps = ModuleCapabilities {
            allowed_properties: vec!["request.method".to_string()],
            ..Default::default()
        };
        let mut st = HostState::new(HttpContext::new(1, caps));
        st.http_ctx
            .set_request_line(Arc::from("GET"), Arc::from("/p"));
        let path = known_property(b"request\0path").unwrap();
        assert!(get_property_value(&st, path).is_none());
        let method = known_property(b"request\0method").unwrap();
        assert_eq!(
            get_property_value(&st, method).map(|v| v.as_bytes().to_vec()),
            Some(b"GET".to_vec())
        );
    }

    #[test]
    fn parse_path_accepts_sdk_nul_separated_paths() {
        // B-131: Proxy-Wasm の SDK（Rust・C++）は要素を NUL で区切る
        assert_eq!(
            parse_path(b"plugin_root_id").as_deref(),
            Some("plugin_root_id")
        );
        assert_eq!(
            parse_path(b"request\0path").as_deref(),
            Some("request.path")
        );
        assert_eq!(
            parse_path(b"request\0path\0").as_deref(),
            Some("request.path")
        );
        assert_eq!(parse_path(b""), None);
    }

    /// 要素の数にデータに収まらない値（ゲストが任意に渡せる）が来ても、その数で確保しない
    #[test]
    fn parse_len_prefixed_path_rejects_counts_larger_than_data() {
        assert_eq!(parse_len_prefixed_path(&u32::MAX.to_le_bytes()), None);
        let mut b = u32::MAX.to_le_bytes().to_vec();
        b.extend_from_slice(&[0u8; 16]);
        assert_eq!(parse_len_prefixed_path(&b), None);
    }

    #[test]
    fn parse_path_keeps_length_prefixed_paths() {
        let mut b = Vec::new();
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&7u32.to_le_bytes());
        b.extend_from_slice(b"request");
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(b"path");
        assert_eq!(parse_path(&b).as_deref(), Some("request.path"));
    }
}

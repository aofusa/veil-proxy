//! メッシュの HTTP/1.1・HTTP/2 の下流の単体試験の前提（`super::http1`・`super::h2` の試験。B-646・B-701・B-722・B-723）。
//! 1 つのクラスタへ転送するメッシュ（ルートの直接の応答・フォルトの注入も選べる）、上流の代わり（ソケット・HTTP/1.1・HTTP/2）、
//! HTTP/1.1 の接続で要求を順に送って応答を厳密に区切る読み手、HTTP/2 の要求。Wasm の無いビルドでも使う（Wasm のフィルタは
//! `super::wasm::fixture`）

use super::l7::ConnCtx;
use super::model::*;
use crate::http2::upstream_mux::{H2Mux, UpResp};
use crate::runtime::io::AsyncWriteRentExt;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// 試験のメッシュ（下流の接続の文脈と、転送先のクラスタ）
pub(crate) struct Mesh {
    pub(crate) ctx: Arc<ConnCtx>,
    slot: Arc<ClusterSlot>,
    /// 試験の終わりに消すディレクトリ（Wasm のモジュール）
    pub(crate) dirs: Vec<std::path::PathBuf>,
}

impl Drop for Mesh {
    fn drop(&mut self) {
        for d in &self.dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

impl Mesh {
    /// 上流（ただ 1 つのエンドポイント）が外れ値検出で外されているか
    pub(crate) fn ejected(&self) -> bool {
        self.slot
            .endpoints
            .load()
            .endpoints
            .first()
            .is_some_and(|e| e.is_ejected(super::httpcore::now_ms()))
    }
}

/// [`mesh`] の設定
pub(crate) struct Opts {
    /// HTTP フィルタ（Wasm のフィルタ等）。`abort` のフォルトの注入はこの後に足す
    pub(crate) filters: Vec<HttpFilterCfg>,
    /// クラスタのただ 1 つのエンドポイント（`None` なら空。使える上流が無い 503 になる）
    pub(crate) upstream: Option<SocketAddr>,
    pub(crate) proto: UpstreamProto,
    /// 外れ値検出（`consecutive_5xx`・`consecutive_gateway`。0 は使わない）
    pub(crate) consecutive_5xx: u32,
    pub(crate) consecutive_gateway: u32,
    /// フォルトの注入がルートを選ぶ段ですべての要求をこのステータスで断る（gRPC の要求には対応する `grpc-status`）
    pub(crate) abort: Option<u16>,
    /// ルートの動作を直接の応答（ステータスと本文）にする
    pub(crate) direct: Option<(u16, &'static [u8])>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            filters: Vec::new(),
            upstream: None,
            proto: UpstreamProto::Http1,
            consecutive_5xx: 5,
            consecutive_gateway: 0,
            abort: None,
            direct: None,
        }
    }
}

/// すべての要求を 1 つのルートで扱うメッシュ（`server` の名前は `veil-mesh`。inbound・平文・Linkerd でない）
pub(crate) fn mesh(o: Opts) -> Mesh {
    let slot = Arc::new(ClusterSlot::new("c"));
    slot.cfg.store(Arc::new(Some(Arc::new(ClusterCfg {
        name: "c".into(),
        kind: ClusterKind::Eds,
        lb: LbPolicy::RoundRobin,
        connect_timeout: Duration::from_secs(5),
        bind: None,
        tls_matches: Vec::new(),
        tls_default: None,
        auto_sni: false,
        proto: o.proto,
        idle_timeout: Duration::from_secs(60),
        max_requests_per_conn: 0,
        outlier: Some(OutlierCfg {
            consecutive_5xx: o.consecutive_5xx,
            consecutive_gateway: o.consecutive_gateway,
            base_ejection: Duration::from_secs(600),
            max_ejection_percent: 100,
            interval: Duration::from_secs(10),
        }),
        max_connections: 1024,
        max_pending: 1024,
        max_requests: 1024,
        max_retries: 3,
        service_host: Default::default(),
        service_name: Default::default(),
        service_namespace: Default::default(),
        eds_name: "c".into(),
        svc_labels: None,
        port_override: None,
    }))));
    slot.endpoints.store(Arc::new(EndpointSet::new(
        o.upstream.into_iter().map(MeshEndpoint::new).collect(),
    )));
    let action = match o.direct {
        Some((status, body)) => RouteAction::Direct {
            status,
            body: Bytes::from_static(body),
        },
        None => RouteAction::Forward(Arc::new(ForwardAction {
            target: ClusterTarget::Single(slot.clone()),
            timeout: None,
            idle_timeout: None,
            retry: None,
            prefix_rewrite: None,
            regex_rewrite: None,
            host_rewrite: None,
            auto_host_rewrite: false,
            mirrors: Vec::new(),
            hash: Vec::new(),
            websocket: None,
            connect_terminate: false,
            cluster_not_found: 503,
        })),
    };
    let fault = o.abort.map(|status| {
        Arc::new(FaultCfg {
            delay: None,
            abort_http: Some((status, 1_000_000)),
            abort_grpc: None,
            headers: Vec::new(),
        })
    });
    let mut filters = o.filters;
    if let Some(f) = &fault {
        filters.push(HttpFilterCfg::Fault(f.clone()));
    }
    let mut table = RouteTable::empty("t");
    table.vhosts.push(VirtualHost {
        name: "*".into(),
        routes: vec![MeshRoute {
            name: "r".into(),
            path: PathMatch::Any,
            case_sensitive: true,
            headers: Vec::new(),
            query: Vec::new(),
            fraction: None,
            grpc_only: false,
            action,
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
            operation: Bytes::new(),
            fault,
            cors: None,
            rbac: None,
        }],
        request_ops: HeaderOps::default(),
        response_ops: HeaderOps::default(),
        include_attempt_count: false,
        retry: None,
        cors: None,
        fault: None,
    });
    table.catch_all = Some(0);
    let hcm = Arc::new(HttpCm {
        stat_prefix: String::new(),
        routes: RouteRef::Inline(Arc::new(table)),
        codec: Codec::Auto,
        server_name: Bytes::from_static(b"veil-mesh"),
        xfcc: XfccMode::AlwaysForwardOnly,
        xfcc_subject: false,
        xfcc_uri: false,
        xfcc_dns: false,
        generate_request_id: false,
        use_remote_address: false,
        xff_num_trusted_hops: 0,
        path_normalization: Default::default(),
        websocket: false,
        filters,
        peer_metadata: false,
        istio_alpn: false,
        direction: Direction::Inbound,
        stream_idle_timeout: None,
        trace_sampling: 0,
        access_logs: Vec::new(),
        tracer: None,
        linkerd: false,
    });
    let ctx = Arc::new(ConnCtx {
        hcm,
        direction: Direction::Inbound,
        orig_dst: None,
        peer: SocketAddr::from(([127, 0, 0, 1], 1)),
        tls: false,
        peer_principal: None,
        peer_cert_hash: None,
        peer_dns: Vec::new(),
        sni: None,
        relookup: None,
        table_version: 0,
        stats: false,
    });
    Mesh {
        ctx,
        slot,
        dirs: Vec::new(),
    }
}

/// 上流の代わり: 接続を `n` 本受け、1 回読んでから `reply` を書いて（`None` は何も書かずに）閉じる
pub(crate) fn upstream(n: usize, reply: Option<&'static [u8]>) -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for _ in 0..n {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            if let Some(r) = reply {
                let _ = s.write_all(r);
            }
        }
    });
    addr
}

/// 上流の HTTP/1.1 の代わり（キープアライブ。接続を `n` 本まで順に受ける）。どの要求にも 200（`content-length: 5`・
/// `content-type: text/plain`）を返し、HEAD 以外には本文 `hello` を付ける（要求の本文は無いものとして読む。メソッドを
/// 書き換えるフィルタの試験だけが使う）
#[cfg(feature = "wasm")]
pub(crate) fn h1_upstream(n: usize) -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for _ in 0..n {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = Vec::new();
            'conn: loop {
                let end = loop {
                    if let Some(i) = memchr::memmem::find(&buf, b"\r\n\r\n") {
                        break i + 4;
                    }
                    let mut b = [0u8; 4096];
                    match s.read(&mut b) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                        _ => break 'conn,
                    }
                };
                let head = buf.starts_with(b"HEAD ");
                buf.drain(..end);
                let mut r =
                    b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\ncontent-type: text/plain\r\n\r\n"
                        .to_vec();
                if !head {
                    r.extend_from_slice(b"hello");
                }
                if s.write_all(&r).is_err() {
                    break;
                }
            }
        }
    });
    addr
}

/// 上流の HTTP/2 の代わり（平文・前置きの知識〈prior knowledge〉。接続を `n` 本まで順に受ける）。要求のパスとメソッドで
/// 応答を決める:
/// - パスが `/204` で終わる: 204（長さも本文も無い）。`/304` で終わる: 304（`content-length: 5`。表現の大きさ）
/// - ほか: 200（`content-length: 5`・`content-type: text/plain`）。HEAD には HEADERS だけ、ほかには本文 `hello` の DATA
/// - パスが `/rude` で始まる: HEAD・204・304 にも本文 `hello` の DATA を付ける（本文を持たない応答に DATA を送る上流）
pub(crate) fn h2_upstream(n: usize) -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for _ in 0..n {
            let Ok((s, _)) = l.accept() else { return };
            serve_h2_upstream(s);
        }
    });
    addr
}

fn serve_h2_upstream(mut s: std::net::TcpStream) {
    use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder};
    use crate::http2::hpack::{HpackDecoder, HpackEncoder};
    use crate::http2::settings::defaults;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let mut preface = [0u8; 24];
    if s.read_exact(&mut preface).is_err() || &preface[..] != defaults::CONNECTION_PREFACE {
        return;
    }
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let dec = FrameDecoder::new(1 << 20);
    let mut hdec = HpackDecoder::new(4096);
    let mut henc = HpackEncoder::new(4096);
    if s.write_all(&enc.encode_settings(&[], false)).is_err() {
        return;
    }
    loop {
        let mut h = [0u8; 9];
        if s.read_exact(&mut h).is_err() {
            return;
        }
        let Ok(header) = dec.decode_header(&h) else {
            return;
        };
        let mut payload = vec![0u8; header.length as usize];
        if s.read_exact(&mut payload).is_err() {
            return;
        }
        let Ok(frame) = dec.decode(&header, &payload) else {
            return;
        };
        let mut out = Vec::new();
        match frame {
            Frame::Settings { ack: false, .. } => out.extend_from_slice(&enc.encode_settings_ack()),
            Frame::Headers {
                stream_id,
                header_block,
                ..
            } => {
                let Ok(fields) = hdec.decode(&header_block) else {
                    return;
                };
                let field = |n: &[u8]| {
                    fields
                        .iter()
                        .find(|f| f.name.as_ref() == n)
                        .map(|f| f.value.to_vec())
                        .unwrap_or_default()
                };
                let (method, path) = (field(b":method"), field(b":path"));
                let five: &[u8] = b"5";
                let (status, len): (&[u8], Option<&[u8]>) = if path.ends_with(b"/204") {
                    (&b"204"[..], None)
                } else if path.ends_with(b"/304") {
                    (&b"304"[..], Some(five))
                } else {
                    (&b"200"[..], Some(five))
                };
                let data = (status == &b"200"[..] && method.as_slice() != &b"HEAD"[..])
                    || path.starts_with(b"/rude");
                let mut resp: Vec<(&[u8], &[u8], bool)> = Vec::with_capacity(3);
                resp.push((&b":status"[..], status, false));
                if let Some(l) = len {
                    resp.push((&b"content-length"[..], l, false));
                }
                if status == &b"200"[..] {
                    resp.push((&b"content-type"[..], &b"text/plain"[..], false));
                }
                let Ok(block) = henc.encode(&resp) else {
                    return;
                };
                enc.encode_headers_into(&mut out, stream_id, &block, !data, true, None);
                if data {
                    enc.encode_data_into(&mut out, stream_id, b"hello", true);
                }
            }
            Frame::GoAway { .. } => return,
            _ => {}
        }
        if !out.is_empty() && s.write_all(&out).is_err() {
            return;
        }
    }
}

/// 上流の 503（本文なし）
#[cfg(feature = "wasm")]
pub(crate) const UPSTREAM_503: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

/// 応答ヘッダの名前 `name` の値（小文字で比べる）を全部
pub(crate) fn values<'a>(headers: &'a [(Bytes, Bytes)], name: &str) -> Vec<&'a [u8]> {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name.as_bytes()))
        .map(|(_, v)| v.as_ref())
        .collect()
}

fn rt(s: std::net::TcpStream) -> crate::runtime::tcp::TcpStream {
    use std::os::fd::IntoRawFd;
    s.set_nonblocking(true).unwrap();
    // SAFETY: 所有権を移す
    unsafe { crate::runtime::tcp::TcpStream::from_raw_fd(s.into_raw_fd()) }
}

/// 接続のタスク（`done` を立てて終わる）が終わるのを待つ。残したまま試験のスレッドが終わると、epoll のビルドではスレッド
/// ローカルのエグゼキュータの破棄の中で接続を捨て、先に破棄されたスレッドローカルを触って落ちる
async fn wait_done(done: &std::cell::Cell<bool>) {
    for _ in 0..2000 {
        if done.get() {
            return;
        }
        crate::runtime::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the mesh connection does not end after the client closes");
}

/// HTTP/1.1 の応答 1 つ（ヘッダの名前は小文字）
#[derive(Debug)]
pub(crate) struct H1Resp {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(Bytes, Bytes)>,
    pub(crate) body: Vec<u8>,
}

/// 受けたバイト列の先頭から応答を 1 つ取り出す（RFC 9112 §6.3 の区切り方。`head_req` は要求が HEAD か、`eof` は相手が閉じたか）。
/// 足りなければ `None`。応答の前に応答でないバイト（前の応答の本文の残り）があれば、`content-length` が 1 つでなければ落ちる
fn take_response(buf: &mut Vec<u8>, head_req: bool, eof: bool) -> Option<H1Resp> {
    if buf.len() >= 7 && !buf.starts_with(b"HTTP/1.") {
        panic!(
            "stray bytes before a response: {:?}",
            String::from_utf8_lossy(buf)
        );
    }
    let Some(i) = memchr::memmem::find(buf, b"\r\n\r\n") else {
        assert!(
            !eof,
            "incomplete response head: {:?}",
            String::from_utf8_lossy(buf)
        );
        return None;
    };
    let end = i + 4;
    let head = std::str::from_utf8(&buf[..end]).expect("an ASCII response head");
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next().unwrap()[9..12].parse().unwrap();
    let headers: Vec<(Bytes, Bytes)> = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| {
            (
                Bytes::from(k.to_ascii_lowercase()),
                Bytes::copy_from_slice(v.as_bytes()),
            )
        })
        .collect();
    let no_body = head_req || (100..200).contains(&status) || status == 204 || status == 304;
    let lens = values(&headers, "content-length");
    let te = values(&headers, "transfer-encoding");
    let body_len = if no_body {
        Some(0)
    } else if !te.is_empty() {
        // chunked: 1 つ以上のチャンクと終わりのチャンクを全部読む
        let mut at = end;
        let mut data = Vec::new();
        loop {
            let Some(j) = memchr::memmem::find(&buf[at..], b"\r\n") else {
                assert!(!eof, "incomplete chunked body");
                return None;
            };
            let n = usize::from_str_radix(std::str::from_utf8(&buf[at..at + j]).unwrap(), 16)
                .expect("a chunk size");
            if n == 0 {
                if buf.len() < at + j + 4 {
                    assert!(!eof, "incomplete chunked body");
                    return None;
                }
                let body = data;
                buf.drain(..at + j + 4);
                return Some(H1Resp {
                    status,
                    headers,
                    body,
                });
            }
            if buf.len() < at + j + 2 + n + 2 {
                assert!(!eof, "incomplete chunked body");
                return None;
            }
            data.extend_from_slice(&buf[at + j + 2..at + j + 2 + n]);
            at += j + 2 + n + 2;
        }
    } else if !lens.is_empty() {
        assert_eq!(lens.len(), 1, "content-length appears {} times", lens.len());
        Some(
            std::str::from_utf8(lens[0])
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .expect("a numeric content-length"),
        )
    } else {
        None
    };
    match body_len {
        Some(n) => {
            if buf.len() < end + n {
                assert!(!eof, "incomplete body");
                return None;
            }
            let body = buf[end..end + n].to_vec();
            buf.drain(..end + n);
            Some(H1Resp {
                status,
                headers,
                body,
            })
        }
        // 長さの無い応答は相手が閉じるまでが本文
        None if eof => {
            let body = buf[end..].to_vec();
            buf.clear();
            Some(H1Resp {
                status,
                headers,
                body,
            })
        }
        None => None,
    }
}

/// HTTP/1.1 の接続を 1 本張ってメッシュ（`super::http1::serve`）へ `reqs` を順に送り（1 つ送るごとに応答を 1 つ読み切る）、
/// 応答を返す。区切りは要求のメソッド（HEAD）と応答のステータスで決め、応答の間・最後の応答の後に余分なバイトがあれば
/// 落ちる（B-701: 前の応答の本文の残りが次の応答の前に来ないこと）。最後の応答を読んだら書く側を閉じ、メッシュが閉じるまで
/// 読んで、接続のタスクが終わるのを待つ
pub(crate) async fn h1_exchange(ctx: &Arc<ConnCtx>, reqs: &[&'static [u8]]) -> Vec<H1Resp> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let closer = c.try_clone().unwrap();
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let (d, ctx) = (done.clone(), ctx.clone());
    crate::runtime::spawn(async move {
        super::http1::serve(rt(s), Vec::new(), ctx).await;
        d.set(true);
    });
    let mut c = rt(c);
    let mut buf = Vec::new();
    let mut eof = false;
    let mut out = Vec::new();
    for &req in reqs {
        assert!(c.write_all(Bytes::from_static(req)).await.0.is_ok());
        let head_req = req.starts_with(b"HEAD ");
        loop {
            if let Some(r) = take_response(&mut buf, head_req, eof) {
                out.push(r);
                break;
            }
            eof = read_more(&mut c, &mut buf).await;
        }
    }
    let _ = closer.shutdown(std::net::Shutdown::Write);
    while !eof {
        eof = read_more(&mut c, &mut buf).await;
    }
    assert!(
        buf.is_empty(),
        "stray bytes after the last response: {:?}",
        String::from_utf8_lossy(&buf)
    );
    drop(c);
    drop(closer);
    wait_done(&done).await;
    out
}

/// 接続から読んで `buf` に足す。相手が閉じた（読めない）なら `true`。10 秒届かなければ落ちる（応答の区切りを誤った
/// メッシュの、来ない本文を待つ・次の要求を待つ接続で試験が止まらない）
async fn read_more(c: &mut crate::runtime::tcp::TcpStream, buf: &mut Vec<u8>) -> bool {
    let read =
        crate::runtime::time::timeout(Duration::from_secs(10), c.read(Vec::with_capacity(4096)))
            .await;
    let Ok((r, b)) = read else {
        panic!(
            "no complete response within 10 s; received so far: {:?}",
            String::from_utf8_lossy(buf)
        );
    };
    match r {
        Ok(n) if n > 0 => {
            buf.extend_from_slice(&b[..n]);
            false
        }
        _ => true,
    }
}

/// HTTP/2 の応答（`data` は受けた DATA の数）
pub(crate) struct H2Resp {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(Bytes, Bytes)>,
    pub(crate) body: Vec<u8>,
    pub(crate) data: usize,
}

/// HTTP/2 の接続を 1 本張ってメッシュ（`super::h2::serve`）へ要求を 1 つ送り、応答を返す。`grpc` なら gRPC の要求
/// （`content-type: application/grpc`）。応答を読んだらクライアントの側を閉じ、メッシュの接続のタスクが終わるのを待つ
pub(crate) async fn h2_request(ctx: &Arc<ConnCtx>, method: &'static [u8], grpc: bool) -> H2Resp {
    let headers: &[(&[u8], &[u8])] = if grpc {
        &[(b"content-type", b"application/grpc")]
    } else {
        &[]
    };
    h2_request_to(ctx, method, b"/", headers).await
}

/// [`h2_request`] の、パスとヘッダを選べる版
pub(crate) async fn h2_request_to(
    ctx: &Arc<ConnCtx>,
    method: &'static [u8],
    path: &'static [u8],
    headers: &[(&[u8], &[u8])],
) -> H2Resp {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let closer = c.try_clone().unwrap();
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let (d, ctx) = (done.clone(), ctx.clone());
    crate::runtime::spawn(async move {
        super::h2::serve(rt(s), Vec::new(), ctx).await;
        d.set(true);
    });
    let mux = H2Mux::start(rt(c), false, Duration::from_secs(60));
    let st = mux
        .open(method, path, b"svc", headers.iter().copied(), true)
        .expect("a stream");
    let mut head = None;
    let mut body = Vec::new();
    let mut data = 0;
    while let Some(r) = st.resp_rx.recv().await {
        match r {
            UpResp::Head { status, headers } => head = Some((status, headers)),
            UpResp::Data(d) => {
                data += 1;
                body.extend_from_slice(&d);
            }
            UpResp::Trailers(_) => break,
            UpResp::Reset { .. } => panic!("the stream was reset"),
        }
    }
    let (status, headers) = head.expect("a response head");
    drop(st);
    let _ = closer.shutdown(std::net::Shutdown::Both);
    wait_done(&done).await;
    drop(mux);
    H2Resp {
        status,
        headers,
        body,
        data,
    }
}

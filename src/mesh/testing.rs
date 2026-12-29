//! メッシュの HTTP/1.1・HTTP/2 の下流の単体試験の前提（`super::http1`・`super::h2` の試験。B-646・B-701・B-722・B-723・
//! B-736）。1 つのクラスタへ転送するメッシュ（ルートの直接の応答・フォルトの注入・アクセスログも選べる）、上流の代わり
//! （ソケット・HTTP/1.1・HTTP/2）、HTTP/1.1 の接続で要求を順に送って応答を厳密に区切る読み手、HTTP/2 の要求（多重化の層を
//! 通すものと、フレームの単位で見るもの）。Wasm の無いビルドでも使う（Wasm のフィルタは `super::wasm::fixture`）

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

    /// クラスタの設定だけを取り出す（ミラーの無いメッシュだけ）
    pub(crate) fn into_cluster(self) -> ClusterCfg {
        let cfg = Arc::into_inner(self.slot.cfg.swap(Arc::new(None))).unwrap();
        Arc::into_inner(cfg.unwrap()).unwrap()
    }
}

/// [`mesh`] の設定
pub(crate) struct Opts {
    /// HTTP フィルタ（Wasm のフィルタ等）。`abort` のフォルトの注入はこの後に足す
    pub(crate) filters: Vec<HttpFilterCfg>,
    /// クラスタのただ 1 つのエンドポイント（`None` なら空。使える上流が無い 503 になる）
    pub(crate) upstream: Option<SocketAddr>,
    /// すべての要求をミラーする先（平文の HTTP/1.1。`None` はミラーなし）
    pub(crate) mirror: Option<SocketAddr>,
    pub(crate) proto: UpstreamProto,
    /// 上流を TLS にする（`None` は平文）
    pub(crate) tls: Option<Arc<UpstreamTls>>,
    /// クラスタの `auto_sni`（要求の Host を TLS の名前にする）
    pub(crate) auto_sni: bool,
    /// 外れ値検出（`consecutive_5xx`・`consecutive_gateway`。0 は使わない）
    pub(crate) consecutive_5xx: u32,
    pub(crate) consecutive_gateway: u32,
    /// フォルトの注入がルートを選ぶ段ですべての要求をこのステータスで断る（gRPC の要求には対応する `grpc-status`）
    pub(crate) abort: Option<u16>,
    /// ルートの動作を直接の応答（ステータスと本文）にする
    pub(crate) direct: Option<(u16, &'static [u8])>,
    /// アクセスログ（`%RESPONSE_CODE% %BYTES_SENT%` の行）を書くファイル（B-701 の見直し）
    pub(crate) access_log: Option<std::path::PathBuf>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            filters: Vec::new(),
            upstream: None,
            mirror: None,
            proto: UpstreamProto::Http1,
            tls: None,
            auto_sni: false,
            consecutive_5xx: 5,
            consecutive_gateway: 0,
            abort: None,
            direct: None,
            access_log: None,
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
        tls_default: o.tls,
        auto_sni: o.auto_sni,
        proto: o.proto,
        idle_timeout: Duration::from_secs(60),
        max_requests_per_conn: 0,
        outlier: Some(OutlierCfg {
            consecutive_5xx: o.consecutive_5xx,
            consecutive_gateway: o.consecutive_gateway,
            base_ejection: Duration::from_secs(600),
            max_ejection_percent: 100,
            always_eject_one: false,
            interval: Duration::from_secs(10),
            readmit: Readmit::Envoy {
                max_ejection: Duration::from_secs(600),
                jitter: Duration::ZERO,
            },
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
            mirrors: o
                .mirror
                .into_iter()
                .map(|addr| {
                    let m = ClusterSlot::new("mirror");
                    m.cfg.store(slot.cfg.load_full());
                    m.endpoints
                        .store(Arc::new(EndpointSet::new(vec![MeshEndpoint::new(addr)])));
                    (Arc::new(m), 1_000_000, false)
                })
                .collect(),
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
        require_tls: false,
        routes: vec![MeshRoute {
            name: "r".into(),
            path: PathMatch::Any,
            case_sensitive: true,
            headers: Vec::new(),
            query: Vec::new(),
            rare: None,
            grpc_only: false,
            action,
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
            operation: Bytes::new(),
            fault,
            cors: None,
            rbac: None,
            failures: Vec::new(),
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
        underscore_names: crate::mesh::model::UnderscoreNames::Allow,
        websocket: false,
        filters,
        peer_metadata: false,
        istio_alpn: false,
        direction: Direction::Inbound,
        stream_idle_timeout: None,
        trace_sampling: 0,
        access_logs: o
            .access_log
            .iter()
            .map(|p| {
                Arc::new(super::accesslog::AccessLogCfg {
                    path: p.to_string_lossy().into_owned(),
                    format: super::accesslog::Format::Text(super::accesslog::parse_format(
                        "%RESPONSE_CODE% %BYTES_SENT%\n",
                    )),
                })
            })
            .collect(),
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

/// 上流の HTTP/1.1 の代わり（キープアライブ。接続を `n` 本まで順に受ける）。パスが `/304` の要求には本文の無い
/// 304（`content-length: 5`。表現の大きさ）を、ほかには 200（`content-length: 5`・`content-type: text/plain`）を返し、
/// 200 は HEAD 以外に本文 `hello` を付ける（要求の本文は無いものとして読む。メソッドを書き換えるフィルタの試験だけが使う）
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
                let not_modified = buf.split(|&b| b == b' ').nth(1) == Some(&b"/304"[..]);
                buf.drain(..end);
                let mut r = if not_modified {
                    b"HTTP/1.1 304 Not Modified\r\ncontent-length: 5\r\n\r\n".to_vec()
                } else {
                    b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\ncontent-type: text/plain\r\n\r\n"
                        .to_vec()
                };
                if !head && !not_modified {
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
/// - パスが `/trailers` で始まる: 応答の後にトレーラ（`x-trailer: 1`）の HEADERS で終える（本文を持たない応答にも）
/// - パスが `/reset` で始まる: 応答の後に RST_STREAM(INTERNAL_ERROR) で終える（本文を持たない応答にも）
/// - パスが `/stream` で始まる: 長さの無い 200 に本文 `hello` の DATA を送り、ストリームを終えない（流し続ける上流）
/// - パスが `/te` で始まる: 受けた要求の `te` の値（無ければ空）を `x-te` に載せる（B-746）
/// - パスが `/cors` で始まる: 上流も CORS のヘッダを返す（`access-control-allow-origin: https://upstream.example`・
///   `-credentials: true`・`-expose-headers: x-up` と `vary: accept-encoding`。B-1194）
/// - パスが `/cl/` で始まる: `content-length` を `/cl/agree`（`5` を 2 つ）・`/cl/list`（`5, 5`）・`/cl/differ`（`5` と `6`）・
///   `/cl/bad`（`abc`）にする（R8-2）
pub(crate) fn h2_upstream(n: usize) -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for _ in 0..n {
            let Ok((s, _)) = l.accept() else { return };
            serve_h2_upstream(s, None);
        }
    });
    addr
}

/// 上流が受けた要求の HEADERS（`名前: 値`。擬似ヘッダを含む。受けた順）
type SeenFields = Vec<String>;

/// [`h2_upstream`] と同じだが、受けた要求の HEADERS を渡す（B-941: 上流に届く要求の形を見る）
pub(crate) fn recording_h2_upstream(
    n: usize,
) -> (SocketAddr, std::sync::mpsc::Receiver<SeenFields>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..n {
            let Ok((s, _)) = l.accept() else { return };
            serve_h2_upstream(s, Some(&tx));
        }
    });
    (addr, rx)
}

fn serve_h2_upstream(
    mut s: std::net::TcpStream,
    seen: Option<&std::sync::mpsc::Sender<SeenFields>>,
) {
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
                if let Some(tx) = seen {
                    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
                    let _ = tx.send(
                        fields
                            .iter()
                            .map(|f| format!("{}: {}", text(&f.name), text(&f.value)))
                            .collect(),
                    );
                }
                let field = |n: &[u8]| {
                    fields
                        .iter()
                        .find(|f| f.name.as_ref() == n)
                        .map(|f| f.value.to_vec())
                        .unwrap_or_default()
                };
                let (method, path) = (field(b":method"), field(b":path"));
                let has = |p: &[u8]| path.starts_with(p);
                let status: &[u8] = if path.ends_with(b"/204") {
                    b"204"
                } else if path.ends_with(b"/304") {
                    b"304"
                } else {
                    b"200"
                };
                let stream = has(b"/stream");
                let lens: &[&[u8]] = if status == b"204" || stream {
                    &[]
                } else if has(b"/cl/agree") {
                    &[b"5", b"5"]
                } else if has(b"/cl/list") {
                    &[b"5, 5"]
                } else if has(b"/cl/differ") {
                    &[b"5", b"6"]
                } else if has(b"/cl/bad") {
                    &[b"abc"]
                } else {
                    &[b"5"]
                };
                let (trailers, reset) = (has(b"/trailers"), has(b"/reset"));
                let data = (status == b"200" && method.as_slice() != b"HEAD") || has(b"/rude");
                let mut resp: Vec<(&[u8], &[u8], bool)> = Vec::with_capacity(4);
                resp.push((&b":status"[..], status, false));
                for l in lens {
                    resp.push((&b"content-length"[..], *l, false));
                }
                if status == b"200" {
                    resp.push((&b"content-type"[..], &b"text/plain"[..], false));
                }
                let te = field(b"te");
                if has(b"/te") {
                    resp.push((&b"x-te"[..], te.as_slice(), false));
                }
                if has(b"/cors") {
                    for (n, v) in [
                        (
                            &b"access-control-allow-origin"[..],
                            &b"https://upstream.example"[..],
                        ),
                        (b"access-control-allow-credentials", b"true"),
                        (b"access-control-expose-headers", b"x-up"),
                        (b"vary", b"accept-encoding"),
                    ] {
                        resp.push((n, v, false));
                    }
                }
                let Ok(block) = henc.encode(&resp) else {
                    return;
                };
                let more = data || stream || trailers || reset;
                enc.encode_headers_into(&mut out, stream_id, &block, !more, true, None);
                if data || stream {
                    let end = !(stream || trailers || reset);
                    enc.encode_data_into(&mut out, stream_id, b"hello", end);
                }
                if trailers {
                    let Ok(t) = henc.encode(&[(&b"x-trailer"[..], &b"1"[..], false)]) else {
                        return;
                    };
                    enc.encode_headers_into(&mut out, stream_id, &t, true, true, None);
                }
                if reset {
                    out.extend_from_slice(&enc.encode_rst_stream(stream_id, 0x2));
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

/// `cert` を信頼する上流の TLS の設定（`crate::test_tls_upstream` の相手）
pub(crate) fn upstream_tls(cert: rustls::pki_types::CertificateDer<'static>) -> Arc<UpstreamTls> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    upstream_tls_with(Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            crate::tls_provider::provider::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ))
}

/// どの使い道にも `cfg` を使う上流の TLS の設定（呼ぶたびに新しい設定）
pub(crate) fn upstream_tls_with(cfg: Arc<rustls::ClientConfig>) -> Arc<UpstreamTls> {
    Arc::new(UpstreamTls {
        id: TlsId::issue(),
        sni: "localhost".into(),
        san_matchers: Vec::new(),
        tcp: cfg.clone(),
        h1: cfg.clone(),
        h2: cfg,
        mesh_mtls: false,
        transport: None,
        principal: None,
        trust_gen: super::identity::trust_generation(),
        regen: Default::default(),
    })
}

/// HTTP/1.1 の接続を 1 本張ってメッシュ（`super::http1::serve`）へ `req` を送り、メッシュが閉じるまでに届いたバイトを
/// そのまま返す（`req` は `connection: close` を付ける）
pub(crate) async fn h1_raw(ctx: &Arc<ConnCtx>, req: &'static [u8]) -> Vec<u8> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let (d, ctx) = (done.clone(), ctx.clone());
    crate::runtime::spawn(async move {
        super::http1::serve(rt(s), Vec::new(), ctx).await;
        d.set(true);
    });
    let mut c = rt(c);
    assert!(c.write_all(Bytes::from_static(req)).await.0.is_ok());
    let mut buf = Vec::new();
    while !read_more(&mut c, &mut buf).await {}
    drop(c);
    wait_done(&done).await;
    buf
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

pub(crate) fn rt(s: std::net::TcpStream) -> crate::runtime::tcp::TcpStream {
    use std::os::fd::IntoRawFd;
    s.set_nonblocking(true).unwrap();
    // SAFETY: 所有権を移す
    unsafe { crate::runtime::tcp::TcpStream::from_raw_fd(s.into_raw_fd()) }
}

/// 接続のタスク（`done` を立てて終わる）が終わるのを待つ。残したまま試験のスレッドが終わると、epoll のビルドではスレッド
/// ローカルのエグゼキュータの破棄の中で接続を捨て、先に破棄されたスレッドローカルを触って落ちる
pub(crate) async fn wait_done(done: &std::cell::Cell<bool>) {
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
    // 7 バイトに満たない先頭も比べる（以前は 7 バイト以上だけを見て、残った 5 バイトの chunked の終端だけが届くとステータスの
    // 切り出しの添字の範囲外で落ち、何が残ったかが分からなかった）
    let n = buf.len().min(7);
    if buf[..n] != b"HTTP/1."[..n] {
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
    exchange(ctx, reqs, true).await
}

/// [`h1_exchange`] と同じだが、最後の応答の後にクライアントは閉じず、メッシュが閉じるのを待つ（10 秒閉じなければ落ちる。
/// 応答の後に閉じる接続の試験。B-736）。使う試験は Wasm のフィルタのものだけ
#[cfg(feature = "wasm")]
pub(crate) async fn h1_exchange_closed(ctx: &Arc<ConnCtx>, reqs: &[&'static [u8]]) -> Vec<H1Resp> {
    exchange(ctx, reqs, false).await
}

async fn exchange(ctx: &Arc<ConnCtx>, reqs: &[&'static [u8]], client_closes: bool) -> Vec<H1Resp> {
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
    if client_closes {
        let _ = closer.shutdown(std::net::Shutdown::Write);
    }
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

/// HTTP/1.1 の接続でメッシュへ `req` を送り、応答を読まずに（届いたものを残したまま）閉じる（残したまま閉じるので RST に
/// なる）。応答の本文が受け手と送り手のバッファより大きければ、メッシュの書き込みは失敗する。メッシュの接続のタスクが終わるのを
/// 待つ（B-701 の見直し: 書けなかった応答の送ったバイト数）
pub(crate) async fn h1_abandon(ctx: &Arc<ConnCtx>, req: &'static [u8]) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let (d, ctx) = (done.clone(), ctx.clone());
    crate::runtime::spawn(async move {
        super::http1::serve(rt(s), Vec::new(), ctx).await;
        d.set(true);
    });
    let mut c = rt(c);
    assert!(c.write_all(Bytes::from_static(req)).await.0.is_ok());
    // メッシュが要求を読んで書き始め、バッファが埋まるまで待つ
    crate::runtime::time::sleep(Duration::from_millis(300)).await;
    drop(c);
    wait_done(&done).await;
}

/// 試験のアクセスログのファイル（[`Opts::access_log`]。消すのは呼び出し側）
pub(crate) fn access_log_path(tag: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "veil-mesh-log-{tag}-{}-{}.log",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

/// アクセスログ（[`Opts::access_log`]）が `n` 行になるまで待って行を返す（書き出しは別のスレッド。5 秒で落ちる）
pub(crate) fn access_log_lines(path: &std::path::Path, n: usize) -> Vec<String> {
    for _ in 0..500 {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.lines().count() >= n {
            return text.lines().map(str::to_string).collect();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "the access log {} did not reach {n} lines: {:?}",
        path.display(),
        std::fs::read_to_string(path).unwrap_or_default()
    );
}

/// 接続から読んで `buf` に足す。相手が閉じた（読めない）なら `true`。10 秒届かなければ落ちる（応答の区切りを誤った
/// メッシュの、来ない本文を待つ・次の要求を待つ接続で試験が止まらない）
pub(crate) async fn read_more(c: &mut crate::runtime::tcp::TcpStream, buf: &mut Vec<u8>) -> bool {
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
    h2_request_as(ctx, method, path, b"svc", headers).await
}

/// [`h2_request_to`] の、`:authority` も選べる版
pub(crate) async fn h2_request_as(
    ctx: &Arc<ConnCtx>,
    method: &'static [u8],
    path: &'static [u8],
    authority: &[u8],
    headers: &[(&[u8], &[u8])],
) -> H2Resp {
    let ctx = ctx.clone();
    let serve = move |s: crate::runtime::tcp::TcpStream| async move {
        super::h2::serve(s, Vec::new(), ctx).await
    };
    h2_request_with(serve, method, path, authority, headers).await
}

/// [`h2_request_as`] の、接続を `serve` に渡す版（検出から通す試験）。`host` を渡せば、そのまま送る
pub(crate) async fn h2_request_with<F: std::future::Future<Output = ()> + 'static>(
    serve: impl FnOnce(crate::runtime::tcp::TcpStream) -> F + 'static,
    method: &'static [u8],
    path: &'static [u8],
    authority: &[u8],
    headers: &[(&[u8], &[u8])],
) -> H2Resp {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let closer = c.try_clone().unwrap();
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let d = done.clone();
    crate::runtime::spawn(async move {
        serve(rt(s)).await;
        d.set(true);
    });
    let mux = H2Mux::start(rt(c), false, Duration::from_secs(60));
    mux.set_keep_host();
    let st = mux
        .open(method, path, authority, headers.iter().copied(), true)
        .expect("a stream");
    let mut head = None;
    let mut body = Vec::new();
    let mut data = 0;
    // 期限の無い待ちにしない（B-1163: 上流の応答が来ない不具合で、試験が落ちずに止まり続けた）
    loop {
        let next = crate::runtime::time::timeout(Duration::from_secs(10), st.resp_rx.recv());
        let Ok(next) = next.await else {
            panic!(
                "{} {}: the HTTP/2 response did not go on for 10 s; status received: {:?}, \
                 DATA frames received: {data}",
                String::from_utf8_lossy(method),
                String::from_utf8_lossy(path),
                head.as_ref().map(|(status, _): &(u16, Vec<_>)| *status)
            );
        };
        let Some(r) = next else { break };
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

/// HTTP/2 の応答をフレームの単位で見たもの（[`h2_frames`]）
#[derive(Debug, Default)]
pub(crate) struct H2Frames {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(Bytes, Bytes)>,
    /// 応答の HEADERS に END_STREAM が付いていた（本文を持たない応答は HEADERS で終わる）
    pub(crate) end_on_headers: bool,
    /// 受けた DATA フレームの数（空の DATA も数える）
    pub(crate) data_frames: usize,
    pub(crate) body: Vec<u8>,
    /// 応答の後にトレーラの HEADERS を受けた
    pub(crate) trailers: bool,
    /// RST_STREAM を受けた
    pub(crate) reset: bool,
}

/// HTTP/2 の接続を 1 本張ってメッシュ（`super::h2::serve`）へ要求（ヘッダだけ）を 1 つ送り、応答をフレームの単位で記録する
/// （[`h2_request_to`] の多重化の層は空の DATA を渡さず、END_STREAM がどのフレームに付いたかも見せない。R8-3）。クライアントは
/// 別のスレッドで普通のソケットを使い、応答が終わったら閉じる。メッシュの接続のタスクが終わるのを待って返す
pub(crate) async fn h2_frames(
    ctx: &Arc<ConnCtx>,
    method: &'static [u8],
    path: &'static [u8],
) -> H2Frames {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let (d, ctx) = (done.clone(), ctx.clone());
    crate::runtime::spawn(async move {
        super::h2::serve(rt(s), Vec::new(), ctx).await;
        d.set(true);
    });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(raw_h2_exchange(c, method, path));
    });
    let r = loop {
        match rx.try_recv() {
            Ok(r) => break r,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                panic!("the HTTP/2 client thread ended without a result")
            }
        }
    };
    wait_done(&done).await;
    r.unwrap_or_else(|e| {
        panic!(
            "{} {}: {e}",
            String::from_utf8_lossy(method),
            String::from_utf8_lossy(path)
        )
    })
}

/// [`h2_frames`] のクライアント（ブロックするソケット。10 秒読めなければ誤り）
fn raw_h2_exchange(
    mut s: std::net::TcpStream,
    method: &[u8],
    path: &[u8],
) -> Result<H2Frames, String> {
    use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder};
    use crate::http2::hpack::{HpackDecoder, HpackEncoder};
    use crate::http2::settings::defaults;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let dec = FrameDecoder::new(1 << 20);
    let mut hdec = HpackDecoder::new(4096);
    let mut henc = HpackEncoder::new(4096);
    let mut out = defaults::CONNECTION_PREFACE.to_vec();
    out.extend_from_slice(&enc.encode_settings(&[], false));
    let block = henc
        .encode(&[
            (&b":method"[..], method, false),
            (&b":scheme"[..], &b"http"[..], false),
            (&b":path"[..], path, false),
            (&b":authority"[..], &b"svc"[..], false),
        ])
        .map_err(|e| format!("encode: {e:?}"))?;
    enc.encode_headers_into(&mut out, 1, &block, true, true, None);
    s.write_all(&out).map_err(|e| e.to_string())?;
    let mut r = H2Frames::default();
    loop {
        let mut h = [0u8; 9];
        s.read_exact(&mut h)
            .map_err(|e| format!("reading a frame: {e} ({r:?})"))?;
        let header = dec.decode_header(&h).map_err(|e| format!("{e:?}"))?;
        let mut payload = vec![0u8; header.length as usize];
        s.read_exact(&mut payload).map_err(|e| e.to_string())?;
        let frame = dec
            .decode(&header, &payload)
            .map_err(|e| format!("{e:?}"))?;
        match frame {
            Frame::Settings { ack: false, .. } => {
                s.write_all(&enc.encode_settings_ack())
                    .map_err(|e| e.to_string())?;
            }
            Frame::Headers {
                stream_id: 1,
                end_stream,
                header_block,
                ..
            } => {
                let fields = hdec
                    .decode(&header_block)
                    .map_err(|e| format!("hpack: {e:?}"))?;
                if r.status == 0 {
                    for f in fields {
                        if f.name.as_ref() == b":status" {
                            r.status = std::str::from_utf8(&f.value)
                                .ok()
                                .and_then(|v| v.parse().ok())
                                .ok_or("a bad :status")?;
                        } else {
                            r.headers.push((f.name, f.value));
                        }
                    }
                    r.end_on_headers = end_stream;
                } else {
                    r.trailers = true;
                }
                if end_stream {
                    return Ok(r);
                }
            }
            Frame::Data {
                stream_id: 1,
                end_stream,
                data,
            } => {
                r.data_frames += 1;
                r.body.extend_from_slice(&data);
                if end_stream {
                    return Ok(r);
                }
            }
            Frame::RstStream { stream_id: 1, .. } => {
                r.reset = true;
                return Ok(r);
            }
            Frame::GoAway { .. } => return Err(format!("GOAWAY before the end ({r:?})")),
            _ => {}
        }
    }
}

/// 要求のヘッダの並び（擬似ヘッダを含む。書いた順に送る）
pub(crate) type Fields = &'static [(&'static [u8], &'static [u8])];

/// [`h2_raw`] の結果
#[derive(Debug, Default)]
pub(crate) struct H2Raw {
    /// メッシュの SETTINGS が ENABLE_CONNECT_PROTOCOL（0x8）を 1 で広告した
    pub(crate) connect_protocol: bool,
    /// 要求ごとの結果（送った順）: `Ok` は応答のステータス、`Err` は RST_STREAM のエラーコード
    pub(crate) results: Vec<Result<u16, u32>>,
}

/// HTTP/2 の接続を 1 本張ってメッシュへ要求（擬似ヘッダも自分で決めたヘッダの並びと、END_STREAM を付けるか）を順に
/// まとめて送り、全部の結果（応答の HEADERS か RST_STREAM）を返す。`settings` が `None` なら製品の入口（`super::h2::serve`）、
/// `Some` ならその設定で同じ処理をする（製品の入口は設定を選べない）
pub(crate) async fn h2_raw(
    ctx: &Arc<ConnCtx>,
    settings: Option<crate::http2::Http2Settings>,
    reqs: &'static [(Fields, bool)],
) -> H2Raw {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let (d, ctx) = (done.clone(), ctx.clone());
    crate::runtime::spawn(async move {
        match settings {
            None => super::h2::serve(rt(s), Vec::new(), ctx).await,
            Some(st) => {
                let mut conn =
                    crate::http2::Http2Connection::new_with_initial_buffer(rt(s), st, Vec::new());
                conn.handshake().await.expect("the HTTP/2 handshake");
                let mut metric = crate::metrics::ActiveConnectionMetric::new(false);
                let client = crate::proxy::H2ClientConn::new("127.0.0.1", ctx.peer, conn.raw_fd());
                let svc = super::h2::MeshH2Service {
                    ctx: std::cell::RefCell::new(ctx),
                };
                let _ = crate::proxy::handle_http2_requests_with(
                    &mut conn,
                    client.client(),
                    &mut metric,
                    None,
                    &svc,
                )
                .await;
            }
        }
        d.set(true);
    });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(raw_h2_requests(c, reqs));
    });
    let r = loop {
        match rx.try_recv() {
            Ok(r) => break r,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                panic!("the HTTP/2 client thread ended without a result")
            }
        }
    };
    wait_done(&done).await;
    r.unwrap_or_else(|e| panic!("{e}"))
}

/// [`h2_raw`] のクライアント（ブロックするソケット。10 秒読めなければ誤り）
fn raw_h2_requests(mut s: std::net::TcpStream, reqs: &[(Fields, bool)]) -> Result<H2Raw, String> {
    use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder};
    use crate::http2::hpack::{HpackDecoder, HpackEncoder};
    use crate::http2::settings::defaults;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let dec = FrameDecoder::new(1 << 20);
    let mut hdec = HpackDecoder::new(4096);
    let mut henc = HpackEncoder::new(4096);
    let mut out = defaults::CONNECTION_PREFACE.to_vec();
    out.extend_from_slice(&enc.encode_settings(&[], false));
    for (i, (fields, end)) in reqs.iter().enumerate() {
        let list: Vec<(&[u8], &[u8], bool)> = fields.iter().map(|&(k, v)| (k, v, false)).collect();
        let block = henc.encode(&list).map_err(|e| format!("encode: {e:?}"))?;
        enc.encode_headers_into(&mut out, 1 + 2 * i as u32, &block, *end, true, None);
    }
    s.write_all(&out).map_err(|e| e.to_string())?;
    let mut connect_protocol = false;
    let mut results: Vec<Option<Result<u16, u32>>> = vec![None; reqs.len()];
    while results.iter().any(Option::is_none) {
        let mut h = [0u8; 9];
        s.read_exact(&mut h)
            .map_err(|e| format!("reading a frame: {e} ({results:?})"))?;
        let header = dec.decode_header(&h).map_err(|e| format!("{e:?}"))?;
        let mut payload = vec![0u8; header.length as usize];
        s.read_exact(&mut payload).map_err(|e| e.to_string())?;
        let frame = dec
            .decode(&header, &payload)
            .map_err(|e| format!("{e:?}"))?;
        let (id, result) = match frame {
            Frame::Settings {
                ack: false,
                settings,
            } => {
                connect_protocol |= settings.contains(&(0x8, 1));
                s.write_all(&enc.encode_settings_ack())
                    .map_err(|e| e.to_string())?;
                continue;
            }
            Frame::Headers {
                stream_id,
                header_block,
                ..
            } => {
                let fields = hdec
                    .decode(&header_block)
                    .map_err(|e| format!("hpack: {e:?}"))?;
                let Some(status) = fields.iter().find(|f| f.name.as_ref() == b":status") else {
                    continue;
                };
                let status = std::str::from_utf8(&status.value)
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .ok_or("a bad :status")?;
                (stream_id, Ok(status))
            }
            Frame::RstStream {
                stream_id,
                error_code,
            } => (stream_id, Err(error_code)),
            Frame::GoAway { .. } => return Err(format!("GOAWAY before the end ({results:?})")),
            _ => continue,
        };
        // 最初の結果だけを残す（応答の後の RST_STREAM で上書きしない）
        if let Some(slot) = results.get_mut((id as usize).saturating_sub(1) / 2) {
            slot.get_or_insert(result);
        }
    }
    Ok(H2Raw {
        connect_protocol,
        results: results.into_iter().flatten().collect(),
    })
}

/// [`RawH2`] が受けたフレーム（SETTINGS・WINDOW_UPDATE 等は除く）
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum H2Event {
    /// 応答の HEADERS（ストリーム, ステータス, END_STREAM）
    Head(u32, u16, bool),
    /// DATA（ストリーム, 本文, END_STREAM）
    Data(u32, Vec<u8>, bool),
    /// RST_STREAM（ストリーム, エラーコード）
    Reset(u32, u32),
    /// GOAWAY（最後に処理したストリーム, エラーコード）
    GoAway(u32, u32),
    /// 接続の終わり
    Closed,
}

/// [`RawH2`] の下の接続（平文のソケットか、その上の TLS）
pub(crate) trait H2Transport: Read + Write {
    /// 書く側を閉じる
    fn finish_writing(&mut self);
}

impl H2Transport for std::net::TcpStream {
    fn finish_writing(&mut self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }
}

impl H2Transport for rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream> {
    fn finish_writing(&mut self) {
        self.conn.send_close_notify();
        let _ = self.flush();
        let _ = self.sock.shutdown(std::net::Shutdown::Write);
    }
}

/// HTTP/2 のクライアント（ブロックするソケット。1 本の接続でストリームを好きな順に開き、届いたフレームを順に見る。
/// ソケットの期限までに読めなければ落ちる）。[`h2_script`] の台本が使う
pub(crate) struct RawH2<S = std::net::TcpStream> {
    s: S,
    enc: crate::http2::frame::FrameEncoder,
    dec: crate::http2::frame::FrameDecoder,
    henc: crate::http2::hpack::HpackEncoder,
    hdec: crate::http2::hpack::HpackDecoder,
    /// まだ送っていないフレーム（[`Self::flush`] が 1 回で書く）
    out: Vec<u8>,
    /// メッシュが返した接続の受信ウィンドウの合計（ストリーム 0 の WINDOW_UPDATE）
    pub(crate) conn_credit: u64,
}

impl RawH2 {
    pub(crate) fn new(s: std::net::TcpStream) -> Self {
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.set_nodelay(true).unwrap();
        Self::over(s)
    }
}

impl<S: H2Transport> RawH2<S> {
    /// 繋いだ接続 `s` の上のクライアント（読みの期限は呼び出し側がソケットに付ける）
    pub(crate) fn over(s: S) -> Self {
        use crate::http2::settings::defaults;
        let enc = crate::http2::frame::FrameEncoder::new(defaults::MAX_FRAME_SIZE);
        let mut out = defaults::CONNECTION_PREFACE.to_vec();
        out.extend_from_slice(&enc.encode_settings(&[], false));
        RawH2 {
            s,
            enc,
            dec: crate::http2::frame::FrameDecoder::new(1 << 20),
            henc: crate::http2::hpack::HpackEncoder::new(4096),
            hdec: crate::http2::hpack::HpackDecoder::new(4096),
            out,
            conn_credit: 0,
        }
    }

    /// 要求の HEADERS を積む
    pub(crate) fn open(&mut self, id: u32, method: &str, path: &str, end: bool) -> &mut Self {
        let block = self
            .henc
            .encode(&[
                (&b":method"[..], method.as_bytes(), false),
                (&b":scheme"[..], &b"http"[..], false),
                (&b":path"[..], path.as_bytes(), false),
                (&b":authority"[..], &b"svc"[..], false),
            ])
            .unwrap();
        self.enc
            .encode_headers_into(&mut self.out, id, &block, end, true, None);
        self
    }

    /// 素の CONNECT（HBONE の形。`:method` と `:authority` だけ）の HEADERS を積む
    pub(crate) fn connect(&mut self, id: u32, authority: &str) -> &mut Self {
        let block = self
            .henc
            .encode(&[
                (&b":method"[..], &b"CONNECT"[..], false),
                (&b":authority"[..], authority.as_bytes(), false),
            ])
            .unwrap();
        self.enc
            .encode_headers_into(&mut self.out, id, &block, false, true, None);
        self
    }

    /// DATA を積む
    pub(crate) fn data(&mut self, id: u32, data: &[u8], end: bool) -> &mut Self {
        self.enc.encode_data_into(&mut self.out, id, data, end);
        self
    }

    /// RST_STREAM(CANCEL) を積む
    pub(crate) fn cancel(&mut self, id: u32) -> &mut Self {
        self.out
            .extend_from_slice(&self.enc.encode_rst_stream(id, 0x8));
        self
    }

    /// 接続（`id` が 0）かストリームの送信ウィンドウを開ける WINDOW_UPDATE を積む
    pub(crate) fn window(&mut self, id: u32, n: u32) -> &mut Self {
        self.out
            .extend_from_slice(&self.enc.encode_window_update(id, n));
        self
    }

    /// GOAWAY を受けたクライアントとして書く側を閉じ、接続の終わりまでにほかのフレームが来ないことを見る
    pub(crate) fn finish(mut self) {
        self.s.finish_writing();
        assert_eq!(self.event(), H2Event::Closed);
    }

    /// 積んだフレームを 1 回の書き込みで送る
    pub(crate) fn flush(&mut self) {
        self.s.write_all(&self.out).unwrap();
        self.s.flush().unwrap();
        self.out.clear();
    }

    /// 次のフレーム
    pub(crate) fn event(&mut self) -> H2Event {
        use crate::http2::frame::Frame;
        loop {
            let mut h = [0u8; 9];
            if let Err(e) = self.s.read_exact(&mut h) {
                // 期限切れ（閉じられずに止まった）を、接続の終わりと間違えない
                assert!(
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                    ),
                    "reading a frame: {e}"
                );
                return H2Event::Closed;
            }
            let header = self.dec.decode_header(&h).unwrap();
            let mut payload = vec![0u8; header.length as usize];
            self.s.read_exact(&mut payload).unwrap();
            match self.dec.decode(&header, &payload).unwrap() {
                Frame::Settings { ack: false, .. } => {
                    self.s.write_all(&self.enc.encode_settings_ack()).unwrap();
                    self.s.flush().unwrap();
                }
                Frame::WindowUpdate {
                    stream_id: 0,
                    increment,
                } => self.conn_credit += u64::from(increment),
                Frame::Headers {
                    stream_id,
                    end_stream,
                    header_block,
                    ..
                } => {
                    let fields = self.hdec.decode(&header_block).unwrap();
                    let status = fields
                        .iter()
                        .find(|f| f.name.as_ref() == b":status")
                        .and_then(|f| std::str::from_utf8(&f.value).ok()?.parse().ok())
                        .expect("a :status");
                    return H2Event::Head(stream_id, status, end_stream);
                }
                Frame::Data {
                    stream_id,
                    end_stream,
                    data,
                } => return H2Event::Data(stream_id, data.to_vec(), end_stream),
                Frame::RstStream {
                    stream_id,
                    error_code,
                } => return H2Event::Reset(stream_id, error_code),
                Frame::GoAway {
                    last_stream_id,
                    error_code,
                    ..
                } => return H2Event::GoAway(last_stream_id, error_code),
                _ => {}
            }
        }
    }

    /// ストリーム `id` の応答を終わりまで読む（ステータスと本文）。ほかのフレームが来たら落ちる
    pub(crate) fn response(&mut self, id: u32) -> (u16, Vec<u8>) {
        match self.event() {
            H2Event::Head(i, status, true) if i == id => (status, Vec::new()),
            H2Event::Head(i, status, false) if i == id => (status, self.body(id)),
            other => panic!("stream {id}: unexpected {other:?}"),
        }
    }

    /// ストリーム `id` の本文の残りを終わりまで読む。ほかのフレームが来たら落ちる
    pub(crate) fn body(&mut self, id: u32) -> Vec<u8> {
        let mut body = Vec::new();
        loop {
            match self.event() {
                H2Event::Data(i, d, end) if i == id => {
                    body.extend_from_slice(&d);
                    if end {
                        return body;
                    }
                }
                other => panic!("stream {id}: unexpected {other:?} after {body:?}"),
            }
        }
    }

    /// `GET` を 1 つ送って、応答のステータスを返す
    pub(crate) fn get(&mut self, id: u32) -> u16 {
        self.open(id, "GET", "/", true).flush();
        self.response(id).0
    }
}

/// 接続を 1 本張って `serve`（メッシュの側）に渡し、別のスレッドで `client` の台本を走らせる。両方の終わりを待つ
pub(crate) async fn socket_script<F: std::future::Future<Output = ()> + 'static>(
    serve: impl FnOnce(crate::runtime::tcp::TcpStream) -> F,
    client: impl FnOnce(std::net::TcpStream) + Send + 'static,
) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let d = done.clone();
    let serve = serve(rt(s));
    crate::runtime::spawn(async move {
        serve.await;
        d.set(true);
    });
    let t = std::thread::spawn(move || client(c));
    while !t.is_finished() {
        crate::runtime::time::sleep(Duration::from_millis(2)).await;
    }
    if let Err(e) = t.join() {
        std::panic::resume_unwind(e);
    }
    wait_done(&done).await;
}

/// メッシュの HTTP/2 の接続（`super::h2::serve`）1 本に、`client` の台本を走らせる
pub(crate) async fn h2_script(ctx: Arc<ConnCtx>, client: impl FnOnce(RawH2) + Send + 'static) {
    let serve = |s: crate::runtime::tcp::TcpStream| async move {
        super::h2::serve(s, Vec::new(), ctx).await
    };
    socket_script(serve, |c| client(RawH2::new(c))).await;
}

/// [`h2_script`] の、メッシュの側の HTTP/2 の設定を選ぶ版（製品の入口は設定を選べないので、同じ処理を組み立てる）
pub(crate) async fn h2_script_with(
    ctx: Arc<ConnCtx>,
    settings: crate::http2::Http2Settings,
    client: impl FnOnce(RawH2) + Send + 'static,
) {
    let serve = |s: crate::runtime::tcp::TcpStream| async move {
        let mut conn =
            crate::http2::Http2Connection::new_with_initial_buffer(s, settings, Vec::new());
        conn.handshake().await.expect("the HTTP/2 handshake");
        let mut metric = crate::metrics::ActiveConnectionMetric::new(false);
        let client = crate::proxy::H2ClientConn::new("127.0.0.1", ctx.peer, conn.raw_fd());
        let svc = super::h2::MeshH2Service {
            ctx: std::cell::RefCell::new(ctx),
        };
        let _ = crate::proxy::handle_http2_requests_with(
            &mut conn,
            client.client(),
            &mut metric,
            None,
            &svc,
        )
        .await;
    };
    socket_script(serve, |c| client(RawH2::new(c))).await;
}

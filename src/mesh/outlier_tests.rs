//! 転送の経路（HTTP/1.1・HTTP/2 の下流 × HTTP/1.1・HTTP/2 の上流）が、要求の本文の途中の終わりを外れ値検出へどう渡すかの
//! 試験（B-755。途中で切れた要求を上流で完結させないことは B-792）と、ルートの期限の数え方の試験（B-777）。実際のソケットで、どちらが切った・止まったのかを作り分ける。

use super::l7::ConnCtx;
use super::model::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd as _, IntoRawFd};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 要求の本文の最初の断片（上流はこれが届くまで読む）
const PART: &[u8] = b"BODY-PART";
/// 宣言する本文の長さ（送り切らない）
const DECLARED: &[u8] = b"1000000";
const WAIT: Duration = Duration::from_secs(20);
/// [`End::ClientStalls`] のストリームの全体の上限
const STALL_LIMIT: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// クライアントが本文の途中で切る（HTTP/1.1 は送信側だけを閉じる、HTTP/2 はストリームをリセットする）
    Client,
    /// 上流が本文の途中で接続をリセットする
    Upstream,
    /// クライアントが本文の続きを送らないまま、ストリームの全体の上限が過ぎる
    ClientStalls,
}

/// 1 つの上流へ転送するメッシュ（Linkerd の形の外れ値検出。失敗 3 回・罰 30〜120 秒・ゆらぎ無し）
fn mesh(
    upstream: SocketAddr,
    proto: UpstreamProto,
    timeout: Option<RouteTimeout>,
) -> (Arc<ConnCtx>, Arc<EndpointState>) {
    let (ctx, mut states) = mesh_of(&[upstream], proto, timeout, None);
    (ctx, states.remove(0))
}

/// [`mesh`] の、上流がいくつかで、再試行の方針を持つもの
fn mesh_of(
    upstreams: &[SocketAddr],
    proto: UpstreamProto,
    timeout: Option<RouteTimeout>,
    retry: Option<Arc<RetryPolicy>>,
) -> (Arc<ConnCtx>, Vec<Arc<EndpointState>>) {
    let slot = Arc::new(ClusterSlot::new("c"));
    slot.cfg.store(Arc::new(Some(Arc::new(ClusterCfg {
        name: "c".into(),
        kind: ClusterKind::Eds,
        lb: LbPolicy::LeastRequest,
        connect_timeout: Duration::from_secs(5),
        bind: None,
        tls_matches: Vec::new(),
        tls_default: None,
        auto_sni: false,
        proto,
        idle_timeout: Duration::from_secs(60),
        max_requests_per_conn: 0,
        outlier: Some(OutlierCfg {
            consecutive_5xx: 3,
            consecutive_gateway: 3,
            base_ejection: Duration::from_secs(30),
            max_ejection_percent: 100,
            always_eject_one: false,
            interval: Duration::from_secs(1),
            readmit: Readmit::Linkerd {
                max_backoff: Duration::from_secs(120),
                jitter_ratio: 0.0,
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
    let endpoints: Vec<_> = upstreams.iter().map(|a| MeshEndpoint::new(*a)).collect();
    let states = endpoints.iter().map(|e| e.state.clone()).collect();
    slot.endpoints.store(Arc::new(EndpointSet::new(endpoints)));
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
            action: RouteAction::Forward(Arc::new(ForwardAction {
                target: ClusterTarget::Single(slot),
                timeout,
                idle_timeout: None,
                retry,
                prefix_rewrite: None,
                regex_rewrite: None,
                host_rewrite: None,
                mirrors: Vec::new(),
                hash: Vec::new(),
                websocket: None,
                connect_terminate: false,
                cluster_not_found: 503,
            })),
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
            operation: Bytes::new(),
            fault: None,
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
        server_name: Bytes::new(),
        xfcc: XfccMode::Sanitize,
        xfcc_subject: false,
        xfcc_uri: false,
        xfcc_dns: false,
        generate_request_id: false,
        use_remote_address: false,
        xff_num_trusted_hops: 0,
        path_normalization: Default::default(),
        underscore_names: crate::mesh::model::UnderscoreNames::Allow,
        websocket: false,
        filters: Vec::new(),
        peer_metadata: false,
        istio_alpn: false,
        direction: Direction::Outbound,
        stream_idle_timeout: None,
        trace_sampling: 0,
        access_logs: Vec::new(),
        tracer: None,
        linkerd: false,
    });
    let ctx = Arc::new(ConnCtx {
        hcm,
        direction: Direction::Outbound,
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
    (ctx, states)
}

/// 接続を 1 本受け、[`PART`] が届いたら知らせる上流（HTTP/1.1 でも HTTP/2 でも、本文は平文のまま流れる）。`reset` なら
/// 知らせる前に RST で閉じ、そうでなければ `hold` の送信側が捨てられるまで開けておく
fn upstream(reset: bool, seen: Sender<()>, hold: Receiver<()>) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        while memchr::memmem::find(&got, PART).is_none() {
            match s.read(&mut buf) {
                Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                _ => return,
            }
        }
        if reset {
            let linger = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            // SAFETY: 有効なソケット fd と、正しい大きさの `linger`
            let r = unsafe {
                libc::setsockopt(
                    s.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&raw const linger).cast(),
                    std::mem::size_of::<libc::linger>() as libc::socklen_t,
                )
            };
            assert_eq!(r, 0);
            drop(s);
            let _ = seen.send(());
        } else {
            let _ = seen.send(());
            let _ = hold.recv();
        }
    });
    addr
}

fn rt(s: TcpStream) -> crate::runtime::tcp::TcpStream {
    s.set_nonblocking(true).unwrap();
    // SAFETY: 所有権を移す
    unsafe { crate::runtime::tcp::TcpStream::from_raw_fd(s.into_raw_fd()) }
}

// 理由付き allow: 試験のクライアントを同期のソケットで作る（データプレーンの外）
#[allow(clippy::disallowed_methods)]
fn pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    (c, s)
}

/// 条件が成り立つまで、ランタイムを回しながら待つ
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let limit = std::time::Instant::now() + WAIT;
    while !done() {
        assert!(std::time::Instant::now() < limit, "timed out: {what}");
        crate::runtime::time::sleep(Duration::from_millis(5)).await;
    }
}

/// HTTP/1.1 のクライアント: 見出しと本文の最初の断片を送り、上流に届いたら `end` の形で終わらせ、応答のステータスを返す
fn h1_client(c: &mut TcpStream, end: End, chunked: bool, seen: Receiver<()>) -> u16 {
    let (length, part) = if chunked {
        let mut b = format!("{:x}\r\n", PART.len()).into_bytes();
        b.extend_from_slice(PART);
        b.extend_from_slice(b"\r\n");
        ("transfer-encoding: chunked".to_string(), b)
    } else {
        (
            format!("content-length: {}", String::from_utf8_lossy(DECLARED)),
            PART.to_vec(),
        )
    };
    let head = format!("POST / HTTP/1.1\r\nhost: svc\r\n{length}\r\n\r\n");
    c.write_all(head.as_bytes()).unwrap();
    c.write_all(&part).unwrap();
    seen.recv_timeout(WAIT)
        .expect("the body reaches the upstream");
    if end == End::Client {
        c.shutdown(Shutdown::Write).unwrap();
    }
    // 上流が切ったことは、続きを上流へ送るときに分かる
    let step = if end == End::Upstream {
        Duration::from_millis(500)
    } else {
        WAIT
    };
    c.set_read_timeout(Some(step)).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    for _ in 0..40 {
        if end == End::Upstream {
            let _ = c.write_all(&part);
        }
        match c.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(_) => continue,
        }
        if got.len() >= 12 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&got);
    text.get(9..12)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no response: {text:?}"))
}

/// HTTP/2 の接続を開き、ストリーム 1 の要求の見出し（`declared` なら `content-length` 付き）と本文の最初の断片を送る
fn h2_open(c: &mut TcpStream, declared: bool) -> crate::http2::frame::FrameEncoder {
    use crate::http2::frame::FrameEncoder;
    use crate::http2::hpack::HpackEncoder;
    use crate::http2::settings::defaults;
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let mut fields: Vec<(&[u8], &[u8], bool)> = vec![
        (b":method", b"POST", false),
        (b":scheme", b"http", false),
        (b":path", b"/", false),
        (b":authority", b"svc", false),
    ];
    if declared {
        fields.push((b"content-length", DECLARED, false));
    }
    let block = HpackEncoder::new(4096).encode(&fields).unwrap();
    let mut out = defaults::CONNECTION_PREFACE.to_vec();
    out.extend_from_slice(&enc.encode_settings(&[], false));
    enc.encode_headers_into(&mut out, 1, &block, false, true, None);
    enc.encode_data_into(&mut out, 1, PART, false);
    c.write_all(&out).unwrap();
    enc
}

/// HTTP/2 のクライアント: [`h1_client`] と同じ。応答のヘッダが無ければ 0。接続を閉じるのは呼び手（切断もクライアントの側の
/// 終わりなので、混ぜない）。上流向けの多重化（`H2Mux`）は `content-length` を送らないので、フレームを直接書く
fn h2_client(c: &mut TcpStream, end: End, declared: bool, seen: Receiver<()>) -> u16 {
    use crate::http2::hpack::HpackDecoder;
    let enc = h2_open(c, declared);
    seen.recv_timeout(WAIT)
        .expect("the body reaches the upstream");
    if end == End::Client {
        c.write_all(&enc.encode_rst_stream(1, 0x8)).unwrap();
        return 0;
    }
    c.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    for _ in 0..40 {
        if end == End::Upstream {
            let mut data = Vec::new();
            enc.encode_data_into(&mut data, 1, PART, false);
            c.write_all(&data).unwrap();
        }
        match c.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(_) => continue,
        }
        // フレーム（長さ 3 バイト・種類・フラグ・ストリーム 4 バイト）を順に見て、応答の HEADERS（種類 1）を探す
        while got.len() >= 9 {
            let len = u32::from_be_bytes([0, got[0], got[1], got[2]]) as usize;
            if got.len() < 9 + len {
                break;
            }
            let frame: Vec<u8> = got.drain(..9 + len).collect();
            if frame[3] == 1 {
                let fields = HpackDecoder::new(4096).decode(&frame[9..]).unwrap();
                let status = fields.iter().find(|f| f.name.as_ref() == b":status");
                let status = status.expect("a status");
                return std::str::from_utf8(&status.value).unwrap().parse().unwrap();
            }
        }
    }
    0
}

/// 1 本の接続をメッシュに渡し、別のスレッドの `client` を走らせて、その値を返す。要求が結果を渡した後に接続を閉じ、`hold`
/// （上流が開いている間の印）を捨てる
fn drive<R: Send + 'static>(
    down_h2: bool,
    up_h2: bool,
    ctx: Arc<ConnCtx>,
    state: Arc<EndpointState>,
    hold: impl Sized + 'static,
    client: impl FnOnce(&mut TcpStream) -> R + Send + 'static,
) -> R {
    let (c, s) = pair();
    crate::runtime::block_on(async move {
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let d = done.clone();
        crate::runtime::spawn(async move {
            if down_h2 {
                super::h2::serve(rt(s), Vec::new(), ctx).await;
            } else {
                super::http1::serve(rt(s), Vec::new(), ctx).await;
            }
            d.set(true);
        });
        let client = std::thread::spawn(move || {
            let mut c = c;
            let r = client(&mut c);
            (c, r)
        });
        until("the client ends", || client.is_finished()).await;
        let (c, r) = client.join().unwrap();
        // 要求が結果を渡してから、接続を閉じる
        until("the request ends", || {
            state.active.load(Ordering::Relaxed) == 0
        })
        .await;
        drop(c);
        until("the mesh connection ends", || done.get()).await;
        // 上流を閉じ、プールの多重化接続のタスクも終わらせる（残すとスレッドの終わりに捨てられる）
        drop(hold);
        if up_h2 {
            super::upstream::h2_pool_drained().await;
        }
        r
    })
}

/// （HTTP/2 の下流か, HTTP/2 の上流か）
const PAIRS: [(bool, bool); 4] = [(false, false), (false, true), (true, false), (true, true)];

/// 1 つの要求を通して、終わった後の（続けての失敗の数, 外れの 1 語, 罰の回数, 今）と、応答のステータスを確かめる
fn check(down_h2: bool, up_h2: bool, end: End, probe: bool, declared: bool) {
    let what = format!("down_h2 {down_h2}, up_h2 {up_h2}, {end:?}, probe {probe}, {declared}");
    let (seen_tx, seen) = std::sync::mpsc::channel();
    let (hold, hold_rx) = std::sync::mpsc::channel();
    let addr = upstream(end == End::Upstream, seen_tx, hold_rx);
    let proto = if up_h2 {
        UpstreamProto::Http2
    } else {
        UpstreamProto::Http1
    };
    let timeout = (end == End::ClientStalls).then_some(RouteTimeout {
        response: None,
        stream: Some(STALL_LIMIT),
    });
    let (ctx, st) = mesh(addr, proto, timeout);
    if probe {
        // 1 回目の罰が明けた所（次の要求が探りを取る）
        st.ejections.store(1, Ordering::Relaxed);
        st.ejected_until_ms.store(2, Ordering::Relaxed);
    } else {
        st.consecutive_5xx.store(1, Ordering::Relaxed);
    }
    let status = drive(down_h2, up_h2, ctx, st.clone(), hold, move |c| {
        if down_h2 {
            h2_client(c, end, declared, seen)
        } else {
            h1_client(c, end, !declared, seen)
        }
    });
    let word = st.ejected_until_ms.load(Ordering::Relaxed);
    let now = super::httpcore::now_ms();
    let penalties = st.ejections.load(Ordering::Relaxed);
    let failures = st.consecutive_5xx.load(Ordering::Relaxed);
    assert_eq!(st.active.load(Ordering::Relaxed), 0, "{what}");
    match (probe, end) {
        // 上流の失敗: 続けての失敗に 1 足す・探りなら次の罰（60 秒）
        (false, End::Upstream) => assert_eq!((failures, word), (2, 0), "{what}: failures"),
        (true, End::Upstream) => {
            assert!(
                word > now + 30_000,
                "{what}: no penalty ({word}, now {now})"
            );
            assert_eq!(penalties, 2, "{what}: penalties");
        }
        // クライアントの側の終わり: 数えは変わらず、探りは返る（すぐ次の要求が取れる）
        (false, _) => assert_eq!((failures, word), (1, 0), "{what}: failures"),
        (true, _) => {
            assert!(
                word != 0 && word & 1 == 0 && word <= now,
                "{what}: the probe is not given back ({word}, now {now})"
            );
            assert_eq!(penalties, 1, "{what}: penalties");
        }
    }
    let want = match (end, down_h2) {
        (End::Upstream, _) => 503,
        (End::Client, false) => 400,
        (End::Client, true) => 0,
        (End::ClientStalls, _) => 408,
    };
    assert_eq!(status, want, "{what}: status");
}

fn check_all(down_h2: bool, up_h2: bool, ends: &[End]) {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    for &end in ends {
        for probe in [false, true] {
            for declared in [true, false] {
                let one = || check(down_h2, up_h2, end, probe, declared);
                if end == End::ClientStalls {
                    // 期限の中で本文の断片が上流へ届くことに頼るので、機械が止まったときだけやり直す
                    crate::test_timing::retry_on_stall(STALL_LIMIT / 2, one);
                } else {
                    one();
                }
            }
        }
    }
}

/// B-755: 要求の本文の途中でクライアントが切ったら、上流の失敗にも成功にも数えず、探りなら返す（以前は上流の失敗で、
/// 探りなら罰が倍になった）。上流が切ったら失敗に数え、探りなら次の罰に入る。HTTP/1.1 → HTTP/1.1
#[test]
fn b755_body_cut_short_h1_to_h1() {
    check_all(false, false, &[End::Client, End::Upstream]);
}

/// B-755: 同じ。HTTP/1.1 → HTTP/2（多重化の上流）
#[test]
fn b755_body_cut_short_h1_to_h2() {
    check_all(false, true, &[End::Client, End::Upstream]);
}

/// B-755: 同じ。HTTP/2 → HTTP/1.1（以前は、`content-length` のある本文の途中で上流が切ると、長さの食い違いとして 400 を
/// 返し、失敗に数えずに探りを返した）
#[test]
fn b755_body_cut_short_h2_to_h1() {
    check_all(true, false, &[End::Client, End::Upstream]);
}

/// B-755: 同じ。HTTP/2 → HTTP/2
#[test]
fn b755_body_cut_short_h2_to_h2() {
    check_all(true, true, &[End::Client, End::Upstream]);
}

/// B-755・B-777: クライアントが本文の続きを送らないままストリームの全体の上限が過ぎたら 408 で、上流の失敗に数えない
#[test]
fn b755_route_timeout_while_the_client_sends_the_body() {
    for (down_h2, up_h2) in PAIRS {
        check_all(down_h2, up_h2, &[End::ClientStalls]);
    }
}

/// 本文の途中で終わった要求の、上流に届いた全部のバイトを返す上流: HTTP/1.1 なら接続が閉じるまで、HTTP/2 ならストリームの
/// RST_STREAM が届くまで読む。
/// 本文の終わり（END_STREAM・終わりのチャンク）が届いたら、そこまでを返す
fn recording(up_h2: bool, seen: Sender<()>) -> (SocketAddr, std::thread::JoinHandle<Vec<u8>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        let mut told = false;
        loop {
            let n = s.read(&mut buf).expect("the mesh ends the request");
            got.extend_from_slice(&buf[..n]);
            if !told && memchr::memmem::find(&got, PART).is_some() {
                told = true;
                let _ = seen.send(());
            }
            // 本文の終わりが届いたら（断言に掛かる側の誤り）、読むのをやめて閉じる（応答を待ち続ける要求を終わらせて、
            // 時間切れでなく断言で落とす）
            let ended = if up_h2 {
                h2_frames(&got)
                    .iter()
                    .any(|f| f.0 == 3 || (f.0 <= 1 && f.2 == 1 && f.1 & 1 != 0))
            } else {
                got.ends_with(b"\r\n0\r\n\r\n")
            };
            if n == 0 || ended {
                return got;
            }
        }
    });
    (addr, t)
}

/// クライアントの側の HTTP/2 の接続のバイト列の、揃っているフレーム（種類, フラグ, ストリーム）
fn h2_frames(bytes: &[u8]) -> Vec<(u8, u8, u32)> {
    let mut rest = &bytes[24.min(bytes.len())..];
    let mut out = Vec::new();
    while rest.len() >= 9 {
        let len = u32::from_be_bytes([0, rest[0], rest[1], rest[2]]) as usize;
        if rest.len() < 9 + len {
            break;
        }
        let stream = u32::from_be_bytes([rest[5], rest[6], rest[7], rest[8]]);
        out.push((rest[3], rest[4], stream));
        rest = &rest[9 + len..];
    }
    out
}

/// B-755: 長さの宣言の無い本文が途中で終わったら（クライアントが切った・全体の上限が過ぎた）、上流へ本文の終わりを送らない。
/// HTTP/1.1 の上流には chunked の終端を送らずに接続を閉じ、HTTP/2 の上流には END_STREAM でなく RST_STREAM を送る
#[test]
fn b755_cut_short_body_is_not_ended_upstream() {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    for (down_h2, up_h2) in PAIRS {
        for end in [End::Client, End::ClientStalls] {
            // 全体の上限の中で本文の断片が上流へ届くことに頼るので、機械が止まったときだけやり直す
            crate::test_timing::retry_on_stall(STALL_LIMIT / 2, || {
                let what = format!("down_h2 {down_h2}, up_h2 {up_h2}, {end:?}");
                let (seen_tx, seen) = std::sync::mpsc::channel();
                let (addr, upstream) = recording(up_h2, seen_tx);
                let proto = if up_h2 {
                    UpstreamProto::Http2
                } else {
                    UpstreamProto::Http1
                };
                let limit = (end == End::ClientStalls).then_some(STALL_LIMIT);
                let (ctx, st) = mesh(addr, proto, RouteTimeout::new(None, limit));
                drive(down_h2, up_h2, ctx, st, (), move |c| {
                    if down_h2 {
                        h2_client(c, end, false, seen)
                    } else {
                        h1_client(c, end, true, seen)
                    }
                });
                let got = upstream.join().unwrap();
                if up_h2 {
                    let frames = h2_frames(&got);
                    let ended = frames.iter().any(|f| f.0 == 0 && f.1 & 1 != 0);
                    assert!(!ended, "{what}: END_STREAM was sent: {frames:?}");
                    assert!(frames.contains(&(3, 0, 1)), "{what}: no RST_STREAM");
                } else {
                    assert!(
                        memchr::memmem::find(&got, b"\r\n0\r\n").is_none(),
                        "{what}: the chunked body was ended"
                    );
                }
            });
        }
    }
}

// ここから B-792: 途中で切れた要求の本文を、上流で完結させない（4 つの組 × 本文の長さの宣言 × 切り方）

/// クライアントの切り方
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cut {
    /// HTTP/2 のストリームのリセット
    Stream,
    /// 送る側を閉じる（FIN）
    Fin,
    /// 接続を捨てる（TCP の RST）
    Abort,
}

/// HTTP/1.1 の下流の本文をどこで切るか
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    /// `content-length` の途中
    Length,
    /// チャンクの中身の途中
    ChunkData,
    /// チャンクとチャンクの間（終わりのチャンクの前）
    BetweenChunks,
    /// 次のチャンクの大きさの行の途中
    ChunkSize,
    /// 終わりのチャンクの大きさの行の後（最後の空行の前）
    LastChunk,
}

/// 接続を閉じる（`Abort` は RST で捨てて、`c` を別のつながっていないソケットに置き換える）
fn cut_connection(c: &mut TcpStream, cut: Cut) {
    if cut == Cut::Fin {
        c.shutdown(Shutdown::Write).unwrap();
        return;
    }
    let real = std::mem::replace(c, pair().0);
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: 有効なソケット fd と、正しい大きさの `linger`
    let r = unsafe {
        libc::setsockopt(
            real.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&raw const linger).cast(),
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        )
    };
    assert_eq!(r, 0);
    drop(real);
}

/// 上流に届いた要求が完結していないことを確かめる。HTTP/2 は END_STREAM が無く RST_STREAM が在る。HTTP/1.1 は、
/// `content-length` なら宣言より短いまま、chunked なら終わりまで読めないまま接続が閉じている（[`recording`] は閉じるまで
/// 読むので、返ってきた接続はプールへ戻っていない）
fn assert_cut(up_h2: bool, got: &[u8], declared: bool, what: &str) {
    if up_h2 {
        let frames = h2_frames(got);
        let ended = frames.iter().any(|f| f.0 <= 1 && f.2 == 1 && f.1 & 1 != 0);
        assert!(!ended, "{what}: END_STREAM was sent: {frames:?}");
        let reset = frames.iter().any(|f| f.0 == 3 && f.2 == 1);
        assert!(reset, "{what}: no RST_STREAM: {frames:?}");
        return;
    }
    let end = memchr::memmem::find(got, b"\r\n\r\n").expect("a request head") + 4;
    let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
    let body = &got[end..];
    if declared {
        let length = format!("content-length: {}\r\n", String::from_utf8_lossy(DECLARED));
        assert!(head.contains(&length), "{what}: {head}");
        assert!(body.len() < 1_000_000, "{what}: the whole body was sent");
    } else {
        assert!(
            head.contains("transfer-encoding: chunked"),
            "{what}: {head}"
        );
        let mut dec = crate::http_utils::ChunkedDecoder::new_request(0);
        let (fed, _) = dec.feed_counted(body);
        assert!(
            !matches!(fed, crate::http_utils::ChunkedFeedResult::Complete),
            "{what}: the chunked body was ended: {:?}",
            String::from_utf8_lossy(body)
        );
    }
}

/// 1 つの要求を通して `client` に切らせ、上流に届いたものを確かめる
fn check_cut(
    down_h2: bool,
    up_h2: bool,
    declared: bool,
    what: &str,
    client: impl FnOnce(&mut TcpStream, Receiver<()>) + Send + 'static,
) {
    let what = format!("down_h2 {down_h2}, up_h2 {up_h2}, {what}");
    let (seen_tx, seen) = std::sync::mpsc::channel();
    let (addr, upstream) = recording(up_h2, seen_tx);
    let proto = if up_h2 {
        UpstreamProto::Http2
    } else {
        UpstreamProto::Http1
    };
    let (ctx, st) = mesh(addr, proto, None);
    drive(down_h2, up_h2, ctx, st, (), move |c| client(c, seen));
    assert_cut(up_h2, &upstream.join().unwrap(), declared, &what);
}

/// B-792: HTTP/1.1 の下流が本文の途中（`content-length` の途中・チャンクの中身・チャンクの間・大きさの行・終わりの
/// チャンクの後）で接続を閉じたら、上流の要求を完結させない
fn h1_cuts(up_h2: bool) {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    let part = String::from_utf8_lossy(PART).into_owned();
    let full = format!("{:x}\r\n{part}\r\n", PART.len());
    for at in [
        At::Length,
        At::ChunkData,
        At::BetweenChunks,
        At::ChunkSize,
        At::LastChunk,
    ] {
        let declared = at == At::Length;
        let (length, body) = match at {
            At::Length => (
                format!("content-length: {}", String::from_utf8_lossy(DECLARED)),
                part.clone(),
            ),
            At::ChunkData => (String::new(), format!("100\r\n{part}")),
            At::BetweenChunks => (String::new(), full.clone()),
            At::ChunkSize => (String::new(), format!("{full}1")),
            At::LastChunk => (String::new(), format!("{full}0\r\n")),
        };
        let length = if declared {
            length
        } else {
            "transfer-encoding: chunked".to_string()
        };
        let request = format!("POST / HTTP/1.1\r\nhost: svc\r\n{length}\r\n\r\n{body}");
        for cut in [Cut::Fin, Cut::Abort] {
            let request = request.clone();
            let what = format!("{at:?}, {cut:?}");
            check_cut(false, up_h2, declared, &what, move |c, seen| {
                c.write_all(request.as_bytes()).unwrap();
                seen.recv_timeout(WAIT)
                    .expect("the body reaches the upstream");
                cut_connection(c, cut);
            });
        }
    }
}

/// B-792: HTTP/2 の下流が本文の途中でストリームをリセットする・接続を閉じたら、上流の要求を完結させない
fn h2_cuts(up_h2: bool) {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    for declared in [true, false] {
        for cut in [Cut::Stream, Cut::Fin, Cut::Abort] {
            let what = format!("declared {declared}, {cut:?}");
            check_cut(true, up_h2, declared, &what, move |c, seen| {
                let enc = h2_open(c, declared);
                seen.recv_timeout(WAIT)
                    .expect("the body reaches the upstream");
                if cut == Cut::Stream {
                    c.write_all(&enc.encode_rst_stream(1, 0x8)).unwrap();
                } else {
                    cut_connection(c, cut);
                }
            });
        }
    }
}

#[test]
fn b792_cut_request_h1_to_h1() {
    h1_cuts(false);
}

#[test]
fn b792_cut_request_h1_to_h2() {
    h1_cuts(true);
}

#[test]
fn b792_cut_request_h2_to_h1() {
    h2_cuts(false);
}

#[test]
fn b792_cut_request_h2_to_h2() {
    h2_cuts(true);
}

// ここから B-777: ルートの期限の数え方

/// 要求の本文の最後の断片（上流はこれが届いたら応える）
const LAST: &[u8] = b"LAST-PART";
/// 短い期限と、それより長い（効かない）期限
const SHORT: Duration = Duration::from_millis(600);
const LONG: Duration = Duration::from_secs(60);
/// [`Body::Split`] に掛けるストリームの全体の上限。送り終えるのは 1/8（150 ms）の 450 ms 後、上限の 600 ms 前で、どちらの余裕も
/// やり直す止まりの長さ（`SHORT / 2`）より長い
const SPLIT_LIMIT: Duration = Duration::from_millis(1200);
/// 期限より長くかけて本文を送るときの、断片の間
const PAUSE: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Body {
    /// 本文の無い要求
    None,
    /// 本文を一度に送る
    Once,
    /// 本文の途中で [`PAUSE`] だけ止まる
    Slow,
    /// 本文を、[`SHORT`] だけ間を置いて 2 回に分けて送る（全体の上限が [`SPLIT_LIMIT`] なら、1/8 を過ぎてから、期限の中で）
    Split,
    /// 本文の途中で止まったまま、応答を待つ
    Stalled,
}

/// 接続を 1 本受ける上流。`answers` なら [`LAST`] が届いたら 200 を返し、そうでなければ何も読まずに黙る
fn answering(up_h2: bool, answers: bool, hold: Receiver<()>) -> SocketAddr {
    use crate::http2::{frame::FrameEncoder, hpack::HpackEncoder, settings::defaults};
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        if answers {
            s.set_read_timeout(Some(WAIT)).unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while memchr::memmem::find(&got, LAST).is_none() {
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                    _ => return,
                }
            }
            let mut out = Vec::new();
            if up_h2 {
                let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
                let head: [(&[u8], &[u8], bool); 1] = [(b":status", b"200", false)];
                let block = HpackEncoder::new(4096).encode(&head).unwrap();
                out.extend_from_slice(&enc.encode_settings(&[], false));
                enc.encode_headers_into(&mut out, 1, &block, true, true, None);
            } else {
                out.extend_from_slice(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
            s.write_all(&out).unwrap();
        }
        let _ = hold.recv();
    });
    addr
}

/// 要求を 1 つ送り、応答のステータスと、送り始めてから（[`Body::Slow`] は最後の断片を送る直前から）応答までの時間を返す
fn upload(c: &mut TcpStream, down_h2: bool, body: Body) -> (u16, Duration) {
    use crate::http2::frame::FrameEncoder;
    use crate::http2::hpack::HpackEncoder;
    use crate::http2::settings::defaults;
    c.set_read_timeout(Some(WAIT)).unwrap();
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let (mut first, mut last) = (Vec::new(), Vec::new());
    let has_body = body != Body::None;
    if down_h2 {
        let method: &[u8] = if has_body { b"POST" } else { b"GET" };
        let fields: [(&[u8], &[u8], bool); 4] = [
            (b":method", method, false),
            (b":scheme", b"http", false),
            (b":path", b"/", false),
            (b":authority", b"svc", false),
        ];
        let block = HpackEncoder::new(4096).encode(&fields).unwrap();
        first.extend_from_slice(defaults::CONNECTION_PREFACE);
        first.extend_from_slice(&enc.encode_settings(&[], false));
        enc.encode_headers_into(&mut first, 1, &block, !has_body, true, None);
        if has_body {
            enc.encode_data_into(&mut first, 1, PART, false);
            enc.encode_data_into(&mut last, 1, LAST, true);
        }
    } else if has_body {
        let len = PART.len() + LAST.len();
        first = format!("POST / HTTP/1.1\r\nhost: svc\r\ncontent-length: {len}\r\n\r\n").into();
        first.extend_from_slice(PART);
        last.extend_from_slice(LAST);
    } else {
        first.extend_from_slice(b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n");
    }
    let mut start = Instant::now();
    if matches!(body, Body::Slow | Body::Split) {
        c.write_all(&first).unwrap();
        let slow = body == Body::Slow;
        // 理由付き allow: 試験のクライアントのスレッドで、本文の途中で止まる（データプレーンの外）
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(if slow { PAUSE } else { SHORT });
        if slow {
            start = Instant::now();
        }
        c.write_all(&last).unwrap();
    } else {
        if body != Body::Stalled {
            first.extend_from_slice(&last);
        }
        c.write_all(&first).unwrap();
    }
    if down_h2 {
        let status = h2_response(c).remove(0);
        assert_eq!(status.0, ":status");
        return (status.1.parse().unwrap(), start.elapsed());
    }
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while got.len() < 12 {
        let n = c.read(&mut buf).expect("a response");
        assert_ne!(n, 0, "closed without a response: {got:?}");
        got.extend_from_slice(&buf[..n]);
    }
    let status = std::str::from_utf8(&got[9..12]).unwrap().parse().unwrap();
    (status, start.elapsed())
}

/// 続けての失敗の数（前は 1）: 上流の成功・上流の結果にしない・上流の失敗
const SUCCESS: usize = 0;
const NOT_COUNTED: usize = 1;
const COUNTED: usize = 2;

/// 4 つの組で要求を 1 つずつ通し、ステータスと外れ値検出への渡し方を確かめる
fn check_limits(
    response: Option<Duration>,
    stream: Option<Duration>,
    body: Body,
    answers: bool,
    want: (u16, usize),
) {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    for (down_h2, up_h2) in PAIRS {
        // 期限の中で応答が届く（本文を送り切る）余裕に頼るので、機械が止まったときだけやり直す
        crate::test_timing::retry_on_stall(SHORT / 2, || {
            let what = format!("down_h2 {down_h2}, up_h2 {up_h2}, {body:?}, answers {answers}");
            let (hold, hold_rx) = std::sync::mpsc::channel();
            let addr = answering(up_h2, answers, hold_rx);
            let proto = if up_h2 {
                UpstreamProto::Http2
            } else {
                UpstreamProto::Http1
            };
            let (ctx, st) = mesh(addr, proto, RouteTimeout::new(response, stream));
            st.consecutive_5xx.store(1, Ordering::Relaxed);
            let (status, waited) = drive(down_h2, up_h2, ctx, st.clone(), hold, move |c| {
                upload(c, down_h2, body)
            });
            let failures = st.consecutive_5xx.load(Ordering::Relaxed);
            assert_eq!((status, failures), want, "{what}: (status, failures)");
            if status == 504 {
                // 最後の断片を送ってから、窓の全部を待った（全体の上限だけなら、始まりから）
                assert!(waited >= SHORT, "{what}: gave up after {waited:?}");
            }
        });
    }
}

/// B-777: 応答の窓（Istio の `timeout`・Linkerd の `response`）は、クライアントが本文を送る時間を含まない。窓より長くかけて送った
/// 後に上流がすぐ応えれば、応答が届く
#[test]
fn b777_slow_upload_then_a_prompt_answer() {
    check_limits(Some(SHORT), None, Body::Slow, true, (200, SUCCESS));
}

/// B-777: 送り終えた後に上流が黙れば、送り終えてから窓の長さで 504 になり、上流の失敗に数える
#[test]
fn b777_silent_upstream_after_the_request_is_sent() {
    check_limits(Some(SHORT), None, Body::Slow, false, (504, COUNTED));
    check_limits(Some(SHORT), None, Body::None, false, (504, COUNTED));
}

/// B-777: ストリームの全体の上限（Linkerd の `request`）が切れたのを上流の失敗に数えるのは、転送の始まりで要求が全部届いていたか、
/// 上限の 1/8 までに送り終えたときだけ。HTTP/2 のタスクは HEADERS で始まるので、続けて届く本文（gRPC の単項の呼び出しなど）は後者
#[test]
fn b777_stream_limit_counts_only_requests_sent_early() {
    check_limits(None, Some(SHORT), Body::None, false, (504, COUNTED));
    // 1/8（450 ms）が、やり直す止まりの長さ（`SHORT / 2`）より長くなる上限
    check_limits(None, Some(SHORT * 6), Body::Once, false, (504, COUNTED));
    check_limits(
        None,
        Some(SPLIT_LIMIT),
        Body::Split,
        false,
        (504, NOT_COUNTED),
    );
}

/// B-777: 本文の途中で全体の上限が過ぎれば 408（応答の窓が一緒に在っても）
#[test]
fn b777_stream_limit_while_the_client_sends_the_body() {
    check_limits(None, Some(SHORT), Body::Stalled, false, (408, NOT_COUNTED));
    check_limits(
        Some(LONG),
        Some(SHORT),
        Body::Stalled,
        false,
        (408, NOT_COUNTED),
    );
}

/// B-777: 応答の窓と全体の上限が両方在れば、短い方が効く
#[test]
fn b777_the_shorter_of_both_limits_ends_the_request() {
    let long = Some(LONG);
    check_limits(Some(SHORT), long, Body::Split, false, (504, COUNTED));
    let stream = Some(SPLIT_LIMIT);
    check_limits(long, stream, Body::Split, false, (504, NOT_COUNTED));
}

/// `body` の間だけ、このスレッドの、書き込みの止まりの上限を替える
fn with_write_stall_limit<R>(limit: Duration, body: impl FnOnce() -> R) -> R {
    use super::limits::TEST_WRITE_STALL_LIMIT;
    let before = TEST_WRITE_STALL_LIMIT.replace(limit);
    let r = body();
    TEST_WRITE_STALL_LIMIT.set(before);
    r
}

fn proto_of(up_h2: bool) -> UpstreamProto {
    if up_h2 {
        UpstreamProto::Http2
    } else {
        UpstreamProto::Http1
    }
}

/// B-777: 上流が本文を読まずに止まったら（クライアントは送り続けている）、応答の窓を何倍過ぎても待ち、書き込みの止まりの上限で
/// 終える。上流だけのせいとは言えないので、失敗に数えない
#[test]
fn b777_upstream_that_stops_reading_the_body() {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    for up_h2 in [false, true] {
        let (hold, hold_rx) = std::sync::mpsc::channel();
        let addr = answering(up_h2, false, hold_rx);
        let timeout = RouteTimeout::new(Some(SHORT / 6), None);
        let (ctx, st) = mesh(addr, proto_of(up_h2), timeout);
        st.consecutive_5xx.store(1, Ordering::Relaxed);
        let waited = with_write_stall_limit(SHORT, || {
            drive(false, up_h2, ctx, st.clone(), hold, |c| {
                let start = Instant::now();
                let head = "POST / HTTP/1.1\r\nhost: svc\r\ncontent-length: 1099511627776\r\n\r\n";
                c.write_all(head.as_bytes()).unwrap();
                // メッシュが接続を閉じるまで送り続ける
                c.set_write_timeout(Some(WAIT)).unwrap();
                let part = vec![0u8; 64 * 1024];
                let e = loop {
                    if let Err(e) = c.write_all(&part) {
                        break e;
                    }
                };
                assert!(
                    !matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ),
                    "the mesh keeps waiting for the upstream: {e}"
                );
                start.elapsed()
            })
        });
        assert!(waited >= SHORT, "up_h2 {up_h2}: gave up after {waited:?}");
        let failures = st.consecutive_5xx.load(Ordering::Relaxed);
        assert_eq!(failures, NOT_COUNTED, "up_h2 {up_h2}");
    }
}

/// HTTP/2 のクライアントが受けた最初の応答のヘッダ（名前, 値）
fn h2_response(c: &mut TcpStream) -> Vec<(String, String)> {
    use crate::http2::hpack::HpackDecoder;
    c.set_read_timeout(Some(WAIT)).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = c.read(&mut buf).expect("a response");
        assert_ne!(n, 0, "closed without a response");
        got.extend_from_slice(&buf[..n]);
        while got.len() >= 9 {
            let len = u32::from_be_bytes([0, got[0], got[1], got[2]]) as usize;
            if got.len() < 9 + len {
                break;
            }
            let frame: Vec<u8> = got.drain(..9 + len).collect();
            assert_ne!(frame[3], 3, "the stream is reset");
            if frame[3] == 1 {
                let fields = HpackDecoder::new(4096).decode(&frame[9..]).unwrap();
                let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
                return fields
                    .iter()
                    .map(|f| (text(f.name.as_ref()), text(f.value.as_ref())))
                    .collect();
            }
        }
    }
}

/// HTTP/2 の要求の始まり（プリフェイス・SETTINGS・HEADERS）
fn h2_request_head(extra: &[(&[u8], &[u8], bool)], end_stream: bool) -> Vec<u8> {
    use crate::http2::{frame::FrameEncoder, hpack::HpackEncoder, settings::defaults};
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let mut fields: Vec<(&[u8], &[u8], bool)> = vec![
        (b":method", b"POST", false),
        (b":scheme", b"http", false),
        (b":path", b"/", false),
        (b":authority", b"svc", false),
    ];
    fields.extend_from_slice(extra);
    let block = HpackEncoder::new(4096).encode(&fields).unwrap();
    let mut out = defaults::CONNECTION_PREFACE.to_vec();
    out.extend_from_slice(&enc.encode_settings(&[], false));
    enc.encode_headers_into(&mut out, 1, &block, end_stream, true, None);
    out
}

/// B-777: 同じ。HTTP/2 → HTTP/2 で、上流がストリームのウィンドウを開けない（504・失敗に数えない）
#[test]
fn b777_h2_upstream_that_never_opens_the_window() {
    use crate::http2::{frame::FrameEncoder, settings::defaults};
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    let (ready_tx, ready) = std::sync::mpsc::channel();
    let (hold, hold_rx) = std::sync::mpsc::channel::<()>();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
        // SETTINGS_INITIAL_WINDOW_SIZE = 0
        s.write_all(&enc.encode_settings(&[(4, 0)], false)).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        // SETTINGS の ACK が届けば、ウィンドウは 0 になっている
        while !h2_frames(&got).iter().any(|f| f.0 == 4 && f.1 & 1 != 0) {
            match s.read(&mut buf) {
                Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                _ => return,
            }
        }
        let _ = ready_tx.send(());
        let _ = hold_rx.recv();
    });
    let timeout = RouteTimeout::new(Some(SHORT / 6), None);
    let (ctx, st) = mesh(addr, UpstreamProto::Http2, timeout);
    st.consecutive_5xx.store(1, Ordering::Relaxed);
    let (status, waited) = with_write_stall_limit(SHORT, || {
        drive(true, true, ctx, st.clone(), hold, move |c| {
            c.write_all(&h2_request_head(&[], false)).unwrap();
            ready.recv_timeout(WAIT).expect("the upstream is ready");
            let start = Instant::now();
            // チャネルの容量より多い断片（クライアントのウィンドウには収まる）
            let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
            let mut data = Vec::new();
            for _ in 0..64 {
                enc.encode_data_into(&mut data, 1, PART, false);
            }
            c.write_all(&data).unwrap();
            (h2_response(c).remove(0), start.elapsed())
        })
    });
    assert_eq!(status, (":status".to_string(), "504".to_string()));
    assert!(waited >= SHORT, "gave up after {waited:?}");
    assert_eq!(st.consecutive_5xx.load(Ordering::Relaxed), NOT_COUNTED);
}

/// 要求のヘッダが届いたら、`order` で最初に受けたものだけが 503 を返し、2 つ目からは黙る上流
fn failing_first(
    up_h2: bool,
    order: Arc<std::sync::atomic::AtomicUsize>,
    hold: Receiver<()>,
) -> SocketAddr {
    use crate::http2::{frame::FrameEncoder, hpack::HpackEncoder, settings::defaults};
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        let whole = |got: &[u8]| {
            if up_h2 {
                h2_frames(got).iter().any(|f| f.0 == 1)
            } else {
                got.ends_with(b"\r\n\r\n")
            }
        };
        while !whole(&got) {
            match s.read(&mut buf) {
                Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                _ => return,
            }
        }
        if order.fetch_add(1, Ordering::Relaxed) == 0 {
            let mut out = Vec::new();
            if up_h2 {
                let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
                let head: [(&[u8], &[u8], bool); 1] = [(b":status", b"503", false)];
                let block = HpackEncoder::new(4096).encode(&head).unwrap();
                out.extend_from_slice(&enc.encode_settings(&[], false));
                enc.encode_headers_into(&mut out, 1, &block, true, true, None);
            } else {
                out.extend_from_slice(b"HTTP/1.1 503 Service Unavailable\r\n");
                out.extend_from_slice(b"content-length: 0\r\nconnection: close\r\n\r\n");
            }
            s.write_all(&out).unwrap();
        }
        let _ = hold.recv();
    });
    addr
}

/// B-777: 応答の窓も全体の上限も、再試行をまたいで 1 つ。1 つ目の上流が 503 を返し、2 つ目が黙ったら、残りだけで切れた 2 つ目の
/// 失敗には数えない（1 つ目の 503 は数える）。HTTP/2 → HTTP/1.1 は再試行しない
#[test]
fn b777_a_retry_that_inherits_a_limit_is_not_counted() {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    for (down_h2, up_h2) in [(false, false), (false, true), (true, true)] {
        for (response, stream) in [(Some(SHORT), None), (None, Some(SHORT))] {
            // 1 つ目の応答が期限の中で届くことに頼るので、機械が止まったときだけやり直す
            crate::test_timing::retry_on_stall(SHORT / 2, || {
                let what = format!("down_h2 {down_h2}, up_h2 {up_h2}, response {response:?}");
                let order = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (addrs, holds): (Vec<_>, Vec<_>) = (0..2)
                    .map(|_| {
                        let (hold, hold_rx) = std::sync::mpsc::channel();
                        (failing_first(up_h2, order.clone(), hold_rx), hold)
                    })
                    .unzip();
                let retry = Arc::new(RetryPolicy {
                    num_retries: 1,
                    per_try_timeout: None,
                    on_5xx: true,
                    on_gateway_error: false,
                    on_connect_failure: false,
                    on_reset: false,
                    on_refused_stream: false,
                    on_reset_before_request: false,
                    on_retriable_status: false,
                    retriable_status_codes: Vec::new(),
                    grpc_codes: Vec::new(),
                });
                let timeout = RouteTimeout::new(response, stream);
                let (ctx, states) = mesh_of(&addrs, proto_of(up_h2), timeout, Some(retry));
                for st in &states {
                    st.consecutive_5xx.store(1, Ordering::Relaxed);
                }
                let (status, _) = drive(down_h2, up_h2, ctx, states[0].clone(), holds, move |c| {
                    upload(c, down_h2, Body::None)
                });
                let mut failures: Vec<_> = states
                    .iter()
                    .map(|st| st.consecutive_5xx.load(Ordering::Relaxed))
                    .collect();
                failures.sort_unstable();
                assert_eq!(order.load(Ordering::Relaxed), 2, "{what}: attempts");
                let want = (504, vec![NOT_COUNTED, COUNTED]);
                assert_eq!((status, failures), want, "{what}");
            });
        }
    }
}

/// B-777: gRPC の要求の期限切れは、Trailers-Only の `grpc-status: 4`（DEADLINE_EXCEEDED）で返す（応答の窓・全体の上限）
#[test]
fn b777_grpc_deadline_is_deadline_exceeded() {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    for up_h2 in [false, true] {
        for (response, stream) in [(Some(SHORT), None), (None, Some(SHORT))] {
            let (hold, hold_rx) = std::sync::mpsc::channel();
            let addr = answering(up_h2, false, hold_rx);
            let timeout = RouteTimeout::new(response, stream);
            let (ctx, st) = mesh(addr, proto_of(up_h2), timeout);
            let fields = drive(true, up_h2, ctx, st, hold, |c| {
                let kind: &[u8] = b"application/grpc";
                let head = h2_request_head(&[(b"content-type", kind, false)], true);
                c.write_all(&head).unwrap();
                h2_response(c)
            });
            let field = |name: &str| fields.iter().find(|f| f.0 == name).map(|f| f.1.as_str());
            let what = format!("up_h2 {up_h2}, response {response:?}, stream {stream:?}");
            assert_eq!(field(":status"), Some("200"), "{what}: {fields:?}");
            assert_eq!(field("grpc-status"), Some("4"), "{what}: {fields:?}");
        }
    }
}

// ここから B-778: 要求の本文の途中で、上流が早い応答（413・401）を返して読むのをやめる

/// 上流の早い応答の本文
const REFUSED: &[u8] = b"refused-by-upstream";
/// 上流が閉じたと知らせる前に送る埋め草（上流が読まない分が残る大きさ。HTTP/2 のストリームのウィンドウには収まる）
const FILLER: usize = 32 * 1024;
/// 上流が閉じたと知らせた後に送る残り
const REST: usize = 8 * 1024 * 1024;

/// [`Early::Linger`] の上流が、応答の後に読み捨てる量と、閉じるまでの時間
const LINGER_READ: usize = 64 * 1024;
const LINGER: Duration = Duration::from_millis(200);
/// [`Early::Linger`] で、上流が閉じる前にクライアントが送る量
const LINGER_SEND: usize = 2 * LINGER_READ;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Early {
    /// HTTP/1.1: 応答を書いて、未読のデータを残したまま `close`（RST になる）
    Close,
    /// HTTP/1.1: 応答を書いて `shutdown(Write)` し、読み捨ててから閉じる
    Drain,
    /// HTTP/1.1: 応答を書いてしばらく読み捨て（[`LINGER_READ`] と [`LINGER`]）、未読を残して `close`（nginx・Apache の形）
    Linger,
    /// HTTP/1.1: 何も書かずに、未読のデータを残したまま `close`
    Silent,
    /// HTTP/2: 応答 + RST_STREAM(NO_ERROR)。接続は開けたまま読み続ける
    Reset,
    /// HTTP/2: 応答 + GOAWAY を書いて、未読のデータを残したまま `close`
    GoawayClose,
    /// HTTP/2: 応答 + GOAWAY を書いて `shutdown(Write)` し、読み捨ててから閉じる
    GoawayDrain,
}

/// 早い応答を返す上流。`read_body` なら本文の [`PART`] まで読み、そうでなければ要求のヘッダまでだけ読む。応答を書き終えて
/// （`close` の形は閉じ終えて。[`Early::Linger`] は書き終えた時と閉じ終えた時の 2 回）から `closed` に知らせる。`second` なら、
/// 閉じた後に 2 本目の接続を受けて、要求に 200 を返す
fn refusing(
    early: Early,
    status: &'static str,
    read_body: bool,
    closed: Sender<()>,
    second: bool,
    hold: Receiver<()>,
) -> SocketAddr {
    use crate::http2::{frame::FrameEncoder, hpack::HpackEncoder, settings::defaults};
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        // Nagle があると、小さい書き込みの直後の応答が送信の列に留まり、未読を残した `close` の RST で捨てられる（届かない）
        s.set_nodelay(true).unwrap();
        let h2 = matches!(
            early,
            Early::Reset | Early::GoawayClose | Early::GoawayDrain
        );
        let mut out = Vec::new();
        if h2 {
            let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
            s.write_all(&enc.encode_settings(&[], false)).unwrap();
            let mut preface = [0u8; 24];
            if s.read_exact(&mut preface).is_err() {
                return;
            }
            loop {
                let Some((kind, flags, payload)) = read_frame(&mut s) else {
                    return;
                };
                if kind == 4 && flags & 1 == 0 {
                    s.write_all(&enc.encode_settings_ack()).unwrap();
                }
                let done = if read_body {
                    kind == 0 && memchr::memmem::find(&payload, PART).is_some()
                } else {
                    kind == 1
                };
                if done {
                    break;
                }
            }
            let head: [(&[u8], &[u8], bool); 1] = [(b":status", status.as_bytes(), false)];
            let block = HpackEncoder::new(4096).encode(&head).unwrap();
            enc.encode_headers_into(&mut out, 1, &block, false, true, None);
            enc.encode_data_into(&mut out, 1, REFUSED, true);
            if early == Early::Reset {
                out.extend_from_slice(&enc.encode_rst_stream(1, 0));
            } else {
                out.extend_from_slice(&enc.encode_goaway(1, 0, &[]));
            }
        } else {
            let mut got = Vec::new();
            let mark: &[u8] = if read_body { PART } else { b"\r\n\r\n" };
            let mut byte = [0u8; 1];
            while !got.ends_with(mark) {
                match s.read(&mut byte) {
                    Ok(1) => got.push(byte[0]),
                    _ => return,
                }
            }
            // [`Early::Linger`] はキープアライブの応答（メッシュがプールへ戻さないことを見る）
            let close = if early == Early::Linger {
                ""
            } else {
                "connection: close\r\n"
            };
            out = format!(
                "HTTP/1.1 {status} Refused\r\ncontent-length: {}\r\n{close}\r\n",
                REFUSED.len()
            )
            .into_bytes();
            out.extend_from_slice(REFUSED);
        }
        if early == Early::Silent {
            out.clear();
        }
        if early == Early::Linger {
            s.write_all(&out).unwrap();
            let _ = closed.send(());
            let mut buf = vec![0u8; LINGER_READ];
            let _ = s.read_exact(&mut buf);
            // 理由付き allow: 試験の上流のスレッドで、閉じる前に待つ（データプレーンの外）
            #[allow(clippy::disallowed_methods)]
            std::thread::sleep(LINGER);
            let _ = s.peek(&mut [0u8; 1]);
            drop(s);
            let _ = closed.send(());
            if second {
                let (mut s, _) = l.accept().unwrap();
                s.set_read_timeout(Some(WAIT)).unwrap();
                let mut got = Vec::new();
                let mut b = [0u8; 4096];
                while !got.ends_with(b"\r\n\r\n") {
                    match s.read(&mut b) {
                        Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                        _ => return,
                    }
                }
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
            let _ = hold.recv();
            return;
        }
        if matches!(early, Early::Close | Early::GoawayClose | Early::Silent) {
            // 未読のデータが在る所で閉じる（RST になる）
            let _ = s.peek(&mut [0u8; 1]);
            s.write_all(&out).unwrap();
            drop(s);
            let _ = closed.send(());
            let _ = hold.recv();
            return;
        }
        s.write_all(&out).unwrap();
        if early != Early::Reset {
            let _ = s.shutdown(Shutdown::Write);
        }
        let _ = closed.send(());
        // メッシュが閉じるか、試験が `hold` を捨てるまで読み捨てる
        s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if matches!(
                        hold.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Disconnected)
                    ) {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    addr
}

/// フレーム 1 つ（種類・フラグ・中身）
fn read_frame(s: &mut TcpStream) -> Option<(u8, u8, Vec<u8>)> {
    let mut h = [0u8; 9];
    s.read_exact(&mut h).ok()?;
    let mut payload = vec![0u8; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
    s.read_exact(&mut payload).ok()?;
    Some((h[3], h[4], payload))
}

/// クライアントが受けた応答（無ければステータス 0）・本文が上流のものか・下流が後始末されたか（HTTP/1.1 は `connection:
/// close` の応答 1 つの後に閉じる、HTTP/2 は応答の後に RST_STREAM(NO_ERROR)。後始末を見ない形では真）
type Got = (u16, bool, bool);

/// HTTP/1.1 のクライアント: 本文の始まりを送り、上流が応答した知らせの後に残りを別のスレッドで送りながら応答を読む
fn refused_h1(c: &mut TcpStream, declared: bool, early: Early, closed: Receiver<()>) -> Got {
    let total = PART.len() + FILLER + REST;
    let frame = |data: &[u8]| {
        if declared {
            data.to_vec()
        } else {
            let mut b = format!("{:x}\r\n", data.len()).into_bytes();
            b.extend_from_slice(data);
            b.extend_from_slice(b"\r\n");
            b
        }
    };
    let length = if declared {
        format!("content-length: {total}")
    } else {
        "transfer-encoding: chunked".to_string()
    };
    let mut first = format!("POST / HTTP/1.1\r\nhost: svc\r\n{length}\r\n\r\n").into_bytes();
    first.extend(frame(PART));
    first.extend(frame(&vec![b'f'; FILLER]));
    let linger = early == Early::Linger;
    let middle = linger.then(|| frame(&vec![b'm'; LINGER_SEND]));
    let mut rest = frame(&vec![b'r'; REST - if linger { LINGER_SEND } else { 0 }]);
    if !declared {
        rest.extend_from_slice(b"0\r\n\r\n");
    }
    c.set_read_timeout(Some(WAIT)).unwrap();
    c.set_write_timeout(Some(WAIT)).unwrap();
    c.write_all(&first).unwrap();
    closed.recv_timeout(WAIT).expect("the upstream answers");
    if let Some(middle) = middle {
        c.write_all(&middle).unwrap();
        closed.recv_timeout(WAIT).expect("the upstream closes");
    }
    let mut w = c.try_clone().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = w.write_all(&rest);
    });
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while memchr::memmem::find(&got, REFUSED).is_none() {
        match c.read(&mut buf) {
            Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    // 送りが失敗した形（読み捨てる形でない）は、応答の後にメッシュが閉じる
    let mut ended = early == Early::Drain;
    if !ended {
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        loop {
            match c.read(&mut buf) {
                Ok(0) => ended = true,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) => ended = e.kind() != std::io::ErrorKind::WouldBlock,
            }
            if ended || got.len() > 64 * 1024 {
                break;
            }
        }
        let responses = memchr::memmem::find_iter(&got, b"HTTP/1.1 ").count();
        let close = memchr::memmem::find(&got, b"connection: close").is_some();
        ended &= responses == 1 && close;
    }
    let _ = c.shutdown(Shutdown::Both);
    writer.join().unwrap();
    let status = got
        .get(9..12)
        .and_then(|s| std::str::from_utf8(s).ok()?.parse().ok())
        .unwrap_or(0);
    (status, memchr::memmem::find(&got, REFUSED).is_some(), ended)
}

/// HTTP/2 のクライアント: [`refused_h1`] と同じ。流量制御のウィンドウを守って送る
fn refused_h2(
    c: &mut TcpStream,
    declared: bool,
    early: Early,
    closed: Receiver<()>,
    mut second: bool,
) -> Got {
    use crate::http2::{
        frame::FrameEncoder, hpack::HpackDecoder, hpack::HpackEncoder, settings::defaults,
    };
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let total = (PART.len() + FILLER + REST).to_string();
    let length: [(&[u8], &[u8], bool); 1] = [(b"content-length", total.as_bytes(), false)];
    let mut first = h2_request_head(if declared { &length } else { &[] }, false);
    enc.encode_data_into(&mut first, 1, PART, false);
    for chunk in vec![b'f'; FILLER].chunks(16 * 1024) {
        enc.encode_data_into(&mut first, 1, chunk, false);
    }
    c.set_write_timeout(Some(WAIT)).unwrap();
    c.write_all(&first).unwrap();
    closed.recv_timeout(WAIT).expect("the upstream answers");
    c.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
    let mut left = REST;
    // [`Early::Linger`] は、上流が閉じるまで [`LINGER_SEND`] だけ送る
    let mut held = if early == Early::Linger {
        REST - LINGER_SEND
    } else {
        0
    };
    // 応答の後の RST_STREAM(NO_ERROR) と、2 本目のストリームの応答
    let (mut answered, mut reset, mut other) = (false, early == Early::Drain, !second);
    let sent = (PART.len() + FILLER) as i64;
    let (mut conn, mut stream, mut initial) = (65535 - sent, 65535 - sent, 65535i64);
    let chunk = vec![b'r'; 16 * 1024];
    let mut got = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let (mut status, mut body) = (0u16, Vec::new());
    let until = Instant::now() + WAIT / 2;
    'io: while Instant::now() < until {
        if held > 0 && closed.try_recv().is_ok() {
            held = 0;
        }
        let n = ((left - held) as i64)
            .min(conn)
            .min(stream)
            .min(chunk.len() as i64);
        if n > 0 && !answered {
            let n = n as usize;
            left -= n;
            conn -= n as i64;
            stream -= n as i64;
            let mut data = Vec::new();
            enc.encode_data_into(&mut data, 1, &chunk[..n], left == 0);
            if c.write_all(&data).is_err() {
                // 相手が閉じても、届いている応答は読む
                left = 0;
                held = 0;
            }
        }
        match c.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
        while got.len() >= 9 {
            let len = u32::from_be_bytes([0, got[0], got[1], got[2]]) as usize;
            if got.len() < 9 + len {
                break;
            }
            let f: Vec<u8> = got.drain(..9 + len).collect();
            let (kind, flags, p) = (f[3], f[4], &f[9..]);
            let id = u32::from_be_bytes([f[5], f[6], f[7], f[8]]);
            match kind {
                0 if id == 1 => {
                    body.extend_from_slice(p);
                    answered |= flags & 1 != 0;
                }
                1 if id == 3 => other = true,
                1 => {
                    let fields = HpackDecoder::new(4096).decode(p).unwrap();
                    let s = fields.iter().find(|f| f.name.as_ref() == b":status");
                    status = std::str::from_utf8(&s.expect("a status").value)
                        .unwrap()
                        .parse()
                        .unwrap();
                    answered |= flags & 1 != 0;
                }
                3 if id == 1 => {
                    reset |= p == [0, 0, 0, 0];
                    if !reset || !answered {
                        break 'io;
                    }
                }
                4 if flags & 1 == 0 => {
                    for s in p.chunks(6).filter(|s| s.len() == 6) {
                        if u16::from_be_bytes([s[0], s[1]]) == 4 {
                            let v = i64::from(u32::from_be_bytes([s[2], s[3], s[4], s[5]]));
                            stream += v - initial;
                            initial = v;
                        }
                    }
                    let _ = c.write_all(&enc.encode_settings_ack());
                }
                7 => {}
                8 => {
                    let v = i64::from(u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x7fff_ffff);
                    if id == 0 {
                        conn += v;
                    } else {
                        stream += v;
                    }
                }
                _ => {}
            }
            if answered && reset {
                if other {
                    break 'io;
                }
                if second {
                    second = false;
                    let fields: [(&[u8], &[u8], bool); 4] = [
                        (b":method", b"GET", false),
                        (b":scheme", b"http", false),
                        (b":path", b"/", false),
                        (b":authority", b"svc", false),
                    ];
                    let block = HpackEncoder::new(4096).encode(&fields).unwrap();
                    let mut out = Vec::new();
                    enc.encode_headers_into(&mut out, 3, &block, true, true, None);
                    c.write_all(&out).unwrap();
                }
            }
        }
        if answered && early == Early::Drain && other {
            break;
        }
    }
    (status, body == REFUSED, reset && other)
}

/// 1 つの要求を通して、（クライアントが受けたもの, 続けての失敗の数）を返す
fn refused(
    (down_h2, up_h2): (bool, bool),
    early: Early,
    status: &'static str,
    read_body: bool,
    declared: bool,
    second: bool,
) -> (Got, usize) {
    let (closed_tx, closed) = std::sync::mpsc::channel();
    let (hold, hold_rx) = std::sync::mpsc::channel();
    let addr = refusing(early, status, read_body, closed_tx, second, hold_rx);
    let (ctx, st) = mesh(addr, proto_of(up_h2), None);
    st.consecutive_5xx.store(1, Ordering::Relaxed);
    let got = drive(down_h2, up_h2, ctx, st.clone(), hold, move |c| {
        if down_h2 {
            refused_h2(c, declared, early, closed, second)
        } else {
            refused_h1(c, declared, early, closed)
        }
    });
    (got, st.consecutive_5xx.load(Ordering::Relaxed))
}

/// 1 つの組の全部の形を通し、結果を 1 つの表にしてから確かめる: クライアントに上流の応答が届き、上流の成功に数え、下流を
/// 後始末する
fn check_refused(down_h2: bool, up_h2: bool, status: &'static str, read_body: bool) {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    let forms: &[Early] = if up_h2 {
        &[Early::Reset, Early::GoawayClose, Early::GoawayDrain]
    } else {
        &[Early::Close, Early::Drain, Early::Linger]
    };
    let want: u16 = status.parse().unwrap();
    let mut table = String::new();
    let mut bad = 0;
    for &early in forms {
        for declared in [true, false] {
            let (got, failures) =
                refused((down_h2, up_h2), early, status, read_body, declared, false);
            // 送りが失敗した上流の接続はプールへ戻さない
            let pooled = super::upstream::h1_pooled();
            let ok = got == (want, true, true) && failures == SUCCESS && pooled == 0;
            bad += usize::from(!ok);
            let line = format!(
                "B778 down_h2 {down_h2} up_h2 {up_h2} {status} {early:?} declared {declared}: \
                 status {} upstream_body {} cleanup {} failures {failures} pooled {pooled} {}\n",
                got.0,
                got.1,
                got.2,
                if ok { "ok" } else { "NG" }
            );
            eprint!("{line}");
            table.push_str(&line);
        }
    }
    assert_eq!(bad, 0, "\n{table}");
}

/// 応答を書かずに閉じる上流は、今までどおり 503・失敗
#[test]
fn b778_close_without_a_response_is_still_a_failure() {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    for down_h2 in [false, true] {
        let (got, failures) = refused((down_h2, false), Early::Silent, "413", true, true, false);
        assert_eq!(
            (got.0, got.1, failures),
            (503, false, COUNTED),
            "down_h2 {down_h2}"
        );
    }
}

/// HTTP/2 の下流: 早い応答の後のストリームのリセットで、同じ接続のほかのストリームは切れない
#[test]
fn b778_h2_connection_survives_the_early_response() {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    let got = refused((true, false), Early::Linger, "413", true, true, true);
    assert_eq!(got, ((413, true, true), SUCCESS));
}

#[test]
fn b778_early_413_h1_to_h1() {
    check_refused(false, false, "413", true);
}

#[test]
fn b778_early_413_h1_to_h2() {
    check_refused(false, true, "413", true);
}

#[test]
fn b778_early_413_h2_to_h1() {
    check_refused(true, false, "413", true);
}

#[test]
fn b778_early_413_h2_to_h2() {
    check_refused(true, true, "413", true);
}

/// 401: 本文を 1 バイトも読まずに断る
#[test]
fn b778_early_401_h1_to_h1() {
    check_refused(false, false, "401", false);
}

#[test]
fn b778_early_401_h1_to_h2() {
    check_refused(false, true, "401", false);
}

#[test]
fn b778_early_401_h2_to_h1() {
    check_refused(true, false, "401", false);
}

#[test]
fn b778_early_401_h2_to_h2() {
    check_refused(true, true, "401", false);
}

/// 早い 503 を返す 1 本目の後は、200 を返し続ける上流（どちらもキープアライブ）
fn refusing_once() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for (i, s) in l.incoming().take(2).enumerate() {
            let mut s = s.unwrap();
            std::thread::spawn(move || {
                s.set_read_timeout(Some(WAIT)).unwrap();
                let status = if i == 0 { "503 Unavailable" } else { "200 OK" };
                let reply = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
                let mut got = Vec::new();
                let mut b = [0u8; 4096];
                loop {
                    match s.read(&mut b) {
                        Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                        _ => return,
                    }
                    if got.ends_with(b"\r\n\r\n") {
                        got.clear();
                        if s.write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    addr
}

/// 早い 5xx を `retry_on` でやり直して成功した要求は、普通の成功と同じ（下流の接続を保ち、上流の接続をプールへ戻す）
#[test]
fn b778_retry_after_an_early_response_is_an_ordinary_success() {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    let retry = Arc::new(RetryPolicy {
        num_retries: 1,
        per_try_timeout: None,
        on_5xx: true,
        on_gateway_error: false,
        on_connect_failure: false,
        on_reset: false,
        on_refused_stream: false,
        on_reset_before_request: false,
        on_retriable_status: false,
        retriable_status_codes: Vec::new(),
        grpc_codes: Vec::new(),
    });
    let addr = refusing_once();
    let (ctx, mut states) = mesh_of(&[addr], UpstreamProto::Http1, None, Some(retry));
    super::http1::TEST_FAIL_SEND.set(true);
    let got = drive(false, false, ctx, states.remove(0), (), |c| {
        c.set_read_timeout(Some(WAIT)).unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n").unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        while !got.ends_with(b"\r\n\r\n") {
            let n = c.read(&mut buf).expect("a response");
            assert_ne!(n, 0, "closed without a response: {got:?}");
            got.extend_from_slice(&buf[..n]);
        }
        String::from_utf8(got).unwrap()
    });
    assert!(
        !super::http1::TEST_FAIL_SEND.get(),
        "the send was not failed"
    );
    assert!(got.starts_with("HTTP/1.1 200"), "{got}");
    assert!(!got.contains("connection: close"), "{got}");
    assert_eq!(super::upstream::h1_pooled(), 1, "pooled");
}

/// 早い応答の後、メッシュは送信の側を先に閉じる: EOF まで読むクライアントは、読み捨ての上限（1 秒）を待たされない
#[test]
fn b778_early_response_is_followed_by_eof_at_once() {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    // 読み捨ての上限（1 秒）より十分に短い。機械が止まったときだけやり直す
    crate::test_timing::retry_on_stall(Duration::from_millis(300), || {
        let (closed_tx, closed) = std::sync::mpsc::channel();
        let (hold, hold_rx) = std::sync::mpsc::channel();
        let addr = refusing(Early::Linger, "413", true, closed_tx, false, hold_rx);
        let (ctx, st) = mesh(addr, UpstreamProto::Http1, None);
        let (got, waited) = drive(false, false, ctx, st, hold, move |c| {
            c.set_read_timeout(Some(WAIT)).unwrap();
            let length = PART.len() + LINGER_SEND + REST;
            let mut first =
                format!("POST / HTTP/1.1\r\nhost: svc\r\ncontent-length: {length}\r\n\r\n")
                    .into_bytes();
            first.extend_from_slice(PART);
            c.write_all(&first).unwrap();
            closed.recv_timeout(WAIT).expect("the upstream answers");
            c.write_all(&vec![b'm'; LINGER_SEND]).unwrap();
            closed.recv_timeout(WAIT).expect("the upstream closes");
            let start = Instant::now();
            // 本文の続きを少し送り（上流への書き込みが失敗する）、送信の側は開けたまま EOF まで読む
            c.write_all(&vec![b'r'; LINGER_SEND]).unwrap();
            let mut got = Vec::new();
            c.read_to_end(&mut got).expect("the response and EOF");
            (got, start.elapsed())
        });
        let text = String::from_utf8_lossy(&got);
        assert!(text.starts_with("HTTP/1.1 413"), "{text}");
        assert!(got.ends_with(REFUSED), "{text}");
        assert!(waited < Duration::from_millis(600), "EOF after {waited:?}");
    });
}

/// 要求のヘッダが届いたら、`writes` を順に（間を 50 ms 空けて）書き、接続を開けておく上流
fn interim_then_final(writes: Vec<Vec<u8>>, hold: Receiver<()>) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        s.set_nodelay(true).unwrap();
        let mut got = Vec::new();
        let mut byte = [0u8; 1];
        while !got.ends_with(b"\r\n\r\n") {
            match s.read(&mut byte) {
                Ok(1) => got.push(byte[0]),
                _ => return,
            }
        }
        for (i, w) in writes.iter().enumerate() {
            if i > 0 {
                // 理由付き allow: 試験の上流のスレッドで、読みを分けるために待つ（データプレーンの外）
                #[allow(clippy::disallowed_methods)]
                std::thread::sleep(Duration::from_millis(50));
            }
            if s.write_all(w).is_err() {
                break;
            }
        }
        let _ = hold.recv();
    });
    addr
}

/// ストリーム 1 の応答を END_STREAM まで読む（ステータス, 本文, END_STREAM を見たか）。5 秒届かなければそこまでを返す
fn h2_whole_response(c: &mut TcpStream) -> (String, String, bool) {
    use crate::http2::hpack::HpackDecoder;
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    let (mut status, mut body) = (String::new(), Vec::new());
    let mut decoder = HpackDecoder::new(4096);
    let mut ended = false;
    'io: while !ended {
        match c.read(&mut buf) {
            Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
            _ => break,
        }
        while got.len() >= 9 {
            let len = u32::from_be_bytes([0, got[0], got[1], got[2]]) as usize;
            if got.len() < 9 + len {
                break;
            }
            let f: Vec<u8> = got.drain(..9 + len).collect();
            match f[3] {
                0 => body.extend_from_slice(&f[9..]),
                1 => {
                    for h in decoder.decode(&f[9..]).unwrap() {
                        if h.name.as_ref() == b":status" {
                            status = String::from_utf8_lossy(&h.value).into_owned();
                        }
                    }
                }
                3 => break 'io,
                _ => continue,
            }
            if f[3] <= 1 && f[4] & 1 != 0 {
                ended = true;
                break 'io;
            }
        }
    }
    (status, String::from_utf8_lossy(&body).into_owned(), ended)
}

/// HTTP/1.1 の下流の応答を読む（ステータス, 本文, `content-length` の分まで届いたか）。5 秒届かなければそこまでを返す
fn h1_whole_response(c: &mut TcpStream) -> (String, String, bool) {
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(i) = memchr::memmem::find(&got, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&got[..i]).to_ascii_lowercase();
            let status = head.split(' ').nth(1).unwrap_or_default().to_string();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok());
            if len.is_some_and(|n| got.len() >= i + 4 + n) {
                let body = String::from_utf8_lossy(&got[i + 4..]).into_owned();
                return (status, body, true);
            }
        }
        match c.read(&mut buf) {
            Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    let text = String::from_utf8_lossy(&got).into_owned();
    let status = text.split(' ').nth(1).unwrap_or_default().to_string();
    (status, text, false)
}

/// HTTP/2 の下流 → HTTP/1.1 の上流で `writes` を返させ、クライアントが `want`（ステータス, 本文）を END_STREAM 付きで受け、
/// 上流の成功に数えることを確かめる。`pooled` は上流の接続がプールへ戻る本数
fn check_interim(writes: Vec<Vec<u8>>, want: (&'static str, Option<&'static str>), pooled: usize) {
    check_interim_on(true, writes, want, pooled)
}

/// [`check_interim`] の、下流の版を選ぶもの（HTTP/1.1 の下流は、本文を `content-length` の分まで受ける）
fn check_interim_on(
    down_h2: bool,
    writes: Vec<Vec<u8>>,
    want: (&'static str, Option<&'static str>),
    pooled: usize,
) {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        return;
    }
    let (hold, hold_rx) = std::sync::mpsc::channel::<()>();
    let addr = interim_then_final(writes, hold_rx);
    let (ctx, st) = mesh(addr, UpstreamProto::Http1, None);
    st.consecutive_5xx.store(1, Ordering::Relaxed);
    drive(down_h2, false, ctx, st.clone(), hold, move |c| {
        let (status, body, ended) = if down_h2 {
            c.write_all(&h2_request_head(&[], true)).unwrap();
            h2_whole_response(c)
        } else {
            c.write_all(b"POST / HTTP/1.1\r\nhost: svc\r\ncontent-length: 0\r\n\r\n")
                .unwrap();
            h1_whole_response(c)
        };
        assert_eq!(
            (status.as_str(), ended),
            (want.0, true),
            "body: {:?}",
            body.chars().take(200).collect::<String>()
        );
        if let Some(b) = want.1 {
            assert_eq!(body, b);
        }
    });
    assert_eq!(super::upstream::h1_pooled(), pooled, "pooled");
    // 2xx は成功（続けての失敗を 0 に戻す）。1xx の洪水の 502 は、大きすぎるヘッダと同じ上流の失敗
    let failures = st.consecutive_5xx.load(Ordering::Relaxed);
    let expected = if want.0 == "200" { SUCCESS } else { COUNTED };
    assert_eq!(failures, expected);
}

const EARLY_HINTS: &[u8] = b"HTTP/1.1 103 Early Hints\r\nlink: </a.css>; rel=preload\r\n\r\n";
const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
const FINAL: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello";

#[test]
fn b872_interim_and_final_in_one_read() {
    check_interim(
        vec![[EARLY_HINTS, FINAL].concat()],
        ("200", Some("hello")),
        1,
    );
}

#[test]
fn b872_early_hints_then_final() {
    check_interim(
        vec![EARLY_HINTS.to_vec(), FINAL.to_vec()],
        ("200", Some("hello")),
        1,
    );
}

#[test]
fn b872_continue_then_final() {
    check_interim(
        vec![CONTINUE.to_vec(), FINAL.to_vec()],
        ("200", Some("hello")),
        1,
    );
}

#[test]
fn b872_two_interim_responses() {
    // 2 つ目の 1xx と最終の応答の先頭が同じ読みで届き、残りは次の読みになる
    let (a, b) = FINAL.split_at(20);
    check_interim(
        vec![CONTINUE.to_vec(), [EARLY_HINTS, a].concat(), b.to_vec()],
        ("200", Some("hello")),
        1,
    );
}

/// 終わらない 1xx は、ヘッダの大きさの上限で 502 にする
#[test]
fn b872_endless_interim_responses_are_bounded() {
    let flood = CONTINUE.repeat(super::http1::MAX_HEAD_BYTES / CONTINUE.len() + 100);
    check_interim(vec![flood], ("502", None), 0);
}

/// HTTP/2 の下流からは upgrade を求められない（RFC 9113 8.6）。上流の 101 は上流の誤りとして 502（B-876）
#[test]
fn b876_unsolicited_101_is_not_relayed_to_h2() {
    let switching: &[u8] =
        b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: upgrade\r\n\r\n";
    check_interim(vec![switching.to_vec()], ("502", None), 0);
}

/// HTTP/1.1 の下流: 100・103 の後の最終の応答は今までどおり届く（B-877）
#[test]
fn b877_interim_then_final() {
    check_interim_on(
        false,
        vec![CONTINUE.to_vec(), [EARLY_HINTS, FINAL].concat()],
        ("200", Some("hello")),
        1,
    );
}

/// HTTP/1.1 の下流: 終わらない 1xx は、ヘッダの大きさの上限で 502 にする（B-877）
#[test]
fn b877_endless_interim_responses_are_bounded() {
    let flood = CONTINUE.repeat(super::http1::MAX_HEAD_BYTES / CONTINUE.len() + 100);
    check_interim_on(false, vec![flood], ("502", None), 0);
}

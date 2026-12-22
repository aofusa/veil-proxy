//! 転送の経路（HTTP/1.1・HTTP/2 の下流 × HTTP/1.1・HTTP/2 の上流）が、要求の本文の途中の終わりを外れ値検出へどう渡すかの
//! 試験（B-755）。実際のソケットで、クライアントが切ったのか、上流が切ったのかを作り分ける。

use super::l7::ConnCtx;
use super::model::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd as _, IntoRawFd};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

/// 要求の本文の最初の断片（上流はこれが届くまで読む）
const PART: &[u8] = b"BODY-PART";
/// 宣言する本文の長さ（送り切らない）
const DECLARED: &[u8] = b"1000000";
const WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// クライアントが本文の途中で切る（HTTP/1.1 は送信側だけを閉じる、HTTP/2 はストリームをリセットする）
    Client,
    /// 上流が本文の途中で接続をリセットする
    Upstream,
    /// クライアントが本文の続きを送らないまま、ルートの期限が過ぎる
    ClientStalls,
}

/// 1 つの上流へ転送するメッシュ（Linkerd の形の外れ値検出。失敗 3 回・罰 30〜120 秒・ゆらぎ無し）
fn mesh(
    upstream: SocketAddr,
    proto: UpstreamProto,
    timeout: Option<Duration>,
) -> (Arc<ConnCtx>, Arc<EndpointState>) {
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
    let endpoint = MeshEndpoint::new(upstream);
    let state = endpoint.state.clone();
    slot.endpoints
        .store(Arc::new(EndpointSet::new(vec![endpoint])));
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
            action: RouteAction::Forward(Arc::new(ForwardAction {
                target: ClusterTarget::Single(slot),
                timeout,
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
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
            operation: Bytes::new(),
            fault: None,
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
        server_name: Bytes::new(),
        xfcc: XfccMode::Sanitize,
        xfcc_subject: false,
        xfcc_uri: false,
        xfcc_dns: false,
        generate_request_id: false,
        use_remote_address: false,
        xff_num_trusted_hops: 0,
        path_normalization: Default::default(),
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
    (ctx, state)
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

/// HTTP/2 のクライアント: [`h1_client`] と同じ。応答のヘッダが無ければ 0。接続を閉じるのは呼び手（切断もクライアントの側の
/// 終わりなので、混ぜない）。上流向けの多重化（`H2Mux`）は `content-length` を送らないので、フレームを直接書く
fn h2_client(c: &mut TcpStream, end: End, declared: bool, seen: Receiver<()>) -> u16 {
    use crate::http2::frame::FrameEncoder;
    use crate::http2::hpack::{HpackDecoder, HpackEncoder};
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
    let timeout = (end == End::ClientStalls).then_some(Duration::from_millis(700));
    let (ctx, st) = mesh(addr, proto, timeout);
    if probe {
        // 1 回目の罰が明けた所（次の要求が探りを取る）
        st.ejections.store(1, Ordering::Relaxed);
        st.ejected_until_ms.store(2, Ordering::Relaxed);
    } else {
        st.consecutive_5xx.store(1, Ordering::Relaxed);
    }
    let (c, s) = pair();
    let state = st.clone();
    let status = crate::runtime::block_on(async move {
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
            let status = if down_h2 {
                h2_client(&mut c, end, declared, seen)
            } else {
                h1_client(&mut c, end, !declared, seen)
            };
            (c, status)
        });
        until("the client ends", || client.is_finished()).await;
        let (c, status) = client.join().unwrap();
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
        status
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
        (End::ClientStalls, false) => 408,
        (End::ClientStalls, true) => 504,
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
                check(down_h2, up_h2, end, probe, declared);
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

/// B-755: クライアントが本文の続きを送らないままルートの期限が過ぎても、上流の失敗に数えない
#[test]
fn b755_route_timeout_while_the_client_sends_the_body() {
    check_all(false, false, &[End::ClientStalls]);
    check_all(true, true, &[End::ClientStalls]);
}

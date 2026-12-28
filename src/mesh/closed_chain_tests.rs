//! B-1251: 続いている HTTP/2 の接続の受け口が、更新で消えた・鎖が閉じた・HTTP でなくなった時。取り消された設定（認可・ルート）で
//! 新しいストリームを処理せず、REFUSED_STREAM と GOAWAY で断り、処理中のストリームは終わりまで届ける

use super::l7::{AcceptedOn, ConnCtx, Relookup};
use super::model::*;
use super::route_condition_tests::no_runtime;
use super::state::{state, ListenerTable};
use super::testing::{h2_script, h2_script_with, mesh, socket_script, H2Event, Mesh, Opts, RawH2};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const PROTOCOL_ERROR: u32 = 0x1;
const STREAM_CLOSED: u32 = 0x5;
const REFUSED_STREAM: u32 = 0x7;

fn laddr() -> SocketAddr {
    "192.0.2.51:41251".parse().unwrap()
}

/// 受け口の表を、鎖が `action` の受け口 1 つの新しい版に替える（`None` は受け口が無い表）。戻り値は表の版
fn listener(action: Option<ChainAction>) -> u64 {
    let version = state().listeners.load().version + 1;
    let bound = action.map(|action| {
        Arc::new(MeshListener {
            name: "b1251".into(),
            addr: laddr(),
            use_original_dst: false,
            bind_to_port: true,
            direction: Direction::Inbound,
            chains: Vec::new(),
            default_chain: Some(Arc::new(FilterChain {
                name: "c".into(),
                m: ChainMatch::default(),
                tls: None,
                action,
                stats: false,
            })),
            tls_inspector: false,
            http_inspector: false,
            needs_sniff: false,
            internal: false,
            matcher: None,
        })
    });
    state().listeners.store(Arc::new(ListenerTable {
        bound: bound.into_iter().collect(),
        version,
        ..Default::default()
    }));
    version
}

/// HTTP の鎖の受け口が受けた接続の文脈
fn accepted(hcm: &Arc<HttpCm>) -> Arc<ConnCtx> {
    let table_version = listener(Some(ChainAction::Http(hcm.clone())));
    let chain = state().listeners.load().bound[0].default_chain.clone();
    Arc::new(ConnCtx {
        hcm: hcm.clone(),
        direction: Direction::Inbound,
        orig_dst: Some(laddr()),
        peer: SocketAddr::from(([127, 0, 0, 1], 1)),
        tls: false,
        peer_principal: None,
        peer_cert_hash: None,
        peer_dns: Vec::new(),
        sni: None,
        relookup: Some(Arc::new(Relookup {
            listener: AcceptedOn::Bound(laddr()),
            dst: laddr(),
            transport: TransportProto::RawBuffer,
            alpn: Vec::new(),
            chain: chain.expect("the chain just published"),
            client_cert: None,
        })),
        table_version,
        stats: false,
    })
}

pub(super) fn direct(status: u16) -> Mesh {
    mesh(Opts {
        direct: Some((status, b"")),
        ..Opts::default()
    })
}

/// HTTP でなくなる更新の種類
pub(super) fn not_http() -> [(&'static str, Option<ChainAction>); 3] {
    let tcp = TcpProxyCfg {
        stat_prefix: "t".into(),
        clusters: Vec::new(),
        total_weight: 0,
        idle_timeout: None,
        rbac: Vec::new(),
        access_logs: Vec::new(),
        tunnel: None,
    };
    [
        ("closed chain", Some(ChainAction::Close)),
        ("removed listener", None),
        ("TCP chain", Some(ChainAction::Tcp(Arc::new(tcp)))),
    ]
}

const BIG: usize = 1 << 20;

/// HTTP/1.1 の上流（要求ごとに接続を閉じる）。`/big` は `BIG` バイトの本文を返す。`/slow` は本文の半分を送り、合図が来たら残りを送る。`/up` は本文の終わりの
/// `fghij` を受けてから応える。ほかはすぐ応える
pub(super) fn upstream() -> (SocketAddr, mpsc::Sender<()>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Arc::new(Mutex::new(wait));
    std::thread::spawn(move || {
        while let Ok((mut s, _)) = l.accept() {
            let wait = wait.clone();
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                let mut buf = Vec::new();
                let mut until = |s: &mut std::net::TcpStream, what: &[u8]| {
                    while memchr::memmem::find(&buf, what).is_none() {
                        let mut b = [0u8; 4096];
                        match s.read(&mut b) {
                            Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                            _ => return Vec::new(),
                        }
                    }
                    buf.clone()
                };
                let head = until(&mut s, b"\r\n\r\n");
                let path = head.split(|&b| b == b' ').nth(1).unwrap_or_default();
                let mut reply = |body: &str| {
                    let _ = s.write_all(body.as_bytes());
                };
                let ok = "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: ";
                match path {
                    b"/slow" => {
                        reply(&format!("{ok}10\r\n\r\nhello"));
                        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
                        reply("world");
                    }
                    b"/up" => {
                        let got = until(&mut s, b"fghij");
                        let whole = memchr::memmem::find(&got, b"abcde").is_some();
                        let _ = s.write_all(
                            format!("{ok}5\r\n\r\n{}", if whole { "whole" } else { "torn!" })
                                .as_bytes(),
                        );
                    }
                    b"/big" => reply(&format!("{ok}{BIG}\r\n\r\n{}", "b".repeat(BIG))),
                    _ => reply(&format!("{ok}2\r\n\r\nok")),
                }
            });
        }
    });
    (addr, go)
}

/// 閉じた後のストリームは、古い設定で処理されずに REFUSED_STREAM。GOAWAY は 1 回で、最後に処理したストリームを伝える。
/// 処理中だった送信と受信は終わりまで届き、無くなれば接続が閉じる。鎖が HTTP に戻っても、終え始めた接続では受けない
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_closed_chain_refuses_new_streams_and_finishes_the_running_ones() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        for (name, action) in not_http() {
            let (up, go) = upstream();
            let m = mesh(Opts {
                upstream: Some(up),
                ..Opts::default()
            });
            let hcm = m.ctx.hcm.clone();
            h2_script(accepted(&hcm), move |mut c: RawH2| {
                assert_eq!(c.get(1), 200, "{name}");
                // 処理中のストリーム 2 本: 本文を送っている途中（3）と、本文を受けている途中（5）
                c.open(3, "POST", "/up", false).data(3, b"abcde", false);
                c.open(5, "GET", "/slow", true).flush();
                assert_eq!(c.event(), H2Event::Head(5, 200, false), "{name}");
                assert_eq!(
                    c.event(),
                    H2Event::Data(5, b"hello".into(), false),
                    "{name}"
                );

                listener(action);
                // 本文の在る要求（gRPC の形）と無い要求を、まとめて送る
                c.open(7, "POST", "/", false).data(7, b"x", true);
                c.open(9, "GET", "/", true).flush();
                assert_eq!(c.event(), H2Event::GoAway(5, 0), "{name}");
                let mut refused = [c.event(), c.event()];
                refused.sort_by_key(|e| matches!(e, H2Event::Reset(9, _)));
                assert_eq!(
                    refused,
                    [7, 9].map(|id| H2Event::Reset(id, REFUSED_STREAM)),
                    "{name}"
                );
                listener(Some(ChainAction::Http(hcm)));
                c.open(11, "GET", "/", true).flush();
                assert_eq!(c.event(), H2Event::Reset(11, REFUSED_STREAM), "{name}");

                c.data(3, b"fghij", true).flush();
                assert_eq!(c.response(3), (200, b"whole".into()), "{name}");
                go.send(()).unwrap();
                assert_eq!(c.body(5), b"world", "{name}");
                c.finish();
            })
            .await;
        }
    });
    listener(None);
}

/// 接続の最初のストリームから断る時は、何も処理していない（0）と伝える。クライアントが断りの前に取り消しても GOAWAY は届く。
/// GOAWAY の後にクライアントが閉じなければ、メッシュが閉じる
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_connection_without_running_streams_is_closed() {
    if no_runtime() {
        return;
    }
    let m = direct(200);
    crate::runtime::block_on(async move {
        for (name, action) in not_http() {
            let ctx = accepted(&m.ctx.hcm);
            listener(action);
            h2_script(ctx, move |mut c: RawH2| {
                c.open(1, "GET", "/", true).flush();
                assert_eq!(c.event(), H2Event::GoAway(0, 0), "{name}");
                assert_eq!(c.event(), H2Event::Reset(1, REFUSED_STREAM), "{name}");
                c.finish();
            })
            .await;
        }
        h2_script(accepted(&m.ctx.hcm), |mut c: RawH2| {
            assert_eq!(c.get(1), 200);
            listener(None);
            c.open(3, "POST", "/", false).cancel(3).flush();
            assert_eq!(c.event(), H2Event::GoAway(1, 0));
            assert_eq!(c.event(), H2Event::Closed);
        })
        .await;
    });
    listener(None);
}

/// 最後の応答をまだ読んでいるクライアントが、応答を送り終えた後に WINDOW_UPDATE を送っても、応答は終わりまで届く（閉じた
/// ソケットの RST で、送信バッファに残る分を失わせない）
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_slow_reader_gets_the_whole_last_response() {
    if no_runtime() {
        return;
    }
    let (up, _go) = upstream();
    let m = mesh(Opts {
        upstream: Some(up),
        ..Opts::default()
    });
    crate::runtime::block_on(async move {
        h2_script(accepted(&m.ctx.hcm), |mut c: RawH2| {
            assert_eq!(c.get(1), 200);
            c.open(3, "GET", "/big", true);
            c.window(0, 1 << 24).window(3, 1 << 24).flush();
            assert_eq!(c.event(), H2Event::Head(3, 200, false));
            listener(None);
            c.open(5, "GET", "/", true).flush();
            // メッシュが応答を送り終えるまで読まない
            std::thread::sleep(Duration::from_millis(400));
            c.window(0, 1).flush();
            std::thread::sleep(Duration::from_millis(100));
            let (mut got, mut end, mut refused) = (0, false, Vec::new());
            while !end || refused.len() < 2 {
                match c.event() {
                    H2Event::Data(3, d, e) => {
                        got += d.len();
                        end = e;
                    }
                    other => refused.push(other),
                }
            }
            assert_eq!(got, BIG);
            assert_eq!(
                refused,
                [H2Event::GoAway(3, 0), H2Event::Reset(5, REFUSED_STREAM)]
            );
            c.finish();
        })
        .await;
    });
    listener(None);
}

/// 鎖が HTTP のままの更新では、接続を終えずに、次のストリームから新しい設定を使う
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_http_update_applies_from_the_next_stream() {
    if no_runtime() {
        return;
    }
    let (ok, denied) = (direct(200), direct(403));
    crate::runtime::block_on(async move {
        let ctx = accepted(&ok.ctx.hcm);
        let (ok, denied) = (ok.ctx.hcm.clone(), denied.ctx.hcm.clone());
        h2_script(ctx, move |mut c: RawH2| {
            assert_eq!(c.get(1), 200);
            listener(Some(ChainAction::Http(denied)));
            assert_eq!(c.get(3), 403);
            listener(Some(ChainAction::Http(ok)));
            assert_eq!(c.get(5), 200);
        })
        .await;
    });
    listener(None);
}

/// 番号を飛ばすクライアント（1 を処理中に、鎖が閉じ、9 を開く）: GOAWAY は 9 より前の番号（7）を伝え、9 は REFUSED_STREAM、
/// 1 は終わりまで届く
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_skipped_stream_numbers_report_the_last_possible_stream() {
    if no_runtime() {
        return;
    }
    let (up, go) = upstream();
    let m = mesh(Opts {
        upstream: Some(up),
        ..Opts::default()
    });
    crate::runtime::block_on(async move {
        h2_script(accepted(&m.ctx.hcm), move |mut c: RawH2| {
            c.open(1, "GET", "/slow", true).flush();
            assert_eq!(c.event(), H2Event::Head(1, 200, false));
            assert_eq!(c.event(), H2Event::Data(1, b"hello".into(), false));
            listener(None);
            c.open(9, "GET", "/", true).flush();
            assert_eq!(c.event(), H2Event::GoAway(7, 0));
            assert_eq!(c.event(), H2Event::Reset(9, REFUSED_STREAM));
            go.send(()).unwrap();
            assert_eq!(c.body(1), b"world");
            c.finish();
        })
        .await;
    });
    listener(None);
}

/// 断った要求の本文が、RST_STREAM の後の別の書き込みで届く: 接続は切れず、DATA ごとに RST_STREAM(STREAM_CLOSED) が返り、
/// 接続の受信ウィンドウは戻る（ウィンドウより多く送っても接続は切れない）。処理中の上りと下りは終わりまで届く
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_data_after_refusal_keeps_the_connection_and_returns_the_window() {
    if no_runtime() {
        return;
    }
    const WINDOW: u32 = 65_535;
    const CHUNK: [u8; 16_000] = [b'x'; 16_000];
    let (up, _go) = upstream();
    let m = mesh(Opts {
        upstream: Some(up),
        ..Opts::default()
    });
    let settings = crate::http2::Http2Settings {
        initial_window_size: WINDOW,
        connection_window_size: WINDOW,
        ..Default::default()
    };
    crate::runtime::block_on(async move {
        h2_script_with(accepted(&m.ctx.hcm), settings, |mut c: RawH2| {
            c.open(1, "POST", "/up", false).data(1, b"abcde", false);
            assert_eq!(c.get(3), 200);
            listener(None);
            c.open(5, "POST", "/", false).flush();
            assert_eq!(c.event(), H2Event::GoAway(3, 0));
            assert_eq!(c.event(), H2Event::Reset(5, REFUSED_STREAM));
            for _ in 0..3 {
                c.data(5, &CHUNK, false);
            }
            c.flush();
            for _ in 0..3 {
                assert_eq!(c.event(), H2Event::Reset(5, STREAM_CLOSED));
            }
            assert!(c.conn_credit >= 48_000, "{}", c.conn_credit);
            // 合わせて 80,000 バイト（接続のウィンドウより多い）
            c.data(5, &CHUNK, false).data(5, &CHUNK, true).flush();
            for _ in 0..2 {
                assert_eq!(c.event(), H2Event::Reset(5, STREAM_CLOSED));
            }
            c.data(1, b"fghij", true).flush();
            assert_eq!(c.response(1), (200, b"whole".into()));
            c.finish();
        })
        .await;
    });
    listener(None);
}

/// 断りの GOAWAY の後の接続のエラーは、理由を伝える GOAWAY をもう 1 回送ってから閉じる（最後の番号は最初の物を超えない）
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_connection_error_after_refusal_sends_a_second_goaway() {
    if no_runtime() {
        return;
    }
    let (up, _go) = upstream();
    let m = mesh(Opts {
        upstream: Some(up),
        ..Opts::default()
    });
    crate::runtime::block_on(async move {
        h2_script(accepted(&m.ctx.hcm), |mut c: RawH2| {
            // 処理中の上り（1）が在るので、接続はフレームを読み続ける
            c.open(1, "POST", "/up", false).data(1, b"abcde", false);
            assert_eq!(c.get(3), 200);
            listener(None);
            c.open(5, "GET", "/", true).flush();
            assert_eq!(c.event(), H2Event::GoAway(3, 0));
            assert_eq!(c.event(), H2Event::Reset(5, REFUSED_STREAM));
            // 開いていないストリームの DATA は接続のエラー
            c.data(99, b"x", false).flush();
            assert_eq!(c.event(), H2Event::GoAway(3, PROTOCOL_ERROR));
            assert_eq!(c.event(), H2Event::Closed);
        })
        .await;
        // 切れた接続のストリームのタスクを終わらせてから、ランタイムを出る
        crate::runtime::time::sleep(Duration::from_millis(50)).await;
    });
    listener(None);
}

type TlsClient = rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>;

/// 自己署名の localhost の証明書の、下流のサーバと、それを信じるクライアントの設定
fn tls_configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let provider = Arc::new(crate::tls_provider::provider::default_provider());
    let cert = ck.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        ck.signing_key.serialize_der(),
    ));
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (Arc::new(server), Arc::new(client))
}

/// メッシュの本番の受け方と同じ型の下流（kTLS を使わないユーザー空間の rustls の [`super::server::DownStream`]。Linkerd の
/// inbound と同じ）で、`client` の台本を走らせる。戻り値は、接続の処理が終わった時刻
async fn tls_script(
    ctx: Arc<ConnCtx>,
    client: impl FnOnce(RawH2<TlsClient>) + Send + 'static,
) -> Instant {
    let (server, client_cfg) = tls_configs();
    let ended = std::rc::Rc::new(std::cell::Cell::new(None));
    let e = ended.clone();
    let serve = |s: crate::runtime::tcp::TcpStream| async move {
        #[cfg(veil_ktls)]
        let accepted =
            crate::ktls_rustls::accept_with_peer_cert(s, server, false, true, false, None).await;
        #[cfg(not(veil_ktls))]
        let accepted = crate::simple_tls::accept_with_peer_cert(s, server, None).await;
        let down: super::server::DownStream = accepted.expect("the TLS handshake").0;
        super::h2::serve(down, Vec::new(), ctx).await;
        e.set(Some(Instant::now()));
    };
    socket_script(serve, move |c: std::net::TcpStream| {
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        c.set_nodelay(true).unwrap();
        let conn =
            rustls::ClientConnection::new(client_cfg, "localhost".try_into().unwrap()).unwrap();
        client(RawH2::over(rustls::StreamOwned::new(conn, c)));
    })
    .await;
    ended.get().expect("the connection has ended")
}

/// TLS の下流でも、断り（GOAWAY と REFUSED_STREAM）の後、相手が閉じれば接続が終わる
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_tls_refusal_and_the_client_closing() {
    if no_runtime() {
        return;
    }
    let m = direct(200);
    crate::runtime::block_on(async move {
        tls_script(accepted(&m.ctx.hcm), |mut c| {
            assert_eq!(c.get(1), 200);
            listener(None);
            c.open(3, "GET", "/", true).flush();
            assert_eq!(c.event(), H2Event::GoAway(1, 0));
            assert_eq!(c.event(), H2Event::Reset(3, REFUSED_STREAM));
            c.finish();
        })
        .await;
    });
    listener(None);
}

/// TLS の下流で相手が閉じなければ、`retire` の期限（5 秒）の後に送信側を閉じ、続けて届く物を読み捨てる間（500 ms）を置いて
/// 閉じる
#[test]
#[serial_test::serial(trust_gen)]
fn b1251_tls_client_that_does_not_close_is_closed_after_the_grace_period() {
    if no_runtime() {
        return;
    }
    let m = direct(200);
    let started = Arc::new(Mutex::new(None));
    let s = started.clone();
    crate::runtime::block_on(async move {
        let ended = tls_script(accepted(&m.ctx.hcm), move |mut c| {
            assert_eq!(c.get(1), 200);
            listener(None);
            *s.lock().unwrap() = Some(Instant::now());
            c.open(3, "GET", "/", true).flush();
            assert_eq!(c.event(), H2Event::GoAway(1, 0));
            assert_eq!(c.event(), H2Event::Reset(3, REFUSED_STREAM));
            assert_eq!(c.event(), H2Event::Closed);
            // 送信側を閉じたメッシュへ、読み捨てられるはずの物を送り、読み捨ての間が終わるまでソケットを開けておく。長さ 0 の
            // 読み取りはデータが届くと 0 を返すので、読み捨てがバッファを持たなければ、ここですぐ閉じる
            c.window(0, 1).flush();
            std::thread::sleep(Duration::from_secs(2));
        })
        .await;
        // 期限の 5 秒 + 読み捨ての 500 ms。届いた物ですぐ閉じると 5 秒で終わる（下限だけを見るので、遅い機械でも落ちない）
        let took = ended - started.lock().unwrap().expect("the request was sent");
        assert!(took >= Duration::from_millis(5_350), "{took:?}");
    });
    listener(None);
}

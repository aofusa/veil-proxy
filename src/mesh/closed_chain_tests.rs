//! B-1251: 続いている HTTP/2 の接続の受け口が、更新で消えた・鎖が閉じた・HTTP でなくなった時。取り消された設定（認可・ルート）で
//! 新しいストリームを処理せず、REFUSED_STREAM と GOAWAY で断り、処理中のストリームは終わりまで届ける

use super::l7::{ConnCtx, Relookup};
use super::model::*;
use super::route_condition_tests::no_runtime;
use super::state::{state, ListenerTable};
use super::testing::{h2_script, mesh, H2Event, Mesh, Opts, RawH2};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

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
            laddr: laddr(),
            dst: laddr(),
            transport: TransportProto::RawBuffer,
            alpn: Vec::new(),
        })),
        table_version,
        stats: false,
    })
}

fn direct(status: u16) -> Mesh {
    mesh(Opts {
        direct: Some((status, b"")),
        ..Opts::default()
    })
}

/// HTTP でなくなる更新の種類
fn not_http() -> [(&'static str, Option<ChainAction>); 3] {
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
fn upstream() -> (SocketAddr, mpsc::Sender<()>) {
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

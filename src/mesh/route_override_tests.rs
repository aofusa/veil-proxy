//! ルートを決めた後に効く指定の試験（B-1193: ルートの `upgrade_configs` の websocket。B-1187: 重みつき宛先の Host の
//! 書き換え。B-1216: 通していない要求への上流の 101）。どれも実際の要求を送り、上流・クライアントが受けたもので見る

use super::model::*;
use super::testing::{self, Mesh, Opts};
use crate::runtime::io::AsyncWriteRentExt;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

const OK: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello";
const UNAVAILABLE: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
const WS: &[u8] =
    b"GET /ws HTTP/1.1\r\nhost: svc\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\r\n";
const PLAIN: &[u8] = b"GET /ws HTTP/1.1\r\nhost: svc\r\n\r\n";
const DEST: &str = "dest.example";
const ROUTE: &str = "route.example";

/// io_uring を作れない環境（ビルドのサンドボックス）では飛ばす
fn no_runtime() -> bool {
    #[cfg(veil_rt_uring)]
    {
        crate::runtime::IoUring::new(8, 0).is_err()
    }
    #[cfg(not(veil_rt_uring))]
    {
        false
    }
}

/// 要求の先頭（ヘッダの終わりまで。小文字）を記録する HTTP/1.1 の上流。接続を `replies` の数だけ受け、順に返す
fn h1_recorder(replies: &'static [&'static [u8]]) -> (SocketAddr, Receiver<String>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for reply in replies {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = Vec::new();
            let mut b = [0u8; 4096];
            while !buf.ends_with(b"\r\n\r\n") {
                match s.read(&mut b) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                    _ => return,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).to_ascii_lowercase());
            let _ = s.write_all(reply);
        }
    });
    (addr, rx)
}

/// HTTP/1.1 の要求の先頭の `name` の値を全部
fn lines<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
    head.split("\r\n")
        .filter_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
        .collect()
}

fn received(rx: &Receiver<String>) -> String {
    rx.recv_timeout(Duration::from_secs(10)).unwrap()
}

/// メッシュのただ 1 つのルートの転送の指定を変える
fn edit(m: &mut Mesh, change: impl FnOnce(&mut ForwardAction)) {
    let ctx = Arc::get_mut(&mut m.ctx).unwrap();
    let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
    let RouteRef::Inline(t) = &mut hcm.routes else {
        unreachable!()
    };
    let RouteAction::Forward(a) = &mut Arc::get_mut(t).unwrap().vhosts[0].routes[0].action else {
        unreachable!()
    };
    change(Arc::get_mut(a).unwrap());
}

fn hcm_websocket(m: &mut Mesh, on: bool) {
    let ctx = Arc::get_mut(&mut m.ctx).unwrap();
    Arc::get_mut(&mut ctx.hcm).unwrap().websocket = on;
}

/// 転送先を、同じクラスタへの重みつきの宛先（重み, Host の書き換え）にする
fn weighted(a: &mut ForwardAction, dests: &[(u32, Option<&'static str>)]) {
    let ClusterTarget::Single(slot) = &a.target else {
        unreachable!()
    };
    let slot = slot.clone();
    a.target = ClusterTarget::Weighted {
        total: dests.iter().map(|d| d.0).sum(),
        clusters: dests
            .iter()
            .map(|&(weight, host)| WeightedTarget {
                cluster: slot.clone(),
                weight,
                request_ops: HeaderOps::default(),
                response_ops: HeaderOps::default(),
                host_rewrite: host.map(|h| Bytes::from_static(h.as_bytes())),
            })
            .collect(),
    };
}

/// B-1193: WebSocket へのアップグレードを通すかは、ルートの指定、無ければ HCM の値。単一の宛先でも重みつきでも同じ。
/// 通さない要求は、`upgrade` を渡さない普通の要求として上流へ届く
#[test]
fn b1193_route_websocket_setting_overrides_the_hcm() {
    if no_runtime() {
        return;
    }
    // (HCM の値, ルートの指定, 通す)
    let cases = [
        (true, Some(false), false),
        (false, Some(true), true),
        (true, Some(true), true),
        (false, Some(false), false),
        (true, None, true),
        (false, None, false),
    ];
    for split in [false, true] {
        for (hcm, route, allowed) in cases {
            let (addr, seen) = h1_recorder(&[OK]);
            let mut m = testing::mesh(Opts {
                upstream: Some(addr),
                ..Opts::default()
            });
            hcm_websocket(&mut m, hcm);
            edit(&mut m, |a| {
                a.websocket = route;
                if split {
                    weighted(a, &[(0, None), (1, None)]);
                }
            });
            crate::runtime::block_on(async move {
                assert_eq!(testing::h1_exchange(&m.ctx, &[WS]).await[0].status, 200);
            });
            let head = received(&seen);
            let want: &[&str] = if allowed { &["websocket"] } else { &[] };
            let connection: &[&str] = if allowed { &["upgrade"] } else { &[] };
            let case = format!("hcm {hcm}, route {route:?}, weighted {split}: {head}");
            assert_eq!(lines(&head, "upgrade"), want, "{case}");
            assert_eq!(lines(&head, "connection"), connection, "{case}");
        }
    }
}

/// B-1193: アップグレードを求めない要求は、ルートが許していても普通の要求のまま。転送でないルート（直接の応答）は、
/// HCM が許していてもアップグレードしない
#[test]
fn b1193_only_a_forwarded_websocket_request_is_upgraded() {
    if no_runtime() {
        return;
    }
    const NO_CONNECTION: &[u8] = b"GET /ws HTTP/1.1\r\nhost: svc\r\nupgrade: websocket\r\n\r\n";
    const NOT_WEBSOCKET: &[u8] =
        b"GET /ws HTTP/1.1\r\nhost: svc\r\nconnection: Upgrade\r\nupgrade: h2c\r\n\r\n";
    for req in [PLAIN, NO_CONNECTION, NOT_WEBSOCKET] {
        let (addr, seen) = h1_recorder(&[OK]);
        let mut m = testing::mesh(Opts {
            upstream: Some(addr),
            ..Opts::default()
        });
        edit(&mut m, |a| a.websocket = Some(true));
        crate::runtime::block_on(async move {
            assert_eq!(testing::h1_exchange(&m.ctx, &[req]).await[0].status, 200);
        });
        let head = received(&seen);
        assert!(lines(&head, "upgrade").is_empty(), "{head}");
        assert!(lines(&head, "connection").is_empty(), "{head}");
    }
    let mut m = testing::mesh(Opts {
        direct: Some((200, b"direct")),
        ..Opts::default()
    });
    hcm_websocket(&mut m, true);
    crate::runtime::block_on(async move {
        let rs = testing::h1_exchange(&m.ctx, &[WS, PLAIN]).await;
        for r in rs {
            assert_eq!((r.status, &r.body[..]), (200, &b"direct"[..]));
        }
    });
}

/// 上流が受けた要求の Host（HTTP/1.1 は `host`、HTTP/2 は `:authority`）
enum Seen {
    H1(Receiver<String>),
    H2(Receiver<Vec<String>>),
}

impl Seen {
    fn host(&self) -> String {
        match self {
            Seen::H1(rx) => lines(&received(rx), "host").join(","),
            Seen::H2(rx) => rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .iter()
                .filter_map(|f| f.strip_prefix(":authority: "))
                .collect(),
        }
    }
}

/// 下流の HTTP/1.1・HTTP/2 で GET を 1 つ送る（どちらも Host は `svc`）
async fn get(m: &Mesh, down_h2: bool) {
    let status = if down_h2 {
        testing::h2_request_as(&m.ctx, b"GET", b"/", b"svc", &[])
            .await
            .status
    } else {
        testing::h1_exchange(&m.ctx, &[PLAIN]).await[0].status
    };
    assert_eq!(status, 200);
}

/// B-1187: 書き換えの在る宛先が選ばれた時だけ Host が替わる。ルートの指定が在れば、ルートが勝つ。下流と上流の
/// HTTP/1.1・HTTP/2 の 4 つの中継で同じ
#[test]
fn b1187_weighted_destination_host_rewrite_reaches_the_upstream() {
    if no_runtime() {
        return;
    }
    // (書き換えの在る宛先の重み, もう 1 つの宛先の重み, ルートの指定, 上流が受ける Host)
    let cases = [
        (1, 0, None, DEST),
        (0, 1, None, "svc"),
        (1, 0, Some(ROUTE), ROUTE),
        (0, 1, Some(ROUTE), ROUTE),
    ];
    for down_h2 in [false, true] {
        for up_h2 in [false, true] {
            for (with, without, route, want) in cases {
                let (addr, seen) = if up_h2 {
                    let (addr, rx) = testing::recording_h2_upstream(1);
                    (addr, Seen::H2(rx))
                } else {
                    let (addr, rx) = h1_recorder(&[OK]);
                    (addr, Seen::H1(rx))
                };
                let mut m = testing::mesh(Opts {
                    upstream: Some(addr),
                    proto: if up_h2 {
                        UpstreamProto::Http2
                    } else {
                        UpstreamProto::Http1
                    },
                    ..Opts::default()
                });
                edit(&mut m, |a| {
                    a.host_rewrite = route.map(|h: &'static str| Bytes::from_static(h.as_bytes()));
                    weighted(a, &[(with, Some(DEST)), (without, None)]);
                });
                crate::runtime::block_on(async move { get(&m, down_h2).await });
                assert_eq!(
                    seen.host(),
                    want,
                    "down h2 {down_h2}, up h2 {up_h2}, weights {with}/{without}, route {route:?}"
                );
            }
        }
    }
}

/// B-1187: 再試行とミラーも、本線と同じ Host を送る（HTTP/2 の下流から HTTP/1.1 の上流への中継は、応答の状態での
/// 再試行をしないので、ミラーだけを見る）
#[test]
fn b1187_retry_and_mirror_send_the_same_host() {
    if no_runtime() {
        return;
    }
    for down_h2 in [false, true] {
        for (route, want) in [(None, DEST), (Some(ROUTE), ROUTE)] {
            let replies: &'static [&'static [u8]] =
                if down_h2 { &[OK] } else { &[UNAVAILABLE, OK] };
            let (addr, seen) = h1_recorder(replies);
            let (mirror, mirrored) = h1_recorder(&[OK]);
            let mut m = testing::mesh(Opts {
                upstream: Some(addr),
                mirror: Some(mirror),
                ..Opts::default()
            });
            edit(&mut m, |a| {
                a.host_rewrite = route.map(|h: &'static str| Bytes::from_static(h.as_bytes()));
                a.retry = Some(Arc::new(RetryPolicy {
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
                }));
                weighted(a, &[(1, Some(DEST))]);
            });
            // ミラーは別のタスクで送るので、ランタイムの中で届くのを待つ
            let head = crate::runtime::block_on(async move {
                get(&m, down_h2).await;
                for _ in 0..5000 {
                    match mirrored.try_recv() {
                        Ok(h) => return h,
                        Err(TryRecvError::Empty) => {
                            crate::runtime::time::sleep(Duration::from_millis(2)).await;
                        }
                        Err(TryRecvError::Disconnected) => break,
                    }
                }
                panic!("no mirrored request")
            });
            let case = format!("down h2 {down_h2}, route {route:?}");
            assert_eq!(lines(&head, "host"), [want], "mirror: {case}");
            for attempt in 0..replies.len() {
                let head = received(&seen);
                assert_eq!(lines(&head, "host"), [want], "attempt {attempt}: {case}");
            }
        }
    }
}

/// 通していないアップグレードの要求の後ろに、2 つ目の要求を続けて送る
const PLAIN_THEN_NEXT: &[u8] =
    b"GET /ws HTTP/1.1\r\nhost: svc\r\n\r\nGET /next HTTP/1.1\r\nhost: svc\r\n\r\n";
const WS_THEN_NEXT: &[u8] = b"GET /ws HTTP/1.1\r\nhost: svc\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\r\nGET /next HTTP/1.1\r\nhost: svc\r\n\r\n";

/// 要求の先頭を読んで 101 を返す上流。返り値は (要求の先頭, 101 の後に届いたバイト)。後のバイトが届けば、そこで閉じる
/// （中継してしまう実装でも試験が止まらない）
fn switching_upstream() -> (SocketAddr, Receiver<(String, String)>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut s, _)) = l.accept() else { return };
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = Vec::new();
        let mut b = [0u8; 4096];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut b) {
                Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                _ => return,
            }
        }
        let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let _ = s.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: upgrade\r\n\r\n",
        );
        let mut after = buf.split_off(end);
        while after.is_empty() {
            match s.read(&mut b) {
                Ok(n) if n > 0 => after.extend_from_slice(&b[..n]),
                _ => break,
            }
        }
        let _ = tx.send((
            String::from_utf8_lossy(&buf).to_ascii_lowercase(),
            String::from_utf8_lossy(&after).into_owned(),
        ));
    });
    (addr, rx)
}

/// B-1216: 通していない要求（アップグレードを求めない・ルートで禁じた・ヘッダの足し込みが `upgrade` を付けた）への上流の
/// 101 は中継せず 502。上流は後ろの要求のバイトを受けない
#[test]
fn b1216_unrequested_101_is_not_relayed() {
    if no_runtime() {
        return;
    }
    let cases: [(&str, &'static [u8], Option<bool>, bool); 3] = [
        ("no upgrade requested", PLAIN_THEN_NEXT, None, false),
        ("forbidden by the route", WS_THEN_NEXT, Some(false), false),
        ("upgrade added by the route", PLAIN_THEN_NEXT, None, true),
    ];
    for (name, req, websocket, add_upgrade) in cases {
        let (addr, seen) = switching_upstream();
        let mut m = testing::mesh(Opts {
            upstream: Some(addr),
            ..Opts::default()
        });
        hcm_websocket(&mut m, true);
        edit(&mut m, |a| a.websocket = websocket);
        if add_upgrade {
            let ctx = Arc::get_mut(&mut m.ctx).unwrap();
            let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
            let RouteRef::Inline(t) = &mut hcm.routes else {
                unreachable!()
            };
            Arc::get_mut(t).unwrap().vhosts[0].routes[0].request_ops.add =
                [("upgrade", "websocket"), ("connection", "upgrade")]
                    .into_iter()
                    .map(|(name, value)| HeaderAdd {
                        name: Bytes::from_static(name.as_bytes()),
                        value: Bytes::from_static(value.as_bytes()),
                        action: AppendAction::Append,
                    })
                    .collect();
        }
        let got = crate::runtime::block_on(async move { testing::h1_raw(&m.ctx, req).await });
        let got = String::from_utf8_lossy(&got);
        assert!(got.starts_with("HTTP/1.1 502 "), "{name}: {got:?}");
        assert_eq!(got.matches("HTTP/1.1 ").count(), 1, "{name}: {got:?}");
        let (head, after) = seen.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            !lines(&head, "upgrade").is_empty(),
            add_upgrade,
            "{name}: {head}"
        );
        assert_eq!(after, "", "{name}");
    }
}

/// B-1216: 通した要求への 101 は、両方向に中継する（1 往復）
#[test]
fn b1216_accepted_upgrade_is_relayed_both_ways() {
    if no_runtime() {
        return;
    }
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let Ok((mut s, _)) = l.accept() else { return };
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = Vec::new();
        let mut b = [0u8; 4096];
        while !buf.ends_with(b"\r\n\r\n") {
            match s.read(&mut b) {
                Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                _ => return,
            }
        }
        let _ = s.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: upgrade\r\n\r\n",
        );
        let mut ping = [0u8; 4];
        if s.read_exact(&mut ping).is_ok() && &ping == b"ping" {
            let _ = s.write_all(b"pong");
        }
        while matches!(s.read(&mut b), Ok(1..)) {}
    });
    let mut m = testing::mesh(Opts {
        upstream: Some(addr),
        ..Opts::default()
    });
    hcm_websocket(&mut m, true);
    crate::runtime::block_on(async move {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let (d, ctx) = (done.clone(), m.ctx.clone());
        crate::runtime::spawn(async move {
            super::http1::serve(testing::rt(s), Vec::new(), ctx).await;
            d.set(true);
        });
        let mut c = testing::rt(c);
        assert!(c.write_all(Bytes::from_static(WS)).await.0.is_ok());
        let mut buf = Vec::new();
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            assert!(!testing::read_more(&mut c, &mut buf).await, "{buf:?}");
        }
        assert!(buf.starts_with(b"HTTP/1.1 101 "), "{buf:?}");
        assert!(c.write_all(Bytes::from_static(b"ping")).await.0.is_ok());
        while !buf.ends_with(b"pong") {
            assert!(!testing::read_more(&mut c, &mut buf).await, "{buf:?}");
        }
        drop(c);
        testing::wait_done(&done).await;
    });
}

/// 重みつき宛先の Host の書き換えは、`auto_sni` の上流の証明書を検査する名前にもなる（客の Host では検査しない）
#[test]
fn b1187_weighted_host_rewrite_is_the_auto_sni_name() {
    if no_runtime() {
        return;
    }
    for down_h2 in [false, true] {
        for (cert_name, want) in [(DEST, 200), ("svc", 503)] {
            let (addr, cert) = crate::test_tls_upstream::upstream_named(cert_name, 1, OK, true);
            let mut m = testing::mesh(Opts {
                upstream: Some(addr),
                tls: Some(testing::upstream_tls(cert)),
                auto_sni: true,
                ..Opts::default()
            });
            edit(&mut m, |a| weighted(a, &[(1, Some(DEST))]));
            let status = crate::runtime::block_on(async move {
                if down_h2 {
                    testing::h2_request_as(&m.ctx, b"GET", b"/", b"svc", &[])
                        .await
                        .status
                } else {
                    testing::h1_exchange(&m.ctx, &[PLAIN]).await[0].status
                }
            });
            assert_eq!(status, want, "down h2 {down_h2}, certificate {cert_name}");
        }
    }
}

//! B-1021: Linkerd の outbound のルートの拒否（`EgressNetwork` の `Deny`）と、無効なバックエンド。制御プレーンが送る形のポリシーを
//! [`translate_outbound`] に通し、できた設定へ要求（HTTP・gRPC）か接続（opaque・TLS）を通して、応答と、上流に届いた数を見る。

// 理由付き allow: 試験の上流は、別のスレッドの同期のソケット（データプレーンの外）
#![allow(clippy::disallowed_methods)]

use super::*;
use crate::mesh::detect::tests::client_hello;
use crate::mesh::l7::ConnCtx;
use crate::mesh::testing;
use prost::Message;
use std::io::{Read, Write};
use std::sync::atomic::AtomicUsize;

const GET: &[u8] = b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n";
const GRPC: &[(&[u8], &[u8])] = &[(b"content-type", b"application/grpc")];

/// io_uring のビルドで io_uring が使えない所（イメージのビルド等）では飛ばす
pub(super) fn no_runtime() -> bool {
    #[cfg(veil_rt_uring)]
    if crate::runtime::IoUring::new(8, 0).is_err() {
        eprintln!("io_uring unavailable; skipping");
        return true;
    }
    false
}

/// HTTP/1.1 の上流（いつも 200）と、受けた接続の数
pub(super) fn upstream() -> (SocketAddr, Arc<AtomicUsize>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let n = hits.clone();
    std::thread::spawn(move || {
        while let Ok((mut s, _)) = l.accept() {
            n.fetch_add(1, Ordering::SeqCst);
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = s.read(&mut [0u8; 4096]);
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        }
    });
    (addr, hits)
}

/// 長さ付きの欄（番号 `tag`）1 つのバイト列。番号と形は linkerd2-proxy-api の proto から直に書く（veil の型に欄が無くても、
/// 制御プレーンが送るバイト列になる）
pub(super) fn field(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut b = vec![(tag << 3) | 2];
    prost::encoding::encode_varint(body.len() as u64, &mut b);
    b.extend_from_slice(body);
    b
}

/// `FailureInjector` のフィルタ（HTTP の `status` と gRPC の `code` は同じ番号・同じ型）。`ratio` は（分子, 分母）
pub(super) fn injector(code: u32, ratio: Option<(u32, u32)>) -> Vec<u8> {
    let f = p::HttpFailureInjector {
        status: code,
        message: "injected".into(),
        ratio: ratio.map(|(numerator, denominator)| p::Ratio {
            numerator,
            denominator,
        }),
    };
    field(1, &f.encode_to_vec())
}

/// veil の知らない種類のフィルタ（oneof の番号 15）
fn unknown_filter() -> Vec<u8> {
    field(15, b"")
}

/// 要求のヘッダを足すフィルタ（失敗でない種類）
fn header_filter() -> Vec<u8> {
    field(2, b"")
}

pub(super) fn forward(addr: SocketAddr) -> Option<p::backend::Kind> {
    Some(p::backend::Kind::Forward(p::WeightedAddr {
        addr: Some(p::TcpAddress {
            ip: Some(p::IpAddress::from_ip(addr.ip())),
            port: addr.port() as u32,
        }),
        weight: 1,
        ..Default::default()
    }))
}

/// `RouteBackend`（`backend` = 1、`filters` = 3）
pub(super) fn backend(kind: Option<p::backend::Kind>, filters: &[Vec<u8>]) -> p::RouteBackend {
    let b = p::Backend {
        kind,
        ..Default::default()
    };
    let mut wire = field(1, &b.encode_to_vec());
    for f in filters {
        wire.extend(field(3, f));
    }
    p::RouteBackend::decode(&wire[..]).unwrap()
}

pub(super) fn random(backends: Vec<(p::RouteBackend, u32)>) -> Option<p::Distribution> {
    Some(p::Distribution {
        kind: Some(p::distribution::Kind::RandomAvailable(p::RandomAvailable {
            backends: backends
                .into_iter()
                .map(|(b, weight)| p::WeightedRouteBackend {
                    backend: Some(b),
                    weight,
                })
                .collect(),
        })),
    })
}

pub(super) fn first(backends: Vec<p::RouteBackend>) -> Option<p::Distribution> {
    Some(p::Distribution {
        kind: Some(p::distribution::Kind::FirstAvailable(p::FirstAvailable {
            backends,
        })),
    })
}

/// 1 つの規則だけのポリシー
pub(super) fn http(
    filters: &[Vec<u8>],
    backends: Option<p::Distribution>,
) -> p::outbound_protocol::Kind {
    p::outbound_protocol::Kind::Http1(p::OutboundHttp {
        routes: vec![p::OutboundHttpRoute {
            rules: vec![p::OutboundHttpRule {
                filters: filters
                    .iter()
                    .map(|f| p::HttpFilter::decode(&f[..]).unwrap())
                    .collect(),
                backends,
                ..Default::default()
            }],
            ..Default::default()
        }],
        failure_accrual: None,
    })
}

fn grpc(filters: &[Vec<u8>], backends: Option<p::Distribution>) -> p::outbound_protocol::Kind {
    p::outbound_protocol::Kind::Grpc(p::OutboundGrpc {
        routes: vec![p::OutboundGrpcRoute {
            rules: vec![p::OutboundGrpcRule {
                filters: filters
                    .iter()
                    .map(|f| p::GrpcFilter::decode(&f[..]).unwrap())
                    .collect(),
                backends,
                ..Default::default()
            }],
            ..Default::default()
        }],
        failure_accrual: None,
    })
}

/// ポリシーを設定にして、outbound の接続の文脈を作る。HCM のフィルタは空のまま
pub(super) fn ctx(kind: p::outbound_protocol::Kind) -> Arc<ConnCtx> {
    let dst: SocketAddr = "192.0.2.1:80".parse().unwrap();
    let pol = p::OutboundPolicy {
        protocol: Some(p::OutboundProtocol { kind: Some(kind) }),
        metadata: None,
    };
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let hcm = match translate_outbound(&cfg, dst, &pol).unwrap() {
        OutCfg::Http { hcm, .. } => hcm,
        _ => panic!("an HTTP policy became opaque"),
    };
    assert!(hcm.filters.is_empty());
    super::super::conn::ctx(
        hcm,
        Direction::Outbound,
        dst,
        "127.0.0.1:1".parse().unwrap(),
        None,
    )
}

/// HTTP/1.1 の `GET` を `n` 回送ったステータス
async fn get(kind: p::outbound_protocol::Kind, n: usize) -> Vec<u16> {
    let resps = testing::h1_exchange(&ctx(kind), &vec![GET; n]).await;
    resps.iter().map(|r| r.status).collect()
}

/// gRPC の要求の（HTTP のステータス, `grpc-status`, DATA の数）
pub(super) async fn call(c: &Arc<ConnCtx>) -> (u16, Option<String>, usize) {
    call_as(c, b"svc").await
}

/// [`call`] の `:authority` を選べる版
pub(super) async fn call_as(c: &Arc<ConnCtx>, authority: &[u8]) -> (u16, Option<String>, usize) {
    let r = testing::h2_request_as(c, b"POST", b"/s/M", authority, GRPC).await;
    let st = testing::values(&r.headers, "grpc-status");
    assert!(st.len() <= 1);
    let st = st.first().map(|v| String::from_utf8_lossy(v).into_owned());
    (r.status, st, r.data)
}

pub(super) fn grpc_failure(code: u32) -> (u16, Option<String>, usize) {
    (200, Some(code.to_string()), 0)
}

/// 決め 1: `EgressNetwork` の `Deny` の既定のルート（規則の 403 と、有効なバックエンド）は、上流へ送らずに 403
#[test]
fn b1021_denied_http_route_does_not_reach_the_upstream() {
    if no_runtime() {
        return;
    }
    let (up, hits) = upstream();
    let to_up = move || first(vec![backend(forward(up), &[])]);
    crate::runtime::block_on(async move {
        assert_eq!(
            get(http(&[injector(403, None)], to_up()), 2).await,
            [403, 403]
        );
        let c = ctx(http(&[injector(403, None)], to_up()));
        // HTTP/2・HTTP のルートに来た gRPC の要求（403 は PERMISSION_DENIED）
        assert_eq!(testing::h2_request(&c, b"GET", false).await.status, 403);
        assert_eq!(call(&c).await, grpc_failure(7));
        assert_eq!(hits.load(Ordering::SeqCst), 0, "reached the upstream");
        // 拒否の無い同じルートは届く
        assert_eq!(get(http(&[], to_up()), 1).await, [200]);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    });
}

/// 決め 1: `ratio` は当たる割合。0 は当たらず、1 はいつも当たる。先のフィルタが外れても、後のフィルタを見る
#[test]
fn b1021_failure_ratio_decides_how_often_it_fails() {
    if no_runtime() {
        return;
    }
    assert_eq!(
        ratio_per_million(&Some(p::Ratio {
            numerator: 1,
            denominator: 4
        })),
        250_000
    );
    let (up, _) = upstream();
    crate::runtime::block_on(async move {
        for (filters, want) in [
            (vec![injector(403, Some((0, 1)))], 200),
            (vec![injector(403, Some((3, 3)))], 403),
            (vec![injector(503, Some((0, 1))), injector(403, None)], 403),
            (vec![injector(403, None), injector(503, Some((0, 1)))], 403),
            (vec![header_filter(), injector(403, None)], 403),
        ] {
            let kind = http(&filters, first(vec![backend(forward(up), &[])]));
            assert_eq!(get(kind, 3).await, [want; 3], "{filters:?}");
        }
    });
}

/// 決め 2・3: 無効なバックエンドは、重みの割合で失敗を返す（有効なバックエンドへ振り直さない）。`FailureInjector` の付いた物も、
/// 種類もフィルタも無い物も同じ
#[test]
fn b1021_invalid_backend_keeps_its_share_of_the_requests() {
    if no_runtime() {
        return;
    }
    let (up, hits) = upstream();
    crate::runtime::block_on(async move {
        for filters in [vec![injector(500, None)], vec![]] {
            let split = |good: u32, bad: u32, bad_first: bool| {
                let mut v = vec![
                    (backend(forward(up), &[]), good),
                    (backend(None, &filters), bad),
                ];
                if bad_first {
                    v.reverse();
                }
                http(&[], random(v))
            };
            for bad_first in [false, true] {
                let before = hits.load(Ordering::SeqCst);
                assert_eq!(
                    get(split(0, 100, bad_first), 4).await,
                    [500; 4],
                    "{filters:?}"
                );
                assert_eq!(hits.load(Ordering::SeqCst), before, "rebalanced");
                assert_eq!(get(split(100, 0, bad_first), 4).await, [200; 4]);
                // 半分ずつなら両方が出る（片方だけになる確率は 2^-39）
                let half = get(split(50, 50, bad_first), 40).await;
                assert!(half.contains(&200) && half.contains(&500), "{half:?}");
            }
            // 重みが全部 0 の分配は、どこへも送らない
            assert_eq!(get(split(0, 0, false), 2).await, [500; 2]);
        }
    });
}

/// 決め 2・3: 全部が無効・先頭が無効・読めないフィルタ・バックエンドの無い項目も失敗。失敗でない種類のフィルタは今までどおり届く
#[test]
fn b1021_backends_that_cannot_be_used_fail_closed() {
    if no_runtime() {
        return;
    }
    let (up, hits) = upstream();
    let good = move |f: &[Vec<u8>]| backend(forward(up), f);
    let bad = || backend(None, &[injector(500, None)]);
    crate::runtime::block_on(async move {
        for (name, d, want) in [
            ("all", random(vec![(bad(), 1), (bad(), 9)]), 500),
            ("one", random(vec![(bad(), 1)]), 500),
            ("first", first(vec![bad(), good(&[])]), 500),
            ("no kind", first(vec![backend(None, &[]), good(&[])]), 500),
            ("empty", first(vec![Default::default()]), 500),
            ("unknown", first(vec![good(&[unknown_filter()])]), 500),
            ("malformed", first(vec![good(&[vec![0xff]])]), 500),
            ("status", first(vec![good(&[injector(403, None)])]), 403),
        ] {
            assert_eq!(get(http(&[], d), 2).await, [want; 2], "{name}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0, "reached the upstream");
        let known = first(vec![good(&[header_filter(), injector(500, Some((0, 1)))])]);
        assert_eq!(get(http(&[header_filter()], known), 1).await, [200]);
    });
}

/// 決め 5: 規則の段の、種類の読めないフィルタは、ルートを失敗にする
#[test]
fn b1021_unknown_rule_filter_fails_the_route() {
    if no_runtime() {
        return;
    }
    let (up, hits) = upstream();
    let to_up = move || first(vec![backend(forward(up), &[])]);
    crate::runtime::block_on(async move {
        assert_eq!(get(http(&[unknown_filter()], to_up()), 2).await, [500; 2]);
        let c = ctx(grpc(&[unknown_filter()], to_up()));
        assert_eq!(call(&c).await, grpc_failure(2));
        assert_eq!(hits.load(Ordering::SeqCst), 0, "reached the upstream");
    });
}

/// 決め 4: gRPC の失敗は、規則でもバックエンドでも、必ず失敗の `grpc-status`（Trailers-Only）になる。gRPC の状態に無い値と 0 は
/// UNKNOWN。gRPC でない要求には、200 でない HTTP のステータスを返す
#[test]
fn b1021_grpc_failure_never_looks_like_a_success() {
    if no_runtime() {
        return;
    }
    let (up, seen) = testing::recording_h2_upstream(1);
    let good = move || backend(forward(up), &[]);
    crate::runtime::block_on(async move {
        for (code, status, plain) in [
            (7, 7, 403),
            (500, 2, 500),
            (0, 2, 500),
            (17, 2, 500),
            (16, 16, 500),
            (u32::MAX, 2, 500),
        ] {
            let f = || vec![injector(code, None)];
            let rule = ctx(grpc(&f(), first(vec![good()])));
            let split = random(vec![(good(), 0), (backend(None, &f()), 100)]);
            let share = ctx(grpc(&[], split));
            for c in [&rule, &share] {
                assert_eq!(call(c).await, grpc_failure(status), "{code}");
                let r = testing::h2_request(c, b"POST", false).await;
                assert_eq!(r.status, plain, "{code}");
            }
        }
        // 種類の無いバックエンド
        let c = ctx(grpc(&[], first(vec![backend(None, &[]), good()])));
        assert_eq!(call(&c).await, grpc_failure(2));
        assert!(seen.try_recv().is_err(), "reached the upstream");
        // 失敗の無いルート・外れた割合は届く（上流の応答は `grpc-status` を持たない 200）
        let c = ctx(grpc(&[injector(7, Some((0, 1)))], first(vec![good()])));
        assert_eq!(call(&c).await, (200, None, 1));
        assert!(seen.recv().unwrap().contains(&":path: /s/M".to_string()));
    });
}

/// 失敗の無いルートの行き先の形は変わらない（要求の道に、失敗のための分岐を足さない）
#[test]
fn b1021_routes_without_failures_keep_their_targets() {
    let good = |port: u16| backend(forward(([127, 0, 0, 1], port).into()), &[]);
    let target = |d| {
        let c = ctx(http(&[], d));
        let RouteRef::Inline(t) = &c.hcm.routes else {
            panic!("not an inline route table")
        };
        match &t.vhosts[0].routes[0].action {
            RouteAction::Forward(f) => match &f.target {
                ClusterTarget::Single(_) => "single".to_string(),
                ClusterTarget::Weighted { clusters, total } => {
                    format!("weighted {}/{total}", clusters[0].weight)
                }
                t => format!("{t:?}"),
            },
            a => format!("{a:?}"),
        }
    };
    assert_eq!(target(first(vec![good(1), good(2)])), "single");
    assert_eq!(target(random(vec![(good(1), 5)])), "single");
    let two = random(vec![(good(1), 5), (good(2), 3)]);
    assert_eq!(target(two), "weighted 5/8");
}

// ---------------------------------------------------------------------------
// opaque・TLS（接続を `conn::outbound` に通す）
// ---------------------------------------------------------------------------

/// L4 の上流: 相手が送り終えるまで読み、`tag` を付けて返す。受けた接続の数も返す
pub(super) fn echo(tag: u8) -> (SocketAddr, Arc<AtomicUsize>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let n = hits.clone();
    std::thread::spawn(move || {
        while let Ok((mut s, _)) = l.accept() {
            n.fetch_add(1, Ordering::SeqCst);
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = vec![tag];
            let _ = s.read_to_end(&mut buf);
            let _ = s.write_all(&buf);
        }
    });
    (addr, hits)
}

/// 宛先 `dst` へ 1 本繋いで `sent` を送り、閉じられるまでに返ってきたバイト。`half_close` なら、送り終えたら書く側を閉じる
pub(super) async fn dial(dst: SocketAddr, sent: &[u8], half_close: bool) -> Vec<u8> {
    dial_parts(dst, &[sent], half_close).await
}

/// [`dial`] の、`parts` を別々の TCP の区切りで送る版
async fn dial_parts(dst: SocketAddr, parts: &[&[u8]], half_close: bool) -> Vec<u8> {
    let cfg = Config::for_test("all-unauthenticated");
    let serve = |s, peer| async move { super::super::conn::outbound(&cfg, s, peer, dst).await };
    exchange(parts, half_close, serve).await
}

/// 接続を 1 本張って `serve` に渡し、`parts` を別々の TCP の区切りで送って、閉じられるまでに返ってきたバイト
pub(super) async fn exchange<F: std::future::Future<Output = ()>>(
    parts: &[&[u8]],
    half_close: bool,
    serve: impl FnOnce(crate::runtime::tcp::TcpStream, SocketAddr) -> F,
) -> Vec<u8> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, peer) = l.accept().unwrap();
    let parts: Vec<Vec<u8>> = parts.iter().map(|p| p.to_vec()).collect();
    let client = std::thread::spawn(move || {
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        c.set_nodelay(true).unwrap();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                std::thread::sleep(Duration::from_millis(30));
            }
            // 拒否された接続は、送っている間に閉じられていてもよい
            let _ = c.write_all(part);
        }
        if half_close {
            let _ = c.shutdown(std::net::Shutdown::Write);
        }
        let mut got = Vec::new();
        if let Err(e) = c.read_to_end(&mut got) {
            // 期限切れ（閉じられずに止まった）を、拒否と間違えない
            assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset);
        }
        got
    });
    serve(testing::rt(s), peer).await;
    while !client.is_finished() {
        crate::runtime::time::sleep(Duration::from_millis(1)).await;
    }
    client.join().unwrap()
}

pub(super) fn policy(kind: Option<p::outbound_protocol::Kind>) -> p::OutboundPolicy {
    p::OutboundPolicy {
        protocol: Some(p::OutboundProtocol { kind }),
        metadata: None,
    }
}

/// 宛先 `dst` の設定の置き場（在れば今の物）
pub(super) fn target(dst: SocketAddr) -> Arc<OutTarget> {
    let new = Arc::new(OutTarget {
        cfg: ArcSwapOption::empty(),
    });
    OUT.rcu(|m| {
        let mut m = (**m).clone();
        m.entry(dst).or_insert_with(|| new.clone());
        m
    });
    OUT.load().get(&dst).unwrap().clone()
}

/// 宛先 `dst` のポリシーを `kind` にする
pub(super) fn set_policy(dst: SocketAddr, kind: Option<p::outbound_protocol::Kind>) {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let oc = translate_outbound(&cfg, dst, &policy(kind)).unwrap();
    // 購読しないバックエンドを待って、接続を遅らせない
    assert!(backends_of(&oc).iter().all(|s| resolved(&s.name)));
    target(dst).cfg.store(Some(Arc::new(oc)));
}

/// ポリシー `kind` の宛先 `dst` へ `sent` を送って、返ってきたバイト
async fn l4(dst: SocketAddr, kind: p::outbound_protocol::Kind, sent: &[u8]) -> Vec<u8> {
    set_policy(dst, Some(kind));
    dial(dst, sent, true).await
}

pub(super) fn forbidden() -> Vec<u8> {
    field(2, b"")
}

/// `Invalid`（`message` = 1）
fn invalid() -> Vec<u8> {
    field(1, &field(1, b"Service not found"))
}

fn l4_rule(filters: &[Vec<u8>], backends: Option<p::Distribution>) -> p::OpaqueRule {
    p::OpaqueRule {
        backends,
        filters: filters
            .iter()
            .map(|f| p::OpaqueFilter::decode(&f[..]).unwrap())
            .collect(),
    }
}

fn opaque_route(rules: Vec<p::OpaqueRule>) -> p::OpaqueRoute {
    p::OpaqueRoute {
        metadata: None,
        rules,
    }
}

pub(super) fn opaque(
    filters: &[Vec<u8>],
    backends: Option<p::Distribution>,
) -> p::outbound_protocol::Kind {
    p::outbound_protocol::Kind::Opaque(p::OutboundOpaque {
        routes: vec![opaque_route(vec![l4_rule(filters, backends)])],
    })
}

/// `SniMatch`・`HostMatch`: `*.example.com` は接尾辞（`[com, example]`）、ほかは完全一致
pub(super) fn sni_match(host: &str) -> Vec<u8> {
    match host.strip_prefix("*.") {
        Some(s) => {
            let labels: Vec<u8> = s.rsplit('.').flat_map(|l| field(1, l.as_bytes())).collect();
            field(2, &labels)
        }
        None => field(1, host.as_bytes()),
    }
}

/// `TlsRoute`（`snis` = 2、`rules` = 3）
fn tls_route(snis: &[Vec<u8>], rule: p::OpaqueRule) -> p::TlsRoute {
    let mut wire: Vec<u8> = snis.iter().flat_map(|s| field(2, s)).collect();
    wire.extend(field(3, &rule.encode_to_vec()));
    p::TlsRoute::decode(&wire[..]).unwrap()
}

fn tls(routes: Vec<p::TlsRoute>) -> p::outbound_protocol::Kind {
    p::outbound_protocol::Kind::Tls(p::OutboundTls { routes })
}

/// 決め 1・3: 規則に `Forbidden`・`Invalid`・読めないフィルタの在るルートは、有効なバックエンド（元の宛先）が在っても閉じる
#[test]
fn b1021_denied_opaque_route_closes_the_connection() {
    if no_runtime() {
        return;
    }
    let (dst, hits) = echo(b'D');
    let to_dst = move || first(vec![backend(forward(dst), &[])]);
    crate::runtime::block_on(async move {
        for f in [forbidden(), invalid(), unknown_filter()] {
            let got = l4(dst, opaque(std::slice::from_ref(&f), to_dst()), b"ping").await;
            assert_eq!(got, b"", "{f:?}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0, "reached the destination");
        // 拒否の無い同じルートは届く
        assert_eq!(l4(dst, opaque(&[], to_dst()), b"ping").await, b"Dping");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    });
}

/// 決め 2・3: 無効なバックエンドは、重みの割合の接続を閉じる（有効なバックエンドへも、元の宛先へも送らない）
#[test]
fn b1021_invalid_opaque_backend_keeps_its_share_of_the_connections() {
    if no_runtime() {
        return;
    }
    let (dst, passed) = echo(b'D');
    let (up, hits) = echo(b'U');
    crate::runtime::block_on(async move {
        for bad in [
            backend(None, &[invalid()]),
            backend(None, &[]),
            backend(forward(up), &[unknown_filter()]),
            backend(forward(up), &[vec![0xff]]),
        ] {
            for bad_first in [false, true] {
                let split = |good: u32, share: u32| {
                    let mut v = vec![(backend(forward(up), &[]), good), (bad.clone(), share)];
                    if bad_first {
                        v.reverse();
                    }
                    opaque(&[], random(v))
                };
                let before = hits.load(Ordering::SeqCst);
                for (good, share) in [(0, 100), (0, 0)] {
                    for _ in 0..3 {
                        let got = l4(dst, split(good, share), b"ping").await;
                        assert_eq!(got, b"", "{bad:?}");
                    }
                }
                assert_eq!(hits.load(Ordering::SeqCst), before, "rebalanced");
                assert_eq!(l4(dst, split(100, 0), b"ping").await, b"Uping");
            }
        }
        // 半分ずつなら両方が出る（片方だけになる確率は 2^-39）
        let half = random(vec![
            (backend(forward(up), &[]), 50),
            (backend(None, &[invalid()]), 50),
        ]);
        set_policy(dst, Some(opaque(&[], half)));
        let (mut open, mut closed) = (0, 0);
        for _ in 0..40 {
            match &dial(dst, b"ping", true).await[..] {
                b"Uping" => open += 1,
                b"" => closed += 1,
                got => panic!("{got:?}"),
            }
        }
        assert!(open > 0 && closed > 0, "{open} open, {closed} closed");
        assert_eq!(passed.load(Ordering::SeqCst), 0, "passed through");
    });
}

/// 決め 4・6: 送り先の無い分配・使う規則の決まらないポリシー・種類の読めないポリシーは、元の宛先へ素通しにしない
#[test]
fn b1021_opaque_policy_without_a_usable_backend_does_not_pass_through() {
    if no_runtime() {
        return;
    }
    let (dst, passed) = echo(b'D');
    let good = move || backend(forward(dst), &[]);
    let bad = || backend(None, &[invalid()]);
    let rule = move || l4_rule(&[], first(vec![good()]));
    let empty = || {
        Some(p::Distribution {
            kind: Some(p::distribution::Kind::Empty(p::Empty {})),
        })
    };
    let routes = |routes| p::outbound_protocol::Kind::Opaque(p::OutboundOpaque { routes });
    crate::runtime::block_on(async move {
        for (name, kind) in [
            ("undefined port", Some(opaque(&[forbidden()], empty()))),
            ("empty", Some(opaque(&[], empty()))),
            ("no distribution", Some(opaque(&[], None))),
            ("no kind", Some(opaque(&[], Some(Default::default())))),
            ("no backends", Some(opaque(&[], random(vec![])))),
            (
                "all",
                Some(opaque(&[], random(vec![(bad(), 1), (bad(), 9)]))),
            ),
            ("first", Some(opaque(&[], first(vec![bad(), good()])))),
            ("no routes", Some(routes(vec![]))),
            ("no rules", Some(routes(vec![opaque_route(vec![])]))),
            (
                "two rules",
                Some(routes(vec![opaque_route(vec![rule(), rule()])])),
            ),
            (
                "two routes",
                Some(routes(vec![
                    opaque_route(vec![rule()]),
                    opaque_route(vec![rule()]),
                ])),
            ),
            (
                "detect without opaque",
                Some(p::outbound_protocol::Kind::Detect(Default::default())),
            ),
            ("unknown protocol", None),
        ] {
            set_policy(dst, kind);
            assert_eq!(dial(dst, b"ping", true).await, b"", "{name}");
        }
        assert_eq!(passed.load(Ordering::SeqCst), 0, "passed through");
    });
}

/// 決め 5: 接続の SNI に当たるルートのうち、完全一致 → 長い接尾辞 → 条件なしの順に選ぶ（ルートの並びに依らない）。ClientHello は
/// そのまま届く
#[test]
fn b1021_tls_route_is_chosen_by_the_sni() {
    if no_runtime() {
        return;
    }
    let (dst, _) = echo(b'D');
    let [exact, long, short] = b"ELS".map(|t| echo(t).0);
    let to = |a: SocketAddr| l4_rule(&[], first(vec![backend(forward(a), &[])]));
    let mut routes = vec![
        tls_route(&[], to(dst)),
        tls_route(
            &[sni_match("other.test"), sni_match("*.example.com")],
            to(short),
        ),
        tls_route(&[sni_match("*.eu.example.com")], to(long)),
        tls_route(&[sni_match("API.eu.example.com")], to(exact)),
    ];
    crate::runtime::block_on(async move {
        for _ in 0..2 {
            for (sni, want) in [
                ("api.eu.example.com", b'E'),
                ("Api.EU.example.COM", b'E'),
                ("api.eu.example.com.", b'E'),
                ("www.eu.example.com", b'L'),
                ("eu.example.com", b'S'),
                ("a.b.example.com", b'S'),
                ("other.test", b'S'),
                // `*.example.com` は、ラベルの境で 1 つ以上のラベルが要る
                ("example.com", b'D'),
                (".example.com", b'D'),
                ("badexample.com", b'D'),
                ("api.eu.example.com.evil.test", b'D'),
            ] {
                let hello = client_hello(Some(sni), &["h2"]);
                let got = l4(dst, tls(routes.clone()), &hello).await;
                assert_eq!(got.first(), Some(&want), "{sni:?}");
                assert_eq!(got[1..], hello, "{sni:?}: the ClientHello changed");
            }
            routes.reverse();
        }
    });
}

/// 決め 5: 同じ細かさの条件が重なれば、先のルート
#[test]
fn b1021_equal_sni_matches_use_the_first_route() {
    if no_runtime() {
        return;
    }
    let (dst, _) = echo(b'D');
    let (other, _) = echo(b'O');
    let to = |a: SocketAddr| l4_rule(&[], first(vec![backend(forward(a), &[])]));
    let hello = client_hello(Some("a.example.com"), &[]);
    crate::runtime::block_on(async move {
        for host in ["a.example.com", "*.example.com"] {
            let route = |a| tls_route(&[sni_match(host)], to(a));
            let got = l4(dst, tls(vec![route(other), route(dst)]), &hello).await;
            assert_eq!(got.first(), Some(&b'O'), "{host}");
            let got = l4(dst, tls(vec![route(dst), route(other)]), &hello).await;
            assert_eq!(got.first(), Some(&b'D'), "{host}");
        }
    });
}

/// 決め 1・5: `EgressNetwork` の `Deny` の既定のルート（条件なし・`Forbidden`）は、許可した SNI のほかを全部閉じる。`Allow` なら
/// 元の宛先へ届く。どのルートにも当たらない接続と、条件の読めないポリシーも閉じる
#[test]
fn b1021_denied_tls_connections_do_not_reach_the_destination() {
    if no_runtime() {
        return;
    }
    let (dst, passed) = echo(b'D');
    let (up, _) = echo(b'U');
    let to = |f: &[Vec<u8>], a: SocketAddr| l4_rule(f, first(vec![backend(forward(a), &[])]));
    let allowed = tls_route(&[sni_match("api.example.com")], to(&[], up));
    let hello = |sni| client_hello(sni, &[]);
    let refused: Vec<Vec<u8>> = vec![
        hello(Some("www.example.com")),
        hello(Some("")),
        hello(None),
        // 途中で切れた ClientHello・TLS でないバイト
        hello(Some("api.example.com"))[..40].to_vec(),
        b"ping".to_vec(),
        GET.to_vec(),
    ];
    crate::runtime::block_on(async move {
        let with = |default: Option<p::OpaqueRule>| {
            let mut v = vec![allowed.clone()];
            v.extend(default.map(|r| tls_route(&[], r)));
            tls(v)
        };
        for deny in [with(Some(to(&[forbidden()], dst))), with(None)] {
            for sent in &refused {
                let got = l4(dst, deny.clone(), sent).await;
                assert_eq!(got, b"", "{:?}", String::from_utf8_lossy(sent));
            }
            let got = l4(dst, deny, &hello(Some("api.example.com"))).await;
            assert_eq!(got.first(), Some(&b'U'));
        }
        // 無効なバックエンドのルートに当たった接続は、既定の許可のルートへ回らない
        let broken = tls_route(
            &[sni_match("api.example.com")],
            l4_rule(&[], random(vec![(backend(None, &[invalid()]), 1)])),
        );
        let allow = tls_route(&[], to(&[], dst));
        let kind = tls(vec![broken, allow.clone()]);
        let got = l4(dst, kind, &hello(Some("api.example.com"))).await;
        assert_eq!(got, b"");
        // 読めない条件（種類の無い `SniMatch`・空の名前）を飛ばして、許可のルートに当てない
        for m in [vec![], sni_match(""), field(2, b"")] {
            let kind = tls(vec![
                tls_route(std::slice::from_ref(&m), to(&[forbidden()], dst)),
                allow.clone(),
            ]);
            let got = l4(dst, kind, &hello(Some("api.example.com"))).await;
            assert_eq!(got, b"", "{m:?}");
        }
        assert_eq!(passed.load(Ordering::SeqCst), 0, "reached the destination");
        // `Allow` の既定のルート
        let got = l4(dst, with(Some(to(&[], dst))), &refused[0]).await;
        assert_eq!(got.first(), Some(&b'D'));
    });
}

/// 条件の無い許可の TLSRoute が当たるのは、SNI の在る TLS の接続だけ。TLS でないバイト・SNI の無い TLS を中継しない
#[test]
fn b1021_tls_route_without_snis_needs_a_tls_connection_with_an_sni() {
    if no_runtime() {
        return;
    }
    let (dst, passed) = echo(b'D');
    let allow = tls(vec![tls_route(
        &[],
        l4_rule(&[], first(vec![backend(forward(dst), &[])])),
    )]);
    let hello = |sni| client_hello(sni, &["h2"]);
    let mut not_a_name = hello(Some("a.example.com"));
    let at = memchr::memmem::find(&not_a_name, b"a.example.com").unwrap();
    not_a_name[at] = 0xff;
    crate::runtime::block_on(async move {
        for sent in [
            b"SSH-2.0-OpenSSH_9.6 Ubuntu\r\n".to_vec(),
            b"ping".to_vec(),
            GET.to_vec(),
            hello(None),
            hello(Some("")),
            hello(Some(".")),
            not_a_name,
            hello(Some("a.example.com"))[..40].to_vec(),
        ] {
            let got = l4(dst, allow.clone(), &sent).await;
            assert_eq!(got, b"", "{:?}", String::from_utf8_lossy(&sent));
        }
        assert_eq!(passed.load(Ordering::SeqCst), 0, "reached the destination");
        let sent = hello(Some("a.example.com"));
        let got = l4(dst, allow, &sent).await;
        assert_eq!((got[0], &got[1..]), (b'D', &sent[..]));
    });
}

/// 2 つの TCP の区切りに割れた ClientHello も SNI で選び、欠けず・重ならずに渡す
#[test]
fn b1021_split_client_hello_is_routed_by_its_sni() {
    if no_runtime() {
        return;
    }
    let (dst, _) = echo(b'D');
    let (up, _) = echo(b'U');
    let to = |a: SocketAddr| l4_rule(&[], first(vec![backend(forward(a), &[])]));
    let kind = tls(vec![
        tls_route(&[], to(dst)),
        tls_route(&[sni_match("api.example.com")], to(up)),
    ]);
    let hello = client_hello(Some("api.example.com"), &["h2"]);
    let name = memchr::memmem::find(&hello, b"api").unwrap();
    crate::runtime::block_on(async move {
        set_policy(dst, Some(kind));
        for at in [1, 5, 40, name + 2, hello.len() - 1] {
            let (a, b) = hello.split_at(at);
            let got = dial_parts(dst, &[a, b], true).await;
            assert_eq!(got.first(), Some(&b'U'), "{at}");
            assert_eq!(got[1..], hello, "{at}");
        }
    });
}

fn detect(h: &p::OutboundHttp, opaque: Option<p::OutboundOpaque>) -> p::outbound_protocol::Kind {
    p::outbound_protocol::Kind::Detect(p::OutboundDetect {
        timeout: None,
        opaque,
        http1: Some(h.clone()),
        http2: Some(h.clone()),
    })
}

/// 検出の在るポリシー。片方の規則が拒否で、もう片方は届く（HTTP は `up`、HTTP でない接続は `dst`）
fn detect_policy(http_denied: bool, up: SocketAddr, dst: SocketAddr) -> p::outbound_protocol::Kind {
    let (h, o) = if http_denied {
        (vec![injector(403, None)], vec![])
    } else {
        (vec![], vec![forbidden()])
    };
    let (p::outbound_protocol::Kind::Http1(h), p::outbound_protocol::Kind::Opaque(o)) = (
        http(&h, first(vec![backend(forward(up), &[])])),
        opaque(&o, first(vec![backend(forward(dst), &[])])),
    ) else {
        unreachable!()
    };
    detect(&h, Some(o))
}

/// 検出の在るポリシーで、どのメソッドの要求も・終わりの遠い要求行も HTTP のルートに従う（opaque のルートの許可でも拒否でもない）
#[test]
fn b1157_detected_http_does_not_depend_on_the_method() {
    if no_runtime() {
        return;
    }
    let (dst, passed) = echo(b'D');
    let (up, hits) = upstream();
    let req = |m: &str, path: &str| {
        format!("{m} {path} HTTP/1.1\r\nhost: svc\r\nconnection: close\r\n\r\n").into_bytes()
    };
    crate::runtime::block_on(async move {
        // HTTP だけを許した宛先へ届く
        set_policy(dst, Some(detect_policy(false, up, dst)));
        for m in ["GET", "PROPFIND", "BREW"] {
            let got = dial(dst, &req(m, "/"), false).await;
            assert!(got.starts_with(b"HTTP/1.1 200 "), "{m}: {got:?}");
            // メソッドの途中・後ろで割れても同じ
            let r = req(m, "/");
            let at = m.len() + 1;
            let got = dial_parts(dst, &[&r[..at], &r[at..]], false).await;
            assert!(got.starts_with(b"HTTP/1.1 200 "), "{m}: {got:?}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 6);
        assert_eq!(dial(dst, b"SSH-2.0-x y\r\n", true).await, b"");
        // HTTP を断る宛先では、opaque の許可を通って届かない
        set_policy(dst, Some(detect_policy(true, up, dst)));
        let long = format!("/{}", "a".repeat(20_000));
        for (m, path) in [("PROPFIND", "/"), ("BREW", "/"), ("GET", &long[..])] {
            let got = dial(dst, &req(m, path), false).await;
            assert!(got.starts_with(b"HTTP/1.1 403 "), "{m}: {got:?}");
        }
        let got = dial(
            dst,
            b"\r\nGET / HTTP/1.1\r\nhost: svc\r\nconnection: close\r\n\r\n",
            false,
        )
        .await;
        assert!(got.starts_with(b"HTTP/1.1 403 "), "{got:?}");
        assert_eq!(passed.load(Ordering::SeqCst), 0, "relayed as TCP");
        // HTTP でないバイト列は、許可の opaque のルートへそのまま届く
        for sent in [
            &b"SSH-2.0-OpenSSH_9.6 Ubuntu\r\n"[..],
            b"PROXY TCP4 192.0.2.1 192.0.2.2 1234 80\r\n",
            b"*1\r\n$4\r\nPING\r\n",
            b"J\x00\x00\x01\x85\xa6\xff\x01",
        ] {
            let got = dial(dst, sent, true).await;
            assert_eq!((got[0], &got[1..]), (b'D', sent));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 6);
    });
}

/// 検出から通した HTTP/2 の直の開始は HTTP のルートで届き、HTTP/1.1 の `CONNECT` は 400（どちらも L4 で中継しない）
#[test]
fn b1021_detected_h2_and_connect_are_not_relayed_as_tcp() {
    if no_runtime() {
        return;
    }
    let (dst, passed) = echo(b'D');
    let (up, seen) = testing::recording_h2_upstream(1);
    let h2 = move || {
        let cfg = Config::for_test("all-unauthenticated");
        let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let serve = move |s| async move { super::super::conn::outbound(&cfg, s, peer, dst).await };
        testing::h2_request_with(serve, b"GET", b"/h2", b"svc", &[])
    };
    crate::runtime::block_on(async move {
        set_policy(dst, Some(detect_policy(false, up, dst)));
        assert_eq!(h2().await.status, 200);
        assert!(seen.recv().unwrap().contains(&":path: /h2".to_string()));
        set_policy(dst, Some(detect_policy(true, up, dst)));
        assert_eq!(h2().await.status, 403);
        let req = b"CONNECT example.com:443 HTTP/1.1\r\nhost: example.com:443\r\n\r\n";
        let got = dial(dst, req, false).await;
        assert!(got.starts_with(b"HTTP/1.1 400 "), "{got:?}");
        assert!(seen.try_recv().is_err(), "reached the upstream");
        assert_eq!(passed.load(Ordering::SeqCst), 0, "relayed as TCP");
    });
}

/// GRPCRoute の一致の条件（`service` か `method` が空なら、その条件なし）
fn rpc(service: &str, method: &str) -> p::GrpcRouteMatch {
    p::GrpcRouteMatch {
        rpc: Some(p::GrpcRpcMatch {
            service: service.into(),
            method: method.into(),
        }),
        headers: Vec::new(),
    }
}

/// GRPCRoute の規則（一致の条件・フィルタ・行き先）
type GrpcRule = (Vec<p::GrpcRouteMatch>, Vec<Vec<u8>>, SocketAddr);

/// 規則を 1 つずつ持つ GRPCRoute のポリシー
fn grpc_rules(rules: Vec<GrpcRule>) -> p::outbound_protocol::Kind {
    let route = |(matches, filters, to): GrpcRule| p::OutboundGrpcRoute {
        rules: vec![p::OutboundGrpcRule {
            matches,
            filters: filters
                .iter()
                .map(|f| p::GrpcFilter::decode(&f[..]).unwrap())
                .collect(),
            backends: first(vec![backend(forward(to), &[])]),
            ..Default::default()
        }],
        ..Default::default()
    };
    p::outbound_protocol::Kind::Grpc(p::OutboundGrpc {
        routes: rules.into_iter().map(route).collect(),
        failure_accrual: None,
    })
}

/// `matches` の在る GRPCRoute の規則は POST にだけ当たる。無い規則は、どのメソッドにも当たる（linkerd2-proxy と同じ）
#[test]
fn b1158_grpc_matches_apply_to_post_only() {
    if no_runtime() {
        return;
    }
    let (up, seen) = testing::recording_h2_upstream(1);
    crate::runtime::block_on(async move {
        for m in [
            rpc("s", "M"),
            rpc("s", ""),
            rpc("", "M"),
            rpc("", ""),
            Default::default(),
        ] {
            let allow = (vec![m.clone()], vec![], up);
            let deny = (vec![], vec![injector(7, None)], up);
            let denied = ctx(grpc_rules(vec![allow.clone(), deny]));
            let alone = ctx(grpc_rules(vec![allow]));
            for method in [&b"GET"[..], b"PUT"] {
                for (c, want) in [(&denied, 403), (&alone, 404)] {
                    let r = testing::h2_request_to(c, method, b"/s/M", &[]).await;
                    assert_eq!(r.status, want, "{method:?} {m:?}");
                }
            }
            assert!(seen.try_recv().is_err(), "reached the upstream");
        }
        let c = ctx(grpc_rules(vec![
            (vec![rpc("s", "M")], vec![], up),
            (vec![], vec![injector(7, None)], up),
        ]));
        assert_eq!(call(&c).await, (200, None, 1));
        let (up, _seen) = testing::recording_h2_upstream(1);
        let any = ctx(grpc_rules(vec![(vec![], vec![], up)]));
        let r = testing::h2_request_to(&any, b"GET", b"/s/M", &[]).await;
        assert_eq!(r.status, 200);
    });
}

/// メソッドの条件は、規則の並びを変えない: 条件の無い規則と、条件の空の規則は、先の物。ヘッダの条件の在る規則が先
#[test]
fn b1158_the_method_condition_does_not_change_the_order() {
    if no_runtime() {
        return;
    }
    let up: SocketAddr = "192.0.2.9:80".parse().unwrap();
    let code = move |m: Vec<p::GrpcRouteMatch>, code| (m, vec![injector(code, None)], up);
    let with_header = p::GrpcRouteMatch {
        rpc: None,
        headers: vec![p::HeaderMatch {
            name: "content-type".into(),
            value: Some(p::header_match::Value::Exact(b"application/grpc".to_vec())),
        }],
    };
    crate::runtime::block_on(async move {
        for (rules, want) in [
            (vec![code(vec![], 3), code(vec![Default::default()], 5)], 3),
            (vec![code(vec![Default::default()], 5), code(vec![], 3)], 5),
            (vec![code(vec![], 3), code(vec![with_header], 5)], 5),
            (
                vec![code(vec![rpc("s", "")], 3), code(vec![rpc("s", "M")], 5)],
                5,
            ),
        ] {
            let c = ctx(grpc_rules(rules));
            assert_eq!(call(&c).await, grpc_failure(want));
        }
    });
}

/// 決め 4: HTTP のポリシーの宛先への、HTTP でない接続。検出の在るポリシーは opaque のルートに従い、HTTP だけのポリシーは元の宛先へ
/// 素通しにしない。どのメソッドも HTTP として届く
#[test]
fn b1021_http_policy_does_not_pass_other_protocols_through() {
    if no_runtime() {
        return;
    }
    let (dst, passed) = echo(b'D');
    let (up, _) = upstream();
    let (p::outbound_protocol::Kind::Http1(h), p::outbound_protocol::Kind::Opaque(deny)) = (
        http(&[], first(vec![backend(forward(up), &[])])),
        opaque(&[forbidden()], first(vec![backend(forward(dst), &[])])),
    ) else {
        unreachable!()
    };
    let detect = |opaque| detect(&h, opaque);
    let hello = client_hello(Some("www.example.com"), &["h2"]);
    let req = |m: &str| format!("{m} / HTTP/1.1\r\nhost: svc\r\nconnection: close\r\n\r\n");
    let http_only = p::outbound_protocol::Kind::Http1(h.clone());
    let kinds = [
        ("deny", detect(Some(deny))),
        ("detect without opaque", detect(None)),
        ("HTTP only", http_only.clone()),
    ];
    crate::runtime::block_on(async move {
        for (name, kind) in kinds {
            assert_eq!(l4(dst, kind, &hello).await, b"", "{name}");
            let got = dial(dst, req("GET").as_bytes(), false).await;
            assert!(got.starts_with(b"HTTP/1.1 200 "), "{name}: {got:?}");
        }
        set_policy(dst, Some(http_only));
        let got = dial(dst, req("PROPFIND").as_bytes(), false).await;
        assert!(got.starts_with(b"HTTP/1.1 200 "), "{got:?}");
        let got = dial(dst, b"\x00\x01ping\r\n\r\n", false).await;
        assert!(got.starts_with(b"HTTP/1.1 400 "), "{got:?}");
        assert_eq!(passed.load(Ordering::SeqCst), 0, "passed through");
    });
}

/// 決め 4: 最初に届いたポリシーが読めなければ閉じる（素通しの設定の後でも）。読めるポリシーの後の更新でも同じ（B-1033）
#[test]
fn b1021_unreadable_outbound_policy_does_not_pass_through() {
    if no_runtime() {
        return;
    }
    let (dst, passed) = echo(b'D');
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let unreadable = policy(Some(p::outbound_protocol::Kind::Http1(p::OutboundHttp {
        routes: vec![p::OutboundHttpRoute {
            rules: vec![p::OutboundHttpRule {
                matches: vec![p::HttpRouteMatch {
                    path: Some(p::PathMatch {
                        kind: Some(p::path_match::Kind::Regex("(".into())),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
        failure_accrual: None,
    })));
    let allow = policy(Some(opaque(&[], first(vec![backend(forward(dst), &[])]))));
    crate::runtime::block_on(async move {
        let t = target(dst);
        let through = OutCfg::Opaque(forward_tcp(&cfg, dst));
        for before in [None, Some(Arc::new(through))] {
            t.cfg.store(before);
            apply_outbound(&cfg, dst, &t, &unreadable);
            assert_eq!(dial(dst, b"ping", true).await, b"");
        }
        assert_eq!(passed.load(Ordering::SeqCst), 0, "passed through");
        apply_outbound(&cfg, dst, &t, &allow);
        assert_eq!(dial(dst, b"ping", true).await, b"Dping");
        apply_outbound(&cfg, dst, &t, &unreadable);
        assert_eq!(dial(dst, b"ping", true).await, b"");
        apply_outbound(&cfg, dst, &t, &allow);
        assert_eq!(dial(dst, b"ping", true).await, b"Dping");
    });
}

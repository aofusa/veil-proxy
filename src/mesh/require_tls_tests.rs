//! 平文の要求を HTTPS へ回す仮想ホスト（`VirtualHost.require_tls`。Istio の Gateway の `httpsRedirect`。B-1022）と、クライアントの
//! 書いた転送系のヘッダを信頼しない受け口（B-1086）の試験。設定は RDS のバイト列から始め、実際の要求の応答と、上流に届いた
//! ヘッダを見る

use super::l7::ConnCtx;
use super::model::*;
use super::route_condition_tests::{cat, f, get, n, no_runtime, prefix};
use super::testing::{self, Mesh, Opts};
use super::xds::{proto as p, translate};
use bytes::Bytes;
use prost::Message as _;
use std::sync::Arc;

const NONE: i64 = 0;
const EXTERNAL_ONLY: i64 = 1;
const ALL: i64 = 2;

/// 仮想ホスト（ドメイン・`require_tls` の値）の RDS の表。どのホストも `/direct` で始まるルート（200 を直接返す）だけを持つ
fn table(hosts: &[(&str, i64)]) -> Result<RouteTable, String> {
    let route = f(3, cat(&[f(1, prefix("/direct")), f(7, n(1, 200))]));
    let mut rc = f(1, "rc");
    for (domain, require_tls) in hosts {
        let vh = cat(&[
            f(1, *domain),
            f(2, *domain),
            route.clone(),
            n(4, *require_tls),
        ]);
        rc.extend(f(2, vh));
    }
    let rc = p::RouteConfiguration::decode(&rc[..]).unwrap();
    translate::route_table(&rc, &mut super::state::Registry::default())
}

/// 受け口の形（veil が TLS を終端したか・`use_remote_address`・`xff_num_trusted_hops`）
type Port = (bool, bool, u32);
/// 手前に信頼するプロキシの無いゲートウェイ
const EDGE: Port = (false, true, 0);
const EDGE_TLS: Port = (true, true, 0);
/// 手前に信頼するプロキシが 1 段在るゲートウェイ
const BEHIND_PROXY: Port = (false, true, 1);
const BEHIND_PROXY_TLS: Port = (true, true, 1);
/// サイドカー
const SIDECAR: Port = (false, false, 0);
const SIDECAR_TLS: Port = (true, false, 0);

fn mesh_with(port: Port, mut t: RouteTable, o: Opts) -> Mesh {
    let forwards = o.upstream.is_some();
    let mut m = testing::mesh(o);
    let ctx: &mut ConnCtx = Arc::get_mut(&mut m.ctx).unwrap();
    ctx.tls = port.0;
    let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
    hcm.use_remote_address = port.1;
    hcm.xff_num_trusted_hops = port.2;
    if forwards {
        let RouteRef::Inline(r) = &mut hcm.routes else {
            unreachable!()
        };
        t.vhosts[0].routes = std::mem::take(&mut Arc::get_mut(r).unwrap().vhosts[0].routes);
    }
    hcm.routes = RouteRef::Inline(Arc::new(t));
    m
}

/// 応答（ステータス・`location`・本文の長さ）
type Got = (u16, Option<String>, usize);

fn got(status: u16, headers: &[(Bytes, Bytes)], body: &[u8]) -> Got {
    let location = testing::values(headers, "location");
    assert!(location.len() < 2, "{location:?}");
    (
        status,
        location
            .first()
            .map(|v| String::from_utf8_lossy(v).into_owned()),
        body.len(),
    )
}

async fn h1(m: &Mesh, req: Vec<u8>) -> Got {
    let r = testing::h1_exchange(&m.ctx, &[Box::leak(req.into_boxed_slice())]).await;
    got(r[0].status, &r[0].headers, &r[0].body)
}

fn redirect(to: &str) -> Got {
    (301, Some(to.into()), 0)
}

/// `require_tls` は NONE と ALL だけを受ける。評価できない値（EXTERNAL_ONLY・未知）は、その仮想ホストだけを
/// 閉じる（黙って NONE と読むと、平文のまま中継する）
#[test]
fn b1022_unevaluable_require_tls_closes_the_virtual_host() {
    let build = |hosts: &[(&str, i64)]| {
        let (t, notes) = super::httpcore::collect_notes(|| table(hosts));
        (t.unwrap(), notes.closed_summary())
    };
    for ok in [NONE, ALL] {
        assert_eq!(build(&[("*", ok)]).1, None, "{ok}");
    }
    for (bad, reason) in [
        (EXTERNAL_ONLY, "EXTERNAL_ONLY"),
        (3, "unknown require_tls value 3"),
        (-1, "unknown require_tls value -1"),
    ] {
        let (t, e) = build(&[("svc", bad), ("other", ALL)]);
        let e = e.expect("closed");
        assert!(e.contains(reason) && e.contains("vhost svc"), "{bad}: {e}");
        let status = |i: usize| match t.vhosts[i].routes[0].action {
            RouteAction::Direct { status, .. } => status,
            _ => 0,
        };
        assert_eq!([status(0), status(1)], [500, 200], "{bad}");
        // 閉じたホストは、https へ回さずに断る
        assert!(!t.vhosts[0].require_tls && t.vhosts[1].require_tls, "{bad}");
    }
}

/// 平文で届いた要求は 301 で回し、上流へは何も送らない。TLS で届いたかは、クライアントの接続を直に受けるゲートウェイでは veil の
/// 受けた接続だけで決まり（`x-forwarded-proto: https` を付けても外せない）、手前にプロキシが在る形ではその値で決まる
#[test]
fn b1022_plaintext_requests_are_redirected_not_forwarded() {
    if no_runtime() {
        return;
    }
    const HTTP: &[&str] = &["http"];
    const HTTPS: &[&str] = &["https"];
    // 受け口・受けた `x-forwarded-proto` の行・回すか
    const CASES: &[(Port, &[&str], bool)] = &[
        (EDGE, &[], true),
        (EDGE, HTTPS, true),
        (EDGE, &["https", "https"], true),
        (EDGE_TLS, &[], false),
        (EDGE_TLS, HTTP, false),
        (BEHIND_PROXY, &[], true),
        (BEHIND_PROXY, HTTPS, false),
        (BEHIND_PROXY, &["HTTPS"], false),
        (BEHIND_PROXY, &["https", "http"], true),
        (BEHIND_PROXY, &["http", "https"], true),
        (BEHIND_PROXY, &["https, http"], true),
        (BEHIND_PROXY_TLS, &[], false),
        (BEHIND_PROXY_TLS, HTTP, true),
        (SIDECAR, &[], true),
        (SIDECAR, HTTPS, false),
        (SIDECAR_TLS, &[], false),
        (SIDECAR_TLS, HTTP, true),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for &(port, protos, redirected) in CASES {
            let want = if redirected {
                redirect("https://svc/a/b?x=1")
            } else {
                (200, None, 5)
            };
            let opts = |addr| Opts {
                upstream: Some(addr),
                proto: UpstreamProto::Http2,
                ..Opts::default()
            };
            let (addr, seen) = testing::recording_h2_upstream(1);
            let m = mesh_with(port, table(&[("*", ALL)]).unwrap(), opts(addr));
            let lines: String = protos
                .iter()
                .map(|v| format!("x-forwarded-proto: {v}\r\n"))
                .collect();
            let over_h1 = h1(&m, get("/a/b?x=1", &lines)).await;
            let fields: Vec<(&[u8], &[u8])> = protos
                .iter()
                .map(|v| (&b"x-forwarded-proto"[..], v.as_bytes()))
                .collect();
            let r = testing::h2_request_to(&m.ctx, b"GET", b"/a/b?x=1", &fields).await;
            let over_h2 = got(r.status, &r.headers, &r.body);
            let forwarded = seen.try_iter().count();
            let want_forwarded = if redirected { 0 } else { 2 };
            if (&over_h1, &over_h2, forwarded) != (&want, &want, want_forwarded) {
                wrong.push(format!(
                    "{port:?} {protos:?}: {over_h1:?} {over_h2:?}, forwarded {forwarded}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 回すのはルートの照合より前（当たるルートが無くても 301）。TLS で届いた同じ要求は、今までどおりルートで決まる
#[test]
fn b1022_redirect_comes_before_the_routes() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let t = || table(&[("*", ALL)]).unwrap();
        let plain = mesh_with(EDGE, t(), Opts::default());
        let tls = mesh_with(EDGE_TLS, t(), Opts::default());
        assert_eq!(
            h1(&plain, get("/none", "")).await,
            redirect("https://svc/none")
        );
        assert_eq!(h1(&tls, get("/none", "")).await.0, 404);
        assert_eq!(h1(&tls, get("/direct", "")).await.0, 200);
        // ルートの無い仮想ホスト（回すだけの server）
        let mut empty = t();
        empty.vhosts[0].routes.clear();
        let m = mesh_with(EDGE, empty, Opts::default());
        assert_eq!(h1(&m, get("/", "")).await, redirect("https://svc/"));
        // gRPC の要求も HTTP の 301
        let r = testing::h2_request(&plain.ctx, b"POST", true).await;
        assert_eq!(got(r.status, &r.headers, &r.body), redirect("https://svc/"));
    });
}

/// 回すのは `require_tls` の在る仮想ホストだけ。ほかのホストの平文の要求は、今までどおり通す
#[test]
fn b1022_other_virtual_hosts_still_take_plaintext() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let t = table(&[("a.example", ALL), ("*", NONE)]).unwrap();
        let m = mesh_with(EDGE, t, Opts::default());
        let req = |host: &str| format!("GET /direct HTTP/1.1\r\nhost: {host}\r\n\r\n").into_bytes();
        assert_eq!(
            h1(&m, req("A.example")).await,
            redirect("https://A.example/direct")
        );
        assert_eq!(h1(&m, req("b.example")).await, (200, None, 0));
    });
}

/// `Location` は平文の既定のポート `:80` を落とし、ほかのポートは残す
#[test]
fn b1022_redirect_drops_the_default_http_port() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let m = mesh_with(EDGE, table(&[("*", ALL)]).unwrap(), Opts::default());
        let mut wrong = Vec::new();
        for (host, to) in [
            ("svc", "https://svc/direct"),
            ("svc:80", "https://svc/direct"),
            ("svc:8080", "https://svc:8080/direct"),
            ("[::1]:80", "https://[::1]/direct"),
            ("[::1]", "https://[::1]/direct"),
        ] {
            let req = format!("GET /direct HTTP/1.1\r\nhost: {host}\r\n\r\n");
            let r = h1(&m, req.into_bytes()).await;
            if r != redirect(to) {
                wrong.push((host, r));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 256 バイトを超える Host も、大小文字を区別せずに仮想ホストを選ぶ（大文字を混ぜて `require_tls` の在る仮想ホストから `*` へ
/// 逃げられない）
#[test]
fn b1136_long_host_is_matched_without_case() {
    let long = "A".repeat(300);
    let mut t = table(&[
        ("*.example.com", ALL),
        ("pre.*", ALL),
        (&format!("{}.example.net", long.to_ascii_lowercase()), ALL),
        ("*", NONE),
    ])
    .unwrap();
    // Istio の Gateway の表と同じく、Host のポートは照合に使わない
    t.ignore_port = true;
    let mut wrong = Vec::new();
    for host in [
        format!("{long}.EXAMPLE.COM"),
        format!("{long}.Example.com:8080"),
        format!("PRE.{long}"),
        format!("{long}.EXAMPLE.NET"),
    ] {
        let vh = t.select_vhost(host.as_bytes()).unwrap();
        if !vh.require_tls {
            wrong.push((host, vh.name.clone()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let other = format!("{long}.EXAMPLE.ORG");
    assert_eq!(t.select_vhost(other.as_bytes()).unwrap().name, "*");
}

/// UTF-8 でないバイトを含む Host も、ワイルドカードの仮想ホストに当たる（`*` へ落ちない）
#[test]
fn b1136_non_utf8_host_still_matches_the_wildcard() {
    let mut t = table(&[("*.example.com", ALL), ("pre.*", ALL), ("*", NONE)]).unwrap();
    t.ignore_port = true;
    for host in [
        &b"\xff.EXAMPLE.com"[..],
        b"\xff.example.com:80",
        b"pre.\xff",
    ] {
        let vh = t.select_vhost(host).unwrap();
        assert!(vh.require_tls, "{host:?} -> {}", vh.name);
    }
}

/// `Location` を作れない要求（Host が無い・ホストとして読めない・`OPTIONS *`）は 400。中継もしない
#[test]
fn b1022_requests_without_a_usable_target_get_a_400() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let m = mesh_with(EDGE, table(&[("*", ALL)]).unwrap(), Opts::default());
        let mut wrong = Vec::new();
        for (req, want) in [
            ("GET /direct HTTP/1.1\r\n\r\n", 400),
            ("GET /direct HTTP/1.1\r\nhost:\r\n\r\n", 400),
            (
                "GET /direct HTTP/1.1\r\nhost: svc@evil.example\r\n\r\n",
                400,
            ),
            ("GET /direct HTTP/1.1\r\nhost: evil.example/x\r\n\r\n", 400),
            ("OPTIONS * HTTP/1.1\r\nhost: svc\r\n\r\n", 400),
            ("GET /direct HTTP/1.1\r\nhost: svc:8080\r\n\r\n", 301),
        ] {
            let r = h1(&m, req.as_bytes().to_vec()).await;
            if r.0 != want || (want == 400 && r.1.is_some()) {
                wrong.push((req, r));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

// ---------------------------------------------------------------------------
// B-1086: 転送系のヘッダ
// ---------------------------------------------------------------------------

/// 次の段へ渡すヘッダのうち、クライアントが書いた転送系の物。直に受けるゲートウェイは捨てて、`x-forwarded-proto` を接続の実際の
/// 方式 1 つにする。手前のプロキシを信頼する受け口・サイドカーは、受けたまま渡す
#[test]
fn b1086_gateway_does_not_pass_on_forwarding_headers_of_the_client() {
    if no_runtime() {
        return;
    }
    let sent: &[(&str, &str)] = &[
        ("x-real-ip", "9.9.9.9"),
        ("x-forwarded-proto", "ftp"),
        ("x-other", "1"),
        ("x-forwarded-proto", "ftp"),
        ("forwarded", "for=9.9.9.9;proto=https"),
        ("x-envoy-external-address", "9.9.9.9"),
        ("x-envoy-internal", "true"),
    ];
    let kept: Vec<String> = sent.iter().map(|(k, v)| format!("{k}: {v}")).collect();
    let own = |proto: &str| {
        vec![
            "x-other: 1".to_string(),
            format!("x-forwarded-proto: {proto}"),
        ]
    };
    let cases = [
        (EDGE, own("http")),
        (EDGE_TLS, own("https")),
        (BEHIND_PROXY, kept.clone()),
        (BEHIND_PROXY_TLS, kept.clone()),
        (SIDECAR, kept),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (port, want) in cases {
            let (addr, seen) = testing::recording_h2_upstream(1);
            let m = mesh_with(
                port,
                table(&[("*", NONE)]).unwrap(),
                Opts {
                    upstream: Some(addr),
                    proto: UpstreamProto::Http2,
                    ..Opts::default()
                },
            );
            let lines: String = sent.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
            assert_eq!(h1(&m, get("/", &lines)).await.0, 200);
            let fields: Vec<(&[u8], &[u8])> = sent
                .iter()
                .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
                .collect();
            let r = testing::h2_request_to(&m.ctx, b"GET", b"/", &fields).await;
            assert_eq!(r.status, 200);
            for from in ["HTTP/1.1", "HTTP/2"] {
                let mut fields = seen
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                fields.retain(|l| sent.iter().any(|(k, _)| l.starts_with(&format!("{k}: "))));
                if fields != want {
                    wrong.push((port, from, fields));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 直に受けるゲートウェイでは、認可の規則が見る `x-forwarded-proto` も接続の実際の方式（書き換えても省いても外せない）
#[test]
fn b1086_rules_see_the_scheme_of_the_connection() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let mut got = Vec::new();
        for port in [EDGE, EDGE_TLS] {
            let deny_plaintext = HttpFilterCfg::Rbac(Arc::new(RbacCfg {
                action: RbacAction::Deny,
                policies: vec![(
                    "p".into(),
                    RbacPolicy {
                        permissions: vec![RbacPermission::Header(HeaderMatch {
                            name: "x-forwarded-proto".into(),
                            kind: HeaderMatchKind::Str(StringMatcher {
                                pattern: StrMatch::Exact("http".into()),
                                ignore_case: false,
                            }),
                            invert: false,
                            treat_missing_as_empty: false,
                        })],
                        principals: vec![RbacPrincipal::Any],
                    },
                )],
                shadow: false,
            }));
            let opts = Opts {
                filters: vec![deny_plaintext],
                ..Opts::default()
            };
            let m = mesh_with(port, table(&[("*", NONE)]).unwrap(), opts);
            for line in [
                "",
                "x-forwarded-proto: https\r\n",
                "x-forwarded-proto: http\r\n",
            ] {
                got.push(h1(&m, get("/direct", line)).await.0);
            }
        }
        assert_eq!(got, [403, 403, 403, 200, 200, 200]);
    });
}

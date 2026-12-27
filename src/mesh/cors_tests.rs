//! CORS の指定の在るルートの応答と preflight の試験（B-1194・B-1195・B-1196）。どれも実際の要求を送り、クライアントが受けた
//! 応答で見る

use super::model::*;
use super::testing::{self, values, Mesh, Opts};
use bytes::Bytes;
use std::net::SocketAddr;
use std::sync::Arc;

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

const ALLOWED: &[u8] = b"https://a.example";
const UPSTREAM_ORIGIN: &[u8] = b"https://upstream.example";

/// `https://a.example` だけを許し、資格情報と `x-expose` を許す指定
fn policy() -> CorsCfg {
    CorsCfg {
        allow_origins: vec![StringMatcher::exact("https://a.example")],
        allow_any_origin: false,
        allow_methods: Bytes::from_static(b"GET"),
        allow_headers: Bytes::new(),
        expose_headers: Bytes::from_static(b"x-expose"),
        max_age: Bytes::new(),
        allow_credentials: true,
        forward_unmatched_preflights: true,
    }
}

/// ルートに `cors` を持つメッシュ
fn mesh(cors: CorsCfg, upstream: SocketAddr, proto: UpstreamProto) -> Mesh {
    let mut m = testing::mesh(Opts {
        filters: vec![HttpFilterCfg::Cors],
        upstream: Some(upstream),
        proto,
        ..Opts::default()
    });
    let ctx = Arc::get_mut(&mut m.ctx).unwrap();
    let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
    let RouteRef::Inline(t) = &mut hcm.routes else {
        unreachable!()
    };
    Arc::get_mut(t).unwrap().vhosts[0].routes[0].cors = Some(Arc::new(cors));
    m
}

/// 上流も CORS のヘッダを返す HTTP/1.1 の代わり
fn h1_cors_upstream() -> SocketAddr {
    testing::upstream(
        8,
        Some(
            b"HTTP/1.1 200 OK\r\naccess-control-allow-origin: https://upstream.example\r\n\
              access-control-allow-credentials: true\r\naccess-control-expose-headers: x-up\r\n\
              vary: accept-encoding\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        ),
    )
}

/// 応答の CORS のヘッダと `vary`（`[allow-origin, allow-credentials, expose-headers, vary]`）
fn cors_headers(headers: &[(Bytes, Bytes)]) -> [Vec<&[u8]>; 4] {
    [
        values(headers, "access-control-allow-origin"),
        values(headers, "access-control-allow-credentials"),
        values(headers, "access-control-expose-headers"),
        values(headers, "vary"),
    ]
}

/// B-1194: origin が合えば veil のヘッダが上流の同じ名前に置き換わる（値は 1 つ）。合わない・`Origin` が無い要求の応答は
/// 上流のヘッダのまま。どれにも `vary: origin` を足す。下流と上流の HTTP/1.1・HTTP/2 の 4 つの中継で同じ
#[test]
fn b1194_cors_headers_replace_the_upstream_ones() {
    if no_runtime() {
        return;
    }
    for proto in [UpstreamProto::Http1, UpstreamProto::Http2] {
        let addr = match proto {
            UpstreamProto::Http2 => testing::h2_upstream(8),
            _ => h1_cors_upstream(),
        };
        let m = mesh(policy(), addr, proto);
        crate::runtime::block_on(async move {
            let allowed: [Vec<&[u8]>; 4] = [
                vec![ALLOWED],
                vec![b"true"],
                vec![b"x-expose"],
                vec![b"accept-encoding", b"origin"],
            ];
            let untouched: [Vec<&[u8]>; 4] = [
                vec![UPSTREAM_ORIGIN],
                vec![b"true"],
                vec![b"x-up"],
                vec![b"accept-encoding", b"origin"],
            ];
            for (req, want) in [
                (
                    &b"GET /cors HTTP/1.1\r\nhost: svc\r\norigin: https://a.example\r\n\r\n"[..],
                    &allowed,
                ),
                (
                    b"GET /cors HTTP/1.1\r\nhost: svc\r\norigin: https://b.example\r\n\r\n",
                    &untouched,
                ),
                (b"GET /cors HTTP/1.1\r\nhost: svc\r\n\r\n", &untouched),
            ] {
                let r = testing::h1_exchange(&m.ctx, &[req]).await.remove(0);
                assert_eq!(r.status, 200, "h1 {proto:?} {r:?}");
                assert_eq!(&cors_headers(&r.headers), want, "h1 {proto:?} {r:?}");
            }
            for (origin, want) in [
                (Some(ALLOWED), &allowed),
                (Some(&b"https://b.example"[..]), &untouched),
                (None, &untouched),
            ] {
                let headers: Vec<(&[u8], &[u8])> =
                    origin.iter().map(|o| (&b"origin"[..], *o)).collect();
                let r = testing::h2_request_to(&m.ctx, b"GET", b"/cors", &headers).await;
                assert_eq!(r.status, 200, "h2 {proto:?}");
                assert_eq!(
                    &cors_headers(&r.headers),
                    want,
                    "h2 {proto:?} {:?}",
                    r.headers
                );
            }
        });
    }
}

/// B-1194: 資格情報を許さない指定は、上流の `allow-credentials` も残さない（veil の付けた origin の許可と組にしない）。
/// `expose_headers` が無ければ上流の物が残る
#[test]
fn b1194_upstream_credentials_do_not_survive_a_policy_without_them() {
    if no_runtime() {
        return;
    }
    let cors = CorsCfg {
        allow_credentials: false,
        expose_headers: Bytes::new(),
        ..policy()
    };
    let m = mesh(cors, h1_cors_upstream(), UpstreamProto::Http1);
    crate::runtime::block_on(async move {
        let req = b"GET /cors HTTP/1.1\r\nhost: svc\r\norigin: https://a.example\r\n\r\n";
        let r = testing::h1_exchange(&m.ctx, &[req]).await.remove(0);
        let want: [Vec<&[u8]>; 4] = [
            vec![ALLOWED],
            vec![],
            vec![b"x-up"],
            vec![b"accept-encoding", b"origin"],
        ];
        assert_eq!(cors_headers(&r.headers), want, "{r:?}");
    });
}

/// 上流が `vary` に `Origin`（大小は問わない）か `*` を持てば足さない。origin を許さない指定は何も足さない
#[test]
fn b1194_vary_origin_is_added_only_when_missing() {
    if no_runtime() {
        return;
    }
    let listed = testing::upstream(
        1,
        Some(b"HTTP/1.1 200 OK\r\nvary: accept, Origin\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"),
    );
    let star = testing::upstream(
        1,
        Some(b"HTTP/1.1 200 OK\r\nvary: *\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"),
    );
    let none = testing::upstream(
        1,
        Some(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"),
    );
    let no_origins = CorsCfg {
        allow_origins: Vec::new(),
        ..policy()
    };
    let cases: [(Mesh, Vec<&[u8]>); 3] = [
        (
            mesh(policy(), listed, UpstreamProto::Http1),
            vec![b"accept, Origin"],
        ),
        (mesh(policy(), star, UpstreamProto::Http1), vec![b"*"]),
        (mesh(no_origins, none, UpstreamProto::Http1), vec![]),
    ];
    crate::runtime::block_on(async move {
        for (m, want) in &cases {
            let req = b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n";
            let r = testing::h1_exchange(&m.ctx, &[req]).await.remove(0);
            assert_eq!(&values(&r.headers, "vary"), want, "{r:?}");
        }
    });
}

/// B-1195: 合わない preflight を渡さない指定なら、veil が許可のヘッダの無い 403 で答える（上流へ届けば 200 と本文 `hello`）。
/// 合う preflight・preflight でない要求は指定によらず同じ。指定が無ければ上流へ渡す
#[test]
fn b1195_unmatched_preflight_is_not_forwarded_when_disabled() {
    if no_runtime() {
        return;
    }
    for forward in [false, true] {
        let cors = CorsCfg {
            forward_unmatched_preflights: forward,
            ..policy()
        };
        let m = mesh(cors, testing::h2_upstream(8), UpstreamProto::Http2);
        crate::runtime::block_on(async move {
            // (状態, 上流が答えた, 許可の origin)
            let unmatched: (u16, bool, Vec<&[u8]>) = if forward {
                (200, true, vec![])
            } else {
                (403, false, vec![])
            };
            for (req, want) in [
                (
                    &b"OPTIONS / HTTP/1.1\r\nhost: svc\r\norigin: https://b.example\r\n\
                       access-control-request-method: GET\r\n\r\n"[..],
                    unmatched.clone(),
                ),
                (
                    b"OPTIONS / HTTP/1.1\r\nhost: svc\r\norigin: https://a.example\r\n\
                      access-control-request-method: GET\r\n\r\n",
                    (200, false, vec![ALLOWED]),
                ),
                (
                    b"OPTIONS / HTTP/1.1\r\nhost: svc\r\norigin: https://b.example\r\n\r\n",
                    (200, true, vec![]),
                ),
                (
                    b"GET / HTTP/1.1\r\nhost: svc\r\norigin: https://b.example\r\n\
                      access-control-request-method: GET\r\n\r\n",
                    (200, true, vec![]),
                ),
            ] {
                let r = testing::h1_exchange(&m.ctx, &[req]).await.remove(0);
                let got = (
                    r.status,
                    memchr::memmem::find(&r.body, b"hello").is_some(),
                    values(&r.headers, "access-control-allow-origin"),
                );
                assert_eq!(got, want, "h1 forward={forward} {r:?}");
            }
            let headers: [(&[u8], &[u8]); 2] = [
                (b"origin", b"https://b.example"),
                (b"access-control-request-method", b"GET"),
            ];
            let r = testing::h2_request_to(&m.ctx, b"OPTIONS", b"/", &headers).await;
            let got = (
                r.status,
                r.body == b"hello",
                values(&r.headers, "access-control-allow-origin"),
            );
            assert_eq!(got, unmatched, "h2 forward={forward} {:?}", r.headers);
        });
    }
}

/// B-1196: どの origin も許す指定は、照合を回さずに要求の origin をそのまま返す（資格情報つきでも `*` は返さない）
#[test]
fn b1196_any_origin_is_reflected() {
    if no_runtime() {
        return;
    }
    let cors = CorsCfg {
        allow_origins: Vec::new(),
        allow_any_origin: true,
        ..policy()
    };
    let m = mesh(cors, h1_cors_upstream(), UpstreamProto::Http1);
    crate::runtime::block_on(async move {
        for req in [
            &b"OPTIONS /cors HTTP/1.1\r\nhost: svc\r\norigin: https://c.example\r\n\
               access-control-request-method: GET\r\n\r\n"[..],
            b"GET /cors HTTP/1.1\r\nhost: svc\r\norigin: https://c.example\r\n\r\n",
        ] {
            let r = testing::h1_exchange(&m.ctx, &[req]).await.remove(0);
            assert_eq!(r.status, 200, "{r:?}");
            let got = cors_headers(&r.headers);
            assert_eq!(got[0], [&b"https://c.example"[..]], "{r:?}");
            assert_eq!(got[1], [&b"true"[..]], "{r:?}");
        }
    });
}

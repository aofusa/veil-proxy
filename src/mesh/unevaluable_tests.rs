//! 評価できない値（UTF-8 でないヘッダ・アドレスとして読めない `X-Forwarded-For` の項目）に認可・ルートの判定が依る要求を断る
//! ことの試験（B-1071・B-1072）。どれも実際の要求を送り、応答のステータスで見る

use super::l7::ConnCtx;
use super::model::*;
use super::testing::{self, Mesh, Opts};
use bytes::Bytes;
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

/// 200 を直接返すルートだけのメッシュ（接続の相手は 127.0.0.1）
fn mesh(filters: Vec<HttpFilterCfg>) -> Mesh {
    testing::mesh(Opts {
        filters,
        direct: Some((200, b"ok")),
        ..Opts::default()
    })
}

fn hcm(m: &mut Mesh) -> &mut HttpCm {
    let ctx: &mut ConnCtx = Arc::get_mut(&mut m.ctx).unwrap();
    Arc::get_mut(&mut ctx.hcm).unwrap()
}

/// 条件 1 つ（permission と principal の AND）だけの認可
fn rbac(action: RbacAction, p: RbacPermission, id: RbacPrincipal) -> Vec<HttpFilterCfg> {
    vec![HttpFilterCfg::Rbac(Arc::new(RbacCfg {
        action,
        policies: vec![(
            "p".into(),
            RbacPolicy {
                permissions: vec![p],
                principals: vec![id],
            },
        )],
        shadow: false,
    }))]
}

/// 要求を 1 つずつ別の接続で送ったときのステータス
async fn statuses(m: &Mesh, reqs: &[&'static [u8]]) -> Vec<u16> {
    let mut out = Vec::new();
    for &r in reqs {
        out.push(testing::h1_exchange(&m.ctx, &[r]).await[0].status);
    }
    out
}

// ---------------------------------------------------------------------------
// B-1071: X-Forwarded-For
// ---------------------------------------------------------------------------

fn remote_ip(cidr: &str, len: u8) -> RbacPrincipal {
    RbacPrincipal::RemoteIp(Cidr {
        addr: cidr.parse().unwrap(),
        len,
    })
}

/// `remote_ip` の規則 1 つの認可と、信頼する段の数を持つメッシュ
fn by_remote_ip(action: RbacAction, id: RbacPrincipal, use_remote: bool, hops: u32) -> Mesh {
    let mut m = mesh(rbac(action, RbacPermission::Any, id));
    let h = hcm(&mut m);
    h.use_remote_address = use_remote;
    h.xff_num_trusted_hops = hops;
    m
}

const XFF_BAD_THEN_CLIENT: &[u8] =
    b"GET / HTTP/1.1\r\nhost: svc\r\nx-forwarded-for: \xff, 1.2.3.4\r\n\r\n";
const XFF_BAD_THEN_CLIENT_AND_FRONT: &[u8] =
    b"GET / HTTP/1.1\r\nhost: svc\r\nx-forwarded-for: \xff, 1.2.3.4, 10.0.0.5\r\n\r\n";

/// 左の項目に UTF-8 でないバイトを入れても、前段が足した利用者のアドレスで判定する（以前は接続の相手 = 前段のアドレスに
/// なり、DENY の `remoteIpBlocks` が外れ、内部の網の ALLOW に外の利用者が当たった）
#[test]
fn b1071_junk_left_entry_does_not_hide_the_client() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let mut got = Vec::new();
        for (use_remote, hops, req) in [
            (false, 0, XFF_BAD_THEN_CLIENT),
            (true, 1, XFF_BAD_THEN_CLIENT),
            (false, 1, XFF_BAD_THEN_CLIENT_AND_FRONT),
            (true, 2, XFF_BAD_THEN_CLIENT_AND_FRONT),
        ] {
            let deny = by_remote_ip(RbacAction::Deny, remote_ip("1.2.3.4", 32), use_remote, hops);
            // 接続の相手（前段）は 127.0.0.1
            let internal = by_remote_ip(
                RbacAction::Allow,
                remote_ip("127.0.0.0", 8),
                use_remote,
                hops,
            );
            let client = by_remote_ip(
                RbacAction::Allow,
                remote_ip("1.2.3.4", 32),
                use_remote,
                hops,
            );
            got.push((
                use_remote,
                hops,
                statuses(&deny, &[req]).await[0],
                statuses(&internal, &[req]).await[0],
                statuses(&client, &[req]).await[0],
            ));
        }
        assert_eq!(
            got,
            [
                (false, 0, 403, 403, 200),
                (true, 1, 403, 403, 200),
                (false, 1, 403, 403, 200),
                (true, 2, 403, 403, 200),
            ],
            "(use_remote_address, hops, DENY client, ALLOW internal, ALLOW client)"
        );
    });
}

/// 選んだ項目がアドレスとして読めなければ、`remote_ip` の規則の向きによらず 403（接続の相手で判定しない）。IP の規則の無い
/// 認可は、その要求を今までどおり通す
#[test]
fn b1071_unreadable_selected_entry_is_denied_in_every_direction() {
    if no_runtime() {
        return;
    }
    let reqs: [&'static [u8]; 3] = [
        b"GET / HTTP/1.1\r\nhost: svc\r\nx-forwarded-for: 1.2.3.4, \xff\r\n\r\n",
        b"GET / HTTP/1.1\r\nhost: svc\r\nx-forwarded-for: 1.2.3.4, unknown\r\n\r\n",
        b"GET / HTTP/1.1\r\nhost: svc\r\nx-forwarded-for: 1.2.3.4, 10.0.0.5:99999\r\n\r\n",
    ];
    crate::runtime::block_on(async move {
        let not = |id| RbacPrincipal::Not(Box::new(id));
        let mut wrong = Vec::new();
        for (what, action, id, want) in [
            ("deny", RbacAction::Deny, remote_ip("1.2.3.4", 32), 403),
            ("allow", RbacAction::Allow, remote_ip("127.0.0.0", 8), 403),
            (
                "deny not",
                RbacAction::Deny,
                not(remote_ip("127.0.0.0", 8)),
                403,
            ),
            (
                "allow not",
                RbacAction::Allow,
                not(remote_ip("1.2.3.4", 32)),
                403,
            ),
            ("no ip rule", RbacAction::Allow, RbacPrincipal::Any, 200),
        ] {
            let m = by_remote_ip(action, id, false, 0);
            let got = statuses(&m, &reqs).await;
            if got != [want; 3] {
                wrong.push((what, got));
            }
        }
        assert!(wrong.is_empty(), "wrong: {wrong:?}");
    });
}

/// ゲートウェイ（`use_remote_address`）が上流へ送る `X-Forwarded-For` はいつも 1 行で、右端の項目は接続の相手。行を残すと、最初の
/// 行だけ（または最後の行だけ）を読む相手には、利用者の書いた値が右端として届く（B-1081）。次の段のメッシュが選ぶ項目も見る
#[test]
fn b1081_gateway_sends_one_forwarded_for_line_ending_with_the_peer() {
    if no_runtime() {
        return;
    }
    // 受けた行・上流へ送る行・次の段が選ぶ利用者のアドレス（信頼する段の数 0 と 1。`-` は次の段の接続の相手）
    type Case = (&'static [&'static str], &'static str, [&'static str; 2]);
    let cases: &[Case] = &[
        (&[], "127.0.0.1", ["127.0.0.1", "-"]),
        (&["9.9.9.9"], "9.9.9.9, 127.0.0.1", ["127.0.0.1", "9.9.9.9"]),
        (
            &["9.9.9.9", "1.1.1.1"],
            "9.9.9.9, 1.1.1.1, 127.0.0.1",
            ["127.0.0.1", "1.1.1.1"],
        ),
        (
            &["9.9.9.9", "8.8.8.8, 7.7.7.7", "1.1.1.1"],
            "9.9.9.9, 8.8.8.8, 7.7.7.7, 1.1.1.1, 127.0.0.1",
            ["127.0.0.1", "1.1.1.1"],
        ),
        // 空の行
        (&[""], ", 127.0.0.1", ["127.0.0.1", "-"]),
        (&["", ""], ", 127.0.0.1", ["127.0.0.1", "-"]),
        (
            &["", "1.1.1.1"],
            "1.1.1.1, 127.0.0.1",
            ["127.0.0.1", "1.1.1.1"],
        ),
        (
            &["9.9.9.9", ""],
            "9.9.9.9, 127.0.0.1",
            ["127.0.0.1", "9.9.9.9"],
        ),
        // 末尾の `,`・空白
        (
            &["1.1.1.1,"],
            "1.1.1.1,, 127.0.0.1",
            ["127.0.0.1", "1.1.1.1"],
        ),
        (
            &["9.9.9.9 , ", "1.1.1.1,"],
            "9.9.9.9 ,, 1.1.1.1,, 127.0.0.1",
            ["127.0.0.1", "1.1.1.1"],
        ),
    ];
    crate::runtime::block_on(async move {
        let next_peer: std::net::IpAddr = "10.9.9.9".parse().unwrap();
        for (lines, want, want_client) in cases {
            let (addr, seen) = testing::recording_h2_upstream(1);
            let mut m = testing::mesh(Opts {
                upstream: Some(addr),
                proto: UpstreamProto::Http2,
                ..Opts::default()
            });
            hcm(&mut m).use_remote_address = true;
            let mut req = String::from("GET / HTTP/1.1\r\nhost: svc\r\n");
            for l in *lines {
                req.push_str(&format!("x-forwarded-for: {l}\r\nx-other: 1\r\n"));
            }
            req.push_str("\r\n");
            let got = statuses(&m, &[Box::leak(req.into_bytes().into_boxed_slice())]).await;
            assert_eq!(got, [200], "{lines:?}");
            let fields = seen
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let sent: Vec<&str> = fields
                .iter()
                .filter_map(|f| f.strip_prefix("x-forwarded-for: "))
                .collect();
            assert_eq!(sent, [*want], "{lines:?}");
            // ほかのヘッダは減らない
            let other = fields.iter().filter(|f| *f == "x-other: 1").count();
            assert_eq!(other, lines.len(), "{lines:?}");
            let next = [(
                Bytes::from_static(b"x-forwarded-for"),
                Bytes::copy_from_slice(sent[0].as_bytes()),
            )];
            let client =
                [0, 1].map(
                    |hops| match super::l7::client_address(next_peer, &next, false, hops) {
                        Ok(ip) if ip == next_peer => "-".to_string(),
                        Ok(ip) => ip.to_string(),
                        Err(Unevaluable) => "?".to_string(),
                    },
                );
            assert_eq!(client, *want_client, "{lines:?}");
        }
    });
}

// ---------------------------------------------------------------------------
// B-1072: 正規表現 × UTF-8 でない値
// ---------------------------------------------------------------------------

/// 2 行目の値が UTF-8 でない `x-role`（最初の行だけを読むアプリには `admin` が届く）
const ROLE_ADMIN_AND_JUNK: &[u8] =
    b"GET / HTTP/1.1\r\nhost: svc\r\nx-role: admin\r\nx-role: \xff\r\n\r\n";
const ROLE_ADMIN: &[u8] = b"GET / HTTP/1.1\r\nhost: svc\r\nx-role: admin\r\n\r\n";
const ROLE_CAFE: &[u8] = b"GET / HTTP/1.1\r\nhost: svc\r\nx-role: caf\xc3\xa9\r\n\r\n";
const NO_ROLE: &[u8] = b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n";
const ROLES: [&[u8]; 4] = [ROLE_ADMIN, ROLE_CAFE, NO_ROLE, ROLE_ADMIN_AND_JUNK];

/// `x-role` を正規表現 `.*admin.*` で見る条件
fn role(invert: bool) -> HeaderMatch {
    HeaderMatch {
        name: "x-role".into(),
        kind: HeaderMatchKind::Str(StringMatcher {
            pattern: StrMatch::Regex(FullRegex::new(".*admin.*").unwrap()),
            ignore_case: false,
        }),
        invert,
        treat_missing_as_empty: false,
    }
}

/// ヘッダの正規表現の規則は、値が UTF-8 でない要求を、向き（DENY・ALLOW・否定・`invert_match`）によらず 403 で断る。正しい
/// UTF-8 の値と、ヘッダの無い要求の結果は変わらない
#[test]
fn b1072_header_regex_rule_denies_unevaluable_values_in_every_direction() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        use RbacAction::{Allow, Deny};
        let perm = |i| RbacPermission::Header(role(i));
        let not = |p| RbacPermission::Not(Box::new(p));
        let id = |i| RbacPrincipal::Header(role(i));
        let not_id = |p| RbacPrincipal::Not(Box::new(p));
        let any = || RbacPermission::Any;
        let all = || RbacPrincipal::Any;
        // admin・café・ヘッダ無し・UTF-8 でない値
        let cases = [
            ("DENY", rbac(Deny, perm(false), all()), [403, 200, 200, 403]),
            (
                "ALLOW",
                rbac(Allow, perm(false), all()),
                [200, 403, 403, 403],
            ),
            (
                "DENY not_rule",
                rbac(Deny, not(perm(false)), all()),
                [200, 403, 403, 403],
            ),
            (
                "ALLOW not_rule",
                rbac(Allow, not(perm(false)), all()),
                [403, 200, 200, 403],
            ),
            (
                "DENY invert_match",
                rbac(Deny, perm(true), all()),
                [200, 403, 200, 403],
            ),
            (
                "ALLOW invert_match",
                rbac(Allow, perm(true), all()),
                [403, 200, 403, 403],
            ),
            (
                "DENY principal",
                rbac(Deny, any(), id(false)),
                [403, 200, 200, 403],
            ),
            (
                "ALLOW not_id",
                rbac(Allow, any(), not_id(id(false))),
                [403, 200, 200, 403],
            ),
        ];
        let mut wrong = Vec::new();
        for (what, filters, want) in cases {
            let got = statuses(&mesh(filters), &ROLES).await;
            if got != want {
                wrong.push((what, got, want));
            }
        }
        assert!(wrong.is_empty(), "(rule, got, want): {wrong:?}");
    });
}

/// 200 を返す `/` のルートの前に、`strict`（条件だけ。直接の 403）を置いたルートの表
fn strict_route(strict: impl FnOnce(&mut MeshRoute)) -> Mesh {
    let mut m = mesh(Vec::new());
    let RouteRef::Inline(t) = &mut hcm(&mut m).routes else {
        unreachable!()
    };
    let mut r = MeshRoute {
        name: "strict".into(),
        path: PathMatch::Any,
        case_sensitive: true,
        headers: Vec::new(),
        query: Vec::new(),
        rare: None,
        grpc_only: false,
        action: RouteAction::Direct {
            status: 403,
            body: Bytes::new(),
        },
        request_ops: HeaderOps::default(),
        response_ops: HeaderOps::default(),
        operation: Bytes::new(),
        fault: None,
        cors: None,
        rbac: None,
        failures: Vec::new(),
    };
    strict(&mut r);
    Arc::get_mut(t).unwrap().vhosts[0].routes.insert(0, r);
    m
}

/// ルートのヘッダの正規表現を評価できない要求は、次のルートへ進まず 400
#[test]
fn b1072_unevaluable_route_header_is_a_400_not_the_next_route() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let m = strict_route(|r| r.headers = vec![role(false)]);
        assert_eq!(statuses(&m, &ROLES).await, [403, 200, 200, 400]);
        let m = strict_route(|r| r.headers = vec![role(true)]);
        // ヘッダの無い要求は、値の照合の `invert_match` でも一致しない（`treat_missing_header_as_empty` 無し）
        assert_eq!(statuses(&m, &ROLES).await, [200, 403, 200, 400], "inverted");
    });
}

/// ルート単位の認可（Linkerd の HTTPRoute の AuthorizationPolicy の形）も、評価できない値で 403。ルートとその認可だけを見る
/// 判定（管理ポート）も断る
#[test]
fn b1072_route_level_authorization_refuses_unevaluable_values() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let HttpFilterCfg::Rbac(not_admin) = rbac(
            RbacAction::Allow,
            RbacPermission::Header(role(true)),
            RbacPrincipal::Any,
        )
        .remove(0) else {
            unreachable!()
        };
        let by_authorization = strict_route(|r| {
            r.action = RouteAction::Direct {
                status: 200,
                body: Bytes::new(),
            };
            r.rbac = Some(not_admin);
        });
        assert_eq!(
            statuses(&by_authorization, &ROLES).await,
            [403, 200, 403, 403]
        );
        let by_route = strict_route(|r| r.headers = vec![role(false)]);
        let junk = [
            (Bytes::from_static(b"x-role"), Bytes::from_static(b"admin")),
            (Bytes::from_static(b"x-role"), Bytes::from_static(b"\xff")),
        ];
        let guest = [(Bytes::from_static(b"x-role"), Bytes::from_static(b"guest"))];
        for m in [&by_authorization, &by_route] {
            let authorized = |headers| {
                let req = super::l7::ReqView {
                    method: b"GET",
                    path: b"/",
                    authority: b"svc",
                    headers,
                    scheme: b"http",
                };
                super::l7::route_authorized(&m.ctx, &req)
            };
            assert!(authorized(&guest[..]));
            assert!(!authorized(&junk[..]));
        }
    });
}

/// HTTP/2 の要求も同じ（認可は 403・ルートは 400。gRPC の要求には `grpc-status` で返す）
#[test]
fn b1072_http2_requests_are_refused_too() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let h: [(&[u8], &[u8]); 3] = [
            (b"content-type", b"application/grpc"),
            (b"x-role", b"admin"),
            (b"x-role", b"\xff"),
        ];
        let deny = mesh(rbac(
            RbacAction::Deny,
            RbacPermission::Header(role(false)),
            RbacPrincipal::Any,
        ));
        let route = strict_route(|r| r.headers = vec![role(false)]);
        let mut got = Vec::new();
        for m in [&deny, &route] {
            for h in [&h[..], &h[1..]] {
                let r = testing::h2_request_to(&m.ctx, b"GET", b"/", h).await;
                let grpc = testing::values(&r.headers, "grpc-status")
                    .first()
                    .map(|v| String::from_utf8_lossy(v).into_owned());
                got.push((r.status, grpc));
            }
        }
        assert_eq!(
            got,
            [
                (200, Some("7".to_string())),
                (403, None),
                (200, Some("3".to_string())),
                (400, None)
            ]
        );
    });
}

const OK_PATH_JUNK: &[u8] =
    b"GET /ok HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-forwarded-for: \xff\r\n\r\n";
const ADMIN_PATH_JUNK: &[u8] =
    b"GET /admin HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-forwarded-for: \xff\r\n\r\n";

fn path(p: &str) -> StringMatcher {
    StringMatcher {
        pattern: StrMatch::Prefix(p.into()),
        ignore_case: false,
    }
}

/// 評価できない値が、評価**されなかった**条件（先に結果が決まった AND・OR・前のポリシー）に在る要求は、今までどおり通る（逆の順は
/// [`b1072_verdict_does_not_depend_on_the_written_order`]）
#[test]
fn b1072_unevaluated_branches_do_not_matter() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let reqs = [OK_PATH_JUNK, ADMIN_PATH_JUNK];
        let any = || RbacPrincipal::Any;
        let role = || RbacPermission::Header(role(false));
        let ip = || remote_ip("1.2.3.4", 32);
        let two = |action, first: &str, second: RbacPolicy| {
            let first = RbacPolicy {
                permissions: vec![RbacPermission::Path(path(first))],
                principals: vec![RbacPrincipal::Any],
            };
            vec![HttpFilterCfg::Rbac(Arc::new(RbacCfg {
                action,
                policies: vec![("a".into(), first), ("b".into(), second)],
                shadow: false,
            }))]
        };
        let cases = [
            (
                "DENY and(path, role)",
                rbac(
                    RbacAction::Deny,
                    RbacPermission::And(vec![RbacPermission::Path(path("/admin")), role()]),
                    any(),
                ),
                [200, 403],
            ),
            (
                "ALLOW or(path, role)",
                rbac(
                    RbacAction::Allow,
                    RbacPermission::Or(vec![RbacPermission::Path(path("/ok")), role()]),
                    any(),
                ),
                [200, 403],
            ),
            (
                "DENY path + remote_ip",
                rbac(RbacAction::Deny, RbacPermission::Path(path("/admin")), ip()),
                [200, 403],
            ),
            (
                "ALLOW principals or(path, remote_ip)",
                rbac(
                    RbacAction::Allow,
                    RbacPermission::Any,
                    RbacPrincipal::Or(vec![RbacPrincipal::Path(path("/ok")), ip()]),
                ),
                [200, 403],
            ),
            (
                "ALLOW earlier policy",
                two(
                    RbacAction::Allow,
                    "/ok",
                    RbacPolicy {
                        permissions: vec![role()],
                        principals: vec![any()],
                    },
                ),
                [200, 403],
            ),
        ];
        let mut wrong = Vec::new();
        for (what, filters, want) in cases {
            let got = statuses(&mesh(filters), &reqs).await;
            if got != want {
                wrong.push((what, got, want));
            }
        }
        assert!(wrong.is_empty(), "(rule, got, want): {wrong:?}");
        // ルート: 先の条件（パス）で外れたルートのヘッダは見ない
        let m = strict_route(|r| {
            r.path = PathMatch::Prefix("/admin".into());
            r.headers = vec![self::role(false)];
        });
        assert_eq!(statuses(&m, &reqs).await, [200, 400], "route");
        // 前のルートに当たった要求は、後ろのルートの条件を見ない
        let mut m = strict_route(|r| r.headers = vec![self::role(false)]);
        let RouteRef::Inline(t) = &mut hcm(&mut m).routes else {
            unreachable!()
        };
        Arc::get_mut(t).unwrap().vhosts[0].routes.reverse();
        assert_eq!(statuses(&m, &reqs).await, [200, 200], "earlier route");
    });
}

/// 判定だけの認可（shadow・LOG）は、評価できない値でも断らない
#[test]
fn b1072_dry_run_and_log_policies_never_deny() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        for (action, shadow) in [
            (RbacAction::Deny, true),
            (RbacAction::Allow, true),
            (RbacAction::Log, false),
        ] {
            let mut f = rbac(
                action,
                RbacPermission::Header(role(false)),
                RbacPrincipal::Any,
            );
            let HttpFilterCfg::Rbac(r) = &mut f[0] else {
                unreachable!()
            };
            Arc::get_mut(r).unwrap().shadow = shadow;
            let got = statuses(&mesh(f), &[ROLE_ADMIN_AND_JUNK]).await;
            assert_eq!(got, [200], "{action:?} shadow={shadow}");
        }
    });
}

/// 応答の印: 評価できない値に依る拒否は `IH` で、普通の拒否の `RBAC` と見分けられる
#[test]
// 理由付き allow: 試験のアクセスログのファイルを消す（データプレーンの外）
#[allow(clippy::disallowed_methods)]
fn b1072_refusals_carry_their_own_response_flag() {
    if no_runtime() {
        return;
    }
    let log = testing::access_log_path("b1072");
    let mut m = testing::mesh(Opts {
        filters: rbac(
            RbacAction::Deny,
            RbacPermission::Header(role(false)),
            RbacPrincipal::Any,
        ),
        direct: Some((200, b"ok")),
        ..Opts::default()
    });
    hcm(&mut m).access_logs = vec![Arc::new(super::accesslog::AccessLogCfg {
        path: log.to_string_lossy().into_owned(),
        format: super::accesslog::Format::Text(super::accesslog::parse_format(
            "%RESPONSE_CODE% %RESPONSE_FLAGS% %RESPONSE_CODE_DETAILS%\n",
        )),
    })];
    crate::runtime::block_on(async move {
        let got = statuses(&m, &[ROLE_ADMIN, ROLE_ADMIN_AND_JUNK]).await;
        assert_eq!(got, [403, 403]);
    });
    let lines = testing::access_log_lines(&log, 2);
    let _ = std::fs::remove_file(&log);
    assert_eq!(
        lines,
        [
            "403 RBAC rbac_access_denied_matched_policy[none]",
            "403 IH unevaluable_header_value"
        ]
    );
}

/// フォルトの注入の条件を評価できない要求も 400（注入を外れさせない）
#[test]
fn b1072_unevaluable_fault_header_is_a_400() {
    if no_runtime() {
        return;
    }
    let mut m = testing::mesh(Opts {
        direct: Some((200, b"ok")),
        abort: Some(418),
        ..Opts::default()
    });
    let RouteRef::Inline(t) = &mut hcm(&mut m).routes else {
        unreachable!()
    };
    let fault = &mut Arc::get_mut(t).unwrap().vhosts[0].routes[0].fault;
    *fault = Some(Arc::new(FaultCfg {
        delay: None,
        abort_http: Some((418, 1_000_000)),
        abort_grpc: None,
        headers: vec![role(false)],
    }));
    crate::runtime::block_on(async move {
        assert_eq!(statuses(&m, &ROLES).await, [418, 200, 200, 400]);
    });
}

// ---------------------------------------------------------------------------
// 3 値の論理: 断るのは、判定が評価できない値に依って変わり得るときだけ
// ---------------------------------------------------------------------------

/// AND・OR の 3 値の表（長さ 3 までの全部の並び）。期待値は定義から作る: 評価できない値のそれぞれを真・偽のどちらに置き換えても
/// 同じ結果ならその結果、変わるなら評価できない
#[test]
fn b1072_and_or_follow_three_valued_logic_in_any_order() {
    const V: [Matched; 3] = [Ok(true), Ok(false), Err(Unevaluable)];
    let expected = |list: &[Matched], two: &dyn Fn(&[bool]) -> bool| -> Matched {
        let mut seen = [false; 2];
        for bits in 0..1u32 << list.len() {
            let filled: Vec<bool> = list
                .iter()
                .enumerate()
                .map(|(i, v)| v.unwrap_or(bits & (1 << i) != 0))
                .collect();
            seen[two(&filled) as usize] = true;
        }
        match seen {
            [true, true] => Err(Unevaluable),
            [_, t] => Ok(t),
        }
    };
    let mut lists: Vec<Vec<Matched>> = vec![Vec::new()];
    let mut i = 0;
    while i < lists.len() {
        if lists[i].len() < 3 {
            for v in V {
                let mut l = lists[i].clone();
                l.push(v);
                lists.push(l);
            }
        }
        i += 1;
    }
    assert_eq!(lists.len(), 1 + 3 + 9 + 27);
    for l in &lists {
        let all = expected(l, &|v| v.iter().all(|&x| x));
        let any = expected(l, &|v| v.iter().any(|&x| x));
        assert_eq!(match_all(l, |v| *v), all, "AND {l:?}");
        assert_eq!(match_any(l, |v| *v), any, "OR {l:?}");
        if let [a, b] = l[..] {
            assert_eq!(match_both(a, || b), all, "both {l:?}");
        }
    }
}

/// `x-forwarded-for` の選ぶ項目が読めず、`x-role` が UTF-8 でない要求（パスだけが違う）
const HEALTHZ_JUNK: &[u8] =
    b"GET /healthz HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-forwarded-for: 1.2.3.4, unknown\r\n\r\n";
const OTHER_JUNK: &[u8] =
    b"GET /other HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-forwarded-for: 1.2.3.4, unknown\r\n\r\n";

fn policy(p: RbacPermission, id: RbacPrincipal) -> RbacPolicy {
    RbacPolicy {
        permissions: vec![p],
        principals: vec![id],
    }
}

fn policies(action: RbacAction, list: Vec<RbacPolicy>) -> Vec<HttpFilterCfg> {
    // 名前は並びの順（設定の変換は名前の順に並べる）
    let policies = ('a'..).map(String::from).zip(list).collect();
    vec![HttpFilterCfg::Rbac(Arc::new(RbacCfg {
        action,
        policies,
        shadow: false,
    }))]
}

/// 認可の結果は、ポリシーの名前（= 並ぶ順）・条件を書いた順に依らない。ほかの条件だけで決まる要求は、評価できない値が在っても
/// 決まったとおりに扱い、決まらない要求だけを断る
#[test]
fn b1072_verdict_does_not_depend_on_the_written_order() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        use RbacAction::{Allow, Deny};
        type Perm = RbacPermission;
        type Id = RbacPrincipal;
        let healthz = || Perm::Path(path("/healthz"));
        let other = || Perm::Path(path("/other"));
        let junk = || Perm::Header(role(false));
        let ip = || remote_ip("1.2.3.4", 32);
        let id_healthz = || Id::Path(path("/healthz"));
        let id_other = || Id::Path(path("/other"));
        let ordered = |swap: bool, mut v: Vec<Perm>| {
            if swap {
                v.reverse();
            }
            v
        };
        let ordered_id = |swap: bool, mut v: Vec<Id>| {
            if swap {
                v.reverse();
            }
            v
        };
        let not = |p| Perm::Not(Box::new(p));
        let not_id = |p| Id::Not(Box::new(p));
        let mut wrong = Vec::new();
        for swap in [false, true] {
            let mut two = vec![policy(Perm::Any, ip()), policy(healthz(), Id::Any)];
            let mut two_deny = vec![policy(junk(), id_other()), policy(healthz(), Id::Any)];
            let mut none_true = vec![policy(Perm::Any, ip()), policy(healthz(), id_other())];
            if swap {
                two.reverse();
                two_deny.reverse();
                none_true.reverse();
            }
            let or_lists = RbacPolicy {
                permissions: ordered(swap, vec![junk(), healthz()]),
                principals: ordered_id(swap, vec![ip(), id_healthz()]),
            };
            // 列は /healthz・/other
            let cases = [
                ("ALLOW policies", policies(Allow, two), [200, 403]),
                // 前のポリシーは「評価できない かつ 偽」= 偽、後ろは真 → 403。/other は前が評価できない → 403
                ("DENY policies", policies(Deny, two_deny), [403, 403]),
                // 真のポリシーが無く、評価できない物が在る
                ("ALLOW none true", policies(Allow, none_true), [403, 403]),
                (
                    "ALLOW permissions/principals lists",
                    policies(Allow, vec![or_lists]),
                    [200, 403],
                ),
                (
                    "DENY and_rules",
                    rbac(
                        Deny,
                        Perm::And(ordered(swap, vec![junk(), other()])),
                        Id::Any,
                    ),
                    [200, 403],
                ),
                (
                    "ALLOW or_rules",
                    rbac(
                        Allow,
                        Perm::Or(ordered(swap, vec![junk(), healthz()])),
                        Id::Any,
                    ),
                    [200, 403],
                ),
                (
                    "DENY and_ids",
                    rbac(
                        Deny,
                        Perm::Any,
                        Id::And(ordered_id(swap, vec![ip(), id_other()])),
                    ),
                    [200, 403],
                ),
                (
                    "ALLOW or_ids",
                    rbac(
                        Allow,
                        Perm::Any,
                        Id::Or(ordered_id(swap, vec![ip(), id_healthz()])),
                    ),
                    [200, 403],
                ),
                // 否定: 中が決まればその否定、決まらなければ断る
                (
                    "ALLOW not_rule(and)",
                    rbac(
                        Allow,
                        not(Perm::And(ordered(swap, vec![junk(), other()]))),
                        Id::Any,
                    ),
                    [200, 403],
                ),
                (
                    "DENY not_rule(or)",
                    rbac(
                        Deny,
                        not(Perm::Or(ordered(swap, vec![junk(), healthz()]))),
                        Id::Any,
                    ),
                    [200, 403],
                ),
                (
                    "ALLOW not_id(and)",
                    rbac(
                        Allow,
                        Perm::Any,
                        not_id(Id::And(ordered_id(swap, vec![ip(), id_other()]))),
                    ),
                    [200, 403],
                ),
                // permission が評価できなくても、principal が偽なら当たらない
                (
                    "DENY permission x principal",
                    rbac(Deny, junk(), id_other()),
                    [200, 403],
                ),
                (
                    "DENY principal x permission",
                    rbac(Deny, other(), ip()),
                    [200, 403],
                ),
            ];
            for (what, filters, want) in cases {
                let got = statuses(&mesh(filters), &[HEALTHZ_JUNK, OTHER_JUNK]).await;
                if got != want {
                    wrong.push((what, swap, got, want));
                }
            }
        }
        assert!(wrong.is_empty(), "(rule, reversed, got, want): {wrong:?}");
    });
}

/// 「ヘッダの正規表現 かつ 相手が ns X」の DENY は、ns Y からの UTF-8 でない値の要求を断らない（条件をどの順・どの欄に書いても）。
/// ns X と、相手の分からない要求の結果は、その条件のとおり
#[test]
fn b1072_deny_rule_for_one_namespace_does_not_block_another() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let ns_x = || {
            RbacPrincipal::Authenticated(Some(StringMatcher {
                pattern: StrMatch::Contains("/ns/x/".into()),
                ignore_case: false,
            }))
        };
        let junk = || RbacPrincipal::Header(role(false));
        let rules: [&dyn Fn() -> (RbacPermission, RbacPrincipal); 3] = [
            &|| (RbacPermission::Header(role(false)), ns_x()),
            &|| {
                (
                    RbacPermission::Any,
                    RbacPrincipal::And(vec![junk(), ns_x()]),
                )
            },
            &|| {
                (
                    RbacPermission::Any,
                    RbacPrincipal::And(vec![ns_x(), junk()]),
                )
            },
        ];
        let mut got = Vec::new();
        for rule in rules {
            let mut by_peer = Vec::new();
            for peer in [
                Some("spiffe://cluster.local/ns/x/sa/a"),
                Some("spiffe://cluster.local/ns/y/sa/a"),
                None,
            ] {
                let (p, id) = rule();
                let mut m = mesh(rbac(RbacAction::Deny, p, id));
                Arc::get_mut(&mut m.ctx).unwrap().peer_principal = peer.map(Into::into);
                by_peer.push(statuses(&m, &[ROLE_ADMIN_AND_JUNK]).await[0]);
            }
            got.push(by_peer);
        }
        assert_eq!(got, [[403, 200, 200]; 3], "(ns x, ns y, no identity)");
    });
}

/// DENY の判定が評価できない要求は、全部を許す ALLOW が在っても 403（フィルタの順にも依らない）
#[test]
fn b1072_unevaluable_deny_wins_over_a_matching_allow() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let deny = || {
            rbac(
                RbacAction::Deny,
                RbacPermission::Header(role(false)),
                RbacPrincipal::Any,
            )
        };
        let allow = || rbac(RbacAction::Allow, RbacPermission::Any, RbacPrincipal::Any);
        for (first, second) in [(deny(), allow()), (allow(), deny())] {
            let m = mesh(first.into_iter().chain(second).collect());
            assert_eq!(statuses(&m, &ROLES).await, [403, 200, 200, 403]);
        }
    });
}

/// 1 つのルートの中の条件（パス・ヘッダ・クエリ）は AND: 評価できないヘッダが在っても、ほかの条件が偽なら一致しない = 次の
/// ルートへ進む。ほかの条件が全部真なら 400
#[test]
fn b1072_route_conditions_are_an_and() {
    if no_runtime() {
        return;
    }
    let yes = || HeaderMatch {
        name: "x-env".into(),
        kind: HeaderMatchKind::Str(StringMatcher::exact("prod")),
        invert: false,
        treat_missing_as_empty: false,
    };
    // 列は、全部真・ヘッダが偽・クエリが偽・パスが偽（どれも `x-role` は評価できない）
    const REQS: [&[u8]; 4] = [
        b"GET /a?k=v HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-env: prod\r\n\r\n",
        b"GET /a?k=v HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-env: test\r\n\r\n",
        b"GET /a?k=w HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-env: prod\r\n\r\n",
        b"GET /b?k=v HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-env: prod\r\n\r\n",
    ];
    crate::runtime::block_on(async move {
        for headers in [vec![role(false), yes()], vec![yes(), role(false)]] {
            let m = strict_route(|r| {
                r.path = PathMatch::Exact("/a".into());
                r.headers = headers;
                r.query = vec![QueryMatch {
                    name: "k".into(),
                    value: Some(StringMatcher::exact("v")),
                }];
            });
            assert_eq!(statuses(&m, &REQS).await, [400, 200, 200, 200]);
        }
        // 一致させる割合が 0 のルートは、どの要求にも一致しない
        let m = strict_route(|r| {
            r.headers = vec![role(false)];
            r.rare = Some(Box::new(RareMatch {
                fraction: Some(0),
                claims: Vec::new(),
            }));
        });
        assert_eq!(statuses(&m, &REQS[..1]).await, [200], "fraction");
    });
}

/// フォルトの注入の条件も AND（ほかの条件が偽なら、注入しないで通す）
#[test]
fn b1072_fault_conditions_are_an_and() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        for swap in [false, true] {
            let mut headers = vec![
                role(false),
                HeaderMatch {
                    name: "x-env".into(),
                    kind: HeaderMatchKind::Present(true),
                    invert: false,
                    treat_missing_as_empty: false,
                },
            ];
            if swap {
                headers.reverse();
            }
            let mut m = testing::mesh(Opts {
                direct: Some((200, b"ok")),
                abort: Some(418),
                ..Opts::default()
            });
            let RouteRef::Inline(t) = &mut hcm(&mut m).routes else {
                unreachable!()
            };
            let fault = &mut Arc::get_mut(t).unwrap().vhosts[0].routes[0].fault;
            *fault = Some(Arc::new(FaultCfg {
                delay: None,
                abort_http: Some((418, 1_000_000)),
                abort_grpc: None,
                headers,
            }));
            let got = statuses(
                &m,
                &[
                    ROLE_ADMIN_AND_JUNK,
                    b"GET / HTTP/1.1\r\nhost: svc\r\nx-role: \xff\r\nx-env: 1\r\n\r\n",
                    b"GET / HTTP/1.1\r\nhost: svc\r\nx-role: admin\r\nx-env: 1\r\n\r\n",
                ],
            )
            .await;
            assert_eq!(got, [200, 400, 418], "reversed={swap}");
        }
    });
}

/// 評価できない `Origin` は、許した origin に一致しない扱い（CORS のヘッダを付けない）。要求は通常の道へ進む
#[test]
fn b1072_unevaluable_origin_is_not_allowed() {
    if no_runtime() {
        return;
    }
    let addr = testing::h2_upstream(8);
    let cors = Arc::new(CorsCfg {
        allow_origins: vec![StringMatcher {
            pattern: StrMatch::Regex(FullRegex::new("https://.*").unwrap()),
            ignore_case: false,
        }],
        allow_any_origin: false,
        allow_methods: Bytes::from_static(b"GET"),
        allow_headers: Bytes::new(),
        expose_headers: Bytes::new(),
        max_age: Bytes::new(),
        allow_credentials: true,
        forward_unmatched_preflights: true,
    });
    let mut m = testing::mesh(Opts {
        filters: vec![HttpFilterCfg::Cors],
        upstream: Some(addr),
        proto: UpstreamProto::Http2,
        ..Opts::default()
    });
    let RouteRef::Inline(t) = &mut hcm(&mut m).routes else {
        unreachable!()
    };
    Arc::get_mut(t).unwrap().vhosts[0].routes[0].cors = Some(cors);
    crate::runtime::block_on(async move {
        let mut got = Vec::new();
        for req in [
            &b"OPTIONS / HTTP/1.1\r\nhost: svc\r\norigin: https://a\r\naccess-control-request-method: GET\r\n\r\n"[..],
            b"OPTIONS / HTTP/1.1\r\nhost: svc\r\norigin: https://a\xff\r\naccess-control-request-method: GET\r\n\r\n",
            b"GET / HTTP/1.1\r\nhost: svc\r\norigin: https://a\r\n\r\n",
            b"GET / HTTP/1.1\r\nhost: svc\r\norigin: https://a\xff\r\n\r\n",
        ] {
            let r = testing::h1_exchange(&m.ctx, &[req]).await.remove(0);
            let cors = r
                .headers
                .iter()
                .filter(|(k, _)| k.starts_with(b"access-control-allow-"))
                .count();
            got.push((r.status, cors));
        }
        // プリフライトは origin・methods・credentials、普通の要求は origin・credentials
        assert_eq!(got, [(200, 3), (200, 0), (200, 2), (200, 0)]);
    });
}

/// `Host`・`:authority` を正規表現で見る規則も、UTF-8 でない値の要求を断る
#[test]
fn b1072_unevaluable_host_is_denied() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let by_host = |action, name: &str| {
            mesh(rbac(
                action,
                RbacPermission::Header(HeaderMatch {
                    name: name.into(),
                    kind: HeaderMatchKind::Str(StringMatcher {
                        pattern: StrMatch::Regex(FullRegex::new("admin\\..*").unwrap()),
                        ignore_case: false,
                    }),
                    invert: matches!(action, RbacAction::Allow),
                    treat_missing_as_empty: false,
                }),
                RbacPrincipal::Any,
            ))
        };
        const H1: [&[u8]; 3] = [
            b"GET / HTTP/1.1\r\nhost: admin.example\r\n\r\n",
            b"GET / HTTP/1.1\r\nhost: www.example\r\n\r\n",
            b"GET / HTTP/1.1\r\nhost: admin.example\xff\r\n\r\n",
        ];
        const fn h2(authority: &'static [u8]) -> [(&'static [u8], &'static [u8]); 4] {
            [
                (b":method", b"GET"),
                (b":scheme", b"http"),
                (b":path", b"/"),
                (b":authority", authority),
            ]
        }
        const ADMIN: testing::Fields = &h2(b"admin.example");
        const WWW: testing::Fields = &h2(b"www.example");
        const JUNK: testing::Fields = &h2(b"admin.example\xff");
        const H2: [(testing::Fields, bool); 3] = [(ADMIN, true), (WWW, true), (JUNK, true)];
        for (action, name) in [
            (RbacAction::Deny, ":authority"),
            (RbacAction::Deny, "host"),
            (RbacAction::Allow, ":authority"),
        ] {
            let m = by_host(action, name);
            assert_eq!(statuses(&m, &H1).await, [403, 200, 403], "h1 {name}");
            let r = testing::h2_raw(&m.ctx, None, &H2).await;
            assert_eq!(r.results, [Ok(403), Ok(200), Ok(403)], "h2 {name}");
        }
    });
}

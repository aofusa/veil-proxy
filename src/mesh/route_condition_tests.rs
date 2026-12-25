//! 制御プレーンが書いた照合の条件のうち、veil が読まない物を黙って落とさないことの試験（B-1023・B-1103）。「何にでも一致」・
//! 「何にも一致しない」に丸めると、絞ったルートに誰でも当たり、DENY の規則が外れる。設定のバイト列から始め（`proto` に無い欄も
//! 送れるように手で組み立てる）、変換した表と認可を実際の要求の応答のステータスで見る

use super::jwt::{self, jwt_requirement as need, JwtRequirement};
use super::l7::ConnCtx;
use super::model::*;
use super::testing::{self, Opts};
use super::xds::{proto as p, rbac, translate};
use crate::jwt_verify::tests::es256_token;
use prost::Message as _;
use std::sync::Arc;

/// io_uring を作れない環境（ビルドのサンドボックス）では飛ばす
fn no_runtime() -> bool {
    #[cfg(veil_rt_uring)]
    let missing = crate::runtime::IoUring::new(8, 0).is_err();
    #[cfg(not(veil_rt_uring))]
    let missing = false;
    if missing {
        eprintln!("io_uring unavailable; skipping");
    }
    missing
}

// ---------------------------------------------------------------------------
// 設定のバイト列
// ---------------------------------------------------------------------------

/// 長さの付いた欄（メッセージ・文字列）
fn f(tag: u32, body: impl AsRef<[u8]>) -> Vec<u8> {
    let body = body.as_ref();
    let mut out = Vec::new();
    prost::encoding::encode_varint(u64::from(tag << 3 | 2), &mut out);
    prost::encoding::encode_varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

/// 数の欄（負の数は 2 の補数の 64 ビット）
fn n(tag: u32, v: i64) -> Vec<u8> {
    let mut out = Vec::new();
    prost::encoding::encode_varint(u64::from(tag << 3), &mut out);
    prost::encoding::encode_varint(v as u64, &mut out);
    out
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

/// `RouteMatch.prefix`
fn prefix(s: &str) -> Vec<u8> {
    f(1, s)
}

/// `TypedExtensionConfig`（`custom`・`path_match_policy` の中身）
fn extension() -> Vec<u8> {
    cat(&[f(1, "ext"), f(2, f(1, "type.googleapis.com/x.Y"))])
}

/// 名前が `x-a` の `HeaderMatcher`
fn x_a(specifier: Vec<u8>) -> Vec<u8> {
    cat(&[f(1, "x-a"), specifier])
}

const JWT_AUTHN: &str = "envoy.filters.http.jwt_authn";

/// `MetadataMatcher`
fn metadata(filter: &str, path: &[&str], value: &[u8], invert: bool) -> Vec<u8> {
    let mut m = f(1, filter);
    for k in path {
        m.extend(f(2, f(1, k)));
    }
    m.extend(f(3, value));
    m.extend(n(4, i64::from(invert)));
    m
}

/// `ValueMatcher.string_match`（完全一致）
fn string_value(v: &str) -> Vec<u8> {
    f(3, f(1, v))
}

/// `ValueMatcher.list_match`
fn list_value(one_of: &[u8]) -> Vec<u8> {
    f(6, f(1, one_of))
}

/// istiod が `@request.auth.claims` に書く形（配列の要素か、文字列そのもの）の JWT の payload への条件
fn claim(path: &[&str], v: &str, invert: bool) -> Vec<u8> {
    let s = string_value(v);
    let value = f(7, cat(&[f(1, list_value(&s)), f(1, &s)]));
    let path = [&["payload"][..], path].concat();
    metadata(JWT_AUTHN, &path, &value, invert)
}

/// 条件 `m`（`RouteMatch`）のルート `strict`（202）の後ろに、`/` のルート（200）を置いた RDS の表
fn table(m: &[u8]) -> Result<RouteTable, String> {
    let route =
        |name: &str, m: &[u8], status| f(3, cat(&[f(14, name), f(1, m), f(7, n(1, status))]));
    let vh = cat(&[
        f(1, "vh"),
        f(2, "*"),
        route("strict", m, 202),
        route("rest", &prefix("/"), 200),
    ]);
    let rc = p::RouteConfiguration::decode(&cat(&[f(1, "rc"), f(2, vh)])[..]).unwrap();
    translate::route_table(&rc, &mut super::state::Registry::default())
}

/// 条件 1 つ（permission と principal の AND）のポリシー `pol` の認可。`action` は 0 = ALLOW・1 = DENY
fn authz(action: i64, permission: &[u8], principal: &[u8]) -> Result<HttpFilterCfg, String> {
    let policy = cat(&[f(1, permission), f(2, principal)]);
    let rules = cat(&[n(1, action), f(2, cat(&[f(1, "pol"), f(2, policy)]))]);
    let any = p::Any {
        type_url: "type.googleapis.com/envoy.extensions.filters.http.rbac.v3.RBAC".into(),
        value: f(1, rules),
    };
    Ok(HttpFilterCfg::Rbac(Arc::new(rbac::http_rbac(&any)?)))
}

/// `Permission.any`・`Principal.any`
fn anyone() -> Vec<u8> {
    n(3, 1)
}

/// 発行者 `a` の JWT の検証。`rules` は、条件（`RouteMatch`）とトークンが要るか（`false` は無くてもよい）
fn jwt_filter(jwks: &str, rules: &[(Vec<u8>, bool)]) -> Result<HttpFilterCfg, String> {
    let of = |t| JwtRequirement { r#type: Some(t) };
    let by_a = || of(need::Type::ProviderName("origins-0".into()));
    let provider = jwt::JwtProviderProto {
        issuer: "a".into(),
        payload_in_metadata: "payload".into(),
        normalize_payload_in_metadata: Some(jwt::NormalizePayload {
            space_delimited_claims: vec!["scope".into()],
        }),
        local_jwks: Some(p::DataSource {
            specifier: Some(p::data_source::Specifier::InlineString(jwks.into())),
        }),
        ..Default::default()
    };
    let rule = |(m, required): &(Vec<u8>, bool)| jwt::RequirementRule {
        r#match: Some(p::RouteMatch::decode(&m[..]).unwrap()),
        requires: Some(if *required {
            by_a()
        } else {
            of(need::Type::RequiresAny(need::List {
                requirements: vec![by_a(), of(need::Type::AllowMissing(p::Empty {}))],
            }))
        }),
        requirement_name: String::new(),
    };
    let filter = jwt::JwtAuthentication {
        providers: [("origins-0".to_string(), provider)].into(),
        rules: rules.iter().map(rule).collect(),
        ..Default::default()
    };
    let any = p::Any {
        type_url: jwt::T_JWT.into(),
        value: filter.encode_to_vec(),
    };
    Ok(HttpFilterCfg::Jwt(Arc::new(jwt::translate(&any)?)))
}

/// istiod の RequestAuthentication の形（どのパスも、トークンは無くてもよい）
fn optional_jwt(jwks: &str) -> HttpFilterCfg {
    jwt_filter(jwks, &[(prefix("/"), false)]).unwrap()
}

// ---------------------------------------------------------------------------
// 要求
// ---------------------------------------------------------------------------

/// `GET <path>`（`headers` は行ごとに CRLF で終える）
fn get(path: &str, headers: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nhost: svc\r\n{headers}\r\n").into_bytes()
}

fn bearer(token: &str) -> String {
    format!("authorization: Bearer {token}\r\n")
}

/// 表 `t` とフィルタの在るメッシュへ、要求を 1 つずつ別の接続で送ったときのステータス
async fn statuses(filters: Vec<HttpFilterCfg>, t: RouteTable, reqs: Vec<Vec<u8>>) -> Vec<u16> {
    let mut m = testing::mesh(Opts {
        filters,
        direct: Some((200, b"")),
        ..Opts::default()
    });
    let ctx: &mut ConnCtx = Arc::get_mut(&mut m.ctx).unwrap();
    Arc::get_mut(&mut ctx.hcm).unwrap().routes = RouteRef::Inline(Arc::new(t));
    let mut out = Vec::new();
    for r in reqs {
        let r: &'static [u8] = Box::leak(r.into_boxed_slice());
        out.push(testing::h1_exchange(&m.ctx, &[r]).await[0].status);
    }
    out
}

/// どの要求も 200 のルートへ行く表（認可だけを見る）
fn open_table() -> RouteTable {
    table(&prefix("/never")).unwrap()
}

// ---------------------------------------------------------------------------
// JWT の claim でのルート（`dynamic_metadata`）
// ---------------------------------------------------------------------------

/// 文字列・配列・入れ子・空白区切り・数
const CLAIMS: &str = r#"{"iss":"a","group":"premium","roles":["dev","ops"],"nested":{"tier":"gold"},"scope":"read write","n":7}"#;

type ClaimCase = (&'static str, Vec<Vec<u8>>, bool, bool);

/// (名前, 条件〈AND〉, [`CLAIMS`] のトークンで一致するか, 検証済みの JWT の無い要求で一致するか)
fn claim_cases() -> Vec<ClaimCase> {
    let is = |path: &[&str], v: &str| claim(path, v, false);
    let not = |path: &[&str], v: &str| claim(path, v, true);
    vec![
        ("equal", vec![is(&["group"], "premium")], true, false),
        ("other", vec![is(&["group"], "basic")], false, false),
        ("missing", vec![is(&["absent"], "x")], false, false),
        ("in array", vec![is(&["roles"], "ops")], true, false),
        ("not in array", vec![is(&["roles"], "admin")], false, false),
        ("nested", vec![is(&["nested", "tier"], "gold")], true, false),
        (
            "nested other",
            vec![is(&["nested", "tier"], "silver")],
            false,
            false,
        ),
        ("in scope", vec![is(&["scope"], "write")], true, false),
        (
            "whole scope",
            vec![is(&["scope"], "read write")],
            false,
            false,
        ),
        ("number", vec![is(&["n"], "7")], false, false),
        (
            "without equal",
            vec![not(&["group"], "premium")],
            false,
            true,
        ),
        ("without other", vec![not(&["group"], "basic")], true, true),
        ("without missing", vec![not(&["absent"], "x")], true, true),
        (
            "without in array",
            vec![not(&["roles"], "ops")],
            false,
            true,
        ),
        (
            "both",
            vec![is(&["group"], "premium"), is(&["nested", "tier"], "gold")],
            true,
            false,
        ),
        (
            "one of two",
            vec![is(&["group"], "premium"), is(&["nested", "tier"], "silver")],
            false,
            false,
        ),
        (
            "with and without",
            vec![is(&["group"], "premium"), not(&["roles"], "admin")],
            true,
            false,
        ),
        (
            "with and without in array",
            vec![is(&["group"], "premium"), not(&["roles"], "ops")],
            false,
            false,
        ),
    ]
}

/// claim で絞ったルートには、検証済みの JWT の claim が一致する要求だけが当たる（以前は全員が当たった）。JWT の無い要求・JWT の
/// フィルタの無い受け口（サイドカーの送り側。検証していないトークンの中身は見ない）では claim は「無い」
#[test]
fn b1023_claim_route_takes_only_matching_requests() {
    if no_runtime() {
        return;
    }
    let (token, jwks) = es256_token(CLAIMS);
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, conditions, with, without) in claim_cases() {
            let mut m = prefix("/");
            for c in &conditions {
                m.extend(f(13, c));
            }
            let reqs = || vec![get("/", &bearer(&token)), get("/", "")];
            let table = || table(&m).unwrap();
            let mut got = statuses(vec![optional_jwt(&jwks)], table(), reqs()).await;
            got.extend(statuses(Vec::new(), table(), reqs()).await);
            let status = |matched: bool| if matched { 202u16 } else { 200 };
            let want = [with, without, without, without].map(status);
            if got != want {
                wrong.push((what, got, want));
            }
        }
        assert!(
            wrong.is_empty(),
            "(condition, got, want) for [token, no token, unverified token, no filter]: {wrong:#?}"
        );
    });
}

/// 同じ条件（`MetadataMatcher` のバイト列）は、ルートでも認可でも同じ要求に一致する
#[test]
fn b1023_claim_route_agrees_with_authorization() {
    if no_runtime() {
        return;
    }
    let (token, jwks) = es256_token(CLAIMS);
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, conditions, with, without) in claim_cases() {
            // `Principal.and_ids` の中の `metadata`
            let ids: Vec<_> = conditions.iter().map(|c| f(1, f(7, c))).collect();
            let allow = authz(0, &anyone(), &f(1, cat(&ids))).unwrap();
            let got = statuses(
                vec![optional_jwt(&jwks), allow],
                open_table(),
                vec![get("/", &bearer(&token)), get("/", "")],
            )
            .await;
            let want = [with, without].map(|m| if m { 200u16 } else { 403 });
            if got != want {
                wrong.push((what, got, want));
            }
        }
        assert!(wrong.is_empty(), "(condition, got, want): {wrong:#?}");
    });
}

// ---------------------------------------------------------------------------
// 読めない条件は断る
// ---------------------------------------------------------------------------

/// 値の照合の無い `MetadataMatcher`（JWT の payload の `n`）
fn without_value() -> Vec<u8> {
    let path = ["payload", "n"].map(|k| f(2, f(1, k)));
    cat(&[f(1, JWT_AUTHN), path.concat()])
}

/// 読めない `ValueMatcher`（理由に入る語, バイト列）。入れ子の中も見る
fn unreadable_values() -> Vec<(&'static str, Vec<u8>)> {
    let null = f(1, "");
    // `DoubleMatcher.exact`（64 ビット固定長の欄 2）= 7.0
    let mut seven = vec![2 << 3 | 1];
    seven.extend(7f64.to_le_bytes());
    let double = f(2, seven);
    vec![
        ("null_match", null.clone()),
        ("double_match", double.clone()),
        ("double_match", list_value(&double)),
        (
            "null_match",
            f(7, cat(&[f(1, string_value("x")), f(1, null)])),
        ),
        ("custom", f(3, f(8, extension()))),
        ("without a supported pattern", Vec::new()),
        ("without a supported pattern", f(99, "")),
        ("without a value matcher", f(6, "")),
    ]
}

/// ルートの条件に veil が評価できない物が在る表は、欄の名前とルートの分かる理由で断る（NACK）。受けた時は、条件に合わない要求の
/// ステータスを出す（202 = 条件の無いルートとして当たった）
#[test]
fn b1023_unreadable_route_conditions_are_rejected() {
    if no_runtime() {
        return;
    }
    let with = |c: Vec<u8>| cat(&[prefix("/"), c]);
    let custom = || f(8, extension());
    let string = |s| f(1, s);
    let mut cases = vec![
        ("tls_context", with(f(11, f(1, n(1, 1))))),
        (
            "filter_state",
            with(f(16, cat(&[f(1, "k"), f(2, string("v"))]))),
        ),
        ("cookies", with(f(17, cat(&[f(1, "c"), f(2, string("v"))])))),
        ("path_match_policy", f(15, extension())),
        ("path specifier", Vec::new()),
        ("path specifier", f(99, "/admin")),
        ("custom", with(f(6, x_a(f(13, custom()))))),
        ("custom", with(f(7, cat(&[f(1, "q"), f(5, custom())])))),
        // 種類の無い・知らない種類の文字列の照合
        (
            "without a supported pattern",
            with(f(6, x_a(f(13, n(6, 1))))),
        ),
        // ほかのフィルタのメタデータ・payload の外・名前の無い段
        (
            "dynamic_metadata",
            with(f(
                13,
                metadata("other", &["payload"], &string_value("x"), true),
            )),
        ),
        (
            "dynamic_metadata",
            with(f(
                13,
                metadata(JWT_AUTHN, &["header", "kid"], &string_value("x"), true),
            )),
        ),
        (
            "dynamic_metadata",
            with(f(13, metadata(JWT_AUTHN, &[], &string_value("x"), true))),
        ),
        (
            "dynamic_metadata",
            with(f(
                13,
                metadata(JWT_AUTHN, &["payload", ""], &string_value("x"), true),
            )),
        ),
    ];
    cases.push(("without a value", with(f(13, without_value()))));
    for (what, value) in unreadable_values() {
        let c = metadata(JWT_AUTHN, &["payload", "n"], &value, true);
        cases.push((what, with(f(13, c))));
    }
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, m) in cases {
            match table(&m) {
                Err(e)
                    if [what, "vhost vh", "route strict"]
                        .iter()
                        .all(|s| e.contains(s)) => {}
                Err(e) => wrong.push(format!("{what}: unclear reason: {e}")),
                Ok(t) => {
                    let got = statuses(Vec::new(), t, vec![get("/other?q=z", "x-a: z\r\n")]).await;
                    wrong.push(format!("{what}: accepted, a request got {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 認可の規則の中の読めない照合も、欄の名前とポリシーの分かる理由で断る。受けた時は、`n` が 7 のトークンの要求のステータスを出す
#[test]
fn b1023_unreadable_authorization_values_are_rejected() {
    if no_runtime() {
        return;
    }
    let (token, jwks) = es256_token(CLAIMS);
    let custom = || f(8, extension());
    let mut cases: Vec<(String, &str, Vec<u8>, Vec<u8>)> = vec![
        // permission の header・url_path・requested_server_name、principal の authenticated
        (
            "header".into(),
            "custom",
            f(4, x_a(f(13, custom()))),
            anyone(),
        ),
        ("url_path".into(), "custom", f(10, f(1, custom())), anyone()),
        ("sni".into(), "custom", f(9, custom()), anyone()),
        (
            "authenticated".into(),
            "custom",
            anyone(),
            f(4, f(2, custom())),
        ),
        (
            "metadata".into(),
            "without a value",
            anyone(),
            f(7, without_value()),
        ),
    ];
    for (i, (what, value)) in unreadable_values().into_iter().enumerate() {
        for invert in [false, true] {
            let m = metadata(JWT_AUTHN, &["payload", "n"], &value, invert);
            cases.push((
                format!("metadata {i} invert={invert}"),
                what,
                anyone(),
                f(7, m),
            ));
        }
    }
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (rule, what, permission, principal) in cases {
            for (action, name) in [(0, "ALLOW"), (1, "DENY")] {
                match authz(action, &permission, &principal) {
                    Err(e) if e.contains(what) && e.contains("policy 'pol'") => {}
                    Err(e) => wrong.push(format!("{name} {rule}: unclear reason: {e}")),
                    Ok(filter) => {
                        let filters = vec![optional_jwt(&jwks), filter];
                        let req = vec![get("/", &bearer(&token))];
                        let got = statuses(filters, open_table(), req).await;
                        wrong.push(format!("{name} {rule}: accepted, a request got {got:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// veil が持っていないメタデータ（ほかのフィルタ）を見る主体は、規則の種類と否定によらず要求を断る側に倒す（以前は「無い」と
/// 読み、DENY が外れ、`invert`・`not_id` の ALLOW が全員を許した）
#[test]
fn b1023_metadata_of_other_filters_fails_closed() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for invert in [false, true] {
            let id = f(7, metadata("other", &["k"], &string_value("v"), invert));
            for (what, principal) in [("id", id.clone()), ("not_id", f(8, id))] {
                for action in [0, 1] {
                    let filter = authz(action, &anyone(), &principal).unwrap();
                    let got = statuses(vec![filter], open_table(), vec![get("/", "")]).await;
                    if got != [403] {
                        wrong.push((what, action, invert, got));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "(id, action, invert, got): {wrong:?}");
    });
}

/// JWT の規則の条件で読むのはパスだけ。ほかの条件の在る規則は断る（以前は条件を落とし、先頭の緩い規則が全部の要求に当たって、
/// 後の「トークンが要る」規則が使われなかった）。受けた時は、トークンの無い要求のステータスを出す
#[test]
fn b1023_unreadable_jwt_rule_conditions_are_rejected() {
    if no_runtime() {
        return;
    }
    let (_, jwks) = es256_token("{}");
    let with = |c: Vec<u8>| cat(&[prefix("/"), c]);
    let cases = [
        ("header", with(f(6, x_a(f(4, "1"))))),
        ("query", with(f(7, cat(&[f(1, "q"), n(6, 1)])))),
        ("grpc", with(f(8, ""))),
        ("runtime_fraction", with(f(9, f(1, "")))),
        ("case_sensitive", cat(&[prefix("/Public"), f(4, "")])),
        ("dynamic_metadata", with(f(13, claim(&["n"], "7", false)))),
        ("tls_context", with(f(11, f(1, n(1, 1))))),
        ("path_match_policy", f(15, extension())),
        ("no path", Vec::new()),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, m) in cases {
            match jwt_filter(&jwks, &[(m, false), (prefix("/"), true)]) {
                Err(e) if e.contains("jwt rule 0") => {}
                Err(e) => wrong.push(format!("{what}: unclear reason: {e}")),
                Ok(filter) => {
                    let got = statuses(vec![filter], open_table(), vec![get("/admin", "")]).await;
                    wrong.push(format!("{what}: accepted, a request got {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// JWT の規則の `path_separated_prefix` は `/` の区切りで一致する（以前はどのパスにも一致した）
#[test]
fn b1023_jwt_rule_path_separated_prefix() {
    if no_runtime() {
        return;
    }
    let (_, jwks) = es256_token("{}");
    crate::runtime::block_on(async move {
        let filter = jwt_filter(&jwks, &[(f(14, "/public"), false), (prefix("/"), true)]).unwrap();
        let paths = [
            "/public",
            "/public/x",
            "/public?a=1",
            "/publicity",
            "/admin",
        ];
        let reqs = paths.iter().map(|p| get(p, "")).collect();
        let got = statuses(vec![filter], open_table(), reqs).await;
        assert_eq!(got, [200, 200, 200, 401, 401], "{paths:?}");
    });
}

// ---------------------------------------------------------------------------
// B-1103: ヘッダの `range_match`
// ---------------------------------------------------------------------------

/// `x-a` の値が `[start, end)` の整数という `HeaderMatcher`
fn in_range(start: i64, end: i64, more: Vec<u8>) -> Vec<u8> {
    x_a(cat(&[f(6, cat(&[n(1, start), n(2, end)])), more]))
}

/// `range_match` は、値の全体が 10 進の整数で範囲に入る時だけ一致する（以前は、ヘッダが在れば何でも一致した）。
/// `invert_match` は反転し、`treat_missing_header_as_empty` の空の値は整数でない
#[test]
fn b1103_range_match_reads_the_whole_value_as_an_integer() {
    if no_runtime() {
        return;
    }
    let line = |v: &[u8]| {
        let mut r = b"GET / HTTP/1.1\r\nhost: svc\r\nx-a: ".to_vec();
        r.extend_from_slice(v);
        r.extend_from_slice(b"\r\n\r\n");
        r
    };
    let small: &[(&[u8], bool)] = &[
        (b"-5", true),
        (b"-6", false),
        (b"-0", true),
        (b"0", true),
        (b"007", true),
        (b"9", true),
        (b"+9", true),
        (b"10", false),
        (b"+10", false),
        (b"", false),
        (b"+", false),
        (b"-", false),
        (b"9abc", false),
        (b"abc", false),
        (b"9.0", false),
        (b"9 9", false),
        (b"0x5", false),
        (b"5,\xff", false),
        (b"\xff", false),
        (b"99999999999999999999", false),
        (b"-99999999999999999999", false),
    ];
    let wide: &[(&[u8], bool)] = &[
        (b"-9223372036854775808", true),
        (b"-9223372036854775809", false),
        (b"9223372036854775806", true),
        (b"9223372036854775807", false),
        (b"9223372036854775808", false),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (start, end, values) in [(-5, 10, small), (i64::MIN, i64::MAX, wide)] {
            for (invert, empty) in [(false, false), (true, false), (false, true), (true, true)] {
                let more = cat(&[n(8, i64::from(invert)), n(14, i64::from(empty))]);
                let m = cat(&[prefix("/"), f(6, in_range(start, end, more))]);
                let mut reqs: Vec<_> = values.iter().map(|(v, _)| line(v)).collect();
                // ヘッダの無い要求・2 行の要求（`1,2` の 1 つの値）
                reqs.push(get("/", ""));
                reqs.push(get("/", "x-a: 1\r\nx-a: 2\r\n"));
                let got = statuses(Vec::new(), table(&m).unwrap(), reqs).await;
                let names = values.iter().map(|(v, _)| String::from_utf8_lossy(v));
                let names = names.chain(["(none)".into(), "(two lines)".into()]);
                let want = values.iter().map(|(_, w)| *w).chain([false, false]);
                for ((name, want), got) in names.zip(want).zip(got) {
                    let want = if want != invert { 202 } else { 200 };
                    if got != want {
                        wrong.push(format!("{name:?} invert={invert} empty={empty}: {got}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 認可の規則の `range_match` も同じ照合（DENY・ALLOW）
#[test]
fn b1103_range_match_in_an_authorization_rule() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let permission = f(4, in_range(500, 600, Vec::new()));
        let reqs = || {
            ["500", "599", "600", "5x", "499"]
                .map(|v| get("/", &format!("x-a: {v}\r\n")))
                .to_vec()
        };
        let mut got = Vec::new();
        for action in [1, 0] {
            let filter = authz(action, &permission, &anyone()).unwrap();
            got.push(statuses(vec![filter], open_table(), reqs()).await);
        }
        assert_eq!(got[0], [403, 403, 200, 200, 200], "DENY");
        assert_eq!(got[1], [200, 200, 403, 403, 403], "ALLOW");
    });
}

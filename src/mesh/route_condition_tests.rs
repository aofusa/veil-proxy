//! 制御プレーンが書いた照合の条件のうち、veil が読まない物を黙って落とさないことの試験（B-1023・B-1103）。「何にでも一致」・
//! 「何にも一致しない」に丸めると、絞ったルートに誰でも当たり、DENY の規則が外れる。設定のバイト列から始め（`proto` に無い欄も
//! 送れるように手で組み立てる）、変換した表と認可を実際の要求の応答のステータスで見る

use super::httpcore::collect_notes;
use super::jwt::{self, jwt_requirement as need, JwtRequirement};
use super::l7::ConnCtx;
use super::model::*;
use super::testing::{self, Opts};
use super::xds::{proto as p, rbac, translate};
use crate::jwt_verify::tests::es256_token;
use prost::Message as _;
use std::sync::Arc;

/// io_uring を作れない環境（ビルドのサンドボックス）では飛ばす
pub(super) fn no_runtime() -> bool {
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
pub(super) fn f(tag: u32, body: impl AsRef<[u8]>) -> Vec<u8> {
    let body = body.as_ref();
    let mut out = Vec::new();
    prost::encoding::encode_varint(u64::from(tag << 3 | 2), &mut out);
    prost::encoding::encode_varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

/// 数の欄（負の数は 2 の補数の 64 ビット）
pub(super) fn n(tag: u32, v: i64) -> Vec<u8> {
    let mut out = Vec::new();
    prost::encoding::encode_varint(u64::from(tag << 3), &mut out);
    prost::encoding::encode_varint(v as u64, &mut out);
    out
}

pub(super) fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

/// `RouteMatch.prefix`
pub(super) fn prefix(s: &str) -> Vec<u8> {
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
    table_with(Vec::new(), m)
}

/// [`table`] の vhost に欄 `vh_more` を足した表
fn table_with(vh_more: Vec<u8>, m: &[u8]) -> Result<RouteTable, String> {
    let route =
        |name: &str, m: &[u8], status| f(3, cat(&[f(14, name), f(1, m), f(7, n(1, status))]));
    let vh = cat(&[
        f(1, "vh"),
        f(2, "*"),
        route("strict", m, 202),
        route("rest", &prefix("/"), 200),
        vh_more,
    ]);
    let rc = p::RouteConfiguration::decode(&cat(&[f(1, "rc"), f(2, vh)])[..]).unwrap();
    translate::route_table(&rc, &mut super::state::Registry::default())
}

/// 条件 1 つ（permission と principal の AND）のポリシー `pol` の認可。`action` は 0 = ALLOW・1 = DENY
fn authz(action: i64, permission: &[u8], principal: &[u8]) -> Result<HttpFilterCfg, String> {
    rbac_filter(action, &cat(&[f(1, permission), f(2, principal)]))
}

/// `Policy` のバイト列 1 つ（名前は `pol`）の認可
fn rbac_filter(action: i64, policy: &[u8]) -> Result<HttpFilterCfg, String> {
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

/// 発行者 `iss` の鍵 `jwks` の JWT を検証し、payload を `payload_in_metadata` の名前で置くプロバイダ
fn provider(iss: &str, jwks: &str, payload_in_metadata: &str) -> jwt::JwtProviderProto {
    jwt::JwtProviderProto {
        issuer: iss.into(),
        payload_in_metadata: payload_in_metadata.into(),
        normalize_payload_in_metadata: Some(jwt::NormalizePayload {
            space_delimited_claims: vec!["scope".into()],
        }),
        local_jwks: Some(p::DataSource {
            specifier: Some(p::data_source::Specifier::InlineString(jwks.into())),
        }),
        ..Default::default()
    }
}

fn requirement(t: need::Type) -> JwtRequirement {
    JwtRequirement { r#type: Some(t) }
}

/// 失敗したトークン・トークン無しも通し、検証できた物だけを payload にする
fn any_token_or_none() -> JwtRequirement {
    requirement(need::Type::AllowMissingOrFailed(p::Empty {}))
}

/// プロバイダ（名前は並びの順に `origins-<i>`）と、(条件〈`RouteMatch`〉, 要件) の規則の JWT のフィルタ
fn jwt_with(
    providers: Vec<jwt::JwtProviderProto>,
    rules: Vec<(Vec<u8>, JwtRequirement)>,
) -> Result<HttpFilterCfg, String> {
    let rule = |(m, requires): (Vec<u8>, JwtRequirement)| jwt::RequirementRule {
        r#match: Some(p::RouteMatch::decode(&m[..]).unwrap()),
        requires: Some(requires),
        requirement_name: String::new(),
    };
    let filter = jwt::JwtAuthentication {
        providers: providers
            .into_iter()
            .enumerate()
            .map(|(i, p)| (format!("origins-{i}"), p))
            .collect(),
        rules: rules.into_iter().map(rule).collect(),
        ..Default::default()
    };
    let any = p::Any {
        type_url: jwt::T_JWT.into(),
        value: filter.encode_to_vec(),
    };
    Ok(HttpFilterCfg::Jwt(Arc::new(jwt::translate(&any)?)))
}

/// 発行者 `a` の JWT の検証。`rules` は、条件（`RouteMatch`）とトークンが要るか（`false` は無くてもよい）
fn jwt_filter(jwks: &str, rules: &[(Vec<u8>, bool)]) -> Result<HttpFilterCfg, String> {
    let by_a = || requirement(need::Type::ProviderName("origins-0".into()));
    let rule = |(m, required): &(Vec<u8>, bool)| {
        let requires = if *required {
            by_a()
        } else {
            requirement(need::Type::RequiresAny(need::List {
                requirements: vec![by_a(), requirement(need::Type::AllowMissing(p::Empty {}))],
            }))
        };
        (m.clone(), requires)
    };
    jwt_with(
        vec![provider("a", jwks, "payload")],
        rules.iter().map(rule).collect(),
    )
}

/// istiod の RequestAuthentication の形（どのパスも、トークンは無くてもよい）
fn optional_jwt(jwks: &str) -> HttpFilterCfg {
    jwt_filter(jwks, &[(prefix("/"), false)]).unwrap()
}

// ---------------------------------------------------------------------------
// 要求
// ---------------------------------------------------------------------------

/// `GET <path>`（`headers` は行ごとに CRLF で終える）
pub(super) fn get(path: &str, headers: &str) -> Vec<u8> {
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
        ("or_match without a member", f(7, "")),
        ("or_match without a member", list_value(&f(7, ""))),
    ]
}

/// ルートの条件に veil が評価できない物が在る表は、欄の名前とルートの分かる理由で断る（NACK）。受けた時は、条件に合わない要求の
/// ステータスを出す（202 = 条件の無いルートとして当たった）
#[test]
fn b1023_unreadable_route_conditions_are_closed() {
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
            let (t, notes) = collect_notes(|| table(&m));
            let e = notes.closed_summary().unwrap_or_default();
            if ![what, "vhost vh", "route strict"]
                .iter()
                .all(|s| e.contains(s))
            {
                wrong.push(format!("{what}: unclear reason: {e}"));
            }
            let req = vec![get("/other?q=z", "x-a: z\r\n")];
            let got = statuses(Vec::new(), t.unwrap(), req).await;
            if got != [500] {
                wrong.push(format!("{what}: a request got {got:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 認可の規則の中の読めない照合は、要求を断る側へ閉じ、欄の名前とポリシーの分かる理由を NACK に出す（`n` が 7 のトークンの
/// 要求で見る）
#[test]
fn b1023_unreadable_authorization_values_are_closed() {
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
                let (filter, notes) = collect_notes(|| authz(action, &permission, &principal));
                let e = notes.closed_summary().unwrap_or_default();
                if !e.contains(what) || !e.contains("policy \"pol\"") {
                    wrong.push(format!("{name} {rule}: unclear reason: {e}"));
                }
                let filters = vec![optional_jwt(&jwks), filter.unwrap()];
                let req = vec![get("/", &bearer(&token))];
                let got = statuses(filters, open_table(), req).await;
                if got != [403] {
                    wrong.push(format!("{name} {rule}: a request got {got:?}"));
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
/// `invert_match` は反転する。ヘッダの無い要求は反転しても一致せず、`treat_missing_header_as_empty` の時だけ空の値（整数で
/// ない）として照合して反転する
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
                let want = values
                    .iter()
                    .map(|(_, w)| *w != invert)
                    .chain([empty && invert, invert]);
                for ((name, want), got) in names.zip(want).zip(got) {
                    let want = if want { 202 } else { 200 };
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

// ---------------------------------------------------------------------------
// ヘッダの無い要求と `invert_match`
// ---------------------------------------------------------------------------

/// 名前が `x-a` の `HeaderMatcher`（`invert_match`・`treat_missing_header_as_empty` を選ぶ）
fn header_x_a(specifier: p::header_matcher::Specifier, invert: bool, empty: bool) -> Vec<u8> {
    p::HeaderMatcher {
        name: "x-a".into(),
        specifier: Some(specifier),
        invert_match: invert,
        treat_missing_header_as_empty: empty,
    }
    .encode_to_vec()
}

fn exact_z() -> p::header_matcher::Specifier {
    p::header_matcher::Specifier::StringMatch(p::StringMatcher {
        ignore_case: false,
        pattern: Some(p::string_matcher::Pattern::Exact("z".into())),
    })
}

fn one_to_five() -> p::header_matcher::Specifier {
    p::header_matcher::Specifier::RangeMatch(p::Int64Range { start: 1, end: 5 })
}

/// 値の照合は、ヘッダの無い要求では `invert_match` でも一致しない。`treat_missing_header_as_empty` の時だけ空の値として照合して
/// 反転する（istiod の `withoutHeaders` の値の照合はこの形で、ヘッダの無い要求に一致する）。`present_match` の反転は、ヘッダの
/// 無い要求に一致する（値の無い `withoutHeaders`）
#[test]
fn b1103_header_match_without_the_header() {
    if no_runtime() {
        return;
    }
    use p::header_matcher::Specifier as S;
    let present = || S::PresentMatch(true);
    let z_star = || S::SafeRegexMatch(p::RegexMatcher { regex: "z*".into() });
    // (名前, 照合, invert, empty, [一致する値, 一致しない値, ヘッダ無し] で一致するか)
    let cases = [
        ("string", exact_z(), false, false, [true, false, false]),
        ("string", exact_z(), true, false, [false, true, false]),
        ("string", exact_z(), false, true, [true, false, false]),
        ("string", exact_z(), true, true, [false, true, true]),
        ("regex", z_star(), false, true, [true, false, true]),
        ("regex", z_star(), true, true, [false, true, false]),
        ("range", one_to_five(), false, false, [true, false, false]),
        ("range", one_to_five(), true, false, [false, true, false]),
        ("range", one_to_five(), false, true, [true, false, false]),
        ("range", one_to_five(), true, true, [false, true, true]),
        ("present", present(), false, false, [true, true, false]),
        ("present", present(), true, false, [false, false, true]),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, specifier, invert, empty, matched) in cases {
            let values = match what {
                "range" => ["3", "9"],
                _ => ["z", "a"],
            };
            let m = cat(&[prefix("/"), f(6, header_x_a(specifier, invert, empty))]);
            let [hit, miss] = values.map(|v| get("/", &format!("x-a: {v}\r\n")));
            let got = statuses(
                Vec::new(),
                table(&m).unwrap(),
                vec![hit, miss, get("/", "")],
            )
            .await;
            let want = matched.map(|m| if m { 202u16 } else { 200 });
            if got != want {
                wrong.push((what, invert, empty, got, want));
            }
        }
        assert!(
            wrong.is_empty(),
            "(condition, invert, empty, got, want) for [matching, other, no header]: {wrong:#?}"
        );
    });
}

/// 認可の規則のヘッダの条件も同じ照合: `invert_match` でも、ヘッダの無い要求は条件に一致しない（ALLOW は通さず、DENY は断らない）
#[test]
fn b1103_header_match_without_the_header_in_authorization() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        let mut got = Vec::new();
        for empty in [false, true] {
            let permission = f(4, header_x_a(exact_z(), true, empty));
            for action in [0, 1] {
                let filter = authz(action, &permission, &anyone()).unwrap();
                let reqs = vec![get("/", ""), get("/", "x-a: a\r\n"), get("/", "x-a: z\r\n")];
                got.push(statuses(vec![filter], open_table(), reqs).await);
            }
        }
        let want: [[u16; 3]; 4] = [
            [403, 200, 403], // ALLOW
            [200, 403, 200], // DENY
            [200, 200, 403], // ALLOW（空の値として照合）
            [403, 403, 200], // DENY（同）
        ];
        assert_eq!(got, want, "[no header, other, matching]");
    });
}

// ---------------------------------------------------------------------------
// claim は、検証できたトークンの、名前の合う payload だけ
// ---------------------------------------------------------------------------

/// `group` が `premium` の条件と、その `invert` の 2 つの表へ、トークン `token` の要求を送る
async fn premium_statuses(filter: impl Fn() -> HttpFilterCfg, token: &str) -> Vec<u16> {
    let mut got = Vec::new();
    for invert in [false, true] {
        let m = cat(&[prefix("/"), f(13, claim(&["group"], "premium", invert))]);
        let reqs = vec![get("/", &bearer(token))];
        got.extend(statuses(vec![filter()], table(&m).unwrap(), reqs).await);
    }
    got
}

/// claim が一致する（正の条件だけが当たる）・claim が無い（`invert` だけが当たる）
const PREMIUM: [u16; 2] = [202, 200];
const NO_CLAIM: [u16; 2] = [200, 202];

/// 検証に失敗したトークン（署名違い・期限切れ）を通す規則でも、その中身の claim は使わない
#[test]
fn b1023_failed_token_has_no_claims() {
    if no_runtime() {
        return;
    }
    let (token, jwks) = es256_token(CLAIMS);
    let (forged, _) = es256_token(CLAIMS);
    let (expired, expired_jwks) = es256_token(r#"{"iss":"a","group":"premium","exp":1}"#);
    crate::runtime::block_on(async move {
        let mut got = Vec::new();
        for (token, jwks) in [(&token, &jwks), (&forged, &jwks), (&expired, &expired_jwks)] {
            let filter = || {
                let providers = vec![provider("a", jwks, "payload")];
                jwt_with(providers, vec![(prefix("/"), any_token_or_none())]).unwrap()
            };
            got.push(premium_statuses(filter, token).await);
        }
        assert_eq!(
            got,
            [PREMIUM, NO_CLAIM, NO_CLAIM],
            "[valid, wrong signature, expired]"
        );
    });
}

/// ルートが読むのは名前が `payload` の payload だけ: 名前を変えた受け口では claim は「無い」。2 つのプロバイダの受け口でも、
/// 別の名前の payload は読まない
#[test]
fn b1023_claim_route_reads_only_the_payload_of_that_name() {
    if no_runtime() {
        return;
    }
    let (a, jwks_a) = es256_token(CLAIMS);
    let (b, jwks_b) = es256_token(r#"{"iss":"b","group":"premium"}"#);
    crate::runtime::block_on(async move {
        let renamed = || {
            let providers = vec![provider("a", &jwks_a, "other")];
            jwt_with(providers, vec![(prefix("/"), any_token_or_none())]).unwrap()
        };
        let two = || {
            let providers = vec![
                provider("b", &jwks_b, "other"),
                provider("a", &jwks_a, "payload"),
            ];
            jwt_with(providers, vec![(prefix("/"), any_token_or_none())]).unwrap()
        };
        let got = [
            premium_statuses(renamed, &a).await,
            premium_statuses(two, &b).await,
            premium_statuses(two, &a).await,
        ];
        assert_eq!(
            got,
            [NO_CLAIM, NO_CLAIM, PREMIUM],
            "[renamed, other provider's token, `payload` provider's token]"
        );
    });
}

/// 割合の条件と claim の条件の両方を持つルートは、両方を満たす要求だけに当たる
#[test]
fn b1023_route_needs_both_the_fraction_and_the_claim() {
    if no_runtime() {
        return;
    }
    let (token, jwks) = es256_token(CLAIMS);
    crate::runtime::block_on(async move {
        let mut got = Vec::new();
        for percent in [0, 100] {
            for group in ["premium", "basic"] {
                // `runtime_fraction.default_value`（分母は 100）
                let fraction = f(9, f(1, cat(&[n(1, percent), n(2, 0)])));
                let claim = f(13, claim(&["group"], group, false));
                let m = cat(&[prefix("/"), fraction, claim]);
                let reqs = vec![get("/", &bearer(&token))];
                let filters = vec![optional_jwt(&jwks)];
                got.extend(statuses(filters, table(&m).unwrap(), reqs).await);
            }
        }
        assert_eq!(
            got,
            [200, 200, 202, 200],
            "[0% premium, 0% basic, 100% premium, 100% basic]"
        );
    });
}

/// CORS の origin の読めない照合も断る（仮想ホストの段の値なので、その全部のルートを閉じる）
#[test]
fn b1023_unreadable_cors_origin_is_rejected() {
    // `VirtualHost.cors.allow_origin_string_match`
    let cors = |matcher: Vec<u8>| f(8, f(11, matcher));
    let build = |matcher: Vec<u8>| {
        crate::mesh::httpcore::collect_notes(|| table_with(cors(matcher), &prefix("/")))
    };
    let (t, notes) = build(f(1, "https://a.example"));
    assert!(t.is_ok() && notes.closed_summary().is_none());
    let (t, notes) = build(f(8, extension()));
    let e = notes.closed_summary().expect("closed");
    assert!(e.contains("custom") && e.contains("vhost vh"), "{e}");
    let routes = &t.expect("the table is kept").vhosts[0].routes;
    assert_eq!(routes.len(), 2);
    for r in routes {
        assert!(
            matches!(r.action, RouteAction::Direct { status: 500, .. }),
            "{}: {:?}",
            r.name,
            r.action
        );
    }
}

// ---------------------------------------------------------------------------
// 中身の無い集まり・型検査の済んだ CEL
// ---------------------------------------------------------------------------

/// 認可の中身の無い集まりは、要求を断る側へ閉じる（空の AND は全員に一致し、空の OR は否定の下で全員に一致する）
#[test]
fn b1116_empty_authorization_sets_are_closed() {
    if no_runtime() {
        return;
    }
    let policy = |permission: Vec<u8>, principal: Vec<u8>| cat(&[permission, principal]);
    let perm = |p: Vec<u8>| policy(f(1, p), f(2, anyone()));
    let id = |p: Vec<u8>| policy(f(1, anyone()), f(2, p));
    let cases = [
        ("and_rules", perm(f(1, ""))),
        ("or_rules", perm(f(2, ""))),
        ("or_rules", perm(f(8, f(2, "")))),
        ("and_ids", id(f(1, ""))),
        ("or_ids", id(f(2, ""))),
        ("or_ids", id(f(8, f(2, "")))),
        ("permissions", policy(Vec::new(), f(2, anyone()))),
        ("principals", policy(f(1, anyone()), Vec::new())),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, policy) in cases {
            for (action, name) in [(0, "ALLOW"), (1, "DENY")] {
                let reason = format!("{what} without a member");
                let (filter, notes) = collect_notes(|| rbac_filter(action, &policy));
                let e = notes.closed_summary().unwrap_or_default();
                if !e.contains(&reason) || !e.contains("policy \"pol\"") {
                    wrong.push(format!("{name} {what}: unclear reason: {e}"));
                }
                let req = vec![get("/", "")];
                let got = statuses(vec![filter.unwrap()], open_table(), req).await;
                if got != [403] {
                    wrong.push(format!("{name} {what}: a request got {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// istiod が送る「誰も通さない ALLOW」（規則の無い AuthorizationPolicy。`not_rule`・`not_id` の中が `any`）と「誰にでも当たる規則」
/// （`rules: [{}]`。両方 `any`）は、中身の無い集まりではないので受け、そのとおりに働く
#[test]
fn b1116_allow_nothing_and_match_everyone_are_accepted() {
    if no_runtime() {
        return;
    }
    let nobody = cat(&[f(1, f(8, anyone())), f(2, f(8, anyone()))]);
    let everyone = cat(&[f(1, anyone()), f(2, anyone())]);
    crate::runtime::block_on(async move {
        let mut got = Vec::new();
        for (action, policy) in [(0, &nobody), (0, &everyone), (1, &everyone), (1, &nobody)] {
            let filter = rbac_filter(action, policy).unwrap();
            got.extend(statuses(vec![filter], open_table(), vec![get("/", "")]).await);
        }
        assert_eq!(
            got,
            [403, 200, 403, 200],
            "[ALLOW nobody, ALLOW everyone, DENY everyone, DENY nobody]"
        );
    });
}

/// JWT の要件の中身の無い集まりは断る（空の `requires_all` は、トークン無しの要求を通す）
#[test]
fn b1116_empty_jwt_requirement_sets_are_rejected() {
    if no_runtime() {
        return;
    }
    let (_, jwks) = es256_token("{}");
    let empty = || need::List {
        requirements: Vec::new(),
    };
    let all = || requirement(need::Type::RequiresAll(empty()));
    let cases = [
        ("requires_all", all()),
        (
            "requires_any",
            requirement(need::Type::RequiresAny(empty())),
        ),
        (
            "requires_all",
            requirement(need::Type::RequiresAny(need::List {
                requirements: vec![all()],
            })),
        ),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, requires) in cases {
            let reason = format!("{what} without a member");
            let providers = vec![provider("a", &jwks, "payload")];
            match jwt_with(providers, vec![(prefix("/"), requires)]) {
                Err(e) if e.contains(&reason) && e.contains("jwt rule 0") => {}
                Err(e) => wrong.push(format!("{what}: unclear reason: {e}")),
                Ok(filter) => {
                    let got = statuses(vec![filter], open_table(), vec![get("/", "")]).await;
                    wrong.push(format!("{what}: accepted, a request got {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// `checked_condition`（型検査の済んだ CEL）だけの条件も落とさない: ALLOW は通さず、DENY は断る
// B-1115
#[test]
fn b1023_checked_condition_is_treated_like_condition() {
    if no_runtime() {
        return;
    }
    // `url_path` が `/never` の permission（条件が落ちれば、DENY は断らない）
    let never = f(10, f(1, f(1, "/never")));
    let checked = f(4, f(2, ""));
    let policy = |permission: &[u8]| cat(&[f(1, permission), f(2, anyone()), checked.clone()]);
    let allow = rbac_filter(0, &policy(&anyone())).unwrap();
    let deny = rbac_filter(1, &policy(&never)).unwrap();
    crate::runtime::block_on(async move {
        let mut got = Vec::new();
        for filter in [allow, deny] {
            got.extend(statuses(vec![filter], open_table(), vec![get("/", "")]).await);
        }
        assert_eq!(got, [403, 403], "[ALLOW, DENY]");
    });
}

//! Envoy の RBAC フィルタ（Istio の AuthorizationPolicy）の変換（F-220）。
//!
//! 変換できない規則（未知のマッチャ・作れない正規表現など）は、その葉だけを安全側に倒す: ALLOW のポリシーなら
//! その葉を一致しない（＝許さない）扱いに、DENY のポリシーなら一致する（＝拒否する）扱いにする（否定の下では反転）。
//! 同じポリシーのほかの葉と、ほかのポリシーは今までどおり効く。CEL の条件は、ポリシーごと同じ向きに倒す。

use super::proto::{self as p, Any};
use super::translate::{cidr, string_matcher, R};
use crate::mesh::httpcore::note_closed_leaf;
use crate::mesh::model::*;
use crate::mesh::wire::{
    self, decode_any_lossy, settle_found, take_under, Level, Seg, Unread, Unreads, MAX_FOUND,
};

// ---------------------------------------------------------------------------
// proto（envoy.config.rbac.v3 と envoy.extensions.filters.{http,network}.rbac.v3）
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(
    refuse,
    ignore(3, "shadow_rules_stat_prefix", "a name for statistics only")
)]
#[wire(warn(5, "shadow_matcher"))]
#[wire(ignore(6, "rules_stat_prefix", "a name for statistics only"))]
#[wire(warn(7, "track_per_rule_stats"))]
pub struct RbacFilterHttp {
    #[prost(message, optional, tag = "1")]
    pub rules: Option<Rbac>,
    #[prost(message, optional, tag = "2")]
    pub shadow_rules: Option<Rbac>,
    #[prost(message, optional, tag = "4")]
    pub matcher: Option<p::Unparsed>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(3, "stat_prefix", "a name for statistics only"))]
#[wire(ignore(5, "shadow_rules_stat_prefix", "a name for statistics only"))]
#[wire(deny(4, "enforcement_type"))]
#[wire(warn(7, "shadow_matcher"))]
#[wire(warn(8, "delay_deny"))]
pub struct RbacFilterNetwork {
    #[prost(message, optional, tag = "1")]
    pub rules: Option<Rbac>,
    #[prost(message, optional, tag = "2")]
    pub shadow_rules: Option<Rbac>,
    #[prost(message, optional, tag = "6")]
    pub matcher: Option<p::Unparsed>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(warn(3, "audit_logging_options"))]
pub struct Rbac {
    /// 0 = ALLOW, 1 = DENY, 2 = LOG
    #[prost(int32, tag = "1")]
    #[wire(values(0..=2))]
    pub action: i32,
    #[prost(map = "string, message", tag = "2")]
    pub policies: std::collections::HashMap<String, Policy>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(5, "cel_config"))]
pub struct Policy {
    #[prost(message, repeated, tag = "1")]
    pub permissions: Vec<Permission>,
    #[prost(message, repeated, tag = "2")]
    pub principals: Vec<Principal>,
    /// CEL（対応しない。あれば安全側に倒す）
    #[prost(message, optional, tag = "3")]
    pub condition: Option<p::Unparsed>,
    /// 型検査の済んだ CEL（`condition` と同じ扱い）
    #[prost(message, optional, tag = "4")]
    pub checked_condition: Option<p::Unparsed>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(close)]
#[wire(close(13, "uri_template"))]
#[wire(close(14, "sourced_metadata"))]
pub struct Permission {
    #[prost(
        oneof = "permission::Rule",
        tags = "1, 2, 3, 4, 10, 5, 6, 11, 7, 8, 9, 12"
    )]
    pub rule: Option<permission::Rule>,
}

pub mod permission {
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    pub struct Set {
        #[prost(message, repeated, tag = "1")]
        pub rules: Vec<super::Permission>,
    }
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Rule {
        #[prost(message, tag = "1")]
        AndRules(Set),
        #[prost(message, tag = "2")]
        OrRules(Set),
        #[prost(bool, tag = "3")]
        Any(bool),
        #[prost(message, tag = "4")]
        Header(super::p::HeaderMatcher),
        #[prost(message, tag = "10")]
        UrlPath(super::PathMatcher),
        #[prost(message, tag = "5")]
        DestinationIp(super::p::CidrRange),
        #[prost(uint32, tag = "6")]
        DestinationPort(u32),
        #[prost(message, tag = "11")]
        DestinationPortRange(super::Int32Range),
        #[prost(message, tag = "7")]
        Metadata(super::MetadataMatcher),
        #[prost(message, tag = "8")]
        NotRule(Box<super::Permission>),
        #[prost(message, tag = "9")]
        RequestedServerName(super::p::StringMatcher),
        #[prost(message, tag = "12")]
        Matcher(super::p::Unparsed),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(close)]
#[wire(close(13, "sourced_metadata"))]
#[wire(close(14, "custom"))]
pub struct Principal {
    #[prost(
        oneof = "principal::Identifier",
        tags = "1, 2, 3, 4, 5, 10, 11, 6, 9, 7, 8, 12"
    )]
    pub identifier: Option<principal::Identifier>,
}

pub mod principal {
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    pub struct Set {
        #[prost(message, repeated, tag = "1")]
        pub ids: Vec<super::Principal>,
    }
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    pub struct Authenticated {
        #[prost(message, optional, tag = "2")]
        pub principal_name: Option<super::p::StringMatcher>,
    }
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Identifier {
        #[prost(message, tag = "1")]
        AndIds(Set),
        #[prost(message, tag = "2")]
        OrIds(Set),
        #[prost(bool, tag = "3")]
        Any(bool),
        #[prost(message, tag = "4")]
        Authenticated(Authenticated),
        #[prost(message, tag = "5")]
        SourceIp(super::p::CidrRange),
        #[prost(message, tag = "10")]
        DirectRemoteIp(super::p::CidrRange),
        #[prost(message, tag = "11")]
        RemoteIp(super::p::CidrRange),
        #[prost(message, tag = "6")]
        Header(super::p::HeaderMatcher),
        #[prost(message, tag = "9")]
        UrlPath(super::PathMatcher),
        #[prost(message, tag = "7")]
        Metadata(super::MetadataMatcher),
        #[prost(message, tag = "8")]
        NotId(Box<super::Principal>),
        /// filter state（ambient の waypoint は相手の ID を `io.istio.peer_principal` で見る）
        #[prost(message, tag = "12")]
        FilterState(super::FilterStateMatcher),
    }
}

/// `envoy.type.matcher.v3.FilterStateMatcher`（文字列の照合だけ）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(3, "address_match"))]
pub struct FilterStateMatcher {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(message, optional, tag = "2")]
    pub string_match: Option<p::StringMatcher>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct PathMatcher {
    #[prost(message, optional, tag = "1")]
    pub path: Option<p::StringMatcher>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct Int32Range {
    #[prost(int32, tag = "1")]
    #[wire(values(any, "a number, not an enum"))]
    pub start: i32,
    #[prost(int32, tag = "2")]
    #[wire(values(any, "a number, not an enum"))]
    pub end: i32,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct MetadataMatcher {
    #[prost(string, tag = "1")]
    pub filter: String,
    #[prost(message, repeated, tag = "2")]
    pub path: Vec<PathSegment>,
    #[prost(message, optional, tag = "3")]
    pub value: Option<ValueMatcher>,
    #[prost(bool, tag = "4")]
    pub invert: bool,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct PathSegment {
    #[prost(string, tag = "1")]
    pub key: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct ValueMatcher {
    #[prost(oneof = "value_matcher::Pattern", tags = "1, 2, 3, 4, 5, 6, 7")]
    pub pattern: Option<value_matcher::Pattern>,
}

pub mod value_matcher {
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    pub struct ListMatcher {
        #[prost(message, optional, boxed, tag = "1")]
        pub one_of: Option<Box<super::ValueMatcher>>,
    }
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    pub struct OrMatcher {
        #[prost(message, repeated, tag = "1")]
        pub value_matchers: Vec<super::ValueMatcher>,
    }
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Pattern {
        // 読めない（在れば設定を断る。B-1023）
        #[prost(message, tag = "1")]
        NullMatch(super::p::Unparsed),
        #[prost(message, tag = "2")]
        DoubleMatch(super::p::Unparsed),
        #[prost(message, tag = "3")]
        StringMatch(super::p::StringMatcher),
        #[prost(bool, tag = "4")]
        BoolMatch(bool),
        #[prost(bool, tag = "5")]
        PresentMatch(bool),
        #[prost(message, tag = "6")]
        ListMatch(ListMatcher),
        #[prost(message, tag = "7")]
        OrMatch(OrMatcher),
    }
}

// ---------------------------------------------------------------------------
// 変換
// ---------------------------------------------------------------------------

const T_HTTP_RBAC: &str = "type.googleapis.com/envoy.extensions.filters.http.rbac.v3.RBAC";
const T_NET_RBAC: &str = "type.googleapis.com/envoy.extensions.filters.network.rbac.v3.RBAC";

pub fn http_rbac(any: &Any) -> R<RbacCfg> {
    let (f, found) = decode_any_lossy::<RbacFilterHttp>(any, T_HTTP_RBAC)
        .map_err(|e| format!("invalid RBAC (http): {e}"))?;
    let matcher = f.matcher.is_some();
    settled::<RbacFilterHttp>(f.rules.as_ref(), f.shadow_rules.as_ref(), matcher, found)
}

pub fn network_rbac(any: &Any) -> R<RbacCfg> {
    let (f, found) = decode_any_lossy::<RbacFilterNetwork>(any, T_NET_RBAC)
        .map_err(|e| format!("invalid RBAC (network): {e}"))?;
    let matcher = f.matcher.is_some();
    settled::<RbacFilterNetwork>(f.rules.as_ref(), f.shadow_rules.as_ref(), matcher, found)
}

/// フィルタ 1 つを変換し、規則に結び付かない指摘を始末する。`Err` はフィルタごと（置かれた鎖を閉じる）
fn settled<M: wire::WireKnown>(
    rules: Option<&Rbac>,
    shadow: Option<&Rbac>,
    matcher: bool,
    mut found: Unreads,
) -> R<RbacCfg> {
    let cfg = if matcher {
        Err("RBAC matcher API is not supported".into())
    } else {
        from_rules(rules, shadow, &mut found)
    };
    match cfg {
        Ok(cfg) => settle_found::<M>(found).map(|()| cfg),
        Err(e) => {
            wire::note(found.handled());
            Err(e)
        }
    }
}

/// 規則を変換する。評価できない規則は、その葉だけを安全な側へ閉じる: ALLOW（と LOG）は一致させず、DENY は一致させ、否定の
/// 下では反転する。`found` は走査の指摘で、閉じる欄（[`Level::Close`]）と、規則の中の断る欄をここで受け取り、閉じた所の文
/// （[`Unreads::closed`]）を足す。残した断る欄は、規則の外（`Rbac`・フィルタの直下）の物。走査の当たりが閉じた葉より
/// 多ければ、閉じ忘れた枝が在るので `Err`（鎖を閉じる）
fn from_rules(rules: Option<&Rbac>, shadow: Option<&Rbac>, found: &mut Unreads) -> R<RbacCfg> {
    let (hits, total) = found.take_to_close();
    // 判定だけの規則（dry-run）の欄は警告だけ
    let (dry_run, hits): (Vec<Unread>, Vec<Unread>) = hits
        .into_iter()
        .partition(|u| u.path.first() == Some(&Seg::Field("shadow_rules")));
    for mut u in found
        .take_under(&[Seg::Field("shadow_rules")])
        .refused
        .into_iter()
        .chain(dry_run)
    {
        u.level = Level::Warn;
        found.absorb(Unreads {
            warned: vec![u],
            ..Default::default()
        });
    }
    // rules が無く shadow だけなら dry-run（判定だけ）
    let (r, is_shadow) = match (rules, shadow) {
        (Some(r), _) => (r, false),
        (None, Some(s)) => (s, true),
        (None, None) => {
            return Ok(RbacCfg {
                action: RbacAction::Allow,
                policies: Vec::new(),
                shadow: true,
            });
        }
    };
    let action = match r.action {
        0 => RbacAction::Allow,
        1 => RbacAction::Deny,
        2 => RbacAction::Log,
        a => return Err(format!("unknown RBAC action {a}")),
    };
    let (policies, mut unread) = convert(r, action, found);
    if let (false, Some(s)) = (is_shadow, shadow) {
        // 使わない dry-run の規則も走査の当たりに入っているので、葉の数だけを合わせる
        unread = unread.saturating_add(convert(s, action, &mut Unreads::default()).1);
    }
    if total > unread {
        let first = hits.first().map(Unread::kind).unwrap_or_default();
        return Err(format!(
            "RBAC: {total} unsupported fields ({first}) but only {unread} rules can be closed for them"
        ));
    }
    let mut out = Vec::with_capacity(policies.len());
    for p in policies {
        let mut lines = p.unsupported;
        if p.unread > 0 {
            lines.extend(unread_fields(&p.name, &hits, p.unread, action));
        }
        let at = format!("policy \"{}\"", crate::config::shown(&p.name));
        let mut told = Vec::with_capacity(lines.len() + p.refused.len());
        for l in lines {
            let l = closed_line(&at, &l);
            if !is_shadow {
                found.add_closed(l.clone());
            }
            told.push(l);
        }
        for l in p.refused {
            let l = closed_line(&at, &l);
            if !is_shadow {
                note_closed_leaf(format!("RBAC {l}"));
            }
            told.push(l);
        }
        // 効く規則の理由は NACK が（変わった時だけ）警告に書く。判定だけの規則は NACK にならないので、ここで書く
        if is_shadow && !told.is_empty() {
            // 設定の受信時だけ（要求ごとではない）
            ftlog::warn!(
                "[mesh] RBAC {}",
                crate::config::bounded_line(&told.join("; "), crate::config::MAX_LOAD_ERROR_BYTES)
            );
        }
        out.push((p.name, p.policy));
    }
    Ok(RbacCfg {
        action,
        policies: out,
        shadow: is_shadow,
    })
}

fn closed_line(at: &str, what: &str) -> String {
    crate::config::bounded_line(
        &format!("{at}: {what}"),
        crate::config::MAX_LOAD_ERROR_BYTES,
    )
}

/// ポリシー `name` の、変換の型に無い枝の葉の文。欄の名前は、走査の指摘の道（`rules.policies["名前"]…`）から引く
fn unread_fields(name: &str, hits: &[Unread], leaves: usize, action: RbacAction) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for u in hits {
        if u.path.get(2) != Some(&Seg::Key(name.to_string())) {
            continue;
        }
        let line = format!("{}: the rule {}", u.kind(), effect(action));
        if !out.contains(&line) {
            out.push(line);
        }
    }
    if out.is_empty() {
        // 中身の無い葉か、指摘が数の上限を超えたか、長すぎる名前
        out.push(format!(
            "{leaves} unsupported rule(s): each {}",
            effect(action)
        ));
    }
    out
}

/// 評価できない規則の働き
fn effect(action: RbacAction) -> &'static str {
    match action {
        RbacAction::Allow => "never matches (ALLOW)",
        RbacAction::Deny => "always matches (DENY)",
        RbacAction::Log => "never matches (LOG)",
    }
}

/// 変換したポリシー 1 つと、安全な側へ閉じた所
struct Converted {
    name: String,
    policy: RbacPolicy,
    /// 型に無い枝の葉（中身の無い葉を含む）の数
    unread: usize,
    /// 型は読むが評価できない規則の文
    unsupported: Vec<String>,
    /// 値を読めない規則（正規表現・CIDR など）の文
    refused: Vec<String>,
}

/// ポリシーの全部（名前の順）と、型に無い枝の葉の数。`found` からは、ポリシーの中の断る欄を取り出し、その欄の在る葉
/// （[`perm`]・[`princ`]）かポリシーを閉じる
fn convert(r: &Rbac, action: RbacAction, found: &mut Unreads) -> (Vec<Converted>, usize) {
    let mut names: Vec<&String> = r.policies.keys().collect();
    names.sort();
    let mut out = Vec::with_capacity(names.len());
    let mut unread = 0usize;
    for name in names {
        let pol = &r.policies[name];
        let mut cx = Cx::new(action);
        let mut hits = match found.refused.is_empty() {
            true => Unreads::default(),
            false => found.clone().take_under(&[
                Seg::Field("rules"),
                Seg::Field("policies"),
                Seg::Key(name.clone()),
            ]),
        };
        let mut permissions = match non_empty(&pol.permissions, "permissions") {
            Ok(l) => members(l, &["permissions"], &mut hits.refused, &mut cx, perm),
            Err(e) => vec![cx.refused_perm(e)],
        };
        let principals = match non_empty(&pol.principals, "principals") {
            Ok(l) => members(l, &["principals"], &mut hits.refused, &mut cx, princ),
            Err(e) => vec![cx.refused_princ(e)],
        };
        // どの葉の物でもない断る欄（`cel_config`・新しい番号）: ポリシーごと、CEL と同じ向きに倒す
        if let Some(what) = kinds(&hits.refused) {
            permissions = vec![cx.unsupported_perm(&what)];
            wire::note(hits.handled());
        }
        // CEL は評価できない: ALLOW は一致させない、DENY は常に一致させる
        // B-1115: `checked_condition` だけの条件も落とさない
        for (set, field) in [
            (pol.condition.is_some(), "Policy.condition (3)"),
            (
                pol.checked_condition.is_some(),
                "Policy.checked_condition (4)",
            ),
        ] {
            if set {
                permissions = vec![cx.unsupported_perm(field)];
            }
        }
        unread = unread.saturating_add(cx.unread);
        out.push(Converted {
            name: name.clone(),
            policy: RbacPolicy {
                permissions,
                principals,
            },
            unread: cx.unread,
            unsupported: cx.unsupported,
            refused: cx.refused,
        });
    }
    (out, unread)
}

/// 断る欄の種類の並び（同じ種類は 1 つ）。無ければ `None`
fn kinds(hits: &[Unread]) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    for u in hits {
        let kind = u.kind();
        if !out.contains(&kind) {
            out.push(kind);
        }
    }
    (!out.is_empty()).then(|| out.join(", "))
}

/// 並びの規則を 1 つずつ変換する。`at` は並びの欄までの道で、`hits`（並びを持つメッセージの断る欄）から、規則ごとの分を渡す
fn members<X, Y>(
    list: &[X],
    at: &[&'static str],
    hits: &mut Vec<Unread>,
    cx: &mut Cx,
    each: fn(&X, Vec<Unread>, &mut Cx) -> Y,
) -> Vec<Y> {
    let mut out = Vec::with_capacity(list.len());
    for (i, x) in list.iter().enumerate() {
        let own = match hits.is_empty() {
            true => Vec::new(),
            false => {
                let at = at.iter().copied().map(Seg::Field).chain([Seg::Index(i)]);
                take_under(hits, &at.collect::<Vec<_>>())
            }
        };
        out.push(each(x, own, cx));
    }
    out
}

fn header(h: &p::HeaderMatcher) -> R<HeaderMatch> {
    super::translate::header_match(h)
}

/// 変換の文脈。
struct Cx {
    /// 評価できない葉を置き換える値（否定の下に入るたびに反転する）
    fallback: bool,
    /// 評価できない規則の働きの文（[`effect`]）
    effect: &'static str,
    /// 型に無い枝の葉（中身の無い葉を含む）の数
    unread: usize,
    unsupported: Vec<String>,
    refused: Vec<String>,
}

impl Cx {
    fn new(action: RbacAction) -> Self {
        Cx {
            fallback: matches!(action, RbacAction::Deny),
            effect: effect(action),
            unread: 0,
            unsupported: Vec::new(),
            refused: Vec::new(),
        }
    }

    /// 文を 1 つ足す（同じ文は 1 つ。数の上限は走査の指摘と同じ）
    fn tell(list: &mut Vec<String>, what: &str, effect: &str) {
        let line = format!("{what}: the rule {effect}");
        if list.len() < MAX_FOUND && !list.contains(&line) {
            list.push(line);
        }
    }

    fn closed_perm(&self) -> RbacPermission {
        if self.fallback {
            RbacPermission::Any
        } else {
            RbacPermission::Not(Box::new(RbacPermission::Any))
        }
    }

    fn closed_princ(&self) -> RbacPrincipal {
        if self.fallback {
            RbacPrincipal::Any
        } else {
            RbacPrincipal::Not(Box::new(RbacPrincipal::Any))
        }
    }

    /// 型は読むが評価できない permission。`what` は欄の名前
    fn unsupported_perm(&mut self, what: &str) -> RbacPermission {
        Self::tell(&mut self.unsupported, what, self.effect);
        self.closed_perm()
    }

    fn unsupported_princ(&mut self, what: &str) -> RbacPrincipal {
        Self::tell(&mut self.unsupported, what, self.effect);
        self.closed_princ()
    }

    /// 値を読めない permission。`why` は理由
    fn refused_perm(&mut self, why: String) -> RbacPermission {
        Self::tell(&mut self.refused, &why, self.effect);
        self.closed_perm()
    }

    fn refused_princ(&mut self, why: String) -> RbacPrincipal {
        Self::tell(&mut self.refused, &why, self.effect);
        self.closed_princ()
    }

    /// 否定の中を変換する（安全側の値が反転する）
    fn negated<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        self.fallback = !self.fallback;
        let r = f(self);
        self.fallback = !self.fallback;
        r
    }
}

/// `PathMatcher` の照合（空なら `None` = 評価できない）。
fn path_matcher(pm: &PathMatcher) -> R<Option<StringMatcher>> {
    pm.path.as_ref().map(string_matcher).transpose()
}

// B-1116: 中身の無い集まりは断る（どれも xDS の定義で 1 つ以上が要る）。空の AND は「真」になって ALLOW が全員を許し、
// 空の OR は「偽」になって否定の下の ALLOW が全員を許し、DENY が誰も断らない
fn non_empty<'a, T>(list: &'a [T], what: &str) -> R<&'a [T]> {
    if list.is_empty() {
        return Err(format!("{what} without a member"));
    }
    Ok(list)
}

/// permission 1 つ。読めない葉は、その葉だけを安全な側の値にする。`hits` は中の断る欄で、中の規則に渡らなかった物が在れば、
/// この規則を閉じる
fn perm(x: &Permission, mut hits: Vec<Unread>, cx: &mut Cx) -> RbacPermission {
    let read = perm_or_reason(x, &mut hits, cx).unwrap_or_else(|e| cx.refused_perm(e));
    match kinds(&hits) {
        Some(what) => cx.unsupported_perm(&what),
        None => read,
    }
}

fn perm_or_reason(x: &Permission, hits: &mut Vec<Unread>, cx: &mut Cx) -> R<RbacPermission> {
    use permission::Rule as P;
    Ok(match &x.rule {
        Some(P::AndRules(s)) => {
            let list = non_empty(&s.rules, "and_rules")?;
            RbacPermission::And(members(list, &["and_rules", "rules"], hits, cx, perm))
        }
        Some(P::OrRules(s)) => {
            let list = non_empty(&s.rules, "or_rules")?;
            RbacPermission::Or(members(list, &["or_rules", "rules"], hits, cx, perm))
        }
        Some(P::Any(true)) => RbacPermission::Any,
        Some(P::Any(false)) => RbacPermission::Not(Box::new(RbacPermission::Any)),
        Some(P::Header(h)) => RbacPermission::Header(header(h)?),
        Some(P::UrlPath(pm)) => match path_matcher(pm)? {
            Some(m) => RbacPermission::Path(m),
            None => cx.unsupported_perm("Permission.url_path (10) without a path"),
        },
        Some(P::DestinationIp(c)) => RbacPermission::DestIp(cidr(c)?),
        // B-1291: 16 ビットに切り詰めると、65616 が 80 になる
        Some(P::DestinationPort(port)) => RbacPermission::DestPort(
            u16::try_from(*port).map_err(|_| format!("invalid destination_port {port}"))?,
        ),
        // 空の範囲は「偽」で、否定の下の ALLOW が全員を許し、DENY が誰も断らない
        Some(P::DestinationPortRange(r)) if r.start.max(0) >= r.end => {
            return Err(format!(
                "empty destination_port_range {}..{}",
                r.start, r.end
            ))
        }
        // 終端は含まないので、65536 まではポートの値だけ
        Some(P::DestinationPortRange(r)) if r.end > 65536 => {
            return Err(format!(
                "invalid destination_port_range {}..{}",
                r.start, r.end
            ))
        }
        Some(P::DestinationPortRange(r)) => RbacPermission::Or(
            (r.start.max(0)..r.end.max(0))
                .take(65536)
                .map(|p| RbacPermission::DestPort(p as u16))
                .collect(),
        ),
        Some(P::NotRule(n)) => {
            let own = take_under(hits, &[Seg::Field("not_rule")]);
            RbacPermission::Not(Box::new(cx.negated(|cx| perm(n, own, cx))))
        }
        Some(P::RequestedServerName(sm)) => RbacPermission::Sni(string_matcher(sm)?),
        // 評価できない: ポリシーの種類で安全側に倒す（ALLOW は一致させず、DENY は一致させる）
        Some(P::Metadata(_)) => cx.unsupported_perm("Permission.metadata (7)"),
        Some(P::Matcher(_)) => cx.unsupported_perm("Permission.matcher (12)"),
        None => {
            cx.unread += 1;
            cx.closed_perm()
        }
    })
}

/// principal 1 つ（[`perm`] と同じ）
fn princ(x: &Principal, mut hits: Vec<Unread>, cx: &mut Cx) -> RbacPrincipal {
    let read = princ_or_reason(x, &mut hits, cx).unwrap_or_else(|e| cx.refused_princ(e));
    match kinds(&hits) {
        Some(what) => cx.unsupported_princ(&what),
        None => read,
    }
}

fn princ_or_reason(x: &Principal, hits: &mut Vec<Unread>, cx: &mut Cx) -> R<RbacPrincipal> {
    use principal::Identifier as I;
    Ok(match &x.identifier {
        Some(I::AndIds(s)) => {
            let list = non_empty(&s.ids, "and_ids")?;
            RbacPrincipal::And(members(list, &["and_ids", "ids"], hits, cx, princ))
        }
        Some(I::OrIds(s)) => {
            let list = non_empty(&s.ids, "or_ids")?;
            RbacPrincipal::Or(members(list, &["or_ids", "ids"], hits, cx, princ))
        }
        Some(I::Any(true)) => RbacPrincipal::Any,
        Some(I::Any(false)) => RbacPrincipal::Not(Box::new(RbacPrincipal::Any)),
        Some(I::Authenticated(a)) => RbacPrincipal::Authenticated(match &a.principal_name {
            Some(sm) => Some(string_matcher(sm)?),
            None => None,
        }),
        Some(I::SourceIp(c)) => RbacPrincipal::SourceIp(cidr(c)?),
        Some(I::DirectRemoteIp(c)) => RbacPrincipal::DirectRemoteIp(cidr(c)?),
        Some(I::RemoteIp(c)) => RbacPrincipal::RemoteIp(cidr(c)?),
        Some(I::Header(h)) => RbacPrincipal::Header(header(h)?),
        // Envoy の principal の url_path は permission の url_path と同じ照合
        Some(I::UrlPath(pm)) => match path_matcher(pm)? {
            Some(m) => RbacPrincipal::Path(m),
            None => cx.unsupported_princ("Principal.url_path (9) without a path"),
        },
        Some(I::Metadata(m)) => {
            let pr = RbacPrincipal::Metadata {
                filter: m.filter.clone(),
                path: m.path.iter().map(|s| s.key.clone()).collect(),
                value: metadata_value(m)?,
            };
            if m.filter != JWT_AUTHN {
                // ほかのフィルタのメタデータは持っていない（「無い」と読むと、DENY が外れ、`invert` の ALLOW が全員を許す）
                cx.unsupported_princ("Principal.metadata (7) of another filter")
            } else if m.invert {
                RbacPrincipal::Not(Box::new(pr))
            } else {
                pr
            }
        }
        Some(I::NotId(n)) => {
            let own = take_under(hits, &[Seg::Field("not_id")]);
            RbacPrincipal::Not(Box::new(cx.negated(|cx| princ(n, own, cx))))
        }
        // waypoint: HBONE の mTLS の相手（`%DOWNSTREAM_PEER_URI_SAN%`）。veil は内部リスナーへ相手の ID を
        // そのまま引き継ぐので、認証済みの主体と同じに扱う
        Some(I::FilterState(f)) if f.key == "io.istio.peer_principal" => {
            match &f.string_match {
                Some(sm) => RbacPrincipal::Authenticated(Some(string_matcher(sm)?)),
                // B-1032: 文字列でない照合を「ID が在れば誰でも」と読まない
                None => cx.unsupported_princ("Principal.filter_state (12) without a string match"),
            }
        }
        Some(I::FilterState(f)) => {
            return Err(format!("unsupported RBAC filter_state principal {}", f.key));
        }
        None => {
            cx.unread += 1;
            cx.closed_princ()
        }
    })
}

/// メタデータを持っている、ただ 1 つのフィルタ（検証済みの JWT の payload）
const JWT_AUTHN: &str = "envoy.filters.http.jwt_authn";

fn metadata_value(m: &MetadataMatcher) -> R<MetaMatch> {
    let v = m.value.as_ref().ok_or("metadata matcher without a value")?;
    meta_match(v)
}

/// ルートの条件 `dynamic_metadata`。評価できるのは、検証済みの JWT の payload への条件だけ（istiod は
/// VirtualService の `@request.auth.claims` を `["payload", <claim>…]` で送る）。ほかは断る（B-1023）
pub(super) fn claim_match(m: &MetadataMatcher) -> R<ClaimMatch> {
    let path: Vec<String> = m.path.iter().map(|s| s.key.clone()).collect();
    if m.filter != JWT_AUTHN
        || path.first().is_none_or(|k| k != "payload")
        || path.iter().any(String::is_empty)
    {
        return Err(format!(
            "unsupported match condition: dynamic_metadata {}{path:?} (only the verified JWT payload can be \
             matched)",
            m.filter
        ));
    }
    Ok(ClaimMatch {
        value: metadata_value(m).map_err(|e| format!("dynamic_metadata {path:?}: {e}"))?,
        invert: m.invert,
        path,
    })
}

// B-1023: 読めない値の照合は断る。「一致しない」に落とすと、DENY の規則が外れ、`invert` の下で全部に一致する
fn meta_match(v: &ValueMatcher) -> R<MetaMatch> {
    use value_matcher::Pattern as V;
    Ok(match &v.pattern {
        Some(V::StringMatch(sm)) => MetaMatch::Str(string_matcher(sm)?),
        Some(V::BoolMatch(b)) => MetaMatch::Bool(*b),
        Some(V::PresentMatch(p)) => MetaMatch::Present(*p),
        Some(V::ListMatch(l)) => match &l.one_of {
            Some(inner) => MetaMatch::List(Box::new(meta_match(inner)?)),
            None => return Err("metadata list matcher without a value matcher".into()),
        },
        // B-1023: 空の OR は「偽」で、`invert` の下で全部に一致する
        Some(V::OrMatch(o)) => MetaMatch::Or(
            non_empty(&o.value_matchers, "metadata or_match")?
                .iter()
                .map(meta_match)
                .collect::<R<_>>()?,
        ),
        Some(V::NullMatch(_)) => {
            return Err("unsupported metadata value matcher: null_match".into())
        }
        Some(V::DoubleMatch(_)) => {
            return Err("unsupported metadata value matcher: double_match".into())
        }
        None => return Err("metadata value matcher without a supported pattern".into()),
    })
}

// ---------------------------------------------------------------------------
// 評価
// ---------------------------------------------------------------------------

/// 評価に使う要求・接続の属性。
pub struct RbacInput<'a> {
    pub header: &'a dyn Fn(&str) -> Option<bytes::Bytes>,
    pub path: &'a [u8],
    pub dst: Option<std::net::SocketAddr>,
    pub sni: Option<&'a str>,
    /// mTLS の相手の ID（URI SAN）
    pub principal: Option<&'a str>,
    pub direct_remote: Option<std::net::IpAddr>,
    /// 元のクライアントのアドレス。`X-Forwarded-For` の選んだ項目を読めなければ `Err`（それを見る条件だけが評価できなくなる）
    pub remote: Result<std::net::IpAddr, Unevaluable>,
    /// フィルタのメタデータ（フィルタ名, パス）→ 値（JWT の payload 等）
    pub metadata: &'a dyn Fn(&str, &[String]) -> Option<serde_json::Value>,
    /// HTTP の属性を持つか（TCP の RBAC はヘッダ・パスの条件に一致しない）
    pub http: bool,
}

/// 要求のパス（クエリを除く）の照合。TCP の RBAC では一致しない。
fn path_matches(m: &StringMatcher, i: &RbacInput<'_>) -> Matched {
    if !i.http {
        return Ok(false);
    }
    let p = i.path;
    m.matches(p.split(|&b| b == b'?').next().unwrap_or(p))
}

/// ヘッダの照合。TCP の RBAC では一致しない。
fn header_matches(h: &HeaderMatch, i: &RbacInput<'_>) -> Matched {
    if !i.http {
        return Ok(false);
    }
    h.matches((i.header)(&h.name).as_deref())
}

// 評価できない値（`Err`）は、否定の下でも評価できないまま上へ返す。AND・OR は [`Matched`] の 3 値の論理で合わせる
fn eval_perm(x: &RbacPermission, i: &RbacInput<'_>) -> Matched {
    match x {
        RbacPermission::Any => Ok(true),
        RbacPermission::And(v) => match_all(v, |p| eval_perm(p, i)),
        RbacPermission::Or(v) => match_any(v, |p| eval_perm(p, i)),
        RbacPermission::Not(p) => eval_perm(p, i).map(|m| !m),
        RbacPermission::Header(h) => header_matches(h, i),
        RbacPermission::Path(m) => path_matches(m, i),
        RbacPermission::DestIp(c) => Ok(i.dst.is_some_and(|d| c.contains(d.ip()))),
        RbacPermission::DestPort(port) => Ok(i.dst.is_some_and(|d| d.port() == *port)),
        RbacPermission::Sni(m) => i.sni.map_or(Ok(false), |s| m.matches(s.as_bytes())),
    }
}

fn eval_princ(x: &RbacPrincipal, i: &RbacInput<'_>) -> Matched {
    match x {
        RbacPrincipal::Any => Ok(true),
        RbacPrincipal::And(v) => match_all(v, |p| eval_princ(p, i)),
        RbacPrincipal::Or(v) => match_any(v, |p| eval_princ(p, i)),
        RbacPrincipal::Not(p) => eval_princ(p, i).map(|m| !m),
        RbacPrincipal::Authenticated(m) => match (i.principal, m) {
            (Some(_), None) => Ok(true),
            // Istio は "spiffe://" を外した値でも照合する（cluster.local/ns/x/sa/y）
            (Some(pr), Some(m)) => match (m.matches(pr.as_bytes()), pr.strip_prefix("spiffe://")) {
                (Ok(false), Some(s)) => m.matches(s.as_bytes()),
                (r, _) => r,
            },
            (None, _) => Ok(false),
        },
        RbacPrincipal::SourceIp(c) | RbacPrincipal::DirectRemoteIp(c) => {
            Ok(i.direct_remote.is_some_and(|ip| c.contains(ip)))
        }
        RbacPrincipal::RemoteIp(c) => i.remote.map(|ip| c.contains(ip)),
        RbacPrincipal::Header(h) => header_matches(h, i),
        RbacPrincipal::Path(m) => path_matches(m, i),
        RbacPrincipal::Metadata {
            filter,
            path,
            value,
        } => value.matches((i.metadata)(filter, path).as_ref()),
    }
}

/// ポリシー 1 つ（permissions の OR と、principals の OR の AND）に一致するか。
fn policy_matches(pol: &RbacPolicy, i: &RbacInput<'_>) -> Matched {
    match_both(match_any(&pol.permissions, |p| eval_perm(p, i)), || {
        match_any(&pol.principals, |p| eval_princ(p, i))
    })
}

/// ポリシーの名前（一致したもの）。ポリシーの並びは OR なので、評価できないポリシーが在っても、後ろのどれかに一致すればそれを
/// 返す（ポリシーは名前の順に並ぶ。結果を名前の付け方に依らせない）。一致する物が無く、評価できない物が在れば `Err`。
pub fn matched_policy<'c>(
    cfg: &'c RbacCfg,
    i: &RbacInput<'_>,
) -> Result<Option<&'c str>, Unevaluable> {
    let mut unevaluable = false;
    for (n, pol) in &cfg.policies {
        match policy_matches(pol, i) {
            Ok(false) => {}
            Ok(true) => return Ok(Some(n)),
            Err(Unevaluable) => unevaluable = true,
        }
    }
    if unevaluable {
        return Err(Unevaluable);
    }
    Ok(None)
}

/// 許可するか（shadow と LOG は常に許可。shadow の判定はログだけ）。判定が評価できない値に依って変わり得る
/// ときだけ、ALLOW・DENY のどちらでも `Err`（呼び出し元は断る）。
pub fn allowed(cfg: &RbacCfg, i: &RbacInput<'_>) -> Matched {
    let m = matched_policy(cfg, i);
    let allow = match cfg.action {
        RbacAction::Allow => m.map(|m| m.is_some()),
        RbacAction::Deny => m.map(|m| m.is_none()),
        RbacAction::Log => Ok(true),
    };
    if cfg.shadow {
        if allow != Ok(true) {
            ftlog::debug!("[mesh] RBAC (dry-run) would deny (policy {:?})", m);
        }
        return Ok(true);
    }
    allow
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 評価できない値の無い要求の判定
    fn allowed(cfg: &RbacCfg, i: &RbacInput<'_>) -> bool {
        super::allowed(cfg, i).unwrap()
    }

    /// 走査の指摘の無い規則の変換
    fn from_rules(rules: Option<&Rbac>, shadow: Option<&Rbac>) -> R<RbacCfg> {
        super::from_rules(rules, shadow, &mut Unreads::default())
    }

    fn eval_princ(x: &RbacPrincipal, i: &RbacInput<'_>) -> bool {
        super::eval_princ(x, i).unwrap()
    }

    fn input<'a>(
        principal: Option<&'a str>,
        path: &'a [u8],
        hdr: &'a dyn Fn(&str) -> Option<bytes::Bytes>,
        md: &'a dyn Fn(&str, &[String]) -> Option<serde_json::Value>,
    ) -> RbacInput<'a> {
        RbacInput {
            header: hdr,
            path,
            dst: Some("10.0.0.1:8080".parse().unwrap()),
            sni: None,
            principal,
            direct_remote: Some("10.0.0.2".parse().unwrap()),
            remote: Ok("10.0.0.2".parse().unwrap()),
            metadata: md,
            http: true,
        }
    }

    /// ambient の waypoint の認可: 相手の ID は filter state（`io.istio.peer_principal`）で来る（F-224）。
    #[test]
    fn waypoint_filter_state_principal_is_decoded_and_matched() {
        use prost::Message;
        let pr = Principal {
            identifier: Some(principal::Identifier::FilterState(FilterStateMatcher {
                key: "io.istio.peer_principal".into(),
                string_match: Some(p::StringMatcher {
                    ignore_case: false,
                    pattern: Some(p::string_matcher::Pattern::Exact(
                        "spiffe://cluster.local/ns/demo/sa/client".into(),
                    )),
                }),
            })),
        };
        // ワイヤ形式を経由しても失われない（oneof の tags に 12 が無いと None になり全拒否になっていた）
        let decoded = Principal::decode(pr.encode_to_vec().as_slice()).unwrap();
        let x = princ(&decoded, Vec::new(), &mut Cx::new(RbacAction::Allow));
        let none = |_: &str| None;
        let md = |_: &str, _: &[String]| None;
        assert!(eval_princ(
            &x,
            &input(
                Some("spiffe://cluster.local/ns/demo/sa/client"),
                b"/",
                &none,
                &md
            )
        ));
        assert!(!eval_princ(
            &x,
            &input(
                Some("spiffe://cluster.local/ns/demo/sa/other"),
                b"/",
                &none,
                &md
            )
        ));
    }

    #[test]
    fn allow_policy_by_principal_and_method() {
        let cfg = RbacCfg {
            action: RbacAction::Allow,
            shadow: false,
            policies: vec![(
                "ns[demo]-policy[allow-get]-rule[0]".into(),
                RbacPolicy {
                    permissions: vec![RbacPermission::Header(HeaderMatch {
                        name: ":method".into(),
                        kind: HeaderMatchKind::Str(StringMatcher::exact("GET")),
                        invert: false,
                        treat_missing_as_empty: false,
                    })],
                    principals: vec![RbacPrincipal::Authenticated(Some(StringMatcher::exact(
                        "spiffe://cluster.local/ns/demo/sa/client",
                    )))],
                },
            )],
        };
        let get = |n: &str| (n == ":method").then(|| bytes::Bytes::from_static(b"GET"));
        let post = |n: &str| (n == ":method").then(|| bytes::Bytes::from_static(b"POST"));
        let md = |_: &str, _: &[String]| None;
        assert!(allowed(
            &cfg,
            &input(
                Some("spiffe://cluster.local/ns/demo/sa/client"),
                b"/",
                &get,
                &md
            )
        ));
        assert!(!allowed(
            &cfg,
            &input(
                Some("spiffe://cluster.local/ns/demo/sa/client"),
                b"/",
                &post,
                &md
            )
        ));
        assert!(!allowed(&cfg, &input(None, b"/", &get, &md)));
        assert!(!allowed(
            &cfg,
            &input(
                Some("spiffe://cluster.local/ns/other/sa/x"),
                b"/",
                &get,
                &md
            )
        ));
    }

    #[test]
    fn deny_policy() {
        let cfg = RbacCfg {
            action: RbacAction::Deny,
            shadow: false,
            policies: vec![(
                "deny-admin".into(),
                RbacPolicy {
                    permissions: vec![RbacPermission::Path(StringMatcher {
                        pattern: StrMatch::Prefix("/admin".into()),
                        ignore_case: false,
                    })],
                    principals: vec![RbacPrincipal::Any],
                },
            )],
        };
        let h = |_: &str| None;
        let md = |_: &str, _: &[String]| None;
        assert!(!allowed(&cfg, &input(None, b"/admin/x", &h, &md)));
        assert!(allowed(&cfg, &input(None, b"/public?a=/admin", &h, &md)));
    }

    fn prefix(p: &str) -> p::StringMatcher {
        p::StringMatcher {
            ignore_case: false,
            pattern: Some(p::string_matcher::Pattern::Prefix(p.into())),
        }
    }

    fn rbac(action: i32, pol: Policy) -> Rbac {
        Rbac {
            action,
            policies: [("p".to_string(), pol)].into_iter().collect(),
        }
    }

    fn any_principal() -> Principal {
        Principal {
            identifier: Some(principal::Identifier::Any(true)),
        }
    }

    /// 評価できない permission（metadata・matcher）は DENY では一致させる（何も拒否しないポリシーにしない）。
    #[test]
    fn unsupported_permission_in_deny_policy_denies() {
        let h = |_: &str| None;
        let md = |_: &str, _: &[String]| None;
        for rule in [
            permission::Rule::Metadata(MetadataMatcher::default()),
            permission::Rule::Matcher(p::Unparsed::default()),
        ] {
            let pol = Policy {
                permissions: vec![Permission { rule: Some(rule) }],
                principals: vec![any_principal()],
                condition: None,
                checked_condition: None,
            };
            let cfg = from_rules(Some(&rbac(1, pol.clone())), None).unwrap();
            assert!(!allowed(&cfg, &input(None, b"/", &h, &md)));
            // ALLOW では一致させない（誰も通さない）
            let cfg = from_rules(Some(&rbac(0, pol)), None).unwrap();
            assert!(!allowed(&cfg, &input(None, b"/", &h, &md)));
        }
    }

    /// 否定の下では安全側が反転する（DENY の `not_rule { metadata }` も一致させる）。
    #[test]
    fn unsupported_permission_under_not_rule_flips() {
        let h = |_: &str| None;
        let md = |_: &str, _: &[String]| None;
        let not_md = Permission {
            rule: Some(permission::Rule::NotRule(Box::new(Permission {
                rule: Some(permission::Rule::Metadata(MetadataMatcher::default())),
            }))),
        };
        let pol = Policy {
            permissions: vec![not_md],
            principals: vec![any_principal()],
            condition: None,
            checked_condition: None,
        };
        let cfg = from_rules(Some(&rbac(1, pol.clone())), None).unwrap();
        assert!(!allowed(&cfg, &input(None, b"/", &h, &md)));
        let cfg = from_rules(Some(&rbac(0, pol)), None).unwrap();
        assert!(!allowed(&cfg, &input(None, b"/", &h, &md)));
    }

    /// principal の url_path は全員ではなくパスの照合（ALLOW が全員を通さない）。
    #[test]
    fn principal_url_path_matches_path_only() {
        let h = |_: &str| None;
        let md = |_: &str, _: &[String]| None;
        let pol = Policy {
            permissions: vec![Permission {
                rule: Some(permission::Rule::Any(true)),
            }],
            principals: vec![Principal {
                identifier: Some(principal::Identifier::UrlPath(PathMatcher {
                    path: Some(prefix("/public")),
                })),
            }],
            condition: None,
            checked_condition: None,
        };
        let cfg = from_rules(Some(&rbac(0, pol)), None).unwrap();
        assert!(allowed(&cfg, &input(None, b"/public/a", &h, &md)));
        assert!(!allowed(&cfg, &input(None, b"/admin", &h, &md)));
    }

    fn regex(re: &str) -> p::StringMatcher {
        p::StringMatcher {
            ignore_case: false,
            pattern: Some(p::string_matcher::Pattern::SafeRegex(p::RegexMatcher {
                regex: re.into(),
            })),
        }
    }

    /// 1 つの条件（permission か principal）だけの DENY のポリシー
    fn deny(rule: Option<permission::Rule>, id: Option<principal::Identifier>) -> Rbac {
        policy_of(1, rule, id)
    }

    /// 1 つの条件（permission か principal）だけのポリシー（action は 0 = ALLOW・1 = DENY）
    fn policy_of(
        action: i32,
        rule: Option<permission::Rule>,
        id: Option<principal::Identifier>,
    ) -> Rbac {
        let rule = rule.unwrap_or(permission::Rule::Any(true));
        let id = id.unwrap_or(principal::Identifier::Any(true));
        rbac(
            action,
            Policy {
                permissions: vec![Permission { rule: Some(rule) }],
                principals: vec![Principal {
                    identifier: Some(id),
                }],
                condition: None,
                checked_condition: None,
            },
        )
    }

    /// B-1024: DENY の規則の正規表現は、短い枝が先に書いてあっても値の全体に一致する（以前は `/admin|/admin/x` の DENY が
    /// `/admin/x` を通した）。パス・ヘッダ・SNI・相手の ID（SAN）・メタデータの条件のどれでも
    #[test]
    fn b1024_deny_regex_covers_the_whole_value() {
        use permission::Rule as P;
        use principal::Identifier as I;
        let header = |specifier| p::HeaderMatcher {
            name: "x".into(),
            specifier: Some(specifier),
            ..Default::default()
        };
        let url = |re| PathMatcher {
            path: Some(regex(re)),
        };
        // 値は `ab`（枝は `a`・`ab`）。一致しない値は `abc`
        let rules = [
            ("path", deny(Some(P::UrlPath(url("/a|/ab"))), None)),
            (
                "header safe_regex_match",
                deny(
                    Some(P::Header(header(
                        p::header_matcher::Specifier::SafeRegexMatch(p::RegexMatcher {
                            regex: "a|ab".into(),
                        }),
                    ))),
                    None,
                ),
            ),
            (
                "header string_match",
                deny(
                    Some(P::Header(header(
                        p::header_matcher::Specifier::StringMatch(regex("a|ab")),
                    ))),
                    None,
                ),
            ),
            (
                "sni",
                deny(Some(P::RequestedServerName(regex("a|ab"))), None),
            ),
            (
                "principal",
                deny(
                    None,
                    Some(I::Authenticated(principal::Authenticated {
                        principal_name: Some(regex("spiffe://a|spiffe://ab")),
                    })),
                ),
            ),
            (
                "principal path",
                deny(None, Some(I::UrlPath(url("/a|/ab")))),
            ),
            (
                "principal header",
                deny(
                    None,
                    Some(I::Header(header(
                        p::header_matcher::Specifier::StringMatch(regex("a|ab")),
                    ))),
                ),
            ),
            (
                "metadata",
                deny(
                    None,
                    Some(I::Metadata(MetadataMatcher {
                        filter: JWT_AUTHN.into(),
                        value: Some(ValueMatcher {
                            pattern: Some(value_matcher::Pattern::StringMatch(regex("a|ab"))),
                        }),
                        ..Default::default()
                    })),
                ),
            ),
        ];
        let mut wrong = Vec::new();
        for (what, rules) in rules {
            let cfg = from_rules(Some(&rules), None).unwrap();
            for (v, denied) in [("a", true), ("ab", true), ("abc", false), ("xab", false)] {
                let (path, id) = (format!("/{v}?q=/ab"), format!("spiffe://{v}"));
                let h = |n: &str| (n == "x").then(|| bytes::Bytes::from_static(v.as_bytes()));
                let md = |_: &str, _: &[String]| Some(serde_json::Value::from(v));
                let mut i = input(Some(&id), path.as_bytes(), &h, &md);
                i.sni = Some(v);
                if allowed(&cfg, &i) == denied {
                    wrong.push((what, v));
                }
            }
        }
        assert!(wrong.is_empty(), "wrong decisions: {wrong:?}");
    }

    /// B-1024: 作れない正規表現の規則は、DENY なら常に一致させ、理由を NACK に出す（「一致しない規則」として受けると DENY が
    /// 効かない）
    #[test]
    fn b1024_unusable_regex_in_a_policy_is_closed() {
        let wrong: Vec<&str> = ["(", "/a)|(?:/b", "(?x)/a # note", "(?=/a)/a"]
            .into_iter()
            .filter(|re| {
                let r = deny(Some(permission::Rule::RequestedServerName(regex(re))), None);
                let (cfg, notes) =
                    crate::mesh::httpcore::collect_notes(|| from_rules(Some(&r), None));
                let closed = matches!(
                    cfg.unwrap().policies[0].1.permissions[..],
                    [RbacPermission::Any]
                );
                let told = notes.closed_summary().unwrap_or_default();
                !(closed && told.contains("always matches (DENY)"))
            })
            .collect();
        assert!(wrong.is_empty(), "not closed: {wrong:?}");
    }

    /// B-1024: 受け取った設定（`Any`）の DENY が、実際の要求を 403 で断る（規則に当たらない要求は通る）
    #[test]
    fn b1024_deny_regex_answers_403() {
        use crate::mesh::testing::{self, Opts};
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let filter = RbacFilterHttp {
            rules: Some(deny(
                Some(permission::Rule::UrlPath(PathMatcher {
                    path: Some(regex("/admin|/admin/x")),
                })),
                None,
            )),
            ..Default::default()
        };
        let any = Any {
            type_url: T_HTTP_RBAC.into(),
            value: prost::Message::encode_to_vec(&filter),
        };
        let m = testing::mesh(Opts {
            filters: vec![HttpFilterCfg::Rbac(std::sync::Arc::new(
                http_rbac(&any).unwrap(),
            ))],
            direct: Some((200, b"ok")),
            ..Opts::default()
        });
        crate::runtime::block_on(async move {
            let r = testing::h1_exchange(
                &m.ctx,
                &[
                    b"GET /admin HTTP/1.1\r\nhost: svc\r\n\r\n",
                    b"GET /admin/x?a=1 HTTP/1.1\r\nhost: svc\r\n\r\n",
                    b"GET /admin/y HTTP/1.1\r\nhost: svc\r\n\r\n",
                ],
            )
            .await;
            let status: Vec<u16> = r.iter().map(|r| r.status).collect();
            assert_eq!(status, [403, 403, 200]);
        });
    }

    /// 条件 1 つのポリシーが、パス・ヘッダ `x`・相手の ID のどれも `v` の要求を通すか
    fn passes(
        action: i32,
        rule: Option<permission::Rule>,
        id: Option<principal::Identifier>,
        v: &str,
    ) -> bool {
        let cfg = from_rules(Some(&policy_of(action, rule, id)), None).unwrap();
        let (path, peer) = (format!("/{v}"), format!("spiffe://{v}"));
        let h = |n: &str| (n == "x").then(|| bytes::Bytes::from(path.clone()));
        let md = |_: &str, _: &[String]| None;
        allowed(&cfg, &input(Some(&peer), path.as_bytes(), &h, &md))
    }

    fn admin_path() -> permission::Rule {
        permission::Rule::UrlPath(PathMatcher {
            path: Some(regex("/admin|/admin/x")),
        })
    }

    /// B-1024: ALLOW の正規表現は、値の全体に一致する要求だけを通す
    #[test]
    fn b1024_allow_regex_is_a_full_match() {
        for (v, want) in [
            ("admin", true),
            ("admin/x", true),
            ("admin/xy", false),
            ("z/admin", false),
        ] {
            assert_eq!(passes(0, Some(admin_path()), None, v), want, "{v}");
        }
    }

    /// B-1024: `not_rule` の下の正規表現も全体一致。否定の ALLOW は `/admin/x` を断り、否定の DENY は通す
    #[test]
    fn b1024_not_rule_regex_is_a_full_match() {
        let not = || {
            Some(permission::Rule::NotRule(Box::new(Permission {
                rule: Some(admin_path()),
            })))
        };
        for (v, matched) in [("admin/x", true), ("admin/xy", false), ("z/admin", false)] {
            assert_eq!(passes(0, not(), None, v), !matched, "ALLOW {v}");
            assert_eq!(passes(1, not(), None, v), matched, "DENY {v}");
        }
    }

    /// B-1024: `not_id` の下の正規表現も全体一致（相手の ID）
    #[test]
    fn b1024_not_id_regex_is_a_full_match() {
        let not = || {
            let id = principal::Identifier::Authenticated(principal::Authenticated {
                principal_name: Some(regex("spiffe://admin|spiffe://admin/x")),
            });
            Some(principal::Identifier::NotId(Box::new(Principal {
                identifier: Some(id),
            })))
        };
        for (v, matched) in [("admin/x", true), ("admin/xy", false), ("z/admin", false)] {
            assert_eq!(passes(0, None, not(), v), !matched, "ALLOW {v}");
            assert_eq!(passes(1, None, not(), v), matched, "DENY {v}");
        }
    }

    /// B-1024: `invert_match` の付いたヘッダの正規表現も全体一致
    #[test]
    fn b1024_inverted_header_regex_is_a_full_match() {
        let not = || {
            Some(permission::Rule::Header(p::HeaderMatcher {
                name: "x".into(),
                invert_match: true,
                specifier: Some(p::header_matcher::Specifier::SafeRegexMatch(
                    p::RegexMatcher {
                        regex: "/admin|/admin/x".into(),
                    },
                )),
                ..Default::default()
            }))
        };
        for (v, matched) in [("admin/x", true), ("admin/xy", false), ("z/admin", false)] {
            assert_eq!(passes(0, not(), None, v), !matched, "ALLOW {v}");
            assert_eq!(passes(1, not(), None, v), matched, "DENY {v}");
        }
    }
}

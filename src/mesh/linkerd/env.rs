//! proxy-injector が渡す環境変数（`LINKERD2_PROXY_*`）。対象の版（edge-26.10 / proxy v2.370）の注入テンプレートと
//! linkerd2-proxy の `linkerd/app/src/env.rs` から、veil が使うものだけを読む。

use crate::mesh::model::Cidr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

/// 既定のポリシーの名前と、`cluster-*` の名前が使うクラスタの網（コンマ区切りの CIDR）
const DEFAULT_POLICY: &str = "LINKERD2_PROXY_INBOUND_DEFAULT_POLICY";
const CLUSTER_NETWORKS: &str = "LINKERD2_PROXY_POLICY_CLUSTER_NETWORKS";

/// inbound のポートのポリシーが制御プレーンから届くまでの既定
#[derive(Debug, Clone)]
pub enum DefaultPolicy {
    Deny,
    /// `networks` の中の相手を許す（`authenticated` なら、メッシュの ID の在る相手だけ）
    Allow {
        authenticated: bool,
        networks: Vec<Cidr>,
    },
}

impl DefaultPolicy {
    /// 環境変数（`get`）から読む。読めない物は `Deny` にする。2 つ目は起動の時に出す警告
    // B-1026: 知らない名前を許可に、`cluster-*` を網の条件の無い許可に読み替えていた
    pub(super) fn read(get: impl Fn(&str) -> Option<String>) -> (Self, Option<String>) {
        let allow = |authenticated, networks| DefaultPolicy::Allow {
            authenticated,
            networks,
        };
        // B-1332: IPv4 の網だけだと、ポリシーが届かない間、IPv6 の相手を断る
        let everywhere = || {
            [
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            ]
            .map(|addr| Cidr { addr, len: 0 })
            .to_vec()
        };
        let name = get(DEFAULT_POLICY).unwrap_or_else(|| "all-unauthenticated".into());
        match name.as_str() {
            "deny" => (DefaultPolicy::Deny, None),
            "all-authenticated" => (allow(true, everywhere()), None),
            "all-unauthenticated" => (allow(false, everywhere()), None),
            "cluster-authenticated" | "cluster-unauthenticated" => {
                match networks(get(CLUSTER_NETWORKS)) {
                    Ok(nets) => (allow(name == "cluster-authenticated", nets), None),
                    Err(why) => (
                        DefaultPolicy::Deny,
                        Some(format!(
                            "{CLUSTER_NETWORKS} {why}; {DEFAULT_POLICY}={name} is treated as deny"
                        )),
                    ),
                }
            }
            "audit" => (
                allow(false, everywhere()),
                Some(format!(
                    "{DEFAULT_POLICY}=audit allows every client; audit records are not supported"
                )),
            ),
            _ => (
                DefaultPolicy::Deny,
                Some(format!(
                    "{DEFAULT_POLICY} has an unknown value \"{}\"; it is treated as deny",
                    crate::config::shown(&name)
                )),
            ),
        }
    }
}

/// コンマ区切りの CIDR の一覧。1 つでも読めない・1 つも無いなら `Err`
fn networks(v: Option<String>) -> Result<Vec<Cidr>, String> {
    let v = v.ok_or("is not set")?;
    let nets = v
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            cidr(s).ok_or_else(|| {
                format!(
                    "has an entry that is not a network (\"{}\")",
                    crate::config::shown(s)
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if nets.is_empty() {
        return Err("is empty".into());
    }
    Ok(nets)
}

/// `10.0.0.0/8`・`fd00::/8` 形式
fn cidr(v: &str) -> Option<Cidr> {
    let (addr, len) = v.split_once('/')?;
    let addr: IpAddr = addr.parse().ok()?;
    let len = len
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| len.parse::<u8>().ok())??;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    (len <= max).then_some(Cidr { addr, len })
}

#[derive(Debug, Clone)]
pub struct Config {
    pub inbound_addr: SocketAddr,
    pub outbound_addr: SocketAddr,
    pub admin_addr: SocketAddr,
    /// tap の制御ポート（4190）と、受け付ける tap サービスの ID（viz の tap-injector が入れる）
    pub control_addr: SocketAddr,
    pub tap_name: Option<String>,
    /// 制御プレーン（`host:port`）と、その TLS のサーバの ID
    pub dst_addr: String,
    pub dst_name: String,
    pub policy_addr: String,
    pub policy_name: String,
    pub identity_addr: String,
    pub identity_name: String,
    /// 自分の ID（`sa.ns.serviceaccount.identity.linkerd.cluster.local`）
    pub local_name: String,
    /// `linkerd2-proxy-identity` が作った鍵（`key.p8`）と CSR（`csr.der`）の置き場所
    pub identity_dir: String,
    pub token_file: String,
    pub trust_anchors: String,
    /// `{"ns":"..","pod":".."}`（Policy の `workload`）
    pub workload: String,
    /// `{"ns":"..","nodeName":"..","pod":".."}`（Destination の `context_token`）
    pub dst_context: String,
    /// Policy が届かないときの既定と、その読みの警告（ログの準備ができてから出す）
    pub default_policy: DefaultPolicy,
    pub default_policy_warning: Option<String>,
    /// プロトコルの検出をしない inbound のポート（opaque）
    pub opaque_ports: Vec<u16>,
    pub cores: usize,
    pub shutdown_enabled: bool,
    pub outbound_connect_timeout: Duration,
    pub inbound_connect_timeout: Duration,
    pub log: String,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn addr(name: &str, default: &str) -> SocketAddr {
    var(name)
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| default.parse().expect("default address"))
}

/// `100ms`・`3s`・`5m`・`1h` 形式。
pub fn duration(v: &str) -> Option<Duration> {
    let v = v.trim();
    let (n, unit) = v.split_at(v.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = n.parse().ok()?;
    Some(match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n * 60),
        "h" => Duration::from_secs(n * 3600),
        _ => return None,
    })
}

/// ポートの一覧（`25,587,3306` や範囲 `4000-4010`）。
pub fn ports(v: &str) -> Vec<u16> {
    let mut out = Vec::new();
    for part in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.parse::<u16>(), b.parse::<u16>()) {
                    out.extend(a..=b.min(a.saturating_add(4096)));
                }
            }
            None => {
                if let Ok(p) = part.parse() {
                    out.push(p);
                }
            }
        }
    }
    out
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let req = |n: &str| var(n).ok_or_else(|| format!("{} is not set", n));
        let d = |n: &str, def: Duration| var(n).and_then(|v| duration(&v)).unwrap_or(def);
        // 空の値・UTF-8 でない値を「無い」と読まない（無い時の既定は許可）
        let (default_policy, default_policy_warning) =
            DefaultPolicy::read(|n| std::env::var_os(n).map(|v| v.to_string_lossy().into_owned()));
        Ok(Config {
            inbound_addr: addr("LINKERD2_PROXY_INBOUND_LISTEN_ADDR", "0.0.0.0:4143"),
            outbound_addr: addr("LINKERD2_PROXY_OUTBOUND_LISTEN_ADDR", "127.0.0.1:4140"),
            admin_addr: addr("LINKERD2_PROXY_ADMIN_LISTEN_ADDR", "0.0.0.0:4191"),
            control_addr: addr("LINKERD2_PROXY_CONTROL_LISTEN_ADDR", "0.0.0.0:4190"),
            tap_name: var("LINKERD2_PROXY_TAP_SVC_NAME"),
            dst_addr: req("LINKERD2_PROXY_DESTINATION_SVC_ADDR")?,
            dst_name: var("LINKERD2_PROXY_DESTINATION_SVC_NAME").unwrap_or_default(),
            policy_addr: req("LINKERD2_PROXY_POLICY_SVC_ADDR")?,
            policy_name: var("LINKERD2_PROXY_POLICY_SVC_NAME").unwrap_or_default(),
            identity_addr: req("LINKERD2_PROXY_IDENTITY_SVC_ADDR")?,
            identity_name: var("LINKERD2_PROXY_IDENTITY_SVC_NAME").unwrap_or_default(),
            local_name: req("LINKERD2_PROXY_IDENTITY_LOCAL_NAME")?,
            identity_dir: var("LINKERD2_PROXY_IDENTITY_DIR")
                .unwrap_or_else(|| "/var/run/linkerd/identity/end-entity".into()),
            token_file: req("LINKERD2_PROXY_IDENTITY_TOKEN_FILE")?,
            trust_anchors: req("LINKERD2_PROXY_IDENTITY_TRUST_ANCHORS")?,
            workload: var("LINKERD2_PROXY_POLICY_WORKLOAD")
                .unwrap_or_default()
                .trim()
                .to_string(),
            dst_context: var("LINKERD2_PROXY_DESTINATION_CONTEXT")
                .unwrap_or_default()
                .trim()
                .to_string(),
            default_policy,
            default_policy_warning,
            opaque_ports: var("LINKERD2_PROXY_INBOUND_PORTS_DISABLE_PROTOCOL_DETECTION")
                .map(|v| ports(&v))
                .unwrap_or_default(),
            cores: var("LINKERD2_PROXY_CORES")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1),
            shutdown_enabled: var("LINKERD2_PROXY_SHUTDOWN_ENDPOINT_ENABLED")
                .is_some_and(|v| v == "true"),
            outbound_connect_timeout: d(
                "LINKERD2_PROXY_OUTBOUND_CONNECT_TIMEOUT",
                Duration::from_secs(1),
            ),
            inbound_connect_timeout: d(
                "LINKERD2_PROXY_INBOUND_CONNECT_TIMEOUT",
                Duration::from_millis(100),
            ),
            log: var("LINKERD2_PROXY_LOG").unwrap_or_else(|| "warn".into()),
        })
    }

    /// `LINKERD2_PROXY_LOG`（`warn,linkerd=info,...`）から veil のログの水準を決める（`linkerd=` の指定を優先）。
    pub fn log_level(&self) -> &'static str {
        let mut lvl = "warn";
        for part in self.log.split(',') {
            let (k, v) = match part.split_once('=') {
                Some((k, v)) => (k.trim(), v.trim()),
                None => ("", part.trim()),
            };
            if k.is_empty() || k == "linkerd" {
                lvl = match v {
                    "trace" => "trace",
                    "debug" => "debug",
                    "info" => "info",
                    "error" => "error",
                    _ => "warn",
                };
            }
        }
        lvl
    }
}

#[cfg(test)]
impl Config {
    /// 試験用の設定（注入テンプレートの既定のポート。制御プレーンには繋がない）
    pub(crate) fn for_test(default_policy: &str) -> Self {
        let (default_policy, default_policy_warning) =
            DefaultPolicy::read(|n| (n == DEFAULT_POLICY).then(|| default_policy.to_string()));
        Config {
            inbound_addr: "0.0.0.0:4143".parse().unwrap(),
            outbound_addr: "127.0.0.1:4140".parse().unwrap(),
            admin_addr: "0.0.0.0:4191".parse().unwrap(),
            control_addr: "0.0.0.0:4190".parse().unwrap(),
            tap_name: None,
            dst_addr: String::new(),
            dst_name: String::new(),
            policy_addr: String::new(),
            policy_name: String::new(),
            identity_addr: String::new(),
            identity_name: String::new(),
            local_name: "web.default.serviceaccount.identity.linkerd.cluster.local".into(),
            identity_dir: String::new(),
            token_file: String::new(),
            trust_anchors: String::new(),
            workload: String::new(),
            dst_context: String::new(),
            default_policy,
            default_policy_warning,
            opaque_ports: Vec::new(),
            cores: 1,
            shutdown_enabled: false,
            outbound_connect_timeout: Duration::from_secs(1),
            inbound_connect_timeout: Duration::from_millis(100),
            log: "warn".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations_and_ports() {
        assert_eq!(duration("100ms"), Some(Duration::from_millis(100)));
        assert_eq!(duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(duration("x"), None);
        assert_eq!(ports("25,587, 4000-4002"), vec![25, 587, 4000, 4001, 4002]);
    }
}

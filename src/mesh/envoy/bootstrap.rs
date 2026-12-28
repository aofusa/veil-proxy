//! Envoy のブートストラップ（pilot-agent が生成する `envoy-rev.json`）を読む（F-222）。
//!
//! 使うのは node（id・cluster・metadata・locality）、管理 API のアドレス、ADS と SDS の UDS
//! （`xds-grpc`・`sds-grpc` クラスタの `pipe`）、静的なリスナー（15021 の健康・15090 の Prometheus）と
//! 静的なクラスタ（`agent`・`prometheus_stats`）。静的なリスナーはメッシュモデルへ直接変換する。

use crate::mesh::model::*;
use crate::mesh::xds::proto as p;
use bytes::Bytes;
use serde_json::Value;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub struct Bootstrap {
    pub node: p::Node,
    pub admin: Option<SocketAddr>,
    pub ads_uds: Option<PathBuf>,
    pub sds_uds: Option<PathBuf>,
    pub static_listeners: Vec<Arc<MeshListener>>,
    /// `metadata_discovery`（`istio.workload.BootstrapExtension`）がある: ADS で WDS（istio.workload.Workload）を購読し、
    /// 受け側で送信元の IP からワークロードを知る（Istio の PEER_METADATA_DISCOVERY。このときクラスタの `disable_mx`
    /// で送り手はヘッダを付けない）
    pub workload_discovery: bool,
}

enum StaticAddr {
    Socket(SocketAddr),
    Pipe(PathBuf),
}

fn addr_of(v: &Value) -> Option<StaticAddr> {
    if let Some(sa) = v.get("socket_address") {
        let ip: std::net::IpAddr = sa.get("address")?.as_str()?.parse().ok()?;
        let port = sa.get("port_value")?.as_u64()? as u16;
        return Some(StaticAddr::Socket(SocketAddr::new(ip, port)));
    }
    if let Some(pp) = v.get("pipe") {
        return Some(StaticAddr::Pipe(resolve_path(pp.get("path")?.as_str()?)));
    }
    None
}

/// pilot-agent は相対パス（`./etc/istio/proxy/XDS`）を渡す。Envoy は cwd から解決する。
fn resolve_path(p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        return pb;
    }
    std::env::current_dir().map(|d| d.join(&pb)).unwrap_or(pb)
}

fn cluster_endpoint(c: &Value) -> Option<StaticAddr> {
    let eps = c.get("load_assignment")?.get("endpoints")?.as_array()?;
    for e in eps {
        for lb in e.get("lb_endpoints")?.as_array()? {
            if let Some(a) = lb
                .get("endpoint")
                .and_then(|ep| ep.get("address"))
                .and_then(addr_of)
            {
                return Some(a);
            }
        }
    }
    None
}

pub fn parse(text: &str) -> Result<Bootstrap, String> {
    let v: Value = if text.trim_start().starts_with('{') {
        serde_json::from_str(text).map_err(|e| format!("bootstrap JSON: {e}"))?
    } else {
        return Err("only JSON bootstraps are supported".into());
    };
    let n = v.get("node").cloned().unwrap_or(Value::Null);
    let node = p::Node {
        id: n
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        cluster: n
            .get("cluster")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        metadata: n.get("metadata").map(crate::mesh::xds::json_to_struct),
        locality: n.get("locality").map(|l| p::Locality {
            region: l
                .get("region")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .into(),
            zone: l.get("zone").and_then(|x| x.as_str()).unwrap_or("").into(),
            sub_zone: l
                .get("sub_zone")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .into(),
        }),
        user_agent_name: "envoy".into(),
        user_agent_version: concat!("veil/", env!("CARGO_PKG_VERSION")).into(),
        client_features: vec![
            "envoy.lb.does_not_support_overprovisioning".into(),
            "envoy.lrs.supports_send_all_clusters".into(),
        ],
    };
    let admin = v
        .get("admin")
        .and_then(|a| a.get("address"))
        .and_then(addr_of)
        .and_then(|a| match a {
            StaticAddr::Socket(s) => Some(s),
            _ => None,
        });

    let statics = v.get("static_resources").cloned().unwrap_or(Value::Null);
    let mut clusters: HashMap<String, (Value, Option<StaticAddr>)> = HashMap::new();
    if let Some(cs) = statics.get("clusters").and_then(|c| c.as_array()) {
        for c in cs {
            let name = c
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let ep = cluster_endpoint(c);
            clusters.insert(name, (c.clone(), ep));
        }
    }
    let grpc_cluster = |cfg: Option<&Value>| -> Option<String> {
        cfg?.get("grpc_services")?
            .as_array()?
            .first()?
            .get("envoy_grpc")?
            .get("cluster_name")?
            .as_str()
            .map(|s| s.to_string())
    };
    let ads_cluster = grpc_cluster(v.get("dynamic_resources").and_then(|d| d.get("ads_config")))
        .unwrap_or_else(|| "xds-grpc".into());
    let pipe_of = |name: &str| match clusters.get(name).and_then(|c| c.1.as_ref()) {
        Some(StaticAddr::Pipe(p)) => Some(p.clone()),
        _ => None,
    };
    let ads_uds = pipe_of(&ads_cluster);
    let sds_uds = pipe_of("sds-grpc");

    // 静的なクラスタ（ソケットのもの）をスロットに登録する
    {
        let mut reg = crate::mesh::state::state()
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (name, (_, ep)) in &clusters {
            let Some(StaticAddr::Socket(addr)) = ep else {
                continue;
            };
            let slot = reg.cluster_slot(name);
            slot.cfg
                .store(Arc::new(Some(Arc::new(static_cluster(name)))));
            slot.endpoints
                .store(Arc::new(EndpointSet::new(vec![MeshEndpoint::new(*addr)])));
        }
    }

    // 静的なリスナー（HCM のインラインのルートで静的クラスタへ）
    let mut static_listeners = Vec::new();
    if let Some(ls) = statics.get("listeners").and_then(|l| l.as_array()) {
        for l in ls {
            match static_listener(l) {
                Ok(Some(ml)) => static_listeners.push(Arc::new(ml)),
                Ok(None) => {}
                Err(e) => ftlog::warn!("[envoy] static listener: {}", e),
            }
        }
    }
    let workload_discovery = v
        .get("bootstrap_extensions")
        .and_then(|x| x.as_array())
        .is_some_and(|a| {
            a.iter().any(|e| {
                e.pointer("/typed_config/type_url")
                    .and_then(|t| t.as_str())
                    .is_some_and(|t| t.ends_with("istio.workload.BootstrapExtension"))
            })
        });
    Ok(Bootstrap {
        node,
        admin,
        ads_uds,
        sds_uds,
        static_listeners,
        workload_discovery,
    })
}

fn static_cluster(name: &str) -> ClusterCfg {
    ClusterCfg {
        name: name.to_string(),
        kind: ClusterKind::Static,
        lb: LbPolicy::RoundRobin,
        connect_timeout: Duration::from_secs(1),
        bind: None,
        tls_matches: Vec::new(),
        tls_default: None,
        auto_sni: false,
        proto: UpstreamProto::Http1,
        idle_timeout: Duration::from_secs(60),
        max_requests_per_conn: 0,
        outlier: None,
        max_connections: 1024,
        max_pending: 1024,
        max_requests: 1024,
        max_retries: 0,
        service_host: Bytes::new(),
        service_name: Bytes::new(),
        service_namespace: Bytes::new(),
        eds_name: name.to_string(),
        port_override: None,
        svc_labels: None,
    }
}

fn static_listener(l: &Value) -> Result<Option<MeshListener>, String> {
    let name = l
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let Some(StaticAddr::Socket(addr)) = l.get("address").and_then(addr_of) else {
        return Ok(None);
    };
    let fc = l
        .get("filter_chains")
        .and_then(|f| f.as_array())
        .and_then(|a| a.first())
        .ok_or("no filter chain")?;
    let hcm = fc
        .get("filters")
        .and_then(|f| f.as_array())
        .and_then(|a| {
            a.iter().find(|f| {
                f.get("name").and_then(|n| n.as_str())
                    == Some("envoy.filters.network.http_connection_manager")
            })
        })
        .and_then(|f| f.get("typed_config"))
        .ok_or("no HCM")?;
    // B-1306: 静的なリスナーの要求も同じ `filter_chain` を通る。読めない値を「通す」に丸めず、リスナーごと断る
    let action = hcm
        .get("common_http_protocol_options")
        .or_else(|| hcm.get("commonHttpProtocolOptions"))
        .and_then(|o| {
            o.get("headers_with_underscores_action")
                .or_else(|| o.get("headersWithUnderscoresAction"))
        })
        .filter(|a| !a.is_null());
    let underscore_names = match action.map(|a| (a, a.as_str(), a.as_u64())) {
        None => UnderscoreNames::Allow,
        Some((_, Some("ALLOW"), _) | (_, _, Some(0))) => UnderscoreNames::Allow,
        Some((_, Some("REJECT_REQUEST"), _) | (_, _, Some(1))) => UnderscoreNames::Reject,
        Some((_, Some("DROP_HEADER"), _) | (_, _, Some(2))) => UnderscoreNames::Drop,
        Some((a, ..)) => {
            return Err(format!(
                "unknown headers_with_underscores_action {a} in a static listener"
            ))
        }
    };
    let rc = hcm.get("route_config").ok_or("no inline route_config")?;
    let mut table = RouteTable::empty(&name);
    let mut reg = crate::mesh::state::state()
        .registry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for (vi, vh) in rc
        .get("virtual_hosts")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .enumerate()
    {
        // B-1022: 静的なリスナーは `require_tls` を評価しない。黙って平文を中継せず、リスナーごと断る
        let tls = vh.get("require_tls").or_else(|| vh.get("requireTls"));
        if let Some(t) =
            tls.filter(|t| !t.is_null() && t.as_str() != Some("NONE") && t.as_u64() != Some(0))
        {
            return Err(format!(
                "require_tls {t} is not supported in a static listener"
            ));
        }
        let mut routes = Vec::new();
        for r in vh
            .get("routes")
            .and_then(|r| r.as_array())
            .into_iter()
            .flatten()
        {
            let prefix = r
                .get("match")
                .and_then(|m| m.get("prefix"))
                .and_then(|p| p.as_str())
                .unwrap_or("/")
                .to_string();
            let Some(cluster) = r
                .get("route")
                .and_then(|a| a.get("cluster"))
                .and_then(|c| c.as_str())
            else {
                continue;
            };
            routes.push(MeshRoute {
                name: String::new(),
                path: PathMatch::Prefix(prefix),
                case_sensitive: true,
                headers: Vec::new(),
                query: Vec::new(),
                rare: None,
                grpc_only: false,
                action: RouteAction::Forward(Arc::new(ForwardAction {
                    cluster_not_found: 503,
                    target: ClusterTarget::Single(reg.cluster_slot(cluster)),
                    timeout: None,
                    idle_timeout: None,
                    retry: None,
                    prefix_rewrite: None,
                    regex_rewrite: None,
                    host_rewrite: None,
                    mirrors: Vec::new(),
                    hash: Vec::new(),
                    websocket: None,
                    connect_terminate: false,
                })),
                request_ops: HeaderOps::default(),
                response_ops: HeaderOps::default(),
                operation: Bytes::new(),
                fault: None,
                cors: None,
                rbac: None,
                failures: Vec::new(),
            });
        }
        table.vhosts.push(VirtualHost {
            name: vh.get("name").and_then(|n| n.as_str()).unwrap_or("").into(),
            require_tls: false,
            routes,
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
            include_attempt_count: false,
            retry: None,
            cors: None,
            fault: None,
        });
        table.catch_all.get_or_insert(vi);
    }
    drop(reg);
    let hcm = HttpCm {
        stat_prefix: name.clone(),
        routes: RouteRef::Inline(Arc::new(table)),
        codec: Codec::Auto,
        server_name: Bytes::from_static(b"envoy"),
        xfcc: XfccMode::Sanitize,
        xfcc_subject: false,
        xfcc_uri: false,
        xfcc_dns: false,
        generate_request_id: false,
        use_remote_address: false,
        xff_num_trusted_hops: 0,
        path_normalization: Default::default(),
        underscore_names,
        websocket: false,
        filters: Vec::new(),
        peer_metadata: false,
        istio_alpn: false,
        direction: Direction::Unspecified,
        stream_idle_timeout: None,
        trace_sampling: 0,
        access_logs: Vec::new(),
        tracer: None,
        linkerd: false,
    };
    Ok(Some(MeshListener {
        name,
        addr,
        use_original_dst: false,
        bind_to_port: true,
        direction: Direction::Unspecified,
        chains: vec![Arc::new(FilterChain {
            name: String::new(),
            m: ChainMatch::default(),
            tls: None,
            action: ChainAction::Http(Arc::new(hcm)),
            stats: false,
        })],
        default_chain: None,
        tls_inspector: false,
        http_inspector: true,
        needs_sniff: true,
        internal: false,
        matcher: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_workload_discovery_extension() {
        // ambient のプロファイルの istiod（PEER_METADATA_DISCOVERY）が付ける拡張
        let b = parse(
            r#"{"node": {"id": "sidecar~10.0.0.1~a.ns~ns.svc.cluster.local"},
                "bootstrap_extensions": [{"name": "metadata_discovery", "typed_config": {
                  "@type": "type.googleapis.com/udpa.type.v1.TypedStruct",
                  "type_url": "type.googleapis.com/istio.workload.BootstrapExtension",
                  "value": {"config_source": {"ads": {}}}}}]}"#,
        )
        .unwrap();
        assert!(b.workload_discovery);
        let b = parse(include_str!("testdata/istio_bootstrap.json")).unwrap();
        assert!(!b.workload_discovery);
    }

    /// B-1022: 静的なリスナーは `require_tls` を評価しないので、`NONE` 以外は黙って平文を通さず、リスナーを作らない
    #[test]
    fn b1022_static_listener_with_require_tls_is_rejected() {
        for (field, listeners) in [
            ("", 1),
            (r#""require_tls": "NONE","#, 1),
            (r#""require_tls": 0,"#, 1),
            (r#""require_tls": "ALL","#, 0),
            (r#""requireTls": "EXTERNAL_ONLY","#, 0),
            (r#""require_tls": 2,"#, 0),
        ] {
            let text = r#"{"node": {"id": "sidecar~10.0.0.1~a.ns~ns.svc.cluster.local"},
                "static_resources": {"listeners": [{"name": "l",
                  "address": {"socket_address": {"address": "127.0.0.1", "port_value": 15090}},
                  "filter_chains": [{"filters": [{
                    "name": "envoy.filters.network.http_connection_manager",
                    "typed_config": {"route_config": {"virtual_hosts": [
                      {"name": "v", FIELD "routes": []}]}}}]}]}]}}"#
                .replace("FIELD", field);
            let b = parse(&text).unwrap();
            assert_eq!(b.static_listeners.len(), listeners, "{field:?}");
        }
    }

    /// B-1306: 静的なリスナーも HCM の `headers_with_underscores_action` を読む。読めない値は、黙って通さず、リスナーを
    /// 作らない
    #[test]
    fn b1306_static_listener_reads_the_underscore_action() {
        use UnderscoreNames as U;
        let snake = |v: &str| {
            format!(
                r#""common_http_protocol_options": {{"headers_with_underscores_action": {v}}},"#
            )
        };
        let camel = |v: &str| {
            format!(r#""commonHttpProtocolOptions": {{"headersWithUnderscoresAction": {v}}},"#)
        };
        let mut cases = vec![
            (String::new(), Some(U::Allow)),
            (
                r#""common_http_protocol_options": {},"#.to_string(),
                Some(U::Allow),
            ),
            (snake("null"), Some(U::Allow)),
        ];
        for key in [&snake as &dyn Fn(&str) -> String, &camel] {
            for (v, want) in [
                (r#""ALLOW""#, Some(U::Allow)),
                ("0", Some(U::Allow)),
                (r#""REJECT_REQUEST""#, Some(U::Reject)),
                ("1", Some(U::Reject)),
                (r#""DROP_HEADER""#, Some(U::Drop)),
                ("2", Some(U::Drop)),
                (r#""REJECT""#, None),
                (r#""1""#, None),
                ("3", None),
                ("-1", None),
                ("1.5", None),
                ("true", None),
                ("{}", None),
            ] {
                cases.push((key(v), want));
            }
        }
        for (options, want) in cases {
            let text = r#"{"node": {"id": "sidecar~10.0.0.1~a.ns~ns.svc.cluster.local"},
                "static_resources": {"listeners": [{"name": "l",
                  "address": {"socket_address": {"address": "127.0.0.1", "port_value": 15090}},
                  "filter_chains": [{"filters": [{
                    "name": "envoy.filters.network.http_connection_manager",
                    "typed_config": {OPTIONS
                      "route_config": {"virtual_hosts": [{"name": "v", "routes": []}]}}}]}]}]}}"#
                .replace("OPTIONS", &options);
            let b = parse(&text).unwrap();
            let got = b
                .static_listeners
                .first()
                .map(|l| match &l.chains[0].action {
                    ChainAction::Http(h) => h.underscore_names,
                    _ => panic!("not http"),
                });
            assert_eq!(got, want, "{options}");
        }
    }

    #[test]
    fn parses_istio_bootstrap() {
        // Istio 1.31.1 の pilot-agent が生成した実物
        let b = parse(include_str!("testdata/istio_bootstrap.json")).unwrap();
        assert!(b.node.id.starts_with("sidecar~"));
        assert_eq!(b.admin, Some("127.0.0.1:15000".parse().unwrap()));
        assert!(b.ads_uds.unwrap().ends_with("etc/istio/proxy/XDS"));
        assert!(b.sds_uds.unwrap().ends_with("workload-spiffe-uds/socket"));
        let ports: Vec<u16> = b.static_listeners.iter().map(|l| l.addr.port()).collect();
        assert!(
            ports.contains(&15021) && ports.contains(&15090),
            "{ports:?}"
        );
        let md = b.node.metadata.unwrap();
        assert_eq!(md.get_str("NAMESPACE"), Some("demo"));
    }
}

//! F-431 の調査用（製品の枝へ入れない）: istiod の控えを veil の型で読み、書き直した物と元をワイヤ形式で並べて、
//! veil が読まない欄を数える。
#![cfg(feature = "mesh-istio")]
#![allow(clippy::disallowed_methods)]

use prost::Message;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use veil::mesh::xds::{proto as p, rbac};
use veil::mesh::{accesslog, jwt, tracing};

macro_rules! out { ($($t:tt)*) => { let _ = writeln!(std::io::stderr().lock(), $($t)*); } }

#[derive(Clone, Copy, PartialEq, Debug)]
enum V<'a> {
    Int(u64),
    Fixed(&'a [u8]),
    Len(&'a [u8]),
}

fn varint(b: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for i in 0..10 {
        let (&x, rest) = b.split_first()?;
        *b = rest;
        v |= ((x & 0x7f) as u64) << (7 * i);
        if x < 0x80 {
            return Some(v);
        }
    }
    None
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if b.len() < n {
        return None;
    }
    let (a, rest) = b.split_at(n);
    *b = rest;
    Some(a)
}

fn parse(mut b: &[u8]) -> Option<Vec<(u32, V<'_>)>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let k = varint(&mut b)?;
        let n = u32::try_from(k >> 3).ok()?;
        if n == 0 || n > 100_000 {
            return None;
        }
        out.push((
            n,
            match k & 7 {
                0 => V::Int(varint(&mut b)?),
                1 => V::Fixed(take(&mut b, 8)?),
                2 => {
                    let l = varint(&mut b)? as usize;
                    V::Len(take(&mut b, l)?)
                }
                5 => V::Fixed(take(&mut b, 4)?),
                _ => return None,
            },
        ));
    }
    Some(out)
}

type Reenc = fn(&[u8]) -> Result<Vec<u8>, prost::DecodeError>;

fn re<M: Message + Default>(b: &[u8]) -> Result<Vec<u8>, prost::DecodeError> {
    M::decode(b).map(|m| m.encode_to_vec())
}

/// veil が中を読む型
fn known(url: &str) -> Option<Reenc> {
    Some(match url.rsplit('/').next().unwrap_or("") {
        "envoy.config.listener.v3.Listener" => re::<p::Listener>,
        "envoy.config.cluster.v3.Cluster" => re::<p::Cluster>,
        "envoy.config.route.v3.RouteConfiguration" => re::<p::RouteConfiguration>,
        "envoy.config.endpoint.v3.ClusterLoadAssignment" => re::<p::ClusterLoadAssignment>,
        "envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager" => {
            re::<p::HttpConnectionManager>
        }
        "envoy.extensions.filters.network.tcp_proxy.v3.TcpProxy" => re::<p::TcpProxy>,
        "envoy.extensions.transport_sockets.tls.v3.DownstreamTlsContext" => {
            re::<p::DownstreamTlsContext>
        }
        "envoy.extensions.transport_sockets.tls.v3.UpstreamTlsContext" => {
            re::<p::UpstreamTlsContext>
        }
        "envoy.extensions.upstreams.http.v3.HttpProtocolOptions" => re::<p::HttpProtocolOptions>,
        "envoy.extensions.transport_sockets.internal_upstream.v3.InternalUpstreamTransport" => {
            re::<p::InternalUpstreamTransport>
        }
        "envoy.extensions.filters.http.wasm.v3.Wasm" => re::<p::WasmFilter>,
        "envoy.extensions.filters.http.fault.v3.HTTPFault" => re::<p::HttpFault>,
        "envoy.extensions.filters.http.cors.v3.CorsPolicy" => re::<p::CorsPolicy>,
        "envoy.extensions.filters.http.rbac.v3.RBAC" => re::<rbac::RbacFilterHttp>,
        "envoy.extensions.filters.network.rbac.v3.RBAC" => re::<rbac::RbacFilterNetwork>,
        "envoy.extensions.filters.http.jwt_authn.v3.JwtAuthentication" => {
            re::<jwt::JwtAuthentication>
        }
        "envoy.extensions.access_loggers.file.v3.FileAccessLog" => re::<accesslog::FileAccessLog>,
        "envoy.config.trace.v3.ZipkinConfig" => re::<tracing::ZipkinConfig>,
        "udpa.type.v1.TypedStruct" | "xds.type.v3.TypedStruct" => re::<p::TypedStruct>,
        "google.protobuf.StringValue" => re::<p::StringValue>,
        "google.protobuf.Struct" => re::<p::Struct>,
        _ => return None,
    })
}

#[derive(Default)]
struct Row {
    n: usize,
    resources: BTreeSet<String>,
    sample: String,
}

#[derive(Default)]
struct Sink {
    /// (種類, 道) → 数
    rows: BTreeMap<(&'static str, String), Row>,
    /// 型 → [数, 長さが違う, 足りないバイト, 長さは同じでバイト列が違う, 既定値の項だけで長さが違う, 欄の読み落としが在る]
    types: BTreeMap<String, [usize; 6]>,
    /// veil が中を読まない `Any` の型
    opaque: BTreeMap<(String, String), usize>,
    resource: String,
}

fn hex(b: &[u8]) -> String {
    let s: String = b.iter().take(20).map(|x| format!("{x:02x}")).collect();
    let t: String = b
        .iter()
        .take(60)
        .map(|&x| {
            if (32..127).contains(&x) {
                x as char
            } else {
                '.'
            }
        })
        .collect();
    format!("len={} {s} |{t}|", b.len())
}

impl Sink {
    fn hit(&mut self, kind: &'static str, path: String, v: &V<'_>) {
        let r = self.resource.clone();
        let row = self.rows.entry((kind, path)).or_default();
        row.n += 1;
        row.resources.insert(r);
        if row.sample.is_empty() {
            row.sample = match v {
                V::Int(i) => format!("int {i}"),
                V::Fixed(b) => format!("fixed {b:02x?}"),
                V::Len(b) => hex(b),
            };
        }
    }

    /// 元 `a` と、veil が読んで書き直した `b` を並べる。戻り値は（読み落とし, 既定値の項）の数
    fn diff(&mut self, a: &[u8], b: &[u8], path: &str) -> (usize, usize) {
        let (Some(pa), Some(pb)) = (parse(a), parse(b)) else {
            self.hit("unparsable", path.to_string(), &V::Len(a));
            return (1, 0);
        };
        let nums: BTreeSet<u32> = pa.iter().map(|x| x.0).collect();
        let pair = nums.iter().all(|n| *n <= 2);
        let (mut lost, mut dflt) = (0, 0);
        for n in nums {
            let va: Vec<V<'_>> = pa.iter().filter(|x| x.0 == n).map(|x| x.1).collect();
            let vb: Vec<V<'_>> = pb.iter().filter(|x| x.0 == n).map(|x| x.1).collect();
            let here = format!("{path}.{n}");
            if vb.is_empty() {
                for v in &va {
                    let default = match v {
                        V::Int(i) => *i == 0,
                        V::Fixed(b) | V::Len(b) => b.iter().all(|x| *x == 0),
                    };
                    if default && pair {
                        dflt += 1;
                        self.hit("default-in-pair", here.clone(), v);
                    } else if default {
                        // 知らない欄の空のメッセージか、知っている欄の既定値の明示
                        lost += 1;
                        self.hit("default-elsewhere", here.clone(), v);
                    } else {
                        lost += 1;
                        self.hit("unread", here.clone(), v);
                    }
                }
                continue;
            }
            if va.len() != vb.len() {
                lost += 1;
                self.hit("count", here, &va[0]);
                continue;
            }
            // 並びが同じならそのまま、違えば（map）1 番の欄で合わせる
            let key = |v: &V<'_>| match v {
                V::Len(b) => parse(b)
                    .and_then(|f| f.iter().find(|x| x.0 == 1).map(|x| format!("{:?}", x.1)))
                    .unwrap_or_default(),
                _ => String::new(),
            };
            let aligned = va.iter().zip(&vb).all(|(x, y)| x == y || key(x) == key(y));
            for (i, x) in va.iter().enumerate() {
                let y = if aligned {
                    vb[i]
                } else {
                    match vb.iter().find(|y| key(y) == key(x)) {
                        Some(y) => *y,
                        None => vb[i],
                    }
                };
                if *x == y {
                    continue;
                }
                match (x, y) {
                    (V::Len(x), V::Len(y)) => {
                        let (l, d) = self.diff(x, y, &here);
                        lost += l;
                        dflt += d;
                    }
                    _ => {
                        lost += 1;
                        self.hit("value", here.clone(), x);
                    }
                }
            }
        }
        for (n, v) in &pb {
            if !pa.iter().any(|x| x.0 == *n) {
                self.hit("extra", format!("{path}.{n}"), v);
            }
        }
        (lost, dflt)
    }

    fn any(&mut self, url: &str, value: &[u8], from: &str) {
        let short = url.rsplit(['.', '/']).next().unwrap_or("").to_string();
        let full = url.rsplit('/').next().unwrap_or("").to_string();
        let Some(f) = known(url) else {
            *self.opaque.entry((full, from.to_string())).or_default() += 1;
            return;
        };
        let back = match f(value) {
            Ok(b) => b,
            Err(e) => {
                out!("DECODE FAILED {full}: {e}");
                return;
            }
        };
        let path = if full.contains("network.rbac") {
            "NetworkRBAC".to_string()
        } else {
            short
        };
        let (lost, dflt) = self.diff(value, &back, &path);
        let t = self.types.entry(full).or_default();
        t[0] += 1;
        if back.len() != value.len() {
            t[1] += 1;
            t[2] += value.len().saturating_sub(back.len());
            if lost == 0 && dflt > 0 {
                t[4] += 1;
            }
        } else if back != value {
            t[3] += 1;
        }
        if lost > 0 {
            t[5] += 1;
        }
        self.walk(&back, &path);
    }

    /// veil が保った物の中の `Any` をたどる
    fn walk(&mut self, b: &[u8], path: &str) {
        let Some(f) = parse(b) else { return };
        for (n, v) in &f {
            let V::Len(x) = v else { continue };
            let here = format!("{path}.{n}");
            if let Some(g) = parse(x) {
                if let Some((1, V::Len(u))) = g.first() {
                    if u.starts_with(b"type.googleapis.com/") && g.len() <= 2 {
                        let url = String::from_utf8_lossy(u).into_owned();
                        let val = match g.get(1) {
                            Some((2, V::Len(v))) => *v,
                            _ => &[],
                        };
                        self.any(&url, val, &here);
                        continue;
                    }
                }
                self.walk(x, &here);
            }
        }
    }
}

#[test]
fn f431_unread_fields_in_the_istiod_fixtures() {
    let mut all = Sink::default();
    for app in ["client", "whoami"] {
        let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/istio/1.31.1")
            .join(app);
        let mut files: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        for f in files {
            let raw = std::fs::read(&f).unwrap();
            let resp = p::DeltaDiscoveryResponse::decode(&raw[..]).unwrap();
            // 応答の外側（`Resource`・応答そのもの）
            all.resource = format!("{app}/{}", f.file_name().unwrap().to_string_lossy());
            let back = resp.encode_to_vec();
            all.diff(&raw, &back, "DeltaDiscoveryResponse");
            for r in &resp.resources {
                let Some(any) = &r.resource else { continue };
                all.resource = format!("{app}/{}", r.name);
                all.any(&any.type_url, &any.value, "resource");
            }
        }
    }
    out!("F431-TYPES type | n | len differs | bytes missing | same len other bytes | only pair defaults | fields lost");
    for (t, c) in &all.types {
        out!(
            "F431-T {t} | {} | {} | {} | {} | {} | {}",
            c[0],
            c[1],
            c[2],
            c[3],
            c[4],
            c[5]
        );
    }
    let mut rows: Vec<_> = all.rows.iter().collect();
    rows.sort_by_key(|(_, r)| std::cmp::Reverse(r.n));
    out!("F431-ROWS {} kinds", rows.len());
    for ((kind, path), r) in rows.iter().take(250) {
        out!(
            "F431-R {kind} | {path} | n={} | res={} | e.g. {} | {}",
            r.n,
            r.resources.len(),
            r.resources.iter().next().map_or("", |s| s.as_str()),
            r.sample
        );
    }
    for ((t, from), n) in &all.opaque {
        out!("F431-O {t} | from {from} | {n}");
    }
    assert!(!all.types.is_empty());
}

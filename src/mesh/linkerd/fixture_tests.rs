//! 制御プレーンの控え（Linkerd edge-26.10.1。`tests/fixtures/linkerd/`。nightly の手動の入力で取る）を、今の型で
//! 復号して今の変換へ通す。変換が `Err` にならず、閉じたルートも当てなかった操作も無い事と、場面の設定が
//! モデルに入っている事を見る。

// 理由付き allow: 試験は控えを同期 I/O で読む（データプレーンの外）
#![allow(clippy::disallowed_methods)]

use super::failure_tests::no_runtime;
use super::*;
use prost::Message;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;

/// 控えを取った Pod と、その応答の数
const APPS: [(&str, usize); 4] = [("client", 14), ("client2", 4), ("whoami", 2), ("fortio", 4)];

#[derive(Default)]
struct Seen {
    errors: Vec<String>,
    /// 閉じたルート・当てなかった操作（どちらも今は無い）
    notes: Vec<String>,
    facts: BTreeSet<&'static str>,
    dump: String,
}

fn names(o: &HeaderOps) -> Vec<String> {
    o.add
        .iter()
        .map(|a| String::from_utf8_lossy(&a.name).into_owned())
        .collect()
}

fn has(o: &HeaderOps, name: &str) -> bool {
    names(o).iter().any(|n| n == name)
}

impl Seen {
    fn routes(&mut self, what: &str, inbound: bool, hcm: &HttpCm) {
        for v in &hcm.routes.load().vhosts {
            if v.retry.is_some() {
                self.facts.insert("retry");
            }
            for r in &v.routes {
                let _ = writeln!(
                    self.dump,
                    "{what} vhost {} route {} {:?} ops={:?}",
                    v.name,
                    r.name,
                    r.path,
                    names(&r.request_ops)
                );
                if !inbound && has(&r.request_ops, "x-veil-t9-rule") {
                    self.facts.insert("outbound rule header");
                }
                if inbound && has(&r.request_ops, "x-inbound") {
                    self.facts.insert("inbound route header");
                }
                if inbound && r.rbac.is_some() {
                    self.facts.insert("inbound route authorization");
                }
                match &r.action {
                    RouteAction::Redirect(_) => {
                        self.facts.insert("redirect");
                    }
                    RouteAction::Forward(f) => {
                        if f.retry.is_some() {
                            self.facts.insert("retry");
                        }
                        if f.timeout.is_some() {
                            self.facts.insert("timeout");
                        }
                        if let ClusterTarget::Weighted { clusters, .. } = &f.target {
                            let weights: Vec<u32> = clusters.iter().map(|c| c.weight).collect();
                            let _ = writeln!(self.dump, "  weights {weights:?}");
                            if weights == [80, 20] {
                                self.facts.insert("weighted 80/20");
                            }
                            if clusters
                                .iter()
                                .any(|c| has(&c.request_ops, "x-veil-t9-backend"))
                            {
                                self.facts.insert("backend header");
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn notes(&mut self, file: &str, closed: Option<String>, ignored: Option<String>) {
        for (kind, text) in [("closed", closed), ("ignored", ignored)] {
            if let Some(t) = text {
                self.notes.push(format!("{file}: {kind}: {t}"));
            }
        }
    }
}

#[test]
fn linkerd_fixtures_translate_without_error() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/linkerd/edge-26.10.1");
    // `tests/` を含まない配布物（イメージのビルド）では飛ばす
    if !dir.is_dir() {
        eprintln!("skipping: {} is not there", dir.display());
        return;
    }
    // 宛先の変換は購読のタスクを起こすので、ランタイムが要る
    if no_runtime() {
        return;
    }
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let dst: SocketAddr = "192.0.2.1:80".parse().unwrap();
    let mut s = Seen::default();
    for (app, count) in APPS {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join(app))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "pb"))
            .collect();
        files.sort();
        assert_eq!(files.len(), count, "{app}");
        for f in files {
            let raw = std::fs::read(&f).unwrap();
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            let file = format!("{app}/{name}");
            let _ = writeln!(s.dump, "== {file}");
            if name.ends_with("-OutboundPolicies.Watch.pb") {
                let pol = p::OutboundPolicy::decode(&raw[..]).unwrap();
                assert!(
                    pol.protocol.as_ref().is_some_and(|p| p.kind.is_some()),
                    "{file}: the protocol cannot be read"
                );
                let (r, notes) = collect_notes(|| translate_outbound(&cfg, dst, &pol));
                s.notes(&file, notes.closed_summary(), notes.ignored_summary());
                match r {
                    Ok(OutCfg::Http { hcm, .. }) => s.routes("out", false, &hcm),
                    Ok(OutCfg::Tls(_)) => {
                        s.facts.insert("TLS routes");
                    }
                    Ok(OutCfg::Opaque(t)) => {
                        let _ = writeln!(s.dump, "opaque, {} backends", t.clusters.len());
                    }
                    Err(e) => s.errors.push(format!("{file}: {e}")),
                }
            } else if name.ends_with("-InboundServerPolicies.WatchPort.pb") {
                let srv = p::Server::decode(&raw[..]).unwrap();
                let (r, notes) = collect_notes(|| translate_inbound(&cfg, 80, &srv));
                s.notes(&file, notes.closed_summary(), notes.ignored_summary());
                match r {
                    Ok(ic) => s.routes("in", true, &ic.hcm),
                    Err(e) => s.errors.push(format!("{file}: {e}")),
                }
            } else if name.ends_with("-Destination.Get.pb") {
                match p::Update::decode(&raw[..]).unwrap().update {
                    Some(p::update::Update::Add(set)) => {
                        for raw in &set.addrs {
                            let (wa, unread) = read_endpoint(raw).unwrap();
                            assert_eq!(unread, None, "{file}");
                            match endpoint(&wa, &set.metric_labels) {
                                Err(e) => s.errors.push(format!("{file}: {e}")),
                                // 相手の ID の在る端点が平文になっていない
                                Ok(e) if e.tls.is_some() != wa.tls_identity.is_some() => {
                                    s.errors.push(format!("{file}: {} in the clear", e.addr));
                                }
                                Ok(_) => {}
                            }
                        }
                    }
                    Some(_) => {}
                    None => s
                        .errors
                        .push(format!("{file}: an update of an unknown kind")),
                }
            } else {
                s.errors.push(format!("{file}: an unknown response"));
            }
        }
    }
    assert_eq!(s.errors, Vec::<String>::new(), "{}", s.dump);
    assert_eq!(s.notes, Vec::<String>::new(), "{}", s.dump);
    // B-1272: backendRef の段の `RequestHeaderModifier`（控えの `x-veil-t9-backend`）も読む
    let expected: BTreeSet<&str> = [
        "TLS routes",
        "backend header",
        "inbound route authorization",
        "inbound route header",
        "outbound rule header",
        "redirect",
        "retry",
        "timeout",
        "weighted 80/20",
    ]
    .into_iter()
    .collect();
    assert_eq!(s.facts, expected, "{}", s.dump);
}

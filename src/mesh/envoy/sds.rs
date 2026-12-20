//! SDS のクライアント（F-217・F-222）: pilot-agent の SDS（UDS）から証明書と信頼アンカーを受け取る。
//!
//! 秘密の名前（Istio のサイドカーは `default` と `ROOTCA`、ゲートウェイは `credentialName`）ごとに
//! 1 本の `StreamSecrets`（SotW）を張り、届いたら [`crate::mesh::identity`] へ差し替える（鍵はメモリのみ）。
//! 欲しい名前は変換（xDS）が `want` で足していく。

use crate::grpc::framing::GrpcFrameDecoder;
use crate::mesh::xds::proto::{self as p, decode_any};
use bytes::{BufMut, Bytes, BytesMut};
use ftlog::{debug, info, warn};
use once_cell::sync::Lazy;
use prost::Message;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::Duration;

const PATH: &str = "/envoy.service.secret.v3.SecretDiscoveryService/StreamSecrets";

static WANTED: Lazy<Mutex<BTreeSet<String>>> = Lazy::new(|| {
    let mut s = BTreeSet::new();
    s.insert("default".to_string());
    s.insert("ROOTCA".to_string());
    Mutex::new(s)
});

/// 失効リストをファイル（`crl.filename`）で指す検証コンテキストの秘密（F-377）。名前ごとに 2 つの枠を持つ:
/// 受け入れた最後の秘密（今効いている）と、それより後に届いて拒否した秘密。どちらも検証コンテキスト（信頼アンカーと
/// 失効リストの指定だけ。秘密鍵は持たない）と、ファイルの印。両方の枠が空になった名前は消すので、届いた秘密の
/// 名前の数より大きくならない。
///
/// istio-agent は失効リストのファイル（ConfigMap）が変わっても、NACK の後も `ROOTCA` を送り直さないので、SDS の
/// スレッドが [`poll_crl_files`] でファイルの印を見る（Envoy は秘密の中のファイルを見張る）。拒否した秘密は、その
/// ファイルが変われば先に試し、通れば受け入れた枠へ移す。受け入れた秘密は、拒否した秘密が後に届いても見張り続け、
/// そのファイルが変われば適用し直す（新しい失効がファイルに入れば効く）。受け入れた秘密より前に届いた秘密を、
/// その上へ適用し直すことはない。検証コンテキストの適用（SDS・ADS のスレッド）はこの錠の中で行い、見張りの
/// 適用し直しと新しい秘密の適用が入れ違わない。
static CRL_WATCH: Lazy<Mutex<HashMap<String, CrlWatch>>> = Lazy::new(|| Mutex::new(HashMap::new()));

#[derive(Default)]
struct CrlWatch {
    /// 受け入れた最後の、ファイルを指す秘密（今効いている。受け入れた秘密がファイルを指さなければ `None`）
    accepted: Option<WatchedSecret>,
    /// 受け入れた最後の秘密より後に届いて拒否した、ファイルを指す秘密
    pending: Option<WatchedSecret>,
}

struct WatchedSecret {
    vc: p::CertificateValidationContext,
    path: String,
    /// `vc` を適用したときに読んだファイルの印（受け入れた枠だけ。拒否した枠は `None`）
    applied: Option<crate::mesh::xds::translate::CrlFileId>,
    /// 適用に失敗したときの印（`Some(None)` は開けなかった）。同じ印では警告も適用し直しも繰り返さない
    failed: Option<Option<crate::mesh::xds::translate::CrlFileId>>,
}

/// 失効リストのファイルを見張る間隔（SDS のスレッドの 200 ミリ秒の回の数。約 5 秒）。
const CRL_POLL_TICKS: u32 = 25;

/// 秘密の名前を購読に足す。
pub fn want(name: &str) {
    if let Ok(mut w) = WANTED.lock() {
        w.insert(name.to_string());
    }
}

/// ADS で配られる秘密か（Istio のゲートウェイの `credentialName` は `kubernetes://<name>`。
/// サイドカーの `default`・`ROOTCA` は pilot-agent の SDS の UDS で配られる）。
pub fn via_ads(name: &str) -> bool {
    name.starts_with("kubernetes://") || name.starts_with("kubernetes-gateway://")
}

/// ADS で購読する秘密の名前（今欲しいもの）。
pub fn wanted_ads() -> BTreeSet<String> {
    WANTED
        .lock()
        .map(|w| w.iter().filter(|n| via_ads(n)).cloned().collect())
        .unwrap_or_default()
}

fn frame<M: Message>(m: &M) -> Bytes {
    let len = m.encoded_len();
    let mut b = BytesMut::with_capacity(5 + len);
    b.put_u8(0);
    b.put_u32(len as u32);
    let _ = m.encode(&mut b);
    b.freeze()
}

/// SDS のスレッドの状態（[`step`]）。
#[derive(Default)]
struct LoopState {
    /// ストリームを始めた秘密の名前
    started: BTreeSet<String>,
    /// 失効リストのファイルを見てからの回の数
    ticks: u32,
}

/// SDS のスレッドの 1 回（200 ミリ秒ごと）: 新しく欲しくなった秘密のストリームを `start` で始め、[`CRL_POLL_TICKS`]
/// 回に 1 回、失効リストのファイルを確かめる（F-377。ストリームを始める処理と同じ関数に置き、見張りだけが
/// 止まった状態を作らない）。
fn step(st: &mut LoopState, mut start: impl FnMut(String)) {
    st.ticks += 1;
    if st.ticks >= CRL_POLL_TICKS {
        st.ticks = 0;
        poll_crl_files();
    }
    let wanted: Vec<String> = WANTED
        .lock()
        .map(|w| w.iter().cloned().collect())
        .unwrap_or_default();
    for name in wanted {
        if st.started.insert(name.clone()) {
            start(name);
        }
    }
}

pub fn spawn(uds: PathBuf, node: p::Node) {
    let r = std::thread::Builder::new()
        .name("veil-sds".into())
        .spawn(move || {
            crate::runtime::block_on(async move {
                let mut st = LoopState::default();
                loop {
                    if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                        return;
                    }
                    step(&mut st, |name| {
                        crate::runtime::spawn(stream_loop(uds.clone(), node.clone(), name));
                    });
                    crate::runtime::time::sleep(Duration::from_millis(200)).await;
                }
            });
            crate::runtime::shutdown_thread();
        });
    if let Err(e) = r {
        warn!("[sds] cannot spawn the SDS thread: {}", e);
    }
}

async fn stream_loop(uds: PathBuf, node: p::Node, name: String) {
    let mut backoff = 200u64;
    loop {
        if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            return;
        }
        let mut got = false;
        match session(&uds, &node, &name, &mut got).await {
            Ok(()) => debug!("[sds] stream for {} ended", name),
            Err(e) => warn!("[sds] stream for {}: {}", name, e),
        }
        if got {
            backoff = 200;
        }
        crate::runtime::time::sleep(Duration::from_millis(backoff)).await;
        backoff = (backoff * 2).min(10_000);
    }
}

async fn session(
    uds: &std::path::Path,
    node: &p::Node,
    name: &str,
    got: &mut bool,
) -> Result<(), String> {
    use crate::http2::upstream_mux::{H2Mux, UpResp};
    let io = crate::runtime::time::timeout(
        Duration::from_secs(10),
        crate::runtime::tcp::TcpStream::connect_unix(uds),
    )
    .await
    .map_err(|_| "connect timeout".to_string())?
    .map_err(|e| format!("connect {}: {}", uds.display(), e))?;
    let mux = H2Mux::start(io, false, Duration::ZERO);
    let headers: [(&[u8], &[u8]); 2] =
        [(b"content-type", b"application/grpc"), (b"te", b"trailers")];
    let mut st = mux
        .open(
            b"POST",
            PATH.as_bytes(),
            b"sds-grpc",
            headers.iter().copied(),
            false,
        )
        .ok_or("cannot open an HTTP/2 stream")?;
    let first = frame(&p::DiscoveryRequest {
        node: Some(node.clone()),
        type_url: p::TYPE_SECRET.into(),
        resource_names: vec![name.to_string()],
        ..Default::default()
    });
    if let Some(tx) = &st.req_tx {
        tx.send(first).await.map_err(|_| "request stream closed")?;
    }
    let mut decoder = GrpcFrameDecoder::with_max_size(16 * 1024 * 1024);
    loop {
        let item = match crate::runtime::time::timeout(
            Duration::from_millis(500),
            st.resp_rx.recv(),
        )
        .await
        {
            Err(_) => {
                if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                    st.finish_request();
                    return Ok(());
                }
                continue;
            }
            Ok(i) => i,
        };
        match item {
            Some(UpResp::Head { status, .. }) => {
                if status != 200 {
                    return Err(format!("SDS returned HTTP {}", status));
                }
            }
            Some(UpResp::Data(chunk)) => {
                decoder.push(&chunk);
                while let Ok(Some(f)) = decoder.decode_next() {
                    let resp = p::DiscoveryResponse::decode(&f.data[..])
                        .map_err(|e| format!("invalid DiscoveryResponse: {}", e))?;
                    *got = true;
                    let err = apply_response(&resp);
                    if let Some(e) = &err {
                        warn!("[sds] secret {} rejected: {}", name, e);
                    }
                    let ack = p::DiscoveryRequest {
                        version_info: resp.version_info.clone(),
                        type_url: p::TYPE_SECRET.into(),
                        resource_names: vec![name.to_string()],
                        response_nonce: resp.nonce.clone(),
                        error_detail: err.map(|m| p::Status {
                            code: 3,
                            message: m,
                        }),
                        ..Default::default()
                    };
                    let f = frame(&ack);
                    if let Some(tx) = &st.req_tx {
                        tx.send(f).await.map_err(|_| "request stream closed")?;
                    }
                }
            }
            Some(UpResp::Trailers(_)) | None => return Ok(()),
            Some(UpResp::Reset { .. }) => return Err("stream reset".into()),
        }
    }
}

/// 1 つの SDS の応答の秘密を全部適用し、拒否の文（NACK の `error_detail`。無ければ `None`）を返す。
pub fn apply_response(resp: &p::DiscoveryResponse) -> Option<String> {
    let mut err = None;
    for any in &resp.resources {
        match decode_any::<p::Secret>(any, p::TYPE_SECRET) {
            Some(sec) => {
                if let Err(e) = apply(&sec) {
                    err = Some(e);
                }
            }
            None => err = Some(format!("cannot decode {}", any.type_url)),
        }
    }
    err
}

/// 秘密を 1 つ適用する。検証コンテキストの秘密は、信頼アンカーと失効リスト（F-377）を読んでから一緒に差し替える
/// （どちらかが誤りなら何も変えない。前の信頼アンカーと失効リストがそのまま効く）。
pub fn apply(sec: &p::Secret) -> Result<(), String> {
    if let Some(tc) = &sec.tls_certificate {
        let chain = tc
            .certificate_chain
            .as_ref()
            .and_then(|d| d.inline())
            .ok_or("tls_certificate without inline chain")?;
        let key = tc
            .private_key
            .as_ref()
            .and_then(|d| d.inline())
            .ok_or("tls_certificate without inline key")?;
        crate::mesh::identity::set_cert_pem(&sec.name, chain, key)?;
        info!("[sds] certificate '{}' updated", sec.name);
    }
    if let Some(vc) = &sec.validation_context {
        let mut watch = CRL_WATCH.lock().unwrap_or_else(|e| e.into_inner());
        let path = crl_filename(vc);
        // 読む前の印（拒否したときに覚える。読んだ後の印にすると、拒否の後に直ったファイルを見逃す）
        let before = path.map(crate::mesh::xds::translate::crl_file_id);
        let res = apply_validation(&sec.name, vc);
        let w = watch.entry(sec.name.clone()).or_default();
        match (&res, path) {
            // 受け入れた: 受け入れた枠を替え、拒否した枠を空にする（ファイルを指さない秘密なら受け入れた枠も空。
            // 前の秘密を見張りに残すと、後で前の秘密を新しい秘密の上へ適用し直してしまう）
            (Ok(applied), Some(path)) => {
                w.accepted = Some(WatchedSecret {
                    vc: vc.clone(),
                    path: path.to_string(),
                    applied: *applied,
                    failed: None,
                });
                w.pending = None;
            }
            (Ok(_), None) => {
                w.accepted = None;
                w.pending = None;
            }
            // 拒否した、ファイルを指す秘密: 拒否した枠に覚え、ファイルが変わったら試す（istio-agent は NACK の後も
            // 送り直さない）。受け入れた枠には触れない（今効いている秘密のファイルの見張りを続ける）
            (Err(_), Some(path)) => {
                // MUTANT MB (never merged): a rejected push drops the accepted slot
                w.accepted = None;
                w.pending = Some(WatchedSecret {
                    vc: vc.clone(),
                    path: path.to_string(),
                    applied: None,
                    failed: before,
                });
            }
            (Err(_), None) => w.pending = None,
        }
        if w.accepted.is_none() && w.pending.is_none() {
            watch.remove(&sec.name);
        }
        res?;
    }
    Ok(())
}

/// 検証コンテキストの失効リストのファイル（`crl.filename`）。
fn crl_filename(vc: &p::CertificateValidationContext) -> Option<&str> {
    match &vc.crl {
        Some(p::DataSource {
            specifier: Some(p::data_source::Specifier::Filename(f)),
        }) => Some(f),
        _ => None,
    }
}

/// 検証コンテキストの秘密を適用し、読んだ失効リストのファイルの印を返す（呼び手は [`CRL_WATCH`] の錠を持ち、
/// 見張りを更新する）。
fn apply_validation(
    name: &str,
    vc: &p::CertificateValidationContext,
) -> Result<Option<crate::mesh::xds::translate::CrlFileId>, String> {
    crate::mesh::xds::translate::reject_unsupported_validation(vc)?;
    let ca = vc
        .trusted_ca
        .as_ref()
        .and_then(|d| d.inline())
        .ok_or("validation_context without inline trusted_ca")?;
    // istio-agent は `crl.filename`（`/var/run/secrets/istio/crl/ca-crl.pem`。CA に失効リストが無ければ空）を
    // 既定で付ける。空は失効リストなし（B-704）。ファイルはこの制御のスレッドで読む（F-377）
    let (crls, file) = crate::mesh::xds::translate::revocation_lists_and_file(vc)?;
    crate::mesh::identity::set_roots(name, ca, crls.as_ref())?;
    match &crls {
        None => info!("[sds] trust anchors '{}' updated", name),
        Some(l) => info!(
            "[sds] trust anchors '{}' updated with {} certificate revocation list(s)",
            name,
            l.crls.len()
        ),
    }
    Ok(file)
}

/// 見張っている秘密の失効リストのファイルの印を確かめる（SDS のスレッドから約 5 秒ごと。F-377）。名前ごとに、
/// 先に拒否した秘密（ファイルが変わっていて、失敗した印でなければ）を試し、通れば受け入れた枠へ移す。それから、
/// 受け入れた秘密のファイルが変わっていれば、その秘密を適用し直す。読めない・壊れたファイルは前の信頼アンカーと
/// 失効リストを残し、同じ印では 1 回だけ警告する。
pub fn poll_crl_files() {
    use crate::mesh::xds::translate::crl_file_id;
    let mut watch = CRL_WATCH.lock().unwrap_or_else(|e| e.into_inner());
    let names: Vec<String> = watch.keys().cloned().collect();
    for name in names {
        let Some(w) = watch.get_mut(&name) else {
            continue;
        };
        if let Some(pd) = &mut w.pending {
            let now = crl_file_id(&pd.path);
            if pd.failed != Some(now) {
                match apply_validation(&name, &pd.vc) {
                    Ok(file) => {
                        info!(
                            "[sds] secret '{}' applied after its certificate revocation list changed",
                            name
                        );
                        pd.applied = file;
                        pd.failed = None;
                        w.accepted = w.pending.take();
                        continue;
                    }
                    Err(e) => {
                        warn!(
                            "[sds] certificate revocation list of the rejected secret '{}' changed but the secret was not applied: {}",
                            name, e
                        );
                        pd.failed = Some(now);
                    }
                }
            }
        }
        if let Some(ac) = &mut w.accepted {
            let now = crl_file_id(&ac.path);
            if now != ac.applied && ac.failed != Some(now) {
                match apply_validation(&name, &ac.vc) {
                    Ok(file) => {
                        ac.applied = file;
                        ac.failed = None;
                    }
                    Err(e) => {
                        warn!(
                            "[sds] certificate revocation list of '{}' changed but was not applied (the previous trust anchors and lists stay): {}",
                            name, e
                        );
                        ac.failed = Some(now);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
// 理由付き allow: 試験は失効リストのファイルを同期 I/O で作る（データプレーンの外）。
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::mesh::identity::test_pki::*;
    use crate::mesh::identity::{roots, trust_generation};
    use p::data_source::Specifier as S;

    /// istio-agent の `ROOTCA` の形（インラインの信頼アンカーと `crl.filename`）の応答。
    fn rootca(name: &str, ca_pem: &str, crl: S) -> p::DiscoveryResponse {
        let sec = p::Secret {
            name: name.into(),
            tls_certificate: None,
            validation_context: Some(p::CertificateValidationContext {
                trusted_ca: Some(p::DataSource {
                    specifier: Some(S::InlineBytes(ca_pem.as_bytes().to_vec())),
                }),
                crl: Some(p::DataSource {
                    specifier: Some(crl),
                }),
                ..Default::default()
            }),
        };
        p::DiscoveryResponse {
            version_info: "1".into(),
            resources: vec![p::Any {
                type_url: p::TYPE_SECRET.into(),
                value: sec.encode_to_vec(),
            }],
            type_url: p::TYPE_SECRET.into(),
            nonce: "n".into(),
        }
    }

    /// B-704: istio-agent が既定で付ける `crl.filename` の空のファイル（CA に失効リストが無い）と空白だけのファイルは
    /// 受け（ACK）、信頼アンカーが入る。無いファイル・壊れた中身・環境変数は拒否（NACK）し、前の信頼アンカーと
    /// 失効リストをそのまま残す
    #[test]
    #[serial_test::serial(trust_gen)]
    fn sds_rootca_with_istio_agent_crl_file() {
        let ca = root("sds-crl-ca");
        let ca2 = root("sds-crl-ca2");
        let dir = tempfile::tempdir().unwrap();
        let path = |n: &str| dir.path().join(n).to_str().unwrap().to_string();
        std::fs::write(path("empty.pem"), b"").unwrap();
        std::fs::write(path("ws.pem"), b"\n  \n").unwrap();
        std::fs::write(
            path("bad.pem"),
            b"-----BEGIN X509 CRL-----\nnot base64 s3cr3t\n",
        )
        .unwrap();
        std::fs::write(path("list.pem"), crl_pem(&ca, &[3], false)).unwrap();
        let name = "sds-crl-ROOTCA";
        // 空のファイル: ACK・信頼アンカーあり・失効リストなし
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::Filename(path("empty.pem")))),
            None
        );
        let r = roots(name).expect("anchors after an empty crl file");
        assert_eq!(r.store.len(), 1);
        assert_eq!(r.crl_count, 0);
        // 空白だけ: 同じ（中身は変わらないので世代も進めない）
        let g = trust_generation();
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::Filename(path("ws.pem")))),
            None
        );
        assert_eq!(roots(name).unwrap().crl_count, 0);
        assert_eq!(trust_generation(), g);
        // 中身のある失効リスト: ACK・失効リストあり・世代が進む
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::Filename(path("list.pem")))),
            None
        );
        assert_eq!(roots(name).unwrap().crl_count, 1);
        assert!(trust_generation() > g);
        // 拒否（別の信頼アンカーと一緒に送っても、前の信頼アンカーと失効リストが残る）
        for (crl, needle) in [
            (S::Filename(path("missing.pem")), path("missing.pem")),
            (S::Filename(path("bad.pem")), path("bad.pem")),
            (
                S::EnvironmentVariable("CA_CRL".into()),
                "environment variable".to_string(),
            ),
        ] {
            let e = apply_response(&rootca(name, &ca2.pem, crl)).expect("NACK");
            assert!(e.contains(&needle), "{e}");
            assert!(!e.contains("s3cr3t"), "{e}");
            let r = roots(name).unwrap();
            assert_eq!(r.pem, ca.pem.as_bytes());
            assert_eq!(r.crl_count, 1);
        }
        // 空に戻す: 失効リストを外す
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::Filename(path("empty.pem")))),
            None
        );
        assert_eq!(roots(name).unwrap().crl_count, 0);
    }

    /// kubelet の ConfigMap のマウントと同じ形（`ca-crl.pem -> ..data/ca-crl.pem`、`..data` -> 時刻の付いた
    /// ディレクトリ）で中身を入れ替える。
    fn publish(dir: &std::path::Path, n: u32, body: &[u8]) {
        let ts = format!("..2026_12_20_00_00_{n:02}.000000001");
        std::fs::create_dir(dir.join(&ts)).unwrap();
        std::fs::write(dir.join(&ts).join("ca-crl.pem"), body).unwrap();
        let tmp = dir.join("..data_tmp");
        std::os::unix::fs::symlink(&ts, &tmp).unwrap();
        std::fs::rename(&tmp, dir.join("..data")).unwrap();
        if std::fs::symlink_metadata(dir.join("ca-crl.pem")).is_err() {
            std::os::unix::fs::symlink("..data/ca-crl.pem", dir.join("ca-crl.pem")).unwrap();
        }
    }

    fn watched(name: &str) -> bool {
        CRL_WATCH.lock().unwrap().contains_key(name)
    }

    /// 受け入れた枠の失敗の印
    fn accepted_failed(name: &str) -> Option<Option<crate::mesh::xds::translate::CrlFileId>> {
        CRL_WATCH.lock().unwrap()[name]
            .accepted
            .as_ref()
            .unwrap()
            .failed
    }

    /// F-377: istio-agent は失効リストのファイルが変わっても `ROOTCA` を送り直さないので、見張りが適用し直す。
    /// 空 → 中身・中身 A → 中身 B（ConfigMap の付け替え）・その場の書き換え・中身 → 空（失効リストを外す）・壊れた
    /// ファイル（前を残し、同じ印では繰り返さない）・消えたファイル。`crl.filename` の無い秘密に替わると見張りから外す
    #[test]
    #[serial_test::serial(trust_gen)]
    fn sds_crl_file_watch_reapplies_changed_lists() {
        let ca = root("sds-watch-ca");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ca-crl.pem").to_str().unwrap().to_string();
        let name = "sds-watch-ROOTCA";
        let list_a = crl_pem(&ca, &[0x11], false);
        let list_b = crl_pem(&ca, &[0x11, 0x12], false);
        let crl_id = || roots(name).unwrap().crl_id.clone();
        publish(dir.path(), 1, b"");
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::Filename(file.clone()))),
            None
        );
        assert!(watched(name));
        assert_eq!(roots(name).unwrap().crl_count, 0);
        // 変わっていなければ何もしない
        let g = trust_generation();
        poll_crl_files();
        assert_eq!(trust_generation(), g);
        // 空 → 中身（付け替え。送り直しは無い）
        publish(dir.path(), 2, list_a.as_bytes());
        poll_crl_files();
        assert_eq!(roots(name).unwrap().crl_count, 1);
        assert!(trust_generation() > g);
        let id_a = crl_id();
        // 中身 A → 中身 B
        publish(dir.path(), 3, list_b.as_bytes());
        poll_crl_files();
        let id_b = crl_id();
        assert!(id_b.is_some() && id_b != id_a);
        // その場の書き換え（同じ inode）
        let real = std::fs::canonicalize(&file).unwrap();
        std::fs::write(&real, list_a.as_bytes()).unwrap();
        poll_crl_files();
        assert_eq!(crl_id(), id_a);
        // 壊れたファイル: 前の失効リストを残し、同じ印では適用し直さない
        publish(dir.path(), 4, b"-----BEGIN X509 CRL-----\nnot base64\n");
        let g = trust_generation();
        poll_crl_files();
        assert_eq!(crl_id(), id_a);
        assert_eq!(trust_generation(), g);
        let failed = accepted_failed(name);
        assert!(matches!(failed, Some(Some(_))), "{failed:?}");
        poll_crl_files();
        assert_eq!(accepted_failed(name), failed);
        // 消えたファイル: 同じく前を残す
        std::fs::remove_file(dir.path().join("ca-crl.pem")).unwrap();
        poll_crl_files();
        assert_eq!(crl_id(), id_a);
        assert_eq!(accepted_failed(name), Some(None));
        // 中身 → 空（失効リストを外し、失効リストの無い検証器に戻る）
        std::os::unix::fs::symlink("..data/ca-crl.pem", dir.path().join("ca-crl.pem")).unwrap();
        publish(dir.path(), 5, b"\n");
        poll_crl_files();
        let r = roots(name).unwrap();
        assert_eq!(r.crl_count, 0);
        assert!(r.crl_server_verifier.is_none());
        assert!(accepted_failed(name).is_none());
        // `crl.filename` の無い秘密（インラインの失効リスト）に替わると見張りから外す
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::InlineString(list_b.clone()))),
            None
        );
        assert!(!watched(name));
        assert_eq!(crl_id(), id_b);
    }

    const BROKEN: &[u8] = b"-----BEGIN X509 CRL-----\nnot base64\n";

    /// 失効リストのファイルのせいで拒否した最初の秘密（信頼アンカーがまだ無い）も覚え、ファイルが直ったら見張りが
    /// 適用する（istio-agent は NACK の後も、ファイルが変わっても送り直さない）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn sds_rejected_rootca_is_retried_when_its_crl_file_changes() {
        let ca = root("sds-retry-ca");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ca-crl.pem").to_str().unwrap().to_string();
        let name = "sds-retry-ROOTCA";
        publish(dir.path(), 1, BROKEN);
        let e = apply_response(&rootca(name, &ca.pem, S::Filename(file.clone()))).expect("NACK");
        assert!(e.contains(&file), "{e}");
        assert!(roots(name).is_none());
        {
            let w = CRL_WATCH.lock().unwrap();
            assert!(w[name].accepted.is_none());
            assert!(matches!(
                w[name].pending.as_ref().unwrap().failed,
                Some(Some(_))
            ));
        }
        // 変わっていなければ適用し直さない
        poll_crl_files();
        assert!(roots(name).is_none());
        // 直したファイル: 見張りが最後に届いた秘密を適用する
        publish(dir.path(), 2, b"");
        poll_crl_files();
        let r = roots(name).expect("anchors after the crl file was fixed");
        assert_eq!(r.pem, ca.pem.as_bytes());
        assert_eq!(r.crl_count, 0);
        let w = CRL_WATCH.lock().unwrap();
        let ac = w[name].accepted.as_ref().unwrap();
        assert!(ac.applied.is_some() && ac.failed.is_none());
        assert!(w[name].pending.is_none());
    }

    /// 失効リストのファイルが壊れている間に届いた新しい信頼アンカー（CA の入れ替え）は、拒否しても最後に届いたものと
    /// して覚え、ファイルが直ったら新しい信頼アンカーを入れる（前に届いた古い秘密を適用し直さない）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn sds_rotation_pushed_while_the_crl_file_is_broken_installs_the_new_anchors() {
        let ca1 = root("sds-rot-ca1");
        let ca2 = root("sds-rot-ca2");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ca-crl.pem").to_str().unwrap().to_string();
        let name = "sds-rot-ROOTCA";
        publish(dir.path(), 1, b"");
        assert_eq!(
            apply_response(&rootca(name, &ca1.pem, S::Filename(file.clone()))),
            None
        );
        // ファイルが壊れる: 見張りは失敗し、ca1 が残る
        publish(dir.path(), 2, BROKEN);
        poll_crl_files();
        assert_eq!(roots(name).unwrap().pem, ca1.pem.as_bytes());
        // その間に ca2 が届く: 拒否し、ca1 が残る
        assert!(apply_response(&rootca(name, &ca2.pem, S::Filename(file.clone()))).is_some());
        assert_eq!(roots(name).unwrap().pem, ca1.pem.as_bytes());
        // 直したファイル: ca2（最後に届いた秘密）が入る
        let g = trust_generation();
        publish(dir.path(), 3, b"");
        poll_crl_files();
        assert_eq!(roots(name).unwrap().pem, ca2.pem.as_bytes());
        assert!(trust_generation() > g);
        // 以後も ca2 のまま（ca1 を適用し直さない）
        publish(dir.path(), 4, b"\n");
        poll_crl_files();
        assert_eq!(roots(name).unwrap().pem, ca2.pem.as_bytes());
    }

    /// 受け入れた秘密（ファイル F）の後に、ファイルでは直らない理由（信頼アンカーの束）で拒否した秘密が届いても、
    /// 受け入れた秘密の見張りは続き、F に入った新しい失効が効く（2 回目の見直しの木では、拒否した秘密が見張りの
    /// 枠を奪い、新しい失効が効かなかった）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn sds_rejected_newer_secret_keeps_watching_the_accepted_file() {
        let ca = root("sds-keep-ca");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ca-crl.pem").to_str().unwrap().to_string();
        let name = "sds-keep-ROOTCA";
        publish(dir.path(), 1, b"");
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::Filename(file.clone()))),
            None
        );
        // 信頼アンカーの無い束: 拒否（前の秘密が効いたまま）
        let e = apply_response(&rootca(
            name,
            "no anchors here\n",
            S::Filename(file.clone()),
        ))
        .expect("NACK");
        assert!(e.contains("no trust anchors"), "{e}");
        assert_eq!(roots(name).unwrap().crl_count, 0);
        // F に失効が入る: 受け入れた秘密を適用し直して効く
        publish(dir.path(), 2, crl_pem(&ca, &[0x31], false).as_bytes());
        poll_crl_files();
        let r = roots(name).unwrap();
        assert_eq!(r.pem, ca.pem.as_bytes());
        assert_eq!(
            r.crl_count, 1,
            "a new revocation in the accepted secret's file was not applied"
        );
        // 拒否した秘密は覚えたまま（同じ印では試し直さない）
        let w = CRL_WATCH.lock().unwrap();
        assert!(matches!(
            w[name].pending.as_ref().unwrap().failed,
            Some(Some(_))
        ));
    }

    /// 受け入れた秘密（ファイル F）の後に、ファイルを指さない秘密（壊れたインラインの失効リスト）を拒否しても、
    /// 受け入れた秘密の見張りは続く
    #[test]
    #[serial_test::serial(trust_gen)]
    fn sds_rejected_secret_without_a_file_keeps_watching_the_accepted_file() {
        let ca = root("sds-inline-ca");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ca-crl.pem").to_str().unwrap().to_string();
        let name = "sds-inline-ROOTCA";
        publish(dir.path(), 1, b"");
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::Filename(file.clone()))),
            None
        );
        assert!(apply_response(&rootca(name, &ca.pem, S::InlineBytes(BROKEN.to_vec()))).is_some());
        assert!(watched(name));
        publish(dir.path(), 2, crl_pem(&ca, &[0x32], false).as_bytes());
        poll_crl_files();
        assert_eq!(
            roots(name).unwrap().crl_count,
            1,
            "the accepted secret's file is no longer watched"
        );
    }

    /// 受け入れた秘密（ファイル F）の後に、別のファイル F2（まだ無い）を指す秘密を拒否した: F が変われば受け入れた
    /// 秘密を適用し直し、F2 ができれば拒否した秘密を入れて受け入れた枠を替える（その後は F2 を見張り、F は見ない）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn sds_rejected_secret_on_another_file_is_installed_when_that_file_is_valid() {
        let ca1 = root("sds-two-ca1");
        let ca2 = root("sds-two-ca2");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ca-crl.pem").to_str().unwrap().to_string();
        let file2 = dir.path().join("other.pem").to_str().unwrap().to_string();
        let name = "sds-two-ROOTCA";
        publish(dir.path(), 1, b"");
        assert_eq!(
            apply_response(&rootca(name, &ca1.pem, S::Filename(file.clone()))),
            None
        );
        let e = apply_response(&rootca(name, &ca2.pem, S::Filename(file2.clone()))).expect("NACK");
        assert!(e.contains(&file2), "{e}");
        // F が変わる: ca1 の秘密を適用し直す（失効が効く）
        publish(dir.path(), 2, crl_pem(&ca1, &[0x33], false).as_bytes());
        poll_crl_files();
        let r = roots(name).unwrap();
        assert_eq!((r.pem.as_slice(), r.crl_count), (ca1.pem.as_bytes(), 1));
        // F2 ができる: ca2 の秘密が入り、受け入れた枠になる
        std::fs::write(&file2, b"").unwrap();
        poll_crl_files();
        let r = roots(name).unwrap();
        assert_eq!((r.pem.as_slice(), r.crl_count), (ca2.pem.as_bytes(), 0));
        {
            let w = CRL_WATCH.lock().unwrap();
            assert_eq!(w[name].accepted.as_ref().unwrap().path, file2);
            assert!(w[name].pending.is_none());
        }
        // 以後 F の変化は何もしない（ca1 の秘密に戻らない）。F2 の変化は ca2 の秘密に効く
        publish(dir.path(), 3, b"\n");
        poll_crl_files();
        assert_eq!(roots(name).unwrap().pem, ca2.pem.as_bytes());
        std::fs::write(&file2, crl_pem(&ca2, &[0x34], false)).unwrap();
        poll_crl_files();
        let r = roots(name).unwrap();
        assert_eq!((r.pem.as_slice(), r.crl_count), (ca2.pem.as_bytes(), 1));
    }

    /// SDS のスレッドの 1 回（`step`）が、[`CRL_POLL_TICKS`] 回に 1 回、失効リストのファイルを確かめ、欲しい秘密の
    /// ストリームを 1 回だけ始める（見張りが本番のループから外れたら落ちる）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn sds_loop_step_polls_crl_files() {
        let ca = root("sds-step-ca");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ca-crl.pem").to_str().unwrap().to_string();
        let name = "sds-step-ROOTCA";
        publish(dir.path(), 1, b"");
        assert_eq!(
            apply_response(&rootca(name, &ca.pem, S::Filename(file))),
            None
        );
        publish(dir.path(), 2, crl_pem(&ca, &[0x21], false).as_bytes());
        let mut st = LoopState::default();
        let mut started = Vec::new();
        for _ in 0..CRL_POLL_TICKS - 1 {
            step(&mut st, |n| started.push(n));
        }
        assert_eq!(roots(name).unwrap().crl_count, 0);
        step(&mut st, |n| started.push(n));
        assert_eq!(roots(name).unwrap().crl_count, 1);
        for n in ["default", "ROOTCA"] {
            assert_eq!(started.iter().filter(|s| *s == n).count(), 1, "{started:?}");
        }
    }
}

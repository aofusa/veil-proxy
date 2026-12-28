//! SDS のクライアント（F-217・F-222）: pilot-agent の SDS（UDS）から証明書と信頼アンカーを受け取る。
//!
//! 秘密の名前（Istio のサイドカーは `default` と `ROOTCA`、ゲートウェイは `credentialName`）ごとに
//! 1 本の `StreamSecrets`（SotW）を張り、届いたら [`crate::mesh::identity`] へ差し替える（鍵はメモリのみ）。
//! 欲しい名前は変換（xDS）が `want` で足していく。

use crate::grpc::framing::GrpcFrameDecoder;
use crate::mesh::wire::{self, Report, Unreads};
use crate::mesh::xds::proto as p;
use bytes::{BufMut, Bytes, BytesMut};
use ftlog::{debug, error, info, warn};
use once_cell::sync::Lazy;
use prost::Message;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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

// ---------------------------------------------------------------------------
// 準備の判定（B-706）: 受け口・クラスタが参照する秘密を待つ
// ---------------------------------------------------------------------------

/// 参照の `sds_config` に `initial_fetch_timeout` が無いときに待つ上限（Envoy の ConfigSource の既定）。
pub const DEFAULT_INITIAL_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// 受け口・クラスタの秘密の参照 1 つ: 秘密の名前と、待つ上限（`None` は上限なし）。
pub type SecretRef = (String, Option<Duration>);

/// 参照した資源（受け口・クラスタ。xDS の名前）。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RefOwner {
    Listener(String),
    Cluster(String),
}

/// 参照の待つ上限（Envoy の warming と同じく参照ごと）: `sds_config.initial_fetch_timeout`。無ければ 15 秒、
/// 0（と負）は上限なし。istiod は `default`・`ROOTCA` の参照を 0 秒で送り（`tests/fixtures/istio` の全部の参照）、
/// ゲートウェイの `credentialName` の参照には付けない（無い Kubernetes の秘密でゲートウェイを止めないため。Istio の
/// `pilot/pkg/security/model/authentication.go` の `SDSAdsConfig`）。
pub fn wait_bound(sc: &p::SdsSecretConfig) -> Option<Duration> {
    match sc
        .sds_config
        .as_ref()
        .and_then(|c| c.initial_fetch_timeout.as_ref())
    {
        None => Some(DEFAULT_INITIAL_FETCH_TIMEOUT),
        Some(d) => Some(d.to_std()).filter(|d| !d.is_zero()),
    }
}

thread_local! {
    /// [`collect_refs`] の間に変換が参照した秘密（xDS のスレッドだけ）
    static COLLECTING: RefCell<Option<Vec<SecretRef>>> = const { RefCell::new(None) };
    /// [`tentative`] の間に参照された秘密
    static TENTATIVE: RefCell<Option<Vec<SecretRef>>> = const { RefCell::new(None) };
}

/// 変換（`translate::common_tls`）が参照した秘密: 購読に足し（[`want`]）、[`collect_refs`] の中なら参照として集める。
/// `tentative` の中では、成功するまで預かる。
pub fn reference(sc: &p::SdsSecretConfig) {
    let r = (sc.name.clone(), wait_bound(sc));
    let kept = TENTATIVE.with(|t| match t.borrow_mut().as_mut() {
        Some(v) => {
            v.push(r.clone());
            true
        }
        None => false,
    });
    if !kept {
        take_reference(r);
    }
}

fn take_reference(r: SecretRef) {
    want(&r.0);
    COLLECTING.with(|c| {
        if let Some(v) = c.borrow_mut().as_mut() {
            if !v.contains(&r) {
                v.push(r);
            }
        }
    });
}

/// `f`（受け口の鎖 1 本の変換）が成功した時だけ、その間に参照された秘密を購読と参照へ足す（入れ子にしない）。閉じる鎖の
/// 秘密を待たず、購読もしない。
// B-1253
pub(crate) fn tentative<T, E>(f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    TENTATIVE.with(|t| *t.borrow_mut() = Some(Vec::new()));
    let out = f();
    let refs = TENTATIVE
        .with(|t| t.borrow_mut().take())
        .unwrap_or_default();
    if out.is_ok() {
        refs.into_iter().for_each(take_reference);
    }
    out
}

/// `f`（1 つの受け口・クラスタの変換）の間に参照された秘密を集める。受け入れた資源の参照だけを
/// [`set_refs`] に渡す（拒否した資源は Envoy でも作られず、何も待たない）。
pub fn collect_refs<T>(f: impl FnOnce() -> T) -> (T, Vec<SecretRef>) {
    let prev = COLLECTING.with(|c| c.replace(Some(Vec::new())));
    let out = f();
    let refs = COLLECTING.with(|c| c.replace(prev)).unwrap_or_default();
    (out, refs)
}

/// [`Warmup::poll`] の結果。
#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    /// 待っている秘密がある
    Waiting,
    /// 準備ができた。`missing` は、この呼び出しで準備ができたときに上限を過ぎて待つのをやめた秘密（名前の順）
    Live { missing: Vec<String> },
}

/// 準備の判定の状態（制御のスレッドと管理の API だけが触る。データプレーンは見ない）。
///
/// Envoy は、SDS の秘密を参照する受け口・クラスタを、その秘密が届くか参照の `initial_fetch_timeout` が過ぎるまで
/// warming にし、その間 `server.state` を LIVE にしない。veil は同じ規則で `/ready` と `server.state` を決める。
/// 違い（わざと）: Envoy は拒否した秘密でも warming を終える（`SdsApi::onConfigUpdateFailed`）が、veil は拒否した
/// 秘密を届いていないものとして同じ上限まで待つ（Envoy が受け入れるものを置き換えのデータプレーンが拒否したとき、
/// 全部のハンドシェイクが断られるポッドを ready にせず、最初のポッドで展開を止める。B-704）。一度準備ができたら
/// 戻らない（Envoy と同じ）。
#[derive(Default)]
pub struct Warmup {
    /// 受け入れた資源ごとの参照
    refs: HashMap<RefOwner, Vec<SecretRef>>,
    /// 参照（名前と上限）ごとに、最初に参照された時刻（上限の数え始め）
    since: HashMap<SecretRef, Instant>,
    /// 受け入れた秘密の名前（どの版でも 1 度受け入れたら届いた）
    arrived: HashSet<String>,
    /// 拒否した、まだ 1 度も受け入れていない秘密の名前と理由
    rejected: HashMap<String, String>,
    /// 拒否を誤りとして書いた名前（名前ごとに 1 行）
    reported: HashSet<String>,
    /// 準備ができた（戻らない）
    live: bool,
}

impl Warmup {
    /// 受け入れた資源の参照を差し替える（空なら外す）。
    pub fn set_refs(&mut self, owner: RefOwner, refs: Vec<SecretRef>, now: Instant) {
        if self.live {
            return;
        }
        for r in &refs {
            self.since.entry(r.clone()).or_insert(now);
        }
        let names: Vec<String> = refs.iter().map(|(n, _)| n.clone()).collect();
        if refs.is_empty() {
            self.refs.remove(&owner);
        } else {
            self.refs.insert(owner, refs);
        }
        for n in names {
            self.report(&n);
        }
    }

    /// 消えた資源の参照を外す（Envoy でも消えた受け口・クラスタは待たない）。
    pub fn remove_refs(&mut self, owner: &RefOwner) {
        if !self.live {
            self.refs.remove(owner);
        }
    }

    /// 秘密の適用の結果。
    fn applied(&mut self, name: &str, res: &Result<(), String>) {
        match res {
            Ok(()) => self.accepted(name),
            Err(e) => self.rejected(name, e),
        }
    }

    /// 秘密を受け入れた。
    pub fn accepted(&mut self, name: &str) {
        if !self.live {
            self.arrived.insert(name.to_string());
            self.rejected.remove(name);
        }
    }

    /// 秘密を拒否した。前の版を受け入れていれば届いたまま（その版が効いている）。
    pub fn rejected(&mut self, name: &str, reason: &str) {
        if self.live || self.arrived.contains(name) {
            return;
        }
        self.rejected.insert(name.to_string(), reason.to_string());
        self.report(name);
    }

    /// 参照された・拒否した・まだ届いていない秘密を、名前ごとに 1 回だけ誤りとして書く。
    fn report(&mut self, name: &str) {
        if self.reported.contains(name) || self.arrived.contains(name) {
            return;
        }
        let Some(reason) = self.rejected.get(name) else {
            return;
        };
        if !self.refs.values().flatten().any(|(n, _)| n == name) {
            return;
        }
        error!(
            "[sds] secret '{}' was rejected and no version of it has been accepted; not ready until it is accepted or its initial_fetch_timeout passes: {}",
            name, reason
        );
        self.reported.insert(name.to_string());
    }

    /// 準備ができたか。`pre` は秘密の他の条件（最初の LDS・CDS が届き、ワーカーが動いている）。全部の参照が、秘密が
    /// 届いたか上限を過ぎたかなら準備ができ、以後は戻らない（覚えた参照を捨てる）。
    pub fn poll(&mut self, pre: bool, now: Instant) -> Poll {
        if self.live {
            return Poll::Live {
                missing: Vec::new(),
            };
        }
        if !pre {
            return Poll::Waiting;
        }
        let mut missing: Vec<String> = Vec::new();
        for r in self.refs.values().flatten() {
            if self.arrived.contains(&r.0) {
                continue;
            }
            let Some(bound) = r.1 else {
                return Poll::Waiting;
            };
            let since = self.since.get(r).copied().unwrap_or(now);
            if now.saturating_duration_since(since) < bound {
                return Poll::Waiting;
            }
            if !missing.contains(&r.0) {
                missing.push(r.0.clone());
            }
        }
        missing.sort();
        *self = Warmup {
            live: true,
            ..Default::default()
        };
        Poll::Live { missing }
    }
}

static WARMUP: Lazy<Mutex<Warmup>> = Lazy::new(|| Mutex::new(Warmup::default()));
/// 準備ができた（[`Warmup::poll`] が `Live` を返した。以後は錠を取らない）
static LIVE: AtomicBool = AtomicBool::new(false);

fn warmup() -> std::sync::MutexGuard<'static, Warmup> {
    WARMUP.lock().unwrap_or_else(|e| e.into_inner())
}

/// 受け入れた受け口・クラスタの参照を差し替える（xDS のスレッド）。
pub fn set_refs(owner: RefOwner, refs: Vec<SecretRef>) {
    if LIVE.load(Ordering::Acquire) {
        return;
    }
    warmup().set_refs(owner, refs, Instant::now());
}

/// 消えた受け口・クラスタの参照を外す（xDS のスレッド）。
pub fn remove_refs(owner: &RefOwner) {
    if LIVE.load(Ordering::Acquire) {
        return;
    }
    warmup().remove_refs(owner);
}

/// 資源の今の参照（試験用）。
#[cfg(test)]
pub(crate) fn refs_of(owner: &RefOwner) -> Option<Vec<SecretRef>> {
    warmup().refs.get(owner).cloned()
}

/// 秘密の適用の結果を準備の判定へ伝える。
fn note_applied(name: &str, res: &Result<(), String>) {
    if LIVE.load(Ordering::Acquire) {
        return;
    }
    warmup().applied(name, res);
}

/// 準備ができたか（`/ready` と `server.state`。管理の API が呼ぶ）。`pre` は秘密の他の条件。上限を過ぎて待つのを
/// やめた秘密があれば、準備ができたときに 1 回だけ名前を挙げて警告する。
pub fn live(pre: bool) -> bool {
    if LIVE.load(Ordering::Acquire) {
        return true;
    }
    if !pre {
        return false;
    }
    match warmup().poll(true, Instant::now()) {
        Poll::Waiting => false,
        Poll::Live { missing } => {
            if !missing.is_empty() {
                warn!(
                    "[sds] ready without the secret(s) {}: they did not arrive (or were rejected) within their initial_fetch_timeout; TLS that uses them fails until they are accepted",
                    missing.join(", ")
                );
            }
            LIVE.store(true, Ordering::Release);
            true
        }
    }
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
                    let (resp, found) = wire::decode_lossy::<p::DiscoveryResponse>(&f.data[..])
                        .map_err(|e| format!("invalid DiscoveryResponse: {}", e))?;
                    wire::note(found);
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
    let mut report = Report::default();
    for any in &resp.resources {
        let decoded = (any.type_url == p::TYPE_SECRET)
            .then(|| wire::decode_lossy::<p::Secret>(&any.value).ok())
            .flatten();
        match decoded {
            Some((sec, found)) => {
                if let Err(e) = apply_with(&sec, &found) {
                    err = Some(e);
                }
                report.add(&sec.name, found.handled());
            }
            None => err = Some(format!("cannot decode {}", any.type_url)),
        }
    }
    report.emit("[sds]");
    err
}

/// 秘密を 1 つ適用する。検証コンテキストの秘密は、信頼アンカーと失効リスト（F-377）を読んでから一緒に差し替える
/// （どちらかが誤りなら何も変えない。前の信頼アンカーと失効リストがそのまま効く）。結果は準備の判定へ伝える（B-706）。
pub fn apply(sec: &p::Secret) -> Result<(), String> {
    apply_with(sec, &Unreads::default())
}

/// [`apply`]。`found` は秘密の走査の指摘で、断る欄が在れば秘密を拒否する（前の秘密がそのまま効く）。
pub fn apply_with(sec: &p::Secret, found: &Unreads) -> Result<(), String> {
    let res = match found.refusal() {
        Some(e) => {
            // この秘密より前に拒否した物を、後でファイルが変わった時に試さない
            let mut watch = CRL_WATCH.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(w) = watch.get_mut(&sec.name) {
                w.pending = None;
                if w.accepted.is_none() {
                    watch.remove(&sec.name);
                }
            }
            Err(e)
        }
        None => apply_secret(sec),
    };
    note_applied(&sec.name, &res);
    res
}

fn apply_secret(sec: &p::Secret) -> Result<(), String> {
    // B-1274: 中身の無い秘密（証明書も検証の設定も無い。veil の読まない型だけの物を含む）は受け入れない。受け入れると、
    // 何も入っていないのに「届いた」と数えて、準備の判定（B-706）を抜ける
    if sec.tls_certificate.is_none() && sec.validation_context.is_none() {
        return Err("secret has neither tls_certificate nor validation_context".into());
    }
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
    // B-1025: 秘密の側の SAN の条件は参照する側（受け口・クラスタ）に合わせられない。捨てて信頼アンカーだけを入れると、
    // 同じ CA のどの証明書も通す
    if !vc.match_subject_alt_names.is_empty() || !vc.match_typed_subject_alt_names.is_empty() {
        return Err("subject alt name matchers in an SDS validation context secret are not supported; put them in default_validation_context".into());
    }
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
                        note_applied(&name, &Ok(()));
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

    // ------------------------------------------------------------------
    // 準備の判定（B-706）。時計は呼び手が渡す
    // ------------------------------------------------------------------

    fn sc(name: &str, ift: Option<(i64, i32)>) -> p::SdsSecretConfig {
        p::SdsSecretConfig {
            name: name.into(),
            sds_config: Some(p::ConfigSource {
                initial_fetch_timeout: ift.map(|(seconds, nanos)| p::Duration { seconds, nanos }),
            }),
        }
    }

    fn r(name: &str, bound: Option<u64>) -> SecretRef {
        (name.to_string(), bound.map(Duration::from_secs))
    }

    fn cl(n: &str) -> RefOwner {
        RefOwner::Cluster(n.into())
    }

    fn live(missing: &[&str]) -> Poll {
        Poll::Live {
            missing: missing.iter().map(|s| s.to_string()).collect(),
        }
    }

    const S: Duration = Duration::from_secs(1);

    /// 参照ごとの待つ上限: 無ければ 15 秒（`sds_config` が無いときも）、0 と負は上限なし、他はその値
    #[test]
    fn warmup_bound_is_read_from_each_reference() {
        let none = p::SdsSecretConfig {
            name: "a".into(),
            sds_config: None,
        };
        assert_eq!(wait_bound(&none), Some(Duration::from_secs(15)));
        assert_eq!(wait_bound(&sc("a", None)), Some(Duration::from_secs(15)));
        assert_eq!(wait_bound(&sc("a", Some((0, 0)))), None);
        assert_eq!(wait_bound(&sc("a", Some((-1, 0)))), None);
        assert_eq!(wait_bound(&sc("a", Some((5, 0)))), Some(5 * S));
        assert_eq!(
            wait_bound(&sc("a", Some((0, 500_000_000)))),
            Some(Duration::from_millis(500))
        );
    }

    /// B-1274: 中身の無い秘密（証明書も検証の設定も無い）は断り、待っている参照は届いた事にならない。証明書だけ・検証の
    /// 設定だけ・両方の秘密は受け入れて進む
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1274_empty_secret_is_rejected_and_keeps_the_gate_waiting() {
        let t0 = Instant::now();
        let poll_after = |sec: &p::Secret| {
            let mut w = Warmup::default();
            w.set_refs(cl("c"), vec![r(&sec.name, None)], t0);
            let res = apply_secret(sec);
            w.applied(&sec.name, &res);
            (res, w.poll(true, t0 + S))
        };
        let inline = |b: &str| {
            Some(p::DataSource {
                specifier: Some(S::InlineBytes(b.as_bytes().to_vec())),
            })
        };
        let empty = p::Secret {
            name: "b1274-empty".into(),
            ..Default::default()
        };
        let (res, poll) = poll_after(&empty);
        assert!(
            res.as_ref().is_err_and(|e| e.contains("neither")),
            "{res:?}"
        );
        assert_eq!(poll, Poll::Waiting);

        let mut params = rcgen::CertificateParams::new(vec!["b1274.test".to_string()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let pem = params.self_signed(&key).unwrap().pem();
        let certificate = Some(p::TlsCertificate {
            certificate_chain: inline(&pem),
            private_key: inline(&key.serialize_pem()),
        });
        let validation = Some(p::CertificateValidationContext {
            trusted_ca: inline(&pem),
            ..Default::default()
        });
        for (name, tls_certificate, validation_context) in [
            ("b1274-cert", certificate.clone(), None),
            ("b1274-ca", None, validation.clone()),
            ("b1274-both", certificate, validation),
        ] {
            let sec = p::Secret {
                name: name.into(),
                tls_certificate,
                validation_context,
            };
            let (res, poll) = poll_after(&sec);
            assert_eq!(res, Ok(()), "{name}");
            assert_eq!(poll, live(&[]), "{name}");
        }
    }

    /// 上限の無い参照は、秘密が届くまで（どれだけ経っても）待つ。秘密の他の条件が揃うまでも準備はできない
    #[test]
    fn warmup_waits_for_referenced_secrets_until_they_arrive() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        w.set_refs(cl("c"), vec![r("default", None), r("ROOTCA", None)], t0);
        assert_eq!(w.poll(true, t0), Poll::Waiting);
        w.accepted("default");
        assert_eq!(w.poll(true, t0 + 365 * 86_400 * S), Poll::Waiting);
        w.accepted("ROOTCA");
        assert_eq!(w.poll(false, t0 + S), Poll::Waiting);
        assert_eq!(w.poll(true, t0 + S), live(&[]));
    }

    /// 届く前に受け入れた秘密（サイドカーは `default`・`ROOTCA` を最初から購読する）は、後で参照されても待たない
    #[test]
    fn warmup_secret_accepted_before_the_reference_does_not_wait() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        w.accepted("ROOTCA");
        w.set_refs(cl("c"), vec![r("ROOTCA", None)], t0);
        assert_eq!(w.poll(true, t0), live(&[]));
    }

    /// 上限のある参照は、上限を過ぎたら待つのをやめて準備ができ、その時だけ待つのをやめた秘密の名前を返す
    #[test]
    fn warmup_bound_passes_then_ready_with_the_missing_names() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        w.set_refs(
            RefOwner::Listener("gw".into()),
            vec![r("kubernetes://b", Some(15)), r("kubernetes://a", Some(15))],
            t0,
        );
        assert_eq!(
            w.poll(true, t0 + 15 * S - Duration::from_millis(1)),
            Poll::Waiting
        );
        assert_eq!(
            w.poll(true, t0 + 15 * S),
            live(&["kubernetes://a", "kubernetes://b"])
        );
        assert_eq!(w.poll(true, t0 + 16 * S), live(&[]));
    }

    /// 上限は (名前, 上限) の参照が最初に現れた時から数える（後から同じ参照をする資源が来ても延びない）
    #[test]
    fn warmup_bound_counts_from_the_first_reference() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        w.set_refs(cl("a"), vec![r("x", Some(15))], t0);
        w.set_refs(cl("b"), vec![r("x", Some(15))], t0 + 10 * S);
        assert_eq!(w.poll(true, t0 + 15 * S), live(&["x"]));
    }

    /// 同じ秘密を上限の無い参照と上限のある参照がすれば、上限の無い方が決める（Envoy の資源ごとの warming と同じ）。
    /// 消えた資源の参照は待たない
    #[test]
    fn warmup_same_secret_with_two_bounds_and_removed_owners() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        w.set_refs(cl("a"), vec![r("x", Some(15))], t0);
        w.set_refs(RefOwner::Listener("b".into()), vec![r("x", None)], t0);
        assert_eq!(w.poll(true, t0 + 3600 * S), Poll::Waiting);
        w.remove_refs(&RefOwner::Listener("b".into()));
        assert_eq!(w.poll(true, t0 + 3600 * S), live(&["x"]));

        // 参照の無い版に替わった資源（空の参照）も待たない
        let mut w = Warmup::default();
        w.set_refs(cl("a"), vec![r("x", None)], t0);
        assert_eq!(w.poll(true, t0), Poll::Waiting);
        w.set_refs(cl("a"), Vec::new(), t0);
        assert_eq!(w.poll(true, t0), live(&[]));
    }

    /// 拒否した秘密は届いていないもの: 上限の無い参照は受け入れるまで待ち、上限のある参照は同じ上限まで待つ。
    /// 誤りの行は名前ごとに 1 回（参照されてから）。前の版を受け入れた秘密の拒否は、届いたまま
    #[test]
    fn warmup_rejected_secret_counts_as_not_arrived() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        // 参照の前の拒否（`ROOTCA` は最初から購読する）: 参照されたときに 1 回書く
        w.rejected("ROOTCA", "bad crl file");
        assert!(w.reported.is_empty());
        w.set_refs(cl("c"), vec![r("ROOTCA", None), r("gw", Some(15))], t0);
        assert_eq!(w.reported.len(), 1);
        w.rejected("ROOTCA", "bad crl file again");
        w.rejected("gw", "no key");
        w.rejected("gw", "no key");
        assert_eq!(w.reported.len(), 2);
        assert_eq!(w.poll(true, t0 + 86_400 * S), Poll::Waiting);
        w.accepted("ROOTCA");
        // 上限のある `gw` は拒否されたまま、同じ上限で待つのをやめる
        assert_eq!(w.poll(true, t0 + 15 * S), live(&["gw"]));

        // 受け入れた後の拒否は届いたまま
        let mut w = Warmup::default();
        w.set_refs(cl("c"), vec![r("ROOTCA", None)], t0);
        w.accepted("ROOTCA");
        w.rejected("ROOTCA", "later bad");
        assert!(w.reported.is_empty());
        assert_eq!(w.poll(true, t0), live(&[]));
    }

    /// 0 秒（上限なし）の参照は、拒否されたまま何年経っても準備ができない（B-704 の形: 全部のハンドシェイクを
    /// 断るポッドを ready にしない）
    #[test]
    fn warmup_zero_bound_with_a_rejected_secret_never_becomes_ready() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        let bound = wait_bound(&sc("ROOTCA", Some((0, 0))));
        w.set_refs(cl("c"), vec![("ROOTCA".into(), bound)], t0);
        w.rejected("ROOTCA", "empty crl");
        assert_eq!(w.poll(true, t0 + 10 * 365 * 86_400 * S), Poll::Waiting);
    }

    /// 秘密を参照しない構成は、秘密の他の条件だけで準備ができる（参照されない秘密の拒否・未着は関係ない）
    #[test]
    fn warmup_without_references_is_ready_with_the_other_conditions() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        w.rejected("ROOTCA", "bad");
        assert_eq!(w.poll(false, t0), Poll::Waiting);
        assert_eq!(w.poll(true, t0), live(&[]));
        assert!(w.reported.is_empty());
    }

    /// 一度準備ができたら戻らない: 後から来た待つ参照・拒否・他の条件の偽でも LIVE のまま（Envoy と同じ）
    #[test]
    fn warmup_latches() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        assert_eq!(w.poll(true, t0), live(&[]));
        w.set_refs(cl("new"), vec![r("late", None)], t0);
        w.rejected("late", "bad");
        assert!(w.reported.is_empty());
        assert_eq!(w.poll(true, t0 + S), live(&[]));
        assert_eq!(w.poll(false, t0 + S), live(&[]));
    }

    /// 変換が参照した秘密を、受け口・クラスタごとに上限と一緒に集める（`collect_refs` の外では集めず、入れ子は
    /// 外側の集めを戻す）
    #[test]
    fn warmup_collects_the_references_of_one_translation() {
        use p::common_tls_context::ValidationContextType as V;
        let tls = p::UpstreamTlsContext {
            common_tls_context: Some(p::CommonTlsContext {
                tls_certificate_sds_secret_configs: vec![sc("b706-default", Some((0, 0)))],
                validation_context_type: Some(V::CombinedValidationContext(
                    p::CombinedCertificateValidationContext {
                        default_validation_context: None,
                        validation_context_sds_secret_config: Some(sc("b706-ROOTCA", None)),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c = p::Cluster {
            name: "b706".into(),
            transport_socket: Some(p::TransportSocket {
                name: "envoy.transport_sockets.tls".into(),
                typed_config: Some(p::Any {
                    type_url: p::T_UPSTREAM_TLS.into(),
                    value: tls.encode_to_vec(),
                }),
            }),
            ..Default::default()
        };
        let (res, refs) = collect_refs(|| crate::mesh::xds::translate::cluster(&c));
        assert!(res.is_ok(), "{:?}", res.err());
        assert_eq!(
            refs,
            vec![r("b706-default", None), r("b706-ROOTCA", Some(15))]
        );
        // 購読にも足す
        let w = WANTED.lock().unwrap();
        assert!(w.contains("b706-default") && w.contains("b706-ROOTCA"));
        drop(w);
        // 外では集めない。入れ子は外側へ戻す
        assert!(crate::mesh::xds::translate::cluster(&c).is_ok());
        assert!(COLLECTING.with(|c| c.borrow().is_none()));
        let ((_, inner), outer) = collect_refs(|| {
            let i = collect_refs(|| crate::mesh::xds::translate::cluster(&c));
            reference(&sc("b706-outer", None));
            i
        });
        assert_eq!(inner.len(), 2);
        assert_eq!(outer, vec![r("b706-outer", Some(15))]);
    }
}

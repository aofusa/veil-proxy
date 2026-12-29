//! Delta ADS のクライアント（F-222）: istiod の xDS を pilot-agent の UDS 経由で購読し、メッシュモデルへ適用する。
//!
//! - 専用スレッドで veil のランタイムを 1 本動かし（`runtime::block_on`）、UDS の上に HTTP/2（`upstream_mux`）で
//!   `DeltaAggregatedResources` の双方向ストリームを 1 本開く（`vds_grpc` と同じ作り。tokio・tonic は使わない）。
//! - CDS・LDS はワイルドカード、EDS・RDS は CDS・LDS が参照する名前だけを購読する（差分を送る）。
//! - 応答ごとに変換して適用し、ACK（`response_nonce`）か NACK（`error_detail`）を返す。変換できないリソースは
//!   前の版のまま残す（認可のフィルタを含むリスナーを部分的に適用しない）。
//! - 切れたら指数バックオフで張り直す。張り直しでは既知の版（`initial_resource_versions`）を伝える。

use super::proto as p;
use super::translate;
use crate::grpc::framing::GrpcFrameDecoder;
use crate::mesh::envoy::sds;
use crate::mesh::httpcore::{collect_notes, ConfigNotes};
use crate::mesh::model::*;
use crate::mesh::state::{state, ListenerTable};
use crate::mesh::wire::{self, Report, Unreads, WireKnown};
use bytes::{BufMut, Bytes, BytesMut};
use ftlog::{debug, info, warn};
use prost::Message;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const PATH: &str =
    "/envoy.service.discovery.v3.AggregatedDiscoveryService/DeltaAggregatedResources";

#[derive(Clone)]
pub struct AdsConfig {
    pub uds_path: PathBuf,
    pub node: p::Node,
    /// WDS（istio.workload.Workload）も購読する（ブートストラップの `metadata_discovery`）
    pub workload_discovery: bool,
}

/// 生のリソース（管理 API の `config_dump`・再変換用）。
#[derive(Default)]
pub struct RawResources {
    pub listeners: HashMap<String, (String, p::Listener)>,
    pub clusters: HashMap<String, (String, p::Cluster)>,
    pub routes: HashMap<String, (String, p::RouteConfiguration)>,
    pub endpoints: HashMap<String, (String, p::ClusterLoadAssignment)>,
    /// ECDS（HTTP フィルタの設定。Istio の WasmPlugin）
    pub ecds: HashMap<String, (String, p::TypedExtensionConfig)>,
    /// 鎖かインラインのルートを閉じて当てたリスナーの名前 → 閉じた理由。張り直しで版を伝えない（出し直させて NACK を返す。
    /// B-1218・B-1253）
    pub closed_listeners: HashMap<String, String>,
    /// 当てた版が無いまま断った、元の宛先で渡されるリスナー（`bind_to_port = false`）の名前 → 宛先。宛先への接続は、
    /// 正しい版が届くか削除されるまで、置き物のリスナーで閉じる。張り直しで版を空にして伝える（B-1111）
    pub refused_listeners: BTreeMap<String, SocketAddr>,
    /// 最後の NACK の理由の指紋（型 → `nack_key`）
    pub last_nack: HashMap<String, u64>,
    /// 断っている資源の名前 → 最後の拒否の文（受け口・クラスタ・ルート。`/config_dump` の `error_state`。B-1175）。
    /// ルートは閉じて当てた表の理由も持つ。受け入れ・削除で消すので、数は今断っている資源の数まで。文は 1 件
    /// `MAX_LOAD_ERROR_BYTES` まで
    pub listener_errors: BTreeMap<String, String>,
    pub cluster_errors: BTreeMap<String, String>,
    pub route_errors: BTreeMap<String, String>,
}

/// 資源の最後の拒否の文を覚える。名前の無い資源は、どれの事か言えないので覚えない
fn remember_error(errors: &mut BTreeMap<String, String>, name: &str, text: &str) {
    if !name.is_empty() {
        errors.insert(
            name.to_string(),
            crate::config::bounded_line(text, crate::config::MAX_LOAD_ERROR_BYTES),
        );
    }
}

pub static RAW: once_cell::sync::Lazy<Mutex<RawResources>> =
    once_cell::sync::Lazy::new(|| Mutex::new(RawResources::default()));

fn frame<M: Message>(m: &M) -> Bytes {
    let len = m.encoded_len();
    let mut b = BytesMut::with_capacity(5 + len);
    b.put_u8(0);
    b.put_u32(len as u32);
    let _ = m.encode(&mut b);
    b.freeze()
}

/// 購読の状態（接続をまたいで保つ）。
#[derive(Default)]
struct Subs {
    /// 購読中の RDS / EDS の名前
    rds: BTreeSet<String>,
    eds: BTreeSet<String>,
    /// 変換済みのリスナー（名前 → 版と変換結果）
    listeners: HashMap<String, Arc<MeshListener>>,
    /// EDS の名前 → それを使うクラスタのスロット
    eds_slots: HashMap<String, Vec<Arc<ClusterSlot>>>,
    /// ADS で購読中の秘密（ゲートウェイの `kubernetes://<credentialName>`）
    secrets: BTreeSet<String>,
    /// 購読中の ECDS の名前
    ecds: BTreeSet<String>,
    /// 準備の門（B-1175）
    gate: Gate,
}

/// veil 自身の役割。起動の設定のノードの id（`<種類>~<IP>~<名前>~<ドメイン>`）で 1 回だけ決める。受け口の向きからは
/// 決めない
// B-1175
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// サイドカー。分からない種類もこちら（待つ場面が多い側）
    #[default]
    Sidecar,
    /// waypoint（1 つの名前空間・サービスアカウントの持ち物）
    Waypoint,
    /// ゲートウェイ（複数の人の設定が載る。`router`・`agentgateway`）
    Gateway,
}

impl Role {
    fn from_node_id(id: &str) -> Self {
        match id.split('~').next().unwrap_or("") {
            "waypoint" => Role::Waypoint,
            "router" | "agentgateway" => Role::Gateway,
            _ => Role::Sidecar,
        }
    }
}

/// 準備の門。mTLS・認可の載る受け口が 1 度も当たらないまま ready にしないために、待つ受け口の名前を持つ。xDS の
/// スレッドだけが使う（要求・接続の道は読まない）
// B-1175
#[derive(Default)]
struct Gate {
    role: Role,
    /// 待っている LDS の資源の名前: 当てた版が一度も無いまま断った、ポートを開く受け口と内部の受け口／当てた版が
    /// 一度も無いまま復号できなかった名前／当てたが閉じた鎖の在る受け口（[`Gate::waits_for_closed`]）。
    /// ゲートウェイは、使える受け口（[`serves`]）が 1 つでも在れば、これが空でなくても待たない
    unmet: BTreeSet<String>,
    /// 名前も読めない資源が在った（次に LDS を断らず処理するまで）
    nameless: bool,
    /// ready になった（戻らない）
    ready: bool,
}

impl Gate {
    /// 当てた受け口の閉じた鎖で、準備を待つか。サイドカーは受信側のポートを開く受け口（virtualInbound）の鎖が 1 本でも
    /// 閉じていれば。ゲートウェイ・waypoint は、ポートを開く受け口の鎖が全部閉じた時だけ。`noted` は、変換が何かを
    /// 閉じたか（終端のフィルタの無い鎖を、閉じた物と数えないため）
    fn waits_for_closed(&self, ml: &MeshListener, noted: bool) -> bool {
        if !noted || !ml.bind_to_port {
            return false;
        }
        let mut chains = ml.chains.iter().chain(ml.default_chain.iter()).peekable();
        match self.role {
            Role::Sidecar => ml.direction == Direction::Inbound && chains.any(is_closed),
            Role::Waypoint | Role::Gateway => chains.peek().is_some() && chains.all(is_closed),
        }
    }

    /// 名前の集まりを、在る・無いに合わせる
    fn set(&mut self, name: &str, waiting: bool) {
        if waiting {
            self.unmet.insert(name.to_string());
        } else {
            self.unmet.remove(name);
        }
    }

    /// LDS の応答を 1 つ処理した後。`nameless` は名前の読めない資源が在った、`rejected` は断った資源が在った、
    /// `serving` は使える受け口（[`serves`]）が当たっている。待つ物が無ければ `true`（その応答は成功として数え、
    /// ready になる）
    ///
    /// 共有のゲートウェイは、`serving` なら待たない。閉じた・断った受け口は ready かどうかに関わらず閉じているので、
    /// 待っても安全にならず、1 人の設定が全員の新しい Pod を止めるだけになる
    fn settle(&mut self, nameless: bool, rejected: bool, serving: bool) -> bool {
        if nameless {
            self.nameless = true;
        } else if !rejected {
            self.nameless = false;
        }
        let clean =
            (self.unmet.is_empty() && !self.nameless) || (self.role == Role::Gateway && serving);
        self.ready |= clean;
        clean
    }
}

/// 接続を閉じる鎖か
fn is_closed(c: &Arc<FilterChain>) -> bool {
    matches!(c.action, ChainAction::Close)
}

/// 使える受け口か（ポートを開き、閉じていない鎖が 1 本でも在る）
// B-1175
fn serves(ml: &MeshListener) -> bool {
    ml.bind_to_port
        && ml
            .chains
            .iter()
            .chain(ml.default_chain.iter())
            .any(|c| !is_closed(c))
}

/// ポートを開く受け口か内部の受け口か（元の宛先で渡されるだけの受け口は、置き物が宛先を閉じる。B-1111）
fn opens_or_internal(l: &p::Listener) -> bool {
    l.internal_listener.is_some() || l.bind_to_port.as_ref().is_none_or(|b| b.value)
}

pub fn spawn(cfg: AdsConfig) {
    let r = std::thread::Builder::new()
        .name("veil-xds".into())
        .spawn(move || {
            crate::runtime::block_on(async move { run(cfg).await });
            crate::runtime::shutdown_thread();
        });
    if let Err(e) = r {
        warn!("[xds] cannot spawn the xDS thread: {}", e);
    }
}

async fn run(cfg: AdsConfig) {
    let mut subs = Subs::default();
    subs.gate.role = Role::from_node_id(&cfg.node.id);
    let mut backoff = 200u64;
    let mut first = true;
    loop {
        if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            return;
        }
        let mut got = false;
        match session(&cfg, &mut subs, first, &mut got).await {
            Ok(()) => info!("[xds] stream ended; reconnecting"),
            Err(e) => warn!("[xds] stream failed: {}", e),
        }
        state().xds_connected.store(false, Ordering::Relaxed);
        first = false;
        if got {
            backoff = 200;
        }
        crate::runtime::time::sleep(Duration::from_millis(backoff)).await;
        backoff = (backoff * 2).min(10_000);
    }
}

/// 張り直しで伝える既知の版（資源の名前 → 版）。ルートを閉じて当てたリスナーと、当てた版の無いまま断ったリスナー（B-1111）は
/// 版を空にする（サーバは名前を知るので、消えた時は削除が届き、残っていれば出し直す）
fn initial_versions(raw: &RawResources, ty: &str) -> HashMap<String, String> {
    match ty {
        p::TYPE_CLUSTER => raw
            .clusters
            .iter()
            .map(|(k, v)| (k.clone(), v.0.clone()))
            .collect(),
        p::TYPE_LISTENER => raw
            .listeners
            .iter()
            .map(|(k, v)| {
                let version = if raw.closed_listeners.contains_key(k) {
                    String::new()
                } else {
                    v.0.clone()
                };
                (k.clone(), version)
            })
            .chain(
                raw.refused_listeners
                    .keys()
                    .map(|k| (k.clone(), String::new())),
            )
            .collect(),
        _ => HashMap::new(),
    }
}

/// 張り直しで実際に伝える版: [`initial_versions`] に、断っている名前を版を空で足す（当てた版の在る物は、その版の
/// まま）。待っている名前（[`Gate::unmet`]）は、断っている名前か、版を空で伝える閉じた受け口のどれか。切断の間にサーバの
/// 側で消えた名前が `removed_resources` で返り、永久に待たない・拒否の文が残らない
// B-1175
fn reconnect_versions(raw: &RawResources, ty: &str) -> HashMap<String, String> {
    let mut versions = initial_versions(raw, ty);
    let refused = match ty {
        p::TYPE_CLUSTER => &raw.cluster_errors,
        p::TYPE_LISTENER => &raw.listener_errors,
        _ => return versions,
    };
    for name in refused.keys() {
        versions.entry(name.clone()).or_default();
    }
    versions
}

async fn session(
    cfg: &AdsConfig,
    subs: &mut Subs,
    first: bool,
    got: &mut bool,
) -> Result<(), String> {
    use crate::http2::upstream_mux::{H2Mux, UpResp};
    let io = crate::runtime::time::timeout(
        Duration::from_secs(10),
        crate::runtime::tcp::TcpStream::connect_unix(&cfg.uds_path),
    )
    .await
    .map_err(|_| "connect timeout".to_string())?
    .map_err(|e| format!("connect {}: {}", cfg.uds_path.display(), e))?;
    let mux = H2Mux::start(io, false, Duration::ZERO);
    let headers: [(&[u8], &[u8]); 3] = [
        (b"content-type", b"application/grpc"),
        (b"te", b"trailers"),
        (b"user-agent", b"veil-envoy-compat"),
    ];
    let mut stream = mux
        .open(
            b"POST",
            PATH.as_bytes(),
            b"xds-grpc",
            headers.iter().copied(),
            false,
        )
        .ok_or("cannot open an HTTP/2 stream")?;

    // 初回: CDS・LDS はワイルドカード、既知の EDS・RDS は名前で（張り直しでは既知の版も伝える）
    let versions = |ty: &str| -> HashMap<String, String> {
        if first {
            return HashMap::new();
        }
        reconnect_versions(&RAW.lock().unwrap_or_else(|e| e.into_inner()), ty)
    };
    if cfg.workload_discovery {
        send(
            &stream,
            p::DeltaDiscoveryRequest {
                node: Some(cfg.node.clone()),
                type_url: p::TYPE_WORKLOAD.into(),
                resource_names_subscribe: vec!["*".into()],
                ..Default::default()
            },
        )
        .await?;
    }
    for (i, ty) in [p::TYPE_CLUSTER, p::TYPE_LISTENER].into_iter().enumerate() {
        send(
            &stream,
            p::DeltaDiscoveryRequest {
                node: (i == 0).then(|| cfg.node.clone()),
                type_url: ty.into(),
                resource_names_subscribe: vec!["*".into()],
                initial_resource_versions: versions(ty),
                ..Default::default()
            },
        )
        .await?;
    }
    if !subs.eds.is_empty() {
        send(
            &stream,
            p::DeltaDiscoveryRequest {
                type_url: p::TYPE_ENDPOINT.into(),
                resource_names_subscribe: subs.eds.iter().cloned().collect(),
                ..Default::default()
            },
        )
        .await?;
    }
    if !subs.rds.is_empty() {
        send(
            &stream,
            p::DeltaDiscoveryRequest {
                type_url: p::TYPE_ROUTE.into(),
                resource_names_subscribe: subs.rds.iter().cloned().collect(),
                ..Default::default()
            },
        )
        .await?;
    }
    if !subs.ecds.is_empty() {
        send(
            &stream,
            p::DeltaDiscoveryRequest {
                type_url: p::TYPE_ECDS.into(),
                resource_names_subscribe: subs.ecds.iter().cloned().collect(),
                ..Default::default()
            },
        )
        .await?;
    }
    if !subs.secrets.is_empty() {
        send(
            &stream,
            p::DeltaDiscoveryRequest {
                type_url: p::TYPE_SECRET.into(),
                resource_names_subscribe: subs.secrets.iter().cloned().collect(),
                ..Default::default()
            },
        )
        .await?;
    }

    let mut decoder = GrpcFrameDecoder::with_max_size(256 * 1024 * 1024);
    loop {
        let item =
            match crate::runtime::time::timeout(Duration::from_millis(500), stream.resp_rx.recv())
                .await
            {
                Err(_) => {
                    if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                        stream.finish_request();
                        return Ok(());
                    }
                    continue;
                }
                Ok(i) => i,
            };
        match item {
            Some(UpResp::Head { status, headers }) => {
                if status != 200 {
                    return Err(format!("xDS server returned HTTP {}", status));
                }
                if let Some(e) = grpc_error(&headers) {
                    return Err(e);
                }
                state().xds_connected.store(true, Ordering::Relaxed);
            }
            Some(UpResp::Data(chunk)) => {
                decoder.push(&chunk);
                loop {
                    let f = match decoder.decode_next() {
                        Ok(Some(f)) => f,
                        Ok(None) => break,
                        Err(e) => return Err(format!("bad gRPC frame: {}", e)),
                    };
                    let (resp, found) =
                        wire::decode_lossy::<p::DeltaDiscoveryResponse>(&f.data[..])
                            .map_err(|e| format!("invalid DeltaDiscoveryResponse: {}", e))?;
                    wire::note(found);
                    *got = true;
                    record(&f.data[..], &resp.type_url);
                    for req in handle(resp, subs) {
                        send(&stream, req).await?;
                    }
                }
            }
            Some(UpResp::Trailers(t)) => {
                return match grpc_error(&t) {
                    Some(e) => Err(e),
                    None => Ok(()),
                };
            }
            Some(UpResp::Reset { .. }) => return Err("stream reset".into()),
            None => return Ok(()),
        }
    }
}

async fn send(
    stream: &crate::http2::upstream_mux::UpStream,
    req: p::DeltaDiscoveryRequest,
) -> Result<(), String> {
    match &stream.req_tx {
        Some(tx) => tx
            .send(frame(&req))
            .await
            .map_err(|_| "request stream closed".to_string()),
        None => Err("request stream closed".to_string()),
    }
}

fn grpc_error(headers: &[(Bytes, Bytes)]) -> Option<String> {
    let status = headers
        .iter()
        .find(|(k, _)| k.as_ref() == b"grpc-status")
        .map(|(_, v)| v.clone())?;
    if status.as_ref() == b"0" {
        return None;
    }
    let msg = headers
        .iter()
        .find(|(k, _)| k.as_ref() == b"grpc-message")
        .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
        .unwrap_or_default();
    Some(format!(
        "grpc-status {}: {}",
        String::from_utf8_lossy(&status),
        msg
    ))
}

/// `VEIL_MESH_XDS_RECORD=<ディレクトリ>` のとき、受け取った応答を 1 つずつ `<連番>-<型>.pb` に保存する
/// （istiod の xDS をフィクスチャにする。`tests/fixtures/istio/<版>/`）。秘密鍵を含む SDS の応答は保存しない。
/// 理由付き allow: xDS の専用スレッド（データプレーンの外）での同期のファイル書き込み。
#[allow(clippy::disallowed_methods)]
fn record(raw: &[u8], type_url: &str) {
    static DIR: once_cell::sync::Lazy<Option<PathBuf>> =
        once_cell::sync::Lazy::new(|| std::env::var_os("VEIL_MESH_XDS_RECORD").map(PathBuf::from));
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(dir) = DIR.as_ref() else { return };
    if type_url == p::TYPE_SECRET {
        return;
    }
    let short = type_url.rsplit('.').next().unwrap_or("unknown");
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let _ = std::fs::create_dir_all(dir);
    if let Err(e) = std::fs::write(dir.join(format!("{:04}-{}.pb", n, short)), raw) {
        warn!("[xds] cannot record a response: {}", e);
    }
}

/// 応答 1 つの NACK の理由。文は長さの上限で切るので、重い順に並べる（断った物・止まった物の理由が、通信の止まらない葉の文に
/// 押し出されない）
#[derive(Default)]
struct Nack {
    /// 当てなかった資源（前の版のままか、初回なら閉じている物・閉じたクラスタ）
    refused: Vec<String>,
    /// 当てた資源の中の、閉じた鎖・ルート・表
    stopped: Vec<String>,
    /// 当てた資源の中の、狭く閉じた物（認可の規則の葉・効かせない CORS）だけ
    leaves: Vec<String>,
    /// 1 資源の閉じた理由の全部の指紋（要約は切れるので、前と同じかはこれも見る）
    digests: Vec<u64>,
}

impl Nack {
    fn is_empty(&self) -> bool {
        self.refused.is_empty() && self.stopped.is_empty() && self.leaves.is_empty()
    }

    /// 当てた資源 `what` の中の、閉じた物の理由
    fn closed(&mut self, what: &str, notes: &ConfigNotes) {
        let (stopped, leaves) = (notes.stopped_summary(), notes.leaves_summary());
        if stopped.is_some() || leaves.is_some() {
            self.digests.push(notes.closed_digest());
        }
        self.stopped.extend(stopped.map(|c| format!("{what}: {c}")));
        self.leaves.extend(leaves.map(|c| format!("{what}: {c}")));
    }

    /// 並べた理由と、前と同じかを比べる指紋。資源の届く順は制御プレーンが決めていない（istiod は受け口を map の順で送る）ので、
    /// 重さごとに文の順に並べ、並びだけの違いで「理由が変わった」にしない（B-1253）
    fn reasons(mut self) -> (Vec<String>, u64) {
        let mut out = Vec::new();
        for list in [&mut self.refused, &mut self.stopped, &mut self.leaves] {
            list.sort_unstable();
            out.append(list);
        }
        self.digests.sort_unstable();
        let key = nack_key(&out, &self.digests);
        (out, key)
    }
}

/// NACK の理由が前と同じかを比べる指紋。切る前の理由から作る（`errors` は全体の長さで切る前の文、`digests` は 1 資源の
/// 要約が数と長さで落とす分まで含む指紋）。呼ぶ側は両方を並べ替えて渡す
// B-1253
fn nack_key(errors: &[String], digests: &[u64]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(errors, &mut h);
    std::hash::Hash::hash(digests, &mut h);
    std::hash::Hasher::finish(&h)
}

/// 応答 1 つを適用し、送る要求（ACK/NACK と購読の差分）を返す。
fn handle(resp: p::DeltaDiscoveryResponse, subs: &mut Subs) -> Vec<p::DeltaDiscoveryRequest> {
    let ty = resp.type_url.clone();
    let mut nack = Nack::default();
    let mut out = Vec::new();
    // F-431: 読まない欄は、応答ごとに種類でまとめて警告する
    let mut report = Report::default();
    let r = &mut report;
    match ty.as_str() {
        p::TYPE_CLUSTER => apply_clusters(&resp, subs, &mut nack, &mut out, r),
        p::TYPE_LISTENER => apply_listeners(&resp, subs, &mut nack, &mut out, r),
        p::TYPE_ROUTE => apply_routes(&resp, &mut nack, r),
        p::TYPE_ENDPOINT => apply_endpoints(&resp, subs, &mut nack, r),
        p::TYPE_SECRET => apply_secrets(&resp, &mut nack, r),
        p::TYPE_ECDS => apply_ecds(&resp, &mut nack, r),
        p::TYPE_WORKLOAD => apply_workloads(&resp, r),
        other => {
            // 購読していない型（Istio の拡張等）。ACK だけ返す
            debug!("[xds] ignoring resources of type {}", other);
        }
    }
    report.emit("[xds]");
    // F-377: どの設定も使わなくなったインラインの信頼アンカー（失効リストの中身の印を名前に持つので、失効リストが
    // 出し直されるたびに増える）を消す。置き換えた設定をまだ持つ接続があれば、次の適用で消える
    if ty == p::TYPE_CLUSTER || ty == p::TYPE_LISTENER {
        let n = crate::mesh::identity::prune_inline_roots();
        if n > 0 {
            debug!("[xds] dropped {} unused inline trust anchor set(s)", n);
        }
    }
    let error_detail = if nack.is_empty() {
        RAW.lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_nack
            .remove(&ty);
        None
    } else {
        let (errors, key) = nack.reasons();
        // 理由には制御プレーンの名前が入る。ログの行を増やさせない
        let msg =
            crate::config::bounded_line(&errors.join("; "), crate::config::MAX_LOAD_ERROR_BYTES);
        let told = RAW
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_nack
            .insert(ty.clone(), key);
        // 制御プレーンは変更のたびに資源を送り直すので、理由が変わった時だけ警告する
        if told == Some(key) {
            debug!("[xds] NACK {} (same as before)", ty);
        } else {
            warn!("[xds] NACK {}: {}", ty, msg);
        }
        if ty == p::TYPE_LISTENER {
            state().lds_rejected.fetch_add(1, Ordering::Relaxed);
        } else if ty == p::TYPE_CLUSTER {
            state().cds_rejected.fetch_add(1, Ordering::Relaxed);
        }
        Some(p::Status {
            code: 3,
            message: msg,
        })
    };
    // ゲートウェイの証明書（変換で参照された `kubernetes://...`）を ADS で購読する
    let wanted = crate::mesh::envoy::sds::wanted_ads();
    let sub: Vec<String> = wanted.difference(&subs.secrets).cloned().collect();
    if !sub.is_empty() {
        out.push(p::DeltaDiscoveryRequest {
            type_url: p::TYPE_SECRET.into(),
            resource_names_subscribe: sub,
            ..Default::default()
        });
        subs.secrets = wanted;
    }
    // ACK / NACK は購読の差分より先に送る
    out.insert(
        0,
        p::DeltaDiscoveryRequest {
            type_url: ty,
            response_nonce: resp.nonce,
            error_detail,
            ..Default::default()
        },
    );
    out
}

/// 資源を復号する。4 つ目は、資源の型の読まない欄（中の `Any` の分は、変換を [`wire::collect`] で囲んで足す）。
/// `failed` には、復号できなかった資源の名前と理由を足す。`applied` は、その名前の当てた版が在るか（在れば、それを残した事を
/// 理由に足す）。
fn decode_resources<M: Message + Default + WireKnown>(
    resp: &p::DeltaDiscoveryResponse,
    type_url: &str,
    applied: impl Fn(&str) -> bool,
    nack: &mut Nack,
    failed: &mut Vec<(String, String)>,
) -> Vec<(String, String, M, Unreads)> {
    let mut v = Vec::with_capacity(resp.resources.len());
    for r in &resp.resources {
        let Some(any) = &r.resource else { continue };
        let decoded = (any.type_url == type_url)
            .then(|| wire::decode_lossy::<M>(&any.value).ok())
            .flatten();
        match decoded {
            Some((m, found)) => v.push((r.name.clone(), r.version.clone(), m, found)),
            None => {
                let kept = if applied(&r.name) { KEPT } else { "" };
                let why = format!("cannot decode {} ({}){kept}", r.name, any.type_url);
                failed.push((r.name.clone(), why.clone()));
                nack.refused.push(why);
            }
        }
    }
    v
}

/// 断った更新 `new` の代わりに、当てた版 `old` を残してよいか。残すのは、更新が求める TLS を外したままにしない時だけ:
///
/// - ファイルの状態に依る失敗: 送り方と TLS の検証に効く欄が同じ時だけ。違えば、残した版の検証が更新の求める物より
///   弱い事が在る
/// - 型の宣言に無い番号（veil より新しい制御プレーン）: 当てた版に平文の道が無い（残しても、更新より平文は増えない）か、
///   更新がどこにも TLS を求めないか、相手ごとの平文・TLS の分かれ方が同じ時。TLS の中身が同じ事は求めない（制御プレーンが
///   TLS の設定に番号を 1 つ足しただけで、全部のクラスタが閉じる）
// F-431
fn keeps_previous(old: &p::Cluster, new: &p::Cluster, found: &Unreads) -> bool {
    if found.environment {
        // ファイルを読む前に、断る欄が無い事は確かめてある。中身の `Any` はバイト列のまま比べる
        return old.transport_socket == new.transport_socket
            && old.transport_socket_matches == new.transport_socket_matches
            // `auto_sni`・`auto_san_validation` はここ。TLS に関わらない所だけの違いでも閉じる（安全な側の近似）
            && old.typed_extension_protocol_options == new.typed_extension_protocol_options
            // ORIGINAL_DST は条件の空の項だけを引く
            && old.r#type == new.r#type
            // 一致の表の在る静的・DNS のクラスタは、接続先のメタデータが送り方を選ぶ
            && (old.transport_socket_matches.is_empty()
                || old.load_assignment == new.load_assignment);
    }
    !found.keep.is_empty()
        && (!translate::allows_plaintext(old)
            || !translate::asks_for_tls(new)
            || translate::same_tls_choice(old, new))
}

fn apply_clusters(
    resp: &p::DeltaDiscoveryResponse,
    subs: &mut Subs,
    nack: &mut Nack,
    out: &mut Vec<p::DeltaDiscoveryRequest>,
    report: &mut Report,
) {
    let mut failed = Vec::new();
    let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
    let mut raw = RAW.lock().unwrap_or_else(|e| e.into_inner());
    let applied = |n: &str| raw.clusters.contains_key(n);
    let items = decode_resources::<p::Cluster>(resp, p::TYPE_CLUSTER, applied, nack, &mut failed);
    for (name, why) in &failed {
        remember_error(&mut raw.cluster_errors, name, why);
    }
    for (name, version, c, mut found) in items {
        let ((res, refs), inner) =
            wire::collect(|| sds::collect_refs(|| translate::cluster_with(&c, &found)));
        found.absorb(inner);
        if res.is_err() {
            found = found.handled();
        }
        let keep = raw
            .clusters
            .get(&name)
            .is_some_and(|(_, old)| keeps_previous(old, &c, &found));
        report.add(&name, found);
        match res {
            Ok(cfg) => {
                sds::set_refs(sds::RefOwner::Cluster(name.clone()), refs);
                let slot = reg.cluster_slot(&name);
                if let Some(eps) = translate::static_endpoints(&c) {
                    slot.replace_endpoints(eps);
                }
                if cfg.kind == ClusterKind::OriginalDst {
                    slot.endpoints.store(Arc::new(EndpointSet::default()));
                }
                slot.cfg.store(Arc::new(Some(Arc::new(cfg))));
                raw.cluster_errors.remove(&name);
                raw.clusters.insert(name, (version, c));
            }
            Err(mut e) => {
                if keep {
                    e.push_str(KEPT);
                } else {
                    // 設定そのものを断った: 前の版で中継を続けると、替えたはずの設定（検証の強化など）が効かない
                    e.push_str("; requests to it get a 503 until a valid version arrives");
                    if raw.clusters.remove(&name).is_some() {
                        sds::remove_refs(&sds::RefOwner::Cluster(name.clone()));
                        if let Some(slot) = reg.clusters.get(&name) {
                            slot.cfg.store(Arc::new(None));
                        }
                    }
                }
                remember_error(&mut raw.cluster_errors, &name, &e);
                nack.refused.push(e);
            }
        }
    }
    for name in &resp.removed_resources {
        sds::remove_refs(&sds::RefOwner::Cluster(name.clone()));
        raw.clusters.remove(name);
        raw.cluster_errors.remove(name);
        if let Some(slot) = reg.clusters.get(name) {
            slot.cfg.store(Arc::new(None));
        }
    }
    // EDS の購読を作り直す
    let mut eds_slots: HashMap<String, Vec<Arc<ClusterSlot>>> = HashMap::new();
    for (name, (_, c)) in raw.clusters.iter() {
        if c.r#type == 3 {
            let eds_name = c
                .eds_cluster_config
                .as_ref()
                .map(|e| e.service_name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| name.clone());
            eds_slots
                .entry(eds_name)
                .or_default()
                .push(reg.cluster_slot(name));
        }
    }
    // 参照も定義も無いスロットは登録簿から外す（参照している側は `Arc` を持っているので消えない）
    reg.clusters
        .retain(|k, s| raw.clusters.contains_key(k) || Arc::strong_count(s) > 1);
    let wanted: BTreeSet<String> = eds_slots.keys().cloned().collect();
    let sub: Vec<String> = wanted.difference(&subs.eds).cloned().collect();
    let unsub: Vec<String> = subs.eds.difference(&wanted).cloned().collect();
    for n in &unsub {
        raw.endpoints.remove(n);
        crate::mesh::peer::set_endpoint_workloads(n, None);
    }
    if !unsub.is_empty() {
        crate::mesh::peer::publish_endpoint_workloads();
    }
    // 既に届いている EDS は新しいスロットにも入れる
    for (eds_name, slots) in &eds_slots {
        if let Some((_, la)) = raw.endpoints.get(eds_name) {
            let set = Arc::new(translate::endpoint_set(la, false));
            for s in slots {
                if s.endpoints.load().endpoints.is_empty() {
                    s.endpoints.store(set.clone());
                }
            }
        }
    }
    subs.eds = wanted;
    subs.eds_slots = eds_slots;
    if !sub.is_empty() || !unsub.is_empty() {
        out.push(p::DeltaDiscoveryRequest {
            type_url: p::TYPE_ENDPOINT.into(),
            resource_names_subscribe: sub,
            resource_names_unsubscribe: unsub,
            ..Default::default()
        });
    }
    let st = state();
    st.cds_updates.fetch_add(1, Ordering::Relaxed);
    st.cds_ready.store(true, Ordering::Relaxed);
}

/// 当てた版の在る資源を断った時に、理由の後ろへ付ける文
const KEPT: &str = "; the previous version stays in effect";

/// 断った欄のうち、当てた版を残すべき物（[`Unreads::keep`]）が在れば、資源 `what` を断る文
fn keep_reason(what: &str, found: &Unreads) -> Option<String> {
    (!found.keep.is_empty())
        .then(|| format!("{what}: unsupported fields: {}", found.keep.join(", ")))
}

/// 断ったリスナーが元の宛先で渡される物（内部でなく `bind_to_port = false`）なら、宛先を覚える（B-1111）。読み方は
/// `translate::listener` と同じ。bind する物と内部の物は、表に無ければ接続できないので覚えない。覚えられない版に替わった
/// 名前は、前の宛先を外す。
fn remember_refused(refused: &mut BTreeMap<String, SocketAddr>, name: String, l: &p::Listener) {
    if opens_or_internal(l) {
        refused.remove(&name);
        return;
    }
    match l.address.as_ref().and_then(|a| a.socket_addr()) {
        Some(addr) => {
            // 名前は制御プレーンから来る。ログの行を増やさせない（B-1218）
            let shown = crate::config::bounded_line(&name, crate::config::MAX_PART_BYTES);
            if refused.insert(name, addr) != Some(addr) {
                warn!(
                    "[xds] listener {} ({}) is rejected: connections to that address are closed until a valid version arrives",
                    shown, addr
                );
            }
        }
        None => {
            refused.remove(&name);
            // 名前は入れない（外から変えられる名前で、覚える枠を使い切らない）。名前つきの理由は NACK の文に在る
            wire::tell_once(
                "[xds] a rejected listener has no readable socket address: veil cannot close the connections meant for it"
                    .to_string(),
            );
        }
    }
}

/// 断ったリスナーの代わりに表へ入れる、チェーンを 1 つも持たないリスナー（接続は選ぶチェーンが無くて閉じる。B-1111）
fn refused_placeholder(name: &str, addr: SocketAddr) -> Arc<MeshListener> {
    Arc::new(MeshListener {
        name: name.to_string(),
        addr,
        use_original_dst: false,
        bind_to_port: false,
        direction: Direction::Unspecified,
        chains: Vec::new(),
        default_chain: None,
        tls_inspector: false,
        http_inspector: false,
        needs_sniff: false,
        internal: false,
        matcher: None,
    })
}

fn apply_listeners(
    resp: &p::DeltaDiscoveryResponse,
    subs: &mut Subs,
    nack: &mut Nack,
    out: &mut Vec<p::DeltaDiscoveryRequest>,
    report: &mut Report,
) {
    let mut failed = Vec::new();
    let applied = |n: &str| subs.listeners.contains_key(n);
    let items = decode_resources::<p::Listener>(resp, p::TYPE_LISTENER, applied, nack, &mut failed);
    let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
    let mut raw = RAW.lock().unwrap_or_else(|e| e.into_inner());
    // B-1175: 準備の門の材料
    let mut rejected = !failed.is_empty();
    let mut nameless = false;
    for (name, why) in &failed {
        nameless |= name.is_empty();
        if !name.is_empty() && !subs.listeners.contains_key(name) {
            subs.gate.set(name, true);
        }
        remember_error(&mut raw.listener_errors, name, why);
    }
    for (name, version, l, mut found) in items {
        let (((res, refs), mut notes), inner) = wire::collect(|| {
            collect_notes(|| {
                sds::collect_refs(|| translate::listener_with(&l, &mut found, &mut reg))
            })
        });
        found.absorb(inner);
        if res.is_err() {
            found = found.handled();
        }
        let applied = subs.listeners.contains_key(&name);
        // 鎖だけを閉じて片付けた欄でも、veil の知らない番号なら、当てた版を残す（制御プレーンを先に上げても通信を止めない）
        let kept = keep_reason(&format!("listener {name}"), &found).filter(|_| applied);
        let res = res.and_then(|ml| kept.map_or(Ok(ml), Err));
        notes.add_leaves(std::mem::take(&mut found.closed), found.more_closed);
        report.add(&name, found);
        match res {
            Ok(ml) => {
                notes.warn_ignored(&format!("[xds] listener {name} (version {version})"));
                // 閉じた鎖・インラインのルートの分。受け口は当てた上で、NACK の理由にする
                nack.closed(&format!("listener {name}"), &notes);
                // 葉だけを閉じた受け口は、通信が止まらないので待たない
                let waiting = subs
                    .gate
                    .waits_for_closed(&ml, notes.stopped_summary().is_some());
                subs.gate.set(&name, waiting);
                raw.listener_errors.remove(&name);
                if let Some(c) = notes.closed_summary() {
                    raw.closed_listeners.insert(name.clone(), c);
                } else {
                    raw.closed_listeners.remove(&name);
                }
                sds::set_refs(sds::RefOwner::Listener(name.clone()), refs);
                raw.refused_listeners.remove(&name);
                subs.listeners.insert(name.clone(), Arc::new(ml));
                raw.listeners.insert(name, (version, l));
            }
            Err(mut e) => {
                rejected = true;
                if applied {
                    e.push_str(KEPT);
                }
                remember_error(&mut raw.listener_errors, &name, &e);
                nack.refused.push(e);
                // B-1111: 当てた版の在るリスナーは前の版のまま。無ければ、宛先を覚えて閉じる
                if !applied {
                    subs.gate.set(&name, opens_or_internal(&l));
                    remember_refused(&mut raw.refused_listeners, name, &l);
                }
            }
        }
    }
    for name in &resp.removed_resources {
        sds::remove_refs(&sds::RefOwner::Listener(name.clone()));
        subs.listeners.remove(name);
        raw.listeners.remove(name);
        raw.closed_listeners.remove(name);
        raw.refused_listeners.remove(name);
        raw.listener_errors.remove(name);
        subs.gate.set(name, false);
    }
    // 表を作り直す
    let mut table = ListenerTable {
        version: state().lds_updates.load(Ordering::Relaxed) + 1,
        ..Default::default()
    };
    for l in subs.listeners.values() {
        if l.internal {
            table.internal.insert(l.name.clone(), l.clone());
        } else if l.bind_to_port {
            table.bound.push(l.clone());
        } else if l.addr.ip().is_unspecified() {
            table.by_port.insert(l.addr.port(), l.clone());
        } else {
            table.by_addr.insert(l.addr, l.clone());
        }
    }
    // B-1111: 断ったリスナーの宛先は、本物の無い鍵にだけ置き物を入れる（接続の道は、一致するチェーンが無いとして閉じる）。
    // 表に無いままだと、`virtualOutbound` の既定のチェーン（素通し）へ落ちる
    for (name, addr) in &raw.refused_listeners {
        if addr.ip().is_unspecified() {
            table
                .by_port
                .entry(addr.port())
                .or_insert_with(|| refused_placeholder(name, *addr));
        } else {
            table
                .by_addr
                .entry(*addr)
                .or_insert_with(|| refused_placeholder(name, *addr));
        }
    }
    table.bound.sort_by(|a, b| a.name.cmp(&b.name));
    state().listeners.store(Arc::new(table));

    // RDS の購読を作り直す（現在のリスナーが参照する名前）
    let mut wanted = BTreeSet::new();
    for l in subs.listeners.values() {
        for c in l.chains.iter().chain(l.default_chain.iter()) {
            if let ChainAction::Http(h) = &c.action {
                if let RouteRef::Rds(s) = &h.routes {
                    wanted.insert(s.name.clone());
                }
            }
        }
    }
    reg.routes
        .retain(|k, s| wanted.contains(k) || Arc::strong_count(s) > 1);
    let sub: Vec<String> = wanted.difference(&subs.rds).cloned().collect();
    let unsub: Vec<String> = subs.rds.difference(&wanted).cloned().collect();
    for n in &unsub {
        raw.routes.remove(n);
        raw.route_errors.remove(n);
    }
    // 既に届いている RDS は（スロットが作り直されていても）入っている。未着のものを購読する
    subs.rds = wanted;
    if !sub.is_empty() || !unsub.is_empty() {
        out.push(p::DeltaDiscoveryRequest {
            type_url: p::TYPE_ROUTE.into(),
            resource_names_subscribe: sub,
            resource_names_unsubscribe: unsub,
            ..Default::default()
        });
    }
    // ECDS の購読を作り直す
    let mut wanted = BTreeSet::new();
    for l in subs.listeners.values() {
        for c in l.chains.iter().chain(l.default_chain.iter()) {
            if let ChainAction::Http(h) = &c.action {
                for f in &h.filters {
                    if let HttpFilterCfg::Ecds(s) = f {
                        wanted.insert(s.name.clone());
                    }
                }
            }
        }
    }
    reg.ecds
        .retain(|k, s| wanted.contains(k) || Arc::strong_count(s) > 1);
    let sub: Vec<String> = wanted.difference(&subs.ecds).cloned().collect();
    let unsub: Vec<String> = subs.ecds.difference(&wanted).cloned().collect();
    for n in &unsub {
        raw.ecds.remove(n);
    }
    subs.ecds = wanted;
    if !sub.is_empty() || !unsub.is_empty() {
        out.push(p::DeltaDiscoveryRequest {
            type_url: p::TYPE_ECDS.into(),
            resource_names_subscribe: sub,
            resource_names_unsubscribe: unsub,
            ..Default::default()
        });
    }
    let st = state();
    st.lds_updates.fetch_add(1, Ordering::Relaxed);
    // B-1175: 待つ受け口が在る間は、成功と数えず ready にしない（pilot-agent は `update_success` が 0 の間 ready にしない）
    let serving = subs.listeners.values().any(|l| serves(l));
    if subs.gate.settle(nameless, rejected, serving) {
        st.lds_success.fetch_add(1, Ordering::Relaxed);
    }
    if subs.gate.ready {
        st.lds_ready.store(true, Ordering::Relaxed);
    }
}

fn apply_routes(resp: &p::DeltaDiscoveryResponse, nack: &mut Nack, report: &mut Report) {
    let mut failed = Vec::new();
    let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
    let mut raw = RAW.lock().unwrap_or_else(|e| e.into_inner());
    let applied = |n: &str| raw.routes.contains_key(n);
    let items =
        decode_resources::<p::RouteConfiguration>(resp, p::TYPE_ROUTE, applied, nack, &mut failed);
    for (name, why) in &failed {
        remember_error(&mut raw.route_errors, name, why);
    }
    for (name, version, rc, mut found) in items {
        let ((res, notes), inner) = wire::collect(|| {
            collect_notes(|| translate::route_table_with(&rc, &mut found, &mut reg))
        });
        found.absorb(inner);
        if res.is_err() {
            found = found.handled();
        }
        let applied = raw.routes.contains_key(&name);
        let kept = keep_reason("the route table", &found).filter(|_| applied);
        let res = res.and_then(|t| kept.map_or(Ok(t), Err));
        report.add(&name, found);
        match res {
            Ok(t) => {
                let slot = reg.route_slot(&name);
                slot.table.store(Arc::new(t));
                slot.ready.store(true, Ordering::Relaxed);
                notes.warn_ignored(&format!("[xds] route {name} (version {version})"));
                // 閉じたルートの在る表は当てた上で、NACK の理由にする
                nack.closed(&format!("route {name}"), &notes);
                if let Some(c) = notes.closed_summary() {
                    remember_error(&mut raw.route_errors, &name, &c);
                } else {
                    raw.route_errors.remove(&name);
                }
                raw.routes.insert(name, (version, rc));
            }
            Err(mut e) => {
                if applied {
                    e.push_str(KEPT);
                }
                remember_error(&mut raw.route_errors, &name, &e);
                nack.refused.push(format!("route {}: {}", name, e));
            }
        }
    }
    for name in &resp.removed_resources {
        raw.routes.remove(name);
        raw.route_errors.remove(name);
        if let Some(s) = reg.routes.get(name) {
            s.table.store(Arc::new(RouteTable::empty(name)));
        }
    }
    state().rds_updates.fetch_add(1, Ordering::Relaxed);
}

fn apply_endpoints(
    resp: &p::DeltaDiscoveryResponse,
    subs: &mut Subs,
    nack: &mut Nack,
    report: &mut Report,
) {
    let mut raw = RAW.lock().unwrap_or_else(|e| e.into_inner());
    let applied = |n: &str| raw.endpoints.contains_key(n);
    let items = decode_resources::<p::ClusterLoadAssignment>(
        resp,
        p::TYPE_ENDPOINT,
        applied,
        nack,
        &mut Vec::new(),
    );
    for (name, version, la, found) in items {
        let refusal = found.refusal();
        report.add(&name, found.handled());
        if let Some(e) = refusal {
            // 前の宛先のまま（無ければ宛先が無く、503）
            let kept = if raw.endpoints.contains_key(&name) {
                KEPT
            } else {
                ""
            };
            nack.refused.push(format!("endpoints {name}: {e}{kept}"));
            continue;
        }
        let set = translate::endpoint_set(&la, false);
        // 受け側の送信元の特定（ヘッダの無い相手。Envoy の workload_discovery の代わり）
        let wl: Vec<(std::net::IpAddr, Arc<crate::mesh::peer::Workload>)> = set
            .endpoints
            .iter()
            .filter(|e| !e.workload.is_empty())
            .filter_map(|e| {
                crate::mesh::peer::from_endpoint_workload(&e.workload)
                    .map(|w| (e.addr.ip(), Arc::new(w)))
            })
            .collect();
        crate::mesh::peer::set_endpoint_workloads(&name, Some(wl));
        if let Some(slots) = subs.eds_slots.get(&name) {
            // スロットごとに前の状態（同時要求数・外れ値検出）を引き継ぐ
            let mut set = Some(set);
            for s in slots {
                s.replace_endpoints(
                    set.take()
                        .unwrap_or_else(|| translate::endpoint_set(&la, false)),
                );
            }
        }
        raw.endpoints.insert(name, (version, la));
    }
    for name in &resp.removed_resources {
        crate::mesh::peer::set_endpoint_workloads(name, None);
        raw.endpoints.remove(name);
        if let Some(slots) = subs.eds_slots.get(name) {
            for s in slots {
                s.endpoints.store(Arc::new(EndpointSet::default()));
            }
        }
    }
    crate::mesh::peer::publish_endpoint_workloads();
    state().eds_updates.fetch_add(1, Ordering::Relaxed);
}

/// WDS: 送信元の IP → ワークロード（受け側の観測のラベル。Envoy の workload_discovery と同じ使い方）。
fn apply_workloads(resp: &p::DeltaDiscoveryResponse, report: &mut Report) {
    for r in &resp.resources {
        let Some(any) = &r.resource else { continue };
        let Ok((w, found)) = wire::decode_lossy::<p::WdsWorkload>(&any.value) else {
            continue;
        };
        report.add(&r.name, found);
        let wl = Arc::new(crate::mesh::peer::Workload {
            name: if w.workload_name.is_empty() {
                w.name.clone()
            } else {
                w.workload_name.clone()
            },
            namespace: w.namespace.clone(),
            app: w.canonical_name.clone(),
            version: w.canonical_revision.clone(),
            canonical_service: w.canonical_name.clone(),
            canonical_revision: w.canonical_revision.clone(),
            cluster: w.cluster_id.clone(),
            principal: if w.service_account.is_empty() {
                String::new()
            } else {
                format!(
                    "spiffe://{}/ns/{}/sa/{}",
                    if w.trust_domain.is_empty() {
                        "cluster.local"
                    } else {
                        w.trust_domain.as_str()
                    },
                    w.namespace,
                    w.service_account
                )
            },
        });
        let ips: Vec<(std::net::IpAddr, Arc<crate::mesh::peer::Workload>)> = w
            .addresses
            .iter()
            .filter_map(|a| match a.len() {
                4 => Some(std::net::IpAddr::from(
                    <[u8; 4]>::try_from(a.as_slice()).ok()?,
                )),
                16 => Some(std::net::IpAddr::from(
                    <[u8; 16]>::try_from(a.as_slice()).ok()?,
                )),
                _ => None,
            })
            .map(|ip| (ip, wl.clone()))
            .collect();
        crate::mesh::peer::set_endpoint_workloads(&format!("wds:{}", r.name), Some(ips));
    }
    for name in &resp.removed_resources {
        crate::mesh::peer::set_endpoint_workloads(&format!("wds:{}", name), None);
    }
    crate::mesh::peer::publish_endpoint_workloads();
}

fn apply_secrets(resp: &p::DeltaDiscoveryResponse, nack: &mut Nack, report: &mut Report) {
    use crate::mesh::identity::{cert, roots};
    let applied = |n: &str| cert(n).is_some() || roots(n).is_some();
    let items = decode_resources::<p::Secret>(resp, p::TYPE_SECRET, applied, nack, &mut Vec::new());
    for (name, _version, mut sec, found) in items {
        if sec.name.is_empty() {
            sec.name = name.clone();
        }
        if let Err(e) = crate::mesh::envoy::sds::apply_with(&sec, &found) {
            // 証明書と検証の設定の両方を持つ秘密（oneof に反する）は、証明書だけ替わった後で断られ得るので、残したと言わない
            let whole = sec.tls_certificate.is_none() || sec.validation_context.is_none();
            let kept = if whole && applied(&sec.name) {
                KEPT
            } else {
                ""
            };
            nack.refused.push(format!("secret {name}: {e}{kept}"));
        }
        report.add(&name, found.handled());
    }
}

/// ECDS（Istio の WasmPlugin）。Wasm のモジュールはここで読み込む（コンパイルは xDS のスレッドで済ませる）。
/// 断った更新は前のフィルタのまま（無ければ、そのフィルタの在る鎖の要求は 500）。読めない認可の規則は、受け口の認可と同じに葉だけを
/// 閉じて当てる。
fn apply_ecds(resp: &p::DeltaDiscoveryResponse, nack: &mut Nack, report: &mut Report) {
    let applied = |n: &str| {
        let reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.ecds.get(n).is_some_and(|s| s.filter.load().is_some())
    };
    let items = decode_resources::<p::TypedExtensionConfig>(
        resp,
        p::TYPE_ECDS,
        applied,
        nack,
        &mut Vec::new(),
    );
    for (name, version, tc, mut found) in items {
        let name = if tc.name.is_empty() {
            name
        } else {
            tc.name.clone()
        };
        let Some(any) = &tc.typed_config else {
            report.add(&name, found);
            let kept = if applied(&name) { KEPT } else { "" };
            nack.refused
                .push(format!("ECDS {name} without typed_config{kept}"));
            continue;
        };
        let refusal = found.refusal();
        let ((res, mut notes), inner) = wire::collect(|| {
            collect_notes(|| match refusal {
                Some(e) => Err(e),
                None => translate::ecds_filter(&name, any),
            })
        });
        found.absorb(inner);
        if res.is_err() {
            found = found.handled();
        }
        let slot = state()
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ecds_slot(&name);
        let applied = slot.filter.load().is_some();
        let kept = keep_reason("the filter", &found).filter(|_| applied);
        let res = res.and_then(|f| kept.map_or(Ok(f), Err));
        notes.add_leaves(std::mem::take(&mut found.closed), found.more_closed);
        report.add(&name, found);
        match res {
            Ok(f) => {
                nack.closed(&format!("ECDS {name}"), &notes);
                slot.filter.store(Some(Arc::new(f)));
                info!("[xds] ECDS {} applied", name);
                RAW.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .ecds
                    .insert(name, (version, tc));
            }
            Err(e) => {
                let kept = if applied { KEPT } else { "" };
                nack.refused.push(format!("ECDS {name}: {e}{kept}"));
            }
        }
    }
    for name in &resp.removed_resources {
        RAW.lock()
            .unwrap_or_else(|e| e.into_inner())
            .ecds
            .remove(name);
    }
}

#[cfg(test)]
mod enforce_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::identity::test_pki::*;
    use crate::mesh::identity::{roots, trust_generation, RevocationLists};
    use p::data_source::Specifier as S;

    /// インラインの検証コンテキスト（信頼アンカーと失効リスト）を持つ 1 つのクラスタの CDS の応答。
    fn cds(cluster: &str, ca_pem: &str, crl_pem: &str) -> p::DeltaDiscoveryResponse {
        use p::common_tls_context::ValidationContextType as V;
        let inline = |s: &str| {
            Some(p::DataSource {
                specifier: Some(S::InlineString(s.to_string())),
            })
        };
        let tls = p::UpstreamTlsContext {
            common_tls_context: Some(p::CommonTlsContext {
                validation_context_type: Some(V::ValidationContext(
                    p::CertificateValidationContext {
                        trusted_ca: inline(ca_pem),
                        crl: inline(crl_pem),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            sni: "srv.test".into(),
            ..Default::default()
        };
        let c = p::Cluster {
            name: cluster.into(),
            r#type: 0,
            transport_socket: Some(p::TransportSocket {
                name: "envoy.transport_sockets.tls".into(),
                typed_config: Some(p::Any {
                    type_url: p::T_UPSTREAM_TLS.into(),
                    value: tls.encode_to_vec(),
                }),
            }),
            ..Default::default()
        };
        p::DeltaDiscoveryResponse {
            resources: vec![p::Resource {
                name: cluster.into(),
                version: "1".into(),
                resource: Some(p::Any {
                    type_url: p::TYPE_CLUSTER.into(),
                    value: c.encode_to_vec(),
                }),
            }],
            type_url: p::TYPE_CLUSTER.into(),
            nonce: "n".into(),
            ..Default::default()
        }
    }

    /// 今のクラスタの TLS の設定（TCP）。
    fn cluster_tls(cluster: &str) -> Arc<rustls::ClientConfig> {
        let reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = reg.clusters[cluster].cfg.load_full();
        let cfg = cfg.as_ref().as_ref().expect("cluster config");
        cfg.tls_default
            .as_ref()
            .expect("cluster TLS")
            .config(crate::mesh::model::UpTlsUse::Tcp)
    }

    fn handshake(cfg: Arc<rustls::ClientConfig>, srv: &Leaf) -> Result<(), Side> {
        Pair::new(cfg, stock_server(srv, &[]), "srv.test").handshake(false)
    }

    /// F-377: インラインの検証コンテキストの失効リストを出し直す（A → B）と、CDS の適用の後に、どの設定も使わなく
    /// なった A の信頼アンカーを消す（失効リストの中身の印を名前に持つので、消さないと出し直しのたびに増える）。
    /// 新しい設定は B で検証する。A の設定を持つ間（途中の接続・プールの接続）は A を消さない。消しても信頼の世代は
    /// 進めない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn cds_apply_prunes_inline_roots_of_replaced_lists() {
        let ca = root("ads-prune-ca");
        let srv = leaf(
            &ca,
            0x4000_0001,
            "srv.test",
            "spiffe://cluster.local/ns/d/sa/s",
        );
        let far = (4000, 1, 1);
        let list_a = crl_pem_at(&ca, &[0x4000_0009], (2020, 1, 1), far);
        let list_b = crl_pem_at(&ca, &[0x4000_0001], (2021, 1, 1), far);
        let name_of = |l: &str| {
            format!(
                "{}{}:crl:{}",
                crate::mesh::identity::INLINE_ROOTS_PREFIX,
                crate::mesh::identity::cert_sha256_hex(ca.pem.as_bytes()),
                RevocationLists::from_pem(l.as_bytes(), false)
                    .unwrap()
                    .unwrap()
                    .id()
            )
        };
        let (a, b) = (name_of(&list_a), name_of(&list_b));
        let cluster = "ads-prune-cluster";
        let mut subs = Subs::default();
        handle(cds(cluster, &ca.pem, &list_a), &mut subs);
        assert!(roots(&a).is_some());
        handshake(cluster_tls(cluster), &srv).unwrap();
        // A の設定を持ったまま（途中の接続）、B を適用する
        let held = cluster_tls(cluster);
        handle(cds(cluster, &ca.pem, &list_b), &mut subs);
        assert!(roots(&b).is_some());
        assert!(
            roots(&a).is_some(),
            "trust anchors still in use were dropped"
        );
        handshake(held.clone(), &srv).unwrap();
        // 新しい設定は B（相手を失効させる）で検証する
        let e = handshake(cluster_tls(cluster), &srv).unwrap_err();
        assert!(
            matches!(
                e.error(),
                rustls::Error::InvalidCertificate(rustls::CertificateError::Revoked)
            ),
            "{e:?}"
        );
        // 誰も持たなくなった A は次の適用で消える（世代は進めない）
        drop(held);
        let g = trust_generation();
        handle(cds(cluster, &ca.pem, &list_b), &mut subs);
        assert!(roots(&a).is_none(), "unused inline trust anchors were kept");
        assert!(roots(&b).is_some());
        assert_eq!(trust_generation(), g);
    }

    /// 後片付けは xDS のインラインの検証コンテキストが入れた名前だけを消す: SDS の秘密の名前が `inline:` で始まって
    /// も（独自の制御プレーン）、その信頼アンカーは誰も参照していない間の後片付けで消えない（消えると、SDS は同じ
    /// 秘密を送り直さないので、後でその名前を参照するクラスタの全部のハンドシェイクが断られる）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn prune_keeps_sds_secrets_with_an_inline_name() {
        let ca = root("ads-sds-inline-ca");
        let name = "inline:sds-ca";
        let sec = p::Secret {
            name: name.into(),
            tls_certificate: None,
            validation_context: Some(p::CertificateValidationContext {
                trusted_ca: Some(p::DataSource {
                    specifier: Some(S::InlineString(ca.pem.clone())),
                }),
                ..Default::default()
            }),
        };
        crate::mesh::envoy::sds::apply(&sec).unwrap();
        // インラインの検証コンテキストの名前は、誰も持たなければ消える（対照）
        let lists = RevocationLists::from_pem(crl_pem(&ca, &[], false).as_bytes(), false)
            .unwrap()
            .unwrap();
        let inline = format!("inline:ads-sds-inline-{}", lists.id());
        drop(
            crate::mesh::identity::set_inline_roots(&inline, ca.pem.as_bytes(), Some(&lists))
                .unwrap(),
        );
        crate::mesh::identity::prune_inline_roots();
        assert!(roots(&inline).is_none());
        assert!(
            roots(name).is_some(),
            "an SDS secret named inline:... was pruned"
        );
    }

    /// B-1025: 検証の指定を読めない版のクラスタは、前の版の有無に依らず閉じる（検証なしの接続にしない）。直った版で戻る
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1025_rejected_cluster_is_closed() {
        let ca = root("b1025-ads-ca");
        let uri = "spiffe://cluster.local/ns/d/sa/s";
        let srv = leaf(&ca, 1, "srv.test", uri);
        let stranger = leaf(&root("b1025-ads-stranger"), 1, "srv.test", uri);
        // 同じクラスタの、SDS の名前の無い結合した検証コンテキスト（`common_tls_context` = 1 の
        // `combined_validation_context` = 8 の `default_validation_context` = 1 が空）
        let unreadable = |cluster: &str| {
            let mut resp = cds(cluster, &ca.pem, "");
            let any = resp.resources[0].resource.as_mut().unwrap();
            let mut c = p::Cluster::decode(&any.value[..]).unwrap();
            let ts = c.transport_socket.as_mut().unwrap();
            ts.typed_config.as_mut().unwrap().value = vec![0x0a, 4, 0x42, 2, 0x0a, 0];
            any.value = c.encode_to_vec();
            resp
        };
        let mut subs = Subs::default();
        handle(cds("b1025-ads", &ca.pem, ""), &mut subs);
        let out = handle(unreadable("b1025-ads"), &mut subs);
        assert!(out[0].error_detail.is_some(), "not rejected");
        let out = handle(unreadable("b1025-ads-new"), &mut subs);
        assert!(out[0].error_detail.is_some(), "not rejected");
        {
            let reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            for name in ["b1025-ads", "b1025-ads-new"] {
                let slot = reg.clusters.get(name);
                assert!(slot.is_none_or(|s| s.cfg.load().is_none()), "{name}");
            }
        }
        handle(cds("b1025-ads", &ca.pem, ""), &mut subs);
        handshake(cluster_tls("b1025-ads"), &srv).unwrap();
        assert!(handshake(cluster_tls("b1025-ads"), &stranger).is_err());
    }

    /// B-1023: 読めない条件の在る RouteConfiguration は、前の版が在っても無くても、読めないルートを閉じて当てる（NACK の理由に
    /// 名前が付く。条件を落とした表も、全部を通す表も使わない）
    #[test]
    fn b1023_unreadable_routes_are_applied_closed() {
        let rds = |name: &str, vhost: &str, readable: bool| {
            let route = p::Route {
                name: "admin".into(),
                r#match: Some(p::RouteMatch {
                    path_specifier: Some(p::route_match::PathSpecifier::Prefix("/".into())),
                    tls_context: (!readable).then_some(p::Unparsed {}),
                    ..Default::default()
                }),
                action: Some(p::route::Action::NonForwardingAction(p::Empty {})),
                ..Default::default()
            };
            let rc = p::RouteConfiguration {
                name: name.into(),
                virtual_hosts: vec![p::VirtualHost {
                    name: vhost.into(),
                    domains: vec!["*".into()],
                    routes: vec![route],
                    ..Default::default()
                }],
                ..Default::default()
            };
            p::DeltaDiscoveryResponse {
                resources: vec![p::Resource {
                    name: name.into(),
                    version: "1".into(),
                    resource: Some(p::Any {
                        type_url: p::TYPE_ROUTE.into(),
                        value: rc.encode_to_vec(),
                    }),
                }],
                type_url: p::TYPE_ROUTE.into(),
                ..Default::default()
            }
        };
        // 受け口が参照しているスロット
        let slot = |name: &str| {
            let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.route_slot(name)
        };
        let closed = |s: &RouteSlot| {
            let t = s.table.load();
            let vh = t.select_vhost(b"svc").expect("the table is applied");
            let all = vh
                .routes
                .iter()
                .all(|r| matches!(r.action, RouteAction::Direct { status: 500, .. }));
            (vh.name.to_string(), vh.routes.len(), all)
        };
        let (known, new) = (slot("b1023-known"), slot("b1023-new"));
        let mut nack = Nack::default();
        let mut report = Report::default();
        apply_routes(&rds("b1023-known", "first", true), &mut nack, &mut report);
        assert!(nack.is_empty());
        assert_eq!(closed(&known), ("first".into(), 1, false));
        for name in ["b1023-known", "b1023-new"] {
            apply_routes(&rds(name, "second", false), &mut nack, &mut report);
            let e = nack.stopped.pop().expect("reported");
            assert!(
                [name, "vhost second", "route admin", "tls_context"]
                    .iter()
                    .all(|s| e.contains(s)),
                "{e}"
            );
        }
        assert_eq!(closed(&known), ("second".into(), 1, true));
        assert_eq!(closed(&new), ("second".into(), 1, true));
    }

    /// B-1218: `RouteConfiguration` の段に不正な値の在る表は断り（NACK の理由に欄の名前が付く）、前の版の表で要求を扱い続ける
    #[test]
    fn b1218_rejected_route_table_keeps_serving_the_previous_one() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        let rds = |body: &str, header: &str| {
            let route = b1218_route("", "/", None, body);
            let rc = p::RouteConfiguration {
                name: "b1218-route".into(),
                request_headers_to_add: vec![b1218_add("x-version", header)],
                virtual_hosts: vec![p::VirtualHost {
                    domains: vec!["*".into()],
                    routes: vec![route],
                    ..Default::default()
                }],
                ..Default::default()
            };
            b1218_rds(rc)
        };
        let slot = {
            let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.route_slot("b1218-route")
        };
        let mut nack = Nack::default();
        let mut report = Report::default();
        apply_routes(&rds("first", "1"), &mut nack, &mut report);
        assert!(nack.is_empty());
        apply_routes(&rds("second", "2\r\nx-injected: 1"), &mut nack, &mut report);
        let e = nack.refused.pop().expect("rejected");
        assert!(
            e.contains("b1218-route") && e.contains("request_headers_to_add"),
            "{e}"
        );
        let mut m = crate::mesh::testing::mesh(Default::default());
        {
            let ctx = Arc::get_mut(&mut m.ctx).unwrap();
            Arc::get_mut(&mut ctx.hcm).unwrap().routes = RouteRef::Rds(slot);
        }
        crate::runtime::block_on(async move {
            let req = b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n";
            let r = crate::mesh::testing::h1_exchange(&m.ctx, &[req])
                .await
                .remove(0);
            assert_eq!((r.status, &r.body[..]), (200, &b"first"[..]), "{r:?}");
        });
    }

    fn b1218_add(name: &str, value: &str) -> p::HeaderValueOption {
        p::HeaderValueOption {
            header: Some(p::HeaderValue {
                key: name.into(),
                value: value.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// 直接の応答（200・本文 `body`）のルート。`add` は要求の足し込み
    fn b1218_route(
        name: &str,
        prefix: &str,
        add: Option<p::HeaderValueOption>,
        body: &str,
    ) -> p::Route {
        p::Route {
            name: name.into(),
            r#match: Some(p::RouteMatch {
                path_specifier: Some(p::route_match::PathSpecifier::Prefix(prefix.into())),
                ..Default::default()
            }),
            action: Some(p::route::Action::DirectResponse(p::DirectResponseAction {
                status: 200,
                body: Some(p::DataSource {
                    specifier: Some(S::InlineString(body.into())),
                }),
            })),
            request_headers_to_add: add.into_iter().collect(),
            ..Default::default()
        }
    }

    fn b1218_rds(rc: p::RouteConfiguration) -> p::DeltaDiscoveryResponse {
        p::DeltaDiscoveryResponse {
            resources: vec![p::Resource {
                name: rc.name.clone(),
                version: "1".into(),
                resource: Some(p::Any {
                    type_url: p::TYPE_ROUTE.into(),
                    value: rc.encode_to_vec(),
                }),
            }],
            type_url: p::TYPE_ROUTE.into(),
            nonce: "n1".into(),
            ..Default::default()
        }
    }

    fn b1218_vhost(name: &str, domain: &str, routes: Vec<p::Route>) -> p::VirtualHost {
        p::VirtualHost {
            name: name.into(),
            domains: vec![domain.into()],
            routes,
            ..Default::default()
        }
    }

    /// 最初の RDS の表 `name` を当て、NACK の理由（ACK なら `None`）と、表を使う要求の応答（状態と本文）を返す
    fn b1218_serve(
        rc: p::RouteConfiguration,
        requests: &[&'static [u8]],
    ) -> (Option<String>, Vec<(u16, String)>) {
        let slot = {
            let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.route_slot(&rc.name)
        };
        let out = handle(b1218_rds(rc), &mut Subs::default());
        let nack = out[0].error_detail.as_ref().map(|s| s.message.clone());
        assert_eq!(out[0].response_nonce, "n1");
        let mut m = crate::mesh::testing::mesh(Default::default());
        {
            let ctx = Arc::get_mut(&mut m.ctx).unwrap();
            Arc::get_mut(&mut ctx.hcm).unwrap().routes = RouteRef::Rds(slot);
        }
        let requests = requests.to_vec();
        let got = crate::runtime::block_on(async move {
            let mut got = Vec::new();
            for r in crate::mesh::testing::h1_exchange(&m.ctx, &requests).await {
                got.push((r.status, String::from_utf8_lossy(&r.body).into_owned()));
            }
            got
        });
        (nack, got)
    }

    /// B-1218: 動作と書き換えを読めないルートは、一致の条件を残してそのルートだけを 500 に閉じ、表は当てて、名前つきで
    /// NACK を返す。最初の RDS でも、同じ表のほかのホストとルートは通り、閉じたルートに一致する要求は後ろの緩いルートへ
    /// 落ちない
    #[test]
    fn b1218_bad_route_is_closed_alone_in_the_first_table() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        let rc = p::RouteConfiguration {
            name: "b1218-closed".into(),
            virtual_hosts: vec![
                b1218_vhost(
                    "svc",
                    "svc",
                    vec![
                        b1218_route(
                            "strict",
                            "/admin",
                            Some(b1218_add("x-a", "1\r\nx-injected: 1")),
                            "strict",
                        ),
                        b1218_route("rest", "/", None, "rest"),
                    ],
                ),
                b1218_vhost("other", "other", vec![b1218_route("", "/", None, "other")]),
            ],
            ..Default::default()
        };
        let (nack, got) = b1218_serve(
            rc,
            &[
                b"GET /admin/x HTTP/1.1\r\nhost: svc\r\n\r\n",
                b"GET /x HTTP/1.1\r\nhost: svc\r\n\r\n",
                b"GET /admin HTTP/1.1\r\nhost: other\r\n\r\n",
            ],
        );
        let nack = nack.expect("NACK");
        for want in [
            "route b1218-closed: ",
            "vhost svc: route strict[0]: ",
            "request_headers_to_add",
            "this route answers 500",
        ] {
            assert!(nack.contains(want), "{want}: {nack}");
        }
        assert!(
            !nack.contains("vhost other") && !nack.contains("rest"),
            "{nack}"
        );
        assert!(!nack.contains(['\r', '\n']), "{nack:?}");
        assert_eq!(
            got,
            [
                (500, "invalid route configuration".to_string()),
                (200, "rest".to_string()),
                (200, "other".to_string()),
            ]
        );
    }

    /// B-1218: 仮想ホストの段の値を読めなければ、その仮想ホストの全部のルートを閉じ、ほかの仮想ホストは通る
    #[test]
    fn b1218_bad_virtual_host_value_closes_all_of_its_routes() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        let mut bad = b1218_vhost(
            "bad",
            "bad",
            vec![
                b1218_route("one", "/one", None, "one"),
                b1218_route("two", "/", None, "two"),
            ],
        );
        bad.response_headers_to_add = vec![b1218_add("Host", "v")];
        let rc = p::RouteConfiguration {
            name: "b1218-vhost".into(),
            virtual_hosts: vec![
                bad,
                b1218_vhost("good", "good", vec![b1218_route("", "/", None, "good")]),
            ],
            ..Default::default()
        };
        let (nack, got) = b1218_serve(
            rc,
            &[
                b"GET /one HTTP/1.1\r\nhost: bad\r\n\r\n",
                b"GET /two HTTP/1.1\r\nhost: bad\r\n\r\n",
                b"GET / HTTP/1.1\r\nhost: good\r\n\r\n",
            ],
        );
        let nack = nack.expect("NACK");
        assert!(
            nack.contains("vhost bad: ")
                && nack.contains("every route of this virtual host answers 500")
                && !nack.contains("vhost good"),
            "{nack}"
        );
        assert_eq!(
            got.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            [500, 500, 200]
        );
    }

    /// プロキシが自分で決めるヘッダへの足し込みだけの表は、そのまま当てて ACK する
    #[test]
    fn b1218_proxy_set_header_addition_is_acked() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        let rc = p::RouteConfiguration {
            name: "b1218-proxy-set".into(),
            virtual_hosts: vec![b1218_vhost(
                "svc",
                "svc",
                vec![b1218_route(
                    "",
                    "/",
                    Some(b1218_add("Connection", "close")),
                    "kept",
                )],
            )],
            ..Default::default()
        };
        let (nack, got) = b1218_serve(rc, &[b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n"]);
        assert_eq!(nack, None);
        assert_eq!(got, [(200, "kept".to_string())]);
    }

    /// B-1218: 一致の条件を読めないルートが在る表は、そのルートと後ろだけを閉じて当て、NACK を返す。NACK の理由は名前の改行で
    /// 行を増やさない
    #[test]
    fn b1218_unreadable_match_condition_closes_the_rest_of_the_host() {
        let mut bad = b1218_route("a\nforged", "/", None, "bad");
        bad.r#match.as_mut().unwrap().tls_context = Some(p::Unparsed {});
        let rc = p::RouteConfiguration {
            name: "b1218-match".into(),
            virtual_hosts: vec![b1218_vhost(
                "svc",
                "svc",
                vec![b1218_route("", "/ok", None, "ok"), bad],
            )],
            ..Default::default()
        };
        let slot = {
            let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.route_slot("b1218-match")
        };
        let out = handle(b1218_rds(rc), &mut Subs::default());
        let nack = &out[0].error_detail.as_ref().expect("NACK").message;
        assert!(
            nack.contains("tls_context") && nack.contains("route a\\nforged[1]"),
            "{nack}"
        );
        assert!(!nack.contains('\n'), "{nack:?}");
        let table = slot.table.load();
        let vh = table.select_vhost(b"svc").expect("the table is applied");
        let status: Vec<u16> = vh
            .routes
            .iter()
            .map(|r| match r.action {
                RouteAction::Direct { status, .. } => status,
                _ => 0,
            })
            .collect();
        assert_eq!(status[1..], [500]);
        assert_ne!(status[0], 500);
    }

    /// B-1218: 受け口のインラインのルート表も、不正な値の在るルートだけを閉じ、受け口は当てて NACK を返す
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1218_inline_route_of_a_listener_is_closed_alone() {
        let lds = |version: &str, value: &str| {
            let hcm = p::HttpConnectionManager {
                route_specifier: Some(p::hcm::RouteSpecifier::RouteConfig(p::RouteConfiguration {
                    name: "inline".into(),
                    virtual_hosts: vec![b1218_vhost(
                        "svc",
                        "*",
                        vec![
                            b1218_route("bad", "/bad", Some(b1218_add("x-a", value)), "bad"),
                            b1218_route("good", "/", None, "good"),
                        ],
                    )],
                    ..Default::default()
                })),
                ..Default::default()
            };
            let l = p::Listener {
                name: "b1218-inline".into(),
                address: Some(p::Address {
                    address: Some(p::address::Address::SocketAddress(p::SocketAddress {
                        address: "192.0.2.1".into(),
                        port_value: 80,
                    })),
                }),
                filter_chains: vec![p::FilterChain {
                    name: "c".into(),
                    filters: vec![p::Filter {
                        name: "envoy.filters.network.http_connection_manager".into(),
                        typed_config: Some(p::Any {
                            type_url: p::T_HCM.into(),
                            value: hcm.encode_to_vec(),
                        }),
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            };
            p::DeltaDiscoveryResponse {
                resources: vec![p::Resource {
                    name: "b1218-inline".into(),
                    version: version.into(),
                    resource: Some(p::Any {
                        type_url: p::TYPE_LISTENER.into(),
                        value: l.encode_to_vec(),
                    }),
                }],
                type_url: p::TYPE_LISTENER.into(),
                ..Default::default()
            }
        };
        // 張り直しで伝える版
        let known = || {
            initial_versions(
                &RAW.lock().unwrap_or_else(|e| e.into_inner()),
                p::TYPE_LISTENER,
            )
            .remove("b1218-inline")
        };
        let mut subs = Subs::default();
        let out = handle(lds("1", "\n"), &mut subs);
        let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
        assert!(
            nack.contains("listener b1218-inline: ") && nack.contains("route bad[0]: "),
            "{nack}"
        );
        let applied = subs.listeners.get("b1218-inline").expect("applied");
        let ChainAction::Http(h) = &applied.chains[0].action else {
            panic!("not HTTP")
        };
        let RouteRef::Inline(t) = &h.routes else {
            panic!("not inline")
        };
        let routes = &t.vhosts[0].routes;
        assert!(matches!(
            routes[0].action,
            crate::mesh::model::RouteAction::Direct { status: 500, .. }
        ));
        assert!(matches!(
            routes[1].action,
            crate::mesh::model::RouteAction::Direct { status: 200, .. }
        ));
        // 閉じた分の在る受け口は版を空で伝える（出し直させる）。直った版は版を伝え、消えれば名前も伝えない
        assert_eq!(known(), Some(String::new()));
        let out = handle(lds("2", "v"), &mut subs);
        assert!(out[0].error_detail.is_none(), "{:?}", out[0].error_detail);
        assert_eq!(known(), Some("2".to_string()));
        let out = handle(lds("3", "\n"), &mut subs);
        assert!(out[0].error_detail.is_some());
        assert_eq!(known(), Some(String::new()));
        handle(
            p::DeltaDiscoveryResponse {
                removed_resources: vec!["b1218-inline".into()],
                type_url: p::TYPE_LISTENER.into(),
                ..Default::default()
            },
            &mut subs,
        );
        assert_eq!(known(), None);
        assert!(!RAW
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed_listeners
            .contains_key("b1218-inline"));
    }

    /// 受け入れたクラスタ・受け口の SDS の参照だけを準備の判定へ渡し（拒否した版は前の参照のまま）、消えた資源の
    /// 参照を外す（B-706）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn ads_passes_secret_references_of_accepted_resources_to_the_readiness() {
        use crate::mesh::envoy::sds::{refs_of, RefOwner};
        use p::common_tls_context::ValidationContextType as V;
        let resp = |name: &str, secret: &str, pinned: bool| {
            let tls = p::UpstreamTlsContext {
                common_tls_context: Some(p::CommonTlsContext {
                    tls_certificate_sds_secret_configs: vec![p::SdsSecretConfig {
                        name: secret.into(),
                        sds_config: Some(p::ConfigSource {
                            initial_fetch_timeout: Some(p::Duration::default()),
                        }),
                    }],
                    // 証明書のピン留めは扱わないので、参照を集めた後に変換が失敗する
                    validation_context_type: pinned.then(|| {
                        V::ValidationContext(p::CertificateValidationContext {
                            verify_certificate_hash: vec!["aa".into()],
                            ..Default::default()
                        })
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let c = p::Cluster {
                name: name.into(),
                transport_socket: Some(p::TransportSocket {
                    name: "envoy.transport_sockets.tls".into(),
                    typed_config: Some(p::Any {
                        type_url: p::T_UPSTREAM_TLS.into(),
                        value: tls.encode_to_vec(),
                    }),
                }),
                ..Default::default()
            };
            p::DeltaDiscoveryResponse {
                resources: vec![p::Resource {
                    name: name.into(),
                    version: "1".into(),
                    resource: Some(p::Any {
                        type_url: p::TYPE_CLUSTER.into(),
                        value: c.encode_to_vec(),
                    }),
                }],
                type_url: p::TYPE_CLUSTER.into(),
                nonce: "n".into(),
                ..Default::default()
            }
        };
        let mut subs = Subs::default();
        let owner = RefOwner::Cluster("b706-ads".into());
        handle(resp("b706-ads", "b706-a", false), &mut subs);
        assert_eq!(refs_of(&owner), Some(vec![("b706-a".to_string(), None)]));
        // 拒否した版（NACK）の参照は渡さない。クラスタは閉じるので、前の版の参照も残さない
        let out = handle(resp("b706-ads", "b706-b", true), &mut subs);
        assert!(out[0].error_detail.is_some());
        assert_eq!(refs_of(&owner), None);
        handle(resp("b706-ads", "b706-a", false), &mut subs);
        assert_eq!(refs_of(&owner), Some(vec![("b706-a".to_string(), None)]));
        // 拒否した新しい資源は何も待たない
        handle(resp("b706-ads-new", "b706-c", true), &mut subs);
        assert_eq!(refs_of(&RefOwner::Cluster("b706-ads-new".into())), None);
        // 消えた資源の参照を外す
        handle(
            p::DeltaDiscoveryResponse {
                type_url: p::TYPE_CLUSTER.into(),
                removed_resources: vec!["b706-ads".into()],
                nonce: "n2".into(),
                ..Default::default()
            },
            &mut subs,
        );
        assert_eq!(refs_of(&owner), None);
    }

    fn b1111_address(addr: SocketAddr) -> p::Address {
        p::Address {
            address: Some(p::address::Address::SocketAddress(p::SocketAddress {
                address: addr.ip().to_string(),
                port_value: addr.port().into(),
            })),
        }
    }

    /// 元の宛先で渡される受け口。`good` でなければ、鎖の一致の条件を読めないので受け口ごと断られる
    fn b1111_outbound(name: &str, addr: &str, good: bool) -> p::Listener {
        let filter_chain_match = (!good).then(|| p::FilterChainMatch {
            transport_protocol: "b1111-unknown".into(),
            ..Default::default()
        });
        p::Listener {
            name: name.into(),
            address: Some(b1111_address(addr.parse().unwrap())),
            bind_to_port: Some(p::BoolValue { value: false }),
            filter_chains: vec![p::FilterChain {
                name: "c".into(),
                filter_chain_match,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn b1111_lds(listeners: &[p::Listener], removed: &[&str]) -> p::DeltaDiscoveryResponse {
        p::DeltaDiscoveryResponse {
            resources: listeners
                .iter()
                .map(|l| p::Resource {
                    name: l.name.clone(),
                    version: "1".into(),
                    resource: Some(p::Any {
                        type_url: p::TYPE_LISTENER.into(),
                        value: l.encode_to_vec(),
                    }),
                })
                .collect(),
            removed_resources: removed.iter().map(|n| n.to_string()).collect(),
            type_url: p::TYPE_LISTENER.into(),
            ..Default::default()
        }
    }

    /// 元の宛先の受け口の（名前, チェーンの数）。チェーンが無い物は、接続の道でどのチェーンも選べない
    fn b1111_lookup(dst: &str) -> Option<(String, usize)> {
        let dst: SocketAddr = dst.parse().unwrap();
        let table = state().listeners.load();
        let l = table.find_original_dst(dst)?;
        let chains = l.chains.len() + usize::from(l.default_chain.is_some());
        let facts = ConnFacts {
            dst: Some(dst),
            src: None,
            sni: None,
            transport: Some(TransportProto::RawBuffer),
            alpn: &[],
        };
        assert_eq!(
            crate::mesh::server::select_chain(l, &facts).is_some(),
            chains > 0
        );
        Some((l.name.clone(), chains))
    }

    fn b1111_known(name: &str) -> Option<String> {
        initial_versions(
            &RAW.lock().unwrap_or_else(|e| e.into_inner()),
            p::TYPE_LISTENER,
        )
        .remove(name)
    }

    /// B-1111: 当てた版の無いまま断った受け口の宛先は、チェーンの無い置き物にする（`virtualOutbound` の素通しへ落とさない）。
    /// 正しい版が届けば替わり、削除されれば消える。当てた版の在る受け口の更新を断った時は、前の版のまま
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1111_refused_first_listener_closes_its_address() {
        let any = |good| b1111_outbound("b1111-any", "0.0.0.0:41111", good);
        let svc = |good| b1111_outbound("b1111-svc", "192.0.2.11:41112", good);
        let mut subs = Subs::default();
        let out = handle(b1111_lds(&[any(false), svc(false)], &[]), &mut subs);
        let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
        assert!(
            nack.contains("listener b1111-any: ") && nack.contains("listener b1111-svc: "),
            "{nack}"
        );
        let placeholder = |name: &str| Some((name.to_string(), 0));
        let real = |name: &str| Some((name.to_string(), 1));
        assert_eq!(b1111_lookup("203.0.113.5:41111"), placeholder("b1111-any"));
        assert_eq!(b1111_lookup("192.0.2.11:41112"), placeholder("b1111-svc"));
        assert_eq!(b1111_lookup("192.0.2.12:41112"), None);
        // 張り直しでは版を空で伝える（削除が届くように）。管理 API は、動いている受け口として出さない
        assert_eq!(b1111_known("b1111-any"), Some(String::new()));
        assert!(!super::super::dump::listeners_text().contains("b1111-any"));
        let dump = super::super::dump::config_dump("");
        assert!(
            dump.contains("b1111-any") && dump.contains("error_state"),
            "{dump}"
        );
        // 正しい版で本物に替わる
        let out = handle(b1111_lds(&[any(true)], &[]), &mut subs);
        assert!(out[0].error_detail.is_none(), "{:?}", out[0].error_detail);
        assert_eq!(b1111_lookup("203.0.113.5:41111"), real("b1111-any"));
        assert_eq!(b1111_known("b1111-any"), Some("1".to_string()));
        // 当てた版の在る受け口の更新を断っても、前の版のまま
        let out = handle(b1111_lds(&[any(false)], &[]), &mut subs);
        assert!(out[0].error_detail.is_some());
        assert_eq!(b1111_lookup("203.0.113.5:41111"), real("b1111-any"));
        assert_eq!(b1111_known("b1111-any"), Some("1".to_string()));
        // 削除で置き物も消える
        handle(b1111_lds(&[], &["b1111-svc", "b1111-any"]), &mut subs);
        assert_eq!(b1111_lookup("192.0.2.11:41112"), None);
        assert_eq!(b1111_lookup("203.0.113.5:41111"), None);
        assert_eq!(b1111_known("b1111-svc"), None);
    }

    /// B-1111: 置き物は同じ宛先の本物の受け口を隠さず、本物が消えれば閉じる側になる。bind する受け口は置き物にしない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1111_placeholder_never_hides_an_applied_listener() {
        let addr = "192.0.2.13:41113";
        let mut bound = b1111_outbound("b1111-bound", "192.0.2.14:41114", false);
        bound.bind_to_port = None;
        let mut subs = Subs::default();
        let out = handle(
            b1111_lds(
                &[
                    b1111_outbound("b1111-aaa", addr, false),
                    b1111_outbound("b1111-real", addr, true),
                    bound,
                ],
                &[],
            ),
            &mut subs,
        );
        assert!(out[0].error_detail.is_some());
        assert_eq!(b1111_lookup(addr), Some(("b1111-real".to_string(), 1)));
        assert_eq!(b1111_lookup("192.0.2.14:41114"), None);
        assert_eq!(b1111_known("b1111-bound"), None);
        handle(b1111_lds(&[], &["b1111-real"]), &mut subs);
        assert_eq!(b1111_lookup(addr), Some(("b1111-aaa".to_string(), 0)));
        handle(b1111_lds(&[], &["b1111-aaa", "b1111-bound"]), &mut subs);
        assert_eq!(b1111_lookup(addr), None);
    }

    /// 読んだ要求を覚えて `reply` を返す上流。`stop` を受けたら終わり、覚えた要求を返す
    fn b1111_upstream(reply: &'static [u8]) -> (SocketAddr, std::thread::JoinHandle<Vec<Vec<u8>>>) {
        use std::io::{Read as _, Write as _};
        let up = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = up.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            let mut got = Vec::new();
            while let Ok((mut s, _)) = up.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
                let mut req = Vec::new();
                let _ = s.read_to_end(&mut req);
                if req == b"stop" {
                    break;
                }
                let _ = s.write_all(reply);
                got.push(req);
            }
            got
        });
        (addr, thread)
    }

    // 理由付き allow: 試験の上流を同期の I/O で止める（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn b1111_stop(addr: SocketAddr, thread: std::thread::JoinHandle<Vec<Vec<u8>>>) -> Vec<Vec<u8>> {
        use std::io::Write as _;
        let mut stop = std::net::TcpStream::connect(addr).unwrap();
        stop.write_all(b"stop").unwrap();
        drop(stop);
        thread.join().unwrap()
    }

    /// `up` を 1 つ持つ静的なクラスタを当てる
    fn b1111_cluster(name: &str, up: SocketAddr, subs: &mut Subs) {
        let cluster = p::Cluster {
            name: name.into(),
            load_assignment: Some(p::ClusterLoadAssignment {
                cluster_name: name.into(),
                endpoints: vec![p::LocalityLbEndpoints {
                    lb_endpoints: vec![p::LbEndpoint {
                        endpoint: Some(p::Endpoint {
                            address: Some(b1111_address(up)),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }),
            ..Default::default()
        };
        let out = handle(b1253_cds(&[cluster], &[]), subs);
        assert!(out[0].error_detail.is_none(), "{:?}", out[0].error_detail);
    }

    fn b1111_tcp_proxy(cluster: &str) -> p::Filter {
        p::Filter {
            name: "envoy.filters.network.tcp_proxy".into(),
            typed_config: Some(p::Any {
                type_url: p::T_TCP_PROXY.into(),
                value: p::TcpProxy {
                    stat_prefix: cluster.into(),
                    cluster_specifier: Some(p::tcp_proxy::ClusterSpecifier::Cluster(
                        cluster.into(),
                    )),
                    ..Default::default()
                }
                .encode_to_vec(),
            }),
        }
    }

    /// 素通しの既定のチェーンを持つ virtualOutbound（試験は REDIRECT できないので、元の宛先は接続した口そのもの）
    fn b1111_virtual_outbound(name: &str, l: &std::net::TcpListener, cluster: &str) -> p::Listener {
        p::Listener {
            name: name.into(),
            address: Some(b1111_address(l.local_addr().unwrap())),
            use_original_dst: Some(p::BoolValue { value: true }),
            traffic_direction: 2,
            default_filter_chain: Some(p::FilterChain {
                name: "PassthroughFilterChain".into(),
                filters: vec![b1111_tcp_proxy(cluster)],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// `dst` へ `ping` を送り、`l` で受けた接続をメッシュに処理させて、返った物を読む
    // 理由付き allow: 試験の下流を同期の I/O で作る（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn b1111_exchange(l: &std::net::TcpListener, dst: &str) -> Vec<u8> {
        use std::io::{Read as _, Write as _};
        let addr = l.local_addr().unwrap();
        let dst: SocketAddr = format!("{dst}:{}", addr.port()).parse().unwrap();
        let client = std::thread::spawn(move || {
            let timeout = Some(Duration::from_secs(60));
            let mut s = std::net::TcpStream::connect(dst).unwrap();
            s.set_read_timeout(timeout).unwrap();
            // 受け口が閉じる時は、書き込みも読み取りも失敗し得る
            let _ = s.write_all(b"ping");
            let _ = s.shutdown(std::net::Shutdown::Write);
            let mut resp = Vec::new();
            let _ = s.read_to_end(&mut resp);
            resp
        });
        let (stream, peer) = l.accept().unwrap();
        crate::runtime::block_on(async move {
            let stream = crate::mesh::testing::rt(stream);
            crate::mesh::server::handle(stream, peer, addr).await;
        });
        client.join().unwrap()
    }

    /// B-1111: 断った受け口の宛先への接続は閉じ、`virtualOutbound` の素通しの先へ 1 バイトも届かない。ほかの宛先は素通しのまま
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1111_refused_destination_is_closed_instead_of_passed_through() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        let (up_addr, upstream) = b1111_upstream(b"pong");
        let mut subs = Subs::default();
        b1111_cluster("b1111-passthrough", up_addr, &mut subs);

        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let refused_addr = refused.local_addr().unwrap().to_string();
        let out = handle(
            b1111_lds(
                &[
                    b1111_virtual_outbound("virtualOutbound", &refused, "b1111-passthrough"),
                    b1111_virtual_outbound(
                        "b1111-virtualOutbound-open",
                        &open,
                        "b1111-passthrough",
                    ),
                    b1111_outbound("b1111-refused", &refused_addr, false),
                ],
                &[],
            ),
            &mut subs,
        );
        let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
        assert!(
            nack.starts_with("listener b1111-refused: ") && !nack.contains("virtualOutbound"),
            "{nack}"
        );

        let closed = b1111_exchange(&refused, "127.0.0.1");
        let passed = b1111_exchange(&open, "127.0.0.1");
        let got = b1111_stop(up_addr, upstream);
        assert!(
            closed.is_empty(),
            "the refused destination was passed through: {closed:?}"
        );
        assert_eq!(passed, b"pong");
        assert_eq!(got, [b"ping".to_vec()]);

        handle(
            b1111_lds(
                &[],
                &[
                    "virtualOutbound",
                    "b1111-virtualOutbound-open",
                    "b1111-refused",
                ],
            ),
            &mut subs,
        );
        handle(b1253_cds(&[], &["b1111-passthrough"]), &mut subs);
    }

    /// B-1253: 初めて届いた受け口の鎖の 1 本が読めなくても、読める鎖の宛先は上流へ届く。読めない鎖の宛先は閉じ、素通しの
    /// 先にも届かない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_first_listener_closes_only_the_unreadable_chain() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        let (ok_addr, ok) = b1111_upstream(b"pong");
        let (pass_addr, pass) = b1111_upstream(b"pass");
        let mut subs = Subs::default();
        b1111_cluster("b1253-ok", ok_addr, &mut subs);
        b1111_cluster("b1253-passthrough", pass_addr, &mut subs);
        // 鎖は宛先の IP で分ける（`127.0.0.1` と `127.0.0.2` は同じ口へ届く）
        let l = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let chain = |name: &str, ip: &str, filters: Vec<p::Filter>| p::FilterChain {
            name: name.into(),
            filter_chain_match: Some(p::FilterChainMatch {
                prefix_ranges: vec![p::CidrRange {
                    address_prefix: ip.into(),
                    prefix_len: Some(p::UInt32Value { value: 32 }),
                }],
                ..Default::default()
            }),
            filters,
            ..Default::default()
        };
        let unknown = p::Filter {
            name: "envoy.filters.network.b1253_unknown".into(),
            typed_config: None,
        };
        let mixed = p::Listener {
            name: "b1253-mixed".into(),
            address: Some(b1111_address(l.local_addr().unwrap())),
            bind_to_port: Some(p::BoolValue { value: false }),
            filter_chains: vec![
                chain("ok", "127.0.0.1", vec![b1111_tcp_proxy("b1253-ok")]),
                chain(
                    "bad",
                    "127.0.0.2",
                    vec![b1111_tcp_proxy("b1253-passthrough"), unknown],
                ),
            ],
            ..Default::default()
        };
        let out = handle(
            b1111_lds(
                &[
                    b1111_virtual_outbound("b1253-virtualOutbound", &l, "b1253-passthrough"),
                    mixed,
                ],
                &[],
            ),
            &mut subs,
        );
        let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
        assert!(
            nack.starts_with("listener b1253-mixed: ")
                && nack.contains("filter chain #1 \"bad\" (dst=127.0.0.2/32): "),
            "{nack}"
        );

        let closed = b1111_exchange(&l, "127.0.0.2");
        let served = b1111_exchange(&l, "127.0.0.1");
        let ok_got = b1111_stop(ok_addr, ok);
        let pass_got = b1111_stop(pass_addr, pass);
        assert!(closed.is_empty(), "the closed chain served: {closed:?}");
        assert_eq!(served, b"pong");
        assert_eq!(ok_got, [b"ping".to_vec()]);
        assert_eq!(pass_got, Vec::<Vec<u8>>::new());

        handle(
            b1111_lds(&[], &["b1253-virtualOutbound", "b1253-mixed"]),
            &mut subs,
        );
        handle(
            b1253_cds(&[], &["b1253-ok", "b1253-passthrough"]),
            &mut subs,
        );
    }

    fn b1253_cds(clusters: &[p::Cluster], removed: &[&str]) -> p::DeltaDiscoveryResponse {
        p::DeltaDiscoveryResponse {
            resources: clusters
                .iter()
                .map(|c| p::Resource {
                    name: c.name.clone(),
                    version: "1".into(),
                    resource: Some(p::Any {
                        type_url: p::TYPE_CLUSTER.into(),
                        value: c.encode_to_vec(),
                    }),
                })
                .collect(),
            removed_resources: removed.iter().map(|n| n.to_string()).collect(),
            type_url: p::TYPE_CLUSTER.into(),
            ..Default::default()
        }
    }

    /// B-1253: 当てた受け口の更新で鎖の 1 本が読めなくても、受け口は新しい版に替わる。その鎖は閉じ、NACK も返す
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_update_applies_and_closes_the_unreadable_chain() {
        let listener = |second: p::Filter| {
            let mut l = b1111_outbound("b1253-up", "192.0.2.21:41121", true);
            l.filter_chains = vec![
                p::FilterChain {
                    name: "first".into(),
                    filters: vec![b1111_tcp_proxy("b1253-up-a")],
                    ..Default::default()
                },
                p::FilterChain {
                    name: "second".into(),
                    filter_chain_match: Some(p::FilterChainMatch {
                        destination_port: Some(p::UInt32Value { value: 1 }),
                        ..Default::default()
                    }),
                    filters: vec![second],
                    ..Default::default()
                },
            ];
            l
        };
        let unknown = p::Filter {
            name: "envoy.filters.network.b1253_unknown".into(),
            typed_config: None,
        };
        let mut subs = Subs::default();
        let closed_chain = |subs: &Subs| {
            matches!(
                subs.listeners["b1253-up"].chains[1].action,
                ChainAction::Close
            )
        };
        let out = handle(
            b1111_lds(&[listener(b1111_tcp_proxy("b1253-up-b"))], &[]),
            &mut subs,
        );
        assert!(out[0].error_detail.is_none(), "{:?}", out[0].error_detail);
        assert!(!closed_chain(&subs));

        let out = handle(b1111_lds(&[listener(unknown)], &[]), &mut subs);
        let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
        assert!(
            nack.starts_with("listener b1253-up: filter chain #1 \"second\" (port=1): unsupported"),
            "{nack}"
        );
        assert!(closed_chain(&subs), "the previous version was kept");
        assert_eq!(
            b1111_lookup("192.0.2.21:41121"),
            Some(("b1253-up".to_string(), 2))
        );
        assert!(!RAW
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refused_listeners
            .contains_key("b1253-up"));
        assert_eq!(b1111_known("b1253-up"), Some(String::new()));
        let dump: serde_json::Value =
            serde_json::from_str(&super::super::dump::config_dump("")).unwrap();
        let entry = dump["configs"][2]["dynamic_listeners"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "b1253-up")
            .expect("listed");
        assert!(entry["active_state"].is_object(), "{entry}");
        let details = entry["error_state"]["details"].as_str().unwrap_or("");
        assert!(details.contains("filter chain #1 \"second\""), "{entry}");

        let out = handle(
            b1111_lds(&[listener(b1111_tcp_proxy("b1253-up-b"))], &[]),
            &mut subs,
        );
        assert!(out[0].error_detail.is_none(), "{:?}", out[0].error_detail);
        assert!(!closed_chain(&subs));
        assert_eq!(b1111_known("b1253-up"), Some("1".to_string()));
        handle(b1111_lds(&[], &["b1253-up"]), &mut subs);
    }

    /// B-1253: 当てた受け口が消えた後で、同じ名前の受け口の全体を断った時は、初めてと同じく置き物にする
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_refusal_after_removal_is_treated_as_first() {
        let addr = "192.0.2.22:41122";
        let mut subs = Subs::default();
        handle(
            b1111_lds(&[b1111_outbound("b1253-gone", addr, true)], &[]),
            &mut subs,
        );
        assert_eq!(b1111_lookup(addr), Some(("b1253-gone".to_string(), 1)));
        handle(b1111_lds(&[], &["b1253-gone"]), &mut subs);
        assert_eq!(b1111_lookup(addr), None);
        let out = handle(
            b1111_lds(&[b1111_outbound("b1253-gone", addr, false)], &[]),
            &mut subs,
        );
        assert!(out[0].error_detail.is_some());
        assert_eq!(b1111_lookup(addr), Some(("b1253-gone".to_string(), 0)));
        handle(b1111_lds(&[], &["b1253-gone"]), &mut subs);
    }

    /// B-1253: 断った受け口の新しい版が、覚えない形（bind する・住所を読めない）に変わったら、前の宛先の置き物を外す
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_refused_record_is_dropped_when_it_cannot_be_kept() {
        let addr = "192.0.2.23:41123";
        let refused = || b1111_outbound("b1253-moved", addr, false);
        let mut bound = refused();
        bound.bind_to_port = None;
        let mut unreadable = refused();
        unreadable.address = None;
        let mut subs = Subs::default();
        for next in [bound, unreadable] {
            handle(b1111_lds(&[refused()], &[]), &mut subs);
            assert_eq!(b1111_lookup(addr), Some(("b1253-moved".to_string(), 0)));
            let out = handle(b1111_lds(&[next], &[]), &mut subs);
            assert!(out[0].error_detail.is_some());
            assert_eq!(b1111_lookup(addr), None);
            assert_eq!(b1111_known("b1253-moved"), None);
        }
    }

    /// B-1253 の試験: 受け口の NACK の文と、前と同じかを比べる指紋
    fn b1253_nack(listeners: &[p::Listener], subs: &mut Subs) -> (String, u64) {
        let out = handle(b1111_lds(listeners, &[]), subs);
        let msg = out[0].error_detail.as_ref().expect("NACK").message.clone();
        let key = RAW.lock().unwrap_or_else(|e| e.into_inner()).last_nack[p::TYPE_LISTENER];
        (msg, key)
    }

    /// B-1253: 断る受け口の届く順が替わっても、NACK の文と指紋は同じ
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_nack_does_not_depend_on_the_order_of_listeners() {
        let a = b1111_outbound("b1253-order-a", "192.0.2.31:41131", false);
        let b = b1111_outbound("b1253-order-b", "192.0.2.32:41132", false);
        let mut subs = Subs::default();
        let ab = b1253_nack(&[a.clone(), b.clone()], &mut subs);
        let ba = b1253_nack(&[b, a], &mut subs);
        assert_eq!(ab, ba);
        handle(
            b1111_lds(&[], &["b1253-order-a", "b1253-order-b"]),
            &mut subs,
        );
    }

    /// B-1253: NACK の文が切れる先（9 件目の鎖）だけが替わっても、「前と同じ」にしない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_nack_change_beyond_the_cut_is_noticed() {
        let listener = |ninth: &str| {
            let mut l = b1111_outbound("b1253-cut", "192.0.2.33:41133", true);
            l.filter_chains = (0..9)
                .map(|i| p::FilterChain {
                    name: if i == 8 {
                        ninth.to_string()
                    } else {
                        format!("c{i}")
                    },
                    filters: vec![p::Filter {
                        name: "envoy.filters.network.b1253_unknown".into(),
                        typed_config: None,
                    }],
                    ..Default::default()
                })
                .collect();
            l
        };
        let mut subs = Subs::default();
        let first = b1253_nack(&[listener("ninth")], &mut subs);
        assert!(first.0.ends_with(" (and 1 more)"), "{}", first.0);
        assert_eq!(b1253_nack(&[listener("ninth")], &mut subs), first);
        let changed = b1253_nack(&[listener("other")], &mut subs);
        assert_eq!(changed.0, first.0);
        assert_ne!(changed.1, first.1);
        handle(b1111_lds(&[], &["b1253-cut"]), &mut subs);
    }

    /// B-1253: アドレスを読めない受け口の警告は、名前を替えても 1 つしか覚えない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_unreadable_address_warning_does_not_carry_names() {
        let mut subs = Subs::default();
        wire::take_told();
        for name in ["b1253-noaddr-a", "b1253-noaddr-b"] {
            let mut l = b1111_outbound(name, "192.0.2.34:41134", false);
            l.address = None;
            handle(b1111_lds(&[l], &[]), &mut subs);
        }
        let told: Vec<String> = wire::take_told()
            .into_iter()
            .filter(|l| l.contains("no readable socket address"))
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
    }

    /// B-1254: `dynamic_forward_proxy` のクラスタはクラスタの単位で断り、そこへのルートはクラスタが無いとして 503 に
    /// する（空の静的なクラスタにも、元の宛先への素通しにもしない）。ほかの拡張のクラスタの扱いは変えない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1254_dynamic_forward_proxy_cluster_is_rejected() {
        let cluster = |name: &str, kind: &str| p::Cluster {
            name: name.into(),
            lb_policy: 6,
            cluster_type: Some(p::CustomClusterType { name: kind.into() }),
            ..Default::default()
        };
        let dfp = cluster("b1254-dfp", "envoy.clusters.dynamic_forward_proxy");
        let other = cluster("b1254-other", "envoy.clusters.b1254_other");
        let mut subs = Subs::default();
        let out = handle(b1253_cds(&[dfp, other], &[]), &mut subs);
        let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
        assert!(
            nack.starts_with("cluster b1254-dfp: ") && !nack.contains("b1254-other"),
            "{nack}"
        );
        let slot = state()
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cluster_slot("b1254-dfp");
        let dst: SocketAddr = "192.0.2.24:443".parse().unwrap();
        assert!(matches!(
            crate::mesh::upstream::pick(&slot, Some(dst), None, &[]),
            Err(crate::mesh::httpcore::ResponseFlag::NoCluster)
        ));
        handle(b1253_cds(&[], &["b1254-dfp", "b1254-other"]), &mut subs);
    }

    /// 中を読まずに飛ばす `Any` の型（型 URL の `type.googleapis.com/` の後ろ）と、その理由（F-431）
    const IGNORED_ANY: &[(&str, &str)] = &[
        (
            "envoy.extensions.filters.http.cors.v3.Cors",
            "the policy comes with each route",
        ),
        (
            "envoy.extensions.filters.http.grpc_stats.v3.FilterConfig",
            "statistics only",
        ),
        (
            "envoy.extensions.filters.http.router.v3.Router",
            "veil is the router (suppress_envoy_headers is B-1034)",
        ),
        (
            "envoy.extensions.filters.http.set_filter_state.v3.Config",
            "veil has no filter state; RBAC on a key it does not know is refused",
        ),
        (
            "envoy.extensions.filters.listener.http_inspector.v3.HttpInspector",
            "veil detects the protocol itself",
        ),
        (
            "envoy.extensions.filters.listener.original_dst.v3.OriginalDst",
            "veil always reads the original destination",
        ),
        (
            "envoy.extensions.filters.listener.tls_inspector.v3.TlsInspector",
            "veil reads the ClientHello itself",
        ),
        (
            "envoy.extensions.transport_sockets.raw_buffer.v3.RawBuffer",
            "plain TCP, the default",
        ),
        (
            "istio.envoy.config.filter.http.alpn.v2alpha1.FilterConfig",
            "veil sets the ALPN of mesh connections itself",
        ),
        ("stats.PluginConfig", "veil emits the istio metrics itself"),
        (
            "envoy.extensions.network.dns_resolver.cares.v3.CaresDnsResolverConfig",
            "veil does its own DNS resolution",
        ),
        (
            "envoy.extensions.request_id.uuid.v3.UuidRequestIdConfig",
            "veil generates x-request-id itself",
        ),
        (
            "envoy.extensions.retry.host.previous_hosts.v3.PreviousHostsPredicate",
            "veil avoids the hosts it has already tried",
        ),
        (
            "envoy.tcp.metadataexchange.config.MetadataExchange",
            "veil does the istio metadata exchange itself",
        ),
        (
            "io.istio.http.peer_metadata.Config",
            "veil does the istio metadata exchange itself",
        ),
    ];

    /// veil が中を読む `Any` の型
    const DECODED_ANY: &[&str] = &[
        "envoy.config.cluster.v3.Cluster",
        "envoy.config.endpoint.v3.ClusterLoadAssignment",
        "envoy.config.listener.v3.Listener",
        "envoy.config.route.v3.RouteConfiguration",
        "envoy.extensions.access_loggers.file.v3.FileAccessLog",
        "envoy.extensions.filters.http.cors.v3.CorsPolicy",
        "envoy.extensions.filters.http.fault.v3.HTTPFault",
        "envoy.extensions.filters.http.jwt_authn.v3.JwtAuthentication",
        "envoy.extensions.filters.http.rbac.v3.RBAC",
        "envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager",
        "envoy.extensions.filters.network.rbac.v3.RBAC",
        "envoy.extensions.filters.network.tcp_proxy.v3.TcpProxy",
        "envoy.extensions.transport_sockets.internal_upstream.v3.InternalUpstreamTransport",
        "envoy.extensions.transport_sockets.tls.v3.DownstreamTlsContext",
        "envoy.extensions.transport_sockets.tls.v3.UpstreamTlsContext",
        "envoy.extensions.upstreams.http.v3.HttpProtocolOptions",
        "udpa.type.v1.TypedStruct",
    ];

    /// F-431: 控え（Istio 1.31.1）の 25 応答を適用する。全部が ACK のままで、警告する種類は、宣言した欄の一覧と
    /// 一致する（宣言の無い欄は番号で出るので、一覧に合わない）。中の `Any` は、読むか、飛ばす理由が書いてある
    #[test]
    #[serial_test::serial(trust_gen)]
    #[allow(clippy::disallowed_methods)] // 控えを読むだけの試験の同期 FS（データプレーンではない）
    fn f431_fixtures_ack_and_warn_only_declared_fields() {
        const URL: &[u8] = b"type.googleapis.com/";
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/istio/1.31.1");
        // `tests/` を含まない配布物では飛ばす（控えが在る事は `tests/mesh_istio_fixtures.rs` が固定する）
        if !dir.is_dir() {
            eprintln!("skipping: {} is not there", dir.display());
            return;
        }
        wire::take_told();
        let mut responses = 0;
        let mut unlisted = BTreeSet::new();
        for app in ["client", "whoami"] {
            let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join(app))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|x| x == "pb"))
                .collect();
            files.sort();
            let mut subs = Subs::default();
            for f in files {
                let raw = std::fs::read(&f).unwrap();
                // `Any.type_url` は 128 バイトより短いので、長さは直前の 1 バイト
                for i in 1..raw.len().saturating_sub(URL.len()) {
                    let len = usize::from(raw[i - 1]);
                    if raw[i..].starts_with(URL) && len > URL.len() {
                        let name = String::from_utf8_lossy(&raw[i + URL.len()..i + len]);
                        if !DECODED_ANY.contains(&&*name)
                            && !IGNORED_ANY.iter().any(|(n, _)| *n == name)
                        {
                            unlisted.insert(name.into_owned());
                        }
                    }
                }
                let resp = p::DeltaDiscoveryResponse::decode(&raw[..]).unwrap();
                let out = handle(resp, &mut subs);
                assert!(
                    out[0].error_detail.is_none(),
                    "{}: {:?}",
                    f.display(),
                    out[0].error_detail
                );
                responses += 1;
            }
        }
        assert_eq!(responses, 25);
        assert_eq!(unlisted, BTreeSet::new());
        let expected = [
            "AccessLogProto.filter (2)",
            "Cluster.common_lb_config (27)",
            "Cluster.dns_lookup_family (17)",
            "Cluster.ring_hash_lb_config (23)",
            "[mesh] tls_params.cipher_suites: ignoring names veil does not support: AES256-GCM-SHA384, AES128-GCM-SHA256",
            "FilterChain.transport_socket_connect_timeout (9)",
            "HttpConnectionManager.http2_protocol_options (9)",
            "Listener.access_log (22)",
            "Listener.continue_on_listener_filters_timeout (17)",
            "Listener.listener_filters_timeout (15)",
            "ListenerFilter.filter_disabled (4)",
            "RouteAction.max_grpc_timeout (23)",
            "RouteAction.max_stream_duration (36)",
        ];
        assert_eq!(
            wire::take_told(),
            expected.iter().map(|s| s.to_string()).collect()
        );
    }

    /// 控え（Istio 1.31.1）の残りの場面と、その応答の数。`client`・`whoami` は上の試験が見る
    const SCENES: [(&str, usize); 6] = [
        ("sidecar-client", 9),
        ("sidecar-server", 9),
        ("wasm-server", 10),
        ("gapi-gateway", 16),
        ("ingress-gateway", 13),
        ("waypoint", 10),
    ];

    /// 控えの 1 場面の応答（受けた順）。
    #[allow(clippy::disallowed_methods)] // 控えを読むだけの試験の同期 FS（データプレーンではない）
    fn scene_responses(scene: &str) -> Vec<p::DeltaDiscoveryResponse> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/istio/1.31.1")
            .join(scene);
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "pb"))
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|f| p::DeltaDiscoveryResponse::decode(&std::fs::read(&f).unwrap()[..]).unwrap())
            .collect()
    }

    /// `tests/` を含まない配布物では飛ばす（控えが在る事は `tests/mesh_istio_fixtures.rs` が固定する）
    fn scenes_are_there() -> bool {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/istio/1.31.1/waypoint");
        if !dir.is_dir() {
            eprintln!("skipping: {} is not there", dir.display());
        }
        dir.is_dir()
    }

    /// F-431: Gateway・waypoint・WasmPlugin などの場面の控えを適用する。NACK は、下に挙げた物だけ（ECDS の Wasm の
    /// モジュールは istio-agent が Pod の中に置くファイルで、ここには無い）。警告する種類は、宣言した欄の一覧と一致する
    #[test]
    #[serial_test::serial(trust_gen)]
    fn f431_scene_fixtures_ack_and_warn_only_declared_fields() {
        if !scenes_are_there() {
            return;
        }
        wire::take_told();
        let mut nacks = Vec::new();
        let mut told = BTreeSet::new();
        for (scene, count) in SCENES {
            let mut subs = Subs::default();
            let responses = scene_responses(scene);
            assert_eq!(responses.len(), count, "{scene}");
            for resp in responses {
                let ty = resp
                    .type_url
                    .rsplit('.')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                let out = handle(resp, &mut subs);
                if let Some(e) = &out[0].error_detail {
                    nacks.push(format!("{scene} {ty}: {}", e.message));
                }
            }
            told.extend(wire::take_told());
        }
        // パスの型紙（`{*}`）の規則の在る受け口は、その規則だけを閉じて当て、理由を NACK に載せる
        let (rules, nacks): (Vec<String>, Vec<String>) = nacks
            .into_iter()
            .partition(|n| n.starts_with("sidecar-server Listener: "));
        let rule = "policy \"ns[xds-policy]-policy[fortio-allow]-rule[0]\": \
                    Permission.uri_template (13): the rule never matches (ALLOW)";
        let why = format!(
            "sidecar-server Listener: listener main_internal: {rule}; listener virtualInbound: {rule}"
        );
        assert_eq!(rules, [why]);
        // ほかは ECDS の 1 件だけ。理由の後ろ（モジュールを読めない理由）は feature で違うので、頭を見る
        let head = "wasm-server TypedExtensionConfig: ECDS extensions.istio.io/trafficextension/\
                    xds-policy.basic-auth~istio-translated-wasmplugin: ";
        assert!(
            nacks.len() == 1 && nacks[0].starts_with(head),
            "NACKs: {nacks:#?}"
        );
        let expected: BTreeSet<String> = [
            "AccessLogProto.filter (2)",
            "Cluster.common_lb_config (27)",
            "Cluster.dns_lookup_family (17)",
            "Cluster.ring_hash_lb_config (23)",
            "Cluster.upstream_connection_options (30)",
            "[mesh] tls_params.cipher_suites: ignoring names veil does not support: AES256-GCM-SHA384, AES128-GCM-SHA256",
            "Cookie.ttl (2)",
            "CustomTag.value (6)",
            "FilterChain.transport_socket_connect_timeout (9)",
            "HcmHttpProtocolOptions.idle_timeout (1)",
            "HttpConnectionManager.http2_protocol_options (9)",
            "HttpConnectionManager.http_protocol_options (8)",
            "HttpConnectionManager.request_headers_timeout (41)",
            "HttpConnectionManager.request_timeout (28)",
            "Listener.access_log (22)",
            "Listener.continue_on_listener_filters_timeout (17)",
            "Listener.listener_filters_timeout (15)",
            "Listener.per_connection_buffer_limit_bytes (5)",
            "ListenerFilter.filter_disabled (4)",
            "RetryPolicy.retry_priority (4)",
            "RouteAction.max_grpc_timeout (23)",
            "RouteAction.max_stream_duration (36)",
            "SetCurrentClientCertDetails.cert (3)",
            "TunnelingConfig.headers_to_add (3)",
            "WasmPluginConfig.name (1)",
            "WdsWorkload.authorization_policies (16)",
            "WdsWorkload.hostname (21)",
            "WdsWorkload.native_tunnel (14)",
            "WdsWorkload.network_mode (25)",
            "WdsWorkload.node (9)",
            "WdsWorkload.services (22)",
            "WdsWorkload.status (17)",
            "WdsWorkload.tunnel_protocol (5)",
            "WdsWorkload.workload_type (12)",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(told, expected);
    }

    /// F-431: 読まない欄のうち、重さが「断る」の物は無い（断る側へ切り替えても、控えの資源は落ちない）。変換が閉じた所は、
    /// パスの型紙（`{*}`）の規則だけ
    #[test]
    #[serial_test::serial(trust_gen)]
    fn f431_fixtures_fields_that_would_be_refused() {
        if !scenes_are_there() {
            return;
        }
        fn walk<M: Message + Default + WireKnown>(
            value: &[u8],
            convert: impl FnOnce(&M),
        ) -> Unreads {
            let (m, mut found) = wire::decode_lossy::<M>(value).unwrap();
            let ((), inner) = wire::collect(|| convert(&m));
            found.absorb(inner);
            found
        }
        let mut refused = BTreeSet::new();
        let mut closed = BTreeSet::new();
        for scene in ["client", "whoami"]
            .into_iter()
            .chain(SCENES.iter().map(|(s, _)| *s))
        {
            let mut reg = crate::mesh::state::Registry::default();
            for resp in scene_responses(scene) {
                for r in &resp.resources {
                    let Some(any) = &r.resource else { continue };
                    let v = &any.value[..];
                    let found = match resp.type_url.as_str() {
                        p::TYPE_CLUSTER => walk::<p::Cluster>(v, |c| {
                            let _ = translate::cluster(c);
                        }),
                        p::TYPE_LISTENER => walk::<p::Listener>(v, |l| {
                            let _ = translate::listener(l, &mut reg);
                        }),
                        p::TYPE_ROUTE => walk::<p::RouteConfiguration>(v, |rc| {
                            let _ = translate::route_table(rc, &mut reg);
                        }),
                        p::TYPE_ENDPOINT => walk::<p::ClusterLoadAssignment>(v, |_| {}),
                        p::TYPE_ECDS => walk::<p::TypedExtensionConfig>(v, |tc| {
                            if let Some(any) = &tc.typed_config {
                                let _ = translate::ecds_filter(&tc.name, any);
                            }
                        }),
                        p::TYPE_WORKLOAD => walk::<p::WdsWorkload>(v, |_| {}),
                        other => panic!("{scene}: a resource type nothing here reads: {other}"),
                    };
                    assert_eq!(found.more_refused, 0, "{scene} {}", r.name);
                    for u in &found.refused {
                        refused.insert(format!("{scene}: {}", u.kind()));
                    }
                    assert!(found.to_close.is_empty() && found.more_to_close == 0);
                    closed.extend(found.closed.iter().map(|l| format!("{scene}: {l}")));
                }
            }
        }
        assert_eq!(refused, BTreeSet::new());
        assert!(
            closed.len() == 1
                && closed.iter().all(|l| {
                    l.starts_with("sidecar-server: policy \"")
                        && l.ends_with(
                            "\": Permission.uri_template (13): the rule never matches (ALLOW)",
                        )
                }),
            "{closed:#?}"
        );
    }

    /// F-431: 控え（Istio 1.31.1）の 8 場面で閉じる物の数: 断る受け口・閉じる鎖・クラスタ・ルート・表は 0、認可の規則は 1
    /// （同じ規則が、受信側の受け口と、HBONE の内部の受け口の両方に在る）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn f431_u4_3_fixture_scenes_close_one_rule() {
        if !scenes_are_there() {
            return;
        }
        let (mut rules, mut closed) = (BTreeSet::new(), BTreeSet::new());
        let mut seen = [0usize; 4];
        for scene in ["client", "whoami"]
            .into_iter()
            .chain(SCENES.iter().map(|(s, _)| *s))
        {
            let mut subs = Subs::default();
            for resp in scene_responses(scene) {
                let names: Vec<String> = resp.resources.iter().map(|r| r.name.clone()).collect();
                let ty = resp.type_url.clone();
                handle(resp, &mut subs);
                let raw = RAW.lock().unwrap_or_else(|e| e.into_inner());
                for name in &names {
                    match ty.as_str() {
                        p::TYPE_CLUSTER => {
                            seen[0] += 1;
                            assert_eq!(raw.cluster_errors.get(name), None, "{scene} {name}");
                            assert!(raw.clusters.contains_key(name), "{scene} {name}");
                        }
                        p::TYPE_LISTENER => {
                            seen[1] += 1;
                            assert_eq!(raw.listener_errors.get(name), None, "{scene} {name}");
                            let l = &subs.listeners[name];
                            for c in l.chains.iter().chain(&l.default_chain) {
                                seen[2] += 1;
                                assert!(!is_closed(c), "{scene} {name}");
                            }
                            if let Some(why) = raw.closed_listeners.get(name) {
                                assert_eq!(why.matches("the rule ").count(), 1, "{why}");
                                rules.insert(format!("{scene} {why}"));
                                closed.insert(name.clone());
                            }
                        }
                        p::TYPE_ROUTE => {
                            seen[3] += 1;
                            assert_eq!(raw.route_errors.get(name), None, "{scene} {name}");
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
        assert_eq!(rules.len(), 1, "{rules:#?}");
        assert_eq!(
            closed.iter().map(String::as_str).collect::<Vec<_>>(),
            ["main_internal", "virtualInbound"]
        );
    }

    /// ECDS の RBAC の新しい版に読めない規則が在れば、受け口の認可と同じに、その葉だけを閉じた版を当て、NACK に理由を載せる
    #[test]
    #[serial_test::serial(trust_gen)]
    fn f431_u4_3_ecds_rbac_closes_the_unreadable_rule() {
        use crate::mesh::route_condition_tests::{cat, f, n};
        let name = "u4-1b-ecds-rbac";
        // `any: true` の principal と、permission `leaf` のポリシー 1 つ（ALLOW）
        let ecds = |version: &str, leaf: Vec<u8>| {
            let policy = cat(&[f(1, leaf), f(2, n(3, 1))]);
            let rules = f(2, cat(&[f(1, "p"), f(2, policy)]));
            let config = p::TypedExtensionConfig {
                name: name.into(),
                typed_config: Some(p::Any {
                    type_url: "type.googleapis.com/envoy.extensions.filters.http.rbac.v3.RBAC"
                        .into(),
                    value: f(1, rules),
                }),
            };
            p::DeltaDiscoveryResponse {
                resources: vec![p::Resource {
                    name: name.into(),
                    version: version.into(),
                    resource: Some(p::Any {
                        type_url: p::TYPE_ECDS.into(),
                        value: config.encode_to_vec(),
                    }),
                }],
                type_url: p::TYPE_ECDS.into(),
                nonce: version.into(),
                ..Default::default()
            }
        };
        let mut subs = Subs::default();
        let slot = state()
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ecds_slot(name);

        let out = handle(ecds("1", n(3, 1)), &mut subs);
        assert_eq!(out[0].error_detail, None);
        // `url_path` の作れない正規表現・型に無い枝・読む枝の中の宣言の無い番号
        for (version, leaf, what) in [
            ("2", f(10, f(1, f(5, f(2, "(")))), "invalid regex"),
            ("3", f(99, "x"), "Permission.99"),
            (
                "4",
                f(4, cat(&[f(1, "h"), n(7, 1), f(99, "x")])),
                "HeaderMatcher.99",
            ),
        ] {
            let before = slot.filter.load_full().expect("applied");
            let out = handle(ecds(version, leaf), &mut subs);
            let why = &out[0].error_detail.as_ref().expect("NACK").message;
            assert!(
                why.contains(what) && why.contains("the rule never matches (ALLOW)"),
                "{why}"
            );
            let next = slot.filter.load_full().expect("applied");
            assert!(!Arc::ptr_eq(&before, &next), "{what}: not replaced");
            let HttpFilterCfg::Rbac(r) = &*next else {
                panic!("not an RBAC filter")
            };
            let permissions = &r.policies[0].1.permissions;
            assert!(
                matches!(&permissions[..], [RbacPermission::Not(a)] if matches!(**a, RbacPermission::Any)),
                "{what}: {permissions:?}"
            );
        }
    }

    // B-1175: 準備の門。受け口は実物の道（バイト列 → `apply_listeners`）で当てる

    fn b1175_chain(filter: p::Filter, dst_port: Option<u32>) -> p::FilterChain {
        p::FilterChain {
            name: "c".into(),
            filter_chain_match: dst_port.map(|value| p::FilterChainMatch {
                destination_port: Some(p::UInt32Value { value }),
                ..Default::default()
            }),
            filters: vec![filter],
            ..Default::default()
        }
    }

    fn b1175_good() -> p::FilterChain {
        b1175_chain(b1111_tcp_proxy("b1175-c"), None)
    }

    /// 知らないフィルタの鎖（閉じて当てる）
    fn b1175_closed() -> p::FilterChain {
        let unknown = p::Filter {
            name: "envoy.filters.network.b1175_unknown".into(),
            typed_config: None,
        };
        b1175_chain(unknown, Some(1))
    }

    /// ポートを開く受け口（`inbound` なら受信側。サイドカーの `virtualInbound` の形）
    fn b1175_bound(name: &str, inbound: bool, chains: Vec<p::FilterChain>) -> p::Listener {
        p::Listener {
            name: name.into(),
            address: Some(b1111_address("0.0.0.0:41175".parse().unwrap())),
            traffic_direction: if inbound { 1 } else { 2 },
            filter_chains: chains,
            ..Default::default()
        }
    }

    /// 受け口ごと断られる形（鎖の一致の条件を読めない）
    fn b1175_refused(name: &str) -> p::Listener {
        let mut chain = b1175_good();
        chain.filter_chain_match = Some(p::FilterChainMatch {
            transport_protocol: "b1175-unknown".into(),
            ..Default::default()
        });
        b1175_bound(name, true, vec![chain])
    }

    /// 名前は読めるが、中身を復号できない資源
    fn b1175_undecodable(name: &str) -> p::DeltaDiscoveryResponse {
        let mut resp = b1111_lds(&[b1175_bound(name, true, vec![b1175_good()])], &[]);
        resp.resources[0].resource.as_mut().unwrap().type_url = p::TYPE_CLUSTER.into();
        resp
    }

    fn b1175_success() -> u64 {
        state().lds_success.load(Ordering::Relaxed)
    }

    /// 応答を当てて、成功と数えたか（`update_success` が進んだか）を返す
    fn b1175_apply(resp: p::DeltaDiscoveryResponse, subs: &mut Subs) -> bool {
        let before = b1175_success();
        handle(resp, subs);
        b1175_success() > before
    }

    fn b1175_waiting(subs: &Subs) -> Vec<String> {
        subs.gate.unmet.iter().cloned().collect()
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_all_accepted_is_ready() {
        let mut subs = Subs::default();
        let listeners = [
            b1175_bound("b1175-in", true, vec![b1175_good()]),
            b1175_bound("b1175-out", false, vec![b1175_good()]),
        ];
        assert!(b1175_apply(b1111_lds(&listeners, &[]), &mut subs));
        assert!(subs.gate.ready);
        assert!(state().lds_ready.load(Ordering::Relaxed));
        let stats = crate::mesh::stats::envoy_stats_text(Some("lds.update_success"));
        let value = format!("listener_manager.lds.update_success: {}", b1175_success());
        assert!(stats.contains(&value), "{stats}");
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_all_rejected_waits() {
        let mut subs = Subs::default();
        let listeners = [b1175_refused("b1175-in"), b1175_refused("b1175-other")];
        assert!(!b1175_apply(b1111_lds(&listeners, &[]), &mut subs));
        assert!(!subs.gate.ready);
        assert_eq!(b1175_waiting(&subs), ["b1175-in", "b1175-other"]);
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_rejected_inbound_waits() {
        let mut subs = Subs::default();
        let out = b1175_bound("b1175-out", false, vec![b1175_good()]);
        let listeners = [b1175_refused("b1175-in"), out];
        assert!(!b1175_apply(b1111_lds(&listeners, &[]), &mut subs));
        assert!(!subs.gate.ready);
        assert_eq!(b1175_waiting(&subs), ["b1175-in"]);
        // 次の応答でも、直るまで成功と数えない
        assert!(!b1175_apply(b1111_lds(&[], &[]), &mut subs));
        let fixed = b1175_bound("b1175-in", true, vec![b1175_good()]);
        assert!(b1175_apply(b1111_lds(&[fixed], &[]), &mut subs));
        assert!(subs.gate.ready);
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_undecodable_listener_waits() {
        let mut subs = Subs::default();
        assert!(!b1175_apply(b1175_undecodable("b1175-in"), &mut subs));
        assert!(!subs.gate.ready);
        assert_eq!(b1175_waiting(&subs), ["b1175-in"]);
        let fixed = b1175_bound("b1175-in", true, vec![b1175_good()]);
        assert!(b1175_apply(b1111_lds(&[fixed], &[]), &mut subs));
        assert!(subs.gate.ready);
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_closed_chain_of_the_sidecar_inbound_waits() {
        let mut subs = Subs::default();
        let closed = b1175_bound("b1175-in", true, vec![b1175_good(), b1175_closed()]);
        assert!(!b1175_apply(b1111_lds(&[closed], &[]), &mut subs));
        assert!(!subs.gate.ready);
        // 閉じた鎖の無い版が来れば待たない
        let fixed = b1175_bound("b1175-in", true, vec![b1175_good()]);
        assert!(b1175_apply(b1111_lds(&[fixed], &[]), &mut subs));
        assert!(subs.gate.ready);
    }

    /// 役割はノードの id の先頭で決まる。受け口が 1 つなら、ゲートウェイ・waypoint は鎖が全部閉じた時だけ待つ。
    /// サイドカーは送信側の閉じた鎖を待たない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_closed_chains_wait_by_role() {
        let id = |t: &str| Role::from_node_id(&format!("{t}~10.0.0.1~a.ns~ns.svc.cluster.local"));
        assert_eq!(id("sidecar"), Role::Sidecar);
        assert_eq!(id("router"), Role::Gateway);
        assert_eq!(id("agentgateway"), Role::Gateway);
        assert_eq!(id("waypoint"), Role::Waypoint);
        assert_eq!(id("unknown"), Role::Sidecar);
        assert_eq!(Role::from_node_id(""), Role::Sidecar);
        let some = vec![b1175_good(), b1175_closed()];
        let all = vec![b1175_closed()];
        for node in ["router", "agentgateway", "waypoint"] {
            for (chains, waits) in [(&some, false), (&all, true)] {
                for inbound in [true, false] {
                    let mut subs = Subs::default();
                    subs.gate.role = id(node);
                    let l = b1175_bound("b1175-gw", inbound, chains.clone());
                    let counted = b1175_apply(b1111_lds(&[l], &[]), &mut subs);
                    assert_eq!(counted, !waits, "{node} inbound={inbound} {waits}");
                    assert_eq!(subs.gate.ready, !waits, "{node} inbound={inbound}");
                }
            }
        }
        for chains in [some, all] {
            let mut subs = Subs::default();
            let l = b1175_bound("b1175-out", false, chains);
            assert!(b1175_apply(b1111_lds(&[l], &[]), &mut subs));
        }
    }

    /// 応答に、名前も中身も読めない資源を足す
    fn b1175_with_nameless(mut resp: p::DeltaDiscoveryResponse) -> p::DeltaDiscoveryResponse {
        resp.resources.append(&mut b1175_undecodable("").resources);
        resp
    }

    /// 応答を新しい購読に当てて（成功と数えたか, ready, NACK を返したか）を返し、名前を削除して片付ける
    fn b1175_once(role: Role, resp: p::DeltaDiscoveryResponse) -> (bool, bool, bool) {
        let mut subs = Subs::default();
        subs.gate.role = role;
        let names: Vec<String> = resp.resources.iter().map(|r| r.name.clone()).collect();
        let before = b1175_success();
        let out = handle(resp, &mut subs);
        let counted = b1175_success() > before;
        let nack = out[0].error_detail.is_some();
        let ready = subs.gate.ready;
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        handle(b1111_lds(&[], &names), &mut subs);
        (counted, ready, nack)
    }

    /// 共有のゲートウェイは、使える受け口が 1 つでも在れば、ほかの閉じた・断った受け口を待たない（NACK は返す）。
    /// waypoint とサイドカーは待つ
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_gateway_with_a_serving_listener_is_ready() {
        let good = || b1175_bound("b1175-gw-good", true, vec![b1175_good()]);
        let closed = || b1175_bound("b1175-gw-closed", true, vec![b1175_closed()]);
        let refused = || b1175_refused("b1175-gw-refused");
        let others = || {
            [
                ("closed", b1111_lds(&[closed(), good()], &[])),
                ("refused", b1111_lds(&[refused(), good()], &[])),
                ("nameless", b1175_with_nameless(b1111_lds(&[good()], &[]))),
            ]
        };
        for (what, resp) in others() {
            let got = b1175_once(Role::Gateway, resp);
            assert_eq!(got, (true, true, true), "gateway {what}");
        }
        for role in [Role::Waypoint, Role::Sidecar] {
            for (what, resp) in others() {
                let got = b1175_once(role, resp);
                assert_eq!(got, (false, false, true), "{role:?} {what}");
            }
        }
        let empty = b1175_once(Role::Gateway, b1111_lds(&[], &[]));
        assert_eq!(empty, (true, true, false), "empty");
    }

    /// ゲートウェイでも、使える受け口が 1 つも無い間は待つ。ポートを開かない受け口は、使える受け口に数えない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_gateway_without_a_serving_listener_waits() {
        let closed = |name: &str| b1175_bound(name, false, vec![b1175_closed()]);
        let two_closed = [closed("b1175-none-a"), closed("b1175-none-b")];
        let all_refused = [b1175_refused("b1175-none-a"), b1175_refused("b1175-none-b")];
        // 鎖は開いているが、ポートを開かない
        let mut unbound = b1111_outbound("b1175-none-svc", "192.0.2.77:41178", true);
        unbound.filter_chains = vec![b1175_good()];
        let unbound_only = [closed("b1175-none-a"), unbound];
        for (what, listeners) in [
            ("closed", two_closed.clone()),
            ("refused", all_refused),
            ("unbound", unbound_only),
        ] {
            let got = b1175_once(Role::Gateway, b1111_lds(&listeners, &[]));
            assert_eq!(got, (false, false, true), "{what}");
        }
        // 片方が使える版になれば ready。閉じたままの受け口の理由は出続ける
        let mut subs = Subs::default();
        subs.gate.role = Role::Gateway;
        assert!(!b1175_apply(b1111_lds(&two_closed, &[]), &mut subs));
        assert!(!subs.gate.ready);
        let fixed = b1175_bound("b1175-none-a", false, vec![b1175_good()]);
        assert!(b1175_apply(b1111_lds(&[fixed], &[]), &mut subs));
        assert!(subs.gate.ready);
        let dump: serde_json::Value =
            serde_json::from_str(&super::super::dump::config_dump("")).unwrap();
        let listeners = dump["configs"][2]["dynamic_listeners"].as_array().unwrap();
        let entry = listeners
            .iter()
            .find(|e| e["name"] == "b1175-none-b")
            .expect("closed listener");
        assert!(entry["error_state"]["details"].is_string(), "{entry}");
        // 閉じた受け口を出し直されても、NACK を返し、成功と数える
        let before = b1175_success();
        let out = handle(b1111_lds(&[closed("b1175-none-b")], &[]), &mut subs);
        assert!(out[0].error_detail.is_some(), "no NACK");
        assert!(b1175_success() > before);
        handle(b1111_lds(&[], &["b1175-none-a", "b1175-none-b"]), &mut subs);
    }

    /// 認可の規則・ルートだけが閉じた受け口は「受け入れた」（NACK は返す）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_closed_route_only_is_ready() {
        let hcm = p::HttpConnectionManager {
            route_specifier: Some(p::hcm::RouteSpecifier::RouteConfig(p::RouteConfiguration {
                name: "inline".into(),
                virtual_hosts: vec![b1218_vhost(
                    "svc",
                    "*",
                    vec![b1218_route("bad", "/", Some(b1218_add("x-a", "\n")), "bad")],
                )],
                ..Default::default()
            })),
            ..Default::default()
        };
        let filter = p::Filter {
            name: "envoy.filters.network.http_connection_manager".into(),
            typed_config: Some(p::Any {
                type_url: p::T_HCM.into(),
                value: hcm.encode_to_vec(),
            }),
        };
        let l = b1175_bound("b1175-in", true, vec![b1175_chain(filter, None)]);
        let mut subs = Subs::default();
        let before = b1175_success();
        let out = handle(b1111_lds(&[l], &[]), &mut subs);
        assert!(out[0].error_detail.is_some(), "not closed");
        assert!(b1175_success() > before);
        assert!(subs.gate.ready);
        handle(b1111_lds(&[], &["b1175-in"]), &mut subs);
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_rejected_unbound_outbound_is_ready() {
        let mut subs = Subs::default();
        let listeners = [
            b1175_bound("b1175-in", true, vec![b1175_good()]),
            b1111_outbound("b1175-svc", "192.0.2.75:41176", false),
        ];
        assert!(b1175_apply(b1111_lds(&listeners, &[]), &mut subs));
        assert!(subs.gate.ready);
        assert_eq!(b1175_waiting(&subs), Vec::<String>::new());
        handle(b1111_lds(&[], &["b1175-in", "b1175-svc"]), &mut subs);
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_removed_name_stops_waiting() {
        let mut subs = Subs::default();
        let l = b1175_refused("b1175-gone");
        assert!(!b1175_apply(b1111_lds(&[l], &[]), &mut subs));
        assert!(b1175_apply(b1111_lds(&[], &["b1175-gone"]), &mut subs));
        assert!(subs.gate.ready);
    }

    /// 切断の間にサーバの側で消えた名前が返るように、張り直しで待っている名前を版を空で伝える
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_reconnect_tells_the_waiting_names() {
        let mut subs = Subs::default();
        let listeners = [
            b1175_refused("b1175-re-refused"),
            b1175_bound("b1175-re-closed", true, vec![b1175_closed()]),
        ];
        handle(b1111_lds(&listeners, &[]), &mut subs);
        handle(b1175_undecodable("b1175-re-undecodable"), &mut subs);
        let tell = || {
            let raw = RAW.lock().unwrap_or_else(|e| e.into_inner());
            reconnect_versions(&raw, p::TYPE_LISTENER)
        };
        let names = [
            "b1175-re-refused",
            "b1175-re-closed",
            "b1175-re-undecodable",
        ];
        for name in names {
            assert_eq!(tell().get(name), Some(&String::new()), "{name}");
        }
        assert!(!subs.gate.ready);
        // サーバは、知らない名前を削除として返す
        assert!(b1175_apply(b1111_lds(&[], &names), &mut subs));
        assert!(subs.gate.ready);
        for name in names {
            assert_eq!(tell().get(name), None, "{name}");
        }
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_no_inbound_listener_is_ready() {
        let mut subs = Subs::default();
        let out = b1175_bound("b1175-out", false, vec![b1175_good()]);
        assert!(b1175_apply(b1111_lds(&[out], &[]), &mut subs));
        assert!(subs.gate.ready);
    }

    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_nameless_resource_waits_until_a_clean_response() {
        let mut subs = Subs::default();
        assert!(!b1175_apply(b1175_undecodable(""), &mut subs));
        assert!(subs.gate.unmet.is_empty());
        assert!(!subs.gate.ready);
        // 断る物の在る応答では外れない
        let refused = b1111_outbound("b1175-nameless", "192.0.2.76:41177", false);
        assert!(!b1175_apply(b1111_lds(&[refused], &[]), &mut subs));
        assert!(b1175_apply(b1111_lds(&[], &["b1175-nameless"]), &mut subs));
        assert!(subs.gate.ready);
    }

    /// 一度 ready になったら、後の更新の拒否・閉じでは戻らない（その応答は成功と数えない）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_ready_does_not_go_back() {
        let mut subs = Subs::default();
        let good = b1175_bound("b1175-in", true, vec![b1175_good()]);
        assert!(b1175_apply(b1111_lds(&[good], &[]), &mut subs));
        let closed = b1175_bound("b1175-in", true, vec![b1175_closed()]);
        let new = b1175_refused("b1175-new");
        assert!(!b1175_apply(b1111_lds(&[closed, new], &[]), &mut subs));
        assert!(subs.gate.ready);
        assert!(state().lds_ready.load(Ordering::Relaxed));
        handle(b1111_lds(&[], &["b1175-in", "b1175-new"]), &mut subs);
    }

    /// 控え（Istio 1.31.1）の 8 場面は、どれも待つ物が残らない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_fixture_scenes_are_ready() {
        if !scenes_are_there() {
            return;
        }
        for scene in ["client", "whoami"]
            .into_iter()
            .chain(SCENES.iter().map(|(s, _)| *s))
        {
            let mut subs = Subs::default();
            if scene.ends_with("gateway") {
                subs.gate.role = Role::Gateway;
            } else if scene == "waypoint" {
                subs.gate.role = Role::Waypoint;
            }
            for resp in scene_responses(scene) {
                handle(resp, &mut subs);
            }
            assert_eq!(b1175_waiting(&subs), Vec::<String>::new(), "{scene}");
            assert!(subs.gate.ready, "{scene}");
        }
    }

    /// `/config_dump` は、断っている受け口・クラスタ・ルートの最後の拒否の文を持つ。受け入れと削除で消え、数は断って
    /// いる資源の数まで。文は 1 行で長さに上限がある
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1175_config_dump_keeps_the_last_rejection_per_resource() {
        let dump = || -> serde_json::Value {
            serde_json::from_str(&super::super::dump::config_dump("")).unwrap()
        };
        let details = |kind: usize, list: &str, name: &str| -> Option<String> {
            dump()["configs"][kind][list]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| {
                    [
                        &e["name"],
                        &e["cluster"]["name"],
                        &e["route_config"]["name"],
                    ]
                    .iter()
                    .any(|n| *n == name)
                })
                .and_then(|e| e["error_state"]["details"].as_str().map(String::from))
        };
        let long = "x".repeat(2 * crate::config::MAX_LOAD_ERROR_BYTES);
        let listener = format!("b1175-dump\n{long}");
        let mut subs = Subs::default();
        for _ in 0..3 {
            handle(b1111_lds(&[b1175_refused(&listener)], &[]), &mut subs);
        }
        let text = details(2, "dynamic_listeners", &listener).expect("listener");
        assert!(!text.contains('\n'), "{text}");
        assert!(text.len() <= crate::config::MAX_LOAD_ERROR_BYTES + 8);
        let count = |map: fn(&RawResources) -> &BTreeMap<String, String>| {
            let raw = RAW.lock().unwrap_or_else(|e| e.into_inner());
            map(&raw)
                .keys()
                .filter(|k| k.starts_with("b1175-dump"))
                .count()
        };
        assert_eq!(count(|r| &r.listener_errors), 1);

        let dfp = p::Cluster {
            name: "b1175-dump-cluster".into(),
            lb_policy: 6,
            cluster_type: Some(p::CustomClusterType {
                name: "envoy.clusters.dynamic_forward_proxy".into(),
            }),
            ..Default::default()
        };
        handle(b1253_cds(&[dfp], &[]), &mut subs);
        let text = details(1, "dynamic_warming_clusters", "b1175-dump-cluster");
        assert!(text.is_some(), "{}", dump()["configs"][1]);

        let mut table = b1218_rds(p::RouteConfiguration {
            name: "b1175-dump-route".into(),
            ..Default::default()
        });
        table.resources[0].resource.as_mut().unwrap().type_url = p::TYPE_CLUSTER.into();
        handle(table, &mut subs);
        assert!(details(3, "dynamic_route_configs", "b1175-dump-route").is_some());

        // 受け入れと削除で消える
        let fixed = b1175_bound(&listener, true, vec![b1175_good()]);
        handle(b1111_lds(&[fixed], &[]), &mut subs);
        assert_eq!(details(2, "dynamic_listeners", &listener), None);
        handle(b1111_lds(&[], &[&listener]), &mut subs);
        handle(b1253_cds(&[], &["b1175-dump-cluster"]), &mut subs);
        let mut removed = b1218_rds(p::RouteConfiguration::default());
        removed.resources.clear();
        removed.removed_resources = vec!["b1175-dump-route".into()];
        handle(removed, &mut subs);
        assert_eq!(count(|r| &r.listener_errors), 0);
        assert_eq!(count(|r| &r.cluster_errors), 0);
        assert_eq!(count(|r| &r.route_errors), 0);
    }

    /// B-1274: ADS で中身の無い秘密が来たら NACK を返す
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1274_empty_ads_secret_is_nacked() {
        let sec = p::Secret {
            name: "kubernetes://b1274-empty".into(),
            ..Default::default()
        };
        let resp = p::DeltaDiscoveryResponse {
            resources: vec![p::Resource {
                name: sec.name.clone(),
                version: "1".into(),
                resource: Some(p::Any {
                    type_url: p::TYPE_SECRET.into(),
                    value: sec.encode_to_vec(),
                }),
            }],
            type_url: p::TYPE_SECRET.into(),
            ..Default::default()
        };
        let out = handle(resp, &mut Subs::default());
        let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
        assert!(nack.contains("neither tls_certificate"), "{nack}");
    }

    /// B-1027: 当てた版の在る受け口へ、守れない `tls_params`（`compliance_policies`）の更新が届いたら、前の版を残さず、
    /// その鎖を閉じた版を当てる
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1027_ads_listener_update_with_unenforceable_params_closes_the_chain() {
        use crate::mesh::route_condition_tests::{f, n};
        // 下流の TLS の鎖 1 本の受け口。`common_tls_context`（1）の `tls_params`（1）と SDS の証明書（6）
        let listener = |name: &str, port: u16, params: &[u8]| {
            let common = [f(1, params), f(6, f(1, "b1027-ads-cert"))].concat();
            let mut l = b1111_outbound(name, &format!("192.0.2.31:{port}"), true);
            let chain = &mut l.filter_chains[0];
            chain.filters = vec![b1111_tcp_proxy("b1027-ads-up")];
            chain.transport_socket = Some(p::TransportSocket {
                name: "envoy.transport_sockets.tls".into(),
                typed_config: Some(p::Any {
                    type_url: p::T_DOWNSTREAM_TLS.into(),
                    value: f(1, common),
                }),
            });
            l
        };
        let cases = [
            (
                "b1027-ads-lds-compliance",
                41131,
                f(6, [0u8]),
                "compliance_policies",
            ),
            // 範囲の外の版の値（`TlsProtocol` は 0〜4）
            (
                "b1027-ads-lds-minimum",
                41132,
                n(1, 5),
                "tls_minimum_protocol_version 5",
            ),
            (
                "b1027-ads-lds-maximum",
                41133,
                n(2, 5),
                "tls_maximum_protocol_version 5",
            ),
        ];
        for (name, port, bad, why) in cases {
            let mut subs = Subs::default();
            // 当てる版（最小 TLS 1.3）
            let out = handle(b1111_lds(&[listener(name, port, &n(1, 4))], &[]), &mut subs);
            assert!(out[0].error_detail.is_none(), "{:?}", out[0].error_detail);
            let chain = &subs.listeners[name].chains[0];
            assert!(!matches!(chain.action, ChainAction::Close) && chain.tls.is_some());

            let out = handle(b1111_lds(&[listener(name, port, &bad)], &[]), &mut subs);
            let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
            assert!(nack.contains(why) && !nack.contains(KEPT), "{nack}");
            let chain = &subs.listeners[name].chains[0];
            assert!(
                matches!(chain.action, ChainAction::Close) && chain.tls.is_none(),
                "the previous version was kept: {nack}"
            );
            handle(b1111_lds(&[], &[name]), &mut subs);
        }
    }

    /// B-1027: 当てた版の在るクラスタへ、守れない `tls_params` の更新が届いたら、前の版を外す（503。弱い前の版で
    /// 中継を続けない）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1027_ads_cluster_update_with_unenforceable_params_drops_the_previous_version() {
        use crate::mesh::route_condition_tests::{f, n};
        let ca = root("b1027-ads-cds-ca");
        // 同じクラスタの CDS に、`common_tls_context`（1）の `tls_params`（1）を足した物（prost は前の物へ混ぜる）
        let with_params = |cluster: &str, params: &[u8]| {
            let mut resp = cds(cluster, &ca.pem, "");
            let any = resp.resources[0].resource.as_mut().unwrap();
            let mut c = p::Cluster::decode(&any.value[..]).unwrap();
            let ts = c.transport_socket.as_mut().unwrap();
            let tls = ts.typed_config.as_mut().unwrap();
            tls.value.extend(f(1, f(1, params)));
            any.value = c.encode_to_vec();
            resp
        };
        let applied = |cluster: &str| {
            let reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.clusters
                .get(cluster)
                .is_some_and(|s| s.cfg.load().is_some())
        };
        let cases = [
            (
                "b1027-ads-cds-compliance",
                f(6, [0u8]),
                "compliance_policies",
            ),
            // 範囲の外の版の値（`TlsProtocol` は 0〜4）
            (
                "b1027-ads-cds-minimum",
                n(1, 5),
                "tls_minimum_protocol_version 5",
            ),
            (
                "b1027-ads-cds-maximum",
                n(2, 5),
                "tls_maximum_protocol_version 5",
            ),
        ];
        for (name, bad, why) in cases {
            let mut subs = Subs::default();
            let out = handle(with_params(name, &n(1, 4)), &mut subs);
            assert!(out[0].error_detail.is_none(), "{:?}", out[0].error_detail);
            assert!(applied(name));

            let out = handle(with_params(name, &bad), &mut subs);
            let nack = out[0].error_detail.as_ref().expect("NACK").message.clone();
            assert!(nack.contains(why) && !nack.contains(KEPT), "{nack}");
            assert!(!applied(name), "the previous version was kept: {nack}");
            handle(b1253_cds(&[], &[name]), &mut subs);
        }
    }
}

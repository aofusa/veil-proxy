//! HTTP/1.1・HTTP/2 で共有する L7 の処理（F-219・F-220・F-221）。
//!
//! - ルートの選択（仮想ホスト → ルート → クラスタ。重み付きの分割・ハッシュ）
//! - 認可（RBAC）・フォルト注入・CORS
//! - Envoy と同じ要求・応答ヘッダの書き換え（`x-request-id`・`x-forwarded-proto`・XFCC・
//!   peer metadata・ルートのヘッダ操作・`server`・`x-envoy-upstream-service-time`）

use super::httpcore::{self, ResponseFlag};
use super::jwt::same_variable;
use super::model::*;
use super::stats::{Proto, Reporter, ReqLabels};
use bytes::{BufMut, Bytes, BytesMut};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// 接続ごとの文脈（接続の確立時に 1 回作る）。
pub struct ConnCtx {
    pub hcm: Arc<HttpCm>,
    pub direction: Direction,
    /// 元の宛先（ORIGINAL_DST のクラスタ・RBAC の宛先）
    pub orig_dst: Option<SocketAddr>,
    pub peer: SocketAddr,
    /// 要求が TLS の接続で届いたか（veil が終端したもの。HBONE の中身は外側の接続。クライアントの申告は含まない）
    pub tls: bool,
    /// 相手の ID（URI SAN）
    pub peer_principal: Option<Arc<str>>,
    /// 相手の証明書の SHA-256（XFCC の Hash）
    pub peer_cert_hash: Option<Arc<str>>,
    pub peer_dns: Vec<String>,
    pub sni: Option<String>,
    /// LDS の更新でフィルタチェーンを選び直すための接続の属性（LDS で変わらない物 = 静的なリスナーと Linkerd は `None`）
    pub relookup: Option<Arc<Relookup>>,
    /// この文脈を作ったときのリスナーの表の版
    pub table_version: u64,
    /// Istio の標準メトリクスを数えるか（フィルタチェーンに `istio.stats` がある。管理用のリスナー 15090・15021 は数えない）
    pub stats: bool,
}

/// 接続を受けた受け口（表が替わった後に、同じ受け口を引き直す鍵）。
pub enum AcceptedOn {
    /// 自分でポートを開く受け口のアドレス
    Bound(SocketAddr),
    /// 内部リスナー（名前で引き直す。HBONE の CONNECT の中身・内部アドレスのエンドポイント）
    Internal(Arc<MeshListener>),
}

/// 接続のフィルタチェーンを選び直すのに要る属性。
pub struct Relookup {
    pub listener: AcceptedOn,
    pub dst: SocketAddr,
    pub transport: TransportProto,
    pub alpn: Vec<String>,
    /// 接続を受けた時のフィルタチェーン（その TLS の条件でハンドシェイクを検証した）
    pub chain: Arc<FilterChain>,
    /// `chain` の TLS で相手が出した証明書（DER）。外側の接続から引き継いだ ID は含まない
    pub client_cert: Option<Vec<u8>>,
}

impl Relookup {
    /// この接続を、選び直したチェーン `now` へ今つないでも、TLS の条件で受け入れるか。サーバ証明書・ALPN だけの違いと、同じ
    /// 中身の届き直しでは断らない。
    // B-1286: 以前は、クライアント証明書を求める形へ替わった後も、証明書を出していない接続が要求を続けられた
    fn admitted_by(&self, now: &FilterChain) -> bool {
        let (then, now) = match (&self.chain.tls, &now.tls) {
            (None, None) => return true,
            (Some(then), Some(now)) => (then, now),
            _ => return false,
        };
        if Arc::ptr_eq(then, now) {
            return true;
        }
        let Some(cert) = &self.client_cert else {
            return !now.require_client_cert;
        };
        // 信頼の根は名前で見る（インラインの物は中身の印が名前に入る）。証明書の連鎖は持っていないので、別の根では確かめ
        // 直せない
        then.validation_name == now.validation_name
            && (now.san_matchers.is_empty()
                || super::identity::san_matches(
                    &super::identity::parse_sans(cert),
                    &now.san_matchers,
                ))
    }
}

/// [`ConnCtx::closed`] の印（`table_version` に入れる。表の版は 1 ずつ増えるので、この値に届かない）
const CLOSED: u64 = u64::MAX;

impl ConnCtx {
    /// リスナーの表が更新されていれば、同じ接続の属性でフィルタチェーンを選び直した文脈を返す
    /// （Envoy は LDS の更新で古いリスナーの接続を排出する。veil は次の要求から新しい設定を使う）。
    /// HTTP でなくなった・リスナーが消えた・新しい TLS の条件がこの接続を受け入れないときは `None`（新しい要求を受けない。
    /// HTTP/1.1 は接続を閉じ、HTTP/2 は GOAWAY で終える）。[`Self::closed`] の後はいつも `None`。
    pub fn refreshed(self: &Arc<Self>) -> Option<Arc<ConnCtx>> {
        // Linkerd: ポート（inbound）・宛先（outbound）のポリシーが更新されていれば次の要求から使う
        #[cfg(feature = "mesh-linkerd")]
        if self.hcm.linkerd {
            if let Some(dst) = self.orig_dst {
                use super::linkerd::discovery::{current_hcm, CurrentHcm};
                match current_hcm(self.direction, dst) {
                    // 閉じた文脈は、今の設定が何であっても受けない（[`Self::closed`] の約束）。下の腕より先に見る: 同じ `Arc` の
                    // 設定が入れ直されても、GOAWAY を送った接続では受けない
                    _ if self.is_closed() => return None,
                    CurrentHcm::Http(h) if Arc::ptr_eq(&h, &self.hcm) => {}
                    // B-1156: 許可を取り消した更新の後に、古いルートと認可で続けない
                    CurrentHcm::NotHttp => return None,
                    CurrentHcm::Http(h) => {
                        let mut c = self.shallow_clone();
                        c.hcm = h;
                        return Some(Arc::new(c));
                    }
                    // 制御プレーンの不調で接続を切らない（最後に受け取った設定で続ける）
                    CurrentHcm::Unknown => {}
                }
            }
            return Some(self.clone());
        }
        let Some(rl) = &self.relookup else {
            return Some(self.clone());
        };
        let table = super::state::state().listeners.load();
        if table.version == self.table_version {
            return Some(self.clone());
        }
        if self.is_closed() {
            return None;
        }
        let target = match &rl.listener {
            AcceptedOn::Bound(laddr) => {
                let lst = table.bound.iter().find(|l| l.addr == *laddr)?;
                if lst.use_original_dst {
                    table.find_original_dst(rl.dst).unwrap_or(lst)
                } else {
                    lst
                }
            }
            // B-1284: 以前は内部リスナーの接続（waypoint の L7 の認可はここで判定する）を選び直さなかった
            AcceptedOn::Internal(l) => table.internal.get(&l.name)?,
        };
        let alpn: Vec<&str> = rl.alpn.iter().map(|s| s.as_str()).collect();
        let facts = ConnFacts {
            dst: Some(rl.dst),
            src: Some(self.peer),
            sni: self.sni.as_deref(),
            transport: Some(rl.transport),
            alpn: &alpn,
        };
        let chain = super::server::select_chain(target, &facts)?;
        let ChainAction::Http(hcm) = &chain.action else {
            return None;
        };
        if !rl.admitted_by(chain) {
            return None;
        }
        Some(Arc::new(ConnCtx {
            hcm: hcm.clone(),
            direction: self.direction,
            orig_dst: self.orig_dst,
            peer: self.peer,
            tls: self.tls,
            peer_principal: self.peer_principal.clone(),
            peer_cert_hash: self.peer_cert_hash.clone(),
            peer_dns: self.peer_dns.clone(),
            sni: self.sni.clone(),
            relookup: self.relookup.clone(),
            table_version: table.version,
            stats: chain.stats,
        }))
    }

    /// 新しい要求をもう受けない接続の文脈（設定が HTTP に戻っても、GOAWAY を送った接続では受けない）
    // B-1251: 専用の欄でなく表の版に印を付け、版が同じ時の `refreshed` に判定を足さない
    pub fn closed(&self) -> Arc<ConnCtx> {
        let mut c = self.shallow_clone();
        c.table_version = CLOSED;
        Arc::new(c)
    }

    /// [`Self::closed`] の文脈か
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.table_version == CLOSED
    }

    fn shallow_clone(&self) -> ConnCtx {
        ConnCtx {
            hcm: self.hcm.clone(),
            direction: self.direction,
            orig_dst: self.orig_dst,
            peer: self.peer,
            tls: self.tls,
            peer_principal: self.peer_principal.clone(),
            peer_cert_hash: self.peer_cert_hash.clone(),
            peer_dns: self.peer_dns.clone(),
            sni: self.sni.clone(),
            relookup: self.relookup.clone(),
            table_version: self.table_version,
            stats: self.stats,
        }
    }

    /// 観測のラベル（相手のワークロードは要求ごとに決まる）。
    pub fn labels(
        &self,
        peer: Option<Arc<super::peer::Workload>>,
        svc: Option<Arc<super::stats::ServiceLabels>>,
        grpc: bool,
    ) -> ReqLabels {
        ReqLabels {
            reporter: if self.direction == Direction::Inbound {
                Reporter::Destination
            } else {
                Reporter::Source
            },
            peer,
            peer_principal: self.peer_principal.clone(),
            service: svc,
            proto: if grpc { Proto::Grpc } else { Proto::Http },
            mtls: self.tls && self.peer_principal.is_some(),
        }
    }
}

/// 要求の見方（HTTP/1.1・HTTP/2 共通。ヘッダ名は小文字）。
pub struct ReqView<'a> {
    pub method: &'a [u8],
    /// クエリを含むパス
    pub path: &'a [u8],
    pub authority: &'a [u8],
    pub headers: &'a [(Bytes, Bytes)],
    pub scheme: &'a [u8],
}

impl ReqView<'_> {
    pub fn header(&self, name: &str) -> Option<Bytes> {
        match name {
            ":method" => return Some(Bytes::copy_from_slice(self.method)),
            ":path" => return Some(Bytes::copy_from_slice(self.path)),
            ":authority" | "host" => {
                if !self.authority.is_empty() {
                    return Some(Bytes::copy_from_slice(self.authority));
                }
            }
            ":scheme" => return Some(Bytes::copy_from_slice(self.scheme)),
            _ => {}
        }
        let mut found: Option<Bytes> = None;
        for (k, v) in self.headers {
            if k.eq_ignore_ascii_case(name.as_bytes()) {
                found = Some(match found {
                    None => v.clone(),
                    Some(prev) => {
                        let mut b = BytesMut::with_capacity(prev.len() + v.len() + 1);
                        b.extend_from_slice(&prev);
                        b.put_u8(b',');
                        b.extend_from_slice(v);
                        b.freeze()
                    }
                });
            }
        }
        found
    }

    pub fn is_grpc(&self) -> bool {
        self.headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case(b"content-type")
                && v.len() >= 16
                && v[..16].eq_ignore_ascii_case(b"application/grpc")
        })
    }

    fn path_and_query(&self) -> (&[u8], &[u8]) {
        match memchr::memchr(b'?', self.path) {
            Some(i) => (&self.path[..i], &self.path[i + 1..]),
            None => (self.path, &b""[..]),
        }
    }
}

/// ルートの選択の結果。
pub enum Decision {
    Forward(Box<Forward>),
    Local(LocalReply),
}

pub struct LocalReply {
    pub status: u16,
    pub body: Bytes,
    pub headers: Vec<(Bytes, Bytes)>,
    pub flag: ResponseFlag,
    /// gRPC の要求なら grpc-status で返す
    pub grpc_status: Option<u32>,
    /// `headers` が応答のヘッダの全部（書き手がふだん足す `content-type`、gRPC の形なら `content-type`・`grpc-status`・
    /// `grpc-message` を含む）。Wasm のフィルタの応答ヘッダの段を通したメッシュのローカル応答と、プラグインのローカル応答が
    /// 立てる（`super::wasm` の `complete`。フィルタはそれらを見て替え・消せる。B-646）。書き手はそれらを足さず、`server`・
    /// `date`（転送した応答と同じ規則）と枠付けだけを決める。`content-length` は書き手が送る本文から決め、`headers` の値は
    /// 使わない（B-646 の第 6 段）。立っていない応答は今までどおり書く（ヘッダはメッシュが作った `location`・
    /// `www-authenticate`・CORS の `access-control-*` だけで、`content-length`・`content-type` は無い）
    #[cfg(feature = "wasm")]
    pub complete_headers: bool,
    /// プラグインのローカル応答が接続を閉じるよう求めた（`connection` の値の `close`。ヘッダそのものはホストが捨てる。
    /// B-736）。HTTP/1.1 の書き手は `connection: close` を書いて応答の後に閉じる。HTTP/2 は見ない
    #[cfg(feature = "wasm")]
    pub close: bool,
}

impl LocalReply {
    pub fn new(status: u16, flag: ResponseFlag) -> Self {
        LocalReply {
            status,
            body: Bytes::from_static(httpcore::local_reply_body(status, flag)),
            headers: Vec::new(),
            flag,
            grpc_status: None,
            #[cfg(feature = "wasm")]
            complete_headers: false,
            #[cfg(feature = "wasm")]
            close: false,
        }
    }

    /// 応答の後に接続を閉じるか（プラグインが求めた。B-736。`wasm` feature が無ければ偽）
    #[inline]
    pub fn close_requested(&self) -> bool {
        #[cfg(feature = "wasm")]
        {
            self.close
        }
        #[cfg(not(feature = "wasm"))]
        {
            false
        }
    }

    /// 書き手がクライアントへ送る本文のバイト数（アクセスログと要求のメトリクスの送ったバイト数）。gRPC の形（本文は
    /// `grpc-message` に入れて送らない）、HEAD への応答、本文を持たないステータス（1xx・204・304）は 0。`head_req` は
    /// クライアントの要求が HEAD か（フィルタが書き換える前の値。書き手と同じ）
    // B-701 の後も本文の大きさを記録していた（HEAD・204・304 の応答と gRPC の形に、送っていない本文のバイト数）
    pub fn body_sent(&self, is_grpc: bool, head_req: bool) -> u64 {
        if is_grpc && self.grpc_status.is_some() {
            return 0;
        }
        if httpcore::local_sends_body(self.status, self.body.len(), head_req) {
            self.body.len() as u64
        } else {
            0
        }
    }
}

pub struct Forward {
    pub table: Arc<RouteTable>,
    pub vh: usize,
    pub route: usize,
    pub action: Arc<ForwardAction>,
    pub cluster: Arc<ClusterSlot>,
    /// 重み付きの分割で選んだ側のヘッダ操作
    pub weighted: Option<usize>,
    pub hash: Option<u64>,
    /// フォルト注入の遅延
    pub delay: Option<Duration>,
    pub cors: Option<Arc<CorsCfg>>,
    /// 上流へ渡さないヘッダ（JWT の検証に使ったトークン。検証した値のヘッダはフィルタの段で要求に付けてある）
    pub jwt_remove: Vec<Bytes>,
    /// この hop のスパン（トレースの設定があるときだけ）
    pub span: Option<super::tracing::Span>,
    /// 要求の段で通った Wasm のフィルタ（応答の段で呼ぶ）
    #[cfg(feature = "wasm")]
    pub wasm: super::wasm::Ran,
}

impl Forward {
    /// 上流へ送る Host の書き換え。ルートの指定、無ければ選んだ重みつきの宛先の指定。
    // B-1187: ルートと宛先の両方が指定したら、ルートが勝つ。istiod は宛先が 1 つのルートでは、ルートの `rewrite.authority` が
    // 無いときだけ宛先の authority を送る（route.go `processDestination`）。宛先の数で同じ VirtualService の意味を変えない。
    // 値は `action` が生かすので、借りて返す（要求ごとの複製をしない）
    pub fn host_rewrite(&self) -> Option<&Bytes> {
        self.action
            .host_rewrite
            .as_ref()
            .or_else(|| match (self.weighted, &self.action.target) {
                (Some(i), ClusterTarget::Weighted { clusters, .. }) => {
                    clusters[i].host_rewrite.as_ref()
                }
                _ => None,
            })
    }

    pub fn route(&self) -> &MeshRoute {
        &self.table.vhosts[self.vh].routes[self.route]
    }
    pub fn vhost(&self) -> &VirtualHost {
        &self.table.vhosts[self.vh]
    }

    /// 応答ヘッダの段の Wasm のフィルタ（無ければ何もしない）。プラグインのローカル応答（`failure_policy` の
    /// 拒否を含む）は `Err`。呼び出し元は上流の応答の代わりにそれを返す（B-300）。`Ok` の値は、フィルタが
    /// `connection: close` を書いて応答の後に閉じるよう求めたか（B-746。HTTP/1.1 の書き手だけが見る）。
    pub async fn response_filters(
        &self,
        status: u16,
        headers: &mut Vec<(Bytes, Bytes)>,
    ) -> Result<bool, LocalReply> {
        #[cfg(feature = "wasm")]
        if !self.wasm.is_empty() {
            return super::wasm::on_response(&self.wasm, status, headers).await;
        }
        #[cfg(not(feature = "wasm"))]
        let _ = (status, headers);
        Ok(false)
    }

    /// 転送の段でメッシュが作ったローカル応答（使える上流が無い・繋がらない・時間切れ等）を、要求の段を通った Wasm の
    /// フィルタの応答ヘッダの段に通す（[`local_reply_filters`] の転送の段の版。B-646）。フィルタが無ければそのまま返す
    pub async fn local_reply(&self, lr: LocalReply, is_grpc: bool) -> LocalReply {
        #[cfg(feature = "wasm")]
        if !self.wasm.is_empty() {
            // 呼び出し元（転送の段）の future に本体を埋め込まない（フィルタを通った要求のローカル応答だけが確保する）
            return Box::pin(super::wasm::on_local_reply(&self.wasm, lr, is_grpc, true)).await;
        }
        #[cfg(not(feature = "wasm"))]
        let _ = is_grpc;
        lr
    }
}

/// RBAC の入力を作って評価する。
fn rbac_allows(
    ctx: &ConnCtx,
    req: &ReqView<'_>,
    cfg: &RbacCfg,
    jwt: &[super::jwt::Verified],
) -> Matched {
    let header = |n: &str| req.header(n);
    let md = |filter: &str, path: &[String]| -> Option<serde_json::Value> {
        if filter == "envoy.filters.http.jwt_authn" {
            super::jwt::lookup(jwt, path).cloned()
        } else {
            None
        }
    };
    let input = super::xds::rbac::RbacInput {
        header: &header,
        path: req.path,
        dst: ctx.orig_dst,
        sni: ctx.sni.as_deref(),
        principal: ctx.peer_principal.as_deref(),
        direct_remote: Some(ctx.peer.ip()),
        remote: client_address(
            ctx.peer.ip(),
            req.headers,
            ctx.hcm.use_remote_address,
            ctx.hcm.xff_num_trusted_hops,
        ),
        metadata: &md,
        http: true,
    };
    super::xds::rbac::allowed(cfg, &input)
}

/// RBAC の remote_ip に使うクライアントのアドレス（Envoy の「元のクライアントのアドレス」と同じ規則。F-236 の F3）。
///
/// - `use_remote_address` あり: 接続の相手。`xff_num_trusted_hops` が N なら X-Forwarded-For の右から N 番目
/// - なし: X-Forwarded-For の右端から `xff_num_trusted_hops` だけ左
///
/// ヘッダが無い・項目が足りないなら接続の相手（前段を通っていない要求）。複数の行は書かれた順につないだ 1 つの並びとして数え、
/// 空の項目は数えない。左端（クライアントが自由に書ける）は使わない（以前は左端を使い、IP の規則をヘッダ 1 つで回避できた）。
// B-1071: 右から数えて、選んだ 1 項目だけを読む（以前は並びの全体を UTF-8 として読み、左の項目に不正なバイトを 1 つ
// 入れると、接続の相手 = 前段のアドレスで判定した）。選んだ項目を読めないときも接続の相手には戻さない。確保はしない
pub(super) fn client_address(
    peer: std::net::IpAddr,
    headers: &[(Bytes, Bytes)],
    use_remote_address: bool,
    trusted_hops: u32,
) -> Result<std::net::IpAddr, Unevaluable> {
    let from_right = if use_remote_address {
        match trusted_hops.checked_sub(1) {
            Some(n) => n,
            None => return Ok(peer),
        }
    } else {
        trusted_hops
    };
    headers
        .iter()
        .rev()
        .filter(|(k, _)| k.eq_ignore_ascii_case(XFF))
        .flat_map(|(_, v)| v.rsplit(|&b| b == b','))
        .map(|e| e.trim_ascii())
        .filter(|e| !e.is_empty())
        .nth(from_right as usize)
        .map_or(Ok(peer), forwarded_ip)
}

/// クライアントの接続を直に受ける受け口（[`HttpCm::is_edge`]）で、クライアントの書いた転送系のヘッダを捨て、`x-forwarded-proto`
/// を接続の実際の方式にする。フィルタより前なので、認可・ルートの条件も実際の方式を見て、フィルタ・設定が付けた値は残る。
/// `X-Forwarded-For` は上流へ送る時に接続の相手を足す（[`upstream_request_headers`]）
// B-1086: 以前は次の段へそのまま渡した。取り除いてから 1 つ足すだけなので、下流の余分の容量（8）に収まり確保しない
// B-1056: 別名（`x_real_ip` など。`same_variable`）も捨てる
fn replace_forwarding_headers(headers: &mut Vec<(Bytes, Bytes)>, tls: bool) {
    headers.retain(|(k, _)| {
        !(same_variable(k, XFP)
            || same_variable(k, b"x-real-ip")
            || same_variable(k, b"forwarded")
            || same_variable(k, b"x-envoy-external-address")
            // 内部の要求かはプロキシが決めて付ける印。外から書けると意味が逆になる（veil は付け直さない）
            || same_variable(k, b"x-envoy-internal"))
    });
    headers.push((
        Bytes::from_static(XFP),
        Bytes::from_static(if tls { b"https" } else { b"http" }),
    ));
}

/// 要求が TLS で届いたか（`require_tls` の判定）。クライアントの接続を直に受ける受け口は veil が受けた接続だけで決め、ほかは手前の
/// プロキシの `x-forwarded-proto` が在ればそれで決める（複数在れば、全部が `https` の時だけ TLS）
fn arrived_over_tls(ctx: &ConnCtx, headers: &[(Bytes, Bytes)]) -> bool {
    if ctx.hcm.is_edge() {
        return ctx.tls;
    }
    let mut declared = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(XFP))
        .map(|(_, v)| v.eq_ignore_ascii_case(b"https"));
    match declared.next() {
        Some(first) => first && declared.all(|https| https),
        None => ctx.tls,
    }
}

/// 平文の要求を同じ URL の HTTPS へ回す 301（本文なし）。`Location` に書けない要求は 400
#[cold]
fn https_redirect(req: &ReqView<'_>, is_grpc: bool) -> LocalReply {
    let Some(location) = https_url(req.authority, req.path) else {
        let mut lr = LocalReply::new(400, ResponseFlag::DownstreamProtocolError);
        if is_grpc {
            lr.grpc_status = Some(3);
        }
        return lr;
    };
    let mut lr = LocalReply::new(301, ResponseFlag::None);
    lr.body = Bytes::new();
    lr.headers.push((Bytes::from_static(b"location"), location));
    lr
}

/// `https://{authority}{path}`。`authority` が `host[:port]` でない・`path` が `/` で始まらない（別のホストに読める URL に
/// なり得る）・空白や制御文字を含むなら `None`。ASCII でないバイトは `%XX` で書く（RFC 3986 §2.1）。平文の既定のポート
/// `:80` は落とす（残すと HTTPS の要求が平文のポートへ向く。RFC 9110 §4.2.1）。ほかのポートは残す
fn https_url(authority: &[u8], path: &[u8]) -> Option<Bytes> {
    if !is_host_and_port(authority) || path.first() != Some(&b'/') {
        return None;
    }
    let authority = authority.strip_suffix(b":80").unwrap_or(authority);
    let mut url = BytesMut::with_capacity(8 + authority.len() + path.len());
    url.extend_from_slice(b"https://");
    url.extend_from_slice(authority);
    for &b in path {
        match b {
            0x21..=0x7e => url.put_u8(b),
            0x80.. => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                url.extend_from_slice(&[b'%', HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]]);
            }
            _ => return None,
        }
    }
    Some(url.freeze())
}

/// `host[:port]`（名前・IPv4・角括弧の付いた IPv6）の形か
fn is_host_and_port(authority: &[u8]) -> bool {
    let host_len = if authority.first() == Some(&b'[') {
        memchr::memchr(b']', authority).map_or(0, |i| i + 1)
    } else {
        memchr::memchr(b':', authority).unwrap_or(authority.len())
    };
    let (host, port) = authority.split_at(host_len);
    let host_ok = match host {
        [b'[', ip @ .., b']'] => {
            std::str::from_utf8(ip).is_ok_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok())
        }
        _ => {
            !host.is_empty()
                && host
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(b))
        }
    };
    let port_ok = match port {
        [] => true,
        [b':', digits @ ..] => {
            (1..=5).contains(&digits.len()) && digits.iter().all(|b| b.is_ascii_digit())
        }
        _ => false,
    };
    host_ok && port_ok
}

/// 要求の元の方式を運ぶヘッダの名前
const XFP: &[u8] = b"x-forwarded-proto";

/// 元のクライアントのアドレスを運ぶヘッダの名前
const XFF: &[u8] = b"x-forwarded-for";

/// 複数行の `X-Forwarded-For` を、書かれた順に最初の行（`first`）へまとめる（同名の行は 1 つの並び。RFC 9110 §5.3）。空の行は
/// 項目を持たないので足さない
#[cold]
fn join_forwarded_for(headers: &mut Vec<(Bytes, Bytes)>, first: usize) {
    let mut joined = BytesMut::new();
    let mut seen = false;
    headers.retain(|(k, v)| {
        if !k.eq_ignore_ascii_case(XFF) {
            return true;
        }
        if !v.trim_ascii().is_empty() {
            if !joined.is_empty() {
                joined.extend_from_slice(b", ");
            }
            joined.extend_from_slice(v);
        }
        !std::mem::replace(&mut seen, true)
    });
    headers[first].1 = joined.freeze();
}

/// `X-Forwarded-For` の項目のアドレス。ポートの付いた形（`1.2.3.4:5678`・`[::1]:5678`）と角括弧だけの形（`[::1]`）も読む
/// （前段のロードバランサが足す）
fn forwarded_ip(entry: &[u8]) -> Result<std::net::IpAddr, Unevaluable> {
    let s = std::str::from_utf8(entry).map_err(|_| Unevaluable)?;
    if let Ok(ip) = s.parse() {
        return Ok(ip);
    }
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a.ip());
    }
    s.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .and_then(|s| s.parse::<std::net::Ipv6Addr>().ok())
        .map(std::net::IpAddr::V6)
        .ok_or(Unevaluable)
}

fn chance(per_million: u32) -> bool {
    per_million >= 1_000_000 || (httpcore::rand_u32() % 1_000_000) < per_million
}

/// 要求の段で通った Wasm のフィルタ（`wasm` feature が無ければ空）。
#[cfg(feature = "wasm")]
pub type WasmRan = super::wasm::Ran;
#[cfg(not(feature = "wasm"))]
/// Wasm 無しのビルドの置き物（`()` や単位構造体だと `let ran = WasmRan::default()` が clippy の
/// let_unit_value / default_constructed_unit_structs になる）
#[derive(Default, Clone, Copy, Debug)]
pub struct WasmRan(());

/// 要求の可変の部分（Wasm のフィルタがヘッダ・疑似ヘッダを書き換える）。
pub struct ReqParts<'a> {
    pub method: &'a mut Bytes,
    pub path: &'a mut Bytes,
    pub authority: &'a mut Bytes,
    pub headers: &'a mut Vec<(Bytes, Bytes)>,
    pub scheme: &'a [u8],
    /// 本文が無い（ヘッダで要求が終わる）
    pub eos: bool,
    /// HTTP/1.1 の本文の区切り（上流へ中継するトレーラの名前も確かめさせる。HTTP/2 の要求のトレーラは中継しないので `None`）
    pub framing: Option<&'a mut super::http1::Framing>,
}

impl ReqParts<'_> {
    pub fn view(&self) -> ReqView<'_> {
        ReqView {
            method: self.method,
            path: self.path,
            authority: self.authority,
            headers: self.headers,
            scheme: self.scheme,
        }
    }
}

/// 要求側の認証・認可・Wasm のフィルタ（HTTP フィルタの順）を通す。拒否ならローカル応答（それより前に要求の段を
/// 終えた Wasm のフィルタの応答ヘッダの段を通したもの。[`local_reply_filters`]）。
/// 戻り値は JWT の結果と、応答の段でも呼ぶ Wasm のフィルタ。
pub async fn request_filters(
    ctx: &ConnCtx,
    rq: &mut ReqParts<'_>,
) -> Result<(super::jwt::JwtOutcome, WasmRan), LocalReply> {
    let mut ran = WasmRan::default();
    match filter_chain(ctx, rq, &mut ran).await {
        Ok(jwt) => Ok((jwt, ran)),
        Err(lr) => {
            #[cfg(feature = "wasm")]
            if !ran.is_empty() {
                let is_grpc = rq.view().is_grpc();
                return Err(Box::pin(super::wasm::on_local_reply(&ran, lr, is_grpc, false)).await);
            }
            Err(lr)
        }
    }
}

/// 名前に `_` を含むヘッダを、設定のとおり断る（返り値の 400）か、除く。上流がヘッダ名の `_` と `-` を同じに読むと、
/// プロキシや認可が見る名前を、別の名前で偽れる
#[inline(never)]
fn underscore_names(names: UnderscoreNames, rq: &mut ReqParts<'_>) -> Option<LocalReply> {
    if names == UnderscoreNames::Drop {
        rq.headers.retain(|(k, _)| !k.contains(&b'_'));
    } else if rq.headers.iter().any(|(k, _)| k.contains(&b'_')) {
        let mut lr = LocalReply::new(400, ResponseFlag::DownstreamProtocolError);
        if rq.view().is_grpc() {
            lr.grpc_status = Some(3);
        }
        return Some(lr);
    }
    if let Some(f) = rq.framing.as_deref_mut() {
        f.check_trailers(names);
    }
    None
}

/// [`request_filters`] の本体。要求の段を終えた Wasm のフィルタを `ran` に足していく
async fn filter_chain(
    ctx: &ConnCtx,
    rq: &mut ReqParts<'_>,
    #[cfg_attr(not(feature = "wasm"), allow(unused_variables))] ran: &mut WasmRan,
) -> Result<super::jwt::JwtOutcome, LocalReply> {
    // B-1306: 正規化・JWT・認可・Wasm・ルートの一致のどれよりも前（除いたヘッダは、どれにも見せない）
    if ctx.hcm.underscore_names != UnderscoreNames::Allow {
        if let Some(lr) = underscore_names(ctx.hcm.underscore_names, rq) {
            return Err(lr);
        }
    }
    if ctx.hcm.is_edge() {
        replace_forwarding_headers(rq.headers, ctx.tls);
    }
    // パスの正規化はルート・RBAC・JWT の照合より前に 1 回だけ。正規化したパスを上流へも送る（F-236 の F5）
    match super::path_norm::normalize(rq.path, &ctx.hcm.path_normalization) {
        Ok(None) => {}
        Ok(Some(p)) => *rq.path = Bytes::from(p),
        Err(super::path_norm::Rejected) => {
            let mut lr = LocalReply::new(400, ResponseFlag::DownstreamProtocolError);
            if rq.view().is_grpc() {
                lr.grpc_status = Some(3);
            }
            return Err(lr);
        }
    }
    let mut jwt = super::jwt::JwtOutcome::default();
    for f in &ctx.hcm.filters {
        let ecds;
        let f = match f {
            HttpFilterCfg::Ecds(slot) => {
                ecds = wait_ecds(slot).await;
                match &ecds {
                    Some(f) => &**f,
                    None => {
                        let mut lr = LocalReply::new(500, ResponseFlag::NoFilterConfigFound);
                        if rq.view().is_grpc() {
                            lr.grpc_status = Some(13);
                        }
                        return Err(lr);
                    }
                }
            }
            f => f,
        };
        match f {
            HttpFilterCfg::Jwt(cfg) => {
                let req = rq.view();
                let header = |n: &str| req.header(n);
                match super::jwt::authenticate(cfg, req.method, req.path, &header) {
                    Ok(o) => {
                        cfg.apply_headers(rq.headers, o.add_headers);
                        jwt.payloads.extend(o.payloads);
                        jwt.remove_headers.extend(o.remove_headers);
                    }
                    Err((status, msg)) => {
                        let mut lr = LocalReply::new(status, ResponseFlag::RbacDenied);
                        lr.body = Bytes::from_static(msg.as_bytes());
                        lr.headers.push((
                            Bytes::from_static(b"www-authenticate"),
                            Bytes::from_static(b"Bearer realm=\"veil\", error=\"invalid_token\""),
                        ));
                        if req.is_grpc() {
                            lr.grpc_status = Some(16);
                        }
                        return Err(lr);
                    }
                }
            }
            HttpFilterCfg::Rbac(r) => {
                let req = rq.view();
                let allowed = rbac_allows(ctx, &req, r, &jwt.payloads);
                if allowed != Ok(true) {
                    return Err(rbac_denied(ctx, &req, allowed));
                }
            }
            #[cfg(feature = "wasm")]
            HttpFilterCfg::Wasm(w) => {
                super::wasm::on_request(w, ctx.peer.ip(), rq, ran).await?;
            }
            _ => {}
        }
    }
    Ok(jwt)
}

/// ルートを選ぶ段（[`decide`]）でメッシュが作ったローカル応答を、要求の段を終えた Wasm のフィルタの応答ヘッダの段に通す
/// （Envoy と同じくローカル応答もフィルタの並びを通る。フィルタは `response.code_details` で応答の出どころを読める。B-646）。
/// フィルタが通っていない要求・Wasm の無いビルドはそのまま返す。`is_grpc` はクライアントへ gRPC の形で返すか
pub async fn local_reply_filters(
    #[cfg_attr(not(feature = "wasm"), allow(unused_variables))] wasm: &WasmRan,
    lr: LocalReply,
    #[cfg_attr(not(feature = "wasm"), allow(unused_variables))] is_grpc: bool,
) -> LocalReply {
    #[cfg(feature = "wasm")]
    if !wasm.is_empty() {
        // 呼び出し元の future に本体を埋め込まない（フィルタを通った要求のローカル応答だけが確保する）
        return Box::pin(super::wasm::on_local_reply(wasm, lr, is_grpc, false)).await;
    }
    lr
}

/// 応答の出どころ（アクセスログの Envoy の `%RESPONSE_CODE_DETAILS%`）。フラグのあるローカル応答では、Wasm のフィルタが
/// 応答の段で読む `response.code_details` も同じ値（`super::wasm` の `reply_details`。B-646。下流のプロトコルの誤りだけは、
/// Wasm には `direct_response`）。`from_upstream` は上流の
/// 応答を返したか
pub(crate) fn code_details(flag: ResponseFlag, from_upstream: bool) -> &'static str {
    match flag {
        ResponseFlag::None if from_upstream => "via_upstream",
        ResponseFlag::None => "direct_response",
        ResponseFlag::NoRoute => "route_not_found",
        ResponseFlag::RbacDenied => "rbac_access_denied_matched_policy[none]",
        ResponseFlag::FaultInjected => "fault_filter_abort",
        ResponseFlag::NoHealthyUpstream => "no_healthy_upstream",
        ResponseFlag::UpstreamOverflow => "upstream_reset_before_response_started{overflow}",
        ResponseFlag::UpstreamTimeout => "response_timeout",
        ResponseFlag::NoCluster => "cluster_not_found",
        ResponseFlag::UnevaluableValue => "unevaluable_header_value",
        ResponseFlag::DownstreamProtocolError => "downstream_protocol_error",
        _ => "upstream_reset_before_response_started{connection_failure}",
    }
}

/// ECDS のフィルタが届くまで少し待つ（Envoy はリスナーのウォーミングで待つ）。
async fn wait_ecds(slot: &EcdsSlot) -> Option<Arc<HttpFilterCfg>> {
    for _ in 0..100 {
        if let Some(f) = slot.filter.load_full() {
            return Some(f);
        }
        crate::runtime::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// 認可が断った要求への 403（`allowed` は [`rbac_allows`] の結果。評価できない値に依ったときは、印と間引いた警告で分かる
/// ようにする）。
#[cold]
fn rbac_denied(ctx: &ConnCtx, req: &ReqView<'_>, allowed: Matched) -> LocalReply {
    let flag = if allowed.is_err() {
        crate::logging::log_throttled!(
            warn,
            "[mesh] request from {} denied with 403: an authorization rule depends on a header value that \
             cannot be evaluated (invalid UTF-8, or an X-Forwarded-For entry that is not an IP address)",
            ctx.peer
        );
        ResponseFlag::UnevaluableValue
    } else {
        ftlog::debug!(
            "[mesh] RBAC denied {} {} (principal {:?}, peer {})",
            String::from_utf8_lossy(req.method),
            String::from_utf8_lossy(req.path),
            ctx.peer_principal,
            ctx.peer
        );
        ResponseFlag::RbacDenied
    };
    let mut lr = LocalReply::new(403, flag);
    if req.is_grpc() {
        lr.grpc_status = Some(7);
    }
    lr
}

/// ルート（とそのフォルトの注入）の条件を評価できない要求への 400。
#[cold]
fn unevaluable_route(ctx: &ConnCtx, is_grpc: bool) -> LocalReply {
    crate::logging::log_throttled!(
        warn,
        "[mesh] request from {} rejected with 400: a route rule depends on a header value that cannot be \
         evaluated (invalid UTF-8)",
        ctx.peer
    );
    let mut lr = LocalReply::new(400, ResponseFlag::UnevaluableValue);
    if is_grpc {
        lr.grpc_status = Some(3);
    }
    lr
}

/// 要求に一致する最初のルートの添字。候補に一致するかが評価できない値に依るなら、次のルートへ進まずに `Err`（厳しいルートを外れ
/// させない）。ほかの条件で一致しないと決まる候補は、普通に飛ばす。
fn select_route(
    vh: &VirtualHost,
    req: &ReqView<'_>,
    is_grpc: bool,
    jwt: &[super::jwt::Verified],
) -> Result<Option<usize>, Unevaluable> {
    let (path, query) = req.path_and_query();
    let header = |n: &str| req.header(n);
    for (i, r) in vh.routes.iter().enumerate() {
        match r.matches(path, query, &header, is_grpc, jwt) {
            Ok(false) => {}
            r => return r.map(|_| Some(i)),
        }
    }
    Ok(None)
}

/// ホスト名の条件の在る表（Linkerd）から、要求の仮想ホストとルートを選ぶ。条件の無い表・読めない名前なら、どのルートにも当てない。
// B-1145: `hosts` の条件を読まず、条件に合わない名前の要求も、そのルートで許していた
fn select_by_host<'t>(
    table: &'t RouteTable,
    req: &ReqView<'_>,
    is_grpc: bool,
    jwt: &[super::jwt::Verified],
) -> Result<Option<(&'t VirtualHost, usize)>, Unevaluable> {
    let (Some(by_host), Some(vh)) = (&table.by_host, table.vhosts.first()) else {
        return Ok(None);
    };
    let Some(name) = request_host(req) else {
        return Ok(None);
    };
    let (path, query) = req.path_and_query();
    let header = |n: &str| req.header(n);
    let ri = by_host.find(&vh.routes, name, |r| {
        r.matches(path, query, &header, is_grpc, jwt)
    })?;
    Ok(ri.map(|ri| (vh, ri)))
}

/// 条件と比べる要求の名前（port と末尾の `.` を外す。名前の無い要求は空）。読み方が受け手で分かれる名前（`user@host`・数字でない
/// port・空のラベルで始まるか終わる物など）と、`:authority` と違う `Host` の在る要求は `None`: 上流が別の名前の要求として扱うと、
/// 条件を外れられる（RFC 9112 §3.2・RFC 9113 §8.3.1 は、どちらも不正な要求とする）
fn request_host<'a>(req: &ReqView<'a>) -> Option<&'a [u8]> {
    let name = host_name(req.authority)?;
    req.headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(b"host"))
        .all(|(_, v)| host_name(v).is_some_and(|h| h.eq_ignore_ascii_case(name)))
        .then_some(name)
}

/// `host[:port]` の名前（末尾の `.` を 1 つ外す）。空なら空、読めなければ `None`
fn host_name(authority: &[u8]) -> Option<&[u8]> {
    if authority.is_empty() {
        return Some(authority);
    }
    if !is_host_and_port(authority) {
        return None;
    }
    if authority[0] == b'[' {
        let end = memchr::memchr(b']', authority)?;
        return Some(&authority[..=end]);
    }
    let end = memchr::memchr(b':', authority).unwrap_or(authority.len());
    let name = &authority[..end];
    let name = name.strip_suffix(b".").unwrap_or(name);
    let outer_dot = name.starts_with(b".") || name.ends_with(b".");
    (!name.is_empty() && !outer_dot).then_some(name)
}

/// ルートを選び、その認可だけを見る（行き先は使わない）。ルートが無い・評価できない値に依るなら断る。
// B-446: Linkerd の管理ポートの要求を、そのポートの Server・HTTPRoute・AuthorizationPolicy で認可する
// JWT の payload は空を渡す（呼び出し元は Linkerd の管理ポートだけ。xDS のルートに使うと、`invert` の claim の条件が全員に当たる）
pub fn route_authorized(ctx: &ConnCtx, req: &ReqView<'_>) -> bool {
    let table = ctx.hcm.routes.load();
    let is_grpc = req.is_grpc();
    let selected = match table.select_vhost(req.authority) {
        Some(vh) => select_route(vh, req, is_grpc, &[]).map(|ri| ri.map(|ri| (vh, ri))),
        None => select_by_host(&table, req, is_grpc, &[]),
    };
    let Ok(Some((vh, ri))) = selected else {
        return false;
    };
    let route = &vh.routes[ri];
    // B-1033: 失敗で答えるルート（読めない条件・フィルタの在る規則も）の認可で通さない
    if injected_failure(&route.failures, is_grpc).is_some() {
        return false;
    }
    route
        .rbac
        .as_ref()
        .is_none_or(|rb| rbac_allows(ctx, req, rb, &[]) == Ok(true))
}

/// 要求からルートを選ぶ（フォルト・CORS のプリフライトも含む）。認証・認可は [`request_filters`] で済ませておく。
/// 転送するときは `wasm`（要求の段を通った Wasm のフィルタ）を `Forward` へ移す。ローカル応答のときは残すので、呼び出し元は
/// それを [`local_reply_filters`] に通す
pub fn decide(
    ctx: &ConnCtx,
    req: &ReqView<'_>,
    jwt: super::jwt::JwtOutcome,
    #[cfg_attr(not(feature = "wasm"), allow(unused_variables))] wasm: &mut WasmRan,
) -> Decision {
    let is_grpc = req.is_grpc();
    let table = ctx.hcm.routes.load();
    let selected = match table.select_vhost(req.authority) {
        Some(vh) => {
            // B-1022: ルートの照合より前（どのルートにも当たらない要求・ルートの無い仮想ホストも回す）
            if vh.require_tls && !arrived_over_tls(ctx, req.headers) {
                return Decision::Local(https_redirect(req, is_grpc));
            }
            select_route(vh, req, is_grpc, &jwt.payloads).map(|ri| ri.map(|ri| (vh, ri)))
        }
        None => select_by_host(&table, req, is_grpc, &jwt.payloads),
    };
    let (vh, ri) = match selected {
        Ok(Some(found)) => found,
        Ok(None) => return Decision::Local(LocalReply::new(404, ResponseFlag::NoRoute)),
        Err(Unevaluable) => return Decision::Local(unevaluable_route(ctx, is_grpc)),
    };
    let vh_idx = table
        .vhosts
        .iter()
        .position(|v| std::ptr::eq(v, vh))
        .unwrap_or(0);
    let route = &vh.routes[ri];
    // ルート単位の認可（Linkerd の HTTPRoute を対象にした AuthorizationPolicy）
    if let Some(r) = &route.rbac {
        let allowed = rbac_allows(ctx, req, r, &jwt.payloads);
        if allowed != Ok(true) {
            return Decision::Local(rbac_denied(ctx, req, allowed));
        }
    }
    // B-1021: Linkerd のルートの失敗（ほかのルートは空）
    if !route.failures.is_empty() {
        if let Some(lr) = injected_failure(&route.failures, is_grpc) {
            return Decision::Local(lr);
        }
    }
    // CORS（プリフライト）
    let cors = if ctx
        .hcm
        .filters
        .iter()
        .any(|f| matches!(f, HttpFilterCfg::Cors))
    {
        route.cors.clone().or_else(|| vh.cors.clone())
    } else {
        None
    };
    if let Some(c) = &cors {
        if req.method == b"OPTIONS" {
            if let (Some(origin), Some(_)) = (
                req.header("origin"),
                req.header("access-control-request-method"),
            ) {
                // 評価できない origin は許さない（CORS のヘッダを付けない）
                if c.allows(&origin) {
                    let mut lr = LocalReply::new(200, ResponseFlag::None);
                    lr.body = Bytes::new();
                    lr.headers
                        .push((Bytes::from_static(b"access-control-allow-origin"), origin));
                    if !c.allow_methods.is_empty() {
                        lr.headers.push((
                            Bytes::from_static(b"access-control-allow-methods"),
                            c.allow_methods.clone(),
                        ));
                    }
                    if !c.allow_headers.is_empty() {
                        lr.headers.push((
                            Bytes::from_static(b"access-control-allow-headers"),
                            c.allow_headers.clone(),
                        ));
                    }
                    if !c.max_age.is_empty() {
                        lr.headers.push((
                            Bytes::from_static(b"access-control-max-age"),
                            c.max_age.clone(),
                        ));
                    }
                    if c.allow_credentials {
                        lr.headers.push((
                            Bytes::from_static(b"access-control-allow-credentials"),
                            Bytes::from_static(b"true"),
                        ));
                    }
                    return Decision::Local(lr);
                }
                // B-1195: 合わない preflight を渡さない指定なら、許可のヘッダの無い 403 で答える。Fetch の preflight の
                // 照合は `access-control-allow-origin` が無ければ失敗し、状態が 2xx でなくても失敗する（両方で落ちる）
                if !c.forward_unmatched_preflights {
                    return Decision::Local(LocalReply::new(403, ResponseFlag::None));
                }
            }
        }
    }
    // フォルト注入
    let mut delay = None;
    if ctx
        .hcm
        .filters
        .iter()
        .any(|f| matches!(f, HttpFilterCfg::Fault(_)))
    {
        let fault = route
            .fault
            .clone()
            .or_else(|| vh.fault.clone())
            .or_else(|| {
                ctx.hcm.filters.iter().find_map(|f| match f {
                    HttpFilterCfg::Fault(f)
                        if f.delay.is_some()
                            || f.abort_http.is_some()
                            || f.abort_grpc.is_some() =>
                    {
                        Some(f.clone())
                    }
                    _ => None,
                })
            });
        if let Some(f) = fault {
            let hit = match match_all(&f.headers, |h| h.matches(req.header(&h.name).as_deref())) {
                Ok(hit) => hit,
                Err(Unevaluable) => return Decision::Local(unevaluable_route(ctx, is_grpc)),
            };
            if hit {
                if let Some((status, pct)) = f.abort_http {
                    if chance(pct) {
                        let mut lr = LocalReply::new(status, ResponseFlag::FaultInjected);
                        if is_grpc {
                            lr.grpc_status = Some(httpcore_grpc_from_http(status));
                        }
                        return Decision::Local(lr);
                    }
                }
                if let Some((code, pct)) = f.abort_grpc {
                    if chance(pct) {
                        let mut lr = LocalReply::new(200, ResponseFlag::FaultInjected);
                        lr.grpc_status = Some(code);
                        return Decision::Local(lr);
                    }
                }
                if let Some((d, pct)) = f.delay {
                    if chance(pct) {
                        delay = Some(d);
                    }
                }
            }
        }
    }
    match &route.action {
        RouteAction::Direct { status, body } => {
            let mut lr = LocalReply::new(*status, ResponseFlag::None);
            lr.body = body.clone();
            Decision::Local(lr)
        }
        RouteAction::NonForwarding => Decision::Local(LocalReply::new(200, ResponseFlag::None)),
        RouteAction::Redirect(r) => Decision::Local(redirect(r, req, &route.path)),
        RouteAction::Forward(fa) => {
            let (cluster, weighted) = match &fa.target {
                ClusterTarget::Single(c) => (c.clone(), None),
                ClusterTarget::Weighted { clusters, total } => {
                    if clusters.is_empty() {
                        return Decision::Local(LocalReply::new(
                            fa.cluster_not_found,
                            ResponseFlag::NoCluster,
                        ));
                    }
                    let mut r = httpcore::rand_u32() % (*total).max(1);
                    let mut idx = clusters.len() - 1;
                    for (i, c) in clusters.iter().enumerate() {
                        if r < c.weight {
                            idx = i;
                            break;
                        }
                        r -= c.weight;
                    }
                    (clusters[idx].cluster.clone(), Some(idx))
                }
                ClusterTarget::WithFailures { targets, total } => {
                    match pick_failable(targets, *total, is_grpc) {
                        Ok((c, i)) => (c, Some(i)),
                        Err(lr) => return Decision::Local(lr),
                    }
                }
                ClusterTarget::Header(h) => {
                    let Some(name) = req.header(h) else {
                        return Decision::Local(LocalReply::new(
                            fa.cluster_not_found,
                            ResponseFlag::NoCluster,
                        ));
                    };
                    let name = String::from_utf8_lossy(&name).into_owned();
                    let slot = super::state::state()
                        .registry
                        .lock()
                        .ok()
                        .and_then(|r| r.clusters.get(&name).cloned());
                    match slot {
                        Some(s) => (s, None),
                        None => {
                            return Decision::Local(LocalReply::new(
                                fa.cluster_not_found,
                                ResponseFlag::NoCluster,
                            ));
                        }
                    }
                }
            };
            // クラスタが（まだ・もう）無い。Istio は Gateway API の無効な backendRef をこの形で送る
            // （既定の 503 は従来どおり上流を選ぶところで返す。Linkerd は解決を待つため）
            if fa.cluster_not_found != 503 && cluster.cfg.load().is_none() {
                return Decision::Local(LocalReply::new(
                    fa.cluster_not_found,
                    ResponseFlag::NoCluster,
                ));
            }
            let hash = hash_of(&fa.hash, req, ctx);
            Decision::Forward(Box::new(Forward {
                table: table.clone(),
                vh: vh_idx,
                route: ri,
                action: fa.clone(),
                cluster,
                weighted,
                hash,
                delay,
                cors,
                jwt_remove: jwt.remove_headers,
                #[cfg(feature = "wasm")]
                wasm: std::mem::take(wasm),
                span: ctx.hcm.tracer.as_ref().map(|t| {
                    let header = |n: &str| req.header(n);
                    super::tracing::begin(t, &header)
                }),
            }))
        }
    }
}

/// 決まった失敗の応答（どれにも当たらなければ `None`）。
#[cold]
fn injected_failure(failures: &[InjectedFailure], is_grpc: bool) -> Option<LocalReply> {
    let f = failures.iter().find(|f| chance(f.per_million))?;
    let mut lr = LocalReply::new(f.status, ResponseFlag::FaultInjected);
    if is_grpc {
        lr.grpc_status = Some(f.grpc);
    }
    Some(lr)
}

/// 失敗を返す項目の在る分配から、重みで 1 つ選ぶ。失敗の項目に当たった要求を、ほかの行き先へ振り直さない。送り先の無い項目と、
/// 重みが全部 0 の分配は失敗。
#[cold]
fn pick_failable(
    targets: &[FailableTarget],
    total: u32,
    is_grpc: bool,
) -> Result<(Arc<ClusterSlot>, usize), LocalReply> {
    let mut r = httpcore::rand_u32() % total.max(1);
    for (i, t) in targets.iter().enumerate() {
        if r >= t.weight {
            r -= t.weight;
            continue;
        }
        if let Some(lr) = injected_failure(&t.failures, is_grpc) {
            return Err(lr);
        }
        if let Some(c) = &t.cluster {
            // 番号は、選んだ宛先のヘッダの書き換えを引く（`Forward::weighted`）
            return Ok((c.clone(), i));
        }
        break;
    }
    let f = InjectedFailure::UNREADABLE;
    let mut lr = LocalReply::new(f.status, ResponseFlag::NoCluster);
    if is_grpc {
        lr.grpc_status = Some(f.grpc);
    }
    Err(lr)
}

/// HTTP のステータスに対応する gRPC の状態（gRPC の「HTTP to gRPC Status Code Mapping」）。
pub(crate) fn httpcore_grpc_from_http(status: u16) -> u32 {
    match status {
        400 => 13,
        401 => 16,
        403 => 7,
        404 => 12,
        429 | 502 | 503 | 504 => 14,
        _ => 2,
    }
}

fn hash_of(policies: &[HashPolicy], req: &ReqView<'_>, ctx: &ConnCtx) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    if policies.is_empty() {
        return None;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut any = false;
    for p in policies {
        match p {
            HashPolicy::Header(n) => {
                if let Some(v) = req.header(n) {
                    v.hash(&mut h);
                    any = true;
                }
            }
            HashPolicy::Cookie(n) => {
                if let Some(c) = req.header("cookie") {
                    for part in c.split(|&b| b == b';') {
                        let part = part.trim_ascii();
                        if part.len() > n.len()
                            && part.starts_with(n.as_bytes())
                            && part[n.len()] == b'='
                        {
                            part[n.len() + 1..].hash(&mut h);
                            any = true;
                        }
                    }
                }
            }
            HashPolicy::SourceIp => {
                ctx.peer.ip().hash(&mut h);
                any = true;
            }
            HashPolicy::Query(n) => {
                let (_, q) = req.path_and_query();
                if let Some(v) = query_value(q, n.as_bytes()) {
                    v.hash(&mut h);
                    any = true;
                }
            }
        }
    }
    any.then(|| h.finish())
}

fn redirect(r: &RedirectCfg, req: &ReqView<'_>, matched: &PathMatch) -> LocalReply {
    let scheme = r.scheme.clone().unwrap_or_else(|| {
        String::from_utf8_lossy(if req.scheme.is_empty() {
            b"http"
        } else {
            req.scheme
        })
        .into_owned()
    });
    let host_full = String::from_utf8_lossy(req.authority).into_owned();
    let (host0, port0) = match host_full.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => {
            (h.to_string(), Some(p.to_string()))
        }
        _ => (host_full.clone(), None),
    };
    // Envoy と同じ: port_redirect があればそれ。host_redirect か scheme を変えたら元のポートは引き継がない
    let port = match (r.port, &r.scheme, &r.host) {
        (Some(p), _, _) => Some(p.to_string()),
        (None, Some(_), _) | (None, None, Some(_)) => None,
        (None, None, None) => port0,
    };
    let host = r.host.clone().unwrap_or(host0);
    let (path, query) = req.path_and_query();
    let mut new_path = match (&r.path, &r.prefix_rewrite) {
        (Some(p), _) => p.clone(),
        (None, Some(pre)) => {
            // 一致した prefix を置き換える（Envoy の prefix_rewrite。完全一致・正規表現の一致はパス全体）
            let rest: &[u8] = match matched {
                PathMatch::Prefix(p) | PathMatch::Separated(p) if path.len() >= p.len() => {
                    &path[p.len()..]
                }
                PathMatch::Exact(_) | PathMatch::Regex(_) => b"",
                _ => path,
            };
            let rest = String::from_utf8_lossy(rest);
            if pre.ends_with('/') && rest.starts_with('/') {
                format!("{}{}", pre, &rest[1..])
            } else if rest.is_empty() || rest.starts_with('/') || pre.ends_with('/') {
                format!("{}{}", pre, rest)
            } else {
                format!("{}/{}", pre, rest)
            }
        }
        (None, None) => String::from_utf8_lossy(path).into_owned(),
    };
    if !r.strip_query && !query.is_empty() && !new_path.contains('?') {
        new_path.push('?');
        new_path.push_str(&String::from_utf8_lossy(query));
    }
    // 方式の既定のポート（http の 80・https の 443）は書かない（Envoy と同じ）
    let port = port.filter(|p| {
        !((scheme.eq_ignore_ascii_case("http") && p == "80")
            || (scheme.eq_ignore_ascii_case("https") && p == "443"))
    });
    let loc = match port {
        Some(p) => format!("{}://{}:{}{}", scheme, host, p, new_path),
        None => format!("{}://{}{}", scheme, host, new_path),
    };
    let mut lr = LocalReply::new(r.status, ResponseFlag::None);
    lr.body = Bytes::new();
    lr.headers
        .push((Bytes::from_static(b"location"), Bytes::from(loc)));
    lr
}

/// 上流へ送るパス（prefix・正規表現の書き換え）。
pub fn rewritten_path(f: &Forward, path: &[u8]) -> Option<Bytes> {
    let a = &f.action;
    if let Some(pre) = &a.prefix_rewrite {
        if let PathMatch::Prefix(p) | PathMatch::Separated(p) = &f.route().path {
            if path.len() >= p.len() {
                let mut b = BytesMut::with_capacity(pre.len() + path.len());
                b.extend_from_slice(pre);
                let rest = &path[p.len()..];
                if pre.ends_with(b"/") && rest.starts_with(b"/") {
                    b.extend_from_slice(&rest[1..]);
                } else {
                    b.extend_from_slice(rest);
                }
                return Some(b.freeze());
            }
        }
        // 完全一致・正規表現の一致は、クエリを除いたパス全体を置き換える（Envoy と同じ。Istio は正規表現の
        // 一致の `rewrite.uri` を `prefix_rewrite` で送る）
        if let PathMatch::Exact(_) | PathMatch::Regex(_) = &f.route().path {
            let q = memchr::memchr(b'?', path)
                .map(|i| &path[i..])
                .unwrap_or(b"");
            let mut b = BytesMut::with_capacity(pre.len() + q.len());
            b.extend_from_slice(pre);
            b.extend_from_slice(q);
            return Some(b.freeze());
        }
        if matches!(f.route().path, PathMatch::Any) {
            let mut b = BytesMut::with_capacity(pre.len() + path.len());
            b.extend_from_slice(pre);
            b.extend_from_slice(
                path.strip_prefix(b"/")
                    .filter(|_| pre.ends_with(b"/"))
                    .unwrap_or(path),
            );
            return Some(b.freeze());
        }
    }
    if let Some((re, sub)) = &a.regex_rewrite {
        let (p, q) = match memchr::memchr(b'?', path) {
            Some(i) => (&path[..i], &path[i..]),
            None => (path, &b""[..]),
        };
        if let Ok(s) = std::str::from_utf8(p) {
            let out = re.replace_all(s, sub.as_str());
            let mut b = BytesMut::from(out.as_bytes());
            b.extend_from_slice(q);
            return Some(b.freeze());
        }
    }
    None
}

/// XFCC の値（`By=...;Hash=...;Subject="";URI=...`）。
fn xfcc_element(ctx: &ConnCtx) -> Option<String> {
    let hash = ctx.peer_cert_hash.as_ref()?;
    let by = super::identity::cert("default")
        .map(|c| c.uri.clone())
        .unwrap_or_default();
    let mut s = String::with_capacity(256);
    if !by.is_empty() {
        s.push_str("By=");
        s.push_str(&by);
        s.push(';');
    }
    s.push_str("Hash=");
    s.push_str(hash);
    if ctx.hcm.xfcc_subject {
        s.push_str(";Subject=\"\"");
    }
    if ctx.hcm.xfcc_uri {
        if let Some(p) = &ctx.peer_principal {
            s.push_str(";URI=");
            s.push_str(p);
        }
    }
    if ctx.hcm.xfcc_dns {
        for d in &ctx.peer_dns {
            s.push_str(";DNS=");
            s.push_str(d);
        }
    }
    Some(s)
}

/// 要求のフィルタの段より後（[`upstream_request_headers`]）で、要求に在る値を消す・付け直す・値を足すヘッダ（小文字。設定で
/// 変わる物も全部）。フィルタの段で付けた値がアプリへそのまま届かないので、JWT の出力ヘッダには使えない
/// （`super::jwt` の変換が断る）。その関数にこの種類の名前を足したら、ここにも足す（別名だけを消す名前は
/// [`ALIASES_REMOVED_HEADERS`]）
pub const REWRITTEN_REQUEST_HEADERS: &[&[u8]] = &[
    b"expect",
    b"x-envoy-attempt-count",
    b"x-forwarded-client-cert",
    // `use_remote_address` で接続の相手を足す
    b"x-forwarded-for",
    super::peer::HDR_METADATA,
    super::peer::HDR_METADATA_ID,
    // トレース（`Forward::span`）が付け直す
    b"b3",
    b"x-b3-traceid",
    b"x-b3-spanid",
    b"x-b3-parentspanid",
    b"x-b3-sampled",
];

/// 本物の名前の扱いは方式で変わるが、区切りの字だけが違う別名は、受け口の種類・`numTrustedProxies`・Linkerd に依らず消す
/// ヘッダ（小文字）。正しい前段のプロキシは別名を付けないが、別名を本物と同じ変数に読むアプリでは、前段が付け直した本物の
/// 横にクライアントの値が並ぶ。JWT の出力ヘッダにこの別名を書くと検証した値がここで消えるので、`super::jwt` の変換が断る
pub const ALIASES_REMOVED_HEADERS: &[&[u8]] = &[
    XFF,
    XFP,
    b"x-real-ip",
    b"x-envoy-external-address",
    b"x-envoy-internal",
];

/// `name` が `real` の、区切りの字だけが違う別名か（大小文字だけが違う物は本物）
#[inline]
pub(super) fn is_alias_of(name: &[u8], real: &[u8]) -> bool {
    same_variable(name, real) && !name.eq_ignore_ascii_case(real)
}

/// 上流へ送る要求ヘッダを作る（ホップバイホップを除いた下流のヘッダに Envoy の書き換えを足す）。
/// `attempt` は 1 から。戻り値は `(ヘッダ, 要求の相手のワークロード（inbound の peer metadata）)`。
///
/// ここで消す・付け直す・値を足す名前は、区切りの字だけが違う別名（`x_forwarded_client_cert` など。`same_variable`）も消し、
/// 別名の値は本物として読まない。転送のヘッダ（[`ALIASES_REMOVED_HEADERS`]）の別名は、本物を残す構成でも消す。
pub fn upstream_request_headers(
    ctx: &ConnCtx,
    f: &Forward,
    headers: &[(Bytes, Bytes)],
    attempt: u32,
    keep_upgrade: bool,
    keep_chunked: bool,
) -> (Vec<(Bytes, Bytes)>, Option<Arc<super::peer::Workload>>) {
    let mut out: Vec<(Bytes, Bytes)> = Vec::with_capacity(headers.len() + 6);
    let mut has_req_id = false;
    let mut has_xfp = false;
    let mut xfcc: Option<Bytes> = None;
    let mut peer_md: Option<Bytes> = None;
    let mut peer_md_id: Option<Bytes> = None;
    for (k, v) in headers {
        let kb = k.as_ref();
        if kb.starts_with(b":") {
            continue;
        }
        if httpcore::is_hop_by_hop(kb) {
            // 上流へ提示するプロトコルは `websocket` だけ（2 行目の `Upgrade: h2c` を渡さない）
            let keep = (keep_upgrade
                && kb.eq_ignore_ascii_case(b"upgrade")
                && v.eq_ignore_ascii_case(b"websocket"))
                || (kb.eq_ignore_ascii_case(b"te") && v.eq_ignore_ascii_case(b"trailers"))
                // chunked の本文はそのまま中継するので Transfer-Encoding も渡す（HTTP/1.1 の上流）
                || (kb.eq_ignore_ascii_case(b"transfer-encoding") && keep_chunked);
            if !keep {
                continue;
            }
        }
        // B-1056: 消す・付け直す名前は `same_variable` で比べ、別名も捨てる。値を読むのは本物の名前（大小文字だけが違う
        // 物）からだけ
        if kb.eq_ignore_ascii_case(b"x-request-id") {
            has_req_id = true;
        } else if is_alias_of(kb, XFF) || (!ctx.hcm.linkerd && is_alias_of(kb, XFP)) {
            continue;
        } else if kb.eq_ignore_ascii_case(XFP) {
            has_xfp = true;
        } else if same_variable(kb, b"x-forwarded-client-cert") {
            if kb.eq_ignore_ascii_case(b"x-forwarded-client-cert") {
                xfcc = Some(v.clone());
            }
            continue;
        } else if same_variable(kb, super::peer::HDR_METADATA) {
            if kb.eq_ignore_ascii_case(super::peer::HDR_METADATA) {
                peer_md = Some(v.clone());
            }
            continue;
        } else if same_variable(kb, super::peer::HDR_METADATA_ID) {
            if kb.eq_ignore_ascii_case(super::peer::HDR_METADATA_ID) {
                peer_md_id = Some(v.clone());
            }
            continue;
        } else if same_variable(kb, b"x-envoy-attempt-count")
            || kb.eq_ignore_ascii_case(b"expect")
            || (ctx.hcm.linkerd
                && (same_variable(kb, b"l5d-client-id") || same_variable(kb, b"l5d-orig-proto")))
        {
            continue;
        }
        out.push((k.clone(), v.clone()));
    }
    // B-1137: `connection` はクライアントの値でなく固定の値。`Connection: upgrade, x-forwarded-for` を渡すと、次の段が
    // veil の付けたヘッダを捨てる（RFC 9110 §7.6.1）
    if keep_upgrade {
        out.push((
            Bytes::from_static(b"connection"),
            Bytes::from_static(b"upgrade"),
        ));
    }
    if ctx.hcm.use_remote_address {
        let ip = ctx.peer.ip().to_string();
        let mut lines = out
            .iter()
            .enumerate()
            .filter_map(|(i, (k, _))| k.eq_ignore_ascii_case(XFF).then_some(i));
        let (first, second) = (lines.next(), lines.next());
        // 2 行以上なら 1 行にしてから足す。行を残すと、最初の行・最後の行のどちらに足しても、もう片方の行だけを読む相手には
        // クライアントの書いた値が一番右 = 足した項目として届き、IP の規則を外せる（B-1081）
        if let (Some(i), Some(_)) = (first, second) {
            join_forwarded_for(&mut out, i);
        }
        match first {
            Some(i) => {
                let v = &mut out[i].1;
                let mut nv = BytesMut::with_capacity(v.len() + ip.len() + 2);
                nv.extend_from_slice(v);
                nv.extend_from_slice(b", ");
                nv.extend_from_slice(ip.as_bytes());
                *v = nv.freeze();
            }
            None => out.push((Bytes::from_static(XFF), Bytes::from(ip))),
        }
    }
    if !has_req_id && ctx.hcm.generate_request_id {
        out.push((Bytes::from_static(b"x-request-id"), httpcore::uuid_v4()));
    }
    // Linkerd の inbound: mTLS の相手の ID をアプリへ渡す（本家の linkerd2-proxy と同じ）
    if ctx.hcm.linkerd && ctx.direction == Direction::Inbound {
        let id = ctx
            .peer_dns
            .first()
            .map(|d| Bytes::from(d.clone()))
            .or_else(|| {
                ctx.peer_principal
                    .as_ref()
                    .map(|p| Bytes::from(p.to_string()))
            });
        if let Some(id) = id {
            out.push((Bytes::from_static(b"l5d-client-id"), id));
        }
    }
    if !has_xfp && !ctx.hcm.linkerd {
        out.push((
            Bytes::from_static(XFP),
            Bytes::from_static(if ctx.tls && ctx.direction != Direction::Inbound {
                b"https"
            } else {
                b"http"
            }),
        ));
    }
    // XFCC
    // B-323: 受けた XFCC を残すのは相手がクライアント証明書を出したときだけ（Envoy と同じ）。以前は TLS の
    // チェーンなら証明書の無い相手の XFCC も残していて、任意の身元を上流へ信じさせられた（F28）
    let peer_cert = ctx.tls && ctx.peer_cert_hash.is_some();
    let elem = if ctx.tls { xfcc_element(ctx) } else { None };
    match ctx.hcm.xfcc {
        XfccMode::Sanitize => {}
        XfccMode::ForwardOnly | XfccMode::AlwaysForwardOnly => {
            if let Some(x) = xfcc {
                if peer_cert || ctx.hcm.xfcc == XfccMode::AlwaysForwardOnly {
                    out.push((Bytes::from_static(b"x-forwarded-client-cert"), x));
                }
            }
        }
        XfccMode::AppendForward => {
            let v = match (xfcc, elem) {
                (Some(x), Some(e)) => Some(Bytes::from(format!(
                    "{},{}",
                    String::from_utf8_lossy(&x),
                    e
                ))),
                (None, Some(e)) => Some(Bytes::from(e)),
                (Some(x), None) if peer_cert => Some(x),
                _ => None,
            };
            if let Some(v) = v {
                out.push((Bytes::from_static(b"x-forwarded-client-cert"), v));
            }
        }
        XfccMode::SanitizeSet => {
            if let Some(e) = elem {
                out.push((
                    Bytes::from_static(b"x-forwarded-client-cert"),
                    Bytes::from(e),
                ));
            }
        }
    }
    // peer metadata
    let mut peer = None;
    if ctx.hcm.peer_metadata {
        match ctx.direction {
            Direction::Inbound => {
                if let Some(v) = &peer_md {
                    peer = super::peer::cached_decode(peer_md_id.as_ref(), v);
                }
            }
            _ => {
                if let Some(l) = super::peer::local() {
                    out.push((
                        Bytes::from_static(super::peer::HDR_METADATA),
                        l.header_value.clone(),
                    ));
                    out.push((
                        Bytes::from_static(super::peer::HDR_METADATA_ID),
                        l.header_id.clone(),
                    ));
                }
            }
        }
    }
    if f.vhost().include_attempt_count {
        let mut b = itoa::Buffer::new();
        out.push((
            Bytes::from_static(b"x-envoy-attempt-count"),
            Bytes::copy_from_slice(b.format(attempt).as_bytes()),
        ));
    }
    if let Some(sp) = &f.span {
        out.retain(|(k, _)| {
            !(k.eq_ignore_ascii_case(b"x-b3-traceid")
                || k.eq_ignore_ascii_case(b"x-b3-spanid")
                || k.eq_ignore_ascii_case(b"x-b3-parentspanid")
                || k.eq_ignore_ascii_case(b"x-b3-sampled")
                || k.eq_ignore_ascii_case(b"b3"))
        });
        out.extend(sp.upstream_headers());
    }
    for r in &f.jwt_remove {
        out.retain(|(k, _)| !k.eq_ignore_ascii_case(r));
    }
    // ヘッダ操作（重み付き → ルート → 仮想ホスト → 表 の順。Envoy は具体的な方を後に適用＝勝つ）
    f.table.request_ops.apply(&mut out);
    f.vhost().request_ops.apply(&mut out);
    f.route().request_ops.apply(&mut out);
    if let Some(i) = f.weighted {
        match &f.action.target {
            ClusterTarget::Weighted { clusters, .. } => clusters[i].request_ops.apply(&mut out),
            // Linkerd の失敗の注入と混ざる分配（B-1272）
            ClusterTarget::WithFailures { targets, .. } => targets[i].request_ops.apply(&mut out),
            _ => {}
        }
    }
    (out, peer)
}

/// 下流へ返す応答ヘッダの書き換え。`resp` は上流の応答ヘッダ（小文字）。戻り値は上流のワークロード
/// （outbound の peer metadata）。
pub fn downstream_response_headers(
    ctx: &ConnCtx,
    f: Option<&Forward>,
    resp: &mut Vec<(Bytes, Bytes)>,
    upstream_ms: Option<u64>,
    origin: Option<&Bytes>,
) -> Option<Arc<super::peer::Workload>> {
    let mut peer = None;
    let mut peer_md: Option<Bytes> = None;
    let mut peer_md_id: Option<Bytes> = None;
    if ctx.hcm.linkerd {
        // Linkerd は応答を書き換えない（outbound で HTTP/2 へ昇格したときの `l5d-orig-proto` だけ外す）
        if ctx.direction != Direction::Inbound {
            resp.retain(|(k, _)| !k.eq_ignore_ascii_case(b"l5d-orig-proto"));
        }
        if let Some(f) = f {
            // B-1272: 選んだ宛先の書き換え（backendRef のフィルタ）を先に、規則の書き換えを後に当てる
            if let Some(i) = f.weighted {
                match &f.action.target {
                    ClusterTarget::Weighted { clusters, .. } => {
                        clusters[i].response_ops.apply(resp)
                    }
                    ClusterTarget::WithFailures { targets, .. } => {
                        targets[i].response_ops.apply(resp)
                    }
                    _ => {}
                }
            }
            f.route().response_ops.apply(resp);
        }
        return None;
    }
    resp.retain(|(k, v)| {
        if k.eq_ignore_ascii_case(super::peer::HDR_METADATA) {
            peer_md = Some(v.clone());
            return false;
        }
        if k.eq_ignore_ascii_case(super::peer::HDR_METADATA_ID) {
            peer_md_id = Some(v.clone());
            return false;
        }
        !k.eq_ignore_ascii_case(b"server")
            && !k.eq_ignore_ascii_case(b"x-envoy-upstream-service-time")
    });
    if ctx.hcm.peer_metadata {
        match ctx.direction {
            Direction::Inbound => {
                if let Some(l) = super::peer::local() {
                    resp.push((
                        Bytes::from_static(super::peer::HDR_METADATA),
                        l.header_value.clone(),
                    ));
                    resp.push((
                        Bytes::from_static(super::peer::HDR_METADATA_ID),
                        l.header_id.clone(),
                    ));
                }
            }
            _ => {
                if let Some(v) = &peer_md {
                    peer = super::peer::cached_decode(peer_md_id.as_ref(), v);
                }
            }
        }
    }
    resp.push((Bytes::from_static(b"server"), ctx.hcm.server_name.clone()));
    if let Some(ms) = upstream_ms {
        let mut b = itoa::Buffer::new();
        resp.push((
            Bytes::from_static(b"x-envoy-upstream-service-time"),
            Bytes::copy_from_slice(b.format(ms).as_bytes()),
        ));
    }
    if let Some(f) = f {
        if let (Some(i), ClusterTarget::Weighted { clusters, .. }) = (f.weighted, &f.action.target)
        {
            clusters[i].response_ops.apply(resp);
        }
        f.route().response_ops.apply(resp);
        f.vhost().response_ops.apply(resp);
        f.table.response_ops.apply(resp);
        if let Some(c) = &f.cors {
            cors_response_headers(c, origin, resp);
        }
    }
    peer
}

/// CORS の指定の在るルートの応答ヘッダ。
///
/// 許可のヘッダは要求の `Origin` で変わるので `vary: origin` を付ける（Fetch の「CORS protocol and HTTP caches」。`Origin` の
/// 無い要求・合わない origin への応答にも付けないと、キャッシュがそれを許す origin の要求へ返す）。origin が合えば、上流の
/// 同じ名前を消してから付ける（値が 2 つになるとブラウザは応答を拒む。B-1194）。`access-control-allow-credentials` は、
/// 指定が資格情報を許さない時も消す（残すと、veil の付けた origin の許可と組になって、指定に無い資格情報つきの読み出しを許す）
fn cors_response_headers(c: &CorsCfg, origin: Option<&Bytes>, resp: &mut Vec<(Bytes, Bytes)>) {
    // どの origin も許さない指定は、応答が `Origin` で変わらない
    if !c.allow_any_origin && c.allow_origins.is_empty() {
        return;
    }
    let varies = resp.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case(b"vary")
            && v.split(|&b| b == b',').any(|t| {
                let t = t.trim_ascii();
                t == b"*" || t.eq_ignore_ascii_case(b"origin")
            })
    });
    if !varies {
        resp.push((Bytes::from_static(b"vary"), Bytes::from_static(b"origin")));
    }
    let Some(origin) = origin.filter(|o| c.allows(o)) else {
        return;
    };
    let expose = !c.expose_headers.is_empty();
    resp.retain(|(k, _)| {
        !(k.eq_ignore_ascii_case(b"access-control-allow-origin")
            || k.eq_ignore_ascii_case(b"access-control-allow-credentials")
            || (expose && k.eq_ignore_ascii_case(b"access-control-expose-headers")))
    });
    resp.push((
        Bytes::from_static(b"access-control-allow-origin"),
        origin.clone(),
    ));
    if c.allow_credentials {
        resp.push((
            Bytes::from_static(b"access-control-allow-credentials"),
            Bytes::from_static(b"true"),
        ));
    }
    if expose {
        resp.push((
            Bytes::from_static(b"access-control-expose-headers"),
            c.expose_headers.clone(),
        ));
    }
}

/// 上流のプロトコル（クラスタの設定と下流のプロトコル）。
pub fn upstream_is_h2(cfg: &ClusterCfg, downstream_h2: bool) -> bool {
    match cfg.proto {
        UpstreamProto::Http2 => true,
        UpstreamProto::Http1 => false,
        UpstreamProto::UseDownstream => downstream_h2,
    }
}

/// リトライするか（応答のステータス・gRPC のステータス）。
pub fn retry_on_status(rp: &RetryPolicy, status: u16, grpc: Option<u32>) -> bool {
    (rp.on_5xx && status >= 500)
        || (rp.on_gateway_error && matches!(status, 502..=504))
        || (rp.on_retriable_status && rp.retriable_status_codes.contains(&status))
        || grpc.is_some_and(|g| rp.grpc_codes.contains(&g))
}

/// 要求の相手（観測）を決める: inbound は要求の peer metadata、outbound は応答の peer metadata か EDS の属性。
pub fn peer_workload(
    ctx: &ConnCtx,
    from_request: Option<Arc<super::peer::Workload>>,
    from_response: Option<Arc<super::peer::Workload>>,
    endpoint: Option<&MeshEndpoint>,
) -> Option<Arc<super::peer::Workload>> {
    match ctx.direction {
        // ヘッダが無ければ送信元の IP から（Envoy の workload_discovery と同じ）
        Direction::Inbound => from_request.or_else(|| super::peer::by_ip(ctx.peer.ip())),
        _ => from_response
            .or_else(|| endpoint.and_then(|e| super::peer::cached_endpoint(&e.workload))),
    }
}

/// HTTP の要求 1 件のアクセスログ（設定があるときだけ。`ctx.hcm.access_logs`）。
#[allow(clippy::too_many_arguments)]
pub fn access_log(
    ctx: &ConnCtx,
    req: &ReqView<'_>,
    start: std::time::SystemTime,
    protocol: &str,
    status: u16,
    flag: ResponseFlag,
    bytes_received: u64,
    bytes_sent: u64,
    duration_ms: u64,
    upstream: Option<SocketAddr>,
    cluster: Option<&ClusterCfg>,
    route_name: &str,
    upstream_ms: Option<u64>,
) {
    if ctx.hcm.access_logs.is_empty() {
        return;
    }
    let reqf = |n: &str| req.header(n);
    let respf = |n: &str| -> Option<Bytes> {
        if n == "x-envoy-upstream-service-time" {
            upstream_ms.map(|m| Bytes::from(m.to_string()))
        } else {
            None
        }
    };
    let details = code_details(flag, upstream.is_some());
    let rec = super::accesslog::Record {
        start,
        protocol,
        code: status,
        flags: flag.as_str(),
        details,
        bytes_received,
        bytes_sent,
        duration_ms,
        req: &reqf,
        resp: &respf,
        upstream_host: upstream,
        cluster: cluster.map(|c| c.name.as_str()).unwrap_or(""),
        downstream_local: ctx.orig_dst,
        downstream_remote: Some(ctx.peer),
        sni: ctx.sni.as_deref(),
        route_name,
    };
    super::accesslog::emit(&ctx.hcm.access_logs, &rec);
}

/// この hop のスパンを終える（トレースの設定があり、サンプルしたときだけ送る）。
pub fn finish_span(
    ctx: &ConnCtx,
    f: &Forward,
    req: &ReqView<'_>,
    status: u16,
    cluster: Option<&ClusterCfg>,
) {
    let (Some(t), Some(sp)) = (&ctx.hcm.tracer, &f.span) else {
        return;
    };
    if !sp.sampled {
        return;
    }
    let op = f.route().operation.clone();
    let name = if op.is_empty() {
        String::from_utf8_lossy(req.authority).into_owned()
    } else {
        String::from_utf8_lossy(&op).into_owned()
    };
    let url = format!(
        "{}://{}{}",
        String::from_utf8_lossy(if req.scheme.is_empty() {
            b"http"
        } else {
            req.scheme
        }),
        String::from_utf8_lossy(req.authority),
        String::from_utf8_lossy(req.path)
    );
    let kind = if ctx.direction == Direction::Inbound {
        "SERVER"
    } else {
        "CLIENT"
    };
    let header = |n: &str| req.header(n);
    super::tracing::finish(
        t,
        sp,
        &name,
        kind,
        req.method,
        &url,
        status,
        cluster.map(|c| c.name.as_str()).unwrap_or(""),
        &header,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-1021: Istio のルートの fault は、今までどおり、HCM に fault のフィルタが在る時だけ効く
    #[test]
    fn b1021_route_fault_needs_the_filter_outside_linkerd() {
        use crate::mesh::testing;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let m = |with_filter: bool| {
            let mut m = testing::mesh(testing::Opts {
                direct: Some((200, b"ok")),
                abort: Some(403),
                ..Default::default()
            });
            if !with_filter {
                let hcm = &mut Arc::get_mut(&mut m.ctx).unwrap().hcm;
                Arc::get_mut(hcm).unwrap().filters.clear();
            }
            m
        };
        crate::runtime::block_on(async move {
            for (with_filter, want) in [(true, 403), (false, 200)] {
                let m = m(with_filter);
                let r = testing::h2_request(&m.ctx, b"GET", false).await;
                assert_eq!(r.status, want, "filter: {with_filter}");
            }
        });
    }

    /// B-1022: 直に受けるゲートウェイの回しの判定は、`x-forwarded-proto` を見ない。上流へ送るヘッダの置き換えを通さずに
    /// 確かめる（置き換えはフィルタの前なので、JWT の出力ヘッダや Wasm のフィルタが後で値を付け替えても、回しは外せない）
    #[test]
    fn b1022_edge_decides_tls_from_the_connection_not_the_header() {
        let mut m = crate::mesh::testing::mesh(crate::mesh::testing::Opts::default());
        let ctx = Arc::get_mut(&mut m.ctx).unwrap();
        Arc::get_mut(&mut ctx.hcm).unwrap().use_remote_address = true;
        let declared =
            |v: &'static str| [(Bytes::from_static(XFP), Bytes::from_static(v.as_bytes()))];
        assert!(!arrived_over_tls(ctx, &declared("https")), "plaintext");
        ctx.tls = true;
        assert!(arrived_over_tls(ctx, &declared("http")), "TLS");
    }

    /// B-1022: HTTPS へ回す URL。ホストとして読めない authority・`/` で始まらないパス・ヘッダを分けるバイトは URL にしない
    /// （`/` の無いパスは `https://svc@evil.example` のように別のホストを指せる）
    #[test]
    fn b1022_https_url_is_built_only_from_safe_parts() {
        let url = |authority: &str, path: &str| {
            https_url(authority.as_bytes(), path.as_bytes())
                .map(|u| String::from_utf8(u.to_vec()).unwrap())
        };
        for (authority, path, want) in [
            ("svc", "/", "https://svc/"),
            (
                "a_b.example:8080",
                "/a?x=/&y",
                "https://a_b.example:8080/a?x=/&y",
            ),
            (
                "10.0.0.1",
                "//evil.example",
                "https://10.0.0.1//evil.example",
            ),
            (
                "[2001:db8::1]:80",
                "/%0d%0a",
                "https://[2001:db8::1]/%0d%0a",
            ),
            ("[2001:db8::80]", "/", "https://[2001:db8::80]/"),
            ("[2001:db8::1]:8080", "/", "https://[2001:db8::1]:8080/"),
            ("svc:80", "/a", "https://svc/a"),
            // 落とすのは末尾がちょうど `:80` の時だけ
            ("svc:180", "/", "https://svc:180/"),
            ("svc:080", "/", "https://svc:080/"),
            ("svc", "/\u{e9}?\u{e9}", "https://svc/%C3%A9?%C3%A9"),
        ] {
            assert_eq!(url(authority, path).as_deref(), Some(want));
        }
        for authority in [
            "", ":80", "a:", "a:b", "a:80:80", "a:123456", "a@b", "a/b", "a?b", "a#b", "a\\b",
            "a b", "a:80 ", "a\r\nb", "\u{e9}", "[::1", "[::1]a", "[a]", "[]", "::1", "a[::1]",
        ] {
            assert_eq!(url(authority, "/"), None, "{authority:?}");
        }
        for path in [
            "",
            "*",
            "@evil.example/",
            ".evil.example/",
            "/a\r\nx: 1",
            "/a b",
            "/\0",
            "/\x7f",
            "/\t",
        ] {
            assert_eq!(url("svc", path), None, "{path:?}");
        }
    }

    /// アクセスログ・要求のメトリクスの送ったバイト数は書き手が送る本文（HEAD への応答・1xx・204・304・gRPC の形は 0。
    /// 以前は B-701 の後も本文の大きさを記録した）
    #[test]
    fn body_sent_counts_what_the_writer_sends() {
        let lr = |status| {
            let mut l = LocalReply::new(status, ResponseFlag::NoHealthyUpstream);
            l.body = Bytes::from_static(b"abc");
            l
        };
        assert_eq!(lr(503).body_sent(false, false), 3);
        assert_eq!(lr(503).body_sent(false, true), 0);
        for status in [103, 204, 304] {
            assert_eq!(lr(status).body_sent(false, false), 0, "{status}");
        }
        let mut g = lr(503);
        g.grpc_status = Some(14);
        // gRPC の形（本文は grpc-message に入る）
        assert_eq!(g.body_sent(true, false), 0);
        // gRPC でない要求には本文を送る
        assert_eq!(g.body_sent(false, false), 3);
        // gRPC の要求でも grpc-status の無い応答は本文を送る
        assert_eq!(lr(503).body_sent(true, false), 3);
    }

    fn xff(lines: &[&'static [u8]]) -> Vec<(Bytes, Bytes)> {
        lines
            .iter()
            .map(|v| {
                (
                    Bytes::from_static(b"x-forwarded-for"),
                    Bytes::from_static(v),
                )
            })
            .collect()
    }

    /// B-1071: `X-Forwarded-For` から選ぶ項目（`-` は接続の相手、`?` は評価できない）。段の数 0〜2 と `use_remote_address` の両方
    #[test]
    fn b1071_client_address_selects_one_entry_from_the_right() {
        let peer: std::net::IpAddr = "10.9.9.9".parse().unwrap();
        // 列は (なし, 0), (なし, 1), (なし, 2), (あり, 0), (あり, 1), (あり, 2)
        type Case = (&'static [&'static [u8]], [&'static str; 6]);
        let cases: &[Case] = &[
            (&[], ["-"; 6]),
            (&[b""], ["-"; 6]),
            (&[b" , ,"], ["-"; 6]),
            (&[b"1.1.1.1"], ["1.1.1.1", "-", "-", "-", "1.1.1.1", "-"]),
            (
                &[b"1.1.1.1, 2.2.2.2, 3.3.3.3"],
                ["3.3.3.3", "2.2.2.2", "1.1.1.1", "-", "3.3.3.3", "2.2.2.2"],
            ),
            // 空の項目は数えない
            (
                &[b"1.1.1.1,, 2.2.2.2 , ,\t3.3.3.3,"],
                ["3.3.3.3", "2.2.2.2", "1.1.1.1", "-", "3.3.3.3", "2.2.2.2"],
            ),
            // 複数の行は、書かれた順につないだ 1 つの並び
            (
                &[b"1.1.1.1", b"", b"2.2.2.2,", b"3.3.3.3"],
                ["3.3.3.3", "2.2.2.2", "1.1.1.1", "-", "3.3.3.3", "2.2.2.2"],
            ),
            // 読めない項目は、選んだときだけ効く
            (
                &[b"\xff, 2.2.2.2, 3.3.3.3"],
                ["3.3.3.3", "2.2.2.2", "?", "-", "3.3.3.3", "2.2.2.2"],
            ),
            (
                &[b"1.1.1.1, junk", b"3.3.3.3"],
                ["3.3.3.3", "?", "1.1.1.1", "-", "3.3.3.3", "?"],
            ),
            // ポート・角括弧
            (
                &[b"1.1.1.1:5678, [::2]:443, [::3]"],
                ["::3", "::2", "1.1.1.1", "-", "::3", "::2"],
            ),
            (&[b"::1"], ["::1", "-", "-", "-", "::1", "-"]),
        ];
        for (lines, want) in cases {
            let h = xff(lines);
            let got: Vec<String> = [
                (false, 0),
                (false, 1),
                (false, 2),
                (true, 0),
                (true, 1),
                (true, 2),
            ]
            .into_iter()
            .map(
                |(remote, hops)| match client_address(peer, &h, remote, hops) {
                    Ok(ip) if ip == peer => "-".into(),
                    Ok(ip) => ip.to_string(),
                    Err(Unevaluable) => "?".into(),
                },
            )
            .collect();
            assert_eq!(got, *want, "{lines:?}");
        }
        for bad in [
            &b"1.2.3.4:"[..],
            b"1.2.3.4:99999",
            b"1.2.3.4 5.6.7.8",
            b"[1.2.3.4]",
            b"[::1",
            b"::1]",
            b"[::1]:",
            b"[]",
            b"unknown",
            b"1.2.3",
            b"1.2.3.4\xff",
        ] {
            assert_eq!(forwarded_ip(bad), Err(Unevaluable), "{bad:?}");
        }
    }

    fn loc(r: &RedirectCfg, authority: &str, path: &str, m: &PathMatch) -> String {
        let req = ReqView {
            method: b"GET",
            path: path.as_bytes(),
            authority: authority.as_bytes(),
            headers: &[],
            scheme: b"http",
        };
        let lr = redirect(r, &req, m);
        let v = &lr
            .headers
            .iter()
            .find(|(k, _)| k.as_ref() == b"location")
            .unwrap()
            .1;
        String::from_utf8(v.to_vec()).unwrap()
    }

    fn cfg() -> RedirectCfg {
        RedirectCfg {
            host: None,
            port: None,
            scheme: None,
            path: None,
            prefix_rewrite: None,
            strip_query: false,
            status: 302,
        }
    }

    /// Gateway API の ReplacePrefixMatch（Envoy の prefix_rewrite）は一致した prefix だけを置き換える。
    #[test]
    fn redirect_replaces_only_the_matched_prefix() {
        let mut r = cfg();
        r.prefix_rewrite = Some("/replacement-prefix".into());
        let m = PathMatch::Separated("/original-prefix".into());
        assert_eq!(
            loc(&r, "gw", "/original-prefix/lemon", &m),
            "http://gw/replacement-prefix/lemon"
        );
        assert_eq!(
            loc(&r, "gw", "/original-prefix", &m),
            "http://gw/replacement-prefix"
        );
        assert_eq!(
            loc(&r, "gw", "/original-prefix?a=1", &m),
            "http://gw/replacement-prefix?a=1"
        );
    }

    /// host_redirect だけなら元のポートは引き継がない。既定のポートは書かない。port_redirect は付ける。
    #[test]
    fn redirect_port_follows_envoy() {
        let mut r = cfg();
        r.host = Some("example.org".into());
        assert_eq!(
            loc(&r, "gw:8080", "/x", &PathMatch::Any),
            "http://example.org/x"
        );
        r.port = Some(80);
        assert_eq!(
            loc(&r, "gw:8080", "/x", &PathMatch::Any),
            "http://example.org/x"
        );
        r.port = Some(8443);
        assert_eq!(
            loc(&r, "gw:8080", "/x", &PathMatch::Any),
            "http://example.org:8443/x"
        );
        let mut r = cfg();
        r.path = Some("/y".into());
        assert_eq!(
            loc(&r, "gw:8080", "/x", &PathMatch::Any),
            "http://gw:8080/y"
        );
    }

    /// 名前の別名: `_`・大小文字を混ぜた `_`・`.`（`-` の無い名前は大小文字だけが違う形になる）
    fn aliases(name: &str) -> [String; 3] {
        let mixed: Vec<String> = name
            .split('-')
            .map(|word| {
                let mut c = word.chars();
                c.next()
                    .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                    .unwrap_or_default()
            })
            .collect();
        [
            name.replace('-', "_"),
            mixed.join("_"),
            name.replace('-', "."),
        ]
    }

    /// 似ているが別の名前: 長さが違う物と、区切りの位置に英数字のある物
    fn similar(name: &str) -> Vec<String> {
        let mut v = vec![format!("{name}s")];
        if name.contains('-') {
            v.push(name.replacen('-', "x", 1));
        }
        v
    }

    fn header(name: &str, value: &str) -> (Bytes, Bytes) {
        (
            Bytes::from(name.to_string()),
            Bytes::from(value.to_string()),
        )
    }

    /// 値に `forged` を含むまま残ったヘッダ
    fn forged(headers: &[(Bytes, Bytes)]) -> Vec<String> {
        headers
            .iter()
            .filter(|(_, v)| v.windows(6).any(|w| w == b"forged"))
            .map(|(k, v)| {
                format!(
                    "{}: {}",
                    String::from_utf8_lossy(k),
                    String::from_utf8_lossy(v)
                )
            })
            .collect()
    }

    fn mesh_with(set: impl FnOnce(&mut ConnCtx)) -> crate::mesh::testing::Mesh {
        let mut m = crate::mesh::testing::mesh(Default::default());
        set(Arc::get_mut(&mut m.ctx).unwrap());
        m
    }

    fn hcm_mut(ctx: &mut ConnCtx) -> &mut HttpCm {
        Arc::get_mut(&mut ctx.hcm).unwrap()
    }

    /// `m` の接続とルートで上流へ送るヘッダと、inbound の peer metadata の相手
    fn sent_upstream(
        m: &crate::mesh::testing::Mesh,
        headers: &[(Bytes, Bytes)],
    ) -> (
        Vec<(Bytes, Bytes)>,
        Option<Arc<crate::mesh::peer::Workload>>,
    ) {
        let req = ReqView {
            method: b"GET",
            path: b"/",
            authority: b"a.test",
            headers,
            scheme: b"http",
        };
        match decide(&m.ctx, &req, Default::default(), &mut WasmRan::default()) {
            Decision::Forward(f) => upstream_request_headers(&m.ctx, &f, headers, 1, false, false),
            Decision::Local(lr) => panic!("answered {}", lr.status),
        }
    }

    /// B-1056: veil が消す・付け直す名前の別名は、上流へ送らない（`-` を `_` に直して変数にするアプリは本物と区別できない）
    #[test]
    fn b1056_upstream_drops_aliases_of_the_headers_veil_decides() {
        const ALWAYS: &[&str] = &[
            "x-forwarded-client-cert",
            "x-envoy-peer-metadata",
            "x-envoy-peer-metadata-id",
            "x-envoy-attempt-count",
            "x-forwarded-for",
        ];
        let mut leaked = Vec::new();
        for (linkerd, use_remote_address) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let m = mesh_with(|c| {
                let h = hcm_mut(c);
                h.linkerd = linkerd;
                h.use_remote_address = use_remote_address;
            });
            let own: &[&str] = if linkerd {
                &["l5d-client-id", "l5d-orig-proto"]
            } else {
                &["x-forwarded-proto"]
            };
            for name in ALWAYS.iter().chain(own) {
                let sent: Vec<_> = aliases(name).iter().map(|a| header(a, "forged")).collect();
                let (out, _) = sent_upstream(&m, &sent);
                leaked.extend(
                    forged(&out)
                        .into_iter()
                        .map(|h| format!("linkerd={linkerd} {h}")),
                );
                // 別名は本物の `x-forwarded-proto` の代わりにならない（veil の値を付ける）
                if !linkerd {
                    assert_eq!(
                        crate::mesh::testing::values(&out, "x-forwarded-proto"),
                        [&b"http"[..]],
                        "{name}"
                    );
                }
            }
        }
        assert!(leaked.is_empty(), "{leaked:#?}");
    }

    /// B-1056: 本物の名前の扱いは変わらない。別名の値は本物として読まない（XFCC の付け足し・XFF の足し方・
    /// `x-forwarded-proto`）
    #[test]
    fn b1056_real_names_keep_their_treatment() {
        use crate::mesh::testing::values;
        let m = mesh_with(|c| {
            c.tls = true;
            c.peer_cert_hash = Some("abc".into());
            let h = hcm_mut(c);
            h.xfcc = XfccMode::AppendForward;
            h.use_remote_address = true;
        });
        // 別名は本物の後に置く（本物として読む形なら、後の値が勝つ）
        let (out, _) = sent_upstream(
            &m,
            &[
                header("X-Forwarded-Client-Cert", "Hash=real"),
                header("x_forwarded_client_cert", "Hash=forged"),
                header("X-Forwarded-For", "1.1.1.1"),
                header("x_forwarded_for", "forged"),
                header("X-Forwarded-Proto", "https"),
                header("x_forwarded_proto", "forged"),
                header("x-envoy-attempt-count", "3"),
            ],
        );
        assert_eq!(forged(&out), Vec::<String>::new());
        let xfcc = values(&out, "x-forwarded-client-cert");
        assert!(
            xfcc.len() == 1 && xfcc[0].starts_with(b"Hash=real,") && xfcc[0].ends_with(b"Hash=abc"),
            "{out:?}"
        );
        assert_eq!(
            values(&out, "x-forwarded-for"),
            [&b"1.1.1.1, 127.0.0.1"[..]]
        );
        assert_eq!(values(&out, "x-forwarded-proto"), [&b"https"[..]]);
        assert!(values(&out, "x-envoy-attempt-count").is_empty());

        let m = mesh_with(|c| hcm_mut(c).linkerd = true);
        let (out, _) = sent_upstream(
            &m,
            &[
                header("l5d-client-id", "forged"),
                header("L5d-Orig-Proto", "forged"),
            ],
        );
        assert_eq!(forged(&out), Vec::<String>::new());
    }

    /// B-1056: inbound の相手の属性は、本物の名前の値からだけ読む
    #[test]
    fn b1056_peer_metadata_is_read_from_the_real_names_only() {
        // `peer.rs` の `decodes_envoy_peer_metadata` と同じ値（WORKLOAD_NAME = client）
        const MD: &str = "ChoKCkNMVVNURVJfSUQSDBoKS3ViZXJuZXRlcwp7CgZMQUJFTFMScSpvCg8KA2FwcBIIGgZjbGllbnQKKwofc2VydmljZS5pc3Rpby5pby9jYW5vbmljYWwtbmFtZRIIGgZjbGllbnQKLwojc2VydmljZS5pc3Rpby5pby9jYW5vbmljYWwtcmV2aXNpb24SCBoGbGF0ZXN0CiEKBE5BTUUSGRoXY2xpZW50LTc3NDU5ZDg0NjktbHc3ajgKEwoJTkFNRVNQQUNFEgYaBGRlbW8KRwoFT1dORVISPho8a3ViZXJuZXRlczovL2FwaXMvYXBwcy92MS9uYW1lc3BhY2VzL2RlbW8vZGVwbG95bWVudHMvY2xpZW50ChkKDVdPUktMT0FEX05BTUUSCBoGY2xpZW50";
        let m = mesh_with(|c| hcm_mut(c).peer_metadata = true);
        let peer = |h: &[(Bytes, Bytes)]| sent_upstream(&m, h).1.map(|w| w.name.clone());
        let got = [
            peer(&[header("x_envoy_peer_metadata", MD)]),
            peer(&[
                header("x-envoy-peer-metadata", MD),
                header("x-envoy-peer-metadata-id", "sidecar~b1056"),
            ]),
            // 本物の値が読めない時に、別名の id で、前に読んだ相手を引かない
            peer(&[
                header("x-envoy-peer-metadata", "!"),
                header("x_envoy_peer_metadata_id", "sidecar~b1056"),
            ]),
        ];
        assert_eq!(got, [None, Some("client".to_string()), None]);
    }

    /// B-1056: 長さの違う名前・区切りの位置に英数字のある名前は別名でない。Linkerd でなければ `l5d-*` は書き換えない
    #[test]
    fn b1056_similar_names_are_kept() {
        const NAMES: &[&str] = &[
            "x-forwarded-client-cert",
            "x-envoy-peer-metadata",
            "x-envoy-peer-metadata-id",
            "x-envoy-attempt-count",
            "x-forwarded-for",
            "x-forwarded-proto",
            "l5d-client-id",
            "l5d-orig-proto",
        ];
        for linkerd in [false, true] {
            let m = mesh_with(|c| {
                let h = hcm_mut(c);
                h.linkerd = linkerd;
                h.use_remote_address = true;
            });
            let mut sent: Vec<_> = NAMES
                .iter()
                .flat_map(|n| similar(n))
                .map(|n| header(&n, "kept"))
                .collect();
            if !linkerd {
                sent.extend(aliases("l5d-client-id").iter().map(|a| header(a, "kept")));
                sent.extend(aliases("l5d-orig-proto").iter().map(|a| header(a, "kept")));
            }
            let (out, _) = sent_upstream(&m, &sent);
            let missing: Vec<_> = sent.iter().filter(|h| !out.contains(h)).collect();
            assert!(missing.is_empty(), "linkerd={linkerd} {missing:?}");
        }
    }

    /// B-1056: 直に受ける受け口は、クライアントの書いた転送系のヘッダの別名も捨てる
    #[test]
    fn b1056_edge_drops_aliases_of_forwarding_headers() {
        const NAMES: &[&str] = &[
            "x-forwarded-proto",
            "x-real-ip",
            "forwarded",
            "x-envoy-external-address",
            "x-envoy-internal",
        ];
        let kept: Vec<_> = NAMES
            .iter()
            .flat_map(|n| similar(n))
            .map(|n| header(&n, "kept"))
            .collect();
        let mut h: Vec<_> = NAMES
            .iter()
            .flat_map(|n| aliases(n))
            .map(|a| header(&a, "forged"))
            .collect();
        h.extend(kept.clone());
        replace_forwarding_headers(&mut h, true);
        assert_eq!(forged(&h), Vec::<String>::new());
        let mut want = kept;
        want.push(header("x-forwarded-proto", "https"));
        assert_eq!(h, want);
    }

    /// B-1056: 直に受けない受け口（サイドカー・`numTrustedProxies` が 1 以上）でも、Linkerd でも、転送のヘッダの別名は
    /// 上流へ送らない。本物の名前の扱いは変わらず、似た名前は残る
    #[test]
    fn b1056_aliases_of_forwarding_headers_are_dropped_on_every_listener() {
        const NAMES: &[&str] = &[
            "x-real-ip",
            "x-envoy-external-address",
            "x-envoy-internal",
            "x-forwarded-proto",
        ];
        for (linkerd, use_remote_address, trusted) in [
            (false, false, 0),
            (false, true, 1),
            (true, false, 0),
            (true, true, 1),
        ] {
            let m = mesh_with(|c| {
                let h = hcm_mut(c);
                h.linkerd = linkerd;
                h.use_remote_address = use_remote_address;
                h.xff_num_trusted_hops = trusted;
            });
            assert!(!m.ctx.hcm.is_edge());
            let real: Vec<_> = NAMES.iter().map(|n| header(n, "real")).collect();
            let kept: Vec<_> = NAMES
                .iter()
                .flat_map(|n| similar(n))
                .map(|n| header(&n, "kept"))
                .collect();
            let mut sent: Vec<_> = NAMES
                .iter()
                .flat_map(|n| aliases(n))
                .map(|a| header(&a, "forged"))
                .collect();
            sent.extend(real.clone());
            sent.extend(kept.clone());
            let (out, _) = sent_upstream(&m, &sent);
            let at = format!("linkerd={linkerd} trusted={trusted}");
            assert_eq!(forged(&out), Vec::<String>::new(), "{at}");
            let missing: Vec<_> = real
                .iter()
                .chain(&kept)
                .filter(|h| !out.contains(h))
                .collect();
            assert!(missing.is_empty(), "{at} {missing:?}");
        }
    }
}

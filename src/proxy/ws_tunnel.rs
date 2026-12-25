//! HTTP/2・HTTP/3 の上の WebSocket（拡張 CONNECT。RFC 8441・RFC 9220。F-288）
//!
//! `:method = CONNECT`・`:protocol = websocket` のストリームを受け、上流へ HTTP/1.1 の `Upgrade: websocket` を
//! 張って、ストリームの本文（DATA）と上流の TCP を双方向に中継する。HTTP/2 と HTTP/3 で共有する。
//!
//! - ルーティング・セキュリティの検査は GET として行う（RFC 8441 §5）。Proxy-Wasm の要求ヘッダの段も
//!   HTTP/1.1 の WebSocket と同じく通す。
//! - 上流は常に HTTP/1.1（`use_h2c`・ALPN の h2 の上流でも）。拡張 CONNECT のクライアントは
//!   `Sec-WebSocket-Key` を送らないので、プロキシが作って上流の `Sec-WebSocket-Accept` を検査する。
//!   101 はクライアントへ 200 にする（`Sec-WebSocket-Protocol`・`Sec-WebSocket-Extensions` は残す）。
//!   101 以外は本文ごと返す（2xx は「トンネルができた」と読まれるので 502、本文の区切りが決まらない応答も 502）。
//! - 中継はストリームの要求チャネル（`req_rx`）と上流の読み取り可能を同時に待つ（`futures::join!` を
//!   使わない。F-173）。フロー制御は既存の消費連動（HTTP/2 のウィンドウ補充・HTTP/3 の quiche のクレジット）。
//! - クライアントの END_STREAM・fin は上流の `shutdown(Write)`、上流の正しい終わり（平文の EOF・TLS の close_notify）は
//!   クライアントへの END_STREAM・fin。エラー・close_notify の無い TLS の EOF（F-282）・アイドルの満了
//!   （`websocket_idle_timeout_secs`）・graceful shutdown はストリームのリセット（RST_STREAM(CANCEL)・
//!   H3_REQUEST_CANCELLED。切り詰めを正常な終わりに見せない。B-86）。
//!
//! WebSocket の経路なので、要求ごとの確保（ヘッダの小文字化・中継の断片）は許している（AGENTS.md の
//! ホットパス規則の例外。WebSocket の無い要求は `:protocol` の有無の分岐 1 つだけ）。

use super::*;

/// RFC 6455 §1.3 の GUID
const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// トンネルの要求（HTTP/2・HTTP/3 の要求から作る。疑似ヘッダは別に持つ）
pub(crate) struct TunnelRequest {
    /// `:path`（正規化済み）
    pub(crate) path: Bytes,
    /// `:authority`
    pub(crate) authority: Bytes,
    /// `:protocol`
    pub(crate) protocol: Bytes,
    /// 要求ヘッダの大きさ（復号した後の名前と値の合計。擬似ヘッダを含む。ルートの `max_request_header_size`。B-482）
    pub(crate) header_size: usize,
    /// `:scheme`（`http` か `https`。Proxy-Wasm のゲストに見せる）
    #[cfg(feature = "wasm")]
    pub(crate) scheme: &'static str,
    /// 疑似ヘッダ以外のヘッダ（名前は小文字）
    pub(crate) headers: Vec<(Bytes, Bytes)>,
    /// HTTP/3 のトンネルのクライアントの IP アドレスの文字列（メインループが接続のものを写す。確保しない）。HTTP/2 は
    /// `None`（接続の `H2Client` のものを読む）。読むのは [`TunnelRequest::client_ip`] と HTTP/3 のトンネルのタスクの
    /// アクセスログ（B-562: 接続ごとの状態に置くと、トンネルを開かない HTTP/3 の接続まで払う。要求は [`serve`] に
    /// 貸すので、トンネルの future には 1 つも写さない〈HTTP/3 は箱、HTTP/2 は要求のタスクの future に 1 つ〉）
    #[cfg(feature = "http3")]
    pub(crate) h3_client_ip: Option<crate::http_utils::IpStr>,
    pub(crate) client_addr: SocketAddr,
    /// 平文リスナーの `enable_secure_redirect`（F-200。HTTP/2 だけ）
    pub(crate) redirect_https: Option<u16>,
    /// TLS で受けたか（ハンドラの `Request::is_tls`）
    #[cfg(feature = "handler")]
    pub(crate) tls: bool,
    /// 要求の受信の時刻（HTTP/3 のアクセスログ。HTTP/2 は要求のタスクが書く）
    #[cfg(feature = "http3")]
    pub(crate) start: Instant,
}

impl TunnelRequest {
    /// クライアントの IP アドレスの文字列。HTTP/2 は要求を受けた接続のもの、HTTP/3 は要求に写したもの
    #[inline]
    pub(crate) fn client_ip<'a>(&'a self, out: &'a TunnelOut) -> &'a str {
        match out {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { client, .. } => client.ip(),
            #[cfg(feature = "http3")]
            TunnelOut::H3 { .. } => self.h3_client_ip.as_ref().map_or("", |ip| ip.as_str()),
        }
    }
}

/// 応答の送り先（HTTP/2 のストリームか HTTP/3 のストリーム）。HTTP/2 は要求を受けた接続（クライアントの IP アドレス・
/// Proxy-Wasm の接続の両端。B-562）もここから読む
pub(crate) enum TunnelOut {
    #[cfg(feature = "http2")]
    H2 {
        tx: crate::stream_channel::Sender<H2RespMsg>,
        notify: crate::stream_channel::Notify,
        /// 要求を受けた接続（以前の IP の文字列の `Rc<str>` の代わりに複製する。H3 の側の方が大きいので enum は太らない）
        client: std::rc::Rc<super::h2::H2Client>,
    },
    #[cfg(feature = "http3")]
    H3 {
        tx: crate::http3_stream::RespSender,
        notify: crate::http3_stream::ConnWaker,
    },
}

// B-562: HTTP/3 の側（送り先と接続の起こし手）がいちばん大きい。クライアントの IP アドレスの文字列はここにも接続の状態にも
// 置かず、要求（[`TunnelRequest::h3_client_ip`]）に持つ
#[cfg(all(target_pointer_width = "64", feature = "http3"))]
const _: () = assert!(std::mem::size_of::<TunnelOut>() == 40);

impl TunnelOut {
    /// 要求を受けたプロトコル（上流への要求の `Via`。B-484）
    fn via_proto(&self) -> ViaProto {
        match self {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { .. } => ViaProto::Http2,
            #[cfg(feature = "http3")]
            TunnelOut::H3 { .. } => ViaProto::Http3,
        }
    }

    /// メトリクスのラベル（`veil_proxy_websocket_tunnels{protocol}`）
    fn protocol_label(&self) -> &'static str {
        match self {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { .. } => "h2",
            #[cfg(feature = "http3")]
            TunnelOut::H3 { .. } => "h3",
        }
    }

    /// HTTP/3 のストリームか（ハンドラの `Request::version`）
    #[cfg(feature = "handler")]
    pub(crate) fn is_h3(&self) -> bool {
        match self {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { .. } => false,
            #[cfg(feature = "http3")]
            TunnelOut::H3 { .. } => true,
        }
    }

    /// メインループを起こす（要求の本文を受け取ったのでウィンドウ・クレジットを補充してもらう）
    pub(crate) fn notify(&self) {
        match self {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { notify, .. } => notify.notify(),
            #[cfg(feature = "http3")]
            TunnelOut::H3 { notify, .. } => notify.notify(),
        }
    }

    /// 応答の head を送る（`end` なら本文なし）。`security` の応答ヘッダの方針は呼び出し側でかけてある。
    /// `own_server` が false なら `[server] server_header_enabled` の `server` を付けない。
    pub(crate) async fn head(
        &self,
        status: u16,
        headers: Vec<(Bytes, Bytes)>,
        own_server: bool,
        end: bool,
    ) -> Result<(), ()> {
        match self {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { tx, notify, .. } => {
                let mut headers = headers;
                if own_server {
                    if let Some(g) = get_server_header_guard() {
                        headers.retain(|(n, _)| !n.eq_ignore_ascii_case(b"server"));
                        headers.insert(0, (Bytes::from_static(b"server"), g.value_bytes()));
                    }
                }
                h2_send(
                    tx,
                    notify,
                    H2RespMsg::Head {
                        status,
                        headers,
                        end_stream: end,
                    },
                )
                .await
            }
            #[cfg(feature = "http3")]
            TunnelOut::H3 { tx, notify } => {
                // HTTP/3 のストリームは送り手（`tx`）を捨てたときに fin で閉じるので `end` は要らない
                let _ = end;
                let r = tx
                    .send(crate::http3_stream::RespMsg::Head {
                        status,
                        headers,
                        own_server,
                    })
                    .await
                    .map_err(|_| ());
                notify.notify();
                r
            }
        }
    }

    /// 本文の断片を送る
    pub(crate) async fn body(&self, b: Bytes) -> Result<(), ()> {
        match self {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { tx, notify, .. } => h2_send(tx, notify, H2RespMsg::Body(b)).await,
            #[cfg(feature = "http3")]
            TunnelOut::H3 { tx, notify } => {
                let r = tx
                    .send(crate::http3_stream::RespMsg::Body(b))
                    .await
                    .map_err(|_| ());
                notify.notify();
                r
            }
        }
    }

    /// ストリームをリセットする（HTTP/2: RST_STREAM(CANCEL)、HTTP/3: H3_REQUEST_CANCELLED。head の後）
    pub(crate) async fn reset(&self) {
        match self {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { tx, notify, .. } => {
                let _ = h2_send(
                    tx,
                    notify,
                    H2RespMsg::Reset(http2::Http2ErrorCode::Cancel as u32),
                )
                .await;
            }
            #[cfg(feature = "http3")]
            TunnelOut::H3 { tx, notify } => {
                // head の後の Error はストリームのリセット（H3_REQUEST_CANCELLED）
                let _ = tx
                    .send(crate::http3_stream::RespMsg::Error { status: 502 })
                    .await;
                notify.notify();
            }
        }
    }

    /// 応答のチャネルに空きがある（または閉じた）か
    fn poll_ready(&self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        match self {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { tx, .. } => tx.poll_ready(cx),
            #[cfg(feature = "http3")]
            TunnelOut::H3 { tx, .. } => tx.poll_ready(cx),
        }
    }

    /// エラー応答（本文付き）
    async fn error(&self, status: u16, msg: &'static [u8]) -> (u16, u64) {
        let headers = vec![
            (
                Bytes::from_static(b"content-type"),
                Bytes::from_static(b"text/plain"),
            ),
            (
                Bytes::from_static(b"content-length"),
                Bytes::from(msg.len().to_string()),
            ),
        ];
        if self.head(status, headers, true, false).await.is_ok() {
            let _ = self.body(Bytes::from_static(msg)).await;
        }
        (status, msg.len() as u64)
    }
}

/// 拡張 CONNECT の要求を処理する（HTTP/2・HTTP/3 の要求のタスクから呼ぶ）。戻り値 `(status, 応答のバイト数,
/// 要求のバイト数)`。`status` はアクセスログに書く値（トンネルができたら 200）。要求は借りる（B-562: 値で受けると
/// async fn の引数として future に 2 回置かれ、トンネルの future が要求の大きさの 2 倍太る。要求は呼び出し側の
/// future〈HTTP/2〉か箱〈HTTP/3〉に 1 つだけ置く）。ハンドラのルートでは Proxy-Wasm が書き換えたヘッダに入れ替える
pub(crate) async fn serve(
    req: &mut TunnelRequest,
    req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
    out: TunnelOut,
) -> (u16, u64, u64) {
    // F-200: 平文リスナーの HTTPS リダイレクト（HTTP/2 の通常の要求と同じ）
    if let Some(port) = req.redirect_https {
        let host = std::str::from_utf8(&req.authority).unwrap_or("");
        let location = crate::config::https_redirect_url(
            host,
            std::str::from_utf8(&req.path).unwrap_or("/"),
            port,
        );
        let headers = vec![(Bytes::from_static(b"location"), Bytes::from(location))];
        let _ = out.head(301, headers, true, true).await;
        return (301, 0, 0);
    }

    let (path_wo_query, raw_query) = crate::l7::split_query(&req.path);
    // RFC 8441 §5: ルートの照合・検査は GET の要求として行う。経路の解決用のヘッダは `Vec` へ集めず、配列に並べる
    // （`.await` をまたがない。F-337）
    let route = crate::l7::with_route_headers(
        req.headers.iter().map(|(n, v)| (&n[..], &v[..])),
        |headers_raw| {
            crate::l7::resolve_route(
                &req.authority,
                path_wo_query,
                b"GET",
                headers_raw,
                raw_query,
                &req.client_addr,
                true,
            )
        },
    );
    let Some(route) = route else {
        let r = out.error(404, b"Not Found").await;
        return (r.0, r.1, 0);
    };
    let (prefix, backend) = (&route.prefix, &route.backend);

    // ハンドラのルート（F-262 の WebSocket ハンドラを HTTP/2・HTTP/3 のストリームの上で動かす）
    #[cfg(feature = "handler")]
    if let Backend::Handler(entry, security, modules, comp) = backend {
        let check = check_security(
            security,
            req.client_ip(&out),
            b"GET",
            req.header_size,
            0,
            false,
        );
        if check != SecurityCheckResult::Allowed {
            let r = out.error(check.status_code(), check.message()).await;
            return (r.0, r.1, 0);
        }
        // B-317: ハンドラのルートでも Proxy-Wasm の要求ヘッダの段を通す（HTTP/1.1 の WebSocket と同じ）。
        // 以前は RFC 8441・9220 の拡張 CONNECT だけ Wasm の認可を飛ばしてハンドラを呼んでいた（F16）
        #[cfg(feature = "wasm")]
        let wasm = {
            let mut wasm = match wasm_request_headers(req, modules.as_ref(), &out).await {
                Ok(w) => w,
                Err(r) => return (r.0, r.1, 0),
            };
            if let Some(h) = wasm.headers.take() {
                req.headers = h;
            }
            wasm
        };
        #[cfg(not(feature = "wasm"))]
        let _ = modules;
        let result =
            crate::api::dispatch::serve_extended_connect(req, entry, comp.as_deref(), req_rx, out)
                .await;
        #[cfg(feature = "wasm")]
        crate::wasm::on_request_complete_async(&wasm.modules, result.0).await;
        return result;
    }

    let Backend::Proxy(upstream_group, security, _, _, _, modules) = backend else {
        // WebSocket のトンネルは Proxy のルートだけ（HTTP/1.1 は他のルートへアップグレードを渡さない。B-307）
        let r = out
            .error(
                400,
                b"Bad Request: WebSocket is not supported on this route",
            )
            .await;
        return (r.0, r.1, 0);
    };
    if !req.protocol.eq_ignore_ascii_case(b"websocket") {
        let r = out
            .error(501, b"Not Implemented: unsupported :protocol")
            .await;
        return (r.0, r.1, 0);
    }
    let check = check_security(
        security,
        req.client_ip(&out),
        b"GET",
        req.header_size,
        0,
        false,
    );
    if check != SecurityCheckResult::Allowed {
        let r = out.error(check.status_code(), check.message()).await;
        return (r.0, r.1, 0);
    }

    // Proxy-Wasm の要求ヘッダの段（HTTP/1.1 の WebSocket と同じ。モジュールの無いルートは分岐だけ）
    #[cfg(feature = "wasm")]
    let wasm = match wasm_request_headers(req, modules.as_ref(), &out).await {
        Ok(w) => w,
        Err(r) => return (r.0, r.1, 0),
    };
    #[cfg(not(feature = "wasm"))]
    let _ = modules;
    #[cfg(feature = "wasm")]
    let headers: &[(Bytes, Bytes)] = wasm.headers.as_deref().unwrap_or(&req.headers);
    #[cfg(not(feature = "wasm"))]
    let headers: &[(Bytes, Bytes)] = &req.headers;

    // B-485: Consistent Hash の `header:`・`cookie:` キーも HTTP の要求と同じに見る（Wasm が書き換えた後のヘッダ）
    let Some(server) = upstream_group.select_with_header_fn(req.client_ip(&out), |name| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_ref())
    }) else {
        crate::metrics::record_upstream_connect_error(
            crate::metrics::UpstreamConnectError::NoHealthy,
        );
        crate::logging::log_throttled!(error, "No healthy upstream servers for WebSocket");
        let r = out.error(502, b"Bad Gateway").await;
        // B-504: 要求ヘッダの段を呼んだ要求は、502 で終えるときもログの段を呼ぶ
        #[cfg(feature = "wasm")]
        crate::wasm::on_request_complete_async(&wasm.modules, r.0).await;
        return (r.0, r.1, 0);
    };
    server.acquire();
    let result = proxy_tunnel(
        req,
        headers,
        &server.target,
        upstream_group.tls_profile(),
        security,
        prefix,
        req_rx,
        &out,
    )
    .await;
    server.release();

    #[cfg(feature = "wasm")]
    crate::wasm::on_tunnel_complete_async(&wasm.modules, result.0).await;
    result
}

/// Proxy-Wasm の要求ヘッダの段の結果
#[cfg(feature = "wasm")]
struct WasmPhase {
    /// モジュールが書き換えたヘッダ（書き換えなし・モジュールなしは None）
    headers: Option<Vec<(Bytes, Bytes)>>,
    /// 終わったら `on_request_complete` を呼ぶモジュール（エンジンも持つ。B-501）
    modules: crate::wasm_plugin_config::WasmModules,
}

/// ルートのモジュールの `on_request_headers` を呼ぶ。ローカル応答を返したらそれを送って `Err`。
#[cfg(feature = "wasm")]
async fn wasm_request_headers(
    req: &TunnelRequest,
    modules: Option<&Arc<crate::wasm_plugin_config::ModuleList>>,
    out: &TunnelOut,
) -> Result<WasmPhase, (u16, u64)> {
    let none = || WasmPhase {
        headers: None,
        modules: crate::wasm::empty_wasm_modules(),
    };
    let Some(modules) = modules.filter(|m| !m.is_empty()) else {
        return Ok(none());
    };
    // エンジンのワーカーの写しを要求の並びに持たせる（設定の Guard をトンネルの `.await` へ持ち越さない。B-501）
    let Some(engine) = CURRENT_CONFIG
        .load()
        .wasm_filter_engine
        .as_ref()
        .map(crate::wasm::worker_engine)
    else {
        return Ok(none());
    };
    let modules = crate::wasm_plugin_config::WasmModules::for_request(modules.clone(), engine);
    let Some(engine) = modules.engine() else {
        return Ok(none());
    };
    // B-408: ゲストに見せる `:authority`・`:scheme`・プロトコル（トンネルは上流へ GET の Upgrade として渡す）
    let client_ip: Arc<str> = Arc::from(req.client_ip(out));
    // B-562・B-563: ルートのモジュールのどれかが読める群の値だけ作る
    let attrs = modules.attrs();
    use crate::wasm::attr_group::{DESTINATION, SIZES, SOURCE};
    let info = crate::wasm::RequestInfo {
        authority: Arc::from(std::str::from_utf8(&req.authority).unwrap_or("")),
        scheme: req.scheme,
        protocol: match out {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { .. } => "HTTP/2",
            #[cfg(feature = "http3")]
            TunnelOut::H3 { .. } => "HTTP/3",
        },
        // `request.time`（F-338）。時刻を読まない（実行器が直前に起きた時刻）
        start: crate::runtime::time::coarse_now(),
        // B-562: 接続の両端（同じ接続のほかの要求と同じく、接続ごとに 1 つ作ったものの参照。HTTP/2 は接続のソケットの
        // `getsockname`、HTTP/3 はワーカーが受けているソケットのアドレス）
        conn: (attrs & (SOURCE | DESTINATION) != 0).then(|| match out {
            #[cfg(feature = "http2")]
            TunnelOut::H2 { client, .. } => client.wasm_conn(attrs & DESTINATION != 0),
            #[cfg(feature = "http3")]
            TunnelOut::H3 { notify, .. } => {
                notify.wasm_conn(req.client_addr, crate::http3_server::worker_local_addr())
            }
        }),
        attrs,
    };
    if attrs & SIZES != 0 {
        // B-563: 要求ヘッダの大きさ（擬似ヘッダを含む）。トンネルの中のバイト列は要求の本文として数えない
        modules.set_request_info_and_sizes(
            info,
            crate::wasm::RequestSizes {
                header: u32::try_from(req.header_size).unwrap_or(u32::MAX),
                ..Default::default()
            },
        );
    } else {
        modules.set_request_info(info);
    }
    let headers_vec: Vec<(Vec<u8>, Vec<u8>)> = req
        .headers
        .iter()
        .map(|(n, v)| (n.to_vec(), v.to_vec()))
        .collect();
    let result = engine
        .on_request_headers_with_modules_async(
            &modules,
            Arc::from(std::str::from_utf8(&req.path).unwrap_or("/")),
            Arc::from("GET"),
            headers_vec,
            client_ip,
            // B-320: 拡張 CONNECT のトンネルは本文の段を走らせないので、本文を待つ Pause を決めずに
            // 通さないよう、本文が無いものとして渡す（F57）
            true,
        )
        .await;
    match result {
        crate::wasm::FilterResult::Continue { headers, .. } => Ok(WasmPhase {
            headers: Some(
                headers
                    .into_iter()
                    .map(|(n, v)| (Bytes::from(n.to_ascii_lowercase()), Bytes::from(v)))
                    .collect(),
            ),
            modules,
        }),
        crate::wasm::FilterResult::LocalResponse(resp) => {
            let headers: Vec<(Bytes, Bytes)> = resp
                .headers
                .into_iter()
                .map(|(n, v)| (Bytes::from(n.to_ascii_lowercase()), Bytes::from(v)))
                .collect();
            // 204・304 は本文を送らない（B-737）
            let empty = resp.body.is_empty() || resp.status_code == 204 || resp.status_code == 304;
            let len = if empty { 0 } else { resp.body.len() as u64 };
            if out
                .head(resp.status_code, headers, true, empty)
                .await
                .is_ok()
                && !empty
            {
                let _ = out.body(Bytes::from(resp.body)).await;
            }
            crate::wasm::on_request_complete_async(&modules, resp.status_code).await;
            Err((resp.status_code, len))
        }
    }
}

/// `Sec-WebSocket-Key` と、上流が返すべき `Sec-WebSocket-Accept` を作る
fn ws_key_pair() -> Option<([u8; 24], [u8; 28])> {
    use crate::tls_provider::SecureRandom as _;
    let mut raw = [0u8; 16];
    crate::tls_provider::SystemRandom::new()
        .fill(&mut raw)
        .ok()?;
    let mut key = [0u8; 24];
    base64_into(&raw, &mut key);
    let digest = crate::tls_provider::sha1_legacy(&[&key, WS_GUID]);
    let mut accept = [0u8; 28];
    base64_into(&digest, &mut accept);
    Some((key, accept))
}

/// 標準の base64（パディング付き）を `out`（長さ `src.len().div_ceil(3) * 4`）へ書く
fn base64_into(src: &[u8], out: &mut [u8]) {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for (c, o) in src.chunks(3).zip(out.chunks_mut(4)) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        o[0] = T[(n >> 18) as usize & 63];
        o[1] = T[(n >> 12) as usize & 63];
        o[2] = if c.len() > 1 {
            T[(n >> 6) as usize & 63]
        } else {
            b'='
        };
        o[3] = if c.len() > 2 {
            T[n as usize & 63]
        } else {
            b'='
        };
    }
}

/// 上流へ送る HTTP/1.1 のアップグレードの要求を組む
fn build_upgrade_request(
    target: &ProxyTarget,
    final_path: &str,
    key: &[u8],
    headers: &[(Bytes, Bytes)],
    security: &SecurityConfig,
    added: &AddedHeaders,
) -> Vec<u8> {
    let mut r = request_buf_get(1024);
    r.extend_from_slice(b"GET ");
    r.extend_from_slice(final_path.as_bytes());
    r.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    r.extend_from_slice(target.host.as_bytes());
    if !target.is_default_port() {
        r.push(b':');
        let mut port_buf = itoa::Buffer::new();
        r.extend_from_slice(port_buf.format(target.port).as_bytes());
    }
    r.extend_from_slice(
        b"\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: ",
    );
    r.extend_from_slice(key);
    r.extend_from_slice(b"\r\n");
    // 鍵・版はこちらが付けた。`te`・`content-length` 等のホップバイホップは `write_h1_forward_headers` が落とす
    write_h1_forward_headers(
        &mut r,
        headers
            .iter()
            .filter(|(n, _)| {
                !n.eq_ignore_ascii_case(b"sec-websocket-key")
                    && !n.eq_ignore_ascii_case(b"sec-websocket-version")
                    && !n.eq_ignore_ascii_case(b"sec-websocket-accept")
                    && !n.eq_ignore_ascii_case(b"te")
            })
            .map(|(n, v)| (n.as_ref(), v.as_ref())),
        security,
        added,
    );
    r.extend_from_slice(b"\r\n");
    r
}

/// 上流の応答のヘッダをクライアント向け（HTTP/2・HTTP/3。名前は小文字）にする。ホップバイホップと
/// `Sec-WebSocket-Accept`（ハンドシェイクはプロキシで終わる）を落とし、ルートの応答ヘッダの方針をかける
/// （B-307 の HTTP/1.1 と同じ）。`tunnel` なら本文の長さのヘッダも落とす（200 の後はトンネルのバイト列）。
fn client_headers(
    raw_head: &[u8],
    security: &SecurityConfig,
    tunnel: bool,
) -> (Vec<(Bytes, Bytes)>, Option<Bytes>, bool) {
    let mut storage = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut storage);
    let mut out: Vec<(Bytes, Bytes)> = Vec::new();
    let mut accept = None;
    let mut upgrade_ws = false;
    if resp.parse(raw_head).is_err() {
        return (out, None, false);
    }
    for h in resp.headers.iter() {
        let name = h.name.as_bytes();
        if name.eq_ignore_ascii_case(b"sec-websocket-accept") {
            accept = Some(Bytes::copy_from_slice(h.value.trim_ascii()));
            continue;
        }
        if name.eq_ignore_ascii_case(b"upgrade") {
            upgrade_ws |= h
                .value
                .split(|&b| b == b',')
                .any(|t| t.trim_ascii().eq_ignore_ascii_case(b"websocket"));
            continue;
        }
        if name.eq_ignore_ascii_case(b"connection")
            || name.eq_ignore_ascii_case(b"keep-alive")
            || name.eq_ignore_ascii_case(b"proxy-connection")
            || name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"te")
            || (tunnel && name.eq_ignore_ascii_case(b"content-length"))
            || !is_valid_header_name(name)
            || !is_valid_header_value(h.value)
        {
            continue;
        }
        out.push((
            Bytes::from(name.to_ascii_lowercase()),
            Bytes::copy_from_slice(h.value),
        ));
    }
    security.apply_response_headers(&mut out);
    (out, accept, upgrade_ws)
}

/// 上流へ接続してハンドシェイクし、中継する
#[allow(clippy::too_many_arguments)]
async fn proxy_tunnel(
    req: &TunnelRequest,
    headers: &[(Bytes, Bytes)],
    target: &ProxyTarget,
    tls_profile: crate::upstream_tls::TlsProfile,
    security: &SecurityConfig,
    prefix: &[u8],
    req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
    out: &TunnelOut,
) -> (u16, u64, u64) {
    let connect_timeout = Duration::from_secs(security.backend_connect_timeout_secs);
    let addr = target.conn_addr();
    let tcp = match timeout(connect_timeout, connect_target(target, addr.as_str())).await {
        Ok(Ok(s)) => {
            let _ = s.set_nodelay(true);
            s
        }
        Ok(Err(e)) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Error,
            );
            crate::logging::log_throttled!(error, "WebSocket proxy connect error: {}", e);
            let r = out.error(502, b"Bad Gateway").await;
            return (r.0, r.1, 0);
        }
        Err(_) => {
            let r = out.error(504, b"Gateway Timeout").await;
            return (r.0, r.1, 0);
        }
    };
    if target.use_tls {
        let connector = crate::config::tls_connector(tls_profile);
        let mut tls = match timeout(connect_timeout, connector.connect(tcp, &target.host)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                crate::metrics::record_upstream_connect_error(
                    crate::metrics::UpstreamConnectError::Tls,
                );
                crate::logging::log_throttled!(error, "WebSocket TLS connect error: {}", e);
                let r = out.error(502, b"Bad Gateway").await;
                return (r.0, r.1, 0);
            }
            Err(_) => {
                let r = out.error(504, b"Gateway Timeout").await;
                return (r.0, r.1, 0);
            }
        };
        handshake_and_relay(
            req, headers, target, security, prefix, &mut tls, req_rx, out,
        )
        .await
    } else {
        let mut tcp = tcp;
        handshake_and_relay(
            req, headers, target, security, prefix, &mut tcp, req_rx, out,
        )
        .await
    }
}

/// 上流のアップグレードの要求を送り、応答を返す。101 なら 200 を返して中継する。
#[allow(clippy::too_many_arguments)]
async fn handshake_and_relay<B: RelayIo>(
    req: &TunnelRequest,
    headers: &[(Bytes, Bytes)],
    target: &ProxyTarget,
    security: &SecurityConfig,
    prefix: &[u8],
    backend: &mut B,
    req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
    out: &TunnelOut,
) -> (u16, u64, u64) {
    let Some((key, expected_accept)) = ws_key_pair() else {
        let r = out.error(500, b"Internal Server Error").await;
        return (r.0, r.1, 0);
    };
    let path_str = std::str::from_utf8(&req.path).unwrap_or("/");
    let final_path = ws_upstream_path(target, path_str, prefix);
    let added = expanded_added_headers(
        security,
        req.client_ip(out),
        &req.authority,
        path_str,
        out.via_proto(),
    );
    let request = build_upgrade_request(target, &final_path, &key, headers, security, &added);

    let (write_res, returned) = match timeout(WRITE_TIMEOUT, backend.write_all(request)).await {
        Ok(r) => r,
        Err(_) => {
            let r = out.error(504, b"Gateway Timeout").await;
            return (r.0, r.1, 0);
        }
    };
    request_buf_put(returned);
    if write_res.is_err() {
        let r = out.error(502, b"Bad Gateway").await;
        return (r.0, r.1, 0);
    }

    // 上流の応答の head を読む（B-17: 無応答の上流に待たせない）
    let mut response_buf = Vec::with_capacity(4096);
    let parsed = loop {
        let buf = buf_get();
        let (res, mut buf) = match timeout(BACKEND_HEADER_TIMEOUT, backend.read(buf)).await {
            Ok(r) => r,
            Err(_) => {
                let r = out.error(504, b"Gateway Timeout").await;
                return (r.0, r.1, 0);
            }
        };
        let n = match res {
            Ok(n) if n > 0 => n,
            _ => {
                buf_put(buf);
                let r = out.error(502, b"Bad Gateway").await;
                return (r.0, r.1, 0);
            }
        };
        buf.set_valid_len(n);
        response_buf.extend_from_slice(buf.as_valid_slice());
        buf_put(buf);
        // 101 以外の 1xx は最終の応答ではない（B-307）
        crate::http_utils::drain_interim_responses(&mut response_buf);
        if let Some(p) = parse_http_response(&response_buf) {
            break p;
        }
        if response_buf.len() > MAX_HEADER_SIZE
            || crate::http_utils::response_head_invalid(&response_buf)
        {
            let r = out.error(502, b"Bad Gateway").await;
            return (r.0, r.1, 0);
        }
    };
    let status = parsed.status_code;
    let own_server = !security.removes_response_header(b"server");
    let rest = Bytes::copy_from_slice(&response_buf[parsed.header_len..]);

    if status == 101 {
        let (resp_headers, accept, upgrade_ws) =
            client_headers(&response_buf[..parsed.header_len], security, true);
        // 上流が本当に WebSocket へ切り替えたか（鍵はプロキシが作った）
        if !upgrade_ws || accept.as_deref() != Some(&expected_accept[..]) {
            debug!("WebSocket upstream returned an invalid Sec-WebSocket-Accept");
            let r = out.error(502, b"Bad Gateway").await;
            return (r.0, r.1, 0);
        }
        if out
            .head(200, resp_headers, own_server, false)
            .await
            .is_err()
        {
            return (0, 0, 0);
        }
        let early = rest.len() as u64;
        if !rest.is_empty() && out.body(rest).await.is_err() {
            return (200, 0, 0);
        }
        let idle = security.websocket_poll_config().idle_timeout;
        let (down, up) = relay(req_rx, out, backend, idle).await;
        return (200, early + down, up);
    }

    // アップグレードしなかった: 応答を本文ごと返す。2xx は「トンネルができた」と読まれるので 502（RFC 8441 §5）。
    // 本文の区切りが決まらない応答（食い違う Content-Length・Transfer-Encoding との併記。B-1076）も、中継せずに 502
    // （RFC 9112 §6.3。上流の接続はこの関数から戻ると閉じる）
    if (200..300).contains(&status) || parsed.framing_invalid {
        let r = out.error(502, b"Bad Gateway").await;
        return (r.0, r.1, 0);
    }
    let (resp_headers, _, _) = client_headers(&response_buf[..parsed.header_len], security, false);
    let no_body = (100..200).contains(&status) || status == 204 || status == 304;
    if out
        .head(status, resp_headers, own_server, no_body)
        .await
        .is_err()
        || no_body
    {
        return (status, 0, 0);
    }
    let sent = forward_body(backend, out, parsed, rest).await;
    (status, sent, 0)
}

/// アップグレードしなかった応答の本文を返す（`Content-Length`・chunked・接続の終わりまで）。
/// chunked は本文だけを取り出して送る（HTTP/2・HTTP/3 には chunked が無い）。
async fn forward_body<B: RelayIo>(
    backend: &mut B,
    out: &TunnelOut,
    parsed: ParsedResponse,
    rest: Bytes,
) -> u64 {
    enum Framing {
        Length(u64),
        Chunked(crate::http_utils::ChunkedDecoder),
        UntilClose,
        Done,
    }
    let mut chunked_out = Vec::new();
    let mut sent = 0u64;
    let mut framing = if parsed.is_chunked {
        Framing::Chunked(crate::http_utils::ChunkedDecoder::new(0))
    } else if let Some(cl) = parsed.content_length {
        // 長さ 0 は本文が無いので、ここで終える（読むと、接続を開いたままの上流では期限まで待ってリセットしていた）。
        // 見出しと一緒に届いた余りのバイトも送らない
        if cl == 0 {
            return sent;
        }
        Framing::Length(cl as u64)
    } else {
        Framing::UntilClose
    };
    let mut pending = rest;
    loop {
        if !pending.is_empty() {
            let data = std::mem::take(&mut pending);
            let (piece, next) = match framing {
                Framing::Length(left) => {
                    let take = (left.min(data.len() as u64)) as usize;
                    let next = if left <= data.len() as u64 {
                        Framing::Done
                    } else {
                        Framing::Length(left - data.len() as u64)
                    };
                    (data.slice(..take), next)
                }
                Framing::Chunked(mut d) => {
                    // 本文の部分だけを取り出す（フレーミングのバイトは捨てる）
                    chunked_out.clear();
                    let mut input = &data[..];
                    let mut next = None;
                    while !input.is_empty() {
                        let span = d.next_data_span(input);
                        chunked_out.extend_from_slice(
                            &input[span.data_start..span.data_start + span.data_len],
                        );
                        // 打ち切った本文は、正しい終わりにしない（今の緩い解析・上限なしでは起きない）
                        if span.limit_exceeded {
                            out.reset().await;
                            return sent;
                        }
                        if span.complete {
                            next = Some(Framing::Done);
                            break;
                        }
                        if span.consumed == 0 {
                            break;
                        }
                        input = &input[span.consumed..];
                    }
                    (
                        Bytes::copy_from_slice(&chunked_out),
                        next.unwrap_or(Framing::Chunked(d)),
                    )
                }
                other => (data, other),
            };
            framing = next;
            if !piece.is_empty() {
                sent += piece.len() as u64;
                if out.body(piece).await.is_err() {
                    return sent;
                }
            }
        }
        if matches!(framing, Framing::Done) {
            return sent;
        }
        let buf = buf_get();
        let (res, mut buf) = match timeout(READ_TIMEOUT, backend.read(buf)).await {
            Ok(r) => r,
            Err(_) => {
                out.reset().await;
                return sent;
            }
        };
        match res {
            Ok(n) if n > 0 => {
                buf.set_valid_len(n);
                pending = Bytes::copy_from_slice(buf.as_valid_slice());
                buf_put(buf);
            }
            res => {
                buf_put(buf);
                // 途中で切れた本文を、正常な終わりに見せない。終わりになるのは、接続の終わりで決まる本文の、正しい EOF
                // （平文の FIN・TLS の close_notify）だけ（F-282・B-1070）
                let complete = matches!(res, Ok(0))
                    && matches!(framing, Framing::UntilClose)
                    && backend.eof_was_clean();
                if !complete {
                    out.reset().await;
                }
                return sent;
            }
        }
    }
}

/// 中継の待ちの結果
enum Ev {
    /// クライアントのデータ（None は要求の終わり）
    Client(Option<Bytes>),
    /// 上流が読み取り可能（またはエラー。読み取りで確かめる）
    Upstream,
}

/// 上流の読み取り可能の待ちを起こした印（起きていない待ちを poll し直さない。F-173: reactor で
/// `poll(2)` を空打ちしない）
struct UpWaker {
    woken: std::sync::atomic::AtomicBool,
    parent: futures::task::AtomicWaker,
}

impl std::task::Wake for UpWaker {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.woken.store(true, std::sync::atomic::Ordering::Release);
        self.parent.wake();
    }
}

/// アイドルの上限が無いときの 1 回の待ちの長さ（満了したら待ち直す）
const RELAY_WAIT_CHUNK: Duration = Duration::from_secs(3600);

/// ストリームと上流の双方向の中継。戻り値 `(上流→クライアントのバイト数, クライアント→上流のバイト数)`。
///
/// 要求のチャネルと上流の読み取り可能を同時に待つ。上流は応答のチャネルに空きがあるときだけ読む
/// （クライアントが読まなければ上流の TCP のウィンドウで止まる）。上流の正しい EOF（`eof_was_clean`）は
/// `out` を閉じて END_STREAM・fin にし、エラー・close_notify の無い EOF・アイドルの満了・graceful shutdown はストリームの
/// リセットにする。
async fn relay<B: RelayIo>(
    mut req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
    out: &TunnelOut,
    backend: &mut B,
    idle_timeout: Option<Duration>,
) -> (u64, u64) {
    use std::future::Future;
    use std::sync::atomic::Ordering;
    use std::task::{Context, Poll};

    let _tunnel = crate::metrics::websocket_tunnel_opened(out.protocol_label());
    let up_flag = std::sync::Arc::new(UpWaker {
        woken: std::sync::atomic::AtomicBool::new(true),
        parent: futures::task::AtomicWaker::new(),
    });
    let up_waker = std::task::Waker::from(up_flag.clone());
    let wait = idle_timeout.unwrap_or(RELAY_WAIT_CHUNK);
    let mut down = 0u64;
    let mut up = 0u64;
    loop {
        let buffered = backend.has_buffered_read_data();
        let started = std::time::Instant::now();
        let ev = {
            let rx = req_rx.as_ref();
            let tcp = backend.relay_tcp();
            up_flag.woken.store(true, Ordering::Relaxed);
            let mut readable = std::pin::pin!(tcp.readable_confirmed());
            let waiting = std::future::poll_fn(|cx: &mut Context<'_>| {
                if let Some(rx) = rx {
                    if let Poll::Ready(item) = rx.poll_recv(cx) {
                        return Poll::Ready(Ev::Client(item));
                    }
                }
                // 応答のチャネルに空きがあるときだけ上流を読む
                if out.poll_ready(cx).is_pending() {
                    return Poll::Pending;
                }
                if buffered {
                    return Poll::Ready(Ev::Upstream);
                }
                up_flag.parent.register(cx.waker());
                if up_flag.woken.swap(false, Ordering::AcqRel)
                    && readable
                        .as_mut()
                        .poll(&mut Context::from_waker(&up_waker))
                        .is_ready()
                {
                    return Poll::Ready(Ev::Upstream);
                }
                Poll::Pending
            });
            crate::runtime::time::timeout_idle(wait, true, waiting).await
        };
        match ev {
            Ok(Ev::Client(Some(data))) => {
                // 受け取った分のウィンドウ・クレジットを返してもらう
                out.notify();
                let n = data.len() as u64;
                if data.is_empty() {
                    continue;
                }
                match timeout(WRITE_TIMEOUT, backend.write_all(data)).await {
                    Ok((Ok(_), _)) => up += n,
                    _ => {
                        out.reset().await;
                        return (down, up);
                    }
                }
            }
            Ok(Ev::Client(None)) => {
                let finished = req_rx.as_ref().is_some_and(|r| r.is_finished());
                req_rx = None;
                if !finished {
                    // クライアントがストリームをリセットした・接続が切れた
                    let _ = backend.relay_tcp().shutdown(std::net::Shutdown::Both);
                    return (down, up);
                }
                // END_STREAM・fin: 上流へ送信の終わりを伝え、上流の残りを返し続ける
                backend.close_write().await;
            }
            Ok(Ev::Upstream) => {
                let buf = buf_get();
                let (res, mut buf) = match timeout(wait, backend.read(buf)).await {
                    Ok(r) => r,
                    Err(_) => {
                        out.reset().await;
                        return (down, up);
                    }
                };
                match res {
                    // 上流が正しく閉じた: `out` を閉じて END_STREAM・fin（TCP の FIN に当たる。RFC 8441 §4）。TLS は
                    // close_notify を受けた EOF だけ（F-282）。平文は常に真
                    Ok(0) if backend.eof_was_clean() => {
                        buf_put(buf);
                        return (down, up);
                    }
                    // 誤りと、close_notify の無い EOF（切り詰めかもしれない。kTLS は、読み直しが RST の誤りを消した後の
                    // 読みもここへ来る。B-1050）
                    Ok(0) | Err(_) => {
                        buf_put(buf);
                        out.reset().await;
                        return (down, up);
                    }
                    Ok(n) => {
                        buf.set_valid_len(n);
                        let data = Bytes::copy_from_slice(buf.as_valid_slice());
                        buf_put(buf);
                        down += n as u64;
                        if out.body(data).await.is_err() {
                            return (down, up);
                        }
                    }
                }
            }
            Err(_) => {
                // 上限が無く、満了まで待った（graceful shutdown ではない）なら待ち直す
                if idle_timeout.is_none() && started.elapsed() >= wait {
                    continue;
                }
                debug!("WebSocket tunnel idle or shutting down; resetting the stream");
                out.reset().await;
                return (down, up);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // ランタイムを起こせない環境（io_uring を拒むビルドのサンドボックス）では飛ばす（B-1097）
    #[cfg(all(feature = "http2", unix))]
    use crate::pool::idle_tls_test_util::runtime_available;

    /// [`relay`] か [`forward_body`] が応答の送り先へ送ったもの（本文と、リセットしたか）
    #[cfg(all(feature = "http2", unix))]
    #[derive(Clone, Copy, Debug)]
    enum Pump {
        Tunnel,
        /// 101 以外の応答の本文（見出し）
        Body(&'static [u8]),
    }

    /// 試験の送り先（HTTP/2 のストリーム）と、その受け口
    #[cfg(all(feature = "http2", unix))]
    fn h2_sink() -> (TunnelOut, crate::stream_channel::Receiver<H2RespMsg>) {
        let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(8);
        let out = TunnelOut::H2 {
            tx,
            notify: crate::stream_channel::Notify::new(),
            client: std::rc::Rc::new(crate::proxy::h2::H2Client::new(
                "127.0.0.1",
                SocketAddr::from(([127, 0, 0, 1], 1)),
                -1,
            )),
        };
        (out, rx)
    }

    /// `up` を `pump` の形で中継し、送り先が受け取った本文と、リセットの有無を返す
    #[cfg(all(feature = "http2", unix))]
    fn pumped<B: RelayIo + 'static>(pump: Pump, mut up: B) -> (Vec<u8>, bool) {
        crate::runtime::block_on(async move {
            let (out, rx) = h2_sink();
            let started = std::time::Instant::now();
            match pump {
                Pump::Tunnel => {
                    relay(None, &out, &mut up, Some(Duration::from_secs(60))).await;
                }
                Pump::Body(head) => {
                    let parsed = parse_http_response(head).expect("head");
                    forward_body(&mut up, &out, parsed, Bytes::new()).await;
                }
            }
            // 期限（アイドル・読み取り）によるリセットを、終わり方によるリセットと取り違えない
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{pump:?}: waited {:?}",
                started.elapsed()
            );
            drop(out);
            let (mut data, mut reset) = (Vec::new(), false);
            while let Some(msg) = rx.recv().await {
                match msg {
                    H2RespMsg::Body(b) => data.extend_from_slice(&b),
                    H2RespMsg::Reset(_) => reset = true,
                    _ => panic!("unexpected message"),
                }
            }
            (data, reset)
        })
    }

    /// 接続の終わりで決まる本文の見出し
    #[cfg(all(feature = "http2", unix))]
    const UNTIL_CLOSE: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\r\n";

    /// ユーザー空間の TLS の上流が `frame` を送り、`close_notify` を送る（か送らない）で閉じた接続
    #[cfg(all(feature = "http2", unix))]
    fn tls_closed(close_notify: bool) -> crate::pool::ClientTls {
        use crate::pool::idle_tls_test_util as util;
        use std::io::Write;
        let (client, mut server, _) = util::handshake(0);
        server.writer().write_all(b"frame").unwrap();
        if close_notify {
            server.send_close_notify();
        }
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        let (ours, mut peer) = util::plain_pair();
        peer.write_all(&wire).unwrap();
        drop(peer);
        crate::pool::ClientTls::for_test(ours, client)
    }

    /// 平文の上流が `frame` を送って FIN で閉じた接続
    #[cfg(all(feature = "http2", unix))]
    fn plain_closed() -> TcpStream {
        plain_closed_with(b"frame")
    }

    /// 平文の上流が `wire` を送って FIN で閉じた接続
    #[cfg(all(feature = "http2", unix))]
    fn plain_closed_with(wire: &[u8]) -> TcpStream {
        use std::io::Write;
        let (ours, mut peer) = crate::pool::idle_tls_test_util::plain_pair();
        peer.write_all(wire).unwrap();
        ours
    }

    /// 長さつきの本文の見出し（本文は 10 バイト）
    #[cfg(all(feature = "http2", unix))]
    const LENGTH_10: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 10\r\n\r\n";

    /// chunked の本文の見出し
    #[cfg(all(feature = "http2", unix))]
    const CHUNKED: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nTransfer-Encoding: chunked\r\n\r\n";

    /// 長さ 10 のチャンクの、5 バイトまで（[`CHUNKED`] の後に送ると、本文の途中で切れる）
    #[cfg(all(feature = "http2", unix))]
    const HALF_CHUNK: &[u8] = b"a\r\nframe";

    /// B-1050: トンネルを正しい終わりにするのは、平文の EOF と、close_notify を受けた TLS の EOF だけ
    #[cfg(all(feature = "http2", unix))]
    #[test]
    fn b1050_tunnel_ends_cleanly_only_after_close_notify() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let frame = || b"frame".to_vec();
        assert_eq!(
            pumped(Pump::Tunnel, plain_closed()),
            (frame(), false),
            "plain"
        );
        assert_eq!(
            pumped(Pump::Tunnel, tls_closed(true)),
            (frame(), false),
            "TLS with close_notify"
        );
        assert_eq!(
            pumped(Pump::Tunnel, tls_closed(false)),
            (frame(), true),
            "TLS without close_notify"
        );
    }

    /// B-1070: 101 以外の応答の、接続の終わりで決まる本文も同じ
    #[cfg(all(feature = "http2", unix))]
    #[test]
    fn b1070_close_delimited_body_ends_cleanly_only_after_close_notify() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let frame = || b"frame".to_vec();
        let pump = Pump::Body(UNTIL_CLOSE);
        assert_eq!(pumped(pump, plain_closed()), (frame(), false), "plain");
        assert_eq!(
            pumped(pump, tls_closed(true)),
            (frame(), false),
            "TLS with close_notify"
        );
        assert_eq!(
            pumped(pump, tls_closed(false)),
            (frame(), true),
            "TLS without close_notify"
        );
    }

    /// 長さつき・chunked の本文が途中で終わったら、平文の EOF でも close_notify を受けた EOF でもリセット
    #[cfg(all(feature = "http2", unix))]
    #[test]
    fn b1070_length_and_chunked_bodies_cut_short_are_reset() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let frame = || b"frame".to_vec();
        for (head, wire) in [(LENGTH_10, &b"frame"[..]), (CHUNKED, HALF_CHUNK)] {
            let pump = Pump::Body(head);
            assert_eq!(
                pumped(pump, plain_closed_with(wire)),
                (frame(), true),
                "{pump:?}: plain EOF"
            );
        }
        assert_eq!(
            pumped(Pump::Body(LENGTH_10), tls_closed(true)),
            (frame(), true),
            "TLS with close_notify"
        );
    }

    /// 見出しと同じ読みで届いた、本文の終わりより後ろのバイトは送らない
    #[cfg(all(feature = "http2", unix))]
    #[test]
    fn b1070_surplus_after_the_body_is_not_sent() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let run = |head: &'static [u8], rest: &'static [u8]| {
            crate::runtime::block_on(async move {
                let (mut up, _peer) = crate::pool::idle_tls_test_util::plain_pair();
                let (out, rx) = h2_sink();
                let parsed = parse_http_response(head).expect("head");
                forward_body(&mut up, &out, parsed, Bytes::from_static(rest)).await;
                drop(out);
                let mut data = Vec::new();
                while let Some(msg) = rx.recv().await {
                    match msg {
                        H2RespMsg::Body(b) => data.extend_from_slice(&b),
                        _ => panic!("unexpected message"),
                    }
                }
                String::from_utf8(data).unwrap()
            })
        };
        let five = run(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 5\r\n\r\n",
            b"earlySURPLUS",
        );
        let zero = run(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n",
            b"SURPLUS",
        );
        let chunked = run(CHUNKED, b"5\r\nearly\r\n0\r\n\r\nSURPLUS");
        assert_eq!(
            (five.as_str(), zero.as_str(), chunked.as_str()),
            ("early", "", "early")
        );
    }

    /// B-1076: 101 以外の応答の本文の区切りが決まらない（値の違う Content-Length の 2 行）なら、中継せずに 502。
    /// 上流の本文は送らない（RFC 9112 §6.3）
    #[cfg(all(feature = "http2", unix))]
    #[test]
    fn b1076_non101_reply_with_conflicting_lengths_is_502() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        use std::io::Write;
        let (mut up, mut peer) = crate::pool::idle_tls_test_util::plain_pair();
        peer.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nearly!",
        )
        .unwrap();
        // 上流の要求は受け取れるまま、応答の側だけ閉じる（中継してしまっても、期限まで待たない）
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let req = TunnelRequest {
            path: Bytes::from_static(b"/ws"),
            authority: Bytes::from_static(b"a.example"),
            protocol: Bytes::from_static(b"websocket"),
            header_size: 0,
            #[cfg(feature = "wasm")]
            scheme: "https",
            headers: Vec::new(),
            #[cfg(feature = "http3")]
            h3_client_ip: None,
            client_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
            redirect_https: None,
            #[cfg(feature = "handler")]
            tls: true,
            #[cfg(feature = "http3")]
            start: Instant::now(),
        };
        crate::runtime::block_on(async move {
            let (out, rx) = h2_sink();
            let target = ProxyTarget::parse("http://127.0.0.1:9000").unwrap();
            let security = SecurityConfig::default();
            let (status, _, _) =
                handshake_and_relay(&req, &[], &target, &security, b"", &mut up, None, &out).await;
            drop(out);
            let (mut head, mut data) = (0, Vec::new());
            while let Some(msg) = rx.recv().await {
                match msg {
                    H2RespMsg::Head { status, .. } => head = status,
                    H2RespMsg::Body(b) => data.extend_from_slice(&b),
                    _ => panic!("unexpected message"),
                }
            }
            assert_eq!(
                (status, head, String::from_utf8_lossy(&data).as_ref()),
                (502, 502, "Bad Gateway")
            );
        });
    }

    /// `Content-Length: 0` の 101 以外の応答は、上流が接続を開いたままでも、読まずに正しく終える
    #[cfg(all(feature = "http2", unix))]
    #[test]
    fn b1070_empty_body_with_length_zero_ends_without_reading() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let (ours, _peer) = crate::pool::idle_tls_test_util::plain_pair();
        let pump = Pump::Body(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(pumped(pump, ours), (Vec::new(), false));
    }

    /// B-1050・B-1070: 上流のデータの直後の RST は、平文でも kTLS でもストリームのリセット。kTLS の close_notify の無い
    /// FIN もリセットで、close_notify を受けた終わりだけが正しい終わり
    #[cfg(all(feature = "http2", feature = "ktls", target_os = "linux"))]
    #[test]
    fn b1050_b1070_ktls_and_plain_reset_after_data_is_a_reset() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        use crate::ktls_rustls::b1050_reset_tests::{
            closed_with_unread, plain_reset_with_unread, Closing, Sent,
        };
        let frame = || b"frame".to_vec();
        let ktls = |close_notify, closing| {
            let sent = Sent {
                tickets: 0,
                records: &[b"frame"],
                close_notify,
            };
            closed_with_unread(sent, closing)
        };
        // 長さつき・chunked の本文の途中の読みの誤り
        for (head, wire) in [(LENGTH_10, &b"frame"[..]), (CHUNKED, HALF_CHUNK)] {
            let pump = Pump::Body(head);
            assert_eq!(
                pumped(pump, plain_reset_with_unread(wire)),
                (frame(), true),
                "{pump:?}: plain reset"
            );
        }
        for pump in [Pump::Tunnel, Pump::Body(UNTIL_CLOSE)] {
            assert_eq!(
                pumped(pump, plain_reset_with_unread(b"frame")),
                (frame(), true),
                "{pump:?}: plain reset"
            );
            for (close_notify, closing, reset) in [
                (false, Closing::Reset, true),
                (false, Closing::Fin, true),
                (true, Closing::Fin, false),
            ] {
                let Some(up) = ktls(close_notify, closing) else {
                    return;
                };
                assert_eq!(
                    pumped(pump, up),
                    (frame(), reset),
                    "{pump:?}: kTLS close_notify={close_notify} {closing:?}"
                );
            }
        }
    }

    /// RFC 6455 §1.3 の例: 鍵 `dGhlIHNhbXBsZSBub25jZQ==` の Accept は `s3pPLMBiTxaQ9kYGzzhZRbK+xOo=`
    #[test]
    fn accept_key_matches_rfc6455_example() {
        let key = b"dGhlIHNhbXBsZSBub25jZQ==";
        let digest = crate::tls_provider::sha1_legacy(&[key, WS_GUID]);
        let mut accept = [0u8; 28];
        base64_into(&digest, &mut accept);
        assert_eq!(&accept, b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        let mut k = [0u8; 24];
        base64_into(b"the sample nonce", &mut k);
        assert_eq!(&k, key);
    }

    #[test]
    fn key_pair_is_random_and_consistent() {
        let (k1, a1) = ws_key_pair().unwrap();
        let (k2, _) = ws_key_pair().unwrap();
        assert_ne!(k1, k2);
        let digest = crate::tls_provider::sha1_legacy(&[&k1, WS_GUID]);
        let mut a = [0u8; 28];
        base64_into(&digest, &mut a);
        assert_eq!(a, a1);
    }

    #[test]
    fn upgrade_request_has_our_key_and_drops_client_handshake_fields() {
        let target = ProxyTarget::parse("http://127.0.0.1:9000").unwrap();
        let headers = vec![
            (
                Bytes::from_static(b"sec-websocket-key"),
                Bytes::from_static(b"evil"),
            ),
            (
                Bytes::from_static(b"sec-websocket-version"),
                Bytes::from_static(b"13"),
            ),
            (
                Bytes::from_static(b"sec-websocket-protocol"),
                Bytes::from_static(b"chat"),
            ),
            (
                Bytes::from_static(b"origin"),
                Bytes::from_static(b"https://a.example"),
            ),
        ];
        let security = SecurityConfig::default();
        let added = expanded_added_headers(
            &security,
            "127.0.0.1",
            b"a.example",
            "/ws/x",
            ViaProto::Http11,
        );
        let r = build_upgrade_request(&target, "/x", b"KEY", &headers, &security, &added);
        let s = String::from_utf8(r).unwrap();
        assert!(
            s.starts_with("GET /x HTTP/1.1\r\nHost: 127.0.0.1:9000\r\n"),
            "{s}"
        );
        assert!(s.contains("Upgrade: websocket\r\n"));
        assert!(s.contains("Sec-WebSocket-Key: KEY\r\n"));
        assert!(!s.contains("evil"));
        assert_eq!(
            s.matches("Sec-WebSocket-Version").count() + s.matches("sec-websocket-version").count(),
            1
        );
        assert!(s.contains("sec-websocket-protocol: chat\r\n"));
        assert!(s.ends_with("\r\n\r\n"));
    }

    #[test]
    fn client_headers_keep_subprotocol_and_drop_hop_by_hop() {
        let raw = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Accept: abc\r\nSec-WebSocket-Protocol: chat\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\
Content-Length: 0\r\nX-Powered-By: php\r\n\r\n";
        let security = SecurityConfig {
            remove_response_headers: vec!["X-Powered-By".to_string()],
            ..Default::default()
        };
        let (h, accept, ws) = client_headers(raw, &security, true);
        assert!(ws);
        assert_eq!(accept.as_deref(), Some(&b"abc"[..]));
        let names: Vec<&[u8]> = h.iter().map(|(n, _)| n.as_ref()).collect();
        assert_eq!(
            names,
            vec![
                &b"sec-websocket-protocol"[..],
                &b"sec-websocket-extensions"[..]
            ]
        );
    }

    /// F-316: ハンドラの upgrade の `Upgraded::into_tokio_io()` は、HTTP/2・HTTP/3 の拡張 CONNECT のストリームでも動く。
    /// `run_on_stream` に渡したストリームの上で、tokio の I/O のエコーが要求の本文の断片を応答の本文へ返す。`shutdown` で
    /// ストリームを終える（応答の送り先を閉じる＝END_STREAM・fin）
    #[cfg(all(feature = "handler", feature = "tokio-compat"))]
    #[test]
    fn tokio_io_echo_on_extended_connect_streams() {
        #[cfg(all(veil_rt_uring, target_os = "linux"))]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            return;
        }
        /// tokio の `AsyncRead`・`AsyncWrite` の上で、読んだ分を書き返して、読み終えたら送信側を閉じる
        fn echo_upgrade() -> crate::api::upgrade::UpgradeFn {
            let mut resp =
                crate::api::response::Response::switching_protocols("x-echo", |up| async move {
                    use crate::tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut io = up.into_tokio_io();
                    let mut buf = [0u8; 5];
                    loop {
                        let n = io.read(&mut buf).await.expect("read");
                        if n == 0 {
                            break;
                        }
                        io.write_all(&buf[..n]).await.expect("write");
                    }
                    io.shutdown().await.expect("shutdown");
                });
            resp.upgrade.take().expect("upgrade").on_upgrade
        }
        const PARTS: [&[u8]; 3] = [b"hello ", b"over extended ", b"CONNECT"];
        const WANT: &[u8] = b"hello over extended CONNECT";
        crate::runtime::block_on(async {
            #[cfg(feature = "http2")]
            {
                let (req_tx, req_rx) = crate::stream_channel::channel::<Bytes>(8);
                let (resp_tx, resp_rx) = crate::stream_channel::channel::<H2RespMsg>(8);
                let out = TunnelOut::H2 {
                    tx: resp_tx,
                    notify: crate::stream_channel::Notify::new(),
                    client: std::rc::Rc::new(crate::proxy::h2::H2Client::new(
                        "127.0.0.1",
                        SocketAddr::from(([127, 0, 0, 1], 1)),
                        -1,
                    )),
                };
                crate::runtime::spawn(crate::api::upgrade::run_on_stream(
                    echo_upgrade(),
                    Some(req_rx),
                    out,
                    "127.0.0.1".to_string(),
                ));
                for p in PARTS {
                    assert!(req_tx.send(Bytes::from_static(p)).await.is_ok());
                }
                req_tx.finish();
                let mut echoed = Vec::new();
                while let Some(msg) = resp_rx.recv().await {
                    match msg {
                        H2RespMsg::Body(b) => echoed.extend_from_slice(&b),
                        _ => panic!("HTTP/2: only body fragments are expected"),
                    }
                }
                assert_eq!(echoed, WANT, "HTTP/2");
            }
            #[cfg(feature = "http3")]
            {
                use std::cell::RefCell;
                use std::collections::VecDeque;
                use std::rc::Rc;
                let (req_tx, req_rx) = crate::stream_channel::channel::<Bytes>(8);
                let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(8);
                let out = TunnelOut::H3 {
                    tx: resp_tx,
                    notify: crate::http3_stream::ConnWaker::new(
                        Rc::new(quiche::ConnectionId::from_vec(vec![1, 2, 3, 4])),
                        Rc::new(RefCell::new(VecDeque::new())),
                        crate::stream_channel::Notify::new(),
                    ),
                };
                crate::runtime::spawn(crate::api::upgrade::run_on_stream(
                    echo_upgrade(),
                    Some(req_rx),
                    out,
                    "127.0.0.1".to_string(),
                ));
                for p in PARTS {
                    assert!(req_tx.send(Bytes::from_static(p)).await.is_ok());
                }
                req_tx.finish();
                let mut echoed = Vec::new();
                while let Some(msg) = resp_rx.recv().await {
                    match msg {
                        crate::http3_stream::RespMsg::Body(b) => echoed.extend_from_slice(&b),
                        _ => panic!("HTTP/3: only body fragments are expected"),
                    }
                }
                assert_eq!(echoed, WANT, "HTTP/3");
            }
        });
    }

    /// B-562: トンネルのクライアントの IP アドレスの文字列は、HTTP/2 は要求を受けた接続（`H2Client`）、HTTP/3 は要求に
    /// 写したもの（接続の状態には置かない）から読む
    #[cfg(all(feature = "http2", feature = "http3"))]
    #[test]
    fn tunnel_client_ip_comes_from_the_h2_connection_or_the_h3_request() {
        let req = |h3_client_ip: Option<&str>| TunnelRequest {
            path: Bytes::from_static(b"/ws"),
            authority: Bytes::from_static(b"example.com"),
            protocol: Bytes::from_static(b"websocket"),
            header_size: 0,
            #[cfg(feature = "wasm")]
            scheme: "https",
            headers: Vec::new(),
            h3_client_ip: h3_client_ip.map(|ip| crate::http_utils::IpStr::new(ip.parse().unwrap())),
            client_addr: SocketAddr::from(([192, 0, 2, 9], 9)),
            redirect_https: None,
            #[cfg(feature = "handler")]
            tls: true,
            start: Instant::now(),
        };
        let (tx, _rx) = crate::stream_channel::channel::<H2RespMsg>(1);
        let out = TunnelOut::H2 {
            tx,
            notify: crate::stream_channel::Notify::new(),
            client: std::rc::Rc::new(crate::proxy::h2::H2Client::new(
                "192.0.2.7",
                SocketAddr::from(([192, 0, 2, 7], 1)),
                -1,
            )),
        };
        assert_eq!(req(None).client_ip(&out), "192.0.2.7");
        let (tx, _rx) = crate::http3_stream::resp_channel(1);
        let out = TunnelOut::H3 {
            tx,
            notify: crate::http3_stream::ConnWaker::new(
                std::rc::Rc::new(quiche::ConnectionId::from_vec(vec![1, 2, 3, 4])),
                std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::new())),
                crate::stream_channel::Notify::new(),
            ),
        };
        assert_eq!(req(Some("2001:db8::7")).client_ip(&out), "2001:db8::7");
        assert_eq!(req(None).client_ip(&out), "");
    }
}

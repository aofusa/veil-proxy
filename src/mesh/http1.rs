//! メッシュの HTTP/1.1（F-219）。下流の 1 接続をキープアライブで処理し、要求ごとにルートを選んで上流へ送る。
//!
//! - 本文はストリーミングで転送する（Content-Length・chunked はそのまま中継し、chunked は終端だけを走査）。
//! - リトライ（Envoy の `retry_policy`）は、本文を全部受け取っている（本文が無いか、最初の読み取りに収まった）
//!   要求だけ。上流へ本文を流し始めた後は行わない。
//! - WebSocket（`Upgrade`）は 101 を返した後に両方向の転送へ切り替える。
//! - 上流が HTTP/2（クラスタの設定）なら多重化接続のストリームで送り、HTTP/1.1 の応答に直して返す。

use super::httpcore::{self, LogError, ResponseFlag};
use super::l7::{self, ConnCtx, Decision, Forward, LocalReply, ReqView};
use super::limits::{Limits, Over};
use super::model::UnderscoreNames;
use super::upstream::{self, Alpn, UpIo};
use crate::http_utils::{ChunkedDecoder, ChunkedFeedResult, ChunkedState};
use crate::runtime::handle::AsRawFd;
use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt, BufferedReadState};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use std::cell::Cell;
use std::io;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_HEADERS: usize = 100;
pub(super) const MAX_HEAD_BYTES: usize = 60 * 1024;
const READ_CHUNK: usize = 16 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(3600);
/// リトライのために手元に置ける本文の上限（Envoy の per_request_buffer_limit の既定に近い）
const RETRY_BODY_LIMIT: usize = 64 * 1024;
/// 本文の続きが届かないまま待つ上限
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// 上流への本文の送りが失敗した後に、届いている応答を待つ上限（B-778）。失敗した後のソケットは、届いている分か誤りをすぐ返す
const UNSENT_REPLY_WAIT: Duration = Duration::from_secs(1);
/// 本文を読み残したまま中継した応答の後、下流を閉じる前に届く分を読み捨てる時間の上限（B-778）
const UNREAD_LINGER: Duration = Duration::from_secs(1);

/// 本文の区切り。chunked は、上流へ中継するトレーラの名前の扱いを中身で持つ（`Allow` = 確かめない。応答は常に `Allow`）。
/// chunked かだけを見る時は `is_chunked` を使う
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    None,
    Length(u64),
    /// 要求の `Reject`・`Drop` は、`_` を含む名前のトレーラを断る・除く（`check_trailers`）
    Chunked(UnderscoreNames),
    /// 応答だけ: 接続が閉じるまで
    UntilClose,
}

const _: () = assert!(core::mem::size_of::<Framing>() == 16);

impl Framing {
    /// 要求の本文が chunked なら、上流へ中継するトレーラの名前の扱いを置く
    pub(super) fn check_trailers(&mut self, names: UnderscoreNames) {
        if let Framing::Chunked(n) = self {
            *n = names;
        }
    }

    #[inline]
    fn is_chunked(self) -> bool {
        matches!(self, Framing::Chunked(_))
    }
}

/// 下流の 1 接続を処理する。
pub async fn serve<S>(mut io: S, initial: Vec<u8>, mut ctx: Arc<ConnCtx>)
where
    S: AsyncReadRent
        + AsyncWriteRentExt
        + AsRawFd
        + BufferedReadState
        + super::tcp::RelayIo
        + super::tcp::CloseWrite
        + Unpin
        + 'static,
{
    let mut acc = BytesMut::from(&initial[..]);
    loop {
        // 要求のヘッダを読む
        let head_end = loop {
            if let Some(i) = memchr::memmem::find(&acc, b"\r\n\r\n") {
                break i + 4;
            }
            if acc.len() > MAX_HEAD_BYTES {
                let _ = write_local(
                    &mut io,
                    &LocalReply::new(431, ResponseFlag::None),
                    false,
                    false,
                    &ctx,
                    true,
                )
                .await;
                return;
            }
            let idle = acc.is_empty();
            if idle && super::state::state().is_draining(ctx.direction) {
                return;
            }
            let wait = if idle {
                IDLE_TIMEOUT
            } else {
                Duration::from_secs(60)
            };
            match read_more(&mut io, &mut acc, wait).await {
                Ok(true) => {}
                _ => return,
            }
        };
        // LDS の更新で設定が変わっていれば選び直す（HTTP でなくなったら閉じる）
        ctx = match ctx.refreshed() {
            Some(c) => c,
            None => return,
        };
        let head = acc.split_to(head_end).freeze();
        let mut hbuf = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut req = httparse::Request::new(&mut hbuf);
        let parsed = req.parse(&head);
        if !matches!(parsed, Ok(httparse::Status::Complete(_))) {
            let _ = write_local(
                &mut io,
                &LocalReply::new(400, ResponseFlag::None),
                false,
                false,
                &ctx,
                true,
            )
            .await;
            return;
        }
        let mut method = sub(&head, req.method.unwrap_or("GET").as_bytes());
        let raw_target = sub(&head, req.path.unwrap_or("/").as_bytes());
        // B-315: 要求先は origin 形式にしてから正規化・RBAC・JWT・ルートの照合と上流の要求行に使う
        // （データプレーンの HTTP/1.1 と同じ。RFC 9112 §3.2）。絶対形式（`GET http://x/admin`）をそのまま
        // 使うと `/admin` の DENY・notPaths に合わず、上流は `/admin` として処理していた（F1・F2）。
        // authority は絶対形式のものを使う（RFC 9112 §3.2.2）
        let (mut path, target_authority) =
            match crate::http_utils::origin_form_target(&method, &raw_target) {
                Some(r) if r.start == 0 => (raw_target, None),
                Some(r) => {
                    let scheme_len = if raw_target[..7].eq_ignore_ascii_case(b"http://") {
                        7
                    } else {
                        8
                    };
                    let auth = raw_target.slice(scheme_len..r.start);
                    (raw_target.slice(r), Some(auth))
                }
                None => {
                    let _ = write_local(
                        &mut io,
                        &LocalReply::new(400, ResponseFlag::None),
                        false,
                        method.as_ref() == b"HEAD",
                        &ctx,
                        true,
                    )
                    .await;
                    return;
                }
            };
        let http10 = req.version == Some(0);
        let Some(ReqHeadScan {
            mut headers,
            mut authority,
            mut framing,
            mut keep_alive,
            upgrade,
            expect_continue,
        }) = scan_request_headers(&head, req.headers, http10)
        else {
            let _ = write_local(
                &mut io,
                &LocalReply::new(400, ResponseFlag::None),
                false,
                method.as_ref() == b"HEAD",
                &ctx,
                true,
            )
            .await;
            return;
        };
        if let Some(a) = target_authority {
            for (k, v) in headers.iter_mut() {
                if k.as_ref() == b"host" {
                    *v = a.clone();
                }
            }
            authority = a;
        }
        // 要求が WebSocket へのアップグレードを求めているか。通すかは、ルートを決めた後に決める（B-1193）
        let upgrade = upgrade
            && headers
                .iter()
                .any(|(k, v)| k.as_ref() == b"upgrade" && v.eq_ignore_ascii_case(b"websocket"));
        if super::state::state().is_draining(ctx.direction) {
            keep_alive = false;
        }
        super::stats::DOWNSTREAM_RQ_TOTAL.fetch_add(1, Ordering::Relaxed);
        // クライアントの要求が HEAD か。応答の区切りはクライアントが送ったメソッドで決まるので、Wasm のフィルタが
        // `:method` を書き換える前に取る（B-701）
        let head_req = method.as_ref() == b"HEAD";
        let filtered = l7::request_filters(
            &ctx,
            &mut l7::ReqParts {
                method: &mut method,
                path: &mut path,
                authority: &mut authority,
                headers: &mut headers,
                scheme: if ctx.tls { b"https" } else { b"http" },
                eos: matches!(framing, Framing::None | Framing::Length(0)),
                framing: Some(&mut framing),
            },
        )
        .await;
        // B-746: フィルタが `upgrade` を消したアップグレードの要求は、普通の要求として上流へ渡す（`connection` も渡さない）。
        // 見る条件は走査と同じ（値が websocket）。フィルタの替えた値は、ホストが元の行へ戻す
        #[cfg(feature = "wasm")]
        let upgrade = upgrade
            && headers
                .iter()
                .any(|(k, v)| k.as_ref() == b"upgrade" && v.eq_ignore_ascii_case(b"websocket"));
        let view = ReqView {
            method: &method,
            path: &path,
            authority: &authority,
            headers: &headers,
            scheme: if ctx.tls { b"https" } else { b"http" },
        };
        let start = Instant::now();
        let start_sys = if ctx.hcm.access_logs.is_empty() {
            std::time::UNIX_EPOCH
        } else {
            std::time::SystemTime::now()
        };
        let proto: &str = if http10 { "HTTP/1.0" } else { "HTTP/1.1" };
        let is_grpc = view.is_grpc();
        let req_body_len = match framing {
            Framing::Length(n) => n,
            Framing::None | Framing::Chunked(_) | Framing::UntilClose => 0,
        };
        let decision = match filtered {
            // 要求の段を通った Wasm のフィルタは、ルートを選んだ後のローカル応答も応答ヘッダの段で見る（B-646）
            Ok((jwt, mut ran)) => match l7::decide(&ctx, &view, jwt, &mut ran) {
                Decision::Local(lr) => {
                    Decision::Local(l7::local_reply_filters(&ran, lr, is_grpc).await)
                }
                d => d,
            },
            Err(lr) => Decision::Local(lr),
        };
        match decision {
            Decision::Local(lr) => {
                // 本文は読み捨てる（キープアライブを保つ）
                let ok = discard_body(&mut io, &mut acc, framing).await.is_ok();
                let keep = keep_after_local(&lr, keep_alive && ok);
                let wrote = write_local(&mut io, &lr, is_grpc, head_req, &ctx, !keep)
                    .await
                    .is_ok();
                // 送った本文のバイト数（HEAD・204・304 と gRPC の形は 0。書けなければ 0。B-701 の見直し）
                let sent = if wrote {
                    lr.body_sent(is_grpc, head_req)
                } else {
                    0
                };
                let keep = keep && wrote;
                let labels = ctx.labels(None, None, is_grpc);
                if ctx.stats {
                    super::stats::record_request(
                        &labels,
                        lr.status,
                        lr.grpc_status,
                        lr.flag,
                        start.elapsed().as_secs_f64() * 1000.0,
                        req_body_len,
                        sent,
                    );
                }
                l7::access_log(
                    &ctx,
                    &view,
                    start_sys,
                    proto,
                    lr.status,
                    lr.flag,
                    req_body_len,
                    sent,
                    start.elapsed().as_millis() as u64,
                    None,
                    None,
                    "",
                    None,
                );
                if !keep {
                    return;
                }
            }
            Decision::Forward(f) => {
                if let Some(d) = f.delay {
                    crate::runtime::time::sleep(d).await;
                }
                if expect_continue {
                    let _ = io
                        .write_all(b"HTTP/1.1 100 Continue\r\n\r\n".to_vec())
                        .await;
                }
                // B-1193: 通すかは、ルートの `upgrade_configs` の websocket の指定、無ければ HCM の値。通さない要求は
                // `upgrade` を渡さない普通の要求にする（`upstream_request_headers` の `keep_upgrade`）
                let upgrade = upgrade && f.action.websocket.unwrap_or(ctx.hcm.websocket);
                // `origin` を引くのは、応答のヘッダに使う CORS の指定が在る時だけ（B-1223）
                let origin = f.cors.as_ref().and_then(|_| view.header("origin"));
                let r = forward(
                    &mut io,
                    &mut acc,
                    &ctx,
                    &f,
                    &method,
                    &path,
                    &authority,
                    &headers,
                    framing,
                    keep_alive,
                    upgrade,
                    is_grpc,
                    head_req,
                    origin.as_ref(),
                )
                .await;
                let mut labels = ctx.labels(r.peer.clone(), r.svc.clone(), is_grpc);
                if ctx.direction != super::model::Direction::Inbound {
                    labels.peer_principal = r.up_principal.clone();
                }
                if ctx.stats {
                    super::stats::record_request(
                        &labels,
                        r.status,
                        r.grpc,
                        r.flag,
                        start.elapsed().as_secs_f64() * 1000.0,
                        r.req_bytes,
                        r.resp_bytes,
                    );
                }
                l7::access_log(
                    &ctx,
                    &view,
                    start_sys,
                    proto,
                    r.status,
                    r.flag,
                    r.req_bytes,
                    r.resp_bytes,
                    start.elapsed().as_millis() as u64,
                    r.upstream,
                    r.cluster.as_deref(),
                    &f.route().name,
                    r.upstream_ms,
                );
                l7::finish_span(&ctx, &f, &view, r.status, r.cluster.as_deref());
                #[cfg(feature = "mesh-linkerd")]
                if ctx.hcm.linkerd {
                    super::linkerd::metrics::record_http(
                        &ctx,
                        &super::linkerd::metrics::HttpDone {
                            view: &view,
                            upstream: r.upstream,
                            status: r.status,
                            grpc: r.grpc,
                            latency: start.elapsed(),
                            resp_bytes: r.resp_bytes,
                            ep_labels: r.ep_labels.as_deref(),
                            server_id: r.server_id.as_deref(),
                        },
                    );
                }
                if !r.keep_alive {
                    if r.unread {
                        Box::pin(discard_until_closed(&mut io)).await;
                    }
                    return;
                }
            }
        }
    }
}

fn sub(head: &Bytes, part: &[u8]) -> Bytes {
    if part.is_empty() {
        return Bytes::new();
    }
    let start = part.as_ptr() as usize - head.as_ptr() as usize;
    head.slice(start..start + part.len())
}

/// 要求のヘッダを走査した結果。
struct ReqHeadScan {
    headers: Vec<(Bytes, Bytes)>,
    authority: Bytes,
    framing: Framing,
    keep_alive: bool,
    upgrade: bool,
    expect_continue: bool,
}

/// 要求のヘッダを走査する（名前は小文字にして `head` の切り出しで持つ）。400 にする要求は `None`。
///
/// B-315: 本文の区切りが曖昧な要求（CL と TE の両方・複数の CL・最後が chunked でない TE・不正な CL）は
/// 400 にする。接続を使い回す上流へそのまま送ると、veil と上流で要求の切れ目が食い違う（F13）。
/// B-384: Host が複数ある要求も 400（RFC 9112 §3.2）。最後の Host で経路・RBAC を決めて全部を上流へ
/// 送ると、最初の Host を使う上流では許可していない仮想ホストに届く。
fn scan_request_headers(
    head: &Bytes,
    fields: &[httparse::Header<'_>],
    http10: bool,
) -> Option<ReqHeadScan> {
    let mut headers: Vec<(Bytes, Bytes)> = Vec::with_capacity(fields.len() + 8);
    let mut authority = Bytes::new();
    let mut framing = Framing::None;
    let mut te_chunked = false;
    let mut keep_alive = !http10;
    let mut upgrade = false;
    let mut expect_continue = false;
    let mut bad_framing = false;
    let mut hosts = 0u32;
    for h in fields.iter() {
        let name = Bytes::from(h.name.to_ascii_lowercase());
        let value = sub(head, h.value);
        match name.as_ref() {
            b"host" => {
                hosts += 1;
                authority = value.clone();
            }
            b"content-length" => match crate::http_utils::parse_content_length(&value) {
                // B-315: 数字だけを受ける（`+5` 等を上流と違う長さで読まない）
                Some(n) => framing = Framing::Length(n),
                None => bad_framing = true,
            },
            b"transfer-encoding" => {
                if value.windows(7).any(|w| w.eq_ignore_ascii_case(b"chunked")) {
                    te_chunked = true;
                }
            }
            b"connection" => {
                if value.windows(5).any(|w| w.eq_ignore_ascii_case(b"close")) {
                    keep_alive = false;
                }
                if value
                    .windows(10)
                    .any(|w| w.eq_ignore_ascii_case(b"keep-alive"))
                    && http10
                {
                    keep_alive = true;
                }
                if value.windows(7).any(|w| w.eq_ignore_ascii_case(b"upgrade")) {
                    upgrade = true;
                }
            }
            b"expect" => expect_continue = value.eq_ignore_ascii_case(b"100-continue"),
            _ => {}
        }
        headers.push((name, value));
    }
    if bad_framing
        || hosts > 1
        || crate::http_utils::classify_request_framing(
            headers.iter().map(|(k, v)| (k.as_ref(), v.as_ref())),
        )
        .is_err()
    {
        return None;
    }
    if te_chunked {
        framing = Framing::Chunked(UnderscoreNames::Allow);
    }
    Some(ReqHeadScan {
        headers,
        authority,
        framing,
        keep_alive,
        upgrade,
        expect_continue,
    })
}

/// 送信の側を閉じ（TLS は close_notify の後に FIN）、下流が閉じるか [`UNREAD_LINGER`] が過ぎるまで読み捨てる（B-778）。
/// 未読を残して閉じると RST になり、書いた応答のうちまだ送り終えていない分が捨てられる
#[cold]
#[inline(never)]
async fn discard_until_closed<S: AsyncReadRent + super::tcp::CloseWrite>(io: &mut S) {
    let drain = async {
        io.close_write().await;
        // close_notify を送った後のユーザー空間の TLS は、復号せずにソケットを直に読む（B-687）
        if let Some(socket) = io.socket_under_user_space_tls() {
            discard_all(socket).await;
            return;
        }
        discard_all(io).await;
    };
    let _ = crate::runtime::timeout(UNREAD_LINGER, drain).await;
}

async fn discard_all<S: AsyncReadRent>(io: &mut S) {
    let mut buf = BytesMut::new();
    while let Ok(true) = read_more(io, &mut buf, UNREAD_LINGER).await {
        buf.clear();
    }
}

/// 読めたら true、EOF・エラー・期限切れは false。
async fn read_more<S: AsyncReadRent>(
    io: &mut S,
    acc: &mut BytesMut,
    wait: Duration,
) -> io::Result<bool> {
    let buf: Vec<u8> = Vec::with_capacity(READ_CHUNK);
    match crate::runtime::timeout(wait, io.read(buf)).await {
        Ok((Ok(0), _)) => Ok(false),
        Ok((Ok(n), buf)) => {
            acc.extend_from_slice(&buf[..n]);
            Ok(true)
        }
        Ok((Err(e), _)) => Err(e),
        Err(_) => Ok(false),
    }
}

/// ローカル応答を書く（gRPC の要求には Trailers-Only 相当で grpc-status を返す）。`head_req` はクライアントの要求が HEAD か
/// （フィルタが書き換える前の値。クライアントはそれで応答を区切る）。HEAD への応答は GET と同じヘッダ（`content-length` は
/// 本文の大きさ）で本文を送らない。1xx・204 は長さも本文も、304 は本文を送らない（[`httpcore::local_content_length`]）。
// B-701: 以前はどの要求・ステータスにも本文を書いた。HEAD の要求を続けたキープアライブの接続では、本文が次の要求の応答の
// 前に残り、応答の列がずれていた（プラグインのローカル応答の本文に要求の中身が入れば、次の応答の形を相手が決められた）
async fn write_local<S: AsyncWriteRentExt>(
    io: &mut S,
    lr: &LocalReply,
    is_grpc: bool,
    head_req: bool,
    ctx: &ConnCtx,
    close: bool,
) -> io::Result<()> {
    // プラグインが閉じるよう求めた応答（B-736。呼び出し側も応答の後に閉じる: `keep_after_local`）
    let close = close || lr.close_requested();
    #[cfg(feature = "wasm")]
    if lr.complete_headers {
        let (r, _) = io
            .write_all(complete_local(lr, is_grpc, head_req, ctx, close))
            .await;
        return r.map(|_| ());
    }
    let mut b = BytesMut::with_capacity(256 + lr.body.len());
    let grpc = is_grpc && lr.grpc_status.is_some();
    status_line(&mut b, if grpc { 200 } else { lr.status });
    // メッシュが作った応答のヘッダ（`location`・`www-authenticate`・CORS の `access-control-*`）。`content-length`・
    // `content-type` は無い（プラグインの応答は Wasm のフィルタを通して `complete_headers` で来る。B-646 の第 6 段）
    for (k, v) in &lr.headers {
        put_header(&mut b, k, v);
    }
    let mut send_body = false;
    if let Some(g) = lr.grpc_status.filter(|_| grpc) {
        let mut it = itoa::Buffer::new();
        put_header(&mut b, b"content-type", b"application/grpc");
        put_header(&mut b, b"grpc-status", it.format(g).as_bytes());
        put_header(&mut b, b"grpc-message", &lr.body);
        put_header(&mut b, b"content-length", b"0");
    } else if let Some(n) = httpcore::local_content_length(lr.status, lr.body.len()) {
        let mut it = itoa::Buffer::new();
        put_header(&mut b, b"content-length", it.format(n).as_bytes());
        if n > 0 {
            put_header(&mut b, b"content-type", b"text/plain");
        }
        send_body = httpcore::local_sends_body(lr.status, lr.body.len(), head_req);
    }
    put_header(&mut b, b"date", httpdate_now().as_bytes());
    if ctx.hcm.linkerd {
        // プロキシが作った応答の印（本家の linkerd2-proxy と同じ）
        put_header(
            &mut b,
            b"l5d-proxy-error",
            httpcore::reason(lr.status).as_bytes(),
        );
    } else {
        put_header(&mut b, b"server", &ctx.hcm.server_name);
    }
    if close {
        put_header(&mut b, b"connection", b"close");
    }
    b.put_slice(b"\r\n");
    if send_body {
        b.put_slice(&lr.body);
    }
    let (r, _) = io.write_all(b.freeze()).await;
    r.map(|_| ())
}

/// Wasm のフィルタの応答ヘッダの段を通したローカル応答（`complete_headers`。B-646）の応答のバイト列。ヘッダはフィルタが
/// 残したものを使い（`content-type`・gRPC の `grpc-status` 等を足さない）、転送した応答と同じく: ホップごとのヘッダは
/// 送らない、`server` はメッシュのものに置き換える（Linkerd は置き換えずに `l5d-proxy-error` を 1 つ付ける）、フィルタが
/// 置いた `date` はそのまま（無ければローカル応答としていつもどおり足す）。
///
/// 枠付けは書き手が決める（B-646 の第 6 段）: ローカル応答には本文の段が無い（F-348）ので本文はもう決まっている。フィルタが
/// 残した `content-length` は全部捨て（消した・違う値・2 つ置いたフィルタが枠付けを変えられない）、送る本文の大きさの
/// `content-length` を 1 つ書く（gRPC の形は 0、1xx・204・304 は [`httpcore::local_content_length`]）。chunked では送らない
/// （以前はフィルタが `content-length` を消すと chunked で送り、HTTP/1.0 のクライアントは読めなかった）。HEAD への応答は
/// GET と同じヘッダで本文を送らない（B-701）
#[cfg(feature = "wasm")]
fn complete_local(
    lr: &LocalReply,
    is_grpc: bool,
    head_req: bool,
    ctx: &ConnCtx,
    close: bool,
) -> Bytes {
    let grpc = is_grpc && lr.grpc_status.is_some();
    let (len, send_body) = if grpc {
        (Some(0), false)
    } else {
        (
            httpcore::local_content_length(lr.status, lr.body.len()),
            httpcore::local_sends_body(lr.status, lr.body.len(), head_req),
        )
    };
    let mut b = BytesMut::with_capacity(256 + if send_body { lr.body.len() } else { 0 });
    status_line(&mut b, if grpc { 200 } else { lr.status });
    // 下で 1 つだけ付けるヘッダ（Linkerd は `server` を置き換えない）
    let own: &[u8] = if ctx.hcm.linkerd {
        b"l5d-proxy-error"
    } else {
        b"server"
    };
    let mut date = false;
    for (k, v) in &lr.headers {
        if httpcore::is_hop_by_hop(k)
            || k.eq_ignore_ascii_case(own)
            || k.eq_ignore_ascii_case(b"content-length")
        {
            continue;
        }
        date |= k.eq_ignore_ascii_case(b"date");
        put_header(&mut b, k, v);
    }
    if let Some(n) = len {
        let mut it = itoa::Buffer::new();
        put_header(&mut b, b"content-length", it.format(n).as_bytes());
    }
    if !date {
        put_header(&mut b, b"date", httpdate_now().as_bytes());
    }
    if ctx.hcm.linkerd {
        put_header(
            &mut b,
            b"l5d-proxy-error",
            httpcore::reason(lr.status).as_bytes(),
        );
    } else {
        put_header(&mut b, b"server", &ctx.hcm.server_name);
    }
    if close {
        put_header(&mut b, b"connection", b"close");
    }
    b.put_slice(b"\r\n");
    if send_body {
        b.put_slice(&lr.body);
    }
    b.freeze()
}

fn status_line(b: &mut BytesMut, status: u16) {
    let mut it = itoa::Buffer::new();
    b.put_slice(b"HTTP/1.1 ");
    b.put_slice(it.format(status).as_bytes());
    b.put_u8(b' ');
    b.put_slice(httpcore::reason(status).as_bytes());
    b.put_slice(b"\r\n");
}

fn put_header(b: &mut BytesMut, k: &[u8], v: &[u8]) {
    b.put_slice(k);
    b.put_slice(b": ");
    b.put_slice(v);
    b.put_slice(b"\r\n");
}

/// RFC 7231 の日付（秒単位でキャッシュ）。
pub fn httpdate_now() -> String {
    thread_local! {
        static CACHE: std::cell::RefCell<(u64, String)> = const { std::cell::RefCell::new((0, String::new())) };
    }
    let now = httpcore::unix_secs();
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 != now || c.1.is_empty() {
            let dt = time::OffsetDateTime::from_unix_timestamp(now as i64)
                .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
            const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
            const MONTHS: [&str; 12] = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            c.1 = format!(
                "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
                DAYS[dt.weekday().number_days_from_monday() as usize],
                dt.day(),
                MONTHS[dt.month() as usize - 1],
                dt.year(),
                dt.hour(),
                dt.minute(),
                dt.second()
            );
            c.0 = now;
        }
        c.1.clone()
    })
}

/// chunked の本文のフレーミングが不正（下流の要求なら 400 で閉じる。B-369）。
#[derive(Debug)]
struct BadChunked;

impl std::fmt::Display for BadChunked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bad chunked body")
    }
}

impl std::error::Error for BadChunked {}

/// 名前に `_` を含むトレーラの在る要求（断る設定）。要求の頭はもう上流へ出ているので、上流の要求を途中で打ち切り、400 で閉じる
#[derive(Debug)]
struct UnderscoreTrailer;

impl std::fmt::Display for UnderscoreTrailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a trailer name contains an underscore")
    }
}

impl std::error::Error for UnderscoreTrailer {}

/// 本文が、送る側（要求ならクライアント）で終わった: 途中で閉じた・読み取りの誤り・止まった（[`io::ErrorKind::TimedOut`]）。
/// 上流へ書けなかった誤りと見分ける印（B-755）。
#[derive(Debug)]
struct BodyCutOff;

impl std::fmt::Display for BodyCutOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the peer stopped sending the body")
    }
}

impl std::error::Error for BodyCutOff {}

/// 要求の本文を送れなかった誤りがクライアントの側のものなら、返すステータスとフラグ（400 = 形の誤り・途中で閉じた、408 =
/// 止まった）。上流の側の失敗なら `None`。クライアントの側の誤りは上流の結果ではないので、外れ値検出に数えない（B-755。
/// 数えると、本文を途中で切るだけで、健全な上流を外させ、外れた上流の罰を延ばせる）。
#[cold]
fn client_body_fault(e: &io::Error) -> Option<(u16, ResponseFlag)> {
    let cause = e.get_ref()?;
    if cause.is::<BadChunked>() || cause.is::<UnderscoreTrailer>() {
        Some((400, ResponseFlag::DownstreamProtocolError))
    } else if !cause.is::<BodyCutOff>() {
        None
    } else if e.kind() == io::ErrorKind::TimedOut {
        Some((408, ResponseFlag::None))
    } else {
        Some((400, ResponseFlag::DownstreamConnectionTermination))
    }
}

/// 本文の続きを 1 回読む。読めなければ [`BodyCutOff`] の誤り。
async fn read_body<S: AsyncReadRent>(io: &mut S, acc: &mut BytesMut) -> io::Result<()> {
    let buf: Vec<u8> = Vec::with_capacity(READ_CHUNK);
    let kind = match crate::runtime::timeout(BODY_IDLE_TIMEOUT, io.read(buf)).await {
        Ok((Ok(n), buf)) if n > 0 => {
            acc.extend_from_slice(&buf[..n]);
            return Ok(());
        }
        Ok(_) => io::ErrorKind::UnexpectedEof,
        Err(_) => io::ErrorKind::TimedOut,
    };
    Err(io::Error::new(kind, BodyCutOff))
}

/// chunked の本文の終端を探す（中身はそのまま転送する）。終端が `data` の中にあればその直後の位置を返す。
///
/// B-369: 要求・応答とも厳格に読む（RFC 9112 §7.1。行末は CRLF だけ・サイズの無い行やチャンク拡張・トレーラの中の
/// LF は不正・フレーミングの量に上限）。フレーミングをそのまま相手へ送るので、緩く読むと相手と本文の終わりの
/// 解釈がずれ、後ろのバイトが相手の側で veil の通していない別の要求（応答）になる（以前の走査は拡張・トレーラの
/// 中の裸の LF と空のサイズの行を受け入れていた）。
fn chunked_end(dec: &mut ChunkedDecoder, data: &[u8]) -> io::Result<Option<usize>> {
    match dec.feed_counted(data) {
        (ChunkedFeedResult::Complete, end) => Ok(Some(end)),
        (ChunkedFeedResult::Continue, _) => Ok(None),
        (ChunkedFeedResult::Invalid | ChunkedFeedResult::SizeLimitExceeded, _) => {
            Err(io::Error::new(io::ErrorKind::InvalidData, BadChunked))
        }
    }
}

/// chunked の本文を、トレーラの節（大きさ 0 のチャンクの行の後ろ）の始まりまで読み進める。始まりが `data` の中か、その
/// 終わりに在れば、位置を返す
fn trailers_start(dec: &mut ChunkedDecoder, data: &[u8]) -> io::Result<Option<usize>> {
    let mut i = 0;
    while i < data.len() {
        let n = match dec.state {
            ChunkedState::ReadingTrailerLine => return Ok(Some(i)),
            // チャンクの中身はまとめて読み進める
            ChunkedState::ReadingChunkData => {
                dec.chunk_remaining.clamp(1, (data.len() - i) as u64) as usize
            }
            _ => 1,
        };
        chunked_end(dec, &data[i..i + n])?;
        i += n;
    }
    Ok((dec.state == ChunkedState::ReadingTrailerLine).then_some(i))
}

/// `acc[from..end]`（終わりの空行までそろったトレーラの節）から、名前に `_` を含む行を設定のとおり断るか、その場で除く。
/// 戻り値は、除いた後の節の終わり（`end` より後ろの次の要求は、詰めてその後ろに残す）
fn check_trailers(
    acc: &mut BytesMut,
    from: usize,
    end: usize,
    names: UnderscoreNames,
) -> io::Result<usize> {
    // 行末は CRLF だけで、行の中に LF は無い（厳格なデコーダが確かめた）
    let (mut at, mut kept, mut dropped) = (from, from, false);
    while at + 2 < end {
        let next = memchr::memchr(b'\n', &acc[at..end]).map_or(end, |n| at + n + 1);
        let line = &acc[at..next];
        let name = memchr::memchr(b':', line).map_or(line, |n| &line[..n]);
        // 空白で始まる行は、前の行の続きとも読める（RFC 9112 §5.2）。前の行を除いたなら、一緒に除く
        let folded = matches!(line[0], b' ' | b'\t');
        dropped = name.contains(&b'_') || (folded && dropped);
        if !dropped {
            if kept != at {
                acc.copy_within(at..next, kept);
            }
            kept += next - at;
        } else if names == UnderscoreNames::Reject {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                UnderscoreTrailer,
            ));
        }
        at = next;
    }
    if kept != at {
        acc.copy_within(at.., kept);
        acc.truncate(acc.len() - (at - kept));
    }
    Ok(kept + (end - at))
}

/// 本文を読み捨てる（ローカル応答のあと接続を保つため）。
/// 要求の本文を読み終える前に返すローカルの応答。本文を読み捨ててから返し、読み捨てられなければ（大きすぎる・壊れた
/// chunked・止まった）接続を閉じる。返り値はキープアライブを続けるか
// B-444: 以前は読み捨ての失敗を見ずにキープアライブを続け、残りの本文を同じ接続の次の要求として読んでいた（前段が接続を
// 使い回すと、本文に隠した要求が前段の検査を通らずに届き、応答の列もずれる）
async fn reply_before_body<S: AsyncReadRent + AsyncWriteRentExt>(
    io: &mut S,
    acc: &mut BytesMut,
    framing: Framing,
    lr: &LocalReply,
    is_grpc: bool,
    head_req: bool,
    ctx: &ConnCtx,
    keep_alive: bool,
) -> bool {
    // 閉じるときも読み捨てる（未読のデータを残して閉じると RST になり、相手は応答を読めない）
    let discarded = discard_body(io, acc, framing).await.is_ok();
    let keep = keep_after_local(lr, keep_alive && discarded);
    let _ = write_local(io, lr, is_grpc, head_req, ctx, !keep).await;
    keep
}

/// ローカル応答の後に接続を保つか: 保てる接続で、プラグインが閉じるよう求めていない（B-736）
#[inline]
fn keep_after_local(lr: &LocalReply, keep: bool) -> bool {
    keep && !lr.close_requested()
}

async fn discard_body<S: AsyncReadRent>(
    io: &mut S,
    acc: &mut BytesMut,
    framing: Framing,
) -> io::Result<()> {
    match framing {
        Framing::None | Framing::UntilClose => Ok(()),
        Framing::Length(mut n) => loop {
            let take = (acc.len() as u64).min(n) as usize;
            let _ = acc.split_to(take);
            n -= take as u64;
            if n == 0 {
                return Ok(());
            }
            if n > 1024 * 1024 {
                return Err(io::Error::other("body too large to discard"));
            }
            if !read_more(io, acc, Duration::from_secs(30)).await? {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
        },
        Framing::Chunked(_) => {
            // 読み捨てる本文は Content-Length と同じく 1MiB まで
            let mut dec = ChunkedDecoder::new_request(1024 * 1024);
            loop {
                match chunked_end(&mut dec, acc)? {
                    Some(end) => {
                        let _ = acc.split_to(end);
                        return Ok(());
                    }
                    None => acc.clear(),
                }
                if !read_more(io, acc, Duration::from_secs(30)).await? {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
            }
        }
    }
}

/// 下流の本文を上流へ流す（`acc` は読み済みの分。本文より後ろは残す＝パイプライン）。`reading` は、本文の続きを待って
/// いる間だけ真（全体の期限で打ち切ったときに、どちらの側を待っていたかを見分ける。B-755）。
async fn copy_req_body<R, W>(
    r: &mut R,
    acc: &mut BytesMut,
    w: &mut W,
    framing: Framing,
    reading: &Cell<bool>,
) -> io::Result<u64>
where
    R: AsyncReadRent,
    W: AsyncWriteRentExt,
{
    let mut total = 0u64;
    match framing {
        Framing::None | Framing::UntilClose => Ok(0),
        Framing::Length(mut n) => {
            while n > 0 {
                if acc.is_empty() {
                    reading.set(true);
                    read_body(r, acc).await?;
                    reading.set(false);
                }
                let take = (acc.len() as u64).min(n) as usize;
                let chunk = acc.split_to(take).freeze();
                n -= take as u64;
                total += take as u64;
                let (res, _) = w.write_all(chunk).await;
                res?;
            }
            Ok(total)
        }
        Framing::Chunked(UnderscoreNames::Allow) => {
            let mut dec = ChunkedDecoder::new_request(0);
            loop {
                if acc.is_empty() {
                    reading.set(true);
                    read_body(r, acc).await?;
                    reading.set(false);
                }
                let end = chunked_end(&mut dec, acc)?;
                let take = end.unwrap_or(acc.len());
                let chunk = acc.split_to(take).freeze();
                total += take as u64;
                let (res, _) = w.write_all(chunk).await;
                res?;
                if end.is_some() {
                    return Ok(total);
                }
            }
        }
        Framing::Chunked(names) => {
            let mut dec = ChunkedDecoder::new_request(0);
            loop {
                if acc.is_empty() {
                    reading.set(true);
                    read_body(r, acc).await?;
                    reading.set(false);
                }
                let Some(mut from) = trailers_start(&mut dec, acc)? else {
                    let chunk = acc.split().freeze();
                    total += chunk.len() as u64;
                    let (res, _) = w.write_all(chunk).await;
                    res?;
                    continue;
                };
                // トレーラは、全部そろえて確かめてから渡す（大きさはデコーダが抑える）。そろっていなければ、手前の本文を先に渡す
                let end = match chunked_end(&mut dec, &acc[from..])? {
                    Some(n) => from + n,
                    None => {
                        if from > 0 {
                            let chunk = acc.split_to(from).freeze();
                            total += from as u64;
                            from = 0;
                            let (res, _) = w.write_all(chunk).await;
                            res?;
                        }
                        loop {
                            let fed = acc.len();
                            reading.set(true);
                            read_body(r, acc).await?;
                            reading.set(false);
                            if let Some(n) = chunked_end(&mut dec, &acc[fed..])? {
                                break fed + n;
                            }
                        }
                    }
                };
                let take = check_trailers(acc, from, end, names)?;
                let chunk = acc.split_to(take).freeze();
                total += take as u64;
                let (res, _) = w.write_all(chunk).await;
                res?;
                return Ok(total);
            }
        }
    }
}

/// 本文が全部手元にあれば、その範囲（リトライで再送できる）。除く設定のトレーラは、ここで `acc` から除く（断る設定で
/// 当たれば `None` = ミラーへは送らず、上流へ流す所で断る）。
fn buffered_body(acc: &mut BytesMut, framing: Framing) -> Option<usize> {
    match framing {
        Framing::None | Framing::UntilClose => Some(0),
        Framing::Length(n) => {
            (n as usize <= acc.len() && n as usize <= RETRY_BODY_LIMIT).then_some(n as usize)
        }
        Framing::Chunked(UnderscoreNames::Allow) => {
            let mut dec = ChunkedDecoder::new_request(0);
            match chunked_end(&mut dec, acc) {
                Ok(Some(end)) if end <= RETRY_BODY_LIMIT => Some(end),
                _ => None,
            }
        }
        Framing::Chunked(names) => {
            let mut dec = ChunkedDecoder::new_request(0);
            let from = trailers_start(&mut dec, acc).ok()??;
            let end = from + chunked_end(&mut dec, &acc[from..]).ok()??;
            let end = check_trailers(acc, from, end, names).ok()?;
            (end <= RETRY_BODY_LIMIT).then_some(end)
        }
    }
}

pub(crate) struct Outcome {
    pub status: u16,
    pub grpc: Option<u32>,
    pub flag: ResponseFlag,
    pub keep_alive: bool,
    /// 上流への本文の送りが失敗した後の応答を中継した（下流の本文を読み残している。B-778）
    pub unread: bool,
    pub req_bytes: u64,
    pub resp_bytes: u64,
    pub peer: Option<Arc<super::peer::Workload>>,
    pub svc: Option<Arc<super::stats::ServiceLabels>>,
    /// アクセスログ用（上流のアドレス・クラスタ・上流の所要時間）
    pub upstream: Option<std::net::SocketAddr>,
    pub cluster: Option<Arc<super::model::ClusterCfg>>,
    pub upstream_ms: Option<u64>,
    /// 選んだエンドポイントの観測のラベルと相手の ID（Linkerd のメトリクス）
    pub ep_labels: Option<Arc<str>>,
    pub server_id: Option<Arc<str>>,
    /// 上流の ID（outbound の destination_principal）
    pub up_principal: Option<Arc<str>>,
}

#[cfg(test)]
thread_local! {
    /// 試験用: 次の HTTP/1.1 の上流への送りを、送った後に失敗とする（本文が全部手元に在る要求の書き込みの失敗は、
    /// ソケットでは上流の RST との競争になるので作れない）
    pub(super) static TEST_FAIL_SEND: Cell<bool> = const { Cell::new(false) };
}

/// 上流の 1xx の扱いの誤り（502。やり直さず、上流の接続を捨てる）: ヘッダの大きさの上限を超えて続いたか、
/// 通していないアップグレードの 101 が返った。
// B-877・B-1216
#[derive(Debug)]
struct BadInterim(&'static str);

impl std::fmt::Display for BadInterim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for BadInterim {}

/// 上流の応答のヘッダ。
struct RespHead {
    status: u16,
    headers: Vec<(Bytes, Bytes)>,
    framing: Framing,
    upstream_keep_alive: bool,
}

/// `upgrade` は、この要求のアップグレードを通したか。通していない要求の 101 は、中継せずに誤りにする（中継すると、
/// 以後のバイトがルートの選択・認可を通らずに上流へ届く）
// B-1216
async fn read_resp_head(
    up: &mut UpIo,
    buf: &mut BytesMut,
    head_req: bool,
    upgrade: bool,
) -> io::Result<RespHead> {
    let mut interim_bytes = 0;
    loop {
        if let Some(i) = memchr::memmem::find(buf, b"\r\n\r\n") {
            let head = buf.split_to(i + 4).freeze();
            let mut hbuf = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut resp = httparse::Response::new(&mut hbuf);
            match resp.parse(&head) {
                Ok(httparse::Status::Complete(_)) => {}
                _ => return Err(io::Error::other("bad upstream response")),
            }
            let status = resp.code.unwrap_or(502);
            if (100..200).contains(&status) {
                if status != 101 {
                    // 1xx は捨てて次を待つ。終わらない 1xx は、合計がヘッダの大きさの上限を超えたら打ち切る（B-877）
                    interim_bytes += head.len();
                    if interim_bytes > MAX_HEAD_BYTES {
                        return Err(io::Error::other(BadInterim(
                            "too many interim responses from the upstream",
                        )));
                    }
                    continue;
                }
                if !upgrade {
                    return Err(io::Error::other(BadInterim(
                        "the upstream switched protocols without an accepted upgrade request",
                    )));
                }
            }
            let http10 = resp.version == Some(0);
            let mut headers = Vec::with_capacity(resp.headers.len() + 4);
            // 長さの指定が無ければ接続を閉じるまで（HTTP/1.0 も同じ）
            let mut framing = Framing::UntilClose;
            let mut has_len = false;
            let mut keep = !http10;
            for h in resp.headers.iter() {
                let name = Bytes::from(h.name.to_ascii_lowercase());
                let value = sub(&head, h.value);
                match name.as_ref() {
                    b"content-length" => {
                        // B-315: 要求と同じく数字だけを受ける（不正な値は接続を閉じるまでの本文として扱う）
                        if let Some(n) = crate::http_utils::parse_content_length(&value) {
                            framing = Framing::Length(n);
                            has_len = true;
                        } else {
                            keep = false;
                        }
                    }
                    b"transfer-encoding" => {
                        if value.windows(7).any(|w| w.eq_ignore_ascii_case(b"chunked")) {
                            framing = Framing::Chunked(UnderscoreNames::Allow);
                        }
                    }
                    b"connection" if value.windows(5).any(|w| w.eq_ignore_ascii_case(b"close")) => {
                        keep = false;
                    }
                    _ => {}
                }
                headers.push((name, value));
            }
            let _ = has_len;
            if head_req || status == 204 || status == 304 || status == 101 {
                framing = Framing::None;
            }
            if framing == Framing::UntilClose {
                keep = false;
            }
            return Ok(RespHead {
                status,
                headers,
                framing,
                upstream_keep_alive: keep,
            });
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(io::Error::other("upstream response head too large"));
        }
        let b: Vec<u8> = Vec::with_capacity(READ_CHUNK);
        let (r, b) = up.read(b).await;
        match r {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => buf.extend_from_slice(&b[..n]),
            Err(e) => return Err(e),
        }
    }
}

/// 上流への送りが失敗した後、上流が既に返した最終の応答（200 以上）のヘッダを読む（B-778。本文を読み切る前に 401・413 を
/// 返して閉じる上流）。返すのは、そのヘッダを先頭にした読み取り済みのバイト列（中間応答は捨てる）。`left` はルートの期限の残り。
/// 読めなければ（EOF・誤り・時間切れ・壊れたヘッダ）`None`
#[cold]
#[inline(never)]
pub(super) async fn early_reply(up: &mut UpIo, left: Option<(Duration, Over)>) -> Option<BytesMut> {
    let wait = left.map_or(UNSENT_REPLY_WAIT, |(d, _)| d.min(UNSENT_REPLY_WAIT));
    let read = async {
        let mut buf = BytesMut::with_capacity(READ_CHUNK);
        loop {
            while let Some(i) = memchr::memmem::find(&buf, b"\r\n\r\n") {
                let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
                let mut resp = httparse::Response::new(&mut headers);
                if !matches!(resp.parse(&buf[..i + 4]), Ok(httparse::Status::Complete(_))) {
                    return None;
                }
                match resp.code {
                    Some(100 | 102..=199) => buf.advance(i + 4),
                    Some(200..) => return Some(buf),
                    _ => return None,
                }
            }
            if buf.len() > MAX_HEAD_BYTES {
                return None;
            }
            let b: Vec<u8> = Vec::with_capacity(READ_CHUNK);
            let (r, b) = up.read(b).await;
            match r {
                Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                _ => return None,
            }
        }
    };
    crate::runtime::timeout(wait, read).await.ok().flatten()
}

/// 上流への要求ヘッダ部（要求行 + ヘッダ）。
fn request_head(
    method: &[u8],
    path: &[u8],
    headers: &[(Bytes, Bytes)],
    host: &[u8],
    host_set: bool,
) -> Bytes {
    let mut b = BytesMut::with_capacity(256 + headers.len() * 48);
    b.put_slice(method);
    b.put_u8(b' ');
    b.put_slice(path);
    b.put_slice(b" HTTP/1.1\r\n");
    let mut wrote_host = false;
    for (k, v) in headers {
        if k.as_ref() == b"host" {
            if host_set {
                continue;
            }
            wrote_host = true;
        }
        put_header(&mut b, k, v);
    }
    if host_set || !wrote_host {
        put_header(&mut b, b"host", host);
    }
    b.put_slice(b"\r\n");
    b.freeze()
}

#[allow(clippy::too_many_arguments)]
async fn forward<S>(
    io: &mut S,
    acc: &mut BytesMut,
    ctx: &ConnCtx,
    f: &Forward,
    method: &Bytes,
    path: &Bytes,
    authority: &Bytes,
    headers: &[(Bytes, Bytes)],
    framing: Framing,
    keep_alive: bool,
    upgrade: bool,
    is_grpc: bool,
    head_req: bool,
    origin: Option<&Bytes>,
) -> Outcome
where
    S: AsyncReadRent
        + AsyncWriteRentExt
        + AsRawFd
        + BufferedReadState
        + super::tcp::RelayIo
        + Unpin
        + 'static,
{
    let svc = f
        .cluster
        .cfg
        .load()
        .as_ref()
        .as_ref()
        .and_then(|c| c.svc_labels.clone());
    let mut out = Outcome {
        status: 0,
        grpc: None,
        flag: ResponseFlag::None,
        keep_alive,
        unread: false,
        req_bytes: 0,
        resp_bytes: 0,
        peer: None,
        svc,
        upstream: None,
        cluster: None,
        upstream_ms: None,
        ep_labels: None,
        server_id: None,
        up_principal: None,
    };
    let fail = |status: u16, flag: ResponseFlag| LocalReply::new(status, flag);
    let retry = f.action.retry.clone().or_else(|| f.vhost().retry.clone());
    let max_attempts = 1 + retry.as_ref().map_or(0, |r| r.num_retries);
    let body_len = buffered_body(acc, framing);
    let replayable = body_len.is_some();
    let new_path = l7::rewritten_path(f, path);
    let up_path: &[u8] = new_path.as_deref().unwrap_or(path);
    let host_rw: Option<&Bytes> = f.host_rewrite();
    let mut tried: Vec<std::net::SocketAddr> = Vec::new();
    // 本文が全部手元に在れば（本文の無い要求も）、この後にクライアントを待つことは無い
    let mut limits = f
        .action
        .timeout
        .as_ref()
        .map(|t| Limits::new(t, !replayable));
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let picked = match upstream::pick(&f.cluster, ctx.orig_dst, f.hash, &tried) {
            // B-375: auto_sni のクラスタは上流へ送る Host を TLS の名前にする
            Ok(p) => p.with_request_host(host_rw.unwrap_or(authority)),
            Err(flag) => {
                out.flag = flag;
                // B-646: 要求の段を通った Wasm のフィルタの応答ヘッダの段に通す（以下の転送の段のローカル応答も同じ）
                let lr = f.local_reply(fail(503, flag), is_grpc).await;
                out.status = lr.status;
                out.keep_alive =
                    reply_before_body(io, acc, framing, &lr, is_grpc, head_req, ctx, keep_alive)
                        .await;
                return out;
            }
        };
        out.upstream = Some(picked.addr);
        out.ep_labels = picked.endpoint().and_then(|e| e.metric_labels.clone());
        out.server_id = picked
            .tls
            .as_ref()
            .filter(|t| t.mesh_mtls && t.transport.is_some())
            .map(|t| Arc::<str>::from(t.sni.as_str()));
        out.up_principal = picked
            .tls
            .as_ref()
            .filter(|t| t.mesh_mtls)
            .and_then(|t| t.principal.clone());
        out.cluster = Some(picked.cfg.clone());
        let downstream_h2 = false;
        // Linkerd: 相手のプロキシが HTTP/2 を受けられる（ProtocolHint.H2）なら昇格して送る（`l5d-orig-proto`）
        let up_h2 = (l7::upstream_is_h2(&picked.cfg, downstream_h2)
            || (ctx.hcm.linkerd && picked.endpoint().is_some_and(|e| e.h2_upgrade)))
            && !upgrade;
        let _admission = match upstream::admit(&f.cluster, &picked.cfg, up_h2) {
            Ok(a) => a,
            Err(flag) => {
                out.flag = flag;
                let lr = f.local_reply(fail(503, flag), is_grpc).await;
                out.status = lr.status;
                out.keep_alive =
                    reply_before_body(io, acc, framing, &lr, is_grpc, head_req, ctx, keep_alive)
                        .await;
                return out;
            }
        };
        if attempt == 1 && !f.action.mirrors.is_empty() {
            if let Some(n) = body_len {
                super::mirror::spawn_h1(
                    f,
                    ctx,
                    method,
                    up_path,
                    host_rw.unwrap_or(authority),
                    headers,
                    Bytes::copy_from_slice(&acc[..n]),
                    framing.is_chunked(),
                );
            }
        }
        if up_h2 {
            // 本文を全部読めていて試行が残っていればリトライできる（Linkerd の昇格した HTTP/2 も同じ）
            let again = H2Again {
                retry: retry.as_deref().filter(|_| attempt < max_attempts),
                body_len: body_len.filter(|_| !framing.is_chunked()),
                limits: &mut limits,
                attempt,
                head_req,
            };
            match forward_to_h2(
                io,
                acc,
                ctx,
                f,
                &picked,
                method,
                up_path,
                host_rw.unwrap_or(authority),
                headers,
                framing,
                keep_alive,
                is_grpc,
                out,
                origin,
                again,
            )
            .await
            {
                H2Result::Done(o) => return o,
                H2Result::Retry(o) => {
                    out = o;
                    tried.push(picked.addr);
                    continue;
                }
            }
        }
        let (req_headers, peer_req) =
            l7::upstream_request_headers(ctx, f, headers, attempt, upgrade, framing.is_chunked());
        let host = host_rw.unwrap_or(authority);
        let head = request_head(method, up_path, &req_headers, host, host_rw.is_some());
        picked.begin();
        let started = Instant::now();
        // 接続（プールから、無ければ新しく）
        let (mut up, uses, reused) = match upstream::h1_take(&picked) {
            Some((u, n)) => (u, n, true),
            None => match upstream::connect(&picked, Alpn::H1).await {
                Ok(u) => (u, 0, false),
                Err(e) => {
                    picked.end(false, true);
                    ftlog::debug!("[mesh] connect to {} failed: {}", picked.addr, LogError(&e));
                    tried.push(picked.addr);
                    let can_retry = retry
                        .as_ref()
                        .is_some_and(|r| r.on_connect_failure || r.on_reset_before_request)
                        && attempt < max_attempts
                        && replayable;
                    if can_retry {
                        continue;
                    }
                    // Envoy は接続のタイムアウトも UF（上流への接続の失敗）
                    let flag = ResponseFlag::UpstreamConnectFailure;
                    out.status = 503;
                    out.flag = if attempt > 1 {
                        ResponseFlag::UpstreamRetryLimit
                    } else {
                        flag
                    };
                    out.peer = l7::peer_workload(ctx, peer_req, None, picked.endpoint());
                    let lr = f.local_reply(fail(503, out.flag), is_grpc).await;
                    out.status = lr.status;
                    out.keep_alive = reply_before_body(
                        io, acc, framing, &lr, is_grpc, head_req, ctx, keep_alive,
                    )
                    .await;
                    return out;
                }
            },
        };
        // 要求を送る
        let reading = Cell::new(false);
        let send = async {
            let (r, _) = up.write_all(head.clone()).await;
            r?;
            match body_len {
                Some(n) if n > 0 => {
                    let body = Bytes::copy_from_slice(&acc[..n]);
                    let (r, _) = up.write_all(body).await;
                    r?;
                    Ok::<u64, io::Error>(n as u64)
                }
                Some(_) => Ok(0),
                None => copy_req_body(io, acc, &mut up, framing, &reading).await,
            }
        };
        let sent = match &limits {
            Some(l) => match l.send(|| reading.get(), send).await {
                Ok(r) => r,
                Err(over) => {
                    out.peer = l7::peer_workload(ctx, peer_req, None, picked.endpoint());
                    return route_over(io, ctx, f, &picked, over, is_grpc, head_req, out).await;
                }
            },
            None => send.await,
        };
        #[cfg(test)]
        let sent = if TEST_FAIL_SEND.replace(false) {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        } else {
            sent
        };
        // 送りが失敗しても、届いている応答があれば中継する（B-778）。その後は下流を閉じ、上流の接続は戻さない
        let mut keep_alive = keep_alive;
        // 応答のヘッダ
        let mut rbuf = match sent {
            Ok(n) => {
                out.req_bytes = n;
                BytesMut::with_capacity(READ_CHUNK)
            }
            Err(e) => {
                if let Some((status, flag)) = client_body_fault(&e) {
                    // 下流の本文が不正（B-369）か、途中で終わった（B-755）。途中まで送った上流の接続は捨て、400・408 で
                    // 閉じる（上流の答えが無いので、外れ値検出には成功にも失敗にも数えない）
                    picked.abandon();
                    out.flag = flag;
                    out.keep_alive = false;
                    let lr = f.local_reply(fail(status, flag), is_grpc).await;
                    out.status = lr.status;
                    let _ = write_local(io, &lr, is_grpc, head_req, ctx, true).await;
                    return out;
                }
                // 再利用した接続が既に切れていた（送信前に気付けない）なら本文を再送できるときだけやり直す
                if replayable
                    && (reused
                        || retry
                            .as_ref()
                            .is_some_and(|r| r.on_reset || r.on_reset_before_request))
                    && attempt < max_attempts + reused as u32
                {
                    picked.end(false, true);
                    tried.push(picked.addr);
                    continue;
                }
                ftlog::debug!("[mesh] send to {} failed: {}", picked.addr, LogError(&e));
                let left = limits.as_ref().and_then(|l| l.left(Instant::now()));
                match Box::pin(early_reply(&mut up, left)).await {
                    Some(buf) => {
                        keep_alive = false;
                        out.unread = true;
                        buf
                    }
                    None => {
                        picked.end(false, true);
                        out.status = 503;
                        out.flag = ResponseFlag::UpstreamConnectionTermination;
                        out.keep_alive = false;
                        let lr = f.local_reply(fail(503, out.flag), is_grpc).await;
                        out.status = lr.status;
                        let _ = write_local(io, &lr, is_grpc, head_req, ctx, true).await;
                        return out;
                    }
                }
            }
        };
        let per_try = retry.as_ref().and_then(|r| r.per_try_timeout);
        let left = limits.as_mut().and_then(|l| l.sent(attempt));
        let wait = match (per_try, left) {
            (Some(p), Some((w, _))) if p < w => Some((p, None)),
            (_, Some((w, over))) => Some((w, Some(over))),
            (Some(p), None) => Some((p, None)),
            (None, None) => None,
        };
        let head_res = match wait {
            Some((w, over)) => match crate::runtime::timeout(
                w,
                read_resp_head(&mut up, &mut rbuf, method.as_ref() == b"HEAD", upgrade),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => {
                    // ルートの期限（再試行をまたいで 1 つ）が切れたら、やり直さない
                    if let Some(over) = over {
                        out.peer = l7::peer_workload(ctx, peer_req, None, picked.endpoint());
                        return route_over(io, ctx, f, &picked, over, is_grpc, head_req, out).await;
                    }
                    Err(io::Error::new(io::ErrorKind::TimedOut, "upstream timeout"))
                }
            },
            None => read_resp_head(&mut up, &mut rbuf, method.as_ref() == b"HEAD", upgrade).await,
        };
        let rh = match head_res {
            Ok(h) => h,
            Err(e) => {
                picked.end(false, true);
                tried.push(picked.addr);
                let timed_out = e.kind() == io::ErrorKind::TimedOut;
                // 1xx の洪水・求めていない 101 は、切れた接続ではなく上流の誤った応答なので、やり直さず 502（HTTP/2 の下流と
                // 同じ。B-877・B-1216）
                let bad_interim = e.get_ref().is_some_and(|c| c.is::<BadInterim>());
                let can_retry = !bad_interim
                    && replayable
                    && attempt < max_attempts + (reused && !timed_out) as u32
                    && (reused
                        || retry.as_ref().is_some_and(|r| {
                            r.on_reset || (timed_out && r.per_try_timeout.is_some())
                        }));
                if can_retry {
                    continue;
                }
                let (status, flag) = if bad_interim {
                    (502, ResponseFlag::None)
                } else if timed_out {
                    (504, ResponseFlag::UpstreamTimeout)
                } else {
                    (503, ResponseFlag::UpstreamConnectionTermination)
                };
                out.status = status;
                out.flag = flag;
                out.keep_alive = false;
                out.peer = l7::peer_workload(ctx, peer_req, None, picked.endpoint());
                let lr = f.local_reply(fail(status, flag), is_grpc).await;
                out.status = lr.status;
                let _ = write_local(io, &lr, is_grpc, head_req, ctx, true).await;
                return out;
            }
        };
        let grpc_hdr = rh
            .headers
            .iter()
            .find(|(k, _)| k.as_ref() == b"grpc-status")
            .and_then(|(_, v)| std::str::from_utf8(v).ok()?.parse().ok());
        if let Some(rp) = &retry {
            if attempt < max_attempts && replayable && l7::retry_on_status(rp, rh.status, grpc_hdr)
            {
                picked.end(rh.status >= 500, matches!(rh.status, 502..=504));
                tried.push(picked.addr);
                // 応答の本文は読まずに接続ごと捨てる。読み残しは次の試行で改めて決める（B-778。`keep_alive` は試行の中の束縛）
                out.unread = false;
                continue;
            }
        }
        let upstream_ms = started.elapsed().as_millis() as u64;
        out.upstream_ms = Some(upstream_ms);
        let mut resp_headers = rh.headers;
        // フィルタが閉じるよう求めたか（B-746）
        let filter_close = match f.response_filters(rh.status, &mut resp_headers).await {
            Ok(close) => close,
            Err(lr) => {
                // Wasm のローカル応答（B-300）。上流の本文は読まないので上流の接続は捨てる。外れ値検出は上流のステータスで
                // 数える（B-646。Envoy と同じ。以前は数えずに連続の 5xx を 0 に戻していた）
                picked.end(rh.status >= 500, matches!(rh.status, 502..=504));
                out.status = lr.status;
                out.keep_alive = false;
                out.peer = l7::peer_workload(ctx, peer_req, None, picked.endpoint());
                let _ = write_local(io, &lr, is_grpc, head_req, ctx, true).await;
                return out;
            }
        };
        let peer_resp = l7::downstream_response_headers(
            ctx,
            Some(f),
            &mut resp_headers,
            Some(upstream_ms),
            origin,
        );
        out.peer = l7::peer_workload(ctx, peer_req, peer_resp, picked.endpoint());
        out.status = rh.status;
        out.grpc = grpc_hdr;
        // 下流へヘッダ。本文の有無はクライアントが送ったメソッド（フィルタが書き換える前）で決める（B-722）。上流の応答の
        // 区切り（`rh.framing`）は上流へ送ったメソッドで決まる: フィルタが HEAD を GET に替えれば上流は本文を返すが、
        // クライアントへは送らない。GET を HEAD に替えれば上流は本文を返さないので、クライアントへは長さ 0 の本文で返す
        // （上流の `content-length` のまま送ると、クライアントは来ない本文を待った）
        let down_no_body = head_req || rh.status == 204 || rh.status == 304;
        let empty = !down_no_body && rh.status != 101 && rh.framing == Framing::None;
        let mut keep = keep_alive && !filter_close && rh.status != 101;
        let mut hb = BytesMut::with_capacity(256 + resp_headers.len() * 48);
        status_line(&mut hb, rh.status);
        for (k, v) in &resp_headers {
            if k.as_ref() == b"connection" || k.as_ref() == b"keep-alive" {
                continue;
            }
            if rh.status == 101 && k.as_ref() == b"upgrade" {
                put_header(&mut hb, k, v);
                continue;
            }
            if httpcore::is_hop_by_hop(k)
                && !(k.as_ref() == b"transfer-encoding" && rh.framing.is_chunked() && !down_no_body)
            {
                continue;
            }
            if empty && k.as_ref() == b"content-length" {
                continue;
            }
            put_header(&mut hb, k, v);
        }
        if rh.status == 101 {
            put_header(&mut hb, b"connection", b"upgrade");
        } else if empty {
            put_header(&mut hb, b"content-length", b"0");
        } else if rh.framing == Framing::UntilClose && !down_no_body {
            // 長さの分からない応答は chunked で返す（下流の接続を保てる）
            put_header(&mut hb, b"transfer-encoding", b"chunked");
        }
        // 101 は `connection: upgrade` だけ（close を並べると WebSocket のクライアントが拒否する）
        if !keep && rh.status != 101 {
            put_header(&mut hb, b"connection", b"close");
        }
        hb.put_slice(b"\r\n");
        let (wr, _) = io.write_all(hb.freeze()).await;
        if wr.is_err() {
            // 客が切れただけで、上流は答えている（探りの結果にもなる。B-728）
            picked.end(rh.status >= 500, matches!(rh.status, 502..=504));
            out.flag = ResponseFlag::DownstreamConnectionTermination;
            out.keep_alive = false;
            return out;
        }
        if rh.status == 101 {
            // WebSocket: 残っている分を渡してから両方向の転送
            if !rbuf.is_empty() {
                let (r, _) = io.write_all(rbuf.split().freeze()).await;
                let _ = r;
            }
            if !acc.is_empty() {
                let (r, _) = up.write_all(acc.split().freeze()).await;
                let _ = r;
            }
            let (a, b) = super::tcp::relay(io, &mut up, Duration::from_secs(3600)).await;
            picked.end(false, false);
            out.req_bytes += a;
            out.resp_bytes += b;
            out.keep_alive = false;
            return out;
        }
        // 本文（クライアントへ本文を送らない応答に上流が本文を付けていれば、読まずに上流の接続を捨てる。B-722）
        let skip = down_no_body && !matches!(rh.framing, Framing::None | Framing::Length(0));
        let body_res = if skip {
            Ok(0)
        } else {
            copy_resp_body(&mut up, &mut rbuf, io, rh.framing).await
        };
        picked.end(rh.status >= 500, matches!(rh.status, 502..=504));
        match body_res {
            Ok(n) => {
                out.resp_bytes = n;
                if rh.upstream_keep_alive && rbuf.is_empty() && !skip && !out.unread {
                    upstream::h1_put(&picked, up, uses + 1);
                }
            }
            Err(_) => {
                keep = false;
                out.flag = ResponseFlag::UpstreamConnectionTermination;
            }
        }
        // 本文を全部手元で送った要求は、下流の読み残しを捨てる
        if let Some(n) = body_len {
            let _ = acc.split_to(n.min(acc.len()));
        }
        out.keep_alive = keep;
        return out;
    }
}

/// ルートの期限が切れた要求を終える（本文か応答の途中なので、上流の接続も下流の接続も使い回さない）。
#[cold]
#[allow(clippy::too_many_arguments)]
async fn route_over<S: AsyncWriteRentExt>(
    io: &mut S,
    ctx: &ConnCtx,
    f: &Forward,
    picked: &upstream::Picked,
    over: Over,
    is_grpc: bool,
    head_req: bool,
    mut out: Outcome,
) -> Outcome {
    over.settle(picked);
    let lr = over.reply();
    out.flag = lr.flag;
    out.keep_alive = false;
    let lr = f.local_reply(lr, is_grpc).await;
    out.status = lr.status;
    let _ = write_local(io, &lr, is_grpc, head_req, ctx, true).await;
    out
}

/// 上流の応答本文を下流へ（長さ不明は chunked に直す）。
async fn copy_resp_body<W: AsyncWriteRentExt>(
    up: &mut UpIo,
    rbuf: &mut BytesMut,
    w: &mut W,
    framing: Framing,
) -> io::Result<u64> {
    match framing {
        Framing::None => Ok(0),
        Framing::Length(_) | Framing::Chunked(_) => {
            copy_req_body(up, rbuf, w, framing, &Cell::new(false)).await
        }
        Framing::UntilClose => {
            let mut total = 0u64;
            loop {
                if rbuf.is_empty() {
                    let b: Vec<u8> = Vec::with_capacity(READ_CHUNK);
                    let (r, b) = up.read(b).await;
                    match r {
                        // B-775: TLS は close_notify を受けた EOF だけが本文の終わり（F-282 と同じ）。受けずに切れたら
                        // 切り詰めなので、終わりのチャンクを書かずに失敗にする（平文の `eof_was_clean` は常に真）
                        Ok(0) if up.eof_was_clean() => break,
                        Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                        Ok(n) => rbuf.extend_from_slice(&b[..n]),
                        Err(e) => return Err(e),
                    }
                }
                let chunk = rbuf.split();
                total += chunk.len() as u64;
                let mut c = BytesMut::with_capacity(chunk.len() + 16);
                c.put_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                c.put_slice(&chunk);
                c.put_slice(b"\r\n");
                let (r, _) = w.write_all(c.freeze()).await;
                r?;
            }
            let (r, _) = w.write_all(Bytes::from_static(b"0\r\n\r\n")).await;
            r?;
            Ok(total)
        }
    }
}

/// HTTP/1.1 の下流 → HTTP/2 の上流（クラスタが HTTP/2 を求める場合）。
#[allow(clippy::too_many_arguments)]
async fn forward_to_h2<S>(
    io: &mut S,
    acc: &mut BytesMut,
    ctx: &ConnCtx,
    f: &Forward,
    picked: &upstream::Picked,
    method: &Bytes,
    path: &[u8],
    host: &Bytes,
    headers: &[(Bytes, Bytes)],
    framing: Framing,
    keep_alive: bool,
    is_grpc: bool,
    mut out: Outcome,
    origin: Option<&Bytes>,
    again: H2Again<'_>,
) -> H2Result
where
    S: AsyncReadRent
        + AsyncWriteRentExt
        + AsRawFd
        + BufferedReadState
        + super::tcp::RelayIo
        + Unpin
        + 'static,
{
    use crate::http2::upstream_mux::UpResp;
    let mut keep_alive = keep_alive;
    let (mut req_headers, peer_req) =
        l7::upstream_request_headers(ctx, f, headers, again.attempt, false, false);
    if ctx.hcm.linkerd && !matches!(picked.cfg.proto, super::model::UpstreamProto::Http2) {
        req_headers.push((
            Bytes::from_static(b"l5d-orig-proto"),
            Bytes::from_static(b"HTTP/1.1"),
        ));
    }
    let started = Instant::now();
    picked.begin();
    let mux = match upstream::h2_mux(picked).await {
        Ok(m) => m,
        Err(_) => {
            picked.end(false, true);
            if again.body_len.is_some()
                && again
                    .retry
                    .is_some_and(|r| r.on_connect_failure || r.on_reset_before_request)
            {
                return H2Result::Retry(out);
            }
            out.status = 503;
            out.flag = ResponseFlag::UpstreamConnectFailure;
            let lr = f.local_reply(LocalReply::new(503, out.flag), is_grpc).await;
            out.status = lr.status;
            out.keep_alive = reply_before_body(
                io,
                acc,
                framing,
                &lr,
                is_grpc,
                again.head_req,
                ctx,
                keep_alive,
            )
            .await;
            return H2Result::Done(out);
        }
    };
    let no_body = framing == Framing::None || again.body_len == Some(0);
    let Some(mut st) = mux.open(
        method,
        path,
        host,
        req_headers.iter().map(|(k, v)| (k.as_ref(), v.as_ref())),
        no_body,
    ) else {
        picked.end(false, true);
        out.status = 503;
        out.flag = ResponseFlag::UpstreamConnectFailure;
        // B-444: 本文を読み捨ててから返す（以前は読まずに返し、残りの本文を次の要求として読んだ）
        let lr = f.local_reply(LocalReply::new(503, out.flag), is_grpc).await;
        out.status = lr.status;
        out.keep_alive = reply_before_body(
            io,
            acc,
            framing,
            &lr,
            is_grpc,
            again.head_req,
            ctx,
            keep_alive,
        )
        .await;
        return H2Result::Done(out);
    };
    // 本文: リトライできるときは読み込み済みの本文を複製して送る（応答を見るまで手元に残す）
    let replay = again.retry.is_some() && again.body_len.is_some();
    if replay {
        if let (Some(n), Some(tx)) = (again.body_len, &st.req_tx) {
            if n > 0 {
                out.req_bytes = n as u64;
                let _ = tx.send(Bytes::copy_from_slice(&acc[..n])).await;
            }
        }
        st.finish_request();
    }
    // 本文: Content-Length はそのまま、chunked は中身を取り出して送る
    if !no_body && !replay {
        let sent = match &*again.limits {
            None => match framing {
                Framing::Length(n) => length_into(io, acc, &st, n, &mut out.req_bytes).await,
                Framing::Chunked(UnderscoreNames::Allow) => {
                    dechunk_into(io, acc, &st, &mut out.req_bytes).await
                }
                Framing::Chunked(names) => {
                    dechunk_checked(io, acc, &st, names, &mut out.req_bytes).await
                }
                Framing::None | Framing::UntilClose => Ok(()),
            },
            Some(l) => {
                let send = async {
                    match framing {
                        Framing::Length(n) => {
                            length_into(io, acc, &st, n, &mut out.req_bytes).await
                        }
                        Framing::Chunked(UnderscoreNames::Allow) => {
                            dechunk_into(io, acc, &st, &mut out.req_bytes).await
                        }
                        Framing::Chunked(names) => {
                            dechunk_checked(io, acc, &st, names, &mut out.req_bytes).await
                        }
                        Framing::None | Framing::UntilClose => Ok(()),
                    }
                };
                // 上流へのチャネルが満杯でなければ、待っているのはクライアントの本文
                let client_waits = || !st.req_tx.as_ref().is_some_and(|t| t.is_full());
                match l.send(client_waits, send).await {
                    Ok(r) => r,
                    Err(over) => {
                        // 本文の途中なので終端は送らない（`st` を捨てるとリセットになる）
                        drop(st);
                        let head_req = again.head_req;
                        return H2Result::Done(
                            route_over(io, ctx, f, picked, over, is_grpc, head_req, out).await,
                        );
                    }
                }
            }
        };
        match sent {
            Ok(()) => st.finish_request(),
            Err(e) => match client_body_fault(&e) {
                // クライアントの側で終わった本文は、上流の結果にしない（B-755）。本文の途中なので終端（END_STREAM）は
                // 送らない（`st` を捨てるとリセットになる）
                Some((status, flag)) => {
                    picked.abandon();
                    drop(st);
                    out.flag = flag;
                    out.keep_alive = false;
                    let lr = f.local_reply(LocalReply::new(status, flag), is_grpc).await;
                    out.status = lr.status;
                    let _ = write_local(io, &lr, is_grpc, again.head_req, ctx, true).await;
                    return H2Result::Done(out);
                }
                // 上流がストリームを終えた（B-778）。届いている応答を下の受信で中継する（無ければ 503）。本文を読み残すので
                // 下流の接続は閉じる
                None => {
                    keep_alive = false;
                    out.unread = true;
                }
            },
        }
    }
    let left = again.limits.as_mut().and_then(|l| l.sent(again.attempt));
    let mut keep = keep_alive;
    let mut head_sent = false;
    let mut trailers_grpc = None;
    loop {
        // 応答のヘッダまでの期限（最初に届くのはヘッダかリセットなので、待つのは 1 回）
        let item = match left.filter(|_| !head_sent) {
            Some((wait, over)) => {
                match crate::runtime::time::timeout(wait, st.resp_rx.recv()).await {
                    Ok(i) => i,
                    Err(_) => {
                        over.settle(picked);
                        let lr = over.reply();
                        out.flag = lr.flag;
                        if let Some(n) = again.body_len.filter(|_| replay) {
                            acc.advance(n.min(acc.len()));
                        }
                        let lr = f.local_reply(lr, is_grpc).await;
                        out.status = lr.status;
                        out.keep_alive = keep_after_local(&lr, keep_alive);
                        let _ = write_local(io, &lr, is_grpc, again.head_req, ctx, !out.keep_alive)
                            .await;
                        return H2Result::Done(out);
                    }
                }
            }
            None => st.resp_rx.recv().await,
        };
        // リトライ（応答のステータス・gRPC のステータス、接続の切断）
        if replay && !head_sent {
            let grpc = match &item {
                Some(UpResp::Head { headers, .. }) => headers
                    .iter()
                    .find(|(k, _)| k.as_ref() == b"grpc-status")
                    .and_then(|(_, v)| std::str::from_utf8(v).ok()?.parse().ok()),
                _ => None,
            };
            let again_now = match (&item, again.retry) {
                (Some(UpResp::Head { status, .. }), Some(r)) => {
                    l7::retry_on_status(r, *status, grpc)
                }
                (Some(UpResp::Reset { .. }) | None, Some(r)) => r.on_reset || r.on_refused_stream,
                _ => false,
            };
            if again_now {
                let st5 = matches!(&item, Some(UpResp::Head { status, .. }) if *status >= 500);
                picked.end(st5, !st5);
                return H2Result::Retry(out);
            }
            if let Some(n) = again.body_len {
                acc.advance(n.min(acc.len()));
            }
        }
        match item {
            Some(UpResp::Head {
                status,
                mut headers,
            }) => {
                match f.response_filters(status, &mut headers).await {
                    // フィルタが閉じるよう求めた（B-746）
                    Ok(close) => keep &= !close,
                    Err(lr) => {
                        // Wasm のローカル応答（B-300）。外れ値検出は上流のステータスで数える（B-646。この経路は上流の 502〜504 を
                        // ゲートウェイの誤りに数えない〈B-719〉。応答の前の切断・リセットは `replied_after_reset` が数える）
                        picked.end(status >= 500, false);
                        out.status = lr.status;
                        out.keep_alive = false;
                        let _ = write_local(io, &lr, is_grpc, again.head_req, ctx, true).await;
                        return H2Result::Done(out);
                    }
                }
                let peer_resp = l7::downstream_response_headers(
                    ctx,
                    Some(f),
                    &mut headers,
                    Some(started.elapsed().as_millis() as u64),
                    origin,
                );
                out.peer = l7::peer_workload(ctx, peer_req.clone(), peer_resp, picked.endpoint());
                out.status = status;
                // B-723: HEAD への応答・204・304 は本文を持たない（RFC 9110 §6.4.1。区切りはクライアントが送ったメソッドで
                // 決まるので、フィルタが書き換える前の値を見る）。ヘッダだけで終わり、chunked も終端も書かない（以前はどの応答
                // にも chunked と終端の `0\r\n\r\n` を書き、クライアントはヘッダで応答を区切るので、キープアライブの接続では
                // 終端の 5 バイトが次の応答の先頭として読まれた）。長さは、HEAD と 304 は上流の値（表現の大きさ）を渡し、204 は
                // 書かない。本文のある応答は今までどおり chunked で送る（上流の `content-length` は捨てる）
                let no_body = again.head_req || status == 204 || status == 304;
                // 上流へ送った HEAD（フィルタが GET を替えた要求）への応答も本文を持たない。GET のクライアントへは長さ 0 の
                // 本文で返して終える（HTTP/1.1 の上流の `forward` の `empty` と同じ。B-722）
                let empty = !no_body && method.as_ref() == b"HEAD";
                // HEAD・304 の上流の `content-length` は、どのフィールドも数として読めて全部が同じときだけ 1 つ書く（読めない・
                // 食い違う値は書かない。R8-2）。本文のある応答はここを通らない
                let length = if empty {
                    Some(0)
                } else if no_body && status != 204 {
                    agreed_content_length(&headers)
                } else {
                    None
                };
                let mut hb = BytesMut::with_capacity(256);
                status_line(&mut hb, status);
                for (k, v) in &headers {
                    if httpcore::is_hop_by_hop(k) || k.as_ref() == b"content-length" {
                        continue;
                    }
                    put_header(&mut hb, k, v);
                }
                if let Some(n) = length {
                    let mut it = itoa::Buffer::new();
                    put_header(&mut hb, b"content-length", it.format(n).as_bytes());
                }
                if !no_body && !empty {
                    put_header(&mut hb, b"transfer-encoding", b"chunked");
                }
                if !keep {
                    put_header(&mut hb, b"connection", b"close");
                }
                hb.put_slice(b"\r\n");
                if io.write_all(hb.freeze()).await.0.is_err() {
                    keep = false;
                    break;
                }
                head_sent = true;
                if no_body || empty {
                    // 応答はヘッダで終わり。上流のストリームはもう読まずに捨てる（R8-1。後から来る DATA・トレーラ・
                    // RST_STREAM を待たない。HEAD を GET に替えるフィルタの前の流し続ける上流〈SSE 等〉や、204・304 に DATA を
                    // 付ける上流でも、クライアントのキープアライブの接続をすぐ次の要求へ返す。ほかの 3 つの中継と同じ）。
                    // まだ開いているストリームだけ多重化の層が RST_STREAM(CANCEL) を送り、受けていた・後から来る DATA の
                    // 接続のウィンドウは返す（`crate::http2::upstream_mux` の `pump_streams`・`Frame::Data`）
                    picked.end(status >= 500, false);
                    out.keep_alive = keep;
                    return H2Result::Done(out);
                }
            }
            Some(UpResp::Data(d)) => {
                out.resp_bytes += d.len() as u64;
                let mut c = BytesMut::with_capacity(d.len() + 16);
                c.put_slice(format!("{:x}\r\n", d.len()).as_bytes());
                c.put_slice(&d);
                c.put_slice(b"\r\n");
                if io.write_all(c.freeze()).await.0.is_err() {
                    keep = false;
                    break;
                }
            }
            Some(UpResp::Trailers(t)) => {
                trailers_grpc = t
                    .iter()
                    .find(|(k, _)| k.as_ref() == b"grpc-status")
                    .and_then(|(_, v)| std::str::from_utf8(v).ok()?.parse().ok());
                let mut c = BytesMut::from(&b"0\r\n"[..]);
                for (k, v) in &t {
                    put_header(&mut c, k, v);
                }
                c.put_slice(b"\r\n");
                let _ = io.write_all(c.freeze()).await;
                picked.end(out.status >= 500, false);
                out.grpc = trailers_grpc;
                out.keep_alive = keep;
                return H2Result::Done(out);
            }
            Some(UpResp::Reset { .. }) => {
                keep = false;
                out.flag = ResponseFlag::UpstreamConnectionTermination;
                if !head_sent {
                    let lr = f.local_reply(LocalReply::new(503, out.flag), is_grpc).await;
                    let _ = write_local(io, &lr, is_grpc, again.head_req, ctx, true).await;
                    return replied_after_reset(picked, out, lr.status);
                }
                break;
            }
            None => {
                if head_sent {
                    let _ = io.write_all(Bytes::from_static(b"0\r\n\r\n")).await;
                } else {
                    let lr = LocalReply::new(503, ResponseFlag::UpstreamConnectionTermination);
                    let lr = f.local_reply(lr, is_grpc).await;
                    let _ = write_local(io, &lr, is_grpc, again.head_req, ctx, true).await;
                    return replied_after_reset(picked, out, lr.status);
                }
                break;
            }
        }
    }
    picked.end(out.status >= 500, false);
    out.grpc = trailers_grpc;
    out.keep_alive = keep;
    H2Result::Done(out)
}

/// HEAD・304 の上流の応答の `content-length`（R8-2）: どのフィールドも数として読め（[`crate::http_utils::
/// parse_content_length_field`]。同じ数の `,` の並びも 1 つ）、全部が同じ数のときだけその数。読めない・食い違う・無ければ
/// `None`（書かない。表現の大きさは任意の情報なので、確かでない値は渡さない）
fn agreed_content_length(headers: &[(Bytes, Bytes)]) -> Option<u64> {
    let mut out = None;
    for (k, v) in headers {
        if k.as_ref() == b"content-length" {
            let n = crate::http_utils::parse_content_length_field(v)?;
            if out.is_some_and(|p| p != n) {
                return None;
            }
            out = Some(n);
        }
    }
    out
}

/// HTTP/2 の上流への 1 回の試行のリトライの条件。
struct H2Again<'a> {
    /// リトライの方針（試行が残っているときだけ）
    retry: Option<&'a super::model::RetryPolicy>,
    /// 読み込み済みの本文の長さ（`acc` の先頭。chunked は除く）
    body_len: Option<usize>,
    /// ルートの期限（応答の窓は再試行をまたいで 1 つなので、呼び手が持つ）
    limits: &'a mut Option<Limits>,
    attempt: u32,
    /// クライアントの要求が HEAD か（フィルタが書き換える前。ローカル応答の本文を送らない〈B-701〉。上流の応答もヘッダだけで
    /// 終える〈B-723〉）
    head_req: bool,
}

enum H2Result {
    Done(Outcome),
    /// 別のエンドポイントでやり直す（本文は `acc` に残っている）
    Retry(Outcome),
}

/// `acc` の先頭の chunked のフレーミングを読み進め、中身があれば切り出す（読んだ分は `acc` から捨てる）。
/// 戻り値は（中身, 終端に達したか）。終端より後ろ（次の要求）は `acc` に残す。
fn take_chunk_data(
    dec: &mut ChunkedDecoder,
    acc: &mut BytesMut,
) -> io::Result<(Option<Bytes>, bool)> {
    let span = dec.next_data_span(acc);
    if span.limit_exceeded {
        return Err(io::Error::new(io::ErrorKind::InvalidData, BadChunked));
    }
    if span.data_len == 0 {
        acc.advance(span.consumed);
        return Ok((None, span.complete));
    }
    // 中身はデコーダが返した直後に止まる
    debug_assert_eq!(span.consumed, span.data_start + span.data_len);
    acc.advance(span.data_start);
    Ok((Some(acc.split_to(span.data_len).freeze()), false))
}

/// 上流 HTTP/2 が応答の前に切れた・リセットした要求の終わり（`forward_to_h2`）。メッシュが作った 503 を送った後（フィルタが
/// 替えていれば替えた応答）、外れ値検出はメッシュの 503（上流の失敗）で数え、`Outcome` のステータスはクライアントへ送った
/// 値にする（B-646。Envoy の外れ値検出はフィルタが替える前の上流の結果を見る）。送った値を局所変数に持って最後に入れ直すと
/// 転送の future が太るので、その場で終える。上流の失敗はゲートウェイの誤りとしても数える（B-646 の第 6 段。Envoy は
/// `split_external_local_origin_errors` が偽なら切断・リセットを 503 として数え、`consecutive_gateway_failure` にも入る。
/// 同じ関数のリトライの枝と `h2.rs` の `forward` も同じ。以前は `(true, false)` でゲートウェイの誤りに数えなかった）
fn replied_after_reset(picked: &upstream::Picked, mut out: Outcome, sent: u16) -> H2Result {
    picked.end(true, true);
    out.status = sent;
    out.grpc = None;
    out.keep_alive = false;
    H2Result::Done(out)
}

/// chunked の本文から中身だけを取り出して HTTP/2 のストリームへ送る。
///
/// B-392: フレーミングは厳格なデコーダで少しずつ読み、読み終えた分は `acc` から捨てる（サイズの行・拡張・
/// トレーラの量はデコーダの上限で抑える）。以前は CRLF が見つかるまで `acc` へ溜めて毎回先頭から探していたので、
/// 改行を送らない相手 1 つでメモリを使い切れた（探す費用も二乗で増えた）。
async fn dechunk_into<S: AsyncReadRent>(
    io: &mut S,
    acc: &mut BytesMut,
    st: &crate::http2::upstream_mux::UpStream,
    total: &mut u64,
) -> io::Result<()> {
    let mut dec = ChunkedDecoder::new_request(0);
    loop {
        if acc.is_empty() {
            read_body(io, acc).await?;
        }
        let (data, complete) = take_chunk_data(&mut dec, acc)?;
        if let Some(chunk) = data {
            *total += chunk.len() as u64;
            send_h2_body(st, chunk).await?;
        }
        if complete {
            return Ok(());
        }
    }
}

/// [`dechunk_into`] の、トレーラの名前を確かめる版（トレーラはどちらも上流へ渡さない。断る設定で当たれば誤り）
async fn dechunk_checked<S: AsyncReadRent>(
    io: &mut S,
    acc: &mut BytesMut,
    st: &crate::http2::upstream_mux::UpStream,
    names: UnderscoreNames,
    total: &mut u64,
) -> io::Result<()> {
    let mut dec = ChunkedDecoder::new_request(0);
    while dec.state != ChunkedState::ReadingTrailerLine {
        if acc.is_empty() {
            read_body(io, acc).await?;
        }
        if dec.state != ChunkedState::ReadingChunkData {
            // 枠を 1 バイトずつ（トレーラの始まりを越えない）
            chunked_end(&mut dec, &acc[..1])?;
            acc.advance(1);
        } else if let (Some(chunk), _) = take_chunk_data(&mut dec, acc)? {
            *total += chunk.len() as u64;
            send_h2_body(st, chunk).await?;
        }
    }
    let mut fed = 0;
    loop {
        if let Some(n) = chunked_end(&mut dec, &acc[fed..])? {
            let end = check_trailers(acc, 0, fed + n, names)?;
            acc.advance(end);
            return Ok(());
        }
        fed = acc.len();
        read_body(io, acc).await?;
    }
}

/// Content-Length の本文を HTTP/2 のストリームへ送る。
async fn length_into<S: AsyncReadRent>(
    io: &mut S,
    acc: &mut BytesMut,
    st: &crate::http2::upstream_mux::UpStream,
    mut n: u64,
    total: &mut u64,
) -> io::Result<()> {
    while n > 0 {
        if acc.is_empty() {
            read_body(io, acc).await?;
        }
        let take = (acc.len() as u64).min(n) as usize;
        let chunk = acc.split_to(take).freeze();
        n -= take as u64;
        *total += take as u64;
        send_h2_body(st, chunk).await?;
    }
    Ok(())
}

/// 本文の断片を HTTP/2 のストリームへ渡す。上流がストリーム（か接続）を終えていれば誤り。
#[inline]
async fn send_h2_body(st: &crate::http2::upstream_mux::UpStream, chunk: Bytes) -> io::Result<()> {
    match &st.req_tx {
        Some(tx) => tx
            .send(chunk)
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::model::UpstreamProto;
    use crate::mesh::testing::{self, h1_exchange, values, Opts};
    #[cfg(feature = "wasm")]
    use crate::mesh::wasm::fixture;

    /// B-444: 本文を読み終える前のローカル応答は、本文を読み捨てられなければ接続を閉じる（残りの本文を次の要求として
    /// 読まない）。読み捨てられればキープアライブを続ける
    #[test]
    // 理由付き allow: 試験の前提を同期のソケットで作る（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn early_reply_closes_unless_the_body_is_discarded() {
        use crate::mesh::model::{Codec, Direction, HttpCm, RouteRef, RouteTable, XfccMode};
        use std::io::{Read, Write};
        use std::os::fd::IntoRawFd;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let table = RouteTable {
            name: String::new(),
            vhosts: Vec::new(),
            exact: Default::default(),
            suffix: Vec::new(),
            prefix: Vec::new(),
            catch_all: None,
            by_host: None,
            ignore_port: false,
            request_ops: Default::default(),
            response_ops: Default::default(),
        };
        let hcm = Arc::new(HttpCm {
            stat_prefix: String::new(),
            routes: RouteRef::Inline(Arc::new(table)),
            codec: Codec::Auto,
            server_name: Bytes::new(),
            xfcc: XfccMode::AlwaysForwardOnly,
            xfcc_subject: false,
            xfcc_uri: false,
            xfcc_dns: false,
            generate_request_id: false,
            use_remote_address: false,
            xff_num_trusted_hops: 0,
            path_normalization: Default::default(),
            underscore_names: UnderscoreNames::Allow,
            websocket: false,
            filters: Vec::new(),
            peer_metadata: false,
            istio_alpn: false,
            direction: Direction::Inbound,
            stream_idle_timeout: None,
            trace_sampling: 0,
            access_logs: Vec::new(),
            tracer: None,
            linkerd: false,
        });
        let run = |framing: Framing, sent: &'static [u8]| -> (bool, String) {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (s, peer) = l.accept().unwrap();
            c.write_all(sent).unwrap();
            s.set_nonblocking(true).unwrap();
            let ctx = ConnCtx {
                hcm: hcm.clone(),
                direction: Direction::Inbound,
                orig_dst: None,
                peer,
                tls: false,
                peer_principal: None,
                peer_cert_hash: None,
                peer_dns: Vec::new(),
                sni: None,
                relookup: None,
                table_version: 0,
                stats: false,
            };
            let keep = crate::runtime::block_on(async move {
                // SAFETY: 所有権を移す
                let mut io =
                    unsafe { crate::runtime::tcp::TcpStream::from_raw_fd(s.into_raw_fd()) };
                let mut acc = BytesMut::new();
                let lr = LocalReply::new(503, ResponseFlag::NoHealthyUpstream);
                reply_before_body(&mut io, &mut acc, framing, &lr, false, false, &ctx, true).await
            });
            let mut resp = String::new();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let _ = c.read_to_string(&mut resp);
            (keep, resp.to_ascii_lowercase())
        };
        // 1MiB を超える本文は読み捨てずに閉じる
        let (keep, resp) = run(Framing::Length(2 * 1024 * 1024), b"");
        assert!(!keep);
        assert!(
            resp.starts_with("http/1.1 503") && resp.contains("connection: close"),
            "{resp}"
        );
        // 壊れた chunked も閉じる
        let (keep, resp) = run(
            Framing::Chunked(UnderscoreNames::Allow),
            b"zz\r\nGET /smuggled HTTP/1.1\r\n\r\n",
        );
        assert!(!keep);
        assert!(resp.contains("connection: close"), "{resp}");
        // 読み捨てられればキープアライブを続ける
        let (keep, resp) = run(Framing::Length(5), b"hello");
        assert!(keep);
        assert!(
            resp.starts_with("http/1.1 503") && !resp.contains("connection: close"),
            "{resp}"
        );
    }

    // B-392: HTTP/2 の上流へ送る chunked の本文は、読んだ分を捨てながら中身だけを取り出し、改行の無い
    // フレーミングは上限で打ち切る（溜め続けない）
    #[test]
    fn take_chunk_data_streams_and_bounds_framing() {
        let mut dec = ChunkedDecoder::new_request(0);
        let mut acc =
            BytesMut::from(&b"4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\nX-T: 1\r\n\r\nGET /next"[..]);
        let mut got = Vec::new();
        loop {
            let (data, complete) = take_chunk_data(&mut dec, &mut acc).unwrap();
            if let Some(d) = data {
                got.extend_from_slice(&d);
            }
            if complete {
                break;
            }
            assert!(!acc.is_empty());
        }
        assert_eq!(got, b"Wikipedia");
        assert_eq!(&acc[..], b"GET /next");

        // 分割して届いても同じ中身になり、読んだフレーミングは手元に残らない
        let whole = b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        let mut dec = ChunkedDecoder::new_request(0);
        let mut acc = BytesMut::new();
        let mut got = Vec::new();
        let mut done = false;
        for b in whole.iter() {
            acc.extend_from_slice(&[*b]);
            while !acc.is_empty() && !done {
                let (data, complete) = take_chunk_data(&mut dec, &mut acc).unwrap();
                if let Some(d) = data {
                    got.extend_from_slice(&d);
                }
                done = complete;
            }
            assert!(acc.is_empty());
        }
        assert!(done);
        assert_eq!(got, b"Wikipedia");

        // 改行の無いサイズの行・トレーラは上限で不正になる
        let mut dec = ChunkedDecoder::new_request(0);
        let mut acc = BytesMut::from(&[b'a'; 4096][..]);
        assert!(take_chunk_data(&mut dec, &mut acc).is_err());
        let mut dec = ChunkedDecoder::new_request(0);
        let mut acc = BytesMut::from(&b"0\r\n"[..]);
        assert!(!take_chunk_data(&mut dec, &mut acc).unwrap().1);
        let mut failed = false;
        for _ in 0..1024 {
            acc.extend_from_slice(&[b'x'; 1024]);
            match take_chunk_data(&mut dec, &mut acc) {
                Ok((None, false)) => assert!(acc.is_empty()),
                Err(_) => {
                    failed = true;
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(failed);
    }

    // B-384: Host が複数ある要求・本文の区切りが曖昧な要求は 400（走査が None）
    #[test]
    fn scan_request_headers_rejects_duplicate_host() {
        fn scan(raw: &'static [u8]) -> Option<ReqHeadScan> {
            let head = Bytes::from_static(raw);
            let mut hbuf = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut req = httparse::Request::new(&mut hbuf);
            assert!(matches!(
                req.parse(&head),
                Ok(httparse::Status::Complete(_))
            ));
            scan_request_headers(&head, req.headers, req.version == Some(0))
        }
        let ok = scan(b"GET / HTTP/1.1\r\nHost: public.example\r\n\r\n").unwrap();
        assert_eq!(&ok.authority[..], b"public.example");
        assert_eq!(ok.framing, Framing::None);
        assert!(ok.keep_alive);
        assert!(
            scan(b"GET / HTTP/1.1\r\nHost: admin.internal\r\nHost: public.example\r\n\r\n")
                .is_none()
        );
        assert!(scan(b"GET / HTTP/1.1\r\nhost: a\r\nHOST: a\r\n\r\n").is_none());
        let c = scan(b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        assert_eq!(c.framing, Framing::Chunked(UnderscoreNames::Allow));
        assert!(scan(
            b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .is_none());
        assert!(scan(b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: +1\r\n\r\n").is_none());
    }

    #[test]
    fn chunked_end_finds_end_and_rejects_smuggling() {
        let body = b"4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\nX-T: 1\r\n\r\nGET /next";
        let mut dec = ChunkedDecoder::new_request(0);
        let end = chunked_end(&mut dec, body).unwrap().unwrap();
        assert_eq!(&body[end..], b"GET /next");
        // 1 バイトずつでも同じ
        let mut dec = ChunkedDecoder::new_request(0);
        let mut found = None;
        for (i, b) in body.iter().enumerate() {
            if let Some(e) = chunked_end(&mut dec, std::slice::from_ref(b)).unwrap() {
                found = Some(i + e);
                break;
            }
        }
        assert_eq!(found, Some(end));
        // B-369: 上流が裸の LF を行末と読むと後ろが別の要求になる形・空のサイズの行は不正にする
        // （以前の走査はトレーラ・拡張の中の LF を内容として読み、後ろの GET /admin までを本文にしていた）
        for bad in [
            &b"zz\r\n"[..],
            b"0\r\n\nGET /admin HTTP/1.1\r\nHost: svc\r\n\r\n",
            b"2;\nxx\r\n0\r\n\r\n",
            b"\r\n",
        ] {
            let mut dec = ChunkedDecoder::new_request(0);
            let e = chunked_end(&mut dec, bad).unwrap_err();
            let want = Some((400, ResponseFlag::DownstreamProtocolError));
            assert_eq!(
                client_body_fault(&e),
                want,
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
        // 上流へ書けなかった誤りは、クライアントの側の誤りではない（B-755）
        assert_eq!(client_body_fault(&io::Error::other("other")), None);
        let reset = io::Error::from(io::ErrorKind::ConnectionReset);
        assert_eq!(client_body_fault(&reset), None);
    }

    #[test]
    fn request_head_rewrites_host() {
        let h = vec![
            (Bytes::from_static(b"host"), Bytes::from_static(b"a")),
            (Bytes::from_static(b"x"), Bytes::from_static(b"1")),
        ];
        let head = request_head(b"GET", b"/p", &h, b"b", true);
        assert_eq!(&head[..], b"GET /p HTTP/1.1\r\nx: 1\r\nhost: b\r\n\r\n");
        let head = request_head(b"GET", b"/p", &h, b"a", false);
        assert_eq!(&head[..], b"GET /p HTTP/1.1\r\nhost: a\r\nx: 1\r\n\r\n");
    }

    #[test]
    fn buffered_body_detection() {
        let mut acc = BytesMut::from(&b"hello"[..]);
        assert_eq!(buffered_body(&mut acc, Framing::Length(5)), Some(5));
        assert_eq!(buffered_body(&mut acc, Framing::Length(6)), None);
        let mut acc = BytesMut::from(&b"0\r\n\r\n"[..]);
        let chunked = Framing::Chunked(UnderscoreNames::Allow);
        assert_eq!(buffered_body(&mut acc, chunked), Some(5));
    }

    /// 長さの無い応答を返す上流（TLS。`close_notify` を送るかを選ぶ）か平文の上流（`None`）への要求を HTTP/1.1 の下流で
    /// 中継して、下流に届いたバイトを返す
    fn b775_downstream(close_notify: Option<bool>) -> Vec<u8> {
        const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\n\r\nhello";
        let m = match close_notify {
            Some(clean) => {
                let (addr, cert) = crate::test_tls_upstream::upstream(1, REPLY, clean);
                testing::mesh(Opts {
                    upstream: Some(addr),
                    tls: Some(testing::upstream_tls(cert)),
                    ..Opts::default()
                })
            }
            None => testing::mesh(Opts {
                upstream: Some(testing::upstream(1, Some(REPLY))),
                ..Opts::default()
            }),
        };
        crate::runtime::block_on(async move {
            testing::h1_raw(
                &m.ctx,
                b"GET / HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\r\n",
            )
            .await
        })
    }

    /// B-775: 長さの無い応答の本文の途中で上流の TLS が close_notify 無しに切れたら、終わりのチャンクを書かずに閉じる
    /// （下流から切り詰めが分かる）。close_notify の後の EOF と平文の上流の EOF は、終わりのチャンクで完了にする
    #[test]
    fn b775_truncated_until_close_body_is_not_completed() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        const END: &[u8] = b"0\r\n\r\n";
        for (close_notify, complete) in [(Some(false), false), (Some(true), true), (None, true)] {
            let got = b775_downstream(close_notify);
            let text = String::from_utf8_lossy(&got);
            assert!(
                got.starts_with(b"HTTP/1.1 200 ") && text.contains("5\r\nhello\r\n"),
                "{close_notify:?}: {text:?}"
            );
            assert_eq!(got.ends_with(END), complete, "{close_notify:?}: {text:?}");
        }
    }

    /// B-661: TLS の上流が keep-alive の応答と close_notify を 1 回の書き込みで送り、TCP は開けたままにしたとき、次の要求は
    /// その接続を使い続けず、新しい接続で送って通る。以前は応答の後にプールへ返した接続を次の要求が取り出し、閉じた
    /// セッションへ要求を書いて応答を待ち、期限（ここでは 3 秒）で 504 になった（期限が無ければ上流が TCP を閉じるまで待つ）
    #[cfg(unix)]
    #[test]
    // 理由付き allow: 試験の上流と下流を同期のソケットとスレッドで作る（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn b661_tls_upstream_close_notify_with_response_is_not_reused() {
        use crate::mesh::model::*;
        use std::io::{Read, Write};
        use std::os::fd::IntoRawFd;
        use std::sync::atomic::AtomicBool;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        // 自己署名の localhost の証明書（TLS 1.3）
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let provider = Arc::new(crate::tls_provider::provider::default_provider());
        let cert = ck.cert.der().clone();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()),
        );
        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key)
                .unwrap(),
        );
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let client_cfg = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );

        // 上流: 接続ごとに要求の見出しを 1 つ読み、応答と close_notify を 1 回の書き込みで送る。TCP は試験の終わりまで
        // 開けておき、後から届く要求は読まない。受けた接続の数を返す
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let up_addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let upstream = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut held = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let mut sock = match listener.accept() {
                        Ok((s, _)) => s,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(e) => panic!("accept: {e}"),
                    };
                    sock.set_nonblocking(false).unwrap();
                    sock.set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut conn = rustls::ServerConnection::new(server_cfg.clone()).unwrap();
                    while conn.is_handshaking() {
                        conn.complete_io(&mut sock).unwrap();
                    }
                    // 握手の最後の読み取りに要求が入っていることがあるので、読む前に復号済みの平文を見る
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        while let Ok(n @ 1..) = conn.reader().read(&mut buf) {
                            req.extend_from_slice(&buf[..n]);
                        }
                        if req.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                        while conn.wants_write() {
                            conn.write_tls(&mut sock).unwrap();
                        }
                        assert!(
                            conn.read_tls(&mut sock).unwrap() > 0,
                            "EOF before the request"
                        );
                        conn.process_new_packets().unwrap();
                    }
                    conn.writer().write_all(RESPONSE).unwrap();
                    conn.send_close_notify();
                    let mut out = Vec::new();
                    while conn.wants_write() {
                        conn.write_tls(&mut out).unwrap();
                    }
                    sock.write_all(&out).unwrap();
                    held.push(sock);
                }
                held.len()
            })
        };

        // 上流のクラスタ（TLS・HTTP/1.1）へ全部の要求を送るルート
        let cluster = Arc::new(ClusterSlot::new("b661"));
        let tls = Arc::new(UpstreamTls {
            id: TlsId::issue(),
            sni: "localhost".into(),
            san_matchers: Vec::new(),
            tcp: client_cfg.clone(),
            h1: client_cfg.clone(),
            h2: client_cfg,
            mesh_mtls: false,
            transport: None,
            principal: None,
            trust_gen: crate::mesh::identity::trust_generation(),
            regen: Default::default(),
        });
        cluster.cfg.store(Arc::new(Some(Arc::new(ClusterCfg {
            name: "b661".into(),
            kind: ClusterKind::Eds,
            lb: LbPolicy::RoundRobin,
            connect_timeout: Duration::from_secs(5),
            bind: None,
            tls_matches: Vec::new(),
            tls_default: Some(tls),
            auto_sni: false,
            proto: UpstreamProto::Http1,
            idle_timeout: Duration::from_secs(60),
            max_requests_per_conn: 0,
            outlier: None,
            max_connections: 1024,
            max_pending: 1024,
            max_requests: 1024,
            max_retries: 3,
            service_host: Default::default(),
            service_name: Default::default(),
            service_namespace: Default::default(),
            eds_name: "b661".into(),
            svc_labels: None,
            port_override: None,
        }))));
        cluster
            .endpoints
            .store(Arc::new(EndpointSet::new(vec![MeshEndpoint::new(up_addr)])));
        let action = Arc::new(ForwardAction {
            target: ClusterTarget::Single(cluster),
            timeout: crate::mesh::model::RouteTimeout::new(Some(Duration::from_secs(3)), None),
            idle_timeout: None,
            retry: None,
            prefix_rewrite: None,
            regex_rewrite: None,
            host_rewrite: None,
            mirrors: Vec::new(),
            hash: Vec::new(),
            websocket: None,
            connect_terminate: false,
            cluster_not_found: 503,
        });
        let mut table = RouteTable::empty("t");
        table.vhosts.push(VirtualHost {
            name: "*".into(),
            require_tls: false,
            routes: vec![MeshRoute {
                name: "r".into(),
                path: PathMatch::Any,
                case_sensitive: true,
                headers: Vec::new(),
                query: Vec::new(),
                rare: None,
                grpc_only: false,
                action: RouteAction::Forward(action),
                request_ops: HeaderOps::default(),
                response_ops: HeaderOps::default(),
                operation: Bytes::new(),
                fault: None,
                cors: None,
                rbac: None,
                failures: Vec::new(),
            }],
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
            include_attempt_count: false,
            retry: None,
            cors: None,
            fault: None,
        });
        table.catch_all = Some(0);
        let hcm = Arc::new(HttpCm {
            stat_prefix: "b661".into(),
            routes: RouteRef::Inline(Arc::new(table)),
            codec: Codec::Auto,
            server_name: Bytes::new(),
            xfcc: XfccMode::Sanitize,
            xfcc_subject: false,
            xfcc_uri: false,
            xfcc_dns: false,
            generate_request_id: false,
            use_remote_address: false,
            xff_num_trusted_hops: 0,
            path_normalization: Default::default(),
            underscore_names: UnderscoreNames::Allow,
            websocket: false,
            filters: Vec::new(),
            peer_metadata: false,
            istio_alpn: false,
            direction: Direction::Outbound,
            stream_idle_timeout: None,
            trace_sampling: 0,
            access_logs: Vec::new(),
            tracer: None,
            linkerd: false,
        });

        // 下流: 同じ接続で要求を 2 つ順に送り、応答を 1 つずつ読む（見出しの Content-Length まで）
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, peer) = l.accept().unwrap();
        s.set_nonblocking(true).unwrap();
        let client = std::thread::spawn(move || {
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut responses = Vec::new();
            for _ in 0..2 {
                c.write_all(b"GET /b661 HTTP/1.1\r\nHost: svc\r\n\r\n")
                    .unwrap();
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = c.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).to_ascii_lowercase();
                    let Some(end) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let len = text[..end]
                        .split("\r\n")
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if got.len() >= end + 4 + len {
                        break;
                    }
                }
                responses.push(String::from_utf8_lossy(&got).into_owned());
            }
            responses
        });
        let ctx = ConnCtx {
            hcm,
            direction: Direction::Outbound,
            orig_dst: None,
            peer,
            tls: false,
            peer_principal: None,
            peer_cert_hash: None,
            peer_dns: Vec::new(),
            sni: None,
            relookup: None,
            table_version: 0,
            stats: false,
        };
        crate::runtime::block_on(async move {
            // SAFETY: 所有権を移す
            let io = unsafe { crate::runtime::tcp::TcpStream::from_raw_fd(s.into_raw_fd()) };
            serve(io, Vec::new(), Arc::new(ctx)).await;
        });
        let responses = client.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        let connections = upstream.join().unwrap();
        for (i, r) in responses.iter().enumerate() {
            assert!(
                r.starts_with("HTTP/1.1 200") && r.ends_with("\r\n\r\nok"),
                "response {i}: {r:?}"
            );
        }
        assert_eq!(
            connections, 2,
            "the second request must use a new connection"
        );
    }

    const GET: &[u8] = b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n";
    const GET_CLOSE: &[u8] = b"GET / HTTP/1.1\r\nhost: svc\r\nconnection: close\r\n\r\n";
    const HEAD: &[u8] = b"HEAD / HTTP/1.1\r\nhost: svc\r\n\r\n";
    #[cfg(feature = "wasm")]
    const GET10: &[u8] = b"GET / HTTP/1.0\r\nhost: svc\r\n\r\n";
    #[cfg(feature = "wasm")]
    const GET10_KEEP: &[u8] = b"GET / HTTP/1.0\r\nhost: svc\r\nconnection: keep-alive\r\n\r\n";
    #[cfg(feature = "wasm")]
    const GRPC_CLOSE: &[u8] = b"POST / HTTP/1.1\r\nhost: svc\r\ncontent-type: application/grpc\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

    /// ルートの直接の応答の本文
    const DIRECT_BODY: &[u8] = b"direct body";

    // 上流の代わり（`testing::h2_upstream`）がパスで応答を選ぶ要求（B-723）
    const GET_304: &[u8] = b"GET /304 HTTP/1.1\r\nhost: svc\r\nif-none-match: \"v\"\r\n\r\n";
    const GET_204: &[u8] = b"GET /204 HTTP/1.1\r\nhost: svc\r\n\r\n";
    const HEAD_RUDE: &[u8] = b"HEAD /rude HTTP/1.1\r\nhost: svc\r\n\r\n";
    const GET_RUDE_304: &[u8] = b"GET /rude/304 HTTP/1.1\r\nhost: svc\r\n\r\n";
    const GET_RUDE_204: &[u8] = b"GET /rude/204 HTTP/1.1\r\nhost: svc\r\n\r\n";

    /// `method path` の HTTP/1.1 の要求（`host: svc`。試験の間だけ使うので置き場は解放しない）
    fn req(method: &str, path: &str) -> &'static [u8] {
        Box::leak(
            format!("{method} {path} HTTP/1.1\r\nhost: svc\r\n\r\n")
                .into_bytes()
                .into_boxed_slice(),
        )
    }

    /// B-646: フィルタが応答ヘッダの段で応答を 2xx に替えても、外れ値検出は上流の結果（応答の前に切れた HTTP/2 の上流の
    /// メッシュの 503・HTTP/1.1 の上流の 503）で数え、続けて 3 回で上流を外す（Envoy の外れ値検出はフィルタの前の上流の
    /// 結果を見る）。クライアントが受けるのはフィルタの 200
    #[cfg(feature = "wasm")]
    #[test]
    fn filter_replacing_a_reply_still_counts_the_upstream_failure() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        for (proto, reply) in [
            (UpstreamProto::Http2, None),
            (UpstreamProto::Http1, Some(fixture::UPSTREAM_503)),
        ] {
            let m = fixture::mesh(
                fixture::REPLACE_WITH_200,
                Some(fixture::upstream(3, reply)),
                proto,
                3,
                None,
            );
            // `block_on` は `'static` の future を取るので、メッシュを渡して返してもらう
            let m = crate::runtime::block_on(async move {
                for i in 1..=3 {
                    assert!(!m.ejected(), "{proto:?}: ejected before failure {i}");
                    let r = h1_exchange(&m.ctx, &[GET_CLOSE]).await;
                    assert_eq!(
                        (r[0].status, &r[0].body[..]),
                        (200, &b"replaced"[..]),
                        "{proto:?}"
                    );
                }
                m
            });
            assert!(m.ejected(), "{proto:?}: three upstream failures eject it");
        }
    }

    /// B-646: メッシュが作ったローカル応答（使える上流が無い 503）の応答ヘッダの段で、フィルタは書き手が足すヘッダ
    /// （`content-length`・`content-type`。gRPC の形なら `content-type`・`grpc-status`）を読め、置き換えた `content-type` は
    /// 1 つだけ出る。`server` は転送した応答と同じくメッシュのものに置き換わり、フィルタが置いた `date` はそのまま（もう
    /// 1 つ足さない）
    #[cfg(feature = "wasm")]
    #[test]
    fn filter_sees_and_replaces_the_headers_of_a_mesh_reply() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        // 使える上流が無い 503（転送の段）と、フォルトの注入の 503（ルートを選ぶ段。gRPC の要求には grpc-status 14）
        let m = fixture::mesh(fixture::SEE_AND_SET, None, UpstreamProto::Http1, 5, None);
        let grpc = fixture::mesh(
            fixture::SEE_AND_SET,
            None,
            UpstreamProto::Http1,
            5,
            Some(503),
        );
        crate::runtime::block_on(async move {
            let r = h1_exchange(&m.ctx, &[GET_CLOSE]).await;
            let (status, h, body) = (r[0].status, &r[0].headers, &r[0].body);
            assert_eq!(status, 503);
            assert_eq!(body, b"no healthy upstream");
            let len = body.len().to_string();
            assert_eq!(values(h, "x-seen-cl"), [len.as_bytes()]);
            assert_eq!(values(h, "x-seen-ct"), [b"text/plain"]);
            assert_eq!(values(h, "x-seen-grpc"), [b"-none-"]);
            assert_eq!(values(h, "content-type"), [b"text/x-filter"]);
            assert_eq!(values(h, "content-length"), [len.as_bytes()]);
            assert!(values(h, "transfer-encoding").is_empty());
            assert_eq!(values(h, "server"), [b"veil-mesh"]);
            assert_eq!(values(h, "date"), [fixture::FILTER_DATE.as_bytes()]);
            assert_eq!(values(h, "connection"), [b"close"]);

            let r = h1_exchange(&grpc.ctx, &[GRPC_CLOSE]).await;
            let (status, h, body) = (r[0].status, &r[0].headers, &r[0].body);
            assert_eq!(status, 200);
            assert!(body.is_empty());
            assert_eq!(values(h, "x-seen-grpc"), [b"14"]);
            assert_eq!(values(h, "x-seen-ct"), [b"application/grpc"]);
            assert_eq!(values(h, "x-seen-cl"), [b"-none-"]);
            assert_eq!(values(h, "grpc-status"), [b"14"]);
            assert_eq!(values(h, "content-type"), [b"text/x-filter"]);
            // gRPC の形は本文を送らないので、書き手が長さ 0 を 1 つ置く
            assert_eq!(values(h, "content-length"), [b"0"]);
            assert_eq!(values(h, "server"), [b"veil-mesh"]);
            assert_eq!(values(h, "date"), [fixture::FILTER_DATE.as_bytes()]);
        });
    }

    /// B-646 の第 6 段: メッシュのローカル応答の枠付けは書き手が決める。フィルタが `content-length` を消した・短い値や長い値に
    /// 替えた・2 つ目を足した応答も、`content-length` は送る本文の大きさの 1 つで、chunked にしない（HTTP/1.1 のキープ
    /// アライブ・HTTP/1.0 の閉じる接続とキープアライブの接続で、続く応答の区切りもずれない）
    #[cfg(feature = "wasm")]
    #[test]
    fn writer_owns_the_framing_of_a_mesh_reply() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let cases: Vec<(&str, testing::Mesh)> = [
            ("removed", fixture::REMOVE_LENGTH),
            ("short", fixture::SHORT_LENGTH),
            ("long and a second one", fixture::LONG_AND_SECOND_LENGTH),
        ]
        .into_iter()
        .map(|(name, f)| {
            (
                name,
                fixture::mesh_with(&[(fixture::PASS, f)], Opts::default()),
            )
        })
        .collect();
        crate::runtime::block_on(async move {
            for (name, m) in &cases {
                for reqs in [&[GET, GET][..], &[GET10][..], &[GET10_KEEP, GET10_KEEP][..]] {
                    let rs = h1_exchange(&m.ctx, reqs).await;
                    assert_eq!(rs.len(), reqs.len());
                    for r in &rs {
                        let what = format!("{name}: {:?}", String::from_utf8_lossy(reqs[0]));
                        assert_eq!(r.status, 503, "{what}");
                        assert_eq!(r.body, b"no healthy upstream", "{what}");
                        assert_eq!(values(&r.headers, "content-length"), [b"19"], "{what}");
                        assert!(values(&r.headers, "transfer-encoding").is_empty(), "{what}");
                    }
                }
            }
            cases
        });
    }

    /// B-646 の第 6 段: プラグインのローカル応答が自分の `content-type`（と違う値の `content-length`）を付けても、
    /// `content-type` はプラグインのもの 1 つ、`content-length` は本文の大きさ 1 つで届く。前のフィルタの応答ヘッダの段が
    /// 読む値も同じ（以前は `content-type: text/plain` と `content-length` を足して 2 つずつになった）
    #[cfg(feature = "wasm")]
    #[test]
    fn plugin_reply_keeps_its_content_type_and_gets_one_length() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = fixture::plugin_reply_mesh();
        crate::runtime::block_on(async move {
            let rs = h1_exchange(&m.ctx, &[GET, GET]).await;
            let len = fixture::PLUGIN_BODY.len().to_string();
            for r in &rs {
                assert_eq!(r.status, 403);
                assert_eq!(r.body, fixture::PLUGIN_BODY);
                assert_eq!(values(&r.headers, "content-type"), [b"application/json"]);
                assert_eq!(values(&r.headers, "content-length"), [len.as_bytes()]);
                assert_eq!(values(&r.headers, "x-seen-ct"), [b"application/json"]);
                assert_eq!(values(&r.headers, "x-seen-cl"), [len.as_bytes()]);
            }
        });
    }

    /// B-701: メッシュが作ったローカル応答への HEAD は、GET と同じヘッダ（`content-length` は GET の本文の大きさ）で本文を
    /// 送らない。キープアライブの接続で HEAD・GET・HEAD と送り、3 つの応答がずれずに読める（以前は HEAD への応答に本文を
    /// 付け、次の応答の前に残った）。転送の段（使える上流が無い 503）・ルートを選ぶ段（直接の応答）、Wasm のビルドでは
    /// フィルタを通したもの（`complete_headers` の書き手）とプラグインのローカル応答も
    #[test]
    fn head_then_get_on_a_kept_connection() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let direct = || Opts {
            direct: Some((200, DIRECT_BODY)),
            ..Opts::default()
        };
        #[allow(unused_mut)]
        let mut cases: Vec<(&str, testing::Mesh, u16, &'static [u8])> = vec![
            (
                "forward",
                testing::mesh(Opts::default()),
                503,
                &b"no healthy upstream"[..],
            ),
            ("direct", testing::mesh(direct()), 200, DIRECT_BODY),
        ];
        #[cfg(feature = "wasm")]
        cases.extend([
            (
                "forward, filter",
                fixture::mesh_with(&[(fixture::PASS, fixture::SEE)], Opts::default()),
                503,
                &b"no healthy upstream"[..],
            ),
            (
                "direct, filter",
                fixture::mesh_with(&[(fixture::PASS, fixture::SEE)], direct()),
                200,
                DIRECT_BODY,
            ),
            (
                "plugin reply",
                fixture::plugin_reply_mesh(),
                403,
                fixture::PLUGIN_BODY,
            ),
        ]);
        crate::runtime::block_on(async move {
            for (name, m, status, body) in &cases {
                let rs = h1_exchange(&m.ctx, &[HEAD, GET, HEAD]).await;
                let len = body.len().to_string();
                for (i, r) in rs.iter().enumerate() {
                    assert_eq!(r.status, *status, "{name}: response {i}");
                    assert_eq!(
                        values(&r.headers, "content-length"),
                        [len.as_bytes()],
                        "{name}: response {i}"
                    );
                    assert!(values(&r.headers, "connection").is_empty(), "{name}: kept");
                }
                assert!(
                    rs[0].body.is_empty() && rs[2].body.is_empty(),
                    "{name}: HEAD"
                );
                assert_eq!(rs[1].body, *body, "{name}: GET");
                assert_eq!(
                    values(&rs[0].headers, "content-type"),
                    values(&rs[1].headers, "content-type"),
                    "{name}: HEAD has the GET content-type"
                );
            }
            cases
        });
    }

    /// B-701: 204 のローカル応答（フォルトの注入）は `content-length` も本文も持たない（RFC 9110 §8.6。本文の
    /// `fault filter abort` は送らない。以前は本文を付け、キープアライブの次の応答の前に残った）。Wasm のフィルタを通した
    /// ものも同じで、フィルタは `content-length` を見ない
    #[test]
    fn local_reply_204_has_no_length_and_no_body() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let abort = || Opts {
            abort: Some(204),
            ..Opts::default()
        };
        #[allow(unused_mut)]
        let mut cases = vec![("no filter", testing::mesh(abort()))];
        #[cfg(feature = "wasm")]
        cases.push((
            "filter",
            fixture::mesh_with(&[(fixture::PASS, fixture::SEE)], abort()),
        ));
        crate::runtime::block_on(async move {
            for (name, m) in &cases {
                for r in h1_exchange(&m.ctx, &[GET, GET]).await {
                    assert_eq!(r.status, 204, "{name}");
                    assert!(values(&r.headers, "content-length").is_empty(), "{name}");
                    assert!(values(&r.headers, "transfer-encoding").is_empty(), "{name}");
                    assert!(r.body.is_empty(), "{name}");
                    #[cfg(feature = "wasm")]
                    if *name == "filter" {
                        assert_eq!(values(&r.headers, "x-seen-cl"), [b"-none-"]);
                    }
                }
            }
            cases
        });
    }

    /// B-646 の第 6 段: 応答の前に切れる上流（HTTP/2 の上流は `forward_to_h2`、HTTP/1.1 の上流は [`forward`]）は、ゲートウェイの
    /// 誤りとしても数える（`consecutive_gateway` が 2、`consecutive_5xx` が 5 なら 2 回で外す。Envoy は切断・リセットを 503
    /// として数える）。以前は HTTP/2 の上流の切断をゲートウェイの誤りに数えず、5 回まで外さなかった
    #[test]
    fn upstream_resets_count_as_gateway_failures() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        for proto in [UpstreamProto::Http2, UpstreamProto::Http1] {
            let m = testing::mesh(Opts {
                upstream: Some(testing::upstream(2, None)),
                proto,
                consecutive_5xx: 5,
                consecutive_gateway: 2,
                ..Opts::default()
            });
            let m = crate::runtime::block_on(async move {
                for i in 1..=2 {
                    assert!(!m.ejected(), "{proto:?}: ejected before reset {i}");
                    let r = h1_exchange(&m.ctx, &[GET_CLOSE]).await;
                    assert_eq!(r[0].status, 503, "{proto:?}");
                }
                m
            });
            assert!(
                m.ejected(),
                "HTTP/1.1 client, {proto:?} upstream: two resets eject it (consecutive_gateway = 2)"
            );
        }
    }

    /// B-723: HTTP/2 の上流から中継する本文を持たない応答（HEAD への応答・304・204）は、ヘッダだけで終わる（chunked も
    /// 終端の `0\r\n\r\n` も書かない）。`content-length` は HEAD と 304 が上流の値（表現の大きさ）、204 は無し。キープ
    /// アライブの接続で続く GET の応答がずれずに読める（以前はどの応答にも chunked と終端を書き、クライアントはヘッダで応答を
    /// 区切るので、終端の 5 バイトが次の応答の前に残った）。本文を持たない応答に DATA を付ける上流（`/rude`）の DATA も
    /// クライアントへ書かない。
    ///
    /// R8-1: 本文を持たない応答の後に上流が送るトレーラ（`/trailers`）・RST_STREAM（`/reset`）も読まずにヘッダで終える
    /// （トレーラの終端を書かず、リセットで接続を閉じない）。R8-2: HEAD・304 の `content-length` は、どのフィールドも数として
    /// 読めて全部が同じときだけ 1 つ書く（同じ値の 2 つ・`5, 5` の並びは 1 つの `5`、食い違う値・数でない値は書かない）
    #[test]
    fn no_body_responses_from_an_h2_upstream_end_on_the_head() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = testing::mesh(Opts {
            upstream: Some(testing::h2_upstream(8)),
            proto: UpstreamProto::Http2,
            ..Opts::default()
        });
        let five = Some(&b"5"[..]);
        let cases: Vec<(&str, &'static [u8], u16, Option<&[u8]>)> = vec![
            ("HEAD", HEAD, 200, five),
            ("304", GET_304, 304, five),
            ("204", GET_204, 204, None),
            ("HEAD, DATA anyway", HEAD_RUDE, 200, five),
            ("304, DATA anyway", GET_RUDE_304, 304, five),
            ("204, DATA anyway", GET_RUDE_204, 204, None),
            ("HEAD, trailers", req("HEAD", "/trailers"), 200, five),
            ("304, trailers", req("GET", "/trailers/304"), 304, five),
            ("204, trailers", req("GET", "/trailers/204"), 204, None),
            ("HEAD, reset", req("HEAD", "/reset"), 200, five),
            ("304, reset", req("GET", "/reset/304"), 304, five),
            ("204, reset", req("GET", "/reset/204"), 204, None),
            ("HEAD, equal lengths", req("HEAD", "/cl/agree"), 200, five),
            ("304, equal lengths", req("GET", "/cl/agree/304"), 304, five),
            ("304, a list", req("GET", "/cl/list/304"), 304, five),
            ("HEAD, lengths differ", req("HEAD", "/cl/differ"), 200, None),
            (
                "304, lengths differ",
                req("GET", "/cl/differ/304"),
                304,
                None,
            ),
            ("HEAD, not a number", req("HEAD", "/cl/bad"), 200, None),
            ("304, not a number", req("GET", "/cl/bad/304"), 304, None),
        ];
        crate::runtime::block_on(async move {
            for (name, first, status, len) in cases {
                let rs = h1_exchange(&m.ctx, &[first, GET]).await;
                let r = &rs[0];
                assert_eq!(r.status, status, "{name}");
                assert_eq!(
                    values(&r.headers, "content-length"),
                    len.into_iter().collect::<Vec<_>>(),
                    "{name}"
                );
                assert!(values(&r.headers, "transfer-encoding").is_empty(), "{name}");
                assert!(r.body.is_empty(), "{name}");
                assert!(values(&r.headers, "connection").is_empty(), "{name}: kept");
                // 続く GET は本文のある応答（chunked）
                assert_eq!(
                    (rs[1].status, &rs[1].body[..]),
                    (200, &b"hello"[..]),
                    "{name}"
                );
                assert_eq!(values(&rs[1].headers, "transfer-encoding"), [b"chunked"]);
            }
            m
        });
    }

    /// B-722: 中継する応答の本文の有無はクライアントが送ったメソッド（フィルタが書き換える前）で決める。フィルタが HEAD を
    /// GET に替えても、クライアントへは本文を送らない（`content-length` は上流の GET の値）。GET を HEAD に替えれば上流は本文を
    /// 返さないので、クライアントへは長さ 0 の本文で返す（上流の `content-length: 5` のまま送ると来ない本文を待つ）。HTTP/1.1・
    /// HTTP/2 の上流で、キープアライブの接続の続く要求がずれない
    #[cfg(feature = "wasm")]
    #[test]
    fn relay_body_follows_the_method_the_client_sent() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let mut cases = Vec::new();
        for proto in [UpstreamProto::Http1, UpstreamProto::Http2] {
            let up = || match proto {
                UpstreamProto::Http2 => testing::h2_upstream(8),
                _ => testing::h1_upstream(8),
            };
            for (rewrite, filter) in [
                ("HEAD to GET", fixture::TO_GET),
                ("GET to HEAD", fixture::TO_HEAD),
            ] {
                let m = fixture::mesh_with(
                    &[(filter, fixture::PASS)],
                    Opts {
                        upstream: Some(up()),
                        proto,
                        ..Opts::default()
                    },
                );
                cases.push((format!("{proto:?}, {rewrite}"), rewrite, m));
            }
        }
        crate::runtime::block_on(async move {
            for (name, rewrite, m) in &cases {
                if *rewrite == "HEAD to GET" {
                    let rs = h1_exchange(&m.ctx, &[HEAD, HEAD]).await;
                    for r in &rs {
                        assert_eq!(r.status, 200, "{name}");
                        assert!(r.body.is_empty(), "{name}");
                        assert_eq!(values(&r.headers, "content-length"), [b"5"], "{name}");
                        assert!(values(&r.headers, "transfer-encoding").is_empty(), "{name}");
                    }
                } else {
                    // HTTP/2 の上流は、HEAD にも DATA を付ける（`/rude`）・ストリームを終えない（`/stream`）ものでも、
                    // 本文を送らず、上流の終わりを待たない
                    let mut reqs = vec![GET, GET];
                    if name.starts_with("Http2") {
                        reqs.extend([req("GET", "/rude"), req("GET", "/stream"), GET]);
                    }
                    let rs = h1_exchange(&m.ctx, &reqs).await;
                    for r in &rs {
                        assert_eq!(r.status, 200, "{name}");
                        assert!(r.body.is_empty(), "{name}");
                        assert_eq!(values(&r.headers, "content-length"), [b"0"], "{name}");
                        assert!(values(&r.headers, "transfer-encoding").is_empty(), "{name}");
                    }
                    // 304 の `content-length` は表現の大きさなので、上流の値を残す（4 つの中継で同じ）
                    let rs = h1_exchange(&m.ctx, &[req("GET", "/304"), GET]).await;
                    let got: Vec<_> = rs
                        .iter()
                        .map(|r| (r.status, values(&r.headers, "content-length")))
                        .collect();
                    let want: [(u16, Vec<&[u8]>); 2] = [(304, vec![b"5"]), (200, vec![b"0"])];
                    assert_eq!(got, want, "{name}");
                }
            }
            cases
        });
    }

    /// B-724: プラグインのローカル応答のヘッダのうち、フィールドとして書けない名前（後ろに空白のある `content-length `・
    /// 疑似ヘッダの `:status`・`x:y`）は捨てる（以前は CR・LF・NUL だけを見て、HTTP/1.1 は書き手の `content-length` の隣に
    /// `content-length : 3` を書いた）。書ける `content-type` は残り、`content-length` は本文の大きさ 1 つ
    #[cfg(feature = "wasm")]
    #[test]
    fn plugin_reply_drops_headers_that_are_not_fields() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = fixture::mesh_with(
            &[(fixture::BAD_HEADER_REPLY, fixture::PASS)],
            Opts::default(),
        );
        crate::runtime::block_on(async move {
            let len = fixture::PLUGIN_BODY.len().to_string();
            for r in h1_exchange(&m.ctx, &[GET, GET]).await {
                assert_eq!(r.status, 403);
                assert_eq!(r.body, fixture::PLUGIN_BODY);
                assert_eq!(values(&r.headers, "content-length"), [len.as_bytes()]);
                assert_eq!(values(&r.headers, "content-type"), [b"application/json"]);
                assert!(
                    !r.headers
                        .iter()
                        .any(|(k, _)| k.iter().any(|b| matches!(*b, b':' | b' '))),
                    "{:?}",
                    r.headers
                );
            }
            m
        });
    }

    /// B-725: プラグインの 1xx のローカル応答は 500 で届く（ローカル応答は最後の応答。以前は長さも本文も無い 103 を送り、
    /// クライアントは最後の応答を待ち続けた）
    #[cfg(feature = "wasm")]
    #[test]
    fn plugin_reply_1xx_is_sent_as_500() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = fixture::mesh_with(&[(fixture::REPLY_103, fixture::PASS)], Opts::default());
        crate::runtime::block_on(async move {
            for r in h1_exchange(&m.ctx, &[GET, HEAD, GET]).await {
                assert_eq!(r.status, 500);
            }
            m
        });
    }

    /// R8-1: 本文を持たない応答（クライアントの HEAD をフィルタが GET に替えた要求）は、HTTP/2 の上流が本文を流し続けても
    /// （ストリームを終えない `/stream`）ヘッダで終え、キープアライブの接続の次の要求にすぐ答える（以前は上流のストリームが
    /// 終わるまで DATA を読み捨て、次の要求に答えなかった）
    #[cfg(feature = "wasm")]
    #[test]
    fn a_no_body_response_does_not_wait_for_a_streaming_upstream() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = fixture::mesh_with(
            &[(fixture::TO_GET, fixture::PASS)],
            Opts {
                upstream: Some(testing::h2_upstream(8)),
                proto: UpstreamProto::Http2,
                ..Opts::default()
            },
        );
        crate::runtime::block_on(async move {
            let rs = h1_exchange(&m.ctx, &[req("HEAD", "/stream"), GET]).await;
            assert_eq!(rs[0].status, 200);
            assert!(rs[0].body.is_empty());
            assert!(values(&rs[0].headers, "transfer-encoding").is_empty());
            assert!(values(&rs[0].headers, "content-length").is_empty());
            assert_eq!((rs[1].status, &rs[1].body[..]), (200, &b"hello"[..]));
            m
        });
    }

    /// B-736・B-745: プラグインのローカル応答の枠付けと接続のヘッダ（`content-length: 99`・`transfer-encoding`・`keep-alive`・
    /// `proxy-connection`・`upgrade`・`te`・`trailer`）は届かず、`content-length` は送る本文の大きさ 1 つ。`connection` の値に
    /// `close` を入れた応答は `connection: close` を書いて応答の後にメッシュが閉じ（以前は `connection` を捨てて接続を保った）、
    /// ほかの token だけなら接続を保つ（`connection` は書かない）。値の前後の空白は除き、制御文字のある組は捨てる
    #[cfg(feature = "wasm")]
    #[test]
    fn plugin_reply_framing_and_connection_fields() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let close = fixture::mesh_with(
            &[(fixture::FRAMING_CLOSE_REPLY, fixture::PASS)],
            Opts::default(),
        );
        let keep = fixture::mesh_with(
            &[(fixture::FRAMING_KEEP_REPLY, fixture::PASS)],
            Opts::default(),
        );
        let check = |r: &testing::H1Resp, name: &str| {
            let len = fixture::PLUGIN_BODY.len().to_string();
            assert_eq!(r.status, 200, "{name}");
            assert_eq!(r.body, fixture::PLUGIN_BODY, "{name}");
            assert_eq!(
                values(&r.headers, "content-length"),
                [len.as_bytes()],
                "{name}"
            );
            for n in [
                "transfer-encoding",
                "keep-alive",
                "proxy-connection",
                "upgrade",
                "te",
                "trailer",
                "x-ctl",
            ] {
                assert!(values(&r.headers, n).is_empty(), "{name}: {n}");
            }
            assert_eq!(values(&r.headers, "x-ok"), [b"1"], "{name}");
            assert_eq!(values(&r.headers, "x-pad"), [b"v"], "{name}");
        };
        crate::runtime::block_on(async move {
            let rs = testing::h1_exchange_closed(&close.ctx, &[GET]).await;
            check(&rs[0], "close");
            assert_eq!(values(&rs[0].headers, "connection"), [b"close"]);
            for r in h1_exchange(&keep.ctx, &[GET, GET]).await {
                check(&r, "keep-alive, x-foo");
                assert!(values(&r.headers, "connection").is_empty());
            }
            (close, keep)
        });
    }

    /// B-1137: アップグレードの要求でも、上流へ送る `connection` は固定の `upgrade` だけ（クライアントが並べた名前を次の段に
    /// 読ませて、veil の付けたヘッダを捨てさせない）。提示するプロトコルは `websocket` だけで、XFF・XFCC は veil の値
    #[test]
    // 理由付き allow: 試験の上流（同期のソケットの別スレッド。データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn b1137_upgrade_request_gets_a_fixed_connection_header() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        use std::io::{Read, Write};
        const WS: &[u8] = b"GET /ws HTTP/1.1\r\nhost: a\r\n\
            connection: Upgrade, x-forwarded-for, x-forwarded-client-cert\r\nconnection: x-mark\r\n\
            upgrade: websocket\r\nupgrade: h2c\r\nx-forwarded-client-cert: Hash=forged\r\n\r\n";
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = Vec::new();
            let mut b = [0u8; 4096];
            while !buf.ends_with(b"\r\n\r\n") {
                match s.read(&mut b) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                    _ => return,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello");
        });
        let mut m = testing::mesh(Opts {
            upstream: Some(addr),
            ..Opts::default()
        });
        let ctx = std::sync::Arc::get_mut(&mut m.ctx).unwrap();
        ctx.tls = true;
        ctx.peer_cert_hash = Some("abc".into());
        let hcm = std::sync::Arc::get_mut(&mut ctx.hcm).unwrap();
        hcm.websocket = true;
        hcm.use_remote_address = true;
        hcm.xfcc = crate::mesh::model::XfccMode::SanitizeSet;
        crate::runtime::block_on(async move {
            assert_eq!(h1_exchange(&m.ctx, &[WS]).await[0].status, 200);
        });
        let head = seen
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .to_ascii_lowercase();
        let lines = |name: &str| -> Vec<&str> {
            head.split("\r\n")
                .filter_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
                .collect()
        };
        assert_eq!(lines("connection"), ["upgrade"], "{head}");
        assert_eq!(lines("upgrade"), ["websocket"], "{head}");
        assert_eq!(lines("x-forwarded-for"), ["127.0.0.1"], "{head}");
        let xfcc = lines("x-forwarded-client-cert");
        assert!(
            xfcc.len() == 1 && xfcc[0].contains("hash=abc") && !xfcc[0].contains("forged"),
            "{head}"
        );
    }

    /// 受けた生のバイト列を記録する HTTP/1.1 の上流（接続を 1 本受ける）。要求の本文の終わりは印 [`END`] で見分け（枠付けが
    /// 壊れていても読める）、1 つ読むごとに 200（本文 `hello`）を返す
    fn raw_upstream() -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let out = seen.clone();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = Vec::new();
            loop {
                while !whole(&buf) {
                    let mut b = [0u8; 4096];
                    match s.read(&mut b) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                        _ => return,
                    }
                }
                let raw = String::from_utf8_lossy(&std::mem::take(&mut buf)).into_owned();
                out.lock().unwrap().push(raw);
                if s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello")
                    .is_err()
                {
                    return;
                }
            }
        });
        (addr, seen)
    }

    /// [`raw_upstream`] が要求の終わりと見る印
    const END: &[u8] = b"~end~";

    /// 印まで（チャンクの大きさの行〈`c`〉があれば終わりのチャンクまで）届いたか
    fn whole(buf: &[u8]) -> bool {
        let has = |p: &[u8]| memchr::memmem::find(buf, p).is_some();
        has(END) && (!has(b"\r\nc\r\n") || has(b"~end~\r\n0\r\n\r\n"))
    }

    /// B-746: 要求ヘッダの段のフィルタが書いた `content-length`・`transfer-encoding`（替える・2 つ目を足す・消す）は上流へ
    /// 届かず、上流が受ける枠付けはクライアントの本文のもの（以前は `content-length: 5` と `7` が届き、残りの本文が上流には
    /// 次の要求に見えた）。Content-Length の要求も chunked の要求も。キープアライブの 2 つ目の応答もずれない
    #[cfg(feature = "wasm")]
    #[test]
    fn b746_filter_request_framing_does_not_reach_the_upstream() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        const LEN: &[u8] = b"POST /l HTTP/1.1\r\nhost: a\r\ncontent-length: 12\r\n\r\nhello, ~end~";
        const CHUNKED: &[u8] =
            b"POST /c HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\nc\r\nhello, ~end~\r\n0\r\n\r\n";
        for filter in [fixture::REQUEST_FRAMING, fixture::REMOVE_REQUEST_FRAMING] {
            for (r, chunked) in [(LEN, false), (CHUNKED, true)] {
                let (addr, seen) = raw_upstream();
                let m = fixture::mesh_with(
                    &[(filter, fixture::PASS)],
                    Opts {
                        upstream: Some(addr),
                        ..Opts::default()
                    },
                );
                let m = crate::runtime::block_on(async move {
                    for r in h1_exchange(&m.ctx, &[r, r]).await {
                        assert_eq!((r.status, &r.body[..]), (200, &b"hello"[..]));
                    }
                    m
                });
                drop(m);
                let seen = std::mem::take(&mut *seen.lock().unwrap());
                assert_eq!(seen.len(), 2, "{seen:?}");
                for (i, raw) in seen.iter().enumerate() {
                    let head = raw.split("\r\n\r\n").next().unwrap();
                    let count = |l: &str| head.split("\r\n").filter(|h| *h == l).count();
                    let named = |n: &str| head.split("\r\n").filter(|h| h.starts_with(n)).count();
                    let want = if chunked { (0, 1) } else { (1, 0) };
                    assert_eq!(
                        (
                            named("content-length:"),
                            named("transfer-encoding:"),
                            count("content-length: 12"),
                            count("transfer-encoding: chunked")
                        ),
                        (want.0, want.1, want.0, want.1),
                        "request {i}: {raw:?}"
                    );
                }
            }
        }
    }

    /// B-1242: 制御プレーンの「ヘッダの削除」の `content-length`・`transfer-encoding` は当たらない（以前は上流へ長さの無い
    /// 本文を送り、残りが次の要求に見えた。応答も長さ無しで返した）。上流が受ける枠付けはクライアントの本文のもの
    #[test]
    fn b1242_control_plane_cannot_remove_the_framing_headers() {
        use crate::mesh::xds::{proto as p, translate};
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        const LEN: &[u8] = b"POST /l HTTP/1.1\r\nhost: a\r\ncontent-length: 12\r\n\r\nhello, ~end~";
        const CHUNKED: &[u8] =
            b"POST /c HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\nc\r\nhello, ~end~\r\n0\r\n\r\n";
        let remove = || {
            vec![
                "Content-Length".to_string(),
                "transfer-encoding".to_string(),
            ]
        };
        let rc = p::RouteConfiguration {
            request_headers_to_remove: remove(),
            response_headers_to_remove: remove(),
            virtual_hosts: vec![p::VirtualHost {
                domains: vec!["*".into()],
                request_headers_to_remove: remove(),
                response_headers_to_remove: remove(),
                routes: vec![p::Route {
                    r#match: Some(p::RouteMatch {
                        path_specifier: Some(p::route_match::PathSpecifier::Prefix("/".into())),
                        ..Default::default()
                    }),
                    action: Some(p::route::Action::NonForwardingAction(p::Empty {})),
                    request_headers_to_remove: remove(),
                    response_headers_to_remove: remove(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        for (req, chunked) in [(LEN, false), (CHUNKED, true)] {
            let mut t = translate::route_table(&rc, &mut Default::default()).unwrap();
            let (addr, seen) = raw_upstream();
            let mut m = testing::mesh(Opts {
                upstream: Some(addr),
                ..Opts::default()
            });
            // 変換した削除の指定を、試験の受け口の表（上流へ転送するルート）に載せる
            {
                let ctx = Arc::get_mut(&mut m.ctx).unwrap();
                let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
                let crate::mesh::model::RouteRef::Inline(table) = &mut hcm.routes else {
                    unreachable!()
                };
                let table = Arc::get_mut(table).unwrap();
                table.request_ops = std::mem::take(&mut t.request_ops);
                table.response_ops = std::mem::take(&mut t.response_ops);
                let (vh, from) = (&mut table.vhosts[0], &mut t.vhosts[0]);
                vh.request_ops = std::mem::take(&mut from.request_ops);
                vh.response_ops = std::mem::take(&mut from.response_ops);
                vh.routes[0].request_ops = std::mem::take(&mut from.routes[0].request_ops);
                vh.routes[0].response_ops = std::mem::take(&mut from.routes[0].response_ops);
            }
            let m = crate::runtime::block_on(async move {
                for r in h1_exchange(&m.ctx, &[req, req]).await {
                    assert_eq!((r.status, &r.body[..]), (200, &b"hello"[..]));
                    assert_eq!(values(&r.headers, "content-length"), [b"5"]);
                }
                m
            });
            drop(m);
            let seen = std::mem::take(&mut *seen.lock().unwrap());
            assert_eq!(seen.len(), 2, "{seen:?}");
            for (i, raw) in seen.iter().enumerate() {
                let head = raw.split("\r\n\r\n").next().unwrap();
                let count = |l: &str| head.split("\r\n").filter(|h| *h == l).count();
                let want = if chunked { (0, 1) } else { (1, 0) };
                assert_eq!(
                    (
                        count("content-length: 12"),
                        count("transfer-encoding: chunked")
                    ),
                    want,
                    "request {i}: {raw:?}"
                );
            }
        }
    }

    /// B-746: 応答ヘッダの段のフィルタが書いた `transfer-encoding`・`content-length` は届かず（続く応答もずれない）、
    /// `connection: close` は閉じる求め（`connection: close` を 1 つ書いて応答の後にメッシュが閉じる）。転送した応答
    /// （HTTP/1.1・HTTP/2 の上流）とメッシュのローカル応答（フォルトの注入）のどちらも
    #[cfg(feature = "wasm")]
    #[test]
    fn b746_filter_response_framing_and_connection_close() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let up = |h2: bool, abort: Option<u16>| Opts {
            upstream: Some(if h2 {
                testing::h2_upstream(8)
            } else {
                testing::h1_upstream(8)
            }),
            proto: if h2 {
                UpstreamProto::Http2
            } else {
                UpstreamProto::Http1
            },
            abort,
            ..Opts::default()
        };
        let mesh = |f: &str, o: Opts| fixture::mesh_with(&[(fixture::PASS, f)], o);
        crate::runtime::block_on(async move {
            for h2 in [false, true] {
                let m = mesh(fixture::RESPONSE_CHUNKED, up(h2, None));
                for r in h1_exchange(&m.ctx, &[GET, GET]).await {
                    assert_eq!((r.status, &r.body[..]), (200, &b"hello"[..]), "h2: {h2}");
                    // HTTP/2 の上流の本文はフィルタに関わらず chunked で中継する
                    let (len, te) = if h2 { (0, 1) } else { (1, 0) };
                    assert_eq!(values(&r.headers, "content-length").len(), len, "h2: {h2}");
                    assert_eq!(values(&r.headers, "transfer-encoding").len(), te);
                    assert!(values(&r.headers, "connection").is_empty());
                }
                let c = mesh(fixture::RESPONSE_CLOSE, up(h2, None));
                let rs = testing::h1_exchange_closed(&c.ctx, &[GET]).await;
                assert_eq!((rs[0].status, &rs[0].body[..]), (200, &b"hello"[..]));
                assert_eq!(values(&rs[0].headers, "connection"), [b"close"], "h2: {h2}");
            }
            let c = mesh(fixture::RESPONSE_CLOSE, up(false, Some(503)));
            let rs = testing::h1_exchange_closed(&c.ctx, &[GET]).await;
            assert_eq!(rs[0].status, 503);
            assert_eq!(values(&rs[0].headers, "connection"), [b"close"], "local");
        });
    }

    /// B-746: 要求ヘッダの段のフィルタが足した `te: trailers` は HTTP/2 の上流に届く（gRPC の要求に直すフィルタ）。
    /// `te: trailers, deflate` は届かない
    #[cfg(feature = "wasm")]
    #[test]
    fn b746_filter_te_trailers_reaches_an_h2_upstream() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        crate::runtime::block_on(async move {
            for (filter, te) in [
                (fixture::ADD_TE_TRAILERS, &b"trailers"[..]),
                (fixture::ADD_TE_LIST, b""),
                (fixture::PASS, b""),
            ] {
                let m = fixture::mesh_with(
                    &[(filter, fixture::PASS)],
                    Opts {
                        upstream: Some(testing::h2_upstream(8)),
                        proto: UpstreamProto::Http2,
                        ..Opts::default()
                    },
                );
                let rs = h1_exchange(&m.ctx, &[req("GET", "/te")]).await;
                assert_eq!((rs[0].status, &rs[0].body[..]), (200, &b"hello"[..]));
                assert_eq!(values(&rs[0].headers, "x-te"), [te]);
            }
        });
    }

    /// B-746: 上流（HTTP/1.1）の応答が chunked のとき、フィルタが足した `content-length`（2 つ）は届かず、クライアントには
    /// `transfer-encoding: chunked` 1 つと本文の全部が届く
    #[cfg(feature = "wasm")]
    #[test]
    fn b746_filter_length_on_a_chunked_response_is_dropped() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        // 応答ごとに上流の接続を張り直す（`connection: close`）。クライアントの接続は保つ
        const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let m = fixture::mesh_with(
            &[(fixture::PASS, fixture::LONG_AND_SECOND_LENGTH)],
            Opts {
                upstream: Some(testing::upstream(2, Some(REPLY))),
                ..Opts::default()
            },
        );
        crate::runtime::block_on(async move {
            for r in h1_exchange(&m.ctx, &[GET, GET]).await {
                assert_eq!((r.status, &r.body[..]), (200, &b"hello"[..]));
                assert!(values(&r.headers, "content-length").is_empty());
                assert_eq!(values(&r.headers, "transfer-encoding"), [b"chunked"]);
            }
            m
        });
    }

    /// B-746: 要求ヘッダの段のフィルタが `upgrade` を消した WebSocket の要求は、普通の要求として上流へ渡す（`connection` も
    /// 渡さず、応答の後も接続を保つ）。消さなければアップグレードの要求のまま
    #[cfg(feature = "wasm")]
    #[test]
    fn b746_removing_upgrade_forwards_an_ordinary_request() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        const WS: &[u8] = b"GET /ws HTTP/1.1\r\nhost: a\r\nconnection: Upgrade\r\nupgrade: websocket\r\nx-mark: ~end~\r\n\r\n";
        for (filter, removed) in [(fixture::REMOVE_UPGRADE, true), (fixture::PASS, false)] {
            let (addr, seen) = raw_upstream();
            let mut m = fixture::mesh_with(
                &[(filter, fixture::PASS)],
                Opts {
                    upstream: Some(addr),
                    ..Opts::default()
                },
            );
            let ctx = std::sync::Arc::get_mut(&mut m.ctx).unwrap();
            std::sync::Arc::get_mut(&mut ctx.hcm).unwrap().websocket = true;
            let reqs: &[&'static [u8]] = if removed { &[WS, WS] } else { &[WS] };
            let m = crate::runtime::block_on(async move {
                for r in h1_exchange(&m.ctx, reqs).await {
                    assert_eq!((r.status, &r.body[..]), (200, &b"hello"[..]));
                }
                m
            });
            drop(m);
            let seen = std::mem::take(&mut *seen.lock().unwrap());
            assert_eq!(seen.len(), reqs.len(), "{seen:?}");
            for raw in &seen {
                let lower = raw.to_ascii_lowercase();
                assert_eq!(lower.contains("\r\nupgrade:"), !removed, "{raw:?}");
                assert_eq!(
                    lower.contains("\r\nconnection: upgrade"),
                    !removed,
                    "{raw:?}"
                );
            }
        }
    }

    /// B-701 の見直し（R8-7）: アクセスログ（要求のメトリクスも同じ値）の送った本文のバイト数は書き手が実際に送ったもの:
    /// HEAD への応答・本文を付けた 204 の直接の応答は 0、GET は本文の大きさ。書けなかった応答（クライアントが読まずに閉じた
    /// 要求）は 0（以前は書いた結果を見ずに本文の大きさを記録した）
    #[test]
    // 理由付き allow: 試験のアクセスログのファイルを消す（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn access_log_records_the_body_bytes_sent() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let logs = [
            testing::access_log_path("200"),
            testing::access_log_path("204"),
            testing::access_log_path("gone"),
        ];
        let direct = |status: u16, body: &'static [u8], log: &std::path::Path| {
            testing::mesh(Opts {
                direct: Some((status, body)),
                access_log: Some(log.to_path_buf()),
                ..Opts::default()
            })
        };
        let big: &'static [u8] = Box::leak(vec![b'x'; 32 << 20].into_boxed_slice());
        let ms = [
            direct(200, DIRECT_BODY, &logs[0]),
            direct(204, DIRECT_BODY, &logs[1]),
            direct(200, big, &logs[2]),
        ];
        let ms = crate::runtime::block_on(async move {
            let rs = h1_exchange(&ms[0].ctx, &[GET, HEAD]).await;
            assert_eq!((rs[0].status, &rs[0].body[..]), (200, DIRECT_BODY));
            assert_eq!((rs[1].status, rs[1].body.len()), (200, 0));
            for r in h1_exchange(&ms[1].ctx, &[GET, HEAD]).await {
                assert_eq!((r.status, r.body.len()), (204, 0));
            }
            testing::h1_abandon(&ms[2].ctx, GET).await;
            ms
        });
        let lines: Vec<Vec<String>> = logs
            .iter()
            .zip([2, 2, 1])
            .map(|(l, n)| testing::access_log_lines(l, n))
            .collect();
        for l in &logs {
            let _ = std::fs::remove_file(l);
        }
        drop(ms);
        assert_eq!(lines[0], ["200 11", "200 0"]);
        assert_eq!(lines[1], ["204 0", "204 0"]);
        assert_eq!(lines[2], ["200 0"]);
    }

    // ---- B-1306: トレーラの確かめを、切れ目と上限の境で見る ----

    struct Pieces(std::collections::VecDeque<Vec<u8>>);

    impl AsyncReadRent for Pieces {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            mut buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            let Some(c) = self.0.pop_front() else {
                return (Ok(0), buf);
            };
            assert!(c.len() <= buf.bytes_total());
            // SAFETY: write_ptr は bytes_total バイト書ける（上で確かめた）。書いた分だけ初期化済みにする
            unsafe {
                std::ptr::copy_nonoverlapping(c.as_ptr(), buf.write_ptr(), c.len());
                buf.set_init(c.len());
            }
            (Ok(c.len()), buf)
        }
    }

    #[derive(Default)]
    struct Sink(Vec<u8>);

    impl crate::runtime::io::AsyncWriteRent for Sink {
        async fn write<T: crate::runtime::buf::IoBuf>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            // SAFETY: read_ptr は bytes_init バイトの初期化済みの領域を指す
            let b = unsafe { std::slice::from_raw_parts(buf.read_ptr(), buf.bytes_init()) };
            self.0.extend_from_slice(b);
            (Ok(b.len()), buf)
        }

        async fn shutdown(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// 本文、除いた後の本文、中身（枠をほどいた物）
    const TRAILER_CASES: &[(&str, &str, &str)] = &[
        ("0\r\n\r\n", "0\r\n\r\n", ""),
        ("3\r\na_c\r\n0\r\n\r\n", "3\r\na_c\r\n0\r\n\r\n", "a_c"),
        ("0\r\nx_a: 1\r\n\r\n", "0\r\n\r\n", ""),
        (
            "1\r\n_\r\n0\r\nx-a: 1\r\nx_b: 2\r\nx-c: 3_\r\nX_B: 4\r\n\r\n",
            "1\r\n_\r\n0\r\nx-a: 1\r\nx-c: 3_\r\n\r\n",
            "_",
        ),
        (
            "0\r\nx_a: 1\r\nx_a: 2\r\nx-d: 3\r\n\r\n",
            "0\r\nx-d: 3\r\n\r\n",
            "",
        ),
        (
            "0\r\n x: 1\r\ny: 2\r\n\r\n",
            "0\r\n x: 1\r\ny: 2\r\n\r\n",
            "",
        ),
        (
            "0\r\nx_a: 1\r\n\tb: 2\r\n c\r\nx-d: 3\r\n e\r\n\r\n",
            "0\r\nx-d: 3\r\n e\r\n\r\n",
            "",
        ),
        ("0\r\nx_a\r\nx-b\r\n_\r\n\r\n", "0\r\nx-b\r\n\r\n", ""),
        (
            "1;a_b=c\r\n_\r\n2\r\n\r\n\r\n00;x_y\r\nq: a_b\r\n\r\n",
            "1;a_b=c\r\n_\r\n2\r\n\r\n\r\n00;x_y\r\nq: a_b\r\n\r\n",
            "_\r\n",
        ),
    ];

    /// `full` を `cuts` で切り、最初の片を読み済みの分、残りを届く順にする
    fn split_at_cuts(full: &[u8], cuts: &[usize]) -> (BytesMut, Pieces) {
        let mut parts = Vec::new();
        let mut from = 0;
        for &c in cuts.iter().chain([&full.len()]) {
            parts.push(full[from..c].to_vec());
            from = c;
        }
        let acc = BytesMut::from(&parts.remove(0)[..]);
        parts.retain(|p| !p.is_empty());
        (acc, Pieces(parts.into()))
    }

    fn unread(acc: &[u8], p: &Pieces) -> Vec<u8> {
        let mut v = acc.to_vec();
        p.0.iter().for_each(|x| v.extend_from_slice(x));
        v
    }

    fn refused_trailer(e: &io::Error) -> bool {
        e.get_ref().is_some_and(|c| c.is::<UnderscoreTrailer>())
    }

    async fn one_split(
        case: &(&str, &str, &str),
        names: UnderscoreNames,
        next: &[u8],
        cuts: &[usize],
    ) {
        let (sent, left, data) = *case;
        let full = [sent.as_bytes(), next].concat();
        let refuse = names == UnderscoreNames::Reject && sent != left;
        let framing = Framing::Chunked(names);
        let want = if names == UnderscoreNames::Drop {
            left
        } else {
            sent
        };
        let at = format!("{names:?} {sent:?} next {} cuts {cuts:?}", next.len());

        // HTTP/1.1 の上流。`buffered` は、先に `buffered_body` が同じ `acc` を見た後（再試行・ミラーの道）
        for buffered in [0, 1, 2] {
            let (mut acc, mut io) = split_at_cuts(&full, cuts);
            for _ in 0..buffered {
                if let Some(n) = buffered_body(&mut acc, framing) {
                    assert!(!refuse, "{at}");
                    assert_eq!(&acc[..n], want.as_bytes(), "{at}");
                }
            }
            let mut w = Sink::default();
            let r = copy_req_body(&mut io, &mut acc, &mut w, framing, &Cell::new(false)).await;
            if refuse {
                assert!(refused_trailer(&r.unwrap_err()), "{at}");
                let head = sent.find("0\r\nx").unwrap() + 3;
                assert!(
                    w.0.len() <= head && sent.as_bytes().starts_with(&w.0),
                    "{at}"
                );
            } else {
                assert_eq!(r.unwrap(), want.len() as u64, "{at}");
                assert_eq!(w.0, want.as_bytes(), "{at}");
                assert_eq!(unread(&acc, &io), next, "{at}");
            }
        }

        // 読み捨て（断った後の次の要求の切れ目）
        let (mut acc, mut io) = split_at_cuts(&full, cuts);
        discard_body(&mut io, &mut acc, framing).await.unwrap();
        assert_eq!(unread(&acc, &io), next, "discard {at}");

        // HTTP/2 の上流
        let (mut acc, mut io) = split_at_cuts(&full, cuts);
        let (mut st, rx) = crate::http2::upstream_mux::b1306_stream();
        let mut total = 0;
        let r = match names {
            UnderscoreNames::Allow => dechunk_into(&mut io, &mut acc, &st, &mut total).await,
            n => dechunk_checked(&mut io, &mut acc, &st, n, &mut total).await,
        };
        st.finish_request();
        let mut got = Vec::new();
        while let Some(b) = rx.recv().await {
            got.extend_from_slice(&b);
        }
        assert_eq!(got, data.as_bytes(), "h2 {at}");
        assert_eq!(total, data.len() as u64, "h2 {at}");
        if refuse {
            assert!(refused_trailer(&r.unwrap_err()), "h2 {at}");
        } else {
            r.unwrap();
            assert_eq!(unread(&acc, &io), next, "h2 {at}");
        }
    }

    #[test]
    fn b1306_trailers_at_every_two_cuts() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        crate::runtime::block_on(async {
            let mut runs = 0;
            for case in TRAILER_CASES {
                for next in [&b""[..], b"GET /n_"] {
                    let len = case.0.len() + next.len();
                    for names in [
                        UnderscoreNames::Allow,
                        UnderscoreNames::Drop,
                        UnderscoreNames::Reject,
                    ] {
                        for i in 0..=len {
                            for j in i..=len {
                                one_split(case, names, next, &[i, j]).await;
                                runs += 1;
                            }
                        }
                        // 1 バイトずつ
                        one_split(case, names, next, &(0..len).collect::<Vec<_>>()).await;
                    }
                }
            }
            eprintln!("b1306: {runs} splits");
        });
    }

    /// トレーラの大きさの上限（16 KiB）と、溜める上限（64 KiB）の境で、確かめる枝と確かめない枝の受け入れる範囲が同じ
    #[test]
    fn b1306_limits_match_the_unchecked_branch() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        crate::runtime::block_on(async {
            for (extra, ok) in [(0usize, true), (1, false)] {
                let max = crate::http_utils::MAX_CHUNK_TRAILERS as usize;
                let line = format!("x_a: {}\r\n", "v".repeat(max - 5 - 4 + extra));
                let sent = format!("0\r\n{line}b: 1\r\n\r\n");
                for framing in [
                    Framing::Chunked(UnderscoreNames::Allow),
                    Framing::Chunked(UnderscoreNames::Drop),
                ] {
                    for step in [997, 8192, usize::MAX] {
                        let cuts: Vec<usize> = (0..sent.len())
                            .step_by(step.min(sent.len()))
                            .skip(1)
                            .collect();
                        // 1 回の読みは READ_CHUNK まで
                        let cuts = if cuts.is_empty() {
                            vec![sent.len()]
                        } else {
                            cuts
                        };
                        let (mut acc, mut io) = split_at_cuts(sent.as_bytes(), &cuts);
                        let mut w = Sink::default();
                        let r =
                            copy_req_body(&mut io, &mut acc, &mut w, framing, &Cell::new(false))
                                .await;
                        assert_eq!(r.is_ok(), ok, "{framing:?} {extra} {step}");
                        if ok && framing != Framing::Chunked(UnderscoreNames::Allow) {
                            assert_eq!(w.0, b"0\r\nb: 1\r\n\r\n");
                        }
                    }
                }
            }
            for over in [0usize, 1] {
                // 除いた後の大きさが、溜める上限ちょうど・1 つ超える
                let n = RETRY_BODY_LIMIT - 6 - 2 - 5 + over;
                let sent = format!("{n:x}\r\n{}\r\n0\r\nx_a: 1\r\n\r\nGET", "b".repeat(n));
                let framing = Framing::Chunked(UnderscoreNames::Drop);
                let mut acc = BytesMut::from(sent.as_bytes());
                let got = buffered_body(&mut acc, framing);
                assert_eq!(got, (over == 0).then_some(RETRY_BODY_LIMIT));
                let mut w = Sink::default();
                let total = copy_req_body(
                    &mut Pieces(Default::default()),
                    &mut acc,
                    &mut w,
                    framing,
                    &Cell::new(false),
                )
                .await
                .unwrap();
                assert_eq!(
                    (total, w.0.len()),
                    ((RETRY_BODY_LIMIT + over) as u64, total as usize)
                );
                assert_eq!(&acc[..], b"GET");
            }
        });
    }
}

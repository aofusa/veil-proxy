//! ストリーミング用の関数（要求の head の構築・パスの計算・ストリームの駆動。F-32）
//!
//! F-233 で `src/http3_server.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// F-32: ストリーミング用フリー関数（リクエスト head 構築・パス計算・ストリーム駆動）
// ====================

/// プレフィックス除去 + `path_prefix` 連結でバックエンドへ送るパスを構築する。
/// `handle_proxy` と同一ロジック（挙動を一致させるため共有）。
pub(super) fn compute_backend_path(target: &ProxyTarget, req_path: &[u8], prefix: &[u8]) -> String {
    let path_str = std::str::from_utf8(req_path).unwrap_or("/");
    compute_upstream_request_path(path_str, prefix, &target.path_prefix, false)
}

/// 上流リクエストパスを構築する。
///
/// - `preserve_full_path = true`（gRPC）: ルート `/*` プレフィックスを除去せずフルパスを返す（B-39）
/// - それ以外: `prefix` を剥がし `target_path_prefix` を前置
pub(super) fn compute_upstream_request_path(
    path_str: &str,
    prefix: &[u8],
    target_path_prefix: &str,
    preserve_full_path: bool,
) -> String {
    // B-322: gRPC（クライアントの content-type で決まる）でフルパスを保つのは、上流の URL にパスが無いときだけ。
    // パスを書いたルートはいつもその書き換えに従う（以前はクライアントが content-type で書き換えを外し、
    // 設定の対応付けの外のパスを上流へ要求できた。F45）
    if preserve_full_path && target_path_prefix.trim_matches('/').is_empty() {
        return if path_str.is_empty() {
            "/".to_string()
        } else {
            path_str.to_string()
        };
    }

    let sub_path = if prefix.is_empty() {
        path_str.to_string()
    } else {
        // 接頭辞の末尾の `/` は残す（`path = "/"` のルートで `//admin/x` を `/admin/x` にしない。HTTP/1.1・HTTP/2 と同じ）
        let prefix_str = std::str::from_utf8(prefix)
            .unwrap_or("")
            .trim_end_matches('/');
        if let Some(remaining) = path_str.strip_prefix(prefix_str) {
            let base = target_path_prefix.trim_end_matches('/');
            if remaining.is_empty() {
                if base.is_empty() {
                    "/".to_string()
                } else {
                    format!("{}/", base)
                }
            } else if remaining.starts_with('/') {
                if base.is_empty() {
                    remaining.to_string()
                } else {
                    format!("{}{}", base, remaining)
                }
            } else if base.is_empty() {
                format!("/{}", remaining)
            } else {
                format!("{}/{}", base, remaining)
            }
        } else {
            path_str.to_string()
        }
    };
    if sub_path.is_empty() {
        "/".to_string()
    } else {
        sub_path
    }
}

/// リクエストヘッダが gRPC（`application/grpc*`）かどうかを判定する。
#[cfg(feature = "grpc")]
pub(super) fn header_pairs_indicate_grpc(headers: &[(Vec<u8>, Vec<u8>)]) -> bool {
    headers.iter().any(|(n, v)| {
        n.eq_ignore_ascii_case(b"content-type") && crate::grpc::headers::is_grpc_content_type(v)
    })
}

/// gRPC over H3 の初期応答ヘッダから、trailers / 擬似ヘッダ / 重複を除外する（B-41）。
///
/// `grpc-status` / `grpc-message` は `send_additional_headers` の trailers 専用にし、
/// 初期 HEADERS には載せない。
#[cfg(feature = "grpc")]
pub(super) fn filter_h3_grpc_initial_headers<'a>(
    headers: &'a [(&'a [u8], &'a [u8])],
) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + 'a {
    headers.iter().copied().filter(|(name, _)| {
        *name != b":status"
            && !name.eq_ignore_ascii_case(b"content-type")
            && !name.eq_ignore_ascii_case(b"grpc-status")
            && !name.eq_ignore_ascii_case(b"grpc-message")
            && !name.eq_ignore_ascii_case(b"content-length")
    })
}

/// ホップバイホップヘッダを除き、必要なら CL/CE を除いたうえで trailers をマージする（B-39）。
pub(super) fn merge_response_headers_and_trailers(
    headers: &[(Vec<u8>, Vec<u8>)],
    trailers: &[(Vec<u8>, Vec<u8>)],
    skip_content_length_encoding: bool,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut owned: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(headers.len() + trailers.len());
    for (name, value) in headers {
        if name.eq_ignore_ascii_case(b"connection")
            || name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"keep-alive")
        {
            continue;
        }
        if skip_content_length_encoding
            && (name.eq_ignore_ascii_case(b"content-length")
                || name.eq_ignore_ascii_case(b"content-encoding"))
        {
            continue;
        }
        owned.push((name.clone(), value.clone()));
    }
    for (name, value) in trailers {
        if !owned.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            owned.push((name.clone(), value.clone()));
        }
    }
    owned
}

/// HTTP/1.1 リクエスト head（リクエストライン + ヘッダ、**末尾の空行は含めない**）を構築する。
///
/// ボディフレーミング（`Transfer-Encoding: chunked` か無しか）と末尾の空行は、**実際に
/// ボディデータが来たか**をバックエンドタスクが判定してから付与する（HTTP/3 では HEADERS
/// 受信時点でボディ有無が確定しないため。例: h3 クライアントが HEADERS と fin を別送する GET は
/// `more_frames=true` でもボディなし）。B-104: `Connection: close` は付けない（HTTP/1.1 の既定の
/// キープアライブで上流接続をワーカーのプールへ返して再利用する）。
pub(super) fn build_h1_request_head(
    target: &ProxyTarget,
    method: &[u8],
    final_path: &str,
    headers: &[h3::Header],
    security: &SecurityConfig,
    added: &crate::proxy::AddedHeaders,
) -> Vec<u8> {
    let mut req = Vec::with_capacity(512);
    req.extend_from_slice(method);
    req.push(b' ');
    req.extend_from_slice(final_path.as_bytes());
    req.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    req.extend_from_slice(target.host.as_bytes());
    if !target.is_default_port() {
        req.push(b':');
        let mut port_buf = itoa::Buffer::new();
        req.extend_from_slice(port_buf.format(target.port).as_bytes());
    }
    req.extend_from_slice(b"\r\n");

    // F-236（F2・F4）: 名前・値の検査（QPACK は任意のバイトを運べる）、content-length・host・expect の除去、
    // [route.security] の要求ヘッダの方針
    crate::proxy::write_h1_forward_headers(
        &mut req,
        headers.iter().map(|h| (h.name(), h.value())),
        security,
        added,
    );

    // ボディフレーミングと末尾空行はタスク側で付与する。
    req
}

/// 本文を待たずに中継する要求（`Decision::Stream`）のアクセスログの材料（B-588）。メインループの `ProxyStream` が持つ
pub(super) struct StreamedLog {
    /// `classify` が読み終えた要求のヘッダの表のうち、記録のときに読む `:method`・`:path`・`:authority`・User-Agent だけ
    /// （移しただけで写していない）
    pub(super) headers: Vec<h3::Header>,
    /// 要求の開始の時刻（見出しを分類した時点）
    pub(super) start: Instant,
}

impl StreamedLog {
    /// `classify` が読み終えた要求のヘッダの表から、記録が読む 4 つだけを残して持つ（B-619。`retain` は確保しない。
    /// ほかのヘッダはここで解放する。以前は表を丸ごとストリームの終わりまで持ち、大きなヘッダの長いストリームでは
    /// 読まないヘッダを 1 ストリームあたり最大約 8 KB 持ち続けた）。開始の時刻もここで読む
    pub(super) fn new(mut headers: Vec<h3::Header>) -> Self {
        headers.retain(|h| {
            let name = h.name();
            name == b":method"
                || name == b":path"
                || name == b":authority"
                || name.eq_ignore_ascii_case(b"user-agent")
        });
        Self {
            headers,
            start: Instant::now(),
        }
    }
}

/// 本文を待たずに中継した要求を、ストリームを表から外すときにアクセスログとメトリクスへ 1 回記録する（B-588。以前はこの
/// 経路の要求を、成功の応答も含めて記録しなかった）。
///
/// 記録するのは応答の見出しを quiche へ渡した要求だけ（応答の前にクライアントが去った・不正な要求で閉じたもの、決まった
/// 応答の見出しを送れないまま終わったものは記録しない）。ステータスはクライアントへ送った見出しのもの（上流の応答、
/// タスクが返した 502・504、stale-if-error の保存した応答、メインループが代わりに返した 413・502）。応答の大きさは quiche へ
/// 渡した本文のバイト数（見出しは数えない。見出しの後でリセットした要求はそこまで）、要求の本文の大きさはクライアントから
/// 受け取ったバイト数。材料を取り出すので 2 回は記録しない
pub(super) fn log_streamed_request(ps: &mut ProxyStream, client_ip: &str) {
    let Some(log) = ps.log.take() else {
        return;
    };
    if ps.resp_status == 0 {
        return;
    }
    // 送った量は本文のバイト数と見出し 1 つにつき 1（B-487 の見張りの値。この経路の見出しは 1 つ）。メインループが代わりに
    // 返した決まった応答も同じ送り方で数える（B-617）
    let resp_body = ps.send_watch.sent.saturating_sub(1);
    // `classify` と同じ読み方（疑似ヘッダが無ければ GET・`/`）
    let mut method: &[u8] = b"GET";
    let mut path: &[u8] = b"/";
    let mut authority: &[u8] = b"";
    let mut user_agent: &[u8] = b"";
    for h in &log.headers {
        let name = h.name();
        if name == b":method" {
            method = h.value();
        } else if name == b":path" {
            path = h.value();
        } else if name == b":authority" {
            authority = h.value();
        } else if name.eq_ignore_ascii_case(b"user-agent") {
            user_agent = h.value();
        }
    }
    log_access(
        method,
        authority,
        path,
        user_agent,
        ps.req_bytes_total,
        ps.resp_status,
        resp_body,
        log.start,
        client_ip,
        "",
    );
}

/// 1 ストリームの駆動結果。`(did_work, done)`。`did_work` は F-151 のダーティ集合維持判定
/// （進捗があれば呼び出し側がダーティのまま再投入する）、`done` が `true` なら呼び出し側が
/// `proxy_streams` から除去する。
///
/// 呼ぶのは `drive_proxy_streams` の 1 回の駆動と、`#[cold]` の `drive_proxy_streams_by_urgency`（F-360）・
/// `PrioLevels::drive_long`（B-938）。呼び元が 2 つ以上になると、ここと、ここが呼ぶ `drive_request_pump`・
/// `drive_response_flush` がメインループへ展開されなくなる（信号の無い要求の命令数が増える。F-360 の計測）ので、3 つとも
/// `#[inline(always)]` にする（`#[cold]` の側は自分の写しを持つ）
///
/// `levels` は接続の [`PrioLevels`]。内部の urgency 0 の仕事（送り直しを待つ見出し・決まった応答）を作った所だけが
/// [`PRIO_URGENT_WORK`] を立てる（`drive_response_flush`。駆動のループはストリームごとに数え直さない。F-360）
#[inline(always)]
pub(super) fn drive_proxy_stream(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    ps: &mut ProxyStream,
    levels: &mut PrioLevels,
) -> (bool, bool) {
    let pump_work = drive_request_pump(h3, conn, stream_id, ps);
    // B-648: pump が要求の側のリセットを見つけた。応答は送らず、呼び出し側がリセットのイベントと同じく終える
    if ps.req_reset {
        return (true, true);
    }
    let flush_work = drive_response_flush(h3, conn, stream_id, ps, levels);
    // 完了条件: レスポンス fin 送出済み かつ リクエスト側クローズ済み。
    let done = ps.resp_fin_sent && ps.req_tx.is_none() && ps.req_pending.is_empty();
    (pump_work || flush_work, done)
}

/// リクエストボディ pump: `recv_body` → req チャネル（フロー制御 + バックプレッシャ）。
///
/// F-151: 戻り値は「1 件でも進捗があったか」。フロー制御で完全にブロックされた
/// （`Full`/`is_full`）だけの呼び出しは `false`（進捗なし）とし、ダーティ集合からの
/// ビジーループ再投入を避ける。それ以外の状態遷移（送出・EOF 検出・破棄）は `true` とし、
/// B-12 の不変条件（イベントが残っているのに誰も見なくなる経路を作らない）を安全側に倒す。
#[inline(always)]
pub(super) fn drive_request_pump(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    ps: &mut ProxyStream,
) -> bool {
    use crate::http3_stream::TrySendError;
    let mut did_work = false;
    // バックエンドタスクが終了して本文が不要になった（チャネルが満杯のまま受信側が
    // 閉じた場合も含む。満杯だと try_send に到達せず Closed を観測できない）。
    if ps.req_tx.as_ref().is_some_and(|t| t.is_closed()) && !ps.req_too_large {
        abandon_request_body(conn, stream_id, ps);
        return true;
    }
    let tx = match &ps.req_tx {
        Some(t) => t,
        None => return did_work,
    };

    // ボディ上限超過済みなら何もしない（応答 flush 側で 413 + リセット）。
    if ps.req_too_large {
        return did_work;
    }

    // 1. 未投入ボディ（初回バッチ/溢れ分）を先に流す（ゼロコピー: clone せず move）。
    while let Some(front) = ps.req_pending.pop_front() {
        match tx.try_send(front) {
            Ok(()) => did_work = true,
            Err(TrySendError::Full(item)) => {
                ps.req_pending.push_front(item); // バックプレッシャ: recv_body も止める。
                return did_work;
            }
            Err(TrySendError::Closed) => {
                abandon_request_body(conn, stream_id, ps);
                return true;
            }
        }
    }

    // 2. quiche から recv_body してチャネルへ（容量がある間だけ = バックプレッシャ）。
    if ps.req_readable {
        loop {
            if tx.is_full() {
                return did_work; // データを quiche に残す → フロー制御でクライアント送信が止まる。
            }
            let mut buf = BytesMut::with_capacity(REQ_RECV_CHUNK);
            let spare = buf.spare_capacity_mut();
            // SAFETY: recv_body は read バイトのみ初期化。advance_mut で len に反映。
            let spare_u8 = unsafe {
                std::slice::from_raw_parts_mut(spare.as_mut_ptr() as *mut u8, spare.len())
            };
            match h3.recv_body(conn, stream_id, spare_u8) {
                Ok(n) if n > 0 => {
                    did_work = true;
                    unsafe { buf.advance_mut(n) };
                    ps.req_bytes_total += n as u64;
                    if let Some(w) = ps.recv_watch.as_mut() {
                        w.last = crate::runtime::time::coarse_now();
                    }
                    // B-556: `content-length` より長い本文は malformed（上流へ宣言より多く送らない）
                    if ps.req_declared.is_some_and(|d| ps.req_bytes_total > d) {
                        ps.reject_body_length(conn, stream_id);
                        return true;
                    }
                    // ボディ上限チェック（0 = 無制限）。
                    if ps.max_request_body > 0 && ps.req_bytes_total > ps.max_request_body {
                        ps.req_too_large = true;
                        ps.req_tx = None; // バックエンドタスクを中断。
                        ps.req_pending.clear();
                        // クライアントの送信を止める。
                        let _ = conn.stream_shutdown(
                            stream_id,
                            quiche::Shutdown::Read,
                            H3_NO_ERROR_CODE,
                        );
                        return true;
                    }
                    match tx.try_send(buf.freeze()) {
                        Ok(()) => continue,
                        Err(TrySendError::Full(b)) => {
                            ps.req_pending.push_back(b);
                            return did_work;
                        }
                        Err(TrySendError::Closed) => {
                            abandon_request_body(conn, stream_id, ps);
                            return true;
                        }
                    }
                }
                Ok(_) | Err(h3::Error::Done) => {
                    ps.req_readable = false;
                    break;
                }
                // B-648: クライアントが要求の側をリセットした（h3 のリセットのイベントより先にここで見えることがある）。
                // 本文の終わりでなく、途中で切れた本文
                Err(h3::Error::TransportError(quiche::Error::StreamReset(_))) => {
                    cut_request_body(ps);
                    return true;
                }
                Err(e) => {
                    debug!("[HTTP/3] recv_body (stream) error: {}", e);
                    ps.req_readable = false;
                    break;
                }
            }
        }
    }

    // B-12: fin を含む最終データを本 pump の `recv_body`（`h3.poll()` の外）で消費した場合、
    // h3 の `Finished` イベントは内部キューに積まれるが、`poll` はパケット受信時にしか
    // 呼ばれないため、クライアントが送信を終えると新規パケットが来ず永久に取り出されない
    // （EOF 未伝播 → バックエンドタスクが待機 → レスポンス無し → QUIC アイドルタイムアウト）。
    // トランスポート層の `stream_finished`（fin 受信済みかつ全データ消費済み）を直接確認して
    // EOF を伝播する。
    //
    // B-648: `stream_finished` はクライアントがリセットしたストリームでも真になる（quiche の `RecvBuf::reset` が
    // 終わりの位置を置く）。h3 のイベントの順には頼らない: メインループは同じ周回で `process_h3_events` を先に呼ぶが、
    // その `poll` の繰り返しは途中で止まることがある（同じ束の別のストリームの不正な要求で接続を閉じたとき・`poll` の
    // 誤り）ので、リセットがイベントにならないままここへ来る。本文の終わりにする前に `request_reset_pending` で
    // リセットでないことを確かめる（読み終えた要求ごとに 1 回）。リセットなら切れた本文として終える
    if !ps.req_eof_seen && conn.stream_finished(stream_id) {
        if super::request_reset_pending(conn, stream_id) {
            cut_request_body(ps);
            return true;
        }
        ps.req_eof_seen = true;
        did_work = true; // 新規に EOF を検出 = 進捗（response flush 側が最終処理できるように）。
    }

    // 3. クライアント END_STREAM 受信かつ全消化なら送信端を閉じて EOF 伝播。
    if ps.req_eof_seen && ps.req_pending.is_empty() && !ps.req_readable {
        // B-556: 本文の終わりで `content-length` と合わなければ malformed。`finish` しない（上流へ本文の終わりを
        // 送らない。B-277）
        if ps.req_declared.is_some_and(|d| d != ps.req_bytes_total) {
            ps.reject_body_length(conn, stream_id);
            return true;
        }
        // `finish` で正常な終わり（それ以外で閉じた（リセット・上限超過）ものは途中で切れた終わり。B-187）
        if let Some(tx) = ps.req_tx.take() {
            tx.finish();
        }
        did_work = true;
    }

    did_work
}

/// B-648: pump が要求の側のリセットを見つけた。本文の送り手を `finish` せずに捨て（上流へは途中で切れた本文。B-277）、
/// 印を立てる。`drive_proxy_stream` は応答を送らずに終わったとして返し、`drive_proxy_streams` がリセットのイベントと同じ
/// `end_reset_request` で終える（応答の側を H3_REQUEST_INCOMPLETE で閉じ、記録・メトリクスを 1 回、表から外す）
#[cold]
fn cut_request_body(ps: &mut ProxyStream) {
    ps.req_tx = None;
    ps.req_pending.clear();
    ps.req_readable = false;
    ps.req_reset = true;
}

/// バックエンドタスクが要求本文を必要としなくなった（早期応答・バックエンド切断で
/// req チャネルの受信側が閉じた）とき、要求ストリームの受信を打ち切る。
///
/// 以前は `req_tx` を落とすだけで `recv_body` を呼ばなくなっていたため、未受信の本文が
/// quiche に溜まって QUIC のフロー制御ウィンドウが補充されず、**本文を送り切ってから応答を
/// 読むクライアントは送信が止まったまま応答を受け取れず、アイドルタイムアウトまで停止した**
/// （B-68 の 30 秒待ちの直接の原因）。RFC 9114 §4.1.1 に従い `STOP_SENDING(H3_NO_ERROR)` で
/// 送信停止を求める（quiche は以後の受信データを破棄し、クライアントは応答を読める）。
/// クライアントが既に本文を送り切っている（fin 受信済み）場合は何もしない。
pub(super) fn abandon_request_body(conn: &mut H3Conn, stream_id: u64, ps: &mut ProxyStream) {
    /// RFC 9114 §8.1 H3_NO_ERROR
    const H3_NO_ERROR: u64 = 0x100;
    ps.req_pending.clear();
    ps.req_tx = None;
    if !ps.req_eof_seen && !conn.stream_finished(stream_id) {
        let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Read, H3_NO_ERROR);
    }
}

/// レスポンス flush: resp チャネル → `send_response`/`send_body`（フロー制御 + 部分送信保持）。
///
/// F-151: 戻り値は「1 件でも進捗があったか」（ヘッダ/ボディ/fin を実際に送出できた、または
/// エラー応答で完了させた）。`Blocked`（quiche 側フロー制御で 0 バイトも送れなかった）は
/// 進捗なしとして扱い、ビジーループ再投入を避ける。
///
/// 応答（上流の応答も、メインループが代わりに返す決まった応答も）は、quiche が StreamBlocked で断ったら送り直しの状態
/// （`head_pending`・`body_pending`）に載せて 1・2 段が送り直し、それ以外の誤りは送信側をリセットして終える。FIN も
/// リセットも送らずに `resp_fin_sent` を立てない（B-617）。送り直しを待つ応答に期限は無い: 送れないままの期限（B-487）は
/// 接続そのものが進まないときだけ打ち切り、同じ接続のほかのストリームが送り続ける間は待ち続ける（どのストリームが先に
/// 送るかは `drive_proxy_streams` の駆動の順。要求の urgency の順で、送り直しを待つ見出しと決まった応答は内部の urgency 0。
/// F-360）。内部の urgency 0 の仕事を作る所（上流の見出しを送り直しに載せる・[`park_simple_h3_error`]）は、`levels` の
/// [`PRIO_URGENT_WORK`] を立てる（次の駆動を urgency ごとに回す）。送り直しを待っていた見出しを載せ直す所
/// （[`flush_pending`] の 1 段）は立てない: 前の駆動から持ち越した見出しなら、その駆動の終わりに印が立っていて、この駆動は
/// urgency ごとに回す関数（印を数え直す）。この呼び出しで [`park_simple_h3_error`] が載せた見出しなら、そこで印を立て済み
#[inline(always)]
pub(super) fn drive_response_flush(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    ps: &mut ProxyStream,
    levels: &mut PrioLevels,
) -> bool {
    use crate::http3_stream::{RespMsg, TryRecv};

    if ps.resp_fin_sent {
        return false;
    }

    let mut did_work = false;

    // ボディ上限超過 → 413 を返して終了（応答未開始時のみ）。決まった応答を送り直しの状態に載せ、下の 1・2 段が送る
    // （B-617。以前は撃ちっ放しで、StreamBlocked のとき応答も FIN もリセットも送らずに終えた）。載せたら印を下ろす
    // （送り直しを待つ間にここへ戻って載せ直さない。送り直しを待っていた上流の応答の見出しは、以前と同じく 413 に替わる）
    if ps.req_too_large && !ps.resp_started {
        ps.req_too_large = false;
        park_simple_h3_error(ps, 413, levels);
    }

    // 0. 保留中の fin を再送。
    if ps.need_fin {
        if try_send_h3_fin(h3, conn, stream_id) {
            ps.resp_fin_sent = true;
            ps.need_fin = false;
            did_work = true;
        }
        return did_work;
    }

    // 1・2. StreamBlocked で保留した head と、部分送信のボディ断片を送る。
    if let Some(r) = flush_pending(h3, conn, stream_id, ps, &mut did_work) {
        return r;
    }

    // 2b. StreamBlocked で保留した trailers を再送（gRPC。B-97）。
    #[cfg(any(feature = "grpc", feature = "handler"))]
    if let Some(trailers) = ps.trailers_pending.take() {
        return match send_h3_trailers(h3, conn, stream_id, &trailers) {
            HeadSend::Blocked => {
                ps.trailers_pending = Some(trailers);
                did_work
            }
            HeadSend::Sent | HeadSend::Error => {
                ps.resp_fin_sent = true;
                true
            }
        };
    }

    // 3. チャネルを排出して送出。
    loop {
        if ps.head_pending.is_some() || ps.body_pending.is_some() {
            return did_work;
        }
        match ps.resp_rx.try_recv_inline() {
            TryRecv::Item(RespMsg::Head {
                status,
                mut headers,
                own_server,
            }) => {
                // `remove_response_headers`・`add_response_headers`（B-267。方針の無いルートは分岐だけ）
                if let Some(p) = &ps.resp_policy {
                    p.apply_response_headers(&mut headers);
                }
                // `[route.traffic.cors]` の実際の応答のヘッダ（F-273。ストリーミング経路。CORS の無いルートは分岐だけ）
                if let Some(c) = &ps.cors {
                    c.apply_bytes(&mut headers);
                }
                // 本文の無い応答（リダイレクト・HEAD 等）は HEADERS に fin を載せる。
                let fin = ps.resp_rx.is_finished();
                // ルートの `remove_response_headers` に `Server` があれば自分の `server` も付けない（HTTP/1.1・HTTP/2 と同じ）
                let own_server = own_server
                    && !ps
                        .resp_policy
                        .as_ref()
                        .is_some_and(|p| p.removes_response_header(b"server"));
                match send_h3_head_fin(
                    h3, conn, stream_id, status, &headers, fin, own_server, ps.prio,
                ) {
                    HeadSend::Sent => {
                        ps.resp_started = true;
                        ps.resp_status = status;
                        ps.send_watch.sent += 1;
                        did_work = true;
                        if fin {
                            ps.resp_fin_sent = true;
                            return true;
                        }
                    }
                    HeadSend::Blocked => {
                        // 送り直しも同じ fin・`server` の扱いで送る（B-618）
                        ps.head_pending = Some(HeadPending {
                            status,
                            headers,
                            fin,
                            own_server,
                        });
                        // 送り直しを待つ見出しは内部の urgency 0: 次の駆動から urgency ごとに回す（F-360）
                        levels.set_urgent(true);
                        return did_work;
                    }
                    HeadSend::Error => return end_stream_on_send_error(conn, stream_id, ps),
                }
            }
            TryRecv::Item(RespMsg::Body(b)) => {
                // 最後の断片なら終端を同じ送出へ載せる（空の fin を別途送らない）。
                let fin = ps.resp_rx.is_finished();
                match send_h3_body(h3, conn, stream_id, &b, 0, fin) {
                    BodySend::Done => {
                        ps.send_watch.sent += b.len() as u64;
                        did_work = true;
                        if fin {
                            ps.resp_fin_sent = true;
                            return true;
                        }
                        // 断片が毎回全部受け取られる中継も、隣の長い本文が枠を待っていれば列で待つ（列の前で送り続けると、枠の
                        // ほとんどを取る。B-938）
                        if ps.send_watch.sent > LONG_SENT && levels.bits != 0 {
                            levels.take_turns(stream_id, ps);
                        }
                    }
                    BodySend::Partial(off) => {
                        // 送れる量を使い切った（上の body_pending の Partial と同じ理由で再投入しない）
                        ps.send_watch.sent += off as u64;
                        ps.body_pending = BodyPending::Bytes(b, off, fin);
                        // 送れる量が足りない長い本文は、次の駆動から長い本文の列で待つ（B-938）
                        if ps.long_body() {
                            levels.take_turns(stream_id, ps);
                        }
                        return did_work;
                    }
                    BodySend::Blocked => {
                        ps.body_pending = BodyPending::Bytes(b, 0, fin);
                        if ps.long_body() {
                            levels.take_turns(stream_id, ps);
                        }
                        return did_work;
                    }
                    BodySend::Error => return end_stream_on_send_error(conn, stream_id, ps),
                }
            }
            TryRecv::Item(RespMsg::File { file, start, len }) => {
                levels.start_file(stream_id, ps, file, start, len);
                if ps.prio == H3_PRIORITY_DEFAULT {
                    set_stream_priority(conn, stream_id, ps.prio | H3_PRIORITY_INCREMENTAL);
                }
                return true;
            }
            #[cfg(any(feature = "grpc", feature = "handler"))]
            TryRecv::Item(RespMsg::Trailers(trailers)) => {
                return match send_h3_trailers(h3, conn, stream_id, &trailers) {
                    HeadSend::Blocked => {
                        ps.trailers_pending = Some(trailers);
                        did_work
                    }
                    HeadSend::Sent | HeadSend::Error => {
                        ps.resp_fin_sent = true;
                        true
                    }
                };
            }
            TryRecv::Item(RespMsg::Error { status }) => {
                if !ps.resp_started {
                    // 見出しの前のエラー: そのステータスの決まった応答（送れない分は送り直しの状態で待つ。B-617）
                    return respond_simple_h3_error(
                        h3, conn, stream_id, ps, status, did_work, levels,
                    );
                }
                // 応答途中のエラー: ストリームをリセット。
                let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Write, 0x10c);
                ps.resp_fin_sent = true;
                return true;
            }
            TryRecv::Closed => {
                if !ps.resp_started {
                    // head を一度も生成できなかった → 502（送れない分は送り直しの状態で待つ。B-617）
                    return respond_simple_h3_error(h3, conn, stream_id, ps, 502, did_work, levels);
                }
                // バックエンド完了 → fin 送出。
                if try_send_h3_fin(h3, conn, stream_id) {
                    ps.resp_fin_sent = true;
                } else {
                    ps.need_fin = true;
                }
                return true;
            }
            TryRecv::Empty => return did_work,
        }
    }
}

/// `drive_response_flush` の 1・2 段: StreamBlocked で保留した見出しと、部分送信のボディ断片を送る。呼び出し側が
/// そのまま返す値なら `Some`（送れないまま待つ・応答を終えた・誤りで終えた）、どちらも残っていなければ `None`
/// （続きをチャネルから読む）
fn flush_pending(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    ps: &mut ProxyStream,
    did_work: &mut bool,
) -> Option<bool> {
    // 1. StreamBlocked で保留した head を再送。最初に送ろうとしたときの fin・自分の `server` の扱いのまま送る（B-618。
    // 以前は fin を落とし、ルートが消す設定でも veil の `server` を付けた）
    if let Some(hp) = ps.head_pending.take() {
        match send_h3_head_fin(
            h3,
            conn,
            stream_id,
            hp.status,
            &hp.headers,
            hp.fin,
            hp.own_server,
            ps.prio,
        ) {
            HeadSend::Sent => {
                ps.resp_started = true;
                ps.resp_status = hp.status;
                ps.send_watch.sent += 1;
                *did_work = true;
                if hp.fin {
                    ps.resp_fin_sent = true;
                    return Some(true);
                }
            }
            HeadSend::Blocked => {
                ps.head_pending = Some(hp);
                return Some(*did_work);
            }
            HeadSend::Error => return Some(end_stream_on_send_error(conn, stream_id, ps)),
        }
    }

    // 2. 部分送信のボディ断片を flush。
    match std::mem::take(&mut ps.body_pending) {
        BodyPending::None => {}
        // F-408: ファイルの続きは、この後で `PrioLevels::drive_long` が送る
        file @ BodyPending::File(_) => {
            ps.body_pending = file;
            return Some(*did_work);
        }
        BodyPending::Bytes(buf, off, fin) => {
            match send_h3_body(h3, conn, stream_id, &buf, off, fin) {
                BodySend::Done => {
                    // B-487: 送った量（送れない状態の見張りが進みを見る）
                    ps.send_watch.sent += (buf.len() - off) as u64;
                    *did_work = true;
                    if fin {
                        ps.resp_fin_sent = true;
                        return Some(true);
                    }
                }
                BodySend::Partial(new_off) => {
                    // 一部だけ送れた = ストリームの送れる量（フロー制御・輻輳ウィンドウ）を使い切った。続きは
                    // ACK・MAX_DATA の受信（受信でダーティになる）かタイマーでしか送れないので、これだけでは
                    // 再投入しない。以前は進捗ありとして再投入し、送れない周回を sleep 0 で回し続けた
                    // （FreeBSD の h3_file 54KB で空の kevent が 80 回/要求。v0.8.0）。送った分のパケットは
                    // この周回の送出で出る（send_targets は did_work に関わらず全部を回る）。
                    ps.send_watch.sent += (new_off - off) as u64;
                    ps.body_pending = BodyPending::Bytes(buf, new_off, fin);
                    return Some(*did_work);
                }
                BodySend::Blocked => {
                    ps.body_pending = BodyPending::Bytes(buf, off, fin);
                    return Some(*did_work);
                }
                BodySend::Error => return Some(end_stream_on_send_error(conn, stream_id, ps)),
            }
        }
    }
    None
}

/// quiche が StreamBlocked 以外の誤りで応答の見出し・本文を断った: これ以上は送れないので、送信側をリセットして終える
/// （以前は印だけを立て、クライアントは FIN もリセットも受けずに自分の期限まで待つことがあった。B-617）。`true` を返す
pub(super) fn end_stream_on_send_error(
    conn: &mut H3Conn,
    stream_id: u64,
    ps: &mut ProxyStream,
) -> bool {
    reset_after_send_error(conn, stream_id);
    ps.resp_fin_sent = true;
    true
}

/// 送れない誤りで終えるストリームの送信側をリセットする（H3_INTERNAL_ERROR。[`reset_send_side`]。B-617）
fn reset_after_send_error(conn: &mut H3Conn, stream_id: u64) {
    reset_send_side(conn, stream_id, H3_INTERNAL_ERROR);
}

/// ストリームの送信側を `code` でリセットする。相手の STOP_SENDING で止まったストリーム（送れない誤りの普通の原因）は、
/// quiche が受けたときに相手の誤りの値で RESET_STREAM を積んでいるので上書きしない（RFC 9000 §3.5 は値を写すことを
/// 勧める）。片付け済み・リセット済みのストリームは `stream_shutdown` が何もしない（B-617・B-650）
pub(super) fn reset_send_side(conn: &mut H3Conn, stream_id: u64, code: u64) {
    if matches!(
        conn.stream_capacity(stream_id),
        Err(quiche::Error::StreamStopped(_))
    ) {
        return;
    }
    let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Write, code);
}

/// quiche が応答の送信を断った誤り（StreamBlocked・Done 以外）を記録する。相手の STOP_SENDING で止まったストリーム
/// （`StreamStopped`）は相手が要求ごとに起こせるので `debug!`、それ以外は間引いた `warn!`（`log_throttled!`。全部の送る所で
/// 1 つの間引きを共有する。B-642。以前はどちらも要求ごとに `warn!` だった）
#[cold]
pub(super) fn log_h3_send_error(what: &str, stream_id: u64, e: &h3::Error) {
    if matches!(
        e,
        h3::Error::TransportError(quiche::Error::StreamStopped(_))
    ) {
        debug!("[HTTP/3] {} on stream {}: {}", what, stream_id, e);
    } else {
        crate::logging::log_throttled!(warn, "[HTTP/3] {} on stream {}: {}", what, stream_id, e);
    }
}

/// StreamBlocked で送れなかった応答の見出し（`drive_response_flush` の 1 段が送り直す）。最初に送ろうとしたときの
/// `fin`（本文の無い応答は HEADERS で閉じる）と `own_server`（ルートが `Server` を消す・溜める経路のタスクが消した
/// ときは偽）も持ち、送り直しも同じ形で送る（B-618。以前は状態と見出しだけを持ち、送り直しは fin を落とし、veil の
/// `server` を付けた）
pub(super) struct HeadPending {
    pub(super) status: u16,
    pub(super) headers: crate::http3_stream::RespHeaders,
    pub(super) fin: bool,
    pub(super) own_server: bool,
}

/// head 送出の結果。
pub(super) enum HeadSend {
    Sent,
    Blocked,
    Error,
}

/// body 送出の結果。
pub(super) enum BodySend {
    Done,
    Partial(usize),
    Blocked,
    Error,
}

/// レスポンス head を送る。`fin` なら HEADERS でストリームを閉じる（本文の無い応答）。
/// `own_server` が false なら `[server] server_header_enabled` の `server` を付けない。`prio` は要求の優先度
/// （[`h3_send_head`]。F-360）
// 理由: 見出しの送り方を決める値をそのまま渡す（呼ぶのはストリームの駆動の 3 か所。要求ごとに構造体を組まない）
#[allow(clippy::too_many_arguments)]
pub(super) fn send_h3_head_fin(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    status: u16,
    headers: &[(Bytes, Bytes)],
    fin: bool,
    own_server: bool,
    prio: u8,
) -> HeadSend {
    let mut status_buf = itoa::Buffer::new();
    let status_str = status_buf.format(status);
    // 借用ヘッダ（`HeaderRef`）で渡す（`h3::Header::new` は名前と値を毎回 `Vec` にコピーする）。
    let mut h3_headers: Vec<h3::HeaderRef<'_>> = Vec::with_capacity(headers.len() + 2);
    h3_headers.push(h3::HeaderRef::new(b":status", status_str.as_bytes()));
    // `[server] server_header_enabled` のときだけ自分の `server` を付ける（HTTP/1.1・HTTP/2 と同じ。以前は設定に
    // 関わらず `veil/http3` を付け、上流の `server` を消していた。B-271）
    let server = if own_server {
        crate::pool::get_server_header_guard()
    } else {
        None
    };
    if let Some(g) = &server {
        h3_headers.push(h3::HeaderRef::new(b"server", g.value()));
    }
    for (name, value) in headers {
        if name.eq_ignore_ascii_case(b":status")
            || (server.is_some() && name.eq_ignore_ascii_case(b"server"))
        {
            continue;
        }
        h3_headers.push(h3::HeaderRef::new(name, value));
    }
    match h3_send_head(h3, conn, stream_id, &h3_headers, prio, fin) {
        Ok(()) => HeadSend::Sent,
        Err(h3::Error::StreamBlocked) => HeadSend::Blocked,
        Err(e) => {
            log_h3_send_error("streaming send_response error", stream_id, &e);
            HeadSend::Error
        }
    }
}

/// F-360: 応答の見出しを要求の優先度（RFC 9218）で送る。優先度の信号の無い要求（[`H3_PRIORITY_DEFAULT`]）は quiche の
/// `send_response`（以前と同じ。quiche はストリームを urgency 3 の incremental でないものにする）、ある要求は
/// [`h3_send_head_with_priority`]（quiche の `send_response_with_priority`。ストリームの優先度を urgency + 124 と
/// incremental にし、quiche はそれでパケットに詰める順を決める）
#[inline]
pub(super) fn h3_send_head<T: NameValue>(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    headers: &[T],
    prio: u8,
    fin: bool,
) -> h3::Result<()> {
    if prio == H3_PRIORITY_DEFAULT {
        h3.send_response(conn, stream_id, headers, fin)
    } else {
        h3_send_head_with_priority(h3, conn, stream_id, headers, prio, fin)
    }
}

/// [`h3_send_head`] の、優先度の信号のある要求の側（信号の無い要求の経路へ展開しない）。`send_response` と
/// `set_stream_priority` に分けると、quiche がストリームの優先度を 2 回変え（既定の値、次に要求の値。どちらも優先度の
/// 木の付け替えと鍵の確保）、信号のある要求の命令数/要求が約 400 増えた（F-360 の計測）ので、
/// `send_response_with_priority` を呼ぶ（呼び出し元が 2 つになり、信号の無い要求の `send_response` の中へ展開されなくなる
/// 分の約 8 は受け入れる）
#[cold]
#[inline(never)]
fn h3_send_head_with_priority<T: NameValue>(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    headers: &[T],
    prio: u8,
    fin: bool,
) -> h3::Result<()> {
    let p = h3::Priority::new(
        prio & H3_PRIORITY_URGENCY,
        prio & H3_PRIORITY_INCREMENTAL != 0,
    );
    h3.send_response_with_priority(conn, stream_id, headers, &p, fin)
}

/// F-360: 送り直しを待つ見出し（`head_pending`）だけを送る（内部の urgency 0 の回。本文は、そのストリームを丸ごと駆動する
/// 要求の urgency の回で送る）。`flush_pending` の 1 段と同じ送り方（最初の fin・自分の `server` の扱い。B-618）。
/// 戻り値は進捗があったか（送れた・誤りで終えた）。urgency ごとに回す接続だけが呼ぶ（駆動のループへ展開しない）
#[cold]
#[inline(never)]
pub(super) fn drive_pending_head(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    ps: &mut ProxyStream,
) -> bool {
    let Some(hp) = ps.head_pending.take() else {
        return false;
    };
    match send_h3_head_fin(
        h3,
        conn,
        stream_id,
        hp.status,
        &hp.headers,
        hp.fin,
        hp.own_server,
        ps.prio,
    ) {
        HeadSend::Sent => {
            ps.resp_started = true;
            ps.resp_status = hp.status;
            ps.send_watch.sent += 1;
            if hp.fin {
                ps.resp_fin_sent = true;
            }
            true
        }
        HeadSend::Blocked => {
            ps.head_pending = Some(hp);
            false
        }
        HeadSend::Error => end_stream_on_send_error(conn, stream_id, ps),
    }
}

/// trailers を `send_additional_headers(is_trailer_section=true, fin=true)` で送る（B-41/B-97）。
///
/// `Error` のときは空ボディ + fin でストリームを閉じ、クライアントのハングを防ぐ。それも断られたら送信側をリセットする
/// （呼び出し側は `Error` で `resp_fin_sent` を立てる。FIN もリセットも送らずに立てない。B-617）
#[cfg(any(feature = "grpc", feature = "handler"))]
pub(super) fn send_h3_trailers(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    trailers: &[(Bytes, Bytes)],
) -> HeadSend {
    let refs: Vec<h3::HeaderRef<'_>> = trailers
        .iter()
        .map(|(n, v)| h3::HeaderRef::new(n, v))
        .collect();
    match h3.send_additional_headers(conn, stream_id, &refs, true, true) {
        Ok(()) => HeadSend::Sent,
        Err(h3::Error::StreamBlocked) => HeadSend::Blocked,
        Err(e) => {
            log_h3_send_error("gRPC trailers send_additional_headers error", stream_id, &e);
            if let Err(e2) = h3.send_body(conn, stream_id, &[], true) {
                debug!("[HTTP/3] gRPC trailers fin fallback error: {:?}", e2);
                reset_after_send_error(conn, stream_id);
            }
            HeadSend::Error
        }
    }
}

/// ボディ断片を `send_body_zc` で送る（`off` から）。`fin` は最後の断片に終端を載せる。
///
/// 本文は `Bytes` のまま quiche の送信バッファへ渡す（コピーしない。[`ZcFactory`]）。
pub(super) fn send_h3_body(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    buf: &Bytes,
    off: usize,
    fin: bool,
) -> BodySend {
    if off >= buf.len() && !fin {
        return BodySend::Done;
    }
    let mut zb = ZcBuf(buf.slice(off..));
    match h3.send_body_zc(conn, stream_id, &mut zb, fin) {
        Ok(n) => {
            let new_off = off + n;
            if new_off >= buf.len() {
                BodySend::Done
            } else {
                BodySend::Partial(new_off)
            }
        }
        Err(h3::Error::Done) => BodySend::Blocked, // 送信バッファ/フロー制御で送れない。
        Err(e) => {
            log_h3_send_error("streaming send_body error", stream_id, &e);
            BodySend::Error
        }
    }
}

/// 空ボディ + fin を送る。`true` で fin 送出完了、`false` でブロック（再試行）。
pub(super) fn try_send_h3_fin(h3: &mut h3::Connection, conn: &mut H3Conn, stream_id: u64) -> bool {
    match h3.send_body(conn, stream_id, b"", true) {
        Ok(_) => true,
        Err(h3::Error::Done) => false,
        Err(e) => {
            debug!("[HTTP/3] streaming fin send error: {}", e);
            // FIN を送れないので送信側をリセットして終える（B-617）
            reset_after_send_error(conn, stream_id);
            true // これ以上どうにもならないため完了扱い。
        }
    }
}

/// メインループが代わりに返す決まった応答の (本文, `content-length` の値)
pub(super) fn simple_h3_error_body(status: u16) -> (&'static [u8], &'static [u8]) {
    match status {
        413 => (b"Payload Too Large", b"17"),
        502 => (b"Bad Gateway", b"11"),
        504 => (b"Gateway Timeout", b"15"),
        _ => (b"Error", b"5"),
    }
}

/// メインループが代わりに返す決まった応答（本文の上限の 413、タスクの失敗・応えずに終わったタスクの 502、上流の期限の
/// 504）を送り直しの状態に載せる。見出しは `content-type`・`content-length`（`:status` と自分の `server` は
/// `send_h3_head_fin` が足す）、本文は静的な文で fin 付き。`drive_response_flush` の 1・2 段が上流の応答と同じく送る
/// （B-617。以前は撃ちっ放しで、StreamBlocked のとき応答も FIN もリセットも送らずにストリームを終え、本文を送り切れない
/// ときは FIN を送らなかった）。載せた応答はほかの応答と同じく送れる枠を待つ: 送れないままの期限（B-487）が打ち切るのは
/// 接続そのものが進まないときだけで、同じ接続の別のストリームが送り続けている間は待つ（打ち切らない）。載せたストリームは
/// 応答を送り終えるまで内部の urgency 0 の回で駆動し、空いた枠をほかの応答より先に使う（`canned`。F-360）。載せたら
/// `levels` の [`PRIO_URGENT_WORK`] を立てる（次の駆動から urgency ごとに回す。`canned` を立てるのはここだけ）。本文は
/// 確保しない（見出しの表の 2 項目だけ、断る経路でだけ確保する）
fn park_simple_h3_error(ps: &mut ProxyStream, status: u16, levels: &mut PrioLevels) {
    ps.canned = true;
    levels.set_urgent(true);
    let (body, len) = simple_h3_error_body(status);
    ps.head_pending = Some(HeadPending {
        status,
        headers: vec![
            (
                Bytes::from_static(b"content-type"),
                Bytes::from_static(b"text/plain"),
            ),
            (
                Bytes::from_static(b"content-length"),
                Bytes::from_static(len),
            ),
        ],
        fin: false,
        own_server: true,
    });
    ps.body_pending = BodyPending::Bytes(Bytes::from_static(body), 0, true);
}

/// 応答の見出しの前に終わった要求へ、決まった応答（`status`）を返す（送り直しの状態に載せて 1・2 段で送る。B-617）。
/// 戻り値は `drive_response_flush` の値（送れずに待つなら `did_work` のまま）
fn respond_simple_h3_error(
    h3: &mut h3::Connection,
    conn: &mut H3Conn,
    stream_id: u64,
    ps: &mut ProxyStream,
    status: u16,
    mut did_work: bool,
    levels: &mut PrioLevels,
) -> bool {
    park_simple_h3_error(ps, status, levels);
    // 決まった本文は fin 付きなので、1・2 段は送り終える・待つ・誤りで終えるのどれかで値を返す
    flush_pending(h3, conn, stream_id, ps, &mut did_work).unwrap_or(did_work)
}

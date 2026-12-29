//! HTTP/1.1 の要求処理ループ・Backend の処理・リダイレクト
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// リクエスト処理ループ
// ====================

/// Lingering close: クライアントが送信途中のデータを一定時間読み捨ててからクローズする。
///
/// エラーレスポンス（431/414/413 等）を書き込んだ直後にクローズすると、ソケットの受信
/// バッファにクライアントが送信中のデータ（巨大ヘッダ/ボディ）が残っている場合、OS が
/// FIN ではなく RST を送出し、直前に書いたレスポンスがクライアントに届かないことがある
/// （負荷時に顕在化する「過大ヘッダで応答が空になる」フレーキーの原因）。受信データを
/// ドレインしてからクローズすることで RST を防ぎ、エラーレスポンスを確実に届ける。
/// nginx の lingering_close と同じ目的。
///
/// 送信側を閉じた後（[`CloseDrain::run`]）だけに呼ぶ。ユーザー空間の TLS（rustls）の接続は、復号せずにソケットを直に
/// 読み捨てる（B-626 の見直し 4: rustls は close_notify を送った後に致命的なアラートを送る理由〈壊れたレコード・復号の
/// 失敗〉に出会うと、debug ビルドでは `debug_assert!` で panic し、その接続のタスクが落ちた。捨てるデータの復号も
/// 要らない。見るのは EOF だけ）。kTLS の受信（カーネルが復号し、制御のレコードで EIO を返す）と平文は今までどおり
/// ストリームの `read` で読む。
///
/// どのモードの読み取りも実行器を通る（io_uring は読み取りごとに完了を待ち、reactor は `COOP_BUDGET` で譲り、
/// 予算を使い切るタスクが居る間は時間を区切ってイベントを取り込む。B-862）ので、速い送り手 1 つでもワーカーを
/// 止めない（B-601。以前はユーザー空間の
/// TLS の `read` が受信の列にデータがある間は待たずに返したので、park を通らなかった周回だけ期限 0 の `sleep` で譲って
/// いた。生のソケットを読む今は要らない）。読むバイト数の上限は付けない（時間の上限が費用を決める）
pub(super) async fn lingering_drain_before_close(stream: &mut ServerTls) {
    if stream.decrypts_in_user_space() {
        drain_until_eof(stream.get_mut()).await;
    } else {
        drain_until_eof(stream).await;
    }
}

/// [`lingering_drain_before_close`] の読み捨て（EOF・読み取りの失敗・無通信 200ms・全体 2 秒のどれかで終わる）
async fn drain_until_eof<S: crate::runtime::io::AsyncReadRent>(stream: &mut S) {
    // 全体上限はやや長めに取る。単一スレッドが高負荷でスケジュールされにくい状況でも、
    // クライアントが送信中の本文（最大 ~数百KB）を読み切ってからクローズできるようにする。
    // 上限途中でも「一定時間データが来ない＝受信バッファが空」になった時点で抜ける。
    let overall = Duration::from_millis(2000);
    let start = std::time::Instant::now();
    while start.elapsed() < overall {
        let buf = buf_get();
        match timeout(Duration::from_millis(200), stream.read(buf)).await {
            Ok((res, b)) => {
                buf_put(b);
                match res {
                    Ok(0) => break,  // EOF: クライアントが書き込みをクローズ
                    Ok(_) => {}      // 読み捨てて継続（データがある間は読み続ける）
                    Err(_) => break, // 読み取りエラー
                }
            }
            Err(_) => break, // 200ms データ無し＝受信バッファは空。安全にクローズ可能
        }
    }
}

/// 閉じる前に、送られてくるデータを読み捨てる接続（[`handle_requests`] が閉じる経路だけで返す。B-602 の見直しの A4）。
///
/// 読み捨て（[`lingering_drain_before_close`]。最長 2 秒の `await`）を、要求の処理のループの状態機械の外で行う。ループの
/// 中で `await` すると、閉じる経路だけのコードが要求ごとに回るループの `poll` に入り、読み捨ての Future と、それを
/// またいで生きる値（書き込みの結果など）がループの Future の配置に入って、接続ごとの大きさが増えた（+104 バイト）。
/// 呼び出し側（`detect.rs`）がループから戻った後に [`Self::run`] を await する。接続数のメトリクスは以前と同じく
/// 読み捨ての後まで持つ
pub(super) struct CloseDrain {
    // 落とす順はフィールドの順（以前のループの中の読み捨てと同じく、メトリクスを減らしてから接続を閉じる）
    _metric: ActiveConnectionMetric,
    stream: ServerTls,
}

impl CloseDrain {
    /// 読み捨ててから閉じる接続を返す（閉じる経路だけ。要求ごとに回る経路のコードに入れない）
    #[cold]
    #[inline(never)]
    fn later(stream: ServerTls, metric: ActiveConnectionMetric) -> Option<Self> {
        Some(Self {
            _metric: metric,
            stream,
        })
    }

    /// 送信側を閉じてから、送られてくるデータを読み捨てて閉じる（`self` を落とすと接続が閉じる）。
    ///
    /// B-626 の見直し 3: 先に送信側を閉じる（溜めた応答を送り、切れた応答でなければ close_notify、`shutdown(SHUT_WR)`。
    /// nginx の lingering close と同じ）。クライアントは応答の終わり（接続の終わりで区切る応答・切れた応答）をすぐ知り、
    /// たいてい自分も閉じるので、読み捨ては EOF ですぐ終わる。以前は読み捨ての無通信の上限（200ms。送り続けられると
    /// 全体の上限 2 秒）まで FIN・close_notify を送らず、その分だけ応答の終わりが遅れた。閉じた後の `Drop` は close_notify を
    /// もう送らない。送信側を閉じるのは `shutdown(2)` を 1 回（待たない。io_uring のオペコードは足さない）
    pub(super) async fn run(mut self) {
        let _ = timeout(
            WRITE_TIMEOUT,
            crate::runtime::io::AsyncWriteRent::shutdown(&mut self.stream),
        )
        .await;
        lingering_drain_before_close(&mut self.stream).await;
    }
}

/// 既製の応答（本文は空。`constants.rs` の `ERR_MSG_*`）で断った要求をアクセスログ・メトリクスに 1 回記録する（B-557。
/// 以前は記録せずに `return` していた。HTTP/2・HTTP/3 は同じ断りを記録する）。断る枝だけから呼ぶ（受け付ける要求の
/// 経路には何も足さない）。所要時間は断ると決めた時点から数える
#[cold]
fn log_h1_refusal(
    method: &[u8],
    host: &[u8],
    path: &[u8],
    ua: &[u8],
    req_body_size: u64,
    status: u16,
    client_ip: &str,
) {
    log_access(
        method,
        host,
        path,
        ua,
        req_body_size,
        status,
        0,
        crate::logging::request_start_instant(),
        client_ip,
        "",
    );
}

/// 断って閉じる要求の後ろに、まだ読んでいないバイトが続き得るか（B-592）。`buffered` は見出しの後ろの読み取り済みの
/// バイト数。`Transfer-Encoding` がある・`Content-Length` が読めない値か食い違う・宣言した本文の長さ（`Content-Length` が
/// 無ければ 0）が `buffered` と違うとき `true`。少なければ本文の残りが、多ければ次の要求（パイプライン）が届いていて、
/// 続きも届き得る（B-599。以前は本文だけを見て、パイプラインの要求が続く接続を読み捨てずに閉じた）。未読のデータを残して
/// close すると RST になり、書いた応答が相手に届かない（B-102）ので、`true` のときは `lingering_drain_before_close` を通す。
/// 断る枝だけから呼ぶ
#[cold]
#[inline(never)]
fn unread_body_may_follow(headers: &[(Bytes, Bytes)], buffered: usize) -> bool {
    let mut declared: Option<usize> = None;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case(b"transfer-encoding") {
            return true;
        }
        if name.eq_ignore_ascii_case(b"content-length") {
            match crate::http_utils::parse_content_length(value)
                .and_then(|n| usize::try_from(n).ok())
            {
                Some(n) if declared.is_none_or(|d| d == n) => declared = Some(n),
                _ => return true,
            }
        }
    }
    declared.unwrap_or(0) != buffered
}

/// 断って閉じる（veil から閉じる）接続の閉じ方（B-686）。クライアントが閉じると言っていない（`Connection: close` でも
/// keep-alive の無い HTTP/1.0 でもない）なら、後ろに何も届いていなくても、送信側を閉じてから読み捨てて閉じる
/// （[`CloseDrain`]）: 応答を待たずに書かれた次の要求（パイプライン）が、読んだ後・閉じる前に届くと、閉じたときに RST になり、
/// 断りの応答が相手に届かない（B-102 と同じ形。要求の後の閉じの B-626 の見直し 3 と同じ規則）。閉じると言ったクライアントは、
/// 本文・次の要求が続き得るとき（[`unread_body_may_follow`]）だけ。費用は断って閉じる接続だけ（`shutdown(2)` 1 回と、
/// クライアントの EOF までの読み取り。無通信 200ms・全体 2 秒が上限）。断る枝だけから呼ぶ
#[cold]
#[inline(never)]
fn refusal_close(
    stream: ServerTls,
    metric: ActiveConnectionMetric,
    headers: &[(Bytes, Bytes)],
    buffered: usize,
    http10: bool,
) -> Option<CloseDrain> {
    let client_closes = crate::http_utils::header_has_token(headers, b"connection", b"close")
        || (http10 && !crate::http_utils::header_has_token(headers, b"connection", b"keep-alive"));
    if !client_closes || unread_body_may_follow(headers, buffered) {
        return CloseDrain::later(stream, metric);
    }
    None
}

/// 要求の本文の残りがまだ届いていない（読んでいない）か（B-600）。`initial_body` は見出しと一緒に読めた本文（chunked は
/// 要求の処理のループが終端の直後で切った分）。`Content-Length` は読めた分より大きいとき、chunked は終端まで読めていない
/// とき `true`。キャッシュの当たりは、本文の無い要求を呼ぶ前の比較（`is_chunked | (content_length > initial_body.len())`）で
/// 外す。上流の 502・504（`write_gateway_error`）は誤りの枝なのでそのまま呼ぶ（B-599）
#[cold]
#[inline(never)]
pub(super) fn request_body_unread(
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
) -> bool {
    if is_chunked {
        !matches!(
            ChunkedDecoder::new_request(0).feed(initial_body),
            ChunkedFeedResult::Complete
        )
    } else {
        content_length > initial_body.len()
    }
}

/// ヘッダを読み切る前に断る要求（431・414）のアクセスログの method と要求先: 届いている要求行の最初の 2 語（要求行が
/// まだ届いていなければ空。B-557）
#[cold]
fn request_line_method_target(buf: &[u8]) -> (&[u8], &[u8]) {
    let Some(end) = buf.windows(2).position(|w| w == b"\r\n") else {
        return (b"", b"");
    };
    let mut words = buf[..end].splitn(3, |&b| b == b' ');
    let method = words.next().unwrap_or(b"");
    let target = words.next().unwrap_or(b"");
    (method, target)
}

/// `add_request_headers` の値テンプレートを 1 パスで展開して `out` へ追記する（F-168 P4）。
///
/// 対応するプレースホルダは `$client_ip` / `$host` / `$request_uri` の 3 つ。
/// プレースホルダを含まない値（大半のケース）は `memchr` で `$` が 1 つも見つからず、
/// スライスをそのまま追記するだけで中間 `String` を作らない。認識できない `$` は
/// そのまま出力へ残す。
///
/// **`String::replace` の 3 連鎖との差異**: 旧実装は `$client_ip` → `$host` →
/// `$request_uri` の順に置換していたため、**先に埋め込まれた値の中に後続の
/// プレースホルダ文字列が含まれていると、それも置換されてしまう**
/// （例: クライアント IP が `$host` を含む文字列だった場合）。本関数は入力を
/// 1 回走査するだけなので、展開結果に対する再置換は起こらない。こちらが正しい挙動。
pub(super) fn expand_request_header_value(
    template: &str,
    client_ip: &str,
    host: &str,
    request_uri: &str,
    out: &mut Vec<u8>,
) {
    let bytes = template.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        let Some(dollar) = memchr::memchr(b'$', rest) else {
            out.extend_from_slice(rest);
            return;
        };
        out.extend_from_slice(&rest[..dollar]);
        pos += dollar;
        let tail = &bytes[pos..];
        // 長い名前から順に照合する（`$host` が `$hostname` の接頭辞になるような
        // 取り違えは無いが、将来プレースホルダを増やしたときのために順序を固定する）。
        if tail.starts_with(b"$request_uri") {
            out.extend_from_slice(request_uri.as_bytes());
            pos += b"$request_uri".len();
        } else if tail.starts_with(b"$client_ip") {
            out.extend_from_slice(client_ip.as_bytes());
            pos += b"$client_ip".len();
        } else if tail.starts_with(b"$host") {
            out.extend_from_slice(host.as_bytes());
            pos += b"$host".len();
        } else {
            // 認識できないプレースホルダ（末尾の裸の `$` を含む）はそのまま残す。
            out.push(b'$');
            pos += 1;
        }
    }
}

/// `haystack` 内の部分スライス `needle` の (開始オフセット, 長さ) を求める。
///
/// `needle` は必ず `haystack` の内部を指している（借用元が同一である）ことを前提とする。
/// httparse の解析結果（`Request::method`/`path`/各 `Header::value`）はすべて `req.parse()`
/// に渡した元バッファのサブスライスであり、この前提を満たす。ポインタ演算のみで完結し、
/// コピーもヒープ確保も発生しない。
#[inline]
pub(super) fn slice_range(haystack: &[u8], needle: &[u8]) -> (usize, usize) {
    let start = needle.as_ptr() as usize - haystack.as_ptr() as usize;
    debug_assert!(start <= haystack.len());
    debug_assert!(start + needle.len() <= haystack.len());
    (start, needle.len())
}

/// キープアライブの次の要求の読み方（F-205）。
pub(super) enum KeepaliveRead {
    /// 従来: 読み取りバッファへ読み、蓄積へ写す
    Buf(io::Result<usize>, SafeReadBuffer),
    /// 蓄積バッファへ直接読んだ（io_uring）
    #[cfg(veil_rt_uring)]
    Direct(io::Result<usize>, BytesMut),
}

/// 応答を返した直後に、次の要求を蓄積バッファへ直接読みにいく（F-205、io_uring）。`[performance]
/// keepalive_direct_read_ms`（既定 20ms）の間に届けば `Some`。届かなければ読みを取り消して `None`
/// （バッファは返す。呼び出し側はバッファを持たない従来の待ち方に戻る。B-101）。
///
/// RECV 1 回で受ける（`POLL_ADD` → `RECV` の 2 操作を 1 回に）。期限では ASYNC_CANCEL を投げて CQE を待つので、
/// 取り消しと行き違いで届いたデータも失わない。
///
/// epoll では入れていない: `read(2)` を先に試す形を測ったところ、外れたときの空打ちが当たりで省ける
/// `poll(2)`・`epoll_ctl` を上回り、`tools/api-bench` で −1.4〜−2.5% だった（F-205 のチケット）。
/// 平文の接続だけ（TLS は復号の状態があるので従来どおり）。
#[cfg(veil_rt_uring)]
pub(super) async fn keepalive_direct_read(
    tls_stream: &ServerTls,
) -> Option<(io::Result<usize>, BytesMut)> {
    let wait = CURRENT_CONFIG.load().performance.keepalive_direct_read();
    if wait.is_zero()
        || !tls_stream.is_plain()
        || crate::runtime::io::BufferedReadState::has_buffered_read_data(tls_stream)
    {
        return None;
    }
    let buf = crate::pool::accum_buf_get();
    let (res, buf) = tls_stream.get_ref().read_within(buf, wait).await;
    match res {
        Some(r) => Some((r, buf)),
        None => {
            crate::pool::accum_buf_put(buf);
            None
        }
    }
}

/// Wasm のルートの要求の属性（`:authority`・`:scheme`・プロトコル〈B-408〉、接続の相手と自分の側〈B-562〉、要求ヘッダと本文の
/// 大きさ〈B-563〉）を要求の並びに置く。ルートのモジュールのどれかが接続か大きさの属性を読めるときだけ呼ぶ（読めない
/// ルートは呼び出し元が前と同じ値だけを置く。この関数の呼び出しと引数の受け渡しの費用を払わない）。
///
/// `handle_requests` の外に置き、インライン化しない: 本体を接続のループの中に書くと、ループの関数が大きくなって Wasm の無い
/// ルートの経路のコード生成まで変わり、epoll のビルドで Wasm の無い要求の命令数が増えた（要求あたり約 +65〜150 命令。外に
/// 出すと base と同じ）。
///
/// 接続と大きさの属性は、ルートのモジュールのどれかが読める群（[`crate::wasm::attr_group`]）の分だけ作る（既定の
/// `allowed_properties` では作らない）。要求ヘッダの大きさは Envoy の `HeaderMap::byteSize` と同じく名前と値の長さの和で、
/// 要求の行と `Host` を HTTP/2 と同じ擬似ヘッダ（`:method`・`:path`・`:scheme`・`:authority`）として数える。接続の両端は
/// `conn`（接続の局所変数）に接続ごとに 1 つ持ち（[`h1_wasm_conn_addrs`]）、要求の属性は参照を持つ。
#[cfg(feature = "wasm")]
#[inline(never)]
#[allow(clippy::too_many_arguments)] // 理由: 接続のループの局所変数をそのまま借りる（構造体に詰めると Wasm の無い経路でも組み立てる）
fn h1_set_wasm_request_info(
    modules_to_apply: &crate::wasm_plugin_config::WasmModules,
    host_bytes: &[u8],
    tls_stream: &ServerTls,
    http10: bool,
    method_bytes: &[u8],
    path_bytes: &[u8],
    headers_for_proxy: &[(Bytes, Bytes)],
    peer_addr: SocketAddr,
    conn: &mut Option<std::sync::Arc<crate::wasm::ConnAddrs>>,
    body_size: u64,
) {
    use crate::wasm::attr_group::{DESTINATION, SIZES, SOURCE};
    use crate::wasm::{request_str, RequestStr};
    let attrs = modules_to_apply.attrs();
    let scheme = if tls_stream.is_plain() {
        "http"
    } else {
        "https"
    };
    let info = crate::wasm::RequestInfo {
        authority: request_str(RequestStr::Authority, host_bytes, ""),
        scheme,
        protocol: if http10 { "HTTP/1.0" } else { "HTTP/1.1" },
        // `request.time`（F-338）。時刻を読まない（実行器が要求の頭を読み終えた周回に起きた時刻。アクセスログの開始時刻は
        // 各分岐が後で取る）
        start: crate::runtime::time::coarse_now(),
        // B-562: 受け付けた接続の相手と、接続の自分の側（接続ごとに 1 つ作ったものの参照）
        conn: if attrs & (SOURCE | DESTINATION) != 0 {
            Some(h1_wasm_conn_addrs(
                conn,
                peer_addr,
                tls_stream,
                attrs & DESTINATION != 0,
            ))
        } else {
            None
        },
        attrs,
    };
    if attrs & SIZES != 0 {
        let header_size = headers_for_proxy.iter().fold(
            (b":method".len() + method_bytes.len())
                + (b":path".len() + path_bytes.len())
                + (b":scheme".len() + scheme.len()),
            |n, (k, v)| {
                let name = if k.eq_ignore_ascii_case(b"host") {
                    b":authority".len()
                } else {
                    k.len()
                };
                n + name + v.len()
            },
        );
        modules_to_apply.set_request_info_and_sizes(
            info,
            crate::wasm::RequestSizes {
                header: u32::try_from(header_size).unwrap_or(u32::MAX),
                // B-563: `Content-Length`（chunked なら呼び出し元が 0 を渡し、本文の段が受けた分を数える）。要求ヘッダの段
                // には受けた本文を見せない
                content_length: body_size,
                body: body_size,
                received: 0,
            },
        );
    } else {
        modules_to_apply.set_request_info(info);
    }
}

/// HTTP/1.1 の接続の両端（B-562）。接続の最初の要求で作り、`local` が要るのにまだ読んでいなければ（前の要求のルートの
/// モジュールが `destination.*` を読めなかった）`getsockname` して作り直す（接続ごとに最大 1 回）。IPv4 射影のアドレスは
/// IPv4 に、Unix ドメインソケットの接続はソケットの名前にする（[`crate::wasm::ConnAddrs::accepted`]）
#[cfg(feature = "wasm")]
#[inline(never)]
fn h1_wasm_conn_addrs(
    conn: &mut Option<std::sync::Arc<crate::wasm::ConnAddrs>>,
    peer: SocketAddr,
    tls_stream: &ServerTls,
    local: bool,
) -> std::sync::Arc<crate::wasm::ConnAddrs> {
    match conn {
        Some(c) if c.local_read || !local => c.clone(),
        _ => {
            let c = std::sync::Arc::new(crate::wasm::ConnAddrs::accepted(
                peer,
                Some(tls_stream.get_ref().as_raw_fd()),
                local,
            ));
            *conn = Some(c.clone());
            c
        }
    }
}

// 統一されたリクエスト処理ループ（型エイリアスを使用）。送られてくるデータを読み捨ててから閉じる接続は
// `Some(CloseDrain)` で返し、呼び出し側が読み捨てる（B-602 の見直しの A4。ほかの終わり方は `None`）
pub(super) async fn handle_requests(
    mut tls_stream: ServerTls,
    client_ip: &str,
    peer_addr: SocketAddr,
) -> Option<CloseDrain> {
    // B-101: 要求の蓄積バッファは、データが届いてからスレッドローカルのプールで借りる
    // （接続ごとに 64KB を確保して接続の寿命まで抱えない）。
    let mut accumulated = BytesMut::new();

    // アクティブ接続メトリクスの自動管理（Dropで自動デクリメント）
    let mut connection_metric = ActiveConnectionMetric::new(true);
    // 接続直後の 1 回目の読み取りか（待機先行は 2 回目以降のみ。ServerTls::wait_next_request 参照）
    let mut first_read = true;
    // B-562: 接続の両端（Proxy-Wasm の `source.*`・`destination.*`）。それを読めるモジュールのルートの要求が来たときに接続ごとに
    // 1 つ作る（受け付けたすべての接続では作らない。`getsockname` は `destination.*` を読めるときだけ）
    #[cfg(feature = "wasm")]
    let mut wasm_conn: Option<std::sync::Arc<crate::wasm::ConnAddrs>> = None;
    // B-129: 蓄積に次の要求のヘッダが揃っている（パイプライン）
    let mut pipelined_ready = false;
    // B-500: この接続は要求をパイプラインで送ってきた（本文の無い要求の後ろに次の要求が届いていたことがある）
    let mut pipelining_seen = false;
    // B-317: 今の要求の前に捨てた空行のバイト数
    let mut skipped_empty_lines = 0usize;
    // ネイティブハンドラの呼び出しで要求をまたいで使い回す状態（F-202）
    #[cfg(feature = "handler")]
    let mut api_cache = crate::api::dispatch::CallCache::default();

    loop {
        // 応答を返した直後（蓄積が空）は次のリクエストがまだ届いていないのが普通なので、
        // readiness を待ってから読み取りバッファを借りる（B-101: アイドル接続にバッファを
        // 持たせない。kqueue では先読みの EAGAIN と確認用 poll(2) も省ける）。
        // B-129: 前の要求の後ろに次の要求（パイプライン）が丸ごと届いていれば、読まずに処理する
        // （読みにいくと、もう送られてこないデータを待ち続ける）
        if !std::mem::take(&mut pipelined_ready) {
            // F-322: 次の要求を待つ前に溜めた応答を送る（送らずに待つと、クライアントは応答を待って止まる）
            if tls_stream.has_held() {
                match timeout(WRITE_TIMEOUT, tls_stream.flush_held()).await {
                    Ok(Ok(())) => {}
                    _ => return None,
                }
            }
            let wait_first = !first_read && accumulated.is_empty();
            first_read = false;
            // F-187: 蓄積が空＝次の要求を待っているだけ。graceful shutdown ではこの待ちを即座に
            // 打ち切って接続を閉じる（要求の途中まで届いている接続は待つ）。
            let idle = accumulated.is_empty();
            if idle && accumulated.capacity() > 0 {
                crate::pool::accum_buf_put(std::mem::take(&mut accumulated));
            }
            let read_result = timeout_idle(IDLE_TIMEOUT, idle, async {
                if wait_first {
                    // F-205: 応答の直後は、次の要求を蓄積バッファへ直接読みにいく（届けば 1 回の操作で済む）
                    #[cfg(veil_rt_uring)]
                    if let Some((res, buf)) = keepalive_direct_read(&tls_stream).await {
                        return Ok::<_, io::Error>(KeepaliveRead::Direct(res, buf));
                    }
                    tls_stream.wait_next_request().await?;
                }
                let (res, buf) = tls_stream.read(buf_get()).await;
                Ok::<_, io::Error>(KeepaliveRead::Buf(res, buf))
            })
            .await;

            match read_result {
                Ok(Ok(KeepaliveRead::Buf(res, mut returned_buf))) => match res {
                    Ok(n) if n > 0 => {
                        // 読み込んだデータを蓄積（SafeReadBufferの型安全なアクセス）
                        returned_buf.set_valid_len(n);
                        if accumulated.capacity() == 0 {
                            accumulated = crate::pool::accum_buf_get();
                        }
                        accumulated.extend_from_slice(returned_buf.as_valid_slice());
                        buf_put(returned_buf);
                    }
                    // 0 = 相手が閉じた・読み取りエラー
                    _ => {
                        buf_put(returned_buf);
                        return None;
                    }
                },
                // F-205: 蓄積バッファへ直接読んだ（写しが要らない）
                #[cfg(veil_rt_uring)]
                Ok(Ok(KeepaliveRead::Direct(res, buf))) => match res {
                    Ok(n) if n > 0 => accumulated = buf,
                    _ => {
                        crate::pool::accum_buf_put(buf);
                        return None;
                    }
                },
                // アイドルタイムアウト・待機中のエラー - 接続を閉じる
                Ok(Err(_)) | Err(_) => return None,
            }
        }

        // B-317: 要求行の前の空行（RFC 9112 §2.2）はここで捨てる。httparse は先頭の空行を飛ばして読むが、
        // 下のヘッダの大きさの検査は最初の CRLFCRLF の位置で測るので、`\r\n\r\n` で始まる要求は検査を
        // すり抜け、蓄積が際限なく伸びる（F8）うえ、8KB を超えるヘッダの位置を u16 に詰めて別のバイトを
        // ヘッダとして読んでいた（F7）。捨てる量にも上限を掛ける
        if matches!(accumulated.first(), Some(b'\r' | b'\n')) {
            let lead = accumulated
                .iter()
                .take_while(|&&b| b == b'\r' || b == b'\n')
                .count();
            bytes::Buf::advance(&mut accumulated, lead);
            skipped_empty_lines += lead;
            if skipped_empty_lines > MAX_HEADER_SIZE {
                let _ = timeout(
                    WRITE_TIMEOUT,
                    tls_stream.write_all(ERR_MSG_BAD_REQUEST.to_vec()),
                )
                .await;
                // B-579: アクセスログ・メトリクスに記録する（要求行の前なので、method と要求先は届いていれば要求行から）
                let (method, target) = request_line_method_target(&accumulated);
                log_h1_refusal(method, b"", target, b"", 0, 400, client_ip);
                // B-592: 空行を送り続ける相手の未読のデータを読み捨ててから閉じる（RST で 400 が消えない）
                return CloseDrain::later(tls_stream, connection_metric);
            }
            if accumulated.is_empty() {
                continue;
            }
        }

        // ヘッダーサイズ制限チェック（RFC 6585: 431 Request Header Fields Too Large）
        // ヘッダー終端 \r\n\r\n が見つかった場合はヘッダー部分のみをチェック。
        // まだヘッダーが完全でない場合は蓄積サイズで判定する。
        // URIが長すぎる場合は414 URI Too Long、それ以外のヘッダー超過は431
        // ヘッダの大きさは蓄積の長さを超えないので、蓄積が上限以下なら終端を探さなくても通る
        // （普通の要求はここで終わる。1 バイトずつの走査はパーサの読む範囲を丸ごともう 1 回なめていた）
        let header_too_large = accumulated.len() > MAX_HEADER_SIZE && {
            let header_section_end = accumulated.windows(4).position(|w| w == b"\r\n\r\n");
            header_section_end.map_or(accumulated.len(), |end| end + 4) > MAX_HEADER_SIZE
        };
        if header_too_large {
            // リクエストラインの終端を探してURIサイズを確認
            let response_code =
                if let Some(line_end) = accumulated.windows(2).position(|w| w == b"\r\n") {
                    // リクエストラインが完全に含まれている場合、URIサイズを確認
                    let request_line = &accumulated[..line_end];
                    // "GET /path HTTP/1.1" 形式から URI 部分を抽出
                    let uri_too_long = request_line
                        .iter()
                        .position(|&b| b == b' ')
                        .and_then(|method_end| {
                            let after_method = &request_line[method_end + 1..];
                            after_method.iter().rposition(|&b| b == b' ')
                        })
                        .is_some_and(|uri_len| uri_len > MAX_HEADER_SIZE);

                    if uri_too_long {
                        ERR_MSG_URI_TOO_LONG
                    } else {
                        ERR_MSG_REQUEST_HEADER_TOO_LARGE
                    }
                } else {
                    // リクエストラインがまだ完全でない場合は431
                    ERR_MSG_REQUEST_HEADER_TOO_LARGE
                };
            let err_buf = response_code.to_vec();
            let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
            // B-557: アクセスログ・メトリクスに記録する（ヘッダは読んでいないので、method と要求先は要求行から）
            let (method, target) = request_line_method_target(&accumulated);
            let status = if response_code == ERR_MSG_URI_TOO_LONG {
                414
            } else {
                431
            };
            log_h1_refusal(method, b"", target, b"", 0, status, client_ip);
            // クライアントは巨大ヘッダを送信中のため、ドレインしてからクローズして
            // RST による 431/414 レスポンスの消失を防ぐ（lingering close）。
            return CloseDrain::later(tls_stream, connection_metric);
        }

        // HTTPリクエストをパース
        match parse_request_head(&mut accumulated) {
            // B-317: httparse が読んだヘッダの長さでも上限を確かめる（下でヘッダの位置を u16 に詰める前提）
            RequestHeadParse::TooLarge => {
                let _ = timeout(
                    WRITE_TIMEOUT,
                    tls_stream.write_all(ERR_MSG_REQUEST_HEADER_TOO_LARGE.to_vec()),
                )
                .await;
                // B-557: アクセスログ・メトリクスに記録する
                let (method, target) = request_line_method_target(&accumulated);
                log_h1_refusal(method, b"", target, b"", 0, 431, client_ip);
                return CloseDrain::later(tls_stream, connection_metric);
            }
            RequestHeadParse::Complete(RequestHead {
                header_bytes,
                headers: headers_for_proxy,
                method_range,
                host_range,
                path_range,
                user_agent_range,
                http10,
            }) => {
                skipped_empty_lines = 0;

                // HTTPメソッド取得
                let method_bytes: Bytes = method_range
                    .map(|(off, len)| header_bytes.slice(off..off + len))
                    .unwrap_or_else(|| Bytes::from_static(b"GET"));

                // メソッドは httparse がトークン（RFC 9110 §9.1）であることを確かめている。拡張メソッド（WebDAV の
                // PROPFIND・管理 API の PURGE 等）も HTTP/2・HTTP/3 と同じく受ける（B-490。以前は 9 つ以外を 405 で
                // 断り、文書にある管理 API の PURGE が HTTP/1.1 だけ届かなかった）。ルートで絞るときは
                // `[route.security] allowed_methods`

                // ヘッダー情報抽出
                let host_bytes: Bytes = host_range
                    .map(|(off, len)| header_bytes.slice(off..off + len))
                    .unwrap_or_else(Bytes::new);

                // メトリクス: 最初のリクエストでホスト名を取得し、インクリメント
                if connection_metric.wants_host() {
                    if let Ok(host_str) = std::str::from_utf8(&host_bytes) {
                        connection_metric.set_host(host_str);
                    } else {
                        connection_metric.set_host("unknown");
                    }
                }

                let path_bytes: Bytes = path_range
                    .map(|(off, len)| header_bytes.slice(off..off + len))
                    .unwrap_or_else(|| Bytes::from_static(b"/"));
                // 要求先の形式（RFC 9112 §3.2）: 絶対形式（`http://host/path`）は origin 形式に直し、
                // それ以外（`/` で始まらないもの。CONNECT と OPTIONS の `*` を除く）は 400 にする。
                // そのあとパスを正規化し、ルートの照合・検査・上流への要求に同じパスを使う
                // （以前は生のまま照合して上流へ送り、`/%61dmin`・`/public/../admin` でルートの制限を
                // 素通りできた。F-236 の再走査の F7）。
                let path_bytes: Bytes =
                    match crate::http_utils::origin_form_target(&method_bytes, &path_bytes) {
                        Some(r) => {
                            let p = path_bytes.slice(r);
                            match crate::path_norm::normalize_request_path(&p) {
                                Ok(Some(n)) => Bytes::from(n),
                                Ok(None) => p,
                                // B-385: `[security] escaped_slashes` で断るパス
                                Err(_) => {
                                    let err_buf = ERR_MSG_BAD_REQUEST.to_vec();
                                    let _ =
                                        timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                                    // B-579: アクセスログ・メトリクスに記録する（パスは受けたままの要求先）
                                    log_h1_refusal(
                                        &method_bytes,
                                        &host_bytes,
                                        &path_bytes,
                                        user_agent_range
                                            .map_or(&b""[..], |(o, l)| &header_bytes[o..o + l]),
                                        0,
                                        400,
                                        client_ip,
                                    );
                                    // B-592・B-686: 読み捨ててから閉じる（RST で 400 が消えない。[`refusal_close`]）
                                    return refusal_close(
                                        tls_stream,
                                        connection_metric,
                                        &headers_for_proxy,
                                        accumulated.len(),
                                        http10,
                                    );
                                }
                            }
                        }
                        None => {
                            let err_buf = ERR_MSG_BAD_REQUEST.to_vec();
                            let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                            // B-579: アクセスログ・メトリクスに記録する（パスは受けたままの要求先）
                            log_h1_refusal(
                                &method_bytes,
                                &host_bytes,
                                &path_bytes,
                                user_agent_range.map_or(&b""[..], |(o, l)| &header_bytes[o..o + l]),
                                0,
                                400,
                                client_ip,
                            );
                            // B-592・B-686: 読み捨ててから閉じる（[`refusal_close`]）
                            return refusal_close(
                                tls_stream,
                                connection_metric,
                                &headers_for_proxy,
                                accumulated.len(),
                                http10,
                            );
                        }
                    };

                let user_agent: Bytes = user_agent_range
                    .map(|(off, len)| header_bytes.slice(off..off + len))
                    .unwrap_or_else(Bytes::new);

                // Content-Length ヘッダーの値を取得し、不正な値の場合は400 Bad Requestを返す
                // 複数の Content-Length ヘッダーは RFC 7230 Section 3.3.2 違反 → 400
                // 確保せずに 1 つ目と 2 つ目の有無だけを見る（F-202）
                let mut cl_iter = headers_for_proxy
                    .iter()
                    .filter(|(name, _)| name.eq_ignore_ascii_case(b"content-length"));
                let cl_first = cl_iter.next();
                if cl_iter.next().is_some() {
                    let err_buf = ERR_MSG_BAD_REQUEST.to_vec();
                    let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                    // B-579: アクセスログ・メトリクスに記録する
                    log_h1_refusal(
                        &method_bytes,
                        &host_bytes,
                        &path_bytes,
                        &user_agent,
                        0,
                        400,
                        client_ip,
                    );
                    // B-592・B-686: 読み捨ててから閉じる（[`refusal_close`]）
                    return refusal_close(
                        tls_stream,
                        connection_metric,
                        &headers_for_proxy,
                        accumulated.len(),
                        http10,
                    );
                }

                // B-317: 値は数字だけを受ける（`+5`・Unicode の空白を受け付けると、生の値を受け取る上流と本文の
                // 長さの解釈が食い違う。F17）
                let content_length: usize = if let Some((_, cl_value)) = cl_first {
                    match crate::http_utils::parse_content_length(cl_value)
                        .and_then(|n| usize::try_from(n).ok())
                    {
                        Some(len) => len,
                        None => {
                            // 不正な Content-Length 値 → 400 Bad Request
                            let err_buf = ERR_MSG_BAD_REQUEST.to_vec();
                            let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                            // B-579: アクセスログ・メトリクスに記録する
                            log_h1_refusal(
                                &method_bytes,
                                &host_bytes,
                                &path_bytes,
                                &user_agent,
                                0,
                                400,
                                client_ip,
                            );
                            // B-592・B-686: 読み捨ててから閉じる（[`refusal_close`]）
                            return refusal_close(
                                tls_stream,
                                connection_metric,
                                &headers_for_proxy,
                                accumulated.len(),
                                http10,
                            );
                        }
                    }
                } else {
                    0
                };

                // B-23: リクエストフレーミングを RFC 7230 §3.3.3 準拠で分類し、HTTP リクエスト
                // スマグリング（CL.TE / TE.CL）要因を転送前に一律 400 で拒否する。
                // 従来は `content_length > 0 && is_chunked` のみを弾いており、
                // `Content-Length: 0` + `Transfer-Encoding: chunked`（CL の値に依らない CL.TE）や
                // 最終エンコーディングが chunked でない TE を取りこぼしていた。
                let is_chunked: bool = match classify_request_framing(
                    headers_for_proxy
                        .iter()
                        .map(|(k, v)| (k.as_ref(), v.as_ref())),
                ) {
                    Ok(RequestFraming::Chunked) => true,
                    Ok(RequestFraming::ContentLength) => false,
                    Err(_) => {
                        let err_buf = ERR_MSG_BAD_REQUEST.to_vec();
                        let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                        // B-579: アクセスログ・メトリクスに記録する
                        log_h1_refusal(
                            &method_bytes,
                            &host_bytes,
                            &path_bytes,
                            &user_agent,
                            content_length as u64,
                            400,
                            client_ip,
                        );
                        // B-592・B-686: 読み捨ててから閉じる（[`refusal_close`]）
                        return refusal_close(
                            tls_stream,
                            connection_metric,
                            &headers_for_proxy,
                            accumulated.len(),
                            http10,
                        );
                    }
                };

                // Connection ヘッダーチェック（Keep-Alive / Upgrade対応）。B-307: 全ての `Connection` ヘッダを
                // トークンに分けて比べる（確保しない。`close, foo` も close、`x-upgrade-hint` は upgrade ではない）
                let is_upgrade_connection: bool = crate::http_utils::header_has_token(
                    &headers_for_proxy,
                    b"connection",
                    b"upgrade",
                );
                // F-303: 接続の集約の制御が既存の接続の移動を求めていたら、応答の後に閉じる（クライアントは張り直して
                // 別のワーカーへ振り分けられる）。本文の無い要求で、後ろにパイプライン化された要求が届いていないときだけ
                // （閉じると届いている要求を捨てることになる）。アップグレードは閉じない。
                // B-500: 要求をパイプラインで送ってくる接続は動かさない（蓄積が空でも、クライアントは応答を待たずに次の
                // 要求を送っている途中で、閉じるとそれを失う。16 本ずつ送る負荷で動かすたびに 15 要求を失っていた）。
                // B-626 の見直し 4: 閉じるのは veil なので、閉じる前に読み捨てる（[`take_shed_close`]）
                pipelining_seen |= is_pipelining(content_length, is_chunked, &accumulated);
                // B-590: HTTP/1.0 の接続は `Connection: keep-alive` を付けた要求だけ続ける（RFC 9112 付録 C.2.2。
                // 付けない HTTP/1.0 のクライアント〈ヘルスチェッカー等〉は応答の後の接続の終わりを待つ）
                let client_wants_close: bool = crate::http_utils::header_has_token(
                    &headers_for_proxy,
                    b"connection",
                    b"close",
                ) || (http10
                    && (!crate::http_utils::header_has_token(
                        &headers_for_proxy,
                        b"connection",
                        b"keep-alive",
                    )
                    // B-598: `Transfer-Encoding` の付いた HTTP/1.0 の要求は、処理した後に閉じる（RFC 9112 §6.1）
                    || (std::hint::black_box(false) && close_after_coded_request(&mut tls_stream))))
                    || take_shed_close(
                        &mut tls_stream,
                        may_shed(
                            content_length,
                            is_chunked,
                            is_upgrade_connection,
                            pipelining_seen,
                            &accumulated,
                        ),
                        crate::active_workers::take_shed,
                    );

                // WebSocket Upgrade チェック: Connection: upgrade と Upgrade: websocket の両方が要る。
                // RFC 6455 §4.1: GET・HTTP/1.1 だけ（それ以外はアップグレードせず通常の要求として扱う）
                let is_websocket: bool = is_upgrade_connection
                    && !http10
                    && method_bytes.as_ref() == b"GET"
                    && crate::http_utils::header_has_token(
                        &headers_for_proxy,
                        b"upgrade",
                        b"websocket",
                    );

                // ボディサイズ制限（経路を見る前の安い断り）。B-709: どのルートの上限（`[route.security]
                // max_request_body_size`）も超える Content-Length だけを断る（以前は 10 MiB〈`MAX_BODY_SIZE`〉で断り、
                // ルートの上限を上げても HTTP/1.1 は 10 MiB を超える本文を受け取れなかった）。10 MiB 以下の要求は今までどおり
                // 定数と比べるだけで、超えるときだけ全ルートの上限の最大（設定の読み込み・リロードで決め直す
                // `l7::max_buffered_request_body`。最低でも 10 MiB）を読む。ルートの上限は経路を見た後の `check_security`
                // が決める。
                // F-266: ライブラリのビルドでは経路を見るまで断らない（ストリーミング受信のハンドラは本文を溜めないので
                // 大きさを見ない。ほかのルートは `check_security` がルートの上限で断る）
                #[cfg(not(feature = "handler"))]
                if !is_chunked
                    && content_length > MAX_BODY_SIZE
                    && content_length > crate::l7::max_buffered_request_body()
                {
                    let err_buf = ERR_MSG_REQUEST_TOO_LARGE.to_vec();
                    let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                    // B-557: アクセスログ・メトリクスに記録する
                    log_h1_refusal(
                        &method_bytes,
                        &host_bytes,
                        &path_bytes,
                        &user_agent,
                        content_length as u64,
                        413,
                        client_ip,
                    );
                    // 未読の本文を残して閉じると RST で 413 が届かない（B-102。`[route.security]` の 413 と同じ。B-580）
                    return CloseDrain::later(tls_stream, connection_metric);
                }

                // HTTP/1.1 Hostヘッダー必須チェック (RFC 9112 §3.2)
                // Host が必須なのは HTTP/1.1 だけ（HTTP/1.0 は任意。Host を付けないヘルスチェッカーがある。B-590）。
                // Host の無い HTTP/1.0 の要求は空のホストで経路を選ぶ（host 条件のあるルートには当たらない）
                if validate_host_header(&headers_for_proxy, u8::from(!http10)).is_err() {
                    let err_buf = ERR_MSG_BAD_REQUEST.to_vec();
                    let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                    // B-579: アクセスログ・メトリクスに記録する
                    log_h1_refusal(
                        &method_bytes,
                        &host_bytes,
                        &path_bytes,
                        &user_agent,
                        content_length as u64,
                        400,
                        client_ip,
                    );
                    // B-592・B-686: 読み捨ててから閉じる（[`refusal_close`]）
                    return refusal_close(
                        tls_stream,
                        connection_metric,
                        &headers_for_proxy,
                        accumulated.len(),
                        http10,
                    );
                }

                // Expect: 100-continue ヘッダーがある場合、ボディ送信前に 100 Continue を返す。
                // B-210: 返すのはルートの検査（`[route.security]` の本文の上限・IP・メソッド・レート制限）を通った後
                // （以前はここで返していたため、ルートの上限で 413 にする要求もクライアントが本文を送り始め、
                // Windows では未読の本文を残して閉じた RST で 413 が届かなかった）
                // B-709: 10 MiB を超える本文の要求（ライブラリのビルドでは経路を見るまで断らない）も、ルートの検査を
                // 通った後に返す（以前はストリーミング受信のハンドラへの要求だけ、ルートの検査の前に返していた）
                // B-598: HTTP/1.0 の要求の `Expect: 100-continue` は無視する（RFC 9110 §10.1.1。下の 100 も同じ）
                let early_continue =
                    content_length > 0 && check_expect_continue(&headers_for_proxy);

                // 設定はここから経路の解決まで 1 回読んだものを使う（読み取りは 1 回 100 命令ほどかかる）。Guard は
                // この区画の中だけで使い、`.await` へ持ち越さない（arc_swap のスレッドの速いスロットは 8 個で、埋まると
                // 以後の読み取りが全部、全ワーカー共有の参照カウントへの書き込みになる。B-501）
                // Wasm のモジュールのあるルートは、エンジンのワーカーの写しも区画の中で取る（要求の並びに持たせる。
                // 以後のフェーズは設定を読み直さない）
                #[cfg(feature = "wasm")]
                let mut wasm_engine = None;
                let (early, backend_result) = {
                    let config = CURRENT_CONFIG.load();
                    // メトリクス・管理 API の応答（経路の解決の前に返す）
                    if let Some(early) = h1_management_response(
                        &config,
                        &method_bytes,
                        &path_bytes,
                        client_ip,
                        &headers_for_proxy,
                    ) {
                        (Some(early), None)
                    } else {
                        // Backend選択（統合ルーティング対応）
                        // パス/クエリ分離（スキャンを1回に統一）
                        let query_start_pos = path_bytes.iter().position(|&b| b == b'?');
                        let path_without_query = query_start_pos
                            .map(|i| &path_bytes[..i])
                            .unwrap_or(&path_bytes);

                        // ルーティングの送信元条件に使うアドレス。`client_ip` は呼び出し側で
                        // `peer_addr.ip()` から作った文字列なので、毎リクエスト文字列から
                        // パースし直さず（DTrace で `read_ipv4_addr` がホットスポットに出ていた）
                        // `peer_addr` をそのまま使う（送信元条件が見るのは IP のみ）。
                        let client_socket_addr = peer_addr;

                        // ヘッダーをゼロコピーのバイト列スライスとして参照し、
                        // クエリ文字列は生バイトのまま渡す（HashMap 割り当て不要）
                        // headers_for_proxy は既に accumulated から切り出し済みの Bytes なので、
                        // ここでは参照を並べるだけで新たなコピーは発生しない。
                        let backend_result = {
                            // 16 個まではスタックの配列に並べる（要求ごとに Vec を確保しない。F-202）。それより多いときだけ確保する。
                            let mut raw_buf: [(&[u8], &[u8]); 16] = [(&[], &[]); 16];
                            let raw_vec: Vec<(&[u8], &[u8])>;
                            let headers_raw: &[(&[u8], &[u8])] =
                                if headers_for_proxy.len() <= raw_buf.len() {
                                    for (slot, (k, v)) in
                                        raw_buf.iter_mut().zip(headers_for_proxy.iter())
                                    {
                                        *slot = (k.as_ref(), v.as_ref());
                                    }
                                    &raw_buf[..headers_for_proxy.len()]
                                } else {
                                    raw_vec = headers_for_proxy
                                        .iter()
                                        .map(|(k, v)| (k.as_ref(), v.as_ref()))
                                        .collect();
                                    &raw_vec
                                };
                            let raw_query: &[u8] =
                                query_start_pos.map(|i| &path_bytes[i + 1..]).unwrap_or(b"");

                            crate::l7::resolve_route_in(
                                &config,
                                &host_bytes,
                                path_without_query,
                                &method_bytes,
                                headers_raw,
                                raw_query,
                                &client_socket_addr,
                                true,
                            )
                        };
                        #[cfg(feature = "wasm")]
                        if backend_result
                            .as_ref()
                            .is_some_and(|r| r.backend.modules_arc().is_some_and(|m| !m.is_empty()))
                        {
                            wasm_engine = config
                                .wasm_filter_engine
                                .as_ref()
                                .map(crate::wasm::worker_engine);
                        }
                        (None, backend_result)
                    }
                };
                if let Some(early) = early {
                    let resp_size = early.response.len() as u64;
                    let write_result =
                        timeout(WRITE_TIMEOUT, tls_stream.write_all(early.response)).await;
                    if !early.log_only_on_success || matches!(write_result, Ok((Ok(_), _))) {
                        log_access(
                            &method_bytes,
                            &host_bytes,
                            &path_bytes,
                            &user_agent,
                            0,
                            early.status,
                            if early.log_size { resp_size } else { 0 },
                            early.start,
                            client_ip,
                            "",
                        );
                    }
                    // メトリクス・管理 API の応答は常に接続を閉じる（応答は `Connection: close`。本文を読まずに続けることはない）。
                    // B-599・B-686: 読み捨ててから閉じる（未読のまま閉じると RST で応答が消える。B-102。[`refusal_close`]）
                    return refusal_close(
                        tls_stream,
                        connection_metric,
                        &headers_for_proxy,
                        accumulated.len(),
                        http10,
                    );
                }

                // F-321: ルートの値はワーカーの表から借りる（要求ごとに共有の `Arc` を複製しない）
                let route = match backend_result {
                    Some(b) => b,
                    None => {
                        let err_buf = ERR_MSG_NOT_FOUND.to_vec();
                        let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                        // B-579: アクセスログ・メトリクスに記録する（HTTP/2・HTTP/3 のルートの無い 404 と同じ）
                        log_h1_refusal(
                            &method_bytes,
                            &host_bytes,
                            &path_bytes,
                            &user_agent,
                            content_length as u64,
                            404,
                            client_ip,
                        );
                        // B-592・B-686: 読み捨ててから閉じる（RST で 404 が消えない。[`refusal_close`]）
                        return refusal_close(
                            tls_stream,
                            connection_metric,
                            &headers_for_proxy,
                            accumulated.len(),
                            http10,
                        );
                    }
                };

                let backend: &Backend = &route.backend;
                let prefix: &Arc<[u8]> = &route.prefix;
                let route_compression: &CompressionConfig = &route.compression;
                // B-307: WebSocket のトンネルは Proxy のルートだけ。他のルート（ハンドラ・File・Respond・Redirect）は
                // 通常の経路へ進める（ハンドラは 101 を返して接続を引き取る。F-261。認可・fault の応答はそのまま返る）
                let is_websocket = is_websocket && matches!(backend, Backend::Proxy(..));
                // B-746: 要求ヘッダの段のフィルタが `upgrade` を消したら、普通の要求として続ける
                #[cfg(feature = "wasm")]
                let mut is_websocket = is_websocket;

                // セキュリティ設定を取得
                let security = backend.security();

                // F-266: ストリーミング受信のハンドラ（`Multipart` 等）は本文の大きさを見ない（HTTP/2 と同じ。
                // multipart はパートごとの上限を見る）
                #[cfg(feature = "handler")]
                let checked_length = match &backend {
                    Backend::Handler(e, _, _, _) if e.streaming_request => 0,
                    _ => content_length,
                };
                #[cfg(not(feature = "handler"))]
                let checked_length = content_length;
                // B-709: 10 MiB を超える本文も、ルートの上限（`check_security`）が決める（以前のライブラリのビルドは、
                // ストリーミング受信のハンドラ以外のルートをここで上限を見ずに 413 にしていた）
                // IP 制限・許可メソッド・本文の大きさ（chunked 以外）・レート制限（F-234: 3 経路で共通の検査と順）
                let check = check_security(
                    security,
                    client_ip,
                    &method_bytes,
                    header_bytes.len(),
                    checked_length,
                    is_chunked,
                );
                if let Some(resp) = check.http1_response() {
                    let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(resp.to_vec())).await;
                    // B-557: アクセスログ・メトリクスに記録する（以前は記録しなかった。HTTP/2・HTTP/3 は記録する）
                    log_h1_refusal(
                        &method_bytes,
                        &host_bytes,
                        &path_bytes,
                        &user_agent,
                        content_length as u64,
                        check.status_code(),
                        client_ip,
                    );
                    // 本文をまだ受け取り切っていない要求（413 等）は、未読のまま閉じると RST になり、
                    // 書いた応答がクライアントに届かないことがある（macOS で再現）。読み捨ててから閉じる（B-102）。
                    // B-599: 本文より多く読んでいる（パイプラインの次の要求が届いている）ときも。B-686: veil から閉じる
                    // ときはいつも（[`refusal_close`]）
                    return refusal_close(
                        tls_stream,
                        connection_metric,
                        &headers_for_proxy,
                        accumulated.len(),
                        http10,
                    );
                }
                // B-211: 本文を溜めるハンドラのルートは `[api] max_body_size` も 100 Continue の前に見る
                // （B-210 はルートの上限だけで、こちらは 100 を返してから本文の途中で 413 にして閉じていた）
                #[cfg(feature = "handler")]
                if let Backend::Handler(e, _, _, _) = &backend {
                    if !e.streaming_request
                        && !is_chunked
                        && content_length > crate::api::app::max_body_size()
                    {
                        let resp = crate::api::response::Response::error(413, "Payload Too Large");
                        let mut out = crate::api::dispatch::http1_head(&resp, false);
                        out.extend_from_slice(&resp.body);
                        let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(out)).await;
                        // B-557: アクセスログ・メトリクスに記録する
                        log_access(
                            &method_bytes,
                            &host_bytes,
                            &path_bytes,
                            &user_agent,
                            content_length as u64,
                            413,
                            resp.body.len() as u64,
                            crate::logging::request_start_instant(),
                            client_ip,
                            "",
                        );
                        // B-599: 本文より多く読んでいる（パイプライン）ときも読み捨てる。B-686: veil から閉じるときは
                        // いつも（[`refusal_close`]）
                        return refusal_close(
                            tls_stream,
                            connection_metric,
                            &headers_for_proxy,
                            accumulated.len(),
                            http10,
                        );
                    }
                }
                if early_continue {
                    let write_result = timeout(
                        WRITE_TIMEOUT,
                        tls_stream.write_all(HTTP_100_CONTINUE.to_vec()),
                    )
                    .await;
                    if let Err(_) | Ok((Err(_), _)) = write_result {
                        return None;
                    }
                }

                // 初期ボディ（ヘッダー後のデータ）
                // ヘッダー領域は既に `accumulated.split_to(header_len)` で切り出し済みのため、
                // 残っている accumulated 全体がそのままボディの先頭部分になる
                // （header_len によるオフセット計算は不要）。
                // B-129: 本文の長さが決まっている要求（chunked・WebSocket 以外）は、本文より後ろのデータを
                // 次の要求（パイプライン）として残す（以前は本文の先頭として扱い、次の要求を失っていた）
                // chunked の要求は、読み取り済みの範囲に終端があればその直後で切る（以前は切らず、終端より
                // 後ろのバイト＝veil が経路・検査を通していない次の要求を上流へそのまま送っていた。
                // F-236 の再走査の F1）。不正なチャンク形式は 400 で閉じる（F5）。
                let chunked_end = if is_chunked && !is_websocket {
                    let mut dec = ChunkedDecoder::new_request(0);
                    match dec.feed_counted(&accumulated) {
                        (ChunkedFeedResult::Complete, k) => Some(k),
                        (ChunkedFeedResult::Invalid, _) => {
                            let _ = timeout(
                                WRITE_TIMEOUT,
                                tls_stream.write_all(ERR_MSG_BAD_REQUEST.to_vec()),
                            )
                            .await;
                            // B-579: アクセスログ・メトリクスに記録する
                            log_h1_refusal(
                                &method_bytes,
                                &host_bytes,
                                &path_bytes,
                                &user_agent,
                                0,
                                400,
                                client_ip,
                            );
                            // B-592: 壊れた chunked の本文はまだ送られてくる。読み捨ててから閉じる
                            return CloseDrain::later(tls_stream, connection_metric);
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                // 本文を読む経路（ローカル応答の読み捨て・Wasm の本文の段・ハンドラ）が本文の終わりより後ろまで
                // 読んだ分も、ここへ足して次の要求として扱う（B-186）
                let mut pipelined: BytesMut = if let Some(k) = chunked_end {
                    accumulated.split_off(k)
                } else if !is_chunked && !is_websocket && accumulated.len() > content_length {
                    accumulated.split_off(content_length)
                } else {
                    BytesMut::new()
                };
                // F-322: 後ろに次の要求のヘッダが丸ごと届いていれば、この要求の応答は溜めてよい（次の要求の応答と
                // まとめて 1 回で送る）。応答の後に閉じる要求は溜めない
                tls_stream.set_hold_next(!client_wants_close && has_request_head(&pipelined));
                // F-329: Wasm の要求ヘッダと本文の段を一度に呼ぶときは、Content-Length の本文をここから移す
                #[cfg(feature = "wasm")]
                let mut initial_body: Vec<u8> = accumulated.to_vec();
                #[cfg(not(feature = "wasm"))]
                let initial_body: Vec<u8> = accumulated.to_vec();

                // WASMモジュールの適用
                // モジュールリストをローカル変数として保持（スレッドローカルを使わない、並行タスク間の干渉を防ぐ）
                // F-43: モジュールリストは Arc 共有（リクエストごとの deep copy 排除）
                #[cfg(feature = "wasm")]
                // B-177: 要求ごとの Wasm の状態（instance_reuse のモジュールは要求の間同じ context を使う）
                // エンジンは経路の解決のときに取ったワーカーの写し（B-501。エンジンの無い設定ではモジュールを走らせない）
                let modules_to_apply: crate::wasm_plugin_config::WasmModules =
                    match (backend.modules_arc(), wasm_engine) {
                        (Some(backend_modules), Some(engine)) => {
                            crate::wasm_plugin_config::WasmModules::for_request(
                                backend_modules.clone(),
                                engine,
                            )
                        }
                        _ => crate::wasm::empty_wasm_modules(),
                    };

                // F-329: 要求ヘッダの段と一緒に要求本文の段も呼んだときの、本文の段の後の本文
                #[cfg(feature = "wasm")]
                let mut wasm_request_body: Option<Bytes> = None;
                #[cfg(feature = "wasm")]
                let headers_for_proxy = if modules_to_apply.is_empty() {
                    headers_for_proxy
                } else {
                    // B-408: ゲストに見せる `:authority`・`:scheme`・プロトコル（要求のすべての段で使う）
                    // F-331: 要求の文字列はスレッドで直前に作ったものと同じなら作り直さない
                    use crate::wasm::{request_str, RequestStr};
                    let ip_arc = request_str(RequestStr::ClientIp, client_ip.as_bytes(), "");
                    // B-562・B-563: どのモジュールも接続・大きさの属性を読めないルート（既定の `allowed_properties`）は、
                    // 前と同じ値だけをここで置く（群の検査 1 回のほかは前と同じ）。読めるルートは接続のループの外の関数で
                    // 組み立てる（理由はその関数の説明）
                    let attrs = modules_to_apply.attrs();
                    {
                        use crate::wasm::attr_group::{DESTINATION, SIZES, SOURCE};
                        if attrs & (SOURCE | DESTINATION | SIZES) == 0 {
                            modules_to_apply.set_request_info(crate::wasm::RequestInfo {
                                authority: request_str(RequestStr::Authority, &host_bytes, ""),
                                scheme: if tls_stream.is_plain() {
                                    "http"
                                } else {
                                    "https"
                                },
                                protocol: if http10 { "HTTP/1.0" } else { "HTTP/1.1" },
                                // `request.time`（F-338）。時刻を読まない（実行器が要求の頭を読み終えた周回に起きた時刻）
                                start: crate::runtime::time::coarse_now(),
                                conn: None,
                                attrs,
                            });
                        } else {
                            h1_set_wasm_request_info(
                                &modules_to_apply,
                                &host_bytes,
                                &tls_stream,
                                http10,
                                &method_bytes,
                                &path_bytes,
                                &headers_for_proxy,
                                peer_addr,
                                &mut wasm_conn,
                                if is_chunked { 0 } else { content_length as u64 },
                            );
                        }
                    }
                    if let Some(wasm_engine) = modules_to_apply.engine() {
                        // routes内で指定されたmodulesを優先

                        // モジュールを実行
                        if !modules_to_apply.is_empty() {
                            let headers_vec: Vec<(Vec<u8>, Vec<u8>)> = headers_for_proxy
                                .iter()
                                .map(|(k, v)| (k.to_vec(), v.to_vec()))
                                .collect();

                            // F-329: 本文の全量が最初の読み取りにあり、本文の段を受けるモジュールがあれば、ヘッダと本文の
                            // 段を一度に呼ぶ（1 モジュールのルートは 1 回のファイバーの出入り）。`Expect: 100-continue` の
                            // 要求は今までの経路（本文を読む前の 100 Continue。B-189）
                            let full_body = if !is_websocket
                                && (is_chunked || content_length > 0)
                                && wasm_engine.wants_request_body(&modules_to_apply)
                                && !check_expect_continue(&headers_for_proxy)
                            {
                                body_in_hand(
                                    &mut initial_body,
                                    content_length,
                                    is_chunked,
                                    chunked_end.is_some(),
                                    if is_chunked {
                                        security.max_chunked_body_size
                                    } else {
                                        security.max_request_body_size
                                    },
                                )
                            } else {
                                None
                            };
                            let body_read = full_body.is_some();
                            let mut wasm_result = match full_body {
                                Some(body) => {
                                    wasm_engine
                                        .on_request_with_body_async(
                                            &modules_to_apply,
                                            request_str(RequestStr::Path, &path_bytes, "/"),
                                            request_str(RequestStr::Method, &method_bytes, "GET"),
                                            headers_vec,
                                            ip_arc,
                                            body,
                                        )
                                        .await
                                }
                                None => {
                                    wasm_engine
                                        .on_request_headers_with_modules_async(
                                            &modules_to_apply,
                                            request_str(RequestStr::Path, &path_bytes, "/"),
                                            request_str(RequestStr::Method, &method_bytes, "GET"),
                                            headers_vec,
                                            ip_arc,
                                            // end_of_stream。B-320: WebSocket は本文の段を走らせないので、本文を待つ
                                            // Pause を決めずに通さないよう、本文が無いものとして渡す（F57）
                                            (content_length == 0 && !is_chunked) || is_websocket,
                                        )
                                        .await
                                }
                            };

                            // B-746: フィルタが `upgrade` を消したら、トンネルにせず普通の要求として続ける（壊れた chunked は
                            // 400 のローカル応答に替わり、下の枝が書いて閉じる）。Wasm のルートの WebSocket の要求だけ
                            if is_websocket
                                && cancel_upgrade(
                                    &mut wasm_result,
                                    &mut initial_body,
                                    content_length,
                                    is_chunked,
                                    &mut pipelined,
                                )
                            {
                                is_websocket = false;
                            }
                            match wasm_result {
                                crate::wasm::FilterResult::Continue {
                                    headers: modified_headers,
                                    body,
                                } => {
                                    wasm_request_body = body;
                                    // 修正されたヘッダーを使用
                                    // F-43/F-168: 所有権ムーブで変換（deep copy しない）。
                                    // `Bytes::from(Vec<u8>)` はバッファの所有権を引き継ぐだけで
                                    // memcpy を伴わない。
                                    modified_headers
                                        .into_iter()
                                        .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
                                        .collect()
                                }
                                crate::wasm::FilterResult::LocalResponse(mut resp) => {
                                    // B-736: モジュールが閉じるよう求めた応答は、応答の後に閉じる。閉じるのは veil なので
                                    // `client_wants_close` には畳まない（下の読み捨ての判定が見る）
                                    let wants_close = client_wants_close || resp.close;
                                    // ローカルレスポンスを返送。F-271: 本文を読み切れたら接続を続ける
                                    // （以前は毎回閉じていた）。F-331: アクセスログ・メトリクスが無ければ時刻を読まない
                                    let start_instant = crate::logging::request_start_instant();
                                    // B-189: chunked + `Expect: 100-continue` で本文がまだ届いていなければ、
                                    // クライアントは 100 Continue を待っている（読み捨てを待つと止まる）ので閉じる
                                    let expect_waiting = is_chunked
                                        && chunked_end.is_none()
                                        && initial_body.is_empty()
                                        && check_expect_continue(&headers_for_proxy);
                                    // B-499: 閉じると分かっているなら応答に `Connection: close` を付ける。
                                    // F-322: パイプラインで次の要求が届いていれば溜める
                                    let (resp_size, written) = write_wasm_local_response_h1(
                                        &mut tls_stream,
                                        &mut resp,
                                        method_bytes.as_ref() == b"HEAD",
                                        ClientConn::new(
                                            wants_close || is_websocket || expect_waiting,
                                            http10,
                                        ),
                                        true,
                                        WRITE_TIMEOUT,
                                    )
                                    .await;
                                    if !written {
                                        // B-504: 応答を書けずに閉じる要求もログの段を呼ぶ（Envoy と同じ）
                                        crate::wasm::on_request_complete_async(
                                            &modules_to_apply,
                                            resp.status_code,
                                        )
                                        .await;
                                        return None;
                                    }
                                    log_access(
                                        &method_bytes,
                                        &host_bytes,
                                        &path_bytes,
                                        &user_agent,
                                        // 応答の前に本文を読み終えていた要求は本文の大きさ（本文の段のローカル応答と
                                        // 同じ。応答の後に読み捨てる要求は 0）
                                        if body_read { content_length as u64 } else { 0 },
                                        resp.status_code,
                                        resp_size,
                                        start_instant,
                                        client_ip,
                                        "",
                                    );
                                    // WASMライフサイクルコールバック: リクエスト完了
                                    crate::wasm::on_request_complete_async(
                                        &modules_to_apply,
                                        resp.status_code,
                                    )
                                    .await;
                                    accumulated.clear();
                                    // 本文の段まで呼んだ要求は本文を読み終えている（読み捨てるものが無い）
                                    let closing = wants_close || is_websocket || expect_waiting;
                                    let drain_failed = !closing
                                        && !body_read
                                        && !matches!(
                                            drain_request_body(
                                                &mut tls_stream,
                                                content_length,
                                                is_chunked && chunked_end.is_none(),
                                                &initial_body,
                                                &mut pipelined,
                                                // 応えた後の読み捨て（期限はルートの値でなく固定）
                                                READ_TIMEOUT,
                                                security.max_chunked_body_size,
                                            )
                                            .await,
                                            BodyDrain::Done
                                        );
                                    if closing || drain_failed {
                                        // F-322: 溜めた応答を送ってから閉じる
                                        flush_held_before_close(&mut tls_stream).await;
                                        // B-599: 送られてくる本文・次の要求を読み捨ててから閉じる（未読のまま閉じると
                                        // RST で応答が消える。B-102）。本文の読み捨てに失敗した（途中で止まった・上限を
                                        // 超えた・チャンクの形の誤り）とき、本文を読まずに閉じるとき、後ろに次の要求が
                                        // 届いているとき。以前はどれも読み捨てずに閉じた（`Connection: close` の要求・
                                        // B-590 からは `keep-alive` の無い HTTP/1.0 の要求も）
                                        // 集約（F-303）で閉じる接続（印。B-626 の見直し 4）も。B-686: veil から閉じるとき
                                        // （クライアントは閉じると言っていない: WebSocket のアップグレードの要求・
                                        // 100 Continue を待つ要求へのローカル応答・モジュールが閉じるよう求めた
                                        // 応答〈B-736〉）はいつも（[`refusal_close`] と同じ規則）
                                        if tls_stream.take_body_drain()
                                            || drain_failed
                                            || !pipelined.is_empty()
                                            || (!body_read
                                                && ((is_chunked && chunked_end.is_none())
                                                    || content_length > initial_body.len()))
                                            || !client_wants_close
                                        {
                                            return CloseDrain::later(
                                                tls_stream,
                                                connection_metric,
                                            );
                                        }
                                        return None;
                                    }
                                    if !pipelined.is_empty() {
                                        pipelined_ready = hand_back_pipelined(
                                            &mut accumulated,
                                            &pipelined,
                                            &mut pipelining_seen,
                                        );
                                    }
                                    continue;
                                }
                            }
                        } else {
                            headers_for_proxy
                        }
                    } else {
                        headers_for_proxy
                    }
                };

                // F-271: 要求本文のフェーズ（本文を読むモジュール＝`allow_request_body_read` があり、本文のある
                // 要求だけ）。本文を上限付きで読み切って `on_request_body` を呼び、結果の本文を Content-Length 付きで
                // バックエンドへ渡す（chunked は外す）。Wasm の無いルートは `is_empty` の分岐だけ
                #[cfg(feature = "wasm")]
                let (initial_body, content_length, is_chunked, headers_for_proxy) = if let Some(b) =
                    wasm_request_body
                {
                    // F-329: 本文の段はヘッダの段と一緒に呼んだ。本文の段の後と同じく Content-Length で送る（本文は
                    // 他に参照が無ければ写さずに `Vec` へ戻る）
                    let mut headers = headers_for_proxy;
                    let len = b.len();
                    set_body_framing_headers(&mut headers, len);
                    (Vec::from(b), len, false, headers)
                } else if modules_to_apply.is_empty()
                    || is_websocket
                    || !(is_chunked || content_length > 0)
                {
                    (initial_body, content_length, is_chunked, headers_for_proxy)
                } else {
                    match modules_to_apply.engine() {
                        Some(wasm_engine) if wasm_engine.wants_request_body(&modules_to_apply) => {
                            let limit = if is_chunked {
                                security.max_chunked_body_size
                            } else {
                                security.max_request_body_size
                            };
                            // B-189: 本文を読む前に 100 Continue を返す（Content-Length の要求は上で返して
                            // いる。chunked は上流の 100 Continue に任せているが、この段は上流へつなぐ前に
                            // 本文を読むので、送らないとクライアントは本文を送らずに待ち続ける）
                            if is_chunked && !http10 && check_expect_continue(&headers_for_proxy) {
                                let write_result = timeout(
                                    WRITE_TIMEOUT,
                                    tls_stream.write_all(HTTP_100_CONTINUE.to_vec()),
                                )
                                .await;
                                if let Err(_) | Ok((Err(_), _)) = write_result {
                                    // B-504: ヘッダの段を呼んだ要求は、閉じるときもログの段を呼ぶ
                                    crate::wasm::on_request_complete_async(&modules_to_apply, 0)
                                        .await;
                                    return None;
                                }
                            }
                            let body = match read_full_request_body(
                                &mut tls_stream,
                                content_length,
                                is_chunked,
                                &initial_body,
                                limit,
                                &mut pipelined,
                                body_idle_timeout(security.client_body_timeout_secs),
                            )
                            .await
                            {
                                Ok(b) => b,
                                Err(status) => {
                                    let err: &[u8] = match status {
                                        413 => ERR_MSG_REQUEST_TOO_LARGE,
                                        // B-707: 本文が止まった（ルートの本文の期限）
                                        408 => ERR_MSG_REQUEST_TIMEOUT,
                                        _ => ERR_MSG_BAD_REQUEST,
                                    };
                                    let _ =
                                        timeout(WRITE_TIMEOUT, tls_stream.write_all(err.to_vec()))
                                            .await;
                                    // B-557: アクセスログ・メトリクスにも記録する（Proxy-Wasm のログの段だけ
                                    // 呼んでいた）
                                    log_h1_refusal(
                                        &method_bytes,
                                        &host_bytes,
                                        &path_bytes,
                                        &user_agent,
                                        content_length as u64,
                                        status,
                                        client_ip,
                                    );
                                    // B-504: 本文のエラー（上限の 413・壊れた chunked・本文の読み取りの
                                    // タイムアウトの 408）で終える要求もログの段を呼ぶ（以前は呼ばず、context は
                                    // 次の利用で消すだけだった）。読み捨ての前に呼ぶ（読み捨ては相手が送り終えるまで待つ）
                                    crate::wasm::on_request_complete_async(
                                        &modules_to_apply,
                                        status,
                                    )
                                    .await;
                                    // 未読の本文を残して閉じると RST で応答が届かないことがある（B-102）
                                    return CloseDrain::later(tls_stream, connection_metric);
                                }
                            };
                            use crate::wasm::{request_str, RequestStr};
                            let method_arc = request_str(RequestStr::Method, &method_bytes, "GET");
                            let path_arc = request_str(RequestStr::Path, &path_bytes, "/");
                            let ip_arc =
                                request_str(RequestStr::ClientIp, client_ip.as_bytes(), "");
                            let headers_vec: Vec<(Vec<u8>, Vec<u8>)> = headers_for_proxy
                                .iter()
                                .map(|(k, v)| (k.to_vec(), v.to_vec()))
                                .collect();
                            let meta = crate::wasm::RequestMeta {
                                method: &method_arc,
                                path: &path_arc,
                                headers: &headers_vec,
                                client_ip: &ip_arc,
                            };
                            match crate::wasm::http_executor::apply_wasm_request_body(
                                wasm_engine,
                                &modules_to_apply,
                                body,
                                true,
                                Some(&meta),
                            )
                            .await
                            {
                                crate::wasm::http_executor::WasmBodyOutcome::Continue(b) => {
                                    let mut headers = headers_for_proxy;
                                    set_body_framing_headers(&mut headers, b.len());
                                    (b.to_vec(), b.len(), false, headers)
                                }
                                crate::wasm::http_executor::WasmBodyOutcome::LocalResponse(
                                    mut resp,
                                ) => {
                                    // B-736: モジュールが閉じるよう求めた応答は、応答の後に閉じる（ヘッダの段と同じく
                                    // `client_wants_close` には畳まない）
                                    let wants_close = client_wants_close || resp.close;
                                    let start_instant = crate::logging::request_start_instant();
                                    // F-330: ヘッダの段のローカル応答と同じく、パイプラインで次の要求が届いていれば
                                    // 溜める（F-322）
                                    let (resp_size, written) = write_wasm_local_response_h1(
                                        &mut tls_stream,
                                        &mut resp,
                                        method_bytes.as_ref() == b"HEAD",
                                        ClientConn::new(wants_close, http10),
                                        true,
                                        WRITE_TIMEOUT,
                                    )
                                    .await;
                                    if !written {
                                        // B-504: 応答を書けずに閉じる要求もログの段を呼ぶ
                                        crate::wasm::on_request_complete_async(
                                            &modules_to_apply,
                                            resp.status_code,
                                        )
                                        .await;
                                        return None;
                                    }
                                    log_access(
                                        &method_bytes,
                                        &host_bytes,
                                        &path_bytes,
                                        &user_agent,
                                        content_length as u64,
                                        resp.status_code,
                                        resp_size,
                                        start_instant,
                                        client_ip,
                                        "",
                                    );
                                    crate::wasm::on_request_complete_async(
                                        &modules_to_apply,
                                        resp.status_code,
                                    )
                                    .await;
                                    accumulated.clear();
                                    if wants_close {
                                        // F-322: 溜めた応答を送ってから閉じる
                                        flush_held_before_close(&mut tls_stream).await;
                                        // 後ろに次の要求が届いていれば、送られてくるその本文を読み捨ててから閉じる
                                        // （本文は読み終えている。B-626 の見直し）。集約（F-303）で閉じる接続（印）も
                                        // （B-626 の見直し 4）。モジュールが閉じるよう求めた応答（B-736。クライアントは閉じると
                                        // 言っていない）はいつも（まだ読んでいない次の要求が受信の列に残り得る）
                                        if tls_stream.take_body_drain()
                                            | !pipelined.is_empty()
                                            | !client_wants_close
                                        {
                                            return CloseDrain::later(
                                                tls_stream,
                                                connection_metric,
                                            );
                                        }
                                        return None;
                                    }
                                    if !pipelined.is_empty() {
                                        pipelined_ready = hand_back_pipelined(
                                            &mut accumulated,
                                            &pipelined,
                                            &mut pipelining_seen,
                                        );
                                    }
                                    continue;
                                }
                            }
                        }
                        _ => (initial_body, content_length, is_chunked, headers_for_proxy),
                    }
                };

                // 処理時間計測開始（アクセスログ・メトリクスが無効なら時刻を読まない）
                let start_instant = crate::logging::request_start_instant();

                // バッファクリア（次のリクエストに備える）
                accumulated.clear();

                // WebSocket Upgrade の場合は専用ハンドラーを使用
                if is_websocket {
                    // F-322: 前のパイプラインの要求の溜めた応答を、トンネル（ソケットを直接使う）より先に送る
                    if tls_stream.has_held() {
                        match timeout(WRITE_TIMEOUT, tls_stream.flush_held()).await {
                            Ok(Ok(())) => {}
                            _ => {
                                // B-504: ヘッダの段を呼んだ要求は、閉じるときもログの段を呼ぶ
                                #[cfg(feature = "wasm")]
                                crate::wasm::on_request_complete_async(&modules_to_apply, 0).await;
                                return None;
                            }
                        }
                    }
                    // WebSocket はプロキシバックエンドでのみ（上で Proxy 以外は外した）
                    if let Backend::Proxy(upstream_group, security, _, _, _, _) = backend {
                        debug!(
                            "WebSocket upgrade request detected for path: {}",
                            std::str::from_utf8(&path_bytes).unwrap_or("-")
                        );

                        // UpstreamGroup からサーバーを選択。B-485: Consistent Hash の `header:`・`cookie:` キーも
                        // HTTP の要求と同じに見る（以前は送信元の IP だけで選び、同じセッションの HTTP の要求と別の上流へ行った）
                        let server = match upstream_group.select_with_header_fn(client_ip, |name| {
                            headers_for_proxy
                                .iter()
                                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                                .map(|(_, v)| v.as_ref())
                        }) {
                            Some(s) => s,
                            None => {
                                crate::metrics::record_upstream_connect_error(
                                    crate::metrics::UpstreamConnectError::NoHealthy,
                                );
                                crate::logging::log_throttled!(
                                    error,
                                    "No healthy upstream servers for WebSocket"
                                );
                                let err_buf = ERR_MSG_BAD_GATEWAY.to_vec();
                                let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                                // B-579: アクセスログ・メトリクスにも記録する（Proxy-Wasm のログの段だけ呼んでいた）
                                log_h1_refusal(
                                    &method_bytes,
                                    &host_bytes,
                                    &path_bytes,
                                    &user_agent,
                                    content_length as u64,
                                    502,
                                    client_ip,
                                );
                                // B-504: 502 で終える要求もログの段を呼ぶ（上流を選んだ後の 502・504 と同じ）
                                #[cfg(feature = "wasm")]
                                crate::wasm::on_request_complete_async(&modules_to_apply, 502)
                                    .await;
                                // B-686: veil から閉じる（[`refusal_close`]。蓄積はもう空にした）
                                return refusal_close(
                                    tls_stream,
                                    connection_metric,
                                    &headers_for_proxy,
                                    0,
                                    http10,
                                );
                            }
                        };

                        server.acquire();

                        // WebSocket プロキシ処理（双方向転送）
                        let ws_result = handle_websocket_proxy(
                            tls_stream,
                            &server.target,
                            upstream_group.tls_profile(),
                            security,
                            &method_bytes,
                            &path_bytes,
                            prefix,
                            &headers_for_proxy,
                            &initial_body,
                            content_length,
                            client_ip,
                            &host_bytes,
                        )
                        .await;

                        server.release();

                        if let Some((status, resp_size)) = ws_result {
                            log_access(
                                &method_bytes,
                                &host_bytes,
                                &path_bytes,
                                &user_agent,
                                content_length as u64,
                                status,
                                resp_size,
                                start_instant,
                                client_ip,
                                "",
                            );
                        }
                        // WASMライフサイクルコールバック: リクエスト完了（B-504: 応答を書けなかった要求も）
                        #[cfg(feature = "wasm")]
                        crate::wasm::on_tunnel_complete_async(
                            &modules_to_apply,
                            ws_result.map_or(0, |(s, _)| s),
                        )
                        .await;
                        // WebSocket 接続終了後は HTTP 接続も終了
                        return None;
                    }
                }

                // F-261: ハンドラがアップグレードを返してよい要求か（`Connection: upgrade` の要求だけ
                // ヘッダを見る。それ以外の要求は bool の代入だけ）
                #[cfg(feature = "handler")]
                {
                    api_cache.upgrade_allowed = is_upgrade_connection
                        && !http10
                        && !is_chunked
                        && content_length == 0
                        && headers_for_proxy
                            .iter()
                            .any(|(n, _)| n.eq_ignore_ascii_case(b"upgrade"));
                }

                // Backend処理
                let result = handle_backend(
                    tls_stream,
                    backend,
                    route_compression,
                    &method_bytes,
                    &path_bytes,
                    prefix,
                    content_length,
                    is_chunked,
                    headers_for_proxy,
                    &initial_body,
                    ClientConn::new(client_wants_close, http10),
                    #[cfg(feature = "handler")]
                    &mut api_cache,
                    {
                        #[cfg(feature = "wasm")]
                        {
                            modules_to_apply.clone()
                        }
                        #[cfg(not(feature = "wasm"))]
                        {
                            no_wasm_modules()
                        }
                    },
                    client_ip,
                    &mut pipelined,
                )
                .await;

                match result {
                    Some((stream_back, status, resp_size, should_close)) => {
                        log_access(
                            &method_bytes,
                            &host_bytes,
                            &path_bytes,
                            &user_agent,
                            content_length as u64,
                            status,
                            resp_size,
                            start_instant,
                            client_ip,
                            "",
                        );

                        // WASMライフサイクルコールバック: リクエスト完了。
                        // B-746: 応答ヘッダの段のフィルタが `connection: close` を書いた応答は、応答の後に閉じる
                        // （モジュールの無いルートは今までと同じ分岐 1 つ）
                        #[cfg(feature = "wasm")]
                        let should_close = if modules_to_apply.is_empty() {
                            should_close
                        } else {
                            crate::wasm::on_request_complete_async(&modules_to_apply, status).await;
                            should_close || modules_to_apply.close_requested()
                        };

                        tls_stream = stream_back;

                        // F-261: ハンドラが 101 を書いた。接続（と先読みの残り）をハンドラの関数へ渡し、
                        // 終わったら閉じる（この接続のタスクのまま待つので同時接続数に数え続ける）
                        #[cfg(feature = "handler")]
                        if status == 101 {
                            if let Some(on_upgrade) = api_cache.pending_upgrade.take() {
                                crate::api::upgrade::run(
                                    on_upgrade,
                                    tls_stream,
                                    pipelined,
                                    client_ip,
                                    &mut api_cache,
                                )
                                .await;
                                return None;
                            }
                        }

                        // Connection: close が要求された場合、またはエラー時は接続を閉じる
                        if should_close {
                            // F-322: 溜めた応答を送ってから閉じる
                            flush_held_before_close(&mut tls_stream).await;
                            // B-600: 本文の残りを読まずに応えた（`defer_body_drain`）。記録の後で、送られてくる本文を
                            // 読み捨ててから閉じる（未読のまま閉じると RST で応答が消える。B-102）。後ろに次の要求
                            // （パイプライン）が届いているときも（その本文がまだ送られてくる。本文の無い要求への 502・
                            // 区切りの無い上流の応答の後に閉じる場合など。Proxy-Wasm のローカル応答の閉じる経路と同じ。
                            // B-626 の見直し）。veil から閉じるとき（クライアントは閉じると言っていない: 502・504・408・
                            // 接続の終わりで区切る応答・切れた応答・キープアライブの上限）は、印も後ろの要求も無くても
                            // （B-626 の見直し 3）: 読んだ分だけで決めると、上流を待つ間にクライアントが書いた次の要求
                            // （まだ読んでいない）が受信の列に残り、閉じると RST で応答が消えた。費用は veil から閉じる
                            // 接続ごとに `shutdown(2)` 1 回と読み取り（クライアントの EOF まで。無通信 200ms・全体 2 秒が
                            // 上限）で、その間 fd を持つ。クライアントが閉じると言った要求（`Connection: close`・
                            // keep-alive の無い HTTP/1.0）は、印か後ろの要求があるときだけ。集約（F-303）で閉じる接続は
                            // `client_wants_close` に畳むが、veil から閉じるので印が付いている（[`take_shed_close`]。
                            // B-626 の見直し 4）。閉じる経路だけ（短絡しない `|` で印も取る）
                            if tls_stream.take_body_drain()
                                | !pipelined.is_empty()
                                | !client_wants_close
                            {
                                return CloseDrain::later(tls_stream, connection_metric);
                            }
                            return None;
                        }
                        // B-129: 届いている次の要求（パイプライン）を蓄積に戻す
                        if !pipelined.is_empty() {
                            pipelined_ready = hand_back_pipelined(
                                &mut accumulated,
                                &pipelined,
                                &mut pipelining_seen,
                            );
                        }
                        // Keep-Alive: ループを継続して次のリクエストを待機
                    }
                    None => {
                        // B-504: 応答を書けずに閉じる要求もログの段を呼ぶ（Envoy と同じ）
                        #[cfg(feature = "wasm")]
                        crate::wasm::on_request_complete_async(&modules_to_apply, 0).await;
                        return None;
                    }
                }
            }
            RequestHeadParse::Partial => {
                // データ不足、次の読み込みを待つ
                continue;
            }
            RequestHeadParse::Invalid => {
                let err_buf = ERR_MSG_BAD_REQUEST.to_vec();
                let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                // B-579: アクセスログ・メトリクスに記録する（解析できなかったので、method と要求先は要求行の最初の 2 語。
                // `Invalid` は蓄積を変えない）
                let (method, target) = request_line_method_target(&accumulated);
                log_h1_refusal(method, b"", target, b"", 0, 400, client_ip);
                // B-592: 解析できなかった要求は本文の有無が分からない。読み捨ててから閉じる（RST で 400 が消えない）
                return CloseDrain::later(tls_stream, connection_metric);
            }
        }
    }
}

/// トンネルにするつもりで本文の後ろを切り分けていない要求（`body` は届いている分の全部）を、普通の要求として続けるために
/// 切り分ける（B-746）。`body` に本文だけを残し、後ろ（次の要求）を返す。chunked の形が壊れていれば `None`（400 にする）。
/// 本文がまだ届き切っていなければ後ろは無い
#[cfg(feature = "wasm")]
fn split_after_body(
    body: &mut Vec<u8>,
    content_length: usize,
    is_chunked: bool,
) -> Option<BytesMut> {
    let end = if is_chunked {
        match ChunkedDecoder::new_request(0).feed_counted(body) {
            (ChunkedFeedResult::Complete, k) => k,
            (ChunkedFeedResult::Invalid, _) => return None,
            _ => body.len(),
        }
    } else {
        content_length.min(body.len())
    };
    let rest = BytesMut::from(&body[end..]);
    body.truncate(end);
    Some(rest)
}

/// トンネルにするつもりだった要求（WebSocket）の要求ヘッダの段の結果を見て、フィルタが `upgrade` を消していれば真を返す
/// （B-746）。本文の後ろに届いていた次の要求は `pipelined` へ切り分ける（上流へそのまま渡すと、経路と検査を通していない
/// 次の要求になる）。
///
/// chunked の形が壊れていれば、結果を閉じる求めの付いた 400 のローカル応答に替えて偽を返す（呼び出し元はローカル応答の枝で
/// 書いて閉じる。呼び出し元の `handle_requests` に 400 を書く `.await` を足さないため。足すと、Wasm の無いルートの経路の
/// コード生成とフューチャの大きさまで変わる）
#[cfg(feature = "wasm")]
#[cold]
#[inline(never)]
fn cancel_upgrade(
    result: &mut crate::wasm::FilterResult,
    body: &mut Vec<u8>,
    content_length: usize,
    is_chunked: bool,
    pipelined: &mut BytesMut,
) -> bool {
    let crate::wasm::FilterResult::Continue { headers, .. } = result else {
        return false;
    };
    if headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case(b"upgrade"))
    {
        return false;
    }
    match split_after_body(body, content_length, is_chunked) {
        Some(rest) => {
            *pipelined = rest;
            true
        }
        None => {
            *result = crate::wasm::FilterResult::LocalResponse(crate::wasm::LocalResponse {
                status_code: 400,
                headers: Vec::new(),
                body: Vec::new(),
                close: true,
            });
            false
        }
    }
}

#[cfg(all(test, feature = "wasm"))]
mod split_after_body_tests {
    use super::split_after_body;

    /// B-746: 本文だけを残して後ろを返す。本文が届き切っていなければ後ろは無く、壊れた chunked は `None`
    #[test]
    fn splits_the_next_request_off() {
        for (body, len, chunked, want) in [
            (&b"GET /"[..], 0, false, Some((&b""[..], &b"GET /"[..]))),
            (b"abcGET /", 3, false, Some((b"abc", b"GET /"))),
            (b"ab", 3, false, Some((b"ab", b""))),
            (
                b"1\r\na\r\n0\r\n\r\nGET /",
                0,
                true,
                Some((b"1\r\na\r\n0\r\n\r\n", b"GET /")),
            ),
            (b"3\r\na", 0, true, Some((b"3\r\na", b""))),
            (b"zz\r\n", 0, true, None),
        ] {
            let mut b = body.to_vec();
            let rest = split_after_body(&mut b, len, chunked);
            assert_eq!(
                rest.as_ref().map(|r| (&b[..], &r[..])),
                want,
                "{:?}",
                String::from_utf8_lossy(body)
            );
        }
    }
}

/// 本文の無い要求の後ろに次の要求が届いている（クライアントは要求をパイプラインで送っている。B-500）。後ろが CR・LF
/// だけなら数えない（[`carries_a_request`]。B-626 の見直し 4）。後ろが空の要求（1 つずつ送る接続）は今までどおり長さの
/// 比較 1 つで決まる。
///
/// 最初のバイトで決まる場合（空・CR と LF 以外）は呼ばず、最初のバイトが CR か LF のときだけ [`carries_a_request`] を
/// 呼ぶ（要求行は CR・LF で始まらない）。`!rest.is_empty() && carries_a_request(rest)` と書くと、呼ばれない後ろが空の
/// 要求でも、io_uring の dist（fat LTO）で `handle_requests` の `poll` が要求あたり 7 命令増えた（呼び出しを足したことで
/// レジスタの割り当てが変わり、`mov` が 8 つ増えた。`#[cold]` を付けても変わらず、展開しても 5〜9 命令増えた。B-602 の票の
/// 「5 回目の木の計測」）
#[inline]
fn is_pipelining(content_length: usize, is_chunked: bool, rest: &[u8]) -> bool {
    content_length == 0
        && !is_chunked
        && match rest.first() {
            None => false,
            Some(b'\r' | b'\n') => carries_a_request(rest),
            Some(_) => true,
        }
}

/// 要求の後ろに届いたバイトが次の要求を含むか（CR・LF 以外のバイトがある。要求行は CR・LF で始まらないので、次の要求
/// なら最初のバイトで決まる）。本文の後ろや要求の間の余分な CRLF（RFC 9112 §2.2 で受け入れる）だけなら `false`
/// （B-626 の見直し 3・4: 数えると集約〈F-303〉でその接続を二度と動かさない）。後ろにバイトがあるときだけ呼ぶ（要求の
/// 処理のループの `poll` に展開させない。[`is_pipelining`] は最初のバイトが CR か LF のときだけ呼ぶ）
#[inline(never)]
fn carries_a_request(rest: &[u8]) -> bool {
    rest.iter().any(|&b| b != b'\r' && b != b'\n')
}

/// B-598: `Transfer-Encoding` の付いた HTTP/1.0 の要求の後は閉じる。クライアントは続ける接続のつもりでいるので、閉じるのは
/// veil（[`take_shed_close`] と同じく、閉じる経路が読み捨てる印を付ける）。常に `true`
#[cold]
#[inline(never)]
fn close_after_coded_request(stream: &mut ServerTls) -> bool {
    stream.defer_body_drain();
    true
}

/// 接続の集約（F-303）で、この要求の応答の後に閉じるか。閉じてよい要求（`may`。[`may_shed`]）で、閉じる割り当てを
/// 1 つ取れたら（`take`。`active_workers::take_shed`）`true`。
///
/// B-626 の見直し 4: 閉じるのはクライアントでなく veil なので、接続に読み捨ての印（`defer_body_drain`）を付けて、閉じる
/// 経路が送信側を閉じてから読み捨てるようにする（[`CloseDrain`]）。以前は `client_wants_close` に畳むだけで、閉じる経路は
/// クライアントが閉じると言った要求として読み捨てずに閉じた。veil がまだ読んでいない次の要求（最初の読み取りに要求が
/// 1 つだけ届き、次の要求は上流を待つ間に書かれた）が受信の列に残り、RST で答えた応答が消えた。閉じる値は今までどおり
/// 下へ渡す（応答に `Connection: close` が付く）。印を付けるのは割り当てを取れた要求だけ（まれ。閉じない要求には何も
/// 足さない）
#[inline(always)]
fn take_shed_close(stream: &mut ServerTls, may: bool, take: impl FnOnce() -> bool) -> bool {
    may && take() && mark_shed_close(stream)
}

/// [`take_shed_close`] の印を付ける（割り当てを取れたときだけ通る）
#[cold]
#[inline(never)]
fn mark_shed_close(stream: &mut ServerTls) -> bool {
    stream.defer_body_drain();
    true
}

/// 接続の集約（F-303）のために、この要求の応答の後で閉じてよいか（`take_shed` を呼ぶ前の条件）。本文の無い要求で、
/// 後ろに何も届いておらず、アップグレードでもなく、要求をパイプラインで送ってくる接続でもないときだけ（B-500）
#[inline]
fn may_shed(
    content_length: usize,
    is_chunked: bool,
    is_upgrade: bool,
    pipelining_seen: bool,
    rest: &[u8],
) -> bool {
    content_length == 0 && !is_chunked && !is_upgrade && !pipelining_seen && rest.is_empty()
}

#[cfg(test)]
mod shed_tests {
    use super::{hand_back_pipelined, is_pipelining, may_shed};

    /// B-500: 一度でもパイプラインで送ってきた接続は、蓄積が空のときも集約のために閉じない
    #[test]
    fn pipelining_connection_is_never_shed() {
        let mut seen = false;
        // 1 本ずつ送る接続は、本文の無い要求の後ろが空なら閉じてよい
        seen |= is_pipelining(0, false, b"");
        assert!(may_shed(0, false, false, seen, b""));
        // 本文の続きが後ろにあるだけ（本文のある要求）はパイプラインではない
        assert!(!is_pipelining(5, false, b"hello"));
        assert!(!is_pipelining(0, true, b"5\r\nhello\r\n0\r\n\r\n"));
        // 本文の無い要求の後ろに次の要求が届いていた
        seen |= is_pipelining(0, false, b"GET / HTTP/1.1\r\n");
        assert!(seen);
        assert!(!may_shed(0, false, false, seen, b"GET / HTTP/1.1\r\n"));
        // 後で蓄積が空になっても閉じない（クライアントは次の要求を送っている途中にある）
        assert!(!may_shed(0, false, false, seen, b""));
        // 本文のある要求・アップグレードは今までどおり閉じない
        assert!(!may_shed(3, false, false, false, b""));
        assert!(!may_shed(0, true, false, false, b""));
        assert!(!may_shed(0, false, true, false, b""));
    }

    /// B-626 の見直し: 本文のある要求の後ろから戻した次の要求も、パイプラインで送ってくる接続として数える（以前は本文の
    /// 無い要求の後ろだけを数え、戻した要求に答えた後、集約〈F-303〉でその次の要求の途中に閉じ得た）
    #[test]
    fn request_handed_back_after_a_body_counts_as_pipelining() {
        let mut accumulated = bytes::BytesMut::new();
        let mut seen = false;
        // 戻すのは見出しの途中まで（まだ読みにいく）
        assert!(!hand_back_pipelined(
            &mut accumulated,
            b"GET / HTTP/1.1\r\nHost: a\r\n",
            &mut seen
        ));
        assert!(seen);
        // 戻した要求（本文無し）に答えた後、後ろが空でも閉じない
        assert!(!may_shed(0, false, false, seen, b""));
        // 丸ごと届いていれば読まずに解析する
        let mut accumulated = bytes::BytesMut::new();
        let mut seen = false;
        assert!(hand_back_pipelined(
            &mut accumulated,
            b"GET / HTTP/1.1\r\nHost: a\r\n\r\n",
            &mut seen
        ));
        assert!(seen);
        assert_eq!(&accumulated[..], b"GET / HTTP/1.1\r\nHost: a\r\n\r\n");
    }

    /// B-626 の見直し 3: 本文の後ろの余分な CRLF（RFC 9112 §2.2）だけを戻した接続は、パイプラインで送ってくる接続として
    /// 数えない（数えると集約〈F-303〉で二度と動かさない）。CR・LF の後ろに次の要求が続けば数える
    #[test]
    fn stray_crlf_after_a_body_is_not_pipelining() {
        for stray in [&b"\r\n"[..], b"\n", b"\r\n\r\n"] {
            let mut accumulated = bytes::BytesMut::new();
            let mut seen = false;
            hand_back_pipelined(&mut accumulated, stray, &mut seen);
            assert!(!seen, "{stray:?}");
            assert!(may_shed(0, false, false, seen, b""), "{stray:?}");
        }
        let mut accumulated = bytes::BytesMut::new();
        let mut seen = false;
        hand_back_pipelined(&mut accumulated, b"\r\nGET / HTTP/1.1\r\n", &mut seen);
        assert!(seen);
        // 一度数えた接続は、後で CRLF だけを戻しても数えたまま
        hand_back_pipelined(&mut accumulated, b"\r\n", &mut seen);
        assert!(seen);
    }

    /// B-626 の見直し 4: 本文の無い要求の後ろに CR・LF だけが届いた接続も、パイプラインで送ってくる接続として数えない
    /// （[`hand_back_pipelined`] と同じ判定）。CR・LF の後ろに次の要求が続けば数える。後ろが空なら数えない
    #[test]
    fn stray_crlf_after_a_bodyless_request_is_not_pipelining() {
        for stray in [&b"\r\n"[..], b"\n", b"\r\n\r\n"] {
            assert!(!is_pipelining(0, false, stray), "{stray:?}");
        }
        assert!(!is_pipelining(0, false, b""));
        for next in [
            &b"\r\nGET"[..],
            b"\nGET / HTTP/1.1\r\n",
            b"GET / HTTP/1.1\r\n",
        ] {
            assert!(is_pipelining(0, false, next), "{next:?}");
        }
        // 本文のある要求の後ろは今までどおり数えない（本文の続き）
        assert!(!is_pipelining(5, false, b"\r\nGET"));
        assert!(!is_pipelining(0, true, b"\r\nGET"));
    }
}

/// 読み取ったヘッダ部（[`parse_request_head`] の結果）。
struct RequestHead {
    /// ヘッダ部全体（各フィールドはここを指す `Bytes`）
    header_bytes: Bytes,
    headers: Vec<(Bytes, Bytes)>,
    method_range: Option<(usize, usize)>,
    host_range: Option<(usize, usize)>,
    path_range: Option<(usize, usize)>,
    user_agent_range: Option<(usize, usize)>,
    http10: bool,
}

enum RequestHeadParse {
    Complete(RequestHead),
    /// ヘッダが `MAX_HEADER_SIZE` を超えた、またはフィールドが `MAX_HEADER_COUNT` 個を超えた（B-482。以前は 400）
    TooLarge,
    /// まだ揃っていない
    Partial,
    Invalid,
}

/// メトリクス・管理 API の応答（経路の解決の前に返す。接続は閉じる）。設定の Guard を書き込みの `.await` へ
/// 持ち越さないために、応答を作るところ（[`h1_management_response`]）と書くところを分ける（B-501）
struct H1EarlyResponse {
    response: Vec<u8>,
    status: u16,
    /// アクセスログに応答の大きさを書くか（メトリクスの 403 は 0 を書く）
    log_size: bool,
    /// 書き込みが成功したときだけアクセスログを書く（メトリクスの応答）
    log_only_on_success: bool,
    start: Instant,
}

/// メトリクスのエンドポイント・管理 API（キャッシュの PURGE・`/__admin/*`）の要求なら、その応答を作る（同期。
/// `config` は要求の入口で 1 回だけ読んだもの）
fn h1_management_response(
    config: &crate::config::RuntimeConfig,
    method_bytes: &[u8],
    path_bytes: &[u8],
    client_ip: &str,
    headers_for_proxy: &[(Bytes, Bytes)],
) -> Option<H1EarlyResponse> {
    // メトリクスエンドポイントの処理（設定可能なパス）
    // Prometheusスクレイピング用の特別なパス
    let prom_config = &config.prometheus_config;
    if prom_config.enabled && path_bytes == prom_config.path.as_bytes() && method_bytes == b"GET" {
        let start = Instant::now();
        // IPアドレス制限チェック
        if !prom_config.is_ip_allowed(client_ip) {
            return Some(H1EarlyResponse {
                response: ERR_MSG_FORBIDDEN.to_vec(),
                status: 403,
                log_size: false,
                log_only_on_success: false,
                start,
            });
        }
        return Some(H1EarlyResponse {
            response: build_metrics_response(),
            status: 200,
            log_size: true,
            log_only_on_success: true,
            start,
        });
    }

    // 管理 API（F-20: キャッシュの purge、F-21: /config・/stats・/vds・/reload・/tls/reload）。IP の許可・認証・
    // エンドポイントの規則と応答の本文は、HTTP/2・HTTP/3 と同じ `admin_response`。既知のエンドポイントでなければ
    // 普通のルートへ進む
    #[cfg(feature = "admin")]
    if is_admin_request(&config.admin_config, method_bytes, path_bytes) {
        let start = Instant::now();
        let auth = headers_for_proxy.iter().find_map(|(name, value)| {
            if name.eq_ignore_ascii_case(b"authorization") {
                std::str::from_utf8(value).ok()
            } else {
                None
            }
        });
        if let Some((status, json, body)) =
            admin_response(config, method_bytes, path_bytes, client_ip, auth)
        {
            return Some(H1EarlyResponse {
                response: admin_h1_response(status, json, &body),
                // B-521: アクセスログ・メトリクスには返した状態をそのまま書く（以前は 200・401・403 以外を 400 にしていた）
                status,
                log_size: true,
                log_only_on_success: false,
                start,
            });
        }
    }
    #[cfg(not(feature = "admin"))]
    let _ = headers_for_proxy;
    None
}

/// 蓄積の先頭のヘッダ部を読み、揃っていれば切り出す。
///
/// 同期の関数に分けているのは、作業用の配列（2.5KB）を接続ごとのフューチャの状態へ載せないため。`handle_requests`
/// の中に置くと `await` をまたぐ扱いになり、要求ごとに冷たいメモリへ書くことになる（ここならスタックで済む）。
#[inline]
fn parse_request_head(accumulated: &mut BytesMut) -> RequestHeadParse {
    // 格納先は要求ごとに初期化しない（埋まった分だけ `req.headers` に見える）
    let mut headers_storage =
        [const { std::mem::MaybeUninit::<httparse::Header>::uninit() }; MAX_HEADER_COUNT];
    let mut req = Request::new(&mut []);

    let header_len = match req.parse_with_uninit_headers(accumulated, &mut headers_storage) {
        Ok(Status::Complete(header_len)) => header_len,
        Ok(Status::Partial) => return RequestHeadParse::Partial,
        // B-482: フィールドの数の上限（HTTP/2・HTTP/3 と同じ 431）
        Err(httparse::Error::TooManyHeaders) => return RequestHeadParse::TooLarge,
        Err(_) => return RequestHeadParse::Invalid,
    };
    if header_len > MAX_HEADER_SIZE {
        return RequestHeadParse::TooLarge;
    }

    // 各フィールドの (offset, len) を req の借用中（accumulated への参照が
    // 生きている間）に確定する。以後は accumulated を可変利用するため、
    // ここでオフセットをすべて集め終えたら直ちに req をドロップする。
    let method_range = req.method.map(|m| slice_range(accumulated, m.as_bytes()));
    let host_range = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("host"))
        .map(|h| slice_range(accumulated, h.value));
    let path_range = req.path.map(|p| slice_range(accumulated, p.as_bytes()));
    // アクセスログにしか使わない（出力先が無ければ探さない。切り出しの参照カウントの増減も省ける）
    let user_agent_range = crate::logging::access_outputs_active()
        .then(|| {
            req.headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("user-agent"))
                .map(|h| slice_range(accumulated, h.value))
        })
        .flatten();
    // F-261・B-307: HTTP/1.0 の要求はアップグレードできない
    let http10 = req.version == Some(0);
    // ヘッダの位置はスタックの配列に控える（要求ごとに Vec を確保しない。F-202）。
    // httparse の格納先と同じ MAX_HEADER_COUNT（64）個が上限。ヘッダ部は上の検査で MAX_HEADER_SIZE（8KB）以下なので
    // 位置は u16 に収まる。
    let mut header_ranges = [[0u16; 4]; MAX_HEADER_COUNT];
    let mut header_count = 0;
    for h in req.headers.iter().filter(|h| !h.name.is_empty()) {
        let (no, nl) = slice_range(accumulated, h.name.as_bytes());
        let (vo, vl) = slice_range(accumulated, h.value);
        header_ranges[header_count] = [no as u16, nl as u16, vo as u16, vl as u16];
        header_count += 1;
    }

    // req（accumulated への借用）はここで使い終わる（以後 accumulated を可変で使う）。

    // ヘッダー領域を Bytes として切り出す（参照カウント共有・memcpy なし）。
    // split_to 後は accumulated にボディの続きだけが残り、読み込みバッファとして
    // 再利用できる。
    let header_bytes: Bytes = accumulated.split_to(header_len).freeze();

    // ヘッダー一覧を Bytes ペアとして構築（`Bytes::slice` は参照カウント +1 の
    // みでコピーを伴わない）。
    let headers: Vec<(Bytes, Bytes)> = header_ranges[..header_count]
        .iter()
        .map(|&[no, nl, vo, vl]| {
            let (no, nl, vo, vl) = (no as usize, nl as usize, vo as usize, vl as usize);
            (
                header_bytes.slice(no..no + nl),
                header_bytes.slice(vo..vo + vl),
            )
        })
        .collect();

    RequestHeadParse::Complete(RequestHead {
        header_bytes,
        headers,
        method_range,
        host_range,
        path_range,
        user_agent_range,
        http10,
    })
}

// Backend処理
// ====================

/// 本文を読み続けるループ（[`drain_request_body`] の 2 つと、上流の応答の本文を溜める `buffer_response_body_with_spillover`）が
/// 実行器へ譲るまでに続けて読む回数（B-612）
pub(super) const DRAIN_YIELD_READS: u32 = 16;

/// 本文を読み続けるループを書く（B-612）。`drain_loop!(stream, 条件, { 読み取り 1 回 })` は `while 条件 { .. }`、条件が
/// `true`（終わりは本文の中の `return`）なら `loop { .. }`。
///
/// 読み取りが実行器を通らずに終わり得る接続（ユーザー空間の TLS。`AsyncReadRent::reads_may_complete_inline`）は、受信の列に
/// データがある間 `read` が待たずに返るので、veil の復号より速く送り続ける相手の本文（読み捨ては上限 `MAX_BODY_SIZE`、溜める
/// のはバッファの上限）を読む間、譲らなければ同じワーカーのほかの接続が止まる。その接続でだけ、読み取りの前に数えて
/// [`DRAIN_YIELD_READS`] 回ごとに 1 回譲る（`yield_now` は届いた I/O とタイマーを取り込んでから譲る。B-610）。待った読み取りの
/// 後でも数える（どれが待ったかを見ない。16 回に 1 回の譲りは読み取りの費用に比べて小さい）。reactor のユーザー空間の TLS は
/// 生の `read(2)` ごとに協調の予算も数え、使い切ると `Pending` を返す（B-816）。ここの譲りは、`read(2)` を呼ばずに復号済みの
/// 平文を返す読み取りと io_uring の分として残る。
///
/// 平文・kTLS の接続の読み取りは実行器を通る（io_uring は読み取りごとに完了を待ち、reactor は協調的な予算〈B-332〉で、システム
/// コール無しに譲る）ので、譲っても公平さは増えず、reactor では 16 回ごとに poller のシステムコールが 1 回増えるだけ。そこで
/// どちらの接続かを本文ごとに 1 回だけ見て、数えて譲るループと、元のループ（数えない・分岐の無い）を書き分ける（本文は 2 回
/// 展開される）。`TcpStream` は `false` に畳まれ、数えて譲るループは読み取りの経路から消える。
///
/// 関数でなくマクロにして、その場に展開する: 譲らない読み取りの費用を、数の足しと比べ 1 つ（分岐）だけにする。async fn
/// にすると、呼ぶ場所が 2 つ以上あるときフューチャの `poll` がインライン展開されず（`#[inline]` は生成される `poll` に
/// 届かない）、読み取りごとに呼び出しと状態の分岐で 31〜34 命令掛かった（展開すると数の読み・足し・書き・比べ・分岐の 5 命令。dist）
macro_rules! drain_loop {
    ($stream:expr, true, $body:block) => {
        if $crate::runtime::io::AsyncReadRent::reads_may_complete_inline(&*$stream) {
            let mut reads = 0u32;
            loop {
                reads += 1;
                if reads == $crate::proxy::h1::DRAIN_YIELD_READS {
                    reads = 0;
                    $crate::runtime::yield_now().await;
                }
                $body
            }
        } else {
            loop $body
        }
    };
    ($stream:expr, $cond:expr, $body:block) => {
        if $crate::runtime::io::AsyncReadRent::reads_may_complete_inline(&*$stream) {
            let mut reads = 0u32;
            while $cond {
                reads += 1;
                if reads == $crate::proxy::h1::DRAIN_YIELD_READS {
                    reads = 0;
                    $crate::runtime::yield_now().await;
                }
                $body
            }
        } else {
            while $cond $body
        }
    };
}
pub(super) use drain_loop;

// 統一された Backend 処理（型エイリアスを使用）
/// ローカル応答系バックエンド（File/Memory/Redirect 等）向けに、消費されない
/// リクエストボディをソケットから読み捨てる。
///
/// これらのバックエンドはリクエストボディを読まずにレスポンスを返す。keep-alive 接続で
/// ボディを読み捨てずに次のリクエストへ進むと、ソケットに残ったボディ（Content-Length
/// 本文や chunked の `5\r\nhello\r\n0\r\n\r\n` 等）が次のリクエストとして解釈され、
/// `400 Bad Request` を引き起こす（負荷時に顕在化する keep-alive desync の原因）。
///
/// `initial_body` は既にヘッダ読み取り時にソケットから消費済みの先頭バイト。残りを
/// ソケットから読み切る。完全にドレインできた場合のみ [`BodyDrain::Done`] を返す（接続再利用が安全）。
/// ドレインに失敗した場合はそれ以外（呼び出し側は接続を閉じる）。
///
/// 本文の終わりより後ろまで読んだ分（同じセグメントで届いた次の要求＝パイプライン）は `overflow` の後ろに
/// 足す（B-186。以前は捨てていたので、接続を続けると次の要求が消えた）。
///
/// `idle` は読み取りの待ちごとの期限（届けば数え直す）。応える前の読み捨て（[`handle_backend`]）はルートの
/// `client_body_timeout_secs`（`transfer::body_idle_timeout`）で、止まった本文は [`BodyDrain::Stalled`]（408）。
/// 応えた後の読み捨て（Proxy-Wasm のローカル応答の後）は `READ_TIMEOUT`（B-707 の見直し）。
///
/// `chunked_limit` は chunked の本文の累積の上限（ルートの `max_chunked_body_size`。超えたら [`BodyDrain::TooLarge`]。
/// B-709: 以前は `MAX_BODY_SIZE` の固定で、ルートの上限を上げてもローカル応答のルートは 10 MiB で 413 にした）。
/// Content-Length の本文は長さの分だけ読む（長さはルートの `max_request_body_size` の検査を通っている）
pub(super) async fn drain_request_body(
    stream: &mut ServerTls,
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
    overflow: &mut BytesMut,
    idle: Duration,
    chunked_limit: usize,
) -> BodyDrain {
    if is_chunked {
        // DoS 対策の上限（溜めずに読み捨てるが、終わらない本文を読み続けない）
        let mut decoder = ChunkedDecoder::new_request(chunked_limit as u64);
        match decoder.feed(initial_body) {
            ChunkedFeedResult::Complete => return BodyDrain::Done,
            ChunkedFeedResult::SizeLimitExceeded => return BodyDrain::TooLarge,
            ChunkedFeedResult::Invalid => return BodyDrain::Failed,
            ChunkedFeedResult::Continue => {}
        }
        drain_loop!(stream, true, {
            let buf = buf_get();
            match timeout(idle, stream.read(buf)).await {
                Ok((Ok(0), b)) => {
                    buf_put(b);
                    return BodyDrain::Failed;
                } // EOF: 不完全
                Ok((Ok(n), mut b)) => {
                    b.set_valid_len(n);
                    let data = b.as_valid_slice();
                    let (res, used) = decoder.feed_counted(data);
                    if matches!(res, ChunkedFeedResult::Complete) {
                        overflow.extend_from_slice(&data[used..]);
                    }
                    buf_put(b);
                    match res {
                        ChunkedFeedResult::Complete => return BodyDrain::Done,
                        ChunkedFeedResult::SizeLimitExceeded => return BodyDrain::TooLarge,
                        ChunkedFeedResult::Invalid => return BodyDrain::Failed,
                        ChunkedFeedResult::Continue => {}
                    }
                }
                Ok((Err(_), _)) => return BodyDrain::Failed, // 読み取りエラー
                Err(_) => return BodyDrain::Stalled,         // 本文が止まった（期限切れ）
            }
        })
    } else {
        let mut remaining = content_length.saturating_sub(initial_body.len());
        drain_loop!(stream, remaining > 0, {
            let buf = buf_get();
            match timeout(idle, stream.read(buf)).await {
                Ok((Ok(0), b)) => {
                    buf_put(b);
                    return BodyDrain::Failed;
                } // EOF: 不完全
                Ok((Ok(n), mut b)) => {
                    if n > remaining {
                        b.set_valid_len(n);
                        overflow.extend_from_slice(&b.as_valid_slice()[remaining..]);
                    }
                    buf_put(b);
                    remaining = remaining.saturating_sub(n);
                }
                Ok((Err(_), _)) => return BodyDrain::Failed, // 読み取りエラー
                Err(_) => return BodyDrain::Stalled,         // 本文が止まった（期限切れ）
            }
        });
        BodyDrain::Done
    }
}

/// 本文を読み捨てた結果（[`drain_request_body`]）を、断りの既製の応答とステータスへ写す（`Done` は断らない）。上限を超えた
/// chunked の本文は 413（中継のルートと同じ。B-555・B-599）、ルートの期限（`client_body_timeout_secs`）を過ぎて止まった
/// 本文は 408（中継のルートと同じ。B-707 の見直し。以前は固定の `READ_TIMEOUT` を待って 400）、途中で閉じた・形の壊れた
/// 本文は 400
#[inline]
fn body_drain_refusal(drain: BodyDrain) -> Option<(&'static [u8], u16)> {
    match drain {
        BodyDrain::Done => None,
        BodyDrain::TooLarge => Some((ERR_MSG_REQUEST_TOO_LARGE, 413)),
        BodyDrain::Stalled => Some((ERR_MSG_REQUEST_TIMEOUT, 408)),
        BodyDrain::Failed => Some((ERR_MSG_BAD_REQUEST, 400)),
    }
}

/// [`drain_request_body`] の結果（B-599: 上限を超えた本文を区別する。以前は成否だけを返し、本文を読まないルートへ
/// 上限を超える chunked の本文を送ると 413 でなく 400 になった）
pub(super) enum BodyDrain {
    /// 本文を終わりまで読んだ（接続を続けてよい）
    Done,
    /// chunked の本文が上限（ルートの `max_chunked_body_size`）を超えた
    TooLarge,
    /// 本文が読み取りの期限（`idle`）を過ぎても届かなかった
    Stalled,
    /// 本文の途中で閉じた・読み取りに失敗した・チャンクの形が壊れていた
    Failed,
}

pub(super) async fn handle_backend(
    mut tls_stream: ServerTls,
    backend: &Backend,
    // ルートの `[route.compression]`（静的配信の圧縮に使う。B-269）
    route_compression: &CompressionConfig,
    method: &Bytes,
    req_path: &Bytes,
    prefix: &Arc<[u8]>,
    content_length: usize,
    is_chunked: bool,
    // 所有で受け取る（ネイティブハンドラは複製せずに Request へ渡す。F-202）
    headers: Vec<(Bytes, Bytes)>,
    initial_body: &[u8],
    // 下流の接続（閉じるか・HTTP/1.0 か。B-598）
    client_conn: ClientConn,
    #[cfg(feature = "handler")] api_cache: &mut crate::api::dispatch::CallCache,
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    client_ip: &str,
    // 本文を読み過ぎた分（次の要求）を足す先（B-186。本文を読み終えたら呼び出し側が蓄積へ戻す）
    pipelined: &mut BytesMut,
) -> Option<(ServerTls, u16, u64, bool)> {
    let client_wants_close = client_conn.close();
    // Proxy バックエンドはリクエストボディを上流へ転送して消費する。それ以外（File/Memory/
    // Redirect 等のローカル応答）はボディを読まないため、keep-alive 接続でボディが次の
    // リクエストに混入して 400 desync を起こす。ローカル応答の前に残りのボディを読み捨てる。
    if !backend_consumes_request_body(backend)
        && (is_chunked || content_length > initial_body.len())
    {
        // ドレイン失敗（本文の途中で相手が送るのをやめた・閉じた・チャンクの形が壊れていた）→ 接続を閉じる。
        // 呼び出し側は戻り値のステータスを記録するので、記録と送った応答が合うよう、ここで書く
        // （以前は何も書かずに閉じ、クライアントは受け取っていない 400 が記録された。B-593）。
        // B-599: chunked の本文が上限を超えたら 413（中継のルートと同じ。B-555。以前は 400）
        // B-707 の見直し: 待ちごとの期限はルートの `client_body_timeout_secs`（中継のルートと同じ。止まれば 408）
        let refusal = body_drain_refusal(
            drain_request_body(
                &mut tls_stream,
                content_length,
                is_chunked,
                initial_body,
                pipelined,
                body_idle_timeout(backend.security().client_body_timeout_secs),
                backend.security().max_chunked_body_size,
            )
            .await,
        );
        if let Some((resp, status)) = refusal {
            // 書けなくても（相手が閉じている）かまわない。送られてくる本文は、呼び出し側が記録した後に読み捨ててから
            // 閉じる（B-102。B-599: 以前はここで読み捨ててから戻り、記録が読み捨ての最大 2 秒の後になっていた）
            let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(resp.to_vec())).await;
            tls_stream.defer_body_drain();
            return Some((tls_stream, status, 0, true));
        }
    }
    // F-322: 前のパイプラインの要求の溜めた応答を、ソケットへ直接書く経路（上流の中継の splice・静的配信の
    // sendfile）より先に送る。固定応答・リダイレクト・ハンドラはストリームの書き込みを通る（溜めた分を先に送る）
    if tls_stream.has_held() && !writes_through_stream(backend) {
        match timeout(WRITE_TIMEOUT, tls_stream.flush_held()).await {
            Ok(Ok(())) => {}
            _ => return None,
        }
    }
    match backend {
        Backend::Proxy(upstream_group, security, compression, buffering, cache, _) => {
            // handle_proxy のフューチャは約 19KB あり、インラインで待つと handle_backend の
            // フューチャ全体が 22KB になる。handle_backend は毎リクエスト生成・ムーブされるため、
            // 静的配信のリクエストでもこの 22KB の memcpy を払っていた（FreeBSD のプロファイルで
            // memcpy が最大のホットスポット）。プロキシ経路だけを Box に逃がし、他の経路の
            // フューチャを約 10KB に縮める。
            Box::pin(handle_proxy(
                tls_stream,
                upstream_group,
                security,
                compression,
                buffering,
                cache,
                method,
                req_path,
                prefix,
                content_length,
                is_chunked,
                &headers,
                initial_body,
                client_conn,
                wasm_modules,
                client_ip,
                pipelined,
            ))
            .await
        }
        Backend::MemoryFile(data, mime_type, security, _) => {
            // ファイル完全一致チェック
            // MemoryFileはファイル指定なので、プレフィックス以降にパスがあれば404
            let path_str = std::str::from_utf8(req_path).unwrap_or("/");
            let prefix_str = std::str::from_utf8(prefix).unwrap_or("");

            let remainder = if !prefix_str.is_empty() && path_str.starts_with(prefix_str) {
                &path_str[prefix_str.len()..]
            } else {
                ""
            };

            let clean_remainder = remainder.trim_matches('/');
            if !clean_remainder.is_empty() {
                // ファイル指定なのにさらにパスが続いている場合は404
                let err_buf = ERR_MSG_NOT_FOUND.to_vec();
                let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                return Some((tls_stream, 404, 0, true));
            }

            // 返す応答を決める（HTTP/2・HTTP/3 と同じ関数。B-266・B-269・F-286・F-287）
            let sreq = crate::static_response::StaticRequest::from_headers(
                method,
                headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
            );
            // F-294: 事前圧縮した兄弟があればそれを返す（圧縮はしない）
            let sibling = data.select_sibling(sreq.accept_encoding, route_compression);
            let (rep_len, rep_validators, rep_compression) = match sibling {
                Some(sib) => (
                    sib.body.len() as u64,
                    &sib.validators,
                    crate::static_response::no_compression(),
                ),
                None => (data.len(), &data.validators, route_compression),
            };
            let mut plan = crate::static_response::plan(
                &sreq,
                rep_len,
                mime_type,
                Some(rep_validators),
                rep_compression,
            );
            let status = plan.status();
            let vary = data.uses_precompressed()
                || crate::static_response::compression_applies(
                    route_compression,
                    mime_type,
                    data.len(),
                );
            let body = match sibling {
                Some(sib) => crate::static_response::slice_for_plan(&sib.body, &plan),
                None => data.body_for(&mut plan, route_compression),
            };
            let header = sendfile::build_h1_static_head(
                &plan,
                rep_len,
                Some(body.len() as u64),
                mime_type,
                Some(rep_validators),
                vary,
                security,
            );
            // WASMレスポンスヘッダーフィルタを適用（後段で Connection ヘッダーを追記するため mut）
            // B-746: フィルタが `connection: close` を書いたら、応答の後に閉じる
            #[cfg(feature = "wasm")]
            let (mut header, client_wants_close) = if wasm_modules.is_empty() {
                (header, client_wants_close)
            } else {
                match sendfile::h1_wasm_response_head::<false, false>(header, status, &wasm_modules)
                    .await
                {
                    Ok(h) => (h, client_wants_close || wasm_modules.close_requested()),
                    Err(resp) => {
                        return sendfile::write_h1_wasm_local(
                            &mut tls_stream,
                            &resp,
                            sreq.head,
                            client_conn,
                        )
                        .await
                        // B-736: モジュールが閉じるよう求めた応答は、応答の後に閉じる
                        .map(|(st, n, asked)| (tls_stream, st, n, client_wants_close || asked));
                    }
                }
            };
            #[cfg(not(feature = "wasm"))]
            let mut header = header;

            if client_wants_close {
                header.extend_from_slice(b"Connection: close\r\n\r\n");
            } else {
                header.extend_from_slice(b"Connection: keep-alive\r\n\r\n");
            }

            // HEAD・304・416 はヘッダだけ（B-266）。本文はヘッダと一緒に 1 回で送る（コピーしない）
            if sreq.head || body.is_empty() {
                return match timeout(WRITE_TIMEOUT, tls_stream.write_all(header)).await {
                    Ok((Ok(_), _)) => Some((tls_stream, status, 0, client_wants_close)),
                    _ => None,
                };
            }
            let data_len = body.len() as u64;
            match timeout(WRITE_TIMEOUT, tls_stream.write_all_vectored(header, body)).await {
                Ok((Ok(_), _, _)) => Some((tls_stream, status, data_len, client_wants_close)),
                _ => None,
            }
        }
        Backend::SendFile(
            _,
            is_dir,
            index_file,
            security,
            _cache,
            open_file_cache_config,
            root,
            static_file_cache_config,
            _,
            precompressed,
        ) => {
            let sreq = crate::static_response::StaticRequest::from_headers(
                method,
                headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
            );
            handle_sendfile(
                tls_stream,
                root,
                *is_dir,
                index_file.as_deref(),
                req_path,
                prefix,
                client_conn,
                security,
                &sreq,
                route_compression,
                open_file_cache_config.as_deref(),
                wasm_modules,
                static_file_cache_config.as_deref(),
                *precompressed,
            )
            .await
        }
        Backend::Respond(r) => {
            // 固定応答（F-219）。応答全体はロード時に組み立て済み（Bytes の参照カウントだけ）
            let full = if client_wants_close {
                &r.h1_close
            } else {
                &r.h1_keepalive
            };
            let out = if method.as_ref() == b"HEAD" {
                full.slice(..full.len() - r.body.len())
            } else {
                full.clone()
            };
            // F-322: パイプラインで次の要求が届いていれば溜める
            match timeout(WRITE_TIMEOUT, tls_stream.write_or_hold(out)).await {
                Ok((Ok(_), _)) => Some((
                    tls_stream,
                    r.status,
                    r.body.len() as u64,
                    client_wants_close,
                )),
                _ => None,
            }
        }
        Backend::Redirect(redirect_url, status_code, preserve_path, _, security) => {
            handle_redirect(
                tls_stream,
                redirect_url,
                *status_code,
                *preserve_path,
                req_path,
                prefix,
                client_wants_close,
                security,
            )
            .await
        }
        #[cfg(feature = "handler")]
        Backend::Handler(entry, security, _, comp) => {
            // Box のまま（外すと確保とコピーは消えるが、要求の状態が接続ごとの冷たいメモリに載る。Box なら
            // ワーカーの中で同じ温かいブロックを回せる。外した版は命令数 −10%・サイクル +12%・スループット −8%）
            Box::pin(handle_api_handler(
                tls_stream,
                entry,
                comp.as_deref(),
                security,
                method,
                req_path,
                content_length,
                is_chunked,
                headers,
                initial_body,
                client_conn,
                client_ip,
                api_cache,
                pipelined,
            ))
            .await
        }
    }
}

/// 応答をストリームの書き込み（溜めた応答を先に送る）だけで書くバックエンドか（F-322。それ以外はソケットへ直接書く
/// 経路を持つので、前の要求の溜めた応答を先に送る）
#[inline]
fn writes_through_stream(backend: &Backend) -> bool {
    match backend {
        Backend::Respond(_) | Backend::Redirect(..) => true,
        #[cfg(feature = "handler")]
        Backend::Handler(..) => true,
        _ => false,
    }
}

/// 蓄積の先頭に要求のヘッダが丸ごと届いている（終わりの空行がある。F-322 の溜めてよいかの判定と、戻した次の要求を
/// 読まずに解析するかの判定）。要求の解析（httparse）と同じく、行の終わりは CRLF のほかに LF だけも受ける（`\n` の後ろが
/// `\n` か `\r\n`。B-626 の見直し: 以前は `\r\n\r\n` だけを探し、LF だけの行で送られた次の要求の見出しが届いていても
/// 読みにいき、アイドルの期限まで答えなかった）。解析が完了とする見出しを取りこぼさない（多めに `true` にするのは構わない。
/// 解析が足りないとすれば読みにいく）。`\n` を memchr で飛ぶので、CRLF の見出しでも以前の 4 バイトずつの走査より安い。
/// 要求ごとに呼ぶ（後ろに次の要求が無い＝空のときは、以前と同じく比較 1 つ。走査は要求の処理のループの `poll` に展開
/// させない。B-602 の見直しの A4）
#[inline]
fn has_request_head(buf: &[u8]) -> bool {
    !buf.is_empty() && head_end_seen(buf)
}

/// [`has_request_head`] の走査（`\n` の後ろが `\n` か `\r\n`）
#[inline(never)]
fn head_end_seen(buf: &[u8]) -> bool {
    memchr::memchr_iter(b'\n', buf).any(|i| match buf.get(i + 1) {
        Some(b'\n') => true,
        Some(b'\r') => buf.get(i + 2) == Some(&b'\n'),
        _ => false,
    })
}

/// 本文を読む・中継する経路が本文の終わりより後ろまで読んだ分（次の要求）を蓄積へ戻す（B-129・B-186・B-626）。戻した
/// 接続はパイプラインで送ってくる接続として数える（B-500: 集約〈F-303〉で閉じない。B-626 の見直し: 以前は本文のある
/// 要求の後ろに届いた次の要求を数えず、パイプラインの途中で閉じ得た）。数えるのは CR・LF 以外のバイトを戻したときだけ
/// （B-626 の見直し 3: 本文の後ろに余分な CRLF を送るクライアント〈RFC 9112 §2.2 で受け入れる〉は要求をパイプラインで
/// 送っていない。数えると、その接続を集約で二度と動かさなかった）。次の要求の見出しが丸ごと届いていれば `true`
/// （読まずに解析する）。パイプラインの要求ごとに通るが、要求の処理のループの `poll` に展開させない（3 か所。B-602 の
/// 見直しの A4: まれな枝のコードが受け付けた要求の命令数を増やした）
#[inline(never)]
fn hand_back_pipelined(
    accumulated: &mut BytesMut,
    pipelined: &[u8],
    pipelining_seen: &mut bool,
) -> bool {
    accumulated.extend_from_slice(pipelined);
    *pipelining_seen |= carries_a_request(pipelined);
    has_request_head(accumulated)
}

/// 閉じる前に溜めた応答を送る（F-322。送れなくても閉じる）
async fn flush_held_before_close(stream: &mut ServerTls) {
    if stream.has_held() {
        let _ = timeout(WRITE_TIMEOUT, stream.flush_held()).await;
    }
}

/// リクエスト本文を自分で読むバックエンドか（それ以外はローカル応答の前に読み捨てる）。
#[inline]
pub(super) fn backend_consumes_request_body(backend: &Backend) -> bool {
    match backend {
        Backend::Proxy(..) => true,
        #[cfg(feature = "handler")]
        Backend::Handler(..) => true,
        _ => false,
    }
}

/// HTTP/1.1 のネイティブハンドラ（API ライブラリ、F-188）: 本文を上限付きで読み、ハンドラを呼んで
/// 応答を書く。戻り値は他のバックエンドと同じ `(stream, status, body_len, close)`。
#[cfg(feature = "handler")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_api_handler(
    mut tls_stream: ServerTls,
    entry: &crate::api::handler::HandlerEntry,
    comp: Option<&crate::config::CompressionConfig>,
    security: &SecurityConfig,
    method: &Bytes,
    req_path: &Bytes,
    content_length: usize,
    is_chunked: bool,
    headers: Vec<(Bytes, Bytes)>,
    initial_body: &[u8],
    client_conn: ClientConn,
    client_ip: &str,
    api_cache: &mut crate::api::dispatch::CallCache,
    overflow: &mut BytesMut,
) -> Option<(ServerTls, u16, u64, bool)> {
    let client_wants_close = client_conn.close();
    // F-315: chunked の本文は自分で読むので、読む前に 100 Continue を返す（`Content-Length` の要求は経路の検査の後に
    // 要求の処理のループが返している。chunked を上流へ流す経路は上流の 100 に任せる。B-189 の Wasm の段と同じ）
    if is_chunked && !client_conn.http10() && check_expect_continue(&headers) {
        match timeout(
            WRITE_TIMEOUT,
            tls_stream.write_all(HTTP_100_CONTINUE.to_vec()),
        )
        .await
        {
            Ok((Ok(_), _)) => {}
            _ => return None,
        }
    }
    // F-266: ストリーミング受信のハンドラ（`Multipart` 等）は本文を待たずに呼び、届いた順に渡す（chunked も。F-315）
    // Box に逃がす（このフューチャは要求ごとに Box へコピーされるので、まれな経路の分で大きくしない）
    if entry.streaming_request && (is_chunked || content_length > 0) {
        return Box::pin(handle_api_streaming(
            tls_stream,
            entry,
            comp,
            security,
            method,
            req_path,
            content_length,
            is_chunked,
            headers,
            initial_body,
            client_wants_close,
            client_ip,
            api_cache,
            overflow,
        ))
        .await;
    }
    // 本文の無い要求は読みにいかない。読み取りのフューチャ（約 3KB）も Box に逃がして、ここの大きさに入れない
    let body = if content_length == 0 && !is_chunked {
        Bytes::new()
    } else {
        let limit = crate::api::app::max_body_size();
        match Box::pin(read_full_request_body(
            &mut tls_stream,
            content_length,
            is_chunked,
            initial_body,
            limit,
            overflow,
            body_idle_timeout(security.client_body_timeout_secs),
        ))
        .await
        {
            Ok(b) => b,
            Err(status) => {
                let resp = crate::api::response::Response::error(
                    status,
                    match status {
                        413 => "Payload Too Large",
                        // B-707: 本文が止まった（ルートの本文の期限）
                        408 => "Request Timeout",
                        _ => "Bad Request",
                    },
                );
                let mut out = crate::api::dispatch::http1_head(&resp, false);
                out.extend_from_slice(&resp.body);
                let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(out)).await;
                // 本文の途中で打ち切った（chunked の上限超過等）: 読み捨ててから閉じる（B-102・B-211）。読み捨ては
                // 要求の処理のループが閉じる箇所で記録の後に行う（B-613: 以前はここで読み捨ててから戻っていた）
                tls_stream.defer_body_drain();
                return Some((tls_stream, status, resp.body.len() as u64, true));
            }
        }
    };
    // メソッド・パスは要求ヘッダの領域を指す Bytes（参照カウントだけ。F-202）
    let mut req = crate::api::dispatch::build_request_from(
        method.clone(),
        req_path.clone(),
        headers,
        body,
        api_cache.client_ip(client_ip),
        crate::api::request::HttpVersion::Http11,
    );
    req.tls = !tls_stream.is_plain();
    let resp = crate::api::dispatch::call_with(entry, req, api_cache, comp).await;
    write_api_response(tls_stream, resp, security, client_wants_close, api_cache).await
}

/// ハンドラの応答を HTTP/1.1 で書く（`handle_api_handler` とストリーミング受信の経路で共通）。
#[cfg(feature = "handler")]
async fn write_api_response(
    mut tls_stream: ServerTls,
    mut resp: crate::api::response::Response,
    security: &SecurityConfig,
    client_wants_close: bool,
    api_cache: &mut crate::api::dispatch::CallCache,
) -> Option<(ServerTls, u16, u64, bool)> {
    // F-261: 検査を通ったアップグレード（101）。ヘッダを書き、接続は呼び出し側のループが関数へ渡す
    if let Some(up) = resp.upgrade.take() {
        let mut head = crate::pool::request_buf_get(API_HEAD_ESTIMATE);
        crate::api::upgrade::write_http1_101(&mut head, &resp, &up.protocol);
        match timeout(WRITE_TIMEOUT, tls_stream.write_all(head)).await {
            Ok((Ok(_), buf)) => crate::pool::request_buf_put(buf),
            _ => return None,
        }
        api_cache.pending_upgrade = Some(up.on_upgrade);
        return Some((tls_stream, 101, 0, false));
    }
    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273。CORS の無いルートは分岐だけ）
    crate::route_cors::apply_bytes(&mut resp.headers, security);
    let status = resp.status_code();
    let body = resp.body().clone();
    // ステータス行・ヘッダはスレッドローカルのプールのバッファに書き、小さな本文は同じバッファに続けて
    // 1 回の書き込みで送る（要求ごとの確保と、ヘッダ・本文の 2 回の書き込みを避ける。F-202）
    let inline_body = !resp.is_streaming() && body.len() <= API_INLINE_BODY_MAX;
    let mut head =
        crate::pool::request_buf_get(API_HEAD_ESTIMATE + if inline_body { body.len() } else { 0 });
    crate::api::dispatch::write_http1_head(&mut head, &resp, !client_wants_close);
    if inline_body {
        head.extend_from_slice(&body);
    }
    let streaming = resp.take_stream();
    let len = body.len() as u64;
    if streaming.is_none() && !inline_body {
        // 大きな本文はコピーせず、ヘッダと 1 回の scatter-gather で送る（ヘッダ・本文を別々に書くと応答ごとに
        // send(2) が 2 本になり、ループバックでは相手の受信の処理も 2 回走る。F-301）
        return match timeout(WRITE_TIMEOUT, tls_stream.write_all_vectored(head, body)).await {
            Ok((Ok(_), buf, _)) => {
                crate::pool::request_buf_put(buf);
                Some((tls_stream, status, len, client_wants_close))
            }
            _ => None,
        };
    }
    // F-322: 本文まで 1 つのバッファに収めた応答は、パイプラインで次の要求が届いていれば溜める
    let written = if streaming.is_none() {
        timeout(WRITE_TIMEOUT, tls_stream.write_or_hold(head)).await
    } else {
        timeout(WRITE_TIMEOUT, tls_stream.write_all(head)).await
    };
    match written {
        Ok((Ok(_), buf)) => crate::pool::request_buf_put(buf),
        _ => return None,
    }
    if let Some(stream) = streaming {
        let (tls_stream, sent) = Box::pin(write_api_chunked(tls_stream, stream)).await?;
        return Some((tls_stream, status, sent, client_wants_close));
    }
    Some((tls_stream, status, len, client_wants_close))
}

/// ストリーミング受信のハンドラ（F-266。chunked は F-315）: 本文を読みながらハンドラを呼ぶ。読み取りと
/// ハンドラは同じタスクの `FuturesUnordered` で待つ（片方の起床でもう片方を poll しない。F-173）。
/// ハンドラが本文を読み終える前に全量の応答を返したら、残りは読まずに応答の後で接続を閉じる。
/// ストリーミング応答を返したら（要求本文を応答へ流すエコー等）、本文を読み終えるまで応答の断片を
/// 溜めて要求本文のチャネルを空け続け、読み終えてから送る（HTTP/1.1 の接続は読みと書きを同時にしない）。
#[cfg(feature = "handler")]
#[allow(clippy::too_many_arguments)]
async fn handle_api_streaming(
    mut tls_stream: ServerTls,
    entry: &crate::api::handler::HandlerEntry,
    comp: Option<&crate::config::CompressionConfig>,
    security: &SecurityConfig,
    method: &Bytes,
    req_path: &Bytes,
    content_length: usize,
    is_chunked: bool,
    headers: Vec<(Bytes, Bytes)>,
    initial_body: &[u8],
    client_wants_close: bool,
    client_ip: &str,
    api_cache: &mut crate::api::dispatch::CallCache,
    overflow: &mut BytesMut,
) -> Option<(ServerTls, u16, u64, bool)> {
    use crate::api::stream::{BodyChunk, BodyStream};
    use futures::stream::{FuturesUnordered, StreamExt};
    use futures::FutureExt;
    use std::cell::RefCell;
    use std::rc::Rc;
    enum Ev {
        Resp(crate::api::response::Response),
        Pumped(bool),
        Held,
    }
    // B-707: 本文の読み取りの待ちごとの期限（ルートの `client_body_timeout_secs`）
    let idle = body_idle_timeout(security.client_body_timeout_secs);
    let (tx, slot) = crate::api::stream::request_body_channel(8);
    let mut req = crate::api::dispatch::build_request_from(
        method.clone(),
        req_path.clone(),
        headers,
        Bytes::new(),
        api_cache.client_ip(client_ip),
        crate::api::request::HttpVersion::Http11,
    );
    req.tls = !tls_stream.is_plain();
    req.body_stream = Some(slot);
    // chunked は枠ごと渡して読みながら解く（`pump_api_chunked_body`）
    let first = if is_chunked {
        None
    } else {
        let first = &initial_body[..initial_body.len().min(content_length)];
        (!first.is_empty()).then(|| Bytes::copy_from_slice(first))
    };
    let mut body_done = false;
    // 本文を読み終える前に返ったストリーミング応答の本文と、その間に溜めた断片
    let held_stream: Rc<RefCell<Option<BodyStream>>> = Rc::new(RefCell::new(None));
    let held: Rc<RefCell<Vec<BodyChunk>>> = Rc::new(RefCell::new(Vec::new()));
    let mut resp = {
        let mut set: FuturesUnordered<
            std::pin::Pin<Box<dyn std::future::Future<Output = Ev> + '_>>,
        > = FuturesUnordered::new();
        set.push(Box::pin(
            crate::api::dispatch::call_with(entry, req, api_cache, comp).map(Ev::Resp),
        ));
        if is_chunked {
            set.push(Box::pin(
                pump_api_chunked_body(&mut tls_stream, initial_body, tx, overflow, idle)
                    .map(Ev::Pumped),
            ));
        } else {
            set.push(Box::pin(
                pump_api_body(&mut tls_stream, content_length, first, tx, overflow, idle)
                    .map(Ev::Pumped),
            ));
        }
        let mut early: Option<crate::api::response::Response> = None;
        loop {
            match set.next().await {
                Some(Ev::Resp(mut r)) => {
                    if body_done || !r.is_streaming() {
                        break r;
                    }
                    *held_stream.borrow_mut() = r.take_stream();
                    early = Some(r);
                    let (hs, h) = (held_stream.clone(), held.clone());
                    set.push(Box::pin(async move {
                        loop {
                            let next =
                                futures::future::poll_fn(|cx| match hs.borrow_mut().as_mut() {
                                    Some(s) => s.poll_next_unpin(cx),
                                    None => std::task::Poll::Ready(None),
                                })
                                .await;
                            match next {
                                Some(c) => h.borrow_mut().push(c),
                                None => break Ev::Held,
                            }
                        }
                    }));
                }
                Some(Ev::Pumped(ok)) => {
                    body_done = ok;
                    if let Some(r) = early.take() {
                        break r;
                    }
                }
                Some(Ev::Held) => {}
                None => match early.take() {
                    Some(r) => break r,
                    None => return None,
                },
            }
        }
    };
    if let Some(rest) = held_stream.borrow_mut().take() {
        let before: Vec<BodyChunk> = std::mem::take(&mut *held.borrow_mut());
        resp.stream = Some(Box::pin(futures::stream::iter(before).chain(rest)));
    }
    let mut written = write_api_response(
        tls_stream,
        resp,
        security,
        client_wants_close || !body_done,
        api_cache,
    )
    .await;
    // B-611: 本文を読み終える前に応えた（ハンドラが本文を読まずに応答を返した・本文を受け取るのをやめた）。応答を書き
    // 終えたら読み捨ての印を付ける: 要求の処理のループが閉じる箇所で（記録の後に）送信側を閉じてから、送られてくる本文を
    // 読み捨てて閉じる（`CloseDrain`。以前は印が無く、クライアントが閉じると言った扱いの閉じで読み捨てずに閉じたので、
    // 送信中の本文が受信の列に残って RST になり、応答の末尾が消え・`ECONNRESET` になった。B-102・B-599・B-600 と同じ形）
    if !body_done {
        if let Some((stream, ..)) = written.as_mut() {
            stream.defer_body_drain();
        }
    }
    written
}

/// 要求本文（Content-Length）を読みながらハンドラの本文のチャネルへ送る（F-266）。全部読めたら `true`。
/// 本文の終わりより後ろまで読んだ分（次の要求）は `overflow` の後ろに足す（B-186）。`idle` は読み取りの待ちごとの期限
/// （ルートの `client_body_timeout_secs`。届けば数え直す。B-707: 以前は固定の `READ_TIMEOUT`）。切れたら中断（`abort`）
#[cfg(feature = "handler")]
async fn pump_api_body(
    stream: &mut ServerTls,
    content_length: usize,
    first: Option<Bytes>,
    mut tx: crate::api::stream::RequestBodySender,
    overflow: &mut BytesMut,
    idle: Duration,
) -> bool {
    let mut got = 0usize;
    if let Some(b) = first {
        got += b.len();
        if tx.send(b).await.is_err() {
            return false;
        }
    }
    while got < content_length {
        let buf = buf_get();
        match timeout(idle, stream.read(buf)).await {
            Ok((Ok(n), mut b)) if n > 0 => {
                b.set_valid_len(n);
                let s = b.as_valid_slice();
                let want = content_length - got;
                let take = &s[..s.len().min(want)];
                got += take.len();
                let chunk = Bytes::copy_from_slice(take);
                if s.len() > want {
                    overflow.extend_from_slice(&s[want..]);
                }
                buf_put(b);
                if tx.send(chunk).await.is_err() {
                    return false;
                }
            }
            Ok((_, b)) => {
                buf_put(b);
                // B-187: Content-Length に届かずに切れた本文を正常な終わりに見せない
                tx.abort();
                return false;
            }
            Err(_) => {
                tx.abort();
                return false;
            }
        }
    }
    true
}

/// chunked の要求本文を読みながら、チャンクの枠を解いた本文をハンドラの本文のチャネルへ送る（F-315）。読み取りごとに
/// 1 つの断片にまとめる（`Content-Length` の [`pump_api_body`] と同じ単位）。終端のチャンクとトレーラまで読めたら `true`。
/// 枠が壊れた・途中で切れた・読み取りが止まったら中断（`abort`）して `false`。枠の検査は本文を溜める経路と同じ厳格な
/// デコーダ（サイズの行・拡張・トレーラの上限。B-372）。本文の大きさは見ない（ストリーミング受信の `Content-Length`・
/// HTTP/2 と同じ）。終端より後ろまで読んだ分（次の要求）は `overflow` の後ろに足す（B-186）。`idle` は読み取りの待ちごとの
/// 期限（ルートの `client_body_timeout_secs`。届けば数え直す。B-697・B-707: 以前は固定の `READ_TIMEOUT`）。
#[cfg(feature = "handler")]
async fn pump_api_chunked_body(
    stream: &mut ServerTls,
    initial: &[u8],
    mut tx: crate::api::stream::RequestBodySender,
    overflow: &mut BytesMut,
    idle: Duration,
) -> bool {
    let mut decoder = ChunkedDecoder::new_request(0);
    let mut piece = Vec::with_capacity(initial.len());
    let mut state = decode_chunked_into(&mut decoder, initial, &mut piece, overflow);
    loop {
        if !piece.is_empty() && tx.send(Bytes::from(piece)).await.is_err() {
            return false;
        }
        match state {
            ChunkedFeedResult::Complete => return true,
            ChunkedFeedResult::Continue => {}
            ChunkedFeedResult::Invalid | ChunkedFeedResult::SizeLimitExceeded => {
                tx.abort();
                return false;
            }
        }
        let buf = buf_get();
        match timeout(idle, stream.read(buf)).await {
            Ok((Ok(n), mut b)) if n > 0 => {
                b.set_valid_len(n);
                piece = Vec::with_capacity(n);
                state = decode_chunked_into(&mut decoder, b.as_valid_slice(), &mut piece, overflow);
                buf_put(b);
            }
            Ok((_, b)) => {
                buf_put(b);
                // 終端のチャンクの前に切れた本文を正常な終わりに見せない（B-187）
                tx.abort();
                return false;
            }
            Err(_) => {
                tx.abort();
                return false;
            }
        }
    }
}

/// Wasm のローカル応答（`send_local_response`）を HTTP/1.1 の応答として書き、応答の大きさと書けたかを返す。
///
/// B-188: HEAD の要求への応答と、本文を持たないステータス（1xx・204・304）では本文を書かない（接続を続けるので、
/// 書くとクライアントは残りを次の応答の先頭として読む）。HEAD は Content-Length を本文の長さのまま付ける
/// （GET と同じヘッダ）。1xx・204・304 は付けない。Content-Length は書き手が本文から決める（F-62。B-736: モジュールの
/// `content-length` は使わない。ホストが枠付けのヘッダを捨てる）。
///
/// `close` は応答の後にクライアントの接続を閉じるとき（`Connection: close` を付け、モジュールの `Connection`・
/// `Keep-Alive` は付けない。B-499: 付けないとクライアントは閉じられる接続で次の要求を送って失う。B-360 と同じ）。
/// モジュールが閉じるよう求めた応答（`resp.close`。B-736）も `Connection: close` を付ける。
///
/// F-330: ステータス行とヘッダは要求バッファのプールのバッファに書き（`write_fmt` を使わない）、小さな本文は同じバッファへ
/// 続けて 1 回で送る（`hold` なら、パイプラインで次の要求が届いているとき溜める。F-322）。大きな本文は写さずにヘッダと 1 回の
/// scatter-gather で送る（ハンドラの応答と同じ。F-202・F-301。本文は `resp` から移す）。kTLS の `write_all_vectored` は
/// ヘッダと本文を別に送る（送信が 2 回になる）ので、kTLS は今までどおり 1 つのバッファにまとめる。
#[cfg(feature = "wasm")]
pub(super) async fn write_wasm_local_response_h1(
    stream: &mut ServerTls,
    resp: &mut crate::wasm::LocalResponse,
    head: bool,
    conn: ClientConn,
    hold: bool,
    write_timeout: Duration,
) -> (u64, bool) {
    let body_len = if head || is_bodyless_status(resp.status_code) {
        0
    } else {
        resp.body.len()
    };
    let one_buffer = body_len <= API_INLINE_BODY_MAX || stream.is_ktls_enabled();
    let head_len = wasm_local_head_bound(resp);
    let mut out = if body_len <= API_INLINE_BODY_MAX || !one_buffer {
        crate::pool::request_buf_get(head_len + if one_buffer { body_len } else { 0 })
    } else {
        Vec::with_capacity(head_len + body_len)
    };
    write_wasm_local_head_h1(&mut out, resp, conn);
    let size = (out.len() + body_len) as u64;
    if one_buffer {
        out.extend_from_slice(&resp.body[..body_len]);
        let written = if hold {
            timeout(write_timeout, stream.write_or_hold(out)).await
        } else {
            timeout(write_timeout, stream.write_all(out)).await
        };
        return match written {
            Ok((Ok(_), buf)) => {
                crate::pool::request_buf_put(buf);
                (size, true)
            }
            _ => (size, false),
        };
    }
    let body = std::mem::take(&mut resp.body);
    match timeout(write_timeout, stream.write_all_vectored(out, body)).await {
        Ok((Ok(()), buf, _)) => {
            crate::pool::request_buf_put(buf);
            (size, true)
        }
        _ => (size, false),
    }
}

/// Wasm のローカル応答の HTTP/1.1 のバイト列（ヘッダと本文を 1 つのバッファに。[`write_wasm_local_response_h1`] が送る
/// ものと同じ）。応答ヘッダの段のローカル応答（B-300）のように、まれな経路でストリームの型を問わずに書くとき
#[cfg(feature = "wasm")]
pub(super) fn wasm_local_response_h1(
    resp: &crate::wasm::LocalResponse,
    head: bool,
    conn: ClientConn,
) -> Vec<u8> {
    let body_len = if head || is_bodyless_status(resp.status_code) {
        0
    } else {
        resp.body.len()
    };
    let mut out = Vec::with_capacity(wasm_local_head_bound(resp) + body_len);
    write_wasm_local_head_h1(&mut out, resp, conn);
    out.extend_from_slice(&resp.body[..body_len]);
    out
}

/// [`write_wasm_local_head_h1`] が書く長さの上限（バッファを選んで伸ばさないため。ステータス行・`Connection: close`・
/// `Content-Length`・空行は 128 バイトに収まる〈理由句は 31 バイトまで〉）
#[cfg(feature = "wasm")]
fn wasm_local_head_bound(resp: &crate::wasm::LocalResponse) -> usize {
    resp.headers
        .iter()
        .fold(128, |n, (k, v)| n + k.len() + v.len() + 4)
}

/// 本文を持たないステータス（1xx・204・304。B-188）
#[cfg(feature = "wasm")]
#[inline]
fn is_bodyless_status(status: u16) -> bool {
    matches!(status, 100..=199 | 204 | 304)
}

/// Wasm のローカル応答のステータス行とヘッダ（本文の前の空行まで）を `out` に書く（[`write_wasm_local_response_h1`]）
#[cfg(feature = "wasm")]
// B-736: 以前はモジュールの `content-length` があると書き手の値を書かず（送る本文と食い違ってもそのまま）、
// `transfer-encoding: chunked` も書き手の Content-Length の隣に書いた。枠付けのヘッダはホストが捨て、ここでは送る本文から
// 決める（`content-length` の名前は 1 回の比較で飛ばす。ホストを通らない値にも書き手の値を 2 つ目にしない）
fn write_wasm_local_head_h1(
    out: &mut Vec<u8>,
    resp: &crate::wasm::LocalResponse,
    conn: ClientConn,
) {
    let close = conn.close() || resp.close;
    let mut num = itoa::Buffer::new();
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(num.format(resp.status_code).as_bytes());
    out.push(b' ');
    out.extend_from_slice(crate::http_utils::status_reason_phrase(resp.status_code).as_bytes());
    out.extend_from_slice(b"\r\n");
    // B-598: HTTP/1.0 で続ける接続は、モジュールのヘッダに依らず `keep-alive` を書く
    let keep_alive_10 = conn.http10() && !close;
    for (k, v) in &resp.headers {
        if k.eq_ignore_ascii_case(b"content-length")
            || ((close || keep_alive_10)
                && (k.eq_ignore_ascii_case(b"connection") || k.eq_ignore_ascii_case(b"keep-alive")))
        {
            continue;
        }
        out.extend_from_slice(k);
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }
    if close {
        out.extend_from_slice(b"Connection: close\r\n");
    } else if keep_alive_10 {
        out.extend_from_slice(b"Connection: keep-alive\r\n");
    }
    // F-62: 欠落するとクライアントは接続クローズまでボディを待ち続け、TLS では close_notify 無しの EOF エラーになる
    if !is_bodyless_status(resp.status_code) {
        out.extend_from_slice(b"Content-Length: ");
        out.extend_from_slice(num.format(resp.body.len()).as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
}

/// 最初の読み取りに全量が入っている要求の本文（F-329。Wasm の要求ヘッダと本文の段を一度に呼ぶ）。Content-Length は
/// 全部あって上限以下（`initial_body` から写さずに移す）、chunked は終端まで読み取り済み（`chunked_complete`）で上限つきの
/// 復号が終わるときだけ（復号は [`read_full_request_body`] と同じ）。それ以外（足りない・上限超過・不正）は `None` で
/// `initial_body` は変えない: 今までの経路で、ヘッダの段の後に読む（上限超過・不正は 413・400）
#[cfg(feature = "wasm")]
fn body_in_hand(
    initial_body: &mut Vec<u8>,
    content_length: usize,
    is_chunked: bool,
    chunked_complete: bool,
    limit: usize,
) -> Option<Bytes> {
    if is_chunked {
        if !chunked_complete {
            return None;
        }
        let mut decoder = ChunkedDecoder::new_request(limit as u64);
        let mut body = Vec::new();
        // 終端の後ろは呼び出し元が次の要求として切り出してある
        let mut after = BytesMut::new();
        match decode_chunked_into(&mut decoder, initial_body, &mut body, &mut after) {
            ChunkedFeedResult::Complete if after.is_empty() => Some(Bytes::from(body)),
            _ => None,
        }
    } else if content_length > 0 && content_length <= limit && initial_body.len() == content_length
    {
        Some(Bytes::from(std::mem::take(initial_body)))
    } else {
        None
    }
}

/// 本文を差し替えた要求のヘッダ（Transfer-Encoding・Content-Length を外して新しい Content-Length を付ける。F-271）。
/// 本文は読み終えているので `Expect` も外す（上流が 100 Continue を返すと、クライアントへ重ねて届く。B-189）
#[cfg(feature = "wasm")]
fn set_body_framing_headers(headers: &mut Vec<(Bytes, Bytes)>, len: usize) {
    headers.retain(|(k, _)| {
        !k.eq_ignore_ascii_case(b"content-length")
            && !k.eq_ignore_ascii_case(b"transfer-encoding")
            && !k.eq_ignore_ascii_case(b"expect")
    });
    headers.push((
        Bytes::from_static(b"Content-Length"),
        Bytes::from(len.to_string()),
    ));
}

/// `wasm` feature 無しのビルドで handle_backend に渡す空のモジュール一覧（HTTP/2 の要求本文のストリーミングの
/// 経路も使う。モジュールのあるルートはその経路に乗らない）。要求ごとに `Arc` を作らないよう
/// スレッドごとに 1 つを使い回す（F-202）。
#[cfg(any(not(feature = "wasm"), feature = "http2"))]
pub(super) fn no_wasm_modules() -> crate::wasm_plugin_config::WasmModules {
    thread_local! {
        static EMPTY: crate::wasm_plugin_config::WasmModules =
            crate::wasm_plugin_config::WasmModules::shared(Arc::default());
    }
    EMPTY.with(Clone::clone)
}

/// HTTP/1.1 のハンドラ応答と Wasm のローカル応答（F-330）で、ヘッダと同じバッファに続けて 1 回で書く本文の上限（F-202）。
/// 要求バッファのプールの大きい方（既定 4KB）に収まる大きさ。超えるものはヘッダと別に書く（複製しない）。
#[cfg(any(feature = "handler", feature = "wasm"))]
pub(super) const API_INLINE_BODY_MAX: usize = 3 * 1024;
/// ステータス行と既定のヘッダの見積もり（プールのバッファの選択に使う）。
#[cfg(feature = "handler")]
pub(super) const API_HEAD_ESTIMATE: usize = 256;

/// ハンドラのストリーミング応答を HTTP/1.1 の chunked で書く（F-197）。トレーラは最後のチャンクの後に
/// 書く。`Abort`・書き込み失敗は `None`（接続を閉じる）。戻り値は送った本文のバイト数。
#[cfg(feature = "handler")]
pub(super) async fn write_api_chunked(
    mut tls_stream: ServerTls,
    mut stream: crate::api::stream::BodyStream,
) -> Option<(ServerTls, u64)> {
    use crate::api::stream::BodyChunk;
    use futures::StreamExt;
    let mut sent = 0u64;
    let mut trailers: Vec<(Bytes, Bytes)> = Vec::new();
    let mut carry: Option<BodyChunk> = None;
    loop {
        let chunk = match carry.take() {
            Some(c) => c,
            None => match stream.next().await {
                Some(c) => c,
                None => break,
            },
        };
        match chunk {
            BodyChunk::Data(b) if b.is_empty() => {}
            BodyChunk::Data(b) => {
                let b = crate::api::stream::coalesce(
                    b,
                    &mut stream,
                    crate::api::stream::COALESCE_MAX,
                    &mut carry,
                );
                let mut prefix = Vec::with_capacity(12);
                let _ = std::io::Write::write_fmt(&mut prefix, format_args!("{:x}\r\n", b.len()));
                sent += b.len() as u64;
                for part in [Bytes::from(prefix), b, Bytes::from_static(b"\r\n")] {
                    match timeout(WRITE_TIMEOUT, tls_stream.write_all(part)).await {
                        Ok((Ok(_), _)) => {}
                        _ => return None,
                    }
                }
            }
            BodyChunk::Trailers(t) => {
                trailers = t;
                break;
            }
            BodyChunk::Abort(reason) => {
                ftlog::debug!("[api] streaming response aborted: {}", reason);
                return None;
            }
        }
    }
    let mut tail = Vec::with_capacity(5 + trailers.len() * 32);
    tail.extend_from_slice(b"0\r\n");
    // B-318: CR・LF を含むトレーラは書かない
    for (n, v) in trailers
        .iter()
        .filter(|(n, v)| crate::http_utils::is_writable_h1_field(n, v))
    {
        tail.extend_from_slice(n);
        tail.extend_from_slice(b": ");
        tail.extend_from_slice(v);
        tail.extend_from_slice(b"\r\n");
    }
    tail.extend_from_slice(b"\r\n");
    match timeout(WRITE_TIMEOUT, tls_stream.write_all(tail)).await {
        Ok((Ok(_), _)) => Some((tls_stream, sent)),
        _ => None,
    }
}

/// `input` の chunked を読み、本文のデータを `body` に足す。終わりに達したら、その後ろのバイトを `overflow` に
/// 足す（B-372）。
#[cfg(any(feature = "handler", feature = "wasm", feature = "http2"))]
fn decode_chunked_into(
    decoder: &mut ChunkedDecoder,
    mut input: &[u8],
    body: &mut Vec<u8>,
    overflow: &mut BytesMut,
) -> ChunkedFeedResult {
    while !input.is_empty() {
        let span = decoder.next_data_span(input);
        body.extend_from_slice(&input[span.data_start..span.data_start + span.data_len]);
        if span.complete {
            overflow.extend_from_slice(&input[span.consumed..]);
            return ChunkedFeedResult::Complete;
        }
        if span.limit_exceeded {
            return if decoder.state == ChunkedState::SizeLimitExceeded {
                ChunkedFeedResult::SizeLimitExceeded
            } else {
                ChunkedFeedResult::Invalid
            };
        }
        input = &input[span.consumed..];
    }
    ChunkedFeedResult::Continue
}

/// ハンドラ用に HTTP/1.1 のリクエスト本文を全部読む（Content-Length / chunked、上限 `limit`）。
/// 失敗はステータス（上限超過 413、本文が止まった 408、それ以外 400）。Wasm の要求本文のフェーズ（F-271）も使う。
/// 本文の終わりより後ろまで読んだ分（次の要求）は `overflow` の後ろに足す（B-186）。上流の h2c へ送る要求（B-420）も使う。
///
/// `idle` は読み取りの待ちごとの期限（ルートの `client_body_timeout_secs`。`transfer::body_idle_timeout`。届けば数え直す）。
/// 切れたら 408（B-697・B-707。以前は固定の `READ_TIMEOUT` で、切れたら 400 だった）
#[cfg(any(feature = "handler", feature = "wasm", feature = "http2"))]
pub(super) async fn read_full_request_body(
    stream: &mut ServerTls,
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
    limit: usize,
    overflow: &mut BytesMut,
    idle: Duration,
) -> Result<Bytes, u16> {
    if is_chunked {
        // B-372: 本文のデータだけを溜める（以前はフレーミングごと溜めてから復号していて、本文の上限が数えない
        // チャンク拡張・トレーラ・サイズの桁で溜まる量に上限が無かった）
        let mut decoder = ChunkedDecoder::new_request(limit as u64);
        let mut body: Vec<u8> = Vec::new();
        let mut state = decode_chunked_into(&mut decoder, initial_body, &mut body, overflow);
        while matches!(state, ChunkedFeedResult::Continue) {
            let buf = buf_get();
            match timeout(idle, stream.read(buf)).await {
                Ok((Ok(n), mut b)) if n > 0 => {
                    b.set_valid_len(n);
                    state =
                        decode_chunked_into(&mut decoder, b.as_valid_slice(), &mut body, overflow);
                    buf_put(b);
                }
                Ok((_, b)) => {
                    buf_put(b);
                    return Err(400);
                }
                // 本文が止まった（B-627 の 408）
                Err(_) => return Err(408),
            }
        }
        match state {
            ChunkedFeedResult::Complete => Ok(Bytes::from(body)),
            ChunkedFeedResult::SizeLimitExceeded => Err(413),
            ChunkedFeedResult::Continue | ChunkedFeedResult::Invalid => Err(400),
        }
    } else {
        if content_length > limit {
            return Err(413);
        }
        let mut body = Vec::with_capacity(content_length);
        body.extend_from_slice(&initial_body[..initial_body.len().min(content_length)]);
        while body.len() < content_length {
            let buf = buf_get();
            match timeout(idle, stream.read(buf)).await {
                Ok((Ok(n), mut b)) if n > 0 => {
                    b.set_valid_len(n);
                    let want = content_length - body.len();
                    let got = b.as_valid_slice();
                    body.extend_from_slice(&got[..got.len().min(want)]);
                    if got.len() > want {
                        overflow.extend_from_slice(&got[want..]);
                    }
                    buf_put(b);
                }
                Ok((_, b)) => {
                    buf_put(b);
                    return Err(400);
                }
                // 本文が止まった（B-627 の 408）
                Err(_) => return Err(408),
            }
        }
        Ok(Bytes::from(body))
    }
}

// ====================
// リダイレクト処理
// ====================
//
// 設定されたURLへのHTTPリダイレクトを返します。
// ステータスコード: 301, 302, 303, 307, 308 をサポート
//
// 特殊変数:
// - $request_uri: 元のリクエストURI
// - $host: リクエストのHostヘッダー
// - $path: 元のパス（prefix除去後）
// ====================

/// リダイレクトレスポンスを生成して送信
pub(super) async fn handle_redirect(
    mut tls_stream: ServerTls,
    redirect_url: &str,
    status_code: u16,
    preserve_path: bool,
    req_path: &[u8],
    prefix: &[u8],
    client_wants_close: bool,
    security: &SecurityConfig,
) -> Option<(ServerTls, u16, u64, bool)> {
    // リダイレクト先URLを構築
    let path_str = std::str::from_utf8(req_path).unwrap_or("/");
    let prefix_str = std::str::from_utf8(prefix).unwrap_or("");

    // B-322: `$path` は常に `/` で始める（ルートが `/` のとき `/@evil.com` から `@evil.com` になり、
    // `https://new.example.com$path` が別のホストを指した。F56）
    let final_url =
        crate::http_utils::build_redirect_url(redirect_url, path_str, prefix_str, preserve_path);

    // ステータス行を構築
    let status_line = match status_code {
        301 => "HTTP/1.1 301 Moved Permanently\r\n",
        302 => "HTTP/1.1 302 Found\r\n",
        303 => "HTTP/1.1 303 See Other\r\n",
        307 => "HTTP/1.1 307 Temporary Redirect\r\n",
        308 => "HTTP/1.1 308 Permanent Redirect\r\n",
        _ => "HTTP/1.1 301 Moved Permanently\r\n",
    };

    // レスポンス構築
    let mut response = Vec::with_capacity(256 + final_url.len());
    response.extend_from_slice(status_line.as_bytes());
    response.extend_from_slice(b"Location: ");
    response.extend_from_slice(final_url.as_bytes());
    response.extend_from_slice(b"\r\nContent-Length: 0\r\n");
    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273）
    crate::route_cors::append_h1_lines(&mut response, security);

    if client_wants_close {
        response.extend_from_slice(b"Connection: close\r\n\r\n");
    } else {
        response.extend_from_slice(b"Connection: keep-alive\r\n\r\n");
    }

    // レスポンス送信
    let write_result = timeout(WRITE_TIMEOUT, tls_stream.write_all(response)).await;
    match write_result {
        Ok((Ok(_), _)) => Some((tls_stream, status_code, 0, client_wants_close)),
        _ => None,
    }
}

#[cfg(test)]
mod body_predicate_tests {
    //! 断る・閉じる経路の判定（ソケットも実行器も使わない。B-599 の試験は以前 unix の試験のモジュールにあって、Windows の
    //! nightly の単体試験で走らなかった）
    use super::*;

    /// B-592・B-599: 断って閉じる要求の後ろに未読のバイトが続き得るか（本文の残り・次の要求・長さの決まらない本文）
    #[test]
    fn unread_body_may_follow_sees_the_body_and_pipelined_requests() {
        let h = |list: &[(&str, &str)]| -> Vec<(Bytes, Bytes)> {
            list.iter()
                .map(|(k, v)| {
                    (
                        Bytes::copy_from_slice(k.as_bytes()),
                        Bytes::copy_from_slice(v.as_bytes()),
                    )
                })
                .collect()
        };
        // 本文も次の要求も無い・本文を読み終えている
        assert!(!unread_body_may_follow(&h(&[("Host", "a")]), 0));
        assert!(!unread_body_may_follow(&h(&[("Content-Length", "5")]), 5));
        assert!(!unread_body_may_follow(
            &h(&[("Content-Length", "5"), ("Content-Length", "5")]),
            5
        ));
        // 本文の残り
        assert!(unread_body_may_follow(&h(&[("Content-Length", "5")]), 3));
        // 次の要求（パイプライン）が届いている
        assert!(unread_body_may_follow(&h(&[("Host", "a")]), 10));
        assert!(unread_body_may_follow(&h(&[("Content-Length", "5")]), 8));
        // 長さが決まらない
        assert!(unread_body_may_follow(
            &h(&[("Transfer-Encoding", "chunked")]),
            0
        ));
        assert!(unread_body_may_follow(&h(&[("Content-Length", "x")]), 0));
        assert!(unread_body_may_follow(
            &h(&[("Content-Length", "5"), ("Content-Length", "6")]),
            5
        ));
    }

    /// B-600: 要求の本文の残りがまだ届いていないか（`Content-Length`: 読み切った・足りない、chunked: 終端まで読んだ・
    /// 足りない・トレーラ付き）
    #[test]
    fn request_body_unread_sees_the_rest_of_the_body() {
        // Content-Length
        assert!(!request_body_unread(0, false, b""));
        assert!(!request_body_unread(5, false, b"hello"));
        assert!(request_body_unread(5, false, b"hel"));
        assert!(request_body_unread(5, false, b""));
        // chunked（`initial_body` は要求の処理のループが終端の直後で切った分）
        assert!(!request_body_unread(0, true, b"5\r\nhello\r\n0\r\n\r\n"));
        assert!(!request_body_unread(0, true, b"0\r\n\r\n"));
        assert!(request_body_unread(0, true, b""));
        assert!(request_body_unread(0, true, b"5\r\nhel"));
        assert!(request_body_unread(0, true, b"5\r\nhello\r\n0\r\n"));
        // トレーラ付き: 空行まで読めば読み切った
        assert!(!request_body_unread(
            0,
            true,
            b"5\r\nhello\r\n0\r\nX-Trailer: 1\r\n\r\n"
        ));
        assert!(request_body_unread(
            0,
            true,
            b"5\r\nhello\r\n0\r\nX-Trailer: 1\r\n"
        ));
    }

    /// B-599: 本文の読み捨ての結果の写し方（読み切った: 断らない、上限超過: 413、期限を過ぎて止まった: 408〈B-707 の
    /// 見直し〉、途中で閉じた・形の誤り: 400。
    /// どちらも `Connection: close` の既製の応答）
    #[test]
    fn body_drain_refusal_maps_each_outcome() {
        assert!(body_drain_refusal(BodyDrain::Done).is_none());
        for (drain, status) in [
            (BodyDrain::TooLarge, 413u16),
            (BodyDrain::Stalled, 408),
            (BodyDrain::Failed, 400),
        ] {
            let (resp, got) = body_drain_refusal(drain).unwrap();
            assert_eq!(got, status);
            let head = std::str::from_utf8(resp).unwrap();
            assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{head}");
            assert!(head.contains("\r\nConnection: close\r\n"), "{head}");
        }
    }
}

#[cfg(test)]
mod request_head_ready_tests {
    //! B-626 の見直し: 戻した次の要求を読まずに解析するかの判定（[`has_request_head`]）は、要求の解析（httparse）が完了と
    //! する見出しを取りこぼさない（LF だけの行も）
    use super::*;

    #[test]
    fn has_request_head_agrees_with_the_parser() {
        let complete: [&[u8]; 6] = [
            b"GET / HTTP/1.1\r\nHost: a\r\n\r\n",
            b"GET / HTTP/1.1\nHost: a\n\n",
            b"GET / HTTP/1.1\r\nHost: a\n\r\n",
            b"GET / HTTP/1.1\nHost: a\r\n\n",
            b"GET / HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\n\r\nGET /next",
        ];
        for head in complete {
            let mut storage = [httparse::EMPTY_HEADER; 4];
            let mut req = httparse::Request::new(&mut storage);
            assert!(
                matches!(req.parse(head), Ok(httparse::Status::Complete(_))),
                "{head:?}"
            );
            assert!(has_request_head(head), "{head:?}");
        }
        // 終わりの空行がまだ無い（解析は Partial）
        let partial: [&[u8]; 5] = [
            b"",
            b"GET / HTTP/1.1\r\nHost: a\r\n",
            b"GET / HTTP/1.1\nHost: a\n",
            b"GET / HTTP/1.1\r\nHost: a\r\n\r",
            b"GET / HTTP/1.1\r\nHost: a",
        ];
        for head in partial {
            assert!(!has_request_head(head), "{head:?}");
        }
    }
}

#[cfg(all(test, unix))]
mod b186_overflow_tests {
    //! B-186: 本文を読む経路が本文の終わりより後ろまで読んだ分（次の要求）を呼び出し側へ返すこと。
    //! B-187: ストリーミング受信の本文が Content-Length に届かずに切れたら、受け手に切れたことが見えること。
    use super::*;
    use std::io::Write as _;
    use std::os::unix::io::FromRawFd as _;
    use std::os::unix::net::UnixStream;

    #[cfg(all(veil_rt_uring, target_os = "linux"))]
    fn runtime_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    #[cfg(not(all(veil_rt_uring, target_os = "linux")))]
    fn runtime_available() -> bool {
        true
    }

    /// 片方向へ読まずに溜める量の最大（Wasm のローカル応答の 40KiB の本文と約 2KiB のヘッダ）より十分大きいバッファの大きさ
    const MIN_BUFFER: libc::c_int = 64 * 1024;

    /// (サーバ側の非ブロッキング `TcpStream`, クライアント側の同期 `UnixStream`)
    fn pair() -> (crate::runtime::tcp::TcpStream, UnixStream) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds は 2 要素の有効な配列
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        // B-477: 試験は同じスレッドで本文を先に全部書いてから読む（応答も書き終えてから読む）。AF_UNIX の送受信バッファの
        // 既定が 8KiB の BSD・macOS（Linux は 200KiB ほど）では 20〜40KiB の書き込みが読み手を待って止まるので、両端の
        // バッファを広げる。B-636: BSD は上限を超える値を ENOBUFS で断る（NetBSD の AF_UNIX は約 230KiB まで）ので、断られたら
        // 1/8 ずつ下げて通る最大の値にする（製品の UDP と同じ。B-95）。`MIN_BUFFER` でも断られたら試験が成り立たない
        for fd in fds {
            for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
                let mut size: libc::c_int = 256 * 1024;
                loop {
                    // SAFETY: fd は socketpair が返した有効なソケット。size は c_int を指し長さはその大きさ
                    let rc = unsafe {
                        libc::setsockopt(
                            fd,
                            libc::SOL_SOCKET,
                            opt,
                            &size as *const libc::c_int as *const libc::c_void,
                            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                        )
                    };
                    if rc == 0 {
                        break;
                    }
                    let e = std::io::Error::last_os_error();
                    assert!(
                        e.raw_os_error() == Some(libc::ENOBUFS) && size > MIN_BUFFER,
                        "setsockopt({size}): {e}"
                    );
                    size = (size - size / 8).max(MIN_BUFFER);
                }
            }
        }
        // SAFETY: socketpair が返した有効な fd
        unsafe {
            let fl = libc::fcntl(fds[0], libc::F_GETFL);
            libc::fcntl(fds[0], libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        // SAFETY: socketpair が返した所有 fd をそれぞれ一度だけ所有権移動する
        unsafe {
            (
                crate::runtime::tcp::TcpStream::from_raw_fd(fds[0]),
                UnixStream::from_raw_fd(fds[1]),
            )
        }
    }

    async fn server(stream: crate::runtime::tcp::TcpStream) -> ServerTls {
        #[cfg(veil_ktls)]
        let s = crate::ktls_rustls::accept_plain(stream, None).await;
        #[cfg(not(veil_ktls))]
        let s = crate::simple_tls::accept_plain(stream, None).await;
        s.expect("plain stream")
    }

    const NEXT: &[u8] = b"GET /next HTTP/1.1\r\nHost: a\r\n\r\n";

    /// B-626 の見直し 4: 集約（F-303）で閉じる要求は、閉じる前に読み捨てる印を付ける（閉じる経路が [`CloseDrain`] を
    /// 通る）。割り当てを取れなかった要求には付けず、閉じてはいけない要求は割り当てを取らない
    #[test]
    fn shed_close_marks_the_stream_for_the_drain() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async move {
            let (s, _c) = pair();
            let mut tls = server(s).await;
            assert!(take_shed_close(&mut tls, true, || true));
            assert!(
                tls.take_body_drain(),
                "a connection closed to move it must be drained before it is closed"
            );
            assert!(!take_shed_close(&mut tls, true, || false));
            assert!(!tls.take_body_drain());
            fn must_not_take() -> bool {
                panic!("a request that may not be shed took a quota")
            }
            assert!(!take_shed_close(&mut tls, false, must_not_take));
            assert!(!tls.take_body_drain());
        });
    }

    /// 本文の残りと次の要求を 1 回で書く
    fn send_rest(mut c: &UnixStream, rest: &[u8]) {
        let mut buf = rest.to_vec();
        buf.extend_from_slice(NEXT);
        c.write_all(&buf).unwrap();
    }

    // F-329: 最初の読み取りに全量がある本文だけを取る（足りない・上限超過・不正は今までの経路で読む）
    #[cfg(feature = "wasm")]
    #[test]
    fn body_in_hand_takes_only_complete_bodies() {
        // Content-Length: 全部ある（写さずに移す）・足りない・上限超過
        let mut b = b"hello".to_vec();
        assert_eq!(
            body_in_hand(&mut b, 5, false, false, 100).as_deref(),
            Some(&b"hello"[..])
        );
        assert!(b.is_empty());
        let mut b = b"hel".to_vec();
        assert!(body_in_hand(&mut b, 5, false, false, 100).is_none());
        assert_eq!(b, b"hel");
        let mut b = b"hello".to_vec();
        assert!(body_in_hand(&mut b, 5, false, false, 4).is_none());
        assert_eq!(b, b"hello");
        // chunked: 終端まである（拡張・トレーラ付きも）・空・終端がまだ無い・上限超過・不正
        let mut b = b"5;ext=1\r\nhello\r\n3\r\n!!!\r\n0\r\nx-t: 1\r\n\r\n".to_vec();
        assert_eq!(
            body_in_hand(&mut b, 0, true, true, 100).as_deref(),
            Some(&b"hello!!!"[..])
        );
        assert!(!b.is_empty());
        let mut b = b"0\r\n\r\n".to_vec();
        assert_eq!(
            body_in_hand(&mut b, 0, true, true, 100).as_deref(),
            Some(&b""[..])
        );
        let mut b = b"5\r\nhello\r\n".to_vec();
        assert!(body_in_hand(&mut b, 0, true, false, 100).is_none());
        let mut b = b"5\r\nhello\r\n0\r\n\r\n".to_vec();
        assert!(body_in_hand(&mut b, 0, true, true, 4).is_none());
        let mut b = b"zz\r\nhello\r\n0\r\n\r\n".to_vec();
        assert!(body_in_hand(&mut b, 0, true, true, 100).is_none());
        // 本文の後ろのバイト（呼び出し元が次の要求として切り出していなければ、全量とみなさない）
        let mut b = b"hello!".to_vec();
        assert!(body_in_hand(&mut b, 5, false, false, 100).is_none());
        assert_eq!(b, b"hello!");
        let mut b = b"5\r\nhello\r\n0\r\n\r\nGET".to_vec();
        assert!(body_in_hand(&mut b, 0, true, true, 100).is_none());
        assert_eq!(b, b"5\r\nhello\r\n0\r\n\r\nGET");
    }

    /// クライアントの側に今までに届いたバイト
    #[cfg(feature = "wasm")]
    fn received(mut c: &UnixStream) -> Vec<u8> {
        c.set_nonblocking(true).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match std::io::Read::read(&mut c, &mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        c.set_nonblocking(false).unwrap();
        out
    }

    /// F-330: Wasm のローカル応答は、どの書き方（小さな本文はヘッダと同じバッファ・大きな本文は写さずに scatter-gather・
    /// HEAD・本文の無いステータス・パイプラインの溜め）でも同じバイト列を送る
    #[cfg(feature = "wasm")]
    #[test]
    fn wasm_local_response_sends_the_same_bytes_on_every_path() {
        if !runtime_available() {
            return;
        }
        // `extra` 個の 200 バイトのヘッダを足す（ヘッダの見積もりを超える応答）
        let with_headers = |status: u16, len: usize, extra: usize| crate::wasm::LocalResponse {
            status_code: status,
            headers: std::iter::once((b"content-type".to_vec(), b"text/plain".to_vec()))
                .chain((0..extra).map(|i| (format!("x-h{i}").into_bytes(), vec![b'v'; 200])))
                .collect(),
            body: (0..len).map(|i| b'a' + (i % 26) as u8).collect(),
            close: false,
        };
        let local = move |status: u16, len: usize| with_headers(status, len, 0);
        let expected = wasm_local_response_h1;
        let limit = Duration::from_secs(5);
        crate::runtime::block_on(async move {
            for (status, len, extra, head, close) in [
                (200, 2, 0, false, false),
                (200, API_INLINE_BODY_MAX, 0, false, false),
                (200, API_INLINE_BODY_MAX + 1, 0, false, false),
                (200, 40 * 1024, 0, false, true),
                (200, 40 * 1024, 0, true, false),
                (204, 10, 0, false, false),
                (204, 10 * 1024, 0, false, false),
                (304, 10 * 1024, 0, false, true),
                (404, 0, 0, false, false),
                // ヘッダがプールのバッファ（1 KiB・4 KiB）より大きい
                (200, 2, 2, false, false),
                (200, 2, 8, false, false),
                (200, API_INLINE_BODY_MAX, 30, false, false),
                (200, 40 * 1024, 8, false, true),
            ] {
                let (s, c) = pair();
                let mut tls = server(s).await;
                let mut r = with_headers(status, len, extra);
                let conn = ClientConn::new(close, false);
                let want = expected(&r, head, conn);
                let (size, ok) =
                    write_wasm_local_response_h1(&mut tls, &mut r, head, conn, true, limit).await;
                let case = format!("{status} {len} {extra} {head} {close}");
                assert!(ok, "{case}");
                assert_eq!(size as usize, want.len(), "{case}");
                assert_eq!(received(&c), want, "{case}");
            }
            // 小さな応答を 2 つ溜めて、次の要求の無い 3 つめと一緒に送る
            let (s, c) = pair();
            let mut tls = server(s).await;
            let mut want = Vec::new();
            for (n, hold_next) in [(3, true), (4, true), (5, false)] {
                tls.set_hold_next(hold_next);
                let mut r = local(200, n);
                want.extend_from_slice(&expected(&r, false, ClientConn::default()));
                assert!(
                    write_wasm_local_response_h1(
                        &mut tls,
                        &mut r,
                        false,
                        ClientConn::default(),
                        true,
                        limit
                    )
                    .await
                    .1
                );
                if hold_next {
                    assert!(received(&c).is_empty());
                }
            }
            assert_eq!(received(&c), want);
            // 次の要求が届いていても、大きな本文の応答は溜めずに溜めた分と一緒に送る
            let (s, c) = pair();
            let mut tls = server(s).await;
            tls.set_hold_next(true);
            let mut small = local(200, 5);
            let mut large = local(200, 10 * 1024);
            let want = [
                expected(&small, false, ClientConn::default()),
                expected(&large, false, ClientConn::default()),
            ]
            .concat();
            for r in [&mut small, &mut large] {
                assert!(
                    write_wasm_local_response_h1(
                        &mut tls,
                        r,
                        false,
                        ClientConn::default(),
                        true,
                        limit
                    )
                    .await
                    .1
                );
            }
            assert_eq!(received(&c), want);
            // パイプラインで次の要求が届いていれば溜め、次の応答の前に送る（大きな本文の応答は溜めた分を先に送る。F-322）
            let (s, c) = pair();
            let mut tls = server(s).await;
            tls.set_hold_next(true);
            let mut first = local(200, 5);
            let want_first = expected(&first, false, ClientConn::default());
            assert!(
                write_wasm_local_response_h1(
                    &mut tls,
                    &mut first,
                    false,
                    ClientConn::default(),
                    true,
                    limit
                )
                .await
                .1
            );
            assert!(received(&c).is_empty());
            tls.set_hold_next(false);
            let mut second = local(200, 10 * 1024);
            let want_second = expected(&second, false, ClientConn::default());
            assert!(
                write_wasm_local_response_h1(
                    &mut tls,
                    &mut second,
                    false,
                    ClientConn::default(),
                    true,
                    limit
                )
                .await
                .1
            );
            assert_eq!(received(&c), [want_first, want_second].concat());
            // 溜めない書き方（`hold = false`）は次の要求が届いていても送る
            let (s, c) = pair();
            let mut tls = server(s).await;
            tls.set_hold_next(true);
            let mut r = local(200, 5);
            let want = expected(&r, false, ClientConn::default());
            assert!(
                write_wasm_local_response_h1(
                    &mut tls,
                    &mut r,
                    false,
                    ClientConn::default(),
                    false,
                    limit
                )
                .await
                .1
            );
            assert_eq!(received(&c), want);
        });
    }

    /// B-626: 上流へ中継する本文の転送は、本文の終わり（`Content-Length`）・chunked の終端より後ろまで読めた分（同じ
    /// 読み取りに入った次の要求）を上流へ送らずに呼び出し側へ返す（以前は捨てて接続を続け、次の要求の本文を要求として
    /// 解析していた）。次の要求が届いていなければ何も足さない
    #[test]
    fn transfer_helpers_hand_back_bytes_after_the_body() {
        /// 上流が受けたバイト列（転送の後で上流側を閉じてから読む）
        fn forwarded(up: crate::runtime::tcp::TcpStream, mut peer: UnixStream) -> Vec<u8> {
            use std::io::Read as _;
            drop(up);
            let mut got = Vec::new();
            peer.read_to_end(&mut got).unwrap();
            got
        }
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            // Content-Length: 本文と次の要求が 1 回の読み取りに入る
            let (s, c) = pair();
            let mut client = server(s).await;
            let (mut up, peer) = pair();
            send_rest(&c, b"hello");
            let mut excess = BytesMut::new();
            assert_eq!(
                transfer_exact_bytes(&mut client, &mut up, 5, &mut excess, READ_TIMEOUT).await,
                BodyEnd::Done
            );
            assert_eq!(&excess[..], NEXT);
            assert_eq!(forwarded(up, peer), b"hello");
            // Content-Length: 次の要求が無い
            let (s, mut c) = pair();
            let mut client = server(s).await;
            let (mut up, peer) = pair();
            c.write_all(b"hello").unwrap();
            let mut excess = BytesMut::new();
            assert_eq!(
                transfer_exact_bytes(&mut client, &mut up, 5, &mut excess, READ_TIMEOUT).await,
                BodyEnd::Done
            );
            assert!(excess.is_empty());
            assert_eq!(forwarded(up, peer), b"hello");
            // chunked: 終端と次の要求が 1 回の読み取りに入る（終端までを上流へ送る）
            let (s, c) = pair();
            let mut client = server(s).await;
            let (mut up, peer) = pair();
            send_rest(&c, b"5\r\nhello\r\n0\r\n\r\n");
            let mut excess = BytesMut::new();
            assert_eq!(
                transfer_chunked_body(
                    &mut client,
                    &mut up,
                    b"",
                    0,
                    &mut excess,
                    Duration::from_secs(30)
                )
                .await,
                ChunkedTransferResult::Complete
            );
            assert_eq!(&excess[..], NEXT);
            assert_eq!(forwarded(up, peer), b"5\r\nhello\r\n0\r\n\r\n");
            // chunked: 見出しと一緒に終端まで届いた本文はソケットを読まない（次の要求は呼び出し側が先に切り離している）
            let (s, _c) = pair();
            let mut client = server(s).await;
            let (mut up, peer) = pair();
            let mut excess = BytesMut::new();
            assert_eq!(
                transfer_chunked_body(
                    &mut client,
                    &mut up,
                    b"0\r\n\r\n",
                    0,
                    &mut excess,
                    Duration::from_secs(30)
                )
                .await,
                ChunkedTransferResult::Complete
            );
            assert!(excess.is_empty());
            assert_eq!(forwarded(up, peer), b"0\r\n\r\n");
        });
    }

    /// B-627: 上流へ中継する本文の転送は、どちらの側で終わったかを返す（クライアントが閉じた・形の誤り・上限超え・上流へ
    /// 書けなかった）。以前は送ったバイト数・`Failed` だけで、呼び出し側はどれも上流の失敗の 502 にしていた。止まった本文
    /// （`READ_TIMEOUT`・本文の期限）は E2E（`b627_client_body_failures_are_not_upstream_failures`）で見る
    #[test]
    fn transfer_helpers_report_which_side_ended() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            // Content-Length: クライアントが本文の途中で閉じた
            let (s, mut c) = pair();
            let mut client = server(s).await;
            let (mut up, _peer) = pair();
            c.write_all(b"he").unwrap();
            c.shutdown(std::net::Shutdown::Write).unwrap();
            let mut excess = BytesMut::new();
            assert_eq!(
                transfer_exact_bytes(&mut client, &mut up, 5, &mut excess, READ_TIMEOUT).await,
                BodyEnd::ClientClosed
            );
            // Content-Length: 上流が閉じていて書けない
            let (s, mut c) = pair();
            let mut client = server(s).await;
            let (mut up, peer) = pair();
            drop(peer);
            c.write_all(b"hello").unwrap();
            let mut excess = BytesMut::new();
            assert_eq!(
                transfer_exact_bytes(&mut client, &mut up, 5, &mut excess, READ_TIMEOUT).await,
                BodyEnd::Upstream
            );
            // chunked: クライアントが本文の途中で閉じた
            let (s, mut c) = pair();
            let mut client = server(s).await;
            let (mut up, _peer) = pair();
            c.write_all(b"5\r\nhe").unwrap();
            c.shutdown(std::net::Shutdown::Write).unwrap();
            let mut excess = BytesMut::new();
            let got = transfer_chunked_body(
                &mut client,
                &mut up,
                b"",
                0,
                &mut excess,
                Duration::from_secs(30),
            )
            .await;
            assert_eq!(got, ChunkedTransferResult::Ended(BodyEnd::ClientClosed));
            assert_eq!(got.client_status(), 0);
            // chunked: チャンクの形の誤り（見出しの後に届いた）は 400
            let (s, c) = pair();
            let mut client = server(s).await;
            let (mut up, _peer) = pair();
            send_rest(&c, b"zz\r\n");
            let mut excess = BytesMut::new();
            let got = transfer_chunked_body(
                &mut client,
                &mut up,
                b"",
                0,
                &mut excess,
                Duration::from_secs(30),
            )
            .await;
            assert_eq!(got, ChunkedTransferResult::Invalid);
            assert_eq!(got.client_status(), 400);
            // chunked: 上限を超えた本文は 413
            let (s, c) = pair();
            let mut client = server(s).await;
            let (mut up, _peer) = pair();
            send_rest(&c, b"10\r\n0123456789abcdef\r\n0\r\n\r\n");
            let mut excess = BytesMut::new();
            let got = transfer_chunked_body(
                &mut client,
                &mut up,
                b"",
                8,
                &mut excess,
                Duration::from_secs(30),
            )
            .await;
            assert_eq!(got, ChunkedTransferResult::SizeLimitExceeded);
            assert_eq!(got.client_status(), 413);
            // chunked: 上流が閉じていて書けない
            let (s, c) = pair();
            let mut client = server(s).await;
            let (mut up, peer) = pair();
            drop(peer);
            send_rest(&c, b"5\r\nhello\r\n0\r\n\r\n");
            let mut excess = BytesMut::new();
            assert_eq!(
                transfer_chunked_body(
                    &mut client,
                    &mut up,
                    b"",
                    0,
                    &mut excess,
                    Duration::from_secs(30)
                )
                .await,
                ChunkedTransferResult::Ended(BodyEnd::Upstream)
            );
            // 止まった本文は 408
            assert_eq!(BodyEnd::ClientStalled.client_status(), 408);
        });
    }

    #[test]
    fn drain_request_body_returns_pipelined_bytes() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            // Content-Length
            let (s, c) = pair();
            let mut tls = server(s).await;
            send_rest(&c, b"lo world");
            let mut over = BytesMut::new();
            assert!(matches!(
                drain_request_body(
                    &mut tls,
                    11,
                    false,
                    b"hel",
                    &mut over,
                    READ_TIMEOUT,
                    MAX_BODY_SIZE,
                )
                .await,
                BodyDrain::Done
            ));
            assert_eq!(&over[..], NEXT);
            // chunked（終端が次の要求と同じ読み取りに入る）
            let (s, c) = pair();
            let mut tls = server(s).await;
            send_rest(&c, b"lo\r\n0\r\n\r\n");
            let mut over = BytesMut::new();
            assert!(matches!(
                drain_request_body(
                    &mut tls,
                    0,
                    true,
                    b"5\r\nhel",
                    &mut over,
                    READ_TIMEOUT,
                    MAX_BODY_SIZE,
                )
                .await,
                BodyDrain::Done
            ));
            assert_eq!(&over[..], NEXT);
            // B-599: 上限（MAX_BODY_SIZE）を超える chunked の本文と、壊れたチャンクを区別する（どちらも見出しと
            // 一緒に届いた分で決まり、ソケットからは読まない）
            let (s, _c) = pair();
            let mut tls = server(s).await;
            let mut over = BytesMut::new();
            let over_limit = format!("{:x}\r\n", MAX_BODY_SIZE + 1);
            assert!(matches!(
                drain_request_body(
                    &mut tls,
                    0,
                    true,
                    over_limit.as_bytes(),
                    &mut over,
                    READ_TIMEOUT,
                    MAX_BODY_SIZE,
                )
                .await,
                BodyDrain::TooLarge
            ));
            assert!(matches!(
                drain_request_body(
                    &mut tls,
                    0,
                    true,
                    b"zz\r\n",
                    &mut over,
                    READ_TIMEOUT,
                    MAX_BODY_SIZE,
                )
                .await,
                BodyDrain::Failed
            ));
            assert!(over.is_empty());
            // B-709: chunked の上限は渡した値（ルートの `max_chunked_body_size`）。固定の MAX_BODY_SIZE ではない
            assert!(matches!(
                drain_request_body(&mut tls, 0, true, b"5\r\n", &mut over, READ_TIMEOUT, 4).await,
                BodyDrain::TooLarge
            ));
            // B-707 の見直し: 止まった本文は、渡した期限（ルートの `client_body_timeout_secs`）で `Stalled`（408）。
            // 固定の READ_TIMEOUT（30 秒）を待たない（Content-Length・chunked の両方）
            const IDLE: Duration = Duration::from_millis(300);
            let stalls = [(11usize, false, &b"hel"[..]), (0, true, &b"5\r\nhel"[..])];
            for (len, chunked, head) in stalls {
                let (s, _c) = pair();
                let mut tls = server(s).await;
                let started = std::time::Instant::now();
                assert!(matches!(
                    drain_request_body(
                        &mut tls,
                        len,
                        chunked,
                        head,
                        &mut over,
                        IDLE,
                        MAX_BODY_SIZE,
                    )
                    .await,
                    BodyDrain::Stalled
                ));
                let took = started.elapsed();
                assert!(
                    took >= IDLE / 2 && took < Duration::from_secs(5),
                    "chunked={chunked}: {took:?}"
                );
            }
        });
    }

    /// B-372: 本文の上限が数えないフレーミング（チャンク拡張・トレーラ・サイズの先頭の 0）で溜め続けない。
    /// 修正前はフレーミングごと溜めてから復号していて、どれも本文の上限に届かないまま溜まり続けた
    #[cfg(any(feature = "handler", feature = "wasm"))]
    #[test]
    fn read_full_request_body_bounds_chunked_framing() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let mut ext = b"1;".to_vec();
            ext.extend_from_slice(&[b'a'; 20 * 1024]);
            ext.extend_from_slice(b"\r\nx\r\n0\r\n\r\n");
            let mut trailers = b"0\r\n".to_vec();
            for _ in 0..1024 {
                trailers.extend_from_slice(b"X-Pad: aaaaaaaaaaaaaaaaaaaa\r\n");
            }
            trailers.extend_from_slice(b"\r\n");
            let mut zeros = vec![b'0'; 100];
            zeros.extend_from_slice(b"1\r\nx\r\n0\r\n\r\n");
            for case in [ext, trailers, zeros] {
                let (s, c) = pair();
                let mut tls = server(s).await;
                send_rest(&c, &case);
                let mut over = BytesMut::new();
                let r =
                    read_full_request_body(&mut tls, 0, true, b"", 1024, &mut over, READ_TIMEOUT)
                        .await;
                assert_eq!(r.err(), Some(400));
            }
            // 1 バイトずつのチャンク（データよりフレーミングが多い）も上限の範囲なら読める。溜めるのはデータだけ
            let mut small = Vec::new();
            for _ in 0..512 {
                small.extend_from_slice(b"1;e=v\r\nx\r\n");
            }
            small.extend_from_slice(b"0\r\nX-T: 1\r\n\r\n");
            let (s, c) = pair();
            let mut tls = server(s).await;
            send_rest(&c, &small);
            let mut over = BytesMut::new();
            let body =
                read_full_request_body(&mut tls, 0, true, b"", 1024, &mut over, READ_TIMEOUT)
                    .await
                    .unwrap();
            assert_eq!(&body[..], &[b'x'; 512][..]);
            assert_eq!(&over[..], NEXT);
        });
    }

    #[cfg(any(feature = "handler", feature = "wasm"))]
    #[test]
    fn read_full_request_body_returns_pipelined_bytes() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let (s, c) = pair();
            let mut tls = server(s).await;
            send_rest(&c, b"lo world");
            let mut over = BytesMut::new();
            let body =
                read_full_request_body(&mut tls, 11, false, b"hel", 1024, &mut over, READ_TIMEOUT)
                    .await
                    .unwrap();
            assert_eq!(&body[..], b"hello world");
            assert_eq!(&over[..], NEXT);
            let (s, c) = pair();
            let mut tls = server(s).await;
            send_rest(&c, b"lo\r\n0\r\n\r\n");
            let mut over = BytesMut::new();
            let body = read_full_request_body(
                &mut tls,
                0,
                true,
                b"5\r\nhel",
                1024,
                &mut over,
                READ_TIMEOUT,
            )
            .await
            .unwrap();
            assert_eq!(&body[..], b"hello");
            assert_eq!(&over[..], NEXT);
        });
    }

    #[cfg(feature = "handler")]
    #[test]
    fn pump_api_body_returns_pipelined_bytes_and_reports_abort() {
        use futures::StreamExt;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let (s, c) = pair();
            let mut tls = server(s).await;
            send_rest(&c, b"lo world");
            let (tx, slot) = crate::api::stream::request_body_channel(8);
            let mut rx = slot.lock().unwrap().take().unwrap();
            let mut over = BytesMut::new();
            let first = Some(Bytes::from_static(b"hel"));
            assert!(pump_api_body(&mut tls, 11, first, tx, &mut over, READ_TIMEOUT).await);
            let mut got = Vec::new();
            while let Some(b) = rx.next().await {
                got.extend_from_slice(&b);
            }
            assert_eq!(&got[..], b"hello world");
            assert!(!rx.is_aborted());
            assert_eq!(&over[..], NEXT);

            // Content-Length に届かずに切れた
            let (s, mut c) = pair();
            let mut tls = server(s).await;
            c.write_all(b"lo").unwrap();
            c.shutdown(std::net::Shutdown::Write).unwrap();
            let (tx, slot) = crate::api::stream::request_body_channel(8);
            let mut rx = slot.lock().unwrap().take().unwrap();
            let mut over = BytesMut::new();
            let first = Some(Bytes::from_static(b"hel"));
            assert!(!pump_api_body(&mut tls, 11, first, tx, &mut over, READ_TIMEOUT).await);
            let mut got = Vec::new();
            while let Some(b) = rx.next().await {
                got.extend_from_slice(&b);
            }
            assert_eq!(&got[..], b"hello");
            assert!(rx.is_aborted());
            drop(c);
        });
    }

    /// F-315: chunked の要求本文も、読みながら枠を解いてハンドラへ届いた順に渡す。最初の断片は残りを待たずに届き、
    /// 本文の後ろの次の要求（パイプライン）は `overflow` へ戻る
    #[cfg(feature = "handler")]
    #[test]
    fn pump_api_chunked_body_streams_pieces_in_arrival_order() {
        use futures::StreamExt;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let (s, c) = pair();
            let mut tls = server(s).await;
            let (tx, slot) = crate::api::stream::request_body_channel(8);
            let mut rx = slot.lock().unwrap().take().unwrap();
            let mut over = BytesMut::new();
            // 見出しと一緒に届いた分（1 つ目のチャンクと 2 つ目の途中）
            let pump = pump_api_chunked_body(
                &mut tls,
                b"5\r\nhello\r\n6\r\n wo",
                tx,
                &mut over,
                READ_TIMEOUT,
            );
            let consume = async {
                // 残りを送る前に、届いた分が断片として渡る
                assert_eq!(rx.next().await.as_deref(), Some(&b"hello wo"[..]));
                send_rest(&c, b"rld\r\n3;ext=1\r\n!!!\r\n0\r\nx-trailer: 1\r\n\r\n");
                let mut rest = Vec::new();
                while let Some(b) = rx.next().await {
                    rest.extend_from_slice(&b);
                }
                rest
            };
            let (done, rest) = futures::future::join(pump, consume).await;
            assert!(done);
            assert_eq!(&rest[..], b"rld!!!");
            assert!(!rx.is_aborted());
            assert_eq!(&over[..], NEXT);
        });
    }

    /// F-315: 枠が壊れた・終端のチャンクの前に切れた chunked の本文は、途中で切れた終わり（`is_aborted`）になる
    #[cfg(feature = "handler")]
    #[test]
    fn pump_api_chunked_body_aborts_on_broken_or_cut_body() {
        use futures::StreamExt;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            // 大きさの行が 16 進でない
            let (s, mut c) = pair();
            let mut tls = server(s).await;
            c.write_all(b"zz\r\nhello\r\n0\r\n\r\n").unwrap();
            let (tx, slot) = crate::api::stream::request_body_channel(8);
            let mut rx = slot.lock().unwrap().take().unwrap();
            let mut over = BytesMut::new();
            assert!(
                !pump_api_chunked_body(&mut tls, b"5\r\nhello\r\n", tx, &mut over, READ_TIMEOUT)
                    .await
            );
            let mut got = Vec::new();
            while let Some(b) = rx.next().await {
                got.extend_from_slice(&b);
            }
            assert_eq!(&got[..], b"hello");
            assert!(rx.is_aborted());

            // 終端のチャンクの前に切れた
            let (s, mut c) = pair();
            let mut tls = server(s).await;
            c.write_all(b"3\r\nabc\r\n").unwrap();
            c.shutdown(std::net::Shutdown::Write).unwrap();
            let (tx, slot) = crate::api::stream::request_body_channel(8);
            let mut rx = slot.lock().unwrap().take().unwrap();
            let mut over = BytesMut::new();
            assert!(!pump_api_chunked_body(&mut tls, b"", tx, &mut over, READ_TIMEOUT).await);
            let mut got = Vec::new();
            while let Some(b) = rx.next().await {
                got.extend_from_slice(&b);
            }
            assert_eq!(&got[..], b"abc");
            assert!(rx.is_aborted());
            drop(c);
        });
    }

    /// B-697・B-707: HTTP/1.1 の要求の本文を読む全部の経路（上流への中継の `transfer_exact_bytes`・`transfer_chunked_body`、
    /// h2c の上流・Proxy-Wasm の要求本文の段・ハンドラの `read_full_request_body`、ストリーミング受信のハンドラの
    /// `pump_api_body`・`pump_api_chunked_body`）は、ルートの本文の期限（[`body_idle_timeout`]）をクライアントの読み取りの
    /// 待ちごとに掛ける（届けば数え直す）。期限より長くかかっても、期限より短い間隔で届き続ける本文は終わりまで読み、止まった
    /// 本文は期限の後に止まった終わり（`ClientStalled`・408・中断）にする。以前は `transfer_chunked_body` が読み始めからの全体の
    /// 期限、ほかは固定の `READ_TIMEOUT`（30 秒。止まった本文はその後に 400）。0 はルートの値なし（`READ_TIMEOUT`）で、大きすぎる
    /// 値でもタイマーを作れる（時刻に足して溢れない）
    #[test]
    fn b707_body_readers_use_an_idle_timeout() {
        assert_eq!(body_idle_timeout(0), READ_TIMEOUT);
        assert_eq!(body_idle_timeout(7), Duration::from_secs(7));
        assert!(body_idle_timeout(u64::MAX) >= Duration::from_secs(50 * 365 * 24 * 3600));
        // 大きすぎる値でもタイマーを作れる
        drop(crate::runtime::time::sleep(body_idle_timeout(u64::MAX)));
        if !runtime_available() {
            return;
        }
        // B-808: 期限は読み取りごと（合計でない）を見るので、期限は延ばさない。書くスレッドの寝過ごしの余裕（1.25 秒）の
        // 半分以上の止まりを見た試行だけやり直す
        crate::test_timing::retry_on_stall(Duration::from_millis(600), b707_idle_timeout_cases);
    }

    /// [`b707_body_readers_use_an_idle_timeout`] の 1 回分（ソケット・書くスレッド・実行器を毎回作る）
    #[allow(clippy::disallowed_methods)] // 試験: 本文を少しずつ書く相手のスレッドで眠る
    fn b707_idle_timeout_cases() {
        // 書く間隔（`GAP`）と期限（`IDLE`）の差を大きく取る: 書くスレッドが 1 回で 1.25 秒寝過ごしても期限に届かない
        // （以前は 400ms と 150ms で、負荷 12 の機械の FreeBSD のゲストで試験の起動が重なったときに、書くスレッドが 250ms
        // 以上寝過ごして Content-Length の本文が止まった終わりになった）。小さな場合はそれぞれ自分のソケットの組と書くスレッドを
        // 持ち、1 つの実行器で並べて走らせる（全体で約 2 秒）
        const IDLE: Duration = Duration::from_millis(1500);
        const GAP: Duration = Duration::from_millis(250);
        /// 書く回数（`PIECES` × `GAP` は `IDLE` より長い）
        const PIECES: usize = 7;
        /// `Content-Length` の本文の長さ（5 バイトを `PIECES` 回）
        const LEN: usize = 5 * PIECES;
        /// `pieces` を `GAP` おきに書く（書き終えても閉じない）
        fn trickle(
            c: &UnixStream,
            pieces: Vec<&'static [u8]>,
        ) -> std::thread::JoinHandle<UnixStream> {
            let mut c = c.try_clone().unwrap();
            std::thread::spawn(move || {
                for p in pieces {
                    std::thread::sleep(GAP);
                    c.write_all(p).unwrap();
                }
                c
            })
        }
        /// 止まった本文の終わりが、期限の後・`READ_TIMEOUT`（30 秒）よりずっと前に来たか
        fn stalled_in_time(started: std::time::Instant) -> bool {
            let e = started.elapsed();
            e >= IDLE / 2 && e < Duration::from_secs(10)
        }
        type Case = std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<std::thread::JoinHandle<UnixStream>>>>,
        >;
        // 7 回 × 250ms（期限より長い）。`Content-Length: 35` と、6 つのチャンクと終端
        let length: Vec<&'static [u8]> = vec![&b"aaaaa"[..]; PIECES];
        let mut chunks: Vec<&'static [u8]> = vec![&b"1\r\na\r\n"[..]; PIECES - 1];
        chunks.push(b"0\r\n\r\n");
        let mut cases: Vec<Case> = Vec::new();

        // 上流への中継（Content-Length）
        let pieces = length.clone();
        cases.push(Box::pin(async move {
            let (s, c) = pair();
            let mut client = server(s).await;
            let (mut up, _peer) = pair();
            let mut excess = BytesMut::new();
            let started = std::time::Instant::now();
            let writer = trickle(&c, pieces);
            assert_eq!(
                transfer_exact_bytes(&mut client, &mut up, LEN, &mut excess, IDLE).await,
                BodyEnd::Done
            );
            assert!(started.elapsed() > IDLE);
            Some(writer)
        }));
        cases.push(Box::pin(async move {
            let (s, mut c) = pair();
            let mut client = server(s).await;
            let (mut up, _peer) = pair();
            let mut excess = BytesMut::new();
            c.write_all(b"abc").unwrap();
            let started = std::time::Instant::now();
            assert_eq!(
                transfer_exact_bytes(&mut client, &mut up, LEN, &mut excess, IDLE).await,
                BodyEnd::ClientStalled
            );
            assert!(stalled_in_time(started), "{:?}", started.elapsed());
            None
        }));

        // 上流への中継（chunked）
        let pieces = chunks.clone();
        cases.push(Box::pin(async move {
            let (s, c) = pair();
            let mut client = server(s).await;
            let (mut up, _peer) = pair();
            let mut excess = BytesMut::new();
            let started = std::time::Instant::now();
            let writer = trickle(&c, pieces);
            assert!(matches!(
                transfer_chunked_body(&mut client, &mut up, b"", 0, &mut excess, IDLE).await,
                ChunkedTransferResult::Complete
            ));
            assert!(started.elapsed() > IDLE);
            Some(writer)
        }));
        cases.push(Box::pin(async move {
            let (s, mut c) = pair();
            let mut client = server(s).await;
            let (mut up, _peer) = pair();
            let mut excess = BytesMut::new();
            c.write_all(b"1\r\na\r\n").unwrap();
            let started = std::time::Instant::now();
            assert!(matches!(
                transfer_chunked_body(&mut client, &mut up, b"", 0, &mut excess, IDLE).await,
                ChunkedTransferResult::Ended(BodyEnd::ClientStalled)
            ));
            assert!(stalled_in_time(started), "{:?}", started.elapsed());
            assert!(excess.is_empty());
            None
        }));

        // h2c の上流・Proxy-Wasm の要求本文の段・ハンドラ（止まった本文は 408）
        #[cfg(any(feature = "handler", feature = "wasm", feature = "http2"))]
        for chunked in [false, true] {
            let stalled: &[u8] = if chunked { b"1\r\na\r\n" } else { b"abc" };
            let pieces = if chunked {
                chunks.clone()
            } else {
                length.clone()
            };
            cases.push(Box::pin(async move {
                let (s, c) = pair();
                let mut tls = server(s).await;
                let mut over = BytesMut::new();
                let writer = trickle(&c, pieces);
                let body =
                    read_full_request_body(&mut tls, LEN, chunked, b"", 1024, &mut over, IDLE)
                        .await
                        .unwrap();
                assert_eq!(body.len(), if chunked { PIECES - 1 } else { LEN });
                Some(writer)
            }));
            cases.push(Box::pin(async move {
                let (s, mut c) = pair();
                let mut tls = server(s).await;
                let mut over = BytesMut::new();
                c.write_all(stalled).unwrap();
                let started = std::time::Instant::now();
                let r = read_full_request_body(&mut tls, LEN, chunked, b"", 1024, &mut over, IDLE)
                    .await;
                assert_eq!(r.err(), Some(408), "chunked = {chunked}");
                assert!(stalled_in_time(started), "{:?}", started.elapsed());
                None
            }));
        }

        // ストリーミング受信のハンドラ（止まった本文は中断）
        #[cfg(feature = "handler")]
        for chunked in [false, true] {
            use futures::StreamExt;
            let stalled: &[u8] = if chunked { b"1\r\na\r\n" } else { b"abc" };
            let pieces = if chunked {
                chunks.clone()
            } else {
                length.clone()
            };
            cases.push(Box::pin(async move {
                let (s, c) = pair();
                let mut tls = server(s).await;
                let mut over = BytesMut::new();
                let (tx, slot) = crate::api::stream::request_body_channel(8);
                let mut rx = slot.lock().unwrap().take().unwrap();
                let writer = trickle(&c, pieces);
                let pump = async {
                    if chunked {
                        pump_api_chunked_body(&mut tls, b"", tx, &mut over, IDLE).await
                    } else {
                        pump_api_body(&mut tls, LEN, None, tx, &mut over, IDLE).await
                    }
                };
                // 受け手は並べて読む（チャネルの容量を超える断片でも、送り手が待ち続けない）
                let consume = async {
                    let mut got = Vec::new();
                    while let Some(b) = rx.next().await {
                        got.extend_from_slice(&b);
                    }
                    got
                };
                let (done, got) = futures::future::join(pump, consume).await;
                assert!(done, "chunked = {chunked}");
                assert_eq!(got.len(), if chunked { PIECES - 1 } else { LEN });
                assert!(!rx.is_aborted());
                Some(writer)
            }));
            cases.push(Box::pin(async move {
                let (s, mut c) = pair();
                let mut tls = server(s).await;
                let mut over = BytesMut::new();
                c.write_all(stalled).unwrap();
                let (tx, slot) = crate::api::stream::request_body_channel(8);
                let mut rx = slot.lock().unwrap().take().unwrap();
                let started = std::time::Instant::now();
                let done = if chunked {
                    pump_api_chunked_body(&mut tls, b"", tx, &mut over, IDLE).await
                } else {
                    pump_api_body(&mut tls, LEN, None, tx, &mut over, IDLE).await
                };
                assert!(!done, "chunked = {chunked}");
                assert!(stalled_in_time(started), "{:?}", started.elapsed());
                while rx.next().await.is_some() {}
                assert!(rx.is_aborted());
                None
            }));
        }

        let started = std::time::Instant::now();
        let writers = crate::runtime::block_on(futures::future::join_all(cases));
        // 並べて走らせた: 全体は書く時間（`PIECES` × `GAP`）に近い（一つずつなら場合の数を掛けた長さ）
        eprintln!("b707: {} cases in {:?}", writers.len(), started.elapsed());
        for writer in writers.into_iter().flatten() {
            let _ = writer.join();
        }
    }
}

#[cfg(all(test, feature = "wasm"))]
mod b188_wasm_local_response_tests {
    use super::*;

    /// 閉じるかだけを指定した HTTP/1.1 の応答
    fn wasm_local_response_h1(r: &crate::wasm::LocalResponse, head: bool, close: bool) -> Vec<u8> {
        super::wasm_local_response_h1(r, head, ClientConn::new(close, false))
    }

    fn resp(status: u16) -> crate::wasm::LocalResponse {
        crate::wasm::LocalResponse {
            status_code: status,
            headers: vec![(b"x-a".to_vec(), b"1".to_vec())],
            body: b"hello".to_vec(),
            close: false,
        }
    }

    #[test]
    fn status_line_and_supplied_length() {
        let out = String::from_utf8(wasm_local_response_h1(&resp(404), false, false)).unwrap();
        assert_eq!(
            out,
            "HTTP/1.1 404 Not Found\r\nx-a: 1\r\nContent-Length: 5\r\n\r\nhello"
        );
        // B-736: モジュールの content-length は使わず、送る本文から 1 つ書く（ホストは捨てているが、通らない値でも同じ）
        for len in ["5", "3", "99"] {
            let mut r = resp(200);
            r.headers
                .push((b"content-length".to_vec(), len.as_bytes().to_vec()));
            let out = String::from_utf8(wasm_local_response_h1(&r, false, false)).unwrap();
            assert_eq!(
                out, "HTTP/1.1 200 OK\r\nx-a: 1\r\nContent-Length: 5\r\n\r\nhello",
                "{len}"
            );
        }
    }

    /// B-598: HTTP/1.0 で続ける接続の応答は、モジュールの `Connection` に依らず `keep-alive` を 1 つ書く
    #[test]
    fn b598_http10_local_response_says_keep_alive() {
        let mut r = resp(200);
        r.headers
            .push((b"connection".to_vec(), b"keep-alive".to_vec()));
        for (close, want) in [(false, "keep-alive"), (true, "close")] {
            let out = super::wasm_local_response_h1(&r, false, ClientConn::new(close, true));
            let out = String::from_utf8(out).unwrap();
            assert_eq!(
                out,
                format!(
                    "HTTP/1.1 200 OK\r\nx-a: 1\r\nConnection: {want}\r\n\
                     Content-Length: 5\r\n\r\nhello"
                )
            );
        }
    }

    #[test]
    fn head_and_bodyless_statuses_have_no_body() {
        let get = String::from_utf8(wasm_local_response_h1(&resp(200), false, false)).unwrap();
        assert!(get.ends_with("Content-Length: 5\r\n\r\nhello"), "{get}");
        // HEAD: GET と同じヘッダで本文なし
        let head = String::from_utf8(wasm_local_response_h1(&resp(200), true, false)).unwrap();
        assert!(head.ends_with("Content-Length: 5\r\n\r\n"), "{head}");
        for st in [204, 304, 103] {
            let r = String::from_utf8(wasm_local_response_h1(&resp(st), false, false)).unwrap();
            assert!(r.ends_with("x-a: 1\r\n\r\n"), "{st}: {r}");
            assert!(!r.contains("Content-Length"), "{st}: {r}");
        }
    }

    /// 応答の後に閉じるときは `Connection: close` を付け、モジュールの `Connection`・`Keep-Alive` は付けない（B-499）
    #[test]
    fn closing_response_says_connection_close() {
        let mut r = resp(200);
        r.headers
            .push((b"Connection".to_vec(), b"keep-alive".to_vec()));
        r.headers
            .push((b"keep-alive".to_vec(), b"timeout=5".to_vec()));
        let out = String::from_utf8(wasm_local_response_h1(&r, false, true)).unwrap();
        assert!(out.contains("\r\nConnection: close\r\n"), "{out}");
        assert!(!out.contains("keep-alive"), "{out}");
        assert!(out.ends_with("Content-Length: 5\r\n\r\nhello"), "{out}");
        // 続けるときはモジュールのヘッダのまま
        let keep = String::from_utf8(wasm_local_response_h1(&r, false, false)).unwrap();
        assert!(keep.contains("Connection: keep-alive"), "{keep}");
        assert!(!keep.contains("Connection: close"), "{keep}");
        // B-736: モジュールが閉じるよう求めた応答（ホストが `connection: close` を印にしたもの）も `Connection: close` を
        // 1 つ書く
        let mut asked = resp(200);
        asked.close = true;
        for close in [false, true] {
            let out = String::from_utf8(wasm_local_response_h1(&asked, false, close)).unwrap();
            assert_eq!(
                out.matches("Connection: close").count(),
                1,
                "{close}: {out}"
            );
            assert!(
                out.ends_with("Content-Length: 5\r\n\r\nhello"),
                "{close}: {out}"
            );
        }
    }
}

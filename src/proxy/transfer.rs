//! 転送のヘルパー（ジェネリック版・kTLS + splice のゼロコピー転送）
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// 転送ヘルパー関数（ジェネリック版）
// ====================

/// 本文の終わりより後ろまで読めた分（同じ読み取りに入ったパイプラインの次の要求）を、呼び出し側へ返す蓄積に足す（B-626）。
/// 本文を中継する転送の `poll` に展開させない（まれな枝。B-602 の見直しの A4）
#[cold]
#[inline(never)]
fn keep_pipelined(excess: &mut BytesMut, bytes: &[u8]) {
    excess.extend_from_slice(bytes);
}

/// 要求の本文の 1 回の読み取りの待ちの期限（ルートの `client_body_timeout_secs`。B-697・B-707）。本文の期限は「本文が
/// 届かなくなってから」の期限（HTTP/2・HTTP/3・利用者の文書と同じ。nginx の `client_body_timeout` と同じ意味）で、クライアント
/// の読み取りの待ちごとに掛ける（データが届けば次の待ちで数え直す）。上流への書き込みの待ちには掛けない（`WRITE_TIMEOUT`。
/// 上流の失敗の 502）。
///
/// 0 はルートの値なし（`READ_TIMEOUT`。HTTP/2 が接続の既定へ戻り、HTTP/3 が見張らないのと同じく、すぐの 408 にしない）。
/// 大きすぎる値は [`BODY_IDLE_MAX`] に抑える（タイマーを作るときに時刻へ足して溢れない。秒の値をそのまま足すと 2^63 秒を
/// 超える値で panic する）
#[inline]
pub(super) fn body_idle_timeout(secs: u64) -> Duration {
    if secs == 0 {
        READ_TIMEOUT
    } else {
        Duration::from_secs(secs).min(BODY_IDLE_MAX)
    }
}

/// [`body_idle_timeout`] の上限（約 100 年。これより長い待ちは「期限なし」と区別しない）
const BODY_IDLE_MAX: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// 要求の本文の中継の終わり（[`transfer_exact_bytes`]・[`transfer_chunked_body`]・splice の経路。B-627: どちらの側で
/// 終わったかを返す。以前は送ったバイト数・`Failed` だけを返し、クライアントが閉じた・止まった本文と上流へ書けなかった本文を
/// 見分けず、どれも上流の失敗の 502 にしていた）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BodyEnd {
    /// 本文を終わりまで上流へ送った
    Done,
    /// クライアントが本文の途中で閉じた（EOF・読み取りの誤り）。応答は書かない
    ClientClosed,
    /// クライアントの本文が止まった（1 回の読み取りの待ちが本文の期限〈[`body_idle_timeout`]〉を越えた）。408
    ClientStalled,
    /// 上流へ書けなかった、または本文の途中で上流の早い応答か切断に気づいた（B-911）。呼び出し側は、上流の応答があれば
    /// 中継し、無ければ上流の側の失敗の 502
    Upstream,
}

impl BodyEnd {
    /// クライアントの側の終わりに返すステータス（[`Relay::Client`]。閉じたクライアントは 0 = 応答なし）
    #[inline]
    pub(super) fn client_status(self) -> u16 {
        match self {
            BodyEnd::ClientStalled => 408,
            _ => 0,
        }
    }
}

/// 正確なバイト数を転送
///
/// `remaining` より後ろまで読めた分（同じ読み取りに入ったパイプラインの次の要求）は上流へ送らず、`excess` の後ろに
/// 足す（呼び出し側が次の要求として扱う。B-626: 以前は捨てて接続を続け、次の要求の本文を要求として解析していた）。
/// 戻り値は本文がどちらの側で終わったか（B-627。以前は送ったバイト数を返し、短いときにどちらの側かを見分けなかった）。
///
/// `idle` はクライアントの読み取りの待ちごとの期限（[`body_idle_timeout`]。届けば数え直す）。切れたら `ClientStalled`（408）。
/// 上流への書き込みの待ちは `WRITE_TIMEOUT` で、切れたら `Upstream`（502）。B-707: 以前は呼び出し側が中継の全体を本文の
/// 期限で包み、本文が届き続けている長いアップロードも 408 で切り、上流が読まなくなった本文もクライアントの 408 にした
pub(super) async fn transfer_exact_bytes<R: AsyncReader, W: AsyncWriter>(
    reader: &mut R,
    writer: &mut W,
    mut remaining: usize,
    excess: &mut BytesMut,
    idle: Duration,
) -> BodyEnd {
    while remaining > 0 {
        let buf = buf_get();
        // B-911: 待つ間も、上流の早い応答と切断を見る（`writer` が上流のとき）
        let read_result = timeout(
            idle,
            read_or_early_reply(std::pin::pin!(reader.read_buf(buf)), writer),
        )
        .await;

        let (res, mut returned_buf) = match read_result {
            Ok(Some(result)) => result,
            Ok(None) => return BodyEnd::Upstream,
            Err(_) => return BodyEnd::ClientStalled,
        };

        let n = match res {
            Ok(0) => {
                buf_put(returned_buf);
                return BodyEnd::ClientClosed;
            }
            Ok(n) => n,
            Err(_) => {
                buf_put(returned_buf);
                return BodyEnd::ClientClosed;
            }
        };

        // SafeReadBuffer の有効長を設定して書き込み用Vecに変換
        returned_buf.set_valid_len(n);
        // B-626: 本文の終わりより後ろは次の要求（呼び出し側へ返す）。本文の途中の読み取りは比較 1 つだけ（以前の
        // `n.min(remaining)` と同じ）
        let n = if n > remaining {
            keep_pipelined(excess, &returned_buf.as_valid_slice()[remaining..]);
            returned_buf.set_valid_len(remaining);
            remaining
        } else {
            n
        };
        let write_buf = returned_buf.into_truncated();

        let write_result = timeout(WRITE_TIMEOUT, writer.write_buf(write_buf)).await;
        match write_result {
            Ok((Ok(_), returned)) => {
                buf_put_vec(returned);
            }
            Ok((Err(_), returned)) => {
                buf_put_vec(returned);
                return BodyEnd::Upstream;
            }
            Err(_) => return BodyEnd::Upstream,
        }

        remaining -= n;
    }

    BodyEnd::Done
}

// ====================
// kTLS + splice(2) によるゼロコピー転送（Linux 固有）
// ====================
//
// kTLS が有効な場合、splice(2) を使用してカーネル空間で直接
// データを転送します。これにより、ボディ転送時にユーザー空間への
// コピーが完全に不要になります。
//
// ## 実装状況
//
// - **ファイル送信（sendfile）**: kTLS有効時にゼロコピー対応 ✅
// - **プロキシ転送（splice）**: kTLS有効時 + Content-Length で対応 ✅
//
// ## プロキシ転送でのsplice使用
//
// libc::read/write を直接使用し、ランタイムの所有権ベース I/O を回避。
// 非同期待機は TcpStream::readable()/writable() を使用。
//
// ### 対応状況
// - Content-Length 転送: splice(2) でゼロコピー ✅
// - Chunked 転送: 通常転送（終端検出が必要なため）
//
// ## splice(2) の転送フロー
//
// [リクエスト] クライアント(kTLS) → splice → バックエンド(TCP)
//   1. ヘッダー: raw_read で読み取り → パース → raw_write で送信
//   2. ボディ: splice(2) でゼロコピー転送
//
// [レスポンス] バックエンド(TCP) → splice → クライアント(kTLS)
//   1. ヘッダー: raw_read で読み取り → パース → raw_write で送信
//   2. ボディ: splice(2) でゼロコピー転送
//
// 注意: splice(2) は少なくとも一方のFDがパイプである必要があります。
// ====================

/// Chunkedボディ転送の結果
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum ChunkedTransferResult {
    /// 転送完了
    Complete,
    /// 本文の途中で終わった（どちらの側か。B-627: 以前は `Failed` 1 つで、クライアントが閉じた・止まった本文も上流の失敗の
    /// 502 にしていた）。`Done` は入らない
    Ended(BodyEnd),
    /// サイズ制限超過（DoS対策）
    SizeLimitExceeded,
    /// フレーミングが RFC 9112 §7.1 に合わない（厳格な解析。要求の密輸の防止）
    Invalid,
}

impl ChunkedTransferResult {
    /// クライアントの側の終わりに返すステータス（[`Relay::Client`]。形の誤りは 400、上限超えは 413、止まった本文は 408、
    /// 閉じたクライアントは 0 = 応答なし）。`Complete`・上流の失敗では呼ばない
    #[inline]
    pub(super) fn client_status(self) -> u16 {
        match self {
            ChunkedTransferResult::Invalid => 400,
            ChunkedTransferResult::SizeLimitExceeded => 413,
            ChunkedTransferResult::Ended(end) => end.client_status(),
            ChunkedTransferResult::Complete => 0,
        }
    }
}

/// Chunkedボディを転送（ステートマシンベース）
///
/// RFC 7230準拠のChunkedDecoderを使用して、トレーラーの有無に
/// かかわらず正確に終端を検出します。
///
/// DoS対策として、max_body_size を超えた場合は転送を中止します。
///
/// `initial_body` もここで上流へ送る（呼び出し側は送らない）。上限・フレーミングを見てから送るので、上限を超える
/// 本文・不正な本文は 1 バイトも上流へ送らない（B-555）。`SizeLimitExceeded` のとき、クライアントへはまだ何も
/// 書いていない（呼び出し側が `forward::answer_client_body_end` で 413 を返す。B-627）。
///
/// 見出しと一緒に届かなかった本文の読み取りの待ちごとに `idle`（ルートの `client_body_timeout_secs`。[`body_idle_timeout`]）を
/// 掛け、切れたら `Ended(ClientStalled)`（408）にする。`Content-Length` の本文（[`transfer_exact_bytes`]）と同じ「本文が届かなく
/// なってから」の期限（B-697: 以前は固定の `READ_TIMEOUT` で、ルートの値が効かなかった）。見出しと一緒に揃った本文には
/// タイマーを作らない。上流への書き込みの待ちは `WRITE_TIMEOUT`（`Ended(Upstream)`。502）。
///
/// # Arguments
/// * `reader` - 読み取り元ストリーム
/// * `writer` - 書き込み先ストリーム
/// * `initial_body` - 初期ボディデータ（ヘッダー後に既に読み取り済みのデータ）
/// * `max_body_size` - 最大許容ボディサイズ（0の場合は制限なし）
/// * `excess` - 終端より後ろまで読めた分（同じ読み取りに入ったパイプラインの次の要求）を足す先（B-626）
/// * `idle` - クライアントの読み取りの待ちごとの期限（B-697・B-707）
pub(super) async fn transfer_chunked_body<R: AsyncReader, W: AsyncWriter>(
    reader: &mut R,
    writer: &mut W,
    initial_body: &[u8],
    max_body_size: u64,
    excess: &mut BytesMut,
    idle: Duration,
) -> ChunkedTransferResult {
    // 要求の本文は厳格に読み、終端（0 チャンク + トレーラーの空行）より後ろのバイトを上流へ送らない
    // （緩い解析や終端の後ろの転送は、上流で別の要求になる。F-236 の再走査の F1・F5）。
    // 呼び出し側（h1.rs）は、終端より後ろを次の要求として切り離してから initial_body を渡す。
    let mut decoder = ChunkedDecoder::new_request(max_body_size);

    // 見出しと一緒に読めた本文は、上限とフレーミングを見てから上流へ送る（B-555: 以前は呼び出し側が見る前に送って
    // いて、上限を超える本文が見出しと一緒に届くと、終端のチャンクまで上流へ届いてから 502 にしていた）
    if !initial_body.is_empty() {
        let fed = decoder.feed(initial_body);
        match fed {
            ChunkedFeedResult::SizeLimitExceeded => {
                return ChunkedTransferResult::SizeLimitExceeded
            }
            ChunkedFeedResult::Invalid => return ChunkedTransferResult::Invalid,
            ChunkedFeedResult::Complete | ChunkedFeedResult::Continue => {}
        }
        if fed == ChunkedFeedResult::Complete {
            writer.body_is_complete();
        }
        match timeout(WRITE_TIMEOUT, writer.write_buf(initial_body.to_vec())).await {
            Ok((Ok(_), _)) => {}
            _ => return ChunkedTransferResult::Ended(BodyEnd::Upstream),
        }
        if fed == ChunkedFeedResult::Complete {
            return ChunkedTransferResult::Complete;
        }
    }

    loop {
        let buf = buf_get();
        // B-697: クライアントの読み取りの待ちごとにルートの本文の期限（届かなくなってから。B-707）
        // B-911: 待つ間も、上流の早い応答と切断を見る（`writer` が上流のとき）
        let read_result = timeout(
            idle,
            read_or_early_reply(std::pin::pin!(reader.read_buf(buf)), writer),
        )
        .await;

        let (res, mut returned_buf) = match read_result {
            Ok(Some(result)) => result,
            Ok(None) => return ChunkedTransferResult::Ended(BodyEnd::Upstream),
            Err(_) => return ChunkedTransferResult::Ended(BodyEnd::ClientStalled),
        };

        let n = match res {
            Ok(0) => {
                buf_put(returned_buf);
                return ChunkedTransferResult::Ended(BodyEnd::ClientClosed);
            }
            Ok(n) => n,
            Err(_) => {
                buf_put(returned_buf);
                return ChunkedTransferResult::Ended(BodyEnd::ClientClosed);
            }
        };

        // SafeReadBuffer の有効長を設定
        returned_buf.set_valid_len(n);

        // ステートマシンにデータをフィード（型安全なアクセス）
        let (feed_result, consumed) = decoder.feed_counted(returned_buf.as_valid_slice());

        // サイズ制限超過・不正なフレーミング
        match feed_result {
            ChunkedFeedResult::SizeLimitExceeded => {
                buf_put(returned_buf);
                return ChunkedTransferResult::SizeLimitExceeded;
            }
            ChunkedFeedResult::Invalid => {
                buf_put(returned_buf);
                return ChunkedTransferResult::Invalid;
            }
            ChunkedFeedResult::Complete | ChunkedFeedResult::Continue => {}
        }

        // バックエンドに転送（有効データのみを含むVecに変換）。終端より後ろ（同じ読み取りに入った
        // パイプラインの次の要求）は上流へ送らない（上流で veil の検査を通らない要求にさせない）。B-626: 捨てずに
        // `excess` へ移し、呼び出し側が次の要求として扱う（以前は捨てて接続を続け、次の要求の残りを要求として解析していた）
        if consumed < n {
            keep_pipelined(excess, &returned_buf.as_valid_slice()[consumed..]);
            returned_buf.set_valid_len(consumed);
        }
        let write_buf = returned_buf.into_truncated();

        let write_result = timeout(WRITE_TIMEOUT, writer.write_buf(write_buf)).await;
        match write_result {
            Ok((Ok(_), returned)) => {
                buf_put_vec(returned);
            }
            Ok((Err(_), returned)) => {
                buf_put_vec(returned);
                return ChunkedTransferResult::Ended(BodyEnd::Upstream);
            }
            Err(_) => return ChunkedTransferResult::Ended(BodyEnd::Upstream),
        }

        // 終端チェック
        if feed_result == ChunkedFeedResult::Complete {
            return ChunkedTransferResult::Complete;
        }
    }
}

/// HTTP/1.1 の上流への中継（`proxy_http_request_with_compression`・`proxy_https_request_with_compression`・
/// `proxy_request_buffered`・splice の経路）の結果。クライアントへ応答を書いたかを、ステータスと大きさから推し量らずに
/// 持つ（B-602: 以前は「大きさが 0 でステータスが 500 以上」をまだ何も書いていない印として扱い、507 を書いた後に
/// 502 も書いていた）。上流の接続が切れていた（再送してよい）か・クライアントの側で終わった（上流の結果に数えない）かも
/// 分ける（B-627・B-629）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Relay {
    /// クライアントへ応答を書いた（書き始めた。書き込みに失敗したものを含む）。呼び出し側はもう何も書かない。
    /// (ステータス, 送ったバイト数, 上流の接続をプールへ戻せるか, クライアントの接続を閉じるか)
    Answered(u16, u64, bool, bool),
    /// クライアントへまだ何も書いていない（上流の応答を得られなかった）。呼び出し側がこのステータス（502・504）を返す。
    /// 再送しない（上流が答え始めた後の失敗・見出しの期限切れ・食い違うフレーミング・大きすぎる見出し・veil 自身のディスクの
    /// 書き込みの失敗など。B-629: 以前は 502 のどれでも F-177 の再送をして、遅いだけの上流へ同じ要求を 2 回送った）
    Unanswered(u16),
    /// 上流の接続が応答の前に切れていた: 要求（見出し・本文）を書けなかった、または応答の最初のバイトの前に EOF・読み取りの誤りに
    /// なった（クライアントへはまだ何も書いていない）。プールから取り出した接続なら、冪等で本文を受け取り済みの要求を新しい接続で
    /// 1 回だけ再送する（F-177。HTTP/2 の `retry_on_empty` と同じ考え）。再送しないときは 502（B-629）
    Dead,
    /// 要求の本文がクライアントの側で終わった（クライアントへはまだ何も書いていない）。呼び出し側が
    /// `forward::answer_client_body_end` でこのステータス（400: チャンクの形の誤り、408: 止まった本文、413: 上限を超えた chunked の
    /// 本文〈B-555〉、0: クライアントが閉じた＝何も書かない）を返す。上流の結果に数えず、stale-if-error も返さず、上流の接続は
    /// プールへ戻さず（本文の終わりを送っていない）、クライアントの接続は閉じる（B-627: 以前は 413・本文の期限切れの 408 のほかは
    /// 502 で、上流の失敗に数え、健全なサーバをサーキットブレーカー・外れ値の排除で外させ得た）。
    ///
    /// 502 だけは、上流の正しい応答を HTTP/1.0 のクライアントへ伝えられない時（[`uncarriable_to_http10`]。B-598）: 上流の
    /// 失敗に数えない事は同じで、返し方は `Unanswered(502)` と同じ（stale-if-error も返す）
    Client(u16),
}

impl Relay {
    /// 応答を書かずに終わった中継（`Answered` 以外）のステータスを 1 つの数にする（[`forward::answer_unrelayed`] へ渡す）:
    /// `Unanswered(s)` は `s`、`Dead` は 502、`Client(s)` は `s | CLIENT_ENDED`（[`forward::CLIENT_ENDED`]）。W17a の 7 段目:
    /// 以前は `Relay` をそのまま `#[inline(never)]` の関数へ渡し、受け付けた要求の `Relay::Answered` までスタックに組み立て
    /// させていた（数を渡せば、まれな枝でだけ作る）
    ///
    /// [`forward::answer_unrelayed`]: super::forward::answer_unrelayed
    /// [`forward::CLIENT_ENDED`]: super::forward::CLIENT_ENDED
    #[inline(always)]
    pub(super) fn unrelayed_code(self) -> u16 {
        match self {
            Relay::Unanswered(status) => status,
            Relay::Client(status) => status | super::forward::CLIENT_ENDED,
            Relay::Dead | Relay::Answered(..) => 502,
        }
    }
}

// ====================
// 下流の接続（B-598）
// ====================

/// 応答の書き方に要る、下流の HTTP/1.x の接続の事（応答の後に閉じるか・要求が HTTP/1.0 か）。中継の経路は、閉じるかの
/// `bool` の代わりにこれを渡す（引数の数と大きさは変わらない）。既定は、HTTP/1.1 で続ける接続
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct ClientConn(u8);

impl ClientConn {
    const CLOSE: u8 = 1;
    const HTTP10: u8 = 2;

    #[inline]
    pub(super) const fn new(close: bool, http10: bool) -> Self {
        Self(close as u8 | (http10 as u8) << 1)
    }

    /// 応答の後に閉じる
    #[inline]
    pub(super) const fn close(self) -> bool {
        self.0 & Self::CLOSE != 0
    }

    /// 要求が HTTP/1.0
    #[inline]
    pub(super) const fn http10(self) -> bool {
        self.0 & Self::HTTP10 != 0
    }

    /// `close` が真なら、応答の後に閉じる接続にする
    #[inline]
    pub(super) const fn or_close(self, close: bool) -> Self {
        Self(self.0 | close as u8)
    }

    /// 応答の本文の区切りが `kind` のときの接続。HTTP/1.0 へは chunked を使えないので、長さの分からない本文
    /// （chunked・接続の終わりまで）は接続を閉じて終わりを示す。HTTP/1.1 は変わらない
    #[inline]
    pub(super) fn for_body(self, kind: ResponseBody) -> Self {
        self.or_close(
            self.http10() && matches!(kind, ResponseBody::Chunked | ResponseBody::UntilClose),
        )
    }
}

/// HTTP/1.0 のクライアントへ中継できない応答か。本文があり、`Transfer-Encoding` が `chunked` 1 つのほか（`gzip` など）
/// なら、区切りを解いても符号の掛かった本文が残り、`Transfer-Encoding` は付けられない（B-598）。`head` は応答の見出し。
/// 読めない見出し（途中まで・64 本を超える）は、符号を確かめられないので中継できないとする
pub(super) fn uncarriable_to_http10(kind: ResponseBody, head: &[u8]) -> bool {
    if !matches!(kind, ResponseBody::Chunked | ResponseBody::UntilClose) {
        return false;
    }
    let mut storage = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut storage);
    if !matches!(response.parse(head), Ok(httparse::Status::Complete(_))) {
        return true;
    }
    let mut codings = response
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
        .map(|h| h.value.trim_ascii());
    match (codings.next(), codings.next()) {
        (None, _) => false,
        (Some(coding), None) => !coding.eq_ignore_ascii_case(b"chunked"),
        _ => true,
    }
}

/// [`push_chunk_data`] の進み具合
#[derive(Clone, Copy)]
pub(super) struct ChunkStep {
    /// 読み進めた長さ（終端の後ろは含まない）
    pub(super) consumed: usize,
    /// 終端に達した
    pub(super) complete: bool,
    /// 区切りが壊れている
    pub(super) invalid: bool,
}

/// chunked の区切りのままの `input` から、本文のデータだけを `out` へ足す（塊の行・トレーラーは足さない。B-598）
pub(super) fn push_chunk_data(
    decoder: &mut ChunkedDecoder,
    input: &[u8],
    out: &mut Vec<u8>,
) -> ChunkStep {
    let mut step = ChunkStep {
        consumed: 0,
        complete: false,
        invalid: false,
    };
    while step.consumed < input.len() && !step.complete && !step.invalid {
        let rest = &input[step.consumed..];
        let span = decoder.next_data_span(rest);
        out.extend_from_slice(&rest[span.data_start..span.data_start + span.data_len]);
        step.consumed += span.consumed;
        step.complete = span.complete;
        step.invalid = span.limit_exceeded;
    }
    step
}

/// B-598: HTTP/1.0 のクライアントへ、chunked の本文の区切りを解きながら流す。本文の終わりは接続の終わりで示すので、
/// 呼び出し側は必ず閉じる。`head` は応答の見出し、`initial` は見出しと一緒に読んだ本文（区切りのまま。終端より後ろは
/// 含まず、キャッシュには呼び出し側が取り込み済み）、`extra` は終端の後ろにバイトがあったか。`cache` には区切りのままの
/// 本文を足す（[`transfer_response_body_rest`] と同じ）。戻り値の `total` は見出しを含む、書いた長さ
pub(super) async fn transfer_dechunked_body<R: AsyncReader, W: AsyncWriter>(
    backend: &mut R,
    client: &mut W,
    head: Vec<u8>,
    initial: &[u8],
    extra: bool,
    mut cache: Option<&mut CacheSaveContext>,
) -> ResponseBodyOutcome {
    let mut out = ResponseBodyOutcome {
        total: 0,
        complete: false,
        extra,
    };
    let mut decoder = ChunkedDecoder::new_unlimited();
    let mut data = head;
    let mut step = push_chunk_data(&mut decoder, initial, &mut data);
    let mut unwritten = 0u32;
    loop {
        if data.is_empty() {
            // 区切りだけの断片（長い拡張・トレーラー）は書かないので、読み取りが待たずに返る間、譲る所が無い
            unwritten += 1;
            if unwritten == super::h1::DRAIN_YIELD_READS {
                unwritten = 0;
                crate::runtime::yield_now().await;
            }
        } else {
            let len = data.len() as u64;
            data = match timeout(WRITE_TIMEOUT, client.write_buf(data)).await {
                Ok((Ok(_), returned)) => returned,
                _ => break,
            };
            out.total += len;
        }
        if step.complete {
            out.complete = true;
            break;
        }
        if step.invalid {
            break;
        }
        let Ok((res, mut buf)) = timeout(READ_TIMEOUT, backend.read_buf(buf_get())).await else {
            break;
        };
        let n = match res {
            Ok(n) if n > 0 => n,
            _ => {
                buf_put(buf);
                break;
            }
        };
        buf.set_valid_len(n);
        data.clear();
        step = push_chunk_data(&mut decoder, buf.as_valid_slice(), &mut data);
        if let Some(ctx) = cache.as_deref_mut() {
            ctx.append_body(&buf.as_valid_slice()[..step.consumed]);
        }
        out.extra |= step.complete && step.consumed < n;
        buf_put(buf);
    }
    if out.complete {
        if let Some(ctx) = cache {
            ctx.save_to_cache().await;
        }
    } else {
        client.response_truncated();
    }
    out
}

// ====================
// 上流の応答の本文（B-244・B-245・B-246）
// ====================
//
// 上流接続をプールへ戻せるのは、応答の本文の終端（Content-Length の長さ・chunked の終端）を
// ちょうど読み切ったときだけ。途中で止まった（タイムアウト・EOF・不正）・終端の後ろにまだ
// バイトがある・接続の終わりで区切る応答の接続を戻すと、次の要求（別のクライアントのものかもしれない）
// に前の応答の続きが混ざる（B-244）。

/// 最初の読み込みで受けた本文の扱い（[`response_body_start`]）。
pub(super) struct ResponseBodyStart {
    /// 最初の読み込みのうち、クライアントへ送る本文のバイト数
    pub(super) send: usize,
    /// 本文がもう終わった（残りを読まない）
    pub(super) done: bool,
    /// 本文の終端より後ろにバイトがあった（上流接続は再利用しない）
    pub(super) extra: bool,
    decoder: Option<ChunkedDecoder>,
}

impl ResponseBodyStart {
    /// chunked のデコーダ（最初の読み込みを読ませた状態）を取り出す。chunked 以外では新しいデコーダ
    pub(super) fn into_decoder(self) -> ChunkedDecoder {
        self.decoder.unwrap_or_else(ChunkedDecoder::new_unlimited)
    }
}

/// 上流の応答の本文の転送の結果。
pub(super) struct ResponseBodyOutcome {
    /// [`transfer_response_body_rest`] がクライアントへ書いたバイト数（最初の読み込みの分は含まない）
    pub(super) total: u64,
    /// 本文の区切りどおりに終わった（`UntilClose` は上流が閉じた）
    pub(super) complete: bool,
    /// 終端より後ろにバイトがあった
    pub(super) extra: bool,
}

impl ResponseBodyOutcome {
    /// 上流接続をプールへ戻してよいか（上流が keep-alive を許していることは呼び出し側が見る）。
    #[inline]
    pub(super) fn reusable(&self, kind: ResponseBody) -> bool {
        self.complete && !self.extra && !matches!(kind, ResponseBody::UntilClose)
    }

    /// クライアント接続を閉じて終わりを伝えるべきか（本文が途中で止まった・接続の終わりで区切る応答）。
    #[inline]
    pub(super) fn client_must_close(&self, kind: ResponseBody) -> bool {
        !self.complete || matches!(kind, ResponseBody::UntilClose)
    }
}

/// ヘッダと同じ読み込みに入っていた本文（`initial`）のうち、送る分と終わったかを決める。
pub(super) fn response_body_start(kind: ResponseBody, initial: &[u8]) -> ResponseBodyStart {
    match kind {
        ResponseBody::None => ResponseBodyStart {
            send: 0,
            done: true,
            extra: !initial.is_empty(),
            decoder: None,
        },
        ResponseBody::Length(cl) => ResponseBodyStart {
            send: initial.len().min(cl),
            done: initial.len() >= cl,
            extra: initial.len() > cl,
            decoder: None,
        },
        ResponseBody::Chunked => {
            let mut decoder = ChunkedDecoder::new_unlimited();
            let (res, consumed) = decoder.feed_counted(initial);
            let done = res == ChunkedFeedResult::Complete;
            ResponseBodyStart {
                send: consumed,
                done,
                extra: consumed < initial.len(),
                decoder: Some(decoder),
            }
        }
        ResponseBody::UntilClose => ResponseBodyStart {
            send: initial.len(),
            done: false,
            extra: false,
            decoder: None,
        },
    }
}

/// 本文の残りを区切りどおりに上流からクライアントへ転送する（`start` は [`response_body_start`] の結果。
/// 最初の読み込みの分は呼び出し側がヘッダと一緒に送ってある）。`cache` には送った本文を足し、
/// 区切りどおりに終わったときだけ保存する（途中で止まった応答をキャッシュしない）。
pub(super) async fn transfer_response_body_rest<R: AsyncReader, W: AsyncWriter>(
    backend: &mut R,
    client: &mut W,
    kind: ResponseBody,
    start: ResponseBodyStart,
    mut cache: Option<&mut CacheSaveContext>,
) -> ResponseBodyOutcome {
    let mut out = ResponseBodyOutcome {
        total: 0,
        complete: start.done,
        extra: start.extra,
    };
    let mut decoder = start.decoder;
    let mut remaining = match kind {
        ResponseBody::Length(cl) => cl.saturating_sub(start.send),
        _ => 0,
    };
    while !out.complete {
        let (res, mut buf) = match timeout(READ_TIMEOUT, backend.read_buf(buf_get())).await {
            Ok(r) => r,
            // 上流が止まった: 本文は途中（B-244。以前は chunked で黙って break し、接続をプールへ戻していた）
            Err(_) => break,
        };
        let n = match res {
            Ok(n) if n > 0 => n,
            Ok(_) => {
                buf_put(buf);
                // 接続の終わりで区切る応答だけは EOF が終端。TLS は close_notify を受けたときだけ（F-282:
                // 受けずに切れたら切り詰めかもしれないので不完全として切断で伝える）
                out.complete = matches!(kind, ResponseBody::UntilClose) && backend.eof_was_clean();
                break;
            }
            Err(_) => {
                buf_put(buf);
                break;
            }
        };
        buf.set_valid_len(n);
        let send = match kind {
            ResponseBody::Length(_) => {
                let send = n.min(remaining);
                remaining -= send;
                out.extra |= n > send;
                out.complete = remaining == 0;
                send
            }
            ResponseBody::Chunked => {
                let Some(d) = decoder.as_mut() else {
                    buf_put(buf);
                    break;
                };
                let (fr, consumed) = d.feed_counted(buf.as_valid_slice());
                match fr {
                    ChunkedFeedResult::Complete => {
                        out.complete = true;
                        out.extra |= consumed < n;
                        consumed
                    }
                    ChunkedFeedResult::Continue => consumed,
                    // 上流の chunked が壊れている: ここまでで打ち切る（続きを次の要求の応答にしない）
                    ChunkedFeedResult::Invalid | ChunkedFeedResult::SizeLimitExceeded => {
                        buf_put(buf);
                        break;
                    }
                }
            }
            ResponseBody::UntilClose => n,
            ResponseBody::None => {
                buf_put(buf);
                break;
            }
        };
        if send == 0 {
            buf_put(buf);
            continue;
        }
        buf.set_valid_len(send);
        if let Some(ctx) = cache.as_deref_mut() {
            ctx.append_body(buf.as_valid_slice());
        }
        match timeout(WRITE_TIMEOUT, client.write_buf(buf.into_truncated())).await {
            Ok((Ok(_), returned)) => buf_put_vec(returned),
            Ok((Err(_), returned)) => {
                buf_put_vec(returned);
                out.complete = false;
                break;
            }
            Err(_) => {
                out.complete = false;
                break;
            }
        }
        out.total += send as u64;
    }
    if out.complete && matches!(kind, ResponseBody::Length(_) | ResponseBody::Chunked) {
        if let Some(ctx) = cache {
            ctx.save_to_cache().await;
        }
    }
    if !out.complete {
        // F-284: 切れた本文の後は close_notify を送らずに閉じる（接続の終わりで区切る応答の切り詰めをクライアントが分かる）
        client.response_truncated();
    }
    out
}

/// 上流の応答の本文を区切りどおりに最後まで集める（chunked は枠のまま）。区切りどおりに
/// 終わらなければ `None`（途中までを完結した応答に見せない。B-244）。2 つ目は終端の後ろにバイトがあったか。
pub(crate) async fn collect_response_body_raw<R: AsyncReadRent + Unpin>(
    backend: &mut R,
    kind: ResponseBody,
    initial: &[u8],
) -> Option<(Vec<u8>, bool)> {
    let start = response_body_start(kind, initial);
    let mut raw = initial[..start.send].to_vec();
    let mut extra = start.extra;
    let mut complete = start.done;
    let mut decoder = start.decoder;
    let mut remaining = match kind {
        ResponseBody::Length(cl) => cl.saturating_sub(start.send),
        _ => 0,
    };
    while !complete {
        let (res, mut buf) = timeout(READ_TIMEOUT, backend.read(buf_get())).await.ok()?;
        let n = match res {
            Ok(n) if n > 0 => n,
            res => {
                buf_put(buf);
                // 接続の終わりで区切る応答だけは EOF が終端。TLS は close_notify を受けたときだけ（F-282:
                // 受けずに切れたら切り詰めかもしれない）。読み取りの誤りは終端にしない
                if res.is_ok()
                    && matches!(kind, ResponseBody::UntilClose)
                    && backend.eof_was_clean()
                {
                    break;
                }
                return None;
            }
        };
        buf.set_valid_len(n);
        let take = match kind {
            ResponseBody::Length(_) => {
                let take = n.min(remaining);
                remaining -= take;
                extra |= n > take;
                complete = remaining == 0;
                take
            }
            ResponseBody::Chunked => {
                let d = decoder.as_mut()?;
                let (fr, consumed) = d.feed_counted(buf.as_valid_slice());
                match fr {
                    ChunkedFeedResult::Complete => {
                        complete = true;
                        extra |= consumed < n;
                    }
                    ChunkedFeedResult::Continue => {}
                    ChunkedFeedResult::Invalid | ChunkedFeedResult::SizeLimitExceeded => {
                        buf_put(buf);
                        return None;
                    }
                }
                consumed
            }
            ResponseBody::UntilClose => n,
            ResponseBody::None => 0,
        };
        // B-281: 溜める上限を超えたら打ち切る（長さ不明・chunked の応答でメモリを使い切らない）
        if raw.len() + take > crate::pool::MAX_COLLECTED_RESPONSE_BODY {
            buf_put(buf);
            warn!(
                "Upstream response body exceeds the {} byte buffering limit; aborting",
                crate::pool::MAX_COLLECTED_RESPONSE_BODY
            );
            return None;
        }
        raw.extend_from_slice(&buf.as_valid_slice()[..take]);
        buf_put(buf);
    }
    Some((raw, extra))
}

/// [`collect_response_body_raw`] と同じだが、chunked は復号して返す（圧縮・HTTP/2 への中継のため）。
#[cfg(any(feature = "compression", feature = "http2"))]
pub(super) async fn collect_response_body<R: AsyncReadRent + Unpin>(
    backend: &mut R,
    kind: ResponseBody,
    initial: &[u8],
) -> Option<(Vec<u8>, bool)> {
    let (raw, extra) = collect_response_body_raw(backend, kind, initial).await?;
    if matches!(kind, ResponseBody::Chunked) {
        return Some((decode_chunked_body(&raw), extra));
    }
    Some((raw, extra))
}

#[cfg(test)]
mod b598_client_conn_tests {
    use super::*;

    #[test]
    fn b598_client_conn_keeps_the_version_and_the_close_flag_apart() {
        assert_eq!(ClientConn::default(), ClientConn::new(false, false));
        for close in [false, true] {
            for http10 in [false, true] {
                let conn = ClientConn::new(close, http10);
                assert_eq!((conn.close(), conn.http10()), (close, http10));
                assert_eq!(conn.or_close(false), conn);
                assert!(conn.or_close(true).close());
                assert_eq!(conn.or_close(true).http10(), http10);
            }
        }
    }

    /// 長さの分からない本文で閉じるのは HTTP/1.0 だけ。HTTP/1.1 はどの区切りでも変わらない
    #[test]
    fn b598_only_http10_closes_for_a_body_of_unknown_length() {
        let kinds = [
            (ResponseBody::None, false),
            (ResponseBody::Length(3), false),
            (ResponseBody::Chunked, true),
            (ResponseBody::UntilClose, true),
        ];
        for (kind, unknown) in kinds {
            for close in [false, true] {
                let v11 = ClientConn::new(close, false);
                assert_eq!(v11.for_body(kind), v11, "{kind:?}");
                let v10 = ClientConn::new(close, true).for_body(kind);
                assert_eq!(v10, ClientConn::new(close || unknown, true), "{kind:?}");
            }
        }
    }

    #[test]
    fn b598_only_plain_chunked_is_carriable_to_http10() {
        let head = |lines: &str| format!("HTTP/1.1 200 OK\r\n{lines}\r\n").into_bytes();
        for (lines, refused) in [
            ("", false),
            ("Transfer-Encoding: chunked\r\n", false),
            ("Transfer-Encoding: Chunked \r\n", false),
            ("Transfer-Encoding: gzip, chunked\r\n", true),
            ("Transfer-Encoding: gzip\r\n", true),
            (
                "Transfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n",
                true,
            ),
        ] {
            let head = head(lines);
            for kind in [ResponseBody::Chunked, ResponseBody::UntilClose] {
                assert_eq!(uncarriable_to_http10(kind, &head), refused, "{lines:?}");
            }
            // 本文の無い応答（HEAD・204・304）と長さの分かる応答は見ない
            assert!(!uncarriable_to_http10(ResponseBody::None, &head));
            assert!(!uncarriable_to_http10(ResponseBody::Length(1), &head));
        }
    }

    /// 読めない見出し（64 本を超える・途中まで）は、符号を確かめられないので中継しない
    #[test]
    fn b598_an_unreadable_head_is_not_carriable_to_http10() {
        let mut head = b"HTTP/1.1 200 OK\r\n".to_vec();
        for i in 0..64 {
            head.extend_from_slice(format!("x-{i}: v\r\n").as_bytes());
        }
        head.extend_from_slice(b"Transfer-Encoding: gzip, chunked\r\n\r\n");
        for head in [&head[..], b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n"] {
            for kind in [ResponseBody::Chunked, ResponseBody::UntilClose] {
                assert!(uncarriable_to_http10(kind, head));
            }
            assert!(!uncarriable_to_http10(ResponseBody::Length(1), head));
        }
    }

    /// 1 バイトずつでも一度にでも、本文のデータだけが残り、終端の後ろは読み進めない
    #[test]
    fn b598_push_chunk_data_keeps_only_the_data() {
        let input = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-Trailer: v\r\n\r\nNEXT";
        for size in [1, 2, 3, 7, input.len()] {
            let mut decoder = ChunkedDecoder::new_unlimited();
            let (mut data, mut consumed, mut complete) = (b"head:".to_vec(), 0, false);
            for part in input.chunks(size) {
                let step = push_chunk_data(&mut decoder, part, &mut data);
                assert!(!step.invalid);
                consumed += step.consumed;
                if step.complete {
                    complete = true;
                    break;
                }
            }
            assert!(complete, "{size}");
            assert_eq!(consumed, input.len() - 4, "{size}");
            assert_eq!(data, b"head:hello world", "{size}");
        }
        let mut data = Vec::new();
        // 上限を超えた塊は壊れた本文として返す（中継の上流の本文を読むデコーダは緩い解析で、区切りの崩れは不正にしない）
        let step = push_chunk_data(&mut ChunkedDecoder::new(4), b"5\r\nhello\r\n", &mut data);
        assert!(step.invalid && !step.complete);
    }
}

/// B-598: 接続の終わりで区切る応答の、見出しと最初の本文の書き込みが失敗したら、close_notify を送らずに閉じる印を立てる
/// （平文の上流・TLS の上流・`mode = "adaptive"` の溜めない応答）
#[cfg(all(test, unix))]
mod b598_failed_first_write_tests {
    use super::*;
    use crate::pool::idle_tls_test_util as util;
    use std::io::Write as _;

    #[cfg(all(veil_rt_uring, target_os = "linux"))]
    fn runtime_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    #[cfg(not(all(veil_rt_uring, target_os = "linux")))]
    fn runtime_available() -> bool {
        true
    }

    /// 長さの無い応答（接続の終わりまで）
    const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\n\r\nhello";

    /// クライアントが去った接続（書き込みは誤りになる）
    async fn gone_client() -> ServerTls {
        let (ours, peer) = util::plain_pair();
        drop(peer);
        #[cfg(veil_ktls)]
        let s = crate::ktls_rustls::accept_plain(ours, None).await;
        #[cfg(not(veil_ktls))]
        let s = crate::simple_tls::accept_plain(ours, None).await;
        s.expect("plain stream")
    }

    fn assert_marked(relay: Relay, client: &ServerTls) {
        assert!(
            matches!(relay, Relay::Answered(200, _, false, true)),
            "{relay:?}"
        );
        assert!(client.skips_close_notify());
    }

    /// 平文の上流
    #[test]
    fn b598_failed_first_write_from_a_plain_upstream_skips_close_notify() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let mut client = gone_client().await;
            assert!(!client.skips_close_notify());
            let (mut backend, mut peer) = util::plain_pair();
            peer.write_all(RESPONSE).unwrap();
            let relay = transfer_response_with_compression(
                &mut backend,
                &mut client,
                &CompressionConfig::default(),
                crate::config::ClientAccept::default(),
                None,
                &SecurityConfig::default(),
                Default::default(),
                false,
                ClientConn::default(),
            )
            .await;
            assert_marked(relay, &client);
        });
    }

    /// TLS の上流
    #[test]
    fn b598_failed_first_write_from_a_tls_upstream_skips_close_notify() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let mut client = gone_client().await;
            let (session, mut server, _) = util::handshake(0);
            server.writer().write_all(RESPONSE).unwrap();
            let (ours, mut peer) = util::plain_pair();
            while server.wants_write() {
                server.write_tls(&mut peer).unwrap();
            }
            let mut backend = ClientTls::for_test(ours, session);
            let relay = super::super::https::transfer_https_response_with_compression(
                &mut backend,
                &mut client,
                &CompressionConfig::default(),
                crate::config::ClientAccept::default(),
                &SecurityConfig::default(),
                Default::default(),
                false,
                ClientConn::default(),
                None,
            )
            .await;
            assert_marked(relay, &client);
        });
    }

    /// `mode = "adaptive"` の、溜めずに流す応答
    #[test]
    fn b598_failed_first_write_of_an_adaptive_route_skips_close_notify() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let mut client = gone_client().await;
            let (mut backend, mut peer) = util::plain_pair();
            peer.write_all(RESPONSE).unwrap();
            let buffering = buffering::BufferingConfig {
                mode: buffering::BufferingMode::Adaptive,
                ..Default::default()
            };
            let relay = proxy_request_buffered(
                &mut client,
                &mut backend,
                b"GET / HTTP/1.1\r\n\r\n".to_vec(),
                0,
                false,
                b"",
                0,
                &buffering,
                None,
                &SecurityConfig::default(),
                #[cfg(feature = "wasm")]
                &Default::default(),
                #[cfg(feature = "wasm")]
                None,
                "",
                ClientConn::default(),
                &mut BytesMut::new(),
            )
            .await;
            assert_marked(relay, &client);
        });
    }
}

#[cfg(test)]
mod eof_tests {
    use super::*;
    use crate::runtime::buf::IoBufMut;

    #[cfg(all(veil_rt_uring, target_os = "linux"))]
    fn runtime_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    #[cfg(not(all(veil_rt_uring, target_os = "linux")))]
    fn runtime_available() -> bool {
        true
    }

    /// 決まった塊を返してから EOF になる上流（`clean` は EOF が close_notify 付きか）
    struct Upstream {
        chunks: Vec<&'static [u8]>,
        clean: bool,
    }

    impl AsyncReader for Upstream {
        async fn read_buf(
            &mut self,
            mut buf: SafeReadBuffer,
        ) -> (io::Result<usize>, SafeReadBuffer) {
            if self.chunks.is_empty() {
                return (Ok(0), buf);
            }
            let c = self.chunks.remove(0);
            let n = c.len().min(buf.bytes_total());
            // SAFETY: write_ptr は bytes_total バイト書ける。n バイトだけ書いて初期化済みにする
            unsafe {
                std::ptr::copy_nonoverlapping(c.as_ptr(), buf.write_ptr(), n);
                buf.set_init(n);
            }
            (Ok(n), buf)
        }

        fn eof_was_clean(&self) -> bool {
            self.clean
        }
    }

    impl crate::runtime::io::AsyncReadRent for Upstream {
        async fn read<T: IoBufMut>(
            &mut self,
            mut buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            if self.chunks.is_empty() {
                return (Ok(0), buf);
            }
            let c = self.chunks.remove(0);
            let n = c.len().min(buf.bytes_total());
            // SAFETY: write_ptr は bytes_total バイト書ける。n バイトだけ書いて初期化済みにする
            unsafe {
                std::ptr::copy_nonoverlapping(c.as_ptr(), buf.write_ptr(), n);
                buf.set_init(n);
            }
            (Ok(n), buf)
        }

        fn eof_was_clean(&self) -> bool {
            self.clean
        }
    }

    /// 書かれた本文と、切れた応答の印（`response_truncated`）を記録する
    struct Sink(Vec<u8>, bool);

    impl AsyncWriter for Sink {
        async fn write_buf(&mut self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
            self.0.extend_from_slice(&buf);
            (Ok(buf.len()), buf)
        }

        fn response_truncated(&mut self) {
            self.1 = true;
        }
    }

    /// F-282: 接続の終わりで区切る応答は、TLS の close_notify を受けた EOF のときだけ完了とみなす
    /// （受けずに切れた応答は切り詰めかもしれないので不完全。キャッシュせず、再利用もしない）
    #[test]
    fn until_close_body_needs_clean_eof() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            for (clean, complete) in [(true, true), (false, false)] {
                let mut up = Upstream {
                    chunks: vec![b"hello ", b"world"],
                    clean,
                };
                let mut sink = Sink(Vec::new(), false);
                let start = response_body_start(ResponseBody::UntilClose, b"");
                let out = transfer_response_body_rest(
                    &mut up,
                    &mut sink,
                    ResponseBody::UntilClose,
                    start,
                    None,
                )
                .await;
                assert_eq!(out.complete, complete, "clean EOF = {clean}");
                assert_eq!(sink.0, b"hello world");
                assert!(out.client_must_close(ResponseBody::UntilClose));
                // F-284: 切れた応答だけ close_notify を送らずに閉じる印を立てる
                assert_eq!(sink.1, !complete, "clean EOF = {clean}");
            }
        });
    }

    /// B-598: 区切りを解いて流す本文は、終端まで届いたときだけ完了とする。途中で切れた本文は、close_notify を送らずに閉じる
    /// 印を立てる（HTTP/1.0 の本文の終わりは接続の終わりなので、送ると完結して見える）
    #[test]
    fn b598_a_cut_dechunked_body_skips_close_notify() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            for (last, complete) in [(&b"\r\n0\r\n\r\n"[..], true), (b"\r\n6\r\n wo", false)] {
                let mut up = Upstream {
                    chunks: vec![b"5\r\nhello", last],
                    clean: true,
                };
                let mut sink = Sink(Vec::new(), false);
                let out = transfer_dechunked_body(
                    &mut up,
                    &mut sink,
                    b"head:".to_vec(),
                    b"",
                    false,
                    None,
                )
                .await;
                assert_eq!(out.complete, complete);
                assert_eq!(sink.1, !complete, "complete = {complete}");
                let want: &[u8] = if complete {
                    b"head:hello"
                } else {
                    b"head:hello wo"
                };
                assert_eq!(sink.0, want);
            }
        });
    }

    /// B-598: データの無い断片（長い拡張）が待たずに続いても、決まった回数ごとに譲る
    #[test]
    fn b598_dechunked_body_yields_while_nothing_is_written() {
        if !runtime_available() {
            return;
        }
        const ROUNDS: usize = 4;
        crate::runtime::block_on(async {
            let mut chunks: Vec<&'static [u8]> = vec![b"5;ext="];
            chunks.resize(ROUNDS * crate::proxy::h1::DRAIN_YIELD_READS as usize, b"a");
            chunks.push(b"\r\nhello\r\n0\r\n\r\n");
            let mut up = Upstream {
                chunks,
                clean: true,
            };
            let mut sink = Sink(Vec::new(), false);
            let mut polls = 0;
            let out = {
                let mut body = std::pin::pin!(transfer_dechunked_body(
                    &mut up,
                    &mut sink,
                    b"head:".to_vec(),
                    b"",
                    false,
                    None,
                ));
                std::future::poll_fn(|cx| {
                    polls += 1;
                    std::future::Future::poll(body.as_mut(), cx)
                })
                .await
            };
            assert!(out.complete);
            assert_eq!(sink.0, b"head:hello");
            assert!(polls > ROUNDS, "{polls} polls");
        });
    }

    /// F-282: 本文を集める経路（HTTP/2 への中継・圧縮）も、接続の終わりで区切る応答は close_notify を受けた
    /// EOF のときだけ完全な本文として返す（受けずに切れたら None = 502）
    #[cfg(any(feature = "compression", feature = "http2"))]
    #[test]
    fn collected_until_close_body_needs_clean_eof() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            for clean in [true, false] {
                let mut up = Upstream {
                    chunks: vec![b"world"],
                    clean,
                };
                let got = collect_response_body(&mut up, ResponseBody::UntilClose, b"hello ").await;
                if clean {
                    assert_eq!(got, Some((b"hello world".to_vec(), false)));
                } else {
                    assert_eq!(
                        got, None,
                        "a body cut without close_notify must not be complete"
                    );
                }
            }
        });
    }
}

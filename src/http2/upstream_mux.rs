//! # F-174: 多重化対応の上流 HTTP/2 クライアント（h2c / h2 over TLS）
//!
//! 上流への HTTP/2 接続 1 本を **1 つのアクタータスク**が所有し、複数の下流要求（ストリーム）で
//! 共有する。旧 `H2cClient`（1 接続 1 ストリームの直列利用、接続レベルのウィンドウのみ）を置き換える。
//!
//! - **ストリームを開く**（[`H2Mux::open`]）のは呼び出し側のタスクで、同期的に HPACK エンコードして
//!   HEADERS を接続の送信キューへ積む（HPACK の動的テーブルは送出順に依存するため、エンコードと
//!   キュー投入を同じ借用内で行う）。要求ヘッダを所有コピーしない。
//! - **アクター**は送信キューの書き出し、受信フレームの振り分け、要求本文の送信（接続・ストリーム
//!   両方のウィンドウを追跡。B-106）、WINDOW_UPDATE（ストリームは下流が受け取ったぶん、接続は受けたぶんを補充）を行う。
//! - 書き込みを待つ間も、届いたフレームを読んで処理し、応答を受け手に渡す（[`MuxIo`]・[`WriteWatch`]。B-833）。
//! - ソケット可読は `wait_readable_fd`（POLL_ADD）で待つ（`read` を select の負け側で drop すると
//!   既読データを失う。F-116）。TLS の復号済み平文は [`BufferedReadState`] で確認してから待つ。
//! - 応答は [`UpResp`] のチャネルで流す（`Head` → `Data`* → `Trailers`?）。正常終了は、END_STREAM まで受けて全部渡した後に
//!   アクターが送信端を `finish` で閉じたときだけ。それ以外の閉じ方は、受け手には `Reset` に見える（[`RespRx`]。B-771）。
//!   チャネルは有界で、満杯の間は受信した DATA をストリームごとに保留し、そのストリームの WINDOW_UPDATE を止める
//!   （= 上流はそのストリームだけを止める。メモリは、ストリームの受信ウィンドウに、チャネルに入った分を足した量が上限。
//!   [`CONN_RECV_WINDOW`]）。接続のウィンドウは、別々のクライアントの要求が共有するので、保留に使わせない
//!   （[`credit_connection`]。B-1043）。ウィンドウを超えて送る上流は
//!   FLOW_CONTROL_ERROR で断る（B-790。数え方は [`ST_TRACKED`]）。
//! - `SETTINGS_MAX_CONCURRENT_STREAMS` に達した接続・GOAWAY を受けた接続・書き込みが滞って未送信の要求が
//!   [`MAX_UNSENT`] 溜まった接続には新しいストリームを割り当てない（プールは同じ上流へ 2 本目の接続を張る）。
//! - 接続ごとに 1 タスクなので、上流がアイドルで接続を閉じても即座に検知してプールから外れる。

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use ftlog::{debug, warn};

use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder, FrameFlags, FrameHeader, FrameType};
use crate::http2::hpack::{HeaderField, HpackDecoder, HpackEncoder};
use crate::http2::settings::defaults;
use crate::http2::{NameSlot, QUIET_READS_PER_LAP};
use crate::runtime::buf::SlicedIoBuf;
use crate::runtime::handle::AsRawFd;
use crate::runtime::io::{AsyncReadRent, BufResult, BufferedReadState};
use crate::runtime::tcp::TcpStream;
use crate::stream_channel::{channel, Notify, Receiver, Sender, TryRecv, TrySendError};

/// ストリームの受信ウィンドウ（SETTINGS_INITIAL_WINDOW_SIZE として広告する）。
/// 1 ストリームが下流の遅さで保留できる量の上限でもある。
const STREAM_RECV_WINDOW: u32 = 256 * 1024;
/// 接続の受信ウィンドウ（開始時に WINDOW_UPDATE で既定の 65,535 から広げる）。往復の間に送れる量を決めるだけで、溜まりの上限
/// ではない（[`credit_connection`]）。1 ストリームの溜まりの上限は、保留の列の [`STREAM_RECV_WINDOW`]（256 KiB）に、受け手の
/// チャネルに入った分（[`RESP_CHAN_CAP`] の 8 個 × 16 KiB = 128 KiB。渡した分としてクレジットが返る）が載って 384 KiB。
/// 接続 1 本では、開いているストリームの数 × 384 KiB。
const CONN_RECV_WINDOW: u32 = 4 * 1024 * 1024;
/// 受け付ける応答ヘッダリストの上限。
const MAX_HEADER_LIST: u32 = 64 * 1024;
/// CONTINUATION を含むヘッダブロックの上限（超えたら接続エラー）。
const MAX_HEADER_BLOCK: usize = 256 * 1024;
/// 応答チャネルの容量（アイテム数）。
const RESP_CHAN_CAP: usize = 8;
/// 保留中の断片がこの数に達するまでは、小さい DATA もまとめずにそのまま積む（[`push_data`]。B-790）。
const RESP_QUEUE_COMPACT: usize = 64;
/// 断片が [`RESP_QUEUE_COMPACT`] 個溜まった後は、これより小さい DATA を直前の断片の後ろへ写す（[`push_data`]。B-790）。
const SMALL_DATA: usize = 1024;
/// 小さい DATA を写し足してよい断片の大きさの上限。
const MERGED_DATA_MAX: usize = 4 * 1024;
/// 要求本文チャネルの容量（アイテム数）。
const REQ_CHAN_CAP: usize = 4;
/// SETTINGS 受信前に仮定する同時ストリーム上限（RFC は無制限だが、過大な並列で
/// REFUSED_STREAM を浴びないよう控えめにする）。
const DEFAULT_MAX_CONCURRENT: u32 = 100;
/// ストリーム ID の再利用打ち切り点（31bit 上限の手前）。
const STREAM_ID_LIMIT: u32 = 0x7000_0000;
/// 未送信の列（[`Inner::out`]）がこの大きさに達した接続には、新しいストリームを割り当てない（B-832）。
///
/// アクターは書き出すたびに列を空にするので、溜まるのは書き込みが終わらない間に [`H2Mux::open`] が積んだ HEADERS と、
/// [`MAX_UNANSWERED`] までの返事だけ。少しずつ読む上流では、書き込みの期限（[`WriteWatch`]）は進むたびに数え直して切れず、
/// 受け手が去っても HEADERS は列に残るので、同時数を大きく知らせる上流にはこの上限しか効かない。正当な上流の一時の止まり（100 ms × 毎秒
/// 5 万要求 × 150 バイト = 0.75 MB）では達しない。
const MAX_UNSENT: usize = 1024 * 1024;
/// 1 回の read で受け取る最大バイト数。
const READ_CHUNK: usize = 64 * 1024;
/// 書き込みを待つ間に読んで生まれた送信（PING・SETTINGS の返事、WINDOW_UPDATE、RST_STREAM）がこれを超えて溜まったら、書き込みが
/// 終わるまで読むのを止める（PING を送り続けて読まない上流に、メモリを使わせない。B-833）。[`H2Mux::open`] が積んだ HEADERS は
/// 数えない（そちらの上限は [`MAX_UNSENT`]）。
const MAX_UNANSWERED: usize = 64 * 1024;
/// 接続が終わった後、受け終えた応答を渡し切るのを、受け手が 1 つも受け取らないまま待つ上限（B-771）。受け手の多くは自分の
/// 期限で去るが、期限の無い受け手（メッシュの HTTP/1.1・HBONE の書き込み、アプリの gRPC のストリーム）でもアクターが必ず
/// 終わるようにする。
const DELIVER_STALL_LIMIT: Duration = Duration::from_secs(300);

/// 上流への書き込みを、`write` が 1 回も完了しないまま待つ上限（[`WriteWatch`]。B-793）。HTTP/1.1 の上流への書き込みの期限と同じ長さ。
fn write_stall_limit() -> Duration {
    #[cfg(all(test, unix))]
    {
        LIMITS.with(|l| l.get().0)
    }
    #[cfg(not(all(test, unix)))]
    {
        crate::pool::WRITE_TIMEOUT
    }
}

/// 書けなくなった接続（[`read_out`]）で、届いている・届く途中の応答を読むのを待つ上限（B-793）。上流の応答の読み取りの期限と
/// 同じ長さで、開いているストリームの全部に対して 1 つ。WINDOW_UPDATE を返せないので、上流が送れるのは残りのウィンドウの分だけ。
fn unwritable_limit() -> Duration {
    #[cfg(all(test, unix))]
    {
        LIMITS.with(|l| l.get().1)
    }
    #[cfg(not(all(test, unix)))]
    {
        crate::pool::READ_TIMEOUT
    }
}

#[cfg(all(test, unix))]
thread_local! {
    /// 試験の [`write_stall_limit`]・[`unwritable_limit`]
    static LIMITS: Cell<(Duration, Duration)> =
        const { Cell::new((crate::pool::WRITE_TIMEOUT, crate::pool::READ_TIMEOUT)) };
}

const ERR_NO_ERROR: u32 = 0x0;
const ERR_PROTOCOL: u32 = 0x1;
const ERR_FLOW_CONTROL: u32 = 0x3;
const ERR_STREAM_CLOSED: u32 = 0x5;
const ERR_REFUSED_STREAM: u32 = 0x7;
const ERR_CANCEL: u32 = 0x8;

/// 上流からの応答断片。正常終了は [`RespRx::recv`] の `None` で表す。
#[derive(Debug)]
pub(crate) enum UpResp {
    /// 最終応答の head（1xx は捨てる）。
    Head {
        status: u16,
        headers: Vec<(Bytes, Bytes)>,
    },
    /// 本文断片（ゼロコピー）。
    Data(Bytes),
    /// トレーラー（gRPC の grpc-status 等）。この後チャネルが閉じる。
    Trailers(Vec<(Bytes, Bytes)>),
    /// ストリームの異常終了（RST_STREAM・GOAWAY・接続断）。
    /// `retryable` は上流が要求を処理していないことが確実な場合（REFUSED_STREAM、GOAWAY の
    /// last_stream_id より後）だけ。接続断は応答 head より前でも `false` で、冪等な要求を
    /// 再送するかは受け手が決める（[`collect_up_to`]）。
    Reset { retryable: bool },
}

/// 応答断片の受信端。
///
/// B-771: チャネルが閉じたことだけでは正常な終わりとみなさない。アクターが送信端を `finish` で閉じるのは、応答を
/// END_STREAM まで受けて全部渡した後か、リセットで終わったストリームの `Reset` まで渡し終えた後だけ。途中で切れた応答と、
/// 期限まで受け取られなかった応答（[`deliver_complete`]）の送信端は `finish` せずに捨てるので、チャネルが満杯で `Reset` を
/// 積めなくても、残りを読み切った後に `Reset` を返す。以前は `None`（正常な終わり）に見え、切れた応答が完了として渡っていた。
///
/// 送信端は接続の共有の状態（`Inner::streams`）にあり、閉じるのはアクターがストリームを外すとき（`pump_streams` と
/// `run_actor` の終わりの処理）だけ。終わりの処理を通らずにアクターのタスクだけが消えたとき（ランタイムの停止）は、
/// [`ActorShared`] の Drop が `finish` せずに捨てる（受け手には `Reset`。B-1163）。
pub(crate) struct RespRx(Receiver<UpResp>);

impl RespRx {
    /// 次の断片を待つ。`None` は、END_STREAM まで届いた応答を全部返した後か、アクターが積んだ `Reset` を返した後だけ
    /// （`Reset` を見ないまま `None` になれば、応答は最後まで届いている）。
    pub(crate) fn recv(&self) -> impl Future<Output = Option<UpResp>> + '_ {
        poll_fn(|cx| {
            self.0
                .poll_recv_or(cx, || Some(UpResp::Reset { retryable: false }))
        })
    }

    /// 待たずに受ける。`None` は「次の断片は待つ事になる」。`Some` の中身は、[`Self::recv`] がその場で返す物と同じ。
    #[inline]
    pub(crate) fn try_recv(&self) -> Option<Option<UpResp>> {
        match self.0.try_recv() {
            TryRecv::Item(m) => Some(Some(m)),
            TryRecv::Closed => Some(
                self.0
                    .is_cut_off()
                    .then_some(UpResp::Reset { retryable: false }),
            ),
            TryRecv::Empty => None,
        }
    }

    /// 送信端が `finish` で閉じられていて、残りも無いか（= 次の `recv` は `None`）。
    pub(crate) fn is_finished(&self) -> bool {
        self.0.is_finished_cleanly()
    }
}

/// 開いたストリームのハンドル。drop するとアクターが RST_STREAM(CANCEL) を送る。
pub(crate) struct UpStream {
    /// 応答断片の受信端。
    pub resp_rx: RespRx,
    /// 要求本文の送信端（`open` で `end_stream = true` なら `None`）。drop で END_STREAM。
    pub req_tx: Option<Sender<Bytes>>,
    wake: Rc<ActorWake>,
}

impl UpStream {
    /// 要求本文の終端を送る（送信端を閉じる）。
    pub fn finish_request(&mut self) {
        if self.req_tx.take().is_some() {
            self.wake.notify.notify();
        }
    }
}

impl Drop for UpStream {
    fn drop(&mut self) {
        // 応答を読み切る前に捨てられた場合のキャンセル検知のためにアクターを起こす
        // （フィールドの drop はこの後だが、アクターが走るのは現在のタスクが譲った後）。
        self.wake.notify.notify();
        // B-833: 書き込みを待っているアクターにも、途中で捨てられたことを知らせる
        if !self.resp_rx.is_finished() {
            if let Some(alarm) = self.wake.alarm.get() {
                alarm.raise(LOOK_DROPPED);
                alarm.actor.wake_by_ref();
            }
        }
    }
}

/// 試験用: 送った本文を手元で読めるストリーム（メッシュの HTTP/1.1 → HTTP/2 の本文の試験）
#[cfg(all(test, feature = "mesh"))]
pub(crate) fn b1306_stream() -> (UpStream, Receiver<Bytes>) {
    let (_, resp_rx) = channel::<UpResp>(1);
    let (req_tx, req_rx) = channel::<Bytes>(1024);
    let wake = Rc::new(ActorWake {
        notify: Notify::new(),
        alarm: OnceCell::new(),
    });
    let st = UpStream {
        resp_rx: RespRx(resp_rx),
        req_tx: Some(req_tx),
        wake,
    };
    (st, req_rx)
}

/// ストリームの持ち主がアクターを起こす口
struct ActorWake {
    /// 待っているアクターを起こす
    notify: Notify,
    /// 書き込みを待っているアクターに、見るものがあることを知らせる（アクターが動き始めたときに入れる。B-833）
    alarm: OnceCell<Arc<Alarm>>,
}

// ============================================================================
// 接続の共有状態
// ============================================================================

type StreamMap = super::stream::StreamIdMap<StreamSlot>;

/// アクター側のストリーム状態。
struct StreamSlot {
    resp_tx: Sender<UpResp>,
    /// 要求本文の受信端（本文なし・送信完了で `None`）。
    req_rx: Option<Receiver<Bytes>>,
    /// ウィンドウ待ちの本文断片（`(buf, 送信済みオフセット)`）。
    req_chunk: Option<(Bytes, usize)>,
    /// END_STREAM を送ったか。
    local_closed: bool,
    /// [`ST_REMOTE_CLOSED`]・[`ST_RESET`]・[`ST_TRACKED`]・[`ST_AWAIT_HEAD`] の組。
    state: u8,
    /// ストリームの送信ウィンドウ。
    send_window: i64,
    /// 応答チャネルが満杯の間に受けた断片。
    resp_queue: VecDeque<UpResp>,
    /// 下流へ渡したが WINDOW_UPDATE していない受信バイト数（詰め物は受けた時点で渡したものとして足す）。
    recv_delivered: u32,
    /// 受けたが WINDOW_UPDATE していない受信バイト数（`recv_delivered` + 保留中の本文）。[`ST_TRACKED`] の間だけ正しい。
    recv_unacked: u32,
}

/// END_STREAM（または RST_STREAM）を受けた。
const ST_REMOTE_CLOSED: u8 = 1;
/// アクターが RST_STREAM を送る/受けたなど、以後フレームを送らない。
const ST_RESET: u8 = 1 << 1;
/// 受信ウィンドウの残りを DATA ごとに数えている（[`StreamSlot::recv_unacked`]。B-790）。
///
/// DATA の経路は `state` を 1 回見て、保留の無いストリームでは何も数えない。数えなくてよいのは、保留が無ければ、
/// WINDOW_UPDATE していない分は `recv_delivered`（ウィンドウの半分に達した時点で返すので、それ未満）と、この周回で届いた分
/// （読み取り 1 回 = [`READ_CHUNK`] と、前から残る途中までの 1 フレーム）だけで、ウィンドウに届かないから。
/// [`pump_streams`] がチャネルの満杯で保留を残したときに立て（[`note_backlog`]）、保留が無くなった後の WINDOW_UPDATE で
/// 下ろす（[`credit_stream`]）。
const ST_TRACKED: u8 = 1 << 2;
/// 最終応答の head をまだ受けていない（ストリームを開いた時に立て、[`on_headers`] が下ろす）。立っている間の DATA は
/// 不正な応答（RFC 9113 §8.1）。`state` に置くので、DATA の速い道（`state == 0`）に判定は増えない（B-1353）。
const ST_AWAIT_HEAD: u8 = 1 << 3;

const _: () = assert!(
    STREAM_RECV_WINDOW / 2
        + READ_CHUNK as u32
        + (FrameHeader::SIZE as u32 + defaults::MAX_FRAME_SIZE)
        <= STREAM_RECV_WINDOW
);

impl StreamSlot {
    #[inline(always)]
    fn is(&self, bits: u8) -> bool {
        self.state & bits != 0
    }
}

struct Inner {
    hpack_enc: HpackEncoder,
    fenc: FrameEncoder,
    /// 送信キュー（アクターが書き出す）。
    out: Vec<u8>,
    next_id: u32,
    streams: StreamMap,
    peer_max_concurrent: u32,
    peer_initial_window: i64,
    peer_max_frame: usize,
    conn_send_window: i64,
    /// 受けたが WINDOW_UPDATE していない受信バイト数（接続レベル。下流へ渡したかは見ない。[`credit_connection`]）。
    conn_recv_unacked: u32,
    /// GOAWAY 受信済み・送信済み（新規ストリーム不可）。
    goaway: bool,
    /// 送信キューを書き出したら接続を終える（上流が閉じた、または接続の誤りの GOAWAY を積んだ）。
    closing: bool,
    /// 満杯のチャネルに保留を残した（前の書き込みの後に。[`pump_streams`] が立て、書き込みの前に下ろす。B-833）
    held: bool,
}

struct Shared {
    inner: RefCell<Inner>,
    /// アクターを起こす。
    wake: Rc<ActorWake>,
    /// アクターが終了した（接続断・アイドル切断）。
    dead: Cell<bool>,
    /// `:scheme`（TLS 上の h2 なら `https`）。
    https: bool,
    /// `host` ヘッダを落とさずに送る（Linkerd の HTTP/1.1 → HTTP/2 の昇格。相手のプロキシが HTTP/1.1 に戻すときに
    /// 使う。メッシュのみ。F-223）
    #[cfg(feature = "mesh")]
    keep_host: Cell<bool>,
}

impl Shared {
    /// 始めたばかりの接続の状態（送信キューの先頭にプリフェース・SETTINGS・接続ウィンドウの WINDOW_UPDATE を積む）
    fn new(https: bool) -> Rc<Self> {
        let fenc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(defaults::CONNECTION_PREFACE);
        out.extend_from_slice(&fenc.encode_settings(
            &[
                (0x2, 0),                  // ENABLE_PUSH
                (0x4, STREAM_RECV_WINDOW), // INITIAL_WINDOW_SIZE
                (0x6, MAX_HEADER_LIST),    // MAX_HEADER_LIST_SIZE
            ],
            false,
        ));
        out.extend_from_slice(
            &fenc.encode_window_update(0, CONN_RECV_WINDOW - defaults::CONNECTION_WINDOW_SIZE),
        );
        Rc::new(Shared {
            inner: RefCell::new(Inner {
                hpack_enc: HpackEncoder::new(defaults::HEADER_TABLE_SIZE as usize),
                fenc,
                out,
                next_id: 1,
                streams: StreamMap::default(),
                peer_max_concurrent: DEFAULT_MAX_CONCURRENT,
                peer_initial_window: defaults::INITIAL_WINDOW_SIZE as i64,
                peer_max_frame: defaults::MAX_FRAME_SIZE as usize,
                conn_send_window: defaults::CONNECTION_WINDOW_SIZE as i64,
                conn_recv_unacked: 0,
                goaway: false,
                closing: false,
                held: false,
            }),
            wake: Rc::new(ActorWake {
                notify: Notify::new(),
                alarm: OnceCell::new(),
            }),
            dead: Cell::new(false),
            https,
            #[cfg(feature = "mesh")]
            keep_host: Cell::new(false),
        })
    }
}

/// アクターが持つ共有の状態。アクターのタスクがどう消えても（終わりの処理を通った・`block_on` を抜けるときに落とされた・一度も
/// poll されなかった）、接続を死んだものにして、残ったストリームの送信端を捨てる。
///
/// B-1163: プールはスレッドローカルで、`block_on` をまたいで残るが、アクターのタスクは `block_on` を抜けるときに落ちる（B-1152）。
/// 印を付けるのが `run_actor` の終わりの処理だけだった間は、持ち主の居ない接続がプールに生きた接続として残り、同じスレッドの次の
/// `block_on` で同じ宛先への要求がそこへ割り当てられて、誰も書かず・読まず、応答を待ち続けた。
struct ActorShared(Rc<Shared>);

impl std::ops::Deref for ActorShared {
    type Target = Shared;

    #[inline(always)]
    fn deref(&self) -> &Shared {
        &self.0
    }
}

impl Drop for ActorShared {
    fn drop(&mut self) {
        self.dead.set(true);
        // アクターは `inner` を借りたまま待たないので、借りられないのは巻き戻しの途中だけ（中身は共有の状態と一緒に落ちる）
        let Ok(mut g) = self.inner.try_borrow_mut() else {
            return;
        };
        g.out = Vec::new();
        let streams = std::mem::take(&mut g.streams);
        // 送信端の Drop は受け手を起こすので、借用の外で落とす
        drop(g);
        drop(streams);
    }
}

/// 上流 HTTP/2 接続のハンドル（プールが保持し、`open` でストリームを割り当てる）。
#[derive(Clone)]
pub(crate) struct H2Mux {
    sh: Rc<Shared>,
}

/// 上流へ転送しない要求ヘッダか（疑似ヘッダ・ホップバイホップ・Host・Expect・Content-Length）。
///
/// `te` は HTTP/2 では `trailers` 以外を送ってはならない（RFC 9113 §8.2.2）。
#[inline]
fn skip_request_header(name: &[u8], value: &[u8]) -> bool {
    name.starts_with(b":")
        || name.eq_ignore_ascii_case(b"connection")
        || name.eq_ignore_ascii_case(b"keep-alive")
        || name.eq_ignore_ascii_case(b"proxy-connection")
        || name.eq_ignore_ascii_case(b"transfer-encoding")
        || name.eq_ignore_ascii_case(b"upgrade")
        || name.eq_ignore_ascii_case(b"host")
        || name.eq_ignore_ascii_case(b"expect")
        || name.eq_ignore_ascii_case(b"content-length")
        || (name.eq_ignore_ascii_case(b"te") && !value.eq_ignore_ascii_case(b"trailers"))
}

impl H2Mux {
    /// 接続済みトランスポートで HTTP/2 を開始し、アクターを spawn する。
    ///
    /// プリフェース・SETTINGS・接続ウィンドウの WINDOW_UPDATE は送信キューの先頭に積むだけで、
    /// サーバの SETTINGS を待たずに直ちにストリームを開ける（RFC 9113 §3.4）。
    pub(crate) fn start<S>(io: S, https: bool, idle_timeout: Duration) -> Self
    where
        S: MuxIo + Unpin + 'static,
    {
        let sh = Shared::new(https);
        crate::runtime::spawn(run_actor(io, ActorShared(sh.clone()), idle_timeout));
        Self { sh }
    }

    /// 新しいストリームを割り当てられるか（接続が生きていて、GOAWAY 前で、同時数と未送信の列に余裕がある）。
    pub(crate) fn has_capacity(&self) -> bool {
        if self.sh.dead.get() {
            return false;
        }
        let g = self.sh.inner.borrow();
        !g.goaway
            && (g.streams.len() as u32) < g.peer_max_concurrent
            && g.next_id < STREAM_ID_LIMIT
            && g.out.len() < MAX_UNSENT
    }

    /// `host` ヘッダを送るようにする（Linkerd の昇格。F-223）。
    #[cfg(feature = "mesh")]
    pub(crate) fn set_keep_host(&self) {
        self.sh.keep_host.set(true);
    }

    /// 接続が終了しているか（プールから外す）。
    pub(crate) fn is_dead(&self) -> bool {
        self.sh.dead.get()
    }

    #[inline]
    fn skip(&self, name: &[u8], value: &[u8]) -> bool {
        #[cfg(feature = "mesh")]
        if self.sh.keep_host.get() && name.eq_ignore_ascii_case(b"host") {
            return false;
        }
        skip_request_header(name, value)
    }

    /// ストリームを開いて HEADERS を送信キューへ積む。割り当てられなければ `None`。
    ///
    /// `end_stream` が `true` なら本文なし（HEADERS に END_STREAM）。`false` なら返り値の
    /// `req_tx` で本文を送り、送信端を閉じる（[`UpStream::finish_request`]）と END_STREAM になる。
    pub(crate) fn open<'h, I>(
        &self,
        method: &[u8],
        path: &[u8],
        authority: &[u8],
        headers: I,
        end_stream: bool,
    ) -> Option<UpStream>
    where
        I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
    {
        if !self.has_capacity() {
            return None;
        }
        let mut g = self.sh.inner.borrow_mut();
        let id = g.next_id;

        // HTTP/2 はヘッダ名の小文字必須（RFC 9113 §8.2）。既に小文字の名前は借用のまま。
        let mut lowered: Vec<NameSlot<'h>> = Vec::new();
        for (name, value) in headers.clone() {
            if self.skip(name, value) {
                continue;
            }
            if name.iter().any(|b| b.is_ascii_uppercase()) {
                let mut buf = crate::pool::lowered_header_name_buf_get();
                buf.extend_from_slice(name);
                buf.make_ascii_lowercase();
                lowered.push(NameSlot::Owned(buf));
            } else {
                lowered.push(NameSlot::Borrowed(name));
            }
        }
        let scheme: &[u8] = if self.sh.https { b"https" } else { b"http" };
        // CONNECT（ambient の HBONE。メッシュのみ）は `:scheme`・`:path` を送らない（RFC 9113 §8.5。Envoy の上流の符号化と同じ）。
        // B-941: クライアントの、パスの在る CONNECT は下流の入口の検査で断る。ここでパスが在るのは、運用者の設定した変換
        // （ルートの `prefix_rewrite`・メソッドを書き換える Proxy-Wasm のフィルタ）を通った要求だけ。形を理由にここで断らない:
        // 呼び出し側は `None` を上流の失敗に数えるので、クライアントが健全な上流を外れ値検出で外せるようになる
        #[cfg(feature = "mesh")]
        let connect = method == b"CONNECT";
        #[cfg(not(feature = "mesh"))]
        let connect = false;
        let mut list: Vec<(&[u8], &[u8], bool)> = Vec::with_capacity(lowered.len() + 4);
        list.push((b":method", method, false));
        if !connect {
            list.push((b":scheme", scheme, false));
        }
        list.push((b":authority", authority, false));
        if !connect {
            list.push((b":path", path, false));
        }
        let mut li = 0usize;
        for (name, value) in headers {
            if self.skip(name, value) {
                continue;
            }
            // B-322: 資格情報は never-indexed で送る。この接続は別のクライアントの要求と共有するので、動的テーブルに
            // 入れると他の利用者の値を推測でき（符号の長さで当否が分かる）た（F39。RFC 7541 §7.1.3）
            let name = lowered[li].as_slice();
            let sensitive = matches!(
                name,
                b"authorization" | b"proxy-authorization" | b"cookie" | b"set-cookie"
            );
            list.push((name, value, sensitive));
            li += 1;
        }
        let block = match g.hpack_enc.encode(&list) {
            Ok(b) => b,
            Err(e) => {
                warn!("[h2-upstream] HPACK encode error: {}", e);
                return None;
            }
        };
        drop(list);
        for slot in lowered {
            if let NameSlot::Owned(buf) = slot {
                crate::pool::lowered_header_name_buf_put(buf);
            }
        }

        // HEADERS（+ 必要なら CONTINUATION）を送信キューへ。アクターの外から送信キューに積むのはここだけ（本文・終端・取り消しは
        // アクターを起こすだけで、フレームはアクターが作る）。外から既に開いているストリームの HEADERS（トレーラ）を積む所を
        // 足すと、書き込みに失敗したときの [`first_unsent`] が、送り済みの要求をやり直せると誤る（B-793）。
        let max = g.peer_max_frame;
        let inner = &mut *g;
        if block.len() <= max {
            inner
                .fenc
                .encode_headers_into(&mut inner.out, id, &block, end_stream, true, None);
        } else {
            inner.fenc.encode_headers_into(
                &mut inner.out,
                id,
                &block[..max],
                end_stream,
                false,
                None,
            );
            let mut off = max;
            while off < block.len() {
                let end = (off + max).min(block.len());
                let frame =
                    inner
                        .fenc
                        .encode_continuation(id, &block[off..end], end == block.len());
                inner.out.extend_from_slice(&frame);
                off = end;
            }
        }
        g.next_id += 2;

        let (resp_tx, resp_rx) = channel::<UpResp>(RESP_CHAN_CAP);
        let (req_tx, req_rx) = if end_stream {
            (None, None)
        } else {
            let (t, r) = channel::<Bytes>(REQ_CHAN_CAP);
            (Some(t), Some(r))
        };
        let send_window = g.peer_initial_window;
        g.streams.insert(
            id,
            StreamSlot {
                resp_tx,
                req_rx,
                req_chunk: None,
                local_closed: end_stream,
                state: ST_AWAIT_HEAD,
                send_window,
                resp_queue: VecDeque::new(),
                recv_delivered: 0,
                recv_unacked: 0,
            },
        );
        drop(g);
        self.sh.wake.notify.notify();
        Some(UpStream {
            resp_rx: RespRx(resp_rx),
            req_tx,
            wake: self.sh.wake.clone(),
        })
    }
}

// ============================================================================
// アクター
// ============================================================================

/// 受信側の状態（アクターのローカル。共有しない）。
struct RecvState {
    buf: Vec<u8>,
    start: usize,
    decoder: FrameDecoder,
    hpack_dec: HpackDecoder,
    /// CONTINUATION 組み立て中のヘッダブロック `(stream_id, end_stream, block)`。
    cont: Option<(u32, bool, Vec<u8>)>,
}

impl RecvState {
    fn new() -> Self {
        let mut hpack_dec = HpackDecoder::new(defaults::HEADER_TABLE_SIZE as usize);
        hpack_dec.set_max_header_list_size(MAX_HEADER_LIST as usize);
        Self {
            buf: Vec::with_capacity(READ_CHUNK),
            start: 0,
            decoder: FrameDecoder::with_raw_padded_data(defaults::MAX_FRAME_SIZE),
            hpack_dec,
            cont: None,
        }
    }

    /// 受信したバイトを足す
    #[inline]
    fn push(&mut self, data: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
    }
}

/// 接続エラー（アクターを終了させる）。
struct ConnError;

// ----------------------------------------------------------------------------
// 接続の読み書き（B-833）
// ----------------------------------------------------------------------------

/// アクターが持つ接続。書き込みを待つ間も同じ接続を読むために、書き込みの状態を接続の外（[`Self::Write`]）に持つ。
pub(crate) trait MuxIo: AsyncReadRent + BufferedReadState + AsRawFd {
    /// 進行中の書き込み 1 回。接続を借りない。投入済みの操作とバッファを持つので、終わるまで捨てない（捨てるのは接続を
    /// 終えるときだけ）
    type Write;

    /// `buf[at..]` の書き込みを始める（部分書き込みでよい）
    fn begin_write(&mut self, buf: Vec<u8>, at: usize) -> Self::Write;

    /// 書き込みを進める。終わったら、書いたバイト数と `buf` を返す（その後は poll しない）
    fn poll_write(
        &mut self,
        write: &mut Self::Write,
        cx: &mut Context<'_>,
    ) -> Poll<BufResult<usize, Vec<u8>>>;

    /// 待たずに 1 回読む（`buf` は空で、容量まで）。読めるものが無い・平文の出ないレコードだけだったなら `WouldBlock`
    fn try_read(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>>;

    /// 直前の [`Self::poll_write`] の `Pending` は、空きの待ちでなく、実行器への譲りか（B-908。生の `writev(2)` で書く接続だけ）
    #[cfg(veil_rt_uring)]
    fn write_yielded(_write: &Self::Write) -> bool {
        false
    }
}

#[cfg(not(veil_aio))]
type SocketWriteFuture = crate::runtime::tcp::WriteFuture<SlicedIoBuf<Vec<u8>>>;
#[cfg(veil_aio)]
type SocketWriteFuture = crate::runtime::AioWriteFuture<SlicedIoBuf<Vec<u8>>>;

/// 本物の接続の書き込み
pub(crate) enum MuxWrite {
    /// 平文・kTLS（カーネルが暗号化する）
    Socket(SocketWriteFuture),
    /// ユーザー空間の TLS
    Tls(crate::tls_writev::ClientTlsWrite),
}

impl MuxWrite {
    #[inline]
    pub(crate) fn socket(io: &TcpStream, buf: Vec<u8>, at: usize) -> Self {
        let mut buf = SlicedIoBuf::new(buf);
        buf.advance(at);
        Self::Socket(io.write(buf))
    }

    #[inline]
    pub(crate) fn poll(
        &mut self,
        fd: crate::runtime::handle::RawFd,
        conn: Option<&mut rustls::ClientConnection>,
        cx: &mut Context<'_>,
    ) -> Poll<BufResult<usize, Vec<u8>>> {
        match self {
            Self::Socket(write) => std::pin::Pin::new(write)
                .poll(cx)
                .map(|(res, buf)| (res, buf.into_inner())),
            Self::Tls(write) => write.poll(fd, conn.map(|conn| &mut **conn), cx),
        }
    }

    /// [`MuxIo::write_yielded`]
    #[cfg(veil_rt_uring)]
    pub(crate) fn yielded(&self) -> bool {
        matches!(self, Self::Tls(write) if write.pending_is_yield())
    }
}

impl MuxIo for TcpStream {
    type Write = MuxWrite;

    #[inline]
    fn begin_write(&mut self, buf: Vec<u8>, at: usize) -> MuxWrite {
        MuxWrite::socket(self, buf, at)
    }

    #[inline]
    fn poll_write(
        &mut self,
        write: &mut MuxWrite,
        cx: &mut Context<'_>,
    ) -> Poll<BufResult<usize, Vec<u8>>> {
        write.poll(self.as_raw_fd(), None, cx)
    }

    fn try_read(&mut self, mut buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
        (recv_into(self.as_raw_fd(), &mut buf), buf)
    }
}

/// ソケットから待たずに 1 回読んで `buf` に足す（受信のスクラッチを通す。書き込みを待つ間だけの経路）
pub(crate) fn recv_into(
    fd: crate::runtime::handle::RawFd,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    crate::tls_writev::with_rx_scratch(|chunk| loop {
        match crate::pool::recv_now(fd, chunk) {
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                return Ok(n);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    })
}

/// [`Alarm::look`]: 書き込みの見張りのタイマーが満了した、または張っていない
const LOOK_TIMER: u8 = 1;
/// [`Alarm::look`]: 可読の待ちが終わった、または張っていない
const LOOK_READABLE: u8 = 1 << 1;
/// [`Alarm::look`]: 満杯のチャネルに保留がある（空きを待つ登録が要る）
const LOOK_HELD: u8 = 1 << 2;
/// [`Alarm::look`]: 受け手が応答の途中で去った
const LOOK_DROPPED: u8 = 1 << 3;
/// [`Alarm::look`]: 今の書き込みは止まっている（起きるたびに見る）
const LOOK_STALLED: u8 = 1 << 4;

/// 書き込みを待つアクターが、書き込みのほかに見るものの印（B-793・B-833）。
///
/// 待たされた書き込み（io_uring では毎回）が見るのは [`Self::look`] の 1 バイトだけで、0 なら何もせずに待つ。書き込みの完了を
/// 待っているのに起きたことだけでは、止まったとみなせない（io_uring の SEND は実行器の park まで提出されず、その前にほかの
/// タスクの通知でアクターが起きる）。印は、書き込みを待っていない間に起きたことも、次の書き込みまで覚えている。
///
/// アクターのタスクは移らず、Waker も変わらないので、接続の始めに取った Waker を持ち続けてよい。立てる・下ろすのは全部
/// アクターのスレッド（タイマー・ソケットの完了の Waker はワーカーの実行器が呼ぶ）なので、読んで書くだけにする。
struct Alarm {
    look: AtomicU8,
    actor: Waker,
}

impl Alarm {
    #[inline(always)]
    fn look(&self) -> u8 {
        self.look.load(Ordering::Relaxed)
    }

    #[inline]
    fn raise(&self, bits: u8) {
        self.look.store(self.look() | bits, Ordering::Relaxed);
    }

    #[inline]
    fn lower(&self, bits: u8) {
        self.look.store(self.look() & !bits, Ordering::Relaxed);
    }
}

/// [`WriteWatch`] のタイマーの Waker
struct TimerWake(Arc<Alarm>);

impl Wake for TimerWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.raise(LOOK_TIMER);
        self.0.actor.wake_by_ref();
    }
}

/// 可読の待ちの Waker
struct ReadableWake(Arc<Alarm>);

impl Wake for ReadableWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.raise(LOOK_READABLE);
        self.0.actor.wake_by_ref();
    }
}

/// 書き込みを待つ間の読み取りが使う、アクターの状態
struct Beside<'a> {
    sh: &'a Shared,
    rs: &'a mut RecvState,
    scratch: &'a mut Vec<u8>,
    /// [`pump_streams`] の走査用
    ids: &'a mut Vec<u32>,
}

/// [`WriteWatch::write_all`] が書き切れなかった理由
enum WriteEnd {
    /// 失敗した・止まった・上流が閉じた。以後この接続には書けない（届いた応答は読んで渡す。[`read_out`]）
    Unwritable,
    /// 待つ間に読んだフレーム・読み取りの誤り。続きは読めない
    Conn,
}

/// [`WriteWatch::attend`] の結果
enum Attended {
    /// 書き込みの完了を待つ
    Wait,
    /// 接続を読んだ・ストリームを駆動した
    Worked,
    End(WriteEnd),
}

/// アクターの待ち: 上流への書き込みと、その止まりの見張り（B-793）、接続の可読（B-833）。
///
/// **見張り**: [`write_stall_limit`] からその 2 倍までの間、`write` が 1 回も完了しなければ諦める。測るのは進みで、全体の時間では
/// ない（大きい本文を 1 回で書いても、`write` が完了し続けていれば切らない。ユーザー空間の TLS の `write` は、最大 64 KiB の平文を
/// 流し切って 1 回）。考え方はサーバの側（`http2::connection` の `watch_write`。B-487）と同じ: 書き込みごとにタイマーを張らず、
/// 張ったものを使い回し、満了したときに、張ってから書き込みが進んだかを見る。時計とタイマーの表に触るのは、満了したときだけ。
///
/// **可読の待ち**: 接続に 1 つを張りっぱなしにする（io_uring では POLL_ADD 1 つ。通知で起きても取り消さない）。書き込みを待つ間に
/// 可読になれば [`LOOK_READABLE`] が立ち、[`Self::attend`] が読む（接続を閉じると決まってから始めた書き込みでは、読まない）。
///
/// 不変条件: ソケットを読むのは、[`Self::poll_readable`] が真を返した直後の 1 回だけ。真を返すと待ちは消費済みで、次に
/// `poll_readable` を呼ぶまで張られない = 張ってある間に読むことは無いので、可読で終わった待ちは必ず、まだ読んでいないデータか
/// EOF・ソケットの誤りを指す。破ると、読み終えたデータの可読を信じて io_uring の RECV を出し、次のデータが届くまで通知も期限も
/// 見なくなる。待ちを張れなかっただけ（SQE が取れない。B-24）のときは、可読とみなさずに張り直す（[`Self::settle_readable`]）。
/// 待ちそのものが誤りで終わったら真にする（続く読み取りが、その誤りを見る）。
struct WriteWatch {
    alarm: Arc<Alarm>,
    sleep: Option<crate::runtime::time::Sleep>,
    /// 完了した `write` の数
    done: u32,
    /// タイマーを張ったときの `done`
    mark: u32,
    readable: crate::runtime::tcp::ReadableFd,
    /// [`ReadableWake`]
    readable_waker: Waker,
    /// 今の書き込みを待つ間に読んで生まれた、未送信のバイト数（[`MAX_UNANSWERED`]）
    unanswered: usize,
}

impl WriteWatch {
    /// 接続ごとに 1 回、アクターのタスクの中で作る（確保はここだけ）。
    async fn new(fd: crate::runtime::handle::RawFd) -> Self {
        let actor = poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;
        let alarm = Arc::new(Alarm {
            look: AtomicU8::new(LOOK_TIMER | LOOK_READABLE),
            actor,
        });
        Self {
            sleep: None,
            done: 0,
            mark: 0,
            readable: crate::runtime::tcp::wait_readable_fd(fd),
            readable_waker: Waker::from(Arc::new(ReadableWake(alarm.clone()))),
            unanswered: 0,
            alarm,
        }
    }

    /// `buf` を全部書いて返す。待つ間に接続が可読になれば、読んで処理する。
    async fn write_all<S: MuxIo>(
        &mut self,
        io: &mut S,
        beside: &mut Beside<'_>,
        mut buf: Vec<u8>,
    ) -> Result<Vec<u8>, WriteEnd> {
        let mut at = 0;
        while at < buf.len() {
            let mut write = io.begin_write(buf, at);
            let (res, returned) = poll_fn(|cx| {
                if let Poll::Ready(r) = io.poll_write(&mut write, cx) {
                    return Poll::Ready(Ok(r));
                }
                if self.alarm.look() == 0 {
                    return Poll::Pending;
                }
                match self.attend(io, beside, cx) {
                    // ユーザー空間の TLS だけは、読み取りが残りの暗号文を書き切ることがある（`answer_records_now`）。ほかは
                    // 書き込みの待ちが張ってあるので、見に行かない（reactor では `send(2)` の空振りになる）。
                    //
                    // B-908: 譲りの `Pending` なら、読んでも書き直さずに実行器へ戻る（自分は起こし済み）。譲りの刈り取りが可読を
                    // 知らせるので、書き直すと、WINDOW_UPDATE を返し続ける上流へ送る間、列の後ろへ回らない
                    #[cfg(veil_rt_uring)]
                    Attended::Worked if S::write_yielded(&write) => Poll::Pending,
                    Attended::Worked if io.reads_may_complete_inline() => {
                        io.poll_write(&mut write, cx).map(Ok)
                    }
                    Attended::Wait | Attended::Worked => Poll::Pending,
                    Attended::End(end) => Poll::Ready(Err(end)),
                }
            })
            .await?;
            buf = returned;
            match res {
                Ok(n) if n > 0 => {
                    self.done = self.done.wrapping_add(1);
                    at += n;
                }
                // 送信バッファの空き待ちは `write` の実装に任せる（`AsyncWriteRentExt::write_all` と同じ）
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                res => {
                    debug!("[h2-upstream] write error: {:?}", res);
                    return Err(WriteEnd::Unwritable);
                }
            }
        }
        if self.alarm.look() & LOOK_STALLED != 0 {
            self.alarm.lower(LOOK_STALLED);
            self.unanswered = 0;
        }
        Ok(buf)
    }

    /// 書き込みを待つ間に印が立っていた: 見張りの満了を見て、可読なら読み、止まっている間のストリームの世話をする。
    ///
    /// 待つ間に接続を閉じると決まったら（[`Inner::closing`]）、その場で書き込みを諦める（後ろに積まれた GOAWAY は書けない）。
    /// 閉じると決まってから始めた書き込みは、超過の GOAWAY などを運ぶので、読まずに、完了か見張りの期限を待つ（B-856）。
    #[cold]
    #[inline(never)]
    fn attend<S: MuxIo>(
        &mut self,
        io: &mut S,
        beside: &mut Beside<'_>,
        cx: &mut Context<'_>,
    ) -> Attended {
        let look = self.alarm.look();
        if look & LOOK_TIMER != 0 && self.check() {
            return Attended::End(WriteEnd::Unwritable);
        }
        // 待つ間に閉じると決まれば下でその場で終えるので、ここで閉じると決まっているのは、この書き込みを始める前から
        if beside.sh.inner.borrow().closing {
            return Attended::Wait;
        }
        self.alarm.lower(LOOK_HELD | LOOK_DROPPED);
        // 保留だけなら、書き込みの直前に駆動したばかりなので、空きを待つ登録だけでよい
        let mut drive = look & (LOOK_DROPPED | LOOK_STALLED) != 0;
        let mut worked = false;
        let mut taken = 0;
        while self.unanswered <= MAX_UNANSWERED {
            if taken >= READ_CHUNK {
                // ほかのタスクに譲ってから続ける（可読の待ちは、そのときに張る）
                cx.waker().wake_by_ref();
                break;
            }
            if !io.has_buffered_read_data()
                && (self.alarm.look() & LOOK_READABLE == 0 || !self.poll_readable())
            {
                break;
            }
            let n = match self.read_beside(io, beside) {
                Ok(n) => n,
                Err(end) => return Attended::End(end),
            };
            // 平文の出ないレコードも 16 KiB に数える（送り続ける上流で終わらなくならないように）。ユーザー空間の TLS の `try_read` は
            // 1 回で 16 KiB の生の読みを最大 4 回するので、ここの 1 回の poll は最大 16 回・256 KiB（B-880）
            taken += n.max(READ_CHUNK / 4);
            worked = true;
            drive &= n == 0;
        }
        if drive {
            if self.drive_beside(beside) {
                return Attended::End(WriteEnd::Unwritable);
            }
            worked = true;
        }
        if worked || look & LOOK_HELD != 0 {
            self.alarm.raise(LOOK_STALLED);
            watch_streams(beside.sh, cx);
        }
        if worked {
            Attended::Worked
        } else {
            Attended::Wait
        }
    }

    /// 1 回読んで、届いたフレームを処理し、ストリームを駆動する（駆動ごとに読むのは [`READ_CHUNK`] まで。受信ウィンドウの
    /// 数え方の前提。[`ST_TRACKED`]）
    fn read_beside<S: MuxIo>(
        &mut self,
        io: &mut S,
        beside: &mut Beside<'_>,
    ) -> Result<usize, WriteEnd> {
        let (res, buf) = io.try_read(std::mem::take(beside.scratch));
        *beside.scratch = buf;
        let n = match res {
            Ok(0) => {
                // 応答はもう届かない。残りの書き込みを待たずに終える
                beside.sh.inner.borrow_mut().closing = true;
                return Err(WriteEnd::Unwritable);
            }
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                beside.scratch.clear();
                return Ok(0);
            }
            Err(e) => {
                debug!("[h2-upstream] read error: {}", e);
                return Err(WriteEnd::Conn);
            }
        };
        beside.rs.push(&beside.scratch[..n]);
        beside.scratch.clear();
        {
            let mut g = beside.sh.inner.borrow_mut();
            let queued = g.out.len();
            let handled = handle_frames(&mut g, beside.rs);
            self.unanswered += g.out.len() - queued;
            if let Err(ConnError) = handled {
                return Err(WriteEnd::Conn);
            }
        }
        // 書き込みを待つ間に決まった接続の受信ウィンドウの超過。今の書き込みの後ろに積まれた GOAWAY は書けない
        if self.drive_beside(beside) {
            return Err(WriteEnd::Unwritable);
        }
        Ok(n)
    }

    /// 書けない間の [`pump_streams`]: 応答を渡し、去った受け手を片付ける。要求の本文は積まない（送信ウィンドウが無いことにする。
    /// 戻すまでに抜ける道は無い）。接続のウィンドウは、返さずに超過だけを見る。接続を閉じると決まっていれば真
    fn drive_beside(&mut self, beside: &mut Beside<'_>) -> bool {
        let mut g = beside.sh.inner.borrow_mut();
        let queued = g.out.len();
        let window = std::mem::replace(&mut g.conn_send_window, 0);
        pump_streams(&mut g, beside.ids);
        credit_connection(&mut g, false);
        if !g.closing {
            g.conn_send_window = window;
        }
        self.unanswered += g.out.len() - queued;
        g.closing
    }

    /// 満了した・張っていない: 張ってから 1 回も進んでいなければ真、そうでなければ張り直す。
    #[cold]
    #[inline(never)]
    fn check(&mut self) -> bool {
        if self.sleep.take().is_some() && self.mark == self.done {
            debug!("[h2-upstream] write stalled: the upstream does not read");
            return true;
        }
        self.mark = self.done;
        self.alarm.lower(LOOK_TIMER);
        let mut sleep = crate::runtime::time::sleep(write_stall_limit());
        // 登録だけ（最初の poll では終わらない）
        let waker = Waker::from(Arc::new(TimerWake(self.alarm.clone())));
        let _ = std::pin::Pin::new(&mut sleep).poll(&mut Context::from_waker(&waker));
        self.sleep = Some(sleep);
        false
    }

    /// 接続が可読か。偽なら待ちが張ってあり（張れなければ、張り直しに起きる）、可読になれば [`LOOK_READABLE`] が立ってアクターが
    /// 起きる。真なら待ちは消費済みで、
    /// 呼び出し側は続けて 1 回読む
    #[inline]
    fn poll_readable(&mut self) -> bool {
        self.alarm.lower(LOOK_READABLE);
        let polled = std::pin::Pin::new(&mut self.readable)
            .poll(&mut Context::from_waker(&self.readable_waker));
        self.settle_readable(polled)
    }

    /// 可読の待ちを見た結果を、印と [`Self::poll_readable`] の答えにする
    #[inline]
    fn settle_readable(&self, polled: Poll<std::io::Result<()>>) -> bool {
        match polled {
            Poll::Pending => false,
            Poll::Ready(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // 張れていないので、起こしてくれるものが無い: 実行器に戻って（SQ が空く）、張り直す
                self.alarm.raise(LOOK_READABLE);
                self.alarm.actor.wake_by_ref();
                false
            }
            Poll::Ready(_) => {
                self.alarm.raise(LOOK_READABLE);
                true
            }
        }
    }

    /// 待機。`true` = ソケット可読（読みに行く）、`false` = それ以外の起床（駆動し直す）。
    async fn wait_for_work(&mut self, sh: &Shared, idle: Option<Instant>) -> bool {
        let notified = sh.wake.notify.wait();
        let sleep = idle
            .map(|dl| crate::runtime::time::sleep(dl.saturating_duration_since(Instant::now())));
        let mut notified = std::pin::pin!(notified);
        let mut sleep = std::pin::pin!(sleep);
        poll_fn(|cx| {
            // io_uring は、張ってある待ちが終わるまで見に行かない。epoll は毎回 `poll(2)` で確かめる（B-75・B-769）。
            // kqueue は、届いたイベントのヒントが在れば確認を省く。ヒントは、もう読まれたデータを指さない（B-854）
            if (cfg!(not(veil_rt_uring)) || self.alarm.look() & LOOK_READABLE != 0)
                && self.poll_readable()
            {
                return Poll::Ready(true);
            }
            if notified.as_mut().poll(cx).is_ready() {
                return Poll::Ready(false);
            }
            if let Some(s) = sleep.as_mut().as_pin_mut() {
                if s.poll(cx).is_ready() {
                    return Poll::Ready(false);
                }
            }
            // ストリームごとの起床条件を登録する（要求本文の到着 / 応答チャネルの空き / キャンセル）。
            let mut g = sh.inner.borrow_mut();
            let conn_open = g.conn_send_window > 0;
            for st in g.streams.values_mut() {
                if st.resp_tx.is_closed() {
                    return Poll::Ready(false);
                }
                if !st.resp_queue.is_empty() && st.resp_tx.poll_ready(cx).is_ready() {
                    return Poll::Ready(false);
                }
                if st.req_chunk.is_none() && !st.is(ST_RESET) && conn_open && st.send_window > 0 {
                    if let Some(rx) = &st.req_rx {
                        match rx.poll_recv(cx) {
                            Poll::Ready(Some(b)) => {
                                st.req_chunk = Some((b, 0));
                                return Poll::Ready(false);
                            }
                            Poll::Ready(None) => return Poll::Ready(false),
                            Poll::Pending => {}
                        }
                    }
                }
            }
            Poll::Pending
        })
        .await
    }
}

/// 受信済みの完全フレームを全部処理する
fn handle_frames(g: &mut Inner, rs: &mut RecvState) -> Result<(), ConnError> {
    while let Some(frame) = next_frame(rs)? {
        handle_frame(g, rs, frame)?;
    }
    Ok(())
}

/// 止まった書き込みを待つ間の起床を登録する: 通知（新しいストリーム・キャンセル）と、保留のあるチャネルの空き。呼び出し側は
/// 駆動したばかりなので、すぐに渡せる保留は無い
fn watch_streams(sh: &Shared, cx: &mut Context<'_>) {
    // 溜まっていた通知の分はもう見た: 消費して、次の通知を待つ
    while std::pin::pin!(sh.wake.notify.wait()).poll(cx).is_ready() {}
    for st in sh.inner.borrow().streams.values() {
        if !st.resp_queue.is_empty() {
            let _ = st.resp_tx.poll_ready(cx);
        }
    }
}

async fn run_actor<S>(mut io: S, sh: ActorShared, idle_timeout: Duration)
where
    S: MuxIo + Unpin,
{
    let mut rs = RecvState::new();
    let mut scratch: Vec<u8> = Vec::with_capacity(READ_CHUNK);
    let mut ids: Vec<u32> = Vec::new();
    let mut idle_since: Option<Instant> = None;

    // 書き込みが失敗した・止まったとき、HEADERS を 1 バイトも書いていない最初のストリーム（B-793）
    let mut unwritable: Option<u32> = None;
    // 可読の待ちを持つので、`io` より先に捨てる
    let mut watch = WriteWatch::new(io.as_raw_fd()).await;
    let _ = sh.wake.alarm.set(watch.alarm.clone());
    // 平文の出なかった読み取りの数（下の 5。ユーザー空間の TLS だけが数える）
    let mut quiet_reads = 0u8;

    let _result: Result<(), ConnError> = async {
        'lap: loop {
            // 1. 受信済みの完全フレームを処理し、ストリームを駆動して送信キューを作る。
            {
                let mut g = sh.inner.borrow_mut();
                while let Some(frame) = next_frame(&mut rs)? {
                    handle_frame(&mut g, &mut rs, frame)?;
                }
                pump_streams(&mut g, &mut ids);
                credit_connection(&mut g, true);
                if g.streams.is_empty() {
                    if idle_since.is_none() {
                        idle_since = Some(Instant::now());
                    }
                } else {
                    idle_since = None;
                }
            }

            // 2. 送信キューを書き出す（書き出し中に積まれたものは次周回）。
            let out = {
                let mut g = sh.inner.borrow_mut();
                if g.out.is_empty() {
                    if g.closing {
                        return Err(ConnError);
                    }
                    None
                } else {
                    if std::mem::take(&mut g.held) {
                        watch.alarm.raise(LOOK_HELD);
                    }
                    Some(std::mem::take(&mut g.out))
                }
            };
            if let Some(out) = out {
                let mut beside = Beside {
                    sh: &sh,
                    rs: &mut rs,
                    scratch: &mut scratch,
                    ids: &mut ids,
                };
                let mut returned = match watch.write_all(&mut io, &mut beside, out).await {
                    Ok(returned) => returned,
                    Err(end) => {
                        // 送信キューにあるのは、書き込みの間に積まれた分だけで、1 バイトも書いていない。HEADERS は、
                        // `H2Mux::open` がその間に開いたストリームのもの
                        let unsent_from = first_unsent(&sh.inner.borrow().out);
                        match end {
                            WriteEnd::Unwritable => unwritable = Some(unsent_from),
                            WriteEnd::Conn => {
                                refuse_unsent(&mut sh.inner.borrow_mut(), unsent_from);
                            }
                        }
                        return Err(ConnError);
                    }
                };
                returned.clear();
                let mut g = sh.inner.borrow_mut();
                if g.out.is_empty() {
                    // 容量を保持したまま戻す（周回ごとの確保をしない）。
                    g.out = returned;
                }
                continue;
            }

            // 3. アイドル切断（ストリームが無いまま idle_timeout を過ぎた）。
            let idle_deadline = idle_since.map(|t| t + idle_timeout);
            if let Some(dl) = idle_deadline {
                if Instant::now() >= dl {
                    // 先に dead にしてから書く（書き出しの待ちの間にストリームを割り当てさせない）。
                    sh.dead.set(true);
                    let frame = sh.inner.borrow().fenc.encode_goaway(0, ERR_NO_ERROR, &[]);
                    let mut beside = Beside {
                        sh: &sh,
                        rs: &mut rs,
                        scratch: &mut scratch,
                        ids: &mut ids,
                    };
                    let _ = watch.write_all(&mut io, &mut beside, frame).await;
                    return Ok(());
                }
            }

            'wait: loop {
                // 4. 待つ: ソケット可読 / 新規ストリーム・キャンセル / 要求本文 / 応答チャネルの空き。
                if !io.has_buffered_read_data() {
                    let woke = watch.wait_for_work(&sh, idle_deadline).await;
                    if !woke {
                        continue 'lap; // 本文・チャネルの空き・notify・タイマー → 1 へ。
                    }
                }

                // 5. 読む（可読になっている / TLS の復号済み平文がある）。平文の出ない TLS のレコード（KeyUpdate・
                //    NewSessionTicket）だけなら、読み取りの中で次の平文を待たずに `WouldBlock` で戻る（B-769。待つと、新しい
                //    ストリームの HEADERS も本文も書けず、アイドルの期限も働かなかった）。
                let (res, buf) = io.read_ready(std::mem::take(&mut scratch)).await;
                scratch = buf;
                match res {
                    Ok(0) => {
                        sh.inner.borrow_mut().closing = true;
                    }
                    Ok(n) => {
                        rs.push(&scratch[..n]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        // 平文が出ていないのでストリームの状態は変わっていない: 1〜3 を通らずに待ちへ戻る（途中までの
                        // レコードごとに通ると、大きな応答で 1 レコードにつき数周になる）
                        if io.reads_may_complete_inline() {
                            quiet_reads = quiet_reads.wrapping_add(1);
                            if !quiet_reads.is_multiple_of(QUIET_READS_PER_LAP) {
                                scratch.clear();
                                continue 'wait;
                            }
                        }
                    }
                    Err(e) => {
                        debug!("[h2-upstream] read error: {}", e);
                        return Err(ConnError);
                    }
                }
                break;
            }
            scratch.clear();
        }
    }
    .await;

    // 終了: 以後は割り当てない。ソケットと受信のバッファは、下で受け手を待つ間に持たない。
    sh.dead.set(true);
    if let Some(unsent_from) = unwritable {
        let mut beside = Beside {
            sh: &sh,
            rs: &mut rs,
            scratch: &mut scratch,
            ids: &mut ids,
        };
        let _ = read_out(&mut io, &mut watch, &mut beside, unsent_from).await;
    }
    drop(watch);
    drop((io, rs, scratch));
    let streams = {
        let mut g = sh.inner.borrow_mut();
        // 送れなかったもの（プールやハンドルが共有の状態を持ち続けても残さない）
        g.out = Vec::new();
        std::mem::take(&mut g.streams)
    };
    let mut complete: Vec<StreamSlot> = Vec::new();
    for mut st in streams.into_values() {
        if st.is(ST_REMOTE_CLOSED) {
            // 上流はもう読まない: 要求本文の送り手を待たせない
            st.req_rx = None;
            st.req_chunk = None;
            complete.push(st);
            continue;
        }
        // 途中で切れた応答: 渡せる分だけ渡し、`finish` せずに送信端を捨てる（受け手には残りの後に `Reset` が見える。
        // 接続断では上流が処理したかどうか分からない。再送可否は呼び出し側がメソッドで判断）。
        while let Some(msg) = st.resp_queue.pop_front() {
            if st.resp_tx.try_send(msg).is_err() {
                break;
            }
        }
    }
    deliver_complete(complete, DELIVER_STALL_LIMIT).await;
}

/// 1 バイトも書いていない送信キュー `out` で HEADERS が待っているストリームの、最小の ID（無ければ `u32::MAX`。B-793）。これ以降の
/// ストリームは上流に届いていないので、やり直せる。先頭のフレームの ID では決めない（既に開いているストリームの DATA・
/// RST_STREAM・WINDOW_UPDATE が混ざっても、送り済みの要求を届いていないとみなさない）。
#[cold]
fn first_unsent(mut out: &[u8]) -> u32 {
    let mut first = u32::MAX;
    while let Some((h, rest)) = out.split_first_chunk::<{ FrameHeader::SIZE }>() {
        if h[3] == FrameType::Headers as u8 {
            first = first.min(u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]));
        }
        let len = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
        out = rest.get(len..).unwrap_or_default();
    }
    first
}

/// 書けなくなった接続のストリームの、要求の本文を放す。`unsent_from` 以降（[`first_unsent`]）は、やり直せる誤りで終える
#[cold]
fn refuse_unsent(g: &mut Inner, unsent_from: u32) {
    for (&id, st) in g.streams.iter_mut() {
        // 本文の送り手を待たせない
        st.local_closed = true;
        st.req_rx = None;
        st.req_chunk = None;
        if id >= unsent_from {
            st.state |= ST_RESET | ST_REMOTE_CLOSED;
            st.resp_queue.push_back(UpResp::Reset { retryable: true });
        }
    }
}

/// 書けなくなった接続の残りを読む（B-793）: 送るのだけをやめ、開いているストリームが無くなる・上流が閉じる・期限
/// （[`unwritable_limit`]）のどれかまで、届く応答を受けて渡す。上流が応答を END_STREAM まで送って閉じた・要求の本文の途中で
/// 413 を返して閉じたときの応答は、書き込みが失敗した時点ではカーネルの受信の列にある（HTTP/1.1 が、本文の書き込みに失敗した後に
/// 応答を読むのと同じ）。以前は読まずに終わり、受け手に `Reset` を渡していた。
///
/// 呼び出し側は先に `dead` を立てる（新しいストリームは割り当てられない）。`unsent_from` 以降のストリームは HEADERS を 1 バイトも
/// 書いていないので、やり直せる誤りで終える。残ったストリームは、呼び出し側が接続の終わりと同じに片付ける。
async fn read_out<S>(
    io: &mut S,
    watch: &mut WriteWatch,
    beside: &mut Beside<'_>,
    unsent_from: u32,
) -> Result<(), ConnError>
where
    S: MuxIo,
{
    let Beside {
        sh,
        rs,
        scratch,
        ids,
    } = beside;
    let deadline = Instant::now() + unwritable_limit();
    refuse_unsent(&mut sh.inner.borrow_mut(), unsent_from);
    loop {
        {
            let mut g = sh.inner.borrow_mut();
            while let Some(frame) = next_frame(rs)? {
                handle_frame(&mut g, rs, frame)?;
            }
            pump_streams(&mut g, ids);
            credit_connection(&mut g, false);
            // PING・SETTINGS の返事、WINDOW_UPDATE、RST_STREAM は送れない
            g.out.clear();
            if g.closing || g.streams.is_empty() {
                return Ok(());
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if !io.has_buffered_read_data() && !watch.wait_for_work(sh, Some(deadline)).await {
            continue;
        }
        let read = io.read_ready(std::mem::take(&mut **scratch));
        let Ok((res, buf)) = crate::runtime::time::timeout(left, read).await else {
            // 期限。`scratch` は読み取りと一緒に捨てたので、続けて読まない（容量 0 の読み取りは EOF に見える）
            break;
        };
        **scratch = buf;
        match res {
            Ok(0) => sh.inner.borrow_mut().closing = true,
            Ok(n) => rs.buf.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => {
                debug!("[h2-upstream] read error: {}", e);
                return Err(ConnError);
            }
        }
        scratch.clear();
    }
    debug!("[h2-upstream] gave up reading a connection that cannot be written");
    Ok(())
}

/// 接続が終わった後、最後まで受けた応答（とリセットで終わったもの）の残りを渡し切る（B-771。以前はチャネルに入らない分を
/// 捨て、切れた本文が正常な終わりに見えた）。新しく届くものは無いので残りは減る一方で、受け手が去れば捨て、`stall` の間
/// 1 つも受け取られなければ諦める（送信端を `finish` せずに捨てるので、受け手には `Reset` が見える）。
async fn deliver_complete(mut rest: Vec<StreamSlot>, stall: Duration) {
    while !rest.is_empty() {
        let step = poll_fn(|cx| deliver_step(&mut rest, cx));
        if crate::runtime::time::timeout(stall, step).await.is_err() {
            debug!(
                "[h2-upstream] {} response(s) not read after the connection ended; giving up",
                rest.len()
            );
            return;
        }
    }
}

/// チャネルに空きのある分だけ渡し、渡し終えたストリーム（受け手が去ったものを含む）を `rest` から除く。1 つも進まなければ
/// `Pending`（満杯のチャネルの全部に起床を登録してある）。
fn deliver_step(rest: &mut Vec<StreamSlot>, cx: &mut Context<'_>) -> Poll<()> {
    let mut progress = false;
    let mut i = 0;
    while let Some(st) = rest.get_mut(i) {
        while !st.resp_queue.is_empty() && st.resp_tx.poll_ready(cx).is_ready() {
            progress = true;
            if let Some(msg) = st.resp_queue.pop_front() {
                if st.resp_tx.try_send(msg).is_err() {
                    // 受け手が去った
                    st.resp_queue.clear();
                }
            }
        }
        if st.resp_queue.is_empty() {
            progress = true;
            rest.swap_remove(i).resp_tx.finish();
        } else {
            i += 1;
        }
    }
    if progress {
        Poll::Ready(())
    } else {
        Poll::Pending
    }
}

/// 受信バッファから完全フレームを 1 つ取り出す。
fn next_frame(rs: &mut RecvState) -> Result<Option<Frame>, ConnError> {
    let avail = rs.buf.len() - rs.start;
    if avail < FrameHeader::SIZE {
        compact(rs);
        return Ok(None);
    }
    let header = rs.decoder.decode_header(&rs.buf[rs.start..]).map_err(|e| {
        debug!("[h2-upstream] frame header error: {}", e);
        ConnError
    })?;
    let total = FrameHeader::SIZE + header.length as usize;
    if avail < total {
        compact(rs);
        return Ok(None);
    }
    let payload = &rs.buf[rs.start + FrameHeader::SIZE..rs.start + total];
    let frame = rs.decoder.decode(&header, payload).map_err(|e| {
        debug!("[h2-upstream] frame decode error: {}", e);
        ConnError
    })?;
    rs.start += total;
    Ok(Some(frame))
}

/// 消費済みの先頭を詰める（未消費が少ないときだけコピーが走る）。
fn compact(rs: &mut RecvState) {
    if rs.start == 0 {
        return;
    }
    if rs.start == rs.buf.len() {
        rs.buf.clear();
    } else {
        rs.buf.drain(..rs.start);
    }
    rs.start = 0;
}

fn rst(g: &mut Inner, id: u32, code: u32) {
    let frame = g.fenc.encode_rst_stream(id, code);
    g.out.extend_from_slice(&frame);
}

/// ストリームで渡した受信バイト数を WINDOW_UPDATE で返す（`recv_delivered` がウィンドウの半分に達したとき）。
fn credit_stream(st: &mut StreamSlot, id: u32, out: &mut Vec<u8>, fenc: &FrameEncoder) {
    out.extend_from_slice(&fenc.encode_window_update(id, st.recv_delivered));
    // `ST_TRACKED` でなければ意味の無い値（数え始めるときに決め直す）
    st.recv_unacked = st.recv_unacked.saturating_sub(st.recv_delivered);
    st.recv_delivered = 0;
    if st.resp_queue.is_empty() {
        st.state &= !ST_TRACKED;
    }
}

/// 本文の断片を保留の列に積む。断片が [`RESP_QUEUE_COMPACT`] 個溜まっていれば、小さい断片は直前の断片の後ろへ写す（B-790:
/// 1 バイトの DATA を大量に送られると、ウィンドウの中でも、1 バイトごとに `Bytes` とその確保を 1 つずつ溜めていた）。
///
/// 溜まるまでは写さない（ゼロコピーのまま）。[`ST_TRACKED`] は、受け手が追いついていても、読み取り 1 回にそのストリームの断片が
/// チャネルの容量より多く入っていれば立つので、小さいメッセージのストリーミングでも普通にここを通る。溜まった後に
/// [`SMALL_DATA`] より小さい断片が残るのは、直前の断片が `MERGED_DATA_MAX - SMALL_DATA` より大きいときだけなので、列の断片は
/// [`RESP_QUEUE_COMPACT`] + ウィンドウ / [`SMALL_DATA`]（約 320 個）まで。
fn push_data(queue: &mut VecDeque<UpResp>, data: Bytes) {
    if data.len() < SMALL_DATA {
        if data.is_empty() {
            return;
        }
        if queue.len() >= RESP_QUEUE_COMPACT {
            if let Some(UpResp::Data(tail)) = queue.back_mut() {
                if tail.len() + data.len() <= MERGED_DATA_MAX {
                    let mut merged = std::mem::take(tail)
                        .try_into_mut()
                        .unwrap_or_else(|shared| BytesMut::from(&shared[..]));
                    merged.extend_from_slice(&data);
                    *tail = merged.freeze();
                    return;
                }
            }
        }
    }
    queue.push_back(UpResp::Data(data));
}

/// 保留を残したストリームの受信ウィンドウを数え始める（既に数えていれば続ける）。
///
/// `delivered` は、この周回で渡して、まだ `recv_delivered` に足していないバイト数。
fn note_backlog(st: &mut StreamSlot, delivered: u32) {
    if !st.is(ST_TRACKED) {
        if st.resp_queue.len() > RESP_QUEUE_COMPACT {
            for msg in std::mem::take(&mut st.resp_queue) {
                match msg {
                    UpResp::Data(b) => push_data(&mut st.resp_queue, b),
                    msg => st.resp_queue.push_back(msg),
                }
            }
        }
        let queued: usize = st
            .resp_queue
            .iter()
            .map(|m| if let UpResp::Data(b) = m { b.len() } else { 0 })
            .sum();
        st.recv_unacked = st.recv_delivered + delivered + queued as u32;
        st.state |= ST_TRACKED;
    }
    if st.is(ST_REMOTE_CLOSED) {
        // 終わりまで受けたストリームは `recv_delivered` に足さない（もう WINDOW_UPDATE を返さない）
        st.recv_unacked = st.recv_unacked.saturating_sub(delivered);
    }
}

/// 接続の受信ウィンドウを、受けた分だけ返す（B-1043。ウィンドウの半分に達したとき）。
///
/// 下流へ渡したかは見ない。上流の接続は別々のクライアントの要求が共有するので、読まれない応答の溜まりが接続のウィンドウを
/// 使ったままだと、ほかのクライアントの応答まで止まる（以前は渡した分だけを返し、読まれない応答が 9〜15 本で、残りの全部が止まった）。
/// 溜まりは接続のウィンドウで抑えない（上限は [`CONN_RECV_WINDOW`] の説明）。
///
/// `writable` は、積んだものをこの後すぐに書き出すか。書き込みが止まっている間・書けなくなった後は偽で、返さずに数え続ける
/// （積んだだけの WINDOW_UPDATE は上流に見えない）。守る上流では、返していない量はウィンドウを超えないので、超えていれば断る
/// （書ける間は半分で返すので、超えるのは、返せない間に送り続ける上流だけ）。
#[inline]
fn credit_connection(g: &mut Inner, writable: bool) {
    let n = g.conn_recv_unacked;
    if n < CONN_RECV_WINDOW / 2 {
        return;
    }
    if n > CONN_RECV_WINDOW {
        refuse_connection(g);
    } else if writable {
        g.out.extend_from_slice(&g.fenc.encode_window_update(0, n));
        g.conn_recv_unacked = 0;
    }
}

/// 上流が接続の受信ウィンドウを超えて送った: GOAWAY を積み、書き出したら接続を終える（B-790）。
///
/// 接続の送信ウィンドウを 0 にする。`closing` を見るのは送信キューが空のときだけなので（書き出しの経路に判定を足さない）、
/// 要求の本文を送り続けると、いつまでも終わらない。以後はフレームを読まないので、ウィンドウは戻らない（書き込みを待つ間も
/// 読まない。[`WriteWatch::attend`]）。
#[cold]
fn refuse_connection(g: &mut Inner) {
    if !g.closing {
        debug!("[h2-upstream] connection flow-control window exceeded by the upstream");
        g.closing = true;
        g.goaway = true;
        g.out
            .extend_from_slice(&g.fenc.encode_goaway(0, ERR_FLOW_CONTROL, &[]));
    }
    g.conn_send_window = 0;
}

/// DATA の中身を 1 つ処理する（詰め物は [`padded_data`] が先に外す）。
#[inline(always)]
fn stream_data(g: &mut Inner, stream_id: u32, end_stream: bool, data: Vec<u8>) {
    // 接続の分は、どのストリーム宛てでも（終わった・断った・表に無いものも）ここで 1 回だけ数える（B-1043）
    g.conn_recv_unacked += data.len() as u32;
    match g.streams.get_mut(&stream_id) {
        Some(st) if st.state == 0 => {
            if !data.is_empty() {
                st.resp_queue.push_back(UpResp::Data(Bytes::from(data)));
            }
            if end_stream {
                st.state |= ST_REMOTE_CLOSED;
            }
        }
        Some(st) => gated_data(st, stream_id, end_stream, data, &mut g.out, &g.fenc),
        // 閉じたストリーム宛て: 読み捨てる。
        None => {}
    }
}

/// END_STREAM まで受けたストリームに、さらに DATA・HEADERS が届いた: RST_STREAM(STREAM_CLOSED) で断る（RFC 9113 §5.1。
/// B-791）。受け終えた応答はそのまま渡し切り、正常に終える。断るのは 1 回だけ（以後は [`ST_RESET`] で読み捨てる）。
#[cold]
fn refuse_after_end(st: &mut StreamSlot, id: u32, out: &mut Vec<u8>, fenc: &FrameEncoder) {
    st.state |= ST_RESET;
    st.local_closed = true;
    st.req_rx = None;
    st.req_chunk = None;
    out.extend_from_slice(&fenc.encode_rst_stream(id, ERR_STREAM_CLOSED));
}

/// 上流がストリームの受信ウィンドウを超えて送った: RST_STREAM(FLOW_CONTROL_ERROR) で断る（RFC 9113 §5.2・§6.9.1。B-790）。
/// 受け手には、受けていた分の後に誤りの終わりを渡す（切れた応答を完結に見せない）。
#[cold]
fn refuse_overrun(st: &mut StreamSlot, id: u32, out: &mut Vec<u8>, fenc: &FrameEncoder) {
    debug!(
        "[h2-upstream] stream {} flow-control window exceeded by the upstream",
        id
    );
    st.state |= ST_RESET | ST_REMOTE_CLOSED;
    st.local_closed = true;
    st.req_rx = None;
    st.req_chunk = None;
    st.resp_queue.push_back(UpResp::Reset { retryable: false });
    out.extend_from_slice(&fenc.encode_rst_stream(id, ERR_FLOW_CONTROL));
}

/// 上流が応答の HEADERS より前に DATA を送った（RFC 9113 §8.1 の不正な応答。B-1353）: そのストリームだけを
/// RST_STREAM(PROTOCOL_ERROR) で断る。以前は本文として受け手へ渡していたので、溜める上限を超える分を送る上流の応答が、
/// ステータス 0 の応答として流れた。
#[cold]
fn refuse_data_before_head(st: &mut StreamSlot, id: u32, out: &mut Vec<u8>, fenc: &FrameEncoder) {
    debug!("[h2-upstream] stream {} sent DATA before HEADERS", id);
    st.state |= ST_RESET | ST_REMOTE_CLOSED;
    st.local_closed = true;
    st.req_rx = None;
    st.req_chunk = None;
    st.resp_queue.push_back(UpResp::Reset { retryable: false });
    out.extend_from_slice(&fenc.encode_rst_stream(id, ERR_PROTOCOL));
}

/// [`stream_data`] の続き: 受信ウィンドウを数えているストリーム・終わった・断ったストリーム・応答の HEADERS を
/// まだ受けていないストリーム宛ての DATA。
#[inline(never)]
fn gated_data(
    st: &mut StreamSlot,
    id: u32,
    end_stream: bool,
    data: Vec<u8>,
    out: &mut Vec<u8>,
    fenc: &FrameEncoder,
) {
    let len = data.len() as u32;
    if st.is(ST_RESET | ST_REMOTE_CLOSED) {
        // キャンセルした・断ったストリーム宛てと、END_STREAM の後: 本文に足さない。
        if !st.is(ST_RESET) {
            refuse_after_end(st, id, out, fenc);
        }
        return;
    }
    if st.is(ST_AWAIT_HEAD) {
        // このフレームは捨てる。
        refuse_data_before_head(st, id, out, fenc);
        return;
    }
    if st.recv_unacked + len > STREAM_RECV_WINDOW {
        // このフレームは捨てる。
        refuse_overrun(st, id, out, fenc);
        return;
    }
    st.recv_unacked += len;
    push_data(&mut st.resp_queue, Bytes::from(data));
    if end_stream {
        st.state |= ST_REMOTE_CLOSED;
    }
}

/// 詰め物つきの DATA（`payload` は長さの 1 バイト・中身・詰め物。デコーダが長さを確かめてある）。
///
/// 詰め物と長さの 1 バイトもウィンドウを使う（RFC 9113 §6.9.1）。溜めないので、受けた時点で渡したものとして返す
/// （返さないと、詰め物の累計がウィンドウの半分〈ストリーム 128 KiB・接続 2 MiB〉を超えると、上流が送れなくなり、応答が止まり得る。
/// B-790）。
#[cold]
fn padded_data(g: &mut Inner, stream_id: u32, end_stream: bool, mut payload: Vec<u8>) {
    let pad = payload.first().copied().unwrap_or(0) as usize;
    let overhead = 1 + pad as u32;
    payload.truncate(payload.len().saturating_sub(pad));
    let data = payload.split_off(payload.len().min(1));
    if let Some(st) = g.streams.get_mut(&stream_id) {
        if !st.is(ST_RESET | ST_REMOTE_CLOSED) {
            if !st.is(ST_TRACKED) {
                note_backlog(st, 0);
            }
            if st.recv_unacked + overhead + data.len() as u32 > STREAM_RECV_WINDOW {
                // 下の `stream_data` は、接続の分を数えて中身を捨てる
                refuse_overrun(st, stream_id, &mut g.out, &g.fenc);
            } else {
                st.recv_unacked += overhead;
                st.recv_delivered += overhead;
                if st.recv_delivered >= STREAM_RECV_WINDOW / 2 {
                    credit_stream(st, stream_id, &mut g.out, &g.fenc);
                }
            }
        }
    }
    g.conn_recv_unacked += overhead;
    stream_data(g, stream_id, end_stream, data);
}

/// 受信フレーム 1 つを処理する。
fn handle_frame(g: &mut Inner, rs: &mut RecvState, frame: Frame) -> Result<(), ConnError> {
    // CONTINUATION の途中に他のフレームが来たら接続エラー（RFC 9113 §6.10）。
    if rs.cont.is_some() && !matches!(frame, Frame::Continuation { .. }) {
        return Err(ConnError);
    }
    match frame {
        Frame::Settings {
            ack: false,
            settings,
        } => {
            for (id, value) in settings {
                match id {
                    0x1 => g.hpack_enc.set_max_table_size(value as usize),
                    0x3 => g.peer_max_concurrent = value,
                    0x4 => {
                        if value > i32::MAX as u32 {
                            return Err(ConnError);
                        }
                        let delta = value as i64 - g.peer_initial_window;
                        g.peer_initial_window = value as i64;
                        for st in g.streams.values_mut() {
                            st.send_window += delta;
                        }
                    }
                    0x5 => {
                        // RFC 9113 §6.5.2: 16384〜16777215 の外は PROTOCOL_ERROR。0 を受け入れると HEADERS を
                        // CONTINUATION に分ける繰り返しが進まず、メモリが尽きるまでフレームを積んでいた
                        if !(defaults::MAX_FRAME_SIZE..=defaults::MAX_FRAME_SIZE_UPPER_LIMIT)
                            .contains(&value)
                        {
                            return Err(ConnError);
                        }
                        g.fenc.set_max_frame_size(value);
                        g.peer_max_frame = value as usize;
                    }
                    _ => {}
                }
            }
            let ack = g.fenc.encode_settings_ack();
            g.out.extend_from_slice(&ack);
        }
        Frame::Settings { ack: true, .. } => {}
        Frame::Ping { ack: false, data } => {
            let pong = g.fenc.encode_ping(&data, true);
            g.out.extend_from_slice(&pong);
        }
        Frame::Ping { ack: true, .. } => {}
        Frame::WindowUpdate {
            stream_id,
            increment,
        } => {
            if stream_id == 0 {
                g.conn_send_window += increment as i64;
                if g.conn_send_window > i32::MAX as i64 {
                    return Err(ConnError);
                }
            } else if let Some(st) = g.streams.get_mut(&stream_id) {
                st.send_window += increment as i64;
                // 断るのは 1 回だけ（繰り返されると、応答の列に `Reset` が増え続ける。B-790）
                if st.send_window > i32::MAX as i64 && !st.is(ST_RESET) {
                    st.state |= ST_RESET | ST_REMOTE_CLOSED;
                    st.resp_queue.push_back(UpResp::Reset { retryable: false });
                    rst(g, stream_id, ERR_FLOW_CONTROL);
                }
            }
        }
        Frame::Headers {
            stream_id,
            end_stream,
            end_headers,
            header_block,
            ..
        } => {
            if end_headers {
                on_headers(g, rs, stream_id, end_stream, &header_block)?;
            } else {
                rs.cont = Some((stream_id, end_stream, header_block));
            }
        }
        Frame::Continuation {
            stream_id,
            end_headers,
            header_block,
        } => {
            let Some((cid, end_stream, mut block)) = rs.cont.take() else {
                return Err(ConnError);
            };
            if cid != stream_id || block.len() + header_block.len() > MAX_HEADER_BLOCK {
                return Err(ConnError);
            }
            block.extend_from_slice(&header_block);
            if end_headers {
                on_headers(g, rs, stream_id, end_stream, &block)?;
            } else {
                rs.cont = Some((cid, end_stream, block));
            }
        }
        Frame::Data {
            stream_id,
            end_stream,
            data,
        } => stream_data(g, stream_id, end_stream, data),
        Frame::RstStream {
            stream_id,
            error_code,
        } => {
            if let Some(st) = g.streams.get_mut(&stream_id) {
                if !st.is(ST_REMOTE_CLOSED) {
                    st.resp_queue.push_back(UpResp::Reset {
                        retryable: error_code == ERR_REFUSED_STREAM,
                    });
                }
                st.state |= ST_RESET | ST_REMOTE_CLOSED;
                st.local_closed = true;
                st.req_rx = None;
                st.req_chunk = None;
            }
        }
        Frame::GoAway {
            last_stream_id,
            error_code,
            ..
        } => {
            debug!(
                "[h2-upstream] GOAWAY last_stream_id={} error={}",
                last_stream_id, error_code
            );
            g.goaway = true;
            for (&id, st) in g.streams.iter_mut() {
                if id > last_stream_id && !st.is(ST_REMOTE_CLOSED) {
                    // 上流は処理していない（RFC 9113 §6.8）→ 再送してよい。
                    st.resp_queue.push_back(UpResp::Reset { retryable: true });
                    st.state |= ST_RESET | ST_REMOTE_CLOSED;
                    st.local_closed = true;
                    st.req_rx = None;
                    st.req_chunk = None;
                }
            }
        }
        Frame::PushPromise { .. } => {
            // ENABLE_PUSH=0 を広告している。
            let frame = g.fenc.encode_goaway(0, ERR_PROTOCOL, &[]);
            g.out.extend_from_slice(&frame);
            return Err(ConnError);
        }
        // 詰め物つきの DATA（`FrameDecoder::with_raw_padded_data`）
        Frame::Unknown {
            frame_type,
            flags,
            stream_id,
            payload,
        } if frame_type == FrameType::Data as u8 => {
            padded_data(g, stream_id, flags & FrameFlags::END_STREAM != 0, payload);
        }
        Frame::Priority { .. } | Frame::Unknown { .. } => {}
    }
    Ok(())
}

/// 上流の応答の 1 つのヘッダブロックが不正か（[`on_headers`] の検査。B-318・B-388）。
/// `trailer` は最終応答のヘッダを受けた後のブロック（トレーラ）か。
fn malformed_response_fields(fields: &[HeaderField], trailer: bool, end_stream: bool) -> bool {
    if trailer && !end_stream {
        return true;
    }
    let mut regular_seen = false;
    let mut statuses = 0u32;
    fields.iter().any(|f| {
        if f.name.starts_with(b":") {
            if trailer || regular_seen || f.name.as_ref() != b":status" {
                return true;
            }
            statuses += 1;
            statuses > 1
        } else {
            regular_seen = true;
            !crate::http_utils::is_valid_header_name(&f.name)
                || !crate::http_utils::is_valid_header_value(&f.value)
        }
    })
}

/// 応答 HEADERS（head / 1xx / トレーラー）を処理する。HPACK の状態を保つため、閉じた
/// ストリーム宛てでも必ずデコードする。
fn on_headers(
    g: &mut Inner,
    rs: &mut RecvState,
    stream_id: u32,
    end_stream: bool,
    block: &[u8],
) -> Result<(), ConnError> {
    let fields = rs.hpack_dec.decode(block).map_err(|e| {
        debug!("[h2-upstream] HPACK decode error: {}", e);
        ConnError
    })?;
    let Some(st) = g.streams.get_mut(&stream_id) else {
        return Ok(());
    };
    if st.is(ST_RESET | ST_REMOTE_CLOSED) {
        // B-791: 終わった後のトレーラーも足さない（以前は 1 つごとに応答の列へ足していた）
        if !st.is(ST_RESET) {
            refuse_after_end(st, stream_id, &mut g.out, &g.fenc);
        }
        return Ok(());
    }
    // B-318: 上流の応答のフィールドは名前が token、値に CR・LF・NUL が無いものだけ受ける（RFC 9113 §8.2.1。
    // HPACK は任意のバイトを運べるので、HTTP/1.1 のクライアントへそのまま書くと応答を分割できた。F15）
    // B-388: 疑似ヘッダは応答のヘッダの先頭の `:status` 1 つだけ（RFC 9113 §8.3.2）。トレーラには置けず、
    // トレーラは END_STREAM で終わる（§8.1）。以前は `:` で始まるフィールドを検査せず、トレーラではそのまま
    // HTTP/1.1 のクライアントへ書いていた（CR・LF を含む名前・値で応答を分割できた）
    if malformed_response_fields(&fields, !st.is(ST_AWAIT_HEAD), end_stream) {
        st.state |= ST_RESET | ST_REMOTE_CLOSED;
        st.resp_queue.push_back(UpResp::Reset { retryable: false });
        rst(g, stream_id, ERR_PROTOCOL);
        return Ok(());
    }
    if st.is(ST_AWAIT_HEAD) {
        let mut status: u16 = 0;
        let mut headers = Vec::with_capacity(fields.len());
        for f in fields {
            if f.name.as_ref() == b":status" {
                status = std::str::from_utf8(&f.value)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
            } else if !f.name.starts_with(b":") {
                headers.push((f.name, f.value));
            }
        }
        if (100..200).contains(&status) {
            // 1xx（100 Continue / 103 Early Hints）は転送しない。最終応答を待つ。
            return Ok(());
        }
        if status == 0 {
            st.state |= ST_RESET | ST_REMOTE_CLOSED;
            st.resp_queue.push_back(UpResp::Reset { retryable: false });
            rst(g, stream_id, ERR_PROTOCOL);
            return Ok(());
        }
        st.state &= !ST_AWAIT_HEAD;
        st.resp_queue.push_back(UpResp::Head { status, headers });
    } else {
        let trailers = fields.into_iter().map(|f| (f.name, f.value)).collect();
        st.resp_queue.push_back(UpResp::Trailers(trailers));
    }
    if end_stream {
        st.state |= ST_REMOTE_CLOSED;
    }
    Ok(())
}

/// 全ストリームを 1 回駆動する: 応答断片の受け渡し・ストリームの WINDOW_UPDATE・要求本文の送信・完了と
/// キャンセルの片付け。`ids` は走査用の再利用バッファ。呼び出し側は、続けて [`credit_connection`] を呼ぶ。
fn pump_streams(g: &mut Inner, ids: &mut Vec<u32>) {
    ids.clear();
    ids.extend(g.streams.keys().copied());
    for &id in ids.iter() {
        let max_frame = g.peer_max_frame;
        let mut conn_window = g.conn_send_window;
        let inner_out = &mut g.out;
        let fenc = &g.fenc;
        let Some(st) = g.streams.get_mut(&id) else {
            continue;
        };

        // 下流が応答ハンドルを捨てた → キャンセル。
        if st.resp_tx.is_closed() {
            if !(st.is(ST_RESET) || (st.local_closed && st.is(ST_REMOTE_CLOSED))) {
                inner_out.extend_from_slice(&fenc.encode_rst_stream(id, ERR_CANCEL));
            }
            g.streams.remove(&id);
            continue;
        }

        // 応答断片を下流へ渡す（チャネルが空いている分だけ）。
        let mut delivered: u32 = 0;
        while let Some(msg) = st.resp_queue.pop_front() {
            let n = if let UpResp::Data(b) = &msg {
                b.len() as u32
            } else {
                0
            };
            match st.resp_tx.try_send(msg) {
                Ok(()) => delivered += n,
                Err(TrySendError::Full(msg)) => {
                    st.resp_queue.push_front(msg);
                    // B-790: 受信ウィンドウを数えるのは、保留を残したここからだけ（渡し切れたストリームには何も足さない）
                    g.held = true;
                    note_backlog(st, delivered);
                    break;
                }
                Err(TrySendError::Closed) => break,
            }
        }
        if delivered > 0 && !st.is(ST_REMOTE_CLOSED) {
            st.recv_delivered += delivered;
            if st.recv_delivered >= STREAM_RECV_WINDOW / 2 {
                credit_stream(st, id, inner_out, fenc);
            }
        }

        // 要求本文を送る（接続・ストリーム両方のウィンドウの範囲で）。
        while !st.local_closed && !st.is(ST_RESET) {
            if st.req_chunk.is_none() {
                match st.req_rx.as_ref().map(|rx| rx.try_recv()) {
                    Some(TryRecv::Item(b)) => st.req_chunk = Some((b, 0)),
                    Some(TryRecv::Empty) => break,
                    Some(TryRecv::Closed) | None => {
                        // 本文終端 → 空 DATA + END_STREAM（ウィンドウを消費しない）。
                        st.req_rx = None;
                        fenc.encode_data_into(inner_out, id, &[], true);
                        st.local_closed = true;
                        break;
                    }
                }
            }
            let Some((buf, off)) = st.req_chunk.as_mut() else {
                break;
            };
            let window = st.send_window.min(conn_window);
            if window <= 0 {
                break;
            }
            let n = (buf.len() - *off).min(window as usize).min(max_frame);
            if n > 0 {
                fenc.encode_data_into(inner_out, id, &buf[*off..*off + n], false);
                *off += n;
                st.send_window -= n as i64;
                conn_window -= n as i64;
            }
            if *off >= buf.len() {
                st.req_chunk = None;
            }
        }
        g.conn_send_window = conn_window;

        // 完了: 応答を最後まで渡し、受信側が閉じた。
        if st.is(ST_REMOTE_CLOSED) && st.resp_queue.is_empty() {
            if !st.local_closed && !st.is(ST_RESET) {
                // 上流が要求本文を読み切る前に応答を完了させた → 本文の送信を止める。
                g.out
                    .extend_from_slice(&g.fenc.encode_rst_stream(id, ERR_NO_ERROR));
            }
            // `finish` で正常な終わりにする（B-771。リセットで終わったものは `Reset` を渡してある）。
            if let Some(st) = g.streams.remove(&id) {
                st.resp_tx.finish();
            }
        }
    }
}

// ============================================================================
// プール（ワーカースレッドごと）
// ============================================================================

thread_local! {
    /// 上流 HTTP/2 接続のプール。キーは `PoolKeyStr`（平文 = 接続先、TLS = 接続先 + SNI + 検証有無）。
    static H2_MUX_POOL: RefCell<HashMap<String, Vec<H2Mux>>> = RefCell::new(HashMap::new());
}

/// プール内の接続でストリームを開く（空きのある接続が無ければ `None`）。死んだ接続は外す。
pub(crate) fn pool_open<'h, I>(
    key: &str,
    method: &[u8],
    path: &[u8],
    authority: &[u8],
    headers: I,
    end_stream: bool,
) -> Option<UpStream>
where
    I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
{
    H2_MUX_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        let conns = pool.get_mut(key)?;
        conns.retain(|m| !m.is_dead());
        for m in conns.iter() {
            if let Some(s) = m.open(method, path, authority, headers.clone(), end_stream) {
                crate::metrics::record_connection_pool_hit(key);
                return Some(s);
            }
        }
        crate::metrics::record_connection_pool_miss(key);
        None
    })
}

/// プールに生きている接続があるか（F-267: `veil::api::client` が自分で接続を張る前に見る）。
#[cfg(feature = "handler")]
pub(crate) fn pool_has_live(key: &str) -> bool {
    H2_MUX_POOL.with(|p| {
        p.borrow()
            .get(key)
            .is_some_and(|conns| conns.iter().any(|m| !m.is_dead()))
    })
}

/// 新しく張った接続をプールへ登録する（同時ストリームの上限に達したら次の接続を足す）。
pub(crate) fn pool_insert(key: &str, mux: H2Mux) {
    H2_MUX_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        if let Some(conns) = pool.get_mut(key) {
            conns.retain(|m| !m.is_dead());
            conns.push(mux);
            crate::metrics::set_connection_pool_size(key, conns.len());
            return;
        }
        crate::metrics::set_connection_pool_size(key, 1);
        pool.insert(key.to_string(), vec![mux]);
    });
}

// ============================================================================
// バッファ型の要求（本文を全部送って応答を全部受ける）
// ============================================================================

/// バッファ型で受けた上流 HTTP/2 応答。
pub struct H2cResponse {
    /// ステータスコード
    pub status: u16,
    /// レスポンスヘッダー（疑似ヘッダを除く）
    pub headers: Vec<(Bytes, Bytes)>,
    /// レスポンスボディ
    pub body: Bytes,
    /// トレーラー（gRPC の grpc-status 等）
    pub trailers: Vec<(Bytes, Bytes)>,
}

/// 下流へ流せる応答を 1 つにまとめる本文の上限（B-1353）。これを超えたら、集めた分を先に送り、残りを背圧つきで流す。
///
/// 上流が止まるまでに流す道が 1 ストリームで持つ量（この接続の側の 384 KiB〈[`CONN_RECV_WINDOW`] の説明〉と、下流の
/// 応答のチャネルの 64 KiB）より小さくし、受信ウィンドウと同じにする（まとめる間に要る WINDOW_UPDATE は 1 回）。
pub(crate) const RELAY_THRESHOLD: usize = 256 * 1024;

/// [`collect_up_to`] の失敗。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollectError {
    /// ストリームが異常終了した。`retryable` は上流が処理していないことが確実
    /// （REFUSED_STREAM・GOAWAY の範囲外）か、冪等な要求が応答 head より前に失敗した。
    Reset { retryable: bool },
    /// 応答断片の間隔が `read_timeout` を超えた。
    Timeout,
}

/// [`collect_up_to`] が応答の終わりまで行かずに止まった理由。
enum Stopped {
    Failed(CollectError),
    /// 本文が上限を超えたか、長さの無い応答の続きを待つ事になった: 見出しと集めた本文、続きの断片（待つ前なら空）。
    /// ストリームは開いたまま
    Over(Box<(H2cResponse, Bytes)>),
}

/// バッファ型の要求が、まとめた応答を返せなかった理由。
pub(crate) enum Unfinished {
    /// 失敗した（下流へ返すステータス。502・504）。
    Failed(u16),
    /// 応答の終わりまで集めずに返した（本文が上限の `LIMIT` を超えた・呼び出し側が流せる応答の続きを待つ事になった）。
    Over(Box<OpenResponse>),
}

/// 開いたまま返す応答: 見出しと集めた分と、まだ開いている上流のストリーム（B-1353・B-1354）。
///
/// `stream` から読まなければ、チャネルが満杯になって上流のウィンドウも返らないので、上流は止まる。
pub(crate) struct OpenResponse {
    /// 見出しと、集めた本文（トレーラーは空）
    pub resp: H2cResponse,
    /// `resp.body` に続く断片（待つ前に返した応答では空）
    pub next: Bytes,
    /// 残りを読むストリーム
    pub stream: UpStream,
}

impl Unfinished {
    /// 上限までに終わらなかった応答も失敗とみなす呼び出し側（`LIMIT` が溜める量の上限そのもの）が返すステータス。
    #[cfg(any(feature = "http3", feature = "handler"))]
    pub(crate) fn status(&self) -> u16 {
        match self {
            Unfinished::Failed(status) => *status,
            // B-281: 溜める上限を超えた
            Unfinished::Over(_) => 502,
        }
    }

    /// 本文の全体が要る呼び出し側が、残りを溜める上限（B-281）まで受けて 1 つにまとめる。`Err` は下流へ返すステータス。
    pub(crate) async fn collect_rest(self, read_timeout: Duration) -> Result<H2cResponse, u16> {
        let open = match self {
            Unfinished::Failed(status) => return Err(status),
            Unfinished::Over(open) => *open,
        };
        let mut resp = open.resp;
        // 集めた分の持ち主は 1 つなので、写さずに続きを足せる
        let mut body = BytesMut::from(resp.body);
        body.extend_from_slice(&open.next);
        loop {
            match crate::runtime::time::timeout(read_timeout, open.stream.resp_rx.recv()).await {
                Ok(Some(UpResp::Data(b))) => {
                    if body.len() + b.len() > crate::pool::MAX_COLLECTED_RESPONSE_BODY {
                        return Err(502);
                    }
                    body.extend_from_slice(&b);
                }
                Ok(Some(UpResp::Trailers(t))) => resp.trailers = t,
                Ok(Some(UpResp::Head { .. })) => {}
                // 見出しを受けた後なので再送しない
                Ok(Some(UpResp::Reset { .. })) => return Err(502),
                Ok(None) => break,
                Err(_) => return Err(504),
            }
        }
        resp.body = body.freeze();
        Ok(resp)
    }
}

#[cold]
fn over(resp: H2cResponse, next: Bytes) -> Stopped {
    Stopped::Over(Box::new((resp, next)))
}

/// 再送しない終わり方を呼び出し側へ返す形にする（失敗なら `stream` はここで落ちる）
#[cold]
fn unfinished(stopped: Stopped, stream: UpStream) -> Unfinished {
    match stopped {
        Stopped::Failed(CollectError::Reset { .. }) => Unfinished::Failed(502),
        Stopped::Failed(CollectError::Timeout) => Unfinished::Failed(504),
        Stopped::Over(part) => {
            let (resp, next) = *part;
            // B-1353: 見出しの無い応答は流さない（ステータス 0 の応答になる。上限の内で終わる応答は `collect_up_to` が失敗にする）
            if resp.status == 0 {
                return Unfinished::Failed(502);
            }
            Unfinished::Over(Box::new(OpenResponse { resp, next, stream }))
        }
    }
}

/// [`collect_up_to`] を溜める上限まで（試験用。上限を超えたら `Reset`）
#[cfg(all(test, unix))]
pub(crate) async fn collect_response(
    stream: &UpStream,
    idempotent: bool,
    read_timeout: Duration,
) -> Result<H2cResponse, CollectError> {
    const LIMIT: usize = crate::pool::MAX_COLLECTED_RESPONSE_BODY;
    match collect_up_to::<LIMIT, _>(stream, idempotent, read_timeout, |_| false).await {
        Ok(resp) => Ok(resp),
        Err(Stopped::Failed(e)) => Err(e),
        Err(Stopped::Over(_)) => Err(CollectError::Reset { retryable: false }),
    }
}

/// 続きを待つ前に、集めた分を返してよいか。長さを約束した応答は、今までどおり終わり（か上限）まで集める。
/// `caller` は、呼び出し側がこの見出しの応答を流せるか
#[cold]
fn may_return_before_wait(resp: &H2cResponse, caller: impl Fn(&H2cResponse) -> bool) -> bool {
    resp.trailers.is_empty()
        && !resp
            .headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(b"content-length"))
        && caller(resp)
}

/// ストリームの応答を最後まで受けて 1 つにまとめる。`read_timeout` は断片ごとの待ち時間の上限。本文が `LIMIT` を
/// 超えたら、そこまでを [`Stopped::Over`] で返す（`LIMIT` の内で終わる応答は、上限の値に依らず同じ道を通る）。
///
/// B-1354: 見出しの後で次の断片を待つ事になり、応答に `content-length` が無く、`open_before_wait` が真なら、そこまでを
/// [`Stopped::Over`] で返す（SSE・gRPC の server streaming を、終わりを待たずに届ける）。全部が届いている応答は通らない。
/// ただしチャネルは [`RESP_CHAN_CAP`] 項目なので、見出し + DATA がそれを超える長さの無い応答は、全部が届いていても、残りが
/// アクターの保留の列に在る間にここを通る事がある（返る中身は同じ）。
async fn collect_up_to<const LIMIT: usize, W>(
    stream: &UpStream,
    idempotent: bool,
    read_timeout: Duration,
    open_before_wait: W,
) -> Result<H2cResponse, Stopped>
where
    W: Fn(&H2cResponse) -> bool,
{
    let mut resp = H2cResponse {
        status: 0,
        headers: Vec::new(),
        body: Bytes::new(),
        trailers: Vec::new(),
    };
    // 本文が 1 断片なら所有権の移動だけで済ませる（2 断片目から連結する）。
    let mut joined: Option<BytesMut> = None;
    // 待つ前に返すかは、応答ごとに 1 回だけ決める
    let mut wait_for_end = false;
    loop {
        let msg = match stream.resp_rx.try_recv() {
            Some(m) => m,
            None => {
                if !wait_for_end && resp.status != 0 {
                    if may_return_before_wait(&resp, &open_before_wait) {
                        if let Some(j) = joined {
                            resp.body = j.freeze();
                        }
                        return Err(over(resp, Bytes::new()));
                    }
                    wait_for_end = true;
                }
                match crate::runtime::time::timeout(read_timeout, stream.resp_rx.recv()).await {
                    Ok(m) => m,
                    Err(_) => return Err(Stopped::Failed(CollectError::Timeout)),
                }
            }
        };
        match msg {
            Some(UpResp::Head { status, headers }) => {
                resp.status = status;
                resp.headers = headers;
            }
            // B-281・B-1353: 上限を超えたら、そこまでを返す（再送しない）
            Some(UpResp::Data(b))
                if joined.as_ref().map_or(resp.body.len(), |j| j.len()) + b.len() > LIMIT =>
            {
                if let Some(j) = joined {
                    resp.body = j.freeze();
                }
                return Err(over(resp, b));
            }
            Some(UpResp::Data(b)) => match joined.as_mut() {
                Some(j) => j.extend_from_slice(&b),
                None if resp.body.is_empty() => resp.body = b,
                None => {
                    let mut j = BytesMut::with_capacity(resp.body.len() + b.len());
                    j.extend_from_slice(&resp.body);
                    j.extend_from_slice(&b);
                    joined = Some(j);
                }
            },
            Some(UpResp::Trailers(t)) => resp.trailers = t,
            Some(UpResp::Reset { retryable }) => {
                return Err(Stopped::Failed(CollectError::Reset {
                    retryable: retryable || (idempotent && resp.status == 0),
                }));
            }
            None => break,
        }
    }
    if let Some(j) = joined {
        resp.body = j.freeze();
    }
    if resp.status == 0 {
        return Err(Stopped::Failed(CollectError::Reset {
            retryable: idempotent,
        }));
    }
    Ok(resp)
}

// ============================================================================
// h2c（平文 HTTP/2 prior knowledge）上流
// ============================================================================

/// h2c 上流でストリームを開く（プールの接続 → 無ければ新規接続）。失敗時は返すべき
/// ステータス（502 = 接続失敗、504 = 接続タイムアウト）。
///
/// `idle_timeout` が 0 ならプールせず、ストリームが終わった時点で接続を閉じる。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_h2c<'h, I>(
    target: &crate::config::ProxyTarget,
    key: &str,
    connect_timeout: Duration,
    idle_timeout: Duration,
    method: &[u8],
    path: &[u8],
    authority: &[u8],
    headers: I,
    end_stream: bool,
) -> Result<UpStream, u16>
where
    I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
{
    if let Some(s) = pool_open(key, method, path, authority, headers.clone(), end_stream) {
        return Ok(s);
    }
    let addr = target.conn_addr();
    let tcp = match crate::runtime::time::timeout(
        connect_timeout,
        crate::proxy::connect_target(target, addr.as_str()),
    )
    .await
    {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(e)) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Error,
            );
            crate::logging::log_throttled!(
                warn,
                "[h2-upstream] connect error ({}): {}",
                addr.as_str(),
                e
            );
            return Err(502);
        }
        Err(_) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Timeout,
            );
            crate::logging::log_throttled!(
                warn,
                "[h2-upstream] connect timeout ({})",
                addr.as_str()
            );
            return Err(504);
        }
    };
    let _ = tcp.set_nodelay(true);
    let mux = H2Mux::start(tcp, false, idle_timeout);
    let stream = mux
        .open(method, path, authority, headers, end_stream)
        .ok_or(502u16)?;
    if !idle_timeout.is_zero() {
        pool_insert(key, mux);
    }
    Ok(stream)
}

/// h2c 上流へバッファ型で要求する（本文を全部送り、応答を全部受ける）。応答の本文が `LIMIT` を超えたら、集めた分と
/// 開いているストリームを [`Unfinished::Over`] で返す（B-1353。溜める上限の `MAX_COLLECTED_RESPONSE_BODY` を
/// 渡す呼び出し側は、[`Unfinished::status`] で失敗にする）。
///
/// 上流が処理していないことが確実な失敗（REFUSED_STREAM・GOAWAY）と、冪等な要求の応答前の失敗は、
/// 新しいストリームで 1 回だけ再送する（F-177）。
///
/// `open_before_wait` が真の見出しで長さの無い応答は、続きを待つ前にも [`Unfinished::Over`] で返す（B-1354）。開いたままの
/// 応答を流せない呼び出し側は、常に偽を渡す。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_h2c_buffered<'h, const LIMIT: usize, I, W>(
    target: &crate::config::ProxyTarget,
    key: &str,
    connect_timeout: Duration,
    idle_timeout: Duration,
    read_timeout: Duration,
    method: &[u8],
    path: &[u8],
    authority: &[u8],
    headers: I,
    body: Option<Bytes>,
    idempotent: bool,
    open_before_wait: W,
) -> Result<H2cResponse, Unfinished>
where
    I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
    W: Fn(&H2cResponse) -> bool,
{
    let body = body.filter(|b| !b.is_empty());
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut stream = open_h2c(
            target,
            key,
            connect_timeout,
            idle_timeout,
            method,
            path,
            authority,
            headers.clone(),
            body.is_none(),
        )
        .await
        .map_err(Unfinished::Failed)?;
        if let (Some(b), Some(tx)) = (&body, &stream.req_tx) {
            // 送信失敗（ストリームが既に閉じた）は応答側で判定する。
            let _ = tx.send(b.clone()).await;
        }
        stream.finish_request();
        match collect_up_to::<LIMIT, _>(&stream, idempotent, read_timeout, &open_before_wait).await
        {
            Ok(resp) => return Ok(resp),
            Err(Stopped::Failed(CollectError::Reset { retryable: true })) if attempt == 1 => {
                debug!("[h2-upstream] stream failed before processing; retrying once");
                crate::metrics::record_retry(target.conn_addr().as_str(), "stale_connection");
                continue;
            }
            Err(stopped) => return Err(unfinished(stopped, stream)),
        }
    }
}

// ============================================================================
// TLS 上の HTTP/2（F-175）
// ============================================================================

/// 上流が ALPN で HTTP/1.1 を選んだ結果を覚えておく時間（この間は `"auto"` でも h2 を試さない）。
const H1_ONLY_TTL: Duration = Duration::from_secs(300);

thread_local! {
    /// 上流が ALPN で HTTP/1.1 を選んだ接続先（`PoolKeyStr` → 記録時刻）。
    static H1_ONLY: RefCell<HashMap<String, Instant>> = RefCell::new(HashMap::new());
}

/// `"auto"` の上流が HTTP/1.1 しか話さないと分かっているか（F-175）。
pub(crate) fn https_known_h1(key: &str) -> bool {
    H1_ONLY.with(|m| {
        m.borrow()
            .get(key)
            .is_some_and(|t| t.elapsed() < H1_ONLY_TTL)
    })
}

pub(crate) fn remember_h1(key: &str) {
    H1_ONLY.with(|m| {
        let mut m = m.borrow_mut();
        match m.get_mut(key) {
            Some(t) => *t = Instant::now(),
            None => {
                m.insert(key.to_string(), Instant::now());
            }
        }
    });
}

/// [`open_https`] の結果。
pub(crate) enum HttpsOpen {
    /// HTTP/2 のストリームを開いた。
    H2(UpStream),
    /// 上流は HTTP/1.1。ALPN のために新しく張った接続があれば `Some`（呼び出し側の HTTP/1.1
    /// 経路で使う。接続を無駄にしない）。上流ごとに一度きりの経路なので `Box` で持つ。
    Http1(Option<Box<crate::pool::ClientTls>>),
}

/// HTTPS 上流で HTTP/2 のストリームを開く（F-175）。プールに空きのある接続があればそれを、
/// 無ければ ALPN `h2, http/1.1` で新しく接続する。上流が HTTP/1.1 を選べば
/// `HttpsOpen::Http1`（`http2 = "on"` なら 502）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_https<'h, I>(
    target: &crate::config::ProxyTarget,
    key: &str,
    insecure: crate::upstream_tls::TlsProfile,
    connect_timeout: Duration,
    idle_timeout: Duration,
    method: &[u8],
    path: &[u8],
    authority: &[u8],
    headers: I,
    end_stream: bool,
) -> Result<HttpsOpen, u16>
where
    I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
{
    use crate::config::UpstreamHttp2;
    if let Some(s) = pool_open(key, method, path, authority, headers.clone(), end_stream) {
        return Ok(HttpsOpen::H2(s));
    }
    if target.http2 == UpstreamHttp2::Auto && https_known_h1(key) {
        return Ok(HttpsOpen::Http1(None));
    }
    let addr = target.conn_addr();
    let tcp = match crate::runtime::time::timeout(
        connect_timeout,
        crate::proxy::connect_target(target, addr.as_str()),
    )
    .await
    {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(e)) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Error,
            );
            crate::logging::log_throttled!(
                warn,
                "[h2-upstream] connect error ({}): {}",
                addr.as_str(),
                e
            );
            return Err(502);
        }
        Err(_) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Timeout,
            );
            crate::logging::log_throttled!(
                warn,
                "[h2-upstream] connect timeout ({})",
                addr.as_str()
            );
            return Err(504);
        }
    };
    let _ = tcp.set_nodelay(true);
    let connector = crate::config::tls_connector_h2(insecure);
    let tls =
        match crate::runtime::time::timeout(connect_timeout, connector.connect(tcp, target.sni()))
            .await
        {
            Ok(Ok(tls)) => tls,
            Ok(Err(e)) => {
                warn!(
                    "[h2-upstream] TLS handshake error ({}): {}",
                    addr.as_str(),
                    e
                );
                return Err(502);
            }
            Err(_) => {
                warn!("[h2-upstream] TLS handshake timeout ({})", addr.as_str());
                return Err(504);
            }
        };
    if !tls.negotiated_h2() {
        if target.http2 == UpstreamHttp2::On {
            warn!(
                "[h2-upstream] {} did not negotiate h2 (http2 = \"on\")",
                addr.as_str()
            );
            return Err(502);
        }
        remember_h1(key);
        return Ok(HttpsOpen::Http1(Some(Box::new(tls))));
    }
    let mux = H2Mux::start(tls, true, idle_timeout);
    let stream = mux
        .open(method, path, authority, headers, end_stream)
        .ok_or(502u16)?;
    if !idle_timeout.is_zero() {
        pool_insert(key, mux);
    }
    Ok(HttpsOpen::H2(stream))
}

/// [`request_https_buffered`] の結果。
pub(crate) enum HttpsBuffered {
    /// HTTP/2 で応答を受けた。
    H2(H2cResponse),
    /// 上流は HTTP/1.1（[`HttpsOpen::Http1`] と同じ）。
    Http1(Option<Box<crate::pool::ClientTls>>),
}

/// HTTPS 上流へバッファ型で要求する（F-175）。HTTP/2 なら応答を全部受けて返し、
/// 上流が HTTP/1.1 なら呼び出し側の HTTP/1.1 経路へ戻す。`LIMIT` と再送の規則は [`request_h2c_buffered`] と同じ。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_https_buffered<'h, const LIMIT: usize, I, W>(
    target: &crate::config::ProxyTarget,
    key: &str,
    insecure: crate::upstream_tls::TlsProfile,
    connect_timeout: Duration,
    idle_timeout: Duration,
    read_timeout: Duration,
    method: &[u8],
    path: &[u8],
    authority: &[u8],
    headers: I,
    body: Option<Bytes>,
    idempotent: bool,
    open_before_wait: W,
) -> Result<HttpsBuffered, Unfinished>
where
    I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
    W: Fn(&H2cResponse) -> bool,
{
    let body = body.filter(|b| !b.is_empty());
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut stream = match open_https(
            target,
            key,
            insecure,
            connect_timeout,
            idle_timeout,
            method,
            path,
            authority,
            headers.clone(),
            body.is_none(),
        )
        .await
        .map_err(Unfinished::Failed)?
        {
            HttpsOpen::H2(s) => s,
            HttpsOpen::Http1(conn) => return Ok(HttpsBuffered::Http1(conn)),
        };
        if let (Some(b), Some(tx)) = (&body, &stream.req_tx) {
            let _ = tx.send(b.clone()).await;
        }
        stream.finish_request();
        match collect_up_to::<LIMIT, _>(&stream, idempotent, read_timeout, &open_before_wait).await
        {
            Ok(resp) => return Ok(HttpsBuffered::H2(resp)),
            Err(Stopped::Failed(CollectError::Reset { retryable: true })) if attempt == 1 => {
                crate::metrics::record_retry(target.conn_addr().as_str(), "stale_connection");
                continue;
            }
            Err(stopped) => return Err(unfinished(stopped, stream)),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runtime::tcp::TcpStream;
    use std::io::{Read, Write};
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

    /// `fd` の送受信バッファを 212,992 バイトにする。上限を超える値を断る OS では、半分ずつ下げる
    fn widen_buffers(fd: libc::c_int) {
        for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
            let mut size: libc::c_int = 212_992;
            loop {
                // SAFETY: fd は呼び出し側が開いている有効なソケット。size は呼び出しの間生きている c_int で、長さはその大きさ
                let rc = unsafe {
                    libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        opt,
                        (&size as *const libc::c_int).cast(),
                        std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                    )
                };
                if rc == 0 {
                    break;
                }
                let e = std::io::Error::last_os_error();
                assert!(size > 16 * 1024, "setsockopt({size}): {e}");
                size /= 2;
            }
        }
    }

    /// (クライアント側の非ブロッキング `TcpStream`, サーバ側の同期 `UnixStream`)。
    fn pair() -> (TcpStream, UnixStream) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds は 2 要素の有効な配列。
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        // B-836: AF_UNIX の送受信バッファの既定は、BSD・macOS では 8 KiB（Linux は約 208 KiB）。Linux の既定の大きさに
        // そろえる（試験の筋書きは、片方が読まずに書いた分がバッファに収まることを前提にし得る）。書き込みの失敗・停止を
        // 作る試験（B-793）は [`B793Io`] で作るので、大きさに依らない
        if !cfg!(any(target_os = "linux", target_os = "android")) {
            fds.into_iter().for_each(widen_buffers);
        }
        // SAFETY: socketpair が返した有効な fd。
        unsafe {
            let fl = libc::fcntl(fds[0], libc::F_GETFL);
            libc::fcntl(fds[0], libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        // SAFETY: socketpair が返した所有 fd をそれぞれ一度だけ所有権移動する。
        unsafe {
            (
                TcpStream::from_raw_fd(fds[0]),
                UnixStream::from_raw_fd(fds[1]),
            )
        }
    }

    /// テスト用の同期 HTTP/2 サーバ側の最小実装。
    struct Peer<S = UnixStream> {
        s: S,
        enc: FrameEncoder,
        dec: FrameDecoder,
        hdec: HpackDecoder,
        henc: HpackEncoder,
    }

    impl Peer {
        fn new(s: UnixStream, settings: &[(u16, u32)]) -> Self {
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            Self::start(s, settings)
        }
    }

    impl<S: Read + Write> Peer<S> {
        /// 接続のプリフェースを読んで SETTINGS を送る（`s` の読み取りの期限は呼び出し側が付ける）
        fn start(mut s: S, settings: &[(u16, u32)]) -> Self {
            let mut preface = [0u8; 24];
            s.read_exact(&mut preface).unwrap();
            assert_eq!(&preface, defaults::CONNECTION_PREFACE);
            let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
            s.write_all(&enc.encode_settings(settings, false)).unwrap();
            Self {
                s,
                enc,
                dec: FrameDecoder::new(1 << 20),
                hdec: HpackDecoder::new(4096),
                henc: HpackEncoder::new(4096),
            }
        }

        fn read_frame(&mut self) -> Frame {
            let mut h = [0u8; 9];
            self.s.read_exact(&mut h).unwrap();
            let header = self.dec.decode_header(&h).unwrap();
            let mut payload = vec![0u8; header.length as usize];
            self.s.read_exact(&mut payload).unwrap();
            self.dec.decode(&header, &payload).unwrap()
        }

        /// クライアントの要求 HEADERS を読み、`(stream_id, end_stream, :path)` を返す
        /// （SETTINGS・WINDOW_UPDATE 等は読み飛ばす）。
        fn read_headers(&mut self) -> (u32, bool, Vec<u8>) {
            loop {
                if let Frame::Headers {
                    stream_id,
                    end_stream,
                    header_block,
                    ..
                } = self.read_frame()
                {
                    let fields = self.hdec.decode(&header_block).unwrap();
                    let path = fields
                        .iter()
                        .find(|f| f.name.as_ref() == b":path")
                        .map(|f| f.value.to_vec())
                        .unwrap_or_default();
                    return (stream_id, end_stream, path);
                }
            }
        }

        fn respond(&mut self, stream_id: u32, status: &[u8], body: &[u8]) {
            let block = self
                .henc
                .encode(&[
                    (b":status", status, false),
                    (b"content-type", b"text/plain", false),
                ])
                .unwrap();
            let mut out = Vec::new();
            self.enc
                .encode_headers_into(&mut out, stream_id, &block, body.is_empty(), true, None);
            if !body.is_empty() {
                self.enc.encode_data_into(&mut out, stream_id, body, true);
            }
            self.s.write_all(&out).unwrap();
        }
    }

    fn run<F: std::future::Future<Output = ()> + 'static>(f: F) {
        crate::runtime::block_on(f);
        // B-118: 試験のスレッドでも、抜けたらランタイムを片付けてからスレッドを終える（残った op・タスクを
        // スレッドローカルの破棄の途中で drop すると、破棄済みの表に触れて abort する）
        crate::runtime::shutdown_thread();
    }

    /// B-941: CONNECT は、パスの有無によらず `:method`・`:authority` だけで送る（RFC 9113 §8.5）。パスが在ることを理由に断らない
    /// （`None` は上流の失敗に数えられる）。比べは大文字と小文字を区別する（`connect` は別のメソッドで、形を変えない）
    #[cfg(feature = "mesh")]
    #[test]
    fn b941_connect_is_sent_without_scheme_and_path() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        const REQS: [(&[u8], &[u8]); 3] = [
            (b"CONNECT", b"/public/x"),
            (b"CONNECT", b""),
            (b"connect", b"/public/x"),
        ];
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[]);
            let mut seen = Vec::new();
            while seen.len() < REQS.len() {
                if let Frame::Headers {
                    stream_id,
                    header_block,
                    ..
                } = p.read_frame()
                {
                    let fields = p.hdec.decode(&header_block).unwrap();
                    p.respond(stream_id, b"200", b"");
                    seen.push(fields);
                }
            }
            seen
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_secs(60));
            for (method, path) in REQS {
                let s = mux
                    .open(method, path, b"up:22", std::iter::empty(), true)
                    .expect("a stream");
                let r = collect_response(&s, true, Duration::from_secs(5)).await;
                assert!(matches!(r, Ok(r) if r.status == 200));
            }
        });
        let seen = srv.join().unwrap();
        let fields = |i: usize| -> Vec<(&[u8], &[u8])> {
            seen[i]
                .iter()
                .map(|f| (f.name.as_ref(), f.value.as_ref()))
                .collect()
        };
        let connect = [
            (&b":method"[..], &b"CONNECT"[..]),
            (&b":authority"[..], &b"up:22"[..]),
        ];
        assert_eq!(fields(0), connect, "a CONNECT with a path");
        assert_eq!(fields(1), connect, "a CONNECT without a path");
        assert_eq!(
            fields(2),
            [
                (&b":method"[..], &b"connect"[..]),
                (&b":scheme"[..], &b"http"[..]),
                (&b":authority"[..], &b"up:22"[..]),
                (&b":path"[..], &b"/public/x"[..]),
            ],
            "another method"
        );
    }

    /// B-729 の試験: `key` の生きている上流の HTTP/2 接続がこのスレッドのプール（`H2_MUX_POOL`）にあるか
    fn b729_pooled(key: &str) -> bool {
        H2_MUX_POOL.with(|p| {
            p.borrow()
                .get(key)
                .is_some_and(|conns| conns.iter().any(|m| !m.is_dead()))
        })
    }

    /// B-729: プールに入れた上流の HTTP/2 接続（`H2_MUX_POOL`）と、アイドルのタイマーを待つその接続のアクタのタスクを
    /// 残したまま、`shutdown_thread` を呼ばずにスレッドを終えても、スレッドは abort せずに終わる（B-729 の発端の mesh の
    /// 試験と同じ形）。`pool_first` はプールを実行器より先に使う順。直す前の reactor は、どちらの順でもアクタの中の Sleep が
    /// 破棄済みの `TIMERS` に触れて abort した（実行器は必ずタイマーより先に使われ、後に破棄される）。今はどちらのバックエンドも、
    /// アクタのタスクは `block_on` を抜けるときに落ち（B-1152）、破棄の中で落ちるのはプールの接続だけ
    fn b729_pooled_mux_left_at_thread_exit(name: &'static str, pool_first: bool) {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        // スレッドの名前は試験の名前（abort の前の panic の行が試験を名指す）
        let srv = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                if pool_first {
                    assert!(!b729_pooled("b729"));
                }
                let (client, server) = pair();
                let srv = std::thread::spawn(move || {
                    let mut p = Peer::new(server, &[]);
                    let (id, _, _) = p.read_headers();
                    p.respond(id, b"200", b"ok");
                    // クライアントが閉じるまで待つ（スレッドの終わりの破棄で閉じる）
                    let mut buf = [0u8; 64];
                    while matches!(p.s.read(&mut buf), Ok(n) if n > 0) {}
                });
                crate::runtime::block_on(async move {
                    let mux = H2Mux::start(client, false, Duration::from_secs(60));
                    let s = mux
                        .open(b"GET", b"/", b"up", std::iter::empty(), true)
                        .unwrap();
                    assert!(collect_response(&s, true, Duration::from_secs(5))
                        .await
                        .is_ok());
                    drop(s);
                    // アクタがストリームの終わりを見て、アイドルのタイマーを待つまで進める
                    crate::runtime::time::sleep(Duration::from_millis(50)).await;
                    assert!(!mux.is_dead());
                    pool_insert("b729", mux);
                });
                // アクタは `block_on` を抜けるときに落ちていて、プールには死んだ接続が残る（B-1163）
                assert!(H2_MUX_POOL.with(|p| p.borrow().contains_key("b729")));
                assert!(!b729_pooled("b729"));
                // `shutdown_thread` を呼ばない
                srv
            })
            .unwrap()
            .join()
            .expect("the thread ends normally");
        srv.join().unwrap();
    }

    #[test]
    fn b729_pooled_mux_left_at_thread_exit_pool_first() {
        b729_pooled_mux_left_at_thread_exit(
            concat!(
                module_path!(),
                "::b729_pooled_mux_left_at_thread_exit_pool_first"
            ),
            true,
        );
    }

    #[test]
    fn b729_pooled_mux_left_at_thread_exit_pool_last() {
        b729_pooled_mux_left_at_thread_exit(
            concat!(
                module_path!(),
                "::b729_pooled_mux_left_at_thread_exit_pool_last"
            ),
            false,
        );
    }

    /// B-1163: `block_on` を抜けるとアクターのタスクは落ちるが、プール（スレッドローカル）は残る。残った接続は死んだものとして
    /// 外れ、同じスレッドの次の `block_on` の要求はそこへ割り当てられない（以前は生きた接続に見え、要求が応答を待ち続けた）。
    /// 開いたままのストリームの受け手には `Reset` が見える。`polled` が偽なら、アクターは一度も poll されずに落ちる
    #[test]
    fn b1163_connection_dies_with_its_runtime() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        for polled in [true, false] {
            let key = if polled { "b1163-polled" } else { "b1163-new" };
            // 上流は応答しない（クライアントが閉じるのを待つだけ）
            let (client, _server) = pair();
            let stream = crate::runtime::block_on(async move {
                let mux = H2Mux::start(client, false, Duration::from_secs(60));
                let s = mux
                    .open(b"GET", b"/", b"up", std::iter::empty(), true)
                    .expect("a stream");
                if polled {
                    crate::runtime::time::sleep(Duration::from_millis(20)).await;
                }
                assert!(!mux.is_dead());
                pool_insert(key, mux);
                s
            });
            assert!(
                !b729_pooled(key),
                "polled={polled}: the pooled connection has no task but looks alive"
            );
            run(async move {
                let next = pool_open(key, b"GET", b"/", b"up", std::iter::empty(), true);
                assert!(
                    next.is_none(),
                    "polled={polled}: a dead connection was used"
                );
                let r =
                    crate::runtime::time::timeout(Duration::from_secs(5), stream.resp_rx.recv())
                        .await;
                assert!(
                    matches!(r, Ok(Some(UpResp::Reset { retryable: false }))),
                    "polled={polled}: the receiver of an open stream must see a reset"
                );
            });
        }
    }

    /// アクターの終了を待つ（タスクを残したままランタイムを抜けないため）。
    async fn wait_dead(m: &H2Mux) {
        for _ in 0..500 {
            if m.is_dead() {
                return;
            }
            crate::runtime::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("upstream actor did not exit");
    }

    /// B-106: ストリームの初期ウィンドウ（16KB）を超える本文を 2 ストリーム並行で送っても、
    /// 各ストリームがウィンドウを超えて送らず、WINDOW_UPDATE で再開し、両方とも
    /// 1 本の接続上で完了する（F-174 の多重化）。
    // B-388: 疑似ヘッダは応答のヘッダの先頭の `:status` 1 つだけ。トレーラには置けず、END_STREAM で終わる
    #[test]
    fn response_pseudo_headers_and_trailers_are_validated() {
        let f = |n: &'static [u8], v: &'static [u8]| HeaderField::new(n, v);
        let head = [f(b":status", b"200"), f(b"content-type", b"text/plain")];
        assert!(!malformed_response_fields(&head, false, false));
        assert!(!malformed_response_fields(&head, false, true));
        // 未定義の疑似ヘッダ・重複・通常のフィールドの後ろの疑似ヘッダ
        assert!(malformed_response_fields(
            &[f(b":status", b"200"), f(b":x", b"a")],
            false,
            false
        ));
        assert!(malformed_response_fields(
            &[f(b":status", b"200"), f(b":status", b"204")],
            false,
            false
        ));
        assert!(malformed_response_fields(
            &[f(b"a", b"b"), f(b":status", b"200")],
            false,
            false
        ));
        // トレーラ: 疑似ヘッダ（名前・値に CR・LF があっても検査されていなかった）・END_STREAM の無いもの
        let evil = [f(b":x", b"a\r\nSet-Cookie: s=evil\r\n\r\n")];
        assert!(malformed_response_fields(&evil, true, true));
        assert!(malformed_response_fields(
            &[f(b"grpc-status", b"0")],
            true,
            false
        ));
        assert!(!malformed_response_fields(
            &[f(b"grpc-status", b"0")],
            true,
            true
        ));
        // 通常のフィールドの名前・値（B-318）
        assert!(malformed_response_fields(&[f(b"x", b"a\r\nb")], true, true));
        assert!(malformed_response_fields(
            &[f(b":status", b"200"), f(b"x y", b"a")],
            false,
            false
        ));
    }

    #[test]
    // 理由付き allow: テスト用の同期サーバスレッド（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn f174_multiplexes_and_respects_stream_window() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        const WINDOW: u32 = 16 * 1024;
        const BODY: usize = 40 * 1024;
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[(0x4, WINDOW), (0x3, 10)]);
            let mut since_update: HashMap<u32, u32> = HashMap::new();
            let mut total: HashMap<u32, usize> = HashMap::new();
            let mut done = 0;
            let mut ids = Vec::new();
            while done < 2 {
                match p.read_frame() {
                    Frame::Headers { stream_id, .. } => ids.push(stream_id),
                    Frame::Data {
                        stream_id,
                        end_stream,
                        data,
                    } => {
                        let n = since_update.entry(stream_id).or_default();
                        *n += data.len() as u32;
                        assert!(*n <= WINDOW, "stream {} exceeded its window", stream_id);
                        *total.entry(stream_id).or_default() += data.len();
                        if *n == WINDOW {
                            let mut wu = p.enc.encode_window_update(stream_id, WINDOW);
                            wu.extend_from_slice(&p.enc.encode_window_update(0, WINDOW));
                            p.s.write_all(&wu).unwrap();
                            *n = 0;
                        }
                        if end_stream {
                            assert_eq!(total[&stream_id], BODY);
                            p.respond(stream_id, b"200", format!("ok-{}", stream_id).as_bytes());
                            done += 1;
                        }
                    }
                    _ => {}
                }
            }
            ids
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let mut a = mux
                .open(b"POST", b"/a", b"up", std::iter::empty(), false)
                .unwrap();
            let mut b = mux
                .open(b"POST", b"/b", b"up", std::iter::empty(), false)
                .unwrap();
            let body = Bytes::from(vec![7u8; BODY]);
            async fn send(s: &UpStream, body: Bytes) {
                let tx = s.req_tx.as_ref().unwrap();
                for chunk in body.chunks(8 * 1024) {
                    tx.send(Bytes::copy_from_slice(chunk)).await.unwrap();
                }
            }
            futures::join!(send(&a, body.clone()), send(&b, body.clone()));
            a.finish_request();
            b.finish_request();
            let ra = collect_response(&a, false, Duration::from_secs(5))
                .await
                .unwrap();
            let rb = collect_response(&b, false, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(ra.status, 200);
            assert_eq!(ra.body.as_ref(), b"ok-1");
            assert_eq!(rb.body.as_ref(), b"ok-3");
            drop((a, b));
            wait_dead(&mux).await;
        });
        let mut ids = srv.join().unwrap();
        ids.sort();
        assert_eq!(ids, vec![1, 3], "both streams must share one connection");
    }

    /// B-691: アイドルの多重化の接続に上流が GOAWAY 無しで close_notify を送ったら、TCP が開いたままでも接続を使うのを
    /// やめる（新しいストリームを割り当てない）。以前は TCP が閉じるまで知らず、次の要求をその接続へ書いた
    #[test]
    // 理由付き allow: テスト用の同期サーバスレッド（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn b691_close_notify_without_fin_retires_the_connection() {
        use crate::pool::idle_tls_test_util as util;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let p = util::prepare(util::Sent::Nothing);
        let (server, sock) = p.upstream.expect("upstream kept open").into_parts();
        let srv = std::thread::spawn(move || {
            let mut tls = rustls::StreamOwned::new(server, sock);
            let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
            tls.write_all(&enc.encode_settings(&[], false)).unwrap();
            // SETTINGS の ACK まで待つ（アクターが SETTINGS を読み終えてから、close_notify だけを届ける）
            let ack = enc.encode_settings(&[], true).to_vec();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while !got.windows(ack.len()).any(|w| w == &ack[..]) {
                let n = tls.read(&mut buf).unwrap();
                assert!(n > 0, "the connection was closed before the SETTINGS ACK");
                got.extend_from_slice(&buf[..n]);
            }
            tls.conn.send_close_notify();
            tls.flush().unwrap();
            // TCP は開けたまま、veil が閉じるのを待つ
            while matches!(tls.sock.read(&mut buf), Ok(n) if n > 0) {}
        });
        run(async move {
            let mux = H2Mux::start(
                crate::pool::ClientTls::for_test(p.ours, p.client),
                true,
                Duration::from_secs(60),
            );
            assert!(mux.has_capacity());
            wait_dead(&mux).await;
            assert!(!mux.has_capacity());
        });
        srv.join().unwrap();
    }

    /// B-769: 上流から TLS のレコードだけ（平文は出ない）が届いた接続で、アクターがそれを読み終えた後に開いたストリームの
    /// HEADERS が上流に届き、応答が返る。`key_update` なら SETTINGS のやり取りの済んだ接続へ KeyUpdate だけを 2 回（回ごとに
    /// 要求を 1 つ）、偽なら SETTINGS より先に NewSessionTicket だけを送る。以前は読み取りの中で次の平文を待ち、HEADERS を
    /// 書かなかった（上流は要求が来るまで何も送らないので、見出しの期限まで止まった）
    // 理由付き allow: テスト用の同期サーバスレッド（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn b769_request_after_records(key_update: bool) {
        use crate::pool::idle_tls_test_util as util;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let p = util::prepare(if key_update {
            util::Sent::Nothing
        } else {
            util::Sent::Tickets
        });
        let rounds = if key_update { 2 } else { 1 };
        let (server, sock) = p.upstream.expect("upstream kept open").into_parts();
        let (sent_tx, sent_rx) = std::sync::mpsc::channel();
        let srv = std::thread::spawn(move || {
            let mut tls = rustls::StreamOwned::new(server, sock);
            if !key_update {
                // チケットはもう届いている。SETTINGS は最初の要求の後に送る
                sent_tx.send(()).unwrap();
                let mut head = [0u8; 24];
                tls.read_exact(&mut head).unwrap();
                assert_eq!(&head, defaults::CONNECTION_PREFACE);
                let mut peer = Peer {
                    s: tls,
                    enc: FrameEncoder::new(defaults::MAX_FRAME_SIZE),
                    dec: FrameDecoder::new(1 << 20),
                    hdec: HpackDecoder::new(4096),
                    henc: HpackEncoder::new(4096),
                };
                let (id, _, _) = peer.read_headers();
                let settings = peer.enc.encode_settings(&[], false);
                peer.s.write_all(&settings).unwrap();
                peer.respond(id, b"200", b"ok");
                return peer.s;
            }
            let mut peer = Peer::start(tls, &[]);
            // SETTINGS の ACK まで待つ（アクターが SETTINGS を読み終えてから、KeyUpdate だけを届ける）
            while !matches!(peer.read_frame(), Frame::Settings { ack: true, .. }) {}
            for _ in 0..rounds {
                peer.s.conn.refresh_traffic_keys().unwrap();
                peer.s.flush().unwrap();
                sent_tx.send(()).unwrap();
                let (id, _, _) = peer.read_headers();
                peer.respond(id, b"200", b"ok");
            }
            peer.s
        });
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        run(async move {
            let fd = p.ours.as_raw_fd();
            let mux = H2Mux::start(
                crate::pool::ClientTls::for_test(p.ours, p.client),
                true,
                Duration::from_secs(600),
            );
            for round in 0..rounds {
                let sent = util::recv_signal(&sent_rx).await.is_some();
                let read = util::wait_until_read(fd).await;
                let got = match mux.open(b"GET", b"/", b"up", std::iter::empty(), true) {
                    Some(s) => collect_response(&s, false, util::LIMIT)
                        .await
                        .map(|r| r.status)
                        .map_err(|e| format!("{e:?}")),
                    None => Err("no capacity".to_string()),
                };
                let ok = sent && read && got == Ok(200);
                out_tx.send((round, sent, read, got)).unwrap();
                if !ok {
                    break;
                }
            }
        });
        // 判定は、残ったタスクを片付けた後（`run` の外）で行う
        let got: Vec<_> = out_rx.iter().collect();
        let want: Vec<_> = (0..rounds).map(|r| (r, true, true, Ok(200))).collect();
        assert_eq!(
            got, want,
            "(round, records sent, records read, response status)"
        );
        srv.join().unwrap();
    }

    #[test]
    fn b769_request_is_written_after_a_key_update() {
        b769_request_after_records(true);
    }

    #[test]
    fn b769_request_is_written_after_session_tickets() {
        b769_request_after_records(false);
    }

    /// B-769: 平文の出ない TLS のレコード（NewSessionTicket・KeyUpdate）だけを受けたアイドルの接続も、アイドルの期限で終わる。
    /// 以前は読み取りの中で次の平文を待ち、期限が働かなかった
    #[test]
    fn b769_idle_timeout_applies_after_records_without_plaintext() {
        use crate::pool::idle_tls_test_util as util;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        // レコードはアクターを始める前に届いている。上流の側は落とすまで開いたまま（何も送らない）
        let p = util::prepare(util::Sent::KeyUpdate);
        let (ours, client, upstream) = (p.ours, p.client, p.upstream);
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        run(async move {
            let mux = H2Mux::start(
                crate::pool::ClientTls::for_test(ours, client),
                true,
                Duration::from_millis(200),
            );
            let deadline = Instant::now() + util::LIMIT;
            while !mux.is_dead() && Instant::now() < deadline {
                crate::runtime::time::sleep(Duration::from_millis(10)).await;
            }
            out_tx.send(mux.is_dead()).unwrap();
        });
        assert!(
            out_rx.recv().unwrap(),
            "the idle connection was not closed at its idle timeout"
        );
        drop(upstream);
    }

    /// B-769: 平文の出ない読み取りが途切れずに続く（常に可読で、待ちが通知・期限を見る番が来ない）接続の代わり。
    /// `has_buffered_read_data` が真なので待たずに読み、読み取りは毎回 `WouldBlock`。`ended` を立てると EOF を返す（実行器は
    /// 自分を起こし続けるタスクが残る間 `block_on` から戻らないので、試験の終わりに立てる）
    struct NeverPlaintext {
        fd: UnixStream,
        ended: Rc<Cell<bool>>,
        reads: Rc<Cell<usize>>,
        written: Rc<RefCell<Vec<u8>>>,
    }

    impl AsRawFd for NeverPlaintext {
        fn as_raw_fd(&self) -> crate::runtime::handle::RawFd {
            self.fd.as_raw_fd()
        }
    }

    impl BufferedReadState for NeverPlaintext {
        fn has_buffered_read_data(&self) -> bool {
            true
        }
    }

    impl AsyncReadRent for NeverPlaintext {
        fn reads_may_complete_inline(&self) -> bool {
            true
        }

        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            if self.ended.get() {
                return (Ok(0), buf);
            }
            self.reads.set(self.reads.get() + 1);
            crate::runtime::yield_now().await;
            (Err(std::io::ErrorKind::WouldBlock.into()), buf)
        }
    }

    impl MuxIo for NeverPlaintext {
        type Write = (Vec<u8>, usize);

        fn begin_write(&mut self, buf: Vec<u8>, at: usize) -> Self::Write {
            (buf, at)
        }

        fn poll_write(
            &mut self,
            write: &mut Self::Write,
            _: &mut Context<'_>,
        ) -> Poll<BufResult<usize, Vec<u8>>> {
            let (buf, at) = std::mem::take(write);
            self.written.borrow_mut().extend_from_slice(&buf[at..]);
            Poll::Ready((Ok(buf.len() - at), buf))
        }

        fn try_read(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
            (Err(std::io::ErrorKind::WouldBlock.into()), buf)
        }
    }

    /// B-769: 平文の出ない読み取りの後は待ちへ直接戻るが、それが途切れずに続いても、開いたストリームの HEADERS は
    /// [`QUIET_READS_PER_LAP`] 回のうちに書かれる
    #[test]
    fn b769_endless_records_without_plaintext_do_not_starve_a_request() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        run(async move {
            let (fd, _peer) = UnixStream::pair().unwrap();
            let reads = Rc::new(Cell::new(0));
            let written = Rc::new(RefCell::new(Vec::new()));
            let ended = Rc::new(Cell::new(false));
            let io = NeverPlaintext {
                fd,
                ended: ended.clone(),
                reads: reads.clone(),
                written: written.clone(),
            };
            let mux = H2Mux::start(io, true, Duration::from_secs(600));
            // プリフェースを書き終えて、読み取りの続きに入ってから開く
            while reads.get() < 3 {
                crate::runtime::yield_now().await;
            }
            let (before, at) = (written.borrow().len(), reads.get());
            let _stream = mux.open(b"GET", b"/", b"up", std::iter::empty(), true);
            let limit = usize::from(QUIET_READS_PER_LAP) + 1;
            while written.borrow().len() == before && reads.get() <= at + limit {
                crate::runtime::yield_now().await;
            }
            out_tx.send(written.borrow().len() > before).unwrap();
            ended.set(true);
        });
        assert!(
            out_rx.recv().unwrap(),
            "the request was not written while the reads kept returning no plaintext"
        );
    }

    /// B-816: 協調の予算を使い切った poll の中でも、ユーザー空間の TLS の上流の `try_read`（1 回だけ poll して終える）は
    /// 誤りにならない（`Pending` を返すと、接続が誤りで落ちて読み取りのバッファを失う）
    #[cfg(veil_rt_reactor)]
    #[test]
    fn b816_try_read_never_pends_when_the_budget_is_spent() {
        use crate::pool::idle_tls_test_util as util;
        // 何も届いていない場合と、平文の出ないレコード（NewSessionTicket）だけが届いている場合
        for sent in [util::Sent::Nothing, util::Sent::Tickets] {
            let p = util::prepare(sent);
            let upstream = p.upstream;
            let (ours, client) = (p.ours, p.client);
            run(async move {
                let mut io = crate::pool::ClientTls::for_test(ours, client);
                poll_fn(|cx| {
                    while crate::runtime::executor::coop_proceed(cx) {}
                    let (res, buf) = MuxIo::try_read(&mut io, Vec::with_capacity(4096));
                    let err = res.expect_err("the upstream sent no application data");
                    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err}");
                    assert!(buf.capacity() >= 4096, "the buffer was lost");
                    Poll::Ready(())
                })
                .await;
            });
            drop(upstream);
        }
    }

    /// B-771: 上流が応答を送った後の、接続の終え方
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum End {
        /// 平文の接続の FIN
        Fin,
        /// TLS の close_notify（TCP は開けたまま）
        CloseNotify,
        /// 平文の TCP の RST
        Rst,
    }

    const B771_ENDS: [End; 3] = [End::Fin, End::CloseNotify, End::Rst];
    /// 応答の DATA フレームの数（応答のチャネルの容量より多い。続く PING までに全部アクターの列に入る）
    const B771_FRAMES: usize = 5 * RESP_CHAN_CAP;

    fn b771_body() -> Vec<u8> {
        (0..B771_FRAMES).flat_map(|i| [i as u8; 1000]).collect()
    }

    /// 長さの無い応答（見出しと [`B771_FRAMES`] 個の DATA。`complete` なら最後に END_STREAM）を `out` に足す
    fn b771_response<S>(p: &mut Peer<S>, out: &mut Vec<u8>, id: u32, complete: bool) {
        let block = p.henc.encode(&[(b":status", b"200", false)]).unwrap();
        p.enc
            .encode_headers_into(out, id, &block, false, true, None);
        for (i, chunk) in b771_body().chunks(1000).enumerate() {
            let last = complete && i + 1 == B771_FRAMES;
            p.enc.encode_data_into(out, id, chunk, last);
        }
    }

    /// `out` を送り、アクターが全部のフレームを処理したこと（PING の返事）を見てから戻る（続けて接続を閉じても、届く順は
    /// 決まっている）
    fn b771_send<S: Read + Write>(p: &mut Peer<S>, mut out: Vec<u8>) {
        out.extend_from_slice(&p.enc.encode_ping(b"b771sync", false));
        p.s.write_all(&out).unwrap();
        p.s.flush().unwrap();
        while !matches!(p.read_frame(), Frame::Ping { ack: true, .. }) {}
    }

    /// 要求を 1 つ読み、[`b771_response`] の応答を返す
    fn b771_respond<S: Read + Write>(p: &mut Peer<S>, complete: bool) {
        let (id, _, _) = p.read_headers();
        let mut out = Vec::new();
        b771_response(p, &mut out, id, complete);
        b771_send(p, out);
    }

    /// [`b771_respond`] の応答を返して `end` で接続を終える上流を起こす。戻り値は (アクターを起こす関数, 上流のスレッド)
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b771_upstream(
        end: End,
        complete: bool,
    ) -> (Box<dyn FnOnce() -> H2Mux>, std::thread::JoinHandle<()>) {
        use std::os::unix::io::IntoRawFd as _;
        const IDLE: Duration = Duration::from_secs(60);
        match end {
            End::Fin => {
                let (client, server) = pair();
                let srv = std::thread::spawn(move || {
                    b771_respond(&mut Peer::new(server, &[]), complete);
                });
                (Box::new(move || H2Mux::start(client, false, IDLE)), srv)
            }
            End::CloseNotify => {
                use crate::pool::idle_tls_test_util as util;
                let p = util::prepare(util::Sent::Nothing);
                let (server, sock) = p.upstream.expect("upstream kept open").into_parts();
                let srv = std::thread::spawn(move || {
                    let mut peer = Peer::start(rustls::StreamOwned::new(server, sock), &[]);
                    b771_respond(&mut peer, complete);
                    peer.s.conn.send_close_notify();
                    peer.s.flush().unwrap();
                    // TCP は開けたまま、veil が閉じるのを待つ
                    let mut buf = [0u8; 256];
                    while matches!(peer.s.sock.read(&mut buf), Ok(n) if n > 0) {}
                });
                let (ours, client) = (p.ours, p.client);
                (
                    Box::new(move || {
                        let tls = crate::pool::ClientTls::for_test(ours, client);
                        H2Mux::start(tls, true, IDLE)
                    }),
                    srv,
                )
            }
            End::Rst => {
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let ours = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
                ours.set_nonblocking(true).unwrap();
                let (server, _) = l.accept().unwrap();
                server
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let srv = std::thread::spawn(move || {
                    let mut peer = Peer::start(server, &[]);
                    b771_respond(&mut peer, complete);
                    let linger = libc::linger {
                        l_onoff: 1,
                        l_linger: 0,
                    };
                    // SAFETY: 有効なソケット。linger はこの呼び出しの間生きていて、長さはその大きさ
                    let rc = unsafe {
                        libc::setsockopt(
                            peer.s.as_raw_fd(),
                            libc::SOL_SOCKET,
                            libc::SO_LINGER,
                            (&linger as *const libc::linger).cast(),
                            std::mem::size_of::<libc::linger>() as libc::socklen_t,
                        )
                    };
                    assert_eq!(rc, 0, "setsockopt(SO_LINGER)");
                    // 閉じると RST
                });
                // SAFETY: 所有する fd を一度だけ所有権移動する
                let client = unsafe { TcpStream::from_raw_fd(ours.into_raw_fd()) };
                (Box::new(move || H2Mux::start(client, false, IDLE)), srv)
            }
        }
    }

    /// B-771: 受け手が読まない間に、上流が長さの無い応答を END_STREAM まで送って接続を終えたら、受け手は後から本文を全部
    /// 受け取り、正常な終わりになる（以前はチャネルに入らない分を捨て、切れた本文が正常な終わりに見えた）
    #[test]
    fn b771_complete_response_is_delivered_after_the_connection_ends() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        for end in B771_ENDS {
            let (start, srv) = b771_upstream(end, true);
            run(async move {
                let mux = start();
                let s = mux
                    .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                    .unwrap();
                wait_dead(&mux).await;
                let r = collect_response(&s, true, Duration::from_secs(5))
                    .await
                    .unwrap_or_else(|e| panic!("{end:?}: {e:?}"));
                assert_eq!(r.status, 200, "{end:?}");
                assert_eq!(r.body.len(), b771_body().len(), "{end:?}: body length");
                assert!(r.body == b771_body(), "{end:?}: body differs");
            });
            srv.join().unwrap();
        }
    }

    /// B-1353: 上限ちょうどの本文は 1 つにまとまり、超える本文は、集めた分・次の断片・開いたストリームで返る。続きから
    /// 全部を集められ、途中で切れた応答は集め終えた応答に見えない
    #[test]
    fn b1353_a_body_over_the_limit_is_returned_with_the_open_stream() {
        const LEN: usize = B771_FRAMES * 1000;
        const LAST: usize = LEN - 1;
        const EARLY: usize = 1500;
        const WAIT: Duration = Duration::from_secs(5);
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        for (limit, complete) in [(LEN, true), (LAST, true), (EARLY, true), (EARLY, false)] {
            let (start, srv) = b771_upstream(End::Fin, complete);
            run(async move {
                let mux = start();
                let stream = mux
                    .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                    .unwrap();
                let result = match limit {
                    LEN => collect_up_to::<LEN, _>(&stream, true, WAIT, |_| false).await,
                    LAST => collect_up_to::<LAST, _>(&stream, true, WAIT, |_| false).await,
                    _ => collect_up_to::<EARLY, _>(&stream, true, WAIT, |_| false).await,
                };
                let stopped = match result {
                    Ok(resp) => {
                        assert_eq!(limit, LEN);
                        assert!(resp.body == b771_body());
                        return;
                    }
                    Err(stopped) => stopped,
                };
                let Unfinished::Over(open) = unfinished(stopped, stream) else {
                    panic!("limit {limit}: failed");
                };
                assert_eq!(open.resp.status, 200);
                assert_eq!(open.resp.body.len(), limit / 1000 * 1000, "limit {limit}");
                assert_eq!(open.next.len(), 1000, "limit {limit}");
                let rest = Unfinished::Over(open).collect_rest(WAIT).await;
                if complete {
                    assert!(rest.is_ok_and(|r| r.body == b771_body()), "limit {limit}");
                } else {
                    assert_eq!(rest.err(), Some(502));
                }
            });
            srv.join().unwrap();
        }
    }

    /// B-1353: 応答の HEADERS より前の DATA（詰め物つき・長さ 0 の END_STREAM・1xx の後も）は、そのストリームだけを
    /// RST_STREAM(PROTOCOL_ERROR) で断る。受け手には本文を渡さず、誤りの終わりを 1 回渡す。接続の分は数えて返し、ほかの
    /// ストリームは続く
    #[test]
    fn b1353_data_before_the_response_head_resets_the_stream() {
        let mut l = B1043Lap::new();
        for kind in ["data", "empty-end", "padded", "after-1xx"] {
            let id = l.mux.sh.inner.borrow().next_id;
            let s = b790_open(&l.mux);
            let mut out = Vec::new();
            match kind {
                "data" => {
                    l.enc.encode_data_into(&mut out, id, b"early", false);
                    l.sent += 5;
                }
                "empty-end" => l.enc.encode_data_into(&mut out, id, &[], true),
                "padded" => {
                    b790_padded(&mut out, id, b"z", 254);
                    l.sent += 256;
                }
                _ => {
                    let interim = HpackEncoder::new(4096)
                        .encode(&[(b":status", b"103", false)])
                        .unwrap();
                    l.enc
                        .encode_headers_into(&mut out, id, &interim, false, true, None);
                    l.enc.encode_data_into(&mut out, id, b"early", false);
                    l.sent += 5;
                }
            }
            assert_eq!(
                b790_resets(&l.lap(&out, true)),
                [(id, ERR_PROTOCOL)],
                "{kind}"
            );
            assert!(
                matches!(
                    s.resp_rx.0.try_recv(),
                    TryRecv::Item(UpResp::Reset { retryable: false })
                ),
                "{kind}: the receiver did not get the reset first"
            );
            assert!(
                !matches!(s.resp_rx.0.try_recv(), TryRecv::Item(_)),
                "{kind}"
            );
            // 断るのは 1 回だけ。後から届く分は数えて捨てる
            assert!(b790_resets(&l.data(id, 100, true)).is_empty(), "{kind}");
            l.check();
        }
        let (id, s) = l.open(true);
        assert!(b790_resets(&l.data(id, 100, true)).is_empty());
        assert_eq!(b1043_take(&s), 100);
        l.check();
    }

    /// B-1353: 見出しの無い応答は、本文が上限を超えても流さずに 502（ステータス 0 の応答にしない）
    #[test]
    fn b1353_an_over_limit_response_without_a_head_fails() {
        for status in [0, 200] {
            let l = B1043Lap::new();
            let stream = b790_open(&l.mux);
            let resp = H2cResponse {
                status,
                headers: Vec::new(),
                body: Bytes::from_static(b"collected"),
                trailers: Vec::new(),
            };
            let result = unfinished(over(resp, Bytes::from_static(b"next")), stream);
            match status {
                0 => assert!(matches!(result, Unfinished::Failed(502))),
                _ => assert!(matches!(result, Unfinished::Over(_))),
            }
        }
    }

    /// B-1354: 見出しと本文の先を受けて次を待つ事になった時、長さの無い応答は開いたまま返る。長さを約束した応答と、
    /// 呼び出し側が流せないと答えた応答は待つ。全部が届いている応答は 1 回で返る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b1354_a_response_without_a_length_is_returned_before_waiting() {
        const LIMIT: usize = 1500;
        // 返らない組は、この期限で打ち切れる事を「待った」と見る
        const WAIT: Duration = Duration::from_millis(300);
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        for (length, streamable, complete) in [
            (false, true, false),
            (true, true, false),
            (false, false, false),
            (false, true, true),
        ] {
            let case = format!("length={length} streamable={streamable} complete={complete}");
            let (client, server) = pair();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let srv = std::thread::spawn(move || {
                let mut p = Peer::new(server, &[]);
                let (id, _, _) = p.read_headers();
                let mut fields: Vec<(&[u8], &[u8], bool)> = vec![(b":status", b"200", false)];
                if length {
                    fields.push((b"content-length", b"8", false));
                }
                let block = p.henc.encode(&fields).unwrap();
                let mut out = Vec::new();
                p.enc
                    .encode_headers_into(&mut out, id, &block, false, true, None);
                p.enc.encode_data_into(&mut out, id, b"head", complete);
                p.s.write_all(&out).unwrap();
                if released.recv().is_ok() {
                    let mut out = Vec::new();
                    p.enc.encode_data_into(&mut out, id, b"tail", true);
                    p.s.write_all(&out).unwrap();
                    // 受け手が読み終えるまで閉じない
                    let _ = released.recv();
                }
            });
            run(async move {
                let mux = H2Mux::start(client, false, Duration::from_secs(60));
                let stream = mux
                    .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                    .unwrap();
                let result = collect_up_to::<LIMIT, _>(&stream, true, WAIT, |_| streamable).await;
                match result {
                    Ok(resp) => {
                        assert!(complete, "{case}: completed");
                        assert_eq!(&resp.body[..], b"head", "{case}");
                    }
                    Err(Stopped::Failed(e)) => {
                        assert!(length || !streamable, "{case}: {e:?}");
                        assert_eq!(e, CollectError::Timeout, "{case}");
                    }
                    Err(stopped) => {
                        assert!(!length && streamable && !complete, "{case}: returned early");
                        let Unfinished::Over(open) = unfinished(stopped, stream) else {
                            panic!("{case}: failed");
                        };
                        assert_eq!(open.resp.status, 200, "{case}");
                        assert_eq!(&open.resp.body[..], b"head", "{case}");
                        assert!(open.next.is_empty(), "{case}");
                        release.send(()).unwrap();
                        let rest = Unfinished::Over(open)
                            .collect_rest(Duration::from_secs(5))
                            .await;
                        assert!(rest.is_ok_and(|r| &r.body[..] == b"headtail"), "{case}");
                    }
                }
            });
            srv.join().unwrap();
        }
    }

    /// B-1354: 待たない受け取りは、待つ事になる時だけ `None`。閉じたチャネルは `recv` と同じ終わり方を返す
    #[test]
    fn b1354_try_recv_tells_waiting_from_both_ends() {
        let (tx, rx) = channel::<UpResp>(1);
        let rx = RespRx(rx);
        assert!(rx.try_recv().is_none(), "an empty channel");
        assert!(tx.try_send(UpResp::Data(Bytes::from_static(b"x"))).is_ok());
        assert!(matches!(rx.try_recv(), Some(Some(UpResp::Data(_)))));
        tx.finish();
        assert!(matches!(rx.try_recv(), Some(None)), "a finished response");
        let (tx, rx) = channel::<UpResp>(1);
        let rx = RespRx(rx);
        drop(tx);
        assert!(
            matches!(
                rx.try_recv(),
                Some(Some(UpResp::Reset { retryable: false }))
            ),
            "a cut-off response"
        );
    }

    /// B-1353: HEADERS を送らずに DATA を送る上流の応答は、最初の DATA でストリームを断られて 502（上限の超過の道は
    /// 通らない。上限を超えた見出し無しの応答は `b1353_an_over_limit_response_without_a_head_fails`）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b1353_over_limit_data_before_the_head_fails_with_502() {
        const LIMIT: usize = 1500;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[]);
            let (id, _, _) = p.read_headers();
            let mut out = Vec::new();
            for i in 0..3 {
                p.enc.encode_data_into(&mut out, id, &[b'x'; 1000], i == 2);
            }
            // B-1373: veil は応答を失敗にした時点で、残りを読まずに接続を閉じてよい。書きの失敗は失敗にせず、PING の返事も
            // 待たない。502 の前にこちらから閉じないよう、veil が閉じるまで読み捨てる
            let _ = p.s.write_all(&out);
            let mut buf = [0u8; 256];
            while matches!(p.s.read(&mut buf), Ok(n) if n > 0) {}
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_secs(60));
            let stream = mux
                .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                .unwrap();
            let wait = Duration::from_secs(5);
            let stopped = collect_up_to::<LIMIT, _>(&stream, true, wait, |_| false)
                .await
                .err()
                .expect("a response without a head completed");
            assert!(matches!(
                unfinished(stopped, stream),
                Unfinished::Failed(502)
            ));
        });
        srv.join().unwrap();
    }

    /// B-771: 上流が本文の途中で接続を終えたら、チャネルが満杯でも、受け手は入っていた分を読んだ後に誤りの終わりを受け取る
    /// （以前は `Reset` がチャネルに入らずに捨てられ、正常な終わりに見えた）
    #[test]
    fn b771_cut_off_response_is_an_error_even_when_the_channel_is_full() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        for end in B771_ENDS {
            let (start, srv) = b771_upstream(end, false);
            run(async move {
                let mux = start();
                let s = mux
                    .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                    .unwrap();
                wait_dead(&mux).await;
                let mut data = 0;
                let last = loop {
                    match s.resp_rx.recv().await {
                        Some(UpResp::Head { status, .. }) => assert_eq!(status, 200, "{end:?}"),
                        Some(UpResp::Data(_)) => data += 1,
                        other => break other,
                    }
                };
                // チャネルは満杯だった（見出しと DATA で容量ちょうど）
                assert_eq!(data, RESP_CHAN_CAP - 1, "{end:?}");
                assert!(
                    matches!(last, Some(UpResp::Reset { retryable: false })),
                    "{end:?}: a cut-off response ended with {last:?}"
                );
            });
            srv.join().unwrap();
        }
    }

    /// B-771: 接続が終わった後、渡し切れていない応答の受け手が去ったら、残りを捨ててアクターが終わる
    #[test]
    fn b771_actor_ends_when_the_receiver_leaves_after_the_connection_ended() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (start, srv) = b771_upstream(End::Fin, true);
        run(async move {
            let mux = start();
            let s = mux
                .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                .unwrap();
            wait_dead(&mux).await;
            // 共有の状態を持つのは、このハンドルと、残りを渡しているアクター
            assert_eq!(
                Rc::strong_count(&mux.sh),
                2,
                "the actor dropped a complete response"
            );
            drop(s);
            for _ in 0..500 {
                if Rc::strong_count(&mux.sh) == 1 {
                    return;
                }
                crate::runtime::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the actor did not end after the receiver left");
        });
        srv.join().unwrap();
    }

    /// B-771: 要求の本文を送っている最中に、応答が END_STREAM まで届いて接続が終わったら、応答の残りを渡し終える前でも、
    /// 本文の送り手（ウィンドウとチャネルの空きを待って止まっている）を待たせ続けない。応答は全部届き、正常な終わりになる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b771_request_body_sender_is_released_when_the_connection_ends() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[]);
            let (id, end_stream, _) = p.read_headers();
            assert!(!end_stream);
            // ウィンドウ（既定の 65,535）を使い切るまで受け、返さない: 送り手は本文の途中で止まる
            let mut got = 0;
            while got < defaults::INITIAL_WINDOW_SIZE as usize {
                if let Frame::Data { data, .. } = p.read_frame() {
                    got += data.len();
                }
            }
            let mut out = Vec::new();
            b771_response(&mut p, &mut out, id, true);
            b771_send(&mut p, out);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_secs(60));
            let s = mux
                .open(b"POST", b"/x", b"up", std::iter::empty(), false)
                .unwrap();
            // 応答は読まずに、受け付けられる限り本文を送り続ける
            let upload = async {
                let tx = s.req_tx.as_ref().unwrap();
                let chunk = Bytes::from(vec![7u8; 16 * 1024]);
                while tx.send(chunk.clone()).await.is_ok() {}
            };
            assert!(
                crate::runtime::time::timeout(Duration::from_secs(5), upload)
                    .await
                    .is_ok(),
                "the request body sender still waits after the connection ended"
            );
            assert!(mux.is_dead());
            assert_eq!(
                Rc::strong_count(&mux.sh),
                2,
                "the actor must still hold the rest of the response"
            );
            let r = collect_response(&s, false, Duration::from_secs(5))
                .await
                .unwrap();
            assert!(r.body == b771_body(), "{} bytes", r.body.len());
        });
        srv.join().unwrap();
    }

    /// B-771: GOAWAY の範囲外で終わったストリームの `Reset` が、満杯のチャネルに入らないまま接続が終わっても、受け手には
    /// 再送してよい失敗（`retryable: true`）のまま届く（接続断の `false` にも、正常な終わりにもならない）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b771_queued_reset_keeps_its_retryable_flag() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[]);
            let (id, _, _) = p.read_headers();
            let mut out = Vec::new();
            b771_response(&mut p, &mut out, id, false);
            out.extend_from_slice(&p.enc.encode_goaway(0, ERR_NO_ERROR, &[]));
            b771_send(&mut p, out);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_secs(60));
            let s = mux
                .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                .unwrap();
            wait_dead(&mux).await;
            let mut data = 0;
            let last = loop {
                match s.resp_rx.recv().await {
                    Some(UpResp::Head { .. }) => {}
                    Some(UpResp::Data(_)) => data += 1,
                    other => break other,
                }
            };
            assert!(
                matches!(last, Some(UpResp::Reset { retryable: true })),
                "a stream above last_stream_id ended with {last:?}"
            );
            assert_eq!(data, B771_FRAMES);
        });
        srv.join().unwrap();
    }

    /// B-771: 接続が終わった後、1 つのストリームの受け手が止まっていても、ほかのストリームの応答はトレーラーまで渡り切る。
    /// 止まっていた受け手も、後から全部受け取る（どちらが止まっても同じ）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b771_stalled_receiver_does_not_hold_back_another_stream() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        for stalled in [0, 1] {
            let (client, server) = pair();
            let srv = std::thread::spawn(move || {
                let mut p = Peer::new(server, &[]);
                let ids = [p.read_headers().0, p.read_headers().0];
                let mut out = Vec::new();
                for id in ids {
                    b771_response(&mut p, &mut out, id, false);
                    let block = p.henc.encode(&[(b"grpc-status", b"0", false)]).unwrap();
                    p.enc
                        .encode_headers_into(&mut out, id, &block, true, true, None);
                }
                b771_send(&mut p, out);
            });
            run(async move {
                let mux = H2Mux::start(client, false, Duration::from_secs(60));
                let open = |path: &[u8]| {
                    mux.open(b"POST", path, b"up", std::iter::empty(), true)
                        .unwrap()
                };
                let streams = [open(b"/a"), open(b"/b")];
                wait_dead(&mux).await;
                for i in [1 - stalled, stalled] {
                    let r = collect_response(&streams[i], false, Duration::from_secs(5))
                        .await
                        .unwrap_or_else(|e| panic!("stalled {stalled}, stream {i}: {e:?}"));
                    assert!(r.body == b771_body(), "stream {i}: {} bytes", r.body.len());
                    assert_eq!(r.trailers.len(), 1, "stream {i}");
                    assert_eq!(r.trailers[0].0.as_ref(), b"grpc-status", "stream {i}");
                }
            });
            srv.join().unwrap();
        }
    }

    /// B-771: 受け手が読みも去りもしなければ、期限で諦めて終わる。受け手には、入っていた分の後に誤りの終わりが見える
    #[test]
    fn b771_delivery_gives_up_on_a_receiver_that_never_reads() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        run(async {
            let (resp_tx, rx) = channel::<UpResp>(1);
            let rx = RespRx(rx);
            let slot = StreamSlot {
                resp_tx,
                req_rx: None,
                req_chunk: None,
                local_closed: true,
                state: ST_REMOTE_CLOSED,
                send_window: 0,
                resp_queue: (0..3)
                    .map(|_| UpResp::Data(Bytes::from_static(b"x")))
                    .collect(),
                recv_delivered: 0,
                recv_unacked: 0,
            };
            deliver_complete(vec![slot], Duration::from_millis(20)).await;
            assert!(!rx.is_finished());
            assert!(matches!(rx.recv().await, Some(UpResp::Data(_))));
            assert!(!rx.is_finished());
            assert!(matches!(
                rx.recv().await,
                Some(UpResp::Reset { retryable: false })
            ));
        });
    }

    /// REFUSED_STREAM は再送してよい失敗、それ以外の RST_STREAM は再送しない失敗になる。
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn f174_refused_stream_is_retryable() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[]);
            let (id1, _, _) = p.read_headers();
            p.s.write_all(&p.enc.encode_rst_stream(id1, ERR_REFUSED_STREAM))
                .unwrap();
            let (id2, _, _) = p.read_headers();
            p.s.write_all(&p.enc.encode_rst_stream(id2, ERR_PROTOCOL))
                .unwrap();
            // クライアントが閉じるまで待つ。
            let mut buf = [0u8; 64];
            while matches!(p.s.read(&mut buf), Ok(n) if n > 0) {}
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s1 = mux
                .open(b"POST", b"/x", b"up", std::iter::empty(), true)
                .unwrap();
            assert_eq!(
                collect_response(&s1, false, Duration::from_secs(5))
                    .await
                    .err(),
                Some(CollectError::Reset { retryable: true })
            );
            let s2 = mux
                .open(b"POST", b"/y", b"up", std::iter::empty(), true)
                .unwrap();
            assert_eq!(
                collect_response(&s2, false, Duration::from_secs(5))
                    .await
                    .err(),
                Some(CollectError::Reset { retryable: false })
            );
            drop((s1, s2));
            wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// SETTINGS_MAX_CONCURRENT_STREAMS に達した接続には新しいストリームを割り当てず、
    /// ストリームが終われば再び割り当てる。
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn f174_respects_max_concurrent_streams() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[(0x3, 1)]);
            let (id1, _, _) = p.read_headers();
            p.respond(id1, b"200", b"one");
            let (id2, _, path) = p.read_headers();
            assert_eq!(path, b"/second");
            p.respond(id2, b"200", b"two");
            let mut buf = [0u8; 64];
            while matches!(p.s.read(&mut buf), Ok(n) if n > 0) {}
        });
        run(async move {
            // B-112: アイドルタイムアウトは、サーバの SETTINGS を待つ間（最大 1 秒）より長く、
            // 最後の wait_dead の上限（5 秒）より十分短くする。
            // 200ms だと、負荷の高い環境でサーバスレッドの SETTINGS 送信が遅れたときにストリーム 0 本の
            // ままアイドル切断され、最初の open が None になる（FreeBSD VM で再現）。
            let mux = H2Mux::start(client, false, Duration::from_secs(2));
            // サーバの SETTINGS（同時 1 本）が反映されるまで待つ。
            for _ in 0..100 {
                if mux.sh.inner.borrow().peer_max_concurrent == 1 {
                    break;
                }
                crate::runtime::time::sleep(Duration::from_millis(10)).await;
            }
            let s1 = mux
                .open(b"GET", b"/first", b"up", std::iter::empty(), true)
                .unwrap();
            assert!(
                mux.open(b"GET", b"/second", b"up", std::iter::empty(), true)
                    .is_none(),
                "second concurrent stream must not be allocated"
            );
            let r1 = collect_response(&s1, false, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(r1.body.as_ref(), b"one");
            drop(s1);
            let mut s2 = None;
            for _ in 0..100 {
                s2 = mux.open(b"GET", b"/second", b"up", std::iter::empty(), true);
                if s2.is_some() {
                    break;
                }
                crate::runtime::time::sleep(Duration::from_millis(10)).await;
            }
            let s2 = s2.expect("stream slot must be released");
            let r2 = collect_response(&s2, false, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(r2.body.as_ref(), b"two");
            drop(s2);
            wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// 応答の途中でハンドルを捨てると RST_STREAM(CANCEL) を送り、接続は他のストリームに使える。
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn f174_dropping_stream_sends_cancel() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[]);
            let (id1, _, _) = p.read_headers();
            // head だけ返して本文を保留する。
            let block = p.henc.encode(&[(b":status", b"200", false)]).unwrap();
            p.s.write_all(&p.enc.encode_headers(id1, &block, false, true, None))
                .unwrap();
            // 次の要求の HEADERS と RST_STREAM の順序は問わない。
            let mut cancelled = false;
            let mut next = None;
            while !cancelled || next.is_none() {
                match p.read_frame() {
                    Frame::RstStream {
                        stream_id,
                        error_code,
                    } => {
                        assert_eq!(stream_id, id1);
                        assert_eq!(error_code, ERR_CANCEL);
                        cancelled = true;
                    }
                    Frame::Headers {
                        stream_id,
                        header_block,
                        ..
                    } => {
                        p.hdec.decode(&header_block).unwrap();
                        next = Some(stream_id);
                    }
                    _ => {}
                }
            }
            p.respond(next.unwrap(), b"204", b"");
            let mut buf = [0u8; 64];
            while matches!(p.s.read(&mut buf), Ok(n) if n > 0) {}
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s1 = mux
                .open(b"GET", b"/slow", b"up", std::iter::empty(), true)
                .unwrap();
            match s1.resp_rx.recv().await {
                Some(UpResp::Head { status, .. }) => assert_eq!(status, 200),
                other => panic!("unexpected {:?}", other),
            }
            drop(s1);
            let s2 = mux
                .open(b"GET", b"/next", b"up", std::iter::empty(), true)
                .unwrap();
            let r2 = collect_response(&s2, false, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(r2.status, 204);
            drop(s2);
            wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// 上流が SETTINGS_MAX_FRAME_SIZE に範囲外（0・16383・2^24）を送ったら接続エラーで閉じ、
    /// 進行中のストリームは異常終了する（0 を受け入れると HEADERS を分ける繰り返しが進まなかった）。
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn upstream_rejects_out_of_range_max_frame_size() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        for value in [0u32, 16_383, 16_777_216] {
            let (client, server) = pair();
            let srv = std::thread::spawn(move || {
                let mut p = Peer::new(server, &[(0x5, value)]);
                // クライアントが閉じるまで読み捨てる。
                let mut buf = [0u8; 256];
                while matches!(p.s.read(&mut buf), Ok(n) if n > 0) {}
            });
            run(async move {
                let mux = H2Mux::start(client, false, Duration::from_millis(200));
                let s = mux
                    .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                    .unwrap();
                assert_eq!(
                    collect_response(&s, false, Duration::from_secs(5))
                        .await
                        .err(),
                    Some(CollectError::Reset { retryable: false }),
                    "SETTINGS_MAX_FRAME_SIZE={} must close the connection",
                    value
                );
                drop(s);
                wait_dead(&mux).await;
            });
            srv.join().unwrap();
        }
    }

    /// B-790 の試験で、起きるはずのことを待つ上限（壊れているときだけ、この長さで落ちる）
    const B790_LIMIT: Duration = Duration::from_secs(30);
    /// 広告したストリームのウィンドウをちょうど使い切る、16 KiB の DATA の数
    const B790_FULL: usize = STREAM_RECV_WINDOW as usize / 16_384;

    fn b790_peer(s: UnixStream) -> Peer {
        let p = Peer::new(s, &[]);
        p.s.set_read_timeout(Some(B790_LIMIT)).unwrap();
        p
    }

    /// B-836: 読み取りを別のスレッドで回す、偽の上流の接続。偽の上流が大きい塊を書いている間も veil の返事を読み続ける
    /// ので、veil の書き込みが止まらず、ソケットのバッファの大きさに依らずに両側が進む
    struct B836Pumped {
        s: UnixStream,
        rx: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
        chunk: std::io::Cursor<Vec<u8>>,
    }

    impl B836Pumped {
        // 理由付き allow: テストの模擬上流サーバの読み取りスレッド（データプレーンではない）
        #[allow(clippy::disallowed_methods)]
        fn new(s: UnixStream) -> Self {
            let mut r = s.try_clone().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    let got = match r.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => Ok(buf[..n].to_vec()),
                        Err(e) => Err(e),
                    };
                    let failed = got.is_err();
                    if tx.send(got).is_err() || failed {
                        break;
                    }
                }
            });
            Self {
                s,
                rx,
                chunk: Default::default(),
            }
        }
    }

    impl Read for B836Pumped {
        /// 読み取りの期限は [`B790_LIMIT`]
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            use std::sync::mpsc::RecvTimeoutError;
            loop {
                let n = self.chunk.read(out)?;
                if n > 0 || out.is_empty() {
                    return Ok(n);
                }
                match self.rx.recv_timeout(B790_LIMIT) {
                    Ok(got) => self.chunk = std::io::Cursor::new(got?),
                    Err(RecvTimeoutError::Disconnected) => return Ok(0),
                    Err(RecvTimeoutError::Timeout) => {
                        return Err(std::io::ErrorKind::TimedOut.into())
                    }
                }
            }
        }
    }

    impl Write for B836Pumped {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.s.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.s.flush()
        }
    }

    impl Drop for B836Pumped {
        /// 読み取りのスレッドが複製した fd を持っているので、閉じるだけでは接続が切れない
        fn drop(&mut self) {
            let _ = self.s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn b836_peer(s: UnixStream) -> Peer<B836Pumped> {
        Peer::start(B836Pumped::new(s), &[])
    }

    /// 応答の見出しだけを `out` に足す
    fn b790_head(p: &mut Peer<impl Read + Write>, out: &mut Vec<u8>, id: u32) {
        let block = p.henc.encode(&[(b":status", b"200", false)]).unwrap();
        p.enc
            .encode_headers_into(out, id, &block, false, true, None);
    }

    /// 詰め物つきの DATA を `out` に足す（ウィンドウを使う量は `1 + data.len() + pad`）
    fn b790_padded(out: &mut Vec<u8>, id: u32, data: &[u8], pad: u8) {
        use crate::http2::frame::{FrameFlags, FrameType};
        let len = 1 + data.len() + pad as usize;
        let mut h = [0u8; FrameHeader::SIZE];
        FrameHeader::new(FrameType::Data, FrameFlags::PADDED, id, len as u32).encode(&mut h);
        out.extend_from_slice(&h);
        out.push(pad);
        out.extend_from_slice(data);
        out.resize(out.len() + pad as usize, 0);
    }

    /// `out` を送り、アクターが全部のフレームを処理する（PING の返事）までに届いたフレームを返す
    fn b790_exchange(p: &mut Peer<impl Read + Write>, mut out: Vec<u8>) -> Vec<Frame> {
        out.extend_from_slice(&p.enc.encode_ping(b"b790sync", false));
        p.s.write_all(&out).unwrap();
        let mut seen = Vec::new();
        loop {
            match p.read_frame() {
                Frame::Ping { ack: true, .. } => return seen,
                f => seen.push(f),
            }
        }
    }

    /// `seen` の RST_STREAM の `(ストリーム, 誤りの番号)`。GOAWAY があれば落ちる
    fn b790_resets(seen: &[Frame]) -> Vec<(u32, u32)> {
        seen.iter()
            .filter_map(|f| match f {
                Frame::RstStream {
                    stream_id,
                    error_code,
                } => Some((*stream_id, *error_code)),
                Frame::GoAway { .. } => panic!("unexpected {f:?}"),
                _ => None,
            })
            .collect()
    }

    /// 相手が閉じるまで読み捨てる
    fn b790_drain(p: &mut Peer<impl Read + Write>) {
        let mut buf = [0u8; 4096];
        while matches!(p.s.read(&mut buf), Ok(n) if n > 0) {}
    }

    /// 上流のスレッドの合図を待つ（上流が落ちて合図が来なければ、ここで落ちる）
    async fn b790_wait(rx: &std::sync::mpsc::Receiver<()>) {
        use std::sync::mpsc::TryRecvError;
        let t = Instant::now();
        loop {
            match rx.try_recv() {
                Ok(()) => return,
                Err(TryRecvError::Disconnected) => panic!("the upstream thread ended early"),
                Err(TryRecvError::Empty) => assert!(t.elapsed() < 2 * B790_LIMIT, "no signal"),
            }
            crate::runtime::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// アクターの終了を待つ
    async fn b790_wait_dead(mux: &H2Mux) {
        let t = Instant::now();
        while !mux.is_dead() {
            assert!(t.elapsed() < 2 * B790_LIMIT, "the connection stays open");
            crate::runtime::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// 応答を終わりまで読み、`(本文, 終わりの種類)` を返す
    async fn b790_read(s: &UpStream) -> (Vec<u8>, Option<UpResp>) {
        let mut body = Vec::new();
        loop {
            let m = crate::runtime::time::timeout(B790_LIMIT, s.resp_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("no end of the response after {} bytes", body.len()));
            match m {
                Some(UpResp::Head { status, .. }) => assert_eq!(status, 200),
                Some(UpResp::Data(b)) => body.extend_from_slice(&b),
                end => return (body, end),
            }
        }
    }

    fn b790_open(mux: &H2Mux) -> UpStream {
        mux.open(b"GET", b"/x", b"up", std::iter::empty(), true)
            .unwrap()
    }

    /// B-790: ストリームの受信ウィンドウは、ちょうど使い切るまでは通り、1 バイトでも超えたら、そのストリームだけを
    /// RST_STREAM(FLOW_CONTROL_ERROR) で断る。受け手には、切れた応答が誤りの終わりとして見え、ほかのストリームは続く
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_stream_window_overrun_resets_only_that_stream() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let (a, b) = (p.read_headers().0, p.read_headers().0);
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, a);
            for _ in 0..B790_FULL {
                p.enc.encode_data_into(&mut out, a, &[b'x'; 16_384], false);
            }
            let seen = b790_exchange(&mut p, out);
            assert!(b790_resets(&seen).is_empty(), "a full window is allowed");
            let mut out = Vec::new();
            p.enc.encode_data_into(&mut out, a, b"y", false);
            let seen = b790_exchange(&mut p, out);
            assert_eq!(
                b790_resets(&seen),
                [(a, ERR_FLOW_CONTROL)],
                "one byte over the stream window"
            );
            p.respond(b, b"200", b"other");
            b790_drain(&mut p);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let (a, b) = (b790_open(&mux), b790_open(&mux));
            let (body, end) = b790_read(&b).await;
            assert_eq!(body, b"other");
            assert!(end.is_none(), "{end:?}");
            let (body, end) = b790_read(&a).await;
            assert_eq!(body.len(), STREAM_RECV_WINDOW as usize);
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
            drop((a, b));
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-790: 受け手が読まない間、ウィンドウを無視して送り続ける上流が居ても、応答の列は広告したウィンドウを超えない
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_response_queue_is_bounded_by_the_window() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (tx, rx) = std::sync::mpsc::channel();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let id = p.read_headers().0;
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, id);
            for _ in 0..4 * B790_FULL {
                p.enc.encode_data_into(&mut out, id, &[b'x'; 16_384], false);
            }
            b790_exchange(&mut p, out);
            tx.send(()).unwrap();
            b790_drain(&mut p);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s = b790_open(&mux);
            b790_wait(&rx).await;
            let queued: usize = mux
                .sh
                .inner
                .borrow()
                .streams
                .values()
                .flat_map(|st| st.resp_queue.iter())
                .map(|m| match m {
                    UpResp::Data(b) => b.len(),
                    _ => 0,
                })
                .sum();
            assert!(
                queued <= STREAM_RECV_WINDOW as usize,
                "{queued} bytes queued for one stream"
            );
            drop(s);
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-790: 接続の受信ウィンドウも、返していない量がちょうど使い切るまでは通り、1 バイトでも超えたら（ストリームのウィンドウには
    /// 余裕があっても）GOAWAY(FLOW_CONTROL_ERROR) で接続を終える。
    ///
    /// B-1043: 返していない量がウィンドウに届くのは、返せない間（書き込みが止まっている間）だけ。同じ DATA でも、返せる間なら、
    /// 返した分のウィンドウの中なので断らない
    #[test]
    fn b790_connection_window_overrun_closes_the_connection() {
        const STREAMS: usize = (CONN_RECV_WINDOW / STREAM_RECV_WINDOW) as usize;
        for writable in [false, true] {
            let mut l = B1043Lap::new();
            let streams: Vec<(u32, UpStream)> = (0..=STREAMS).map(|_| l.open(writable)).collect();
            for (id, _) in &streams[..STREAMS] {
                let seen = l.data(*id, STREAM_RECV_WINDOW as usize, writable);
                assert!(b790_resets(&seen).is_empty(), "a full window is allowed");
            }
            // 使い切った状態で駆動しても断らない
            assert!(b790_resets(&l.lap(&[], writable)).is_empty());
            assert_eq!(l.returned, if writable { l.sent } else { 0 });
            let seen = l.data(streams[STREAMS].0, 1, writable);
            let refused = matches!(
                seen[..],
                [Frame::GoAway {
                    error_code: ERR_FLOW_CONTROL,
                    ..
                }]
            );
            assert_eq!(refused, !writable, "{seen:?}");
            {
                let g = l.mux.sh.inner.borrow();
                assert_eq!((g.closing, g.goaway), (refused, refused));
                assert_eq!(g.conn_send_window == 0, refused);
            }
            // 断るのは 1 回だけ
            let again = l.lap(&[], writable);
            assert!(again.is_empty(), "{again:?}");
        }
    }

    /// B-790: 詰め物（長さの 1 バイトを含む）もウィンドウに数える（RFC 9113 §6.9.1）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_padding_counts_against_the_window() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let id = p.read_headers().0;
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, id);
            for _ in 0..B790_FULL {
                b790_padded(&mut out, id, &[b'x'; 16_384 - 256], 255);
            }
            let seen = b790_exchange(&mut p, out);
            assert!(b790_resets(&seen).is_empty(), "a full window is allowed");
            let mut out = Vec::new();
            p.enc.encode_data_into(&mut out, id, b"y", false);
            let seen = b790_exchange(&mut p, out);
            assert_eq!(
                b790_resets(&seen),
                [(id, ERR_FLOW_CONTROL)],
                "one byte over the stream window, padding included"
            );
            b790_drain(&mut p);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s = b790_open(&mux);
            // 上流が確かめ終えるまで読まない（読むとウィンドウが戻る）: 断られた後の `Reset` は列の最後に入る
            let t = Instant::now();
            while !srv.is_finished()
                && !mux
                    .sh
                    .inner
                    .borrow()
                    .streams
                    .values()
                    .any(|st| matches!(st.resp_queue.back(), Some(UpResp::Reset { .. })))
            {
                assert!(t.elapsed() < 2 * B790_LIMIT, "the stream was not refused");
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            if !srv.is_finished() {
                let (body, end) = b790_read(&s).await;
                assert_eq!(body.len(), B790_FULL * (16_384 - 256));
                assert!(
                    matches!(end, Some(UpResp::Reset { retryable: false })),
                    "{end:?}"
                );
            }
            drop(s);
            b790_wait_dead(&mux).await;
            srv.join().unwrap();
        });
    }

    /// 上流が見ている veil の受信ウィンドウ（送る前に確かめ、尽きたら WINDOW_UPDATE を待つ）
    struct B790Window {
        stream: usize,
        conn: usize,
    }

    impl B790Window {
        /// SETTINGS と接続の WINDOW_UPDATE は要求の見出しより前に届いている（`read_headers` が読み飛ばした）
        fn new() -> Self {
            Self {
                stream: STREAM_RECV_WINDOW as usize,
                conn: CONN_RECV_WINDOW as usize,
            }
        }

        fn available(&self) -> usize {
            self.stream.min(self.conn)
        }

        fn take(&mut self, n: usize) {
            self.stream -= n;
            self.conn -= n;
        }

        /// WINDOW_UPDATE を 1 つ受けて足す
        fn wait(&mut self, p: &mut Peer<impl Read + Write>) {
            loop {
                match p.read_frame() {
                    Frame::WindowUpdate {
                        stream_id,
                        increment,
                    } => {
                        *(if stream_id == 0 {
                            &mut self.conn
                        } else {
                            &mut self.stream
                        }) += increment as usize;
                        return;
                    }
                    f @ (Frame::RstStream { .. } | Frame::GoAway { .. }) => {
                        panic!("a conforming upstream was refused: {f:?}")
                    }
                    _ => {}
                }
            }
        }
    }

    /// B-790: ウィンドウを守る上流は、受け手が止まってウィンドウを使い切った後も、WINDOW_UPDATE の分だけ送って最後まで
    /// 届く（接続のウィンドウの 1 周分より長い本文。大きさの混ざった DATA で、中身と順も変わらない）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_window_updates_reopen_the_window() {
        const TOTAL: usize = 6 * 1024 * 1024;
        const SIZES: [usize; 8] = [16_384, 1, 100, 4096, 1023, 1024, 3000, 7];
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let body: Vec<u8> = (0..TOTAL).map(|i| (i % 251) as u8).collect();
        let (client, server) = pair();
        let (tx, rx) = std::sync::mpsc::channel();
        let sent = body.clone();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let id = p.read_headers().0;
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, id);
            let mut w = B790Window::new();
            let (mut off, mut i) = (0, 0);
            while off < TOTAL {
                if w.available() == 0 {
                    p.s.write_all(&std::mem::take(&mut out)).unwrap();
                    // 受け手は、最初に使い切るまで読み始めない
                    let _ = tx.send(());
                    w.wait(&mut p);
                    continue;
                }
                let n = SIZES[i % SIZES.len()].min(w.available()).min(TOTAL - off);
                i += 1;
                w.take(n);
                off += n;
                p.enc
                    .encode_data_into(&mut out, id, &sent[off - n..off], off == TOTAL);
            }
            p.s.write_all(&out).unwrap();
            b790_drain(&mut p);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s = b790_open(&mux);
            b790_wait(&rx).await;
            let (got, end) = b790_read(&s).await;
            assert!(end.is_none(), "{end:?} after {} bytes", got.len());
            assert_eq!(got.len(), TOTAL);
            assert!(got == body, "the body differs");
            drop(s);
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-790: 詰め物の分はすぐ返す（返さないと、詰め物の累計がウィンドウの半分〈ストリーム 128 KiB・接続 2 MiB〉を超えると、
    /// 上流が送れなくなり、応答が止まり得る）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_padding_is_returned_to_the_window() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            // B-836: veil は詰め物の分の WINDOW_UPDATE をフレームごとに返し、偽の上流はそれを必要な分しか読まない
            let mut p = b836_peer(server);
            let id = p.read_headers().0;
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, id);
            let mut w = B790Window::new();
            // 1 フレームで 256 バイト（中身は 1 つおきに 1 バイト）。合計は接続のウィンドウを超える
            for i in 0..5 * 1024 * 4 {
                while w.available() < 256 {
                    p.s.write_all(&std::mem::take(&mut out)).unwrap();
                    w.wait(&mut p);
                }
                w.take(256);
                if i % 2 == 0 {
                    b790_padded(&mut out, id, &[], 255);
                } else {
                    b790_padded(&mut out, id, b"z", 254);
                }
            }
            p.enc.encode_data_into(&mut out, id, &[], true);
            p.s.write_all(&out).unwrap();
            b790_drain(&mut p);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s = b790_open(&mux);
            let (got, end) = b790_read(&s).await;
            assert!(end.is_none(), "{end:?} after {} bytes", got.len());
            assert_eq!(got, vec![b'z'; 5 * 1024 * 2]);
            drop(s);
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-790: 受け手が読まない間に、上流がウィンドウの中で 1 バイトの DATA を大量に送っても、断片を 1 バイトごとに 1 つ
    /// 溜めない。後から読めば、中身は順のとおりで、正常な終わりになる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_one_byte_frames_do_not_pile_up() {
        const N: usize = 100_000;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (tx, rx) = std::sync::mpsc::channel();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let id = p.read_headers().0;
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, id);
            for i in 0..N {
                p.enc
                    .encode_data_into(&mut out, id, &[(i % 251) as u8], i + 1 == N);
            }
            let seen = b790_exchange(&mut p, out);
            assert!(b790_resets(&seen).is_empty());
            tx.send(()).unwrap();
            b790_drain(&mut p);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s = b790_open(&mux);
            b790_wait(&rx).await;
            let pieces: usize = mux
                .sh
                .inner
                .borrow()
                .streams
                .values()
                .map(|st| st.resp_queue.len())
                .sum();
            assert!(pieces <= 512, "{pieces} pieces queued for {N} bytes");
            let (got, end) = b790_read(&s).await;
            assert!(end.is_none(), "{end:?}");
            assert_eq!(got.len(), N);
            assert!(got.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
            drop(s);
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-790: 送信ウィンドウをあふれさせる WINDOW_UPDATE を繰り返されても、断るのは 1 回だけ（以前は 1 つごとに
    /// RST_STREAM を返し、応答の列に `Reset` を 1 つ足していた）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_repeated_window_overflow_is_refused_once() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let id = p.read_headers().0;
            let mut out = Vec::new();
            // 受け手が読まない間、ストリームは列に残りがあるので表に残る
            b771_response(&mut p, &mut out, id, false);
            for _ in 0..5 {
                out.extend_from_slice(&p.enc.encode_window_update(id, i32::MAX as u32));
            }
            let seen = b790_exchange(&mut p, out);
            assert_eq!(b790_resets(&seen), [(id, ERR_FLOW_CONTROL)]);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s = b790_open(&mux);
            b790_wait_dead(&mux).await;
            let (got, end) = b790_read(&s).await;
            assert!(got == b771_body(), "{} bytes", got.len());
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
            assert!(s.resp_rx.recv().await.is_none(), "one `Reset` only");
        });
        srv.join().unwrap();
    }

    /// B-791: END_STREAM の後に同じストリームへ届いた DATA とトレーラーは、応答に足さずに RST_STREAM(STREAM_CLOSED) で
    /// 1 回だけ断る（RFC 9113 §5.1）。END_STREAM まで届いた応答は、そのまま正常に終わる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b791_frames_after_end_stream_are_refused() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        for trailers_first in [false, true] {
            let (client, server) = pair();
            let srv = std::thread::spawn(move || {
                let mut p = b790_peer(server);
                let id = p.read_headers().0;
                let mut out = Vec::new();
                // 受け手が読まない間、ストリームは列に残りがあるので表に残る
                b771_response(&mut p, &mut out, id, true);
                let seen = b790_exchange(&mut p, out);
                assert!(b790_resets(&seen).is_empty());
                let mut out = Vec::new();
                for i in 0..6 {
                    if (i % 2 == 0) == trailers_first {
                        let block = p.henc.encode(&[(b"x-late", b"1", false)]).unwrap();
                        p.enc
                            .encode_headers_into(&mut out, id, &block, true, true, None);
                    } else {
                        p.enc.encode_data_into(&mut out, id, b"late", i == 5);
                    }
                }
                let seen = b790_exchange(&mut p, out);
                assert_eq!(
                    b790_resets(&seen),
                    [(id, crate::http2::Http2ErrorCode::StreamClosed as u32)],
                    "trailers first: {trailers_first}"
                );
            });
            run(async move {
                let mux = H2Mux::start(client, false, Duration::from_millis(200));
                let s = b790_open(&mux);
                b790_wait_dead(&mux).await;
                let (got, end) = b790_read(&s).await;
                assert!(got == b771_body(), "{} bytes", got.len());
                assert!(end.is_none(), "trailers first {trailers_first}: {end:?}");
            });
            srv.join().unwrap();
        }
    }

    /// B-790: 印（`ST_TRACKED`）が立っていても、保留の断片が少ない間（受け手が追いついているとき）は、小さい DATA をまとめずに
    /// 受けた断片のまま渡す（まとめるのは写しと確保を伴う）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_small_data_is_not_copied_while_the_queue_is_short() {
        const LEN: usize = 100;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (tx, rx) = std::sync::mpsc::channel();
        let (drained_tx, drained) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let id = p.read_headers().0;
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, id);
            // 1 束目でチャネルが満杯になって印が立ち、2 束目は印のある列へ、3 束目は印が残ったまま空になった列へ入る
            for n in [20, 20, 5] {
                if n == 5 {
                    drained.recv_timeout(2 * B790_LIMIT).unwrap();
                }
                for _ in 0..n {
                    p.enc.encode_data_into(&mut out, id, &[b'x'; LEN], false);
                }
                let seen = b790_exchange(&mut p, std::mem::take(&mut out));
                assert!(b790_resets(&seen).is_empty());
                tx.send(()).unwrap();
            }
            b790_drain(&mut p);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s = b790_open(&mux);
            let tracked = || {
                let g = mux.sh.inner.borrow();
                g.streams.values().all(|st| st.is(ST_TRACKED))
            };
            b790_wait(&rx).await;
            b790_wait(&rx).await;
            assert!(tracked());
            assert!(matches!(
                s.resp_rx.recv().await,
                Some(UpResp::Head { status: 200, .. })
            ));
            for i in 0..45 {
                if i == 40 {
                    assert!(tracked(), "the mark stays until the next WINDOW_UPDATE");
                    drained_tx.send(()).unwrap();
                    b790_wait(&rx).await;
                }
                match s.resp_rx.recv().await {
                    Some(UpResp::Data(b)) => assert_eq!(b.len(), LEN, "piece {i} was merged"),
                    other => panic!("piece {i}: {other:?}"),
                }
            }
            drop(s);
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-790: 要求の本文を送り続けているストリームがあっても、接続のウィンドウの超過で GOAWAY を送ったら、アクターは終わる
    /// （本文が続く限り送信キューが空にならず、終わらなかった）。本文の送り手も待たせ続けない
    ///
    /// B-1043: 書ける間は半分で返すので、書いている最中の超過は、返していない量を直接増やして作る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_connection_overrun_ends_the_actor_during_an_upload() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = b836_peer(server);
            let id = p.read_headers().0;
            // 本文がいくらでも送れるウィンドウ
            let mut out = Vec::new();
            for id in [0, id] {
                out.extend_from_slice(&p.enc.encode_window_update(id, 1 << 30));
            }
            p.s.write_all(&out).unwrap();
            loop {
                if let Frame::GoAway { error_code, .. } = p.read_frame() {
                    assert_eq!(error_code, ERR_FLOW_CONTROL);
                    break;
                }
            }
            // GOAWAY の後に本文は続かない（続くと、送信ウィンドウが尽きるまで終わらない）
            let (mut buf, mut after) = ([0u8; 4096], 0usize);
            while let Ok(n @ 1..) = p.s.read(&mut buf) {
                after += n;
                if after > 64 * 1024 {
                    break;
                }
            }
            assert!(
                after <= 64 * 1024,
                "the request body goes on after the GOAWAY"
            );
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_secs(600));
            let up = mux
                .open(b"POST", b"/up", b"up", std::iter::empty(), false)
                .unwrap();
            let sh = mux.sh.clone();
            let upload = async {
                let tx = up.req_tx.as_ref().unwrap();
                // ソケットのバッファより大きいので、書き出しは毎回待ち、その間に次の断片がチャネルに入る
                let chunk = Bytes::from(vec![7u8; 1024 * 1024]);
                let mut sent = 0;
                while tx.send(chunk.clone()).await.is_ok() {
                    sent += 1;
                    if sent == 8 {
                        sh.inner.borrow_mut().conn_recv_unacked = CONN_RECV_WINDOW + 1;
                    }
                }
                sent
            };
            let sent = crate::runtime::time::timeout(2 * B790_LIMIT, upload).await;
            assert!(
                matches!(sent, Ok(8..)),
                "the actor still sends the request body after the GOAWAY"
            );
            assert!(mux.is_dead());
            let (_, end) = b790_read(&up).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
        });
        srv.join().unwrap();
    }

    /// B-790: 詰め物だけでウィンドウを超えても断る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_padding_alone_can_overrun_the_window() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let id = p.read_headers().0;
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, id);
            for _ in 0..B790_FULL {
                p.enc.encode_data_into(&mut out, id, &[b'x'; 16_384], false);
            }
            let seen = b790_exchange(&mut p, out);
            assert!(b790_resets(&seen).is_empty(), "a full window is allowed");
            let mut out = Vec::new();
            b790_padded(&mut out, id, &[], 0);
            let seen = b790_exchange(&mut p, out);
            assert_eq!(b790_resets(&seen), [(id, ERR_FLOW_CONTROL)]);
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_millis(200));
            let s = b790_open(&mux);
            b790_wait_dead(&mux).await;
            let (body, end) = b790_read(&s).await;
            assert_eq!(body.len(), STREAM_RECV_WINDOW as usize);
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
        });
        srv.join().unwrap();
    }

    /// B-790: 接続のウィンドウの超過で終わるときも、END_STREAM まで受け終えた応答は正常に渡り切る。途中の応答は誤りの終わり
    ///
    /// B-1043: 超過になるのは返せない間だけなので、書き込みを止めておく
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b790_connection_overrun_still_delivers_a_complete_response() {
        const STREAMS: usize = (CONN_RECV_WINDOW / STREAM_RECV_WINDOW) as usize;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b833_peer(server);
            go_rx.recv().unwrap();
            let mut out = Vec::new();
            b771_response(&mut p, &mut out, 1, true);
            // 残りの 16 本でちょうど 4 MiB なので、受け終えた応答の分だけ超える
            for id in (1..=STREAMS as u32).map(|i| 2 * i + 1) {
                b790_head(&mut p, &mut out, id);
                for _ in 0..B790_FULL {
                    p.enc.encode_data_into(&mut out, id, &[b'x'; 16_384], false);
                }
            }
            // B-836: veil は超過に気づいた所で閉じる。末尾を書き切る前に閉じられ得る（バッファが小さいほど起きやすい）ので、その
            // 書き込みの失敗は許す（確かめるのは veil の側の結果）。macOS は、相手が閉じた後の書き込みに `ENOTCONN` を返す
            // ことがある（B-856）
            if let Err(e) = p.s.write_all(&out) {
                use std::io::ErrorKind::{BrokenPipe, ConnectionReset, NotConnected};
                assert!(
                    matches!(e.kind(), BrokenPipe | ConnectionReset | NotConnected),
                    "{e}"
                );
            }
        });
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let streams: Vec<UpStream> = (0..=STREAMS).map(|_| b790_open(&mux)).collect();
            let _up = b833_stall(&mux, &ctl).await;
            go_tx.send(()).unwrap();
            b790_wait_dead(&mux).await;
            assert!(mux.sh.inner.borrow().goaway, "the overrun was not refused");
            for (i, s) in streams.iter().enumerate().rev() {
                let (body, end) = b790_read(s).await;
                if i == 0 {
                    assert!(body == b771_body(), "{} bytes", body.len());
                    assert!(end.is_none(), "{end:?}");
                } else {
                    assert!(
                        matches!(end, Some(UpResp::Reset { retryable: false })),
                        "stream {i}: {end:?}"
                    );
                }
            }
        });
        srv.join().unwrap();
    }

    /// B-790: 受け手が去って取り消したストリームの DATA（溜めていた分と、行き違いで後から届いた分）も、接続のウィンドウに
    /// 数える。ちょうど使い切るまでは通り、1 バイト超えたら断る（B-1043: 返せない間だけ）
    #[test]
    fn b790_cancelled_stream_counts_for_the_connection_window() {
        // 取り消す 1 本（256 KiB + 後から 16 KiB）・使い切る 14 本・240 KiB の 1 本で、ちょうど 4 MiB。最後の 1 本に 1 バイト
        const FULL: usize = STREAM_RECV_WINDOW as usize;
        const LATE: usize = 16_384;
        let mut l = B1043Lap::new();
        let (id, cancelled) = l.open(false);
        l.data(id, FULL, false);
        drop(cancelled);
        assert_eq!(b790_resets(&l.lap(&[], false)), [(id, ERR_CANCEL)]);
        assert!(l.data(id, LATE, false).is_empty());
        let mut others = Vec::new();
        for len in [FULL; 14].into_iter().chain([FULL - LATE]) {
            let (id, s) = l.open(false);
            assert!(
                l.data(id, len, false).is_empty(),
                "a full window is allowed"
            );
            others.push(s);
        }
        assert_eq!(l.sent, CONN_RECV_WINDOW as usize);
        let (id, _last) = l.open(false);
        let seen = l.data(id, 1, false);
        assert!(
            matches!(
                seen[..],
                [Frame::GoAway {
                    error_code: ERR_FLOW_CONTROL,
                    ..
                }]
            ),
            "{seen:?}"
        );
    }

    /// B-1043 の偽の上流: ウィンドウを守って送り、返された接続のクレジットと、送った DATA の量を数える
    struct B1043Sender {
        p: Peer<B836Pumped>,
        /// 接続とストリームごとの、残りのウィンドウ
        conn: usize,
        streams: HashMap<u32, usize>,
        /// 送った DATA の合計と、WINDOW_UPDATE(0) で返された合計
        sent: usize,
        returned: usize,
        out: Vec<u8>,
    }

    impl B1043Sender {
        /// `streams` 本の要求を受け、応答の見出しを積む。戻りはストリーム ID（受けた順）
        fn accept(server: UnixStream, streams: usize) -> (Self, Vec<u32>) {
            let mut p = b836_peer(server);
            let ids: Vec<u32> = (0..streams).map(|_| p.read_headers().0).collect();
            let mut out = Vec::new();
            for &id in &ids {
                b790_head(&mut p, &mut out, id);
            }
            let this = Self {
                p,
                conn: CONN_RECV_WINDOW as usize,
                streams: ids
                    .iter()
                    .map(|&id| (id, STREAM_RECV_WINDOW as usize))
                    .collect(),
                sent: 0,
                returned: 0,
                out,
            };
            (this, ids)
        }

        /// ウィンドウの残りの分だけ（最大 `len` と 16 KiB）DATA を積む。戻りは積んだ量（0 = ウィンドウが無い）
        fn data(&mut self, id: u32, len: usize) -> usize {
            let stream = self.streams.get_mut(&id).unwrap();
            let n = len.min(16_384).min(self.conn).min(*stream);
            if n > 0 {
                *stream -= n;
                self.conn -= n;
                self.sent += n;
                self.p
                    .enc
                    .encode_data_into(&mut self.out, id, &[b'x'; 16_384][..n], false);
            }
            n
        }

        /// 積んだものを送り、veil が全部を処理するまでに返したウィンドウを足す
        fn sync(&mut self) {
            let out = std::mem::take(&mut self.out);
            let seen = b790_exchange(&mut self.p, out);
            assert!(
                b790_resets(&seen).is_empty(),
                "a conforming upstream was refused: {seen:?}"
            );
            for f in seen {
                if let Frame::WindowUpdate {
                    stream_id,
                    increment,
                } = f
                {
                    if stream_id == 0 {
                        self.conn += increment as usize;
                        self.returned += increment as usize;
                    } else if let Some(w) = self.streams.get_mut(&stream_id) {
                        *w += increment as usize;
                    }
                }
            }
        }
    }

    /// 応答を終わりまで読み、読んだ本文の量を `got` に足す。戻りは `(本文の長さ, 終わりの種類)`
    async fn b1043_read(
        s: &UpStream,
        got: &std::sync::atomic::AtomicUsize,
    ) -> (usize, Option<UpResp>) {
        let mut len = 0;
        loop {
            let m = crate::runtime::time::timeout(2 * B790_LIMIT, s.resp_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("no end of the response after {len} bytes"));
            match m {
                Some(UpResp::Head { status, .. }) => assert_eq!(status, 200),
                Some(UpResp::Data(b)) => {
                    len += b.len();
                    got.fetch_add(b.len(), Ordering::SeqCst);
                }
                end => return (len, end),
            }
        }
    }

    /// `stopped` 本の応答を読まずに（ストリームのウィンドウの分だけ、`frame` バイトの DATA で溜めて）置き、もう 1 本を読む。読む 1 本は、接続のウィンドウの
    /// 半分より長い応答を最後まで受け取る。その後に溜まりを読んでも、接続のクレジットを二重に返さない。
    ///
    /// 止まったかどうかは時間で決めない: 受け手が送った分を全部受け取った後に PING を往復させても、ウィンドウが返らなければ、
    /// もう返るきっかけが無い
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b1043_read_beside_stopped_streams(stopped: usize, frame: usize) {
        use std::sync::atomic::AtomicUsize;
        const TOTAL: usize = 3 * 1024 * 1024;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let got = Arc::new(AtomicUsize::new(0));
        let (client, server) = pair();
        let seen = got.clone();
        let srv = std::thread::spawn(move || {
            let wait_read = |n: usize| {
                let t = Instant::now();
                while seen.load(Ordering::SeqCst) < n {
                    assert!(t.elapsed() < B790_LIMIT, "the response is not delivered");
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            let (mut up, ids) = B1043Sender::accept(server, stopped + 1);
            for &id in &ids[..stopped] {
                for _ in 0..STREAM_RECV_WINDOW as usize / frame {
                    assert_eq!(up.data(id, frame), frame);
                }
            }
            up.sync();
            let id = ids[stopped];
            let mut off = 0;
            while off < TOTAL {
                let n = up.data(id, TOTAL - off);
                off += n;
                if n == 0 {
                    up.sync();
                    wait_read(off);
                    up.sync();
                    if up.conn.min(up.streams[&id]) == 0 {
                        // 止まった。接続を閉じて終える
                        return (off, up.sent, up.returned);
                    }
                }
            }
            for &id in &ids {
                up.p.enc.encode_data_into(&mut up.out, id, &[], true);
            }
            up.sync();
            wait_read(up.sent);
            up.sync();
            (off, up.sent, up.returned)
        });
        run(async move {
            let mux = H2Mux::start(client, false, Duration::from_secs(600));
            let mut streams: Vec<UpStream> = (0..=stopped).map(|_| b790_open(&mux)).collect();
            let reading = streams.pop().unwrap();
            let read = b1043_read(&reading, &got).await;
            // 溜まりは、どのストリームも自分のウィンドウまで
            for st in mux.sh.inner.borrow().streams.values() {
                let queued: usize = st
                    .resp_queue
                    .iter()
                    .map(|m| if let UpResp::Data(b) = m { b.len() } else { 0 })
                    .sum();
                assert!(queued <= STREAM_RECV_WINDOW as usize, "{queued} bytes");
            }
            let mut rest = Vec::new();
            for s in &streams {
                rest.push(b1043_read(s, &got).await);
            }
            b790_wait_dead(&mux).await;
            let (off, sent, returned) = srv.join().unwrap();
            assert_eq!(
                off, TOTAL,
                "the response stopped beside {stopped} unread streams: \
                 {returned} of {sent} bytes were returned to the connection window"
            );
            assert_eq!(read.0, TOTAL);
            assert!(read.1.is_none(), "{:?}", read.1);
            for (len, end) in rest {
                assert_eq!(len, STREAM_RECV_WINDOW as usize);
                assert!(end.is_none(), "{end:?}");
            }
            // 受けた分は 1 回ずつ返る（返していないのは、まとめる途中の分だけ）
            assert!(returned <= sent, "{returned} of {sent} bytes were returned");
            assert!(
                sent - returned < CONN_RECV_WINDOW as usize / 2,
                "{returned} of {sent} bytes were returned"
            );
        });
    }

    /// B-1043: 読まないストリームの溜まりが接続のウィンドウの半分を超えても、ほかのストリームは止まらない（9 本 = 2.25 MiB。受け手の
    /// チャネルに入る 8 個も溜まりに見えるように、小さい DATA で送る）
    #[test]
    fn b1043_nine_unread_streams_do_not_stop_another_stream() {
        b1043_read_beside_stopped_streams(9, 1024);
    }

    /// B-1043: 同じく、最大の大きさの DATA で送ったとき（チャネルに入った分〈1 本 112 KiB〉は渡したと数えるので、以前の数え方では
    /// 15 本から止まった）
    #[test]
    fn b1043_fifteen_unread_streams_of_full_frames_do_not_stop_another_stream() {
        b1043_read_beside_stopped_streams(15, 16_384);
    }

    /// B-1043: 読まないストリームの溜まりが接続のウィンドウの全部と同じ量になっても（16 本 = 4 MiB）、ほかのストリームは止まらない
    #[test]
    fn b1043_unread_streams_worth_the_connection_window_do_not_stop_another_stream() {
        b1043_read_beside_stopped_streams((CONN_RECV_WINDOW / STREAM_RECV_WINDOW) as usize, 16_384);
    }

    /// ソケットとアクターを通さずに、受信の処理を 1 周ずつ回す（B-1043 の数えの試験）。送った DATA の中身の合計と、
    /// WINDOW_UPDATE(0) で返された合計を持つ
    struct B1043Lap {
        mux: H2Mux,
        rs: RecvState,
        ids: Vec<u32>,
        enc: FrameEncoder,
        head: Vec<u8>,
        sent: usize,
        returned: usize,
    }

    impl B1043Lap {
        fn new() -> Self {
            let mux = H2Mux {
                sh: Shared::new(false),
            };
            mux.sh.inner.borrow_mut().out.clear();
            let head = HpackEncoder::new(4096)
                .encode(&[(b":status", b"200", false)])
                .unwrap()
                .to_vec();
            Self {
                mux,
                rs: RecvState::new(),
                ids: Vec::new(),
                enc: FrameEncoder::new(defaults::MAX_FRAME_SIZE),
                head,
                sent: 0,
                returned: 0,
            }
        }

        /// ストリームを開いて、応答の見出しまで届いた形にする
        fn open(&mut self, writable: bool) -> (u32, UpStream) {
            let id = self.mux.sh.inner.borrow().next_id;
            let s = b790_open(&self.mux);
            let mut out = Vec::new();
            self.enc
                .encode_headers_into(&mut out, id, &self.head, false, true, None);
            self.lap(&out, writable);
            (id, s)
        }

        /// 届いた `bytes` を処理して駆動する。戻りは、積まれたフレーム
        fn lap(&mut self, bytes: &[u8], writable: bool) -> Vec<Frame> {
            self.rs.push(bytes);
            let mut out = {
                let mut g = self.mux.sh.inner.borrow_mut();
                assert!(handle_frames(&mut g, &mut self.rs).is_ok());
                pump_streams(&mut g, &mut self.ids);
                credit_connection(&mut g, writable);
                std::mem::take(&mut g.out)
            };
            let dec = FrameDecoder::new(1 << 20);
            let mut seen = Vec::new();
            while !out.is_empty() {
                let h = dec.decode_header(&out).unwrap();
                let end = FrameHeader::SIZE + h.length as usize;
                let f = dec.decode(&h, &out[FrameHeader::SIZE..end]).unwrap();
                if let Frame::WindowUpdate {
                    stream_id: 0,
                    increment,
                } = f
                {
                    self.returned += increment as usize;
                }
                seen.push(f);
                out.drain(..end);
            }
            seen
        }

        /// `id` へ `len` バイトの DATA を、16 KiB ずつ、1 フレームを 1 周で届ける。どの周でも、受けた量 = 返した量 + 返していない量
        fn data(&mut self, id: u32, mut len: usize, writable: bool) -> Vec<Frame> {
            let mut seen = Vec::new();
            while len > 0 {
                let n = len.min(16_384);
                len -= n;
                let mut out = Vec::new();
                self.enc
                    .encode_data_into(&mut out, id, &[b'x'; 16_384][..n], false);
                self.sent += n;
                seen.extend(self.lap(&out, writable));
                self.check();
            }
            seen
        }

        /// 受けた分は、宛て先によらず 1 回だけ数えてある
        fn check(&self) {
            let unacked = self.mux.sh.inner.borrow().conn_recv_unacked as usize;
            assert_eq!(self.returned + unacked, self.sent);
        }
    }

    /// チャネルに在る分を全部受け取る
    fn b1043_take(s: &UpStream) -> usize {
        let mut n = 0;
        while let TryRecv::Item(m) = s.resp_rx.0.try_recv() {
            if let UpResp::Data(b) = m {
                n += b.len();
            }
        }
        n
    }

    /// B-1043: 接続のクレジットは、受けた DATA の 1 バイトにつき 1 回だけ数える。溜まり・溜まりを後から読む・受け手が去る・取り消した
    /// 後に届く・詰め物・END_STREAM の後・上流のリセットの後・ストリームのウィンドウの超過の、どれでも
    #[test]
    fn b1043_every_received_byte_is_credited_once() {
        const FULL: usize = STREAM_RECV_WINDOW as usize;
        let mut l = B1043Lap::new();
        let mut kept = Vec::new();

        // 溜まり（受け手は読まない）と、後から読む
        let (id, s) = l.open(true);
        assert!(b790_resets(&l.data(id, FULL, true)).is_empty());
        let mut read = 0;
        while read < FULL {
            let n = b1043_take(&s);
            assert!(n > 0, "{read} bytes");
            read += n;
            l.lap(&[], true);
            l.check();
        }
        kept.push(s);

        // 受け手が溜まりを残して去る → 取り消し。行き違いの DATA は、表に無いストリーム宛てになる
        let (id, s) = l.open(true);
        l.data(id, FULL, true);
        drop(s);
        assert_eq!(b790_resets(&l.lap(&[], true)), [(id, ERR_CANCEL)]);
        l.check();
        l.data(id, FULL, true);

        // 詰め物（長さの 1 バイトを含む）
        let (id, s) = l.open(true);
        let mut out = Vec::new();
        b790_padded(&mut out, id, b"z", 254);
        b790_padded(&mut out, id, &[], 255);
        b790_padded(&mut out, id + 100, b"z", 9);
        l.sent += 256 + 256 + 11;
        assert!(b790_resets(&l.lap(&out, true)).is_empty());
        l.check();
        kept.push(s);

        // END_STREAM の後（溜まりがあるので表に残っている）。断るのは 1 回だけ
        let (id, s) = l.open(true);
        l.data(id, FULL / 2 + 16_384, true);
        let mut out = Vec::new();
        l.enc.encode_data_into(&mut out, id, &[], true);
        l.lap(&out, true);
        assert_eq!(
            b790_resets(&l.data(id, FULL, true)),
            [(id, ERR_STREAM_CLOSED)],
            "data after END_STREAM"
        );
        kept.push(s);

        // 上流がリセットした後
        let (id, s) = l.open(true);
        l.data(id, FULL, true);
        l.lap(&l.enc.encode_rst_stream(id, ERR_CANCEL), true);
        assert!(b790_resets(&l.data(id, FULL, true)).is_empty());
        kept.push(s);

        // ストリームのウィンドウの超過（中身は捨てる）
        let (id, s) = l.open(true);
        assert_eq!(
            b790_resets(&l.data(id, FULL + 1, true)),
            [(id, ERR_FLOW_CONTROL)]
        );
        l.data(id, FULL, true);
        kept.push(s);

        assert!(l.returned > 0, "nothing was returned");
        // 残りの溜まりを読み切っても・全部が去っても、もう数えない
        for s in &kept {
            while b1043_take(s) > 0 {
                l.lap(&[], true);
                l.check();
            }
        }
        drop(kept);
        l.lap(&[], true);
        l.check();
        assert!(l.mux.sh.inner.borrow().streams.is_empty());
    }

    /// B-1043: 書き込みが止まっている間に接続のウィンドウをちょうど使い切った上流は、断られない。その間は返さず、止まりが解けたら、
    /// 受けた分を 1 回で全部返す
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b1043_a_full_window_during_a_stalled_write_is_returned_after_it() {
        const STREAMS: usize = (CONN_RECV_WINDOW / STREAM_RECV_WINDOW) as usize;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b833_peer(server);
            go_rx.recv().unwrap();
            let mut out = Vec::new();
            for id in (0..STREAMS as u32).map(|i| 2 * i + 1) {
                b790_head(&mut p, &mut out, id);
                for _ in 0..B790_FULL {
                    p.enc.encode_data_into(&mut out, id, &[b'x'; 16_384], false);
                }
            }
            p.s.write_all(&out).unwrap();
            // 試験が終わるまで接続を開けておく
            let _ = go_rx.recv();
        });
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let streams: Vec<UpStream> = (0..STREAMS).map(|_| b790_open(&mux)).collect();
            let up = b833_stall(&mux, &ctl).await;
            go_tx.send(()).unwrap();
            b1043_wait_unacked(&mux, CONN_RECV_WINDOW).await;
            b833_assert_stalled(&ctl);
            assert!(!mux.sh.inner.borrow().closing, "a full window is allowed");
            ctl.grant(usize::MAX);
            b1043_wait_unacked(&mux, 0).await;
            let t = Instant::now();
            // 始めの 1 つは、既定の 65,535 から広げる分
            let grown = CONN_RECV_WINDOW - defaults::CONNECTION_WINDOW_SIZE;
            while ctl.b1043_conn_updates() != [grown, CONN_RECV_WINDOW] {
                assert!(
                    t.elapsed() < B790_LIMIT,
                    "WINDOW_UPDATE(0): {:?}",
                    ctl.b1043_conn_updates()
                );
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            assert!(!mux.is_dead());
            drop((go_tx, streams, up));
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// 接続の、返していない受信の量が `n` になるのを待つ
    async fn b1043_wait_unacked(mux: &H2Mux, n: u32) {
        let t = Instant::now();
        loop {
            let unacked = mux.sh.inner.borrow().conn_recv_unacked;
            if unacked == n {
                return;
            }
            assert!(t.elapsed() < B790_LIMIT, "{unacked} bytes, expected {n}");
            crate::runtime::time::sleep(Duration::from_millis(2)).await;
        }
    }

    impl B832Ctl {
        /// 書かれた WINDOW_UPDATE(0) の量（書かれた順）
        fn b1043_conn_updates(&self) -> Vec<u32> {
            let written = self.written.borrow();
            let mut rest = &written[defaults::CONNECTION_PREFACE.len()..];
            let mut updates = Vec::new();
            while let Some((h, body)) = rest.split_first_chunk::<{ FrameHeader::SIZE }>() {
                let len = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
                let id = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
                if let (true, 0, Some(n)) = (
                    h[3] == FrameType::WindowUpdate as u8,
                    id,
                    body.first_chunk::<4>(),
                ) {
                    updates.push(u32::from_be_bytes(*n));
                }
                rest = body.get(len..).unwrap_or_default();
            }
            updates
        }
    }

    /// B-793 の試験の接続の、書き込みの振る舞い
    #[derive(Clone, Copy, PartialEq)]
    enum B793Write {
        Pass,
        /// `BrokenPipe` で失敗する
        Broken,
        /// 終わらない（読まない上流で送信バッファが一杯）
        Stuck,
    }

    struct B793Ctl {
        mode: Cell<B793Write>,
        /// 失敗した・止まった書き込みの数
        refused: Cell<usize>,
        /// 最初に書き込みが止まった所で 1 回呼ぶ（書き込みの途中に開かれるストリームを、時間に頼らずに作る）
        on_stuck: RefCell<Option<Box<dyn FnOnce()>>>,
    }

    /// 読み取りは本物のソケット、書き込みは [`B793Ctl`] のとおりの接続
    struct B793Io {
        inner: TcpStream,
        ctl: Rc<B793Ctl>,
    }

    impl AsRawFd for B793Io {
        fn as_raw_fd(&self) -> crate::runtime::handle::RawFd {
            self.inner.as_raw_fd()
        }
    }

    impl BufferedReadState for B793Io {
        fn has_buffered_read_data(&self) -> bool {
            false
        }
    }

    impl AsyncReadRent for B793Io {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            AsyncReadRent::read(&mut self.inner, buf).await
        }
    }

    enum B793Op {
        Pass(MuxWrite),
        Broken(Vec<u8>),
        Stuck,
    }

    impl MuxIo for B793Io {
        type Write = B793Op;

        fn begin_write(&mut self, buf: Vec<u8>, at: usize) -> B793Op {
            let mode = self.ctl.mode.get();
            if mode == B793Write::Pass {
                return B793Op::Pass(self.inner.begin_write(buf, at));
            }
            self.ctl.refused.set(self.ctl.refused.get() + 1);
            if mode == B793Write::Broken {
                return B793Op::Broken(buf);
            }
            let hook = self.ctl.on_stuck.borrow_mut().take();
            if let Some(hook) = hook {
                hook();
            }
            B793Op::Stuck
        }

        fn poll_write(
            &mut self,
            write: &mut B793Op,
            cx: &mut Context<'_>,
        ) -> Poll<BufResult<usize, Vec<u8>>> {
            match write {
                B793Op::Pass(write) => self.inner.poll_write(write, cx),
                B793Op::Broken(buf) => Poll::Ready((
                    Err(std::io::ErrorKind::BrokenPipe.into()),
                    std::mem::take(buf),
                )),
                B793Op::Stuck => Poll::Pending,
            }
        }

        fn try_read(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
            self.inner.try_read(buf)
        }
    }

    fn b793_start(client: TcpStream) -> (H2Mux, Rc<B793Ctl>) {
        let ctl = Rc::new(B793Ctl {
            mode: Cell::new(B793Write::Pass),
            refused: Cell::new(0),
            on_stuck: RefCell::new(None),
        });
        let io = B793Io {
            inner: client,
            ctl: ctl.clone(),
        };
        (H2Mux::start(io, false, Duration::from_secs(600)), ctl)
    }

    /// 書き込みの期限（止まりの見張り）と、書けなくなった後に読み続ける期限を、このスレッドだけ変える
    fn b793_limits(stall: Duration, drain: Duration) {
        LIMITS.with(|l| l.set((stall, drain)));
    }

    /// veil が閉じるまで読む（読み取りの期限の前に閉じなければ落ちる）
    fn b793_until_closed(p: &mut Peer) {
        let mut buf = [0u8; 4096];
        loop {
            match p.s.read(&mut buf) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return,
                Err(e) => panic!("the connection stays open: {e}"),
            }
        }
    }

    /// 書き込みが失敗する・止まるまで待つ
    async fn b793_wait_refused(ctl: &B793Ctl) {
        let t = Instant::now();
        while ctl.refused.get() == 0 {
            assert!(t.elapsed() < 2 * B790_LIMIT, "no write");
            crate::runtime::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// 共有の状態を持つのがこのハンドルだけになる（= アクターのタスクが終わる）まで待つ
    async fn b793_wait_actor_gone(mux: &H2Mux) {
        let t = Instant::now();
        while Rc::strong_count(&mux.sh) > 1 {
            assert!(t.elapsed() < 2 * B790_LIMIT, "the actor does not end");
            crate::runtime::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// WINDOW_UPDATE を返す量（128 KiB）を超え、ストリームのウィンドウ（256 KiB）に収まる応答の本文
    fn b793_body(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i / 1000) as u8).collect()
    }

    /// `body` の応答（見出しと、END_STREAM で終わる DATA）
    fn b793_response(
        p: &mut Peer<impl Read + Write>,
        id: u32,
        status: &[u8],
        body: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let block = p.henc.encode(&[(b":status", status, false)]).unwrap();
        p.enc
            .encode_headers_into(&mut out, id, &block, false, true, None);
        let last = body.chunks(16_384).count();
        for (i, chunk) in body.chunks(16_384).enumerate() {
            p.enc.encode_data_into(&mut out, id, chunk, i + 1 == last);
        }
        out
    }

    /// B-793: 上流が応答を END_STREAM まで送って閉じたとき、veil の書き込み（WINDOW_UPDATE・SETTINGS の ACK）が失敗しても、
    /// 届いている応答は全部渡り、正常に終わる（以前は書き込みの失敗ですぐ終わり、残りを読まずに `Reset` を渡した）
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b793_response_is_delivered_after_a_write_failure() {
        const LEN: usize = 200 * 1024;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let (id, _, _) = p.read_headers();
            got_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            // 先頭の PING の返事は必ず書く（WINDOW_UPDATE は、受け手が遅れると応答の終わりより後になり、書かないことがある）
            let mut out = p.enc.encode_ping(b"b793ping", false);
            out.extend(b793_response(&mut p, id, b"200", &b793_body(LEN)));
            // 途中で veil が閉じても、落ちるのは受け手の側の確かめ
            let _ = p.s.write_all(&out);
        });
        run(async move {
            let (mux, ctl) = b793_start(client);
            let s = b790_open(&mux);
            b790_wait(&got_rx).await;
            ctl.mode.set(B793Write::Broken);
            go_tx.send(()).unwrap();
            let (body, end) = b790_read(&s).await;
            assert!(ctl.refused.get() > 0, "no write failed");
            assert!(end.is_none(), "{} bytes, then {end:?}", body.len());
            assert!(body == b793_body(LEN), "the body differs");
            b793_wait_actor_gone(&mux).await;
            assert!(mux.is_dead());
        });
        srv.join().unwrap();
    }

    /// B-793: 要求の本文を送っている途中で書けなくなっても、上流が返した応答（413 など）は渡る。本文の送り手は待たせず、
    /// 応答を渡し終えたら、上流が閉じるのを待たずに接続を閉じる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b793_early_response_is_delivered_after_the_upload_fails() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let (id, end, _) = p.read_headers();
            assert!(!end);
            got_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            let out = b793_response(&mut p, id, b"413", b"too large");
            let _ = p.s.write_all(&out);
            b793_until_closed(&mut p);
        });
        run(async move {
            // 期限では終わらない長さ（閉じるのは、ストリームが 0 になったから）
            b793_limits(Duration::from_secs(600), Duration::from_secs(600));
            let (mux, ctl) = b793_start(client);
            let s = mux
                .open(b"POST", b"/up", b"up", std::iter::empty(), false)
                .unwrap();
            b790_wait(&got_rx).await;
            ctl.mode.set(B793Write::Broken);
            let upload = async {
                let tx = s.req_tx.as_ref().unwrap();
                while tx.send(Bytes::from_static(&[7; 1000])).await.is_ok() {}
            };
            assert!(
                crate::runtime::time::timeout(B790_LIMIT, upload)
                    .await
                    .is_ok(),
                "the request body sender is kept waiting"
            );
            assert!(mux.is_dead() && !mux.has_capacity());
            go_tx.send(()).unwrap();
            let r = collect_response(&s, false, B790_LIMIT).await.unwrap();
            assert_eq!((r.status, &r.body[..]), (413, &b"too large"[..]));
            b793_wait_actor_gone(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-793: 書けなくなった接続で、上流が応答を返さず閉じもしなければ、期限で切る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b793_silent_upstream_is_cut_after_a_write_failure() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            p.read_headers();
            got_tx.send(()).unwrap();
            b793_until_closed(&mut p);
        });
        run(async move {
            b793_limits(Duration::from_secs(600), Duration::from_millis(50));
            let (mux, ctl) = b793_start(client);
            let s = mux
                .open(b"POST", b"/up", b"up", std::iter::empty(), false)
                .unwrap();
            b790_wait(&got_rx).await;
            ctl.mode.set(B793Write::Broken);
            let _ = s
                .req_tx
                .as_ref()
                .unwrap()
                .send(Bytes::from_static(b"x"))
                .await;
            let (_, end) = b790_read(&s).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
            b793_wait_actor_gone(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-793: 上流が読むのをやめて書き込みが終わらなくても、期限の後に、届いている応答は渡る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b793_response_is_delivered_when_the_upstream_stops_reading() {
        const LEN: usize = 200 * 1024;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            let (id, _, _) = p.read_headers();
            p.read_headers();
            got_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            let out = b793_response(&mut p, id, b"200", &b793_body(LEN));
            let _ = p.s.write_all(&out);
            b793_until_closed(&mut p);
        });
        run(async move {
            b793_limits(Duration::from_millis(50), Duration::from_secs(600));
            let (mux, ctl) = b793_start(client);
            let s = b790_open(&mux);
            let up = mux
                .open(b"POST", b"/up", b"up", std::iter::empty(), false)
                .unwrap();
            b790_wait(&got_rx).await;
            ctl.mode.set(B793Write::Stuck);
            let tx = up.req_tx.as_ref().unwrap();
            assert!(tx.send(Bytes::from_static(&[7; 1000])).await.is_ok());
            b793_wait_refused(&ctl).await;
            go_tx.send(()).unwrap();
            let (body, end) = b790_read(&s).await;
            assert!(end.is_none(), "{} bytes, then {end:?}", body.len());
            assert!(body == b793_body(LEN), "the body differs");
            // 残りのストリームが無くなれば、期限を待たずに閉じる
            drop(up);
            b793_wait_actor_gone(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-793: PING を送り続けて自分は読まない上流（同時数は大きく知らせる）。返事の書き込みが止まっている間に開かれた
    /// ストリームは溜まるが、期限の後は新しい要求を受けず、溜まったものは片付く。送っていない要求は、別の接続でやり直せる
    /// 誤りで終わる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b793_streams_opened_during_a_stalled_write_are_released() {
        const OPENED: usize = 1000;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::new(server, &[(0x3, 1_000_000)]);
            p.s.set_read_timeout(Some(B790_LIMIT)).unwrap();
            p.read_headers();
            // PING の返事 = SETTINGS（同時数）も処理済み
            b790_exchange(&mut p, Vec::new());
            got_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            let ping = p.enc.encode_ping(b"b793ping", false).repeat(100);
            let _ = p.s.write_all(&ping);
            b793_until_closed(&mut p);
        });
        run(async move {
            b793_limits(Duration::from_millis(50), Duration::from_millis(50));
            let (mux, ctl) = b793_start(client);
            let sent = b790_open(&mux);
            b790_wait(&got_rx).await;
            let last = Rc::new(RefCell::new(None));
            let (m, l) = (mux.clone(), last.clone());
            *ctl.on_stuck.borrow_mut() = Some(Box::new(move || {
                // 受け手がすぐ去るものと、待つもの 1 つ
                for _ in 0..OPENED {
                    drop(b790_open(&m));
                }
                *l.borrow_mut() = Some(b790_open(&m));
                assert!(m.sh.inner.borrow().streams.len() > OPENED);
            }));
            ctl.mode.set(B793Write::Stuck);
            go_tx.send(()).unwrap();
            b793_wait_refused(&ctl).await;
            let unsent = last.borrow_mut().take().unwrap();
            let (_, end) = b790_read(&unsent).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: true })),
                "a request that was never sent ended with {end:?}"
            );
            assert!(mux.is_dead() && !mux.has_capacity());
            assert!(mux
                .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                .is_none());
            // 送った要求は、上流が処理したかもしれない
            let (_, end) = b790_read(&sent).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
            b793_wait_actor_gone(&mux).await;
            let g = mux.sh.inner.borrow();
            assert!(g.streams.is_empty());
            assert_eq!(g.out.capacity(), 0, "the send queue is kept");
        });
        srv.join().unwrap();
    }

    /// B-793: 書き込みの間に、送り済みの要求（古いストリーム）のフレームが送信キューの先頭に積まれていても、その要求は「やり直せる
    /// 誤り」にならない（二重に送らない）。後から開いた要求だけがなる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b793_only_streams_with_unsent_headers_are_retryable() {
        let fenc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
        let old = move |id: u32| {
            let mut out = Vec::new();
            fenc.encode_data_into(&mut out, id, b"abc", false);
            out.extend_from_slice(&fenc.encode_window_update(id, 1));
            out.extend_from_slice(&fenc.encode_rst_stream(id, ERR_CANCEL));
            out
        };
        assert_eq!(first_unsent(&[]), u32::MAX);
        assert_eq!(first_unsent(&old(1)), u32::MAX);
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let srv = std::thread::spawn(move || {
            let mut p = b790_peer(server);
            p.read_headers();
            got_tx.send(()).unwrap();
            b793_until_closed(&mut p);
        });
        run(async move {
            b793_limits(Duration::from_millis(50), Duration::from_millis(50));
            let (mux, ctl) = b793_start(client);
            let sent = mux
                .open(b"POST", b"/up", b"up", std::iter::empty(), false)
                .unwrap();
            b790_wait(&got_rx).await;
            let opened = Rc::new(RefCell::new(Vec::new()));
            let (m, o) = (mux.clone(), opened.clone());
            *ctl.on_stuck.borrow_mut() = Some(Box::new(move || {
                // `sent` はストリーム 1
                m.sh.inner.borrow_mut().out.extend_from_slice(&old(1));
                o.borrow_mut().extend([b790_open(&m), b790_open(&m)]);
                assert_eq!(first_unsent(&m.sh.inner.borrow().out), 3);
            }));
            ctl.mode.set(B793Write::Stuck);
            let tx = sent.req_tx.as_ref().unwrap();
            assert!(tx.send(Bytes::from_static(b"x")).await.is_ok());
            b793_wait_refused(&ctl).await;
            let (_, end) = b790_read(&sent).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "a request that was sent ended with {end:?}"
            );
            let opened = opened.take();
            assert_eq!(opened.len(), 2);
            for s in &opened {
                let (_, end) = b790_read(s).await;
                assert!(
                    matches!(end, Some(UpResp::Reset { retryable: true })),
                    "a request that was never sent ended with {end:?}"
                );
            }
            b793_wait_actor_gone(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-793: 書き込みが進んでいれば、見張りが何度満了しても（書き込みを待っていない間でも）止まったとみなさない。進まないまま
    /// 満了したときだけ諦める
    #[test]
    fn b793_progress_rearms_the_stall_watch() {
        /// 1 回に 1 バイトずつ、1 度待ってから書く。`stuck` を立てると終わらない
        struct OneByte {
            inner: TcpStream,
            stuck: bool,
        }
        impl AsRawFd for OneByte {
            fn as_raw_fd(&self) -> crate::runtime::handle::RawFd {
                self.inner.as_raw_fd()
            }
        }
        impl BufferedReadState for OneByte {
            fn has_buffered_read_data(&self) -> bool {
                false
            }
        }
        impl AsyncReadRent for OneByte {
            async fn read<T: crate::runtime::buf::IoBufMut>(
                &mut self,
                buf: T,
            ) -> BufResult<usize, T> {
                AsyncReadRent::read(&mut self.inner, buf).await
            }
        }
        impl MuxIo for OneByte {
            /// 待ったか
            type Write = (bool, Vec<u8>);

            fn begin_write(&mut self, buf: Vec<u8>, _: usize) -> Self::Write {
                (false, buf)
            }

            fn poll_write(
                &mut self,
                (waited, buf): &mut Self::Write,
                cx: &mut Context<'_>,
            ) -> Poll<BufResult<usize, Vec<u8>>> {
                if self.stuck {
                    return Poll::Pending;
                }
                if !std::mem::replace(waited, true) {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready((Ok(1), std::mem::take(buf)))
            }

            fn try_read(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
                self.inner.try_read(buf)
            }
        }
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, _server) = pair();
        run(async {
            // 実際には満了しない長さ。満了は印を直接立てて作る
            b793_limits(Duration::from_secs(600), Duration::from_secs(600));
            let sh = Shared::new(false);
            let (mut rs, mut scratch, mut ids) = (RecvState::new(), Vec::new(), Vec::new());
            let mut beside = Beside {
                sh: &sh,
                rs: &mut rs,
                scratch: &mut scratch,
                ids: &mut ids,
            };
            let mut io = OneByte {
                inner: client,
                stuck: false,
            };
            let mut watch = WriteWatch::new(io.as_raw_fd()).await;
            let fire = |w: &WriteWatch| {
                assert!(w.sleep.is_some(), "the watch is not armed");
                w.alarm.raise(LOOK_TIMER);
            };
            for _ in 0..3 {
                let wrote = watch.write_all(&mut io, &mut beside, b"abc".to_vec()).await;
                assert_eq!(wrote.ok().as_deref(), Some(&b"abc"[..]));
                fire(&watch);
            }
            assert_eq!(watch.done, 9);
            // 満了していて、張ってから進んでいる → 張り直すだけ
            io.stuck = true;
            let write = watch.write_all(&mut io, &mut beside, b"abc".to_vec());
            {
                let mut write = std::pin::pin!(write);
                poll_fn(|cx| {
                    assert!(write.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            assert_eq!(watch.mark, 9);
            // 可読などの印では、見張りに触らない
            watch.alarm.raise(LOOK_READABLE | LOOK_HELD | LOOK_DROPPED);
            {
                let write = watch.write_all(&mut io, &mut beside, b"abc".to_vec());
                let mut write = std::pin::pin!(write);
                poll_fn(|cx| {
                    assert!(write.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            assert!(watch.sleep.is_some());
            // 張り直してから進まないまま満了した → 諦める
            fire(&watch);
            let write = watch.write_all(&mut io, &mut beside, b"abc".to_vec());
            let mut write = std::pin::pin!(write);
            poll_fn(|cx| {
                assert!(matches!(
                    write.as_mut().poll(cx),
                    Poll::Ready(Err(WriteEnd::Unwritable))
                ));
                Poll::Ready(())
            })
            .await;
        });
    }

    /// B-832 の試験の接続の、書き込みの側。書いたものは `written` に溜め、ソケットへは出さない（バッファの大きさに依らない）
    struct B832Ctl {
        /// 書いてよい残りのバイト数。0 の間、書き込みは待つ
        budget: Cell<usize>,
        /// 待っている書き込み
        parked: RefCell<Option<Waker>>,
        written: RefCell<Vec<u8>>,
    }

    impl B832Ctl {
        fn grant(&self, n: usize) {
            self.budget.set(n);
            if let Some(w) = self.parked.borrow_mut().take() {
                w.wake();
            }
        }

        /// 書き込みが、許した分を書き終えて待つまで進める
        async fn wait_parked(&self) {
            let t = Instant::now();
            while self.parked.borrow().is_none() {
                assert!(t.elapsed() < 2 * B790_LIMIT, "no write is waiting");
                crate::runtime::yield_now().await;
            }
        }

        /// 書かれた HEADERS のストリーム ID（書かれた順）
        fn header_ids(&self) -> Vec<u32> {
            let written = self.written.borrow();
            let mut rest = &written[defaults::CONNECTION_PREFACE.len()..];
            let mut ids = Vec::new();
            while let Some((h, body)) = rest.split_first_chunk::<{ FrameHeader::SIZE }>() {
                if h[3] == FrameType::Headers as u8 {
                    ids.push(u32::from_be_bytes([h[5], h[6], h[7], h[8]]));
                }
                let len = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
                rest = body.get(len..).unwrap_or_default();
            }
            ids
        }
    }

    /// 読み取りは本物のソケット、書き込みは [`B832Ctl`] が許した分だけ進む接続
    struct B832Io {
        inner: TcpStream,
        ctl: Rc<B832Ctl>,
    }

    impl AsRawFd for B832Io {
        fn as_raw_fd(&self) -> crate::runtime::handle::RawFd {
            self.inner.as_raw_fd()
        }
    }

    impl BufferedReadState for B832Io {
        fn has_buffered_read_data(&self) -> bool {
            false
        }
    }

    impl AsyncReadRent for B832Io {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            AsyncReadRent::read(&mut self.inner, buf).await
        }
    }

    impl MuxIo for B832Io {
        type Write = (Vec<u8>, usize);

        fn begin_write(&mut self, buf: Vec<u8>, at: usize) -> Self::Write {
            (buf, at)
        }

        fn poll_write(
            &mut self,
            write: &mut Self::Write,
            cx: &mut Context<'_>,
        ) -> Poll<BufResult<usize, Vec<u8>>> {
            let ctl = &self.ctl;
            if ctl.budget.get() == 0 {
                *ctl.parked.borrow_mut() = Some(cx.waker().clone());
                return Poll::Pending;
            }
            let (buf, at) = std::mem::take(write);
            let n = (buf.len() - at).min(ctl.budget.get());
            ctl.budget.set(ctl.budget.get() - n);
            ctl.written.borrow_mut().extend_from_slice(&buf[at..at + n]);
            Poll::Ready((Ok(n), buf))
        }

        fn try_read(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
            self.inner.try_read(buf)
        }
    }

    /// B-832: 同時数を大きく知らせて 1 バイトずつ読む上流。書き込みが進み続けても、未送信の列は上限 + 1 要求分を超えない。
    /// 達した接続は、同時数の上限と同じにプールで飛ばされる（接続は生きたまま）。列が書き出されれば、また受ける
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b832_unsent_requests_are_bounded_while_writes_trickle() {
        const KEY: &str = "b832";
        const FILL: usize = 8 * 1024;
        // HEADERS 1 つの大きさの上限（`FILL` とほかのフィールド）
        const ONE: usize = FILL + 256;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, mut server) = pair();
        let (client2, server2) = pair();
        let settings =
            FrameEncoder::new(defaults::MAX_FRAME_SIZE).encode_settings(&[(0x3, 1_000_000)], false);
        server.write_all(&settings).unwrap();
        run(async move {
            // 期限には頼らない
            b793_limits(Duration::from_secs(600), Duration::from_secs(600));
            let ctl = Rc::new(B832Ctl {
                budget: Cell::new(usize::MAX),
                parked: RefCell::new(None),
                written: RefCell::new(Vec::new()),
            });
            let io = B832Io {
                inner: client,
                ctl: ctl.clone(),
            };
            let mux = H2Mux::start(io, false, Duration::from_secs(600));
            pool_insert(KEY, mux.clone());
            let t = Instant::now();
            while mux.sh.inner.borrow().peer_max_concurrent != 1_000_000 {
                assert!(t.elapsed() < 2 * B790_LIMIT, "SETTINGS are not applied");
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }

            // ハフマン符号で縮まず、動的テーブルにも入らない値（どの HEADERS も同じ大きさになる）
            let fill = [b'~'; FILL];
            let open = || {
                let headers = [(&b"x-fill"[..], &fill[..])];
                pool_open(KEY, b"GET", b"/x", b"up", headers.into_iter(), true)
            };
            ctl.budget.set(0);
            let mut streams = vec![open().unwrap()];
            ctl.wait_parked().await;
            let before = ctl.written.borrow().len();
            for _ in 0..2 * MAX_UNSENT / FILL {
                let Some(s) = open() else { break };
                streams.push(s);
                ctl.grant(1);
                ctl.wait_parked().await;
            }
            let trickled = ctl.written.borrow().len() - before;
            assert_eq!(trickled, streams.len() - 1, "a write did not progress");
            assert!(trickled < FILL, "the first write is over");
            let unsent = mux.sh.inner.borrow().out.len();
            assert!(
                (MAX_UNSENT..MAX_UNSENT + ONE).contains(&unsent),
                "{unsent} bytes are queued by {} requests",
                streams.len()
            );
            assert_eq!(mux.sh.inner.borrow().streams.len(), streams.len());

            // 小さい要求も受けない。接続は生きていて、プールは次の接続を使う
            assert!(mux
                .open(b"GET", b"/x", b"up", std::iter::empty(), true)
                .is_none());
            assert!(!mux.is_dead());
            let mux2 = H2Mux::start(client2, false, Duration::from_secs(600));
            pool_insert(KEY, mux2.clone());
            let other = open().unwrap();
            assert_eq!(mux2.sh.inner.borrow().streams.len(), 1);

            // 溜まった分が書き出されれば、また受ける
            ctl.grant(usize::MAX);
            let t = Instant::now();
            while !mux.has_capacity() {
                assert!(t.elapsed() < 2 * B790_LIMIT, "no capacity after the write");
                crate::runtime::yield_now().await;
            }
            streams.push(open().unwrap());
            assert_eq!(mux2.sh.inner.borrow().streams.len(), 1);
            let t = Instant::now();
            while ctl.header_ids().len() < streams.len() {
                assert!(t.elapsed() < 2 * B790_LIMIT, "a request is not written");
                crate::runtime::yield_now().await;
            }
            let expected: Vec<u32> = (0..streams.len() as u32).map(|i| 2 * i + 1).collect();
            assert_eq!(ctl.header_ids(), expected);

            drop((server, server2));
            b790_wait_dead(&mux).await;
            b790_wait_dead(&mux2).await;
            drop((streams, other));
        });
    }

    // B-833 の試験: 書き込みは [`B832Ctl`] で止める（ソケットへ書かないので、バッファの大きさに依らない）。書き込みの期限は切れない
    // 長さにするので、応答が渡るのは、書き込みを待つ間に読んだときだけ

    impl B832Ctl {
        /// 書かれたフレームの `(種類, フラグ, ストリーム ID, 長さ)`（書かれた順）
        fn b833_frames(&self) -> Vec<(u8, u8, u32, usize)> {
            let written = self.written.borrow();
            let mut rest = &written[defaults::CONNECTION_PREFACE.len()..];
            let mut frames = Vec::new();
            while let Some((h, body)) = rest.split_first_chunk::<{ FrameHeader::SIZE }>() {
                let len = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
                let id = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
                frames.push((h[3], h[4], id, len));
                rest = body.get(len..).unwrap_or_default();
            }
            frames
        }

        /// `id` の要求の本文が `len` バイトと END_STREAM まで書かれるのを待つ
        async fn b833_wait_body(&self, id: u32, len: usize) {
            let t = Instant::now();
            loop {
                let (mut sent, mut ended) = (0, false);
                for (kind, flags, stream, n) in self.b833_frames() {
                    if kind == FrameType::Data as u8 && stream == id {
                        sent += n;
                        ended |= flags & FrameFlags::END_STREAM != 0;
                    }
                }
                if ended {
                    assert_eq!(sent, len, "the request body");
                    return;
                }
                assert!(t.elapsed() < B790_LIMIT, "{sent} bytes of the body");
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }

    /// 偽の上流の、フレームを作って書くだけの側（veil の書いたものは [`B832Ctl`] に溜まるので、ソケットからは読まない）
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_peer(mut s: UnixStream) -> Peer {
        let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
        s.write_all(&enc.encode_settings(&[(0x3, 1000)], false))
            .unwrap();
        Peer {
            s,
            enc,
            dec: FrameDecoder::new(1 << 20),
            hdec: HpackDecoder::new(4096),
            henc: HpackEncoder::new(4096),
        }
    }

    /// 接続を始め、上流の SETTINGS の処理を待つ
    async fn b833_start(client: TcpStream) -> (H2Mux, Rc<B832Ctl>) {
        b793_limits(Duration::from_secs(600), Duration::from_secs(600));
        let ctl = Rc::new(B832Ctl {
            budget: Cell::new(usize::MAX),
            parked: RefCell::new(None),
            written: RefCell::new(Vec::new()),
        });
        let io = B832Io {
            inner: client,
            ctl: ctl.clone(),
        };
        // アイドルでは切れない長さ。接続の終わりは、偽の上流の切断で作る
        let mux = H2Mux::start(io, false, Duration::from_secs(600));
        let t = Instant::now();
        while mux.sh.inner.borrow().peer_max_concurrent != 1000 {
            assert!(t.elapsed() < B790_LIMIT, "SETTINGS are not applied");
            crate::runtime::time::sleep(Duration::from_millis(2)).await;
        }
        (mux, ctl)
    }

    /// 要求の本文（1000 バイト）の書き込みで、アクターを止める
    async fn b833_stall(mux: &H2Mux, ctl: &B832Ctl) -> UpStream {
        let up = mux
            .open(b"POST", b"/up", b"up", std::iter::empty(), false)
            .unwrap();
        let t = Instant::now();
        while ctl.header_ids().len() < mux.sh.inner.borrow().streams.len() {
            assert!(t.elapsed() < B790_LIMIT, "a request is not written");
            crate::runtime::yield_now().await;
        }
        ctl.budget.set(0);
        let tx = up.req_tx.as_ref().unwrap();
        assert!(tx.send(Bytes::from_static(&[7; 1000])).await.is_ok());
        ctl.wait_parked().await;
        up
    }

    /// 書き込みがまだ待っている（試験が許していない）
    fn b833_assert_stalled(ctl: &B832Ctl) {
        assert_eq!(ctl.budget.get(), 0);
        assert!(ctl.parked.borrow().is_some(), "the write is over");
    }

    /// B-833: 1 本の要求の本文の書き込みが止まっている間に届いた、別のストリームの完結した応答は、止まりが解ける前に渡る。解けたら、
    /// 本文は続きから欠けずに書かれる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_response_is_delivered_while_a_write_is_stalled() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let mut p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let a = b790_open(&mux);
            let mut up = b833_stall(&mux, &ctl).await;
            p.respond(1, b"200", b"early");
            let (body, end) = b790_read(&a).await;
            assert_eq!(body, b"early");
            assert!(end.is_none(), "{end:?}");
            b833_assert_stalled(&ctl);

            ctl.grant(usize::MAX);
            up.finish_request();
            ctl.b833_wait_body(3, 1000).await;
            p.respond(3, b"200", b"late");
            let (body, end) = b790_read(&up).await;
            assert_eq!(body, b"late");
            assert!(end.is_none(), "{end:?}");
            drop((a, up, p));
            b790_wait_dead(&mux).await;
        });
    }

    /// B-833: 応答を書き切るまで読まない上流へ、veil が要求の本文を書いている（両側が書いている）。veil が読むので上流は書き終え、
    /// 期限を待たずに両方が終わる。応答の合計（1.6 MB）は、ソケットのバッファのどの大きさよりも大きい
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_both_sides_writing_make_progress() {
        const STREAMS: u32 = 8;
        const LEN: usize = 200 * 1024;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let srv = std::thread::spawn(move || {
            let mut p = b833_peer(server);
            go_rx.recv().unwrap();
            for i in 0..STREAMS {
                let out = b793_response(&mut p, 2 * i + 1, b"200", &b793_body(LEN));
                p.s.write_all(&out).unwrap();
            }
            // ここから読む
            done_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            p.respond(2 * STREAMS + 1, b"200", b"uploaded");
        });
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let gets: Vec<UpStream> = (0..STREAMS).map(|_| b790_open(&mux)).collect();
            let mut up = b833_stall(&mux, &ctl).await;
            go_tx.send(()).unwrap();
            b790_wait(&done_rx).await;
            b833_assert_stalled(&ctl);
            ctl.grant(usize::MAX);
            for s in &gets {
                let (body, end) = b790_read(s).await;
                assert!(end.is_none(), "{} bytes, then {end:?}", body.len());
                assert!(body == b793_body(LEN), "the body differs");
            }
            up.finish_request();
            ctl.b833_wait_body(2 * STREAMS + 1, 1000).await;
            go_tx.send(()).unwrap();
            let (body, end) = b790_read(&up).await;
            assert_eq!(body, b"uploaded");
            assert!(end.is_none(), "{end:?}");
            drop((gets, up));
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-833: 書けない間も読むが、返事（PING の ACK）が上限まで溜まったら読むのを止める。PING を送り続けて読まない上流に、メモリを
    /// 使わせない。書けるようになれば、返事は全部出る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_replies_queued_while_stalled_are_bounded() {
        const PINGS: usize = 60_000;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b833_peer(server);
            go_rx.recv().unwrap();
            let pings = p.enc.encode_ping(b"b833ping", false).repeat(PINGS);
            p.s.write_all(&pings).unwrap();
            go_rx.recv().unwrap();
        });
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let up = b833_stall(&mux, &ctl).await;
            go_tx.send(()).unwrap();
            let queued = || mux.sh.inner.borrow().out.len();
            let t = Instant::now();
            while queued() < MAX_UNANSWERED {
                assert!(
                    t.elapsed() < B790_LIMIT,
                    "only {} bytes of replies: the connection is not read",
                    queued()
                );
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            // まだ読むなら、この間に増える（上限を超えてよいのは、最後の 1 回の読み取りの分だけ）
            crate::runtime::time::sleep(Duration::from_millis(200)).await;
            assert!(
                queued() <= MAX_UNANSWERED + READ_CHUNK + 1024,
                "{} bytes of replies are queued",
                queued()
            );
            b833_assert_stalled(&ctl);

            ctl.grant(usize::MAX);
            let t = Instant::now();
            let acks = || {
                let ping = |f: &&(u8, u8, u32, usize)| f.0 == FrameType::Ping as u8;
                ctl.b833_frames().iter().filter(ping).count()
            };
            while acks() < PINGS {
                assert!(t.elapsed() < B790_LIMIT, "{} replies", acks());
                crate::runtime::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!mux.is_dead());
            go_tx.send(()).unwrap();
            drop(up);
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-833: 書き込みが止まっている間に届いた GOAWAY に、止まりが解ける前に気づく: 処理されない要求はやり直せる誤りで終わり、
    /// 新しい要求は受けず、処理される要求の応答は渡る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_goaway_is_noticed_while_a_write_is_stalled() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let mut p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let (a, b) = (b790_open(&mux), b790_open(&mux));
            let up = b833_stall(&mux, &ctl).await;
            p.s.write_all(&p.enc.encode_goaway(1, ERR_NO_ERROR, &[]))
                .unwrap();
            let (_, end) = b790_read(&b).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: true })),
                "{end:?}"
            );
            assert!(!mux.has_capacity());
            p.respond(1, b"200", b"last");
            let (body, end) = b790_read(&a).await;
            assert_eq!(body, b"last");
            assert!(end.is_none(), "{end:?}");
            b833_assert_stalled(&ctl);
            ctl.grant(usize::MAX);
            drop((a, b, up, p));
            b790_wait_dead(&mux).await;
        });
    }

    /// B-833: 書き込みが止まっている間にストリームの受信ウィンドウを超えた上流に、止まりが解ける前に気づく: そのストリームだけが、
    /// ウィンドウの分の本文の後に誤りで終わり、後に続く別の応答は渡る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_window_overrun_is_noticed_while_a_write_is_stalled() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b833_peer(server);
            go_rx.recv().unwrap();
            let mut out = Vec::new();
            b790_head(&mut p, &mut out, 1);
            for _ in 0..B790_FULL {
                p.enc.encode_data_into(&mut out, 1, &[b'x'; 16_384], false);
            }
            p.enc.encode_data_into(&mut out, 1, b"y", false);
            p.s.write_all(&out).unwrap();
            p.respond(3, b"200", b"other");
            go_rx.recv().unwrap();
        });
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let (a, b) = (b790_open(&mux), b790_open(&mux));
            let up = b833_stall(&mux, &ctl).await;
            go_tx.send(()).unwrap();
            // `b` の応答は超過の後に届くので、渡れば超過も処理済み（`a` はそれまで読まない）
            let (body, end) = b790_read(&b).await;
            assert_eq!(body, b"other");
            assert!(end.is_none(), "{end:?}");
            let (body, end) = b790_read(&a).await;
            assert_eq!(body.len(), STREAM_RECV_WINDOW as usize);
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
            b833_assert_stalled(&ctl);
            ctl.grant(usize::MAX);
            go_tx.send(()).unwrap();
            drop((a, b, up));
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-833: 書き込みが止まっている間に受け手が去ったストリームは、止まりが解ける前に片付き、チャネルに残っていた要求の本文も
    /// 放される
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_abandoned_request_is_released_while_a_write_is_stalled() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let a = b790_open(&mux);
            let up = b833_stall(&mux, &ctl).await;
            let body = Bytes::from(vec![8u8; 1000]);
            let tx = up.req_tx.as_ref().unwrap();
            assert!(tx.send(body.clone()).await.is_ok());
            assert!(!body.is_unique());
            drop(up);
            let t = Instant::now();
            while mux.sh.inner.borrow().streams.len() > 1 {
                assert!(t.elapsed() < B790_LIMIT, "the abandoned stream is kept");
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            assert!(body.is_unique(), "the request body is kept");
            b833_assert_stalled(&ctl);
            ctl.grant(usize::MAX);
            drop((a, p));
            b790_wait_dead(&mux).await;
        });
    }

    /// B-833: 返事が上限まで溜まって読むのを止めた接続は、返事を書き終えれば、次に書き込みが止まったときにまた読む
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_a_stall_after_the_bound_was_reached_is_read_again() {
        const PINGS: usize = 10_000;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b833_peer(server);
            go_rx.recv().unwrap();
            let pings = p.enc.encode_ping(b"b833ping", false).repeat(PINGS);
            p.s.write_all(&pings).unwrap();
            go_rx.recv().unwrap();
            p.respond(1, b"200", b"again");
            go_rx.recv().unwrap();
        });
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let a = b790_open(&mux);
            let up = b833_stall(&mux, &ctl).await;
            go_tx.send(()).unwrap();
            let t = Instant::now();
            while mux.sh.inner.borrow().out.len() <= MAX_UNANSWERED {
                assert!(t.elapsed() < B790_LIMIT, "the connection is not read");
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            b833_assert_stalled(&ctl);
            ctl.grant(usize::MAX);
            let t = Instant::now();
            let acks = || {
                let ping = |f: &&(u8, u8, u32, usize)| f.0 == FrameType::Ping as u8;
                ctl.b833_frames().iter().filter(ping).count()
            };
            while acks() < PINGS {
                assert!(t.elapsed() < B790_LIMIT, "{} replies", acks());
                crate::runtime::time::sleep(Duration::from_millis(20)).await;
            }

            let up2 = b833_stall(&mux, &ctl).await;
            go_tx.send(()).unwrap();
            let (body, end) = b790_read(&a).await;
            assert_eq!(body, b"again");
            assert!(end.is_none(), "{end:?}");
            b833_assert_stalled(&ctl);
            ctl.grant(usize::MAX);
            go_tx.send(()).unwrap();
            drop((a, up, up2));
            b790_wait_dead(&mux).await;
        });
        srv.join().unwrap();
    }

    /// B-833: 書き込みが止まっている間に不正なフレーム（PUSH_PROMISE）が届いて接続が終わるとき、書きかけに入っていた要求は
    /// やり直せない誤りで、まだ 1 バイトも書いていない要求はやり直せる誤りで終わる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_connection_error_during_a_stall_keeps_unsent_requests_retryable() {
        const PUSH_PROMISE: [u8; 17] = [
            0, 0, 8, 5, 4, 0, 0, 0, 1, 0, 0, 0, 2, 0x82, 0x84, 0x86, 0x84,
        ];
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let mut p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            // 止めるのは、この要求の HEADERS の書き込み
            ctl.budget.set(0);
            let writing = b790_open(&mux);
            ctl.wait_parked().await;
            assert!(ctl.header_ids().is_empty());
            let unsent = [b790_open(&mux), b790_open(&mux)];
            p.s.write_all(&PUSH_PROMISE).unwrap();
            let (_, end) = b790_read(&writing).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
            for s in &unsent {
                let (_, end) = b790_read(s).await;
                assert!(
                    matches!(end, Some(UpResp::Reset { retryable: true })),
                    "{end:?}"
                );
            }
            assert_eq!(ctl.budget.get(), 0);
            b790_wait_dead(&mux).await;
        });
    }

    /// B-833: 書き込みが止まっている間に接続の受信ウィンドウを超えた上流に、止まりが解ける前に気づいて、接続を終える
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_connection_window_overrun_ends_a_stalled_connection() {
        const STREAMS: usize = (CONN_RECV_WINDOW / STREAM_RECV_WINDOW) as usize;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b833_peer(server);
            go_rx.recv().unwrap();
            let ids: Vec<u32> = (0..=STREAMS as u32).map(|i| 2 * i + 1).collect();
            let mut out = Vec::new();
            for &id in &ids {
                b790_head(&mut p, &mut out, id);
            }
            for &id in &ids[..STREAMS] {
                for _ in 0..B790_FULL {
                    p.enc.encode_data_into(&mut out, id, &[b'x'; 16_384], false);
                }
            }
            p.enc.encode_data_into(&mut out, ids[STREAMS], b"y", false);
            p.s.write_all(&out).unwrap();
            // 切られるまで開けておく
            b790_drain(&mut p);
        });
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let streams: Vec<UpStream> = (0..=STREAMS).map(|_| b790_open(&mux)).collect();
            let up = b833_stall(&mux, &ctl).await;
            go_tx.send(()).unwrap();
            b790_wait_dead(&mux).await;
            assert_eq!(ctl.budget.get(), 0);
            for s in streams.iter().chain([&up]) {
                let (_, end) = b790_read(s).await;
                assert!(
                    matches!(end, Some(UpResp::Reset { retryable: false })),
                    "{end:?}"
                );
            }
        });
        srv.join().unwrap();
    }

    impl B832Ctl {
        /// 書かれた最初の GOAWAY の誤りの番号
        fn b856_goaway_code(&self) -> Option<u32> {
            let written = self.written.borrow();
            let mut rest = &written[defaults::CONNECTION_PREFACE.len()..];
            while let Some((h, body)) = rest.split_first_chunk::<{ FrameHeader::SIZE }>() {
                let len = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
                if h[3] == FrameType::GoAway as u8 {
                    let code = body.get(4..8)?;
                    return Some(u32::from_be_bytes([code[0], code[1], code[2], code[3]]));
                }
                rest = body.get(len..).unwrap_or_default();
            }
            None
        }
    }

    /// B-856: 接続の受信ウィンドウの超過で積んだ GOAWAY を運ぶ書き込みは、待たされても、続きを読んだだけでは捨てない。
    /// 書けるようになれば GOAWAY が出て、接続が終わる
    ///
    /// B-1043: 書ける間は半分で返すので、書き込みを始める前の超過は、返していない量を直接増やして作る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b856_goaway_is_written_when_its_write_has_to_wait() {
        const STREAMS: usize = (CONN_RECV_WINDOW / STREAM_RECV_WINDOW) as usize;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = b833_peer(server);
            go_rx.recv().unwrap();
            let ids: Vec<u32> = (0..=STREAMS as u32).map(|i| 2 * i + 1).collect();
            let mut out = Vec::new();
            for &id in &ids {
                b790_head(&mut p, &mut out, id);
            }
            for &id in &ids[..STREAMS] {
                for _ in 0..B790_FULL {
                    p.enc.encode_data_into(&mut out, id, &[b'x'; 16_384], false);
                }
            }
            // 返事が書かれれば、ここまで処理されている
            out.extend_from_slice(&p.enc.encode_ping(b"b856full", false));
            p.s.write_all(&out).unwrap();
            go_rx.recv().unwrap();
            let ping = p.enc.encode_ping(b"b856last", false);
            for _ in 0..4 {
                // 直す前は接続が切れ得るので、失敗は見ない（試験の側で確かめる）
                let _ = p.s.write_all(&ping);
            }
            done_tx.send(()).unwrap();
            // 試験が終わるまで接続を開けておく
            let _ = go_rx.recv();
        });
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let streams: Vec<UpStream> = (0..=STREAMS).map(|_| b790_open(&mux)).collect();
            let t = Instant::now();
            while ctl.header_ids().len() < streams.len() {
                assert!(t.elapsed() < B790_LIMIT, "a request is not written");
                crate::runtime::yield_now().await;
            }
            go_tx.send(()).unwrap();
            let t = Instant::now();
            while !ctl
                .b833_frames()
                .iter()
                .any(|f| f.0 == FrameType::Ping as u8 && f.1 & FrameFlags::ACK != 0)
            {
                assert!(t.elapsed() < B790_LIMIT, "the data is not processed");
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            assert!(!mux.sh.inner.borrow().closing, "a full window is allowed");

            // 以後の書き込みは待つ。超過に気づいて積む GOAWAY の書き込みが、待たされる
            ctl.budget.set(0);
            mux.sh.inner.borrow_mut().conn_recv_unacked = CONN_RECV_WINDOW + 1;
            let t = Instant::now();
            while !(mux.sh.inner.borrow().closing && ctl.parked.borrow().is_some()) {
                assert!(t.elapsed() < B790_LIMIT, "the overrun is not noticed");
                mux.sh.wake.notify.notify();
                crate::runtime::yield_now().await;
                crate::runtime::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(ctl.b856_goaway_code(), None);

            // 書き込みが待つ間に続きが届く
            go_tx.send(()).unwrap();
            b790_wait(&done_rx).await;
            for _ in 0..5 {
                mux.sh.wake.notify.notify();
                crate::runtime::yield_now().await;
                crate::runtime::time::sleep(Duration::from_millis(4)).await;
            }
            assert!(!mux.sh.dead.get(), "the write of the GOAWAY was abandoned");
            b833_assert_stalled(&ctl);

            ctl.grant(usize::MAX);
            b790_wait_dead(&mux).await;
            assert_eq!(ctl.b856_goaway_code(), Some(ERR_FLOW_CONTROL));
            for s in &streams {
                let (_, end) = b790_read(s).await;
                assert!(
                    matches!(end, Some(UpResp::Reset { retryable: false })),
                    "{end:?}"
                );
            }
        });
        srv.join().unwrap();
    }

    /// B-856: 書き込みが止まっている間の超過に、接続を読まない駆動で気づいても、接続を終える（後ろに積まれた GOAWAY は書けない）
    ///
    /// B-1043: 超過は届いたフレームを処理した所で見るので、読まない駆動まで残る形は、返していない量を直接増やして作る
    #[test]
    fn b856_overrun_found_while_driving_ends_a_stalled_connection() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        // 上流は SETTINGS の後に何も送らない
        let _p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let (gone, kept) = (b790_open(&mux), b790_open(&mux));
            let up = b833_stall(&mux, &ctl).await;
            mux.sh.inner.borrow_mut().conn_recv_unacked = CONN_RECV_WINDOW + 1;
            // 受け手が去ると、読むものが無くても駆動する
            drop(gone);
            b790_wait_dead(&mux).await;
            assert_eq!(ctl.budget.get(), 0);
            for s in [&kept, &up] {
                let (_, end) = b790_read(s).await;
                assert!(
                    matches!(end, Some(UpResp::Reset { retryable: false })),
                    "{end:?}"
                );
            }
        });
    }

    /// B-833: 可読の待ちを張れなかった（SQE が取れない）ときは、可読とみなさず、張り直すためにアクターを起こす。ほかの誤りは、続く
    /// 読み取りに見せる
    #[test]
    fn b833_a_readable_wait_that_could_not_be_armed_is_retried() {
        struct Count(AtomicU8);
        impl Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, _server) = pair();
        run(async move {
            let mut watch = WriteWatch::new(client.as_raw_fd()).await;
            let woken = Arc::new(Count(AtomicU8::new(0)));
            watch.alarm = Arc::new(Alarm {
                look: AtomicU8::new(0),
                actor: Waker::from(woken.clone()),
            });
            assert!(!watch.settle_readable(Poll::Pending));
            assert_eq!(
                (watch.alarm.look(), woken.0.load(Ordering::Relaxed)),
                (0, 0)
            );
            let full = Err(std::io::ErrorKind::WouldBlock.into());
            assert!(!watch.settle_readable(Poll::Ready(full)));
            assert_eq!(watch.alarm.look(), LOOK_READABLE);
            assert_eq!(woken.0.load(Ordering::Relaxed), 1);
            let reset = Err(std::io::ErrorKind::ConnectionReset.into());
            assert!(watch.settle_readable(Poll::Ready(reset)));
            assert!(watch.settle_readable(Poll::Ready(Ok(()))));
            assert_eq!(woken.0.load(Ordering::Relaxed), 1);
            drop(watch);
        });
    }

    /// 小さい DATA `n` 個の応答（チャネルの容量より多ければ、受け手が読むまで保留が残る）
    fn b833_many_frames(p: &mut Peer, id: u32, n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        b790_head(p, &mut out, id);
        for i in 0..n {
            p.enc.encode_data_into(&mut out, id, &[i as u8], i + 1 == n);
        }
        out
    }

    /// B-833: チャネルが満杯で保留になった応答は、書き込みが止まったままでも、受け手が読めば渡る。保留が書き込みの前からあっても
    /// （`before`）、止まっている間にできても
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_backlog_case(before: bool) {
        const FRAMES: usize = 5 * RESP_CHAN_CAP;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let mut p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let a = b790_open(&mux);
            let out = b833_many_frames(&mut p, 1, FRAMES);
            let backlog = || {
                let g = mux.sh.inner.borrow();
                g.streams
                    .get(&1)
                    .is_some_and(|st| !st.resp_queue.is_empty())
            };
            let up = if before {
                p.s.write_all(&out).unwrap();
                let t = Instant::now();
                while !backlog() {
                    assert!(t.elapsed() < B790_LIMIT, "no backlog");
                    crate::runtime::time::sleep(Duration::from_millis(2)).await;
                }
                b833_stall(&mux, &ctl).await
            } else {
                let up = b833_stall(&mux, &ctl).await;
                p.s.write_all(&out).unwrap();
                let t = Instant::now();
                while !backlog() {
                    assert!(t.elapsed() < B790_LIMIT, "no backlog");
                    crate::runtime::time::sleep(Duration::from_millis(2)).await;
                }
                up
            };
            let (body, end) = b790_read(&a).await;
            assert!(end.is_none(), "{} bytes, then {end:?}", body.len());
            assert!(body.iter().enumerate().all(|(i, &b)| b == i as u8));
            assert_eq!(body.len(), FRAMES);
            b833_assert_stalled(&ctl);
            ctl.grant(usize::MAX);
            drop((a, up, p));
            b790_wait_dead(&mux).await;
        });
    }

    #[test]
    fn b833_backlog_from_before_the_stall_is_delivered() {
        b833_backlog_case(true);
    }

    #[test]
    fn b833_backlog_made_during_the_stall_is_delivered() {
        b833_backlog_case(false);
    }

    /// B-833: 書き込みが止まっている間に上流が閉じたら、残りの書き込みを待たずに終わる: 届いた応答は渡り、途中の要求は誤りで、
    /// まだ送っていない要求はやり直せる誤りで終わる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_end_of_the_connection_is_noticed_while_a_write_is_stalled() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let mut p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let a = b790_open(&mux);
            let up = b833_stall(&mux, &ctl).await;
            let unsent = b790_open(&mux);
            p.respond(1, b"200", b"last");
            p.s.shutdown(std::net::Shutdown::Write).unwrap();
            let (body, end) = b790_read(&a).await;
            assert_eq!(body, b"last");
            assert!(end.is_none(), "{end:?}");
            let (_, end) = b790_read(&up).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: false })),
                "{end:?}"
            );
            let (_, end) = b790_read(&unsent).await;
            assert!(
                matches!(end, Some(UpResp::Reset { retryable: true })),
                "{end:?}"
            );
            assert_eq!(ctl.budget.get(), 0);
            b790_wait_dead(&mux).await;
        });
    }

    /// B-833: 書き込みが止まっている間は、要求の本文を新しく積まない（読む上流が居ないのに、溜め続けない）。解けたら全部出る
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_request_body_is_not_queued_while_a_write_is_stalled() {
        const CHUNK: usize = 8 * 1024;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let mut p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            let mut up = b833_stall(&mux, &ctl).await;
            for _ in 0..3 {
                let tx = up.req_tx.as_ref().unwrap();
                assert!(tx.send(Bytes::from(vec![7; CHUNK])).await.is_ok());
            }
            let ping = p.enc.encode_ping(b"b833ping", false);
            p.s.write_all(&ping).unwrap();
            let t = Instant::now();
            while mux.sh.inner.borrow().out.is_empty() {
                assert!(t.elapsed() < B790_LIMIT, "the connection is not read");
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(
                mux.sh.inner.borrow().out.len(),
                ping.len(),
                "more than the reply to the PING is queued"
            );
            b833_assert_stalled(&ctl);
            ctl.grant(usize::MAX);
            up.finish_request();
            ctl.b833_wait_body(1, 1000 + 3 * CHUNK).await;
            drop((up, p));
            b790_wait_dead(&mux).await;
        });
    }

    /// B-833: 書き込みを待つ間に読み切った後の平常の待ちは、読み終えたデータの可読を信じて読み取りに入らない: 上流が何も送らなくても、
    /// 次の要求は書かれる
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b833_request_is_written_after_reading_beside_a_write() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, server) = pair();
        let mut p = b833_peer(server);
        run(async move {
            let (mux, ctl) = b833_start(client).await;
            for round in 0..5u32 {
                let a = b790_open(&mux);
                let up = b833_stall(&mux, &ctl).await;
                p.respond(4 * round + 1, b"200", b"early");
                let (body, end) = b790_read(&a).await;
                assert_eq!(body, b"early");
                assert!(end.is_none(), "{end:?}");
                b833_assert_stalled(&ctl);
                ctl.grant(usize::MAX);
                // `b833_stall` の次の周と同じ。最後の周の後は、去った受け手の RST_STREAM が書かれるのを見る
                drop((a, up));
                let t = Instant::now();
                let resets = || {
                    let rst = |f: &&(u8, u8, u32, usize)| f.0 == FrameType::RstStream as u8;
                    ctl.b833_frames().iter().filter(rst).count()
                };
                while resets() <= round as usize {
                    assert!(t.elapsed() < B790_LIMIT, "the actor waits for a read");
                    crate::runtime::time::sleep(Duration::from_millis(2)).await;
                }
            }
            drop(p);
            b790_wait_dead(&mux).await;
        });
    }

    /// B-833: 可読の待ちは接続に 1 つを張りっぱなしにする。通知で起きるたびに取り消して張り直さない（取り消しは、その場で
    /// `io_uring_enter` を呼ぶ）
    #[cfg(veil_rt_uring)]
    #[test]
    fn b833_wakeups_do_not_rearm_the_readable_wait() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let (client, _server) = pair();
        run(async move {
            let sh = Shared::new(false);
            let mut watch = WriteWatch::new(client.as_raw_fd()).await;
            sh.wake.notify.notify();
            assert!(!watch.wait_for_work(&sh, None).await);
            let before = crate::runtime::ring::enter_calls();
            for _ in 0..10 {
                sh.wake.notify.notify();
                assert!(!watch.wait_for_work(&sh, None).await);
            }
            assert_eq!(crate::runtime::ring::enter_calls(), before);
            drop(watch);
        });
    }

    /// [`b833_tls_case`] で、上流が応答の後にすること
    #[derive(Clone, Copy, PartialEq)]
    enum B833Tls {
        /// 要求の本文を読んで、応える
        Read,
        /// 読まずに close_notify を送る（TCP は開けたまま）
        CloseNotify,
        /// 読まずに、壊れたレコードを送る
        Garbage,
    }

    /// B-833: ユーザー空間の TLS（本物の rustls の対向）。上流が読まずに、要求の本文の書き込みが本当に止まるまで送る。その間に
    /// 届いた KeyUpdate と応答は処理され、暗号文は途中から欠けずに続く
    // 理由付き allow: テスト用の同期サーバスレッド（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn b833_tls_attempt(then: B833Tls) {
        use crate::pool::idle_tls_test_util as util;
        const CHUNK: usize = 64 * 1024;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let p = util::prepare(util::Sent::Nothing);
        let (server, sock) = p.upstream.expect("upstream kept open").into_parts();
        let (up_tx, up_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            // 本文がウィンドウで止まらないようにする
            let settings = [(0x4, i32::MAX as u32)];
            let mut peer = Peer::start(rustls::StreamOwned::new(server, sock), &settings);
            let grow = i32::MAX as u32 - defaults::CONNECTION_WINDOW_SIZE;
            let update = peer.enc.encode_window_update(0, grow);
            peer.s.write_all(&update).unwrap();
            while !matches!(peer.read_frame(), Frame::Settings { ack: true, .. }) {}
            up_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            // ここまでに届いた分は読まない
            for _ in 0..2 {
                peer.s.conn.refresh_traffic_keys().unwrap();
                peer.s.flush().unwrap();
            }
            peer.respond(1, b"200", b"early");
            go_rx.recv().unwrap();
            let mut got = 0;
            match then {
                B833Tls::Read => loop {
                    let frame = peer.read_frame();
                    let Frame::Data {
                        stream_id: 3,
                        end_stream,
                        data,
                    } = frame
                    else {
                        continue;
                    };
                    for b in data {
                        assert_eq!(b, (got / CHUNK) as u8, "at {got}");
                        got += 1;
                    }
                    if end_stream {
                        peer.respond(3, b"200", b"uploaded");
                        break;
                    }
                },
                B833Tls::CloseNotify => {
                    peer.s.conn.send_close_notify();
                    peer.s.flush().unwrap();
                }
                B833Tls::Garbage => peer.s.sock.write_all(&[0x17, 3, 3, 0, 32]).unwrap(),
            }
            if then == B833Tls::Garbage {
                peer.s.sock.write_all(&[0; 32]).unwrap();
            }
            go_rx.recv().unwrap();
            got
        });
        let (sent_tx, sent_rx) = std::sync::mpsc::channel();
        run(async move {
            b793_limits(Duration::from_secs(600), Duration::from_secs(600));
            let io = crate::pool::ClientTls::for_test(p.ours, p.client);
            let mux = H2Mux::start(io, true, Duration::from_secs(600));
            let a = b790_open(&mux);
            let mut up = mux
                .open(b"POST", b"/up", b"up", std::iter::empty(), false)
                .unwrap();
            b790_wait(&up_rx).await;
            // 書き込みが止まり、チャネルが空かなくなるまで送る（早く諦めていれば、下の断言で落ちる）
            let mut sent = 0;
            loop {
                let chunk = Bytes::from(vec![(sent / CHUNK) as u8; CHUNK]);
                let tx = up.req_tx.as_ref().unwrap();
                let send =
                    crate::runtime::time::timeout(Duration::from_millis(500), tx.send(chunk));
                match send.await {
                    Ok(res) => assert!(res.is_ok(), "the request was closed"),
                    Err(_) => break,
                }
                sent += CHUNK;
            }
            go_tx.send(()).unwrap();
            let (body, end) = b790_read(&a).await;
            assert_eq!(body, b"early");
            assert!(end.is_none(), "{end:?}");
            // 応答は、書き込みを待つ間に読まれた（上流はまだ読んでいないので、その書き込みは今も待っている）
            let look = mux.sh.wake.alarm.get().unwrap().look();
            assert!(look & LOOK_STALLED != 0, "the upload did not stall");
            // 書き込みが止まっている間に開いた要求
            let unsent = b790_open(&mux);
            go_tx.send(()).unwrap();
            if then == B833Tls::Read {
                up.finish_request();
            }
            let (body, end) = b790_read(&up).await;
            if then == B833Tls::Read {
                assert_eq!(body, b"uploaded");
                assert!(end.is_none(), "{end:?}");
            } else {
                assert!(
                    matches!(end, Some(UpResp::Reset { retryable: false })),
                    "{end:?}"
                );
                let (_, end) = b790_read(&unsent).await;
                assert!(
                    matches!(end, Some(UpResp::Reset { retryable: true })),
                    "{end:?}"
                );
                b790_wait_dead(&mux).await;
            }
            go_tx.send(()).unwrap();
            sent_tx.send(sent).unwrap();
        });
        let got = srv.join().unwrap();
        let sent = sent_rx.recv().unwrap();
        if then == B833Tls::Read {
            assert_eq!(got, sent, "bytes of the request body");
        }
    }

    /// [`b833_tls_attempt`] は、チャネルが 500 ms 空かないことを書き込みの止まりとみなす。実行がそれだけ止まると早く諦めるので、
    /// そのときだけやり直す
    fn b833_tls_case(then: B833Tls) {
        crate::test_timing::retry_on_stall(Duration::from_millis(250), || b833_tls_attempt(then));
    }

    #[test]
    fn b833_tls_reads_while_the_upload_is_stalled() {
        b833_tls_case(B833Tls::Read);
    }

    #[test]
    fn b833_tls_close_notify_ends_a_stalled_connection() {
        b833_tls_case(B833Tls::CloseNotify);
    }

    #[test]
    fn b833_tls_broken_record_ends_a_stalled_connection() {
        b833_tls_case(B833Tls::Garbage);
    }

    /// B-833: ユーザー空間の TLS の書き込みが止まっている間に届いた KeyUpdate には、止まった分を書き切った後の書き込みで、まとめて
    /// 1 つだけ返事をする（送信待ちの列へ増やし続けない）
    #[test]
    // 理由付き allow: テスト用の同期の相手（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn b833_tls_key_updates_during_a_stalled_write_get_one_reply() {
        use crate::pool::idle_tls_test_util as util;
        const LEN: usize = 200 * 1024;
        /// 鍵の更新（5 バイト）・1 バイトの平文の、レコードの長さ（種別 1 バイト + 認証タグ 16 バイトを足す）
        const KEY_UPDATE: usize = 5 + 17;
        const ONE: usize = 1 + 17;
        fn records(mut wire: &[u8]) -> Vec<usize> {
            let mut lens = Vec::new();
            while let Some((h, rest)) = wire.split_first_chunk::<5>() {
                let len = usize::from(u16::from_be_bytes([h[3], h[4]]));
                lens.push(len);
                wire = &rest[len..];
            }
            lens
        }
        fn drain(sock: &mut UnixStream, wire: &mut Vec<u8>) {
            let mut buf = [0u8; 16 * 1024];
            while let Ok(n) = sock.read(&mut buf) {
                assert!(n > 0, "the client closed");
                wire.extend_from_slice(&buf[..n]);
            }
        }
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let p = util::prepare(util::Sent::Nothing);
        let (mut server, mut sock) = p.upstream.expect("upstream kept open").into_parts();
        sock.set_nonblocking(true).unwrap();
        run(async move {
            let mut io = crate::pool::ClientTls::for_test(p.ours, p.client);
            let mut sent = 0;
            let mut write = loop {
                let mut write = io.begin_write(vec![7; LEN], 0);
                match poll_fn(|cx| Poll::Ready(io.poll_write(&mut write, cx))).await {
                    Poll::Ready((res, buf)) => {
                        // rustls が受け取るのは一部だけ（残りは次の書き込み）
                        let n = res.unwrap();
                        assert!(n > 0 && n < buf.len());
                        sent += n;
                    }
                    Poll::Pending => break write,
                }
            };
            for _ in 0..3 {
                server.refresh_traffic_keys().unwrap();
                while server.wants_write() {
                    server.write_tls(&mut sock).unwrap();
                }
                let (res, _) = io.try_read(Vec::with_capacity(4096));
                assert_eq!(res.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            }
            let mut wire = Vec::new();
            let t = Instant::now();
            loop {
                assert!(t.elapsed() < B790_LIMIT, "the write does not end");
                drain(&mut sock, &mut wire);
                if let Poll::Ready((res, _)) =
                    poll_fn(|cx| Poll::Ready(io.poll_write(&mut write, cx))).await
                {
                    sent += res.unwrap();
                    break;
                }
                crate::runtime::time::sleep(Duration::from_millis(1)).await;
            }
            drain(&mut sock, &mut wire);
            assert!(!records(&wire).contains(&KEY_UPDATE), "an early reply");

            let mut write = io.begin_write(vec![7], 0);
            let last = poll_fn(|cx| io.poll_write(&mut write, cx)).await;
            assert_eq!(last.0.unwrap(), 1);
            let mut tail = Vec::new();
            drain(&mut sock, &mut tail);
            assert_eq!(records(&tail), [KEY_UPDATE, ONE]);

            // 相手は全部を復号できる
            wire.extend_from_slice(&tail);
            let (mut wire, mut got) = (&wire[..], 0);
            let mut plain = [0u8; 16 * 1024];
            while !wire.is_empty() {
                server.read_tls(&mut wire).unwrap();
                server.process_new_packets().unwrap();
                while let Ok(n) = server.reader().read(&mut plain) {
                    assert!(plain[..n].iter().all(|&b| b == 7));
                    got += n;
                }
            }
            assert_eq!(got, sent + 1);
        });
    }

    /// B-793: 本物の TCP で、応答の全部がカーネルの受信の列に入った後に RST が届き、書き込みが失敗しても、列に残った分は読めて
    /// 全部渡る（Linux。ほかの OS は RST で受信の列を捨てることがある）
    #[cfg(target_os = "linux")]
    #[test]
    // 理由付き allow: テストの模擬上流サーバ（std の同期ソケット・スレッド。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b793_received_response_survives_a_tcp_reset() {
        use std::os::unix::io::IntoRawFd as _;
        const LEN: usize = 140 * 1024;
        fn set_int<T>(fd: libc::c_int, name: libc::c_int, value: &T) {
            // SAFETY: 有効なソケット。value はこの呼び出しの間生きていて、長さはその大きさ
            let rc = unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    name,
                    (value as *const T).cast(),
                    std::mem::size_of::<T>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0, "setsockopt({name})");
        }
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable");
            return;
        }
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // 応答の全部が、veil が読まなくても受信の列に入るようにする（ウィンドウの上限は接続の前の大きさで決まる）
        // SAFETY: 引数は定数。戻り値は下で確かめる
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0);
        // SAFETY: 上で作った所有する fd を一度だけ所有権移動する
        let ours = unsafe { std::net::TcpStream::from_raw_fd(fd) };
        set_int::<libc::c_int>(fd, libc::SO_RCVBUF, &(1024 * 1024));
        // SAFETY: sockaddr_in は全部 0 が有効な初期値
        let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        addr.sin_family = libc::AF_INET as libc::sa_family_t;
        addr.sin_port = l.local_addr().unwrap().port().to_be();
        addr.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
        // SAFETY: addr は有効な sockaddr_in で、長さはその大きさ
        let rc = unsafe {
            libc::connect(
                fd,
                (&addr as *const libc::sockaddr_in).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "connect");
        ours.set_nonblocking(true).unwrap();
        let (server, _) = l.accept().unwrap();
        server.set_read_timeout(Some(B790_LIMIT)).unwrap();
        let (got_tx, got_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut p = Peer::start(server, &[]);
            let (id, _, _) = p.read_headers();
            got_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            // 先頭の PING の返事は、RST の後に書くので必ず失敗する（応答の大半はまだ列にある）
            let mut out = p.enc.encode_ping(b"b793ping", false);
            out.extend(b793_response(&mut p, id, b"200", &b793_body(LEN)));
            p.s.write_all(&out).unwrap();
            // 相手のカーネルが全部受け取る（送信の列が空になる）まで待つ。先に RST を送ると、列の残りは失われる
            let t = Instant::now();
            loop {
                let mut left: libc::c_int = 0;
                // SAFETY: 有効なソケットと、書き込み先の int
                let rc = unsafe { libc::ioctl(p.s.as_raw_fd(), libc::TIOCOUTQ, &mut left) };
                assert_eq!(rc, 0);
                if left == 0 {
                    break;
                }
                assert!(t.elapsed() < B790_LIMIT, "{left} bytes are not received");
                std::thread::sleep(Duration::from_millis(1));
            }
            let linger = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            set_int(p.s.as_raw_fd(), libc::SO_LINGER, &linger);
            // 閉じると RST
            drop(p);
            closed_tx.send(()).unwrap();
        });
        run(async move {
            // SAFETY: 所有する fd を一度だけ所有権移動する
            let client = unsafe { TcpStream::from_raw_fd(ours.into_raw_fd()) };
            let mux = H2Mux::start(client, false, Duration::from_secs(600));
            let s = b790_open(&mux);
            b790_wait(&got_rx).await;
            // 上流に送らせてから、実行器ごと止めて待つ: RST が届くまで、アクターに何も読ませない
            go_tx.send(()).unwrap();
            closed_rx.recv_timeout(2 * B790_LIMIT).unwrap();
            let (body, end) = b790_read(&s).await;
            assert!(end.is_none(), "{} bytes, then {end:?}", body.len());
            assert!(body == b793_body(LEN), "the body differs");
        });
        srv.join().unwrap();
    }
}

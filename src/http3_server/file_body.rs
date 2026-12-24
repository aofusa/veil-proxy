//! 長い本文を送っているストリームの列（[`LongStreams`]）と、大きい静的ファイルの本文（F-408）。
//!
//! 優先度の信号の無い応答は、本文の長さで分ける（B-938）。長い本文（[`LONG_BODY`] より長い。ファイル・中継・丸ごとの区別は
//! 無い）どうしは帯域を分け合い、短い応答は長い本文を追い越して先に終わる。信号の在る応答は、その値のとおり。順は 2 か所で
//! 決まるので、両方を合わせる:
//! - veil の駆動（どの本文から接続の送信の枠を使うか）: 長い本文は列に入り、同じ urgency のほかの応答の後に、待った順に送る。
//! - quiche の中（渡した後のバイトをパケットに詰める順）: 長い本文のストリームを incremental にする（[`LongStreams::share`]）。
//!   送り残しが在る間も、駆動は枠の分を足し続けるので、送り残しは無くならない。番号の順のままだと、後から来た応答が
//!   先の長い本文の終わりまで待つ。
//!
//! ファイルの本文は、接続の駆動が、送れる量だけをファイルから読んで、その場で quiche へ渡す。
//!
//! 要求のタスクは見出しの後に開いたファイル（`RespMsg::File`）を渡して終わる。送れるのを待つストリームが持つのは fd と
//! [`FileBody`] だけで、待たずに読んだ本文は持たない（offload で読んだ塊の余りは持つ。下）。QUIC の枠は ACK ごとに
//! 少しずつ開くので、HTTP/2（`proxy::h2::pull`）と違ってタスクとの往復を挟まない。
//!
//! ページキャッシュに無い塊（Linux 以外と、`RWF_NOWAIT` を受け付けない overlayfs などでは全部の塊）だけは、短命のタスクが
//! offload で読む。読む間に枠が減って送り切れない余りは、読み直さずに、接続の読みの数えごと次の枠まで持つ。数えが
//! 尽きていれば、急ぐファイル（urgency の小さい方）は、急がないファイルが持つ読んだ塊を捨てさせて読む。急ぐファイルが
//! 塊を送り切った駆動では、急がないファイルは、急ぐファイルが次の駆動で出す読みの分を取らない（[`LongRound`]）。
// B-893: 以前は本文を丸ごと読んで送り終えるまで持った
// B-934: 以前は余りを捨てて読み直し、急がないファイルの塊が急ぐファイルの読みを止めた
// B-938: 以前はファイルだけを incremental にし、中継と丸ごとの本文の後ろに回した

use super::*;
use crate::file_reads::{ReadSlot, PULL_UNIT};
use crate::http3_stream::ConnWaker;
use crate::stream_channel::{Receiver, Sender, TryRecv};
use bytes::Buf;

/// 優先度の信号の無い応答の本文を「長い」とみなす大きさ（これを超えたら長い）。静的ファイルを塊で送り得る大きさの下限と
/// 同じ（それ以下のファイルはいつも丸ごと読む）。合わせてこれを超える WebSocket のトンネル・SSE・gRPC の長いストリームも
/// 「長い」に入る
pub(crate) const LONG_BODY: u64 = crate::cache::WHOLE_READ_MAX;

/// 見出しを送ったストリームの `send_watch.sent`（見出しも 1 と数える）で見た [`LONG_BODY`]
pub(super) const LONG_SENT: u64 = LONG_BODY + 1;

/// 1 接続が offload へ出しておく読みの数（読み終えて、まだ quiche へ渡していない塊も数える）。1 接続が持つ読んだ本文は、
/// ストリームの数に依らず `CONN_READS * PULL_UNIT`（512 KiB）まで
const CONN_READS: u32 = 2;

/// 応答の本文の、送れずに待っている続き
#[derive(Default)]
pub(super) enum BodyPending {
    #[default]
    None,
    /// `(buf, 送信済みオフセット, fin)`。`fin` は最後の断片に終端を載せたもの（送り切ったら応答完了）
    Bytes(Bytes, usize, bool),
    /// ファイルの続き。[`PrioLevels::drive_long`] が送る（`drive_response_flush` は触らない）
    File(FileBody),
}

impl BodyPending {
    #[inline]
    pub(super) fn is_some(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// ディスクの読みを待っている（クライアントの受け取りを待っているのではない）
    pub(super) fn waits_for_disk(&self) -> bool {
        match self {
            Self::File(FileBody {
                reading: Some(rx), ..
            }) => !rx.is_full() && !rx.is_finished(),
            _ => false,
        }
    }

    /// 送っている途中のファイル
    fn file(&self) -> Option<&FileBody> {
        match self {
            Self::File(file) => Some(file),
            _ => None,
        }
    }

    /// offload で読み終えて、まだ送り切っていない塊を持っている
    pub(super) fn holds_unit(&self) -> bool {
        self.file()
            .and_then(|f| f.reading.as_ref())
            .and_then(|rx| rx.peek(Result::is_ok))
            .unwrap_or(false)
    }
}

/// 送っている途中のファイル。落とすと fd を閉じる（出した読みは、終わるまで自分の参照を持つ）
pub(super) struct FileBody {
    file: Arc<std::fs::File>,
    offset: u64,
    /// 残り（0 にはならない: 送り切ったら [`BodyPending::None`] にする）
    remaining: u64,
    /// offload へ出した読み。読み終えた塊は、送り切るまでこの中に置く（`offset` は塊の先頭）
    reading: Option<Receiver<FileUnit>>,
}

/// offload で読んだ塊
type FileUnit = io::Result<(Bytes, ConnRead)>;

/// 接続の offload の読みの数え（[`CONN_READS`]）。塊を送り切るまで持つ。リセットの後も、読みが終わるまで数える
struct ConnRead(Rc<Cell<u32>>);

impl Drop for ConnRead {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// [`Waiting`] の、本文がファイルの印。QUIC のストリームの ID は 62 ビットなので、最上位ビットは空いている
const WAITING_FILE: u64 = 1 << 63;

/// 長い本文の列の要素: ストリームの ID と、本文がファイルかの印。素の `u64` と比べないように包む（ID は [`Self::id`] で
/// 取り出す）。列に居る間に種類は変わらない: ファイルの本文は見出しの後のただ 1 つの本文で、ほかの本文を送ったストリーム
/// （`ProxyStream::in_turn`）には来ない
#[derive(Clone, Copy)]
struct Waiting(u64);

impl Waiting {
    #[inline]
    fn file(id: u64) -> Self {
        debug_assert!(id < WAITING_FILE);
        Self(id | WAITING_FILE)
    }

    #[inline]
    fn other(id: u64) -> Self {
        debug_assert!(id < WAITING_FILE);
        Self(id)
    }

    #[inline]
    fn id(self) -> u64 {
        self.0 & !WAITING_FILE
    }

    #[inline]
    fn is_file(self) -> bool {
        self.0 & WAITING_FILE != 0
    }
}

/// 1 つの接続の、長い本文を送っているストリーム: ファイル（[`BodyPending::File`]。長さと信号に依らない）と、送れる量が
/// 足りずに残ったほかの長い本文（`ProxyStream::in_turn`）
#[derive(Default)]
pub(super) struct LongStreams {
    /// 待った順の ID（種類の印つき）。どれも表に在る（外す所が [`PrioLevels::forget_long`] で抜く）
    waiting: VecDeque<Waiting>,
    /// `waiting` の、ファイルでない要素の数。0 なら、ファイルの読み量の予算が尽きた駆動は、列の残りを見ない
    others: u32,
    /// `waiting` の先頭の、信号の無い短いファイル（大きいファイルの短い範囲など）の数。長い本文より先に送り、後ろへ回さない
    short: usize,
    /// quiche のストリームをまだ incremental にしていないものが、列に在るかもしれない
    unshared: bool,
    /// offload の読みの数え（最初に要る時に作る）
    reads: Option<Rc<Cell<u32>>>,
    /// 次の駆動では、ほかの応答より先に送る（最後に何かを送れた駆動で、ほかの応答だけが枠を使った）
    pub(super) first: bool,
}

/// [`PrioLevels::drive_long`] の結果
#[derive(Default)]
pub(super) struct LongDriven {
    /// 続けて駆動すれば、まだ進む
    pub(super) work: bool,
    /// 送った量
    pub(super) sent: u64,
}

/// offload へ出す読み: 待たずに読もうとして確保した空のバッファ（在れば）と、読む量
type WantedRead = (BytesMut, usize);

/// 1 回の駆動（urgency の小さい順の回）を通して持つ、長い本文の送りの数え
pub(super) struct LongRound {
    /// この駆動で接続がファイルから送る量の残り
    pub(super) budget: usize,
    /// 済んだ回（自分より急ぐ urgency）で、offload で読んだ塊を送り切り、まだ残りが在るファイルの数。どれも次の駆動で
    /// 次の読みを出すので、接続の読みの数えをその分だけ空けておく
    pub(super) ahead: u32,
    /// 終わったストリーム（表から外すのは、回を全部終えた後）
    pub(super) done: Vec<u64>,
    /// 送れる量を待つ応答が、列に在る
    pub(super) send_blocked: bool,
}

/// [`PrioLevels::drive_long`] の 1 回（1 つの urgency の回）の中の状態
#[derive(Default)]
struct DriveCall {
    /// offload へ出す読み
    wanted: Option<WantedRead>,
    /// この回で、offload で読んだ塊を送り切り、まだ残りが在るファイルの数。回を出る時に [`LongRound::ahead`] へ足す
    /// （同じ urgency のファイルからは、空きを取り上げない）
    drained: u32,
    /// 急がない方に、捨てられる塊がもう無い（ほかの urgency のストリームは、回の間変わらない）
    nothing_to_take: bool,
    /// この回で最初に送れたものを、列の後ろへ回した
    rotated: bool,
}

impl PrioLevels {
    /// 見出しを送ったストリームの本文をファイルの `start` から `len` バイトにする
    #[cold]
    #[inline(never)]
    pub(super) fn start_file(
        &mut self,
        stream_id: u64,
        ps: &mut ProxyStream,
        file: Arc<std::fs::File>,
        start: u64,
        len: u64,
    ) {
        debug_assert!(ps.resp_started && len > 0 && !ps.in_turn);
        ps.body_pending = BodyPending::File(FileBody {
            file,
            offset: start,
            remaining: len,
            reading: None,
        });
        if ps.prio == H3_PRIORITY_DEFAULT && len <= LONG_BODY {
            self.long.push_short(stream_id);
        } else {
            self.join_long(Waiting::file(stream_id), ps);
        }
        self.bits |= PRIO_LONG;
    }

    /// 送れる量が足りずに残った長い本文を、列の最後に入れる（incremental でない信号の在る応答は、表の順のまま）
    #[cold]
    #[inline(never)]
    pub(super) fn take_turns(&mut self, stream_id: u64, ps: &mut ProxyStream) {
        if ps.in_turn || !ps.shares() {
            return;
        }
        debug_assert!(ps.resp_started);
        ps.in_turn = true;
        self.join_long(Waiting::other(stream_id), ps);
        self.bits |= PRIO_LONG;
    }

    fn join_long(&mut self, entry: Waiting, ps: &mut ProxyStream) {
        self.long.push_back(entry);
        if ps.prio == H3_PRIORITY_DEFAULT {
            ps.unshared = true;
            self.long.unshared = true;
        }
    }

    /// PRIORITY_UPDATE で優先度が変わったストリームを、信号のとおりに扱う（長さで分けるのをやめる）。quiche のストリームの
    /// 優先度は呼び出し側が変える
    #[cold]
    #[inline(never)]
    pub(super) fn follow_signal(&mut self, stream_id: u64, ps: &mut ProxyStream) {
        debug_assert!(ps.prio != H3_PRIORITY_DEFAULT);
        ps.unshared = false;
        if ps.in_turn {
            if !ps.shares() {
                ps.in_turn = false;
                self.forget_long(stream_id);
            }
        } else if ps.body_pending.file().is_some() {
            // 先頭に置いた短いファイルは、ほかのファイルと同じ順にする
            let at = self.long.position(stream_id);
            if let Some(at) = at.filter(|&at| at < self.long.short) {
                self.long.remove_at(at);
                self.long.push_back(Waiting::file(stream_id));
            }
        } else if ps.resp_started && ps.long_body() {
            // 見出しの前は、本文を先に載せた決まった応答（`canned`）
            self.take_turns(stream_id, ps);
        }
    }

    /// 列から抜く（表から外した・長い本文の扱いをやめた）
    #[cold]
    #[inline(never)]
    pub(super) fn forget_long(&mut self, stream_id: u64) {
        if let Some(at) = self.long.position(stream_id) {
            self.long.remove_at(at);
        }
        self.settle_long();
    }

    /// 長い本文が残っていなければ印を下ろす（表を 1 回回す駆動へ戻る）
    pub(super) fn settle_long(&mut self) {
        if self.long.waiting.is_empty() {
            self.bits &= !PRIO_LONG;
        }
    }

    /// 長い本文のストリームを待った順に 1 回ずつ進める（`level` があれば、その urgency の回のものだけ）。`round` は 1 回の
    /// 駆動の数え（回の順に引き継ぐ）。最初に送れたものだけを列の後ろへ回し、ほかは順番を保つ。
    ///
    /// [`LongRound::budget`] はファイルだけが減らし、尽きて止まるのもファイルだけ。ほかの長い本文は、ここで駆動しないと
    /// 表を回す輪も駆動しない（応答の送り・要求の本文・fin・トレーラが止まる）ので、予算に依らず駆動する。予算が尽きた後は、
    /// ほかの長い本文が列に無ければ抜け、在ればファイルを表を引かずに飛ばす
    #[cold]
    #[inline(never)]
    pub(super) fn drive_long(
        &mut self,
        h3: &mut h3::Connection,
        conn: &mut H3Conn,
        streams: &mut StreamMap<ProxyStream>,
        waker: &ConnWaker,
        level: Option<u8>,
        round: &mut LongRound,
    ) -> LongDriven {
        let mut driven = LongDriven::default();
        let mut call = DriveCall::default();
        let mut i = 0;
        for _ in 0..self.long.waiting.len() {
            let entry = self.long.waiting[i];
            if round.budget == 0 {
                if self.long.others == 0 {
                    break;
                }
                // 予算の尽きた後のファイルは、順番を保って飛ばす
                if entry.is_file() {
                    i += 1;
                    continue;
                }
            }
            let id = entry.id();
            let Some(ps) = streams.get_mut(&id) else {
                self.long.remove_at(i);
                continue;
            };
            if level.is_some_and(|l| l != ps.drive_level()) {
                i += 1;
                continue;
            }
            if ps.in_turn {
                let before = ps.send_watch.sent;
                let (work, is_done) = drive_proxy_stream(h3, conn, id, ps, self);
                let sent = ps.send_watch.sent - before;
                driven.work |= work;
                driven.sent += sent;
                if is_done {
                    round.done.push(id);
                } else {
                    round.send_blocked |= ps.send_blocked();
                }
                if sent > 0 {
                    self.long.sent_at(&mut i, &mut call.rotated);
                } else {
                    i += 1;
                }
                continue;
            }
            let BodyPending::File(file) = &mut ps.body_pending else {
                self.long.remove_at(i);
                continue;
            };
            let Ok(sent) = file.send_unit(h3, conn, id, round.budget, &mut call) else {
                // 切り詰めた本文を完結した応答に見せない
                let _ = end_stream_on_send_error(conn, id, ps);
                ps.body_pending = BodyPending::None;
                self.long.remove_at(i);
                driven.work = true;
                continue;
            };
            driven.work |= sent.more;
            if sent.bytes == 0 {
                if let Some(read) = call.wanted.take() {
                    let none = &mut call.nothing_to_take;
                    self.long
                        .start_read(streams, id, (level, round.ahead), none, read, waker);
                }
                i += 1;
                continue;
            }
            round.budget -= sent.bytes;
            driven.sent += sent.bytes as u64;
            ps.send_watch.sent += sent.bytes as u64;
            if file.remaining == 0 {
                ps.body_pending = BodyPending::None;
                ps.resp_fin_sent = true;
                self.long.remove_at(i);
                driven.work = true;
            } else {
                self.long.sent_at(&mut i, &mut call.rotated);
            }
        }
        round.ahead += call.drained;
        driven.work |= round.budget == 0;
        driven
    }
}

impl LongStreams {
    /// offload の読みの数え（使う試験は unix だけ）
    #[cfg(all(test, unix))]
    pub(super) fn reads(&self) -> u32 {
        self.reads.as_ref().map_or(0, |r| r.get())
    }

    /// 待った順の ID
    #[cfg(all(test, unix))]
    pub(super) fn order(&self) -> Vec<u64> {
        self.waiting.iter().map(|w| w.id()).collect()
    }

    /// ファイルでない要素の数え
    #[cfg(all(test, unix))]
    pub(super) fn others(&self) -> u32 {
        self.others
    }

    /// `id` の、列の中の位置
    fn position(&self, id: u64) -> Option<usize> {
        self.waiting.iter().position(|w| w.id() == id)
    }

    /// 列の後ろへ入れる
    fn push_back(&mut self, entry: Waiting) {
        self.others += u32::from(!entry.is_file());
        self.waiting.push_back(entry);
        self.debug_check();
    }

    /// 信号の無い短いファイルを、先に入れた短いファイルの後ろ（長い本文の前）へ入れる
    fn push_short(&mut self, id: u64) {
        self.waiting.insert(self.short, Waiting::file(id));
        self.short += 1;
        self.debug_check();
    }

    /// 列の `at` 番目を抜く
    fn remove_at(&mut self, at: usize) {
        if let Some(entry) = self.waiting.remove(at) {
            self.others -= u32::from(!entry.is_file());
        }
        if at < self.short {
            self.short -= 1;
        }
        self.debug_check();
    }

    /// 数えは、列のファイルでない要素の数
    #[inline]
    fn debug_check(&self) {
        debug_assert_eq!(
            self.waiting.iter().filter(|w| !w.is_file()).count(),
            self.others as usize
        );
    }

    /// `at` 番目が送れて、まだ残りが在る: この回で最初に送れたものなら列の後ろへ回し、ほかは順番を保って `at` を次へ進める
    /// （送れたものを全部回すと、枠に余りが出て 2 本目以降も送れた時に順番が元へ戻り、先頭の 1 本がいつも枠のほとんどを
    /// 使う）。短いファイルは先頭に残す
    fn sent_at(&mut self, at: &mut usize, rotated: &mut bool) {
        if *at < self.short || *rotated {
            *at += 1;
        } else if let Some(entry) = self.waiting.remove(*at) {
            self.waiting.push_back(entry);
            *rotated = true;
        }
    }

    /// 列の、優先度の信号の無い長い本文のストリームを、quiche の中でも incremental にする（ほかの応答の後に、長い本文どうしは
    /// 交互に出る）。呼ぶのは、ほかの応答が在る接続の駆動の始めと、メインループが直接の応答を渡す時だけ:
    /// - 列に入れた駆動の中では変えない。送る前の見出しまで、ほかの長い本文の送り残しの後ろに並ぶ。駆動と駆動の間には
    ///   パケットの送り出しが 1 回入る。
    /// - 1 本だけの接続では変えない（incremental のストリームは、quiche がパケットごとに列を並べ替える）。
    #[inline]
    pub(super) fn share(&mut self, conn: &mut H3Conn, streams: &mut StreamMap<ProxyStream>) {
        if self.unshared {
            self.share_all(conn, streams);
        }
    }

    #[inline(never)]
    fn share_all(&mut self, conn: &mut H3Conn, streams: &mut StreamMap<ProxyStream>) {
        self.unshared = false;
        for id in self.waiting.iter().map(|w| w.id()) {
            if let Some(ps) = streams.get_mut(&id).filter(|ps| ps.unshared) {
                ps.unshared = false;
                set_stream_priority(conn, id, ps.prio | H3_PRIORITY_INCREMENTAL);
            }
        }
    }

    /// `id` の読みを offload へ出す（接続の数えが空いていれば）。終わればタスクが接続を起こす
    #[inline(never)]
    fn start_read(
        &mut self,
        streams: &mut StreamMap<ProxyStream>,
        id: u64,
        (level, ahead): (Option<u8>, u32),
        nothing_to_take: &mut bool,
        (buf, len): WantedRead,
        waker: &ConnWaker,
    ) {
        if !self.free_a_read(streams, level, ahead, nothing_to_take) {
            return;
        }
        let Some(BodyPending::File(file)) = streams.get_mut(&id).map(|ps| &mut ps.body_pending)
        else {
            return;
        };
        let reads = self.reads.get_or_insert_with(Rc::default);
        reads.set(reads.get() + 1);
        let permit = ConnRead(Rc::clone(reads));
        let (tx, rx) = crate::stream_channel::channel(1);
        file.reading = Some(rx);
        let (file, offset, waker) = (Arc::clone(&file.file), file.offset, waker.clone());
        let ready = ReadSlot::try_take().map(|slot| (slot, buf));
        crate::runtime::spawn(async move {
            read_offloaded(tx, file, offset, len, permit, ready).await;
            waker.notify();
        });
    }

    /// 接続の読みの数えに、`level` のファイルが読みを出す空きが在るか。尽きていれば、急がないファイルが持つ読んだ塊を
    /// 捨てて空ける（捨てたファイルは、後で同じ所から読み直す。同じ urgency からは奪わない）。急ぐ方の回が先なので、
    /// 送れずに待っている塊だけでなく、読み終えたばかりでこの駆動で送れたはずの塊も捨てる。
    ///
    /// `ahead`（[`LongRound::ahead`]）の分は空けておく。空けないと、急ぐファイルが 1 塊を送るたびに急がないファイルが
    /// 空きを取り、次の塊で捨てられる（読みが無駄になり続ける）。数えるのは送り切った出来事なので、自分の窓が尽きて
    /// 止まっているファイルと、ページキャッシュから読めているファイルの分は空けない
    fn free_a_read(
        &mut self,
        streams: &mut StreamMap<ProxyStream>,
        level: Option<u8>,
        ahead: u32,
        nothing_to_take: &mut bool,
    ) -> bool {
        // urgency が 1 つだけの接続
        let Some(level) = level else {
            return self.reads.as_ref().map_or(0, |r| r.get()) < CONN_READS;
        };
        let limit = CONN_READS.saturating_sub(ahead);
        // 全部を急ぐ方に空ける時は、捨てても読めないので捨てない
        if limit == 0 {
            return false;
        }
        let waiting = &self.waiting;
        while self.reads.as_ref().is_some_and(|r| r.get() >= limit) {
            if *nothing_to_take {
                return false;
            }
            // いちばん急がないもの。同じなら順番がいちばん後のもの
            let from = waiting
                .iter()
                .filter_map(|w| {
                    let id = w.id();
                    let ps = streams.get(&id)?;
                    let l = ps.drive_level();
                    (l > level && ps.body_pending.holds_unit()).then_some((l, id))
                })
                .max_by_key(|&(l, _)| l);
            let Some(ps) = from.and_then(|(_, id)| streams.get_mut(&id)) else {
                *nothing_to_take = true;
                return false;
            };
            if let BodyPending::File(file) = &mut ps.body_pending {
                file.reading = None;
            }
        }
        true
    }
}

/// [`FileBody::send_unit`] が送った量
struct UnitSent {
    bytes: usize,
    /// 送れる量をまだ使い切っていないかもしれない
    more: bool,
}

impl FileBody {
    /// 送れる量（`max` まで）を読んで送る。offload で読む時は、何も送らずに `call.wanted` へ置く。`Err` は続けられない
    /// （読めない・ファイルが縮んだ・送れない誤り）
    fn send_unit(
        &mut self,
        h3: &mut h3::Connection,
        conn: &mut H3Conn,
        stream_id: u64,
        max: usize,
        call: &mut DriveCall,
    ) -> Result<UnitSent, ()> {
        const NOTHING: UnitSent = UnitSent {
            bytes: 0,
            more: false,
        };
        let want = self.remaining.min(max as u64) as usize;
        let room = body_room(conn, stream_id, want)?;
        if room == 0 {
            return Ok(NOTHING);
        }
        if self.reading.is_some() {
            return self.send_read_unit(h3, conn, stream_id, room, &mut call.drained);
        }
        let mut buf = BytesMut::new();
        // バッファは読む量ちょうど（quiche が ACK まで持つので、大きいバッファの切れ端では全体が残る）
        let n = if cfg!(target_os = "linux") {
            crate::runtime::io::read_chunk_now(&self.file, &mut buf, self.offset, room)
                .map_err(|e| log_read_error(stream_id, &e))?
        } else {
            0
        };
        if n == 0 {
            call.wanted = Some((buf, room));
            return Ok(NOTHING);
        }
        let bytes = self.send_data(h3, conn, stream_id, &buf.freeze())?;
        // 読めた分が枠より少なければ、続きは offload で読む
        let more = n < room;
        Ok(UnitSent { bytes, more })
    }

    /// offload で読んだ塊を `room` まで送る（まだ読み終えていなければ何も送らない）。読む間にほかのストリームが接続の枠を
    /// 使っていれば余る。余りは接続の読みの数えごと戻し、枠が開いたら読み直さずに送る。塊を送り切ってファイルに残りが
    /// 在れば `drained` を足す
    #[inline(never)]
    fn send_read_unit(
        &mut self,
        h3: &mut h3::Connection,
        conn: &mut H3Conn,
        stream_id: u64,
        room: usize,
        drained: &mut u32,
    ) -> Result<UnitSent, ()> {
        let Some(rx) = self.reading.take() else {
            return Err(());
        };
        let (mut data, permit) = match rx.try_recv() {
            TryRecv::Item(unit) => unit.map_err(|e| log_read_error(stream_id, &e))?,
            TryRecv::Empty => {
                self.reading = Some(rx);
                return Ok(UnitSent {
                    bytes: 0,
                    more: false,
                });
            }
            TryRecv::Closed => return Err(()),
        };
        debug_assert!(data.len() <= PULL_UNIT);
        let bytes = if data.len() > room {
            self.send_data(h3, conn, stream_id, &data.slice(..room))?
        } else {
            self.send_data(h3, conn, stream_id, &data)?
        };
        data.advance(bytes);
        // 送り切れば接続の読みの数えが空く（ほかのファイルが進める）
        let more = data.is_empty();
        if !more {
            rx.put_back(Ok((data, permit)));
            self.reading = Some(rx);
        } else if self.remaining > 0 {
            *drained += 1;
        }
        Ok(UnitSent { bytes, more })
    }

    /// `offset` から読んだ `data` を送り、送った量だけ進める
    #[inline]
    fn send_data(
        &mut self,
        h3: &mut h3::Connection,
        conn: &mut H3Conn,
        stream_id: u64,
        data: &Bytes,
    ) -> Result<usize, ()> {
        let fin = data.len() as u64 == self.remaining;
        let bytes = match send_h3_body(h3, conn, stream_id, data, 0, fin) {
            BodySend::Done => data.len(),
            BodySend::Partial(n) => n,
            BodySend::Blocked => 0,
            BodySend::Error => return Err(()),
        };
        debug_assert_eq!(bytes, data.len(), "read more than the stream could send");
        self.offset += bytes as u64;
        self.remaining -= bytes as u64;
        Ok(bytes)
    }
}

/// 読みのタスク。`ready` はワーカーの数え（HTTP/2 と共有）がすぐ取れた時の、印とバッファ。空くのを待つ間は、バッファを
/// 持たない。待つ間にストリームが終われば読まない
async fn read_offloaded(
    tx: Sender<FileUnit>,
    file: Arc<std::fs::File>,
    offset: u64,
    len: usize,
    permit: ConnRead,
    ready: Option<(ReadSlot, BytesMut)>,
) {
    if tx.is_closed() {
        return;
    }
    let (slot, mut buf) = match ready {
        Some(ready) => ready,
        None => match ReadSlot::wait(&tx).await {
            Some(slot) => (slot, BytesMut::new()),
            None => return,
        },
    };
    // 渡されたバッファには、もう `len` の空きが在る（Linux）
    buf.reserve(len);
    let read = crate::runtime::io::read_chunk_offloaded(&file, buf, offset, len).await;
    drop(slot);
    let _ = tx.try_send(read.map(|buf| (buf.freeze(), permit)));
}

/// 今 DATA フレーム 1 つで送れる本文の量（`want` まで）。フレームの見出しの分を引くので、この量は全部が受け取られる。0 なら
/// 送れるのを待つ（フロー制御で止まったことは quiche が相手へ知らせる。同じ上限では 1 回だけ）
fn body_room(conn: &mut H3Conn, stream_id: u64, want: usize) -> Result<usize, ()> {
    let cap = conn.stream_capacity(stream_id).map_err(|_| ())?;
    // フレームの種類 1 バイトと、長さの可変長整数（`PULL_UNIT` までなので 4 バイトまで）
    let overhead = match cap.min(want) {
        0..=63 => 2,
        64..=16383 => 3,
        _ => 5,
    };
    if cap > overhead {
        return Ok(want.min(cap - overhead));
    }
    conn.stream_writable(stream_id, overhead + 1)
        .map(|_| 0)
        .map_err(|_| ())
}

const _: () = assert!(PULL_UNIT < 1 << 30);

/// 読めなかった（消えた装置・縮んだファイル）
#[cold]
fn log_read_error(stream_id: u64, e: &io::Error) {
    crate::logging::log_throttled!(
        warn,
        "[HTTP/3] cannot read a static file on stream {}: {}",
        stream_id,
        e
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 列の要素の種類の印は、大きいストリームの ID と混ざらない。数えは、入れても抜いてもファイルでない要素の数（B-938）
    #[test]
    fn b938_long_order_keeps_the_kind_apart_from_the_id() {
        for big in [(1u64 << 61) + 4, (1 << 62) - 12] {
            let mut long = LongStreams::default();
            long.push_back(Waiting::other(big));
            long.push_back(Waiting::file(big + 4));
            long.push_short(big + 8);
            let entries: Vec<_> = long.waiting.iter().map(|w| (w.id(), w.is_file())).collect();
            assert_eq!(
                entries,
                [(big + 8, true), (big, false), (big + 4, true)],
                "{big}"
            );
            assert_eq!((long.others, long.short), (1, 1));
            for (id, others) in [(big + 4, 1), (big, 0), (big + 8, 0)] {
                let at = long.position(id).expect("not in the order");
                long.remove_at(at);
                assert_eq!(long.others, others, "after removing {id}");
                assert_eq!(long.position(id), None);
            }
            assert_eq!((long.short, long.waiting.len()), (0, 0));
        }
    }
}

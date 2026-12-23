//! 大きい静的ファイルの本文（F-408）。接続の駆動が、送れる量だけをファイルから読んで、その場で quiche へ渡す。
//!
//! 要求のタスクは見出しの後に開いたファイル（`RespMsg::File`）を渡して終わる。送れるのを待つストリームが持つのは fd と
//! [`FileBody`] だけで、読んだ本文は持たない。QUIC の枠は ACK ごとに少しずつ開くので、HTTP/2（`proxy::h2::pull`）と違って
//! タスクとの往復を挟まない。
//!
//! ページキャッシュに無い塊（Linux 以外では全部の塊）だけは、短命のタスクが offload で読む。
// B-893: 以前は本文を丸ごと読んで送り終えるまで持った

use super::*;
use crate::file_reads::{ReadSlot, PULL_UNIT};
use crate::http3_stream::ConnWaker;
use crate::stream_channel::{Receiver, Sender, TryRecv};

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
    /// ファイルの続き。[`FileStreams::drive`] が送る（`drive_response_flush` は触らない）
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
}

/// 送っている途中のファイル。落とすと fd を閉じる（出した読みは、終わるまで自分の参照を持つ）
pub(super) struct FileBody {
    file: Arc<std::fs::File>,
    offset: u64,
    /// 残り（0 にはならない: 送り切ったら [`BodyPending::None`] にする）
    remaining: u64,
    /// offload へ出した読み
    reading: Option<Receiver<FileUnit>>,
}

/// offload で読んだ塊
type FileUnit = io::Result<(Bytes, ConnRead)>;

/// 接続の offload の読みの数え（[`CONN_READS`]）。リセットの後も、読みが終わるまで数える
struct ConnRead(Rc<Cell<u32>>);

impl Drop for ConnRead {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// 1 つの接続の、ファイルを送っているストリーム
#[derive(Default)]
pub(super) struct FileStreams {
    /// 待った順の ID。どれも表に在る（外す所が [`PrioLevels::forget_file`] で抜く）
    waiting: VecDeque<u64>,
    /// offload の読みの数え（最初に要る時に作る）
    reads: Option<Rc<Cell<u32>>>,
    /// 次の駆動では、ほかの応答より先に送る（最後に何かを送れた駆動で、ほかの応答だけが枠を使った）
    pub(super) first: bool,
}

/// [`FileStreams::drive`] の結果
#[derive(Default)]
pub(super) struct FilesDriven {
    /// 続けて駆動すれば、まだ進む
    pub(super) work: bool,
    /// 送った量
    pub(super) sent: u64,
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
        debug_assert!(ps.resp_started && len > 0);
        ps.body_pending = BodyPending::File(FileBody {
            file,
            offset: start,
            remaining: len,
            reading: None,
        });
        self.files.waiting.push_back(stream_id);
        self.bits |= PRIO_FILES;
    }

    /// 表から外したストリームを忘れる
    #[cold]
    #[inline(never)]
    pub(super) fn forget_file(&mut self, stream_id: u64) {
        self.files.waiting.retain(|&id| id != stream_id);
        self.settle_files();
    }

    /// ファイルのストリームが残っていなければ印を下ろす（表を 1 回回す駆動へ戻る）
    pub(super) fn settle_files(&mut self) {
        if self.files.waiting.is_empty() {
            self.bits &= !PRIO_FILES;
        }
    }
}

impl FileStreams {
    /// offload の読みの数え（使う試験は unix だけ）
    #[cfg(all(test, unix))]
    pub(super) fn reads(&self) -> u32 {
        self.reads.as_ref().map_or(0, |r| r.get())
    }

    /// ファイルのストリームを待った順に 1 回ずつ進める（`level` があれば、その urgency の回のものだけ）。`budget` は 1 回の
    /// 駆動で接続が送る量の残り。送れたものは列の後ろへ回し、送れないものは順番を保つ
    pub(super) fn drive(
        &mut self,
        h3: &mut h3::Connection,
        conn: &mut H3Conn,
        streams: &mut StreamMap<ProxyStream>,
        waker: &ConnWaker,
        level: Option<u8>,
        budget: &mut usize,
    ) -> FilesDriven {
        let mut driven = FilesDriven::default();
        let mut i = 0;
        for _ in 0..self.waiting.len() {
            if *budget == 0 {
                break;
            }
            let id = self.waiting[i];
            let Some(ps) = streams.get_mut(&id) else {
                self.waiting.remove(i);
                continue;
            };
            if level.is_some_and(|l| l != ps.drive_level()) {
                i += 1;
                continue;
            }
            let BodyPending::File(file) = &mut ps.body_pending else {
                self.waiting.remove(i);
                continue;
            };
            let Ok(sent) = file.send_unit(h3, conn, id, *budget, &mut self.reads, waker) else {
                // 切り詰めた本文を完結した応答に見せない
                let _ = end_stream_on_send_error(conn, id, ps);
                ps.body_pending = BodyPending::None;
                self.waiting.remove(i);
                driven.work = true;
                continue;
            };
            driven.work |= sent.more;
            if sent.bytes == 0 {
                i += 1;
                continue;
            }
            *budget -= sent.bytes;
            driven.sent += sent.bytes as u64;
            ps.send_watch.sent += sent.bytes as u64;
            self.waiting.remove(i);
            if file.remaining == 0 {
                ps.body_pending = BodyPending::None;
                ps.resp_fin_sent = true;
                driven.work = true;
            } else {
                self.waiting.push_back(id);
            }
        }
        driven.work |= *budget == 0;
        driven
    }
}

/// [`FileBody::send_unit`] が送った量
struct UnitSent {
    bytes: usize,
    /// 送れる量をまだ使い切っていないかもしれない
    more: bool,
}

impl FileBody {
    /// 送れる量（`max` まで）を読んで送る。`Err` は続けられない（読めない・ファイルが縮んだ・送れない誤り）
    fn send_unit(
        &mut self,
        h3: &mut h3::Connection,
        conn: &mut H3Conn,
        stream_id: u64,
        max: usize,
        reads: &mut Option<Rc<Cell<u32>>>,
        waker: &ConnWaker,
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
        // `more`: offload で読んだ塊は、送ると接続の読みの数えが空く。読めた分が枠より少なければ、続きは offload で読む
        let (mut data, more, _permit) = match &self.reading {
            Some(rx) => {
                let unit = match rx.try_recv() {
                    TryRecv::Item(unit) => unit,
                    TryRecv::Empty => return Ok(NOTHING),
                    TryRecv::Closed => return Err(()),
                };
                self.reading = None;
                let (data, permit) = unit.map_err(|e| log_read_error(stream_id, &e))?;
                (data, true, Some(permit))
            }
            None => {
                let mut buf = BytesMut::new();
                // バッファは読む量ちょうど（quiche が ACK まで持つので、大きいバッファの切れ端では全体が残る）
                let n = if cfg!(target_os = "linux") && !cfg!(test) {
                    crate::runtime::io::read_chunk_now(&self.file, &mut buf, self.offset, room)
                        .map_err(|e| log_read_error(stream_id, &e))?
                } else {
                    0
                };
                if n == 0 {
                    self.start_read(buf, room, reads, waker);
                    return Ok(NOTHING);
                }
                (buf.freeze(), n < room, None)
            }
        };
        debug_assert!(data.len() <= PULL_UNIT);
        // 読む間に、ほかのストリームが接続の枠を使うことがある。余りは捨てて、枠が開いてから読み直す
        data.truncate(room);
        let fin = data.len() as u64 == self.remaining;
        let bytes = match send_h3_body(h3, conn, stream_id, &data, 0, fin) {
            BodySend::Done => data.len(),
            BodySend::Partial(n) => n,
            BodySend::Blocked => 0,
            BodySend::Error => return Err(()),
        };
        debug_assert_eq!(bytes, data.len(), "read more than the stream could send");
        self.offset += bytes as u64;
        self.remaining -= bytes as u64;
        Ok(UnitSent { bytes, more })
    }

    /// `len` バイトの読みを offload へ出す（接続の数えが空いていれば）。終わればタスクが接続を起こす。`buf` は空で、待たずに
    /// 読もうとして確保した物（在れば、ワーカーの空きを待たない読みが使う）
    fn start_read(
        &mut self,
        buf: BytesMut,
        len: usize,
        reads: &mut Option<Rc<Cell<u32>>>,
        waker: &ConnWaker,
    ) {
        let reads = reads.get_or_insert_with(Rc::default);
        if reads.get() >= CONN_READS {
            return;
        }
        reads.set(reads.get() + 1);
        let permit = ConnRead(Rc::clone(reads));
        let (tx, rx) = crate::stream_channel::channel(1);
        self.reading = Some(rx);
        let (file, offset, waker) = (Arc::clone(&self.file), self.offset, waker.clone());
        let ready = ReadSlot::try_take().map(|slot| (slot, buf));
        crate::runtime::spawn(async move {
            read_offloaded(tx, file, offset, len, permit, ready).await;
            waker.notify();
        });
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

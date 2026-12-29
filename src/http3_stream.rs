//! # HTTP/3 ストリーミングプロキシ機構（F-32）
//!
//! HTTP/3 のリクエスト／レスポンスボディを **オンメモリに全溜めせず**、フレーム単位で
//! バックエンド⇔クライアント間をストリーミング転送するための機構を提供する。
//!
//! ## アクターモデル（thread-per-core・ロックフリー）
//!
//! quiche の `Connection` / `h3::Connection` は `Send` でなく、UDP I/O・ACK・フロー制御を
//! 単一スレッドの **メインループ**（[`crate::http3_server`] の `run_http3_server_async`）が
//! 専有して駆動する。そのため「バックエンドへの TCP I/O」をメインループ内で同期的に行うと
//! QUIC コネクション全体（他ストリームの ACK 含む）が停止してしまう。
//!
//! 本モジュールは次の 2 アクターを **単一スレッド非同期チャネル + Notify** で接続する:
//!
//! - **メインループ（QUIC/H3 アクター）**: `conn.send/recv`・`h3.poll/send_response/send_body/
//!   recv_body` を唯一駆動する。レスポンスは [`Receiver`]`<``RespMsg``>` から受け取って
//!   `send_body`、リクエストボディは `recv_body` して [`Sender`]`<`[`bytes::Bytes`]`>` へ流す。
//! - **バックエンドタスク（TCP I/O アクター）**: [`crate::runtime::tcp::TcpStream`]（io_uring）で
//!   バックエンドへ非同期接続し、リクエスト head 送出 → リクエストボディを chunked 逐次転送 →
//!   レスポンス head/body を逐次受信して `RespMsg` としてメインループへ送る。
//!
//! チャネルは [`Rc`]`<`[`RefCell`]`>` ベースで **アトミック・ロックを一切使わない**
//! （同一スレッド内の瞬間的 borrow のみ。本クレートの `ConnectionMap` 等と同方針）。
//! 有界チャネルにより、クライアント遅延 → レスポンスチャネル満杯 → バックエンド read 停止、
//! バックエンド遅延 → リクエストチャネル満杯 → `recv_body` 停止 → QUIC フロー制御で
//! クライアント送信停止、という **バックプレッシャ**が双方向に自然伝播する。プロセスの
//! ヒープ保持は「並行ストリーム数 × 1 ストリームあたり有界バッファ」に収まり、**RSS は
//! 総ペイロードサイズに比例しない**。
//!
//! ボディは [`bytes::Bytes`]（参照カウント）でアクター境界を越えて受け渡し、ディープコピーを
//! しない（quiche の `send_body`/`recv_body` が内部で行うコピーは quiche API 由来の不可避分のみ）。

#![cfg(feature = "http3")]

use crate::runtime::handle::AsRawFd;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::rc::Rc;
use std::time::Duration;

use bytes::Bytes;
use ftlog::{debug, warn};

use crate::config::UpstreamServer;
use crate::runtime::tcp::TcpStream;
use crate::{AcceptedEncoding, CompressionConfig};

// ============================================================================
// アクターモデル共通プリミティブの再エクスポート（F-116 で stream_channel へ抽出）
// ============================================================================
//
// `H3Notify` / `channel` / `Sender` / `Receiver` / `TrySendError` / `TryRecv` は
// HTTP/2 多重化と共有するため [`crate::stream_channel`] へ移設した。HTTP/3 側は
// 従来の呼び出し名（`H3Notify` 等）を保つため型エイリアス付きで再エクスポートする。
pub(crate) use crate::stream_channel::{
    channel, Notify as H3Notify, Receiver, Sender, TryRecv, TrySendError,
};

/// 応答のチャネルの送信端（要求のタスク）。上流の待ちの見張り [`UpstreamWatch`] をチャネルと同じ確保に持つ（B-901。
/// 型を分けるのは HTTP/2 と要求の本文のチャネルを太らせないため）
pub(crate) type RespSender = Sender<RespMsg, UpstreamWatch>;
/// 応答のチャネルの受信端（メインループのストリーム）。落とすと、その場で上流の往復を打ち切る
pub(crate) type RespReceiver = Receiver<RespMsg, UpstreamWatch>;

/// 応答のチャネルを作る
#[inline]
pub(crate) fn resp_channel(cap: usize) -> (RespSender, RespReceiver) {
    crate::stream_channel::channel_with_side(cap)
}

// ============================================================================
// F-151: バックエンド通知の per-connection 化
// ============================================================================

/// 接続 ID を持ち回るための共有ハンドル（F-151 レビュー修正）。
///
/// `quiche::ConnectionId<'static>` は内部が `Vec<u8>` のため、素の `clone()` は
/// 呼び出しのたびにヒープ確保（malloc）を伴う。ダーティキュー/タイマーヒープ/起床キューは
/// いずれも「同じ接続 ID を何度も複製して受け渡す」ホットパス（レスポンスボディの
/// チャンクごと・バックエンド通知のたびに発生し得る）であるため、`Rc` で包んで
/// `clone()` を参照カウント +1 のみ（malloc なし）に落とす。`HashMap`（`ConnectionMap`）の
/// キー自体は従来どおり素の `ConnectionId<'static>` のままでよく、ルックアップ時は
/// `&**key`（`Rc` → `ConnectionId` の deref）で行う。
pub(crate) type ConnKey = Rc<quiche::ConnectionId<'static>>;

/// メインループが drain する「起床した接続」の共有キュー。
///
/// バックエンドタスクが [`ConnWaker::notify`] を呼ぶ際に自分の接続 ID をここへ積む。
/// メインループは `select` から戻るたびにこのキューを drain し、積まれた接続だけを
/// ダーティ化する（従来は 1 本の `H3Notify` で起こすだけで「どの接続が進んだか」が
/// 分からず全接続を駆動していた）。`Rc<RefCell<..>>` は本クレートの `ConnectionMap` と
/// 同じ単一スレッド・ロックフリー方針。
///
/// F-161: 要素は `(ConnKey, Rc<ConnShared>)`。第 2 要素は当該接続の共有の状態（全クローンで共有）で、
/// drain 時にその `queued` フラグを `false` へ戻すことでコアレッシングする
/// （詳細は [`ConnWaker`] のドキュメントを参照）。
pub(crate) type WakeQueue = Rc<RefCell<VecDeque<(ConnKey, Rc<ConnShared>)>>>;

/// 接続ごとに 1 つ、その接続の [`ConnWaker`] のすべてのクローンで共有する状態（接続の生成時に 1 回だけ確保する）。
pub(crate) struct ConnShared {
    /// F-161: 既に `wake_queue` へ自 cid を積んであるか。メインループが drain するときに false へ戻す。
    queued: Cell<bool>,
    /// 接続の両端（Proxy-Wasm の `source.*`・`destination.*`。B-562）。それを読めるモジュールのルートの要求が最初に
    /// 来たときに作り、同じ接続の後の要求は参照を使う（[`ConnWaker::wasm_conn`]）
    #[cfg(feature = "wasm")]
    wasm_conn: RefCell<Option<std::sync::Arc<crate::wasm::ConnAddrs>>>,
}

// 接続ごとの確保（`Rc<ConnShared>`）を太らせない: Wasm なしは前の `Rc<Cell<bool>>` と同じ 1 バイト、Wasm ありは接続の両端の
// 参照の分だけ。クライアントの IP アドレスの文字列はここに置かない（拡張 CONNECT のトンネルは自分の要求に持つ。
// [`crate::proxy::ws_tunnel::TunnelRequest::h3_client_ip`]。B-562）
#[cfg(all(target_pointer_width = "64", feature = "wasm"))]
const _: () = assert!(std::mem::size_of::<ConnShared>() == 24);
#[cfg(not(feature = "wasm"))]
const _: () = assert!(std::mem::size_of::<ConnShared>() == 1);

impl ConnShared {
    /// メインループが起床キューから取り出した（次の `notify()` は再びキューへ積む）
    #[inline]
    pub(crate) fn drained(&self) {
        self.queued.set(false);
    }
}

/// バックエンドタスク → メインループの起床通知を per-connection 化したラッパー（F-151）。
///
/// 内部の `H3Notify` はそのままメインループの `select` 待機対象として使う（起床自体は
/// 引き続き 1 本の Notify で行う）。`notify()` を呼ぶ**前**に自 cid を [`WakeQueue`] へ
/// push することで、メインループがどの接続の何が進んだかを知り、全接続ではなく
/// 起こされた接続だけをダーティ化できるようにする。
///
/// F-161: レスポンスボディのチャンクごとに `notify()` が呼ばれるが、メインループが
/// drain するまでは 2 回目以降の push は完全な無駄（`mark_dirty` は `dirty` フラグにより
/// 2 回目以降は何もしない）。`queued`（接続ごとに共有する [`ConnShared`] のフラグ）で
/// 「既に `wake_queue` へ自 cid を積んである」ことを表し、積んである間は push を省く。
#[derive(Clone)]
pub(crate) struct ConnWaker {
    /// 自接続の ID（`ConnectionMap` のキーと同じ値を指す `Rc` ハンドル）。
    cid: ConnKey,
    /// メインループが drain する共有起床キュー。
    wake_queue: WakeQueue,
    /// メインループの select を起こす実体。
    notify: H3Notify,
    /// 接続内の全クローンで共有する状態（F-161 の `queued` フラグ・B-562 の接続の両端）。
    shared: Rc<ConnShared>,
}

impl ConnWaker {
    pub(crate) fn new(cid: ConnKey, wake_queue: WakeQueue, notify: H3Notify) -> Self {
        Self {
            cid,
            wake_queue,
            notify,
            shared: Rc::new(ConnShared {
                queued: Cell::new(false),
                #[cfg(feature = "wasm")]
                wasm_conn: RefCell::new(None),
            }),
        }
    }

    /// 接続の両端（Proxy-Wasm の `source.*`・`destination.*`。B-562）。接続で最初に要るときに作り、後の要求は同じものの
    /// 参照を返す。相手のアドレスが変わった（QUIC の接続の移動）ら作り直す。`local` はワーカーが受けているソケットの
    /// アドレス（読むのにシステムコールが要らないので、いつも入れる）。IPv4 射影のアドレスは IPv4 にする（比べるのも
    /// IPv4 にした値で。[`crate::wasm::ConnAddrs::new`]）
    #[cfg(feature = "wasm")]
    #[inline(never)]
    pub(crate) fn wasm_conn(
        &self,
        peer: std::net::SocketAddr,
        local: Option<std::net::SocketAddr>,
    ) -> std::sync::Arc<crate::wasm::ConnAddrs> {
        let peer = crate::wasm::canonical_addr(peer);
        let mut conn = self.shared.wasm_conn.borrow_mut();
        match &*conn {
            Some(c) if c.peer == peer => c.clone(),
            _ => {
                let c = std::sync::Arc::new(crate::wasm::ConnAddrs::new(peer, local, true));
                *conn = Some(c.clone());
                c
            }
        }
    }

    /// メインループを起こす。呼び出し前に自 cid を起床キューへ積むため、メインループ側は
    /// 「どの接続が起こされたか」を取りこぼさずに把握できる。
    ///
    /// `self.cid.clone()`（`Rc::clone`）は参照カウント +1 のみで malloc を伴わない
    /// （`ConnKey` の意図どおり）。レスポンスボディのチャンクごとに呼ばれ得るホットパスの
    /// ため、ここで `ConnectionId` のディープコピーが発生しないことが重要。
    ///
    /// F-161: `queued` が既に `true` なら（前回の notify がまだ drain されていなければ）
    /// push を省く。`Cell::replace` で読み取りと設定を 1 操作にし、二重 push を防ぐ。
    /// `H3Notify::notify()` 自体は内部で bool コアレッシング済みのため常に呼んでよい
    /// （安価）。
    pub(crate) fn notify(&self) {
        if !self.shared.queued.replace(true) {
            self.wake_queue
                .borrow_mut()
                .push_back((self.cid.clone(), self.shared.clone()));
        }
        self.notify.notify();
    }
}

// ============================================================================
// バックエンド I/O 抽象（F-44: 平文 TCP / TLS バックエンドの全二重ストリーミング）
// ============================================================================

/// バックエンドへの接続。平文 TCP または TLS（rustls / kTLS）。
///
/// アップロード（リクエストボディ送信）とレスポンス受信は **同一タスク内で
/// `select_biased!` により並行駆動**されるため、read / write とも `&self` で
/// 呼べる必要がある。平文は io_uring `TcpStream` がもともと `&self` API。TLS は
/// [`TlsBackend`] が rustls セッションを `RefCell` で内包し、**借用を `.await` を
/// 跨いで保持しない**よう read / write の状態機械を実装する（thread-per-core 前提）。
pub(crate) enum BackendIo {
    /// 平文 TCP（従来経路）。
    Plain(TcpStream),
    /// TLS バックエンド（rustls ユーザー空間 or kTLS 移行済み）。
    Tls(Box<TlsBackend>),
}

impl BackendIo {
    /// 基盤ソケットの fd（B-93 の生存確認に使う）。
    fn raw_fd(&self) -> crate::runtime::handle::RawFd {
        match self {
            BackendIo::Plain(s) => s.as_raw_fd(),
            BackendIo::Tls(t) => t.inner.as_raw_fd(),
        }
    }

    /// B-661: プールのアイドルの接続に未読のバイトが届いていたとき、まだ次の要求に使えるか（`MSG_PEEK` が未読の
    /// データを見つけたときだけ呼ぶ）。平文は偽（前の応答の残り）。TLS は [`TlsBackend::pooled_unread_reusable`]
    fn pooled_unread_reusable(&self) -> bool {
        match self {
            BackendIo::Plain(_) => false,
            BackendIo::Tls(t) => t.pooled_unread_reusable(),
        }
    }

    /// B-104: プールへ返してよい状態か（TLS は復号済みで未消費の平文が残っていないこと）。B-661: TLS は close_notify を
    /// 受けていないことも見る（上流が応答の最後のレコードのすぐ後ろに送り、TCP は開けたままの接続。ソケットに未読のバイトが
    /// 残らないのでプールの確認は素通りし、次の要求が書いた先で EOF を読んで 502 になった）
    fn is_clean(&self) -> bool {
        match self {
            BackendIo::Plain(_) => true,
            BackendIo::Tls(t) => !t.close_notify.get() && t.drained.borrow().is_empty(),
        }
    }

    /// 直前の EOF が相手の正しい終了か（平文は常に真、TLS は close_notify を受けたときだけ真）。
    /// EOF で区切る応答で、切れた接続を完了と取り違えないために使う（F-282）。
    fn eof_was_clean(&self) -> bool {
        match self {
            BackendIo::Plain(_) => true,
            BackendIo::Tls(t) => t.close_notify.get(),
        }
    }

    /// 所有バッファへ読み取る（EAGAIN 時は POLL_ADD で待機、ビジースピンしない）。
    async fn read_into(&self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        match self {
            BackendIo::Plain(s) => read_tcp(s, buf).await,
            BackendIo::Tls(t) => t.read_into(buf).await,
        }
    }

    /// 所有バッファ（`Bytes`）を全量書き込む（部分書き込み・EAGAIN を処理）。
    /// ソケットが受け取るたびに `watch` へ進みを記す（B-901）
    async fn write_all(&self, data: Bytes, watch: &UpstreamWatch) -> io::Result<()> {
        match self {
            BackendIo::Plain(s) => write_all_tcp(s, data, watch).await,
            BackendIo::Tls(t) => t.write_all(data, watch).await,
        }
    }
}

// ============================================================================
// 上流の待ちの見張り（B-901）
// ============================================================================

/// 上流との間で何も進まない時間の上限（秒）。見出しは要求を最後に書いてから、本文は最後の断片から数える
pub(crate) const UPSTREAM_STALL_SECS: u64 = 30;

/// [`UpstreamWatch::guard`] が往復を打ち切った理由
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitEnd {
    /// 期限の間、上流との間で何も進まなかった
    Stalled,
    /// 応答の受け手（メインループのストリーム）が無くなった = クライアントが去った
    ClientGone,
}

/// HTTP/3 の下流 → 上流の 1 要求の待ちの見張り（B-901）。応答のチャネルと同じ確保に在り（[`RespSender`]）、要求のタスクと
/// メインループが共有する。
///
/// 以前は期限を上流の読みの前に比べるだけで、読みの待ちそのものは終わらず（黙った上流でタスクと接続が残る）、期限が応答の
/// 全体に掛かるので進んでいる長い応答を切った。要求ごとのタイマーは持たない: 往復の側は進んだときに粗い時刻を 1 つ書き、
/// 期限はメインループの 1 秒ごとの見回り（`check_stalled_bodies`）が確かめる。打ち切りは印を立てて起こすだけで、往復を
/// 落とすのは [`Self::guard`]。クライアントが去ったことは、受信端が落ちたとき（[`crate::stream_channel::Side`]）に
/// その場で知らせる。
///
/// 進みに数えるのは、上流のソケットが要求のバイトを受け取ったことと、見出しがそろった後に本文が届いたこと。見出しの途中の
/// バイト・1xx は数えない（見出しがそろうまでの全体を、要求を最後に書いてからの期限で抑える。少しずつ送る上流に延ばさせない）
#[derive(Default)]
pub(crate) struct UpstreamWatch {
    /// 最後に進んだ時刻（[`crate::runtime::time::coarse_now`]）。None は期限を見ない間: 往復の外・見出しがそろう前の、
    /// 上流のせいでない待ち（要求の本文の続きをクライアントから待つ・自分の期限を持つ接続と握手）・HTTP/2 の上流
    /// （応答の受け取りごとの期限を持つ）
    last: Cell<Option<std::time::Instant>>,
    /// 応答の見出しがそろった
    head_done: Cell<bool>,
    /// 打ち切りの印
    end: Cell<Option<WaitEnd>>,
    /// 往復を待っているタスク（[`Self::guard`] の間だけ）
    waker: RefCell<Option<std::task::Waker>>,
    /// 応答の本文が長いと、見出しの長さで分かった（[`Self::declare_length`]）
    long_body: Cell<bool>,
}

impl crate::stream_channel::Side for UpstreamWatch {
    #[inline]
    fn receiver_dropped(&self) {
        self.stop(WaitEnd::ClientGone);
    }
}

impl UpstreamWatch {
    /// 中継する本文の長さ。見出しを積む前に呼ぶ（B-938）
    #[inline]
    pub(crate) fn declare_length(&self, len: u64) {
        if len > crate::http3_server::LONG_BODY {
            self.long_body.set(true);
        }
    }

    /// 応答の本文が長いと分かっている（偽は、短いか、長さが分からない）
    #[inline]
    pub(crate) fn long_body(&self) -> bool {
        self.long_body.get()
    }

    #[inline]
    fn progress(&self) {
        self.last.set(Some(crate::runtime::time::coarse_now()));
    }

    /// HTTP/1.1 の往復を始める（再送も）
    pub(crate) fn begin(&self) {
        self.head_done.set(false);
        self.progress();
    }

    #[inline]
    fn head_done(&self) {
        self.head_done.set(true);
        self.progress();
    }

    /// 上流のせいでない待ちに入る。見出しがそろった後は期限を止めない（両方向とも動かない応答を残さない）
    #[inline]
    fn pause(&self) {
        if !self.head_done.get() {
            self.last.set(None);
        }
    }

    #[inline]
    fn resume(&self) {
        self.progress();
    }

    /// 打ち切りの印を立て、往復を待っているタスクを起こす
    #[inline]
    pub(crate) fn stop(&self, end: WaitEnd) {
        self.end.set(Some(end));
        let waker = self.waker.borrow_mut().take();
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// メインループの見回り。`limit` の間進んでいなければ往復を打ち切る。`client_slow` は応答のチャネルが満杯のとき:
    /// 待っているのはクライアントの受け取り（メインループの `send_watch` が見る）なので、数え直す
    pub(crate) fn check(&self, now: std::time::Instant, limit: Duration, client_slow: bool) {
        let Some(last) = self.last.get() else {
            return;
        };
        if client_slow {
            self.last.set(Some(now));
        } else if now.saturating_duration_since(last) >= limit {
            self.last.set(None);
            self.stop(WaitEnd::Stalled);
        }
    }

    /// 往復 `run` を進め、打ち切りの印が立ったら理由を返す。その後、呼び出し側は `run` を落とす（上流の接続は `run` の中に
    /// 在り、落とすと閉じる。プールへ返るのは `run` が終わったときだけ）。タイマーは持たない
    pub(crate) async fn guard<T>(
        &self,
        mut run: std::pin::Pin<&mut impl std::future::Future<Output = T>>,
    ) -> Result<T, WaitEnd> {
        use std::task::Poll;
        /// 往復の外では期限を見ず、起こす相手も持たない
        struct Outside<'a>(&'a UpstreamWatch);
        impl Drop for Outside<'_> {
            fn drop(&mut self) {
                self.0.last.set(None);
                self.0.waker.borrow_mut().take();
                // 期限の印はその往復だけのもの（この後の 504 は送る）。去ったクライアントは戻らない
                if self.0.end.get() == Some(WaitEnd::Stalled) {
                    self.0.end.set(None);
                }
            }
        }
        let _outside = Outside(self);
        // 始める前にクライアントが去っていれば、上流へつながない
        if let Some(end) = self.end.get() {
            return Err(end);
        }
        std::future::poll_fn(|cx| {
            // 印より先に往復を進める: クライアントが去ったことを往復が自分で知って終われるなら（本文の最初の断片の前で
            // 切れた要求。上流へは何も書いていない）、つないだ接続をプールへ返せる（B-616）
            if let Poll::Ready(r) = run.as_mut().poll(cx) {
                return Poll::Ready(Ok(r));
            }
            if let Some(end) = self.end.get() {
                return Poll::Ready(Err(end));
            }
            let mut waker = self.waker.borrow_mut();
            if !waker.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                *waker = Some(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }

    /// 自分の期限を持つ上流の往復（HTTP/2 の上流の溜める経路）を、クライアントが去ったら打ち切る（`ConnectionAborted`）
    #[cfg(feature = "http2")]
    pub(crate) async fn until_client_gone<T>(
        &self,
        run: impl std::future::Future<Output = T>,
    ) -> io::Result<T> {
        let run = std::pin::pin!(run);
        let ended = self.guard(run).await;
        ended.map_err(|_| io::Error::from(io::ErrorKind::ConnectionAborted))
    }
}

/// 上流が期限の間進まなかった要求の記録（相手が要求ごとに起こせるので間引く）
#[cold]
fn log_upstream_stalled() {
    crate::logging::log_throttled!(
        warn,
        "[HTTP/3] upstream made no progress for {} seconds; closing the connection to it",
        UPSTREAM_STALL_SECS
    );
}

/// TLS バックエンドの全二重ラッパー（F-44）。
///
/// `KtlsClientStream` / `SimpleTlsClientStream` の I/O は `&mut self` を要求するため、
/// アップロードとレスポンス受信の同一タスク内並行駆動（`&self` 共有）ができない。
/// 本型はハンドシェイク済みストリームを `into_parts()` で分解して受け取り、
/// rustls セッションを `RefCell` に置いて read / write を `&self` で提供する。
///
/// **不変条件**: `RefCell` の借用は同期区間のみで完結し、`.await`（`readable()` /
/// `writable()`）を跨いで保持しない。single-thread executor 上でのみ使用する。
pub(crate) struct TlsBackend {
    /// 基盤 TCP ストリーム（`readable()` / `writable()` の POLL_ADD 待機に使用）。
    inner: TcpStream,
    /// ユーザー空間 rustls セッション。kTLS 移行済み（生ソケット I/O 可能）なら `None`。
    session: Option<RefCell<rustls::ClientConnection>>,
    /// rustls が復号済みの平文の退避バッファ（received_plaintext 上限溢れ防止兼リード供給源）。
    drained: RefCell<Vec<u8>>,
    /// 暗号文読み取りスクラッチ（確保再利用。借用は await を跨がないため take/replace で移動）。
    read_scratch: RefCell<Vec<u8>>,
    /// TLS レコード書き出しスクラッチ（同上）。
    write_scratch: RefCell<Vec<u8>>,
    /// 相手の close_notify を受けた（F-282: EOF で区切る応答の切り詰めを見分ける）
    close_notify: Cell<bool>,
    /// 前に実行器へ戻ってから続けた、生の読み書きの回数（読みと書きの合計。[`RAW_RUN_MAX`]）
    #[cfg(veil_rt_uring)]
    raw_run: Cell<u8>,
}

/// TLS スクラッチバッファサイズ（rustls の最大レコード長 16KB に合わせる）。
const TLS_SCRATCH: usize = 16 * 1024;

/// io_uring で、実行器へ戻らずに続ける生の読み書きの回数の上限（B-900）。生の `read(2)`・`write(2)` は待たないので、数えないと、
/// 上流が遅れずに送る・受け取る間、呼ぶ側の輪が 1 度も `Pending` を返さない。値は reactor の協調の予算（`COOP_BUDGET`。
/// `CoopTick` で数える）とそろえ、隣のタスクを待たせる量をランタイムによらず同じにする。読みは最大 256 KiB の暗号文、書きは
/// `write_tls` の 16 回ぶん（rustls の送信待ちの上限が 1 回 64 KiB なので、最大 約 1 MiB）
#[cfg(veil_rt_uring)]
const RAW_RUN_MAX: u8 = 16;

impl TlsBackend {
    /// ハンドシェイク済みストリームの構成要素からラッパーを構築する。
    ///
    /// `session` が `None` の場合は kTLS 移行済みで、生ソケット I/O（io_uring）を使う。
    fn new(inner: TcpStream, session: Option<rustls::ClientConnection>, drained: Vec<u8>) -> Self {
        // 生 read/write（ノンブロッキング前提）を行うため O_NONBLOCK を保証する
        // （io_uring の CONNECT は O_NONBLOCK を保証しない。ktls_rustls::connect と同方針）。
        #[cfg(unix)]
        {
            let fd = inner.as_raw_fd();
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL, 0);
                if flags >= 0 && (flags & libc::O_NONBLOCK) == 0 {
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
        }
        Self {
            inner,
            session: session.map(RefCell::new),
            drained: RefCell::new(drained),
            read_scratch: RefCell::new(vec![0u8; TLS_SCRATCH]),
            write_scratch: RefCell::new(Vec::with_capacity(TLS_SCRATCH)),
            close_notify: Cell::new(false),
            #[cfg(veil_rt_uring)]
            raw_run: Cell::new(0),
        }
    }

    /// B-661: プールのアイドルの接続に届いていた未読のバイトが、握手のレコード（NewSessionTicket 等）だけか。ユーザー空間の
    /// rustls は届いたレコードを読んで調べる（[`crate::pool::tls_unread_only_handshake`]）。kTLS へ移った接続（セッション
    /// が無い）は偽: カーネルは平文だけを返し、制御のレコードは `MSG_PEEK` が `EIO`（閉じた接続）で返すので、見えている
    /// 未読のバイトは上流が書いた古い応答
    fn pooled_unread_reusable(&self) -> bool {
        match &self.session {
            Some(cell) => crate::pool::tls_unread_only_handshake(
                self.inner.as_raw_fd(),
                &mut cell.borrow_mut(),
            ),
            None => false,
        }
    }

    /// ドレイン済み平文を `buf` 先頭へコピーして返す（無ければ `None`）。
    ///
    /// 読み取りバッファは長さでなく容量まで書いてよい（生ソケットの読み取り（`IoBufMut for Vec`）と同じ。長さは
    /// 読んだ分になる）。応答の読み取りはゼロで埋めない容量だけのバッファを渡す
    fn copy_drained(&self, buf: &mut Vec<u8>) -> Option<usize> {
        let mut d = self.drained.borrow_mut();
        if d.is_empty() {
            return None;
        }
        let n = d.len().min(buf.capacity());
        buf.clear();
        buf.extend_from_slice(&d[..n]);
        d.drain(..n);
        Some(n)
    }

    /// 平文を読み取る。復号済みバッファ → rustls セッション → 生ソケットの順に供給する。
    async fn read_into(&self, mut buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        if let Some(n) = self.copy_drained(&mut buf) {
            return (Ok(n), buf);
        }
        let cell = match &self.session {
            // kTLS 移行済み: カーネルが復号するため生ソケット read でよい。
            None => return self.read_ktls(buf).await,
            Some(c) => c,
        };
        let fd = self.inner.as_raw_fd();
        loop {
            // rustls 内に滞留する平文を排出（借用は同期区間のみ）。
            {
                let mut conn = cell.borrow_mut();
                let mut d = self.drained.borrow_mut();
                drain_plaintext(&mut d, &self.close_notify, &mut conn.reader());
            }
            if let Some(n) = self.copy_drained(&mut buf) {
                return (Ok(n), buf);
            }

            // 暗号文を生ソケットから読み rustls へ供給する。生の読みは待たないので、読む前に、続けた回数の上限で実行器へ
            // 戻る（reactor は協調の予算。B-816・B-881・B-900）。平文が出る・出ないによらず数える
            #[cfg(veil_rt_reactor)]
            crate::tls_writev::CoopTick.await;
            #[cfg(veil_rt_uring)]
            if self.raw_run.get() >= RAW_RUN_MAX {
                crate::runtime::yield_now().await;
                self.raw_run.set(0);
            }
            let mut cipher = self.read_scratch.take();
            match raw_fd_read(fd, &mut cipher) {
                Ok(0) => {
                    self.read_scratch.replace(cipher);
                    return (Ok(0), buf); // EOF（close_notify なしも HTTP/1.1 では正常終了扱い）
                }
                Ok(n) => {
                    #[cfg(veil_rt_uring)]
                    self.raw_run.set(self.raw_run.get() + 1);
                    // この読みで平文が出なかったか（最初の周の前は空。輪の先頭で全部返している）
                    #[cfg(veil_rt_uring)]
                    let mut quiet = true;
                    let res = {
                        let mut conn = cell.borrow_mut();
                        let mut consumed = 0;
                        let mut err = None;
                        while consumed < n {
                            match conn.read_tls(&mut &cipher[consumed..n]) {
                                // rustls は close_notify の後のデータを受け取らない（捨てる）。平文を返し終えていれば
                                // 読み続けずに EOF を返す（B-691）
                                Ok(0) if self.drained.borrow().is_empty() => {
                                    self.read_scratch.replace(cipher);
                                    return (Ok(0), buf);
                                }
                                Ok(0) => break,
                                Ok(r) => consumed += r,
                                Err(e) => {
                                    err = Some(e);
                                    break;
                                }
                            }
                            if let Err(e) = conn.process_new_packets() {
                                err = Some(io::Error::new(io::ErrorKind::InvalidData, e));
                                break;
                            }
                            // 復号済み平文を都度退避する。rustls は受信平文が 16KB
                            // （DEFAULT_RECEIVED_PLAINTEXT_LIMIT）を超えると次の read_tls を
                            // "received plaintext buffer full" で拒否するため、1 回の生 read
                            // （最大 16KB の暗号文 = 複数レコード）をまとめて投入すると
                            // 平文を排出しないまま上限に達してエラーになる
                            // （macOS 実機の E2E で 1.2MB のアップロード折り返しが途中で切れた）。
                            // close_notify を受けたかの印（F-282: EOF で区切る応答の完了の判定に使う）も、ここで立つ
                            let mut d = self.drained.borrow_mut();
                            drain_plaintext(&mut d, &self.close_notify, &mut conn.reader());
                            #[cfg(veil_rt_uring)]
                            {
                                quiet = d.is_empty();
                            }
                        }
                        err
                    };
                    self.read_scratch.replace(cipher);
                    if let Some(e) = res {
                        return (Err(e), buf);
                    }
                    // B-881: 平文の出なかった短い読みは受信の列を読み切ったので、空振りの `read(2)` をせずに可読を待つ。満杯なら
                    // 続きが在り得る（最大の大きさのレコードは 1 回の読みに収まらない）ので、譲らずに読む。平文の出ない
                    // レコードが途切れずに届く間は、上の回数の上限で戻る（B-900）。close_notify は可読では通知されない
                    // （B-691）ので、待たない
                    #[cfg(veil_rt_uring)]
                    if quiet && n < TLS_SCRATCH && !self.close_notify.get() {
                        if let Err(e) = self.inner.readable().await {
                            return (Err(e), buf);
                        }
                        self.raw_run.set(0);
                    }
                    // ループ先頭で平文を排出して返す。
                }
                // B-691: close_notify を受けていて平文が残っていない: TCP が閉じるのを待たずに EOF を返す（その後の RST も
                // 誤りにしない）。kTLS の受信と同じ
                Err(_) if self.close_notify.get() => {
                    self.read_scratch.replace(cipher);
                    return (Ok(0), buf);
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.read_scratch.replace(cipher);
                    if let Err(e) = self.inner.readable().await {
                        return (Err(e), buf);
                    }
                    #[cfg(veil_rt_uring)]
                    self.raw_run.set(0);
                }
                Err(e) => {
                    self.read_scratch.replace(cipher);
                    return (Err(e), buf);
                }
            }
        }
    }

    /// kTLS 移行済みの接続から平文を読む。平文以外のレコード（TLS 1.3 の NewSessionTicket・
    /// close_notify）では `EIO` になるので、そのときだけ取り出して処理する（B-259 と同じ。
    /// 平文の読み取りに syscall は足さない）。
    async fn read_ktls(&self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        #[cfg(all(veil_ktls, target_os = "linux"))]
        {
            let mut buf = buf;
            loop {
                let (res, b) = read_tcp(&self.inner, buf).await;
                buf = b;
                match res {
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                        match crate::ktls::consume_control_record(self.inner.as_raw_fd(), e) {
                            Ok(crate::ktls::ControlRecord::Skipped) => continue,
                            Ok(crate::ktls::ControlRecord::CloseNotify) => {
                                self.close_notify.set(true);
                                return (Ok(0), buf);
                            }
                            Err(e) => return (Err(e), buf),
                        }
                    }
                    res => return (res, buf),
                }
            }
        }
        #[cfg(not(all(veil_ktls, target_os = "linux")))]
        read_tcp(&self.inner, buf).await
    }

    /// 平文を全量書き込む（rustls で暗号化し TLS レコードを全て送出する）。
    async fn write_all(&self, data: Bytes, watch: &UpstreamWatch) -> io::Result<()> {
        let cell = match &self.session {
            // kTLS 移行済み: カーネルが暗号化するため生ソケット write でよい。
            None => return write_all_tcp(&self.inner, data, watch).await,
            Some(c) => c,
        };
        let mut off = 0;
        while off < data.len() {
            let n = {
                let mut conn = cell.borrow_mut();
                let mut w = conn.writer();
                std::io::Write::write(&mut w, &data[off..])?
            };
            off += n;
            // rustls 内部バッファ（既定 64KB）を溢れさせないよう都度フラッシュする。
            self.flush_tls(cell, watch).await?;
            if n == 0 {
                // フラッシュ後も 1 バイトも受け付けない = 進捗なし。
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "rustls writer made no progress",
                ));
            }
        }
        self.flush_tls(cell, watch).await
    }

    /// rustls が送出待ちの TLS レコードを全てソケットへ書き出す。
    async fn flush_tls(
        &self,
        cell: &RefCell<rustls::ClientConnection>,
        watch: &UpstreamWatch,
    ) -> io::Result<()> {
        let fd = self.inner.as_raw_fd();
        while cell.borrow().wants_write() {
            // 生の書き込みも、上流が遅れずに受け取る間は待たないので、1 塊ごとに数える（B-900。読みと同じ）。塊を取り出す前
            // なので、譲る間にスクラッチも借用も持たず、書きかけの塊も無い
            #[cfg(veil_rt_reactor)]
            crate::tls_writev::CoopTick.await;
            #[cfg(veil_rt_uring)]
            {
                if self.raw_run.get() >= RAW_RUN_MAX {
                    crate::runtime::yield_now().await;
                    self.raw_run.set(0);
                }
                self.raw_run.set(self.raw_run.get() + 1);
            }
            let mut out = self.write_scratch.take();
            out.clear();
            let res = cell.borrow_mut().write_tls(&mut out);
            if let Err(e) = res {
                self.write_scratch.replace(out);
                return Err(e);
            }
            let mut written = 0;
            while written < out.len() {
                match raw_fd_write(fd, &out[written..]) {
                    Ok(0) => {
                        self.write_scratch.replace(out);
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "backend TLS write returned 0",
                        ));
                    }
                    Ok(n) => {
                        written += n;
                        watch.progress();
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if let Err(e) = self.inner.writable().await {
                            self.write_scratch.replace(out);
                            return Err(e);
                        }
                        #[cfg(veil_rt_uring)]
                        self.raw_run.set(0);
                    }
                    Err(e) => {
                        self.write_scratch.replace(out);
                        return Err(e);
                    }
                }
            }
            self.write_scratch.replace(out);
        }
        Ok(())
    }
}

/// 上流の接続を閉じるときに close_notify を送る（B-401。`into_parts` で分解したストリームの `Drop` の代わり）。
/// 待てないので 1 回だけ試す。
impl Drop for TlsBackend {
    fn drop(&mut self) {
        let fd = self.inner.as_raw_fd();
        match self.session.as_mut() {
            Some(cell) => crate::tls_writev::send_close_notify_now(fd, cell.get_mut()),
            // kTLS 移行済み: カーネルにアラートのレコードを作らせる
            #[cfg(veil_ktls)]
            None => {
                let _ = crate::ktls::send_close_notify_alert(fd);
            }
            #[cfg(not(veil_ktls))]
            None => {}
        }
    }
}

/// rustls セッションに滞留する復号済み平文を `dst` の未初期化スペアへ排出する。相手の close_notify を受けていて、平文を
/// 全部取り出したら `close_notify` を立てる（B-691。下ろさない）。
fn drain_plaintext(dst: &mut Vec<u8>, close_notify: &Cell<bool>, rd: &mut dyn std::io::Read) {
    loop {
        dst.reserve(TLS_SCRATCH);
        let spare = dst.spare_capacity_mut();
        // SAFETY: read は書き込んだバイト数のみ返し、set_len はその分だけ伸ばす。
        let sbuf =
            unsafe { std::slice::from_raw_parts_mut(spare.as_mut_ptr() as *mut u8, spare.len()) };
        match rd.read(sbuf) {
            // 空でない buffer への 0 は、相手の close_notify を受けていて取り出せる平文がもう無いとき（rustls の `Reader`）
            Ok(0) => {
                close_notify.set(true);
                break;
            }
            Ok(n) => unsafe { dst.set_len(dst.len() + n) },
            Err(_) => break, // WouldBlock = 平文なし
        }
    }
}

#[cfg(all(test, veil_rt_uring))]
thread_local! {
    /// [`raw_fd_read`] を呼んだ回数（B-881 の試験）
    static RAW_READS: Cell<usize> = const { Cell::new(0) };
}

/// `libc::read` ラッパー（ノンブロッキング fd 用）。
#[cfg(unix)]
fn raw_fd_read(fd: crate::runtime::handle::RawFd, buf: &mut [u8]) -> io::Result<usize> {
    #[cfg(all(test, veil_rt_uring))]
    RAW_READS.with(|c| c.set(c.get() + 1));
    let n = unsafe {
        libc::read(
            fd as libc::c_int,
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len() as _,
        )
    };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// `libc::write` ラッパー（ノンブロッキング fd 用）。
#[cfg(unix)]
fn raw_fd_write(fd: crate::runtime::handle::RawFd, buf: &[u8]) -> io::Result<usize> {
    let n = unsafe {
        libc::write(
            fd as libc::c_int,
            buf.as_ptr() as *const libc::c_void,
            buf.len() as _,
        )
    };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Winsock 版の `raw_fd_read`（B-312）。Windows の `libc::read` は CRT のファイル記述子を取り、
/// ソケットを渡すと CRT の不正引数ハンドラがプロセスを `__fastfail` で落とす。
#[cfg(windows)]
fn raw_fd_read(fd: crate::runtime::handle::RawFd, buf: &mut [u8]) -> io::Result<usize> {
    use windows_sys::Win32::Networking::WinSock;
    let len = buf.len().min(i32::MAX as usize) as i32;
    // SAFETY: fd はこの接続が所有する有効なソケット。buf は len バイト書き込める可変スライス。
    let n = unsafe {
        WinSock::recv(
            crate::runtime::handle::win::to_socket(fd),
            buf.as_mut_ptr(),
            len,
            0,
        )
    };
    if n < 0 {
        // SAFETY: 引数を取らず、このスレッドの直前の Winsock の誤りを返すだけ。
        Err(io::Error::from_raw_os_error(unsafe {
            WinSock::WSAGetLastError()
        }))
    } else {
        Ok(n as usize)
    }
}

/// Winsock 版の `raw_fd_write`（B-312）。
#[cfg(windows)]
fn raw_fd_write(fd: crate::runtime::handle::RawFd, buf: &[u8]) -> io::Result<usize> {
    use windows_sys::Win32::Networking::WinSock;
    let len = buf.len().min(i32::MAX as usize) as i32;
    // SAFETY: fd はこの接続が所有する有効なソケット。buf は len バイト読める。
    let n = unsafe {
        WinSock::send(
            crate::runtime::handle::win::to_socket(fd),
            buf.as_ptr(),
            len,
            0,
        )
    };
    if n < 0 {
        // SAFETY: 引数を取らず、このスレッドの直前の Winsock の誤りを返すだけ。
        Err(io::Error::from_raw_os_error(unsafe {
            WinSock::WSAGetLastError()
        }))
    } else {
        Ok(n as usize)
    }
}

/// TLS ハンドシェイクを実行して [`BackendIo::Tls`] を構築する（F-44）。
///
/// kTLS ビルドでは `RustlsConnector`（設定に応じて kTLS 移行を試行）、非 kTLS ビルドでは
/// `SimpleTlsConnector` を使う。`insecure` はアップストリーム設定 `tls_profile` に対応する。
async fn tls_connect(
    tcp: TcpStream,
    sni: &str,
    tls_profile: crate::upstream_tls::TlsProfile,
) -> io::Result<BackendIo> {
    let connector = crate::config::tls_connector(tls_profile);
    let stream = connector.connect(tcp, sni).await?;
    Ok(backend_io_from_client_tls(stream))
}

/// ハンドシェイク済みのクライアント TLS ストリームを全二重ラッパーにする。
fn backend_io_from_client_tls(stream: crate::pool::ClientTls) -> BackendIo {
    #[cfg(veil_ktls)]
    {
        let (inner, session, _mode, drained) = stream.into_parts();
        BackendIo::Tls(Box::new(TlsBackend::new(inner, session, drained)))
    }
    #[cfg(not(veil_ktls))]
    {
        let (inner, session, drained) = stream.into_parts();
        BackendIo::Tls(Box::new(TlsBackend::new(inner, Some(session), drained)))
    }
}

/// F-175: ALPN で HTTP/1.1 を選んだ HTTPS 上流の接続（ネゴシエーション済み）をワーカーの
/// 上流プールへ入れる（直後の HTTP/1.1 の要求で使う）。
#[cfg(feature = "http2")]
pub(crate) fn h3_pool_put_client_tls(
    key: &str,
    stream: crate::pool::ClientTls,
    max_idle: usize,
    idle_timeout_secs: u64,
) {
    h3_pool_put(
        key,
        backend_io_from_client_tls(stream),
        max_idle.max(1),
        idle_timeout_secs.max(1),
    );
}

// ============================================================================
// レスポンスメッセージ（バックエンドタスク → メインループ）
// ============================================================================

/// レスポンスヘッダ（疑似ヘッダ `:status` 以外）。`(name, value)` の所有ペア。
pub(crate) type RespHeaders = Vec<(Bytes, Bytes)>;

/// バックエンドタスクがメインループへ送るレスポンス断片。
///
/// ボディ終端は **送信端（[`Sender`]）の drop** で表す（メインループは
/// [`TryRecv::Closed`] を fin として扱う）。
pub(crate) enum RespMsg {
    /// レスポンス head（ステータス + ヘッダ）。最初に 1 回だけ送られる。
    /// `own_server` が false なら `[server] server_header_enabled` の `server` を付けない（ルートの
    /// `remove_response_headers` に `Server` がある。HTTP/1.1・HTTP/2 と同じ）
    Head {
        status: u16,
        headers: RespHeaders,
        own_server: bool,
    },
    /// レスポンスボディ断片（ゼロコピー）。
    Body(Bytes),
    /// 本文の全部: 開いたファイルの `start` から `len` バイト（1 以上。最後の項目）。接続の駆動が、送れる量ずつ読んで送る
    /// （F-408）
    File {
        file: std::sync::Arc<std::fs::File>,
        start: u64,
        len: u64,
    },
    /// バックエンドエラー（head 送出前なら指定ステータスを返し、送出後はストリームをリセット）。
    Error { status: u16 },
    /// trailers（gRPC の grpc-status 等）。送出と同時にストリームを fin で閉じる（B-97）。
    #[cfg(any(feature = "grpc", feature = "handler"))]
    Trailers(RespHeaders),
}

// ============================================================================
// バックエンドストリーミングタスク
// ============================================================================

/// バックエンドタスクの起動パラメータ（メインループの `classify` で構築）。
pub(crate) struct BackendTaskParams {
    /// 上流のグループ（結果の記録にも使う。B-272）。
    pub upstream: std::sync::Arc<crate::config::UpstreamGroup>,
    /// 選んだサーバの番号（`upstream.servers` の添字。引くのは [`Self::server`]）。
    // B-1129: 以前はサーバの写し（接続先の文字列と共有の参照の数）を要求ごとに作った
    pub server_index: usize,
    /// 上流の応答のステータス（head を受けたら設定。0 = 未受信）。結果の記録の成否の判定に使う。
    pub resp_status: Cell<u16>,
    /// 完成済み HTTP/1.1 リクエスト head（リクエストライン + ヘッダ + 空行）。ボディは含まない。
    pub request_head: Vec<u8>,
    /// リクエストボディを chunked で転送するか（`true` のとき head は `Transfer-Encoding: chunked`）。
    pub has_request_body: bool,
    /// レスポンス圧縮設定。
    pub compression: std::sync::Arc<CompressionConfig>,
    /// クライアントの受理エンコーディング。
    pub client_encoding: crate::config::ClientAccept,
    /// 接続/読み取りタイムアウト秒。
    pub timeout_secs: u64,
    /// リクエストボディ上限（0 = 無制限）。メインループ側の `ProxyStream` が強制する。
    pub max_request_body: u64,
    /// TLS バックエンドか（F-44: `https://` アップストリーム）。
    pub use_tls: bool,
    /// TLS の SNI / 証明書検証に使うサーバ名（`sni_name` 設定またはホスト名）。
    pub sni: String,
    /// 証明書検証をスキップするか（アップストリーム設定 `tls_profile`）。
    pub tls_profile: crate::upstream_tls::TlsProfile,
    /// B-104: 上流接続プールのホストあたり最大アイドル接続数（`[security] max_idle_connections_per_host`）。
    pub pool_max_idle: usize,
    /// B-104: プールのアイドルタイムアウト秒（`[security] idle_connection_timeout_secs`）。
    pub pool_idle_timeout_secs: u64,
    /// HEAD 要求か（応答に Content-Length があっても本文を読まない）。
    pub no_response_body: bool,
    /// F-177: 再利用した接続が応答前に失敗したとき、本文の無い要求を 1 回だけ再送するか。
    pub retry_idempotent: bool,
    /// F-171: 上流が HTTP/2（h2c）なら `Some`。このとき `request_head` は使わない。
    #[cfg(feature = "http2")]
    pub h2: Option<H2Upstream>,
    /// `[route.traffic.cors]` の実際の応答に足すヘッダ（F-273）。メインループが応答の head に足す
    pub cors: Option<std::sync::Arc<crate::route_cors::CorsActual>>,
    /// `add_response_headers`・`remove_response_headers` のあるルートのセキュリティ設定（B-267。メインループが応答の
    /// head にかける。方針の無いルートは `None`）
    pub resp_policy: Option<std::sync::Arc<crate::config::SecurityConfig>>,
    /// キャッシュの外れの要求の応答を取り込む（`[route.cache]` のルートだけ `Some`。F-257）。圧縮せずに送った応答を、
    /// 区切りどおりに送り終えたら保存する
    pub cache: RefCell<Option<Box<crate::metrics::CacheSaveContext>>>,
    /// 応答の head（上流から中継する非圧縮の応答の見出し）をメインループへ送った。送る前の 502・504 だけを
    /// stale-if-error の保存した応答に替える（B-492）
    pub head_sent: Cell<bool>,
}

impl BackendTaskParams {
    /// 選んだアップストリームサーバ
    pub(crate) fn server(&self) -> &UpstreamServer {
        &self.upstream.servers[self.server_index]
    }
}

/// stale-if-error の保存した応答を head と本文で送る（送ったら `true`。B-492）。ルートの応答ヘッダの方針・CORS・
/// 自分の `server` はメインループが当てる（中継の応答と同じ）
async fn send_stale(
    cache: &RefCell<Option<Box<crate::metrics::CacheSaveContext>>>,
    resp_tx: &RespSender,
    notify: &ConnWaker,
    no_response_body: bool,
) -> bool {
    let hit = crate::proxy::cache_lookup::stale_fallback(cache.borrow().as_deref());
    let Some(hit) = hit else {
        return false;
    };
    // 送る処理は箱に入れる（エラーの経路から呼ぶので、箱に入れないと普通の要求のフューチャの状態にもその大きさが載る）
    Box::pin(send_stale_hit(hit, resp_tx, notify, no_response_body)).await
}

/// [`send_stale`] の当たりを head と本文で送る
async fn send_stale_hit(
    hit: crate::proxy::cache_lookup::CacheHit,
    resp_tx: &RespSender,
    notify: &ConnWaker,
    no_response_body: bool,
) -> bool {
    let Some(body) = crate::proxy::cache_lookup::hit_body(&hit).await else {
        return false;
    };
    let mut headers: RespHeaders = Vec::with_capacity(hit.entry.headers.len() + 1);
    crate::proxy::cache_lookup::push_hit_headers(&mut headers, &hit, None, false);
    let status = crate::proxy::cache_lookup::hit_status(&hit);
    if resp_tx
        .send(RespMsg::Head {
            status,
            headers,
            own_server: true,
        })
        .await
        .is_ok()
        && !no_response_body
        && !body.is_empty()
    {
        let _ = resp_tx.send(RespMsg::Body(body)).await;
    }
    notify.notify();
    true
}

/// キャッシュの保存へ取り込んだ応答を保存する（取り込み中でなければ何もしない。借用は await の前に返す。F-257）
async fn save_captured(cache: &RefCell<Option<Box<crate::metrics::CacheSaveContext>>>) {
    let taken = cache.borrow_mut().take();
    if let Some(mut ctx) = taken {
        ctx.save_to_cache().await;
    }
}

/// 送る本文をキャッシュの保存へ取り込み、そのまま返す（F-257。値で受けて返す理由は
/// [`crate::proxy::cache_lookup::capture`]）
#[inline]
fn capture_body(
    cache: &RefCell<Option<Box<crate::metrics::CacheSaveContext>>>,
    chunk: Bytes,
) -> Bytes {
    crate::proxy::cache_lookup::capture(cache.borrow_mut().as_deref_mut(), chunk)
}

/// F-171: HTTP/2 上流へ送る要求（HTTP/1.1 の `request_head` の代わり）。
#[cfg(feature = "http2")]
pub(crate) struct H2Upstream {
    pub method: Bytes,
    /// 上流へ送る `:path`（gRPC はフルパスのまま）。
    pub path: Bytes,
    pub authority: Bytes,
    /// 転送する要求ヘッダ（疑似ヘッダを除く。ホップバイホップは上流クライアントが落とす）。
    pub headers: RespHeaders,
    /// 上流への接続タイムアウト。
    pub connect_timeout: Duration,
}

/// バックエンドタスクを起動するスポーナ（F-46: 型付きタスクプール）。
///
/// リクエストごとに spawn される最ホットなタスクのため、`Box<dyn Future>` 確保を
/// 型付きプール（[`crate::runtime::TaskPool`]）で排除する。タスクの具象 Future 型
/// （`async fn` の匿名型）はモジュール外から命名できないため、プールをクロージャに
/// 閉じ込めて `Rc<dyn Fn>` として配布する（クロージャは HTTP/3 ワーカースレッドごとに
/// 1 回だけ作られ、spawn 呼び出しは動的ディスパッチ 1 回 + プールスロット再利用のみ）。
pub(crate) type BackendSpawner =
    Rc<dyn Fn(BackendTaskParams, Receiver<Bytes>, RespSender, ConnWaker)>;

/// HTTP/3 ワーカースレッド用のバックエンドタスクスポーナを作成する。
pub(crate) fn backend_task_spawner() -> BackendSpawner {
    let pool = crate::runtime::TaskPool::new();
    Rc::new(move |params, req_body_rx, resp_tx, notify| {
        pool.spawn(backend_task(params, req_body_rx, resp_tx, notify));
    })
}

// ============================================================================
// B-104: HTTP/3 ワーカーの上流接続プール
// ============================================================================

/// プールに置いた上流接続 1 本。
struct H3PooledBackend {
    io: BackendIo,
    /// プールへ返した時刻（アイドル時間の起点。B-93 の生存確認の閾値判定に使う）。
    returned_at: std::time::Instant,
    idle_timeout_secs: u64,
}

thread_local! {
    /// B-104: HTTP/3 ワーカースレッドの上流接続プール。キーは `PoolKeyStr`
    /// （平文 = 接続先、TLS = 接続先 + SNI + 検証有無）。
    ///
    /// HTTP/1.1・HTTP/2 のワーカーは `HTTP_POOL` / `HTTPS_POOL` を使うが、HTTP/3 の
    /// ストリーミング経路は全二重の TLS ラッパー（[`TlsBackend`]）を使うため型が異なり、
    /// HTTP/3 ワーカーは別スレッドでもあるので、専用のプールを持つ。
    static H3_BACKEND_POOL: RefCell<HashMap<String, VecDeque<H3PooledBackend>>> =
        RefCell::new(HashMap::new());
}

/// プールから再利用可能な接続を取り出す（B-93 の生存確認込み）。
fn h3_pool_get(key: &str) -> Option<BackendIo> {
    H3_BACKEND_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        let queue = pool.get_mut(key)?;
        while let Some(entry) = queue.pop_front() {
            // 平文は未読データ（前応答の残骸）があれば捨てる。TLS は届いたレコードを調べ、NewSessionTicket だけなら
            // 使い続ける（close_notify・上流が書いた応答なら捨てる。HTTPS_POOL と同じ規則。B-661）。
            if crate::pool::pooled_conn_reusable(
                entry.returned_at,
                entry.idle_timeout_secs,
                entry.io.raw_fd(),
                || entry.io.pooled_unread_reusable(),
            ) {
                crate::metrics::record_connection_pool_hit(key);
                return Some(entry.io);
            }
        }
        crate::metrics::record_connection_pool_miss(key);
        None
    })
}

/// 接続をプールへ返す。既存キーへの返却は確保なし（新規キーのときだけ `to_string()`）。
fn h3_pool_put(key: &str, io: BackendIo, max_idle: usize, idle_timeout_secs: u64) {
    if max_idle == 0 || idle_timeout_secs == 0 {
        return;
    }
    H3_BACKEND_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        let entry = H3PooledBackend {
            io,
            returned_at: std::time::Instant::now(),
            idle_timeout_secs,
        };
        if let Some(queue) = pool.get_mut(key) {
            while queue.len() >= max_idle {
                queue.pop_front();
            }
            queue.push_back(entry);
            crate::metrics::set_connection_pool_size(key, queue.len());
            return;
        }
        let mut queue = VecDeque::new();
        queue.push_back(entry);
        crate::metrics::set_connection_pool_size(key, queue.len());
        pool.insert(key.to_string(), queue);
    });
}

/// 使わずに持っていた接続（本文の最初の断片を待つ間に要求が切れた。B-616）をプールへ返す。待つ間（最大で本文の受信の
/// 期限）に上流が閉じた・何かを送ってきた接続は返さない（[`crate::pool::idle_conn_alive`]。判定は `h3_pool_get` と同じで、
/// TLS は届いたレコードを調べ、NewSessionTicket だけなら返す。close_notify・上流が書いた応答なら捨てる。B-661）。
/// プールは返した時刻から 1ms 未満の接続を確かめずに渡すので、確かめずに返すと、上流が待つ間に閉じた接続を次の要求が
/// そのまま使い、要求を書いた先で EOF を読んで 502 になり得た（本文のある要求は F-177 の再送もしない）。切れた要求の
/// 経路だけの `recv(MSG_PEEK)` 1 回（TLS で未読のデータがあればその読み取り）
fn h3_pool_put_unused(key: &str, io: BackendIo, max_idle: usize, idle_timeout_secs: u64) {
    if crate::pool::idle_conn_alive(io.raw_fd(), || io.pooled_unread_reusable()) {
        h3_pool_put(key, io, max_idle, idle_timeout_secs);
    }
}

/// 応答を読み終えたときの上流接続の扱い（B-104）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RespEnd {
    /// 応答の終端をちょうど読み切った（次の要求に使える）。
    Reusable,
    /// EOF 終端・余剰データ・クライアント切断などで、接続を再利用できない。
    Close,
}

/// バックエンドストリーミングタスク本体。
///
/// メインループ（`process_h3_events`）から [`BackendSpawner`] 経由で起動され、当該リクエストの
/// バックエンド往復を独立タスクとして駆動する。タスクは `connections` を一切触らず、
/// チャネル経由でのみメインループと通信する（quiche の非 Send 制約を満たす）。
async fn backend_task(
    mut params: BackendTaskParams,
    req_body_rx: Receiver<Bytes>,
    resp_tx: RespSender,
    notify: ConnWaker,
) {
    params.server().acquire();
    let head = ReqHead::Raw(std::mem::take(&mut params.request_head));
    let watch = resp_tx.side();
    let outcome = {
        // 打ち切った往復は、このブロックを出るときに落ちる（上流の接続・HTTP/2 のストリームはその中に在り、ここで閉じる・
        // 取り消す。B-901）
        let run = std::pin::pin!(relay_task(&params, head, &req_body_rx, &resp_tx, &notify));
        let ended = watch.guard(run).await;
        match ended {
            Ok(outcome) => outcome,
            Err(WaitEnd::Stalled) => {
                log_upstream_stalled();
                Err(504)
            }
            // クライアントが去った。応答の見出しを受けていれば、送れずに終えたときと同じくそのステータスで記録し、
            // 受けていなければ上流の成否に数えない（B-651）
            Err(WaitEnd::ClientGone) if params.resp_status.get() != 0 => Ok(()),
            Err(WaitEnd::ClientGone) => Err(0),
        }
    };
    params.server().release();
    // head 送出後のエラー（Err）も上流の失敗として数える
    // Err(0) はクライアントが去った（B-277。上流の成否ではない。HalfOpen のプローブは返す。B-651）
    // サーキットブレーカーも外れ値の排除も無いグループは、どれも分岐だけで抜ける
    let group = &params.upstream;
    match outcome {
        Ok(()) => group.record_result(
            params.server(),
            (1..500).contains(&params.resp_status.get()),
        ),
        Err(0) => group.record_unfinished(params.server()),
        Err(_) => group.record_result(params.server(), false),
    }

    if let Err(status) = outcome {
        // stale-if-error: head を送る前の 502・504（上流から応答を得られなかった）は保存した応答に替える（B-492）
        let replaced = crate::proxy::cache_lookup::is_gateway_error(status)
            && !params.head_sent.get()
            && send_stale(&params.cache, &resp_tx, &notify, params.no_response_body).await;
        // head 送出前のエラーはそのステータスで応答し、送出後のエラーはメインループが
        // ストリームをリセットする（切り詰めた本文を fin で閉じて成功に見せない）。
        if !replaced {
            // B-901: 応答をもう送らないストリームのチャネルが満杯なら、空くのを待ち続けない（見回りが打ち切る）。
            // 受け手が去っていれば送らない
            let send = std::pin::pin!(resp_tx.send(RespMsg::Error { status }));
            let _ = watch.guard(send).await;
        }
    }
    // resp_tx / req_body_rx はここで drop → メインループへ fin（EOF）伝播。
    notify.notify();
}

/// 上流の種類に合わせた往復（[`backend_task`] が見張りで包む）
async fn relay_task(
    params: &BackendTaskParams,
    mut head: ReqHead,
    req_body_rx: &Receiver<Bytes>,
    resp_tx: &RespSender,
    notify: &ConnWaker,
) -> Result<(), u16> {
    #[cfg(feature = "http2")]
    if params.h2.is_some() {
        if !params.use_tls {
            return run_h2_task(params, req_body_rx, resp_tx, notify).await;
        }
        // F-175: HTTPS 上流は ALPN で HTTP/2 を試し、HTTP/1.1 なら従来の経路へ。
        if let Some(stream) = open_h2_tls(params).await? {
            return relay_h2_stream(params, stream, req_body_rx, resp_tx, notify).await;
        }
    }
    run_backend_task(params, &mut head, req_body_rx, resp_tx, notify).await
}

/// F-171: HTTP/2 上流（多重化接続のストリーム）との全二重中継。
///
/// 下流（HTTP/3）の要求本文は届いた順に上流ストリームへ流し、上流の応答
/// （head・DATA・トレーラー）は届いた順にメインループへ流す。両方向を同じタスクで並行に
/// 進めるので、クライアントストリーミング・双方向ストリーミングの gRPC が成立する
/// （応答の送出は要求の完了を待たない）。圧縮対象の応答（非 gRPC）だけは本文を集めてから
/// 圧縮する（HTTP/1.1 経路と同じ）。
#[cfg(feature = "http2")]
async fn run_h2_task(
    params: &BackendTaskParams,
    req_body_rx: &Receiver<Bytes>,
    resp_tx: &RespSender,
    notify: &ConnWaker,
) -> Result<(), u16> {
    use crate::http2::upstream_mux::open_h2c;
    let h2 = params.h2.as_ref().ok_or(502u16)?;
    let target = &params.server().target;
    let addr = target.conn_addr();
    let key = crate::http_utils::PoolKeyStr::plain_addr(addr.as_str());
    let stream = open_h2c(
        target,
        key.as_str(),
        h2.connect_timeout,
        Duration::from_secs(params.pool_idle_timeout_secs),
        &h2.method,
        &h2.path,
        &h2.authority,
        h2.headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
        !params.has_request_body,
    )
    .await?;
    relay_h2_stream(params, stream, req_body_rx, resp_tx, notify).await
}

/// F-175: HTTPS 上流で HTTP/2 のストリームを開く。上流が HTTP/1.1 を選んだら `Ok(None)`
/// （ネゴシエーションに使った接続はワーカーのプールへ入れ、HTTP/1.1 経路で使う）。
#[cfg(feature = "http2")]
async fn open_h2_tls(
    params: &BackendTaskParams,
) -> Result<Option<crate::http2::upstream_mux::UpStream>, u16> {
    use crate::http2::upstream_mux::{open_https, HttpsOpen};
    let h2 = params.h2.as_ref().ok_or(502u16)?;
    let target = &params.server().target;
    let addr = target.conn_addr();
    let key =
        crate::http_utils::PoolKeyStr::tls_addr(addr.as_str(), &params.sni, params.tls_profile);
    match open_https(
        target,
        key.as_str(),
        params.tls_profile,
        h2.connect_timeout,
        Duration::from_secs(params.pool_idle_timeout_secs),
        &h2.method,
        &h2.path,
        &h2.authority,
        h2.headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
        !params.has_request_body,
    )
    .await?
    {
        HttpsOpen::H2(s) => Ok(Some(s)),
        HttpsOpen::Http1(conn) => {
            if let Some(conn) = conn {
                h3_pool_put_client_tls(
                    key.as_str(),
                    *conn,
                    params.pool_max_idle,
                    params.pool_idle_timeout_secs,
                );
            }
            Ok(None)
        }
    }
}

/// F-171 / F-175: 開いた上流 HTTP/2 ストリームと下流（HTTP/3）を全二重に中継する。
#[cfg(feature = "http2")]
async fn relay_h2_stream(
    params: &BackendTaskParams,
    mut stream: crate::http2::upstream_mux::UpStream,
    req_body_rx: &Receiver<Bytes>,
    resp_tx: &RespSender,
    notify: &ConnWaker,
) -> Result<(), u16> {
    use crate::http2::upstream_mux::UpResp;
    let read_timeout = Duration::from_secs(params.timeout_secs);
    // F-09・B-273: gRPC の要求数・時間（HTTP/2 の中継と同じくトレーラーの grpc-status で数える）
    #[cfg(feature = "grpc")]
    let started = crate::runtime::time::coarse_now();

    // 要求方向: 送信端を所有して流し、終わったら drop（= END_STREAM）。
    let req_tx = stream.req_tx.take();
    let upload = async move {
        let tx = req_tx?;
        while let Some(chunk) = req_body_rx.recv().await {
            if tx.send(chunk).await.is_err() {
                // 上流がストリームを閉じた（早期応答・リセット）。残りは応答側で判定する。
                return None;
            }
            // 要求チャネルに空きができた → メインループの recv_body を再開させる。
            notify.notify();
        }
        // B-277: fin の前に切れた本文。送信端を生かして返し（drop すると END_STREAM になり切り詰めた
        // 本文が完結して見える）、上流のストリームごと捨てて CANCEL にする。
        if req_body_rx.is_cut_off() {
            return Some(tx);
        }
        None
    };

    // 応答方向。
    let resp_rx = &stream.resp_rx;
    let download = async move {
        let mut head_sent = false;
        loop {
            let msg = match crate::runtime::time::timeout(read_timeout, resp_rx.recv()).await {
                Ok(m) => m,
                Err(_) => {
                    warn!("[HTTP/3] h2 upstream response timeout");
                    return Err(if head_sent { 502 } else { 504 });
                }
            };
            match msg {
                None => {
                    // 応答を終わりまで送った（キャッシュの外れなら保存する。F-257）
                    if head_sent {
                        save_captured(&params.cache).await;
                    }
                    return Ok(());
                }
                Some(UpResp::Head { status, headers }) => {
                    params.resp_status.set(status);
                    // stale-if-error: 上流の 502・504 は中継せずに保存した応答を返す（上流のストリームは捨てる。B-492）
                    if crate::proxy::cache_lookup::is_gateway_error(status)
                        && send_stale(&params.cache, resp_tx, notify, params.no_response_body).await
                    {
                        return Ok(());
                    }
                    let content_type = headers
                        .iter()
                        .find(|(n, _)| n.as_ref() == b"content-type")
                        .map(|(_, v)| v.clone());
                    let is_grpc = content_type
                        .as_deref()
                        .is_some_and(|ct| ct.starts_with(b"application/grpc"));
                    let mut content_length: Option<usize> = None;
                    let should_compress = if is_grpc || params.no_response_body {
                        None
                    } else {
                        content_length = headers
                            .iter()
                            .find(|(n, _)| n.as_ref() == b"content-length")
                            .and_then(|(_, v)| std::str::from_utf8(v).ok())
                            .and_then(|v| v.trim().parse().ok());
                        let content_encoding = headers
                            .iter()
                            .find(|(n, _)| n.as_ref() == b"content-encoding")
                            .map(|(_, v)| v.as_ref());
                        params.compression.should_compress(
                            params.client_encoding,
                            content_type.as_deref(),
                            content_length,
                            content_encoding,
                            status,
                            headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
                        )
                    };
                    if let Some(enc) = should_compress {
                        // 圧縮して返す応答は保存しない（F-257）
                        params.cache.borrow_mut().take();
                        return h2_relay_compressed(
                            resp_rx,
                            status,
                            headers,
                            enc,
                            &params.compression,
                            read_timeout,
                            resp_tx,
                        )
                        .await;
                    }
                    if let Some(ctx) = params.cache.borrow_mut().as_deref_mut() {
                        ctx.set_header_pairs(
                            headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
                            status,
                        );
                    }
                    if let Some(len) = content_length {
                        resp_tx.side().declare_length(len as u64);
                    }
                    if resp_tx
                        .send(RespMsg::Head {
                            status,
                            headers,
                            own_server: true,
                        })
                        .await
                        .is_err()
                    {
                        return Ok(()); // クライアント切断（stream の drop で上流へ CANCEL）。
                    }
                    head_sent = true;
                    params.head_sent.set(true);
                    if resp_rx.is_finished() {
                        // HEADERS で終わった応答（gRPC の trailers-only 等）。すぐ送信端を閉じて
                        // メインループに HEADERS へ fin を載せさせる。
                        return Ok(());
                    }
                }
                Some(UpResp::Data(b)) => {
                    if !head_sent {
                        return Err(502);
                    }
                    let b = capture_body(&params.cache, b);
                    if resp_tx.send(RespMsg::Body(b)).await.is_err() {
                        return Ok(());
                    }
                }
                Some(UpResp::Trailers(trailers)) => {
                    // トレーラのある応答は保存しない（F-257）
                    params.cache.borrow_mut().take();
                    #[cfg(feature = "grpc")]
                    {
                        if let Some((_, code)) =
                            trailers.iter().find(|(n, _)| n.as_ref() == b"grpc-status")
                        {
                            let path = params.h2.as_ref().map_or(&b""[..], |h| h.path.as_ref());
                            crate::metrics::record_grpc_completion(
                                std::str::from_utf8(path).unwrap_or(""),
                                std::str::from_utf8(code).unwrap_or("").trim(),
                                &params.server().target.host,
                                started,
                            );
                        }
                        if resp_tx.send(RespMsg::Trailers(trailers)).await.is_err() {
                            return Ok(());
                        }
                    }
                    #[cfg(not(feature = "grpc"))]
                    drop(trailers);
                }
                Some(UpResp::Reset { .. }) => {
                    debug!("[HTTP/3] h2 upstream stream reset");
                    return Err(502);
                }
            }
            notify.notify();
        }
    };

    let mut upload = std::pin::pin!(futures::FutureExt::fuse(upload));
    let mut download = std::pin::pin!(futures::FutureExt::fuse(download));
    loop {
        futures::select_biased! {
            r = download => return r,
            held = upload => {
                if let Some(tx) = held {
                    drop(tx);
                    return Err(0);
                }
            }
        }
    }
}

/// Rewrites the upstream headers of a relayed response that went through the compressor: drops the length and the
/// coding, adds `Content-Encoding` (`None` when the compressor failed and the body is sent as it is) and
/// `Vary: Accept-Encoding`.
// B-1240: `Vary` は圧縮に失敗した時も付ける（`proxy/forward.rs` と同じ。B-1235）。上流の `Vary` は残し、別の行で足す
fn set_compressed_headers(headers: &mut RespHeaders, enc: Option<AcceptedEncoding>) {
    headers.retain(|(n, _)| {
        !n.eq_ignore_ascii_case(b"content-length") && !n.eq_ignore_ascii_case(b"content-encoding")
    });
    if let Some(enc) = enc {
        crate::config::weaken_etags(headers);
        headers.push((
            Bytes::from_static(b"content-encoding"),
            Bytes::from_static(enc.as_header_value()),
        ));
    }
    headers.push((
        Bytes::from_static(b"vary"),
        Bytes::from_static(b"Accept-Encoding"),
    ));
}

/// F-171: 圧縮対象の h2 応答を最後まで集めて圧縮し、head + 本文として送る。
#[cfg(feature = "http2")]
async fn h2_relay_compressed(
    resp_rx: &crate::http2::upstream_mux::RespRx,
    status: u16,
    mut headers: RespHeaders,
    enc: AcceptedEncoding,
    compression: &CompressionConfig,
    read_timeout: Duration,
    resp_tx: &RespSender,
) -> Result<(), u16> {
    use crate::http2::upstream_mux::UpResp;
    let mut body: Vec<u8> = Vec::new();
    loop {
        match crate::runtime::time::timeout(read_timeout, resp_rx.recv()).await {
            Err(_) => return Err(504),
            Ok(None) => break,
            Ok(Some(UpResp::Data(b))) => {
                // B-281: 溜める上限を超えたら打ち切る
                if body.len() + b.len() > crate::pool::MAX_COLLECTED_RESPONSE_BODY {
                    return Err(502);
                }
                body.extend_from_slice(&b)
            }
            Ok(Some(UpResp::Trailers(_))) | Ok(Some(UpResp::Head { .. })) => {}
            Ok(Some(UpResp::Reset { .. })) => return Err(502),
        }
    }
    // 圧縮器が失敗したら、圧縮せずに送る（B-1235）
    let (compressed, encoded) = match crate::http3_server::compress_body_h3(&body, enc, compression)
    {
        Some(out) => (out, true),
        None => (body, false),
    };
    set_compressed_headers(&mut headers, encoded.then_some(enc));
    if resp_tx
        .send(RespMsg::Head {
            status,
            headers,
            own_server: true,
        })
        .await
        .is_ok()
    {
        let _ = resp_tx.send(RespMsg::Body(Bytes::from(compressed))).await;
    }
    Ok(())
}

/// 新規に上流へ接続する（TLS ならハンドシェイクまで）。
async fn connect_backend(params: &BackendTaskParams, addr: &str) -> Result<BackendIo, u16> {
    connect_backend_io(
        addr,
        params.timeout_secs,
        params.use_tls,
        &params.sni,
        params.tls_profile,
    )
    .await
}

/// 新規に上流へ接続する（ストリーミング経路・バッファ経路で共用）。
async fn connect_backend_io(
    addr: &str,
    timeout_secs: u64,
    use_tls: bool,
    sni: &str,
    tls_profile: crate::upstream_tls::TlsProfile,
) -> Result<BackendIo, u16> {
    let connect = TcpStream::connect_str(addr);
    let tcp = match crate::runtime::time::timeout(Duration::from_secs(timeout_secs), connect).await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Error,
            );
            crate::logging::log_throttled!(warn, "[HTTP/3] streaming backend connect error: {}", e);
            return Err(502);
        }
        Err(_) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Timeout,
            );
            crate::logging::log_throttled!(warn, "[HTTP/3] streaming backend connect timeout");
            return Err(504);
        }
    };
    let _ = tcp.set_nodelay(true);

    // F-44: TLS バックエンドはハンドシェイクして全二重 TLS ラッパーで包む。
    if !use_tls {
        return Ok(BackendIo::Plain(tcp));
    }
    match crate::runtime::time::timeout(
        Duration::from_secs(timeout_secs),
        tls_connect(tcp, sni, tls_profile),
    )
    .await
    {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(e)) => {
            warn!("[HTTP/3] streaming backend TLS handshake error: {}", e);
            Err(502)
        }
        Err(_) => {
            warn!("[HTTP/3] streaming backend TLS handshake timeout");
            Err(504)
        }
    }
}

/// リクエスト head の状態（F-177 の再送で head を作り直さずに使い回すため）。
enum ReqHead {
    /// 末尾空行・ボディフレーミング未付与の head（初回）。
    Raw(Vec<u8>),
    /// 本文なしで送った完成済み head（再送時は参照カウントの複製だけで再送できる）。
    NoBody(Bytes),
}

/// バックエンド往復本体。`Err(status)` は **head 未送出時のみ** のエラー（指定ステータスを返す）。
///
/// B-104: 上流接続はワーカーのプールから取り出し、応答の終端をちょうど読み切れたときだけ返す。
/// F-177: プールから取り出した接続が応答の 1 バイト目より前に失敗し、要求に本文が無い
/// （＝再送しても副作用が増えない形で要求を作り直せる）場合に限り、新規接続で 1 回だけ再送する。
async fn run_backend_task(
    params: &BackendTaskParams,
    head: &mut ReqHead,
    req_body_rx: &Receiver<Bytes>,
    resp_tx: &RespSender,
    notify: &ConnWaker,
) -> Result<(), u16> {
    let target = &params.server().target;
    let addr = target.conn_addr(); // F-41/F-170: スタック上に構築（UDS 対応、TCP は不変）
    let addr = addr.as_str();
    let pool_key = if params.use_tls {
        crate::http_utils::PoolKeyStr::tls_addr(addr, &params.sni, params.tls_profile)
    } else {
        crate::http_utils::PoolKeyStr::plain_addr(addr)
    };

    let watch = resp_tx.side();
    let mut pooled = h3_pool_get(pool_key.as_str());
    loop {
        let reused = pooled.is_some();
        watch.begin();
        let backend = match pooled.take() {
            Some(b) => b,
            None => {
                // 接続と握手は自分の期限を持つ
                watch.pause();
                let backend = connect_backend(params, addr).await?;
                watch.resume();
                backend
            }
        };
        let before_head = Cell::new(true);
        let result = exchange(
            &backend,
            params,
            head,
            req_body_rx,
            resp_tx,
            notify,
            &before_head,
            watch,
        )
        .await;
        match result {
            Ok(RespEnd::Reusable) if backend.is_clean() => {
                h3_pool_put(
                    pool_key.as_str(),
                    backend,
                    params.pool_max_idle,
                    params.pool_idle_timeout_secs,
                );
                return Ok(());
            }
            Ok(_) => return Ok(()),
            // B-616: 本文の最初の断片の前で切れた要求は上流へ何も書かずに終えた（`head` は書くときに作り替えるので、
            // 書いていなければ最初の形のまま）。接続は次の要求に使えるので、生きていればプールへ返す
            Err(0) if matches!(head, ReqHead::Raw(_)) && backend.is_clean() => {
                h3_pool_put_unused(
                    pool_key.as_str(),
                    backend,
                    params.pool_max_idle,
                    params.pool_idle_timeout_secs,
                );
                return Err(0);
            }
            Err(status)
                if reused
                    && before_head.get()
                    && !params.has_request_body
                    && params.retry_idempotent =>
            {
                // F-177: 再利用した接続が応答前に失敗 → 新規接続で 1 回だけ再送。
                debug!(
                    "[HTTP/3] pooled backend connection failed before the response ({}); retrying on a fresh connection",
                    status
                );
                crate::metrics::record_retry(
                    params.server().target.conn_addr().as_str(),
                    "stale_connection",
                );
                continue;
            }
            Err(status) => return Err(status),
        }
    }
}

/// 1 回の要求・応答のやり取り。
#[allow(clippy::too_many_arguments)]
async fn exchange(
    backend: &BackendIo,
    params: &BackendTaskParams,
    head: &mut ReqHead,
    req_body_rx: &Receiver<Bytes>,
    resp_tx: &RespSender,
    notify: &ConnWaker,
    before_head: &Cell<bool>,
    watch: &UpstreamWatch,
) -> Result<RespEnd, u16> {
    // --- リクエスト head + ボディフレーミングの確定 ---
    // `request_head` は末尾空行なし・ボディフレーミングなし（B-104 で `Connection: close` は外した）。
    // ボディ有無は HEADERS 受信時点では確定しない（h3 クライアントは HEADERS と fin を別送する
    // ため、ボディのない GET でも `more_frames=true`）。そこで **最初のボディ断片が実際に届くか**
    // を見てから framing を確定する: 届けば `Transfer-Encoding: chunked`、届かなければボディなし。
    let first_chunk = if params.has_request_body {
        watch.pause();
        let first = req_body_rx.recv().await;
        watch.resume();
        first
    } else {
        None
    };
    // B-616: 最初の断片の前で切れた本文（クライアントのリセット・接続の終わり・本文の受信の期限・最初の読み取りで
    // 上限を超えた 413・`content-length` と合わない本文。送信端が `finish` を通らずに閉じた）は、上流へ何も書かずに
    // 終える（0 = 上流の失敗に数えない。本文の途中で切れたときと同じ。B-277）。以前は本文の無い完全な要求として
    // 送り、取りやめた・断った POST が上流で実行された。本文の無い正しい要求（`finish` を通った終わり）は下で送る
    if first_chunk.is_none() && params.has_request_body && req_body_rx.is_cut_off() {
        return Err(0);
    }

    let respond = |backend| {
        stream_response(
            backend,
            &params.compression,
            params.client_encoding,
            watch,
            params.no_response_body,
            resp_tx,
            notify,
            before_head,
            &params.resp_status,
            &params.cache,
            &params.head_sent,
        )
    };

    match first_chunk {
        Some(first) => {
            // 実ボディあり → chunked 逐次転送（本文ありの要求は再送しないので head は使い切る）。
            let mut raw = match std::mem::replace(head, ReqHead::NoBody(Bytes::new())) {
                ReqHead::Raw(v) => v,
                ReqHead::NoBody(b) => b[..b.len().saturating_sub(2)].to_vec(),
            };
            raw.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
            if let Err(e) = backend.write_all(Bytes::from(raw), watch).await {
                warn!("[HTTP/3] streaming backend head write error: {}", e);
                return Err(502);
            }
            if let Err(e) = send_backend_chunk(backend, first, watch).await {
                warn!("[HTTP/3] streaming backend body write error: {}", e);
                return Err(502);
            }
            notify.notify();

            // B-12: 残りのリクエストボディ送信とレスポンス受信を**並行**に駆動する。
            //
            // 逐次（全ボディ送信 → レスポンス受信）だと、リクエスト完了前にレスポンスを
            // 返し始めるバックエンド（エコー・早期エラー応答等）で
            //   バックエンドの送信バッファ満杯 → バックエンドがリクエスト読み取り停止
            //   → 本タスクの write ブロック → req チャネル満杯 → QUIC フロー制御で
            //   クライアント送信停止
            // という双方向デッドロックに陥り、QUIC アイドルタイムアウトまで完全停止する
            // （成立はカーネルのソケットバッファ自動調整量に依存するため間欠的）。
            //
            // 両 Future は同一タスク内で &TcpStream を共有インターリーブする（L4 の
            // bidirectional_forward と同方式）。レスポンス完了時はアップロード側を
            // 打ち切ってよい（バックエンドが応答を完結させた = 残りボディは不要）。
            let upload = async {
                // クライアント側 END_STREAM（送信端 drop / 明示クローズ）まで逐次転送。
                loop {
                    // クライアントの本文を待つ間は、上流の見出しの期限を止める（本文の受信の期限はメインループが見る）
                    watch.pause();
                    let chunk = req_body_rx.recv().await;
                    watch.resume();
                    let Some(chunk) = chunk else { break };
                    // 書き込み完了まで次フレームを読まない（バックプレッシャ）。
                    send_backend_chunk(backend, chunk, watch).await?;
                    notify.notify();
                }
                // B-277: fin の前に切れた（ストリームのリセット・切断・上限超過）本文に終端チャンクを送ると、
                // 切り詰めた本文が完結して見える（B-187 のハンドラと同じ）。送らずに上流の接続ごと捨てる。
                if req_body_rx.is_cut_off() {
                    return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
                }
                // 終端チャンク。
                backend
                    .write_all(Bytes::from_static(b"0\r\n\r\n"), watch)
                    .await?;
                Ok::<(), io::Error>(())
            };
            let respond = respond(backend);

            let mut upload_done = false;
            let mut upload = std::pin::pin!(futures::FutureExt::fuse(upload));
            let mut respond = std::pin::pin!(futures::FutureExt::fuse(respond));
            loop {
                futures::select_biased! {
                    r = respond => {
                        // B-104: 本文を送り切る前に応答が完了した（早期応答）接続は、上流が
                        // 残りの本文をどう扱うか分からないので再利用しない。
                        return r.map(|end| if upload_done { end } else { RespEnd::Close });
                    }
                    u = upload => {
                        match u {
                            Ok(()) => upload_done = true,
                            // B-277: クライアントが去った。上流の接続ごと捨てる（0 = 上流の失敗に数えない）
                            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted
                                && req_body_rx.is_cut_off() => return Err(0),
                            Err(e) => {
                                // レスポンス完結後にバックエンドがリクエスト読み取りを
                                // 打ち切るのは合法。ここでは中断せずレスポンス側の完了・
                                // エラー判定に委ねる（upload_done は false のまま＝再利用しない）。
                                debug!(
                                    "[HTTP/3] streaming backend body write error: {} (response still in flight)",
                                    e
                                );
                            }
                        }
                        // アップロード完了後はレスポンス側のみを待つ
                        //（fuse 済みのため以降 select から除外される）。
                    }
                }
            }
        }
        None => {
            // ボディなし（GET 等、または more_frames=true でも実データ無し） → 空行で head 終端。
            let bytes = match std::mem::replace(head, ReqHead::NoBody(Bytes::new())) {
                ReqHead::Raw(mut v) => {
                    v.extend_from_slice(b"\r\n");
                    Bytes::from(v)
                }
                ReqHead::NoBody(b) => b,
            };
            *head = ReqHead::NoBody(bytes.clone());
            if let Err(e) = backend.write_all(bytes, watch).await {
                warn!("[HTTP/3] streaming backend head write error: {}", e);
                return Err(502);
            }
            // --- レスポンス受信（head → body 逐次） ---
            respond(backend).await
        }
    }
}

/// バックエンドレスポンスを head→body の順で受信し、メインループへ逐次転送する。
///
/// `before_head` は、最終応答のヘッダをメインループへ送る直前まで `true`（F-177 の再送判定に使う）。
#[allow(clippy::too_many_arguments)]
async fn stream_response(
    backend: &BackendIo,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    watch: &UpstreamWatch,
    no_response_body: bool,
    resp_tx: &RespSender,
    notify: &ConnWaker,
    before_head: &Cell<bool>,
    resp_status: &Cell<u16>,
    // キャッシュの外れの要求の応答の取り込み（F-257）
    cache: &RefCell<Option<Box<crate::metrics::CacheSaveContext>>>,
    // 非圧縮の応答の head をメインループへ送ったら立てる（stale-if-error の判定。B-492）
    head_sent: &Cell<bool>,
) -> Result<RespEnd, u16> {
    // 読み取りバッファ（所有権ベース read のため都度払い出し→受け取り）。ゼロで埋めない（読んだ分だけを見る。
    // 以前は要求ごとに 32 KiB をゼロで埋めていた）
    let mut read_buf: Vec<u8> = Vec::with_capacity(RESP_READ_CHUNK);
    let mut head_buf: Vec<u8> = Vec::new();

    // --- ヘッダ終端まで読む ---
    let header_end;
    loop {
        ensure_read_capacity(&mut read_buf, RESP_READ_CHUNK);
        let (res, buf) = backend.read_into(read_buf).await;
        read_buf = buf;
        let n = match res {
            Ok(0) => {
                warn!("[HTTP/3] streaming backend closed before response headers");
                return Err(502);
            }
            Ok(n) => n,
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                warn!("[HTTP/3] streaming backend read error: {}", e);
                return Err(502);
            }
        };
        take_into_head(&mut head_buf, &mut read_buf, n);
        // B-11: 1xx 中間応答（101 以外）は読み捨てて最終応答を待つ（バッファ内に後続の
        // 最終応答ヘッドが既に届いている場合があるため、読み取りせずに再検査する）。
        if let Some(pos) = drain_interim_and_find_header_end(&mut head_buf) {
            header_end = pos;
            break;
        }
        if head_buf.len() > MAX_RESP_HEADER {
            warn!("[HTTP/3] streaming backend response headers too large");
            return Err(502);
        }
    }

    watch.head_done();
    let status = parse_status_code(&head_buf[..header_end]).unwrap_or(502);
    let mut parsed = parse_response_headers(&head_buf[..header_end]);
    if parsed.framing_invalid {
        warn!("[HTTP/3] Backend response has conflicting Content-Length / Transfer-Encoding");
        return Err(502);
    }
    resp_status.set(status);
    // stale-if-error: 上流の 502・504 は中継せずに保存した応答を返す（上流の本文は読まないので接続は戻さない。B-492）
    if crate::proxy::cache_lookup::is_gateway_error(status)
        && send_stale(cache, resp_tx, notify, no_response_body).await
    {
        before_head.set(false);
        return Ok(RespEnd::Close);
    }
    // ヘッダ終端（\r\n\r\n）以降は先読みしたボディ断片（多ければ写さずにバッファごと渡す）
    let leftover = split_read_tail(&mut head_buf, header_end + 4);

    // B-104: 本文を持たない応答（HEAD への応答・204・304）は Content-Length があっても本文を
    // 読まない（キープアライブでは上流が閉じないため、読みに行くとタイムアウトまで止まる）。
    if no_response_body || status == 204 || status == 304 {
        parsed.framing = Framing::Length(0);
    }
    // 101（プロトコル切り替え）は HTTP/3 で中継できず、接続も HTTP/1.1 ではなくなる。
    let reusable_conn = parsed.keep_alive && status != 101;

    // 圧縮判定（content-type / 既存エンコーディング / 既知長）。本文の無い応答は圧縮しない。
    let should_compress = if matches!(parsed.framing, Framing::Length(0)) {
        None
    } else {
        compression.should_compress(
            client_encoding,
            parsed.content_type.as_deref(),
            parsed.content_length,
            parsed.content_encoding.as_deref(),
            status,
            parsed.headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
        )
    };

    let end = if let Some(enc) = should_compress {
        // 圧縮はボディ全体が必要 → バッファ経路（HTTP/2 第1フェーズと同方針）。圧縮して返す応答は保存しない（F-257）
        cache.borrow_mut().take();
        before_head.set(false);
        stream_response_compressed(
            backend,
            status,
            parsed,
            leftover,
            read_buf,
            enc,
            compression,
            watch,
            resp_tx,
        )
        .await?
    } else {
        // --- head 送出（非圧縮ストリーミング） ---
        let framing = parsed.framing;
        let mut headers = parsed.headers;
        // 長さ既知ならそのまま転送（クライアントへ content-length 提示）。chunked/EOF は length 削除。
        if parsed.is_chunked {
            // chunked のデータ長は不定 → content-length は付けない（quiche がストリーム長を管理）。
            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(b"content-length"));
        }
        // キャッシュの外れ: 見出しを取り込む（本文は chunked の枠を解いて送るので `Transfer-Encoding` は無い）。
        // 接続の終わりで区切る本文は保存しない（HTTP/1.1 と同じ）
        if matches!(framing, Framing::Eof) {
            cache.borrow_mut().take();
        } else if let Some(ctx) = cache.borrow_mut().as_deref_mut() {
            ctx.set_header_pairs(
                headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
                status,
            );
        }
        if let Framing::Length(len) = framing {
            watch.declare_length(len as u64);
        }
        before_head.set(false);
        head_sent.set(true);
        if resp_tx
            .send(RespMsg::Head {
                status,
                headers,
                own_server: true,
            })
            .await
            .is_err()
        {
            return Ok(RespEnd::Close); // クライアント切断。
        }
        notify.notify();

        // --- body 逐次転送 ---
        match framing {
            Framing::Length(total) => {
                stream_body_length(
                    backend, leftover, read_buf, total, watch, resp_tx, notify, cache,
                )
                .await?
            }
            Framing::Chunked => {
                stream_body_chunked(backend, leftover, read_buf, watch, resp_tx, notify, cache)
                    .await?
            }
            Framing::Eof => {
                stream_body_eof(backend, leftover, read_buf, watch, resp_tx, notify).await?
            }
        }
    };
    Ok(if reusable_conn { end } else { RespEnd::Close })
}

/// 非圧縮・content-length 既知（または不明だが length フレーミング）のボディ転送。
#[allow(clippy::too_many_arguments)]
async fn stream_body_length(
    backend: &BackendIo,
    leftover: Bytes,
    mut read_buf: Vec<u8>,
    total: usize,
    watch: &UpstreamWatch,
    resp_tx: &RespSender,
    notify: &ConnWaker,
    cache: &RefCell<Option<Box<crate::metrics::CacheSaveContext>>>,
) -> Result<RespEnd, u16> {
    let mut sent = 0usize;
    // B-104: 宣言長を超えて届いたバイト（上流の誤り）があれば接続を再利用しない。
    let mut overrun = leftover.len() > total;
    if !leftover.is_empty() && total > 0 {
        let take = leftover.len().min(total);
        let part = capture_body(cache, leftover.slice(0..take));
        if send_body_bytes(resp_tx, notify, part).await.is_err() {
            return Ok(RespEnd::Close);
        }
        sent += take;
    }
    while sent < total {
        // 残りの長さ + 1 の容量で読む（読めた分をそのまま渡せる。+1 は宣言長を超えて届いたバイトを見つけるため）
        ensure_read_capacity(&mut read_buf, (total - sent).min(RESP_READ_CHUNK - 1) + 1);
        let (res, buf) = backend.read_into(read_buf).await;
        read_buf = buf;
        match res {
            Ok(0) => {
                warn!(
                    "[HTTP/3] streaming backend closed mid-body ({} of {} bytes)",
                    sent, total
                );
                return Err(502);
            }
            Ok(n) => {
                watch.progress();
                let take = n.min(total - sent);
                overrun |= n > take;
                let chunk = capture_body(cache, take_read_chunk(&mut read_buf, n, take));
                if send_body_bytes(resp_tx, notify, chunk).await.is_err() {
                    return Ok(RespEnd::Close);
                }
                sent += take;
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                warn!("[HTTP/3] streaming backend read error mid-body: {}", e);
                return Err(502);
            }
        }
    }
    // 宣言した長さを送り終えた（キャッシュの外れなら保存する。F-257）
    save_captured(cache).await;
    Ok(if overrun {
        RespEnd::Close
    } else {
        RespEnd::Reusable
    })
}

/// `drain_chunked` の結果。
enum ChunkedProgress {
    /// 終端に達していない（次の read を待つ）。
    More,
    /// 終端に達した。`exact` は入力を終端ちょうどまで消費したか（余剰があれば `false`）。
    Done { exact: bool },
    /// クライアントが切断した。
    ClientGone,
}

/// 非圧縮・chunked のボディ転送（`ChunkedDecoder::next_data_span` でゼロコピーデコード）。
async fn stream_body_chunked(
    backend: &BackendIo,
    leftover: Bytes,
    mut read_buf: Vec<u8>,
    watch: &UpstreamWatch,
    resp_tx: &RespSender,
    notify: &ConnWaker,
    cache: &RefCell<Option<Box<crate::metrics::CacheSaveContext>>>,
) -> Result<RespEnd, u16> {
    use crate::http_utils::ChunkedDecoder;
    let mut decoder = ChunkedDecoder::new_unlimited();

    // 先読み分を先にデコード。
    if !leftover.is_empty() {
        match drain_chunked(&mut decoder, &leftover, resp_tx, notify, cache).await {
            ChunkedProgress::More => {}
            ChunkedProgress::Done { exact } => {
                // 終端のチャンクまで送った（キャッシュの外れなら保存する。F-257）
                save_captured(cache).await;
                return Ok(reuse_if(exact));
            }
            ChunkedProgress::ClientGone => return Ok(RespEnd::Close),
        }
    }

    loop {
        ensure_read_capacity(&mut read_buf, RESP_READ_CHUNK);
        let (res, buf) = backend.read_into(read_buf).await;
        read_buf = buf;
        match res {
            Ok(0) => {
                // 終端チャンク前の EOF = 本文の欠落。
                warn!("[HTTP/3] streaming backend closed before the last chunk");
                return Err(502);
            }
            Ok(n) => {
                watch.progress();
                // read_buf の先頭 n バイトを Bytes 化してデコード（span はこの Bytes のスライス）。
                let data = take_read_chunk(&mut read_buf, n, n);
                match drain_chunked(&mut decoder, &data, resp_tx, notify, cache).await {
                    ChunkedProgress::More => {}
                    ChunkedProgress::Done { exact } => {
                        save_captured(cache).await;
                        return Ok(reuse_if(exact));
                    }
                    ChunkedProgress::ClientGone => return Ok(RespEnd::Close),
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                warn!("[HTTP/3] streaming chunked read error: {}", e);
                return Err(502);
            }
        }
    }
}

#[inline]
fn reuse_if(exact: bool) -> RespEnd {
    if exact {
        RespEnd::Reusable
    } else {
        RespEnd::Close
    }
}

/// 1 入力バッファ分の chunked を `next_data_span` で逐次デコードしてストリーム送出する。
async fn drain_chunked(
    decoder: &mut crate::http_utils::ChunkedDecoder,
    data: &Bytes,
    resp_tx: &RespSender,
    notify: &ConnWaker,
    cache: &RefCell<Option<Box<crate::metrics::CacheSaveContext>>>,
) -> ChunkedProgress {
    let mut pos = 0;
    while pos < data.len() {
        let span = decoder.next_data_span(&data[pos..]);
        if span.data_len > 0 {
            // 入力 Bytes のサブスライス（ゼロコピー）。
            let start = pos + span.data_start;
            let chunk = capture_body(cache, data.slice(start..start + span.data_len));
            if send_body_bytes(resp_tx, notify, chunk).await.is_err() {
                return ChunkedProgress::ClientGone;
            }
        }
        if span.complete {
            return ChunkedProgress::Done {
                exact: pos + span.consumed == data.len(),
            };
        }
        if span.consumed == 0 {
            break; // これ以上進めない（次の read を待つ）。
        }
        pos += span.consumed;
    }
    ChunkedProgress::More
}

/// 非圧縮・EOF 終端（長さもチャンクも無い）のボディ転送。接続は再利用できない。
async fn stream_body_eof(
    backend: &BackendIo,
    leftover: Bytes,
    mut read_buf: Vec<u8>,
    watch: &UpstreamWatch,
    resp_tx: &RespSender,
    notify: &ConnWaker,
) -> Result<RespEnd, u16> {
    if !leftover.is_empty() && send_body_bytes(resp_tx, notify, leftover).await.is_err() {
        return Ok(RespEnd::Close);
    }
    loop {
        ensure_read_capacity(&mut read_buf, RESP_READ_CHUNK);
        let (res, buf) = backend.read_into(read_buf).await;
        read_buf = buf;
        match res {
            // EOF 終端の応答。TLS で close_notify を受けずに切れたら切り詰めなので、fin ではなく
            // ストリームリセットにする（F-282）
            Ok(0) if backend.eof_was_clean() => break,
            Ok(0) => {
                warn!(
                    "[HTTP/3] TLS backend closed without close_notify; response may be truncated"
                );
                return Err(502);
            }
            Ok(n) => {
                watch.progress();
                let chunk = take_read_chunk(&mut read_buf, n, n);
                if send_body_bytes(resp_tx, notify, chunk).await.is_err() {
                    return Ok(RespEnd::Close);
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                warn!("[HTTP/3] streaming backend read error mid-body: {}", e);
                return Err(502);
            }
        }
    }
    Ok(RespEnd::Close)
}

/// 圧縮経路: ボディ全体を読み切り、圧縮してから head + body を送る。
#[allow(clippy::too_many_arguments)]
async fn stream_response_compressed(
    backend: &BackendIo,
    status: u16,
    parsed: ParsedHeaders,
    leftover: Bytes,
    mut read_buf: Vec<u8>,
    enc: AcceptedEncoding,
    compression: &CompressionConfig,
    watch: &UpstreamWatch,
    resp_tx: &RespSender,
) -> Result<RespEnd, u16> {
    // ボディ全体を読み取る（圧縮に必要）。
    let mut body: Vec<u8> = Vec::with_capacity(leftover.len().max(RESP_READ_CHUNK));
    let mut decoder = if parsed.is_chunked {
        Some(crate::http_utils::ChunkedDecoder::new_unlimited())
    } else {
        None
    };
    let mut remaining = parsed.content_length;
    let eof_framed = decoder.is_none() && remaining.is_none();

    // 先読み分。
    let mut exact = accumulate_body(&mut body, &mut decoder, &mut remaining, &leftover);
    let mut done =
        decoder.as_ref().map(|d| d.is_complete()).unwrap_or(false) || remaining == Some(0);

    while !done {
        ensure_read_capacity(&mut read_buf, RESP_READ_CHUNK);
        let (res, buf) = backend.read_into(read_buf).await;
        read_buf = buf;
        match res {
            Ok(0) => {
                // length / chunked フレーミングで終端前の EOF は本文の欠落。
                // EOF 終端（どちらも無い）なら正常終了。
                // TLS で close_notify を受けずに切れたら EOF 終端でも切り詰め（F-282）。
                if !eof_framed || !backend.eof_was_clean() {
                    warn!("[HTTP/3] streaming backend closed before the body completed");
                    return Err(502);
                }
                break;
            }
            Ok(n) => {
                watch.progress();
                // B-281: 溜める上限を超えたら打ち切る（長さ不明・chunked の応答）
                if body.len() + n > crate::pool::MAX_COLLECTED_RESPONSE_BODY {
                    warn!("[HTTP/3] upstream response body exceeds the buffering limit");
                    return Err(502);
                }
                exact = accumulate_body(&mut body, &mut decoder, &mut remaining, &read_buf[..n]);
                done = decoder.as_ref().map(|d| d.is_complete()).unwrap_or(false)
                    || remaining == Some(0);
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                warn!("[HTTP/3] streaming backend read error: {}", e);
                return Err(502);
            }
        }
    }

    // 圧縮器が失敗したら、圧縮せずに送る（B-1235）
    let (compressed, encoded) = match crate::http3_server::compress_body_h3(&body, enc, compression)
    {
        Some(out) => (out, true),
        None => (body, false),
    };

    let mut headers = parsed.headers;
    set_compressed_headers(&mut headers, encoded.then_some(enc));

    if resp_tx
        .send(RespMsg::Head {
            status,
            headers,
            own_server: true,
        })
        .await
        .is_err()
    {
        return Ok(RespEnd::Close);
    }
    let _ = resp_tx.send(RespMsg::Body(Bytes::from(compressed))).await;
    Ok(if eof_framed {
        RespEnd::Close
    } else {
        reuse_if(exact)
    })
}

/// 圧縮経路用: 1 入力スライスをデコード（chunked）または素通し（length/eof）して body へ蓄積する。
///
/// 戻り値は「入力を余らせずに消費したか」（B-104: 終端の後ろに余剰バイトがあれば `false`）。
fn accumulate_body(
    body: &mut Vec<u8>,
    decoder: &mut Option<crate::http_utils::ChunkedDecoder>,
    remaining: &mut Option<usize>,
    data: &[u8],
) -> bool {
    if let Some(dec) = decoder {
        let mut pos = 0;
        while pos < data.len() {
            let span = dec.next_data_span(&data[pos..]);
            if span.data_len > 0 {
                let start = pos + span.data_start;
                body.extend_from_slice(&data[start..start + span.data_len]);
            }
            if span.complete {
                return pos + span.consumed == data.len();
            }
            if span.consumed == 0 {
                break;
            }
            pos += span.consumed;
        }
        true
    } else if let Some(rem) = remaining {
        let take = data.len().min(*rem);
        body.extend_from_slice(&data[..take]);
        *rem -= take;
        take == data.len()
    } else {
        body.extend_from_slice(data);
        true
    }
}

// ============================================================================
// バッファ経路の上流往復（B-104 / B-105）
// ============================================================================

/// バッファ経路の上流往復の設定（`handle_request` から渡す）。
pub(crate) struct BufferedExchange<'a> {
    pub target: &'a crate::config::ProxyTarget,
    pub timeout_secs: u64,
    pub tls_profile: crate::upstream_tls::TlsProfile,
    pub pool_max_idle: usize,
    pub pool_idle_timeout_secs: u64,
    /// HEAD 要求か（応答本文を読まない）。
    pub no_response_body: bool,
    /// F-177: 冪等な要求か（再利用した接続が応答前に失敗したとき 1 回だけ再送する）。
    pub idempotent: bool,
}

/// バッファ経路の上流応答（本文はフレーミングを外した完全な本文）。
pub(crate) struct BufferedResponse {
    pub status: u16,
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
    pub body: Vec<u8>,
}

/// 完成済みの HTTP/1.1 要求（head + 本文。`Connection: close` は付けない）を上流へ送り、
/// 応答全体を受け取る。
///
/// B-104: 上流接続は HTTP/3 ワーカーのプール（ストリーミング経路と共通）から取り出し、
/// 応答の終端をちょうど読み切ったときだけ返す。
/// B-105: HTTPS 上流も同じ非同期経路（`tls_connect`）で扱う。以前はスレッドを生成して
/// 同期 TLS で接続し、5ms 刻みでポーリングしていた。
/// F-177: 再利用した接続が応答の 1 バイト目より前に失敗し、要求が冪等なら、要求全体を
/// 保持しているので新規接続で 1 回だけ再送する。
/// B-901: 上流が [`UPSTREAM_STALL_SECS`] の間進まなければ `TimedOut`、クライアントが去れば `ConnectionAborted` で終え、
/// 上流の接続を閉じる（`watch` は応答のチャネルの見張り）。
pub(crate) async fn exchange_buffered(
    cfg: &BufferedExchange<'_>,
    request: Bytes,
    watch: &UpstreamWatch,
) -> io::Result<BufferedResponse> {
    let run = std::pin::pin!(run_buffered_exchange(cfg, request, watch));
    let ended = watch.guard(run).await;
    match ended {
        Ok(result) => result,
        Err(WaitEnd::Stalled) => {
            log_upstream_stalled();
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "backend response timeout",
            ))
        }
        Err(WaitEnd::ClientGone) => Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
    }
}

/// [`exchange_buffered`] の往復（接続・再送を含む）
async fn run_buffered_exchange(
    cfg: &BufferedExchange<'_>,
    request: Bytes,
    watch: &UpstreamWatch,
) -> io::Result<BufferedResponse> {
    let target = cfg.target;
    let addr = target.conn_addr();
    let addr = addr.as_str();
    let sni = target.sni();
    let pool_key = if target.use_tls {
        crate::http_utils::PoolKeyStr::tls_addr(addr, sni, cfg.tls_profile)
    } else {
        crate::http_utils::PoolKeyStr::plain_addr(addr)
    };

    let mut pooled = h3_pool_get(pool_key.as_str());
    loop {
        let reused = pooled.is_some();
        watch.begin();
        let backend = match pooled.take() {
            Some(b) => b,
            None => {
                // 接続と握手は自分の期限を持つ
                watch.pause();
                let backend = connect_backend_io(
                    addr,
                    cfg.timeout_secs,
                    target.use_tls,
                    sni,
                    cfg.tls_profile,
                )
                .await
                .map_err(|status| {
                    io::Error::new(
                        if status == 504 {
                            io::ErrorKind::TimedOut
                        } else {
                            io::ErrorKind::ConnectionRefused
                        },
                        "backend connect failed",
                    )
                })?;
                watch.resume();
                backend
            }
        };
        let mut got_response_bytes = false;
        let result = buffered_round_trip(
            &backend,
            request.clone(),
            watch,
            cfg.no_response_body,
            &mut got_response_bytes,
        )
        .await;
        match result {
            Ok((resp, RespEnd::Reusable)) if backend.is_clean() => {
                h3_pool_put(
                    pool_key.as_str(),
                    backend,
                    cfg.pool_max_idle,
                    cfg.pool_idle_timeout_secs,
                );
                return Ok(resp);
            }
            Ok((resp, _)) => return Ok(resp),
            Err(e) if reused && !got_response_bytes && cfg.idempotent => {
                debug!(
                    "[HTTP/3] pooled backend connection failed before the response ({}); retrying on a fresh connection",
                    e
                );
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

/// 要求を送り、応答を最後まで読む（バッファ経路の 1 往復）。
async fn buffered_round_trip(
    backend: &BackendIo,
    request: Bytes,
    watch: &UpstreamWatch,
    no_response_body: bool,
    got_response_bytes: &mut bool,
) -> io::Result<(BufferedResponse, RespEnd)> {
    backend.write_all(request, watch).await?;

    // ゼロで埋めない読み取りバッファ（`stream_response` と同じ）
    let mut read_buf: Vec<u8> = Vec::with_capacity(RESP_READ_CHUNK);
    let mut head_buf: Vec<u8> = Vec::new();
    let header_end = loop {
        ensure_read_capacity(&mut read_buf, RESP_READ_CHUNK);
        let (res, buf) = backend.read_into(read_buf).await;
        read_buf = buf;
        let n = match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "backend closed before response headers",
                ))
            }
            Ok(n) => n,
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        };
        *got_response_bytes = true;
        take_into_head(&mut head_buf, &mut read_buf, n);
        if let Some(pos) = drain_interim_and_find_header_end(&mut head_buf) {
            break pos;
        }
        if head_buf.len() > MAX_RESP_HEADER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "backend response headers too large",
            ));
        }
    };

    watch.head_done();
    let status = parse_status_code(&head_buf[..header_end]).unwrap_or(502);
    let mut parsed = parse_response_headers(&head_buf[..header_end]);
    if parsed.framing_invalid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "backend response has conflicting Content-Length / Transfer-Encoding",
        ));
    }
    if no_response_body || status == 204 || status == 304 {
        parsed.framing = Framing::Length(0);
    }
    let reusable_conn = parsed.keep_alive && status != 101;
    // 見出しの後ろに続けて届いた本文（溜める先へ直接写す。以前は `Bytes` へ写してから写していた）
    let leftover = &head_buf[header_end + 4..];

    let mut decoder = if matches!(parsed.framing, Framing::Chunked) {
        Some(crate::http_utils::ChunkedDecoder::new_unlimited())
    } else {
        None
    };
    let mut remaining = match parsed.framing {
        Framing::Length(n) => Some(n),
        _ => None,
    };
    let eof_framed = matches!(parsed.framing, Framing::Eof);
    // B-322: 上流の Content-Length（信用できない）で確保しない。上限を超えるものは読む前に断る（F35）
    if remaining.is_some_and(|n| n > crate::pool::MAX_COLLECTED_RESPONSE_BODY) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "upstream response body exceeds the buffering limit",
        ));
    }
    let mut body: Vec<u8> = Vec::with_capacity(remaining.unwrap_or(leftover.len()));
    let mut exact = accumulate_body(&mut body, &mut decoder, &mut remaining, leftover);
    let mut done =
        decoder.as_ref().map(|d| d.is_complete()).unwrap_or(false) || remaining == Some(0);
    while !done {
        ensure_read_capacity(&mut read_buf, RESP_READ_CHUNK);
        let (res, buf) = backend.read_into(read_buf).await;
        read_buf = buf;
        match res {
            // TLS で close_notify を受けずに切れたら切り詰めなので完了とみなさない（F-282）
            Ok(0) if eof_framed && backend.eof_was_clean() => break,
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "backend closed before the body completed",
                ))
            }
            Ok(n) => {
                watch.progress();
                // B-281: 溜める上限を超えたら打ち切る（長さ不明・chunked の応答）
                if body.len() + n > crate::pool::MAX_COLLECTED_RESPONSE_BODY {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "upstream response body exceeds the buffering limit",
                    ));
                }
                exact = accumulate_body(&mut body, &mut decoder, &mut remaining, &read_buf[..n]);
                done = decoder.as_ref().map(|d| d.is_complete()).unwrap_or(false)
                    || remaining == Some(0);
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }

    // 本文はフレーミングを外した完全な形で返すので、chunked の痕跡と（圧縮等で変わりうる）
    // 長さは呼び出し側が付け直す。Content-Length は本文長に合わせる。
    let headers: Vec<(Vec<u8>, Vec<u8>)> = parsed
        .headers
        .into_iter()
        .filter(|(n, _)| !n.eq_ignore_ascii_case(b"content-length") || no_response_body)
        .map(|(n, v)| (n.to_vec(), v.to_vec()))
        .collect();
    let end = if reusable_conn && !eof_framed && exact {
        RespEnd::Reusable
    } else {
        RespEnd::Close
    };
    Ok((
        BufferedResponse {
            status,
            headers,
            body,
        },
        end,
    ))
}

// ============================================================================
// 内部ヘルパー
// ============================================================================

/// レスポンス読み取り 1 回分のサイズ。
const RESP_READ_CHUNK: usize = 64 * 1024;
/// レスポンスヘッダの最大許容サイズ。
const MAX_RESP_HEADER: usize = 256 * 1024;

/// 見出しを探す間の読み取りを見出しのバッファへ移す。見出しのバッファが空なら（1 回目の読み取り。ほぼ全部）
/// 読み取りバッファをそのまま見出しのバッファにして写さない（次の読み取りの前に `ensure_read_capacity` で
/// 新しいバッファを用意する）。続きなら後ろへ足す
fn take_into_head(head_buf: &mut Vec<u8>, read_buf: &mut Vec<u8>, n: usize) {
    if head_buf.is_empty() {
        *head_buf = std::mem::take(read_buf);
        head_buf.truncate(n);
    } else {
        head_buf.extend_from_slice(&read_buf[..n]);
    }
}

/// 読み取りの前に容量を用意する（`take_into_head`・`take_read_chunk` でバッファを渡した後）。容量 0 で読むと
/// 0 バイト（EOF と区別できない）になる
#[inline]
fn ensure_read_capacity(read_buf: &mut Vec<u8>, cap: usize) {
    if read_buf.capacity() == 0 {
        *read_buf = Vec::with_capacity(cap.max(1));
    }
}

/// `buf[start..]`（見出しの後ろに続けて届いた本文）を `Bytes` にする。容量の半分以上あればバッファごと渡して
/// 写さない（見出しの分と空きは本文を送り終えるまで残るが、多くても 2 倍）。少なければ写す
fn split_read_tail(buf: &mut Vec<u8>, start: usize) -> Bytes {
    let tail = buf.len() - start;
    if tail > 0 && tail * 2 >= buf.capacity() {
        Bytes::from(std::mem::take(buf)).slice(start..)
    } else {
        Bytes::copy_from_slice(&buf[start..])
    }
}

/// 読んだ `n` バイトのうち先頭 `take` バイトを本文の断片（`Bytes`）にする。容量の半分以上を読めたらバッファごと
/// 渡して写さない（quiche は送り終えて ACK を受けるまで断片を持つので、少ない本文で大きな容量を握らない）。
/// 渡したら `read_buf` は容量 0 になる（次の読み取りの前に `ensure_read_capacity`）。少なければ読んだ分だけを
/// 写してバッファを使い回す
fn take_read_chunk(read_buf: &mut Vec<u8>, n: usize, take: usize) -> Bytes {
    if n * 2 >= read_buf.capacity() {
        let mut full = std::mem::take(read_buf);
        full.truncate(take);
        Bytes::from(full)
    } else {
        Bytes::copy_from_slice(&read_buf[..take])
    }
}

/// ボディ断片をレスポンスチャネルへ送る（送出後にメインループへ通知）。
#[inline]
async fn send_body_bytes(resp_tx: &RespSender, notify: &ConnWaker, chunk: Bytes) -> Result<(), ()> {
    resp_tx.send(RespMsg::Body(chunk)).await.map_err(|_| ())?;
    notify.notify();
    Ok(())
}

/// io_uring RECV を発行し、EAGAIN 時は POLL_ADD（`readable()`）で読み取り可能を待って
/// からリトライする。**ビジースピンせず**イベントループへ制御を返すため、メインループ
/// （QUIC 駆動）が starve しない（io_uring RECV は無データ時に EAGAIN を返し得る）。
async fn read_tcp(backend: &TcpStream, mut buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
    loop {
        let (res, b) = backend.read(buf).await;
        buf = b;
        match res {
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                if let Err(e) = backend.readable().await {
                    return (Err(e), buf);
                }
            }
            other => return (other, buf),
        }
    }
}

/// 所有バッファ（`Bytes`）をバックエンドへ全量書き込む（部分書き込みを処理）。
///
/// EAGAIN 時は POLL_ADD（`writable()`）で書き込み可能を待ってからリトライする。**ビジー
/// スピンしない**（大容量チャンクで送信バッファが埋まってもメインループを starve させない）。
async fn write_all_tcp(
    backend: &TcpStream,
    mut buf: Bytes,
    watch: &UpstreamWatch,
) -> io::Result<()> {
    use bytes::Buf;
    while !buf.is_empty() {
        let len = buf.len();
        let (res, returned) = backend.write(buf).await;
        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "backend write returned 0",
                ))
            }
            Ok(n) if n >= len => {
                watch.progress();
                return Ok(());
            }
            Ok(n) => {
                watch.progress();
                let mut b = returned;
                b.advance(n);
                buf = b;
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                buf = returned;
                backend.writable().await?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// 1 つのリクエストボディフレームを chunked エンコードしてバックエンドへ送る。
///
/// チャンクサイズ行と終端 CRLF のみ小バッファを確保し、**ペイロード本体は受信フレームの
/// 所有バッファ（`Bytes`）をそのまま書き込む（ゼロコピー）**。
async fn send_backend_chunk(
    backend: &BackendIo,
    data: Bytes,
    watch: &UpstreamWatch,
) -> io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let mut header = Vec::with_capacity(18);
    crate::http_utils::push_chunk_size_line(&mut header, data.len());
    backend.write_all(Bytes::from(header), watch).await?;
    backend.write_all(data, watch).await?;
    backend
        .write_all(Bytes::from_static(b"\r\n"), watch)
        .await?;
    Ok(())
}

/// レスポンスボディのフレーミング種別。
enum Framing {
    /// Content-Length 既知。
    Length(usize),
    /// Transfer-Encoding: chunked。
    Chunked,
    /// 長さ不明（Connection: close で EOF 終端）。
    Eof,
}

/// パース済みレスポンスヘッダ。
struct ParsedHeaders {
    /// クライアントへ転送するヘッダ（ホップバイホップ除去済み）。
    headers: RespHeaders,
    framing: Framing,
    is_chunked: bool,
    content_length: Option<usize>,
    content_type: Option<Bytes>,
    content_encoding: Option<Bytes>,
    /// B-104: 上流がこの応答の後も接続を維持するか（HTTP/1.1 で `Connection: close` 無し、
    /// または HTTP/1.0 で `Connection: keep-alive`）。`false` なら接続をプールへ返さない。
    keep_alive: bool,
    /// B-246: 本文の区切りを決められない（Content-Length の食い違い・Transfer-Encoding との併記）
    framing_invalid: bool,
}

/// HTTP/1.1 レスポンスヘッダ部（ステータス行除く）をパースし、転送用ヘッダとフレーミングを返す。
fn parse_response_headers(header_bytes: &[u8]) -> ParsedHeaders {
    let mut headers: RespHeaders = Vec::new();
    // B-246: Content-Length は全部見て、Transfer-Encoding を優先する
    let mut framing_headers = crate::http_utils::FramingHeaders::default();
    let mut content_type: Option<Bytes> = None;
    let mut content_encoding: Option<Bytes> = None;
    let http11 = header_bytes.starts_with(b"HTTP/1.1");
    let mut conn_close = false;
    let mut conn_keep_alive = false;

    // 最初の行（ステータス行）はスキップ。
    let after_status = memchr::memchr(b'\n', header_bytes)
        .map(|i| &header_bytes[i + 1..])
        .unwrap_or(&[]);

    for line in after_status.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let colon = match memchr::memchr(b':', line) {
            Some(c) => c,
            None => continue,
        };
        let name = &line[..colon];
        let value = line[colon + 1..]
            .strip_prefix(b" ")
            .unwrap_or(&line[colon + 1..]);

        if name.eq_ignore_ascii_case(b"transfer-encoding") {
            framing_headers.transfer_encoding(value);
            continue; // HTTP/3 へは転送しない。
        }
        if name.eq_ignore_ascii_case(b"connection") {
            // トークンのリスト（例: `keep-alive, Upgrade`）。
            for token in value.split(|&b| b == b',') {
                let token = token.trim_ascii();
                if token.eq_ignore_ascii_case(b"close") {
                    conn_close = true;
                } else if token.eq_ignore_ascii_case(b"keep-alive") {
                    conn_keep_alive = true;
                }
            }
            continue; // ホップバイホップ。
        }
        if name.eq_ignore_ascii_case(b"keep-alive") {
            continue; // ホップバイホップ。
        }
        if name.eq_ignore_ascii_case(b"content-length") {
            framing_headers.content_length(value);
            // content-length は転送ヘッダにも残す（length フレーミングのクライアント提示用）。
        }
        if name.eq_ignore_ascii_case(b"content-type") {
            content_type = Some(Bytes::copy_from_slice(value));
        }
        if name.eq_ignore_ascii_case(b"content-encoding") {
            content_encoding = Some(Bytes::copy_from_slice(value));
        }
        headers.push((Bytes::copy_from_slice(name), Bytes::copy_from_slice(value)));
    }

    let f = framing_headers.finish();
    let is_chunked = f.chunked;
    let content_length = f.content_length;
    let framing = if is_chunked {
        Framing::Chunked
    } else if let Some(len) = content_length {
        Framing::Length(len)
    } else {
        Framing::Eof
    };

    ParsedHeaders {
        headers,
        framing,
        is_chunked,
        content_length,
        content_type,
        content_encoding,
        keep_alive: !conn_close && (http11 || conn_keep_alive),
        framing_invalid: f.invalid,
    }
}

/// 先頭の 1xx 中間応答（101 以外）を読み捨てた上でヘッダ終端位置を返す（B-11）。
///
/// バックエンドが 100 Continue / 103 Early Hints 等の中間応答を最終応答より先に
/// 送ってきた場合、そのヘッドを drain して最終応答の解析に進む（1xx にボディはない）。
fn drain_interim_and_find_header_end(head_buf: &mut Vec<u8>) -> Option<usize> {
    loop {
        let pos = find_header_end(head_buf)?;
        let status = parse_status_code(&head_buf[..pos]).unwrap_or(502);
        if (100..=199).contains(&status) && status != 101 {
            head_buf.drain(..pos + 4);
            continue;
        }
        return Some(pos);
    }
}

/// HTTP レスポンスのヘッダ終端（`\r\n\r\n`）位置を返す。
fn find_header_end(data: &[u8]) -> Option<usize> {
    let mut search_from = 0;
    while let Some(idx) = memchr::memchr(b'\r', &data[search_from..]) {
        let pos = search_from + idx;
        if data.len() >= pos + 4 && &data[pos..pos + 4] == b"\r\n\r\n" {
            return Some(pos);
        }
        search_from = pos + 1;
        if search_from >= data.len() {
            break;
        }
    }
    None
}

/// ステータス行からステータスコードをパースする。
fn parse_status_code(header: &[u8]) -> Option<u16> {
    let first_line = header.split(|&b| b == b'\n').next()?;
    let mut parts = first_line.split(|&b| b == b' ').filter(|s| !s.is_empty());
    let _http = parts.next()?;
    let code = parts.next()?;
    std::str::from_utf8(code).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // NOTE: channel / Notify の単体テストは抽出先の [`crate::stream_channel`] に移設した（F-116）。

    #[test]
    fn b1240_compressed_relay_headers_carry_vary() {
        let h =
            |n: &'static str, v: &'static str| (Bytes::from_static(n.as_bytes()), Bytes::from(v));
        for enc in [Some(AcceptedEncoding::Gzip), None] {
            let mut headers = vec![
                h("content-length", "10"),
                h("content-encoding", "identity"),
                h("vary", "Origin"),
            ];
            set_compressed_headers(&mut headers, enc);
            let mut want = vec![h("vary", "Origin")];
            if enc.is_some() {
                want.push(h("content-encoding", "gzip"));
            }
            want.push(h("vary", "Accept-Encoding"));
            assert_eq!(headers, want, "{enc:?}");
        }
    }

    #[test]
    fn b104_keep_alive_detection() {
        let h = parse_response_headers(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n");
        assert!(h.keep_alive);
        let h = parse_response_headers(b"HTTP/1.1 200 OK\r\nConnection: close\r\n");
        assert!(!h.keep_alive);
        let h = parse_response_headers(b"HTTP/1.1 200 OK\r\nConnection: Keep-Alive, Close\r\n");
        assert!(!h.keep_alive);
        let h = parse_response_headers(b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n");
        assert!(
            !h.keep_alive,
            "HTTP/1.0 closes unless keep-alive is requested"
        );
        let h = parse_response_headers(b"HTTP/1.0 200 OK\r\nConnection: keep-alive\r\n");
        assert!(h.keep_alive);
        // Connection ヘッダはクライアントへ転送しない（ホップバイホップ）。
        assert!(h
            .headers
            .iter()
            .all(|(n, _)| !n.eq_ignore_ascii_case(b"connection")));
    }

    #[test]
    fn b104_accumulate_body_reports_overrun() {
        let mut body = Vec::new();
        let mut dec = None;
        let mut rem = Some(3usize);
        assert!(accumulate_body(
            &mut body,
            &mut dec,
            &mut rem,
            &Bytes::from_static(b"abc")
        ));
        let mut rem = Some(3usize);
        let mut body = Vec::new();
        assert!(!accumulate_body(
            &mut body,
            &mut dec,
            &mut rem,
            &Bytes::from_static(b"abcd")
        ));
        assert_eq!(body, b"abc");

        let mut dec = Some(crate::http_utils::ChunkedDecoder::new_unlimited());
        let mut rem = None;
        let mut body = Vec::new();
        assert!(accumulate_body(
            &mut body,
            &mut dec,
            &mut rem,
            &Bytes::from_static(b"3\r\nabc\r\n0\r\n\r\n")
        ));
        assert_eq!(body, b"abc");
        let mut dec = Some(crate::http_utils::ChunkedDecoder::new_unlimited());
        let mut body = Vec::new();
        assert!(!accumulate_body(
            &mut body,
            &mut dec,
            &mut rem,
            &Bytes::from_static(b"3\r\nabc\r\n0\r\n\r\nX")
        ));
    }

    /// rustls の client/server をメモリ上でハンドシェイクさせる（テスト用）。
    /// docker build のサンドボックス等、io_uring が seccomp で拒否される環境では
    /// ランタイムを起動できない（`l4::proxy` のテストと同じ判定）。
    #[cfg(all(veil_rt_uring, target_os = "linux"))]
    fn runtime_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    #[cfg(not(all(veil_rt_uring, target_os = "linux")))]
    fn runtime_available() -> bool {
        true
    }

    #[cfg(unix)]
    fn handshaked_pair() -> (rustls::ClientConnection, rustls::ServerConnection) {
        use std::sync::Arc;
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let provider = Arc::new(crate::tls_provider::provider::default_provider());
        let cert_der = ck.cert.der().clone();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()),
        );
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut client = rustls::ClientConnection::new(
            Arc::new(client_cfg),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut server = rustls::ServerConnection::new(Arc::new(server_cfg)).unwrap();
        while client.is_handshaking() || server.is_handshaking() {
            let mut buf = Vec::new();
            client.write_tls(&mut buf).unwrap();
            server.read_tls(&mut &buf[..]).unwrap();
            server.process_new_packets().unwrap();
            let mut buf = Vec::new();
            server.write_tls(&mut buf).unwrap();
            client.read_tls(&mut &buf[..]).unwrap();
            client.process_new_packets().unwrap();
        }
        (client, server)
    }

    /// 1 回の生 read に「16KB レコードの末尾 + 後続の小さいレコード群」が入っても
    /// `TlsBackend::read_into` がエラーにならず全量を返すこと（回帰テスト）。
    ///
    /// rustls の deframer は `read_tls` 1 回あたり最大 4KB しか取り込まないため、
    /// 生 read 1 回分（最大 16KB）を平文の排出なしに投入し続けると、16KB レコードが
    /// 完成した直後に小さいレコードの平文が積み増されて受信平文上限（16KB）を超え、
    /// 次の `read_tls` が "received plaintext buffer full" で失敗していた。
    /// HTTP/3 の TLS バックエンド経路はこのエラーで本文を途中終了させ、macOS の E2E
    /// （1.2MB のアップロード折り返し）で切り詰められた応答が 200 で返っていた。
    #[cfg(unix)]
    #[test]
    // 理由付き allow: テストコード（書き込みスレッドの完了待ちに同期 sleep を使う。データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn tls_backend_read_survives_large_record_followed_by_small_records() {
        use std::io::Write as _;
        use std::os::unix::io::FromRawFd as _;

        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }

        let (client, mut server) = handshaked_pair();
        // 16KB の最大長レコード 1 本 + 200 バイトのレコード 80 本。
        let mut expected = Vec::new();
        let big: Vec<u8> = (0..16 * 1024).map(|i| (i % 251) as u8).collect();
        let mut cipher = Vec::new();
        server.writer().write_all(&big).unwrap();
        expected.extend_from_slice(&big);
        server.write_tls(&mut cipher).unwrap();
        for i in 0..80u8 {
            let small = [i; 200];
            server.writer().write_all(&small).unwrap();
            expected.extend_from_slice(&small);
            while server.wants_write() {
                server.write_tls(&mut cipher).unwrap();
            }
        }

        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds は 2 要素の有効な配列。
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "socketpair failed");
        // 暗号文を一括で流し込む（受信側が 1 回の read で 16KB を取り込めるように）。
        // SAFETY: fds[1] は socketpair が返した所有 fd で、ここで一度だけ所有権を移す。
        let mut peer = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fds[1]) };
        let writer = std::thread::spawn(move || {
            peer.write_all(&cipher).unwrap();
            peer
        });
        std::thread::sleep(std::time::Duration::from_millis(100));

        // SAFETY: fds[0] は socketpair が返した所有 fd で、TlsBackend へ所有権を移す。
        let inner = unsafe { TcpStream::from_raw_fd(fds[0]) };
        let backend = TlsBackend::new(inner, Some(client), Vec::new());
        let got = crate::runtime::block_on(async move {
            let mut got = Vec::new();
            // 長さ 0・容量だけのバッファ（応答の読み取りはゼロで埋めないバッファを渡す）
            let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
            while got.len() < expected.len() {
                let (res, b) = backend.read_into(buf).await;
                buf = b;
                let n = res.expect("TLS backend read must not fail");
                assert!(n > 0, "unexpected EOF after {} bytes", got.len());
                got.extend_from_slice(&buf[..n]);
            }
            assert_eq!(got, expected);
            got.len()
        });
        assert_eq!(got, 16 * 1024 + 80 * 200);
        drop(writer.join().unwrap());
    }

    /// EOF で区切る応答の完了判定（F-282）: 上流が close_notify を送って閉じたときだけ
    /// `eof_was_clean` が真になり、送らずに切れたときは偽になること。
    #[cfg(unix)]
    #[test]
    fn tls_backend_eof_reports_close_notify() {
        use std::io::Write as _;
        use std::os::unix::io::FromRawFd as _;

        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }

        for send_close_notify in [true, false] {
            let (client, mut server) = handshaked_pair();
            let mut cipher = Vec::new();
            server.writer().write_all(b"partial body").unwrap();
            if send_close_notify {
                server.send_close_notify();
            }
            while server.wants_write() {
                server.write_tls(&mut cipher).unwrap();
            }

            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: fds は 2 要素の有効な配列。
            let rc =
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
            assert_eq!(rc, 0, "socketpair failed");
            {
                // SAFETY: fds[1] は socketpair が返した所有 fd で、ここで一度だけ所有権を移す。
                let mut peer = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fds[1]) };
                peer.write_all(&cipher).unwrap();
                // ブロックの終わりで閉じる（相手から見て EOF）。
            }

            // SAFETY: fds[0] は socketpair が返した所有 fd で、TlsBackend へ所有権を移す。
            let inner = unsafe { TcpStream::from_raw_fd(fds[0]) };
            let backend =
                BackendIo::Tls(Box::new(TlsBackend::new(inner, Some(client), Vec::new())));
            let (body, clean) = crate::runtime::block_on(async move {
                let mut got = Vec::new();
                let mut buf = vec![0u8; 4096];
                loop {
                    let (res, b) = backend.read_into(buf).await;
                    buf = b;
                    let n = res.expect("TLS backend read must not fail");
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                (got, backend.eof_was_clean())
            });
            assert_eq!(body, b"partial body");
            assert_eq!(
                clean, send_close_notify,
                "close_notify sent: {send_close_notify}"
            );
        }
    }

    /// B-691: HTTP/3 の上流の TLS の読み取りも、close_notify を受けていて平文が残っていなければ、TCP が閉じるのを待たずに
    /// EOF を返す（`pool::b691_tls_eof_tests` と同じ場合）
    #[cfg(unix)]
    #[test]
    fn b691_tls_backend_read_returns_eof_on_close_notify_without_fin() {
        use crate::pool::idle_tls_test_util as util;

        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let mut wrong = Vec::new();
        for how in util::CLOSINGS {
            let p = util::prepare(util::Sent::Nothing);
            let (server, sock) = p.upstream.expect("upstream kept open").into_parts();
            let mut peer = util::ClosingPeer::new(server, sock, how);
            let backend = BackendIo::Tls(Box::new(TlsBackend::new(
                p.ours,
                Some(p.client),
                Vec::new(),
            )));
            let r: Result<(), String> = crate::runtime::block_on(async move {
                // `Closing::Reset` の相手が読まずに閉じるもの
                backend
                    .write_all(Bytes::from_static(b"unread"), &UpstreamWatch::default())
                    .await
                    .expect("write");
                let want = peer.send_data();
                let mut got = Vec::new();
                let read = crate::runtime::time::timeout(Duration::from_secs(10), async {
                    let mut told = false;
                    loop {
                        let (r, b) = backend.read_into(Vec::with_capacity(4096)).await;
                        match r {
                            Ok(0) => return Ok(()),
                            Ok(n) => got.extend_from_slice(&b[..n]),
                            Err(e) => return Err(format!("read: {e}")),
                        }
                        if !told && got.len() >= want.len() {
                            told = true;
                            peer.data_was_read();
                        }
                    }
                })
                .await;
                read.map_err(|_| "no EOF within the limit".to_string())??;
                if got != want {
                    return Err(format!("read {} of {} bytes", got.len(), want.len()));
                }
                if backend.eof_was_clean() != how.is_clean() {
                    return Err(format!("eof_was_clean: {}", backend.eof_was_clean()));
                }
                Ok(())
            });
            if let Err(e) = r {
                wrong.push(format!("{how:?}: {e}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// B-901: `run` を応答のチャネルの見張りで包み、200ms の後に `act`（メインループの代わり）を呼ぶ。`run` の終わり方
    fn b901_guard<T: 'static>(
        run: impl FnOnce(Rc<RespSender>) -> std::pin::Pin<Box<dyn std::future::Future<Output = T>>>,
        act: impl FnOnce(RespReceiver) -> Option<RespReceiver> + 'static,
    ) -> Result<T, WaitEnd> {
        let (tx, rx) = resp_channel(1);
        let tx = Rc::new(tx);
        let run = run(tx.clone());
        // 落とさなかった受信端は往復の終わりまで残す
        let kept = Rc::new(RefCell::new(None));
        let keep = kept.clone();
        crate::runtime::block_on(async move {
            let run = std::pin::pin!(run);
            crate::runtime::spawn(async move {
                crate::runtime::time::sleep(Duration::from_millis(200)).await;
                *keep.borrow_mut() = act(rx);
            });
            let end =
                crate::runtime::time::timeout(Duration::from_secs(10), tx.side().guard(run)).await;
            drop(kept);
            end.expect("the exchange was not woken")
        })
    }

    /// B-901: 応答の受信端が落ちると、何かを待っている往復はその場で起きて打ち切られる
    #[test]
    fn b901_dropping_the_receiver_ends_the_exchange_at_once() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let start = std::time::Instant::now();
        let end = b901_guard::<()>(
            |_| Box::pin(std::future::pending()),
            |rx| {
                drop(rx);
                None
            },
        );
        assert_eq!(end, Err(WaitEnd::ClientGone));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        // 往復を始める前に去っていれば、始めない
        let (tx, rx) = resp_channel(1);
        drop(rx);
        let end = crate::runtime::block_on(async move {
            let run = std::pin::pin!(async { panic!("polled after the client left") });
            let end: Result<(), _> = tx.side().guard(run).await;
            end
        });
        assert_eq!(end, Err(WaitEnd::ClientGone));
    }

    /// B-901: 期限で打ち切った後の応答（504）は送れる。去ったクライアントへの送りは始めない
    #[test]
    fn b901_the_error_after_a_stall_can_be_sent() {
        use std::future::Future as _;
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        for (end, sent) in [(WaitEnd::Stalled, true), (WaitEnd::ClientGone, false)] {
            let (tx, rx) = resp_channel(1);
            {
                let run = std::pin::pin!(std::future::pending::<()>());
                let mut guard = std::pin::pin!(tx.side().guard(run));
                assert!(guard.as_mut().poll(&mut cx).is_pending());
                rx.side().stop(end);
                assert_eq!(guard.as_mut().poll(&mut cx), Poll::Ready(Err(end)));
            }
            let send = std::pin::pin!(tx.send(RespMsg::Error { status: 504 }));
            let sending = std::pin::pin!(tx.side().guard(send)).poll(&mut cx);
            assert_eq!(matches!(sending, Poll::Ready(Ok(Ok(())))), sent, "{end:?}");
            assert_eq!(matches!(rx.try_recv(), TryRecv::Item(_)), sent, "{end:?}");
        }
    }

    /// B-901・B-616: クライアントが去ったことを往復が自分で知って終われるなら、打ち切らずにその結果を返す（つないだ接続を
    /// プールへ返せる）
    #[test]
    fn b901_an_exchange_that_ends_by_itself_is_not_cut_off() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (req_tx, req_rx) = channel::<Bytes>(1);
        let end = b901_guard(
            |_| Box::pin(async move { req_rx.recv().await.is_none() && req_rx.is_cut_off() }),
            |rx| {
                // メインループはストリームを捨てると、要求の送信端も一緒に落とす
                drop(rx);
                drop(req_tx);
                None
            },
        );
        assert_eq!(end, Ok(true));
    }

    /// B-901: 期限が数えるのは上流のせいの待ちだけ（見回りの時刻を渡して確かめる。時刻は待たない）
    #[test]
    fn b901_watch_counts_only_waits_on_the_upstream() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        const LIMIT: Duration = Duration::from_secs(UPSTREAM_STALL_SECS);
        #[derive(Clone, Copy, Debug)]
        enum Case {
            /// 要求を書いた後、何も進まない
            Silent,
            /// 往復の外（HTTP/2 の上流・始める前）
            Outside,
            /// 見出しの前に、クライアントの本文の続き・接続を待つ
            Paused,
            /// 見出しの後の、両方向とも動かない待ち
            PausedAfterHead,
            /// 再送は見出しの前からやり直す
            PausedAfterRetry,
            /// 応答のチャネルが満杯
            ClientSlow,
        }
        for (case, stalls) in [
            (Case::Silent, true),
            (Case::Outside, false),
            (Case::Paused, false),
            (Case::PausedAfterHead, true),
            (Case::PausedAfterRetry, false),
            (Case::ClientSlow, false),
        ] {
            let end = b901_guard(
                move |tx| {
                    Box::pin(async move {
                        let watch = tx.side();
                        if !matches!(case, Case::Outside) {
                            watch.begin();
                        }
                        match case {
                            Case::Silent | Case::Outside | Case::ClientSlow => {}
                            Case::Paused => watch.pause(),
                            Case::PausedAfterHead => {
                                watch.head_done();
                                watch.pause();
                            }
                            Case::PausedAfterRetry => {
                                watch.head_done();
                                watch.begin();
                                watch.pause();
                            }
                        }
                        crate::runtime::time::sleep(Duration::from_millis(600)).await;
                    })
                },
                move |rx| {
                    let slow = matches!(case, Case::ClientSlow);
                    let now = std::time::Instant::now();
                    // 期限の手前では打ち切らない
                    rx.side().check(now + LIMIT / 2, LIMIT, slow);
                    assert_eq!(rx.side().end.get(), None, "{case:?}");
                    rx.side().check(now + LIMIT, LIMIT, slow);
                    Some(rx)
                },
            );
            let expected = if stalls {
                Err(WaitEnd::Stalled)
            } else {
                Ok(())
            };
            assert_eq!(end, expected, "{case:?}");
        }
    }

    /// B-881: 上流の側が、平文の出ないレコード `len` バイト以上と `last` の書くレコードを、読む前に全部書き終える。
    /// 上流は開けたまま。戻り値の最後は書いた量
    #[cfg(unix)]
    fn b881_backend(
        len: usize,
        last: impl FnOnce(&mut rustls::ServerConnection),
    ) -> (TlsBackend, std::os::unix::net::UnixStream, usize) {
        use crate::pool::idle_tls_test_util as util;
        use std::io::Write as _;
        let (client, mut server) = util::handshake_with_empty_records();
        let (ours, mut sock) = util::plain_pair();
        let mut wire = util::records_without_plaintext(&mut server, len);
        last(&mut server);
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        sock.write_all(&wire).expect("the records did not fit");
        let backend = TlsBackend::new(ours, Some(client), Vec::new());
        (backend, sock, wire.len())
    }

    /// B-881: 平文の出ないレコードが途切れずに届いていても、読みが平文を返す前に、同じ実行器の隣のタスクが走る（読み終えた
    /// 量で見る。実時間に頼らない）。後ろの平文は欠けない
    #[cfg(unix)]
    #[test]
    fn b881_read_without_plaintext_lets_the_neighbor_run() {
        use std::io::Write as _;
        /// 実行器へ戻るまでに読んでよい量（`pool::b880_read_without_plaintext_tests` と同じ）
        const LIMIT: usize = crate::tls_writev::FILL_READS * TLS_SCRATCH;
        fn unread(fd: crate::runtime::handle::RawFd) -> usize {
            let mut n: libc::c_int = 0;
            // SAFETY: fd は開いたソケット。FIONREAD は c_int を 1 つ書くだけ
            let rc = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) };
            assert_eq!(rc, 0, "FIONREAD: {}", io::Error::last_os_error());
            n as usize
        }

        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (backend, sock, total) = b881_backend(96 * 1024, |server| {
            server.writer().write_all(b"end").unwrap();
        });
        let (got, taken) = crate::runtime::block_on(async move {
            let fd = backend.inner.as_raw_fd();
            let taken = Rc::new(Cell::new(None));
            let done = Rc::new(Cell::new(false));
            let (neighbor, late) = (taken.clone(), done.clone());
            crate::runtime::spawn(async move {
                // 読み終えた後は、接続がもう閉じているかもしれない
                if !late.get() {
                    neighbor.set(Some(total - unread(fd)));
                }
            });
            // 用意した量は続ける回数の上限（16 回）に届かないので、先に 12 回使っておく
            #[cfg(veil_rt_uring)]
            backend.raw_run.set(12);
            #[cfg(veil_rt_reactor)]
            std::future::poll_fn(|cx| {
                for _ in 0..12 {
                    crate::runtime::executor::coop_proceed(cx);
                }
                std::task::Poll::Ready(())
            })
            .await;
            let (res, mut buf) = backend.read_into(Vec::with_capacity(4096)).await;
            done.set(true);
            buf.truncate(res.unwrap());
            (buf, taken.get())
        });
        drop(sock);
        assert_eq!(got, b"end");
        assert!(
            taken.is_some_and(|n| n <= LIMIT),
            "the neighbor did not run within {LIMIT} bytes (ran after {taken:?} of {total})"
        );
    }

    /// B-881: 平文の出ないレコードの後の close_notify は、上流が TCP を開けたままでも EOF になる（可読では通知されないので、
    /// 待つと止まる。B-691）。1 回の短い読みで届く量と、何回も読む量
    #[cfg(unix)]
    #[test]
    fn b881_close_notify_after_records_without_plaintext_is_eof() {
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        for len in [1024, 96 * 1024] {
            let (backend, sock, _) = b881_backend(len, |server| server.send_close_notify());
            let backend = BackendIo::Tls(Box::new(backend));
            let got = crate::runtime::block_on(async move {
                let read = backend.read_into(Vec::with_capacity(4096));
                let res = crate::runtime::time::timeout(Duration::from_secs(10), read).await;
                res.ok()
                    .map(|(res, _)| (res.unwrap(), backend.eof_was_clean()))
            });
            drop(sock);
            assert_eq!(got, Some((0, true)), "{len} bytes before the close_notify");
        }
        // 打ち切った待ちの op を残したままスレッドを終えない（B-118）
        crate::runtime::shutdown_thread();
    }

    /// B-881: レコードの途中までの短い読みでは、譲らず、空振りの `read(2)` もせずに、可読の待ちへ入る
    #[cfg(veil_rt_uring)]
    #[test]
    fn b881_short_read_waits_for_readable() {
        use crate::pool::idle_tls_test_util as util;
        use std::future::Future as _;
        use std::io::Write as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Wakes(AtomicUsize);
        impl std::task::Wake for Wakes {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (client, mut server, _) = util::handshake(0);
        let (ours, mut sock) = util::plain_pair();
        server.writer().write_all(b"split").unwrap();
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        let rest = wire.split_off(wire.len() - 3);
        sock.write_all(&wire).unwrap();
        let backend = TlsBackend::new(ours, Some(client), Vec::new());

        let (pending, woken, first, got, total) = crate::runtime::block_on(async move {
            let before = RAW_READS.get();
            let wakes = std::sync::Arc::new(Wakes(AtomicUsize::new(0)));
            let mut read = std::pin::pin!(backend.read_into(Vec::with_capacity(4096)));
            let waker = std::task::Waker::from(wakes.clone());
            let pending = read
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&waker))
                .is_pending();
            let first = RAW_READS.get() - before;
            // 自分を起こしていない = 譲っていない（可読の完了はまだ刈り取っていない）
            let woken = wakes.0.load(Ordering::Relaxed);
            sock.write_all(&rest).unwrap();
            let mut got = Vec::new();
            if pending {
                let (res, buf) = read.await;
                got = buf;
                got.truncate(res.unwrap());
            }
            (pending, woken, first, got, RAW_READS.get() - before)
        });
        assert!(pending);
        assert_eq!(got, b"split");
        assert_eq!(
            (woken, first, total),
            (0, 1, 2),
            "(self-wakes, raw reads in the first poll, raw reads in total)"
        );
    }

    /// B-900: 実行器へ戻らずに続ける生の読み書きの回数の上限（io_uring の `RAW_RUN_MAX`・reactor の協調の予算とも 16）
    #[cfg(unix)]
    const B900_RUN: usize = 16;

    /// B-900: 平文が途切れずに届いていて、呼ぶ側がすぐ次を読んでも、[`B900_RUN`] 回の読みのうちに隣のタスクが走る。
    /// 読む前に、読む量と同じだけ同じタスクから書き足すので、ソケットは空にならない（実時間に頼らない）
    #[cfg(unix)]
    #[test]
    fn b900_plaintext_flood_lets_the_neighbor_run() {
        use crate::pool::idle_tls_test_util as util;
        use std::io::Write as _;
        const READS: usize = 64;

        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (client, mut server, _) = util::handshake(0);
        let (ours, mut sock) = util::plain_pair();
        // 1 回の読み（16 KiB）が必ず平文を出すように、小さいレコードにする
        let mut wire = Vec::new();
        while wire.len() < (READS + 2) * TLS_SCRATCH {
            server.writer().write_all(&[0x61; 4096]).unwrap();
            while server.wants_write() {
                server.write_tls(&mut wire).unwrap();
            }
        }
        let backend = TlsBackend::new(ours, Some(client), Vec::new());
        let ran_after = crate::runtime::block_on(async move {
            let reads = Rc::new(Cell::new(0));
            let ran_after = Rc::new(Cell::new(None));
            let (seen, neighbor) = (reads.clone(), ran_after.clone());
            crate::runtime::spawn(async move { neighbor.set(Some(seen.get())) });
            let mut chunks = wire.chunks(TLS_SCRATCH);
            sock.write_all(chunks.next().unwrap()).unwrap();
            let mut buf = Vec::with_capacity(4 * TLS_SCRATCH);
            for _ in 0..READS {
                sock.write_all(chunks.next().unwrap()).unwrap();
                let (res, b) = b900_within_limit("read_into", backend.read_into(buf)).await;
                buf = b;
                let n = res.unwrap();
                assert!(n > 0 && buf[..n].iter().all(|b| *b == 0x61));
                reads.set(reads.get() + 1);
            }
            ran_after.get()
        });
        assert!(
            ran_after.is_some_and(|n| n <= B900_RUN),
            "the neighbor did not run within {B900_RUN} reads (ran after {ran_after:?} of {READS})"
        );
    }

    /// B-900: 上流が遅れずに受け取る間も、書き終える前の [`B900_RUN`] 塊のうちに隣のタスクが走る。全部がソケットの
    /// バッファに収まる量なので、空きを待つことはない。途中で譲っても中身は欠けず、重ならない
    #[cfg(unix)]
    #[test]
    fn b900_long_write_lets_the_neighbor_run() {
        use crate::pool::idle_tls_test_util as util;
        const LAPS: usize = 40;
        /// 1 塊の平文（rustls の送信待ちの上限で決まる）と、レコードの見出し・種別・タグ
        const LAP: usize = 1024;
        const OVERHEAD: usize = 5 + 1 + 16;

        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (mut client, server, _) = util::handshake(0);
        client.set_buffer_limit(Some(LAP));
        let (ours, sock) = util::plain_pair();
        let data = b900_pattern(LAPS * LAP);
        let backend = TlsBackend::new(ours, Some(client), Vec::new());
        let sent = Bytes::from(data.clone());
        let fd = sock.as_raw_fd();
        let arrived = crate::runtime::block_on(async move {
            let arrived = Rc::new(Cell::new(None));
            let neighbor = arrived.clone();
            crate::runtime::spawn(async move { neighbor.set(Some(b900_unread(fd))) });
            b900_within_limit(
                "write_all",
                backend.write_all(sent, &UpstreamWatch::default()),
            )
            .await
            .unwrap();
            arrived.get()
        });
        let limit = B900_RUN * (LAP + OVERHEAD);
        assert!(
            arrived.is_some_and(|n| n <= limit),
            "the neighbor did not run within {limit} bytes (ran after {arrived:?})"
        );
        assert!(b900_receive(server, sock, data.len()) == data);
    }

    /// B-900: 読み続ける上流への大きい書き込み（空きの待ちと譲りが混ざる）は、中身が欠けず、重ならない
    #[cfg(unix)]
    #[test]
    // 理由付き allow: テストの模擬上流（std の同期ソケット・スレッド。データプレーン非経由）
    #[allow(clippy::disallowed_methods)]
    fn b900_large_write_is_intact() {
        use crate::pool::idle_tls_test_util as util;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let data = b900_pattern(8 * 1024 * 1024);
        let len = data.len();
        let peer = std::thread::spawn(move || b900_receive(server, sock, len));
        let backend = TlsBackend::new(ours, Some(client), Vec::new());
        let sent = Bytes::from(data.clone());
        let ran = crate::runtime::block_on(async move {
            let ran = Rc::new(Cell::new(false));
            let neighbor = ran.clone();
            crate::runtime::spawn(async move { neighbor.set(true) });
            // 相手は 10 秒届かなければ落ちて閉じるので、ここは誤りで終わる（全体の時間は区切らない。遅いホストのため）
            backend
                .write_all(sent, &UpstreamWatch::default())
                .await
                .unwrap();
            ran.get()
        });
        // `assert_eq!` は 8 MiB を書き出すので使わない
        assert!(peer.join().unwrap() == data, "the body was changed");
        assert!(ran, "the neighbor did not run before the write finished");
    }

    /// 試験の読み書きを 10 秒で打ち切る（ソケットのバッファが用意した量より小さい OS で、ハングでなく失敗にする）
    #[cfg(unix)]
    async fn b900_within_limit<T>(what: &str, io: impl std::future::Future<Output = T>) -> T {
        match crate::runtime::time::timeout(Duration::from_secs(10), io).await {
            Ok(done) => done,
            Err(_) => panic!("{what} did not finish within 10 s (socket buffer too small?)"),
        }
    }

    /// 位置で決まる中身（欠け・重なり・入れ替わりが比べて分かる）
    #[cfg(unix)]
    fn b900_pattern(len: usize) -> Vec<u8> {
        (0..len as u32 / 4).flat_map(u32::to_le_bytes).collect()
    }

    /// 上流の側で `len` バイトの平文を受け取る（ブロッキング。10 秒届かなければ落ちる）
    #[cfg(unix)]
    fn b900_receive(
        mut server: rustls::ServerConnection,
        mut sock: std::os::unix::net::UnixStream,
        len: usize,
    ) -> Vec<u8> {
        use std::io::Read as _;
        let mut got = Vec::with_capacity(len);
        while got.len() < len {
            assert!(server.read_tls(&mut sock).unwrap() > 0, "early EOF");
            server.process_new_packets().unwrap();
            // 平文が尽きると `WouldBlock`。取り出した分は `got` に残る
            let _ = server.reader().read_to_end(&mut got);
        }
        got
    }

    /// ソケットに届いていて、まだ読まれていない量
    #[cfg(unix)]
    fn b900_unread(fd: crate::runtime::handle::RawFd) -> usize {
        let mut n: libc::c_int = 0;
        // SAFETY: fd は開いたソケット。FIONREAD は c_int を 1 つ書くだけ
        let rc = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) };
        assert_eq!(rc, 0, "FIONREAD: {}", io::Error::last_os_error());
        n as usize
    }

    /// B-900: 最大の大きさのレコード（1 回の読みに収まらない）が 1 つずつ届く流れでは、レコードの途中の満杯の読みで
    /// 譲らない（タスクが自分を起こさない）
    #[cfg(veil_rt_uring)]
    #[test]
    fn b900_full_size_records_one_by_one_do_not_yield() {
        use crate::pool::idle_tls_test_util as util;
        use std::future::Future as _;
        use std::io::Write as _;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        /// poll の間に起こされた回数を数え、実行器の Waker へ渡す
        struct SelfWakes {
            inner: std::task::Waker,
            polling: Arc<AtomicBool>,
            count: Arc<AtomicUsize>,
        }
        impl std::task::Wake for SelfWakes {
            fn wake(self: Arc<Self>) {
                if self.polling.load(Ordering::Relaxed) {
                    self.count.fetch_add(1, Ordering::Relaxed);
                }
                self.inner.wake_by_ref();
            }
        }

        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (client, mut server, _) = util::handshake(0);
        let (ours, mut sock) = util::plain_pair();
        let backend = TlsBackend::new(ours, Some(client), Vec::new());
        let self_wakes = crate::runtime::block_on(async move {
            let polling = Arc::new(AtomicBool::new(false));
            let count = Arc::new(AtomicUsize::new(0));
            for _ in 0..20 {
                server.writer().write_all(&[0x61; TLS_SCRATCH]).unwrap();
                let mut record = Vec::new();
                while server.wants_write() {
                    server.write_tls(&mut record).unwrap();
                }
                assert!(record.len() > TLS_SCRATCH);
                let mut record = Some(record);
                let mut read = std::pin::pin!(backend.read_into(Vec::with_capacity(32 * 1024)));
                let step = std::future::poll_fn(|cx| {
                    let waker = std::task::Waker::from(Arc::new(SelfWakes {
                        inner: cx.waker().clone(),
                        polling: polling.clone(),
                        count: count.clone(),
                    }));
                    polling.store(true, Ordering::Relaxed);
                    let r = read
                        .as_mut()
                        .poll(&mut std::task::Context::from_waker(&waker));
                    polling.store(false, Ordering::Relaxed);
                    // 前のレコードを読み切って可読を待ってから、次を書く
                    if let Some(record) = record.take() {
                        assert!(r.is_pending());
                        sock.write_all(&record).unwrap();
                    }
                    r
                });
                let (res, _) = b900_within_limit("read_into", step).await;
                assert_eq!(res.unwrap(), TLS_SCRATCH);
            }
            count.load(Ordering::Relaxed)
        });
        assert_eq!(self_wakes, 0, "self-wakes in 20 records");
    }

    /// B-900: 平文の出ない短い読みの後の可読の待ちは、上流が閉じる（FIN・未読を残して閉じる RST）と起きて、EOF・誤りを返す
    #[cfg(unix)]
    #[test]
    fn b900_close_after_a_short_read_without_plaintext_is_reported() {
        use std::future::Future as _;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        for reset in [false, true] {
            let (backend, sock, _) = b881_backend(1024, |_| {});
            let got = crate::runtime::block_on(async move {
                if reset {
                    // 相手が読まずに閉じるもの
                    let watch = UpstreamWatch::default();
                    let write = backend.write_all(Bytes::from_static(b"unread"), &watch);
                    b900_within_limit("write_all", write).await.unwrap();
                }
                let mut sock = Some(sock);
                let mut read = std::pin::pin!(backend.read_into(Vec::with_capacity(4096)));
                let read = std::future::poll_fn(|cx| {
                    let r = read.as_mut().poll(cx);
                    if sock.is_some() {
                        assert!(r.is_pending());
                        sock = None;
                    }
                    r.map(|(res, _)| res.map_err(|e| e.kind()))
                });
                let res = crate::runtime::time::timeout(Duration::from_secs(10), read).await;
                (res.ok(), backend.close_notify.get())
            });
            // 未読を残して閉じた AF_UNIX の相手を誤りで知らせるのは Linux。ほかの OS は EOF でもよい
            let eof = got == (Some(Ok(0)), false);
            let error = matches!(got, (Some(Err(_)), false));
            assert!(
                if reset {
                    error || (eof && cfg!(not(target_os = "linux")))
                } else {
                    eof
                },
                "reset: {reset}, got {got:?}"
            );
        }
        // 打ち切った待ちの op を残したままスレッドを終えない（B-118）
        crate::runtime::shutdown_thread();
    }

    #[test]
    fn push_chunk_size_line_hex() {
        let mut b = Vec::new();
        crate::http_utils::push_chunk_size_line(&mut b, 0);
        assert_eq!(b, b"0\r\n");
        let mut b = Vec::new();
        crate::http_utils::push_chunk_size_line(&mut b, 255);
        assert_eq!(b, b"ff\r\n");
        let mut b = Vec::new();
        crate::http_utils::push_chunk_size_line(&mut b, 7000);
        assert_eq!(b, format!("{:x}\r\n", 7000).into_bytes());
    }

    // B-11: 1xx 中間応答の読み捨て（ストリーミング経路）
    #[test]
    fn drain_interim_and_find_header_end_skips_100() {
        let mut buf =
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        let pos = drain_interim_and_find_header_end(&mut buf).expect("final head");
        assert_eq!(parse_status_code(&buf[..pos]), Some(200));
    }

    #[test]
    fn drain_interim_and_find_header_end_waits_for_final() {
        // 中間応答のみ到着 → None（呼び出し側が次の read を待つ）。
        let mut buf = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
        assert!(drain_interim_and_find_header_end(&mut buf).is_none());
        assert!(buf.is_empty());
    }

    #[test]
    fn find_header_end_works() {
        assert_eq!(find_header_end(b"HTTP/1.1 200 OK\r\n\r\nbody"), Some(15));
        assert_eq!(find_header_end(b"no terminator"), None);
        assert_eq!(
            find_header_end(b"A: b\r\nC: d\r\n\r\n"),
            Some(b"A: b\r\nC: d".len())
        );
    }

    #[test]
    fn parse_status_code_works() {
        assert_eq!(parse_status_code(b"HTTP/1.1 200 OK"), Some(200));
        assert_eq!(parse_status_code(b"HTTP/1.1 404 Not Found"), Some(404));
        assert_eq!(parse_status_code(b"HTTP/1.0 500"), Some(500));
        assert_eq!(parse_status_code(b"garbage"), None);
    }

    #[test]
    fn parse_response_headers_chunked() {
        let h = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close";
        let parsed = parse_response_headers(h);
        assert!(parsed.is_chunked);
        assert!(matches!(parsed.framing, Framing::Chunked));
        // transfer-encoding / connection は転送されない。
        assert!(parsed
            .headers
            .iter()
            .all(|(n, _)| !n.eq_ignore_ascii_case(b"transfer-encoding")
                && !n.eq_ignore_ascii_case(b"connection")));
        assert_eq!(parsed.content_type.as_deref(), Some(&b"text/plain"[..]));
    }

    #[test]
    fn parse_response_headers_length() {
        let h =
            b"HTTP/1.1 200 OK\r\nContent-Length: 1234\r\nContent-Type: application/octet-stream";
        let parsed = parse_response_headers(h);
        assert!(!parsed.is_chunked);
        assert_eq!(parsed.content_length, Some(1234));
        assert!(matches!(parsed.framing, Framing::Length(1234)));
        // content-length は転送ヘッダに残る。
        assert!(parsed
            .headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(b"content-length")));
    }

    #[test]
    fn parse_response_headers_eof() {
        let h = b"HTTP/1.1 200 OK\r\nServer: x";
        let parsed = parse_response_headers(h);
        assert!(matches!(parsed.framing, Framing::Eof));
        assert_eq!(parsed.content_length, None);
    }

    // B-246: Transfer-Encoding が Content-Length に優先し、食い違う区切りは誤り
    #[test]
    fn parse_response_headers_framing_conflicts() {
        let p = parse_response_headers(
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Length: 4\r\n",
        );
        assert!(p.framing_invalid);
        let p = parse_response_headers(
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Length: 3\r\n",
        );
        assert!(!p.framing_invalid);
        assert!(matches!(p.framing, Framing::Length(3)));
        let p = parse_response_headers(b"HTTP/1.1 200 OK\r\nContent-Length: +3\r\n");
        assert!(p.framing_invalid);
        let p = parse_response_headers(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 3\r\n",
        );
        assert!(p.framing_invalid);
        // 最後が chunked でない Transfer-Encoding は接続の終わりで区切る
        let p = parse_response_headers(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, gzip\r\n");
        assert!(!p.framing_invalid);
        assert!(matches!(p.framing, Framing::Eof));
    }

    // F-161: 同一 ConnWaker から複数回 notify() してもキュー長が 1（コアレッシング）。
    /// 見出しを探す読み取り: 空の見出しのバッファには読み取りバッファをそのまま移し（写さない）、続きは足す
    #[test]
    fn take_into_head_moves_first_read_without_copy() {
        let mut read_buf: Vec<u8> = Vec::with_capacity(64);
        read_buf.extend_from_slice(b"HTTP/1.1 200");
        let ptr = read_buf.as_ptr();
        let mut head: Vec<u8> = Vec::new();
        take_into_head(&mut head, &mut read_buf, 8);
        assert_eq!(
            head.as_ptr(),
            ptr,
            "the first read must be moved, not copied"
        );
        assert_eq!(head, b"HTTP/1.1");
        assert_eq!(read_buf.capacity(), 0);
        ensure_read_capacity(&mut read_buf, 32);
        assert!(read_buf.capacity() >= 32);
        read_buf.extend_from_slice(b" 200 OK");
        take_into_head(&mut head, &mut read_buf, 7);
        assert_eq!(head, b"HTTP/1.1 200 OK");
        assert!(read_buf.capacity() >= 32, "a later read keeps its buffer");
    }

    /// 本文の断片: 容量の半分以上を読めたらバッファごと渡し（写さない）、少なければ写してバッファを使い回す
    #[test]
    fn read_chunks_hand_over_large_reads_and_copy_small_ones() {
        let mut buf: Vec<u8> = Vec::with_capacity(16);
        buf.extend_from_slice(&[7u8; 10]);
        let ptr = buf.as_ptr();
        let chunk = take_read_chunk(&mut buf, 10, 9);
        assert_eq!(chunk.as_ptr(), ptr);
        assert_eq!(
            chunk.len(),
            9,
            "bytes past the declared length are not forwarded"
        );
        assert_eq!(buf.capacity(), 0);

        let mut buf: Vec<u8> = Vec::with_capacity(16);
        buf.extend_from_slice(&[7u8; 3]);
        let ptr = buf.as_ptr();
        let chunk = take_read_chunk(&mut buf, 3, 3);
        assert_ne!(chunk.as_ptr(), ptr);
        assert_eq!(chunk.as_ref(), &[7u8; 3]);
        assert_eq!(
            buf.capacity(),
            16,
            "a small read keeps the buffer for the next read"
        );

        let mut head: Vec<u8> = Vec::with_capacity(16);
        head.extend_from_slice(b"HDR\r\n\r\nbodybody1");
        let ptr = head.as_ptr();
        let tail = split_read_tail(&mut head, 7);
        assert_eq!(tail.as_ref(), b"bodybody1");
        assert_eq!(tail.as_ptr(), ptr.wrapping_add(7));
        let mut head: Vec<u8> = Vec::with_capacity(64);
        head.extend_from_slice(b"HDR\r\n\r\nab");
        let tail = split_read_tail(&mut head, 7);
        assert_eq!(tail.as_ref(), b"ab");
        assert_eq!(head.capacity(), 64);
    }

    /// `stream_response` はゼロで埋めない読み取りバッファで、1xx を読み飛ばし、宣言長ちょうどの本文を転送して
    /// 接続を再利用可能と判定する。本文が分かれて届いても（残りの長さで読む経路）同じで、宣言長を超えて届いた
    /// バイトは転送せずに接続を閉じる
    #[cfg(unix)]
    #[test]
    // 理由付き allow: テストの模擬上流（std の同期ソケット・スレッド・sleep。データプレーン非経由）
    #[allow(clippy::disallowed_methods)]
    fn stream_response_forwards_body_from_uninitialized_buffers() {
        use std::io::Write as _;
        use std::os::unix::io::FromRawFd as _;
        if !runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let body: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        // (宣言長, 1 回目に書く長さ（見出しの後ろの本文）, 書く本文の全長, 期待する再利用可否)
        for (declared, first, written, reusable) in [
            (70_000usize, 70_000usize, 70_000usize, true),
            (70_000, 10, 70_000, true),
            (5, 0, 8, false),
        ] {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: fds は 2 要素の有効な配列。
            let rc =
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
            assert_eq!(rc, 0);
            // SAFETY: socketpair が返した有効な fd。
            unsafe {
                let fl = libc::fcntl(fds[0], libc::F_GETFL);
                libc::fcntl(fds[0], libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
            // SAFETY: socketpair が返した所有 fd をそれぞれ一度だけ所有権移動する。
            let mut peer = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fds[1]) };
            let backend = BackendIo::Plain(unsafe { TcpStream::from_raw_fd(fds[0]) });
            let head = format!(
                "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: {declared}\r\n\r\n"
            );
            let payload = body[..written].to_vec();
            let writer = std::thread::spawn(move || {
                let mut first_part = head.into_bytes();
                first_part.extend_from_slice(&payload[..first]);
                peer.write_all(&first_part).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                peer.write_all(&payload[first..]).unwrap();
                // 読み終えるまで閉じない（宣言長の区切りで終わることを見る）
                std::thread::sleep(Duration::from_millis(300));
                peer
            });
            let (tx, rx) = resp_channel(64);
            let wake_queue: WakeQueue = Rc::new(RefCell::new(VecDeque::new()));
            let cid: ConnKey = Rc::new(quiche::ConnectionId::from_ref(&[9]).into_owned());
            let waker = ConnWaker::new(cid, wake_queue, H3Notify::new());
            let end = crate::runtime::block_on(async move {
                let before_head = Cell::new(true);
                let status = Cell::new(0u16);
                stream_response(
                    &backend,
                    &CompressionConfig::default(),
                    crate::config::ClientAccept::NONE,
                    &UpstreamWatch::default(),
                    false,
                    &tx,
                    &waker,
                    &before_head,
                    &status,
                    &RefCell::new(None),
                    &Cell::new(false),
                )
                .await
            });
            drop(writer.join().unwrap());
            let mut got = Vec::new();
            let mut head_status = None;
            while let TryRecv::Item(msg) = rx.try_recv() {
                match msg {
                    RespMsg::Head { status, .. } => head_status = Some(status),
                    RespMsg::Body(b) => got.extend_from_slice(&b),
                    _ => panic!("unexpected message"),
                }
            }
            assert_eq!(head_status, Some(200));
            assert_eq!(got.as_slice(), &body[..declared]);
            let want = if reusable {
                RespEnd::Reusable
            } else {
                RespEnd::Close
            };
            assert_eq!(end, Ok(want), "declared={declared} first={first}");
        }
    }

    #[test]
    fn conn_waker_notify_coalesces_until_drained() {
        let wake_queue: WakeQueue = Rc::new(RefCell::new(VecDeque::new()));
        let notify = H3Notify::new();
        let cid: ConnKey = Rc::new(quiche::ConnectionId::from_ref(&[1, 2, 3]).into_owned());
        let waker = ConnWaker::new(cid, wake_queue.clone(), notify);

        // 3 回 notify() してもキューには 1 エントリしか積まれない。
        waker.notify();
        waker.notify();
        waker.notify();
        assert_eq!(wake_queue.borrow().len(), 1);

        // drain（pop → flag=false）を模してから再度 notify() すると再びキューへ積まれる。
        let (_, queued) = wake_queue.borrow_mut().pop_front().expect("1 entry");
        queued.drained();
        assert!(wake_queue.borrow().is_empty());

        waker.notify();
        assert_eq!(wake_queue.borrow().len(), 1);
    }

    /// B-616: 上流へ要求を書かずに終えた接続（本文の最初の断片の前で要求が切れた）は、生きていて何も届いていないとき
    /// だけプールへ戻す。待つ間に上流が閉じた接続・上流が何か送ってきた平文の接続は捨てる。返したばかりの接続は取り出す
    /// ときの確認（アイドル 1ms 以上だけ）を省かれるので、以前は閉じた接続を次の要求がそのまま使った
    #[cfg(unix)]
    #[test]
    fn b616_unused_upstream_connection_is_pooled_only_when_alive() {
        use std::io::Write as _;
        use std::os::unix::io::FromRawFd as _;
        let pair = || {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: fds は 2 要素の有効な配列。
            let rc =
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
            assert_eq!(rc, 0);
            // SAFETY: socketpair が返した所有 fd をそれぞれ一度だけ所有権移動する。
            let peer = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fds[1]) };
            let io = BackendIo::Plain(unsafe { TcpStream::from_raw_fd(fds[0]) });
            (io, peer)
        };
        let key = "b616-unused";
        // (名前, 上流の側の状態の作り方, プールへ戻すか)
        type Peer = std::os::unix::net::UnixStream;
        let cases: [(&str, fn(Peer) -> Option<Peer>, bool); 3] = [
            ("idle", Some, true),
            (
                "closed by the upstream",
                |p| {
                    drop(p);
                    None
                },
                false,
            ),
            (
                "unread bytes from the upstream",
                |mut p| {
                    p.write_all(b"HTTP/1.1 408 Request Timeout\r\n\r\n")
                        .unwrap();
                    Some(p)
                },
                false,
            ),
        ];
        for (name, peer_state, pooled) in cases {
            let (io, peer) = pair();
            let _peer = peer_state(peer);
            h3_pool_put_unused(key, io, 8, 60);
            let got = h3_pool_get(key);
            assert_eq!(got.is_some(), pooled, "{name}");
        }
        assert!(h3_pool_get(key).is_none());
    }

    /// B-661: 接続を 1 本、アイドル 5ms（生存確認の閾値の 1ms を過ぎた）でプールに置いてから取り出す
    #[cfg(unix)]
    fn b661_get_after_idle(key: &str, io: BackendIo) -> Option<BackendIo> {
        H3_BACKEND_POOL.with(|p| {
            p.borrow_mut()
                .entry(key.to_string())
                .or_default()
                .push_back(H3PooledBackend {
                    io,
                    returned_at: std::time::Instant::now() - Duration::from_millis(5),
                    idle_timeout_secs: 60,
                })
        });
        h3_pool_get(key)
    }

    /// B-661: プールから取り出した・プールへ返した接続を、`h3_pool_get`（アイドル 5ms の後）か `h3_pool_put_unused` の後の
    /// `h3_pool_get` で得る
    #[cfg(unix)]
    fn b661_through_pool(path: &str, key: &str, io: BackendIo) -> Option<BackendIo> {
        if path == "get" {
            b661_get_after_idle(key, io)
        } else {
            h3_pool_put_unused(key, io, 8, 60);
            h3_pool_get(key)
        }
    }

    /// B-661: 使い続けた接続で要求を 1 つ往復させる
    #[cfg(unix)]
    fn b661_round_trip(
        io: BackendIo,
        upstream: crate::pool::idle_tls_test_util::Upstream,
        ctx: &str,
    ) {
        use crate::pool::idle_tls_test_util as util;
        if !runtime_available() {
            eprintln!(
                "skip the round trip: async runtime unavailable (io_uring denied in this sandbox)"
            );
            return;
        }
        let server = upstream.answer_one();
        let got = crate::runtime::block_on(async move {
            crate::runtime::time::timeout(Duration::from_secs(10), async move {
                io.write_all(Bytes::from_static(util::REQUEST), &UpstreamWatch::default())
                    .await
                    .expect("write the request");
                let mut got = Vec::new();
                let mut buf: Vec<u8> = Vec::with_capacity(4096);
                while !got.ends_with(b"\r\n\r\nok") {
                    let (r, b) = io.read_into(buf).await;
                    buf = b;
                    let n = r.expect("read the response");
                    assert!(n > 0, "EOF after {:?}", String::from_utf8_lossy(&got));
                    got.extend_from_slice(&buf[..n]);
                }
                got
            })
            .await
            .expect("the response did not arrive")
        });
        assert_eq!(got, util::RESPONSE, "{ctx}");
        assert_eq!(server.join().unwrap(), util::REQUEST, "{ctx}");
    }

    /// B-661: HTTP/3 の上流のプールは、アイドルの TLS の接続に届いていたレコードを調べ、握手のレコード（NewSessionTicket・
    /// KeyUpdate）だけがレコードの境目まで届いていれば使い続け、close_notify・頼まれていない応答（408）・途中までのレコード・
    /// 上限を超えて届く接続は取り出さない・返さない（`h3_pool_get`・`h3_pool_put_unused`）。以前は未読のデータのある TLS の
    /// 接続を全部使い続け、close_notify の後の接続で 502、408 を書いた接続で応答の取り違えになった。使い続けた接続は次の
    /// 要求に使える
    #[cfg(unix)]
    #[test]
    fn b661_h3_pool_inspects_unread_tls_records() {
        use crate::pool::idle_tls_test_util as util;
        let key = "b661-h3";
        // 判定の違う場合を全部集めてから落とす（どの場合が違うかを 1 回で見る）
        let mut wrong = Vec::new();
        for sent in util::ALL {
            for path in ["get", "put_unused"] {
                let ctx = format!("{sent:?} via {path}");
                let p = util::prepare(sent);
                let io = BackendIo::Tls(Box::new(TlsBackend::new(
                    p.ours,
                    Some(p.client),
                    Vec::new(),
                )));
                let got = b661_through_pool(path, key, io);
                assert!(h3_pool_get(key).is_none(), "{ctx}");
                if got.is_some() != sent.reusable() {
                    wrong.push(format!("{ctx}: taken={}", got.is_some()));
                    continue;
                }
                if let Some(io) = got {
                    b661_round_trip(io, p.upstream.expect("upstream kept open"), &ctx);
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "the HTTP/3 upstream pool decided wrongly: {wrong:?}"
        );
    }

    /// B-661: 応答を読む間に close_notify を受けた上流の TLS の接続（上流が応答の最後のレコードのすぐ後ろに 1 回の書き込みで
    /// 送り、TCP は開けたまま）は `is_clean` が偽（プールへ返さない）。受けていない接続は真
    #[cfg(unix)]
    #[test]
    fn b661_h3_backend_is_not_clean_after_close_notify() {
        use crate::pool::idle_tls_test_util as util;
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let mut wrong = Vec::new();
        for close_notify in [false, true] {
            let p = util::prepare(util::Sent::Nothing);
            let mut upstream = p.upstream.expect("upstream kept open");
            upstream.respond(close_notify);
            let io = BackendIo::Tls(Box::new(TlsBackend::new(
                p.ours,
                Some(p.client),
                Vec::new(),
            )));
            let io = crate::runtime::block_on(async move {
                crate::runtime::time::timeout(Duration::from_secs(10), async move {
                    let mut got = Vec::new();
                    while !got.ends_with(b"\r\n\r\nok") {
                        let (r, b) = io.read_into(Vec::with_capacity(4096)).await;
                        let n = r.expect("read the response");
                        assert!(n > 0, "EOF after {:?}", String::from_utf8_lossy(&got));
                        got.extend_from_slice(&b[..n]);
                    }
                    assert_eq!(got, util::RESPONSE);
                    io
                })
                .await
                .expect("the response did not arrive")
            });
            if io.is_clean() == close_notify {
                wrong.push(format!(
                    "close_notify {close_notify}: clean={}",
                    io.is_clean()
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "BackendIo::is_clean decided wrongly: {wrong:?}"
        );
    }

    /// B-661: kTLS へ移った上流の接続（rustls のセッションが無い）に見えている未読のバイトは、上流が書いた古い応答
    /// （カーネルは平文だけを返し、制御のレコードは `MSG_PEEK` が `EIO` で返す）: 取り出さない・返さない。アイドルの
    /// 接続は取り出す・返す
    #[cfg(unix)]
    #[test]
    fn b661_h3_pool_drops_ktls_connection_with_unread_bytes() {
        use crate::pool::idle_tls_test_util as util;
        use std::io::Write as _;
        let key = "b661-h3-ktls";
        let mut wrong = Vec::new();
        for write in [false, true] {
            for path in ["get", "put_unused"] {
                let (ours, mut peer) = util::plain_pair();
                if write {
                    peer.write_all(util::UNSOLICITED).unwrap();
                }
                let io = BackendIo::Tls(Box::new(TlsBackend::new(ours, None, Vec::new())));
                let got = b661_through_pool(path, key, io);
                assert!(h3_pool_get(key).is_none());
                if got.is_some() == write {
                    wrong.push(format!(
                        "unread bytes {write} via {path}: taken={}",
                        got.is_some()
                    ));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "the HTTP/3 upstream pool decided wrongly: {wrong:?}"
        );
    }
}

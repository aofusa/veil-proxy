//! # HTTP/2 ストリーム管理 (RFC 7540 Section 5)
//!
//! HTTP/2 ストリームの状態管理とフロー制御を実装します。

use crate::http2::error::{Http2Error, Http2ErrorCode};
use crate::http2::hpack::HeaderField;
use bytes::BytesMut;
use std::collections::HashMap;

/// ストリーム状態 (RFC 7540 Section 5.1)
///
/// ```text
///                          +--------+
///                  send PP |        | recv PP
///                 ,--------|  idle  |--------.
///                /         |        |         \
///               v          +--------+          v
///        +----------+          |           +----------+
///        |          |          | send H /  |          |
/// ,------| reserved |          | recv H    | reserved |------.
/// |      | (local)  |          |           | (remote) |      |
/// |      +----------+          v           +----------+      |
/// |          |             +--------+             |          |
/// |          |     recv ES |        | send ES     |          |
/// |   send H |     ,-------|  open  |-------.     | recv H   |
/// |          |    /        |        |        \    |          |
/// |          v   v         +--------+         v   v          |
/// |      +----------+          |           +----------+      |
/// |      |   half   |          |           |   half   |      |
/// |      |  closed  |          | send R /  |  closed  |      |
/// |      | (remote) |          | recv R    | (local)  |      |
/// |      +----------+          |           +----------+      |
/// |           |                |                 |           |
/// |           | send ES /      |       recv ES / |           |
/// |           | send R /       v        send R / |           |
/// |           | recv R     +--------+   recv R   |           |
/// | send R /  `----------->|        |<-----------'  send R / |
/// | recv R                 | closed |               recv R   |
/// `----------------------->|        |<-----------------------'
///                          +--------+
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    /// 初期状態
    Idle,
    /// ローカルで予約済み (PUSH_PROMISE 送信後)
    ReservedLocal,
    /// リモートで予約済み (PUSH_PROMISE 受信後)
    ReservedRemote,
    /// オープン (双方向でデータ送受信可能)
    Open,
    /// ローカル側がクローズ (送信終了)
    HalfClosedLocal,
    /// リモート側がクローズ (受信終了)
    HalfClosedRemote,
    /// 完全にクローズ
    Closed,
}

impl std::fmt::Display for StreamState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Idle => "idle",
            Self::ReservedLocal => "reserved (local)",
            Self::ReservedRemote => "reserved (remote)",
            Self::Open => "open",
            Self::HalfClosedLocal => "half-closed (local)",
            Self::HalfClosedRemote => "half-closed (remote)",
            Self::Closed => "closed",
        };
        write!(f, "{}", s)
    }
}

/// HTTP/2 ストリーム
#[derive(Debug)]
pub struct Stream {
    /// ストリーム ID
    pub id: u32,
    /// 現在の状態
    pub state: StreamState,
    /// 送信ウィンドウサイズ
    pub send_window: i32,
    /// 受信ウィンドウサイズ
    pub recv_window: i32,
    /// リクエストヘッダー
    pub request_headers: Vec<HeaderField>,
    /// リクエストトレイラー（END_STREAM 付きの 2 番目の HEADERS。gRPC 等が使う。
    /// 通常のリクエストでは空のまま = 追加コストなし、F-133）。
    /// wasm feature 無効時は誰も読まないためフィールド自体を無くす（dead_code 回避）。
    #[cfg(feature = "wasm")]
    pub request_trailers: Vec<HeaderField>,
    /// リクエストボディ (累積、bytes::BytesMut によるゼロコピー蓄積)
    pub request_body: BytesMut,
    /// レスポンスヘッダー
    pub response_headers: Vec<HeaderField>,
    /// レスポンスボディ (累積、bytes::BytesMut によるゼロコピー蓄積)
    pub response_body: BytesMut,
    /// 依存ストリーム ID
    pub dependency: u32,
    /// 重み (1-256)
    pub weight: u8,
    /// 排他フラグ
    pub exclusive: bool,
    /// ヘッダーブロックフラグメント (CONTINUATION 用)
    pending_headers: Vec<u8>,
    /// HEADERS/CONTINUATION 受信中かどうか
    receiving_headers: bool,
    /// コンテンツ長 (Content-Length ヘッダーがあれば)
    pub content_length: Option<u64>,
    /// 受信済みボディサイズ
    pub received_body_size: u64,
    /// 最終アクティビティ時刻 (Slow Loris 対策)
    pub last_activity: std::time::Instant,
    /// 要求の受信が止まったら打ち切るまでの秒数（ルートの `client_body_timeout_secs`。0 = 接続の
    /// `stream_idle_timeout_secs`。B-274）
    pub recv_timeout_secs: u64,
    /// 拡張 CONNECT のトンネル（WebSocket over HTTP/2。F-288）。受信の打ち切り（B-274・B-276）の対象にしない
    /// （トンネルのアイドルは中継のタスクが `websocket_idle_timeout_secs` で切る）
    pub tunnel: bool,
    /// gRPC モード（content-type: application/grpc 検出時に true）
    #[cfg(feature = "grpc")]
    pub grpc_mode: bool,
    /// gRPC ストリーム状態（gRPC モード時のみ使用）
    #[cfg(feature = "grpc")]
    pub grpc_stream_state: Option<crate::grpc::stream::GrpcStreamState>,
}

impl Stream {
    /// 新しいストリームを作成
    pub fn new(id: u32, send_window_size: i32, recv_window_size: i32) -> Self {
        Self {
            id,
            state: StreamState::Idle,
            send_window: send_window_size,
            recv_window: recv_window_size,
            request_headers: Vec::new(),
            #[cfg(feature = "wasm")]
            request_trailers: Vec::new(),
            request_body: BytesMut::new(),
            response_headers: Vec::new(),
            response_body: BytesMut::new(),
            dependency: 0,
            weight: 16,
            exclusive: false,
            pending_headers: Vec::new(),
            receiving_headers: false,
            content_length: None,
            received_body_size: 0,
            // 実行器が起床ごとに読んだ時刻（ストリームごとに時刻を読まない。アイドルの判定は秒単位。F-323）
            last_activity: crate::runtime::time::coarse_now(),
            recv_timeout_secs: 0,
            tunnel: false,
            #[cfg(feature = "grpc")]
            grpc_mode: false,
            #[cfg(feature = "grpc")]
            grpc_stream_state: None,
        }
    }

    /// HEADERS 受信
    pub fn recv_headers(&mut self, end_stream: bool) -> Result<(), Http2Error> {
        match self.state {
            StreamState::Idle => {
                self.state = if end_stream {
                    StreamState::HalfClosedRemote
                } else {
                    StreamState::Open
                };
                Ok(())
            }
            StreamState::ReservedRemote => {
                self.state = if end_stream {
                    StreamState::Closed
                } else {
                    StreamState::HalfClosedLocal
                };
                Ok(())
            }
            StreamState::Open => {
                // Allow receiving HEADERS on Open stream for:
                // 1. Trailers (second HEADERS with END_STREAM)
                // 2. Re-entry during CONTINUATION (when recv_headers was already called)
                if end_stream {
                    self.state = StreamState::HalfClosedRemote;
                }
                // If not end_stream, stay in Open (re-entry case)
                Ok(())
            }
            StreamState::HalfClosedLocal => {
                // Allow trailers when we've already sent our response but still receiving
                if end_stream {
                    self.state = StreamState::Closed;
                }
                Ok(())
            }
            _ => Err(Http2Error::stream_error(
                self.id,
                Http2ErrorCode::StreamClosed,
                format!("Cannot receive HEADERS in state {}", self.state),
            )),
        }
    }

    /// HEADERS 送信
    pub fn send_headers(&mut self, end_stream: bool) -> Result<(), Http2Error> {
        match self.state {
            StreamState::Idle => {
                self.state = if end_stream {
                    StreamState::HalfClosedLocal
                } else {
                    StreamState::Open
                };
                Ok(())
            }
            StreamState::ReservedLocal => {
                self.state = if end_stream {
                    StreamState::Closed
                } else {
                    StreamState::HalfClosedRemote
                };
                Ok(())
            }
            StreamState::Open | StreamState::HalfClosedRemote => {
                // TRAILERS の場合
                if end_stream {
                    self.state = match self.state {
                        StreamState::Open => StreamState::HalfClosedLocal,
                        StreamState::HalfClosedRemote => StreamState::Closed,
                        _ => self.state,
                    };
                }
                Ok(())
            }
            _ => Err(Http2Error::stream_error(
                self.id,
                Http2ErrorCode::StreamClosed,
                format!("Cannot send HEADERS in state {}", self.state),
            )),
        }
    }

    /// DATA 受信（`request_body` へ蓄積する従来経路）
    pub fn recv_data(&mut self, data: &[u8], end_stream: bool) -> Result<(), Http2Error> {
        // フロー制御・受信量カウント・content-length 検証・状態遷移はアカウンティングに集約。
        // バッファリングのみ本関数で行う（ストリーミング経路は accounting だけを使う）。
        // どのルートでも許されない大きさは、溜める前にストリームを断る（F-236 の再走査の F3）
        if self.request_body.len() + data.len() > crate::l7::max_buffered_request_body() {
            return Err(Http2Error::stream_error(
                self.id,
                Http2ErrorCode::EnhanceYourCalm,
                "request body exceeds the buffered body limit",
            ));
        }
        self.recv_data_accounting(data.len(), end_stream)?;
        self.request_body.extend_from_slice(data);
        Ok(())
    }

    /// DATA 受信のアカウンティングのみ（バッファリングしない、F-32 リクエスト方向ストリーミング用）
    ///
    /// ストリームレベルのフロー制御ウィンドウ消費・受信ボディサイズ加算・
    /// content-length 検証（RFC 7540 §8.1.2.6）・状態遷移を行うが、`request_body` への
    /// コピー（`extend_from_slice`）は行わない。これによりストリーミング経路では受信した
    /// DATA フレームの所有バッファをそのままゼロコピーで下流（バックエンド）へ転送できる。
    pub fn recv_data_accounting(
        &mut self,
        data_len: usize,
        end_stream: bool,
    ) -> Result<(), Http2Error> {
        match self.state {
            StreamState::Open | StreamState::HalfClosedLocal => {
                // フロー制御チェック
                let dl = data_len as i32;
                if dl > self.recv_window {
                    return Err(Http2Error::stream_error(
                        self.id,
                        Http2ErrorCode::FlowControlError,
                        "Received data exceeds flow control window",
                    ));
                }

                self.recv_window -= dl;
                self.received_body_size += data_len as u64;

                // RFC 9113 §8.1.1: Content-Length と DATA の合計の照らし合わせ。宣言より長くなったら END_STREAM を
                // 待たずに断る（上流へ宣言より多く送らない。B-556）
                if end_stream
                    || self
                        .content_length
                        .is_some_and(|n| self.received_body_size > n)
                {
                    self.check_content_length()?;
                }

                if end_stream {
                    self.state = match self.state {
                        StreamState::Open => StreamState::HalfClosedRemote,
                        StreamState::HalfClosedLocal => StreamState::Closed,
                        _ => self.state,
                    };
                }
                Ok(())
            }
            _ => Err(Http2Error::stream_error(
                self.id,
                Http2ErrorCode::StreamClosed,
                format!("Cannot receive DATA in state {}", self.state),
            )),
        }
    }

    /// 要求の本文の終わり（END_STREAM。DATA・本文の無い HEADERS・トレーラのどれでも）で、`content-length` と受け取った
    /// DATA の合計を照らし合わせる（RFC 9113 §8.1.1。合わなければ malformed でストリームの PROTOCOL_ERROR。B-556）
    pub fn check_content_length(&self) -> Result<(), Http2Error> {
        match self.content_length {
            Some(expected) if expected != self.received_body_size => Err(Http2Error::stream_error(
                self.id,
                Http2ErrorCode::ProtocolError,
                format!(
                    "Content-Length mismatch: expected {}, received {}",
                    expected, self.received_body_size
                ),
            )),
            _ => Ok(()),
        }
    }

    /// DATA 送信準備 (ウィンドウチェック)
    pub fn prepare_send_data(&mut self, len: usize) -> Result<(), Http2Error> {
        let len = len as i32;
        if len > self.send_window {
            return Err(Http2Error::stream_error(
                self.id,
                Http2ErrorCode::FlowControlError,
                "Send data exceeds flow control window",
            ));
        }
        self.send_window -= len;
        Ok(())
    }

    /// END_STREAM を送信
    pub fn send_end_stream(&mut self) -> Result<(), Http2Error> {
        match self.state {
            StreamState::Open => {
                self.state = StreamState::HalfClosedLocal;
                Ok(())
            }
            StreamState::HalfClosedRemote => {
                self.state = StreamState::Closed;
                Ok(())
            }
            _ => Err(Http2Error::stream_error(
                self.id,
                Http2ErrorCode::StreamClosed,
                format!("Cannot send END_STREAM in state {}", self.state),
            )),
        }
    }

    /// RST_STREAM 受信
    pub fn recv_rst_stream(&mut self, _error_code: u32) {
        self.state = StreamState::Closed;
    }

    /// RST_STREAM 送信
    pub fn send_rst_stream(&mut self) {
        self.state = StreamState::Closed;
    }

    /// WINDOW_UPDATE 受信 (送信ウィンドウ増加)
    pub fn recv_window_update(&mut self, increment: u32) -> Result<(), Http2Error> {
        let new_window = self.send_window.checked_add(increment as i32);
        match new_window {
            Some(w) if (w as i64) <= 0x7FFFFFFF => {
                self.send_window = w;
                Ok(())
            }
            _ => Err(Http2Error::stream_error(
                self.id,
                Http2ErrorCode::FlowControlError,
                "Window size overflow",
            )),
        }
    }

    /// 受信ウィンドウを更新
    pub fn update_recv_window(&mut self, increment: i32) {
        self.recv_window = self.recv_window.saturating_add(increment);
    }

    /// ヘッダーブロックフラグメントを追加
    pub fn append_header_fragment(&mut self, fragment: &[u8], end_headers: bool) {
        self.pending_headers.extend_from_slice(fragment);
        self.receiving_headers = !end_headers;
    }

    /// ヘッダーブロックを取得してクリア
    pub fn take_header_block(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_headers)
    }

    /// ヘッダー受信中かどうか
    pub fn is_receiving_headers(&self) -> bool {
        self.receiving_headers
    }

    /// クライアントがまだ要求を送っているか: 本文の途中（`Open`・`HalfClosedLocal`）か、ヘッダの続き
    /// （CONTINUATION）を待っている。HEADERS に END_STREAM が付いていても END_HEADERS が無ければ `HalfClosedRemote`
    /// のまま続きを待つので、状態だけで見ると受信の打ち切り（B-276）から漏れる（B-285）。
    pub fn is_receiving_request(&self) -> bool {
        (matches!(self.state, StreamState::Open | StreamState::HalfClosedLocal) && !self.tunnel)
            || self.receiving_headers
    }

    /// 保留中のヘッダーブロック長を取得
    pub fn pending_header_len(&self) -> usize {
        self.pending_headers.len()
    }

    /// 要求の受信を打ち切るまでの秒数を決める（ルートの `client_body_timeout_secs`。B-274）
    pub fn set_recv_timeout(&mut self, secs: u64) {
        self.recv_timeout_secs = secs;
        if self.exact_activity() {
            // 作ったときの時刻は粗い時計のもの
            self.last_activity = std::time::Instant::now();
        }
    }

    /// 短い期限のストリームか。粗い時計は、ワーカーが走れなかった分だけ古い。1 秒の期限では、止まった直後に届いた DATA が
    /// すぐ期限切れに見えた（B-982）。既定の期限のストリームは時計を読まない
    #[inline]
    fn exact_activity(&self) -> bool {
        (1..crate::runtime::time::COARSE_CLOCK_MIN.as_secs()).contains(&self.recv_timeout_secs)
    }

    /// 最終アクティビティ時刻を更新
    #[inline]
    pub fn update_activity(&mut self) {
        self.last_activity = if self.exact_activity() {
            std::time::Instant::now()
        } else {
            crate::runtime::time::coarse_now()
        };
    }

    /// アイドルタイムアウトを超過しているか確認
    #[inline]
    pub fn is_idle_timeout(&self, timeout_secs: u64) -> bool {
        self.last_activity.elapsed().as_secs() >= timeout_secs
    }

    /// ストリームがアクティブかどうか
    pub fn is_active(&self) -> bool {
        !matches!(self.state, StreamState::Closed | StreamState::Idle)
    }

    /// リクエストメソッドを取得
    pub fn method(&self) -> Option<&[u8]> {
        self.request_headers
            .iter()
            .find(|h| h.name.as_ref() == b":method".as_ref())
            .map(|h| h.value.as_ref())
    }

    /// リクエストパスを取得
    pub fn path(&self) -> Option<&[u8]> {
        self.request_headers
            .iter()
            .find(|h| h.name.as_ref() == b":path".as_ref())
            .map(|h| h.value.as_ref())
    }

    /// Authority を取得
    pub fn authority(&self) -> Option<&[u8]> {
        self.request_headers
            .iter()
            .find(|h| h.name.as_ref() == b":authority".as_ref())
            .map(|h| h.value.as_ref())
    }

    /// Scheme を取得
    pub fn scheme(&self) -> Option<&[u8]> {
        self.request_headers
            .iter()
            .find(|h| h.name.as_ref() == b":scheme".as_ref())
            .map(|h| h.value.as_ref())
    }

    /// Content-Type ヘッダーを取得
    pub fn content_type(&self) -> Option<&[u8]> {
        self.request_headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(b"content-type"))
            .map(|h| h.value.as_ref())
    }

    /// gRPC モードを設定
    #[cfg(feature = "grpc")]
    pub fn set_grpc_mode(&mut self, enabled: bool) {
        self.grpc_mode = enabled;
        if enabled && self.grpc_stream_state.is_none() {
            self.grpc_stream_state = Some(crate::grpc::stream::GrpcStreamState::new(self.id));
        }
    }

    /// gRPC リクエストかどうか判定
    #[cfg(feature = "grpc")]
    pub fn is_grpc(&self) -> bool {
        self.grpc_mode
    }

    /// gRPC リクエストかどうか判定（feature 無効時は常に false）
    #[cfg(not(feature = "grpc"))]
    pub fn is_grpc(&self) -> bool {
        false
    }

    /// gRPC ストリーム状態を取得（可変参照）
    #[cfg(feature = "grpc")]
    pub fn grpc_state_mut(&mut self) -> Option<&mut crate::grpc::stream::GrpcStreamState> {
        self.grpc_stream_state.as_mut()
    }

    /// リクエストヘッダーから gRPC を検出して自動設定
    #[cfg(feature = "grpc")]
    pub fn detect_grpc_from_headers(&mut self) {
        if let Some(ct) = self.content_type() {
            if crate::grpc::headers::is_grpc_content_type(ct) {
                self.set_grpc_mode(true);
            }
        }
    }
}

/// ストリーム ID 用の軽いハッシャ。
///
/// 要求ごとに表を何度も引くので SipHash では重い（F-298）。ID はクライアントが選べる値だが、1 接続の表は
/// `max_concurrent_streams` までなので、偏っても探索の長さは接続の中で頭打ちになる。
#[derive(Default, Clone, Copy)]
pub(crate) struct StreamIdHasher(u64);

impl std::hash::Hasher for StreamIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 << 8) | b as u64;
        }
    }
    #[inline]
    fn write_u32(&mut self, n: u32) {
        let h = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        // 表の添字は下位ビット。積の下位ビットは ID の下位ビットだけで決まるので、上位を畳み込む
        // （下位ビットのそろった ID で同じ位置を狙われないように）
        self.0 = h ^ (h >> 32);
    }
}

/// ストリーム ID をキーにする表。
pub(crate) type StreamIdMap<V> = HashMap<u32, V, std::hash::BuildHasherDefault<StreamIdHasher>>;

/// ストリームマネージャー
pub struct StreamManager {
    /// ストリーム (ID -> Stream)
    streams: StreamIdMap<Stream>,
    /// 次のサーバー発行ストリーム ID (偶数)
    next_server_stream_id: u32,
    /// クライアントから受信した最大ストリーム ID
    max_client_stream_id: u32,
    /// 最大同時ストリーム数
    max_concurrent_streams: u32,
    /// ローカルの初期ウィンドウサイズ（受信ウィンドウ用）
    local_initial_window_size: i32,
    /// ピアの初期ウィンドウサイズ（送信ウィンドウ用）
    peer_initial_window_size: i32,
    /// ヘッダー受信中のストリーム ID (CONTINUATION 用)
    receiving_headers_stream: Option<u32>,
    /// GOAWAY で受信した last_stream_id (RFC 7540 Section 6.8)
    goaway_last_stream_id: Option<u32>,
}

impl StreamManager {
    /// 新しいストリームマネージャーを作成
    pub fn new(max_concurrent: u32, local_initial_window: i32) -> Self {
        Self {
            streams: StreamIdMap::default(),
            next_server_stream_id: 2,
            max_client_stream_id: 0,
            max_concurrent_streams: max_concurrent,
            local_initial_window_size: local_initial_window,
            peer_initial_window_size: 65535, // RFC 7540 initial window size
            receiving_headers_stream: None,
            goaway_last_stream_id: None,
        }
    }

    /// クライアントストリームを取得または作成
    ///
    /// RFC 7540 Section 6.8: GOAWAY 受信後は、last_stream_id より大きい
    /// ストリーム ID の開始を拒否する。
    pub fn get_or_create_client_stream(&mut self, id: u32) -> Result<&mut Stream, Http2Error> {
        // クライアントストリームは奇数
        if id.is_multiple_of(2) {
            return Err(Http2Error::connection_error(
                Http2ErrorCode::ProtocolError,
                "Client stream ID must be odd",
            ));
        }

        // GOAWAY 受信後のストリーム ID 制限チェック
        if let Some(goaway_id) = self.goaway_last_stream_id {
            if id > goaway_id {
                return Err(Http2Error::connection_error(
                    Http2ErrorCode::RefusedStream,
                    "Stream ID exceeds GOAWAY last_stream_id",
                ));
            }
        }

        // 既存ストリームの取得
        if self.streams.contains_key(&id) {
            return self.streams.get_mut(&id).ok_or_else(|| {
                Http2Error::stream_error(id, Http2ErrorCode::StreamClosed, "Stream not found")
            });
        }

        // RFC 7540 Section 5.1.1: ストリーム ID は単調増加でなければならない
        if id <= self.max_client_stream_id {
            return Err(Http2Error::connection_error(
                Http2ErrorCode::ProtocolError,
                format!(
                    "Stream ID {} not greater than last opened stream {}",
                    id, self.max_client_stream_id
                ),
            ));
        }

        // 同時ストリーム数チェック。数えると表の全走査になるので、新しいストリームごとには数えない
        // （閉じたストリームも `cleanup_closed` まで表に残る。表の長さが上限未満なら生きている数も上限未満。F-298）
        let limit = self.max_concurrent_streams as usize;
        if self.streams.len() >= limit && self.active_stream_count() >= limit {
            return Err(Http2Error::stream_error(
                id,
                Http2ErrorCode::RefusedStream,
                "Too many concurrent streams",
            ));
        }

        self.max_client_stream_id = id;
        let stream = Stream::new(
            id,
            self.peer_initial_window_size,
            self.local_initial_window_size,
        );
        Ok(self.streams.entry(id).or_insert(stream))
    }

    /// ストリームを取得
    pub fn get(&mut self, id: u32) -> Option<&mut Stream> {
        self.streams.get_mut(&id)
    }

    /// ストリームを取得 (不変参照)
    pub fn get_ref(&self, id: u32) -> Option<&Stream> {
        self.streams.get(&id)
    }

    /// アクティブなストリーム数を取得
    pub fn active_stream_count(&self) -> usize {
        self.streams.values().filter(|s| s.is_active()).count()
    }

    /// クローズ済みストリームをクリーンアップ
    pub fn cleanup_closed(&mut self) {
        self.streams.retain(|_, s| s.state != StreamState::Closed);
    }

    /// アイドルタイムアウトを超過したストリーム ID を取得
    ///
    /// Slow Loris 対策として、リクエストが完了しないストリームを検出する。
    /// 返されたストリームには RST_STREAM を送信して閉じる必要がある。
    pub fn get_idle_streams(&self, timeout_secs: u64) -> Vec<u32> {
        self.streams
            .iter()
            .filter(|(_, s)| {
                // アクティブなストリームのみ対象
                // Open または HalfClosedLocal = まだリクエストを受信中
                matches!(s.state, StreamState::Open | StreamState::HalfClosedLocal)
                    && !s.tunnel
                    && s.is_idle_timeout(timeout_secs)
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// 要求の受信（ヘッダの続き・本文）が止まったストリームを `out` へ集める（B-274・B-276）。
    ///
    /// 対象はクライアントがまだ送っているストリームだけ（[`Stream::is_receiving_request`]）。打ち切るまでの秒数は
    /// ストリームの `recv_timeout_secs`、0 なら `default_secs`（どちらも 0 なら打ち切らない）。
    ///
    /// `window_reopened` は、尽きていた接続の受信ウィンドウを最後に開けた時刻。本文の止まりは、それより前からは数えない
    /// （送りたくても送れなかった。B-1038）。ヘッダの続きはウィンドウに数えないので、最後に届いた時刻だけで見る。
    pub fn collect_stalled_receiving(
        &self,
        default_secs: u64,
        window_reopened: std::time::Instant,
        out: &mut Vec<u32>,
    ) {
        for (id, s) in self.streams.iter() {
            if !s.is_receiving_request() {
                continue;
            }
            let secs = if s.recv_timeout_secs > 0 {
                s.recv_timeout_secs
            } else {
                default_secs
            };
            if secs > 0
                && s.is_idle_timeout(secs)
                && (s.receiving_headers || window_reopened.elapsed().as_secs() >= secs)
            {
                out.push(*id);
            }
        }
    }

    /// クライアントがまだ要求を送っているストリーム（[`Stream::is_receiving_request`]）があるか。受信の見回りの
    /// タイマーはこれがあるときだけ張る（GET 等の本文の無い要求だけの接続ではタイマーを持たない）。
    pub fn has_receiving(&self) -> bool {
        self.streams.values().any(Stream::is_receiving_request)
    }

    /// 表にストリームが無いか（閉じたものは `cleanup_closed` で除いた後に見る）
    pub fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    /// ピアの初期ウィンドウサイズを更新（SETTINGS_INITIAL_WINDOW_SIZE受信時）
    pub fn update_initial_window_size(&mut self, new_size: i32) -> Result<(), Http2Error> {
        let delta = new_size - self.peer_initial_window_size;
        self.peer_initial_window_size = new_size;

        // 既存ストリームのウィンドウを更新
        for stream in self.streams.values_mut() {
            let new_window = stream.send_window.checked_add(delta);
            match new_window {
                Some(w) if (w as i64) <= 0x7FFFFFFF => {
                    stream.send_window = w;
                }
                _ => {
                    return Err(Http2Error::connection_error(
                        Http2ErrorCode::FlowControlError,
                        "Window size overflow after SETTINGS update",
                    ));
                }
            }
        }

        Ok(())
    }

    /// ヘッダー受信中のストリームを設定
    pub fn set_receiving_headers(&mut self, stream_id: Option<u32>) {
        self.receiving_headers_stream = stream_id;
    }

    /// ヘッダー受信中のストリーム ID を取得
    pub fn receiving_headers_stream(&self) -> Option<u32> {
        self.receiving_headers_stream
    }

    /// 次のサーバーストリーム ID を発行
    pub fn next_server_stream_id(&mut self) -> u32 {
        let id = self.next_server_stream_id;
        self.next_server_stream_id += 2;
        id
    }

    /// 全ストリームにイテレート
    pub fn iter(&self) -> impl Iterator<Item = (&u32, &Stream)> {
        self.streams.iter()
    }

    /// 全ストリームに可変イテレート
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&u32, &mut Stream)> {
        self.streams.iter_mut()
    }

    /// 最大クライアントストリーム ID を取得
    pub fn max_client_stream_id(&self) -> u32 {
        self.max_client_stream_id
    }

    /// GOAWAY の last_stream_id を設定
    ///
    /// RFC 7540 Section 6.8: GOAWAY 受信時に呼び出し、
    /// 以降のストリーム作成を制限する。
    pub fn set_goaway_last_stream_id(&mut self, last_stream_id: u32) {
        self.goaway_last_stream_id = Some(last_stream_id);
    }

    /// 優先度に基づいてストリームIDをソートして返す
    ///
    /// RFC 7540 Section 5.3: 優先度に基づくスケジューリング
    /// 重みが大きいほど高優先度（より多くのリソースを割り当て）
    ///
    /// 戻り値:
    /// - ストリームIDのVec（優先度順、重みが大きい順）
    pub fn get_streams_by_priority(&self) -> Vec<u32> {
        let mut streams: Vec<_> = self
            .streams
            .iter()
            .filter(|(_, s)| {
                s.state == StreamState::Open || s.state == StreamState::HalfClosedRemote
            })
            .collect();

        // 重みが大きい順にソート（同じ重みなら依存先ストリームIDが小さい順）
        streams.sort_by(|a, b| match b.1.weight.cmp(&a.1.weight) {
            std::cmp::Ordering::Equal => a.1.dependency.cmp(&b.1.dependency),
            other => other,
        });

        streams.into_iter().map(|(id, _)| *id).collect()
    }

    /// 指定した依存先を持つストリームのIDリストを取得
    ///
    /// RFC 7540 Section 5.3.1: 依存関係の処理
    pub fn get_dependent_streams(&self, parent_id: u32) -> Vec<u32> {
        self.streams
            .iter()
            .filter(|(_, s)| s.dependency == parent_id)
            .map(|(id, _)| *id)
            .collect()
    }

    /// ストリームの優先度情報を更新
    ///
    /// RFC 7540 Section 5.3.3: 優先度の再設定
    pub fn update_priority(
        &mut self,
        stream_id: u32,
        dependency: u32,
        weight: u8,
        exclusive: bool,
    ) -> Result<(), Http2Error> {
        // 自己依存チェック
        if stream_id == dependency {
            return Err(Http2Error::protocol_error("Stream cannot depend on itself"));
        }

        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.dependency = dependency;
            stream.weight = weight;
            stream.exclusive = exclusive;
            Ok(())
        } else {
            Err(Http2Error::stream_error(
                stream_id,
                Http2ErrorCode::StreamClosed,
                "Stream not found",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-982: 短い期限のストリームだけ、受け取った時刻を正確に読む。粗い時計（直近の park の終わり）は、ワーカーが走れなかった
    /// 分だけ古く、1 秒の期限では、受け取ったばかりのストリームが止まって見えた
    #[test]
    // 理由付き allow: ワーカーが走れない間を、テストのスレッドを止めて作る（データプレーンの外）。
    #[allow(clippy::disallowed_methods)]
    fn b982_only_short_receive_limits_read_the_clock() {
        // 粗い時計はスレッドローカルなので、専用のスレッドで古くする
        std::thread::spawn(|| {
            use crate::runtime::time::{coarse_now, COARSE_CLOCK_MIN};
            let min = COARSE_CLOCK_MIN.as_secs();
            let stale = std::time::Duration::from_millis(50);
            crate::runtime::timer::refresh_now();
            std::thread::sleep(stale);
            for secs in [1, min - 1] {
                let mut s = Stream::new(1, 65535, 65535);
                s.set_recv_timeout(secs);
                assert!(s.last_activity >= coarse_now() + stale, "{secs}");
                s.last_activity = coarse_now();
                s.update_activity();
                assert!(s.last_activity >= coarse_now() + stale, "{secs}");
            }
            // 0 = 接続の既定（`stream_idle_timeout_secs`）
            for secs in [0, min, 30, u64::MAX] {
                let mut s = Stream::new(1, 65535, 65535);
                s.set_recv_timeout(secs);
                s.update_activity();
                assert_eq!(s.last_activity, coarse_now(), "{secs}");
            }
        })
        .join()
        .unwrap();
    }

    /// B-274・B-276: 本文を受信中のストリームだけを、ストリームの秒数（無ければ接続の既定）で選ぶ
    #[test]
    fn collect_stalled_receiving_uses_stream_then_default_timeout() {
        let mut manager = StreamManager::new(100, 65535);
        let past = std::time::Instant::now() - std::time::Duration::from_secs(5);
        for (id, secs) in [(1u32, 0u64), (3, 2), (5, 60)] {
            let s = manager.get_or_create_client_stream(id).unwrap();
            s.recv_headers(false).unwrap();
            s.recv_timeout_secs = secs;
            s.last_activity = past;
        }
        // 本文を受け終えたストリームは対象外
        {
            let s = manager.get_or_create_client_stream(7).unwrap();
            s.recv_headers(true).unwrap();
            s.last_activity = past;
        }
        assert!(manager.has_receiving());
        let mut out = Vec::new();
        manager.collect_stalled_receiving(3, past, &mut out);
        out.sort_unstable();
        // 1 は既定の 3 秒、3 はストリームの 2 秒で止まっている。5 は 60 秒まで待つ
        assert_eq!(out, vec![1, 3]);
        out.clear();
        // 既定が 0（`stream_idle_timeout_secs = 0`）なら秒数を持つストリームだけ
        manager.collect_stalled_receiving(0, past, &mut out);
        assert_eq!(out, vec![3]);
    }

    /// 本文の無い要求（HEADERS に END_STREAM）だけなら受信中のストリームは無い（見回りのタイマーを張らない）
    #[test]
    fn has_receiving_ignores_requests_without_body() {
        let mut manager = StreamManager::new(100, 65535);
        assert!(!manager.has_receiving());
        manager
            .get_or_create_client_stream(1)
            .unwrap()
            .recv_headers(true)
            .unwrap();
        assert!(!manager.has_receiving());
        manager
            .get_or_create_client_stream(3)
            .unwrap()
            .recv_headers(false)
            .unwrap();
        assert!(manager.has_receiving());
    }

    /// B-285: END_STREAM 付きの HEADERS の続き（CONTINUATION）が来ないストリームも受信中として見回りの対象にする
    #[test]
    fn stalled_continuation_after_end_stream_is_receiving() {
        let mut manager = StreamManager::new(100, 65535);
        let past = std::time::Instant::now() - std::time::Duration::from_secs(5);
        {
            let s = manager.get_or_create_client_stream(1).unwrap();
            s.recv_headers(true).unwrap();
            s.append_header_fragment(b"\x82", false);
            s.last_activity = past;
        }
        assert!(manager.has_receiving());
        let mut out = Vec::new();
        manager.collect_stalled_receiving(3, past, &mut out);
        assert_eq!(out, vec![1]);
        // 続きが届いてヘッダが終われば対象外
        manager
            .get_or_create_client_stream(1)
            .unwrap()
            .append_header_fragment(b"", true);
        assert!(!manager.has_receiving());
    }

    #[test]
    fn concurrent_limit_counts_only_live_streams() {
        let mut manager = StreamManager::new(2, 65535);
        for id in [1, 3] {
            manager
                .get_or_create_client_stream(id)
                .unwrap()
                .recv_headers(false)
                .unwrap();
        }
        // 2 本が生きていれば 3 本目は拒否する
        assert!(manager.get_or_create_client_stream(5).is_err());
        // 閉じたストリームは `cleanup_closed` の前でも数えない
        manager.get(1).unwrap().state = StreamState::Closed;
        assert!(manager.get_or_create_client_stream(7).is_ok());
    }

    #[test]
    fn stream_id_hash_spreads_ids_with_equal_low_bits() {
        use std::hash::Hasher;
        // 下位ビットのそろった ID が表の同じ位置に集まらない
        let mut slots = std::collections::HashSet::new();
        for i in 0..256u32 {
            let mut h = StreamIdHasher::default();
            h.write_u32((i << 16) | 1);
            slots.insert(h.finish() & 0xff);
        }
        assert!(slots.len() > 128, "{} slots", slots.len());
    }

    #[test]
    fn test_stream_state_transitions() {
        let mut stream = Stream::new(1, 65535, 65535);
        assert_eq!(stream.state, StreamState::Idle);

        // HEADERS 受信 (end_stream=false)
        stream.recv_headers(false).unwrap();
        assert_eq!(stream.state, StreamState::Open);

        // DATA 受信 (end_stream=true)
        stream.recv_data(b"Hello", true).unwrap();
        assert_eq!(stream.state, StreamState::HalfClosedRemote);

        // HEADERS 送信 (end_stream=true)
        stream.send_headers(true).unwrap();
        assert_eq!(stream.state, StreamState::Closed);
    }

    #[test]
    fn test_stream_manager() {
        let mut manager = StreamManager::new(100, 65535);

        // ストリーム作成
        {
            let stream = manager.get_or_create_client_stream(1).unwrap();
            stream.recv_headers(false).unwrap();
        }
        assert_eq!(manager.active_stream_count(), 1);

        // 同じストリームを再取得
        {
            let stream = manager.get_or_create_client_stream(1).unwrap();
            assert_eq!(stream.id, 1);
        }

        // 新しいストリーム
        {
            let stream = manager.get_or_create_client_stream(3).unwrap();
            stream.recv_headers(false).unwrap();
        }
        assert_eq!(manager.active_stream_count(), 2);
    }

    #[test]
    fn test_stream_manager_max_concurrent() {
        let mut manager = StreamManager::new(2, 65535);

        // 2ストリーム作成
        manager
            .get_or_create_client_stream(1)
            .unwrap()
            .recv_headers(false)
            .unwrap();
        manager
            .get_or_create_client_stream(3)
            .unwrap()
            .recv_headers(false)
            .unwrap();

        // 3つ目は失敗
        let result = manager.get_or_create_client_stream(5);
        assert!(result.is_err());
    }

    #[test]
    fn test_flow_control() {
        let mut stream = Stream::new(1, 100, 100);
        stream.recv_headers(false).unwrap();

        // ウィンドウ内のデータ
        stream.recv_data(&[0u8; 50], false).unwrap();
        assert_eq!(stream.recv_window, 50);

        // ウィンドウ超過
        let result = stream.recv_data(&[0u8; 100], false);
        assert!(result.is_err());
    }

    #[test]
    fn test_recv_data_accounting_no_buffer() {
        // F-32: ストリーミング経路のアカウンティングはフロー制御・状態遷移を行うが
        // request_body へバッファしない。
        let mut stream = Stream::new(1, 100, 100);
        stream.recv_headers(false).unwrap();

        stream.recv_data_accounting(40, false).unwrap();
        assert_eq!(stream.recv_window, 60, "ウィンドウが消費される");
        assert_eq!(
            stream.received_body_size, 40,
            "受信ボディサイズが加算される"
        );
        assert!(
            stream.request_body.is_empty(),
            "アカウンティングはバッファしない"
        );

        // ウィンドウ超過は拒否
        assert!(stream.recv_data_accounting(100, false).is_err());

        // end_stream で状態遷移
        stream.recv_data_accounting(10, true).unwrap();
        assert_eq!(stream.state, StreamState::HalfClosedRemote);
        assert!(stream.request_body.is_empty());
    }

    #[test]
    fn test_recv_data_accounting_content_length_validation() {
        // content-length と実受信量の不一致は end_stream 時にエラー（RFC 7540 §8.1.2.6）
        let mut stream = Stream::new(1, 1000, 1000);
        stream.recv_headers(false).unwrap();
        stream.content_length = Some(100);

        stream.recv_data_accounting(50, false).unwrap();
        // 合計 60 ≠ 宣言 100 で end_stream → エラー
        let result = stream.recv_data_accounting(10, true);
        assert!(result.is_err(), "content-length 不一致は拒否される");

        // B-556: 宣言より長くなったら END_STREAM を待たずにエラー
        let mut stream = Stream::new(3, 1000, 1000);
        stream.recv_headers(false).unwrap();
        stream.content_length = Some(10);
        stream.recv_data_accounting(10, false).unwrap();
        let e = stream.recv_data_accounting(1, false).unwrap_err();
        assert_eq!(e.error_code(), Http2ErrorCode::ProtocolError);
        // 宣言どおりなら通る
        let mut stream = Stream::new(5, 1000, 1000);
        stream.recv_headers(false).unwrap();
        stream.content_length = Some(10);
        stream.recv_data_accounting(4, false).unwrap();
        stream.recv_data_accounting(6, true).unwrap();
        assert!(stream.check_content_length().is_ok());
    }

    #[test]
    fn test_goaway_stream_rejection() {
        let mut manager = StreamManager::new(100, 65535);

        // ストリーム1, 3を作成（GOAWAY前）
        manager
            .get_or_create_client_stream(1)
            .unwrap()
            .recv_headers(false)
            .unwrap();
        manager
            .get_or_create_client_stream(3)
            .unwrap()
            .recv_headers(false)
            .unwrap();

        // GOAWAY last_stream_id=3 を設定
        manager.set_goaway_last_stream_id(3);

        // ストリーム1は既存で last_stream_id 以下なのでOK
        assert!(manager.get_or_create_client_stream(1).is_ok());

        // ストリーム3は last_stream_id と同じなのでOK
        assert!(manager.get_or_create_client_stream(3).is_ok());

        // ストリーム5は last_stream_id を超えるので拒否
        let result = manager.get_or_create_client_stream(5);
        assert!(result.is_err());

        // ストリーム7も拒否
        let result = manager.get_or_create_client_stream(7);
        assert!(result.is_err());

        // エラーメッセージを確認
        if let Err(e) = result {
            assert!(e.to_string().contains("GOAWAY"));
        }
    }
}

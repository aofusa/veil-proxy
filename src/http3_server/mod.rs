//! # HTTP/3 サーバー（独自ランタイム + quiche）
//!
//! veil の独自ランタイム（`src/runtime/`。Linux 既定は io_uring、`epoll`・BSD・macOS・Windows は
//! readiness reactor）と Cloudflare quiche を使用した HTTP/3 サーバー実装。thread-per-core モデルで、
//! ワーカーごとに 1 本のメインループが自分の UDP ソケットの全接続を処理する。
//!
//! ## 設計ポイント
//!
//! - **UDP I/O**: io_uring は `recvmsg` のバッチ（`[http3] mmsg_batch_size`）、reactor は
//!   `recv_drain_max` まで読み切る。送信は GSO（F-111/F-115）
//! - **イベント駆動**: 仕事のある接続だけをダーティ集合で回す（全接続スイープ禁止。B-12/F-151）
//! - **タイマー管理**: quiche::timeout() と `runtime::time` の連携
//! - **H3 インスタンスの永続化**: QPACK 動的テーブル等の状態を維持
//!
//! ## 機能
//!
//! - HTTP/1.1と同等のルーティング機能（ホスト/パスベース）
//! - セキュリティ機能（IP制限、レートリミット、メソッド制限）
//! - プロキシ機能（HTTPSバックエンドへのプロトコル変換）
//! - ファイル配信、リダイレクト、メトリクス

// AsRawFd は memfd 経由の証明書リロード（Linux）と、Linux + io_uring の
// UDP パイプライン（`PipelinedUdpRecv` / `UringUdpSend`）でのみ使用する。
// 非 Linux（FreeBSD/OpenBSD/NetBSD/macOS/Windows）では未使用になるため cfg で絞る
// （unused_imports 警告対策。F-136 で非 Linux は in-memory SSL_CTX 経路へ移った）。
use crate::cache;
#[cfg(target_os = "linux")]
use crate::runtime::handle::AsRawFd;
use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
// CString / FromRawFd / Seek / Write は memfd 経由の証明書リロード（Linux 専用）でのみ
// 使用する。
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::io::{self};
#[cfg(target_os = "linux")]
use std::io::{Seek, Write as IoWrite};
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::os::unix::io::FromRawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Once;
use std::time::{Duration, Instant};

use crate::h3_fields::{
    h3_check_field_section, h3_priority_parse, h3_priority_sent, H3FieldSection, H3PriorityLines,
    H3_PRIORITY_DEFAULT, H3_PRIORITY_INCREMENTAL, H3_PRIORITY_URGENCY,
};
use crate::udp::QuicUdpSocket;
// F-122: RNG は OpenBSD では ring、他は aws-lc-rs（crate::tls_provider で選択）。
use crate::tls_provider::{hmac, SecureRandom, SystemRandom};
use bytes::{BufMut, Bytes, BytesMut};
use quiche::h3::NameValue;
use quiche::{h3, Config, ConnectionId};

/// F-32: ストリーミングのリクエストボディ recv_body 1 回分。
const REQ_RECV_CHUNK: usize = 16 * 1024;
/// F-32: リクエストボディチャネルの容量（アイテム数。バックプレッシャ）。
const REQ_CHAN_CAP: usize = 8;
/// F-32: レスポンス断片チャネルの容量（アイテム数。バックプレッシャ）。
const RESP_CHAN_CAP: usize = 8;

use ftlog::{debug, error, info, warn};

use crate::config::{
    resolve_http3_compression_config, AcceptedEncoding, Backend, CompressionConfig, ProxyTarget,
    SecurityConfig, UpstreamGroup, CURRENT_CONFIG, SHUTDOWN_FLAG,
};
use crate::logging::log_access;
use crate::metrics::{
    encode_prometheus_metrics, http3_stream_closed, http3_stream_opened, http3_streams_closed_n,
    Http3ActiveConnGuard,
};
use crate::proxy::{check_security, SecurityCheckResult};

// F-233: 機能ごとのファイル（子モジュールは `use super::*;` で親の名前を見る）
mod admission;
mod file_body;
pub(crate) use self::file_body::LONG_BODY;
use self::file_body::*;
mod request_task;
use self::request_task::*;
mod streaming;
use self::streaming::*;
mod upstream;
pub use self::upstream::*;
mod event_loop;
pub use self::event_loop::*;

/// HTTP/3 リクエストヘッダブロックの近似サイズ（name + value の合計）と、擬似ヘッダを除くフィールドの数（B-482）。
///
/// H1 のワイヤ上ヘッダサイズ制限（`MAX_HEADER_SIZE`）・フィールド数の上限（`MAX_HEADER_COUNT`）と同等の DoS 防御に使う。
/// QPACK 展開後の論理サイズで判定する（圧縮効率に依存しない）。
fn h3_request_header_section(headers: &[h3::Header]) -> (usize, usize) {
    headers.iter().fold((0usize, 0usize), |(size, count), h| {
        (
            size.saturating_add(h.name().len().saturating_add(h.value().len())),
            count + usize::from(!h.name().starts_with(b":")),
        )
    })
}

/// 分けて送られた `cookie` のフィールドを `"; "` でつないで最初の位置の 1 つにする（RFC 9114 §4.2.1。B-489。
/// HTTP/2 の `merge_cookie_crumbs` と同じ）。2 つ以上あるときだけ作り直す。名前は小文字であることを検査で確かめてある
fn h3_merge_cookie_crumbs(list: &mut Vec<h3::Header>) {
    let mut first = None;
    let mut crumbs = 0usize;
    let mut total = 0usize;
    for (i, h) in list.iter().enumerate() {
        if h.name() == b"cookie" {
            first.get_or_insert(i);
            crumbs += 1;
            total += h.value().len();
        }
    }
    let Some(first) = first else {
        return;
    };
    if crumbs < 2 {
        return;
    }
    let mut merged = Vec::with_capacity(total + 2 * (crumbs - 1));
    for (n, h) in list.iter().filter(|h| h.name() == b"cookie").enumerate() {
        if n > 0 {
            merged.extend_from_slice(b"; ");
        }
        merged.extend_from_slice(h.value());
    }
    list[first] = h3::Header::new(b"cookie", &merged);
    let mut i = 0usize;
    list.retain(|h| {
        let keep = i == first || h.name() != b"cookie";
        i += 1;
        keep
    });
}

/// HTTP/3 の H3_MESSAGE_ERROR（RFC 9114 §8.1）。
const H3_MESSAGE_ERROR: u64 = 0x10e;
/// HTTP/3 の H3_NO_ERROR（RFC 9114 §8.1。graceful shutdown の CONNECTION_CLOSE。F-187）。
const H3_NO_ERROR_CODE: u64 = 0x100;
/// HTTP/3 の H3_REQUEST_REJECTED（RFC 9114 §8.1。GOAWAY 後に届いた要求。クライアントは再送してよい）。
const H3_REQUEST_REJECTED: u64 = 0x10b;
/// HTTP/3 の H3_EXCESSIVE_LOAD（RFC 9114 §8.1）。バッファ経路の要求本文が上限を超えたストリームを断る。
const H3_EXCESSIVE_LOAD: u64 = 0x107;
/// H3_REQUEST_CANCELLED（RFC 9114 §8.1）。本文の受信が止まった要求の打ち切りに使う（B-274）。
const H3_REQUEST_CANCELLED: u64 = 0x10c;
/// H3_INTERNAL_ERROR（RFC 9114 §8.1）。quiche が StreamBlocked 以外の誤りで応答を断ったストリームの送信側を
/// リセットする（B-617）。応答の途中で上流が失敗したとき（H3_REQUEST_CANCELLED。RFC 9114 §4.1.1 の「処理の途中で
/// 応答をやめる」）と違い、veil 自身がこれ以上ストリームへ書けない誤りなので、こちらの内部の誤りとして伝える
const H3_INTERNAL_ERROR: u64 = 0x102;
/// H3_REQUEST_INCOMPLETE（RFC 9114 §8.1）。応答に足りる要求を受け取る前にクライアントが要求の側をリセットしたとき、
/// 応答の側をこれで閉じる（RFC 9114 §4.1。B-650）。
const H3_REQUEST_INCOMPLETE: u64 = 0x10d;
/// 本文の受信が止まった要求を見回る間隔（B-274。打ち切りの秒数はこの粒度）。
const H3_RECV_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// 上流との間で何も進まない時間の上限（B-901。見回りの間隔の分だけ遅れて気づく）
const UPSTREAM_STALL_LIMIT: Duration =
    Duration::from_secs(crate::http3_stream::UPSTREAM_STALL_SECS);

/// 本文の受信の見張り（ルートの `client_body_timeout_secs`。B-274）。
#[derive(Clone, Copy)]
struct RecvWatch {
    /// 打ち切るまでの秒数（> 0）。
    secs: u64,
    /// 最後に本文を受け取った時刻（粗い時計）。
    last: Instant,
}

impl RecvWatch {
    /// `secs` が 0 なら見張らない。
    fn new(secs: u64) -> Option<Self> {
        (secs > 0).then(|| Self {
            secs,
            last: crate::runtime::time::coarse_now(),
        })
    }

    fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last).as_secs() >= self.secs
    }
}

/// memfd_create システムコールのラッパー（セキュリティ強化版）
///
/// 匿名のメモリファイルを作成します。このファイルはファイルシステム上には
/// 存在せず、メモリ上にのみ存在します。Landlock のファイルシステム制限を
/// バイパスしながら、ファイルディスクリプタ経由でアクセスできます。
///
/// ## セキュリティ対策
/// - MFD_CLOEXEC: exec() 時に自動的に閉じる（fd リーク防止）
/// - MFD_ALLOW_SEALING: 書き込み後にシールを適用可能にする
///
/// `memfd_create(2)` は Linux にある。非 Linux（FreeBSD/OpenBSD/NetBSD/macOS/Windows）は
/// quiche の in-memory `SSL_CTX` API（`with_boring_ssl_ctx_builder`）を使うため、
/// memfd 自体が不要（F-136）。本関数は Linux のみでコンパイルする。
#[cfg(target_os = "linux")]
fn memfd_create_secure(name: &str) -> io::Result<std::fs::File> {
    let c_name = CString::new(name).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid memfd name: {}", e),
        )
    })?;

    // MFD_CLOEXEC (1): exec() 時に自動クローズ
    // MFD_ALLOW_SEALING (2): シール機能を有効化
    const MFD_CLOEXEC: libc::c_uint = 1;
    const MFD_ALLOW_SEALING: libc::c_uint = 2;

    let fd = unsafe { libc::memfd_create(c_name.as_ptr(), MFD_CLOEXEC | MFD_ALLOW_SEALING) };

    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// memfd にシールを適用（書き込み禁止・サイズ変更禁止）
///
/// シールを適用することで、memfd の内容が改ざんされることを防ぎます。
/// これにより、攻撃者が memfd の内容を書き換えて不正な証明書を
/// 注入することを防止できます。
///
/// memfd を持つ Linux でのみコンパイルする（F-136）。
#[cfg(target_os = "linux")]
fn apply_memfd_seals(fd: i32) -> io::Result<()> {
    // F_ADD_SEALS = 1033
    // F_SEAL_SEAL = 1 (これ以上シールを追加できなくする)
    // F_SEAL_SHRINK = 2 (サイズ縮小禁止)
    // F_SEAL_GROW = 4 (サイズ拡大禁止)
    // F_SEAL_WRITE = 8 (書き込み禁止)
    const F_ADD_SEALS: libc::c_int = 1033;
    const F_SEAL_SEAL: libc::c_int = 1;
    const F_SEAL_SHRINK: libc::c_int = 2;
    const F_SEAL_GROW: libc::c_int = 4;
    const F_SEAL_WRITE: libc::c_int = 8;

    let seals = F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL;

    let result = unsafe { libc::fcntl(fd, F_ADD_SEALS, seals) };

    if result < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// PEM データを memfd に書き込み、quiche へ渡すパスを返す（セキュリティ強化版）
///
/// Linux 専用: `/proc/self/fd/<fd>` 経由・FS 非経由。非 Linux（FreeBSD/OpenBSD/NetBSD/
/// macOS/Windows）は quiche の in-memory `SSL_CTX` API（`with_boring_ssl_ctx_builder`）を
/// 使うため、本関数自体が不要（`new_quic_config_with_certs`/`reload_quiche_certs` の
/// `#[cfg(not(target_os = "linux"))]` 実装を参照、F-136）。
///
/// この関数は以下のことを行います：
/// 1. memfd_create で匿名ファイルを作成（MFD_CLOEXEC + MFD_ALLOW_SEALING）
/// 2. PEM データを書き込み
/// 3. シールを適用（書き込み禁止・サイズ変更禁止・追加シール禁止）
/// 4. ファイル位置を先頭に戻す
/// 5. `/proc/self/fd/<fd>` パスを生成
///
/// ## セキュリティ特性
/// - memfd の内容は書き込み後に変更不可能（シール適用）
/// - exec() 時に自動的に閉じる（MFD_CLOEXEC）
/// - ファイルシステム上には存在しない（Landlock バイパス）
///
/// ## 注意
/// 戻り値の File オブジェクトはスコープ内で保持し続ける必要があります。
/// ドロップされると fd が閉じられ、パスが無効になります。
#[cfg(target_os = "linux")]
struct PemBackedFile {
    _file: std::fs::File,
}

#[cfg(target_os = "linux")]
fn create_memfd_for_pem(name: &str, pem_data: &[u8]) -> io::Result<(PemBackedFile, String)> {
    // memfd を作成（セキュリティフラグ付き）
    let mut memfd = memfd_create_secure(name)?;

    // PEM データを書き込み
    memfd.write_all(pem_data)?;

    // ファイル位置を先頭に戻す（読み取り用）
    memfd.seek(io::SeekFrom::Start(0))?;

    // /proc/self/fd/<fd> パスを生成
    let fd = memfd.as_raw_fd();
    let proc_path = format!("/proc/self/fd/{}", fd);

    // シールを適用（書き込み禁止、サイズ変更禁止）
    // 注意: シール適用後は quiche がファイルを読み取る必要があるため、
    // 読み取りは引き続き可能
    if let Err(e) = apply_memfd_seals(fd) {
        warn!(
            "[HTTP/3] Failed to apply memfd seals: {} (continuing without seals)",
            e
        );
        // シール適用失敗は致命的ではないため、警告のみで続行
    } else {
        debug!("[HTTP/3] memfd seals applied: WRITE|SHRINK|GROW|SEAL");
    }

    Ok((PemBackedFile { _file: memfd }, proc_path))
}

/// PEM バイト列から証明書・秘密鍵を設定した新規 `quiche::Config` を構築する（F-136）。
///
/// - Linux: `create_memfd_for_pem`（`/proc/self/fd/<fd>` 経由・FS 非経由）で
///   一時的にファイル化し、`load_cert_chain_from_pem_file`/`load_priv_key_from_pem_file`
///   （パス指定 API、quiche の TLS バックエンドに依存しない汎用 API）へパスとして渡す。
///   **Linux 経路（`target_os = "linux"`）は F-136 で 1 行も変更しない**
///   （AGENTS.md「Linux 経路は不変」）。
/// - 上記以外（FreeBSD/OpenBSD/NetBSD/macOS/Windows）: PEM バイト列から
///   直接 BoringSSL の `SslContextBuilder` を組み、`Config::with_boring_ssl_ctx_builder` で
///   ロードする。ファイル・パス・memfd を一切介さないため、FreeBSD capsicum capability
///   mode / OpenBSD pledge+unveil のいずれの下でも動作する（設計根拠は
///   docs/artifacts/f136_platform_design.md の F-136 節参照）。
#[cfg(target_os = "linux")]
fn new_quic_config_with_certs(
    cert_pem: &[u8],
    key_pem: &[u8],
    client_ca: Option<&[u8]>,
) -> io::Result<Config> {
    let mut quic_config = Config::new(quiche::PROTOCOL_VERSION)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    let (cert_memfd, cert_path) = create_memfd_for_pem("tls_cert", cert_pem)
        .map_err(|e| io::Error::other(format!("Failed to create memfd for cert: {}", e)))?;
    quic_config
        .load_cert_chain_from_pem_file(&cert_path)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cert load error (memfd): {}", e),
            )
        })?;
    drop(cert_memfd);

    let (key_memfd, key_path) = create_memfd_for_pem("tls_key", key_pem)
        .map_err(|e| io::Error::other(format!("Failed to create memfd for key: {}", e)))?;
    quic_config
        .load_priv_key_from_pem_file(&key_path)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("key load error (memfd): {}", e),
            )
        })?;
    drop(key_memfd);

    if let Some(ca) = client_ca {
        load_client_ca(&mut quic_config, ca)?;
    }

    Ok(quic_config)
}

/// `[tls] client_ca`（F-312）を信頼する CA に足し、クライアントに証明書を要求する（Linux。証明書と同じく memfd 経由）。
///
/// BoringSSL は送られた証明書のチェーンをハンドシェイクの中で確かめる（信頼する CA の外なら失敗させる）。quiche は
/// 既定でシステムの CA も読むので、最後の判定はハンドシェイクの完了の後に TCP と同じ検証器で行う
/// （`verify_h3_client_cert`。`client_ca` だけを信頼し、`client_allowed_sans`・`"require"` も見る）。
#[cfg(target_os = "linux")]
fn load_client_ca(quic_config: &mut Config, ca_pem: &[u8]) -> io::Result<()> {
    let (ca_memfd, ca_path) = create_memfd_for_pem("tls_client_ca", ca_pem)
        .map_err(|e| io::Error::other(format!("Failed to create memfd for client CA: {}", e)))?;
    quic_config
        .load_verify_locations_from_file(&ca_path)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("client CA load error (memfd): {}", e),
            )
        })?;
    drop(ca_memfd);
    quic_config.verify_peer(true);
    Ok(())
}

/// PEM バイト列から証明書・秘密鍵を設定した新規 `quiche::Config` を構築する
/// （F-136、Linux 以外）。
///
/// `new_quic_config_with_certs` の doc コメント参照。`boringssl-boring-crate` feature
/// （外部 `boring` crate）でのみ提供される in-memory SSL_CTX API を使う。
#[cfg(not(target_os = "linux"))]
fn new_quic_config_with_certs(
    cert_pem: &[u8],
    key_pem: &[u8],
    client_ca: Option<&[u8]>,
) -> io::Result<Config> {
    use boring::pkey::PKey;
    use boring::ssl::{SslContextBuilder, SslMethod};
    use boring::x509::X509;

    let mut builder = SslContextBuilder::new(SslMethod::tls()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("boring SslContextBuilder::new: {}", e),
        )
    })?;

    let mut chain = X509::stack_from_pem(cert_pem)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("certificate parse error: {}", e),
            )
        })?
        .into_iter();
    let leaf = chain
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty certificate chain"))?;
    builder.set_certificate(&leaf).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("set_certificate: {}", e),
        )
    })?;
    // 残りは中間 CA チェーン。
    for extra in chain {
        builder.add_extra_chain_cert(extra).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("add_extra_chain_cert: {}", e),
            )
        })?;
    }

    let pkey = PKey::private_key_from_pem(key_pem).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("private key parse error: {}", e),
        )
    })?;
    builder.set_private_key(&pkey).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("set_private_key: {}", e),
        )
    })?;

    // F-312: クライアントに証明書を要求し、`client_ca` だけを信頼する CA にする（最後の判定はハンドシェイクの後の
    // `verify_h3_client_cert`。Linux の `load_client_ca` を参照）
    if let Some(ca) = client_ca {
        let cas = X509::stack_from_pem(ca).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("client CA parse error: {}", e),
            )
        })?;
        for c in cas {
            builder.cert_store_mut().add_cert(c).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("client CA add_cert: {}", e),
                )
            })?;
        }
        builder.set_verify(boring::ssl::SslVerifyMode::PEER);
    }

    Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, builder)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))
}

/// `[tls]` の暗号・セッション再開を `Config` へ入れる（F-314）。起動時と、`Config` を作り直すリロード（Linux 以外）で呼ぶ
/// （Linux のリロードは同じ `SSL_CTX` の証明書だけを差し替えるので、ここで入れたものが残る）。
fn configure_quic_tls(
    quic_config: &mut Config,
    tls: &crate::config::H3TlsSettings,
) -> io::Result<()> {
    if let Some(list) = tls.tls13_ciphersuites.as_deref() {
        #[cfg(target_os = "linux")]
        quic_config.set_tls13_ciphersuites(list).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("[tls] cipher_suites for HTTP/3 ({list}): {e}"),
            )
        })?;
        // 他の OS の quiche（BoringSSL）は TLS 1.3 の暗号を絞れない。設定の検証で、3 つ全部を並べた一覧
        // （既定と同じ）だけを通している（`config::h3_tls_settings`）
        #[cfg(not(target_os = "linux"))]
        let _ = list;
    }
    quic_config
        .set_session_tickets(tls.session_tickets)
        .map_err(|e| io::Error::other(format!("HTTP/3 session tickets: {e}")))?;
    // B-526: セッションの時刻を戻らない時計から取る（壁時計が戻っても、戻る前に出したチケットで再開できる）
    quic_config.set_session_clock(h3_session_clock);
    if tls.session_tickets > 0 {
        apply_h3_ticket_key(quic_config, Instant::now())?;
    }
    Ok(())
}

/// HTTP/3 の TLS のセッションの時計（B-526）: 戻らない壁時計（UNIX エポックからの時間）。quiche の
/// `Config::set_session_clock` で TLS ライブラリに渡す。
///
/// AWS-LC・BoringSSL は既定でセッションの時刻を壁時計の秒で記録し、今の秒より後の秒に発行したチケットを「未来の
/// チケット」として捨てる。壁時計が戻るホスト（NTP の step・VM の時刻同期。WSL2 は約 32 秒ごとに約 1 秒戻る）では、
/// 戻る直前に出したチケットで再開も 0-RTT もできなかった（完全なハンドシェイクになる）。
///
/// 今の壁時計と、これまでに返した一番大きい値（プロセス共有）の大きい方を返す。壁時計が戻ると、追い付くまで同じ値を
/// 返し続ける（戻った分だけ止まる）。
///
/// 進み方は壁時計のままにする（`Instant` を使わない）。サーバが数えるチケットの年齢は 0-RTT の検査でクライアントの
/// 数えた年齢と比べられ（差が 60 秒を超えると 0-RTT を断る）、単調な時計（`Instant`）の経過で数えると、時計の進み方を
/// step で直しているホスト（進み方そのものがずれている）とサスペンドの後で、年齢が実際の時間からずれていく。
fn h3_session_clock() -> Duration {
    // TLS ライブラリのコールバック（extern "C"）から呼ばれるので、panic せず、ロックもアロケーションもしない
    static LAST_MICROS: AtomicU64 = AtomicU64::new(0);
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let micros = u64::try_from(wall.as_micros()).unwrap_or(u64::MAX);
    let now = Duration::from_micros(never_backwards(&LAST_MICROS, micros));
    // 試験のずらしは共有の最大値へ入れない（ほかのスレッドの時計を動かさない）
    #[cfg(test)]
    let now = h3_session_clock_test::apply(now);
    now
}

/// `now` と、これまでに `last` を通った一番大きい値の大きい方を返し、`last` に最大値を残す。どのスレッドから見ても、
/// ほかの呼び出しが返った後に始まった呼び出しは、それより小さい値を返さない
fn never_backwards(last: &AtomicU64, now: u64) -> u64 {
    last.fetch_max(now, Ordering::AcqRel).max(now)
}

/// 試験だけ: `h3_session_clock` をスレッドごとにずらす（B-526）。接続を自分のスレッドで動かす試験が時計の戻りを
/// 真似るため。ほかのスレッドの試験には効かない
#[cfg(test)]
mod h3_session_clock_test {
    use std::cell::Cell;
    use std::time::Duration;

    thread_local! {
        /// このスレッドの `h3_session_clock` に足すミリ秒（負は戻す）
        static OFFSET_MS: Cell<i64> = const { Cell::new(0) };
    }

    pub(super) fn set_offset_ms(ms: i64) {
        OFFSET_MS.with(|o| o.set(ms));
    }

    pub(super) fn apply(now: Duration) -> Duration {
        let ms = OFFSET_MS.with(Cell::get);
        let step = Duration::from_millis(ms.unsigned_abs());
        if ms < 0 {
            now.saturating_sub(step)
        } else {
            now + step
        }
    }
}

/// HTTP/3 のセッションチケットの鍵を作り直す間隔（TCP の rustls のチケット発行器と同じ 6 時間。F-314）。
/// 自分で入れた鍵は TLS ライブラリが作り直さない（前方秘匿のために作り直す）
const H3_TICKET_KEY_ROTATION_SECS: u64 = 6 * 60 * 60;

/// 全ワーカーが共有するセッションチケットの鍵（世代, 鍵）。再接続が別のワーカーへ着いても再開できる。世代が進んだら
/// 最初に気づいたワーカーが乱数で作り直す（6 時間に 1 回だけ取るロック。F-314）
static H3_TICKET_KEY: std::sync::Mutex<Option<(u64, [u8; 48])>> = std::sync::Mutex::new(None);
/// 世代の起点（最初のワーカーの起動）
static H3_TICKET_ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// `now` の世代
fn h3_ticket_epoch(now: Instant) -> u64 {
    let origin = *H3_TICKET_ORIGIN.get_or_init(|| now);
    now.saturating_duration_since(origin).as_secs() / H3_TICKET_KEY_ROTATION_SECS
}

/// 次の世代が始まる時刻（ワーカーはこの時刻を過ぎたら `apply_h3_ticket_key` で入れ直す）
pub(super) fn h3_ticket_next_rotation(now: Instant) -> Instant {
    let origin = *H3_TICKET_ORIGIN.get_or_init(|| now);
    origin + Duration::from_secs(H3_TICKET_KEY_ROTATION_SECS * (h3_ticket_epoch(now) + 1))
}

/// `now` の世代の鍵を `quic_config` に入れる（その世代の鍵がまだ無ければ作る）
pub(super) fn apply_h3_ticket_key(quic_config: &mut Config, now: Instant) -> io::Result<()> {
    let epoch = h3_ticket_epoch(now);
    let key = {
        let mut slot = H3_TICKET_KEY.lock().unwrap_or_else(|e| e.into_inner());
        match *slot {
            // 遅れて気づいたワーカー（古い世代）も最新の鍵を使う
            Some((e, key)) if e >= epoch => key,
            _ => {
                let mut key = [0u8; 48];
                SystemRandom::new()
                    .fill(&mut key)
                    .map_err(|_| io::Error::other("failed to generate a session ticket key"))?;
                *slot = Some((epoch, key));
                key
            }
        }
    };
    quic_config
        .set_ticket_key(&key)
        .map_err(|e| io::Error::other(format!("HTTP/3 session ticket key: {e}")))
}

/// QUIC トランスポートパラメータを `Config` へ適用する（TLS 証明書設定とは独立、初回ロード・
/// リロード共通。F-136 でリロード時にも呼べるよう独立関数へ切り出した）。
fn configure_quic_transport(
    quic_config: &mut Config,
    config: &Http3ServerConfig,
) -> io::Result<()> {
    quic_config.set_max_idle_timeout(config.max_idle_timeout);
    quic_config.set_max_recv_udp_payload_size(config.max_udp_payload_size as usize);
    quic_config.set_max_send_udp_payload_size(config.max_udp_payload_size as usize);
    // 経路 MTU の探索: 1200 から始め、探索のパケットが届いた大きさまで上げる（UDP のソケットは DF。F-240）
    quic_config.discover_pmtu(config.discover_pmtu);
    quic_config.set_initial_max_data(config.initial_max_data);
    quic_config.set_initial_max_stream_data_bidi_local(config.initial_max_stream_data_bidi_local);
    quic_config.set_initial_max_stream_data_bidi_remote(config.initial_max_stream_data_bidi_remote);
    quic_config.set_initial_max_stream_data_uni(config.initial_max_stream_data_uni);
    quic_config.set_initial_max_streams_bidi(config.initial_max_streams_bidi);
    quic_config.set_initial_max_streams_uni(config.initial_max_streams_uni);
    quic_config.set_disable_active_migration(true);
    quic_config.enable_early_data();

    // F-124: 輻輳制御 / Pacing / HyStart++（quiche 低レベル Config API）
    let cc_name = config.cc_algorithm.trim();
    if let Err(e) = quic_config.set_cc_algorithm_name(cc_name) {
        warn!(
            "[HTTP/3] unknown cc_algorithm '{}': {}; falling back to cubic",
            cc_name, e
        );
        let _ = quic_config.set_cc_algorithm_name("cubic");
    }
    quic_config.enable_pacing(config.pacing);
    if let Some(rate) = config.max_pacing_rate {
        quic_config.set_max_pacing_rate(rate);
    }
    quic_config.enable_hystart(config.hystart);
    // F-306: 飛ばした番号は相手の受信の記録に穴として残り続けるので、既定では輻輳窓が伸びたときだけ飛ばす
    quic_config.set_pn_skip_policy(match config.skip_packet_numbers {
        crate::config::H3PnSkip::OnGrowth => quiche::PnSkipPolicy::OnCwndGrowth,
        crate::config::H3PnSkip::EveryRound => quiche::PnSkipPolicy::EveryRound,
        crate::config::H3PnSkip::Off => quiche::PnSkipPolicy::Off,
    });

    // HTTP/3 用の ALPN を設定
    quic_config
        .set_application_protos(h3::APPLICATION_PROTOCOL)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    Ok(())
}

/// 稼働中の `quiche::Config` の証明書・秘密鍵を差し替える（F-105 ホットリロード、F-136 で
/// capability mode 対応）。
///
/// - Linux: 既存 `Config` の内部 SSL_CTX に対して
///   `load_cert_chain_from_pem_file`/`load_priv_key_from_pem_file` を呼び直すだけで済む
///   （メモリ確保済みの他のトランスポートパラメータは無傷のまま）。**Linux 経路は無変更**。
/// - それ以外（非 Linux）: `with_boring_ssl_ctx_builder` は**新しい
///   `Config` を構築する** API であり、既存 `Config` の SSL_CTX だけを差し替えることは
///   できない。そのため `new_quic_config_with_certs` で新規 `Config` を作り、
///   `configure_quic_transport` で初回ロードと同じトランスポートパラメータを再適用した
///   うえで、`RefCell` の中身を丸ごと入れ替える（初回ロードとリロードで同じ in-memory
///   経路を通る）。
///
/// # ホットパス例外について（AGENTS.md）
/// 本処理はパース + memfd 書き込み/BoringSSL 初期化で数 ms ループをブロックするが、証明書更新は
/// 数ヶ月に 1 回の**コールドパス**であり、イベントループ先頭の世代ゲートで差分検知時のみ実行
/// される。ホットパス絶対規則の明示的な例外として許容する（既存接続は `quiche::accept` 時に
/// SSL_CTX から複製済みのため影響を受けず、以後の新規ハンドシェイクのみ新証明書を提示する）。
fn reload_quiche_certs(
    quic_config: &Rc<RefCell<Config>>,
    material: &crate::tls_reload::Http3CertMaterial,
    // Linux では未使用（既存 Config の SSL_CTX だけを差し替えるため）。
    // アンダースコア接頭辞はその場合の unused 警告抑制であり、それ以外では通常どおり使用する。
    _transport_config: &Http3ServerConfig,
) -> io::Result<()> {
    material.load_into(|cert_pem, key_pem| {
        #[cfg(target_os = "linux")]
        {
            let mut cfg = quic_config.borrow_mut();

            // 証明書チェーンを memfd 経由で差し替え。
            let (cert_memfd, cert_path) = create_memfd_for_pem("tls_cert_reload", cert_pem)?;
            cfg.load_cert_chain_from_pem_file(&cert_path).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("cert reload error (memfd): {}", e),
                )
            })?;
            // memfd はロード完了後ただちにクローズ（機密の滞留を避ける）。
            drop(cert_memfd);

            // 秘密鍵を memfd 経由で差し替え。
            let (key_memfd, key_path) = create_memfd_for_pem("tls_key_reload", key_pem)?;
            cfg.load_priv_key_from_pem_file(&key_path).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("key reload error (memfd): {}", e),
                )
            })?;
            drop(key_memfd);

            // F-312: `client_ca` の中身が変わっていれば足す（検証の設定は既存の SSL_CTX に残っている。最後の判定は
            // 差し替えた検証器が `client_ca` だけを信頼する）
            if let Some(auth) = crate::config::H3_CLIENT_AUTH.load_full() {
                load_client_ca(&mut cfg, &auth.ca_pem)?;
            }

            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            // F-136: capability mode / pledge+unveil 下でも動作する in-memory 経路。
            // 初回ロードと全く同じ手順で新規 Config を構築し、まるごと差し替える。
            let auth = crate::config::H3_CLIENT_AUTH.load_full();
            let mut new_cfg = new_quic_config_with_certs(
                cert_pem,
                key_pem,
                auth.as_deref().map(|a| a.ca_pem.as_slice()),
            )?;
            configure_quic_transport(&mut new_cfg, _transport_config)?;
            // F-314: 作り直した SSL_CTX にも暗号・チケットの数・共有のチケット鍵を入れる
            configure_quic_tls(&mut new_cfg, &_transport_config.tls)?;
            *quic_config.borrow_mut() = new_cfg;
            Ok(())
        }
    })
}

/// セキュアなバイト配列のゼロ化
///
/// メモリ上の機密データを安全にゼロ化します。
/// コンパイラによる最適化（デッドストア削除）を防ぐため、
/// volatile 書き込みを使用します。
fn secure_zero(data: &mut [u8]) {
    // volatile 書き込みで最適化を防止
    for byte in data.iter_mut() {
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    // メモリバリアで確実に書き込みを完了
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
}

/// HTTP/3 サーバー設定
#[derive(Clone)]
pub struct Http3ServerConfig {
    /// TLS 証明書パス（後方互換性のため残す、cert_pem優先）
    pub cert_path: String,
    /// TLS 秘密鍵パス（後方互換性のため残す、key_pem優先）
    pub key_path: String,
    /// TLS 証明書（PEM形式、事前読み込み済み）
    ///
    /// Landlock適用前に読み込まれた証明書バイト列。
    /// 設定されている場合、cert_pathより優先される。
    ///
    /// 注意: 使用後にセキュアにゼロ化されます。
    pub cert_pem: Option<Vec<u8>>,
    /// TLS 秘密鍵（PEM形式、事前読み込み済み）
    ///
    /// Landlock適用前に読み込まれた秘密鍵バイト列。
    /// 設定されている場合、key_pathより優先される。
    ///
    /// 注意: 使用後にセキュアにゼロ化されます。
    pub key_pem: Option<Vec<u8>>,
    /// 最大アイドルタイムアウト（ミリ秒）
    pub max_idle_timeout: u64,
    /// 最大 UDP ペイロードサイズ（経路 MTU の探索の上限）
    pub max_udp_payload_size: u64,
    /// 経路 MTU の探索（quiche `discover_pmtu`）
    pub discover_pmtu: bool,
    /// 初期最大データサイズ
    pub initial_max_data: u64,
    /// 初期最大ストリームデータサイズ（双方向）
    pub initial_max_stream_data_bidi_local: u64,
    /// 初期最大ストリームデータサイズ（双方向リモート）
    pub initial_max_stream_data_bidi_remote: u64,
    /// 初期最大ストリームデータサイズ（単方向）
    pub initial_max_stream_data_uni: u64,
    /// 初期最大双方向ストリーム数
    pub initial_max_streams_bidi: u64,
    /// 初期最大単方向ストリーム数
    pub initial_max_streams_uni: u64,
    /// GSO/GRO を有効化するかどうか（デフォルト: true。F-305）
    pub gso_gro_enabled: bool,
    /// QUIC 輻輳制御アルゴリズム名（quiche `set_cc_algorithm_name`）。デフォルト: `"cubic"`（v0.8.0）
    pub cc_algorithm: String,
    /// Packet Pacing を有効にするか（quiche `enable_pacing`）。デフォルト: true
    pub pacing: bool,
    /// 最大 pacing レート（バイト/秒）。`None` は制限なし
    pub max_pacing_rate: Option<u64>,
    /// HyStart++ を有効にするか（quiche `enable_hystart`）。デフォルト: true
    pub hystart: bool,
    /// 楽観的 ACK を見つけるためにパケット番号を飛ばす頻度（F-306）。デフォルト: 輻輳窓が 2 倍に伸びたときだけ
    pub skip_packet_numbers: crate::config::H3PnSkip,
    /// UDP mmsg / multishot バッチ幅（1..=128）。デフォルト: 64
    pub mmsg_batch_size: usize,
    /// reactor バックエンド専用: 1 イテレーションあたりに掻き出す UDP データグラム数の上限
    /// （`[http3] recv_drain_max`、1..=`H3_RECV_DRAIN_MAX_LIMIT`）。デフォルト: 1024（F-152、v0.8.0 で 64 から変更）
    pub recv_drain_max: usize,
    /// B-222: ワーカーごとの接続数の上限（0 は上限なし）。デフォルト: 10000
    pub max_connections: usize,
    /// B-222: ハンドシェイク中の接続がこの数に達したら Retry でアドレスを検証する（0 は常に）。デフォルト: 1000
    pub retry_threshold: usize,
    /// B-222: ハンドシェイクの期限（ミリ秒）。デフォルト: 10000
    pub handshake_timeout: u64,
    /// B-255: `SETTINGS_MAX_FIELD_SECTION_SIZE`（要求のヘッダの大きさの上限）。デフォルト: 65536
    pub max_field_section_size: u64,
    /// F-288: `SETTINGS_ENABLE_CONNECT_PROTOCOL` を広告して拡張 CONNECT（RFC 9220）を受けるか。デフォルト: false
    pub enable_connect_protocol: bool,
    /// F-314: `[tls]` の暗号・セッション再開（`configure_quic_tls`）
    pub tls: crate::config::H3TlsSettings,
}

/// B-255: `[http3] max_field_section_size` の既定（`[http2] max_header_list_size` と同じ）
pub const DEFAULT_MAX_FIELD_SECTION_SIZE: u64 = 65_536;

thread_local! {
    /// ワーカーの `[http3] max_field_section_size`（接続ごとの `h3::Config` に入れる）
    static H3_MAX_FIELD_SECTION_SIZE: Cell<u64> = const { Cell::new(DEFAULT_MAX_FIELD_SECTION_SIZE) };
    /// ワーカーの `[http3] enable_connect_protocol`（接続ごとの `h3::Config` と要求の検査に使う。F-288）
    static H3_EXTENDED_CONNECT: Cell<bool> = const { Cell::new(false) };
    /// ワーカーが受けているソケットのアドレス（Proxy-Wasm の `destination.address`。ワーカーのスレッドは 1 つのソケットを
    /// 受ける。B-562）
    #[cfg(feature = "wasm")]
    static H3_LOCAL_ADDR: Cell<Option<SocketAddr>> = const { Cell::new(None) };
}

/// ワーカーの起動時に受けているソケットのアドレスを入れる（B-562）
#[cfg(feature = "wasm")]
pub(crate) fn configure_local_addr(addr: SocketAddr) {
    H3_LOCAL_ADDR.with(|c| c.set(Some(addr)));
}

/// ワーカーが受けているソケットのアドレス（B-562。Wasm のルートの要求の属性）
#[cfg(feature = "wasm")]
pub(crate) fn worker_local_addr() -> Option<SocketAddr> {
    H3_LOCAL_ADDR.with(Cell::get)
}

/// ワーカーの起動時に `[http3] max_field_section_size` を入れる（B-255）。
pub(crate) fn configure_max_field_section_size(v: u64) {
    H3_MAX_FIELD_SECTION_SIZE.with(|c| c.set(v));
}

/// ワーカーの起動時に `[http3] enable_connect_protocol` を入れる（F-288）。
pub(crate) fn configure_extended_connect(on: bool) {
    H3_EXTENDED_CONNECT.with(|c| c.set(on));
}

impl Default for Http3ServerConfig {
    fn default() -> Self {
        Self {
            cert_path: String::new(),
            key_path: String::new(),
            cert_pem: None,
            key_pem: None,
            max_idle_timeout: 30000,
            max_udp_payload_size: 1452,
            discover_pmtu: true,
            initial_max_data: 10_000_000,
            initial_max_stream_data_bidi_local: 1_000_000,
            initial_max_stream_data_bidi_remote: 1_000_000,
            initial_max_stream_data_uni: 1_000_000,
            initial_max_streams_bidi: 100,
            initial_max_streams_uni: 100,
            gso_gro_enabled: true,
            cc_algorithm: "cubic".to_string(),
            pacing: true,
            max_pacing_rate: None,
            hystart: true,
            skip_packet_numbers: crate::config::H3PnSkip::default(),
            mmsg_batch_size: crate::udp::socket::MMSG_BATCH_DEFAULT,
            recv_drain_max: H3_RECV_DRAIN_MAX_DEFAULT,
            max_connections: admission::DEFAULT_MAX_CONNECTIONS,
            retry_threshold: admission::DEFAULT_RETRY_THRESHOLD,
            handshake_timeout: admission::DEFAULT_HANDSHAKE_TIMEOUT_MS,
            max_field_section_size: DEFAULT_MAX_FIELD_SECTION_SIZE,
            enable_connect_protocol: false,
            tls: crate::config::H3TlsSettings::default(),
        }
    }
}

/// リクエスト 1 件のストリーミング状態（メインループ側、F-32）。
///
/// バックエンドタスクとはチャネル経由で接続される。本構造体はメインループのみが
/// 触り、`drive_proxy_stream` がフロー制御に従って `send_response`/`send_body`/`recv_body`
/// を駆動する。
struct ProxyStream {
    // ---- レスポンス方向（バックエンドタスク → メインループ） ----
    /// レスポンス断片の受信端。
    resp_rx: crate::http3_stream::RespReceiver,
    /// `send_response`（head）送出済みか。
    resp_started: bool,
    /// StreamBlocked で送出保留中の head（次回 drive で再送。最初の fin・`server` の扱いも持つ。B-618）。メインループが
    /// 代わりに返す決まった応答（413・502・504）の head もここに載せて送る（B-617）。
    head_pending: Option<HeadPending>,
    /// フロー制御で部分送信になったボディ断片か、ファイルから送っている本文の続き（F-408）
    body_pending: BodyPending,
    /// レスポンス終端（EOF）を受信し、fin 送出が必要（フロー制御で保留中）。
    need_fin: bool,
    /// レスポンス fin 送出済み（= レスポンス完了）。
    resp_fin_sent: bool,
    /// クライアントへ送った応答の見出しのステータス（0 = 送っていない）。見出しを quiche へ渡したとき（`resp_started` と
    /// 同時）に、タスクの応答の見出しでも、メインループが代わりに返した 413・502・504 でも記す（B-588・B-617。
    /// アクセスログ・メトリクスの記録が使う）
    resp_status: u16,
    /// StreamBlocked で送出保留中の trailers（gRPC。B-97）。
    #[cfg(any(feature = "grpc", feature = "handler"))]
    trailers_pending: Option<crate::http3_stream::RespHeaders>,

    // ---- リクエスト方向（メインループ → バックエンドタスク） ----
    /// リクエストボディ断片の送信端（クライアント END_STREAM で None にして EOF 伝播）。
    req_tx: Option<crate::http3_stream::Sender<Bytes>>,
    /// チャネルへ未投入のボディ（初回バッチ分／満杯時の溢れ）。
    req_pending: VecDeque<Bytes>,
    /// quiche にリクエストボディの読み取り可能データがある（Data イベントで true）。
    req_readable: bool,
    /// クライアント END_STREAM（Finished）受信済み。
    req_eof_seen: bool,
    /// 受信済みリクエストボディ累計（`max_request_body_size` 強制用）。
    req_bytes_total: u64,
    /// 許容リクエストボディ上限（0 = 無制限）。
    max_request_body: u64,
    /// ボディ上限超過（413 + ストリームリセット）。
    req_too_large: bool,
    /// `content-length` の値（受け取った本文の長さと照らし合わせる。超えたら・本文の終わりで合わなければ
    /// H3_MESSAGE_ERROR。B-556）
    req_declared: Option<u64>,
    /// `[route.traffic.cors]` の実際の応答に足すヘッダ（F-273。ストリーミング経路だけ。バッファ経路は
    /// `H3BufferedTask` が head を送るときに足す）
    cors: Option<std::sync::Arc<crate::route_cors::CorsActual>>,
    /// `add_response_headers`・`remove_response_headers`（B-267。ストリーミング経路だけ）
    resp_policy: Option<std::sync::Arc<SecurityConfig>>,
    /// 本文の受信の見張り（B-274。本文の続きを待つ間だけ Some）
    recv_watch: Option<RecvWatch>,
    /// 応答を送れない状態（`head_pending`・`body_pending`・`need_fin`・`trailers_pending`）の見張り（B-487）
    send_watch: crate::l7::SendStallWatch,
    /// 本文を待たずに中継する要求（`Decision::Stream`）のアクセスログの材料（アクセスログかメトリクスが有効なときだけ
    /// Some。ほかの経路の要求は自分のタスクが記録するので None）。ストリームを表から外すときに `log_streamed_request` が
    /// 1 回記録する（B-588）
    log: Option<StreamedLog>,
    /// 要求の側のリセットを pump が見つけた（本文の送り手は `finish` せずに捨て済み）。`drive_proxy_streams` がリセットの
    /// イベントと同じく `end_reset_request` で終える（B-648）
    req_reset: bool,
    /// 要求の優先度（RFC 9218 の `priority` ヘッダ・PRIORITY_UPDATE。形は [`H3_PRIORITY_DEFAULT`]）。応答の見出しの送り方と、
    /// `drive_proxy_streams` が駆動する順（urgency の回）を決める。表にある間に変えるのは
    /// `Http3Handler::apply_priority_updates` だけ（接続の urgency ごとの数 `PrioLevels` と一緒に変える。F-360）
    prio: u8,
    /// メインループが代わりに返す決まった応答（413・502・504）を載せた。応答を送り終えるまで内部の urgency 0 の回で
    /// 駆動する（要求の urgency に関わらず先に送る。F-360）
    canned: bool,
    /// 上流との往復をしうるタスクの応答（本文を待たずに中継する要求・溜める要求）。表にある間、1 秒ごとの見回りが上流の
    /// 待ちの期限を確かめる（B-901。ネイティブハンドラ・トンネルは偽）
    upstream: bool,
    /// 長い本文の列（[`LongStreams`]）の順で駆動する、ファイル以外の応答（B-938）
    in_turn: bool,
    /// 優先度の信号の無い長い本文で、quiche のストリームをまだ incremental にしていない（B-938）
    unshared: bool,
}

impl ProxyStream {
    fn new(
        resp_rx: crate::http3_stream::RespReceiver,
        req_tx: crate::http3_stream::Sender<Bytes>,
        has_body: bool,
        max_request_body: u64,
    ) -> Self {
        Self {
            resp_rx,
            resp_started: false,
            head_pending: None,
            body_pending: BodyPending::None,
            need_fin: false,
            resp_fin_sent: false,
            resp_status: 0,
            #[cfg(any(feature = "grpc", feature = "handler"))]
            trailers_pending: None,
            req_tx: Some(req_tx),
            req_pending: VecDeque::new(),
            req_readable: false,
            req_eof_seen: !has_body,
            req_bytes_total: 0,
            max_request_body,
            req_too_large: false,
            req_declared: None,
            cors: None,
            resp_policy: None,
            recv_watch: None,
            send_watch: crate::l7::SendStallWatch::new(),
            log: None,
            req_reset: false,
            prio: H3_PRIORITY_DEFAULT,
            canned: false,
            upstream: false,
            in_turn: false,
            unshared: false,
        }
    }

    /// 見出しと同じ束で届いていた本文（`stream_bodies`）を取り込む。ルートの本文の上限を超えていたら
    /// 413 にする印を立てて `false` を返す（呼び出し側はバックエンドを起動しない。応答は
    /// `drive_response_flush` が 413 を返す）。
    ///
    /// B-362: 上限の検査は pump の `recv_body` の後にしかなく、本文の全量が見出しと同じ束で届くと
    /// Content-Length の無い要求は上限を素通りして上流へ送られていた。
    ///
    /// B-556: 本文が `content-length` より長い・本文の無い（HEADERS で終わった）要求の長さが `content-length` と合わない
    /// ときは、ストリームを H3_MESSAGE_ERROR で閉じて `false` を返す（[`Self::reject_body_length`]）。
    fn take_first_body(
        &mut self,
        conn: &mut H3Conn,
        stream_id: u64,
        body: Option<BytesMut>,
    ) -> bool {
        let body = body.filter(|b| !b.is_empty());
        let len = body.as_ref().map_or(0, |b| b.len() as u64);
        if self
            .req_declared
            .is_some_and(|n| len > n || (self.req_eof_seen && len != n))
        {
            self.req_bytes_total += len;
            self.reject_body_length(conn, stream_id);
            return false;
        }
        let Some(body) = body else {
            return true;
        };
        self.req_bytes_total += body.len() as u64;
        if self.max_request_body > 0 && self.req_bytes_total > self.max_request_body {
            self.req_too_large = true;
            self.req_tx = None;
            // 残りの送信を止めてもらう（RFC 9114 §4.1.1 の H3_NO_ERROR）
            let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Read, H3_NO_ERROR_CODE);
            return false;
        }
        self.req_pending.push_back(body.freeze());
        true
    }

    /// B-556: 受け取った本文の長さが `content-length` と合わない（超えた・本文の終わりで足りない）要求（RFC 9114
    /// §4.1.2 の malformed）。このストリームを H3_MESSAGE_ERROR で両方向とも閉じ（接続は続く）、上流への本文は終わりを
    /// 送らずに切る（チャネルを `finish` せずに捨てる。B-277）。応答は送らず、`drive_proxy_stream` が終わった
    /// ストリームとして除く
    fn reject_body_length(&mut self, conn: &mut H3Conn, stream_id: u64) {
        debug!(
            "[HTTP/3] request body length {} does not match content-length {:?} on stream {}",
            self.req_bytes_total, self.req_declared, stream_id
        );
        let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Read, H3_MESSAGE_ERROR);
        let _ = conn.stream_shutdown(stream_id, quiche::Shutdown::Write, H3_MESSAGE_ERROR);
        self.req_tx = None;
        self.req_pending.clear();
        self.req_readable = false;
        self.head_pending = None;
        self.body_pending = BodyPending::None;
        self.need_fin = false;
        self.resp_fin_sent = true;
    }

    /// 応答の続きをフロー制御・輻輳で送れずに保留している（B-487 の見張りの対象）
    fn send_blocked(&self) -> bool {
        #[cfg(any(feature = "grpc", feature = "handler"))]
        if self.trailers_pending.is_some() {
            return true;
        }
        self.head_pending.is_some() || self.body_pending.is_some() || self.need_fin
    }

    /// B-938: 帯域を同じ urgency のほかの長い本文と分け合う応答か（incremental の信号が在るか、信号が無い）
    #[inline]
    fn shares(&self) -> bool {
        self.prio == H3_PRIORITY_DEFAULT || self.prio & H3_PRIORITY_INCREMENTAL != 0
    }

    /// B-938: 送れる量が尽きて残った本文（`body_pending`）を持つ応答の本文が長いか。長さが分からない応答は、残りと
    /// 送った量の合計がしきい値を超えた所で長い本文になる
    #[inline]
    fn long_body(&self) -> bool {
        let BodyPending::Bytes(buf, off, _) = &self.body_pending else {
            return false;
        };
        self.send_watch.sent + (buf.len() - off) as u64 > LONG_SENT
            || self.resp_rx.side().long_body()
    }

    /// F-360: このストリームを丸ごと駆動する urgency の回（`drive_proxy_streams` が urgency ごとに回すとき）。決まった応答は内部の
    /// urgency 0、ほかは要求の urgency
    #[inline]
    fn drive_level(&self) -> u8 {
        if self.canned {
            0
        } else {
            self.prio & H3_PRIORITY_URGENCY
        }
    }

    /// F-360: 内部の urgency 0 の仕事（送り直しを待つ見出し・決まった応答）が残る
    #[inline]
    fn server_urgent(&self) -> bool {
        self.canned || self.head_pending.is_some()
    }

    /// B-97: バッファ経路の要求（本文は受信済み）。要求方向は最初から閉じている。
    fn new_buffered(resp_rx: crate::http3_stream::RespReceiver) -> Self {
        Self {
            resp_rx,
            resp_started: false,
            head_pending: None,
            body_pending: BodyPending::None,
            need_fin: false,
            resp_fin_sent: false,
            resp_status: 0,
            #[cfg(any(feature = "grpc", feature = "handler"))]
            trailers_pending: None,
            req_tx: None,
            req_pending: VecDeque::new(),
            req_readable: false,
            req_eof_seen: true,
            req_bytes_total: 0,
            max_request_body: 0,
            req_too_large: false,
            req_declared: None,
            cors: None,
            resp_policy: None,
            recv_watch: None,
            send_watch: crate::l7::SendStallWatch::new(),
            log: None,
            req_reset: false,
            prio: H3_PRIORITY_DEFAULT,
            canned: false,
            upstream: true,
            in_turn: false,
            unshared: false,
        }
    }
}

/// B-487: 応答を送れないストリームが、自分のクレジットではなく接続のクレジット（MAX_DATA と輻輳窓）を待っているか。
/// 接続のクレジットが無ければ quiche の `writable` は空（見回り 1 回につき 1 度だけ見て `conn_limited` に置く）。
/// クレジットがあるのに送れないストリームは、自分の MAX_STREAM_DATA を待っている（`stream_capacity` が 0）
fn waits_conn_credit(conn: &mut H3Conn, conn_limited: &mut Option<bool>, id: u64) -> bool {
    *conn_limited.get_or_insert_with(|| conn.writable().next().is_none())
        || conn.stream_capacity(id).unwrap_or(0) > 0
}

/// クライアントが STOP_SENDING で応答の受け取りをやめたストリームか（B-901）
#[cold]
fn response_stopped(conn: &mut H3Conn, stream_id: u64) -> bool {
    matches!(
        conn.stream_capacity(stream_id),
        Err(quiche::Error::StreamStopped(_))
    )
}

/// B-648: quiche の `poll` が Finished として返したストリームが、本当はリセットされていないか。DATA フレームの途中で
/// リセットが届くと、quiche の受信の側はストリームを「終わった」に見せ（`RecvBuf::reset` が終わりの位置を置く）、
/// `poll` は Data の後に Finished を返す（`poll` の最初の Finished の取り出しはリセットを確かめない。2 つ目の取り出しが
/// するのと同じ確かめ方をここでする）。読めるストリームだけを空の読み取りで確かめる（普通の終わりは読めるデータが
/// 無いので `stream_readable` の 1 回の検索で済む）
fn request_reset_pending(conn: &mut H3Conn, stream_id: u64) -> bool {
    conn.stream_readable(stream_id)
        && matches!(
            conn.stream_recv(stream_id, &mut []),
            Err(quiche::Error::StreamReset(_))
        )
}

/// バッファリング（非ストリーミング）経路の保留リクエスト（F-32）。
///
/// ストリーミング非適格なリクエストは END_STREAM 受信まで `stream_bodies` にボディを
/// 蓄積し、完了時にバッファ経路の要求タスク（B-97: `H3BufferedTask`）を起動する。
struct BufferedReq {
    /// リクエストヘッダ（所有）。
    headers: Vec<h3::Header>,
    /// END_STREAM 受信済み（= 処理可能）。
    end: bool,
    /// `content-length` の値（本文の終わりで受け取った長さと照らし合わせる。B-556）
    declared: Option<u64>,
    /// 本文の受信の見張り（B-274）
    recv_watch: Option<RecvWatch>,
    /// 応答を送れない状態で打ち切るまでの秒数（`buffering = "full"` のルートの `client_write_timeout_secs`。
    /// None は既定の `WRITE_TIMEOUT`。B-487）
    send_timeout: Option<u64>,
    /// 要求のトレーラ（Proxy-Wasm の `on_http_request_trailers` に渡す。上流へは送らない。F-313）
    #[cfg(feature = "wasm")]
    trailers: Vec<h3::Header>,
    /// `classify` が引いたルート（F-324）と、そのルートで検査を済ませたならその印・キャッシュの結果（F-257・B-553）
    routed: Option<ClassifiedRoute>,
    /// 要求の優先度（RFC 9218。`priority` ヘッダか PRIORITY_UPDATE。`ProxyStream` へ渡す。F-360）
    prio: u8,
}

/// HTTP/3 の要求ヘッダ（疑似ヘッダを除く）を (名前, 値) の組で読む（キャッシュの判定へ渡す。F-257）
#[inline]
pub(super) fn h3_header_pairs(
    headers: &[h3::Header],
) -> impl Iterator<Item = (&[u8], &[u8])> + Clone {
    headers
        .iter()
        .filter(|h| !h.name().starts_with(b":"))
        .map(|h| (h.name(), h.value()))
}

/// 分類前に届いたストリームのトレーラを取り出す（無ければ空。F-313）。
#[cfg(feature = "wasm")]
fn take_unclassified_trailers(
    pending: &mut Vec<(u64, Vec<h3::Header>)>,
    stream_id: u64,
) -> Vec<h3::Header> {
    match pending.iter().position(|(id, _)| *id == stream_id) {
        Some(i) => pending.swap_remove(i).1,
        None => Vec::new(),
    }
}

/// メインループの `select_biased!` 受信結果（F-32）。
enum RecvOutcome {
    /// UDP パケット受信（GRO 集約結果）。
    Packet(io::Result<crate::udp::socket::GroRecvResult>),
    /// バックエンドタスクからの起床通知。
    Notified,
    /// タイムアウトティック。
    Timeout,
}

/// `classify` の判定結果。
///
/// `classify` の戻り値として生成後に即座に `match` される一時スタック値であり、コレクション
/// へ格納しない。`Stream` の中身を `Box` 化するとリクエストごとにヒープ確保が増えゼロ
/// アロケーション原則に反するため、サイズ差は許容する（large_enum_variant を allow）。
#[allow(clippy::large_enum_variant)]
enum Decision {
    /// ストリーミング適格 → バックエンドタスクを spawn。
    Stream(crate::http3_stream::BackendTaskParams),
    /// 要求本文をストリーミングで受けるネイティブハンドラ（gRPC の双方向等。F-209 #5）→ ハンドラのタスクを spawn。
    #[cfg(feature = "handler")]
    StreamHandler(Box<H3HandlerStream>),
    /// 非適格 → バッファ経路（`handle_request`）。
    Buffer,
    /// classify が即時応答済み（セキュリティ拒否など）。
    Handled,
    /// 拡張 CONNECT（WebSocket over HTTP/3。F-288）→ 中継のタスクを spawn（ルーティング・検査はタスクが行う）。
    Tunnel(Box<crate::proxy::ws_tunnel::TunnelRequest>),
}

/// B-43: StreamBlocked で保留した静的応答。head が Some の間はヘッダ未送出。
///
/// 従来は `(body, written)` のみを保存しており、HEADERS が StreamBlocked に
/// なった際にヘッダ未送出のままボディだけ保存 → 再送で `send_body()` を先に
/// 呼び quiche h3 が `FrameUnexpected` を返す不具合があった。head を持たせ、
/// 再送側でヘッダ→ボディの順序を守れるようにする。
struct PartialResponse {
    /// 未送出のレスポンスヘッダ。Some の間はまだ HEADERS を送っていない。
    head: Option<Vec<h3::Header>>,
    /// ボディ。空 = ヘッダのみ応答（リダイレクト等）。
    body: Vec<u8>,
    /// 送信済みボディバイト数。
    written: usize,
    /// 送れない状態の見張り（B-487。保留している間だけある応答なので常に見る）
    send_watch: crate::l7::SendStallWatch,
    /// 要求の優先度（RFC 9218。形は [`H3_PRIORITY_DEFAULT`]。見出しを送るときに使う。F-360）
    prio: u8,
}

/// `Http3Handler::handle_sendfile` の引数まとめ。
///
/// F-132: WASM モジュールリストを渡す引数が増えたことで `clippy::too_many_arguments`
/// に抵触するため、理由なし `#[allow]` を増やす代わりに構造体へまとめた。
struct SendFileRequest<'a> {
    /// ルートのハンドル（B-621。要求はこのハンドルの下だけを開く）
    root: &'a cache::RootBinding,
    is_dir: bool,
    index_file: Option<&'a str>,
    req_path: &'a [u8],
    prefix: &'a [u8],
    security: &'a SecurityConfig,
    /// 圧縮設定（F-169: HTTP/3 専用設定を解決済みのもの。h2 の `h2_sendfile` と同様、
    /// 呼び出し元が `resolve_http3_compression_config` で解決してから渡す）。
    compression: &'a CompressionConfig,
    /// 静的配信が見る要求ヘッダ（HEAD・Range・条件付き要求・Accept-Encoding）
    sreq: crate::static_response::StaticRequest<'a>,
    /// OpenFileCache 設定（ルーティングごとの上書き、F-146 で is_dir 判定にも使用）
    open_file_cache_config: Option<&'a cache::OpenFileCacheConfig>,
    /// 静的コンテンツキャッシュ設定（F-146、ルーティングごとの上書き）
    static_file_cache_config: Option<&'a cache::StaticContentCacheRouteConfig>,
    /// 事前圧縮した兄弟ファイル（F-294）
    precompressed: crate::config::Precompressed,
    #[cfg(feature = "wasm")]
    wasm_modules: Option<&'a crate::wasm_plugin_config::WasmModules>,
}

/// QUIC ストリーム ID をキーにするマップ用の軽量ハッシャ（乗算ハッシュ 1 回）。
///
/// 既定の SipHash はストリームごとの挿入・検索・削除のたびに走り、HTTP/3 の小さい応答では
/// プロファイル上位に出ていた。ストリーム ID は QUIC の規約上ピアが任意に散らせない
/// （低い ID から順に開く必要があり、同時数は max_streams で制限される）ため、
/// HashDoS 耐性の強いハッシャは不要。
#[derive(Default, Clone, Copy)]
struct StreamIdHasher(u64);

impl std::hash::Hasher for StreamIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ b as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// 応答の本文を quiche の送信バッファへコピーせずに渡すためのバッファの作り方（v0.8.0）。
///
/// quiche の既定（`DefaultBufFactory`）は `send_body` のたびに本文を新しい確保へコピーする。本文は
/// 静的配信のキャッシュや上流の受信バッファの `Bytes` なので、参照カウントのまま渡す
/// （`h3::Connection::send_body_zc`）。quiche は ACK まで保持して再送にも使う。スライスで渡される
/// 経路（ヘッダのフレーム・エラー応答の短い本文）は `buf_from_slice` で 1 回コピーする（既定と同じ）。
#[derive(Clone, Debug, Default)]
pub(crate) struct ZcFactory;

/// [`ZcFactory`] のバッファ（`Bytes` の薄い包み）。
#[derive(Clone, Debug)]
pub(crate) struct ZcBuf(Bytes);

impl AsRef<[u8]> for ZcBuf {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl quiche::BufFactory for ZcFactory {
    type Buf = ZcBuf;

    #[inline]
    fn buf_from_slice(buf: &[u8]) -> ZcBuf {
        ZcBuf(Bytes::copy_from_slice(buf))
    }
}

impl quiche::BufSplit for ZcBuf {
    /// 先頭 `at` バイトを残し、残りを返す（`Bytes::split_off` は参照カウントだけでコピーしない）。
    #[inline]
    fn split_at(&mut self, at: usize) -> Self {
        ZcBuf(self.0.split_off(at))
    }
}

/// HTTP/3 の QUIC 接続（本文をコピーせずに送る [`ZcFactory`] 版）。
pub(crate) type H3Conn = quiche::Connection<ZcFactory>;

type StreamIdHasherBuilder = std::hash::BuildHasherDefault<StreamIdHasher>;
type StreamMap<V> = HashMap<u64, V, StreamIdHasherBuilder>;

/// F-360: quiche が HTTP/3 の urgency（0〜7）をストリームの優先度へ写すときに足す値（vendoring の quiche の `h3` の
/// 非公開の `PRIORITY_URGENCY_OFFSET`。`send_response_with_priority` が使う）。見出しを送った後に届いた PRIORITY_UPDATE は
/// veil が `stream_priority` へ自分で写す（[`set_stream_priority`]）。quiche の値とずれないことは試験
/// `f360_urgency_offset_matches_quiche` が見る（quiche の写し方が変わると落ちる）
const H3_URGENCY_OFFSET: u8 = 124;

/// F-360: 見出しを送った後のストリームの優先度を変える（PRIORITY_UPDATE。RFC 9218 §7）。写し方は quiche の
/// `send_response_with_priority` と同じ（urgency + [`H3_URGENCY_OFFSET`]、incremental はそのまま）
fn set_stream_priority(conn: &mut H3Conn, stream_id: u64, prio: u8) {
    let _ = conn.stream_priority(
        stream_id,
        H3_URGENCY_OFFSET + (prio & H3_PRIORITY_URGENCY),
        prio & H3_PRIORITY_INCREMENTAL != 0,
    );
}

/// F-360: 接続の `proxy_streams` の要求のうち、優先度の信号を送った（優先度のバイトが [`H3_PRIORITY_DEFAULT`] でない）
/// ものを urgency（RFC 9218 §4.1）ごとに数えたもの。`drive_proxy_streams` が、urgency が 1 つだけなら表を 1 回回し
/// （以前と同じ）、2 つ以上なら urgency の小さい順に回すのに使う（[`PrioLevels::passes`]）。信号の無い要求（urgency 3）は
/// 数えない（表のストリームの数との差で分かる）: 信号を送らない接続の要求ごとの費用を、表へ入れる・外すときの比較
/// 1 回と駆動の比較 1 回にする。数はストリームを表へ入れる・外す・PRIORITY_UPDATE で変えるときだけ動かす
/// （`Http3Handler::insert_proxy_stream`・`remove_proxy_stream`・`apply_priority_updates`）
#[derive(Default)]
struct PrioLevels {
    /// 信号を送った要求の urgency ごとの数
    count: [u32; 8],
    /// 信号を送った要求の数（`count` の合計）
    signalled: u32,
    /// 下位 8 ビット: 数が 0 でない urgency（`count`）。[`PRIO_URGENT_WORK`]: 内部の urgency 0 の仕事（送り直しを待つ
    /// 見出し・決まった応答）を残すストリームがあるかもしれない。0 なら表を 1 回回す（信号を送らない接続は普通いつも）
    bits: u16,
    /// 長い本文を送っているストリーム（F-408・B-938）
    long: LongStreams,
}

/// F-408・B-938: [`PrioLevels::bits`] の、長い本文を送っているストリーム（[`LongStreams`]）が表に在るビット。立つ間は
/// urgency ごとに回す駆動（`drive_proxy_streams_by_urgency`）が送る。在らない接続の駆動は変わらない（`bits` が 0 かの比較は
/// F-360 のまま）
const PRIO_LONG: u16 = 1 << 9;

/// F-360: [`PrioLevels::bits`] の、内部の urgency 0 の仕事が残っているかもしれないビット。
///
/// 立てるのは仕事を作った所（`streaming::drive_response_flush` が上流の見出しを送り直しに載せたとき・
/// `streaming::park_simple_h3_error` が決まった応答を載せたとき）と、urgency ごとに回す駆動
/// （`drive_proxy_streams_by_urgency`。回す前に下ろし、送れないまま仕事を残したストリームを見て立て直す）。表を 1 回回す
/// 駆動はストリームごとに見ない。そのため次が成り立つ: 表を 1 回回す駆動が始まるとき、表のどのストリームも、前の駆動
/// までに作った内部の urgency 0 の仕事を残していない（残していれば、作った所か数え直しが印を立て、この駆動は urgency
/// ごとに回す）。この駆動の中で作った仕事は作った所が印を立て、次の駆動が urgency ごとに回す（試験のビルドでは
/// `drive_proxy_streams` の `debug_assert!` が確かめる）
const PRIO_URGENT_WORK: u16 = 1 << 8;

impl PrioLevels {
    #[inline]
    fn add(&mut self, prio: u8) {
        if prio != H3_PRIORITY_DEFAULT {
            self.add_signalled(prio);
        }
    }

    #[cold]
    #[inline(never)]
    fn add_signalled(&mut self, prio: u8) {
        let u = prio & H3_PRIORITY_URGENCY;
        self.count[usize::from(u)] += 1;
        self.signalled += 1;
        self.bits |= 1 << u;
    }

    #[inline]
    fn sub(&mut self, prio: u8) {
        if prio != H3_PRIORITY_DEFAULT {
            self.sub_signalled(prio);
        }
    }

    #[cold]
    #[inline(never)]
    fn sub_signalled(&mut self, prio: u8) {
        let u = prio & H3_PRIORITY_URGENCY;
        let c = &mut self.count[usize::from(u)];
        *c -= 1;
        self.signalled -= 1;
        if *c == 0 {
            self.bits &= !(1 << u);
        }
    }

    /// 数が 0 でない urgency のビット（信号を送った要求だけ）
    #[cfg(test)]
    fn mask(&self) -> u8 {
        self.bits as u8
    }

    #[inline]
    fn urgent(&self) -> bool {
        self.bits & PRIO_URGENT_WORK != 0
    }

    #[inline]
    fn set_urgent(&mut self, urgent: bool) {
        if urgent {
            self.bits |= PRIO_URGENT_WORK;
        } else {
            self.bits &= !PRIO_URGENT_WORK;
        }
    }

    /// 駆動で回す urgency のビット（小さい順に 1 回ずつ。ビット 0 はいつも立つ）。0 なら表を 1 回回すだけでよい（要求の
    /// urgency が 1 つ以下で、内部の urgency 0 の仕事も無い）。`streams` は表のストリームの数（信号の無い要求の有無を
    /// 知るため）
    #[inline]
    fn passes(&self, streams: usize) -> u8 {
        if self.bits == 0 {
            return 0;
        }
        self.passes_slow(streams)
    }

    #[cold]
    #[inline(never)]
    fn passes_slow(&self, streams: usize) -> u8 {
        let mut levels = self.bits as u8;
        if streams > self.signalled as usize {
            // 信号の無い要求（urgency 3）
            levels |= 1 << H3_PRIORITY_DEFAULT;
        }
        if !self.urgent() && levels & levels.wrapping_sub(1) == 0 {
            0
        } else {
            levels | 1
        }
    }
}

/// HTTP/3 コネクションハンドラー
///
/// `quiche::Connection`（[`H3Conn`]）と h3::Connection をセットで保持し、
/// コネクションの寿命の間、同一のインスタンスを維持します。
///
/// HTTP/1.1と同等のルーティング・セキュリティ・プロキシ機能をサポート。
struct Http3Handler {
    /// QUIC コネクション
    conn: H3Conn,
    /// HTTP/3 コネクション (確立後に Some)
    h3_conn: Option<h3::Connection>,
    /// リモートアドレス
    peer_addr: SocketAddr,
    /// 部分的なレスポンス（ストリーム ID → 保留中の応答。B-43 で head を保持）
    partial_responses: StreamMap<PartialResponse>,
    /// クライアント IP アドレス（F-168 P3: `to_string()` のヒープ確保を排除するスタックバッファ）
    client_ip: crate::http_utils::IpStr,
    /// ストリーミングプロキシ中のストリーム（F-32）。
    proxy_streams: StreamMap<ProxyStream>,
    /// バッファ経路の保留リクエスト（F-32）。
    buffered_reqs: StreamMap<BufferedReq>,
    /// ストリームごとのリクエストボディ蓄積（バッファ経路 + ストリーミング初回バッチ）。
    stream_bodies: StreamMap<BytesMut>,
    /// バックエンドタスク → メインループの起床通知（F-32）。F-151 で per-connection 化
    /// （`ConnWaker`）し、`notify()` 前に自 cid を共有起床キューへ積むようにした。
    notify: crate::http3_stream::ConnWaker,
    /// バックエンドタスクのスポーナ（F-46: 型付きタスクプール。ワーカースレッドで共有）。
    backend_spawner: crate::http3_stream::BackendSpawner,
    /// B-97: 起動待ちのバッファ経路の要求。メインループがワーカーのタスクのプールのスロットの中で作って
    /// 即座に 1 回 poll する（`process_h3_events` の後、`drive_proxy_streams` の前。F-324）。
    /// 容量を保持したまま使い回す（要求ごとの確保なし）。
    new_buffered: Vec<(H3BufferedTask, Vec<h3::Header>, Bytes)>,
    /// 見出しと同じ束で届き、まだ分類していないストリームの要求のトレーラ（分類の後にバッファ経路の要求へ移し、
    /// ほかは捨てる。トレーラが無ければ確保しない。F-313）
    #[cfg(feature = "wasm")]
    unclassified_trailers: Vec<(u64, Vec<h3::Header>)>,
    /// F-99: QUIC 接続ゲージ（Drop で自動 dec。ホットパス無アロケーション）
    _conn_metric: Http3ActiveConnGuard,
    /// F-99: メトリクス計上中のリクエストストリーム ID（open/close の二重計上防止）
    metric_open_streams: HashSet<u64, StreamIdHasherBuilder>,
    /// F-151: ダーティ集合への多重登録防止フラグ。`true` の間はメインループの
    /// `dirty_queue` に既に自 cid が積まれている。
    dirty: bool,
    /// F-151: タイマーヒープへ最後に登録した期限。ヒープ pop 時にこの値と一致する
    /// エントリだけを有効とみなす（遅延削除。期限更新後の古いエントリは無視して捨てる）。
    timer_deadline: Option<Instant>,
    /// F-151（レビュー修正）: 自接続 ID の共有ハンドル。ダーティキュー/タイマーヒープ/
    /// 送出対象リストへ渡す際は `key.clone()`（`Rc::clone`、参照カウント +1 のみ）で済ませ、
    /// `ConnectionId` 本体（内部 `Vec<u8>`）のディープコピーをホットパスから排除する。
    key: crate::http3_stream::ConnKey,
    /// F-168 P3: `process_h3_events` の新規 Headers 一時収集バッファ（再利用）。
    /// リクエストごとの `Vec` 確保をなくすため、`process_h3_events` が `mem::take` で
    /// 借り出して使い、末尾で `clear()` してから本フィールドへ戻す。
    /// 要素は (ストリーム ID, ヘッダ, 本文が続くか, `content-length` の値。B-556)
    ev_new_headers: Vec<(u64, Vec<h3::Header>, bool, Option<u64>)>,
    /// F-168 P3: `process_h3_events` の Finished ストリーム ID 一時収集バッファ（再利用）。
    /// 用法は `ev_new_headers` と同じ。
    ev_finished: Vec<u64>,
    /// F-168 P3: `process_h3_events` の Reset ストリーム ID 一時収集バッファ（再利用）。
    /// 用法は `ev_new_headers` と同じ。
    ev_reset: Vec<u64>,
    /// `process_h3_events` の本文まで揃ったバッファ経路の要求と、`drive_proxy_streams` の送り終えたストリームの
    /// ID の一時収集バッファ（再利用。用法は `ev_new_headers` と同じ。F-324: 以前は束ごとに `Vec` を確保していた）
    ev_done: Vec<u64>,
    /// F-187: 受け付けた要求ストリーム ID の最大値 + 4（GOAWAY で「ここまでは処理する」と伝える値）。
    next_req_stream: u64,
    /// F-187: 送った GOAWAY の ID。これ以上の ID の新しい要求は H3_REQUEST_REJECTED で断る。
    goaway_id: Option<u64>,
    /// F-187: graceful shutdown で CONNECTION_CLOSE を出した。
    shutdown_closed: bool,
    /// B-222: ハンドシェイク中（確立前）の印。確立で外し、期限を過ぎたら接続を捨てる。
    handshake: Option<admission::HandshakeSlot>,
    /// `classify` が解決したルートの `client_body_timeout_secs`（ルートが無ければ 0。B-274）
    classify_body_timeout: u64,
    /// `classify` がバッファ経路にした `buffering = "full"` のルートの `client_write_timeout_secs`（B-487）
    classify_send_timeout: Option<u64>,
    /// `classify` が引いたルート。バッファ経路の要求へ渡す（タスクは設定を読み直さず、ルートも引き直さない。F-324）。
    /// `classify` がそのルートで検査を済ませたなら、その印と引いたキャッシュの結果も一緒に渡す（F-257・B-553）
    classify_routed: Option<ClassifiedRoute>,
    /// 応答（本文・見出し）を送った量の和と、前回の送信の止まりの見回りで見た値。接続のクレジットを待つだけの
    /// ストリームを、接続がほかのストリームで進んでいる間は打ち切らないのに使う（B-487）
    send_progress: u64,
    send_progress_mark: u64,
    /// 本文の受信が止まった要求を次に見回る時刻（見張る要求がある間だけ Some。接続のタイマーに載せる。B-274）
    body_check_at: Option<Instant>,
    /// `proxy_streams` の要求の urgency ごとの数（駆動の順を決める。F-360）
    prio_levels: PrioLevels,
    /// `classify` が読んだ要求の優先度（`priority` ヘッダ。RFC 9218）。直後に作るストリーム・溜める要求・`classify` の中の
    /// 直接の応答が使う（F-360）
    classify_prio: u8,
    /// この `process_h3_events` の `poll` で PRIORITY_UPDATE を受けたストリームの ID（`poll` の後で当て、関数を出る前に
    /// 空にする。周をまたいで ID を持たない。容量を保持したまま使い回す。F-360）
    ev_prio: Vec<u64>,
    /// 見出しをまだ受けていない要求への PRIORITY_UPDATE の値を quiche に残したことがある（接続の間ずっと立てたまま）。
    /// 立っている接続だけ、`classify` が新しい要求の値を quiche から取り出す（[`Self::take_early_priority`]。F-360）
    prio_early: bool,
    /// クライアントが STOP_SENDING で止めたストリームの数（quiche の値）を前に見たとき（B-901。
    /// [`Self::cancel_stopped_requests`]）
    stopped_seen: u64,
    /// urgency ごとに回す駆動（`drive_proxy_streams_by_urgency`）を呼んだ回数（試験だけ。F-360）
    #[cfg(test)]
    urgency_drives: u32,
}

impl Http3Handler {
    /// 新しいハンドラーを作成
    fn new(
        conn: H3Conn,
        peer_addr: SocketAddr,
        notify: crate::http3_stream::ConnWaker,
        backend_spawner: crate::http3_stream::BackendSpawner,
        key: crate::http3_stream::ConnKey,
    ) -> Self {
        Self {
            conn,
            h3_conn: None,
            client_ip: crate::http_utils::IpStr::new(peer_addr.ip()),
            peer_addr,
            partial_responses: StreamMap::default(),
            proxy_streams: StreamMap::default(),
            buffered_reqs: StreamMap::default(),
            stream_bodies: StreamMap::default(),
            notify,
            backend_spawner,
            new_buffered: Vec::new(),
            #[cfg(feature = "wasm")]
            unclassified_trailers: Vec::new(),
            _conn_metric: Http3ActiveConnGuard::new(),
            metric_open_streams: HashSet::default(),
            dirty: false,
            timer_deadline: None,
            key,
            ev_new_headers: Vec::new(),
            ev_finished: Vec::new(),
            ev_reset: Vec::new(),
            ev_done: Vec::new(),
            next_req_stream: 0,
            goaway_id: None,
            shutdown_closed: false,
            handshake: None,
            classify_body_timeout: 0,
            classify_send_timeout: None,
            classify_routed: None,
            send_progress: 0,
            send_progress_mark: 0,
            body_check_at: None,
            prio_levels: PrioLevels::default(),
            classify_prio: H3_PRIORITY_DEFAULT,
            ev_prio: Vec::new(),
            prio_early: false,
            stopped_seen: 0,
            #[cfg(test)]
            urgency_drives: 0,
        }
    }

    /// 本文の受信を見張る要求ができたら見回りを始める（B-274）
    fn arm_body_check(&mut self) {
        if self.body_check_at.is_none() {
            self.body_check_at = Some(crate::runtime::time::coarse_now() + H3_RECV_SWEEP_INTERVAL);
        }
    }

    /// `proxy_streams` へ入れる（要求の urgency の数を足す。同じ ID の古いものが残っていれば、その数を引く。F-360）。
    /// 呼び元ごとに展開する（関数として残すと、F-360 より前と違ってこれが表の `insert` の代わりに呼ばれる関数になる）
    #[inline(always)]
    fn insert_proxy_stream(&mut self, stream_id: u64, ps: ProxyStream) {
        self.prio_levels.add(ps.prio);
        if let Some(old) = self.proxy_streams.insert(stream_id, ps) {
            self.prio_levels.sub(old.prio);
        }
    }

    /// `proxy_streams` から外す（要求の urgency の数を引く。F-360）
    #[inline]
    fn remove_proxy_stream(&mut self, stream_id: u64) -> Option<ProxyStream> {
        let ps = self.proxy_streams.remove(&stream_id);
        if let Some(p) = &ps {
            self.prio_levels.sub(p.prio);
        }
        if self.prio_levels.bits & PRIO_LONG != 0 {
            self.prio_levels.forget_long(stream_id);
        }
        ps
    }

    /// F-360: この周に受けた PRIORITY_UPDATE（RFC 9218 §7）を当てる（`process_h3_events` が、同じ束の見出しを分類した後で
    /// 呼ぶ）。
    ///
    /// 値は要求の優先度を丸ごと置き換える（§7: 最後に受けた PRIORITY_UPDATE がほかの信号より勝つ。見出しの `priority`
    /// より後に届いた値で上書きする）。見出しを送った応答は quiche のストリームの優先度を変え（[`set_stream_priority`]）、
    /// まだ送っていない応答（本文を待たずに中継する・溜める要求・送り直しを待つ直接の応答）は送るときに使う値を変える。
    /// 本文を待たずに中継するストリームは駆動の順（urgency の数）も変える。
    ///
    /// どの表にも無い ID（見出しをまだ受けていない要求。もう応え終えた要求も）の値は取り出さず quiche に残し、
    /// `prio_early` を立てる。veil は周をまたいで ID を持たない: quiche がストリームごとに最後の値を 1 つ持ち（新しい値は
    /// 上書き。§7 の「開いたら当てる」の置き場）、見出しが届いたら `classify` が取り出す（[`Self::take_early_priority`]）。
    /// 読めない値（RFC 8941 §4.2）はフレームごと無視する（§7 は接続の誤りにしてもよいとする。閉じない）
    #[inline(never)]
    fn apply_priority_updates(&mut self) {
        let mut ids = std::mem::take(&mut self.ev_prio);
        if let Some(h3) = self.h3_conn.as_mut() {
            for &id in &ids {
                let known = self.proxy_streams.contains_key(&id)
                    || self.buffered_reqs.contains_key(&id)
                    || self.partial_responses.contains_key(&id);
                if !known {
                    self.prio_early = true;
                    continue;
                }
                let Ok(value) = h3.take_last_priority_update(id) else {
                    continue;
                };
                // 既定と同じ値（`u=3`）でも、信号の無い要求とは分ける（B-938）
                let Some(prio) =
                    h3_priority_parse(&value, H3_PRIORITY_DEFAULT).map(h3_priority_sent)
                else {
                    debug!(
                        "[HTTP/3] PRIORITY_UPDATE for stream {} from {} is not a valid priority; ignored",
                        id, self.peer_addr
                    );
                    continue;
                };
                if let Some(ps) = self.proxy_streams.get_mut(&id) {
                    if ps.prio != prio {
                        self.prio_levels.sub(ps.prio);
                        self.prio_levels.add(prio);
                        ps.prio = prio;
                        self.prio_levels.follow_signal(id, ps);
                        if ps.resp_started {
                            set_stream_priority(&mut self.conn, id, prio);
                        }
                    }
                } else if let Some(br) = self.buffered_reqs.get_mut(&id) {
                    br.prio = prio;
                } else if let Some(pr) = self.partial_responses.get_mut(&id) {
                    if pr.head.is_some() {
                        pr.prio = prio;
                    } else {
                        set_stream_priority(&mut self.conn, id, prio);
                    }
                }
            }
        }
        ids.clear();
        self.ev_prio = ids;
    }

    /// F-360: 見出しより前に届いた PRIORITY_UPDATE の値を quiche から取り出して、要求の優先度にする（RFC 9218 §7: 見出しの
    /// `priority` より勝つ。読めない値は無視して `prio` のまま）。`prio_early` の立った接続の `classify` だけが呼ぶ
    #[cold]
    #[inline(never)]
    fn take_early_priority(&mut self, stream_id: u64, prio: u8) -> u8 {
        let Some(h3) = self.h3_conn.as_mut() else {
            return prio;
        };
        let Ok(value) = h3.take_last_priority_update(stream_id) else {
            return prio;
        };
        match h3_priority_parse(&value, H3_PRIORITY_DEFAULT) {
            Some(p) => h3_priority_sent(p),
            None => {
                debug!(
                    "[HTTP/3] PRIORITY_UPDATE for stream {} from {} is not a valid priority; ignored",
                    stream_id, self.peer_addr
                );
                prio
            }
        }
    }

    /// 本文の受信が止まった要求と、応答を送れない状態が続いた要求を H3_REQUEST_CANCELLED で打ち切る
    /// （B-274・B-487。接続のタイマーから 1 秒ごと）。
    ///
    /// 受信: 応答を送り始めた要求（双方向のストリーミング等）と、こちらが上流へ渡し切れずに受信を止めている
    /// （バックプレッシャ）要求は打ち切らない。ストリーミングの要求は送信端を `finish` せずに捨てるので、
    /// 上流へは途中で切れた本文として伝わる（B-277）。
    ///
    /// 送信: クライアントが MAX_STREAM_DATA・MAX_DATA を送らず、応答の続きが [`crate::l7::SendStallWatch`] の
    /// 秒数を超えて進まない要求。ストリームの表から外すと応答の受信端が閉じ、タスクは上流の接続を放す。
    ///
    /// 送れない応答が残っていれば、見回りごとに DATA_BLOCKED を 1 つ積み直す（B-649。RFC 9000 §4.1 の「ACK を求める
    /// パケットが飛んでいない間は時々送る」）。quiche の `rearm_data_blocked` が確かめるのは、最後の DATA_BLOCKED から
    /// 相手の上限が動いていない（その後に送っていないバイトを取り戻していない）こと・DATA_BLOCKED がまだ積まれていない
    /// こと・何も飛んでいないことだけで、応答が今まさに接続の枠を待っているかは見ない（ストリームの枠だけを待つ応答でも、
    /// 上限が動いていなければ積む）。黙って枠を返さないクライアントでも、接続がアイドルの期限で閉じる前に送れない
    /// 状態の期限がストリームを打ち切る。送り直しのたびには積まない（quiche が同じ上限で 1 回にする）ので、1 秒に
    /// 1 つを超えない。
    ///
    /// 打ち切ったか、DATA_BLOCKED を積んだら `true`（呼び出し側がダーティにして送らせる）。
    fn check_stalled_bodies(&mut self, now: Instant) -> bool {
        let mut expired: Vec<u64> = Vec::new();
        let mut send_expired: Vec<u64> = Vec::new();
        let mut watching = false;
        // 打ち切らずに残る、送れない応答があるか（B-649）
        let mut send_waiting = false;
        let conn_progress = self.send_progress != self.send_progress_mark;
        self.send_progress_mark = self.send_progress;
        let mut conn_limited = None;
        let conn = &mut self.conn;
        for (&id, ps) in self.proxy_streams.iter_mut() {
            // B-901: 上流の待ちの期限。応答のチャネルが満杯なら、待っているのはクライアントの受け取り（下の `send_watch` が
            // 見る）。応答をもう送らないストリームの満杯は誰も読まないので、上流の種類に関わらず往復を打ち切る（HTTP/2 の
            // 上流は見張りの期限を使わず、応答を渡す待ちには期限が無い）
            if ps.upstream {
                watching = true;
                let full = ps.resp_rx.is_full();
                if full && ps.resp_fin_sent {
                    ps.resp_rx
                        .side()
                        .stop(crate::http3_stream::WaitEnd::ClientGone);
                } else {
                    ps.resp_rx.side().check(now, UPSTREAM_STALL_LIMIT, full);
                }
            }
            // B-487: 応答を送れない状態
            if ps.send_blocked() {
                watching = true;
                let moved = conn_progress && waits_conn_credit(conn, &mut conn_limited, id);
                if ps.body_pending.waits_for_disk() {
                    // F-408: ディスクの読みを待つ間は、クライアントの受け取りを待っていない
                    ps.send_watch.clear();
                } else if ps.send_watch.stalled_tick(moved) {
                    send_expired.push(id);
                    continue;
                }
                send_waiting = true;
            } else {
                ps.send_watch.clear();
            }
            let Some(w) = ps.recv_watch.as_mut() else {
                continue;
            };
            if ps.req_eof_seen || ps.req_tx.is_none() {
                ps.recv_watch = None;
                continue;
            }
            let backpressure =
                !ps.req_pending.is_empty() || ps.req_tx.as_ref().is_some_and(|t| t.is_full());
            if ps.resp_started || backpressure {
                w.last = now;
            } else if w.expired(now) {
                expired.push(id);
                continue;
            }
            watching = true;
        }
        for (&id, br) in self.buffered_reqs.iter_mut() {
            let Some(w) = br.recv_watch.as_ref() else {
                continue;
            };
            if br.end {
                br.recv_watch = None;
            } else if w.expired(now) {
                expired.push(id);
            } else {
                watching = true;
            }
        }
        // B-487: 送り切れずに保留している直接の応答（エラー・リダイレクト等）
        for (&id, pr) in self.partial_responses.iter_mut() {
            watching = true;
            let moved = conn_progress && waits_conn_credit(conn, &mut conn_limited, id);
            if pr.send_watch.stalled_tick(moved) {
                send_expired.push(id);
            } else {
                send_waiting = true;
            }
        }
        // B-649: 送れない応答があるときだけ DATA_BLOCKED を積み直す。quiche は最後の DATA_BLOCKED から上限が動いていない
        // （送っていないバイトを取り戻していない）ことと何も飛んでいないことを確かめる（今まさに接続の枠を待つかは見ない）
        let rearmed = send_waiting && self.conn.rearm_data_blocked();
        self.body_check_at = watching.then(|| now + H3_RECV_SWEEP_INTERVAL);
        for &id in &expired {
            debug!(
                "[HTTP/3] Request body stalled on stream {} from {}; cancelling",
                id, self.peer_addr
            );
        }
        for &id in &send_expired {
            debug!(
                "[HTTP/3] Response stalled by flow control on stream {} from {}; cancelling",
                id, self.peer_addr
            );
        }
        expired.extend_from_slice(&send_expired);
        for &id in &expired {
            let _ = self
                .conn
                .stream_shutdown(id, quiche::Shutdown::Read, H3_REQUEST_CANCELLED);
            let _ = self
                .conn
                .stream_shutdown(id, quiche::Shutdown::Write, H3_REQUEST_CANCELLED);
            // 応答の見出しを送っていた本文を待たずに中継する要求は記録する（B-588）
            if let Some(mut ps) = self.remove_proxy_stream(id) {
                log_streamed_request(&mut ps, self.client_ip.as_str());
            }
            self.buffered_reqs.remove(&id);
            self.stream_bodies.remove(&id);
            self.partial_responses.remove(&id);
            self.metric_stream_close(id);
        }
        !expired.is_empty() || rearmed
    }

    /// F-187: 処理中の要求が無いか（応答の送出途中・バックエンド待ち・本文の受信途中のいずれも無い）。
    fn has_no_requests(&self) -> bool {
        self.partial_responses.is_empty()
            && self.proxy_streams.is_empty()
            && self.buffered_reqs.is_empty()
            && self.stream_bodies.is_empty()
            && self.new_buffered.is_empty()
    }

    /// F-187: graceful shutdown の 1 歩。最初の呼び出しで GOAWAY を送り（以後の新しい要求は断る）、
    /// 処理中の要求が無くなった時点で CONNECTION_CLOSE（H3_NO_ERROR）を出す。送るものができたら
    /// `true`（呼び出し側がダーティにして送出させる）。停止中のメインループだけが呼ぶ。
    fn shutdown_step(&mut self) -> bool {
        let mut acted = false;
        if self.goaway_id.is_none() {
            if let Some(h3) = self.h3_conn.as_mut() {
                let id = self.next_req_stream;
                if h3.send_goaway(&mut self.conn, id).is_ok() {
                    self.goaway_id = Some(id);
                    acted = true;
                }
            }
        }
        if !self.shutdown_closed && self.has_no_requests() {
            self.shutdown_closed = true;
            let _ = self.conn.close(true, H3_NO_ERROR_CODE, b"");
            acted = true;
        }
        acted
    }

    /// リクエストストリームをメトリクス open として計上（二重 open 防止）
    #[inline]
    fn metric_stream_open(&mut self, stream_id: u64) {
        if self.metric_open_streams.insert(stream_id) {
            http3_stream_opened();
        }
    }

    /// リクエストストリームをメトリクス close として計上
    #[inline]
    fn metric_stream_close(&mut self, stream_id: u64) {
        if self.metric_open_streams.remove(&stream_id) {
            http3_stream_closed();
        }
    }

    /// HTTP/3 コネクションを初期化（QUIC 確立後）
    ///
    /// 不変条件（F-280）: `enable_early_data()` で 0-RTT のデータを受け取るが、h3 の層はハンドシェイクの完了
    /// （`is_established()`）の後にしか作らないので、0-RTT で届いた要求はクライアントの Finished を検証した後に
    /// 初めて読む。再送された 0-RTT はハンドシェイクを完了できず処理されない。この検査を外したり、
    /// h3 の層の外でストリームを読んだりしない（`test_f280_zero_rtt_request_waits_for_handshake`）。
    fn init_h3(&mut self) -> io::Result<()> {
        if self.h3_conn.is_none() && self.conn.is_established() && !self.conn.is_closed() {
            // F-312: クライアント証明書（`[tls] client_auth`）。h3 の層を作る前（要求を 1 つも読む前。0-RTT の要求も
            // ここまで読まない）に TCP と同じ検証器で確かめ、通らなければ接続を閉じる（閉じている間は確かめ直さない）
            if self.conn.local_error().is_some() {
                return Ok(());
            }
            if let Some(auth) = crate::config::H3_CLIENT_AUTH.load().as_ref() {
                if let Err(code) = verify_h3_client_cert(&self.conn, auth) {
                    // 相手が接続ごとに起こせるので debug!（B-235）
                    debug!(
                        "[HTTP/3] client certificate rejected from {} (error 0x{:x})",
                        self.peer_addr, code
                    );
                    let _ = self.conn.close(false, code, b"");
                    return Ok(());
                }
            }
            let mut h3_config = h3::Config::new().map_err(|e| io::Error::other(e.to_string()))?;
            // B-255: 宣言だけの大きな HEADERS で確保させない上限を広告する
            h3_config.set_max_field_section_size(H3_MAX_FIELD_SECTION_SIZE.with(Cell::get));
            // F-288: 拡張 CONNECT（RFC 9220）を広告する（有効なときだけ。既定は従来の SETTINGS のまま）
            h3_config.enable_extended_connect(H3_EXTENDED_CONNECT.with(Cell::get));
            let h3 = h3::Connection::with_transport(&mut self.conn, &h3_config)
                .map_err(|e| io::Error::other(e.to_string()))?;
            self.h3_conn = Some(h3);
            // B-222: ハンドシェイク中の数から外す
            self.handshake = None;
            debug!(
                "[HTTP/3] HTTP/3 connection established from {}",
                self.peer_addr
            );
        }
        Ok(())
    }
}

/// HTTP/3 のクライアント証明書を TCP と同じ検証器で確かめる（F-312）。通らなければ接続を閉じる QUIC の暗号の
/// エラー（0x100 + TLS のアラート。RFC 9001 §4.8）を返す
fn verify_h3_client_cert(conn: &H3Conn, auth: &crate::config::H3ClientAuth) -> Result<(), u64> {
    const BAD_CERTIFICATE: u64 = 0x100 + 42;
    const ACCESS_DENIED: u64 = 0x100 + 49;
    const CERTIFICATE_REQUIRED: u64 = 0x100 + 116;
    let chain = conn.peer_cert_chain().unwrap_or_default();
    let Some((leaf, rest)) = chain.split_first() else {
        return if auth.verifier.client_auth_mandatory() {
            Err(CERTIFICATE_REQUIRED)
        } else {
            Ok(())
        };
    };
    let end_entity = rustls::pki_types::CertificateDer::from(*leaf);
    let intermediates: Vec<rustls::pki_types::CertificateDer<'_>> = rest
        .iter()
        .map(|c| rustls::pki_types::CertificateDer::from(*c))
        .collect();
    match auth.verifier.verify_client_cert(
        &end_entity,
        &intermediates,
        rustls::pki_types::UnixTime::now(),
    ) {
        Ok(_) => Ok(()),
        // `client_allowed_sans` に合わない
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::ApplicationVerificationFailure,
        )) => Err(ACCESS_DENIED),
        Err(_) => Err(BAD_CERTIFICATE),
    }
}

impl Drop for Http3Handler {
    fn drop(&mut self) {
        // 接続が閉じたとき（相手の CONNECTION_CLOSE・アイドルタイムアウト・停止）に残っていた本文を待たずに中継する要求の
        // うち、応答の見出しを送っていたものを記録する（B-588。ストリームは表に残ったまま捨てられる）
        for ps in self.proxy_streams.values_mut() {
            log_streamed_request(ps, self.client_ip.as_str());
        }
        // 接続破棄時に未 close のストリームゲージを一括補正（リーク防止）
        let n = self.metric_open_streams.len();
        self.metric_open_streams.clear();
        http3_streams_closed_n(n);
    }
}

impl Http3Handler {
    /// HTTP/3 イベントを処理（F-32: ストリーミング/バッファ分岐）
    ///
    /// poll で全イベントを収集（Headers 列挙・Data 排出・Finished 記録）した後、
    /// 各 Headers を `classify` で **ストリーミング適格／バッファ／即時応答済み** に振り分ける。
    /// ストリーミング適格はバックエンドタスクを spawn し `proxy_streams` に登録、非適格は
    /// END_STREAM 受信後に既存 `handle_request`（バッファ経路）で処理する。
    ///
    /// Data 排出は、**既にストリーミング中のストリーム**には `req_readable` を立てるだけで
    /// `recv_body` せず（バックプレッシャ対応の `drive_proxy_stream` に委譲）、それ以外は
    /// `stream_bodies` へ蓄積する（バッファ経路 + ストリーミング初回バッチ）。
    ///
    /// F-151: 戻り値は「1 件でも仕事をしたか」（`h3.poll()` が 1 件でもイベントを返した /
    /// バッファ経路リクエストを処理した / 部分レスポンスを進めた のいずれか）。
    ///
    /// **B-12 再発防止の不変条件**: h3 のイベントは `poll()` でしか取り出せず、
    /// `drive_proxy_streams` の `recv_body`（`h3.poll()` の外）がストリームを進めると
    /// イベントが内部キューに滞留したまま誰も取り出さない状態になり得る（詳細は
    /// `drive_request_pump` のコメント）。「仕事をしたら必ずもう一度 poll される」ことを
    /// メインループのダーティ集合再投入（`did_work` → dirty のまま維持）で保証し、
    /// イベントが残っているのにダーティを降ろす経路を構造的に排除する。
    fn process_h3_events(&mut self) -> io::Result<bool> {
        // 新規 Headers（stream_id, headers, more_frames）と Finished / Reset を収集。
        // F-168 P3: リクエストごとの `Vec` 確保をなくすため `Http3Handler` の再利用バッファを
        // 借り出す（`mem::take`）。関数末尾で `clear()` して容量を保持したまま戻す。
        // ※ 早期 return がある場合、その経路では戻せず次回は空 `Vec`（容量ロス）になり得るが、
        //   正しさには影響しない。本関数唯一の早期 return（`?`、後述）は
        //   3 バッファとも使い切った後なので、実際には全パスで戻せている。
        let mut new_headers = std::mem::take(&mut self.ev_new_headers);
        let mut finished = std::mem::take(&mut self.ev_finished);
        let mut reset = std::mem::take(&mut self.ev_reset);
        let mut did_work = false;
        // F-360: この周に PRIORITY_UPDATE を受けた
        let mut prio_updates = false;

        if let Some(ref mut h3_conn) = self.h3_conn {
            loop {
                match h3_conn.poll(&mut self.conn) {
                    Ok((stream_id, h3::Event::Headers { list, more_frames })) => {
                        debug!(
                            "[HTTP/3] Headers: stream_id={}, more_frames={}, headers={}",
                            stream_id,
                            more_frames,
                            list.len()
                        );
                        did_work = true;
                        let section = h3_check_field_section(
                            list.iter().map(|h| (h.name(), h.value())),
                            H3_EXTENDED_CONNECT.with(Cell::get),
                        );
                        // 既にリクエストを受け付けたストリームの 2 つ目のセクションは trailers。
                        let known_stream = self.proxy_streams.contains_key(&stream_id)
                            || self.buffered_reqs.contains_key(&stream_id)
                            || new_headers.iter().any(|(id, ..)| *id == stream_id);
                        match section {
                            Ok(
                                sec @ (H3FieldSection::Request { .. }
                                | H3FieldSection::BadContentLength),
                            ) if !known_stream => {
                                if self.goaway_id.is_some_and(|g| stream_id >= g) {
                                    // F-187: GOAWAY の後に始まった要求は処理しない（再送してよい）。
                                    let _ = self.conn.stream_shutdown(
                                        stream_id,
                                        quiche::Shutdown::Read,
                                        H3_REQUEST_REJECTED,
                                    );
                                    let _ = self.conn.stream_shutdown(
                                        stream_id,
                                        quiche::Shutdown::Write,
                                        H3_REQUEST_REJECTED,
                                    );
                                } else {
                                    self.next_req_stream = self.next_req_stream.max(stream_id + 4);
                                    // B-556: `content-length` の不正な要求（RFC 9114 §4.1.2 の malformed）は、この
                                    // ストリームだけを H3_MESSAGE_ERROR で閉じる（B-385 と同じ。接続はそのまま使える。
                                    // 以前は値を読めなければ宣言なしとして中継した）
                                    let H3FieldSection::Request { content_length } = sec else {
                                        debug!(
                                            "[HTTP/3] malformed content-length on stream {} from {}",
                                            stream_id, self.peer_addr
                                        );
                                        let _ = self.conn.stream_shutdown(
                                            stream_id,
                                            quiche::Shutdown::Read,
                                            H3_MESSAGE_ERROR,
                                        );
                                        let _ = self.conn.stream_shutdown(
                                            stream_id,
                                            quiche::Shutdown::Write,
                                            H3_MESSAGE_ERROR,
                                        );
                                        continue;
                                    };
                                    // :path を正規化する（ルートの照合・検査・上流への要求に同じパスを使う。
                                    // F-236 の再走査の F7）。要るときだけ作り直す
                                    let mut list = list;
                                    if let Some(i) = list.iter().position(|h| h.name() == b":path")
                                    {
                                        match crate::path_norm::normalize_request_path(
                                            list[i].value(),
                                        ) {
                                            Ok(Some(n)) => {
                                                list[i] = quiche::h3::Header::new(b":path", &n);
                                            }
                                            Ok(None) => {}
                                            // B-385: `[security] escaped_slashes` で断るパス（このストリームだけを
                                            // H3_MESSAGE_ERROR で閉じる）
                                            Err(_) => {
                                                let _ = self.conn.stream_shutdown(
                                                    stream_id,
                                                    quiche::Shutdown::Read,
                                                    H3_MESSAGE_ERROR,
                                                );
                                                let _ = self.conn.stream_shutdown(
                                                    stream_id,
                                                    quiche::Shutdown::Write,
                                                    H3_MESSAGE_ERROR,
                                                );
                                                continue;
                                            }
                                        }
                                    }
                                    // B-489: 分けて送られた cookie（RFC 9114 §4.2.1）を 1 つにつなぐ
                                    h3_merge_cookie_crumbs(&mut list);
                                    new_headers.push((
                                        stream_id,
                                        list,
                                        more_frames,
                                        content_length,
                                    ));
                                }
                            }
                            // trailers: 上流へは転送しない（従来は新規リクエストとして再分類していた）。
                            // F-313: バッファ経路の要求では Proxy-Wasm の `on_http_request_trailers` に渡すため
                            // 取っておく（ストリーミングの経路は Wasm を通らないので捨てる）
                            Ok(H3FieldSection::NoPseudo) if known_stream => {
                                #[cfg(feature = "wasm")]
                                if let Some(br) = self.buffered_reqs.get_mut(&stream_id) {
                                    br.trailers = list;
                                } else if !self.proxy_streams.contains_key(&stream_id) {
                                    // 見出しと同じ束で届いた（まだ分類していない）
                                    self.unclassified_trailers.push((stream_id, list));
                                }
                            }
                            other => {
                                let reason = match other {
                                    Err(r) => r,
                                    Ok(
                                        H3FieldSection::Request { .. }
                                        | H3FieldSection::BadContentLength,
                                    ) => "pseudo-headers in trailers",
                                    Ok(H3FieldSection::NoPseudo) => "missing :method",
                                };
                                // RFC 9114 §4.1.2: malformed はストリームエラー
                                // H3_MESSAGE_ERROR。§8 によりコネクションエラーとして扱ってよく、
                                // 不正なクライアントとの接続を残す理由が無いため接続ごと閉じる。
                                // B-235: 相手が要求ごとに起こせるので debug!
                                debug!(
                                    "[HTTP/3] malformed request on stream {} from {}: {}",
                                    stream_id, self.peer_addr, reason
                                );
                                let _ = self.conn.close(true, H3_MESSAGE_ERROR, reason.as_bytes());
                                break;
                            }
                        }
                    }
                    Ok((stream_id, h3::Event::Data)) => {
                        did_work = true;
                        if let Some(ps) = self.proxy_streams.get_mut(&stream_id) {
                            // ストリーミング中: バックプレッシャ対応の pump に委譲。
                            ps.req_readable = true;
                        } else {
                            // バッファ経路（または未分類の初回バッチ）: stream_bodies へ排出。
                            let tracked = match self.buffered_reqs.get_mut(&stream_id) {
                                Some(br) => {
                                    if let Some(w) = br.recv_watch.as_mut() {
                                        w.last = crate::runtime::time::coarse_now();
                                    }
                                    true
                                }
                                None => new_headers.iter().any(|(id, ..)| *id == stream_id),
                            };
                            if !tracked {
                                // B-368: 応答を済ませて追跡していないストリーム（即時応答・完了）の本文は溜めない
                                // （溜めると誰も消さず、接続が閉じるまで残った）。送信を止めてもらい
                                // （STOP_SENDING。RFC 9114 §4.1.1）、以後の受信は quiche が捨てる
                                let _ = self.conn.stream_shutdown(
                                    stream_id,
                                    quiche::Shutdown::Read,
                                    H3_NO_ERROR_CODE,
                                );
                                continue;
                            }
                            let body = self.stream_bodies.entry(stream_id).or_default();
                            let limit = crate::l7::max_buffered_request_body();
                            loop {
                                // どのルートでも許されない大きさになったら、読むのをやめてストリームを断る
                                // （読み続けると quiche がクレジットを返し続け、無限に溜まる。F-236 の再走査の F4）
                                if body.len() > limit {
                                    let _ = self.conn.stream_shutdown(
                                        stream_id,
                                        quiche::Shutdown::Read,
                                        H3_EXCESSIVE_LOAD,
                                    );
                                    let _ = self.conn.stream_shutdown(
                                        stream_id,
                                        quiche::Shutdown::Write,
                                        H3_EXCESSIVE_LOAD,
                                    );
                                    reset.push(stream_id);
                                    break;
                                }
                                body.reserve(REQ_RECV_CHUNK);
                                let spare = body.spare_capacity_mut();
                                // SAFETY: recv_body は書き込み専用で read バイトのみ初期化する。
                                // spare は BytesMut の確保済み有効領域。advance_mut で len に反映。
                                let spare_u8 = unsafe {
                                    std::slice::from_raw_parts_mut(
                                        spare.as_mut_ptr() as *mut u8,
                                        spare.len(),
                                    )
                                };
                                match h3_conn.recv_body(&mut self.conn, stream_id, spare_u8) {
                                    Ok(read) if read > 0 => unsafe { body.advance_mut(read) },
                                    Ok(_) => break,
                                    Err(h3::Error::Done) => break,
                                    // B-648: DATA フレームの途中で届いたリセットは、Reset のイベントより先にここで
                                    // 読み取りの誤りとして見える（この後に quiche が返すのは Finished）。リセットとして扱う
                                    Err(h3::Error::TransportError(quiche::Error::StreamReset(
                                        _,
                                    ))) => {
                                        reset.push(stream_id);
                                        break;
                                    }
                                    Err(e) => {
                                        warn!("[HTTP/3] recv_body error: {}", e);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Ok((stream_id, h3::Event::Finished)) => {
                        did_work = true;
                        finished.push(stream_id);
                    }
                    Ok((stream_id, h3::Event::Reset(_))) => {
                        did_work = true;
                        reset.push(stream_id);
                    }
                    Ok((_flow_id, h3::Event::GoAway)) => did_work = true,
                    // F-360: 値は `poll` の後で取り出す（quiche の勧め。同じ束の見出しを分類してから当てる）
                    Ok((stream_id, h3::Event::PriorityUpdate)) => {
                        did_work = true;
                        prio_updates = true;
                        self.ev_prio.push(stream_id);
                    }
                    Err(h3::Error::Done) => break,
                    Err(e) => {
                        // B-235: 相手のフレームで起きるので debug!
                        debug!("[HTTP/3] h3 poll error: {}", e);
                        break;
                    }
                }
            }
        }

        // --- 新規 Headers を分類して振り分け ---
        // F-168 P3: `drain(..)` で回すことで `new_headers` 自体の確保容量を維持する
        // （ムーブで回すと Vec の所有権ごと失われ、次回また確保が必要になる）。
        for (stream_id, headers, more_frames, content_length) in new_headers.drain(..) {
            // B-901: 見出しより先に STOP_SENDING が届いていた要求（もう取り消されている）は始めない。STOP_SENDING を受けた
            // ことのある接続だけが確かめる（見出しと同じ束で届いたものは、下の数えの比べで分かる）
            if self.stopped_seen != 0 && response_stopped(&mut self.conn, stream_id) {
                let _ = self.conn.stream_shutdown(
                    stream_id,
                    quiche::Shutdown::Read,
                    H3_REQUEST_CANCELLED,
                );
                self.stream_bodies.remove(&stream_id);
                continue;
            }
            // F-99: リクエストストリーム open をメトリクス計上
            self.metric_stream_open(stream_id);
            let decision = self.classify(stream_id, &headers, more_frames, content_length);
            // バッファ経路の要求だけが使う（ほかの経路ではここで捨てる。F-324）
            let routed = self.classify_routed.take();
            match decision {
                Decision::Stream(params) => {
                    let (req_tx, req_rx) = crate::http3_stream::channel::<Bytes>(REQ_CHAN_CAP);
                    let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(RESP_CHAN_CAP);
                    let mut ps =
                        ProxyStream::new(resp_rx, req_tx, more_frames, params.max_request_body);
                    ps.req_declared = content_length;
                    ps.prio = self.classify_prio;
                    ps.cors = params.cors.clone();
                    ps.resp_policy = params.resp_policy.clone();
                    // B-588: アクセスログ・メトリクスの材料は、`classify` が読み終えた要求のヘッダの表を移して持つ（確保
                    // しない。記録が読む 4 つだけを残し、ほかはここで解放する。B-619）。どちらも無効なら持たない（以前と
                    // 同じくここで捨てる）。開始の時刻は `request_start_instant` と同じく、出力先があるときだけ読む
                    if crate::logging::access_outputs_active() {
                        ps.log = Some(StreamedLog::new(headers));
                    }
                    if more_frames {
                        ps.recv_watch = RecvWatch::new(self.classify_body_timeout);
                        if ps.recv_watch.is_some() {
                            self.arm_body_check();
                        }
                    }
                    // 初回バッチで届いていたボディを取り込む（上限を超えていたら上流へ送らずに 413）。
                    let body = self.stream_bodies.remove(&stream_id);
                    if ps.take_first_body(&mut self.conn, stream_id, body) {
                        ps.upstream = true;
                        self.arm_body_check();
                        (self.backend_spawner)(params, req_rx, resp_tx, self.notify.clone());
                    } else if let Some(group) = &params.resilience {
                        // 上流へ送らずに断った（大きすぎる・長さの合わない本文。クライアントの側の終わり）: `classify` で
                        // 使った HalfOpen のプローブを返す（B-651）
                        group.record_unfinished(&params.server);
                    }
                    self.insert_proxy_stream(stream_id, ps);
                }
                #[cfg(feature = "handler")]
                Decision::StreamHandler(h) => {
                    let (req_tx, req_rx) = crate::http3_stream::channel::<Bytes>(REQ_CHAN_CAP);
                    let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(RESP_CHAN_CAP);
                    let mut ps = ProxyStream::new(resp_rx, req_tx, more_frames, h.max_request_body);
                    ps.req_declared = content_length;
                    ps.prio = self.classify_prio;
                    ps.cors = h.cors.clone();
                    ps.recv_watch = RecvWatch::new(self.classify_body_timeout);
                    if ps.recv_watch.is_some() {
                        self.arm_body_check();
                    }
                    let body = self.stream_bodies.remove(&stream_id);
                    if ps.take_first_body(&mut self.conn, stream_id, body) {
                        crate::runtime::spawn(h3_api_stream_task(
                            h,
                            req_rx,
                            resp_tx,
                            self.notify.clone(),
                        ));
                    }
                    self.insert_proxy_stream(stream_id, ps);
                }
                Decision::Buffer => {
                    let recv_watch = if more_frames {
                        RecvWatch::new(self.classify_body_timeout)
                    } else {
                        None
                    };
                    if recv_watch.is_some() {
                        self.arm_body_check();
                    }
                    #[cfg(feature = "wasm")]
                    let trailers =
                        take_unclassified_trailers(&mut self.unclassified_trailers, stream_id);
                    self.buffered_reqs.insert(
                        stream_id,
                        BufferedReq {
                            headers,
                            end: !more_frames,
                            declared: content_length,
                            recv_watch,
                            send_timeout: self.classify_send_timeout,
                            #[cfg(feature = "wasm")]
                            trailers,
                            routed,
                            prio: self.classify_prio,
                        },
                    );
                }
                Decision::Handled => {
                    self.stream_bodies.remove(&stream_id);
                    // 即時応答済み（セキュリティ拒否等）— ストリーム close。要求の残り（本文）は読まない
                    // （B-368。STOP_SENDING(H3_NO_ERROR)、RFC 9114 §4.1.1）
                    if more_frames {
                        let _ = self.conn.stream_shutdown(
                            stream_id,
                            quiche::Shutdown::Read,
                            H3_NO_ERROR_CODE,
                        );
                    }
                    self.metric_stream_close(stream_id);
                }
                Decision::Tunnel(req) => {
                    // F-288: 本文（トンネルのバイト列）は上限・受信の見張り無しでチャネルへ流す。中継は別タスク
                    // （長く続くのでバッファ経路の要求のプールには置かない。HTTP/3 のストリーミングのハンドラと同じ）
                    let (req_tx, req_rx) = crate::http3_stream::channel::<Bytes>(REQ_CHAN_CAP);
                    let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(RESP_CHAN_CAP);
                    let mut ps = ProxyStream::new(resp_rx, req_tx, more_frames, 0);
                    ps.prio = self.classify_prio;
                    if let Some(body) = self.stream_bodies.remove(&stream_id) {
                        if !body.is_empty() {
                            ps.req_bytes_total += body.len() as u64;
                            ps.req_pending.push_back(body.freeze());
                        }
                    }
                    crate::runtime::spawn(h3_tunnel_task(
                        req,
                        req_rx,
                        resp_tx,
                        self.notify.clone(),
                    ));
                    self.insert_proxy_stream(stream_id, ps);
                }
            }
        }
        // new_headers は drain 済みで既に空。容量を保持したままフィールドへ戻す。
        self.ev_new_headers = new_headers;
        // バッファ経路にならなかったストリームのトレーラは使わない（F-313）
        #[cfg(feature = "wasm")]
        self.unclassified_trailers.clear();
        // F-360: PRIORITY_UPDATE は同じ束の見出しを分類した後で当てる（同じ束で届いた要求にも当たる）
        if prio_updates {
            self.apply_priority_updates();
        }

        // --- Finished / Reset 反映 ---
        // B-648: 本文がまだ開いている要求の Finished は、リセットではないかを確かめる（`request_reset_pending`）。本文の
        // 無い要求・本文を受け取り終えた要求は確かめない
        for stream_id in finished.drain(..) {
            // 同じ周回でもうリセットと分かったストリーム（溜める経路の Data の枝の `recv_body` が `StreamReset` を受けた）。
            // その読み取りが quiche のリセットの印を消すので、ここの確かめ（`request_reset_pending`）には見えない。下の
            // リセットの始末がどこにあっても本文の終わりの印を立てない
            if !reset.is_empty() && reset.contains(&stream_id) {
                continue;
            }
            if let Some(ps) = self.proxy_streams.get_mut(&stream_id) {
                if !ps.req_eof_seen
                    && ps.req_tx.is_some()
                    && request_reset_pending(&mut self.conn, stream_id)
                {
                    reset.push(stream_id);
                    continue;
                }
                ps.req_eof_seen = true;
            } else if let Some(br) = self.buffered_reqs.get_mut(&stream_id) {
                if !br.end && request_reset_pending(&mut self.conn, stream_id) {
                    reset.push(stream_id);
                    continue;
                }
                br.end = true;
            } else {
                // 追跡していないストリーム（B-368）。本文が残っていれば消す
                self.stream_bodies.remove(&stream_id);
            }
        }
        self.ev_finished = finished;
        // 同じストリームが 2 回入っても害は無い（溜める経路の Data の枝と Finished の組は上で飛ばす）: 2 回目は表に何も無く、
        // `end_reset_request` は既にリセットした送信側・片付いたストリームには何もせず（`reset_send_side`）、記録もせず、
        // `metric_stream_close` は何度呼んでも同じ
        for stream_id in reset.drain(..) {
            // ストリームを破棄（チャネル drop でバックエンドタスクも中断）
            let ps = self.remove_proxy_stream(stream_id);
            self.end_reset_request(stream_id, ps);
        }
        self.ev_reset = reset;

        // --- 完了したバッファ経路リクエストを処理 ---
        let mut ready = std::mem::take(&mut self.ev_done);
        ready.extend(
            self.buffered_reqs
                .iter()
                .filter(|(_, b)| b.end)
                .map(|(k, _)| *k),
        );
        for stream_id in ready.drain(..) {
            did_work = true;
            let br = self.buffered_reqs.remove(&stream_id).unwrap();
            let body = self
                .stream_bodies
                .remove(&stream_id)
                .map(BytesMut::freeze)
                .unwrap_or_default();
            // B-556: 本文の長さが `content-length` と合わない要求（RFC 9114 §4.1.2 の malformed）は処理しない。
            // このストリームを H3_MESSAGE_ERROR で閉じる（以前は受け取った本文のまま処理した）
            if br.declared.is_some_and(|n| n != body.len() as u64) {
                debug!(
                    "[HTTP/3] request body length does not match content-length on stream {} from {}",
                    stream_id, self.peer_addr
                );
                let _ =
                    self.conn
                        .stream_shutdown(stream_id, quiche::Shutdown::Write, H3_MESSAGE_ERROR);
                self.metric_stream_close(stream_id);
                continue;
            }
            // B-97: メインループでは await せず、要求 Future をメインループへ渡す（`new_buffered`）。
            // 応答はストリーミング経路と同じ `ProxyStream` で送出し、完了時に
            // `drive_proxy_streams` がメトリクスを閉じる。
            let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(RESP_CHAN_CAP);
            let mut ps = ProxyStream::new_buffered(resp_rx);
            ps.prio = br.prio;
            if let Some(secs) = br.send_timeout {
                ps.send_watch.set_secs(secs);
            }
            self.insert_proxy_stream(stream_id, ps);
            self.arm_body_check();
            self.new_buffered.push((
                H3BufferedTask {
                    stream_id,
                    peer_addr: self.peer_addr,
                    client_ip: self.client_ip,
                    resp_tx: Some(resp_tx),
                    notify: self.notify.clone(),
                    cors: None,
                    head_req: false,
                    removes_server: false,
                    #[cfg(feature = "wasm")]
                    req_trailers: br.trailers,
                    #[cfg(feature = "wasm")]
                    sent_status: std::cell::Cell::new(0),
                    routed: br.routed,
                },
                br.headers,
                body,
            ));
        }
        self.ev_done = ready;

        // B-901: クライアントが STOP_SENDING で取り消した要求がある（周ごとに数えの比べ 1 つ）
        if self.conn.stopped_stream_count_remote() != self.stopped_seen {
            did_work |= self.cancel_stopped_requests();
        }

        // 部分的なレスポンスを送信（非ストリーミング経路）。
        if self.flush_partial_responses()? {
            did_work = true;
        }

        // ストリーミング駆動はメインループの毎イテレーション drive で行う（通知/タイムアウト時も
        // 確実に進めるため。ここで重複呼び出ししない）。

        Ok(did_work)
    }

    /// B-901: クライアントが STOP_SENDING で応答の受け取りをやめた要求を、RESET_STREAM と同じく全体を取り消す: 要求の側も
    /// 読むのを止め（RFC 9000 §3.5・RFC 9114 §4.1.1）、表から外して上流の往復をその場で打ち切る。応答の側の RESET_STREAM は
    /// quiche が相手の値で出す。上りだけを続ける形は作らない（応答を誰も読まない、期限の無い往復が残るため）。
    ///
    /// quiche は STOP_SENDING を h3 のイベントにせず、書くか容量を尋ねたときに `StreamStopped` を返すだけなので、上流の応答を
    /// 待っている（書く物の無い）ストリームでは誰も気づかなかった。1 件でも取り消したら `true`
    #[cold]
    #[inline(never)]
    fn cancel_stopped_requests(&mut self) -> bool {
        self.stopped_seen = self.conn.stopped_stream_count_remote();
        let conn = &mut self.conn;
        let ids: Vec<u64> = self
            .proxy_streams
            .keys()
            .chain(self.buffered_reqs.keys())
            .copied()
            .filter(|&id| response_stopped(conn, id))
            .collect();
        for &id in &ids {
            debug!("[HTTP/3] the client cancelled the request on stream {}", id);
            let _ = self
                .conn
                .stream_shutdown(id, quiche::Shutdown::Read, H3_REQUEST_CANCELLED);
            let ps = self.remove_proxy_stream(id);
            self.end_reset_request(id, ps);
        }
        !ids.is_empty()
    }

    /// B-901: 相手が接続を閉じた（quiche が片付けを待っている間。何も送れない）。残っている要求の上流の往復を、片付けの
    /// 終わり（PTO の 3 倍）を待たずに打ち切る
    #[cold]
    #[inline(never)]
    fn cancel_requests_of_closed_connection(&mut self) {
        let ids: Vec<u64> = self.proxy_streams.keys().copied().collect();
        for id in ids {
            if let Some(mut ps) = self.remove_proxy_stream(id) {
                log_streamed_request(&mut ps, self.client_ip.as_str());
            }
            self.metric_stream_close(id);
        }
    }

    /// B-648・B-650: 要求の側がリセットされたストリームを終える。h3 のリセットのイベント（`process_h3_events`）と、pump が
    /// 自分でリセットを見つけた要求（`drive_proxy_streams`）の両方がここを通る。`ps` は表から外した本文を待たずに中継する
    /// 要求（表に無ければ None）。本文の送り手は `finish` せずに捨てる（`ps` と一緒に落とす。上流へは途中で切れた本文。
    /// B-277）。応答の側を H3_REQUEST_INCOMPLETE でリセットし（RFC 9114 §4.1）、記録を 1 回し、メトリクスを閉じ、表から外す。
    ///
    /// 応答の側を閉じないもの: 応答の FIN を quiche へ渡し終えた要求、相手が STOP_SENDING で止めた応答（quiche が相手の値で
    /// リセットしている。`reset_send_side`）、veil の表に無いストリームのうち応答が送り直しを待つもの（`partial_responses`）と
    /// 応答の FIN を quiche へ渡したもの（すぐに応えた要求。まだ送っていない・ACK を受けていない応答を切らない）。表に無い
    /// ほかの要求のストリーム（見出しを処理する前にリセットされた要求）は閉じる。以前は閉じず、quiche がストリームを片付けず、
    /// クライアントの要求のストリームの枠が接続の終わりまで戻らなかった
    #[cold]
    fn end_reset_request(&mut self, stream_id: u64, ps: Option<ProxyStream>) {
        let response_open = match &ps {
            Some(ps) => !ps.resp_fin_sent,
            None => {
                self.buffered_reqs.contains_key(&stream_id)
                    || ((stream_id & 0x3) == 0
                        && !self.partial_responses.contains_key(&stream_id)
                        && !self.conn.stream_fin_written(stream_id))
            }
        };
        if response_open {
            reset_send_side(&mut self.conn, stream_id, H3_REQUEST_INCOMPLETE);
        }
        // 応答の見出しを送っていた本文を待たずに中継する要求は、送ったステータスとそこまでの本文の大きさで記録する（B-588）
        if let Some(mut ps) = ps {
            log_streamed_request(&mut ps, self.client_ip.as_str());
        }
        self.buffered_reqs.remove(&stream_id);
        self.stream_bodies.remove(&stream_id);
        self.metric_stream_close(stream_id);
    }

    /// すべてのストリーミングストリームを 1 回駆動する（req pump + resp flush）。
    ///
    /// メインループから毎イテレーション呼ばれ、フロー制御に従って `recv_body`→req チャネル、
    /// resp チャネル→`send_response`/`send_body` を進める。完了したストリームは除去する。
    ///
    /// F-151: 戻り値は「1 件でも仕事をしたか」（ストリームへ 1 バイトでも書けた / 完了した /
    /// 保留レスポンスを進めた のいずれか）。メインループはこれが `true` の間、当該接続を
    /// ダーティ集合から降ろさない（B-12 再発防止）。
    fn drive_proxy_streams(&mut self) -> bool {
        // F-360: 優先度の信号のある要求が表にある接続と、内部の urgency 0 の仕事を残したかもしれない接続
        // （[`PRIO_URGENT_WORK`]）だけ、urgency ごとに回す別の関数へ行く。分けるのはこの比較 1 回だけで、下のループは
        // 1 回の駆動（F-360 より前と同じ文の並び。ストリームごとの F-360 の文は無い）。内部の urgency 0 の仕事を作った所は、
        // 渡した `levels` に自分で印を立てる（`drive_response_flush`。このループは送れないストリームを見直さない）。
        // urgency ごとの回を同じループに入れると、表のストリームごとの比較と回のための値がループの間ずっと残り、信号の
        // 無い要求の命令数に出る（F-360 の計測）
        if self.prio_levels.bits != 0 {
            return self.drive_proxy_streams_by_urgency();
        }
        let h3 = match self.h3_conn.as_mut() {
            Some(h) => h,
            None => return false,
        };
        let conn = &mut self.conn;
        let levels = &mut self.prio_levels;
        let mut done = std::mem::take(&mut self.ev_done);
        let mut did_work = false;
        let mut send_blocked = false;
        let mut progressed = 0u64;
        for (&stream_id, ps) in self.proxy_streams.iter_mut() {
            // F-360: 1 回の駆動へ来たストリームは、前の駆動から内部の urgency 0 の仕事を持ち越して
            // いない（`PRIO_URGENT_WORK`）
            debug_assert!(
                !(ps.send_blocked() && ps.server_urgent()),
                "stream {stream_id} brought internal urgent work from an earlier drive into the single pass"
            );
            debug_assert!(!ps.in_turn);
            let before = ps.send_watch.sent;
            let (work, is_done) = drive_proxy_stream(h3, conn, stream_id, ps, levels);
            progressed += ps.send_watch.sent - before;
            did_work |= work;
            if is_done {
                done.push(stream_id);
            } else if ps.send_blocked() {
                send_blocked = true;
            }
        }
        self.send_progress += progressed;
        // B-487: 応答を送れないストリームがあれば見回りを始める（張ってあれば何もしない）
        if send_blocked {
            self.arm_body_check();
        }
        if !done.is_empty() {
            // ストリーム完了自体も「仕事をした」に含める。
            did_work = true;
        }
        for stream_id in done.drain(..) {
            // F-360: 駆動の始めに `bits` が 0 だったので、表のストリームはどれも優先度の信号が無い（urgency ごとの数は
            // 動かない。`remove_proxy_stream` を通さなくてよい）
            let ps = self.proxy_streams.remove(&stream_id);
            debug_assert!(ps.as_ref().is_none_or(|p| p.prio == H3_PRIORITY_DEFAULT));
            // B-938: この駆動の中で長い本文の列に入り、同じ駆動で終わったストリームは、列からも抜く
            if self.prio_levels.bits & PRIO_LONG != 0 {
                self.prio_levels.forget_long(stream_id);
            }
            // B-648: pump が要求の側のリセットを見つけた要求は、リセットのイベントと同じく終える
            if ps.as_ref().is_some_and(|ps| ps.req_reset) {
                self.end_reset_request(stream_id, ps);
                continue;
            }
            debug!("[HTTP/3] streaming proxy stream {} done", stream_id);
            // 本文を待たずに中継した要求は、ここ（応答を送り終えた・断った・リセットした）で 1 回記録する（B-588）
            if let Some(mut ps) = ps {
                log_streamed_request(&mut ps, self.client_ip.as_str());
            }
            self.metric_stream_close(stream_id);
        }
        self.ev_done = done;
        did_work
    }

    /// F-360: urgency ごとに回す駆動（[`Self::drive_proxy_streams`] が `PrioLevels::bits` が 0 でない接続だけ呼ぶ）。
    /// 信号のある要求がどれも同じ urgency で内部の urgency 0 の仕事も無ければ、ここでも表を 1 回回す
    #[cold]
    #[inline(never)]
    fn drive_proxy_streams_by_urgency(&mut self) -> bool {
        #[cfg(test)]
        {
            self.urgency_drives += 1;
        }
        let h3 = match self.h3_conn.as_mut() {
            Some(h) => h,
            None => return false,
        };
        let conn = &mut self.conn;
        let levels = &mut self.prio_levels;
        let mut did_work = false;
        let mut send_blocked = false;
        let mut progressed = 0u64;
        // B-938: 長い本文の隣にほかの応答が在れば、quiche の中でも後ろへ回す（どれも前の駆動で見出しを送っている）
        if self.proxy_streams.len() > 1 {
            levels.long.share(conn, &mut self.proxy_streams);
        }
        // 回す urgency のビット（小さい順に 1 回ずつ）。0 なら表を 1 回回す（要求の urgency が 1 つだけで、内部の
        // urgency 0 の仕事も無い）
        //
        // urgency ごとに回すときは、その回の urgency（`drive_level`）のストリームだけを丸ごと駆動する。接続の送信の枠
        // （MAX_DATA・輻輳窓）は `send_body` のときに取られるので、先に駆動したストリームが空いた枠を先に使う（quiche の
        // 優先度は quiche に渡した後のバイトの順だけを決める）。0 の回は、決まった応答のストリームを丸ごと、ほかの回で
        // 駆動するストリームの送り直しを待つ見出しだけを先に送る（見出しは小さく、クライアントは応答を待っている）。
        // 同じ urgency の中は表の順。各ストリームを丸ごと駆動するのは 1 回の駆動につき 1 回（回の途中で決まった応答を
        // 載せたストリームは 0 の回へ移るが、0 の回はもう済んでいる）。確保しない・並べ替えない
        let mut rest = levels.passes(self.proxy_streams.len());
        if rest != 0 {
            // 内部の urgency 0 の仕事は回しながら数え直す（表を 1 回回すときは立っていない）
            levels.set_urgent(false);
        }
        // F-408・B-938: 長い本文は、同じ urgency のほかの応答の後に、待った順に送る（ファイルからは 1 回の駆動で合わせて
        // 1 単位まで）。前に何かを送れた駆動で、ほかの応答だけが枠を使っていたら先に送る（incremental でない信号の付いた
        // 途切れない中継の隣でも交互に進む）
        let mut round = LongRound {
            budget: crate::file_reads::PULL_UNIT,
            ahead: 0,
            done: std::mem::take(&mut self.ev_done),
            send_blocked: false,
        };
        let long_first = levels.long.first;
        let mut long_sent = 0u64;
        loop {
            let level = rest.trailing_zeros() as u8;
            let long_level = (rest != 0).then_some(level);
            if long_first && levels.bits & PRIO_LONG != 0 {
                let driven = levels.drive_long(
                    h3,
                    conn,
                    &mut self.proxy_streams,
                    &self.notify,
                    long_level,
                    &mut round,
                );
                did_work |= driven.work;
                long_sent += driven.sent;
            }
            for (&stream_id, ps) in self.proxy_streams.iter_mut() {
                if ps.in_turn {
                    // `drive_long` が駆動する（見出しは送り終えている）
                    continue;
                }
                let before = ps.send_watch.sent;
                if rest != 0 && ps.drive_level() != level {
                    if level == 0 && ps.head_pending.is_some() {
                        did_work |= drive_pending_head(h3, conn, stream_id, ps);
                        progressed += ps.send_watch.sent - before;
                    }
                    continue;
                }
                let (work, is_done) = drive_proxy_stream(h3, conn, stream_id, ps, levels);
                progressed += ps.send_watch.sent - before;
                did_work |= work;
                if is_done {
                    round.done.push(stream_id);
                } else if ps.send_blocked() {
                    send_blocked = true;
                    if ps.server_urgent() {
                        // 次の駆動も urgency ごとに回す（前の駆動から持ち越した仕事も、ここで数え直す）
                        levels.set_urgent(true);
                    }
                }
            }
            if !long_first && levels.bits & PRIO_LONG != 0 {
                let driven = levels.drive_long(
                    h3,
                    conn,
                    &mut self.proxy_streams,
                    &self.notify,
                    long_level,
                    &mut round,
                );
                did_work |= driven.work;
                long_sent += driven.sent;
            }
            rest &= rest.wrapping_sub(1);
            if rest == 0 {
                break;
            }
        }
        // 何も送れなかった駆動は印を変えない（枠を使い切った駆動の後は、送ったパケット・読みの終わりの通知で、枠が開く前に
        // もう 1 回回る。そこで下ろすと、次の枠もまたほかの応答が先に取る）
        if long_sent > 0 {
            levels.long.first = false;
        } else if progressed > 0 {
            levels.long.first = true;
        }
        levels.settle_long();
        self.send_progress += progressed + long_sent;
        // B-487: 応答を送れないストリームがあれば見回りを始める（張ってあれば何もしない）
        let mut done = round.done;
        if send_blocked || round.send_blocked {
            self.arm_body_check();
        }
        if !done.is_empty() {
            // ストリーム完了自体も「仕事をした」に含める。
            did_work = true;
        }
        for stream_id in done.drain(..) {
            let ps = self.remove_proxy_stream(stream_id);
            // B-648: pump が要求の側のリセットを見つけた要求は、リセットのイベントと同じく終える
            if ps.as_ref().is_some_and(|ps| ps.req_reset) {
                self.end_reset_request(stream_id, ps);
                continue;
            }
            debug!("[HTTP/3] streaming proxy stream {} done", stream_id);
            // 本文を待たずに中継した要求は、ここ（応答を送り終えた・断った・リセットした）で 1 回記録する（B-588）
            if let Some(mut ps) = ps {
                log_streamed_request(&mut ps, self.client_ip.as_str());
            }
            self.metric_stream_close(stream_id);
        }
        self.ev_done = done;
        did_work
    }

    /// リクエストをストリーミング適格・バッファ・即時応答済みに分類する（F-32）。
    ///
    /// ストリーミング適格条件: **Proxy バックエンド + バッファリング非 Full + 非 gRPC +
    /// WASM モジュール非適用 + 平文バックエンド（TLS 以外）+ セキュリティ許可**。
    /// セキュリティ拒否は（大容量アップロードを溜め込まないよう）**即時に拒否応答**して
    /// `Handled` を返す。それ以外の非適格（メトリクス・非 Proxy・404・gRPC・full・wasm・
    /// TLS・サーバ選択失敗）は `Buffer` を返し、既存の `handle_request` が処理する。
    /// 検査を通した後で `Buffer` にする要求は、検査したルートと検査の印を `classify_buffer` でタスクへ渡す（タスクは
    /// 検査し直さず、ルートも引き直さない。B-552・B-553）。
    ///
    /// `declared` は `h3_check_field_section` が読んだ `content-length` の値（ヘッダを読み直さない。B-556）。
    fn classify(
        &mut self,
        stream_id: u64,
        headers: &[h3::Header],
        more_frames: bool,
        declared: Option<u64>,
    ) -> Decision {
        self.classify_body_timeout = 0;
        self.classify_send_timeout = None;
        self.classify_routed = None;
        // --- 疑似ヘッダ + 必要ヘッダを抽出 ---
        let mut method: Option<&[u8]> = None;
        let mut path: Option<&[u8]> = None;
        let mut authority: &[u8] = b"";
        let mut protocol: Option<&[u8]> = None;
        let content_length = declared.map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX));
        let mut accept_encoding: Option<&[u8]> = None;
        let mut user_agent: &[u8] = b"";
        let mut prio = H3PriorityLines::new();
        for h in headers {
            let name = h.name();
            if name == b":method" {
                method = Some(h.value());
            } else if name == b":path" {
                path = Some(h.value());
            } else if name == b":authority" {
                authority = h.value();
            } else if name == b":protocol" {
                // 拡張 CONNECT（`h3_check_field_section` が広告済みの CONNECT にだけ許している。F-288）
                protocol = Some(h.value());
            } else if name.eq_ignore_ascii_case(b"accept-encoding") {
                accept_encoding = Some(h.value());
            } else if name.eq_ignore_ascii_case(b"user-agent") {
                user_agent = h.value();
            } else if name == b"priority" {
                // F-360: 要求の優先度（RFC 9218 §4。フィールド名は小文字だけが届く: `h3_check_field_section` が大文字を
                // 断る）。複数の行は 1 つの値をつないだもの（RFC 8941 §4.2。重ね方は `H3PriorityLines`）
                prio = prio.line(h.value());
            }
        }
        // F-360: 見出しより前に届いた PRIORITY_UPDATE は quiche に残っている（§7: 見出しより勝つ）
        let mut prio = prio.value();
        if self.prio_early {
            prio = self.take_early_priority(stream_id, prio);
        }
        self.classify_prio = prio;
        let method = method.unwrap_or(b"GET");
        let path = path.unwrap_or(b"/");

        // F-101: H1 と同等のリクエストヘッダサイズ上限（RFC 6585 / 431）。
        // 巨大 QPACK 展開ヘッダによるメモリ枯渇をストリーム処理前に拒否する。
        // B-482: フィールドの数（64）も見て、トンネル（拡張 CONNECT）の前に置く（以前はトンネルが検査の前に抜けていた）
        let (header_block, header_count) = h3_request_header_section(headers);
        if let Some(status) =
            crate::l7::request_header_limit_status(header_block, header_count, path.len())
        {
            // 相手が要求ごとに起こせるので debug!（B-235）
            debug!(
                "[HTTP/3] request headers over the limit: {} bytes, {} fields (status {})",
                header_block, header_count, status
            );
            let msg = crate::l7::request_header_limit_message(status);
            let _ = self.send_error_response(stream_id, status, msg);
            log_access(
                method,
                authority,
                path,
                user_agent,
                content_length as u64,
                status,
                msg.len() as u64,
                Instant::now(),
                self.client_ip.as_str(),
                "",
            );
            return Decision::Handled;
        }

        // B-308: `:protocol` の無い CONNECT（トンネル）は扱わない（以前は `:path` が無いので `/` として上流へ転送され得た）
        if method == b"CONNECT" {
            // F-288: 拡張 CONNECT（RFC 9220）はトンネルの中継のタスクへ（メインループでは待たない。B-97）
            if let Some(protocol) = protocol {
                return Decision::Tunnel(Box::new(crate::proxy::ws_tunnel::TunnelRequest {
                    path: Bytes::copy_from_slice(path),
                    authority: Bytes::copy_from_slice(authority),
                    protocol: Bytes::copy_from_slice(protocol),
                    header_size: header_block,
                    #[cfg(feature = "wasm")]
                    scheme: "https",
                    headers: headers
                        .iter()
                        .filter(|h| !h.name().starts_with(b":"))
                        .map(|h| {
                            (
                                Bytes::copy_from_slice(h.name()),
                                Bytes::copy_from_slice(h.value()),
                            )
                        })
                        .collect(),
                    // B-562: 接続の IP の文字列を写す（`Copy`。確保しない）。トンネルを開かない接続は払わない
                    h3_client_ip: Some(self.client_ip),
                    client_addr: self.peer_addr,
                    redirect_https: None,
                    #[cfg(feature = "handler")]
                    tls: true,
                    start: crate::logging::request_start_instant(),
                }));
            }
            let msg: &[u8] = b"Method Not Allowed";
            let _ = self.send_error_response(stream_id, 405, msg);
            log_access(
                method,
                authority,
                b"",
                user_agent,
                content_length as u64,
                405,
                msg.len() as u64,
                Instant::now(),
                self.client_ip.as_str(),
                "",
            );
            return Decision::Handled;
        }

        let config = CURRENT_CONFIG.load();

        // メトリクスエンドポイントはバッファ経路（handle_request が配信、GET・ボディなし）。
        {
            let prom = &config.prometheus_config;
            if prom.enabled {
                if let Ok(p) = std::str::from_utf8(path) {
                    let p2 = p.split('?').next().unwrap_or(p);
                    if p2 == prom.path {
                        return Decision::Buffer;
                    }
                }
            }
        }

        // B-483: 管理 API（`/__admin/*`）・キャッシュの PURGE はバッファ経路（`handle_request` が経路の解決の前に応える。
        // HTTP/1.1・HTTP/2 と同じ。以前は普通のルートへ流れ、管理のトークンごと上流へ送られ得た）
        #[cfg(feature = "admin")]
        if crate::proxy::is_admin_request(&config.admin_config, method, path) {
            return Decision::Buffer;
        }

        // --- ルーティング ---
        let query_start = path.iter().position(|&b| b == b'?');
        let raw_query: &[u8] = query_start.map(|i| &path[i + 1..]).unwrap_or(b"");
        let path_wo_query = query_start.map(|i| &path[..i]).unwrap_or(path);

        // 経路の解決用のヘッダ（疑似ヘッダを除く）は要求ごとに `Vec` へ集めず、配列に並べる（F-337）
        let peer_addr = &self.peer_addr;
        let backend_result = crate::l7::with_route_headers(
            headers
                .iter()
                .filter(|h| !h.name().starts_with(b":"))
                .map(|h| (h.name(), h.value())),
            |headers_raw| {
                crate::l7::resolve_route_in(
                    &config,
                    authority,
                    path_wo_query,
                    method,
                    headers_raw,
                    raw_query,
                    peer_addr,
                    false,
                )
            },
        );

        // F-324: バッファ経路へ回す要求には、ここで引いたルートを渡す（タスクは設定を読み直さず、ルートも引き直さない）。
        // 渡し方は `classify_buffer`（検査の前と後で違う。B-553）。ストリーミングにする要求は、ここで選んだ値
        // （重み付き分割は下見でも引く。B-551）でそのまま中継する
        let route = match backend_result {
            Some(b) => b,
            None => {
                self.classify_routed = Some(ClassifiedRoute::unchecked(&config, None));
                return Decision::Buffer; // handle_request -> 404（gRPC 含む）
            }
        };
        let (prefix, backend) = (&route.prefix, &route.backend);
        // B-274: 本文の受信が止まったら打ち切る秒数（ストリーミング・バッファの両経路）
        self.classify_body_timeout = backend.security().client_body_timeout_secs;

        // F-209 #5: 要求本文をストリーミングで受けるハンドラ（gRPC のルート等）は、本文を待たずに呼んで
        // 届いた順に流す（HTTP/2 と同じ全二重）。本文の無い要求・それ以外のハンドラはバッファ経路。
        #[cfg(feature = "handler")]
        if let Backend::Handler(entry, _, modules, comp) = backend {
            // B-317: Proxy-Wasm のあるルートはバッファ経路で要求のフェーズを通す（ストリーミングの経路は
            // Wasm を走らせず、HEADERS で終えないだけで Wasm の認可を素通りできた。F14）
            if !entry.streaming_request
                || !more_frames
                || modules.as_ref().is_some_and(|m| !m.is_empty())
            {
                return self.classify_buffer(&config, route, None);
            }
            let security = backend.security();
            // F-266: ストリーミング受信のハンドラは本文の大きさを見ない（HTTP/2 と同じ）
            let check = check_security(
                security,
                self.client_ip.as_str(),
                method,
                header_block,
                0,
                false,
            );
            if check != SecurityCheckResult::Allowed {
                let status = check.status_code();
                let msg = check.message();
                let _ = self.send_error_response(stream_id, status, msg);
                log_access(
                    method,
                    authority,
                    path,
                    user_agent,
                    content_length as u64,
                    status,
                    msg.len() as u64,
                    Instant::now(),
                    self.client_ip.as_str(),
                    "",
                );
                return Decision::Handled;
            }
            let mut hdrs: Vec<(Bytes, Bytes)> = Vec::with_capacity(headers.len() + 1);
            let mut has_host = false;
            for h in headers.iter().filter(|h| !h.name().starts_with(b":")) {
                has_host |= h.name().eq_ignore_ascii_case(b"host");
                hdrs.push((
                    Bytes::copy_from_slice(h.name()),
                    Bytes::copy_from_slice(h.value()),
                ));
            }
            if !has_host && !authority.is_empty() {
                hdrs.push((
                    Bytes::from_static(b"host"),
                    Bytes::copy_from_slice(authority),
                ));
            }
            let req = crate::api::dispatch::build_request(
                Bytes::copy_from_slice(method),
                Bytes::copy_from_slice(path),
                hdrs,
                Bytes::new(),
                self.client_ip.as_str(),
                crate::api::request::HttpVersion::Http3,
            );
            return Decision::StreamHandler(Box::new(H3HandlerStream {
                entry: entry.clone(),
                comp: comp.clone(),
                req,
                // F-266: ストリーミング受信のハンドラは本文の累計に上限を掛けない（HTTP/2・HTTP/1.1 と同じ。
                // gRPC はメッセージごと、multipart はパートごとに上限を見る）
                max_request_body: 0,
                cors: security.cors_actual.clone(),
                log: H3AccessLog {
                    method: Bytes::copy_from_slice(method),
                    authority: Bytes::copy_from_slice(authority),
                    path: Bytes::copy_from_slice(path),
                    user_agent: Bytes::copy_from_slice(user_agent),
                    client_ip: self.client_ip,
                },
            }));
        }

        // Proxy バックエンドのみストリーミング対象。
        let (upstream_group, path_compression, buffering, _modules, route_cache) = match backend {
            Backend::Proxy(ug, _sec, comp, buf, cache, mods) => {
                (ug.clone(), comp.clone(), buf.clone(), mods.clone(), cache)
            }
            _ => return self.classify_buffer(&config, route, None),
        };

        // gRPC（トレーラー）はバッファ経路。Full バッファでも gRPC は専用経路で処理される。
        #[cfg(feature = "grpc")]
        let is_grpc = Self::is_grpc_request(headers);
        #[cfg(not(feature = "grpc"))]
        let is_grpc = false;

        // バッファリング full は gRPC 以外で全バッファ経路（F-97: gRPC は Full をバイパス）。
        if buffering.mode == crate::buffering::BufferingMode::Full && !is_grpc {
            // B-487: 溜めた応答を送れない状態は `client_write_timeout_secs` まで待つ（HTTP/1.1 と同じ）
            self.classify_send_timeout = Some(buffering.client_write_timeout_secs);
            return self.classify_buffer(&config, route, None);
        }
        // WASM モジュール適用ありはボディ全体が必要 → バッファ経路。
        #[cfg(feature = "wasm")]
        if _modules
            .as_deref()
            .map(|m: &crate::wasm_plugin_config::ModuleList| !m.is_empty())
            .unwrap_or(false)
        {
            return self.classify_buffer(&config, route, None);
        }

        // セキュリティチェック（ストリーミング適格は早期拒否でアップロードを溜めない）。
        let security = backend.security();
        let check = check_security(
            security,
            self.client_ip.as_str(),
            method,
            header_block,
            content_length,
            false,
        );
        if check != SecurityCheckResult::Allowed {
            let status = check.status_code();
            let msg = check.message();
            let _ = self.send_error_response(stream_id, status, msg);
            log_access(
                method,
                authority,
                path,
                user_agent,
                content_length as u64,
                status,
                msg.len() as u64,
                Instant::now(),
                self.client_ip.as_str(),
                "",
            );
            return Decision::Handled;
        }

        // ここから後でバッファ経路へ回す要求は、検査したルートと検査の印をタスクへ渡す（タスクは検査し直さない。
        // 検査し直すとレート制限を 1 要求で 2 回数える。B-552。ルートを引き直して別のルートを検査せずに使わない。B-553）

        // B-481: 上流を選んだ後でバッファ経路へ回すと、バッファ経路がもう一度選んでラウンドロビン・重み付けのカウンタが
        // 1 要求で 2 つ進む。選ぶ前に分かる分はここで決める（gRPC を HTTP/1.1 の上流へ送る構成・http2 feature の無い
        // ビルドの h2c の上流）
        if is_grpc && !upstream_group.all_servers_h2() {
            return self.classify_buffer(&config, route, Some(None));
        }
        #[cfg(not(feature = "http2"))]
        if upstream_group.use_h2c() || upstream_group.servers.iter().any(|s| s.target.use_h2c) {
            return self.classify_buffer(&config, route, Some(None));
        }

        // キャッシュ（HTTP/1.1・HTTP/2 と共有。F-257）。上流を選ぶ前に引く（当たりで負荷分散の順番を進めない。
        // B-481）。当たりはバッファ経路で返す。外れは応答を取り込む（この後でバッファ経路へ回すときは結果を渡す）
        let cache_ctx = match crate::proxy::cache_lookup::lookup(
            route_cache,
            method,
            authority,
            path,
            h3_header_pairs(headers),
        ) {
            crate::proxy::cache_lookup::CacheLookup::Bypass => None,
            crate::proxy::cache_lookup::CacheLookup::Miss(c) => Some(c),
            hit => return self.classify_buffer(&config, route, Some(Some(hit))),
        };

        // サーバ選択（F-97: Consistent Hash header/cookie キー対応）。
        let server = match upstream_group.select_with_header_fn(self.client_ip.as_str(), |name| {
            headers
                .iter()
                .find(|h| h.name().eq_ignore_ascii_case(name))
                .map(|h| h.value())
        }) {
            Some(s) => s.clone(),
            None => {
                // handle_request -> 502
                let cache = cache_ctx.map(crate::proxy::cache_lookup::CacheLookup::Miss);
                return self.classify_buffer(&config, route, Some(cache));
            }
        };

        // F-171: h2c 上流は多重化接続（F-174）のストリームで全二重に中継する（gRPC を含む。
        // トレーラーは RespMsg::Trailers）。http2 feature が無ければ従来どおりバッファ経路。
        let h2_upstream = server.target.use_h2c || upstream_group.use_h2c();
        #[cfg(not(feature = "http2"))]
        if h2_upstream {
            let cache = cache_ctx.map(crate::proxy::cache_lookup::CacheLookup::Miss);
            return self.classify_buffer(&config, route, Some(cache));
        }
        // F-175: HTTPS 上流は ALPN で HTTP/2 を試す（HTTP/1.1 しか話さないと分かっている上流は除く）。
        // 試す場合も、上流が HTTP/1.1 を選んだときのために HTTP/1.1 の要求 head を作っておく。
        #[cfg(feature = "http2")]
        let h2_tls = server.target.h2_over_tls() && {
            let addr = server.target.conn_addr();
            let key = crate::http_utils::PoolKeyStr::tls_addr(
                addr.as_str(),
                server.target.sni(),
                upstream_group.tls_profile(),
            );
            !crate::http2::upstream_mux::https_known_h1(key.as_str())
        };
        #[cfg(not(feature = "http2"))]
        let h2_tls = false;
        // gRPC を HTTP/1.1 上流へ送る構成はバッファ経路（従来どおり）。B-481 の後にここへ来るのは、HTTPS の上流が
        // HTTP/1.1 しか話さないと分かったときだけ（バッファ経路が選び直す）
        if is_grpc && !h2_upstream && !h2_tls {
            let cache = cache_ctx.map(crate::proxy::cache_lookup::CacheLookup::Miss);
            return self.classify_buffer(&config, route, Some(cache));
        }

        // --- リクエスト head 構築 ---
        let client_encoding = accept_encoding
            .map(crate::config::ClientAccept::parse)
            .unwrap_or(crate::config::ClientAccept::NONE);
        let compression = resolve_http3_compression_config(&path_compression, &config.http3_config);
        let added = crate::proxy::expanded_added_headers(
            security,
            self.client_ip.as_str(),
            authority,
            std::str::from_utf8(path).unwrap_or("/"),
            crate::pool::ViaProto::Http3,
        );
        #[cfg(feature = "http2")]
        let h2 = (h2_upstream || h2_tls).then(|| {
            // gRPC はサービス/メソッドのフルパスを保持する（B-39）。
            let final_path = compute_upstream_request_path(
                std::str::from_utf8(path).unwrap_or("/"),
                prefix,
                &server.target.path_prefix,
                is_grpc,
            );
            crate::http3_stream::H2Upstream {
                method: Bytes::copy_from_slice(method),
                path: Bytes::from(final_path),
                authority: Bytes::copy_from_slice(server.target.host.as_bytes()),
                headers: pack_h3_request_headers(headers, security, &added),
                connect_timeout: Duration::from_secs(security.backend_connect_timeout_secs),
            }
        });
        #[cfg(feature = "http2")]
        let request_head = if h2_upstream {
            Vec::new()
        } else {
            let final_path = compute_backend_path(&server.target, path, prefix);
            build_h1_request_head(
                &server.target,
                method,
                &final_path,
                headers,
                security,
                &added,
            )
        };
        #[cfg(not(feature = "http2"))]
        let request_head = {
            let final_path = compute_backend_path(&server.target, path, prefix);
            build_h1_request_head(
                &server.target,
                method,
                &final_path,
                headers,
                security,
                &added,
            )
        };

        // F-44: TLS バックエンドもストリーミング対象（バックエンドタスクが全二重 TLS で貫通）。
        let use_tls = server.target.use_tls;
        let sni = server.target.sni().to_string();
        let tls_profile = upstream_group.tls_profile();

        // 結果を記録するグループだけ: HalfOpen のサーキットブレーカーのプローブを使う（要求のタスクが記録するか、クライアントが
        // 去ったら返す。B-651）
        let resilience = upstream_group.records_outcomes(&server).then(|| {
            server.admit();
            upstream_group.clone()
        });
        Decision::Stream(crate::http3_stream::BackendTaskParams {
            server,
            resilience,
            resp_status: std::cell::Cell::new(0),
            request_head,
            has_request_body: more_frames,
            compression,
            client_encoding,
            timeout_secs: crate::http3_stream::UPSTREAM_STALL_SECS,
            max_request_body: security.max_request_body_size as u64,
            use_tls,
            sni,
            tls_profile,
            pool_max_idle: security.max_idle_connections_per_host,
            pool_idle_timeout_secs: security.idle_connection_timeout_secs,
            // B-417: メソッドは大文字小文字を区別する（RFC 9110 §9.1）。`:method` はそのまま上流へ送るので、`head` を HEAD と
            // 見て本文を読まないと、上流が送った本文を残したまま接続をプールへ戻した
            no_response_body: method == b"HEAD",
            retry_idempotent: crate::http_utils::is_idempotent_method(method),
            #[cfg(feature = "http2")]
            h2,
            cors: security.cors_actual.clone(),
            resp_policy: security
                .has_response_header_ops()
                .then(|| backend.security_arc().clone()),
            cache: RefCell::new(cache_ctx),
            head_sent: Cell::new(false),
        })
    }

    /// `classify` が要求をバッファ経路へ回す（ルートを引いた後）。`checked` は `classify` がこのルートで
    /// `[route.security]` を検査して通したときだけ `Some`（中身はこのルートで引いたキャッシュの結果。`None` は引いていない）。
    ///
    /// B-553: 検査の印はそのルートと一緒にだけ渡す（トラフィック制御の選んだ値も移して渡す。タスクはこのルートで処理し、
    /// 検査し直さない）。検査していないルートは、ワーカーの表の値だけ渡す（トラフィック制御の選んだ値は下見では
    /// フォルトの中断を引いていない〈中断の可能性があれば中断の応答になる〉ので渡さない。タスクが引き直して検査する）
    #[inline]
    fn classify_buffer(
        &mut self,
        config: &crate::config::RuntimeConfig,
        route: crate::l7::RouteMatch,
        checked: Option<Option<crate::proxy::cache_lookup::CacheLookup>>,
    ) -> Decision {
        self.classify_routed = match (checked, route) {
            (Some(cache), route) => Some(ClassifiedRoute::checked(config, route, cache)),
            (None, crate::l7::RouteMatch::Worker(t)) => {
                Some(ClassifiedRoute::unchecked(config, Some(t)))
            }
            (None, crate::l7::RouteMatch::Owned(_)) => None,
        };
        Decision::Buffer
    }

    /// レスポンス送信ヘルパー
    ///
    /// HTTP/3 レスポンスを送信します。StreamBlocked エラーが発生した場合は
    /// 部分レスポンスとして保存し、後で flush_partial_responses() で再送します。
    fn send_response(
        &mut self,
        stream_id: u64,
        status: u16,
        headers: &[(&[u8], &[u8])],
        body: Option<&[u8]>,
    ) -> io::Result<()> {
        debug!(
            "[HTTP/3] send_response called: stream_id={}, status={}, h3_conn={}",
            stream_id,
            status,
            self.h3_conn.is_some()
        );

        let h3_conn = match &mut self.h3_conn {
            Some(h3) => h3,
            None => {
                warn!("[HTTP/3] h3_conn is None, cannot send response");
                return Ok(());
            }
        };

        // ステータスを含むヘッダーを構築（itoa::Buffer使用でヒープ割り当て削減）
        let mut status_buf = itoa::Buffer::new();
        let status_str = status_buf.format(status);
        // 借用ヘッダ（`HeaderRef`）で渡す。`h3::Header::new` は名前と値を毎回 `Vec` に
        // コピーするため、応答ごとにヘッダ数 × 2 回の確保になっていた。
        let mut h3_headers: Vec<h3::HeaderRef<'_>> = Vec::with_capacity(headers.len() + 2);
        h3_headers.push(h3::HeaderRef::new(b":status", status_str.as_bytes()));

        // B-46: headers に既に content-length が含まれるか、既存のヘッダー走査
        // ループに検査を織り込んで判定する（追加の走査を増やさない）。
        let mut has_content_length = false;
        for (name, value) in headers {
            if *name != b":status" {
                if name.eq_ignore_ascii_case(b"content-length") {
                    has_content_length = true;
                }
                h3_headers.push(h3::HeaderRef::new(name, value));
            }
        }

        // Content-Length を追加（itoa::Buffer使用）。
        // B-46: プロキシ応答では merge_response_headers_and_trailers が
        // バックエンド（例: nginx）由来の content-length を残すため、ここで
        // 無条件に追加すると content-length が重複する。nghttp3 は重複
        // content-length を malformed message として H3_MESSAGE_ERROR で
        // 拒否し、ヘッダ受信直後にストリームを停止する（ボディ 0 バイト・
        // 全リクエスト失敗）。headers に既に含まれる場合は追加しない。
        let mut len_buf = itoa::Buffer::new();
        if !has_content_length {
            if let Some(body_data) = body {
                let len_str = len_buf.format(body_data.len());
                h3_headers.push(h3::HeaderRef::new(b"content-length", len_str.as_bytes()));
            }
        }

        // ヘッダー送信（要求の優先度で。F-360）
        let has_body = body.is_some() && body.is_some_and(|b| !b.is_empty());
        let prio = self.classify_prio;
        // B-938: 直接の応答は表に載らないので、quiche の中で長い本文の後ろにならないように、ここで長い本文を後ろへ回す
        if self.prio_levels.bits & PRIO_LONG != 0 {
            self.prio_levels
                .long
                .share(&mut self.conn, &mut self.proxy_streams);
        }
        match h3_send_head(
            h3_conn,
            &mut self.conn,
            stream_id,
            &h3_headers,
            prio,
            !has_body,
        ) {
            Ok(()) => {
                debug!("[HTTP/3] Response headers sent for stream {}", stream_id);
            }
            Err(h3::Error::StreamBlocked) => {
                // B-43: ヘッダ未送出のまま保留する。従来はボディだけ保存し
                // 再送で send_body を先に呼んで FrameUnexpected になっていた。
                // 構築済みヘッダを move で保存し、head=Some の間はヘッダ未送出とみなす。
                // ボディ無し応答（リダイレクト・エラー）も保存して無言消失を防ぐ。
                debug!("[HTTP/3] Stream {} blocked, will retry later", stream_id);
                self.partial_responses.insert(
                    stream_id,
                    PartialResponse {
                        // 保留時だけ所有ヘッダへ変換する（稀な経路）。
                        head: Some(
                            h3_headers
                                .iter()
                                .map(|h| h3::Header::new(h.name(), h.value()))
                                .collect(),
                        ),
                        body: body.map(|b| b.to_vec()).unwrap_or_default(),
                        written: 0,
                        send_watch: crate::l7::SendStallWatch::new(),
                        prio,
                    },
                );
                self.arm_body_check();
                return Ok(());
            }
            Err(e) => {
                log_h3_send_error("send_response error", stream_id, &e);
                return Ok(());
            }
        }

        // ボディ送信
        if let Some(body_data) = body {
            if !body_data.is_empty() {
                match h3_conn.send_body(&mut self.conn, stream_id, body_data, true) {
                    Ok(written) => {
                        debug!(
                            "[HTTP/3] Response body sent: {} bytes for stream {}",
                            written, stream_id
                        );
                        // 部分的にしか送信できなかった場合（B-43: ヘッダは送出済みなので head=None）
                        if written < body_data.len() {
                            self.partial_responses.insert(
                                stream_id,
                                PartialResponse {
                                    head: None,
                                    body: body_data.to_vec(),
                                    written,
                                    send_watch: crate::l7::SendStallWatch::new(),
                                    prio,
                                },
                            );
                            self.arm_body_check();
                        }
                    }
                    Err(h3::Error::Done) => {
                        // バッファがいっぱい、後で再送（B-43: ヘッダは送出済みなので head=None）
                        debug!(
                            "[HTTP/3] Body buffer full for stream {}, queuing for later",
                            stream_id
                        );
                        self.partial_responses.insert(
                            stream_id,
                            PartialResponse {
                                head: None,
                                body: body_data.to_vec(),
                                written: 0,
                                send_watch: crate::l7::SendStallWatch::new(),
                                prio,
                            },
                        );
                        self.arm_body_check();
                    }
                    Err(e) => log_h3_send_error("send_body error", stream_id, &e),
                }
            }
        }

        Ok(())
    }

    /// エラーレスポンス送信
    fn send_error_response(&mut self, stream_id: u64, status: u16, body: &[u8]) -> io::Result<()> {
        debug!(
            "[HTTP/3] Sending error response: status={}, body_len={}",
            status,
            body.len()
        );
        // `server` は `[server] server_header_enabled` のときだけ（B-271）
        let server = crate::pool::get_server_header_guard();
        let with_server: [(&[u8], &[u8]); 2] = [
            (b"content-type", b"text/plain"),
            (b"server", server.as_ref().map_or(&[][..], |g| g.value())),
        ];
        let n = if server.is_some() { 2 } else { 1 };
        let result = self.send_response(stream_id, status, &with_server[..n], Some(body));
        debug!("[HTTP/3] Error response send result: {:?}", result.is_ok());
        result
    }

    /// gRPC リクエストかどうかを判定
    ///
    /// Content-Type ヘッダーが `application/grpc` で始まる場合にgRPCリクエストと判定。
    #[cfg(feature = "grpc")]
    fn is_grpc_request(headers: &[h3::Header]) -> bool {
        for header in headers {
            if header.name().eq_ignore_ascii_case(b"content-type") {
                return crate::grpc::headers::is_grpc_content_type(header.value());
            }
        }
        false
    }

    /// B-43: 保留中の部分レスポンスを 1 エントリ分だけ再送する共通ヘルパー。
    ///
    /// `flush_partial_responses` と `handle_writable_streams` の双方から使い、
    /// ヘッダ→ボディの送出順序を一元管理する。戻り値 `true` = 完了（エントリ削除可）。
    ///
    /// - `pr.head` が Some の間はまだ HEADERS 未送出。まず `send_response` で送る:
    ///   - Ok → head を None にしてボディ送出フェーズへ続行（ボディ空なら完了）。
    ///   - StreamBlocked → エントリを保持（`false`）し次回再試行。
    ///   - その他エラー → warn の上で破棄（`true`）。
    /// - ボディは既存どおり `send_body(fin=true)`。Ok で written 加算、全量送出で完了。
    ///   Done は保持、その他エラーは warn の上で破棄。
    fn try_flush_partial(
        h3_conn: &mut h3::Connection,
        conn: &mut H3Conn,
        stream_id: u64,
        pr: &mut PartialResponse,
    ) -> bool {
        // まず未送出ヘッダを送る。
        if let Some(head) = &pr.head {
            match h3_send_head(h3_conn, conn, stream_id, head, pr.prio, pr.body.is_empty()) {
                Ok(()) => {
                    debug!(
                        "[HTTP/3] Deferred response headers sent for stream {}",
                        stream_id
                    );
                    pr.head = None;
                    pr.send_watch.sent += 1;
                    // ボディ無し応答（リダイレクト等）はヘッダ送出で完了。
                    if pr.body.is_empty() {
                        return true;
                    }
                    // ボディありなら同一呼び出しで送出フェーズへ続行。
                }
                Err(h3::Error::StreamBlocked) => {
                    // まだ HEADERS を送れない。エントリを保持して次回再試行。
                    debug!("[HTTP/3] Stream {} still blocked (headers)", stream_id);
                    return false;
                }
                Err(e) => {
                    log_h3_send_error("deferred send_response error", stream_id, &e);
                    return true;
                }
            }
        }

        // ボディ送出。
        if pr.written < pr.body.len() {
            match h3_conn.send_body(conn, stream_id, &pr.body[pr.written..], true) {
                Ok(sent) => {
                    pr.written += sent;
                    pr.send_watch.sent += sent as u64;
                    debug!(
                        "[HTTP/3] Deferred body sent for stream {}: {}/{}",
                        stream_id,
                        pr.written,
                        pr.body.len()
                    );
                    pr.written >= pr.body.len()
                }
                Err(h3::Error::Done) => {
                    // まだブロックされている。保持して次回再試行。
                    debug!("[HTTP/3] Stream {} still blocked (body)", stream_id);
                    false
                }
                Err(e) => {
                    log_h3_send_error("deferred send_body error", stream_id, &e);
                    true
                }
            }
        } else {
            // ボディ全量送出済み。
            true
        }
    }

    /// 部分的なレスポンスをフラッシュする。
    ///
    /// F-151: 戻り値は「1 件でも進捗があったか」（ヘッダ/ボディ送出 or 完了）。
    /// `process_h3_events` がダーティ集合を降ろすかどうかの判定に使う。
    ///
    /// F-360: ここにあるのは `classify` が直接返した決まった応答（4xx）だけで、どれも内部の urgency 0 の仕事なので
    /// urgency ごとに回し分けない（1 つの回）。メインループの 1 周で `drive_proxy_streams` より前に回る
    /// （`handle_writable_streams` と `process_h3_events` の終わり）
    fn flush_partial_responses(&mut self) -> io::Result<bool> {
        let h3_conn = match &mut self.h3_conn {
            Some(h3) => h3,
            None => return Ok(false),
        };

        let mut completed = Vec::new();
        let mut did_work = false;
        let mut progressed = 0u64;
        for (&stream_id, pr) in &mut self.partial_responses {
            // 進捗判定用に呼び出し前の状態を控える（try_flush_partial 自体は変更しない）。
            let head_present_before = pr.head.is_some();
            let before = pr.send_watch.sent;
            let flushed = Self::try_flush_partial(h3_conn, &mut self.conn, stream_id, pr);
            progressed += pr.send_watch.sent - before;
            if flushed {
                completed.push(stream_id);
                did_work = true;
            } else if pr.head.is_some() != head_present_before {
                // 未完了でもヘッダを送れた＝進捗あり。本文が一部だけ進んだのは、送れる量を使い切った
                // ということなので再投入しない（handle_writable_streams・streaming.rs の Partial と同じ。v0.8.0）
                did_work = true;
            }
        }
        self.send_progress += progressed;
        for stream_id in completed {
            self.partial_responses.remove(&stream_id);
        }

        Ok(did_work)
    }

    /// 書き込み可能なストリームを処理（quiche パターン）
    ///
    /// conn.writable() で書き込み可能になったストリームに対して、
    /// 保留中の部分レスポンスを再送します。
    ///
    /// F-151: 戻り値は「1 件でも進捗があったか」。B-12 再発防止のため、
    /// ダーティ集合を降ろすかどうかの判定に使う（進捗があれば次イテレーションでも
    /// もう一度見る）。
    fn handle_writable_streams(&mut self) -> io::Result<bool> {
        let h3_conn = match &mut self.h3_conn {
            Some(h3) => h3,
            None => return Ok(false),
        };

        // 書き込み可能なストリームを収集
        let writable_streams: Vec<u64> = self.conn.writable().collect();

        let mut completed = Vec::new();
        let mut did_work = false;
        for stream_id in writable_streams {
            // 部分レスポンスがあるかチェック
            if let Some(pr) = self.partial_responses.get_mut(&stream_id) {
                let head_present_before = pr.head.is_some();
                let before = pr.send_watch.sent;
                let flushed = Self::try_flush_partial(h3_conn, &mut self.conn, stream_id, pr);
                self.send_progress += pr.send_watch.sent - before;
                if flushed {
                    completed.push(stream_id);
                    did_work = true;
                } else if pr.head.is_some() != head_present_before {
                    did_work = true;
                }
                // 本文が一部だけ進んだ（`pr.written` が増えた）だけなら再投入しない: 送れる量を使い切っており、
                // 続きは ACK・MAX_DATA の受信かタイマーでしか送れない（streaming.rs の Partial と同じ。v0.8.0）
            }
        }
        for stream_id in completed {
            self.partial_responses.remove(&stream_id);
        }

        Ok(did_work)
    }
}

// ====================
// ヘルパー関数
// ====================

/// HTTP/3 用レスポンスボディ圧縮（`static_response::compress_body` と同じ。失敗したら元のまま）
#[cfg(feature = "compression")]
#[inline]
pub(crate) fn compress_body_h3(
    body: &[u8],
    encoding: AcceptedEncoding,
    compression: &CompressionConfig,
) -> Vec<u8> {
    crate::static_response::compress_body(body, encoding, compression)
}

/// compression feature 無効時のスタブ
#[cfg(not(feature = "compression"))]
#[inline]
pub(crate) fn compress_body_h3(
    body: &[u8],
    _encoding: AcceptedEncoding,
    _compression: &CompressionConfig,
) -> Vec<u8> {
    body.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本文のバッファの分割はコピーせず（同じ領域を指したまま）、前半・後半に分かれる。
    #[test]
    fn zc_buf_split_keeps_the_same_memory() {
        use quiche::{BufFactory, BufSplit};
        let body = Bytes::from(vec![7u8; 4096]);
        let mut head = ZcBuf(body.slice(100..));
        let tail = head.split_at(1000);
        assert_eq!(head.as_ref().len(), 1000);
        assert_eq!(tail.as_ref().len(), 4096 - 100 - 1000);
        assert_eq!(head.as_ref().as_ptr(), body[100..].as_ptr());
        assert_eq!(tail.as_ref().as_ptr(), body[1100..].as_ptr());
        // スライスで渡される経路は 1 回コピーする
        let copied = ZcFactory::buf_from_slice(b"abc");
        assert_eq!(copied.as_ref(), b"abc");
    }

    /// F-186: 接続が減ってアイドルになった表は縮み、小さい表・まだ埋まっている表は縮まない。
    #[test]
    fn idle_conn_map_shrinks_only_when_mostly_empty() {
        let mut conns: ConnMapInner = HashMap::with_hasher(conn_map_hasher());
        conns.reserve(8192);
        let peak = conns.capacity();
        shrink_idle_conn_map(&mut conns);
        assert!(
            conns.capacity() < peak / 4,
            "空の表が縮んでいない: {}",
            conns.capacity()
        );
        assert!(conns.capacity() >= CONN_MAP_SHRINK_MIN_CAPACITY);

        // 下限以下の表は触らない。
        let small = conns.capacity();
        shrink_idle_conn_map(&mut conns);
        assert_eq!(conns.capacity(), small);
    }

    /// `content-length` の無い要求
    const REQUEST: H3FieldSection = H3FieldSection::Request {
        content_length: None,
    };

    fn check(fields: &[(&str, &str)]) -> Result<H3FieldSection, &'static str> {
        h3_check_field_section(
            fields.iter().map(|(n, v)| (n.as_bytes(), v.as_bytes())),
            false,
        )
    }

    fn check_ext(fields: &[(&str, &str)]) -> Result<H3FieldSection, &'static str> {
        h3_check_field_section(
            fields.iter().map(|(n, v)| (n.as_bytes(), v.as_bytes())),
            true,
        )
    }

    /// F-288: 拡張 CONNECT を広告したときだけ、CONNECT の `:protocol` を受ける（RFC 9220・RFC 8441 §4）
    #[test]
    fn test_h3_field_section_extended_connect() {
        let ext = [
            (":method", "CONNECT"),
            (":protocol", "websocket"),
            (":scheme", "https"),
            (":authority", "example.com"),
            (":path", "/chat"),
        ];
        assert_eq!(check_ext(&ext), Ok(REQUEST));
        // 広告していなければ malformed のまま
        assert!(check(&ext).is_err());
        // CONNECT 以外の :protocol は malformed
        let mut get = GOOD.to_vec();
        get.push((":protocol", "websocket"));
        assert!(check_ext(&get).is_err());
        // 拡張 CONNECT には :scheme・:path・:authority が要る
        for drop in [":scheme", ":path", ":authority"] {
            let f: Vec<_> = ext.iter().copied().filter(|(n, _)| *n != drop).collect();
            assert!(check_ext(&f).is_err(), "{drop}");
        }
        // 重複・不正な値
        let mut dup = ext.to_vec();
        dup.push((":protocol", "websocket"));
        assert!(check_ext(&dup).is_err());
        let mut bad = ext.to_vec();
        bad[1] = (":protocol", "web socket");
        assert!(check_ext(&bad).is_err());
        // 素の CONNECT は従来どおり
        assert_eq!(
            check_ext(&[(":method", "CONNECT"), (":authority", "example.com:443")]),
            Ok(REQUEST)
        );
    }

    /// B-941: `:protocol` の無い CONNECT は、`:scheme`・`:path` のどちらかが在るか `:authority` が無ければ malformed（RFC 9114
    /// §4.4。拡張 CONNECT を広告していても同じ）。正しい形の素の CONNECT は検査を通り、要求の分類が 405 で断る
    #[test]
    fn b941_h3_connect_with_scheme_or_path_is_malformed() {
        let m = (":method", "CONNECT");
        let s = (":scheme", "https");
        let p = (":path", "/public/x");
        let a = (":authority", "internal:22");
        for check in [check, check_ext] {
            for bad in [&[m, s, p, a][..], &[m, s, a], &[m, p, a], &[m, s, p], &[m]] {
                assert!(check(bad).is_err(), "{bad:?}");
            }
            assert_eq!(check(&[m, a]), Ok(REQUEST));
        }
    }

    const GOOD: [(&str, &str); 4] = [
        (":method", "GET"),
        (":scheme", "https"),
        (":authority", "example.com"),
        (":path", "/"),
    ];

    /// F-236 の F2: HTTP/1.1 の上流へ渡すと要求の密輸になるフィールドを拒否する
    #[test]
    fn test_h3_field_section_rejects_smuggling_fields() {
        let with = |n: &'static str, v: &'static str| {
            let mut f = GOOD.to_vec();
            f.push((n, v));
            check(&f)
        };
        assert!(with("x-a", "fine").is_ok());
        assert!(with("x-a", "v\r\nx-injected: 1").is_err());
        assert!(with("x-a", "v\0").is_err());
        assert!(with("x-a", " lead").is_err());
        assert!(with("x a", "v").is_err());
        let mut bad_path = GOOD.to_vec();
        bad_path[3] = (":path", "/a b");
        assert!(check(&bad_path).is_err());
        let mut bad_method = GOOD.to_vec();
        bad_method[0] = (":method", "GET /x");
        assert!(check(&bad_method).is_err());
        // B-373: フラグメント・UTF-8 でない :path
        let mut frag = GOOD.to_vec();
        frag[3] = (":path", "/admin#x");
        assert!(check(&frag).is_err());
        let non_utf8: [(&[u8], &[u8]); 4] = [
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
            (b":path", b"/admin\xff"),
        ];
        assert!(h3_check_field_section(non_utf8, false).is_err());
    }

    #[test]
    fn test_h3_field_section_accepts_valid_request_and_trailers() {
        assert_eq!(check(&GOOD), Ok(REQUEST));
        let mut with_regular = GOOD.to_vec();
        with_regular.push(("user-agent", "x"));
        with_regular.push(("te", "trailers"));
        assert_eq!(check(&with_regular), Ok(REQUEST));
        // :authority は Host で代替できる。
        assert_eq!(
            check(&[
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/"),
                ("host", "example.com"),
            ]),
            Ok(REQUEST)
        );
        assert_eq!(
            check(&[(":method", "CONNECT"), (":authority", "example.com:443")]),
            Ok(REQUEST)
        );
        assert_eq!(check(&[("grpc-status", "0")]), Ok(H3FieldSection::NoPseudo));
        assert_eq!(check(&[]), Ok(H3FieldSection::NoPseudo));
    }

    /// B-556: `content-length` は検査と同じ走査で読む（値は `1*DIGIT`、同じ値の重複・並びは 1 つの値）。不正な値は
    /// `BadContentLength`（呼び出し側がストリームを H3_MESSAGE_ERROR で閉じる）。ほかの malformed が先。trailers の
    /// `content-length` は見ない
    #[test]
    fn test_h3_field_section_content_length() {
        let with = |cls: &[&'static str]| {
            let mut f = GOOD.to_vec();
            for v in cls {
                f.push(("content-length", *v));
            }
            check(&f)
        };
        let five: Result<H3FieldSection, &'static str> = Ok(H3FieldSection::Request {
            content_length: Some(5),
        });
        assert_eq!(with(&["5"]), five);
        assert_eq!(with(&["5", "5"]), five);
        assert_eq!(with(&["5, 5"]), five);
        let bads: [&[&'static str]; 6] = [
            &["abc"],
            &["1, 2"],
            &["1", "2"],
            &["-1"],
            &["18446744073709551616"],
            &[""],
        ];
        for bad in bads {
            assert_eq!(with(bad), Ok(H3FieldSection::BadContentLength), "{bad:?}");
        }
        // ほかの malformed が先（接続のエラーのまま）
        assert!(check(&[
            (":method", "GET"),
            (":path", "/"),
            ("content-length", "abc")
        ])
        .is_err());
        assert_eq!(
            check(&[("content-length", "abc")]),
            Ok(H3FieldSection::NoPseudo)
        );
    }

    #[test]
    fn test_h3_field_section_rejects_malformed_requests() {
        // h3spec: duplicated / absent / prohibited / after regular fields
        let mut dup = GOOD.to_vec();
        dup.insert(1, (":method", "GET"));
        assert!(check(&dup).is_err());
        assert!(check(&[(":scheme", "https"), (":path", "/")]).is_err());
        assert!(check(&[(":method", "GET"), (":path", "/")]).is_err());
        // https なのに :authority も Host も無い
        assert!(check(&[(":method", "GET"), (":scheme", "https"), (":path", "/")]).is_err());
        assert!(check(&[(":method", "GET"), (":scheme", "https")]).is_err());
        let mut status = GOOD.to_vec();
        status.push((":status", "200"));
        assert!(check(&status).is_err());
        let mut protocol = GOOD.to_vec();
        protocol.push((":protocol", "websocket"));
        assert!(check(&protocol).is_err());
        assert!(check(&[
            (":method", "GET"),
            (":scheme", "https"),
            ("user-agent", "x"),
            (":path", "/"),
        ])
        .is_err());
        // その他の malformed
        let mut empty_path = GOOD.to_vec();
        empty_path[3] = (":path", "");
        assert!(check(&empty_path).is_err());
        for bad in [
            ("Host", "example.com"),
            ("connection", "close"),
            ("transfer-encoding", "chunked"),
            ("te", "gzip"),
        ] {
            let mut v = GOOD.to_vec();
            v.push(bad);
            assert!(check(&v).is_err(), "{bad:?} must be rejected");
        }
        assert!(check(&[
            (":method", "CONNECT"),
            (":scheme", "https"),
            (":authority", "a")
        ])
        .is_err());
        assert!(check(&[(":method", "CONNECT")]).is_err());
    }

    #[test]
    fn test_b94_derive_server_cid_is_deterministic_and_keyed() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"0123456789abcdef0123456789abcdef");
        let other = hmac::Key::new(hmac::HMAC_SHA256, b"fedcba9876543210fedcba9876543210");
        let a = derive_server_cid(&key, b"client-dcid-1");
        assert_eq!(a, derive_server_cid(&key, b"client-dcid-1"));
        assert_ne!(a, derive_server_cid(&key, b"client-dcid-2"));
        assert_ne!(a, derive_server_cid(&other, b"client-dcid-1"));
        assert_eq!(a.len(), quiche::MAX_CONN_ID_LEN);
    }

    /// 本文をコピーせずに送る経路（`send_h3_body` → `send_body_zc`）が、輻輳ウィンドウで一部しか
    /// 書けない回に誤った STREAM_DATA_BLOCKED を送らず、本文を全部届ける。修正前の quiche は
    /// バッファの全長を渡して流量制御で止まったと見なし、相手の上限で STREAM_DATA_BLOCKED を送って
    /// いた（ngtcp2 のクライアントは FINAL_SIZE_ERROR で接続を閉じる）。
    #[test]
    fn zc_body_send_does_not_signal_false_stream_blocked() {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let mut server_cfg = new_quic_config_with_certs(
            ck.cert.pem().as_bytes(),
            ck.signing_key.serialize_pem().as_bytes(),
            None,
        )
        .expect("server config");
        server_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        server_cfg.set_initial_max_data(10 << 20);
        server_cfg.set_initial_max_stream_data_bidi_remote(10 << 20);
        server_cfg.set_initial_max_streams_bidi(10);
        server_cfg.set_initial_max_streams_uni(10);
        server_cfg.set_initial_max_stream_data_uni(1 << 20);
        let mut client_cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        client_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        client_cfg.verify_peer(false);
        client_cfg.set_initial_max_data(10 << 20);
        client_cfg.set_initial_max_stream_data_bidi_local(10 << 20);
        client_cfg.set_initial_max_streams_uni(10);
        client_cfg.set_initial_max_stream_data_uni(1 << 20);
        let c_addr: SocketAddr = "127.0.0.1:40001".parse().unwrap();
        let s_addr: SocketAddr = "127.0.0.1:4434".parse().unwrap();
        let mut client = quiche::connect(
            Some("localhost"),
            &ConnectionId::from_ref(&[3u8; 16]),
            c_addr,
            s_addr,
            &mut client_cfg,
        )
        .unwrap();
        let mut server: H3Conn = quiche::accept_with_buf_factory::<ZcFactory>(
            &ConnectionId::from_ref(&[4u8; 16]),
            None,
            s_addr,
            c_addr,
            &mut server_cfg,
        )
        .unwrap();
        // 両者の送れるパケットを全部相手へ渡す（ネットワークの代わり）
        fn pump(
            client: &mut quiche::Connection,
            server: &mut H3Conn,
            c: SocketAddr,
            s: SocketAddr,
        ) {
            let mut buf = [0u8; 1500];
            loop {
                let mut moved = false;
                while let Ok((n, _)) = client.send(&mut buf) {
                    let _ = server.recv(&mut buf[..n], quiche::RecvInfo { from: c, to: s });
                    moved = true;
                }
                while let Ok((n, _)) = server.send(&mut buf) {
                    let _ = client.recv(&mut buf[..n], quiche::RecvInfo { from: s, to: c });
                    moved = true;
                }
                if !moved {
                    break;
                }
            }
        }
        pump(&mut client, &mut server, c_addr, s_addr);
        assert!(client.is_established() && server.is_established());

        let h3_cfg = h3::Config::new().unwrap();
        let mut ch3 = h3::Connection::with_transport(&mut client, &h3_cfg).unwrap();
        let mut sh3 = h3::Connection::with_transport(&mut server, &h3_cfg).unwrap();
        let req = [
            h3::Header::new(b":method", b"GET"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":path", b"/"),
        ];
        let sid = ch3.send_request(&mut client, &req, true).unwrap();
        pump(&mut client, &mut server, c_addr, s_addr);
        loop {
            match sh3.poll(&mut server) {
                Ok((id, h3::Event::Headers { .. })) => {
                    assert_eq!(id, sid);
                    break;
                }
                Ok(_) => continue,
                Err(e) => panic!("server poll: {e:?}"),
            }
        }

        // 初期の輻輳ウィンドウ（約 13KB）より大きい本文を、書けた分ずつ送る
        let body = Bytes::from(vec![b'x'; 200 * 1024]);
        assert!(matches!(
            send_h3_head_fin(
                &mut sh3,
                &mut server,
                sid,
                200,
                &[],
                false,
                true,
                H3_PRIORITY_DEFAULT
            ),
            HeadSend::Sent
        ));
        let mut off = 0usize;
        let mut received = 0usize;
        let mut finished = false;
        let mut buf = vec![0u8; 64 * 1024];
        for _ in 0..10_000 {
            if off < body.len() {
                match send_h3_body(&mut sh3, &mut server, sid, &body, off, true) {
                    BodySend::Done => off = body.len(),
                    BodySend::Partial(n) => off = n,
                    BodySend::Blocked => {}
                    BodySend::Error => panic!("send_h3_body error"),
                }
            }
            pump(&mut client, &mut server, c_addr, s_addr);
            loop {
                match ch3.poll(&mut client) {
                    Ok((_, h3::Event::Data)) => {
                        while let Ok(n) = ch3.recv_body(&mut client, sid, &mut buf) {
                            received += n;
                        }
                    }
                    Ok((_, h3::Event::Finished)) => finished = true,
                    Ok(_) => {}
                    Err(h3::Error::Done) => break,
                    Err(e) => panic!("client poll: {e:?}"),
                }
            }
            if finished {
                break;
            }
        }
        assert!(
            finished,
            "the response must finish (sent {off}, received {received})"
        );
        assert_eq!(received, body.len());
        assert_eq!(
            server.stats().stream_data_blocked_sent_count,
            0,
            "the stream was never flow-control blocked"
        );
        assert!(!client.is_closed(), "{:?}", client.peer_error());
    }

    /// B-94: 同じ元 DCID の Initial が 2 回届いても（クライアントの PTO 再送・複数パケットに
    /// またがる ClientHello）新規接続は 1 つだけ作られる。修正前は届くたびに乱数 SCID で
    /// 別接続を `accept` していた。
    #[test]
    fn test_b94_retransmitted_initial_maps_to_same_connection() {
        // tests/fixtures はコンテナビルドのコンテキストに含まれないため、その場で生成する。
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = ck.cert.pem();
        let key = ck.signing_key.serialize_pem();
        let mut server_cfg = new_quic_config_with_certs(cert.as_bytes(), key.as_bytes(), None)
            .expect("server config");
        server_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        server_cfg.set_initial_max_data(1 << 20);
        let quic_config = Rc::new(RefCell::new(server_cfg));

        let mut client_cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        client_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        client_cfg.verify_peer(false);
        let client_scid = ConnectionId::from_ref(&[7u8; 16]);
        let client_addr: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let mut client = quiche::connect(
            Some("localhost"),
            &client_scid,
            client_addr,
            server_addr,
            &mut client_cfg,
        )
        .unwrap();
        let mut initial = vec![0u8; 1500];
        let (len, _) = client.send(&mut initial).unwrap();
        initial.truncate(len);

        let mut conns: ConnMapInner = HashMap::with_hasher(conn_map_hasher());
        let notify = crate::http3_stream::H3Notify::new();
        let spawner = crate::http3_stream::backend_task_spawner();
        let wake_queue: crate::http3_stream::WakeQueue = Default::default();
        let mut dirty = VecDeque::new();
        let key = hmac::Key::new(hmac::HMAC_SHA256, &[42u8; 32]);
        for round in 0..2 {
            if round == 1 {
                // 1 回目で作られた接続に目印を付ける（作り直されると消える）。
                let h = conns.values_mut().next().unwrap();
                h.stream_bodies.insert(u64::MAX, Default::default());
            }
            let mut pkt = initial.clone();
            process_datagram_segments(
                &mut conns,
                &mut pkt,
                client_addr,
                None,
                &key,
                &quic_config,
                server_addr,
                &notify,
                &spawner,
                &wake_queue,
                &mut dirty,
                Instant::now(),
            )
            .unwrap();
        }
        assert_eq!(
            conns.len(),
            1,
            "retransmitted Initial must not create a 2nd connection"
        );
        // 2 回目は**既存の接続へ**届いていること（同じキーで作り直して最初の
        // ハンドシェイク状態を捨てていないこと）。
        let handler = conns.values().next().unwrap();
        assert!(
            handler.stream_bodies.contains_key(&u64::MAX),
            "the 2nd datagram must be delivered to the existing connection"
        );
    }

    /// B-222: ハンドシェイク中の数が閾値に達したら（ここでは 0 = 常に）トークンの無い Initial には Retry を返し、
    /// Retry のトークンを持って来た Initial で接続を作ってハンドシェイクが終わる。接続数の上限を超えた Initial は捨てる。
    #[test]
    fn test_b222_retry_then_handshake_and_connection_limit() {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = ck.cert.pem();
        let key = ck.signing_key.serialize_pem();
        let mut server_cfg = new_quic_config_with_certs(cert.as_bytes(), key.as_bytes(), None)
            .expect("server config");
        server_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        server_cfg.set_initial_max_data(1 << 20);
        let quic_config = Rc::new(RefCell::new(server_cfg));
        let server_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let mut conns: ConnMapInner = HashMap::with_hasher(conn_map_hasher());
        let notify = crate::http3_stream::H3Notify::new();
        let spawner = crate::http3_stream::backend_task_spawner();
        let wake_queue: crate::http3_stream::WakeQueue = Default::default();
        let mut dirty = VecDeque::new();
        let cid_key = hmac::Key::new(hmac::HMAC_SHA256, &[42u8; 32]);
        let mut feed = |conns: &mut ConnMapInner, pkt: &mut [u8], from: SocketAddr| {
            process_datagram_segments(
                conns,
                pkt,
                from,
                None,
                &cid_key,
                &quic_config,
                server_addr,
                &notify,
                &spawner,
                &wake_queue,
                &mut dirty,
                Instant::now(),
            )
            .unwrap();
        };
        let new_client = |id: u8, addr: SocketAddr| {
            let mut cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
            cfg.set_application_protos(h3::APPLICATION_PROTOCOL)
                .unwrap();
            cfg.verify_peer(false);
            quiche::connect(
                Some("localhost"),
                &ConnectionId::from_ref(&[id; 16]),
                addr,
                server_addr,
                &mut cfg,
            )
            .unwrap()
        };

        admission::configure(1, 0, 10_000);
        let client_addr: SocketAddr = "127.0.0.1:40001".parse().unwrap();
        let mut client = new_client(1, client_addr);
        let mut buf = vec![0u8; 1500];
        let (len, _) = client.send(&mut buf).unwrap();
        feed(&mut conns, &mut buf[..len], client_addr);
        assert!(
            conns.is_empty(),
            "an Initial without a token must get a Retry"
        );
        let mut retries = Vec::new();
        admission::drain_retries(|p| retries.push((p.buf[..p.len].to_vec(), p.to)));
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].1, client_addr);
        let recv_info = quiche::RecvInfo {
            from: server_addr,
            to: client_addr,
        };
        client.recv(&mut retries[0].0, recv_info).unwrap();

        // トークン付きの Initial で接続を作り、ハンドシェイクを最後まで進める
        for _ in 0..10 {
            while let Ok((len, _)) = client.send(&mut buf) {
                feed(&mut conns, &mut buf[..len], client_addr);
            }
            assert_eq!(
                conns.len(),
                1,
                "the retried Initial must create the connection"
            );
            let h = conns.values_mut().next().unwrap();
            while let Ok((len, _)) = h.conn.send(&mut buf) {
                let _ = client.recv(&mut buf[..len], recv_info);
            }
            if client.is_established() && h.conn.is_established() {
                break;
            }
        }
        assert!(
            client.is_established(),
            "handshake must complete after Retry"
        );

        // 偽のトークン（別の送信元のもの）は捨てる。接続数の上限（1）を超える Initial も捨てる
        admission::configure(2, 0, 10_000);
        let other: SocketAddr = "127.0.0.1:40002".parse().unwrap();
        let mut c2 = new_client(2, other);
        let (len, _) = c2.send(&mut buf).unwrap();
        feed(&mut conns, &mut buf[..len], other);
        let mut retried = Vec::new();
        admission::drain_retries(|p| retried.push(p.buf[..p.len].to_vec()));
        assert_eq!(retried.len(), 1);
        c2.recv(
            &mut retried[0],
            quiche::RecvInfo {
                from: server_addr,
                to: other,
            },
        )
        .unwrap();
        let (len, _) = c2.send(&mut buf).unwrap();
        // 同じパケットを別の送信元から届ける（トークンは送信元に結び付く）
        let mut spoofed = buf[..len].to_vec();
        feed(&mut conns, &mut spoofed, "127.0.0.1:40003".parse().unwrap());
        assert_eq!(
            conns.len(),
            1,
            "a token from another address must be rejected"
        );
        admission::configure(1, 0, 10_000);
        feed(&mut conns, &mut buf[..len], other);
        assert_eq!(conns.len(), 1, "max_connections must cap new connections");

        admission::configure(
            admission::DEFAULT_MAX_CONNECTIONS,
            admission::DEFAULT_RETRY_THRESHOLD,
            admission::DEFAULT_HANDSHAKE_TIMEOUT_MS,
        );
    }

    /// B-455: 確立した接続へ別の IP から届いたパケットは quiche へ渡さない（接続を移させず、要求の検査は
    /// ハンドシェイクの IP のまま正しい）。同じ IP のポート違い（NAT の付け替え）は受けて、アドレスを新しいポートにする。
    #[test]
    fn test_b455_packets_from_another_ip_do_not_migrate_the_connection() {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = ck.cert.pem();
        let key = ck.signing_key.serialize_pem();
        let mut server_cfg = new_quic_config_with_certs(cert.as_bytes(), key.as_bytes(), None)
            .expect("server config");
        server_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        server_cfg.set_initial_max_data(1 << 20);
        let quic_config = Rc::new(RefCell::new(server_cfg));
        let server_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let mut conns: ConnMapInner = HashMap::with_hasher(conn_map_hasher());
        let notify = crate::http3_stream::H3Notify::new();
        let spawner = crate::http3_stream::backend_task_spawner();
        let wake_queue: crate::http3_stream::WakeQueue = Default::default();
        let mut dirty = VecDeque::new();
        let cid_key = hmac::Key::new(hmac::HMAC_SHA256, &[42u8; 32]);
        let mut feed = |conns: &mut ConnMapInner, pkt: &mut [u8], from: SocketAddr| {
            process_datagram_segments(
                conns,
                pkt,
                from,
                None,
                &cid_key,
                &quic_config,
                server_addr,
                &notify,
                &spawner,
                &wake_queue,
                &mut dirty,
                Instant::now(),
            )
            .unwrap();
        };
        let mut client_cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        client_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        client_cfg.verify_peer(false);
        // サーバの HTTP/3 の層は単方向のストリームを 3 本開くので、上限を渡さないと接続を閉じる
        client_cfg.set_initial_max_data(1 << 20);
        client_cfg.set_initial_max_stream_data_bidi_local(1 << 16);
        client_cfg.set_initial_max_stream_data_uni(1 << 16);
        client_cfg.set_initial_max_streams_bidi(16);
        client_cfg.set_initial_max_streams_uni(16);
        let mut buf = vec![0u8; 1500];
        let addr: SocketAddr = "127.0.0.1:40031".parse().unwrap();
        let mut client = quiche::connect(
            Some("localhost"),
            &ConnectionId::from_ref(&[31; 16]),
            addr,
            server_addr,
            &mut client_cfg,
        )
        .unwrap();
        let info = quiche::RecvInfo {
            from: server_addr,
            to: addr,
        };
        for _ in 0..10 {
            while let Ok((len, _)) = client.send(&mut buf) {
                feed(&mut conns, &mut buf[..len], addr);
            }
            for h in conns.values_mut() {
                while let Ok((len, _)) = h.conn.send(&mut buf) {
                    let _ = client.recv(&mut buf[..len], info);
                }
            }
        }
        assert!(client.is_established());
        assert!(!client.is_closed() && !client.is_draining());
        let recv_before = conns.values().next().unwrap().conn.stats().recv;

        // 別の IP から（PING を載せた非プロービングのパケット。そのまま渡すと quiche は接続を移す）
        client.send_ack_eliciting().unwrap();
        let (len, _) = client.send(&mut buf).unwrap();
        let other_ip: SocketAddr = "127.0.0.2:40031".parse().unwrap();
        feed(&mut conns, &mut buf[..len], other_ip);
        let h = conns.values().next().unwrap();
        assert_eq!(
            h.conn.stats().recv,
            recv_before,
            "a packet from another IP must not reach quiche"
        );
        assert_eq!(h.conn.path_stats().count(), 1);
        assert_eq!(h.peer_addr, addr);
        assert_eq!(h.client_ip.as_str(), "127.0.0.1");

        // 同じ IP のポート違いは受けて移る
        client.send_ack_eliciting().unwrap();
        let (len, _) = client.send(&mut buf).unwrap();
        let rebound: SocketAddr = "127.0.0.1:40032".parse().unwrap();
        feed(&mut conns, &mut buf[..len], rebound);
        let h = conns.values().next().unwrap();
        assert_eq!(h.conn.stats().recv, recv_before + 1);
        // quiche は新しいパスを確かめて（PATH_CHALLENGE・PATH_RESPONSE）から移ったと知らせる
        for _ in 0..5 {
            for h in conns.values_mut() {
                while let Ok((len, _)) = h.conn.send(&mut buf) {
                    let _ = client.recv(&mut buf[..len], info);
                }
            }
            while let Ok((len, _)) = client.send(&mut buf) {
                feed(&mut conns, &mut buf[..len], rebound);
            }
        }
        let h = conns.values().next().unwrap();
        assert_eq!(h.peer_addr, rebound, "a port-only change must be followed");
        assert_eq!(h.client_ip.as_str(), "127.0.0.1");
    }

    /// F-280: 0-RTT のデータを受け取っても、ハンドシェイクが終わるまで HTTP/3 の層を作らない（要求を処理しない）。
    /// 0-RTT は再送され得るので、`init_h3` の `is_established()` の検査が再送攻撃を防ぐ不変条件になっている。
    #[test]
    fn test_f280_zero_rtt_request_waits_for_handshake() {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = ck.cert.pem();
        let key = ck.signing_key.serialize_pem();
        let mut server_cfg = new_quic_config_with_certs(cert.as_bytes(), key.as_bytes(), None)
            .expect("server config");
        server_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        server_cfg.set_initial_max_data(1 << 20);
        server_cfg.set_initial_max_stream_data_bidi_remote(1 << 16);
        server_cfg.set_initial_max_stream_data_uni(1 << 16);
        server_cfg.set_initial_max_streams_bidi(16);
        server_cfg.set_initial_max_streams_uni(16);
        server_cfg.enable_early_data();
        let quic_config = Rc::new(RefCell::new(server_cfg));
        let server_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let mut conns: ConnMapInner = HashMap::with_hasher(conn_map_hasher());
        let notify = crate::http3_stream::H3Notify::new();
        let spawner = crate::http3_stream::backend_task_spawner();
        let wake_queue: crate::http3_stream::WakeQueue = Default::default();
        let mut dirty = VecDeque::new();
        let cid_key = hmac::Key::new(hmac::HMAC_SHA256, &[42u8; 32]);
        let mut feed = |conns: &mut ConnMapInner, pkt: &mut [u8], from: SocketAddr| {
            process_datagram_segments(
                conns,
                pkt,
                from,
                None,
                &cid_key,
                &quic_config,
                server_addr,
                &notify,
                &spawner,
                &wake_queue,
                &mut dirty,
                Instant::now(),
            )
            .unwrap();
        };
        let mut client_cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        client_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        client_cfg.verify_peer(false);
        client_cfg.set_initial_max_data(1 << 20);
        client_cfg.set_initial_max_stream_data_bidi_local(1 << 16);
        client_cfg.set_initial_max_stream_data_uni(1 << 16);
        client_cfg.set_initial_max_streams_bidi(16);
        client_cfg.set_initial_max_streams_uni(16);
        client_cfg.enable_early_data();
        let mut buf = vec![0u8; 1500];

        // 1 本目: ハンドシェイクを終えてセッション（チケット）を受け取る
        let addr1: SocketAddr = "127.0.0.1:40011".parse().unwrap();
        let mut c1 = quiche::connect(
            Some("localhost"),
            &ConnectionId::from_ref(&[1; 16]),
            addr1,
            server_addr,
            &mut client_cfg,
        )
        .unwrap();
        let info1 = quiche::RecvInfo {
            from: server_addr,
            to: addr1,
        };
        for _ in 0..10 {
            while let Ok((len, _)) = c1.send(&mut buf) {
                feed(&mut conns, &mut buf[..len], addr1);
            }
            for h in conns.values_mut() {
                while let Ok((len, _)) = h.conn.send(&mut buf) {
                    let _ = c1.recv(&mut buf[..len], info1);
                }
            }
        }
        assert!(c1.is_established());
        let session = c1.session().expect("session ticket").to_vec();

        // 2 本目: 0-RTT で要求を送る。サーバは 0-RTT を受け入れるが、HTTP/3 の層はまだ作らない
        let addr2: SocketAddr = "127.0.0.1:40012".parse().unwrap();
        let mut c2 = quiche::connect(
            Some("localhost"),
            &ConnectionId::from_ref(&[2; 16]),
            addr2,
            server_addr,
            &mut client_cfg,
        )
        .unwrap();
        c2.set_session(&session).expect("set session");
        let (len, _) = c2.send(&mut buf).unwrap();
        let mut initial = buf[..len].to_vec();
        assert!(c2.is_in_early_data(), "client must be sending 0-RTT");
        let h3_cfg = h3::Config::new().unwrap();
        let mut ch3 = h3::Connection::with_transport(&mut c2, &h3_cfg).unwrap();
        let req = [
            h3::Header::new(b":method", b"POST"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":path", b"/"),
        ];
        ch3.send_request(&mut c2, &req, true).unwrap();
        let before = conns.len();
        feed(&mut conns, &mut initial, addr2);
        while let Ok((len, _)) = c2.send(&mut buf) {
            feed(&mut conns, &mut buf[..len], addr2);
        }
        assert_eq!(conns.len(), before + 1);
        let h = conns
            .values_mut()
            .find(|h| h.peer_addr == addr2)
            .expect("second connection");
        assert!(h.conn.is_in_early_data(), "server must have accepted 0-RTT");
        assert!(!h.conn.is_established());
        assert!(
            h.h3_conn.is_none(),
            "the HTTP/3 layer must not exist before the handshake completes"
        );
        let _ = h.init_h3();
        assert!(h.h3_conn.is_none());
    }

    /// B-526: `never_backwards` はこれまでの最大値より小さい値を返さず、大きい値が来たらそれに進む。
    #[test]
    fn test_b526_never_backwards_holds_the_largest_value() {
        let last = AtomicU64::new(0);
        let got: Vec<u64> = [100, 105, 103, 104, 106, 106, 1]
            .into_iter()
            .map(|now| never_backwards(&last, now))
            .collect();
        assert_eq!(got, [100, 105, 105, 105, 106, 106, 106]);
    }

    /// B-526: HTTP/3 のセッションの時計は戻らず、UNIX エポックからの時間として壁時計に近い。
    /// 呼ぶ前に読んだ壁時計以上であることは確かめない（2 回読む間に壁時計が戻り得る）。
    #[test]
    fn test_b526_h3_session_clock_never_goes_backwards() {
        let mut prev = h3_session_clock();
        for _ in 0..10_000 {
            let now = h3_session_clock();
            assert!(
                now >= prev,
                "the session clock went backwards: {prev:?} -> {now:?}"
            );
            prev = now;
        }
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let diff = prev.abs_diff(wall);
        assert!(
            diff < Duration::from_secs(5),
            "the session clock is {diff:?} away from the wall clock"
        );
    }

    /// B-526: TLS ライブラリはセッションの時刻を veil の時計（`h3_session_clock`）から読む。
    ///
    /// サーバの時計を 1 時間戻すと、その前に出したチケットは「未来のチケット」として捨てられ（再開しない）、戻した後に
    /// 出したチケットは時計を元に戻しても使える（再開する）。ずらすのはこのスレッドの `h3_session_clock` だけなので、
    /// `configure_quic_tls` が `set_session_clock` を呼ばなくなると、TLS ライブラリは本当の壁時計を読み、
    /// 2 本目が再開してこの試験は落ちる。
    #[test]
    fn test_b526_session_tickets_use_the_h3_session_clock() {
        /// 試験が途中で落ちても、このスレッドの時計のずらしを戻す
        struct ResetClockOffset;
        impl Drop for ResetClockOffset {
            fn drop(&mut self) {
                h3_session_clock_test::set_offset_ms(0);
            }
        }
        let _reset = ResetClockOffset;

        /// サーバの側の quiche（受信・送信）を動かす間だけ、このスレッドの時計を `offset_ms` ずらす。
        ///
        /// クライアントも同じスレッドで同じ時計（`h3_session_clock`）を読むので、ずらしをクライアントの処理にまで
        /// 掛けると、クライアントは自分のチケットを「未来のチケット」と見て出さなくなり、サーバが時計を無視しても
        /// 2 本目が再開しない（試験が何も確かめなくなる）。クライアントの処理はずらさない時計で動かす。
        fn on_server_clock<R>(offset_ms: i64, f: impl FnOnce() -> R) -> R {
            h3_session_clock_test::set_offset_ms(offset_ms);
            let r = f();
            h3_session_clock_test::set_offset_ms(0);
            r
        }

        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let mut server_cfg = new_quic_config_with_certs(
            ck.cert.pem().as_bytes(),
            ck.signing_key.serialize_pem().as_bytes(),
            None,
        )
        .expect("server config");
        server_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        server_cfg.set_initial_max_data(1 << 20);
        server_cfg.set_initial_max_stream_data_bidi_remote(1 << 16);
        server_cfg.set_initial_max_stream_data_uni(1 << 16);
        server_cfg.set_initial_max_streams_bidi(16);
        server_cfg.set_initial_max_streams_uni(16);
        // 本番と同じ経路で、チケットの数・セッションの時計・共有のチケットの鍵を入れる
        configure_quic_tls(&mut server_cfg, &crate::config::H3TlsSettings::default())
            .expect("configure_quic_tls");
        let quic_config = Rc::new(RefCell::new(server_cfg));
        let server_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let mut conns: ConnMapInner = HashMap::with_hasher(conn_map_hasher());
        let notify = crate::http3_stream::H3Notify::new();
        let spawner = crate::http3_stream::backend_task_spawner();
        let wake_queue: crate::http3_stream::WakeQueue = Default::default();
        let mut dirty = VecDeque::new();
        let cid_key = hmac::Key::new(hmac::HMAC_SHA256, &[42u8; 32]);
        let mut client_cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        client_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        client_cfg.verify_peer(false);
        client_cfg.set_initial_max_data(1 << 20);
        client_cfg.set_initial_max_stream_data_bidi_local(1 << 16);
        client_cfg.set_initial_max_stream_data_uni(1 << 16);
        client_cfg.set_initial_max_streams_bidi(16);
        client_cfg.set_initial_max_streams_uni(16);
        // クライアントも戻らない時計で数える（本当の壁時計を読むと、2 本目と 3 本目の間に壁時計が戻ったとき、
        // クライアントが 2 本目のチケットを捨てて 3 本目が再開しない）
        client_cfg.set_session_clock(h3_session_clock);
        let mut buf = vec![0u8; 1500];

        // 新しいクライアントの接続（`session` があれば出す）でハンドシェイクを終え、
        // （サーバが再開したか, クライアントが受け取ったセッション）を返す。サーバの時計は `server_offset_ms` ずらす
        let mut handshake =
            |n: u8, session: Option<&[u8]>, server_offset_ms: i64| -> (bool, Vec<u8>) {
                let addr = SocketAddr::from(([127, 0, 0, 1], 40050 + u16::from(n)));
                let mut client = quiche::connect(
                    Some("localhost"),
                    &ConnectionId::from_ref(&[n; 16]),
                    addr,
                    server_addr,
                    &mut client_cfg,
                )
                .unwrap();
                if let Some(session) = session {
                    client.set_session(session).expect("set session");
                }
                let info = quiche::RecvInfo {
                    from: server_addr,
                    to: addr,
                };
                for _ in 0..10 {
                    while let Ok((len, _)) = client.send(&mut buf) {
                        on_server_clock(server_offset_ms, || {
                            process_datagram_segments(
                                &mut conns,
                                &mut buf[..len],
                                addr,
                                None,
                                &cid_key,
                                &quic_config,
                                server_addr,
                                &notify,
                                &spawner,
                                &wake_queue,
                                &mut dirty,
                                Instant::now(),
                            )
                        })
                        .unwrap();
                    }
                    for h in conns.values_mut().filter(|h| h.peer_addr == addr) {
                        while let Ok((len, _)) =
                            on_server_clock(server_offset_ms, || h.conn.send(&mut buf))
                        {
                            let _ = client.recv(&mut buf[..len], info);
                        }
                    }
                }
                assert!(client.is_established(), "connection {n}: no handshake");
                let h = conns
                    .values()
                    .find(|h| h.peer_addr == addr)
                    .expect("server connection");
                assert!(h.conn.is_established(), "connection {n}: server side");
                assert_eq!(client.is_resumed(), h.conn.is_resumed(), "connection {n}");
                let session = client.session().expect("session ticket").to_vec();
                (h.conn.is_resumed(), session)
            };

        // 1 本目: 完全なハンドシェイクでチケットを受け取る（発行の秒 = 今の秒）
        let (resumed, first) = handshake(1, None, 0);
        assert!(!resumed);

        // 2 本目: サーバの時計を 1 時間戻してから 1 本目のチケットを出す。スレッドがどれだけ待たされても、
        // 1 本目のチケットの発行の秒はサーバの「今」より後になる
        let (resumed, second) = handshake(2, Some(&first), -3_600_000);
        assert!(
            !resumed,
            "a ticket issued after the session clock's \"now\" must be discarded \
             (does the TLS library read h3_session_clock?)"
        );

        // 3 本目: サーバの時計を元に戻し、2 本目で（戻した時計で、1 時間前の時刻で）出したチケットを出す。
        // 発行の秒は今より前で、TLS 1.3 のセッションの有効期限（2 日）の中なので再開する
        let (resumed, _) = handshake(3, Some(&second), 0);
        assert!(
            resumed,
            "a ticket issued in the past must resume the session"
        );
    }

    /// B-368: 即時に応答したストリーム（`:protocol` の無い CONNECT への 405）に後から本文が届いても溜めない。
    /// 修正前は追跡していないストリームの本文を `stream_bodies` に溜め、接続が閉じるまで消さなかった
    /// （ストリームごとに 16KB 以上が残り、繰り返すとメモリを使い切る）。
    #[test]
    fn test_b368_body_after_immediate_response_is_not_buffered() {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let mut server_cfg = new_quic_config_with_certs(
            ck.cert.pem().as_bytes(),
            ck.signing_key.serialize_pem().as_bytes(),
            None,
        )
        .expect("server config");
        server_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        server_cfg.set_initial_max_data(1 << 20);
        server_cfg.set_initial_max_stream_data_bidi_remote(1 << 16);
        server_cfg.set_initial_max_stream_data_uni(1 << 16);
        server_cfg.set_initial_max_streams_bidi(16);
        server_cfg.set_initial_max_streams_uni(16);
        let quic_config = Rc::new(RefCell::new(server_cfg));
        let server_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let client_addr: SocketAddr = "127.0.0.1:40021".parse().unwrap();
        let mut conns: ConnMapInner = HashMap::with_hasher(conn_map_hasher());
        let notify = crate::http3_stream::H3Notify::new();
        let spawner = crate::http3_stream::backend_task_spawner();
        let wake_queue: crate::http3_stream::WakeQueue = Default::default();
        let mut dirty = VecDeque::new();
        let cid_key = hmac::Key::new(hmac::HMAC_SHA256, &[42u8; 32]);
        let mut client_cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        client_cfg
            .set_application_protos(h3::APPLICATION_PROTOCOL)
            .unwrap();
        client_cfg.verify_peer(false);
        client_cfg.set_initial_max_data(1 << 20);
        client_cfg.set_initial_max_stream_data_bidi_local(1 << 16);
        client_cfg.set_initial_max_stream_data_uni(1 << 16);
        client_cfg.set_initial_max_streams_bidi(16);
        client_cfg.set_initial_max_streams_uni(16);
        let mut client = quiche::connect(
            Some("localhost"),
            &ConnectionId::from_ref(&[5; 16]),
            client_addr,
            server_addr,
            &mut client_cfg,
        )
        .unwrap();
        let to_client = quiche::RecvInfo {
            from: server_addr,
            to: client_addr,
        };
        let mut buf = vec![0u8; 1500];
        // 両者の送れるパケットを全部相手へ渡す（ネットワークの代わり）
        let mut pump = |client: &mut quiche::Connection, conns: &mut ConnMapInner| {
            for _ in 0..10 {
                while let Ok((len, _)) = client.send(&mut buf) {
                    process_datagram_segments(
                        conns,
                        &mut buf[..len],
                        client_addr,
                        None,
                        &cid_key,
                        &quic_config,
                        server_addr,
                        &notify,
                        &spawner,
                        &wake_queue,
                        &mut dirty,
                        Instant::now(),
                    )
                    .unwrap();
                }
                for h in conns.values_mut() {
                    while let Ok((len, _)) = h.conn.send(&mut buf) {
                        let _ = client.recv(&mut buf[..len], to_client);
                    }
                }
            }
        };
        pump(&mut client, &mut conns);
        assert!(client.is_established());
        conns.values_mut().next().unwrap().init_h3().unwrap();

        let h3_cfg = h3::Config::new().unwrap();
        let mut ch3 = h3::Connection::with_transport(&mut client, &h3_cfg).unwrap();
        let req = [
            h3::Header::new(b":method", b"CONNECT"),
            h3::Header::new(b":authority", b"localhost"),
        ];
        let sid = ch3.send_request(&mut client, &req, false).unwrap();
        pump(&mut client, &mut conns);
        let h = conns.values_mut().next().unwrap();
        h.process_h3_events().unwrap();
        assert!(h.stream_bodies.is_empty());

        // 405 の後に本文を送る（修正前はここで stream_bodies に残った）
        pump(&mut client, &mut conns);
        let mut status = None;
        while let Ok((id, ev)) = ch3.poll(&mut client) {
            if let h3::Event::Headers { list, .. } = ev {
                assert_eq!(id, sid);
                status = list
                    .iter()
                    .find(|h| h.name() == b":status")
                    .map(|h| h.value().to_vec());
            }
        }
        assert_eq!(status.as_deref(), Some(&b"405"[..]));
        let _ = ch3.send_body(&mut client, sid, b"x", true);
        pump(&mut client, &mut conns);
        let h = conns.values_mut().next().unwrap();
        h.process_h3_events().unwrap();
        assert!(
            h.stream_bodies.is_empty(),
            "a body sent after the immediate response must not be buffered"
        );
        assert!(!h.conn.is_closed());
    }

    /// F-152: `[http3] recv_drain_max`（reactor 経路の 1 イテレーションあたり
    /// データグラム drain 上限）の既定値とクランプ範囲。
    ///
    /// 既定値は設定側の既定（`default_h3_recv_drain_max`）と同値であること
    /// （v0.8.0 で 64 → 1024）。
    #[test]
    fn test_recv_drain_max_default_and_clamp() {
        assert_eq!(
            H3_RECV_DRAIN_MAX_DEFAULT, 1024,
            "既定値は設定の既定（default_h3_recv_drain_max）と同値であること"
        );
        assert_eq!(
            Http3ServerConfig::default().recv_drain_max,
            H3_RECV_DRAIN_MAX_DEFAULT
        );

        // メインループが適用するクランプと同じ式で範囲を検証する。
        let clamp = |n: usize| n.clamp(1, H3_RECV_DRAIN_MAX_LIMIT);
        assert_eq!(clamp(0), 1, "0 は 1 へ引き上げる（無限ループ防止）");
        assert_eq!(clamp(1), 1);
        assert_eq!(clamp(64), 64);
        assert_eq!(clamp(1024), 1024, "上限内はそのまま使える");
        assert_eq!(
            clamp(H3_RECV_DRAIN_MAX_LIMIT + 1),
            H3_RECV_DRAIN_MAX_LIMIT,
            "上限超過はクランプする"
        );
        assert_eq!(clamp(usize::MAX), H3_RECV_DRAIN_MAX_LIMIT);
    }

    #[test]
    fn test_config_default() {
        let config = Http3ServerConfig::default();
        assert_eq!(config.recv_drain_max, H3_RECV_DRAIN_MAX_DEFAULT);
        assert_eq!(config.max_idle_timeout, 30000);
        assert_eq!(config.max_udp_payload_size, 1452);
        assert!(config.discover_pmtu);
    }

    // ====================
    // F-151: ダーティ接続集合 + タイマー最小ヒープ
    // ====================

    /// F-151: `mark_dirty_flag` が多重登録しないこと、`dirty=false` に戻したあとは
    /// 再登録できることを検証する（quiche/`Http3Handler` に依存しない純粋ヘルパー）。
    #[test]
    fn test_mark_dirty_flag_dedup_and_reregister() {
        let mut dirty = false;
        let mut queue: VecDeque<u32> = VecDeque::new();

        // 初回登録: push される。
        assert!(mark_dirty_flag(&mut dirty, &mut queue, &1));
        assert!(dirty);
        assert_eq!(queue.len(), 1);

        // 既にダーティ: 多重登録されない。
        assert!(!mark_dirty_flag(&mut dirty, &mut queue, &1));
        assert!(dirty);
        assert_eq!(queue.len(), 1, "多重登録されないこと");

        // dirty=false に戻したあとは再登録できる。
        dirty = false;
        queue.pop_front();
        assert!(mark_dirty_flag(&mut dirty, &mut queue, &1));
        assert!(dirty);
        assert_eq!(queue.len(), 1);
    }

    /// F-151: タイマーヒープの遅延削除。同じ cid で期限を 2 回 push したあと、
    /// 古い方の期限が来ても「現在の `timer_deadline` と一致しない」ため無視され、
    /// 新しい方でのみ発火することを検証する。
    #[test]
    fn test_timer_entry_delayed_deletion() {
        let base = Instant::now();
        let old_deadline = base + Duration::from_millis(10);
        let new_deadline = base + Duration::from_millis(50);

        // 期限が更新される前に登録された古いエントリが pop されたとき、
        // 現在の期限（既に new_deadline に更新済み）とは一致しないので無視される。
        assert!(
            !timer_entry_is_current(old_deadline, Some(new_deadline)),
            "古い期限は無視されること"
        );

        // 新しい期限がそのまま pop されれば、現在の期限と一致するので発火する。
        assert!(
            timer_entry_is_current(new_deadline, Some(new_deadline)),
            "最新の期限は発火すること"
        );

        // 接続が既に削除済み（timer_deadline が None）なら常に無視される。
        assert!(!timer_entry_is_current(new_deadline, None));

        // 実際の BinaryHeap<Reverse<..>> でも最小（最も早い）期限から pop されることを
        // あわせて確認する（遅延削除の前提となる pop 順序）。
        let mut heap: BinaryHeap<Reverse<(Instant, u32)>> = BinaryHeap::new();
        heap.push(Reverse((old_deadline, 1)));
        heap.push(Reverse((new_deadline, 1)));
        let Reverse((first_popped, _)) = heap.pop().unwrap();
        assert_eq!(first_popped, old_deadline, "古い期限が先に pop されること");
        assert!(!timer_entry_is_current(first_popped, Some(new_deadline)));
        let Reverse((second_popped, _)) = heap.pop().unwrap();
        assert_eq!(second_popped, new_deadline);
        assert!(timer_entry_is_current(second_popped, Some(new_deadline)));
    }

    /// B-524: 停止の猶予の間、ワーカーは全ワーカーの接続が無くなるまで抜けない。
    #[test]
    fn drain_ticket_waits_for_every_worker() {
        let state = DrainState::new();
        let busy = &state.busy;
        let mut a = DrainTicket::register(&state);
        let mut b = DrainTicket::register(&state);
        let c = DrainTicket::register(&state);
        // c は停止にまだ気づいていない（起動時から「まだ終われない」に数えられている）
        assert_eq!(busy.load(Ordering::Acquire), 3);

        // a は接続が無いが、b と c が残っているので抜けない
        assert!(!a.report(false));
        assert_eq!(busy.load(Ordering::Acquire), 2);
        // 同じ報告を繰り返しても数は変わらない
        assert!(!a.report(false));
        assert_eq!(busy.load(Ordering::Acquire), 2);
        // b は接続を抱えている
        assert!(!b.report(true));
        assert_eq!(busy.load(Ordering::Acquire), 2);

        // 停止中に a へ新しい接続が来たら数え直し、閉じたらまた外す
        assert!(!a.report(true));
        assert_eq!(busy.load(Ordering::Acquire), 3);
        assert!(!a.report(false));
        assert_eq!(busy.load(Ordering::Acquire), 2);

        // c が接続を抱えたまま抜ける（猶予の期限・エラー）と、数から外れる
        drop(c);
        assert_eq!(busy.load(Ordering::Acquire), 1);
        // b の接続が無くなれば、b も a も抜けてよい
        assert!(b.report(false));
        assert!(a.report(false));
        // 一度「全員が空」になったら、その後に接続を持ったワーカーも抜ける（グループを揃って最後まで保つ）
        assert!(a.report(true));
        drop(a);
        drop(b);
        assert_eq!(busy.load(Ordering::Acquire), 0);
        // 新しいサーバの実行が始まれば、印は下りる
        let mut d = DrainTicket::register(&state);
        assert!(!d.report(true));
        assert_eq!(busy.load(Ordering::Acquire), 1);
    }

    /// F-151: `select` の sleep 時間算出。ヒープ空 → 100ms、先頭が未来 → その差分、
    /// 先頭が過去 → 0、上限 100ms クランプ。
    #[test]
    fn test_next_sleep_duration() {
        let now = Instant::now();

        // ヒープが空 → 既定 100ms。
        assert_eq!(
            next_sleep_duration(None, now, false),
            Duration::from_millis(100)
        );

        // 先頭が未来（30ms 後）→ その差分。
        let future = now + Duration::from_millis(30);
        assert_eq!(
            next_sleep_duration(Some(future), now, false),
            Duration::from_millis(30)
        );

        // 先頭が過去 → 0。
        let past = now - Duration::from_millis(5);
        assert_eq!(next_sleep_duration(Some(past), now, false), Duration::ZERO);

        // 先頭が過去と現在同時刻（境界）→ 0。
        assert_eq!(next_sleep_duration(Some(now), now, false), Duration::ZERO);

        // 先頭が遠い未来（500ms 後）→ 100ms にクランプ。
        let far_future = now + Duration::from_millis(500);
        assert_eq!(
            next_sleep_duration(Some(far_future), now, false),
            Duration::from_millis(100)
        );

        // レビュー修正: ダーティ接続が残っている（has_dirty = true）なら、
        // タイマーヒープの先頭がどれだけ未来でも常に 0（sleep しない）。
        // これをしないとストリーミング中のレスポンスがチャンクごとに最大 100ms
        // 停止し得るため（致命的なレイテンシ退行）。
        assert_eq!(next_sleep_duration(None, now, true), Duration::ZERO);
        assert_eq!(
            next_sleep_duration(Some(far_future), now, true),
            Duration::ZERO
        );
        assert_eq!(next_sleep_duration(Some(past), now, true), Duration::ZERO);
    }

    /// B-43: PartialResponse の状態表現の不変条件を検証する。
    ///
    /// 実際の再送（`try_flush_partial`）は生きた h3::Connection（QUIC ハンドシェイク
    /// 完了）が必要なため単体では駆動できず、E2E/負荷再現は別途行う。ここでは
    /// ヘルパーが依存する状態表現（ヘッダのみ応答 vs ボディ応答、残バイトのスライス計算、
    /// 完了判定）が正しいことを検証する。
    #[test]
    fn test_b43_partial_response_state() {
        // ヘッダのみ応答（リダイレクト等）: head=Some, body 空。
        // try_flush_partial はヘッダ送出成功時に fin=true（body 空）で即完了する。
        let redirect = PartialResponse {
            head: Some(vec![h3::Header::new(b":status", b"302")]),
            body: Vec::new(),
            written: 0,
            send_watch: crate::l7::SendStallWatch::new(),
            prio: H3_PRIORITY_DEFAULT,
        };
        assert!(redirect.head.is_some(), "ヘッダ未送出であること");
        assert!(redirect.body.is_empty(), "ボディ無し = fin=true で完了扱い");

        // ボディ応答: StreamBlocked で保存された初期状態。
        let mut pr = PartialResponse {
            head: Some(vec![h3::Header::new(b":status", b"200")]),
            body: b"hello world".to_vec(),
            written: 0,
            send_watch: crate::l7::SendStallWatch::new(),
            prio: H3_PRIORITY_DEFAULT,
        };

        // ヘッダ送出成功を模擬（try_flush_partial の Ok アーム相当）。
        pr.head = None;
        assert!(!pr.body.is_empty(), "ボディありなのでボディ送出フェーズへ");

        // 部分送出を模擬し、残バイトのスライス計算と完了判定を検証。
        let first = 5usize;
        assert_eq!(&pr.body[pr.written..], b"hello world");
        pr.written += first;
        assert_eq!(
            &pr.body[pr.written..],
            b" world",
            "残バイトのみ再送されること"
        );
        assert!(pr.written < pr.body.len(), "まだ未完了");

        pr.written += pr.body.len() - pr.written;
        assert!(pr.written >= pr.body.len(), "全量送出で完了判定");
    }

    /// F-101: ヘッダブロックサイズ合計が MAX_HEADER_SIZE 判定に使えること（B-482: 擬似ヘッダを除く数も）
    #[test]
    fn test_h3_request_header_block_size() {
        use crate::pool::MAX_HEADER_SIZE;
        let small = vec![
            h3::Header::new(b":method", b"GET"),
            h3::Header::new(b":path", b"/"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":scheme", b"https"),
        ];
        let (small_sz, small_count) = h3_request_header_section(&small);
        assert!(small_sz < MAX_HEADER_SIZE);
        assert_eq!(small_count, 0);
        assert_eq!(
            small_sz,
            b":method".len()
                + b"GET".len()
                + b":path".len()
                + b"/".len()
                + b":authority".len()
                + b"localhost".len()
                + b":scheme".len()
                + b"https".len()
        );

        let big_val = vec![b'A'; 9000];
        let big = vec![
            h3::Header::new(b":method", b"GET"),
            h3::Header::new(b":path", b"/"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b"x-huge", &big_val),
        ];
        assert_eq!(h3_request_header_section(&big).1, 1);
        assert!(h3_request_header_section(&big).0 > MAX_HEADER_SIZE);
    }

    /// B-489: 分けて送られた cookie は `"; "` でつないで最初の位置の 1 つにする
    #[test]
    fn h3_cookie_crumbs_are_merged_into_one_field() {
        let mut list = vec![
            h3::Header::new(b":method", b"GET"),
            h3::Header::new(b"cookie", b"a=1"),
            h3::Header::new(b"accept", b"*/*"),
            h3::Header::new(b"cookie", b"sid=x"),
        ];
        h3_merge_cookie_crumbs(&mut list);
        let names: Vec<&[u8]> = list.iter().map(|h| h.name()).collect();
        assert_eq!(names, vec![&b":method"[..], b"cookie", b"accept"]);
        assert_eq!(list[1].value(), b"a=1; sid=x");
        let mut one = vec![h3::Header::new(b"cookie", b"a=1")];
        h3_merge_cookie_crumbs(&mut one);
        assert_eq!(one[0].value(), b"a=1");
    }

    /// B-18: GSO バッチの flush 判定。
    #[test]
    fn test_gso_batch_flush_rules() {
        // 空バッチには常に追加可能（flush 不要）
        assert!(!gso_batch_must_flush_before_append(0, 0, 1350, 0));
        assert!(!gso_batch_must_flush_before_append(0, 0, 65507, 0));

        // 均一サイズ・上限内は追加可能
        assert!(!gso_batch_must_flush_before_append(2, 2700, 1350, 1350));

        // 大きくなる場合は flush（GSO の均一サイズ要求）。小さい場合は最終セグメントとして同じ束に入れる
        // （追加した後で束を確定する。F-309）
        assert!(!gso_batch_must_flush_before_append(2, 2700, 800, 1350));
        assert!(gso_batch_must_flush_before_append(2, 2700, 1500, 1350));

        // B-18: 合計バイトが sendmsg の UDP ペイロード上限を超える場合は flush。
        // 従来は 64 セグメント × 1350B = 86.4KB まで蓄積し EMSGSIZE でバッチ全体が
        // 破棄されていた（48 セグメント目で 64800 + 1350 > 65507）。
        assert!(gso_batch_must_flush_before_append(
            48,
            48 * 1350,
            1350,
            1350
        ));

        // ちょうど上限までは許容
        let seg = 1000;
        let batch_len = 64_507; // + 1000 = 65507 (== MAX_GSO_BATCH_BYTES)
        assert!(!gso_batch_must_flush_before_append(10, batch_len, seg, seg));
        assert!(gso_batch_must_flush_before_append(
            10,
            batch_len + 1,
            seg,
            seg
        ));
    }

    /// `runtime::block_on` を使えるか。docker build のサンドボックス等、io_uring が拒否される環境ではランタイムを
    /// 起動できない（`http3_stream` のテストと同じ判定）
    #[cfg(all(target_os = "linux", veil_rt_uring))]
    fn runtime_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    #[cfg(all(unix, not(all(target_os = "linux", veil_rt_uring))))]
    fn runtime_available() -> bool {
        true
    }

    /// B-361: GSO を有効にしたソケットでも、cmsg の無い単発の送信は分割されない（1200 バイトを超える単発のパケット・
    /// 経路 MTU の探索のパケットがそのまま届く）。束は cmsg のセグメント長で分かれる
    #[cfg(target_os = "linux")]
    #[test]
    fn gso_socket_keeps_single_large_packets_whole() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let recv = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        recv.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let dest = recv.local_addr().unwrap();
        let sock = Rc::new(
            crate::udp::socket::QuicUdpSocket::bind_reuseport_with_gso(
                "127.0.0.1:0".parse().unwrap(),
                true,
            )
            .unwrap(),
        );
        if !sock.gso_enabled() {
            eprintln!("UDP GSO unsupported by this kernel; skipping");
            return;
        }
        let mut batch = vec![9u8; 1350];
        for b in [4u8, 5, 6] {
            batch.extend_from_slice(&[b; 1300]);
        }
        let sends = vec![
            event_loop::SendRaw {
                batch_start: 0,
                len: 1350,
                seg_size: 1350,
                segments: 1,
                dest,
            },
            event_loop::SendRaw {
                batch_start: 1350,
                len: 3 * 1300,
                seg_size: 1300,
                segments: 3,
                dest,
            },
        ];
        let s2 = sock.clone();
        crate::runtime::block_on(async move {
            let mut scratch = crate::udp::socket::MmsgSendScratch::with_batch(8);
            event_loop::send_mmsg_flush(&s2, &batch, &sends, &mut scratch).await;
        });
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        while got.len() < 4 {
            match recv.recv_from(&mut buf) {
                Ok((n, _)) => got.push((n, buf[0])),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("missing datagram after {got:?}: {e}"),
            }
        }
        assert_eq!(got, vec![(1350, 9), (1300, 4), (1300, 5), (1300, 6)]);
        assert!(sock.gso_enabled());
    }

    /// F-309: 最後のセグメントだけが短い束（応答の末尾）を 1 回の送出で送り、カーネルはその大きさのまま届ける
    #[cfg(target_os = "linux")]
    #[test]
    fn gso_batch_carries_a_short_last_segment() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let recv = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        recv.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let dest = recv.local_addr().unwrap();
        let sock = Rc::new(
            crate::udp::socket::QuicUdpSocket::bind_reuseport_with_gso(
                "127.0.0.1:0".parse().unwrap(),
                true,
            )
            .unwrap(),
        );
        if !sock.gso_enabled() {
            eprintln!("UDP GSO unsupported by this kernel; skipping");
            return;
        }
        let mut batch = Vec::new();
        for (b, n) in [(1u8, 1350), (2, 1350), (3, 700)] {
            batch.resize(batch.len() + n, b);
        }
        let sends = vec![event_loop::SendRaw {
            batch_start: 0,
            len: batch.len(),
            seg_size: 1350,
            segments: 3,
            dest,
        }];
        let s2 = sock.clone();
        crate::runtime::block_on(async move {
            let mut scratch = crate::udp::socket::MmsgSendScratch::with_batch(8);
            event_loop::send_mmsg_flush(&s2, &batch, &sends, &mut scratch).await;
        });
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        while got.len() < 3 {
            match recv.recv_from(&mut buf) {
                Ok((n, _)) => got.push((n, buf[0], buf[n - 1])),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("missing datagram after {got:?}: {e}"),
            }
        }
        assert_eq!(got, vec![(1350, 1, 1), (1350, 2, 2), (700, 3, 3)]);
        assert!(sock.gso_enabled());
    }

    /// F-305: カーネルが GSO の束を拒む経路（チェックサムを付けないソケット。`SO_NO_CHECK` で `EINVAL` になる）では、
    /// ソケットの GSO を下ろし、拒まれた束を 1 パケットずつ送り直す（パケットを失わない）。sendmmsg の経路と
    /// io_uring の送出の経路（io_uring のビルドだけ）の両方で確かめる
    #[cfg(target_os = "linux")]
    #[test]
    fn gso_rejection_falls_back_to_single_packets() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let paths: &[bool] = if cfg!(veil_rt_uring) {
            &[false, true]
        } else {
            &[false]
        };
        for &use_uring in paths {
            let recv = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            recv.set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let dest = recv.local_addr().unwrap();
            let sock = Rc::new(
                crate::udp::socket::QuicUdpSocket::bind_reuseport_with_gso(
                    "127.0.0.1:0".parse().unwrap(),
                    true,
                )
                .unwrap(),
            );
            if !sock.gso_enabled() {
                eprintln!("UDP GSO unsupported by this kernel; skipping");
                return;
            }
            let on: libc::c_int = 1;
            // SAFETY: 有効な UDP ソケットに c_int の値を渡す
            let r = unsafe {
                libc::setsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NO_CHECK,
                    &on as *const libc::c_int as *const libc::c_void,
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            assert_eq!(r, 0);
            // 100 + 100 + 50 バイトの 3 パケットの束
            let mut batch = vec![1u8; 100];
            batch.extend_from_slice(&[2u8; 100]);
            batch.extend_from_slice(&[3u8; 50]);
            let sends = vec![event_loop::SendRaw {
                batch_start: 0,
                len: batch.len(),
                seg_size: 100,
                segments: 3,
                dest,
            }];
            let s2 = sock.clone();
            let still_gso = crate::runtime::block_on(async move {
                #[cfg(veil_rt_uring)]
                if use_uring {
                    event_loop::put_uring_udp_send(crate::runtime::udp_send::UringUdpSend::new(
                        s2.as_raw_fd(),
                        8,
                    ));
                }
                let mut scratch = crate::udp::socket::MmsgSendScratch::with_batch(8);
                event_loop::send_mmsg_flush(&s2, &batch, &sends, &mut scratch).await;
                #[cfg(veil_rt_uring)]
                if use_uring {
                    assert!(
                        event_loop::take_uring_udp_send().is_some(),
                        "the io_uring send path was not used"
                    );
                }
                s2.gso_enabled()
            });
            assert!(!still_gso, "GSO stayed enabled (uring={use_uring})");
            let mut got = Vec::new();
            let mut buf = [0u8; 2048];
            while got.len() < 3 {
                match recv.recv_from(&mut buf) {
                    Ok((n, _)) => got.push((n, buf[0])),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("a split packet was lost (uring={use_uring}): {e}"),
                }
            }
            assert_eq!(got, vec![(100, 1), (100, 2), (50, 3)], "uring={use_uring}");
        }
    }

    // --------------------
    // B-38 / B-39 単体テスト
    // --------------------

    /// B-39: gRPC はルート prefix を剥がさずフルパスを維持する
    #[test]
    fn test_b39_upstream_path_preserves_grpc_full_path() {
        let prefix = b"/grpc.test.v1.TestService";
        let path = "/grpc.test.v1.TestService/UnaryCall";
        let got = compute_upstream_request_path(path, prefix, "", true);
        assert_eq!(got, path, "gRPC must keep full service/method path");
    }

    /// B-39: 非 gRPC は /* プレフィックスを除去する
    #[test]
    fn test_b39_upstream_path_strips_wildcard_prefix() {
        let prefix = b"/api";
        let path = "/api/v1/items";
        let got = compute_upstream_request_path(path, prefix, "", false);
        assert_eq!(got, "/v1/items");

        // target path_prefix 前置
        let got2 = compute_upstream_request_path(path, prefix, "/backend", false);
        assert_eq!(got2, "/backend/v1/items");

        // prefix なし
        assert_eq!(
            compute_upstream_request_path("/health", b"", "", false),
            "/health"
        );

        // 空パスは /
        assert_eq!(compute_upstream_request_path("", b"", "", true), "/");
        assert_eq!(compute_upstream_request_path("", b"", "", false), "/");
    }

    /// ルートの接頭辞の末尾の `/` は剥がさない（`path = "/"` のルートで `//admin/x` を `/admin/x` にしない。
    /// HTTP/1.1・HTTP/2 の `compute_upstream_path` と同じ）
    #[test]
    fn root_route_keeps_double_slash_upstream() {
        assert_eq!(
            compute_upstream_request_path("//admin/x", b"/", "", false),
            "//admin/x"
        );
        assert_eq!(
            compute_upstream_request_path("//admin/x", b"/", "/v1", false),
            "/v1//admin/x"
        );
        assert_eq!(
            compute_upstream_request_path("/x", b"/", "/v1", false),
            "/v1/x"
        );
        assert_eq!(compute_upstream_request_path("/", b"/", "", false), "/");
    }

    /// B-39: compute_backend_path は preserve_full=false と同等
    #[test]
    fn test_compute_backend_path_matches_upstream_helper() {
        let target = ProxyTarget::parse("http://127.0.0.1:9004").expect("target");
        let path = b"/grpc.test.v1.TestService/UnaryCall";
        let prefix = b"/grpc.test.v1.TestService";
        let a = compute_backend_path(&target, path, prefix);
        let b = compute_upstream_request_path(
            std::str::from_utf8(path).unwrap(),
            prefix,
            &target.path_prefix,
            false,
        );
        assert_eq!(a, b);
        // プレフィックス除去後
        assert_eq!(a, "/UnaryCall");
    }

    /// B-39: trailers をヘッダへマージし、重複名は既存を優先
    #[test]
    fn test_b39_merge_response_headers_and_trailers() {
        let headers = vec![
            (b"content-type".to_vec(), b"application/grpc".to_vec()),
            (b"connection".to_vec(), b"close".to_vec()),
            (b"content-length".to_vec(), b"0".to_vec()),
        ];
        let trailers = vec![
            (b"grpc-status".to_vec(), b"0".to_vec()),
            (b"grpc-message".to_vec(), b"ok".to_vec()),
            // 既存 content-type は上書きしない
            (b"content-type".to_vec(), b"should-not-win".to_vec()),
        ];

        let merged = merge_response_headers_and_trailers(&headers, &trailers, false);
        assert!(!merged
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(b"connection")));
        assert!(merged
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case(b"grpc-status") && v == b"0"));
        assert!(merged
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case(b"content-type") && v == b"application/grpc"));

        // 圧縮時は content-length / content-encoding を落とす
        let compressed = merge_response_headers_and_trailers(&headers, &[], true);
        assert!(!compressed
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(b"content-length")));
    }

    /// B-38: モジュール空ならヘッダをそのまま返す（WASM エンジン不要）
    #[cfg(feature = "wasm")]
    #[test]
    fn test_b38_apply_h3_wasm_empty_modules_passthrough() {
        let modules = crate::wasm_plugin_config::WasmModules::default();
        let headers = vec![(b"x-a".to_vec(), b"1".to_vec())];
        let out = futures::executor::block_on(apply_h3_wasm_response_headers::<true, false>(
            &modules,
            200,
            headers.clone(),
        ));
        assert_eq!(out.ok(), Some(headers));
    }

    /// B-41: 初期ヘッダから grpc-status/message と CL を除外し trailers 専用にする
    #[cfg(feature = "grpc")]
    #[test]
    fn test_b41_filter_h3_grpc_initial_headers() {
        let headers: &[(&[u8], &[u8])] = &[
            (b":status", b"200"),
            (b"content-type", b"application/grpc"),
            (b"grpc-status", b"0"),
            (b"grpc-message", b"ok"),
            (b"content-length", b"12"),
            (b"x-server-id", b"grpc-server"),
            (b"date", b"Fri, 10 Jul 2026 00:00:00 GMT"),
        ];
        let kept: Vec<(&[u8], &[u8])> = filter_h3_grpc_initial_headers(headers).collect();
        assert_eq!(kept.len(), 2);
        assert!(kept
            .iter()
            .any(|(n, v)| *n == b"x-server-id" && *v == b"grpc-server"));
        assert!(kept.iter().any(|(n, _)| *n == b"date"));
        assert!(!kept
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(b"grpc-status")));
        assert!(!kept
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(b"content-length")));
    }

    /// B-39: content-type から gRPC を検出
    #[cfg(feature = "grpc")]
    #[test]
    fn test_b39_header_pairs_indicate_grpc() {
        assert!(header_pairs_indicate_grpc(&[(
            b"content-type".to_vec(),
            b"application/grpc".to_vec()
        )]));
        assert!(header_pairs_indicate_grpc(&[(
            b"Content-Type".to_vec(),
            b"application/grpc+proto".to_vec()
        )]));
        assert!(!header_pairs_indicate_grpc(&[(
            b"content-type".to_vec(),
            b"application/json".to_vec()
        )]));
        assert!(!header_pairs_indicate_grpc(&[]));
    }

    /// B-97: 応答ヘッダを 1 回の確保に詰める（`:status` を除き、content-length を足す）。
    #[test]
    fn test_b97_pack_resp_headers() {
        let packed = pack_resp_headers(
            &[
                (b":status", b"200"),
                (b"content-type", b"text/plain"),
                (b"x-empty", b""),
            ],
            Some(1234),
        );
        let pairs: Vec<(&[u8], &[u8])> = packed
            .iter()
            .map(|(n, v)| (n.as_ref(), v.as_ref()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (&b"content-type"[..], &b"text/plain"[..]),
                (&b"x-empty"[..], &b""[..]),
                (&b"content-length"[..], &b"1234"[..]),
            ]
        );
        assert!(pack_resp_headers(&[], None).is_empty());
        let only_cl = pack_resp_headers(&[], Some(0));
        assert_eq!(only_cl.len(), 1);
        assert_eq!(only_cl[0].1.as_ref(), b"0");
    }

    /// Http3Handler::is_grpc_request と同等の content-type 判定
    #[cfg(feature = "grpc")]
    #[test]
    fn test_b39_is_grpc_content_type_via_headers_module() {
        assert!(crate::grpc::headers::is_grpc_content_type(
            b"application/grpc"
        ));
        assert!(crate::grpc::headers::is_grpc_content_type(
            b"application/grpc+proto"
        ));
        assert!(!crate::grpc::headers::is_grpc_content_type(b"text/plain"));
    }

    // --------------------
    // B-617・B-618: 送れない（StreamBlocked）ときの決まった応答・見出しの送り直し
    // --------------------

    /// 両者の送れるパケットを全部相手へ渡す（ネットワークの代わり）
    fn b617_pump(
        client: &mut quiche::Connection,
        server: &mut H3Conn,
        c: SocketAddr,
        s: SocketAddr,
    ) {
        let mut buf = [0u8; 1500];
        loop {
            let mut moved = false;
            while let Ok((n, _)) = client.send(&mut buf) {
                let _ = server.recv(&mut buf[..n], quiche::RecvInfo { from: c, to: s });
                moved = true;
            }
            while let Ok((n, _)) = server.send(&mut buf) {
                let _ = client.recv(&mut buf[..n], quiche::RecvInfo { from: s, to: c });
                moved = true;
            }
            if !moved {
                break;
            }
        }
    }

    /// B-617・B-618 の試験の舞台: クライアント（quiche）とサーバ（veil の `H3Conn`）を握手まで進めた HTTP/3 の接続。
    /// サーバが接続全体で送れる量（クライアントの MAX_DATA）は `max_data` だけ（ストリームごとの上限は大きくし、接続の
    /// 上限が先に効くようにする）
    struct BlockedPair {
        client: quiche::Connection,
        server: H3Conn,
        ch3: h3::Connection,
        sh3: h3::Connection,
        c: SocketAddr,
        s: SocketAddr,
    }

    impl BlockedPair {
        fn new(max_data: u64) -> Self {
            Self::with_idle_timeout(max_data, 0)
        }

        /// サーバの `max_idle_timeout`（ミリ秒。0 は無し）を置いた [`Self::new`]
        fn with_idle_timeout(max_data: u64, idle_ms: u64) -> Self {
            Self::with_limits(max_data, idle_ms, None)
        }

        /// クライアントの接続の窓が `max_window` より大きくならない（往復が短いと quiche が窓を倍にする）
        /// [`Self::with_idle_timeout`]
        fn with_limits(max_data: u64, idle_ms: u64, max_window: Option<u64>) -> Self {
            Self::with_stream_window(max_data, idle_ms, max_window, 10 << 20)
        }

        /// クライアントのストリームごとの窓が `stream_window` の [`Self::with_limits`]
        fn with_stream_window(
            max_data: u64,
            idle_ms: u64,
            max_window: Option<u64>,
            stream_window: u64,
        ) -> Self {
            let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
            let mut server_cfg = new_quic_config_with_certs(
                ck.cert.pem().as_bytes(),
                ck.signing_key.serialize_pem().as_bytes(),
                None,
            )
            .expect("server config");
            server_cfg
                .set_application_protos(h3::APPLICATION_PROTOCOL)
                .unwrap();
            server_cfg.set_initial_max_data(10 << 20);
            server_cfg.set_initial_max_stream_data_bidi_remote(10 << 20);
            server_cfg.set_initial_max_streams_bidi(16);
            server_cfg.set_initial_max_streams_uni(10);
            server_cfg.set_initial_max_stream_data_uni(1 << 20);
            server_cfg.set_max_idle_timeout(idle_ms);
            let mut client_cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
            client_cfg
                .set_application_protos(h3::APPLICATION_PROTOCOL)
                .unwrap();
            client_cfg.verify_peer(false);
            client_cfg.set_initial_max_data(max_data);
            if let Some(max) = max_window {
                client_cfg.set_max_connection_window(max);
            }
            client_cfg.set_initial_max_stream_data_bidi_local(stream_window);
            client_cfg.set_initial_max_streams_uni(10);
            client_cfg.set_initial_max_stream_data_uni(1 << 20);
            let c: SocketAddr = "127.0.0.1:40617".parse().unwrap();
            let s: SocketAddr = "127.0.0.1:4617".parse().unwrap();
            let mut client = quiche::connect(
                Some("localhost"),
                &ConnectionId::from_ref(&[6u8; 16]),
                c,
                s,
                &mut client_cfg,
            )
            .unwrap();
            let mut server: H3Conn = quiche::accept_with_buf_factory::<ZcFactory>(
                &ConnectionId::from_ref(&[7u8; 16]),
                None,
                s,
                c,
                &mut server_cfg,
            )
            .unwrap();
            b617_pump(&mut client, &mut server, c, s);
            assert!(client.is_established() && server.is_established());
            let h3_cfg = h3::Config::new().unwrap();
            let ch3 = h3::Connection::with_transport(&mut client, &h3_cfg).unwrap();
            let sh3 = h3::Connection::with_transport(&mut server, &h3_cfg).unwrap();
            let mut p = Self {
                client,
                server,
                ch3,
                sh3,
                c,
                s,
            };
            p.pump();
            p
        }

        fn pump(&mut self) {
            b617_pump(&mut self.client, &mut self.server, self.c, self.s);
        }

        /// GET を 1 つ送り、サーバが見出しを受けたストリームの ID
        fn request(&mut self) -> u64 {
            self.request_with(b"GET", true)
        }

        /// 要求の見出しを送り（`fin` が偽なら要求の側は開いたまま。本文を送る要求）、サーバが見出しを受けたストリームの ID
        fn request_with(&mut self, method: &[u8], fin: bool) -> u64 {
            let req = [
                h3::Header::new(b":method", method),
                h3::Header::new(b":scheme", b"https"),
                h3::Header::new(b":authority", b"localhost"),
                h3::Header::new(b":path", b"/"),
            ];
            let sid = self.ch3.send_request(&mut self.client, &req, fin).unwrap();
            self.pump();
            loop {
                match self.sh3.poll(&mut self.server) {
                    Ok((id, h3::Event::Headers { .. })) if id == sid => return sid,
                    Ok(_) => continue,
                    Err(e) => panic!("server poll: {e:?}"),
                }
            }
        }
    }

    /// クライアントがストリームごとに受けたもの: (見出し（受けた回数だけ）, 見出しの後に続きがあったか, 本文,
    /// 終わりを受けたか)
    type B617Received = (Vec<Vec<(Vec<u8>, Vec<u8>)>>, Vec<bool>, Vec<u8>, bool);

    /// クライアントが受けられるものを全部読む（読んだ分だけ MAX_DATA が出る）
    fn b617_client_receive(p: &mut BlockedPair, got: &mut HashMap<u64, B617Received>) {
        p.pump();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match p.ch3.poll(&mut p.client) {
                Ok((id, h3::Event::Headers { list, more_frames })) => {
                    let e = got.entry(id).or_default();
                    e.0.push(
                        list.iter()
                            .map(|h| (h.name().to_vec(), h.value().to_vec()))
                            .collect(),
                    );
                    e.1.push(more_frames);
                }
                Ok((id, h3::Event::Data)) => {
                    while let Ok(n) = p.ch3.recv_body(&mut p.client, id, &mut buf) {
                        got.entry(id).or_default().2.extend_from_slice(&buf[..n]);
                    }
                }
                Ok((id, h3::Event::Finished)) => got.entry(id).or_default().3 = true,
                Ok(_) => {}
                Err(h3::Error::Done) => break,
                Err(e) => panic!("client poll: {e:?}"),
            }
            p.pump();
        }
    }

    /// ストリーム A の本文で接続のクレジット（`BlockedPair::new(16 * 1024)`）を使い切る（クライアントは A を読まないので
    /// MAX_DATA は来ない）。輻輳窓で止まった分は ACK で空くので、送り込んでは渡すを、送り込めなくなるまで繰り返す。
    /// (A のストリームの ID, A の送れた本文の量)
    fn b617_use_up_credit(p: &mut BlockedPair) -> (u64, usize) {
        let a = p.request();
        assert!(matches!(
            send_h3_head_fin(
                &mut p.sh3,
                &mut p.server,
                a,
                200,
                &[],
                false,
                true,
                H3_PRIORITY_DEFAULT
            ),
            HeadSend::Sent
        ));
        let big = Bytes::from(vec![b'a'; 64 * 1024]);
        let mut off = 0usize;
        let mut stuck = 0;
        while stuck < 2 {
            match send_h3_body(&mut p.sh3, &mut p.server, a, &big, off, false) {
                BodySend::Partial(n) => {
                    off = n;
                    stuck = 0;
                }
                BodySend::Blocked => stuck += 1,
                BodySend::Done => panic!("the connection credit was not used up"),
                BodySend::Error => panic!("send_h3_body error"),
            }
            p.pump();
        }
        assert!(off > 0 && off < 16 * 1024, "{off}");
        (a, off)
    }

    /// B-617・B-618: 接続のクレジット（クライアントの MAX_DATA）を別のストリームの本文が使い切っていて quiche が見出しを
    /// StreamBlocked で断るとき、メインループの決まった応答（タスクの 502・504、応えずに終わったタスクの 502、本文の上限の
    /// 413）と上流の応答の見出しは送り直しの状態に載って待ち、クレジットが空いたら送られる。以前の決まった応答は
    /// 撃ちっ放しで、送れないまま「送り終えた」印を立て、クライアントには見出しも FIN もリセットも届かなかった（B-617）。
    /// 送り直す見出しは最初の fin を持つ（本文の無い応答は HEADERS で閉じる。以前は fin を落として空の DATA で閉じた。B-618）
    #[test]
    fn b617_blocked_canned_responses_wait_in_the_retry_state() {
        use crate::http3_stream::RespMsg;
        let mut p = BlockedPair::new(16 * 1024);
        let (a, off) = b617_use_up_credit(&mut p);

        enum Case {
            TaskError(u16),
            TaskEndedWithoutHead,
            BodyTooLarge,
            BodilessHead,
        }
        // (名前, 要求の状態の作り方, 期待する :status, 本文)。決まった応答は本文が続き（fin 無し）自分の `server` を付ける。
        // 本文の無い上流の応答は見出しで閉じ（fin）、上流が `own_server = false` で渡した
        let cases = [
            (
                "task 502",
                Case::TaskError(502),
                &b"502"[..],
                &b"Bad Gateway"[..],
            ),
            (
                "task 504",
                Case::TaskError(504),
                &b"504"[..],
                &b"Gateway Timeout"[..],
            ),
            (
                "no head",
                Case::TaskEndedWithoutHead,
                &b"502"[..],
                &b"Bad Gateway"[..],
            ),
            (
                "413",
                Case::BodyTooLarge,
                &b"413"[..],
                &b"Payload Too Large"[..],
            ),
            ("bodiless head", Case::BodilessHead, &b"204"[..], &b""[..]),
        ];
        let mut streams = Vec::new();
        for (name, case, status, body) in cases {
            let sid = p.request();
            let (req_tx, _req_rx) = crate::http3_stream::channel::<Bytes>(4);
            let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(4);
            let mut ps = ProxyStream::new(resp_rx, req_tx, false, 0);
            match case {
                Case::TaskError(s) => {
                    assert!(resp_tx.try_send(RespMsg::Error { status: s }).is_ok());
                }
                Case::TaskEndedWithoutHead => {}
                Case::BodyTooLarge => {
                    ps.req_too_large = true;
                    ps.req_tx = None;
                }
                Case::BodilessHead => {
                    let head = RespMsg::Head {
                        status: 204,
                        headers: vec![(Bytes::from_static(b"x-b618"), Bytes::from_static(b"1"))],
                        own_server: false,
                    };
                    assert!(resp_tx.try_send(head).is_ok());
                }
            }
            // タスクは終わっている（受信端は「終わり」を見る）
            drop(resp_tx);
            // 送り直しの見出しが持つ (fin, own_server)（B-618）
            let parked = if body.is_empty() {
                (true, false)
            } else {
                (false, true)
            };
            // 送れない間は何度呼んでも送り直しの状態で待つ（送り終えた印を立てない・載せ直さない）
            for round in 0..2 {
                let progressed = b617_drive(&mut p, sid, &mut ps);
                let ctx = format!("{name}, round {round}");
                assert!(
                    !ps.resp_fin_sent,
                    "{ctx}: marked finished without sending anything"
                );
                assert!(
                    ps.head_pending.is_some(),
                    "{ctx}: the response head was dropped"
                );
                // B-618: 送り直しの状態が最初の fin と `own_server` を持つ（`server` を付けるかどうかは単体試験では
                // 見えない: 単体試験では `[server] server_header_enabled` が無効。付かないことは E2E が見る）
                assert_eq!(
                    ps.head_pending.as_ref().map(|h| (h.fin, h.own_server)),
                    Some(parked),
                    "{ctx}: (fin, own_server) of the parked head"
                );
                assert!(!ps.resp_started && ps.resp_status == 0, "{ctx}");
                assert!(!progressed, "{ctx}: being blocked is not progress");
            }
            streams.push((name, sid, ps, status, body));
        }

        // クライアントが A を読むとクレジットが空き（MAX_DATA）、待っていた応答が送られる
        let mut got: HashMap<u64, B617Received> = HashMap::new();
        b617_client_receive(&mut p, &mut got);
        assert_eq!(got.get(&a).map(|r| r.2.len()), Some(off), "stream A");
        for (name, sid, ps, status, _) in streams.iter_mut() {
            assert!(
                b617_drive(&mut p, *sid, ps),
                "{name}: nothing was sent after the credit came back"
            );
            assert!(ps.resp_fin_sent, "{name}");
            assert!(
                ps.head_pending.is_none() && !ps.body_pending.is_some(),
                "{name}"
            );
            let want: u16 = std::str::from_utf8(status).unwrap().parse().unwrap();
            assert_eq!((ps.resp_started, ps.resp_status), (true, want), "{name}");
        }
        b617_client_receive(&mut p, &mut got);
        for (name, sid, ps, status, body) in &streams {
            let r = got
                .get(sid)
                .unwrap_or_else(|| panic!("{name}: the client got nothing"));
            assert_eq!(r.0.len(), 1, "{name}: one response head: {:?}", r.0);
            let head = &r.0[0];
            let field = |n: &[u8]| head.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
            assert_eq!(
                field(b":status").as_deref(),
                Some(*status),
                "{name}: {head:?}"
            );
            assert_eq!(r.2, *body, "{name}");
            assert!(r.3, "{name}: no end of stream");
            if body.is_empty() {
                // B-618: 送り直した見出しが FIN を運んだ（HEADERS の後に何も続かない）
                assert_eq!(r.1, vec![false], "{name}: the retried head lost its fin");
                assert_eq!(field(b"x-b618").as_deref(), Some(&b"1"[..]), "{name}");
            } else {
                // 決まった応答の長さと本文が合う。記録に使う送った量（見出し 1 + 本文）にも本文が入る
                let len = body.len().to_string();
                assert_eq!(
                    field(b"content-length").as_deref(),
                    Some(len.as_bytes()),
                    "{name}"
                );
                assert_eq!(
                    field(b"content-type").as_deref(),
                    Some(&b"text/plain"[..]),
                    "{name}"
                );
                assert_eq!(ps.send_watch.sent, 1 + body.len() as u64, "{name}");
            }
        }
        assert!(!p.client.is_closed(), "{:?}", p.client.peer_error());
    }

    /// B-617: 決まった応答の `content-length` は本文の長さと合う（見出しも本文も静的な値で、確保せずに渡す）
    #[test]
    fn b617_simple_error_content_length_matches_the_body() {
        for status in [413, 502, 504, 500] {
            let (body, len) = simple_h3_error_body(status);
            let len: usize = std::str::from_utf8(len).unwrap().parse().unwrap();
            assert_eq!(len, body.len(), "{status}");
        }
    }

    /// `drive_response_flush` を 1 回呼ぶ（戻り値は進捗があったか）。F-360: この呼び出しで作った内部の urgency 0 の仕事
    /// （送り直しを待つ見出し・決まった応答）は、作った所が渡した [`PrioLevels`] に [`PRIO_URGENT_WORK`] を立てる
    /// （表を 1 回回す駆動はストリームを見直さない）。前から残っていた仕事は urgency ごとに回す駆動が数え直す
    fn b617_drive(p: &mut BlockedPair, sid: u64, ps: &mut ProxyStream) -> bool {
        let urgent_before = ps.send_blocked() && ps.server_urgent();
        let canned_before = ps.canned;
        let mut levels = PrioLevels::default();
        let progressed = drive_response_flush(&mut p.sh3, &mut p.server, sid, ps, &mut levels);
        if (!urgent_before || (!canned_before && ps.canned))
            && ps.send_blocked()
            && ps.server_urgent()
        {
            assert!(
                levels.urgent(),
                "stream {sid}: internal urgent work was created without PRIO_URGENT_WORK"
            );
        }
        progressed
    }

    /// B-617: 上流の応答の見出しが送り直しを待つ（StreamBlocked）間に本文が上限を超えたら、待っていた見出しを 413 に
    /// 替える（以前と同じ順）。413 は 1 回だけ載せ（送れない間に何度駆動しても載せ直さない）、クライアントに届く見出しは
    /// 413 の 1 つだけで、上流の見出し・チャネルに残る上流の本文は送らない
    #[test]
    fn b617_413_replaces_a_blocked_upstream_head_once() {
        use crate::http3_stream::RespMsg;
        let mut p = BlockedPair::new(16 * 1024);
        let (a, off) = b617_use_up_credit(&mut p);
        let sid = p.request();
        let (req_tx, _req_rx) = crate::http3_stream::channel::<Bytes>(4);
        let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(4);
        let mut ps = ProxyStream::new(resp_rx, req_tx, false, 0);
        let head = RespMsg::Head {
            status: 200,
            headers: vec![(Bytes::from_static(b"x-up"), Bytes::from_static(b"1"))],
            own_server: true,
        };
        assert!(resp_tx.try_send(head).is_ok());
        let body = RespMsg::Body(Bytes::from_static(b"upstream body"));
        assert!(resp_tx.try_send(body).is_ok());
        // 上流の見出しは送れずに送り直しを待つ
        assert!(!b617_drive(&mut p, sid, &mut ps));
        assert_eq!(ps.head_pending.as_ref().map(|h| h.status), Some(200));
        // 本文が上限を超えた（pump は印を立てて本文の送り手を外す）
        ps.req_too_large = true;
        ps.req_tx = None;
        let mut parked = None;
        for round in 0..3 {
            let progressed = b617_drive(&mut p, sid, &mut ps);
            assert!(!progressed, "round {round}: being blocked is not progress");
            let Some(hp) = &ps.head_pending else {
                panic!("round {round}: the 413 head was dropped");
            };
            assert_eq!(hp.status, 413, "round {round}");
            // 載せ直すと見出しの表を作り直す（前の表が生きている間に作るので、別の番地になる）
            let at = hp.headers.as_ptr();
            assert_eq!(
                *parked.get_or_insert(at),
                at,
                "round {round}: the 413 was parked again"
            );
            assert!(!ps.resp_fin_sent && !ps.resp_started, "round {round}");
        }
        assert!(!ps.req_too_large);

        // クレジットが空くと 413 だけが出る
        let mut got: HashMap<u64, B617Received> = HashMap::new();
        b617_client_receive(&mut p, &mut got);
        assert_eq!(got.get(&a).map(|r| r.2.len()), Some(off), "stream A");
        assert!(b617_drive(&mut p, sid, &mut ps));
        assert!(ps.resp_fin_sent && ps.resp_started);
        assert_eq!((ps.resp_status, ps.send_watch.sent), (413, 1 + 17));
        // 終えたストリームはもう駆動しない（チャネルに残る上流の本文を読まない）
        assert!(!b617_drive(&mut p, sid, &mut ps));
        b617_client_receive(&mut p, &mut got);
        let r = &got[&sid];
        assert_eq!(r.0.len(), 1, "one response head: {:?}", r.0);
        let status = r.0[0].iter().find(|(k, _)| k == b":status");
        assert_eq!(status.map(|(_, v)| &v[..]), Some(&b"413"[..]));
        assert!(!r.0[0].iter().any(|(k, _)| k == b"x-up"));
        assert_eq!(r.2, b"Payload Too Large");
        assert!(r.3, "no end of stream");
        drop(resp_tx);
        assert!(!p.client.is_closed(), "{:?}", p.client.peer_error());
    }

    /// B-617: quiche が StreamBlocked 以外の誤りで送信を断ったら、どの送る所でもストリームを終える（送り直しを待たない。
    /// 終えたストリームはもう駆動しない）。この誤りの普通の原因はクライアントの STOP_SENDING（quiche が相手の値で
    /// RESET_STREAM を積む。veil は上書きしない）。要求を送り終えた（FIN）ストリームは、STOP_SENDING を受けた quiche が
    /// 断った送信の中で片付けるので、veil のリセットは何もしない。要求の側が開いたまま（本文を送る途中）のストリームは
    /// 片付かずに残るので、veil が自分の値でリセットを重ねないこと（`reset_after_send_error` の確かめ）をこちらで見る。
    /// 修正の前（印だけを立てた）でも通る試験（送る所を通ることの確認）
    #[test]
    fn b617_send_errors_end_the_stream_at_every_send_site() {
        use crate::http3_stream::RespMsg;
        #[derive(Clone, Copy, PartialEq)]
        enum Site {
            Head,
            Body,
            RetriedHead,
            RetriedBody,
            Fin,
            RetriedFin,
        }
        let mut p = BlockedPair::new(10 << 20);
        let sites = [
            ("head", Site::Head),
            ("body", Site::Body),
            ("retried head", Site::RetriedHead),
            ("retried body", Site::RetriedBody),
            ("fin", Site::Fin),
            ("retried fin", Site::RetriedFin),
        ];
        for (open, (site_name, site)) in [false, true]
            .into_iter()
            .flat_map(|open| sites.iter().map(move |s| (open, *s)))
        {
            let name = format!("{site_name}, request open = {open}");
            let sid = if open {
                p.request_with(b"POST", false)
            } else {
                p.request()
            };
            let (req_tx, _req_rx) = crate::http3_stream::channel::<Bytes>(4);
            let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(4);
            let mut ps = ProxyStream::new(resp_rx, req_tx, open, 0);
            let head = || RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: true,
            };
            // 見出しの後で止める所は、先に見出しを送っておく
            if site != Site::Head && site != Site::RetriedHead {
                assert!(resp_tx.try_send(head()).is_ok());
                assert!(b617_drive(&mut p, sid, &mut ps), "{name}");
                assert!(ps.resp_started && !ps.resp_fin_sent, "{name}");
            }
            match site {
                Site::Head => assert!(resp_tx.try_send(head()).is_ok()),
                Site::RetriedHead => {
                    ps.head_pending = Some(HeadPending {
                        status: 200,
                        headers: Vec::new(),
                        fin: false,
                        own_server: true,
                    });
                }
                Site::RetriedBody => {
                    ps.body_pending = BodyPending::Bytes(Bytes::from_static(b"body"), 0, false);
                }
                Site::RetriedFin => ps.need_fin = true,
                Site::Body | Site::Fin => {}
            }
            // クライアントが応答を読むのをやめる（STOP_SENDING。H3_REQUEST_CANCELLED）
            p.client
                .stream_shutdown(sid, quiche::Shutdown::Read, 0x10c)
                .unwrap();
            p.pump();
            if site == Site::Body {
                let b = RespMsg::Body(Bytes::from_static(b"body"));
                assert!(resp_tx.try_send(b).is_ok());
            }
            if site == Site::Fin {
                drop(resp_tx);
            }
            assert!(b617_drive(&mut p, sid, &mut ps), "{name}: not ended");
            assert!(ps.resp_fin_sent && !ps.need_fin, "{name}");
            assert!(ps.head_pending.is_none(), "{name}");
            assert!(!ps.body_pending.is_some(), "{name}");
            assert!(!b617_drive(&mut p, sid, &mut ps), "{name}: driven again");
            // veil は相手が止めたストリームに自分のリセットを重ねない（quiche が STOP_SENDING を受けたときに積んだ、
            // 相手の値の RESET_STREAM だけ）
            let st = p.server.stats();
            assert_eq!(
                st.reset_stream_count_local, st.stopped_stream_count_remote,
                "{name}: veil reset a stream the client had stopped"
            );
        }
        assert!(!p.client.is_closed(), "{:?}", p.client.peer_error());
    }

    /// トレーラを送れず（`send_additional_headers` の誤り）、代わりの空の DATA + FIN も断られたら、送信側をリセットして
    /// 終える（`H3_INTERNAL_ERROR`）。以前は何も送らずに `resp_fin_sent` を立て、クライアントは FIN もリセットも受けずに
    /// 自分の期限まで待った（B-617 の送る所のうち、トレーラだけが残っていた）。両方が断られるのは見出しの前のトレーラ
    /// （h3 の層が `FrameUnexpected` で断る）
    #[cfg(any(feature = "grpc", feature = "handler"))]
    #[test]
    fn b617_trailers_fallback_failure_resets_the_stream() {
        use crate::http3_stream::RespMsg;
        let mut p = BlockedPair::new(10 << 20);
        let sid = p.request();
        let (req_tx, _req_rx) = crate::http3_stream::channel::<Bytes>(4);
        let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(4);
        let mut ps = ProxyStream::new(resp_rx, req_tx, false, 0);
        let trailers = vec![(Bytes::from_static(b"grpc-status"), Bytes::from_static(b"0"))];
        assert!(resp_tx.try_send(RespMsg::Trailers(trailers)).is_ok());
        assert!(b617_drive(&mut p, sid, &mut ps));
        assert!(ps.resp_fin_sent);
        p.pump();
        let mut reset = None;
        loop {
            match p.ch3.poll(&mut p.client) {
                Ok((id, h3::Event::Reset(e))) if id == sid => reset = Some(e),
                Ok(_) => {}
                Err(h3::Error::Done) => break,
                Err(e) => panic!("client poll: {e:?}"),
            }
        }
        assert_eq!(
            reset,
            Some(H3_INTERNAL_ERROR),
            "the stream was left without a FIN or a reset"
        );
        assert!(!p.client.is_closed(), "{:?}", p.client.peer_error());
    }

    // --------------------
    // B-648・B-649・B-650: 要求の側のリセット・接続の送信の枠を待つ応答の送り直し
    // --------------------

    /// B-648・B-650 の試験の舞台: [`BlockedPair`] のサーバ側を `Http3Handler` に入れたもの（`process_h3_events`・
    /// `drive_proxy_streams` を通す）。クライアント（quiche）と h3 はそのまま使う
    struct HandlerPair {
        client: quiche::Connection,
        ch3: h3::Connection,
        h: Http3Handler,
        c: SocketAddr,
        s: SocketAddr,
    }

    impl HandlerPair {
        fn new(p: BlockedPair) -> Self {
            let BlockedPair {
                client,
                server,
                ch3,
                sh3,
                c,
                s,
            } = p;
            let key: crate::http3_stream::ConnKey =
                Rc::new(ConnectionId::from_ref(&[7u8; 16]).into_owned());
            let notify = crate::http3_stream::ConnWaker::new(
                key.clone(),
                Default::default(),
                crate::http3_stream::H3Notify::new(),
            );
            let mut h = Http3Handler::new(
                server,
                c,
                notify,
                crate::http3_stream::backend_task_spawner(),
                key,
            );
            h.h3_conn = Some(sh3);
            Self {
                client,
                ch3,
                h,
                c,
                s,
            }
        }

        fn pump(&mut self) {
            b617_pump(&mut self.client, &mut self.h.conn, self.c, self.s);
        }

        /// クライアントの送れるパケットだけをサーバへ渡す（サーバからは何も送らない。サーバが書いた応答はまだ送って
        /// いない）
        fn deliver_client(&mut self) {
            let mut buf = [0u8; 1500];
            while let Ok((n, _)) = self.client.send(&mut buf) {
                let _ = self.h.conn.recv(
                    &mut buf[..n],
                    quiche::RecvInfo {
                        from: self.c,
                        to: self.s,
                    },
                );
            }
        }

        /// クライアントが `sid` の要求の本文を全部書く（`fin` なら終わりも）。送り込めない間はパケットを渡し合う
        /// （サーバのメインループは回さない。本文は quiche の受信の側に溜まる）
        fn send_client_body(&mut self, sid: u64, body: &[u8], fin: bool) {
            let mut off = 0;
            let mut stuck = 0;
            loop {
                match self.ch3.send_body(&mut self.client, sid, &body[off..], fin) {
                    Ok(n) => {
                        off += n;
                        stuck = 0;
                        if off == body.len() {
                            break;
                        }
                    }
                    Err(h3::Error::Done) => {
                        stuck += 1;
                        assert!(
                            stuck < 100,
                            "the client could not send the body ({off} bytes)"
                        );
                    }
                    Err(e) => panic!("client send_body: {e:?}"),
                }
                self.pump();
            }
            self.pump();
        }

        /// メインループの 1 周（受けたイベントを処理し、ストリームを駆動する）
        fn turn(&mut self) {
            self.h.process_h3_events().unwrap();
            self.h.drive_proxy_streams();
        }

        /// 本文を待たずに中継する要求として `sid` を表に入れる（`classify` の代わり。上流のタスクは無く、試験が
        /// チャネルの両端を持つ）
        fn stream(
            &mut self,
            sid: u64,
        ) -> (
            crate::http3_stream::Receiver<Bytes>,
            crate::http3_stream::RespSender,
        ) {
            self.stream_with_cap(sid, 16)
        }

        /// 要求の本文のチャネルの容量（断片の数）を `cap` にした [`Self::stream`]（小さくすると pump が読みやめ、本文の
        /// 残りが quiche に残る）
        fn stream_with_cap(
            &mut self,
            sid: u64,
            cap: usize,
        ) -> (
            crate::http3_stream::Receiver<Bytes>,
            crate::http3_stream::RespSender,
        ) {
            let (req_tx, req_rx) = crate::http3_stream::channel::<Bytes>(cap);
            let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(16);
            self.h
                .insert_proxy_stream(sid, ProxyStream::new(resp_rx, req_tx, true, 0));
            (req_rx, resp_tx)
        }

        /// `id` の本文をクライアントが読めるだけ読み（クレジットを戻す）、読んだバイト数
        fn read_body(&mut self, id: u64) -> usize {
            let mut buf = vec![0u8; 64 * 1024];
            let mut n = 0;
            loop {
                while let Ok(k) = self.ch3.recv_body(&mut self.client, id, &mut buf) {
                    n += k;
                }
                self.pump();
                // 読んだ分で届いた続きのイベントを流す（本文はまた `recv_body` で読む）
                let mut more = false;
                while let Ok((e_id, _)) = self.ch3.poll(&mut self.client) {
                    more |= e_id == id;
                }
                if !more {
                    return n;
                }
            }
        }

        /// クライアントが受けたもの（見出しの数・本文・終わり・リセットの値）をストリームごとに足す。`skip` の本文は
        /// 読まない（読むと接続の送信の枠が戻る）
        fn client_receive(&mut self, got: &mut HashMap<u64, B650Received>, skip: Option<u64>) {
            self.pump();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match self.ch3.poll(&mut self.client) {
                    Ok((id, h3::Event::Headers { .. })) => got.entry(id).or_default().0 += 1,
                    Ok((id, h3::Event::Data)) if Some(id) == skip => {}
                    Ok((id, h3::Event::Data)) => {
                        while let Ok(n) = self.ch3.recv_body(&mut self.client, id, &mut buf) {
                            got.entry(id).or_default().1.extend_from_slice(&buf[..n]);
                        }
                    }
                    Ok((id, h3::Event::Finished)) => got.entry(id).or_default().2 = true,
                    Ok((id, h3::Event::Reset(e))) => got.entry(id).or_default().3 = Some(e),
                    Ok(_) => {}
                    Err(h3::Error::Done) => break,
                    Err(e) => panic!("client poll: {e:?}"),
                }
                self.pump();
            }
        }
    }

    /// クライアントがストリームごとに受けたもの: (見出しの数, 本文, 終わり, リセットの値)
    type B650Received = (usize, Vec<u8>, bool, Option<u64>);

    /// B-648: クライアントのリセットが DATA フレームの途中（フレームの見出しが告げた長さの前）で届くと、quiche は Reset の
    /// イベントでなく Data と Finished を返す。本文がまだ開いている要求の Finished はリセットを確かめ、本文の送り手を
    /// `finish` せずに捨てる（上流へは途中で切れた本文。B-277・B-616）。溜める経路の要求は溜めた本文で処理しない。
    /// 以前は Finished のまま本文の終わりとして扱い、本文を待たずに中継する要求は送り手を `finish`（上流へ本文の終わり
    /// を送る。本文が 0 バイトなら本文の無い完全な要求）、溜める経路は途中までの本文で要求を処理した
    #[test]
    fn b648_reset_inside_a_data_frame_is_not_a_finished_request() {
        for (streamed, payload) in [
            (true, &b""[..]),
            (true, &b"abcd"[..]),
            (false, &b""[..]),
            (false, &b"abcd"[..]),
        ] {
            let ctx = format!("streamed = {streamed}, {} body bytes", payload.len());
            let mut p = BlockedPair::new(10 << 20);
            // 本文を送る POST（`content-length` 無し）。要求の側は開いたまま
            let sid = p.request_with(b"POST", false);
            let mut hp = HandlerPair::new(p);
            let mut channels = None;
            if streamed {
                channels = Some(hp.stream(sid));
            } else {
                hp.h.buffered_reqs.insert(
                    sid,
                    BufferedReq {
                        headers: Vec::new(),
                        end: false,
                        declared: None,
                        recv_watch: None,
                        send_timeout: None,
                        #[cfg(feature = "wasm")]
                        trailers: Vec::new(),
                        routed: None,
                        prio: H3_PRIORITY_DEFAULT,
                    },
                );
            }
            // DATA フレームの見出し（10 バイトを告げる）と、その一部だけ
            let mut frame = vec![0x00, 0x0a];
            frame.extend_from_slice(payload);
            hp.client.stream_send(sid, &frame, false).unwrap();
            hp.pump();
            hp.turn();
            hp.turn();
            // クライアントが要求を取りやめる（RESET_STREAM だけ。応答は読み続ける）
            hp.client
                .stream_shutdown(sid, quiche::Shutdown::Write, H3_REQUEST_CANCELLED)
                .unwrap();
            hp.pump();
            hp.turn();
            hp.turn();
            if let Some((req_rx, _resp_tx)) = channels {
                let mut got = Vec::new();
                while let crate::http3_stream::TryRecv::Item(b) = req_rx.try_recv() {
                    got.extend_from_slice(&b);
                }
                assert_eq!(got, payload, "{ctx}");
                assert!(
                    req_rx.is_cut_off(),
                    "{ctx}: the request body was finished (the upstream gets a complete request)"
                );
            } else {
                assert!(
                    hp.h.new_buffered.is_empty(),
                    "{ctx}: the cut request was handled as a complete buffered request"
                );
            }
            assert!(
                !hp.h.proxy_streams.contains_key(&sid) && !hp.h.buffered_reqs.contains_key(&sid),
                "{ctx}: the reset request is still tracked"
            );
            // B-650: 応答の側も H3_REQUEST_INCOMPLETE で閉じた
            let mut got = HashMap::new();
            hp.client_receive(&mut got, None);
            assert_eq!(
                got.get(&sid).and_then(|r| r.3),
                Some(H3_REQUEST_INCOMPLETE),
                "{ctx}: {:?}",
                got.get(&sid)
            );
            assert!(
                !hp.client.is_closed(),
                "{ctx}: {:?}",
                hp.client.peer_error()
            );
            hp.h.new_buffered.clear();
        }
    }

    /// B-650: クライアントが要求の側だけをリセットしたら（RESET_STREAM。STOP_SENDING は送らない）、応答の側も
    /// H3_REQUEST_INCOMPLETE でリセットし（RFC 9114 §4.1）、ACK の後に quiche がストリームを片付け、以後そのストリームへは
    /// 何も送らない。応答の見出しが送り直しを待っていても、本文の途中でも同じ。クライアントが STOP_SENDING も送った
    /// ときは quiche が相手の値でリセットしているので重ねない。以前は表から外すだけで、送信側が開いたまま残った
    /// （片付かず、クライアントのストリームの枠が接続の終わりまで戻らない）
    #[test]
    fn b650_request_reset_closes_the_response_side() {
        use crate::http3_stream::RespMsg;
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case {
            ParkedHead,
            MidBody,
            AlsoStopSending,
        }
        for case in [Case::ParkedHead, Case::MidBody, Case::AlsoStopSending] {
            let ctx = format!("{case:?}");
            let mut p = if case == Case::ParkedHead {
                BlockedPair::new(16 * 1024)
            } else {
                BlockedPair::new(10 << 20)
            };
            let a = if case == Case::ParkedHead {
                Some(b617_use_up_credit(&mut p).0)
            } else {
                None
            };
            let sid = p.request_with(b"POST", false);
            let mut hp = HandlerPair::new(p);
            let (_req_rx, resp_tx) = hp.stream(sid);
            let head = RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: true,
            };
            assert!(resp_tx.try_send(head).is_ok());
            if case != Case::ParkedHead {
                let body = RespMsg::Body(Bytes::from_static(b"partial"));
                assert!(resp_tx.try_send(body).is_ok());
            }
            hp.turn();
            let parked = hp.h.proxy_streams[&sid].head_pending.is_some();
            assert_eq!(parked, case == Case::ParkedHead, "{ctx}");
            let mut got = HashMap::new();
            hp.client_receive(&mut got, a);
            let resets_before = hp.h.conn.stats().reset_stream_count_local;
            let client_resets_before = hp.client.stats().reset_stream_count_remote;
            if case == Case::AlsoStopSending {
                hp.client
                    .stream_shutdown(sid, quiche::Shutdown::Read, H3_REQUEST_CANCELLED)
                    .unwrap();
            }
            hp.client
                .stream_shutdown(sid, quiche::Shutdown::Write, H3_REQUEST_CANCELLED)
                .unwrap();
            hp.pump();
            hp.turn();
            assert!(!hp.h.proxy_streams.contains_key(&sid), "{ctx}");
            hp.client_receive(&mut got, None);
            let r = got.get(&sid).cloned().unwrap_or_default();
            // 応答の側のリセット（RESET_STREAM）がクライアントへ 1 つだけ届いた
            assert_eq!(
                hp.client.stats().reset_stream_count_remote,
                client_resets_before + 1,
                "{ctx}: the response side was not reset: {r:?}"
            );
            if case == Case::AlsoStopSending {
                // 読む側を閉じたクライアントには Reset のイベントが出ない。値は quiche が STOP_SENDING の値で
                // 送ったもの（b617_send_errors_end_the_stream_at_every_send_site）で、veil の値を重ねていない
                assert_ne!(r.3, Some(H3_REQUEST_INCOMPLETE), "{ctx}: {r:?}");
                assert_eq!(hp.h.conn.stats().stopped_stream_count_remote, 1, "{ctx}");
            } else {
                assert_eq!(
                    r.3,
                    Some(H3_REQUEST_INCOMPLETE),
                    "{ctx}: the response side was not reset: {r:?}"
                );
            }
            // veil が足したリセットは 1 つ（STOP_SENDING のときは quiche の 1 つだけ）
            assert_eq!(
                hp.h.conn.stats().reset_stream_count_local,
                resets_before + 1,
                "{ctx}"
            );
            // ACK の後、ストリームは片付いている
            hp.pump();
            assert!(
                matches!(
                    hp.h.conn.stream_capacity(sid),
                    Err(quiche::Error::InvalidStreamState(_))
                ),
                "{ctx}: the stream was not collected: {:?}",
                hp.h.conn.stream_capacity(sid)
            );
            // 以後は何も送らない（送り直しを待っていた見出しも、チャネルに残る本文も）
            let heads = r.0;
            let body_len = r.1.len();
            if let Some(a) = a {
                // A を読んでクレジットを戻す（MAX_DATA）
                assert!(hp.read_body(a) > 0, "{ctx}");
            }
            // タスクの側はまだ本文を送ろうとする（受信端はストリームと一緒に捨てた）
            let _ = resp_tx.try_send(RespMsg::Body(Bytes::from_static(b"more")));
            drop(resp_tx);
            hp.turn();
            hp.turn();
            hp.client_receive(&mut got, None);
            let r = &got[&sid];
            assert_eq!(
                (r.0, r.1.len()),
                (heads, body_len),
                "{ctx}: sent after the reset"
            );
            assert!(
                !hp.client.is_closed(),
                "{ctx}: {:?}",
                hp.client.peer_error()
            );
        }
    }

    /// 要求の本文のチャネルに溜まった断片を全部 `got` へ読む。送り手が閉じていれば `true`
    fn b648_drain(req_rx: &crate::http3_stream::Receiver<Bytes>, got: &mut Vec<u8>) -> bool {
        use crate::http3_stream::TryRecv;
        loop {
            match req_rx.try_recv() {
                TryRecv::Item(b) => got.extend_from_slice(&b),
                TryRecv::Empty => return false,
                TryRecv::Closed => return true,
            }
        }
    }

    /// 溜める経路の要求として `sid` を表に入れる（`classify` の代わり）
    fn b648_buffered(hp: &mut HandlerPair, sid: u64) {
        hp.h.buffered_reqs.insert(
            sid,
            BufferedReq {
                headers: Vec::new(),
                end: false,
                declared: None,
                recv_watch: None,
                send_timeout: None,
                #[cfg(feature = "wasm")]
                trailers: Vec::new(),
                routed: None,
                prio: H3_PRIORITY_DEFAULT,
            },
        );
    }

    /// B-648: クライアントが本文の終わり（FIN）まで送った後で要求の側をリセットし、veil がまだ本文を
    /// 読み終えていなかったとき（RFC 9000 §3.2 の Size Known・Data Recvd。上流が遅く pump が読みやめている間、または本文と
    /// FIN とリセットが veil の次の周回の前に揃ったとき）も、本文の終わりとして扱わない。quiche の `RecvBuf::reset` は
    /// 読んでいない本文を捨てて終わりの位置を置き、FIN が既に分かっていると読み手へのリセットの印を積まなかった
    /// （`third_party/quiche/README.veil.md` の 13）。そのため quiche はリセットを Finished として返し、veil は捨てられた本文の
    /// 手前で上流へ本文の終わりを送り（本文を待たずに中継する要求）、溜める経路は本文の無い要求として処理した
    #[test]
    fn b648_reset_after_the_fin_with_an_unread_body_is_not_a_finished_request() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case {
            /// 本文を待たずに中継する要求。pump がチャネルの満杯で読みやめ、本文の残りと FIN が quiche にある
            StreamedBackPressure,
            /// 本文を待たずに中継する要求。本文・FIN・リセットが veil の次の周回の前に揃う
            StreamedOneFlight,
            /// 溜める経路の要求。本文・FIN・リセットが veil の次の周回の前に揃う
            BufferedOneFlight,
        }
        let body = vec![b'x'; 64 * 1024];
        for case in [
            Case::StreamedBackPressure,
            Case::StreamedOneFlight,
            Case::BufferedOneFlight,
        ] {
            let ctx = format!("{case:?}");
            let mut p = BlockedPair::new(10 << 20);
            let sid = p.request_with(b"POST", false);
            let mut hp = HandlerPair::new(p);
            let channels = if case == Case::BufferedOneFlight {
                b648_buffered(&mut hp, sid);
                None
            } else {
                // 断片 1 つで満杯（pump は 16KiB を読んで止まる）
                Some(hp.stream_with_cap(sid, 1))
            };
            hp.send_client_body(sid, &body, true);
            let mut got = Vec::new();
            if case == Case::StreamedBackPressure {
                hp.turn();
                let (req_rx, _) = channels.as_ref().unwrap();
                assert!(!b648_drain(req_rx, &mut got), "{ctx}");
                assert!(
                    !got.is_empty() && got.len() < body.len(),
                    "{ctx}: {} bytes read before the reset",
                    got.len()
                );
            }
            // 本文は FIN まで送り終えた。クライアントが要求を取りやめる（RESET_STREAM。終わりの位置は FIN と同じ）
            hp.client
                .stream_shutdown(sid, quiche::Shutdown::Write, H3_REQUEST_CANCELLED)
                .unwrap();
            hp.pump();
            let mut closed = false;
            for _ in 0..4 {
                hp.turn();
                if let Some((req_rx, _)) = channels.as_ref() {
                    closed |= b648_drain(req_rx, &mut got);
                }
            }
            if let Some((req_rx, _)) = channels.as_ref() {
                assert!(
                    closed && req_rx.is_cut_off(),
                    "{ctx}: the request body was {} after {} of {} bytes (the upstream gets a complete request)",
                    if closed { "finished" } else { "left open" },
                    got.len(),
                    body.len()
                );
            } else {
                assert!(
                    hp.h.new_buffered.is_empty(),
                    "{ctx}: the cut request was handled as a complete buffered request"
                );
            }
            assert!(
                !hp.h.proxy_streams.contains_key(&sid) && !hp.h.buffered_reqs.contains_key(&sid),
                "{ctx}: the reset request is still tracked"
            );
            // B-650: 応答の側も H3_REQUEST_INCOMPLETE で閉じた
            let mut r = HashMap::new();
            hp.client_receive(&mut r, None);
            assert_eq!(
                r.get(&sid).and_then(|r| r.3),
                Some(H3_REQUEST_INCOMPLETE),
                "{ctx}: {:?}",
                r.get(&sid)
            );
            assert!(
                !hp.client.is_closed(),
                "{ctx}: {:?}",
                hp.client.peer_error()
            );
            hp.h.new_buffered.clear();
        }
    }

    /// B-648: 要求の本文の pump は、h3 のイベントの順に頼らずにリセットを切れた本文として扱う。quiche の
    /// 受信の側はリセットされたストリームも「終わった」（`stream_finished`）に見せ、`recv_body` はリセットを読み取りの誤り
    /// として返す。以前の pump はその誤りを読み終わりとして扱い、`stream_finished` を見て送り手を `finish` した（上流へ
    /// 本文の終わり）。メインループが h3 のイベントを先に処理すれば起きないが、`poll` の繰り返しが途中で止まると（同じ束の
    /// 別のストリームの不正な要求で接続を閉じたとき）リセットはイベントにならず、pump が先に見る。切れた要求はリセットの
    /// イベントと同じ形で終える（送り手を `finish` せずに捨て、応答の側を H3_REQUEST_INCOMPLETE で閉じ、表から外す）
    #[test]
    fn b648_request_pump_treats_a_reset_as_a_cut() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case {
            /// Data のイベントで読める印が立ち、pump はまだ読んでいない（`recv_body` がリセットを返す）
            Unread,
            /// pump が届いた本文を読み終えている（`stream_finished` だけが真になる）
            AllRead,
        }
        for case in [Case::Unread, Case::AllRead] {
            let ctx = format!("{case:?}");
            let mut p = BlockedPair::new(10 << 20);
            let sid = p.request_with(b"POST", false);
            let mut hp = HandlerPair::new(p);
            let (req_rx, _resp_tx) = hp.stream(sid);
            hp.send_client_body(sid, b"abcd", false);
            if case == Case::Unread {
                hp.h.process_h3_events().unwrap();
                assert!(hp.h.proxy_streams[&sid].req_readable, "{ctx}");
            } else {
                hp.turn();
                assert!(!hp.h.proxy_streams[&sid].req_readable, "{ctx}");
            }
            hp.client
                .stream_shutdown(sid, quiche::Shutdown::Write, H3_REQUEST_CANCELLED)
                .unwrap();
            hp.pump();
            // h3 のイベントを処理せずに pump だけを回す
            hp.h.drive_proxy_streams();
            let mut got = Vec::new();
            let closed = b648_drain(&req_rx, &mut got);
            assert!(
                closed && req_rx.is_cut_off(),
                "{ctx}: the request body was {} after {} bytes (the upstream gets a complete request)",
                if closed { "finished" } else { "left open" },
                got.len()
            );
            assert!(
                !hp.h.proxy_streams.contains_key(&sid),
                "{ctx}: the cut request is still tracked"
            );
            // 後の周回の h3 のイベントで 2 度目の始末をしない: pump がリセットを読んだので、quiche はこのストリームを
            // もう読める側へ載せない（Reset・Finished のイベントが後から来ない）
            assert!(
                !hp.h.conn.stream_readable(sid),
                "{ctx}: the reset is still readable (a later pass would end the request again)"
            );
            let mut r = HashMap::new();
            hp.client_receive(&mut r, None);
            assert_eq!(
                r.get(&sid).and_then(|r| r.3),
                Some(H3_REQUEST_INCOMPLETE),
                "{ctx}: the response side was not reset: {:?}",
                r.get(&sid)
            );
            // 後の周回で RESET_STREAM を足さない（2 度目の `stream_shutdown` は何もしないので、この数だけでは 2 度目の
            // 始末が無いことの確かめにならない。上の読める印の確かめと合わせて見る）
            let resets = hp.h.conn.stats().reset_stream_count_local;
            hp.turn();
            hp.turn();
            assert_eq!(hp.h.conn.stats().reset_stream_count_local, resets, "{ctx}");
            assert!(
                !hp.client.is_closed(),
                "{ctx}: {:?}",
                hp.client.peer_error()
            );
        }
    }

    /// B-648: 同じ束で、本文の途中の要求 A のリセットと、別のストリーム B の不正な要求（疑似ヘッダが
    /// 無い。veil は接続を閉じる）が届いた。`process_h3_events` は B で接続を閉じて `poll` の繰り返しを止め、A のリセットは
    /// イベントにならない。同じ周回の pump が A を切れた本文として扱う（以前は本文の終わりとして上流へ送った）
    #[test]
    fn b648_reset_and_a_malformed_request_in_one_flight() {
        let mut p = BlockedPair::new(10 << 20);
        let a = p.request_with(b"POST", false);
        let mut hp = HandlerPair::new(p);
        let (req_rx, _resp_tx) = hp.stream_with_cap(a, 1);
        hp.send_client_body(a, &[b'x'; 64 * 1024], false);
        hp.turn();
        // pump は満杯で読みやめた（Data のイベントは出し済みで、本文の残りが quiche にある）。チャネルを空ける
        let mut got = Vec::new();
        assert!(!b648_drain(&req_rx, &mut got));
        assert!(
            !got.is_empty() && got.len() < 64 * 1024,
            "{} bytes read",
            got.len()
        );
        // 1 つの束: A のリセットと、疑似ヘッダの無い B の要求（RFC 9114 §4.1.2 の malformed）
        hp.client
            .stream_shutdown(a, quiche::Shutdown::Write, H3_REQUEST_CANCELLED)
            .unwrap();
        let bad = [h3::Header::new(b"x-bad", b"1")];
        hp.ch3.send_request(&mut hp.client, &bad, true).unwrap();
        hp.deliver_client();
        hp.turn();
        assert!(
            hp.h.conn.local_error().is_some(),
            "the malformed request did not close the connection"
        );
        let closed = b648_drain(&req_rx, &mut got);
        assert!(
            closed && req_rx.is_cut_off(),
            "A's request body was {} after {} bytes (the upstream gets a complete request)",
            if closed { "finished" } else { "left open" },
            got.len()
        );
        assert!(!hp.h.proxy_streams.contains_key(&a), "A is still tracked");
    }

    /// B-650: veil がまだ見出しを処理していない要求（見出しとリセットが veil の次の周回の前に揃った・
    /// 見出しのフレームが途中までしか届いていない）のリセットでも応答の側を閉じる。quiche はストリームを片付け、
    /// クライアントの要求のストリームの枠（MAX_STREAMS）が戻る。以前は veil の表に無い要求の応答の側を閉じず、ストリームが
    /// 片付かず、早く取りやめた要求（ブラウザの中断した fetch）のたびに接続の要求の枠が 1 つずつ減った（サーバの枠 16 を
    /// 超える数の要求を開けなくなった）
    #[test]
    fn b650_reset_of_an_unprocessed_request_returns_the_stream_credit() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case {
            HeadersAndReset,
            PartialHeaders,
        }
        let req = [
            h3::Header::new(b":method", b"POST"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":path", b"/"),
        ];
        for case in [Case::HeadersAndReset, Case::PartialHeaders] {
            let ctx = format!("{case:?}");
            let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
            // サーバの最初の枠（`initial_max_streams_bidi`）は 16。それより多く開いて取りやめる
            for i in 0..24u64 {
                let sid = match case {
                    Case::HeadersAndReset => hp
                        .ch3
                        .send_request(&mut hp.client, &req, false)
                        .unwrap_or_else(|e| {
                            panic!(
                                "{ctx}: request {i}: no stream credit left ({e:?}): the reset streams were not collected"
                            )
                        }),
                    Case::PartialHeaders => {
                        // HEADERS フレームの見出し（32 バイトを告げる）と中身の 1 バイトだけ
                        let sid = 4 * i;
                        let r = hp.client.stream_send(sid, &[0x01, 0x20, 0x00], false);
                        assert_eq!(
                            r,
                            Ok(3),
                            "{ctx}: request {i}: no stream credit left: the reset streams were not collected"
                        );
                        sid
                    }
                };
                // 見出しは quiche に届くが veil はまだ処理しない（見出しのフレームが途中までのときは処理させても要求に
                // ならない）
                hp.pump();
                if case == Case::PartialHeaders {
                    hp.turn();
                }
                hp.client
                    .stream_shutdown(sid, quiche::Shutdown::Write, H3_REQUEST_CANCELLED)
                    .unwrap();
                hp.pump();
                hp.turn();
                hp.pump();
                assert!(
                    matches!(
                        hp.h.conn.stream_capacity(sid),
                        Err(quiche::Error::InvalidStreamState(_))
                    ),
                    "{ctx}: request {i}: the stream was not collected: {:?}",
                    hp.h.conn.stream_capacity(sid)
                );
                assert!(
                    !hp.h.proxy_streams.contains_key(&sid)
                        && !hp.h.buffered_reqs.contains_key(&sid),
                    "{ctx}"
                );
            }
            assert!(hp.client.peer_streams_left_bidi() > 0, "{ctx}");
            assert!(
                !hp.client.is_closed(),
                "{ctx}: {:?}",
                hp.client.peer_error()
            );
        }
    }

    /// B-650: veil の表に無いストリームのリセットで応答の側を閉じるのは、応答をまだ渡していないストリーム
    /// だけ。veil がすぐに応えた要求（見出しと本文と FIN を quiche へ渡した・送り直しを待っている）は、クライアントが
    /// 要求の側をリセットしても応答を最後まで送る（まだ送っていない・ACK を受けていない応答を切らない）
    #[test]
    fn b650_reset_after_an_immediate_answer_keeps_the_response() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case {
            /// 応答の FIN まで quiche へ渡した（まだ送っていない）
            FinWritten,
            /// 接続の枠が無く、応答が送り直しを待っている（`partial_responses`）
            Parked,
        }
        for case in [Case::FinWritten, Case::Parked] {
            let ctx = format!("{case:?}");
            let mut p = if case == Case::Parked {
                BlockedPair::new(16 * 1024)
            } else {
                BlockedPair::new(10 << 20)
            };
            let a = (case == Case::Parked).then(|| b617_use_up_credit(&mut p).0);
            // 見出しは h3 が読んだが veil の表には入れない（すぐに応えて済ませた要求と同じ）
            let sid = p.request_with(b"POST", false);
            let mut hp = HandlerPair::new(p);
            hp.h.send_error_response(sid, 403, b"forbidden").unwrap();
            assert_eq!(
                hp.h.partial_responses.contains_key(&sid),
                case == Case::Parked,
                "{ctx}"
            );
            // 応答を送る前に、クライアントが要求の側をリセットした
            hp.client
                .stream_shutdown(sid, quiche::Shutdown::Write, H3_REQUEST_CANCELLED)
                .unwrap();
            hp.deliver_client();
            hp.turn();
            let mut got = HashMap::new();
            hp.client_receive(&mut got, a);
            if let Some(a) = a {
                // A を読んで接続の枠を戻す（送り直しを待つ応答が送られる）
                assert!(hp.read_body(a) > 0, "{ctx}");
                hp.turn();
                hp.turn();
                hp.client_receive(&mut got, Some(a));
            }
            let r = got.get(&sid).cloned().unwrap_or_default();
            assert_eq!(r.3, None, "{ctx}: the immediate response was reset: {r:?}");
            assert_eq!(
                (r.0, r.1.as_slice(), r.2),
                (1, &b"forbidden"[..], true),
                "{ctx}: {r:?}"
            );
        }
    }

    /// B-649: DATA_BLOCKED を書いた後で quiche がまだ送っていない応答のバイトを取り戻すと（こちらの
    /// `stream_shutdown(Write)`・相手の STOP_SENDING。`tx_data` が下がる）、上限は同じままでも接続の枠が空く。以後
    /// `rearm_data_blocked` は、次に枠で止まって DATA_BLOCKED を書くまで積まない（以前は上限が動いていないことだけを見て、
    /// 枠が空いていても見回りごとに積んだ）
    #[test]
    fn b649_reclaimed_credit_stops_the_data_blocked_keep_alive() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case {
            Shutdown,
            StopSending,
        }
        for case in [Case::Shutdown, Case::StopSending] {
            let ctx = format!("{case:?}");
            let mut p = BlockedPair::new(16 * 1024);
            let sid = p.request();
            // 接続の枠（16KiB）より大きい応答を書く（quiche は輻輳窓の分だけ受け取り、DATA_BLOCKED を積む）
            let w = p
                .server
                .stream_send(sid, &[b'a'; 20 * 1024], false)
                .unwrap();
            assert!(w > 0 && w < 20 * 1024, "{ctx}: {w}");
            // パケットを 1 つだけ送る（DATA_BLOCKED と本文の始まり。残りはまだ送っていない）
            let mut buf = [0u8; 1500];
            let before = p.server.stats().data_blocked_sent_count;
            let (n, _) = p.server.send(&mut buf).unwrap();
            assert_eq!(
                p.server.stats().data_blocked_sent_count,
                before + 1,
                "{ctx}"
            );
            let _ = p
                .client
                .recv(&mut buf[..n], quiche::RecvInfo { from: p.s, to: p.c });
            match case {
                Case::Shutdown => p
                    .server
                    .stream_shutdown(sid, quiche::Shutdown::Write, 0)
                    .unwrap(),
                Case::StopSending => {
                    p.client
                        .stream_shutdown(sid, quiche::Shutdown::Read, 0)
                        .unwrap();
                    while let Ok((n, _)) = p.client.send(&mut buf) {
                        let _ = p
                            .server
                            .recv(&mut buf[..n], quiche::RecvInfo { from: p.c, to: p.s });
                    }
                    assert_eq!(p.server.stats().stopped_stream_count_remote, 1, "{ctx}");
                }
            }
            // 何も飛んでいない状態まで進める
            p.pump();
            assert!(
                !p.server.rearm_data_blocked(),
                "{ctx}: DATA_BLOCKED queued again although the reclaimed bytes left connection credit"
            );
        }
    }

    /// サーバの送れるパケットを全部クライアントへ渡し、クライアントの応え（ACK）をサーバへ返す。サーバが送ったパケットの数。
    /// `drop_data_blocked` が真なら、DATA_BLOCKED を載せた次のパケットを 1 つだけ渡さず（失ったことにする）、偽に戻す
    fn b649_exchange(p: &mut BlockedPair, drop_data_blocked: &mut bool) -> usize {
        b649_flush(&mut p.server, &mut p.client, p.c, p.s, drop_data_blocked)
    }

    /// [`b649_exchange`] の中身（[`HandlerPair`] からも使う）
    fn b649_flush(
        server: &mut H3Conn,
        client: &mut quiche::Connection,
        c: SocketAddr,
        s: SocketAddr,
        drop_data_blocked: &mut bool,
    ) -> usize {
        let mut buf = [0u8; 1500];
        let mut sent = 0;
        loop {
            let before = server.stats().data_blocked_sent_count;
            let Ok((n, _)) = server.send(&mut buf) else {
                break;
            };
            sent += 1;
            if *drop_data_blocked && server.stats().data_blocked_sent_count > before {
                *drop_data_blocked = false;
                continue;
            }
            let _ = client.recv(&mut buf[..n], quiche::RecvInfo { from: s, to: c });
        }
        while let Ok((n, _)) = client.send(&mut buf) {
            let _ = server.recv(&mut buf[..n], quiche::RecvInfo { from: c, to: s });
        }
        sent
    }

    /// B-649: 接続の送信の枠（クライアントの MAX_DATA）を待つ応答（送り直しを待つ見出し・本文、メインループの直接の応答の
    /// 送り直し）は、送り直すたびにパケットを出さない（DATA_BLOCKED は同じ上限で 1 回）。以前は送り直すたびに quiche が
    /// DATA_BLOCKED を積み直し、送ったパケットで接続がダーティに戻り、メインループが眠らずにクライアントの ACK ごとに
    /// パケットを出し続けた。枠が戻れば応答は終わる
    #[test]
    fn b649_parked_response_does_not_send_a_packet_per_retry() {
        use crate::http3_stream::RespMsg;
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case {
            Head,
            Body,
            Partial,
        }
        for case in [Case::Head, Case::Body, Case::Partial] {
            let ctx = format!("{case:?}");
            let mut p = BlockedPair::new(16 * 1024);
            let b = p.request();
            let (req_tx, _req_rx) = crate::http3_stream::channel::<Bytes>(4);
            let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(4);
            let mut ps = ProxyStream::new(resp_rx, req_tx, false, 0);
            let head = || RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: true,
            };
            if case == Case::Body {
                // 見出しは枠のあるうちに送る
                assert!(resp_tx.try_send(head()).is_ok());
                assert!(b617_drive(&mut p, b, &mut ps), "{ctx}");
            }
            let (a, off) = b617_use_up_credit(&mut p);
            let mut pr = PartialResponse {
                head: Some(vec![h3::Header::new(b":status", b"200")]),
                body: b"partial".to_vec(),
                written: 0,
                send_watch: crate::l7::SendStallWatch::new(),
                prio: H3_PRIORITY_DEFAULT,
            };
            match case {
                Case::Head => assert!(resp_tx.try_send(head()).is_ok()),
                Case::Body => {
                    let body = RespMsg::Body(Bytes::from_static(b"body"));
                    assert!(resp_tx.try_send(body).is_ok());
                }
                Case::Partial => {}
            }
            for cycle in 0..8 {
                let progressed = match case {
                    Case::Partial => {
                        Http3Handler::try_flush_partial(&mut p.sh3, &mut p.server, b, &mut pr)
                    }
                    _ => b617_drive(&mut p, b, &mut ps),
                };
                assert!(!progressed, "{ctx}, cycle {cycle}: sent while blocked");
                let sent = b649_exchange(&mut p, &mut false);
                assert_eq!(
                    sent,
                    0,
                    "{ctx}, cycle {cycle}: the parked response made the server send {sent} packet(s) \
                     (DATA_BLOCKED sent {} times)",
                    p.server.stats().data_blocked_sent_count
                );
            }
            // 枠を使い切ったストリーム A の送信と B の送り直しで、この上限の DATA_BLOCKED は 1 回だけ
            assert_eq!(p.server.stats().data_blocked_sent_count, 1, "{ctx}");
            // クライアントが A を読むと枠が戻り（MAX_DATA）、応答が終わる
            let mut got: HashMap<u64, B617Received> = HashMap::new();
            b617_client_receive(&mut p, &mut got);
            assert_eq!(got.get(&a).map(|r| r.2.len()), Some(off), "{ctx}");
            match case {
                Case::Partial => assert!(
                    Http3Handler::try_flush_partial(&mut p.sh3, &mut p.server, b, &mut pr),
                    "{ctx}"
                ),
                _ => {
                    drop(resp_tx);
                    assert!(b617_drive(&mut p, b, &mut ps), "{ctx}");
                    while !ps.resp_fin_sent {
                        assert!(b617_drive(&mut p, b, &mut ps), "{ctx}: stalled");
                    }
                }
            }
            b617_client_receive(&mut p, &mut got);
            let r = &got[&b];
            let want: &[u8] = match case {
                Case::Head => b"",
                Case::Body => b"body",
                Case::Partial => b"partial",
            };
            assert_eq!((r.0.len(), r.2.as_slice(), r.3), (1, want, true), "{ctx}");
            assert!(!p.client.is_closed(), "{ctx}: {:?}", p.client.peer_error());
        }
    }

    /// B-649: DATA_BLOCKED は上限ごとに 1 回。クライアントが上限を上げてそれも使い切れば新しい上限で 1 回送り、失った
    /// DATA_BLOCKED は上限が変わっていなければ quiche の損失の処理が送り直す（送り直しのたびに積み直さない代わり）
    #[test]
    fn b649_data_blocked_once_per_limit_and_again_after_loss() {
        let mut p = BlockedPair::new(16 * 1024);
        let a = p.request();
        assert!(matches!(
            send_h3_head_fin(
                &mut p.sh3,
                &mut p.server,
                a,
                200,
                &[],
                false,
                true,
                H3_PRIORITY_DEFAULT
            ),
            HeadSend::Sent
        ));
        let big = Bytes::from(vec![b'a'; 256 * 1024]);
        let mut off = 0usize;
        let mut got: HashMap<u64, B617Received> = HashMap::new();
        // 枠を使い切るまで送る。`drop` が真なら、DATA_BLOCKED を載せたパケットを 1 つ失う
        let fill = |p: &mut BlockedPair, off: &mut usize, drop: &mut bool| {
            let mut stuck = 0;
            while stuck < 4 {
                match send_h3_body(&mut p.sh3, &mut p.server, a, &big, *off, false) {
                    BodySend::Partial(n) => {
                        *off = n;
                        stuck = 0;
                    }
                    BodySend::Blocked => stuck += 1,
                    BodySend::Done => panic!("the connection credit was not used up"),
                    BodySend::Error => panic!("send_h3_body error"),
                }
                b649_exchange(p, drop);
            }
        };
        let blocked = |p: &BlockedPair| p.server.stats().data_blocked_sent_count;
        fill(&mut p, &mut off, &mut false);
        assert_eq!(blocked(&p), 1, "first limit");
        // 上限を上げてもらい（A を読む）、また使い切る
        b617_client_receive(&mut p, &mut got);
        fill(&mut p, &mut off, &mut false);
        assert_eq!(blocked(&p), 2, "a raised limit that was used up again");
        // もう一度上げてもらい、使い切ったときの DATA_BLOCKED（3 つ目）を失う
        b617_client_receive(&mut p, &mut got);
        let mut drop = true;
        fill(&mut p, &mut off, &mut drop);
        assert!(!drop, "no DATA_BLOCKED was sent for the third limit");
        // 後のパケットが ACK されると（パケットの数の閾値。足りなければ PING を足す）、失ったと判断して同じ上限の DATA_BLOCKED を
        // 1 回だけ送り直す（上限はまだ相手の上限）
        for _ in 0..6 {
            p.server.send_ack_eliciting().unwrap();
            b649_exchange(&mut p, &mut false);
        }
        b649_exchange(&mut p, &mut false);
        assert_eq!(
            blocked(&p),
            4,
            "the lost DATA_BLOCKED was not sent again exactly once"
        );
        // 送り直した後は、また送り直しのたびには出さない
        for cycle in 0..4 {
            assert!(matches!(
                send_h3_body(&mut p.sh3, &mut p.server, a, &big, off, false),
                BodySend::Blocked
            ));
            assert_eq!(b649_exchange(&mut p, &mut false), 0, "cycle {cycle}");
        }
        assert_eq!(blocked(&p), 4);
        assert!(!p.client.is_closed(), "{:?}", p.client.peer_error());
    }

    /// B-649: 接続の枠を待つ応答が残る間、送れない状態の見回り（1 秒ごと）ごとに DATA_BLOCKED を 1 つだけ送る
    /// （RFC 9000 §4.1 の「ACK を求めるパケットが飛んでいない間は時々送る」。見回りの間にメインループが何度送り直しても
    /// 増えない。パケットも見回りごとに 1 つで、ほかはクライアントが ACK に足す PING への ACK だけ）。ACK だけを返して枠を返さないクライアントでも、接続はアイドルの期限（30 秒）で閉じず、送れない状態の
    /// 期限（30 秒）がストリームを打ち切る。打ち切った後は、送れない応答の無い接続へ何も送らない。時刻は quiche の
    /// `set_time_hint` で 1 秒ずつ進め、期限の来た quiche のタイマーはメインループと同じく `on_timeout` する。
    /// 積み直しが無いと（同じ上限で 1 回だけ）、最初の見回りで DATA_BLOCKED が 0 になり、30 秒目に接続ごと閉じる
    #[test]
    fn b649_silent_blocked_client_gets_one_data_blocked_per_sweep() {
        use crate::http3_stream::RespMsg;
        let mut p = BlockedPair::with_idle_timeout(16 * 1024, 30_000);
        let (a, _) = b617_use_up_credit(&mut p);
        let b = p.request();
        let mut hp = HandlerPair::new(p);
        let (_req_rx, resp_tx) = hp.stream(b);
        let head = RespMsg::Head {
            status: 200,
            headers: Vec::new(),
            own_server: true,
        };
        assert!(resp_tx.try_send(head).is_ok());
        hp.turn();
        assert!(hp.h.proxy_streams[&b].head_pending.is_some());
        let flush = |hp: &mut HandlerPair| {
            b649_flush(&mut hp.h.conn, &mut hp.client, hp.c, hp.s, &mut false)
        };
        flush(&mut hp);
        let blocked = |hp: &HandlerPair| hp.h.conn.stats().data_blocked_sent_count;
        assert_eq!(blocked(&hp), 1, "the first DATA_BLOCKED");
        let secs = crate::pool::WRITE_TIMEOUT.as_secs();
        let t0 = Instant::now();
        let mut reset_at = None;
        let mut extra_packets = 0;
        for tick in 1..=secs + 5 {
            let now = t0 + Duration::from_secs(tick);
            hp.h.conn.set_time_hint(Some(now));
            hp.client.set_time_hint(Some(now));
            if hp.h.conn.timeout_instant().is_some_and(|t| t <= now) {
                hp.h.conn.on_timeout();
            }
            if hp.client.timeout_instant().is_some_and(|t| t <= now) {
                hp.client.on_timeout();
            }
            assert!(
                !hp.h.conn.is_closed() && !hp.client.is_closed(),
                "tick {tick}: the connection closed (idle timeout) before the stall deadline"
            );
            let before = blocked(&hp);
            let woke = hp.h.check_stalled_bodies(now);
            let mut packets = 0;
            for _ in 0..3 {
                hp.turn();
                packets += flush(&mut hp);
            }
            let sent = blocked(&hp) - before;
            if hp.h.proxy_streams.contains_key(&b) {
                assert!(woke, "tick {tick}: nothing queued for the blocked response");
                // DATA_BLOCKED のパケット 1 つ。2 つ目があれば、クライアントの PING への ACK（quiche は ACK だけのパケットを
                // 24 個送るごとに PING を足す。RFC 9000 §13.2.4）
                assert_eq!(sent, 1, "tick {tick}: DATA_BLOCKED for one sweep");
                assert!(
                    packets == 1 || packets == 2,
                    "tick {tick}: {packets} packets for one sweep"
                );
                extra_packets += packets - 1;
            } else if reset_at.is_none() {
                // 送れない状態の期限: この見回りで打ち切った（RESET_STREAM。DATA_BLOCKED は積まない）
                assert!(woke && packets > 0, "tick {tick}");
                assert_eq!(sent, 0, "tick {tick}");
                reset_at = Some(tick);
            } else {
                assert!(!woke, "tick {tick}");
                assert_eq!(
                    (sent, packets),
                    (0, 0),
                    "tick {tick}: sent with no blocked response"
                );
            }
        }
        assert!(
            reset_at.is_some_and(|t| t > secs && t <= secs + 2),
            "the stall deadline did not reset the stream: {reset_at:?}"
        );
        assert!(extra_packets <= 2, "{extra_packets} ACKs of client PINGs");
        // 送った DATA_BLOCKED は全部クライアントに届いた（最初の 1 つと、打ち切るまでの見回りごとの 1 つ）
        assert_eq!(hp.client.stats().data_blocked_recv_count, reset_at.unwrap());
        let mut got = HashMap::new();
        hp.client_receive(&mut got, Some(a));
        assert_eq!(
            got.get(&b).and_then(|r| r.3),
            Some(H3_REQUEST_CANCELLED),
            "{:?}",
            got.get(&b)
        );
        assert!(!hp.client.is_closed(), "{:?}", hp.client.peer_error());
    }

    /// B-619: 本文を待たずに中継する要求の記録の材料は、記録が読む 4 つ（`:method`・`:path`・`:authority`・User-Agent）
    /// だけを残す（ほかのヘッダをストリームの終わりまで持たない）
    #[test]
    fn b619_streamed_log_keeps_only_the_recorded_fields() {
        let cookie = vec![b'c'; 4000];
        let headers = vec![
            h3::Header::new(b":method", b"POST"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b":authority", b"example.com"),
            h3::Header::new(b":path", b"/up"),
            h3::Header::new(b"cookie", &cookie),
            h3::Header::new(b"user-agent", b"ua"),
            h3::Header::new(b"authorization", b"secret"),
        ];
        let log = StreamedLog::new(headers);
        let kept: Vec<(&[u8], &[u8])> = log.headers.iter().map(|h| (h.name(), h.value())).collect();
        assert_eq!(
            kept,
            vec![
                (&b":method"[..], &b"POST"[..]),
                (&b":authority"[..], &b"example.com"[..]),
                (&b":path"[..], &b"/up"[..]),
                (&b"user-agent"[..], &b"ua"[..]),
            ]
        );
    }

    // --------------------
    // F-360: 応答の優先度（RFC 9218）
    // --------------------

    impl HandlerPair {
        /// [`Self::stream`] の、要求の優先度を `prio` にしたもの（`classify` が `priority` ヘッダから読んだ値の代わり）
        fn stream_prio(
            &mut self,
            sid: u64,
            prio: u8,
        ) -> (
            crate::http3_stream::Receiver<Bytes>,
            crate::http3_stream::RespSender,
        ) {
            let (req_tx, req_rx) = crate::http3_stream::channel::<Bytes>(16);
            let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(16);
            let mut ps = ProxyStream::new(resp_rx, req_tx, true, 0);
            ps.prio = prio;
            self.h.insert_proxy_stream(sid, ps);
            (req_rx, resp_tx)
        }
    }

    /// サーバの送れるパケットを 1 つずつクライアントへ渡し、要求のストリーム（ID が 4 の倍数）が最初に読めるように
    /// なった順（quiche がストリームをパケットに詰めた順）。クライアントは読まない
    fn f360_first_arrival(
        server: &mut H3Conn,
        client: &mut quiche::Connection,
        c: SocketAddr,
        s: SocketAddr,
    ) -> Vec<u64> {
        let mut order = Vec::new();
        let mut buf = [0u8; 1500];
        while let Ok((n, _)) = server.send(&mut buf) {
            let _ = client.recv(&mut buf[..n], quiche::RecvInfo { from: s, to: c });
            for id in client.readable() {
                if id % 4 == 0 && !order.contains(&id) {
                    order.push(id);
                }
            }
        }
        order
    }

    /// F-360: 見出しを送った後の PRIORITY_UPDATE は veil が quiche のストリームの優先度へ写す（urgency +
    /// [`H3_URGENCY_OFFSET`]）。写し方が quiche の `send_response_with_priority` と同じであることを、quiche がパケットに詰める
    /// 順で確かめる: A は quiche が urgency 2 を写し、B・C は既定で送ってから veil の写し方で 2・1 にする。C が先、同じ
    /// urgency の A・B は ID の順（incremental でない）なら一致している（veil の値が quiche より大きければ A が C より先、
    /// 小さければ B が A より先になる）。vendoring の quiche の値が変わると落ちる
    #[test]
    fn f360_urgency_offset_matches_quiche() {
        let mut p = BlockedPair::new(10 << 20);
        let (a, b, c) = (p.request(), p.request(), p.request());
        let head = [h3::Header::new(b":status", b"200")];
        p.sh3
            .send_response_with_priority(
                &mut p.server,
                a,
                &head,
                &h3::Priority::new(2, false),
                false,
            )
            .unwrap();
        for (sid, u) in [(b, 2u8), (c, 1)] {
            p.sh3
                .send_response(&mut p.server, sid, &head, false)
                .unwrap();
            set_stream_priority(&mut p.server, sid, u);
        }
        for sid in [a, b, c] {
            assert_eq!(
                p.sh3.send_body(&mut p.server, sid, &[b'x'; 1500], true),
                Ok(1500)
            );
        }
        let order = f360_first_arrival(&mut p.server, &mut p.client, p.c, p.s);
        assert_eq!(
            order,
            [c, a, b],
            "H3_URGENCY_OFFSET ({H3_URGENCY_OFFSET}) does not match quiche's mapping of urgency"
        );
    }

    /// F-360: 要求の優先度の信号（RFC 9218）がストリームに届く。見出しの `priority`（§4。複数の行はつないで読み、読めない
    /// 値は既定）と、要求の見出しより前に届いた PRIORITY_UPDATE（§7: 開いたら当て、見出しの値より勝つ）。応答の見出しは
    /// 要求の優先度で送り（`send_response_with_priority`）、枠が足りていれば quiche は urgency の順にパケットへ詰める
    /// （同じ urgency の incremental でないものは ID の順）
    #[test]
    fn f360_priority_signals_reach_the_stream() {
        use crate::http3_stream::RespMsg;
        const I: u8 = H3_PRIORITY_INCREMENTAL;
        let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
        // ストリーム 0 の要求より前に PRIORITY_UPDATE（u=1・incremental）が届く
        hp.ch3
            .send_priority_update_for_request(&mut hp.client, 0, &h3::Priority::new(1, true))
            .unwrap();
        hp.pump();
        hp.turn();
        assert!(
            hp.h.ev_prio.is_empty() && hp.h.prio_early,
            "the PRIORITY_UPDATE for a request not yet seen was not left in quiche"
        );
        let lines: [&[&str]; 5] = [
            // 0: PRIORITY_UPDATE が勝つ
            &["u=6"],
            &["u=5, i"],
            // 8: 2 行
            &["u=2", "i"],
            // 12: 読めない値（末尾のカンマ）は既定
            &["u=1,"],
            // 16: 信号なし
            &[],
        ];
        for prio in lines {
            let mut req = vec![
                h3::Header::new(b":method", b"GET"),
                h3::Header::new(b":scheme", b"https"),
                h3::Header::new(b":authority", b"localhost"),
                h3::Header::new(b":path", b"/"),
            ];
            for v in prio {
                req.push(h3::Header::new(b"priority", v.as_bytes()));
            }
            hp.ch3.send_request(&mut hp.client, &req, true).unwrap();
        }
        hp.pump();
        hp.turn();
        let got: Vec<(u64, u8)> = [0u64, 4, 8, 12, 16]
            .iter()
            .map(|id| (*id, hp.h.proxy_streams[id].prio))
            .collect();
        assert_eq!(
            got,
            [
                (0, 1 | I),
                (4, 5 | I),
                (8, 2 | I),
                (12, H3_PRIORITY_DEFAULT),
                (16, H3_PRIORITY_DEFAULT)
            ]
        );
        assert!(hp.h.ev_prio.is_empty());
        // 信号の無い 2 つ（12・16）は数えない
        assert_eq!(hp.h.prio_levels.count, [0, 1, 1, 0, 0, 1, 0, 0]);
        assert_eq!(hp.h.prio_levels.mask(), 0b10_0110);
        assert_eq!(hp.h.prio_levels.passes(5), 0b10_1111);
        // 溜める経路のタスクの代わりに応答（見出し・本文・終わり）を流す
        let tasks = std::mem::take(&mut hp.h.new_buffered);
        assert_eq!(tasks.len(), 5);
        for (mut task, _, _) in tasks {
            let tx = task.resp_tx.take().unwrap();
            let head = RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            };
            assert!(tx.try_send(head).is_ok());
            assert!(tx
                .try_send(RespMsg::Body(Bytes::from(vec![b'x'; 1500])))
                .is_ok());
        }
        hp.turn();
        let order = f360_first_arrival(&mut hp.h.conn, &mut hp.client, hp.c, hp.s);
        assert_eq!(order, [0, 8, 12, 16, 4], "not sent in urgency order");
        assert!(hp.h.proxy_streams.is_empty());
        assert_eq!(
            (hp.h.prio_levels.count, hp.h.prio_levels.signalled),
            ([0; 8], 0)
        );
    }

    /// F-360: 優先度の信号を送らない要求は以前と同じに送る。要求の urgency は 3 だけで、`drive_proxy_streams` は表を 1 回
    /// 回す（内部の urgency 0 の仕事も残らない）。応答の見出しは `send_response`（quiche は urgency 3 の incremental でない
    /// ストリームにする）で、quiche は ID の順に 1 つずつ送り切る（A の終わりより前に B のバイトが出ない）
    #[test]
    fn f360_requests_without_priority_keep_one_pass() {
        use crate::http3_stream::RespMsg;
        let mut p = BlockedPair::new(10 << 20);
        let (a, b) = (p.request(), p.request());
        let mut hp = HandlerPair::new(p);
        let (_ra, ta) = hp.stream(a);
        let (_rb, tb) = hp.stream(b);
        assert_eq!(
            (hp.h.prio_levels.count, hp.h.prio_levels.bits),
            ([0; 8], 0),
            "requests without a signal are not counted"
        );
        for tx in [ta, tb] {
            let head = RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            };
            assert!(tx.try_send(head).is_ok());
            assert!(tx
                .try_send(RespMsg::Body(Bytes::from(vec![b'x'; 3000])))
                .is_ok());
        }
        assert_eq!(hp.h.prio_levels.passes(2), 0);
        hp.turn();
        assert_eq!(hp.h.prio_levels.bits, 0, "internal urgent work was left");
        // パケットを 1 つずつ渡し、B が最初に読めるようになったときに A の終わりまで届いていたか
        let mut buf = [0u8; 1500];
        let mut tmp = [0u8; 4096];
        let mut a_fin = false;
        let mut b_first = None;
        while let Ok((n, _)) = hp.h.conn.send(&mut buf) {
            let _ = hp.client.recv(
                &mut buf[..n],
                quiche::RecvInfo {
                    from: hp.s,
                    to: hp.c,
                },
            );
            while let Ok((_, fin)) = hp.client.stream_recv(a, &mut tmp) {
                a_fin |= fin;
            }
            if b_first.is_none() && hp.client.readable().any(|id| id == b) {
                b_first = Some(a_fin);
            }
        }
        assert_eq!(
            b_first,
            Some(true),
            "B's bytes went out before A's end (not a non-incremental urgency 3 stream)"
        );
        // 表から外れると数も戻る（送り終えて要求の側も閉じたものは駆動が外し済み）
        for sid in [a, b] {
            hp.h.remove_proxy_stream(sid);
        }
        assert_eq!(
            (hp.h.prio_levels.count, hp.h.prio_levels.signalled),
            ([0; 8], 0)
        );
    }

    /// F-360: 駆動の入口は `PrioLevels::bits` で 1 回だけ分かれる。信号の無い要求だけの接続は 1 回の駆動
    /// （`drive_proxy_streams` の中のループ。F-360 より前と同じ）、信号のある要求が表にある間は urgency ごとに回す
    /// `#[cold]` の `drive_proxy_streams_by_urgency`、それが表から外れるとまた 1 回の駆動
    #[test]
    fn f360_drive_dispatch_follows_the_bits() {
        use crate::http3_stream::RespMsg;
        let mut p = BlockedPair::new(10 << 20);
        let (a, b) = (p.request(), p.request());
        let mut hp = HandlerPair::new(p);
        let (_ra, ta) = hp.stream(a);
        assert!(ta
            .try_send(RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            })
            .is_ok());
        hp.turn();
        assert_eq!(
            (hp.h.prio_levels.bits, hp.h.urgency_drives),
            (0, 0),
            "a connection without a signal left the single pass"
        );
        let (_rb, _tb) = hp.stream_prio(b, 1);
        assert_ne!(hp.h.prio_levels.bits, 0);
        hp.turn();
        let n = hp.h.urgency_drives;
        assert!(n > 0, "a signalled request did not take the urgency drive");
        assert!(hp.h.remove_proxy_stream(b).is_some());
        assert_eq!(hp.h.prio_levels.bits, 0);
        hp.turn();
        assert_eq!(
            hp.h.urgency_drives, n,
            "the connection did not go back to the single pass"
        );
        assert!(hp.h.proxy_streams.contains_key(&a));
    }

    /// F-360: クライアントが `priority` の行 `prio` を付けた GET を送る（パケットはまだ渡さない）。ストリームの ID を返す
    fn f360_send_request(hp: &mut HandlerPair, prio: &[&str]) -> u64 {
        let mut req = vec![
            h3::Header::new(b":method", b"GET"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":path", b"/"),
        ];
        for v in prio {
            req.push(h3::Header::new(b"priority", v.as_bytes()));
        }
        hp.ch3.send_request(&mut hp.client, &req, true).unwrap()
    }

    /// F-360: クライアントの送れるパケットを渡さずに取っておく
    fn f360_hold_client(hp: &mut HandlerPair) -> Vec<Vec<u8>> {
        let mut held = Vec::new();
        let mut buf = [0u8; 1500];
        while let Ok((n, _)) = hp.client.send(&mut buf) {
            held.push(buf[..n].to_vec());
        }
        held
    }

    /// F-360: 取っておいたパケットをサーバへ渡す
    fn f360_feed(hp: &mut HandlerPair, held: Vec<Vec<u8>>) {
        for mut pkt in held {
            let _ = hp.h.conn.recv(
                &mut pkt,
                quiche::RecvInfo {
                    from: hp.c,
                    to: hp.s,
                },
            );
        }
    }

    /// F-360: 見出しより前に届いた PRIORITY_UPDATE（RFC 9218 §7）は、ID の大きい要求の見出しを先に受けた後でも、要求の
    /// 見出しの `priority` より勝つ。パケットの順が入れ替わり、要求 B（ストリーム 4）の見出しが A（0）より先に届いた後に、
    /// A への PRIORITY_UPDATE（`u=0`）、最後に A の見出し（`priority: u=5`）が届く。見出しを受けた最大の ID（`next_req_stream`）
    /// はどの要求を受けたかの記録ではないので、それで見分けると A の値を取り出して捨ててしまう
    #[test]
    fn f360_early_update_wins_after_a_later_request() {
        let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
        let a = f360_send_request(&mut hp, &["u=5"]);
        let a_head = f360_hold_client(&mut hp);
        let b = f360_send_request(&mut hp, &[]);
        hp.deliver_client();
        hp.turn();
        assert!(hp.h.proxy_streams.contains_key(&b) && !hp.h.proxy_streams.contains_key(&a));
        hp.ch3
            .send_priority_update_for_request(&mut hp.client, a, &h3::Priority::new(0, false))
            .unwrap();
        hp.deliver_client();
        hp.turn();
        assert!(hp.h.ev_prio.is_empty());
        f360_feed(&mut hp, a_head);
        hp.turn();
        assert_eq!(
            hp.h.proxy_streams[&a].prio, 0,
            "the header's u=5 beat the PRIORITY_UPDATE that came first"
        );
        assert_eq!(hp.h.prio_levels.count, [1, 0, 0, 0, 0, 0, 0, 0]);
    }

    /// F-360: 同じ束で届いた PRIORITY_UPDATE と要求の見出しでも、PRIORITY_UPDATE が見出しの `priority` より勝つ（ID の大きい
    /// 要求の見出しを先に受けた後。パケットを渡す順は両方）。quiche は同じ `poll` の中で制御ストリームを先に読むので、
    /// イベントの順はどちらも PRIORITY_UPDATE が先。veil は束の見出しを全部分類してから値を当てるので、順に依らない
    #[test]
    fn f360_early_update_in_the_same_batch() {
        for update_first in [true, false] {
            let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
            let a = f360_send_request(&mut hp, &["u=5"]);
            let a_head = f360_hold_client(&mut hp);
            let b = f360_send_request(&mut hp, &[]);
            hp.deliver_client();
            hp.turn();
            assert!(hp.h.proxy_streams.contains_key(&b));
            hp.ch3
                .send_priority_update_for_request(&mut hp.client, a, &h3::Priority::new(0, false))
                .unwrap();
            let update = f360_hold_client(&mut hp);
            if update_first {
                f360_feed(&mut hp, update);
                f360_feed(&mut hp, a_head);
            } else {
                f360_feed(&mut hp, a_head);
                f360_feed(&mut hp, update);
            }
            hp.turn();
            assert_eq!(
                hp.h.proxy_streams[&a].prio, 0,
                "update_first={update_first}: the header's u=5 won"
            );
            assert!(hp.h.ev_prio.is_empty());
        }
    }

    /// F-360: 見出しの届かない要求への PRIORITY_UPDATE が 2 つ届けば後のものが勝つ（RFC 9218 §7。値は quiche がストリーム
    /// ごとに 1 つ持ち、新しい値で上書きする。quiche は 2 つ目ではイベントを出さない）
    #[test]
    fn f360_second_early_update_wins() {
        let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
        for u in [1u8, 6] {
            hp.ch3
                .send_priority_update_for_request(&mut hp.client, 0, &h3::Priority::new(u, false))
                .unwrap();
            hp.deliver_client();
            hp.turn();
        }
        assert!(hp.h.prio_early && hp.h.ev_prio.is_empty());
        let a = f360_send_request(&mut hp, &["u=2"]);
        assert_eq!(a, 0);
        hp.deliver_client();
        hp.turn();
        assert_eq!(hp.h.proxy_streams[&a].prio, 6);
    }

    /// F-360: 見出しを送らずに PRIORITY_UPDATE(X) と RESET_STREAM(X) を繰り返すクライアント（X = 0, 4, 8, …）。veil は周を
    /// またいで ID を持たない: 周ごとに `ev_prio` は空に戻り、容量も増えない（1 周の仕事は、その周に届いた
    /// PRIORITY_UPDATE の数で決まり、それまでに届いた数に依らない）。値は quiche がストリームごとに 1 つ持つ
    #[test]
    fn f360_junk_priority_updates_keep_no_state() {
        let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
        let mut cap = None;
        for x in (0..12u64).map(|n| n * 4) {
            hp.ch3
                .send_priority_update_for_request(&mut hp.client, x, &h3::Priority::new(0, false))
                .unwrap();
            let _ = hp.client.stream_send(x, b"", false);
            hp.client
                .stream_shutdown(x, quiche::Shutdown::Write, 0x10c)
                .unwrap();
            hp.deliver_client();
            hp.turn();
            assert!(
                hp.h.ev_prio.is_empty(),
                "stream {x}: ids kept across batches"
            );
            let c = hp.h.ev_prio.capacity();
            assert!(
                c <= *cap.get_or_insert(c),
                "stream {x}: ev_prio grew to {c}"
            );
            assert!(!hp.client.is_closed(), "{:?}", hp.client.peer_error());
        }
        assert!(hp.h.prio_early);
        assert!(hp.h.proxy_streams.is_empty());
    }

    /// B-695: 見出しを送らずにリセットした要求のストリーム（256 本。PRIORITY_UPDATE 無しと付き）は、quiche の h3 の層に
    /// 項目を残さない。以前は 1 本ごとに項目が 1 つ（受けていれば値も）残り、接続が続く限り増えた（256 本で 260）。
    /// vendoring の quiche が、トランスポートが片付けたストリームの項目を、`poll` が最後に `Done` を返す直前（イベントの
    /// 束ごとに 1 回）に消す（README.veil.md の 15）。
    /// 途中もストリームの数の上限（16）と、上限の 1 つ先の ID（PRIORITY_UPDATE の検査が通す）を超えない
    #[test]
    fn b695_resets_before_headers_leave_no_h3_state() {
        const N: u64 = 256;
        fn entries(hp: &HandlerPair) -> usize {
            hp.h.h3_conn.as_ref().unwrap().stream_entries()
        }
        for with_pu in [false, true] {
            let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
            for _ in 0..4 {
                hp.pump();
                hp.turn();
            }
            let base = entries(&hp);
            let mut peak = base;
            for i in 0..N {
                let id = i * 4;
                let mut waits = 0;
                while hp.client.peer_streams_left_bidi() == 0 {
                    hp.pump();
                    hp.turn();
                    hp.pump();
                    waits += 1;
                    assert!(
                        waits < 50,
                        "PRIORITY_UPDATE {with_pu}: no credit for stream {id}"
                    );
                }
                if with_pu {
                    hp.ch3
                        .send_priority_update_for_request(
                            &mut hp.client,
                            id,
                            &h3::Priority::new(0, false),
                        )
                        .unwrap();
                }
                hp.client.stream_send(id, b"", false).unwrap();
                hp.client
                    .stream_shutdown(id, quiche::Shutdown::Write, 0x10c)
                    .unwrap();
                hp.deliver_client();
                hp.turn();
                peak = peak.max(entries(&hp));
                hp.pump();
            }
            for _ in 0..8 {
                hp.pump();
                hp.turn();
                hp.pump();
            }
            let end = entries(&hp);
            assert!(
                end == base && peak <= base + 17,
                "PRIORITY_UPDATE {with_pu}: quiche h3 entries {end} after {N} resets \
                 (base {base}, peak {peak})"
            );
            assert!(!hp.client.is_closed(), "{:?}", hp.client.peer_error());
            assert!(hp.h.proxy_streams.is_empty() && hp.h.ev_prio.is_empty());
        }
    }

    /// B-700: 応答の FIN がクライアントに ACK された後で veil が要求の本文を読むのをやめた（STOP_SENDING）ストリームを、
    /// クライアントのリセットが届いても quiche が片付けず、ストリームのクレジットが戻らなかった。`initial_max_streams_bidi`
    /// （16）件で接続は新しい要求を開けなくなった（17 件目が StreamLimit）。読むのをやめるのは、応答を済ませて追跡して
    /// いない要求に本文が届いたとき（B-368 の枝。試験は veil の h3 の接続で即時に応答し、表に何も入れない）と、本文を
    /// 待たずに中継した要求で上流が応答を終えた後に本文を要らなくなったとき（`abandon_request_body`。上流のタスクが
    /// 要求の本文のチャネルを閉じる）
    #[test]
    fn b700_stopping_an_answered_request_keeps_the_connection_usable() {
        use crate::http3_stream::RespMsg;
        const N: usize = 48;
        fn entries(hp: &HandlerPair) -> usize {
            hp.h.h3_conn.as_ref().unwrap().stream_entries()
        }
        for streamed in [false, true] {
            let ctx = if streamed {
                "abandon_request_body"
            } else {
                "B-368"
            };
            let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
            for _ in 0..4 {
                hp.pump();
                hp.turn();
            }
            let base = entries(&hp);
            let stopped = hp.h.conn.stats().stopped_stream_count_local;
            let req = [
                h3::Header::new(b":method", b"POST"),
                h3::Header::new(b":scheme", b"https"),
                h3::Header::new(b":authority", b"localhost"),
                h3::Header::new(b":path", b"/"),
            ];
            for i in 0..N {
                let sid = match hp.ch3.send_request(&mut hp.client, &req, false) {
                    Ok(sid) => sid,
                    Err(e) => panic!(
                        "{ctx}: request {i} refused: {e:?} (stream credit {}, quiche h3 entries {})",
                        hp.client.peer_streams_left_bidi(),
                        entries(&hp)
                    ),
                };
                hp.pump();
                // 見出しはサーバの h3 から直に取り出す（veil の分類の代わり）
                let sh3 = hp.h.h3_conn.as_mut().unwrap();
                loop {
                    match sh3.poll(&mut hp.h.conn) {
                        Ok((id, h3::Event::Headers { .. })) if id == sid => break,
                        Ok(_) => continue,
                        Err(e) => panic!("{ctx}: server poll: {e:?}"),
                    }
                }
                let channel = if streamed {
                    let (req_rx, resp_tx) = hp.stream(sid);
                    let head = RespMsg::Head {
                        status: 200,
                        headers: Vec::new(),
                        own_server: true,
                    };
                    assert!(resp_tx.try_send(head).is_ok());
                    // 上流の応答の終わり（要求の本文のチャネルは開いたまま）
                    drop(resp_tx);
                    for _ in 0..4 {
                        hp.turn();
                    }
                    assert!(hp.h.proxy_streams.contains_key(&sid), "{ctx} {i}");
                    Some(req_rx)
                } else {
                    let status = [h3::Header::new(b":status", b"403")];
                    hp.h.h3_conn
                        .as_mut()
                        .unwrap()
                        .send_response(&mut hp.h.conn, sid, &status, true)
                        .unwrap();
                    None
                };
                assert!(hp.h.conn.stream_fin_written(sid), "{ctx} {i}");
                // クライアントが応答を読み、ACK する
                let mut got: HashMap<u64, B650Received> = HashMap::new();
                hp.client_receive(&mut got, None);
                assert!(
                    got.get(&sid).is_some_and(|r| r.2),
                    "{ctx} {i}: no response FIN"
                );
                if let Some(req_rx) = channel {
                    // 上流のタスクが要求の本文を要らなくなる
                    drop(req_rx);
                    hp.turn();
                    assert!(!hp.h.proxy_streams.contains_key(&sid), "{ctx} {i}");
                } else {
                    // 応答の後で本文が届く
                    hp.send_client_body(sid, b"late body", false);
                    hp.turn();
                }
                assert_eq!(
                    hp.h.conn.stats().stopped_stream_count_local,
                    stopped + i as u64 + 1,
                    "{ctx} {i}: veil did not stop reading"
                );
                // STOP_SENDING を受けたクライアントがリセットする
                hp.pump();
                hp.turn();
                hp.pump();
            }
            hp.turn();
            hp.pump();
            assert_eq!(
                (hp.client.peer_streams_left_bidi(), entries(&hp)),
                (16, base),
                "{ctx}: stream credit and quiche h3 entries after {N} requests"
            );
            assert!(!hp.client.is_closed(), "{:?}", hp.client.peer_error());
        }
    }

    /// B-708: veil が応答の FIN を書いた後、クライアントに届く前にクライアントが要求をやめた（STOP_SENDING。ブラウザの
    /// 取り消し）ストリームを quiche が片付けず、ストリームのクレジットが戻らなかった。quiche は STOP_SENDING を受けた
    /// ストリームを書ける側の表に入れ（応答を書き続けるアプリケーションに `StreamStopped` を知らせるため）、表に入った
    /// ストリームを ACK では片付けない。FIN を書き終えた veil はそのストリームをもう見ないので、`initial_max_streams_bidi`
    /// （16）件で接続は新しい要求を開けなくなった（17 件目が StreamLimit）。応答は veil の h3 の接続で即時に送るもの
    /// （B-368 の枝と同じ）と、本文を待たずに中継する要求の応答の経路（`drive_proxy_streams`）で書くもの。GET の要求は
    /// FIN まで届いている
    #[test]
    fn b708_requests_stopped_before_the_response_keep_the_connection_usable() {
        use crate::http3_stream::RespMsg;
        const N: usize = 48;
        fn entries(hp: &HandlerPair) -> usize {
            hp.h.h3_conn.as_ref().unwrap().stream_entries()
        }
        for streamed in [false, true] {
            let ctx = if streamed {
                "drive_proxy_streams"
            } else {
                "send_response"
            };
            let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
            for _ in 0..4 {
                hp.pump();
                hp.turn();
            }
            let base = entries(&hp);
            let stopped = hp.h.conn.stats().stopped_stream_count_remote;
            let req = [
                h3::Header::new(b":method", b"GET"),
                h3::Header::new(b":scheme", b"https"),
                h3::Header::new(b":authority", b"localhost"),
                h3::Header::new(b":path", b"/"),
            ];
            for i in 0..N {
                let sid = match hp.ch3.send_request(&mut hp.client, &req, true) {
                    Ok(sid) => sid,
                    Err(e) => panic!(
                        "{ctx}: request {i} refused: {e:?} (stream credit {}, quiche h3 entries {})",
                        hp.client.peer_streams_left_bidi(),
                        entries(&hp)
                    ),
                };
                hp.pump();
                // 見出しはサーバの h3 から直に取り出す（veil の分類の代わり）
                let sh3 = hp.h.h3_conn.as_mut().unwrap();
                loop {
                    match sh3.poll(&mut hp.h.conn) {
                        Ok((id, h3::Event::Headers { .. })) if id == sid => break,
                        Ok(_) => continue,
                        Err(e) => panic!("{ctx}: server poll: {e:?}"),
                    }
                }
                let channels = if streamed {
                    let (req_rx, resp_tx) = hp.stream(sid);
                    let head = RespMsg::Head {
                        status: 200,
                        headers: Vec::new(),
                        own_server: true,
                    };
                    assert!(resp_tx.try_send(head).is_ok());
                    // 上流の応答の終わり
                    drop(resp_tx);
                    for _ in 0..4 {
                        hp.turn();
                    }
                    Some(req_rx)
                } else {
                    let status = [h3::Header::new(b":status", b"403")];
                    hp.h.h3_conn
                        .as_mut()
                        .unwrap()
                        .send_response(&mut hp.h.conn, sid, &status, true)
                        .unwrap();
                    hp.turn();
                    None
                };
                assert!(hp.h.conn.stream_fin_written(sid), "{ctx} {i}");
                // 応答はまだサーバの quiche の中にある。クライアントが取り消す（STOP_SENDING だけを渡す）
                hp.client
                    .stream_shutdown(sid, quiche::Shutdown::Read, 0x10c)
                    .unwrap();
                hp.deliver_client();
                // `stream_capacity` などで確かめない（StreamStopped を返すときにストリームを片付けてしまう）
                assert_eq!(
                    hp.h.conn.stats().stopped_stream_count_remote,
                    stopped + i as u64 + 1,
                    "{ctx} {i}: the STOP_SENDING did not arrive"
                );
                // サーバが RESET_STREAM を送り、クライアントが ACK する
                for _ in 0..2 {
                    hp.turn();
                    hp.pump();
                }
                drop(channels);
                if streamed {
                    hp.turn();
                    assert!(!hp.h.proxy_streams.contains_key(&sid), "{ctx} {i}");
                }
            }
            hp.turn();
            hp.pump();
            assert_eq!(
                (hp.client.peer_streams_left_bidi(), entries(&hp)),
                (16, base),
                "{ctx}: stream credit and quiche h3 entries after {N} requests"
            );
            assert!(!hp.client.is_closed(), "{:?}", hp.client.peer_error());
        }
    }

    /// B-901: クライアントが STOP_SENDING だけで取り消した要求は、要求の本文が開いたままでも、応答のチャネルが満杯でも、その周に
    /// 表から外れ、応答の受け手が落ち（上流の往復が打ち切られる）、要求の側にも STOP_SENDING を返す。以前は veil が次に
    /// 応答を書くまで誰も気づかず、本文を開けたままの要求は期限も無く残った
    #[test]
    fn b901_stop_sending_cancels_the_whole_request() {
        use crate::http3_stream::RespMsg;
        for (fin, full) in [(true, false), (false, false), (false, true)] {
            let ctx = format!("fin {fin}, response channel full {full}");
            let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
            for _ in 0..4 {
                hp.pump();
                hp.turn();
            }
            let req = [
                h3::Header::new(b":method", if fin { &b"GET"[..] } else { b"PUT" }),
                h3::Header::new(b":scheme", b"https"),
                h3::Header::new(b":authority", b"localhost"),
                h3::Header::new(b":path", b"/"),
            ];
            let mut send = || {
                let sid = hp.ch3.send_request(&mut hp.client, &req, fin).unwrap();
                hp.pump();
                let sh3 = hp.h.h3_conn.as_mut().unwrap();
                loop {
                    match sh3.poll(&mut hp.h.conn) {
                        Ok((id, h3::Event::Headers { .. })) if id == sid => break,
                        Ok(_) => continue,
                        Err(e) => panic!("server poll: {e:?}"),
                    }
                }
                sid
            };
            let (stopped, other) = (send(), send());
            let (_req_a, resp_a) = hp.stream(stopped);
            let (_req_b, resp_b) = hp.stream(other);
            hp.turn();
            if full {
                while resp_a
                    .try_send(RespMsg::Body(Bytes::from_static(b"x")))
                    .is_ok()
                {}
            }
            assert!(!resp_a.is_closed() && !resp_b.is_closed(), "{ctx}");
            hp.client
                .stream_shutdown(stopped, quiche::Shutdown::Read, 0x10c)
                .unwrap();
            hp.deliver_client();
            hp.turn();
            assert!(resp_a.is_closed(), "{ctx}");
            assert!(!hp.h.proxy_streams.contains_key(&stopped), "{ctx}");
            if !fin {
                // 要求の側も止めてもらう
                hp.pump();
                assert_eq!(
                    hp.client.stream_capacity(stopped),
                    Err(quiche::Error::StreamStopped(H3_REQUEST_CANCELLED)),
                    "{ctx}"
                );
            }
            // 取り消していないストリームは残る
            assert!(!resp_b.is_closed(), "{ctx}");
            assert!(hp.h.proxy_streams.contains_key(&other), "{ctx}");
        }
    }

    /// B-901: 見出しより先に STOP_SENDING が届いた要求は始めず、本文を受けている途中の溜める要求は STOP_SENDING で捨てる
    #[test]
    fn b901_stop_sending_before_the_request_is_complete() {
        // 見出しより先
        let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
        for _ in 0..4 {
            hp.pump();
            hp.turn();
        }
        // 前の要求の STOP_SENDING を 1 つ受けた接続にする
        hp.h.stopped_seen = 1;
        let req = [
            h3::Header::new(b":method", b"PUT"),
            h3::Header::new(b":scheme", b"https"),
            h3::Header::new(b":authority", b"localhost"),
            h3::Header::new(b":path", b"/"),
        ];
        let sid = hp.ch3.send_request(&mut hp.client, &req, false).unwrap();
        hp.client
            .stream_shutdown(sid, quiche::Shutdown::Read, 0x10c)
            .unwrap();
        hp.deliver_client();
        hp.turn();
        assert_eq!(hp.h.conn.stopped_stream_count_remote(), 1);
        assert!(hp.h.has_no_requests());
        assert!(!hp.h.conn.stream_fin_written(sid), "a response was sent");

        // 溜める要求の本文の途中
        let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
        for _ in 0..4 {
            hp.pump();
            hp.turn();
        }
        let sid = hp.ch3.send_request(&mut hp.client, &req, false).unwrap();
        hp.pump();
        let sh3 = hp.h.h3_conn.as_mut().unwrap();
        while sh3.poll(&mut hp.h.conn).is_ok() {}
        hp.h.buffered_reqs.insert(
            sid,
            BufferedReq {
                headers: Vec::new(),
                end: false,
                declared: None,
                recv_watch: None,
                send_timeout: None,
                #[cfg(feature = "wasm")]
                trailers: Vec::new(),
                routed: None,
                prio: H3_PRIORITY_DEFAULT,
            },
        );
        hp.client
            .stream_shutdown(sid, quiche::Shutdown::Read, 0x10c)
            .unwrap();
        hp.deliver_client();
        hp.turn();
        assert!(hp.h.has_no_requests());
    }

    /// B-901: 応答をもう送らない（送信の誤りで終えた）のに本文が開いたままのストリームで応答のチャネルが満杯になったら、見回りが
    /// 往復を打ち切る（誰も読まないので、期限の無い待ちになる）。見張りの期限を使わない HTTP/2 の上流の往復と同じく、
    /// `begin` を呼ばずに確かめる
    #[test]
    fn b901_sweep_ends_an_exchange_whose_response_nobody_reads() {
        use crate::http3_stream::{RespMsg, WaitEnd};
        use std::future::Future as _;
        for (fin_sent, ends) in [(true, true), (false, false)] {
            let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
            let (_req, resp_tx) = hp.stream(0);
            let ps = hp.h.proxy_streams.get_mut(&0).unwrap();
            ps.upstream = true;
            ps.resp_fin_sent = fin_sent;
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let run = std::pin::pin!(std::future::pending::<()>());
            let mut guard = std::pin::pin!(resp_tx.side().guard(run));
            // 満杯でなければ打ち切らない
            assert!(guard.as_mut().poll(&mut cx).is_pending());
            hp.h.check_stalled_bodies(Instant::now());
            assert!(guard.as_mut().poll(&mut cx).is_pending(), "{fin_sent}");
            while resp_tx
                .try_send(RespMsg::Body(Bytes::from_static(b"x")))
                .is_ok()
            {}
            hp.h.check_stalled_bodies(Instant::now());
            let end = guard.as_mut().poll(&mut cx);
            let expected = if ends {
                std::task::Poll::Ready(Err(WaitEnd::ClientGone))
            } else {
                std::task::Poll::Pending
            };
            assert_eq!(end, expected, "{fin_sent}");
        }
    }

    /// B-901: 見回りは、上流が進まない要求の往復に打ち切りの印を立て、上流を待つ要求が表にある間は続く
    #[test]
    fn b901_sweep_ends_a_stalled_upstream_wait() {
        let mut hp = HandlerPair::new(BlockedPair::new(10 << 20));
        let (_req, resp_tx) = hp.stream(0);
        hp.h.proxy_streams.get_mut(&0).unwrap().upstream = true;
        let run = std::pin::pin!(async {
            // 往復の代わり: 始めて、期限の後の見回りを受ける
            resp_tx.side().begin();
            let now = Instant::now();
            hp.h.check_stalled_bodies(now + UPSTREAM_STALL_LIMIT / 2);
            assert!(hp.h.body_check_at.is_some(), "the sweep stopped");
            hp.h.check_stalled_bodies(now + UPSTREAM_STALL_LIMIT + Duration::from_secs(1));
            std::future::pending::<()>().await;
        });
        let mut guard = std::pin::pin!(resp_tx.side().guard(run));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        use std::future::Future as _;
        // 往復を進めた後に印を見るので、同じ poll で打ち切られる
        assert_eq!(
            guard.as_mut().poll(&mut cx),
            std::task::Poll::Ready(Err(crate::http3_stream::WaitEnd::Stalled))
        );
    }

    /// F-360 の試験の舞台（[`f360_fill_then_park`]）: クライアントの MAX_DATA（16 KiB）を使い切った大きな応答 A と、
    /// その後ろで見出しが送り直しを待つ B
    struct F360Parked {
        hp: HandlerPair,
        a: u64,
        b: u64,
        /// 要求の本文の受け手（A・B）と A の応答の送り手（落とすと A の応答が終わる）
        _keep: (
            crate::http3_stream::Receiver<Bytes>,
            crate::http3_stream::Receiver<Bytes>,
            crate::http3_stream::RespSender,
        ),
    }

    /// 大きな応答 A（既定の優先度）が接続の送信の枠（クライアントの MAX_DATA 16 KiB）を使い切り、その後ろで B（要求の
    /// 優先度 `b_prio`）の応答（見出し・本文 `small`・終わり）の見出しが送り直しを待つ。A は長い本文（B-938。[`LONG_BODY`] を
    /// 超えるもの）にしない。表の順は A が先（以前の駆動の順では
    /// A が空いた枠を先に使う。試験の前提として確かめる）
    fn f360_fill_then_park(b_prio: u8) -> F360Parked {
        use crate::http3_stream::RespMsg;
        let mut p = BlockedPair::new(16 * 1024);
        let (a, b) = (p.request(), p.request());
        let mut hp = HandlerPair::new(p);
        let (ra, ta) = hp.stream(a);
        let head = || RespMsg::Head {
            status: 200,
            headers: Vec::new(),
            own_server: false,
        };
        assert!(ta.try_send(head()).is_ok());
        assert!(ta
            .try_send(RespMsg::Body(Bytes::from(vec![b'a'; 60 * 1024])))
            .is_ok());
        // A が枠を使い切るまで回す（クライアントは A を読まないので枠は戻らない）
        for _ in 0..16 {
            hp.turn();
            hp.pump();
        }
        let (rb, tb) = hp.stream_prio(b, b_prio);
        assert!(tb.try_send(head()).is_ok());
        assert!(tb
            .try_send(RespMsg::Body(Bytes::from_static(b"small")))
            .is_ok());
        drop(tb);
        hp.turn();
        hp.pump();
        assert!(
            hp.h.proxy_streams[&b].head_pending.is_some(),
            "precondition: A left credit for B's head"
        );
        let order: Vec<u64> = hp.h.proxy_streams.keys().copied().collect();
        assert_eq!(
            order,
            [a, b],
            "precondition: the table order drives A first"
        );
        F360Parked {
            hp,
            a,
            b,
            _keep: (ra, rb, ta),
        }
    }

    /// クライアントが A を読んで枠を返し、メインループが 1 周した後にクライアントが受けた B（見出しの数・本文・終わり）
    fn f360_b_after_credit(t: &mut F360Parked) -> Option<(usize, Vec<u8>, bool)> {
        assert!(t.hp.read_body(t.a) > 0);
        t.hp.turn();
        let mut got = HashMap::new();
        t.hp.client_receive(&mut got, Some(t.a));
        assert!(!t.hp.client.is_closed(), "{:?}", t.hp.client.peer_error());
        got.remove(&t.b).map(|r| (r.0, r.1, r.2))
    }

    /// F-360: 接続の送信の枠を大きな応答 A が使い切っている間に、urgency 0（RFC 9218 §4.1）の要求 B の応答が送り直しを
    /// 待つと、空いた次の枠は B が先に使う（見出し・本文・終わりが届く）。以前は表の順に駆動し、A が枠を使い切って、B は A の
    /// 残りを全部送るまで待った
    #[test]
    fn f360_urgent_stream_gets_the_next_credit() {
        let mut t = f360_fill_then_park(0);
        assert_eq!(
            f360_b_after_credit(&mut t),
            Some((1, b"small".to_vec(), true)),
            "B did not get the credit first"
        );
    }

    /// F-360: 優先度の信号の無い要求でも、送り直しを待つ見出しは内部の urgency 0 で、空いた次の枠を先に使う（本文は
    /// 同じ urgency の A と表の順に枠を取り合う）。以前は A が枠を使い切り、B の見出しも A の残りを全部送るまで待った
    #[test]
    fn f360_parked_head_goes_first_without_priority() {
        let mut t = f360_fill_then_park(H3_PRIORITY_DEFAULT);
        assert!(
            t.hp.h.prio_levels.urgent(),
            "B's parked head is not internal urgent work"
        );
        let got = f360_b_after_credit(&mut t);
        assert_eq!(
            got.as_ref().map(|r| r.0),
            Some(1),
            "B's head did not get the credit first: {got:?}"
        );
    }

    /// F-360（R6-1）: 信号の無い接続の表を 1 回回す駆動で B の見出しが送り直しを待つと、載せた所
    /// （`drive_response_flush`）が [`PRIO_URGENT_WORK`] を立てる（表を 1 回回す駆動はストリームを見直さない）。次の駆動は
    /// urgency ごとに回す関数で、空いた枠で B の見出しを先に送る
    #[test]
    fn f360_parked_head_flags_the_next_drive() {
        let mut t = f360_fill_then_park(H3_PRIORITY_DEFAULT);
        assert_eq!(
            t.hp.h.urgency_drives, 0,
            "precondition: the connection without a signal drove in the single pass only"
        );
        assert_eq!(
            t.hp.h.prio_levels.bits, PRIO_URGENT_WORK,
            "parking B's head in the single pass did not set the flag"
        );
        let got = f360_b_after_credit(&mut t);
        assert_eq!(
            t.hp.h.urgency_drives, 1,
            "the drive after the park did not take the urgency method"
        );
        assert_eq!(
            got.as_ref().map(|r| r.0),
            Some(1),
            "B's head did not go first: {got:?}"
        );
    }

    /// F-360（R6-1）: urgency ごとに回す駆動が B の見出しを送ると、内部の urgency 0 の仕事が無くなり、その駆動の終わりに
    /// [`PRIO_URGENT_WORK`] が下りる。その次の駆動はまた表を 1 回回す（F-360 より前と同じループ）
    #[test]
    fn f360_urgent_flag_clears_and_the_single_pass_returns() {
        let mut t = f360_fill_then_park(H3_PRIORITY_DEFAULT);
        let _ = f360_b_after_credit(&mut t);
        let b = t.b;
        assert!(
            t.hp.h
                .proxy_streams
                .get(&b)
                .is_none_or(|ps| ps.head_pending.is_none() && !ps.canned),
            "precondition: B's head was sent"
        );
        assert_eq!(
            t.hp.h.prio_levels.bits, 0,
            "the urgency method did not clear the flag"
        );
        let n = t.hp.h.urgency_drives;
        // クライアントが A を読み続け、接続が A・B の残りを送る（内部の urgency 0 の仕事は作らない）
        for _ in 0..4 {
            let _ = t.hp.read_body(t.a);
            t.hp.turn();
            t.hp.pump();
        }
        assert_eq!(
            t.hp.h.urgency_drives, n,
            "the connection did not go back to the single pass"
        );
        assert_eq!(t.hp.h.prio_levels.bits, 0);
    }

    /// F-360: quiche のクライアントが送った PRIORITY_UPDATE（RFC 9218 §7）を当てる。送り直しを待つ B を urgency 0 にすると、
    /// 空いた次の枠は B が先に使う。見出しを送った A は quiche のストリームの優先度も変える（urgency 7・incremental）。
    /// 駆動の順の数（`PrioLevels`）も一緒に動く
    #[test]
    fn f360_priority_update_from_a_quiche_client() {
        let mut t = f360_fill_then_park(H3_PRIORITY_DEFAULT);
        let (a, b) = (t.a, t.b);
        for (sid, u, inc) in [(b, 0u8, false), (a, 7, true)] {
            t.hp.ch3
                .send_priority_update_for_request(&mut t.hp.client, sid, &h3::Priority::new(u, inc))
                .unwrap();
        }
        t.hp.pump();
        t.hp.turn();
        assert_eq!(t.hp.h.proxy_streams[&b].prio, 0);
        assert_eq!(t.hp.h.proxy_streams[&a].prio, 7 | H3_PRIORITY_INCREMENTAL);
        assert_eq!(t.hp.h.prio_levels.count, [1, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(t.hp.h.prio_levels.mask(), 1 | (1 << 7));
        assert_eq!(t.hp.h.prio_levels.signalled, 2);
        assert!(t.hp.h.ev_prio.is_empty());
        assert_eq!(
            f360_b_after_credit(&mut t),
            Some((1, b"small".to_vec(), true)),
            "B did not get the credit first after its PRIORITY_UPDATE"
        );
    }

    // --------------------
    // F-408: 大きい静的ファイルを塊で読んで送る
    // --------------------

    /// `file` の `start` から `len` バイトを本文にする応答を、要求のタスクの代わりに `sid` へ流す
    #[cfg(unix)]
    fn f408_respond(
        hp: &mut HandlerPair,
        sid: u64,
        file: &Arc<std::fs::File>,
        start: u64,
        len: u64,
    ) {
        use crate::http3_stream::RespMsg;
        let (resp_tx, resp_rx) = crate::http3_stream::resp_channel(4);
        let head = RespMsg::Head {
            status: 200,
            headers: Vec::new(),
            own_server: false,
        };
        assert!(resp_tx.try_send(head).is_ok());
        let file = Arc::clone(file);
        assert!(resp_tx.try_send(RespMsg::File { file, start, len }).is_ok());
        let mut ps = ProxyStream::new_buffered(resp_rx);
        ps.upstream = false;
        hp.h.insert_proxy_stream(sid, ps);
    }

    /// `sid` のファイルの読みを offload へ出していれば（ページキャッシュに無い塊。Linux 以外では全部）、終わるまで待つ
    #[cfg(unix)]
    async fn f408_settle(hp: &HandlerPair, sid: u64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while hp
            .h
            .proxy_streams
            .get(&sid)
            .is_some_and(|ps| ps.body_pending.waits_for_disk())
        {
            assert!(
                Instant::now() < deadline,
                "the read did not finish ({} jobs still queued)",
                crate::runtime::offload::own_pools::queued_file_jobs()
            );
            f408_wait().await;
        }
    }

    /// offload の読みを待つ試験の 1 回分の待ち。譲る（`yield_now`）だけで回ると、並んで走る試験の数だけ CPU を使い切り、
    /// 読むスレッドと CPU を取り合う（B-949）ので、眠る
    #[cfg(unix)]
    async fn f408_wait() {
        crate::runtime::sleep(Duration::from_millis(1)).await;
    }

    /// (このワーカーが offload へ出している読み, 空きを待つタスク)
    #[cfg(unix)]
    fn f408_slots() -> (usize, usize) {
        crate::file_reads::READ_SLOTS.with(|s| {
            let s = s.borrow();
            (s.out, s.waiting.len())
        })
    }

    /// 要求ごとの状態と応答のチャネルの項目は、ファイルの値を足しても大きくならない（要求の表の 1 件・チャネルの 1 件）
    #[test]
    fn f408_h3_file_values_do_not_grow_the_request_state() {
        use std::mem::size_of;
        assert_eq!(
            size_of::<BodyPending>(),
            size_of::<Option<(Bytes, usize, bool)>>()
        );
        assert!(size_of::<crate::http3_stream::RespMsg>() <= size_of::<(usize, Bytes)>());
    }

    /// 送れる枠の分だけを読んで送り（枠が尽きたストリームは fd だけを持つ）、枠が開くと続きが届く。ファイルの無い接続は
    /// 表を 1 回回す駆動へ戻る
    #[cfg(unix)]
    #[test]
    fn f408_h3_file_body_follows_the_credit() {
        use std::io::Write;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let data: Vec<u8> = (0..100_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&data).unwrap();
            let file = Arc::new(file);
            let mut p = BlockedPair::new(16 * 1024);
            let sids = [p.request(), p.request()];
            let mut hp = HandlerPair::new(p);
            for sid in sids {
                f408_respond(&mut hp, sid, &file, 10, 90_000);
            }
            assert_eq!(hp.h.prio_levels.bits, 0);
            let mut got: HashMap<u64, (Vec<u8>, bool)> = HashMap::new();
            let mut buf = vec![0u8; 64 * 1024];
            let deadline = Instant::now() + Duration::from_secs(20);
            while got.values().filter(|g| g.1).count() < 2 {
                assert!(
                    Instant::now() < deadline,
                    "timed out ({} jobs still queued)",
                    crate::runtime::offload::own_pools::queued_file_jobs()
                );
                hp.turn();
                hp.pump();
                loop {
                    match hp.ch3.poll(&mut hp.client) {
                        Ok((id, h3::Event::Data)) => {
                            while let Ok(n) = hp.ch3.recv_body(&mut hp.client, id, &mut buf) {
                                got.entry(id).or_default().0.extend_from_slice(&buf[..n]);
                            }
                        }
                        Ok((id, h3::Event::Finished)) => got.entry(id).or_default().1 = true,
                        Ok(_) => {}
                        Err(h3::Error::Done) => break,
                        Err(e) => panic!("client poll: {e:?}"),
                    }
                }
                hp.pump();
                // offload の読み（Linux 以外）を進める
                f408_wait().await;
            }
            for sid in sids {
                assert!(got[&sid].0 == data[10..90_010], "stream {sid}");
            }
            hp.turn();
            assert!(hp.h.proxy_streams.is_empty());
            assert_eq!(hp.h.prio_levels.bits, 0);
            assert_eq!(Arc::strong_count(&file), 1, "a stream kept the file");
        });
    }

    /// 途切れない中継（incremental でない信号 `u=3` が付き、長い本文の列に入らない。B-938）が枠を使い切り、枠が開く前に
    /// 空の駆動が 1 回挟まっても（送ったパケットが接続を起こすので、往復の時間の
    /// ある回線では毎回そうなる）、次に開いた枠はファイルが使う
    #[cfg(unix)]
    #[test]
    fn f408_h3_file_takes_its_turn_after_an_empty_drive() {
        use crate::http3_stream::RespMsg;
        use std::io::Write;
        const LEN: usize = 40_000;
        const WINDOW: u64 = 8 * 1024;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&[b'f'; LEN]).unwrap();
            let file = Arc::new(file);
            // 接続の枠は最初の輻輳窓より小さい: 1 回の駆動で中継が使い切る
            let mut p = BlockedPair::with_limits(WINDOW, 0, Some(WINDOW));
            let (relay, sid) = (p.request(), p.request());
            let mut hp = HandlerPair::new(p);
            let (_req_rx, resp_tx) = hp.stream_prio(relay, h3_priority_sent(H3_PRIORITY_DEFAULT));
            let head = RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            };
            assert!(resp_tx.try_send(head).is_ok());
            hp.turn();
            f408_respond(&mut hp, sid, &file, 0, LEN as u64);
            hp.turn();
            hp.pump();
            let endless = Bytes::from(vec![b'r'; 4 << 20]);
            assert!(resp_tx.try_send(RespMsg::Body(endless)).is_ok());

            let (mut got, mut relayed, mut empty) = (0, 0, 0);
            for round in 0.. {
                assert!(
                    round < 100,
                    "the file is stuck at {got} bytes while the relay moved {relayed}"
                );
                // クライアントが読み、枠が開く
                got += hp.read_body(sid);
                relayed += hp.read_body(relay);
                if got == LEN {
                    break;
                }
                // 送れなくなるまで駆動する。最後の 1 回は何も送らない
                loop {
                    let before = hp.h.send_progress;
                    hp.turn();
                    hp.pump();
                    f408_settle(&hp, sid).await;
                    if hp.h.send_progress == before {
                        empty += 1;
                        break;
                    }
                }
            }
            assert!(empty > 0 && relayed > 0, "{empty} {relayed}");
        });
    }

    /// パケットが落ちた後（quiche にファイルの送り残しが在り続ける）でも、後から始まった小さい応答はファイルの終わりを待たない
    #[cfg(unix)]
    #[test]
    fn f408_h3_small_response_passes_a_file_after_a_loss() {
        use crate::http3_stream::RespMsg;
        use std::io::Write;
        const LEN: usize = 4 << 20;
        if !runtime_available() {
            return;
        }
        /// サーバが今送れるパケットを、先頭の `lose` 個を除いて渡し、クライアントの ACK を返す
        fn flight(hp: &mut HandlerPair, lose: usize) {
            let mut buf = [0u8; 1500];
            let (c, s) = (hp.c, hp.s);
            let mut n = 0;
            while let Ok((len, _)) = hp.h.conn.send(&mut buf) {
                n += 1;
                if n > lose {
                    let info = quiche::RecvInfo { from: s, to: c };
                    let _ = hp.client.recv(&mut buf[..len], info);
                }
            }
            hp.deliver_client();
        }
        /// クライアントが受けた本文の量と終わり
        fn receive(hp: &mut HandlerPair, got: &mut HashMap<u64, (usize, bool)>) {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match hp.ch3.poll(&mut hp.client) {
                    Ok((id, h3::Event::Data)) => {
                        while let Ok(n) = hp.ch3.recv_body(&mut hp.client, id, &mut buf) {
                            got.entry(id).or_default().0 += n;
                        }
                    }
                    Ok((id, h3::Event::Finished)) => got.entry(id).or_default().1 = true,
                    Ok(_) => {}
                    Err(h3::Error::Done) => return,
                    Err(e) => panic!("client poll: {e:?}"),
                }
            }
        }
        crate::runtime::block_on(async {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&vec![b'f'; LEN]).unwrap();
            let file = Arc::new(file);
            let mut p = BlockedPair::new(10 << 20);
            let (big, small) = (p.request(), p.request());
            let mut hp = HandlerPair::new(p);
            f408_respond(&mut hp, big, &file, 0, LEN as u64);
            let mut got = HashMap::new();
            // 5 回目の 3 個を落とし、続きの ACK で落ちたと分かるまで回す
            for lose in [0, 0, 0, 0, 3, 0, 0] {
                hp.turn();
                f408_settle(&hp, big).await;
                hp.turn();
                flight(&mut hp, lose);
                receive(&mut hp, &mut got);
            }
            assert!(hp.h.conn.stats().lost > 0, "precondition: nothing was lost");
            let (_req_rx, resp_tx) = hp.stream(small);
            let head = RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            };
            assert!(resp_tx.try_send(head).is_ok());
            assert!(resp_tx
                .try_send(RespMsg::Body(Bytes::from_static(b"small")))
                .is_ok());
            drop(resp_tx);
            let deadline = Instant::now() + Duration::from_secs(20);
            while !got.get(&small).is_some_and(|g| g.1) {
                assert!(Instant::now() < deadline, "timed out: {got:?}");
                hp.turn();
                f408_settle(&hp, big).await;
                hp.turn();
                flight(&mut hp, 0);
                receive(&mut hp, &mut got);
            }
            assert_eq!(got[&small].0, 5);
            assert!(
                got[&big].0 < LEN / 2,
                "the small response waited for {} bytes of the file",
                got[&big].0
            );
        });
    }

    /// B-932: 丸ごと読んだ応答（64 KiB 超〜256 KiB）は、止まったストリームが抱える間も、quiche が ACK を待つ間も、このワーカーの
    /// 枠に数えたまま。届き切る・接続が消えると戻る
    #[cfg(unix)]
    #[test]
    fn f408_h3_whole_body_stays_charged_until_it_is_delivered() {
        use crate::cache::{self, worker_stream_held, At, StaticFileOutcome, StaticRoot};
        use crate::http3_stream::RespMsg;
        const LEN: usize = 200_000;
        if !runtime_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        std::fs::write(dir.path().join("band.bin"), vec![b'w'; LEN]).unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        crate::runtime::block_on(async move {
            let before = worker_stream_held();
            let held = || worker_stream_held() - before;
            for finish in [true, false] {
                let mut p = BlockedPair::new(16 * 1024);
                let sid = p.request();
                let mut hp = HandlerPair::new(p);
                let (_req_rx, resp_tx) = hp.stream(sid);
                let cfg = cache::StaticContentCacheConfig {
                    enabled: false,
                    ..Default::default()
                };
                let need = |_: &str| crate::static_response::BodyNeed::Likely;
                let opened =
                    cache::open_static_file(At::new(&root, "band.bin"), None, &cfg, need).await;
                let Some(StaticFileOutcome::File(_, body)) = opened else {
                    panic!("the budget is free, so the file is read whole");
                };
                assert_eq!(held(), LEN as u64);
                let head = RespMsg::Head {
                    status: 200,
                    headers: Vec::new(),
                    own_server: false,
                };
                assert!(resp_tx.try_send(head).is_ok());
                assert!(resp_tx.try_send(RespMsg::Body(body)).is_ok());
                drop(resp_tx);
                // 枠が尽きて止まる
                for _ in 0..8 {
                    hp.turn();
                    hp.pump();
                }
                assert!(hp.h.proxy_streams[&sid].body_pending.is_some());
                assert_eq!(held(), LEN as u64, "a stalled stream still holds the body");
                if finish {
                    let mut got = 0;
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while got < LEN {
                        assert!(Instant::now() < deadline, "timed out at {got} bytes");
                        // 最後の枠の分より前は、まだ送り終えていない
                        if got < LEN - 32 * 1024 {
                            assert_eq!(held(), LEN as u64, "{got} bytes delivered");
                        }
                        got += hp.read_body(sid);
                        hp.turn();
                    }
                    hp.pump();
                    assert_eq!(held(), 0, "the delivered body is still charged");
                }
                drop(hp);
                assert_eq!(held(), 0, "the closed connection still holds the body");
            }
        });
    }

    /// 応答を求めてはリセットしても、offload の列で待つ・走っている読みは 1 接続に 2 つまで、1 ワーカーに
    /// `file_reads::OFFLOAD_READS` まで（空きを待つ読みは、ストリームが終わればすぐ消える）。読みを待つ間は送れない期限に
    /// 数えない。読みが終われば本文が送られる
    #[cfg(unix)]
    #[test]
    fn f408_h3_offloaded_reads_are_capped() {
        use crate::file_reads::{test_support::*, OFFLOAD_READS};
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let file = uncached_file();
            let stall = OffloadStall::start().await;
            let mut conns = Vec::new();
            for i in 0..OFFLOAD_READS {
                let mut p = BlockedPair::new(1 << 20);
                let sids: Vec<u64> = (0..5).map(|_| p.request()).collect();
                let mut hp = HandlerPair::new(p);
                for &sid in &sids[..4] {
                    f408_respond(&mut hp, sid, &file, 0, 10);
                    // 見出しの駆動と、最初の読みを出す駆動
                    hp.turn();
                    hp.turn();
                    crate::runtime::yield_now().await;
                    assert!(hp.h.prio_levels.long.reads() <= 2);
                    // リセットされた: 出した読みは終わるまで数えたまま
                    assert!(hp.h.remove_proxy_stream(sid).is_some());
                }
                crate::runtime::yield_now().await;
                f408_respond(&mut hp, sids[4], &file, 0, 10);
                hp.turn();
                hp.turn();
                let reads = 2 * (i + 1);
                assert_eq!(f408_slots().0, reads.min(OFFLOAD_READS), "connection {i}");
                conns.push((hp, sids[4]));
            }
            for (hp, sid) in &mut conns {
                // 読みを出せたストリームは、送れない期限（30 秒）を過ぎても残る
                let waits = hp.h.proxy_streams[sid].body_pending.waits_for_disk();
                let now = Instant::now();
                for tick in 1..=crate::pool::WRITE_TIMEOUT.as_secs() + 5 {
                    hp.h.check_stalled_bodies(now + Duration::from_secs(tick));
                }
                assert_eq!(hp.h.proxy_streams.contains_key(sid), waits);
            }
            conns.retain(|(hp, sid)| hp.h.proxy_streams.contains_key(sid));

            drop(stall);
            let deadline = Instant::now() + Duration::from_secs(20);
            while conns.iter().any(|(hp, _)| !hp.h.proxy_streams.is_empty())
                || f408_slots() != (0, 0)
            {
                assert!(Instant::now() < deadline, "timed out: {:?}", f408_slots());
                for (hp, _) in &mut conns {
                    hp.turn();
                    hp.pump();
                }
                f408_wait().await;
            }
            for (hp, _) in &conns {
                assert_eq!(hp.h.prio_levels.long.reads(), 0);
            }
        });
    }

    /// 見出しだけを送った、優先度 `prio` の応答。本文は返した送信端へ積む
    #[cfg(unix)]
    fn b934_head(hp: &mut HandlerPair, sid: u64, prio: u8) -> crate::http3_stream::RespSender {
        use crate::http3_stream::RespMsg;
        let (tx, resp_rx) = crate::http3_stream::resp_channel(16);
        let mut ps = ProxyStream::new_buffered(resp_rx);
        ps.upstream = false;
        ps.prio = prio;
        hp.h.insert_proxy_stream(sid, ps);
        let head = RespMsg::Head {
            status: 200,
            headers: Vec::new(),
            own_server: false,
        };
        assert!(tx.try_send(head).is_ok());
        hp.turn();
        tx
    }

    /// 本文を `file` の先頭から `len` バイトにして終える
    #[cfg(unix)]
    fn b934_file(tx: crate::http3_stream::RespSender, file: &Arc<std::fs::File>, len: usize) {
        use crate::http3_stream::RespMsg;
        let (file, len) = (Arc::clone(file), len as u64);
        assert!(tx
            .try_send(RespMsg::File {
                file,
                start: 0,
                len
            })
            .is_ok());
    }

    /// 大きさ `len` のファイルと中身
    #[cfg(unix)]
    fn b934_content(len: usize) -> (Arc<std::fs::File>, Vec<u8>) {
        use std::io::Write;
        let data: Vec<u8> = (0..len as u32).map(|i| (i * 7 + i / 251) as u8).collect();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        (Arc::new(file), data)
    }

    /// `sid` が、offload で読んでまだ送り切っていない塊を持っているか
    #[cfg(unix)]
    fn b934_holds(hp: &HandlerPair, sid: u64) -> bool {
        let ps = hp.h.proxy_streams.get(&sid);
        ps.is_some_and(|ps| ps.body_pending.holds_unit())
    }

    /// `sid` が offload の読みを待っているか
    #[cfg(unix)]
    fn b934_reads(hp: &HandlerPair, sid: u64) -> bool {
        let ps = hp.h.proxy_streams.get(&sid);
        ps.is_some_and(|ps| ps.body_pending.waits_for_disk())
    }

    /// 接続の枠を、送り切れない本文で使い切り、そのストリームを表から外す（枠はクライアントが読むまで開かない）
    #[cfg(unix)]
    fn b934_use_up_credit(hp: &mut HandlerPair, relay: u64, tx: crate::http3_stream::RespSender) {
        use crate::http3_stream::RespMsg;
        let body = Bytes::from(vec![b'r'; 1 << 20]);
        assert!(tx.try_send(RespMsg::Body(body)).is_ok());
        hp.turn();
        assert!(hp.h.remove_proxy_stream(relay).is_some());
    }

    /// B-934: offload で読む間に同じ接続の中継が枠を使っても、読んだ塊の余りは捨てずに次の枠で送る（ディスクから読む量は
    /// ファイルの大きさちょうど）。余りを持つ間は接続の読みに数え、途中でストリームが終われば戻る
    #[cfg(unix)]
    #[test]
    fn b934_h3_surplus_of_an_offloaded_read_is_not_read_again() {
        use crate::http3_stream::RespMsg;
        use crate::runtime::io::chunk_reads::{offloaded_bytes, AllOffloaded};
        const WINDOW: u64 = 8 * 1024;
        const LEN: usize = 60_000;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let _all = AllOffloaded::start();
            let (file, data) = b934_content(LEN);
            for reset in [false, true] {
                let mut p = BlockedPair::with_limits(WINDOW, 0, Some(WINDOW));
                let (relay, sid) = (p.request(), p.request());
                let mut hp = HandlerPair::new(p);
                let relay_tx = b934_head(&mut hp, relay, H3_PRIORITY_DEFAULT);
                let tx = b934_head(&mut hp, sid, H3_PRIORITY_DEFAULT);
                b934_file(tx, &file, LEN);
                let before = offloaded_bytes();
                let mut got = HashMap::new();
                let mut kept = 0;
                let deadline = Instant::now() + Duration::from_secs(20);
                while !got.get(&sid).is_some_and(|g: &B650Received| g.2) {
                    assert!(
                        Instant::now() < deadline,
                        "timed out after {} bytes",
                        got.get(&sid).map_or(0, |g| g.1.len())
                    );
                    hp.client_receive(&mut got, None);
                    // 余りを送るか、読みを出す
                    let read = offloaded_bytes();
                    let held = b934_holds(&hp, sid);
                    hp.turn();
                    if held && b934_holds(&hp, sid) {
                        assert_eq!(offloaded_bytes(), read, "read while a unit is held");
                    }
                    f408_settle(&hp, sid).await;
                    // 読む間に中継が枠の一部を使う（中継が先に送る駆動でだけ）
                    if !hp.h.prio_levels.long.first {
                        let body = Bytes::from(vec![b'r'; 1000]);
                        assert!(relay_tx.try_send(RespMsg::Body(body)).is_ok());
                    }
                    hp.turn();
                    if b934_holds(&hp, sid) {
                        kept += 1;
                        assert_eq!(hp.h.prio_levels.long.reads(), 1);
                        if reset {
                            break;
                        }
                    }
                }
                if reset {
                    assert!(b934_holds(&hp, sid));
                    assert!(hp.h.remove_proxy_stream(sid).is_some());
                } else {
                    assert_eq!(
                        offloaded_bytes() - before,
                        LEN as u64,
                        "some bytes were read twice"
                    );
                    assert!(got[&sid].1 == data, "wrong content");
                    hp.turn();
                    assert!(!hp.h.proxy_streams.contains_key(&sid));
                }
                assert!(kept > 0, "precondition: no read had a surplus");
                assert_eq!(hp.h.prio_levels.long.reads(), 0);
                assert_eq!(hp.h.prio_levels.bits & PRIO_LONG, 0);
                assert_eq!(f408_slots(), (0, 0));
                assert_eq!(Arc::strong_count(&file), 1, "a stream kept the file");
            }
        });
    }

    /// B-934: 急がないファイル 2 本が、送れない塊で接続の読みの数えを使い切っていても、急ぐファイルはすぐに読みを出せる
    /// （塊を捨てられた方は後で読み直し、中身は正しい）。同じ urgency の間では奪わない（読み直しが無い）
    #[cfg(unix)]
    #[test]
    fn b934_h3_urgent_file_takes_the_read_of_a_stalled_file() {
        use crate::runtime::io::chunk_reads::{offloaded_bytes, AllOffloaded};
        const WINDOW: u64 = 8 * 1024;
        const LEN: usize = 40_000;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let _all = AllOffloaded::start();
            let (file, data) = b934_content(LEN);
            for urgency in [1, 5] {
                let mut p = BlockedPair::with_limits(WINDOW, 0, Some(WINDOW));
                let sids: Vec<u64> = (0..5).map(|_| p.request()).collect();
                let (relay, idle, late) = (sids[0], sids[1], sids[2]);
                let stalled = [sids[3], sids[4]];
                let mut hp = HandlerPair::new(p);
                let relay_tx = b934_head(&mut hp, relay, 0);
                // urgency の違う要求が在り続ける（駆動はいつも urgency ごとに回る）
                let _idle_tx = b934_head(&mut hp, idle, 0);
                let late_tx = b934_head(&mut hp, late, urgency);
                let before = offloaded_bytes();
                for sid in stalled {
                    let tx = b934_head(&mut hp, sid, 5);
                    b934_file(tx, &file, LEN);
                }
                hp.turn();
                hp.turn();
                assert!(
                    stalled.iter().all(|&sid| b934_reads(&hp, sid)),
                    "precondition: no read is out"
                );
                for sid in stalled {
                    f408_settle(&hp, sid).await;
                }
                b934_use_up_credit(&mut hp, relay, relay_tx);
                b934_file(late_tx, &file, LEN);
                hp.turn();
                hp.turn();
                assert!(stalled.iter().all(|&sid| b934_holds(&hp, sid)));
                assert_eq!(hp.h.prio_levels.long.reads(), 2);

                // 枠が開いた最初の駆動
                let mut got: HashMap<u64, B650Received> = HashMap::new();
                hp.client_receive(&mut got, None);
                hp.turn();
                assert!(hp.h.prio_levels.long.reads() <= 2);
                if urgency == 1 {
                    assert!(
                        b934_reads(&hp, late),
                        "the urgent file waits for the stalled ones"
                    );
                    f408_settle(&hp, late).await;
                    hp.client_receive(&mut got, None);
                    hp.turn();
                    hp.client_receive(&mut got, None);
                    assert!(!got[&late].1.is_empty(), "the urgent file sent nothing");
                }

                let files = [late, stalled[0], stalled[1]];
                let deadline = Instant::now() + Duration::from_secs(20);
                while !files.iter().all(|id| got.get(id).is_some_and(|g| g.2)) {
                    assert!(Instant::now() < deadline, "urgency {urgency}: timed out");
                    hp.turn();
                    hp.client_receive(&mut got, None);
                    assert!(hp.h.prio_levels.long.reads() <= 2);
                    f408_wait().await;
                }
                for id in files {
                    assert!(got[&id].1 == data, "urgency {urgency}: stream {id}");
                }
                let again = offloaded_bytes() - before - 3 * LEN as u64;
                if urgency == 1 {
                    // 捨てたのは最初の 1 塊だけ
                    assert!(again > 0 && again <= WINDOW, "{again} bytes read again");
                } else {
                    assert_eq!(again, 0, "a file lost its read to one of the same urgency");
                }
                assert_eq!(hp.h.prio_levels.long.reads(), 0);
            }
        });
    }

    /// B-934: 急ぐファイルが次の塊の読みを出すまでの間に、急がないファイルが接続の読みを使い切らない（使い切ると、急ぐ
    /// ファイルの塊ごとに、急がないファイルの読みが捨てられる）
    #[cfg(unix)]
    #[test]
    fn b934_h3_lower_files_leave_a_read_to_an_urgent_one() {
        use crate::http3_stream::RespMsg;
        use crate::runtime::io::chunk_reads::AllOffloaded;
        const WINDOW: u64 = 8 * 1024;
        const LEN: usize = 40_000;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let _all = AllOffloaded::start();
            let (file, _) = b934_content(LEN);
            let mut p = BlockedPair::with_limits(WINDOW, 0, Some(WINDOW));
            let sids: Vec<u64> = (0..4).map(|_| p.request()).collect();
            let (relay, urgent, lower) = (sids[0], sids[1], [sids[2], sids[3]]);
            let mut hp = HandlerPair::new(p);
            let relay_tx = b934_head(&mut hp, relay, 0);
            let urgent_tx = b934_head(&mut hp, urgent, 1);
            let lower_tx = lower.map(|sid| b934_head(&mut hp, sid, 5));
            // 残りの枠を 1000 バイトほどにしてから、急ぐファイルの読みを出す（次に枠が開いた時、塊より枠が大きい）
            let room = hp.h.conn.stream_capacity(relay).unwrap();
            let body = Bytes::from(vec![b'r'; room - 1000]);
            assert!(relay_tx.try_send(RespMsg::Body(body)).is_ok());
            hp.turn();
            b934_file(urgent_tx, &file, LEN);
            hp.turn();
            hp.turn();
            assert!(b934_reads(&hp, urgent), "precondition: no read is out");
            f408_settle(&hp, urgent).await;
            b934_use_up_credit(&mut hp, relay, relay_tx);
            for tx in lower_tx {
                b934_file(tx, &file, LEN);
            }
            hp.turn();
            hp.turn();
            assert!(b934_holds(&hp, urgent));
            assert_eq!(hp.h.prio_levels.long.reads(), 1);

            // 枠が開く: 急ぐファイルは塊を送り終え、急がないファイルは 1 つだけ読みを出す
            hp.client_receive(&mut HashMap::new(), None);
            hp.turn();
            assert!(!b934_holds(&hp, urgent) && !b934_reads(&hp, urgent));
            assert_eq!(hp.h.prio_levels.long.reads(), 1);
            hp.turn();
            assert!(
                b934_reads(&hp, urgent),
                "the lower files took all the reads"
            );
            assert_eq!(hp.h.prio_levels.long.reads(), 2);
        });
    }

    /// B-934: 自分のストリームの窓が尽きて止まっている急ぐファイルは、読みを出さないので、ほかの urgency のファイルの
    /// 読みを減らさない
    #[cfg(unix)]
    #[test]
    fn b934_h3_a_window_stalled_urgent_file_leaves_both_reads_to_the_others() {
        use crate::runtime::io::chunk_reads::AllOffloaded;
        const STREAM_WINDOW: u64 = 4 * 1024;
        const LEN: usize = 40_000;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let _all = AllOffloaded::start();
            let (file, _) = b934_content(LEN);
            let mut p = BlockedPair::with_stream_window(1 << 20, 0, None, STREAM_WINDOW);
            let (stalled, urgent, lower) = (p.request(), p.request(), p.request());
            let mut hp = HandlerPair::new(p);
            let stalled_tx = b934_head(&mut hp, stalled, 0);
            let urgent_tx = b934_head(&mut hp, urgent, 1);
            let lower_tx = b934_head(&mut hp, lower, 5);
            // 急ぐファイルは、自分の窓の分を送って止まる（クライアントは読まない）
            b934_file(stalled_tx, &file, LEN);
            hp.turn();
            hp.turn();
            f408_settle(&hp, stalled).await;
            hp.turn();
            hp.turn();
            hp.pump();
            hp.turn();
            assert_eq!(hp.h.conn.stream_capacity(stalled).unwrap(), 0);
            assert!(!b934_reads(&hp, stalled) && !b934_holds(&hp, stalled));
            assert_eq!(hp.h.prio_levels.long.reads(), 0);

            b934_file(lower_tx, &file, LEN);
            hp.turn();
            hp.turn();
            assert!(b934_reads(&hp, lower), "precondition: no read is out");
            b934_file(urgent_tx, &file, LEN);
            hp.turn();
            hp.turn();
            assert!(
                b934_reads(&hp, urgent),
                "a window-stalled file held back a read"
            );
            assert!(b934_reads(&hp, lower));
            assert_eq!(hp.h.prio_levels.long.reads(), 2);
        });
    }

    /// B-934: 急ぐファイル 2 本が同じ駆動で塊を送り切れば、急がないファイルはその駆動で読みを出さない（2 本の次の読みの
    /// 分を空ける）。同じ urgency のファイルからは空きを取り上げない
    #[cfg(unix)]
    #[test]
    fn b934_h3_two_drained_urgent_files_keep_both_reads() {
        use crate::http3_stream::RespMsg;
        use crate::runtime::io::chunk_reads::AllOffloaded;
        const WINDOW: u64 = 8 * 1024;
        const LEN: usize = 40_000;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let _all = AllOffloaded::start();
            let (file, _) = b934_content(LEN);
            // 3 本目の urgency
            for third_prio in [5, 1] {
                let mut p = BlockedPair::with_limits(WINDOW, 0, Some(WINDOW));
                let sids: Vec<u64> = (0..5).map(|_| p.request()).collect();
                let (relay, idle, urgent, third) = (sids[0], sids[1], [sids[2], sids[3]], sids[4]);
                let mut hp = HandlerPair::new(p);
                let relay_tx = b934_head(&mut hp, relay, 0);
                // urgency の違う要求が在り続ける（駆動はいつも urgency ごとに回る）
                let _idle_tx = b934_head(&mut hp, idle, 0);
                let urgent_tx = urgent.map(|sid| b934_head(&mut hp, sid, 1));
                let third_tx = b934_head(&mut hp, third, third_prio);
                // 残りの枠を 1000 バイトほどにしてから、急ぐファイルの読みを出す
                let room = hp.h.conn.stream_capacity(relay).unwrap();
                let body = Bytes::from(vec![b'r'; room - 1000]);
                assert!(relay_tx.try_send(RespMsg::Body(body)).is_ok());
                hp.turn();
                for tx in urgent_tx {
                    b934_file(tx, &file, LEN);
                }
                hp.turn();
                hp.turn();
                assert!(
                    urgent.iter().all(|&sid| b934_reads(&hp, sid)),
                    "precondition: no read is out"
                );
                for sid in urgent {
                    f408_settle(&hp, sid).await;
                }
                b934_use_up_credit(&mut hp, relay, relay_tx);
                b934_file(third_tx, &file, LEN);
                hp.turn();
                hp.turn();
                assert!(urgent.iter().all(|&sid| b934_holds(&hp, sid)));
                assert_eq!(hp.h.prio_levels.long.reads(), 2);

                // 枠が開く: 急ぐ 2 本が塊を送り終える
                hp.client_receive(&mut HashMap::new(), None);
                hp.turn();
                assert!(urgent.iter().all(|&sid| !b934_holds(&hp, sid)));
                if third_prio == 1 {
                    assert!(
                        b934_reads(&hp, third),
                        "a file lost a free read to one of the same urgency"
                    );
                    assert_eq!(hp.h.prio_levels.long.reads(), 1);
                    continue;
                }
                assert_eq!(
                    hp.h.prio_levels.long.reads(),
                    0,
                    "the lower file took a read the urgent ones need next"
                );
                hp.turn();
                assert!(urgent.iter().all(|&sid| b934_reads(&hp, sid)));
                assert!(!b934_reads(&hp, third));
                assert_eq!(hp.h.prio_levels.long.reads(), 2);
            }
        });
    }

    /// B-934: 一部を送った後で捨てられた塊は、送った所の続きから読み直し、中身は正しい。塊を持つ間の PRIORITY_UPDATE は、
    /// どの塊を捨てるかに効く
    #[cfg(unix)]
    #[test]
    fn b934_h3_a_partly_sent_unit_is_read_again_from_where_it_stopped() {
        use crate::http3_stream::RespMsg;
        use crate::runtime::io::chunk_reads::{offloaded_bytes, AllOffloaded};
        const WINDOW: u64 = 8 * 1024;
        const LEN: usize = 40_000;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let _all = AllOffloaded::start();
            let (file, data) = b934_content(LEN);
            for raised in [false, true] {
                let mut p = BlockedPair::with_limits(WINDOW, 0, Some(WINDOW));
                let sids: Vec<u64> = (0..4).map(|_| p.request()).collect();
                let (relay, partly, whole, urgent) = (sids[0], sids[1], sids[2], sids[3]);
                let mut hp = HandlerPair::new(p);
                let relay_tx = b934_head(&mut hp, relay, 0);
                let partly_tx = b934_head(&mut hp, partly, 5);
                let whole_tx = b934_head(&mut hp, whole, 5);
                let urgent_tx = b934_head(&mut hp, urgent, 1);
                let before = offloaded_bytes();
                // 待つ順は partly・whole
                b934_file(partly_tx, &file, LEN);
                hp.turn();
                hp.turn();
                b934_file(whole_tx, &file, LEN);
                hp.turn();
                hp.turn();
                assert!(
                    b934_reads(&hp, partly) && b934_reads(&hp, whole),
                    "precondition: no read is out"
                );
                f408_settle(&hp, partly).await;
                f408_settle(&hp, whole).await;
                // 中継が残りの枠の半分を使う: partly は一部だけを送り、whole は何も送れない
                let room = hp.h.conn.stream_capacity(relay).unwrap();
                let body = Bytes::from(vec![b'r'; room / 2]);
                assert!(relay_tx.try_send(RespMsg::Body(body)).is_ok());
                hp.turn();
                b934_file(urgent_tx, &file, LEN);
                hp.turn();
                hp.turn();
                assert!(b934_holds(&hp, partly) && b934_holds(&hp, whole));
                assert!(!b934_reads(&hp, urgent));
                if raised {
                    hp.ch3
                        .send_priority_update_for_request(
                            &mut hp.client,
                            partly,
                            &h3::Priority::new(0, false),
                        )
                        .unwrap();
                    hp.deliver_client();
                    hp.turn();
                    assert_eq!(hp.h.proxy_streams[&partly].drive_level(), 0);
                    assert!(b934_holds(&hp, partly) && b934_holds(&hp, whole));
                }

                // 枠が開いた最初の駆動
                let mut got: HashMap<u64, B650Received> = HashMap::new();
                hp.client_receive(&mut got, None);
                let body_len =
                    |got: &HashMap<u64, B650Received>, id| got.get(&id).map_or(0, |g| g.1.len());
                let sent = body_len(&got, partly);
                assert!(
                    sent > 0 && body_len(&got, whole) == 0,
                    "precondition: {sent} bytes of the partly sent unit"
                );
                hp.turn();
                hp.client_receive(&mut got, None);
                assert!(b934_reads(&hp, urgent), "the urgent file got no read");
                // 捨てたのは、急がない方（上げた時は partly は急ぐ方なので whole）
                let (kept, dropped) = if raised {
                    (partly, whole)
                } else {
                    (whole, partly)
                };
                assert!(body_len(&got, kept) > if kept == partly { sent } else { 0 });
                let dropped_had = if dropped == partly { sent } else { 0 };
                assert_eq!(body_len(&got, dropped), dropped_had, "raised = {raised}");
                assert!(!b934_holds(&hp, dropped));

                let files = [partly, whole, urgent];
                let deadline = Instant::now() + Duration::from_secs(20);
                while !files.iter().all(|id| got.get(id).is_some_and(|g| g.2)) {
                    assert!(Instant::now() < deadline, "raised = {raised}: timed out");
                    hp.turn();
                    hp.client_receive(&mut got, None);
                    f408_wait().await;
                }
                for id in files {
                    assert!(got[&id].1 == data, "raised = {raised}: stream {id}");
                }
                let again = offloaded_bytes() - before - 3 * LEN as u64;
                assert!(again > 0, "raised = {raised}: nothing was read again");
                assert_eq!(hp.h.prio_levels.long.reads(), 0);
            }
        });
    }

    // --------------------
    // B-938: 優先度の信号の無い応答を、本文の長さで分ける
    // --------------------

    /// 応答の本文の作り方
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug)]
    enum B938Kind {
        /// 開いたファイル
        File,
        /// 丸ごとの本文
        Whole,
        /// 16 KiB ずつ届く、長さの分からない中継
        Relay,
    }

    #[cfg(unix)]
    struct B938Response {
        sid: u64,
        /// 中継の続き
        relay: Option<(crate::http3_stream::RespSender, usize)>,
    }

    /// クライアントが受けた本文の量と終わり
    #[cfg(unix)]
    type B938Got = HashMap<u64, (usize, bool)>;

    /// `priority` の行 `prio` を付けた要求を送り（`classify` を通す）、そのストリームの ID と応答の送信端
    #[cfg(unix)]
    fn b938_request(hp: &mut HandlerPair, prio: &[&str]) -> (u64, crate::http3_stream::RespSender) {
        let sid = f360_send_request(hp, prio);
        hp.deliver_client();
        hp.turn();
        let (mut task, _, _) = hp.h.new_buffered.pop().expect("no task for the request");
        (sid, task.resp_tx.take().unwrap())
    }

    #[cfg(unix)]
    impl B938Response {
        /// 要求を送り、長さ `len` の応答を流し始める（`file` は `len` 以上の大きさ）
        fn start(
            hp: &mut HandlerPair,
            prio: &[&str],
            kind: B938Kind,
            file: &Arc<std::fs::File>,
            len: usize,
        ) -> Self {
            use crate::http3_stream::RespMsg;
            let (sid, tx) = b938_request(hp, prio);
            let head = RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            };
            assert!(tx.try_send(head).is_ok());
            let body = match kind {
                B938Kind::File => RespMsg::File {
                    file: Arc::clone(file),
                    start: 0,
                    len: len as u64,
                },
                B938Kind::Whole => RespMsg::Body(Bytes::from(vec![b'w'; len])),
                B938Kind::Relay => {
                    let relay = Some((tx, len));
                    return Self { sid, relay };
                }
            };
            assert!(tx.try_send(body).is_ok());
            Self { sid, relay: None }
        }

        /// 中継の続きを、チャネルの空きの分だけ積む
        fn feed(&mut self) {
            use crate::http3_stream::RespMsg;
            let Some((tx, left)) = &mut self.relay else {
                return;
            };
            while *left > 0 {
                let n = (*left).min(16 * 1024);
                if tx
                    .try_send(RespMsg::Body(Bytes::from(vec![b'r'; n])))
                    .is_err()
                {
                    return;
                }
                *left -= n;
            }
            self.relay = None;
        }
    }

    /// サーバが今送れるパケットを、先頭の `lose` 個を除いて渡し、クライアントの ACK を返す
    #[cfg(unix)]
    fn b938_flight(hp: &mut HandlerPair, lose: usize) {
        let mut buf = [0u8; 1500];
        let (c, s) = (hp.c, hp.s);
        let mut n = 0;
        while let Ok((len, _)) = hp.h.conn.send(&mut buf) {
            n += 1;
            if n > lose {
                let info = quiche::RecvInfo { from: s, to: c };
                let _ = hp.client.recv(&mut buf[..len], info);
            }
        }
        hp.deliver_client();
    }

    #[cfg(unix)]
    fn b938_receive(hp: &mut HandlerPair, got: &mut B938Got) {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match hp.ch3.poll(&mut hp.client) {
                Ok((id, h3::Event::Data)) => {
                    while let Ok(n) = hp.ch3.recv_body(&mut hp.client, id, &mut buf) {
                        got.entry(id).or_default().0 += n;
                    }
                }
                Ok((id, h3::Event::Finished)) => got.entry(id).or_default().1 = true,
                Ok(_) => {}
                Err(h3::Error::Done) => return,
                Err(e) => panic!("client poll: {e:?}"),
            }
        }
    }

    /// 1 往復: 応答を進め、送れるパケットを渡して ACK を返し、クライアントが読む
    #[cfg(unix)]
    async fn b938_round(
        hp: &mut HandlerPair,
        responses: &mut [B938Response],
        lose: usize,
        got: &mut B938Got,
    ) {
        for r in responses.iter_mut() {
            r.feed();
        }
        hp.turn();
        for r in responses.iter() {
            f408_settle(hp, r.sid).await;
        }
        hp.turn();
        b938_flight(hp, lose);
        b938_receive(hp, got);
    }

    /// 5 往復目でパケットを落とし、落ちたと分かるまで回す（この後は quiche に送り残しが在り続け、輻輳の窓が律速になる）
    #[cfg(unix)]
    async fn b938_lose(hp: &mut HandlerPair, responses: &mut [B938Response], got: &mut B938Got) {
        for lose in [0, 0, 0, 0, 3, 0, 0] {
            b938_round(hp, responses, lose, got).await;
        }
        assert!(hp.h.conn.stats().lost > 0, "precondition: nothing was lost");
    }

    #[cfg(unix)]
    fn b938_file(len: usize) -> Arc<std::fs::File> {
        use std::io::Write;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![b'f'; len]).unwrap();
        Arc::new(file)
    }

    #[cfg(unix)]
    const B938_LONG: usize = 4 << 20;

    /// 優先度の信号の無い長い本文どうしは、本文の作り方と求めた順に依らず、帯域を分け合う（片方が終わるまで、もう片方が
    /// 止まらない）。ファイルをその場で読めない所（Linux 以外と overlayfs など）では、読む間に隣の応答が枠を使うので、ファイルと
    /// ほかの本文の組は、少ない側が多い側の 1/20 以上であることだけを見る（offload の読みは枠を取り分けない。F-408。
    /// 中継（先）+ ファイル（後）の組は、直す前は約 3.5%・後は約 7.8%）
    #[cfg(unix)]
    #[test]
    fn b938_h3_long_bodies_share_the_connection() {
        use crate::runtime::io::chunk_reads::offloaded_bytes;
        use B938Kind::*;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let file = b938_file(B938_LONG);
            let mut unfair = Vec::new();
            for first in [File, Whole, Relay] {
                for second in [File, Whole, Relay] {
                    let offloaded = offloaded_bytes();
                    let mut hp = HandlerPair::new(BlockedPair::new(20 << 20));
                    let mut got = B938Got::new();
                    let mut rs = vec![B938Response::start(&mut hp, &[], first, &file, B938_LONG)];
                    b938_lose(&mut hp, &mut rs, &mut got).await;
                    rs.push(B938Response::start(&mut hp, &[], second, &file, B938_LONG));
                    let ids = [rs[0].sid, rs[1].sid];
                    let had = got[&ids[0]].0;
                    let deadline = Instant::now() + Duration::from_secs(60);
                    let moved = loop {
                        assert!(Instant::now() < deadline, "timed out: {got:?}");
                        b938_round(&mut hp, &mut rs, 0, &mut got).await;
                        let get = |id| got.get(id).map_or(0, |g: &(usize, bool)| g.0);
                        let moved = [get(&ids[0]) - had, get(&ids[1])];
                        if moved.iter().sum::<usize>() >= B938_LONG / 2 {
                            break moved;
                        }
                    };
                    let one_file = matches!(first, File) != matches!(second, File);
                    let least = if one_file && offloaded_bytes() > offloaded {
                        moved[0].max(moved[1]) / 20
                    } else {
                        moved[0].max(moved[1]) / 4
                    };
                    if moved[0].min(moved[1]) < least {
                        unfair.push((first, second, moved));
                    }
                }
            }
            assert!(
                unfair.is_empty(),
                "a long body stopped next to another one (first, second, bytes of each): {unfair:?}"
            );
        });
    }

    /// パケットが落ちた後（quiche に長い本文の送り残しが在り続ける）でも、後から始まった短い応答は、長い本文の終わりを待たない
    #[cfg(unix)]
    #[test]
    fn b938_h3_short_responses_pass_long_bodies() {
        use B938Kind::*;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let file = b938_file(B938_LONG);
            let mut late = Vec::new();
            for longs in [&[File][..], &[Whole], &[Relay], &[Relay, File, Whole]] {
                for (kind, len) in [(Whole, 5), (Relay, 20_000), (File, 40_000)] {
                    let mut hp = HandlerPair::new(BlockedPair::new(20 << 20));
                    let mut got = B938Got::new();
                    let mut rs = Vec::new();
                    for &long in longs {
                        rs.push(B938Response::start(&mut hp, &[], long, &file, B938_LONG));
                    }
                    b938_lose(&mut hp, &mut rs, &mut got).await;
                    let total = |got: &B938Got| got.values().map(|g| g.0).sum::<usize>();
                    let had = total(&got);
                    rs.push(B938Response::start(&mut hp, &[], kind, &file, len));
                    let small = rs.last().unwrap().sid;
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !got.get(&small).is_some_and(|g| g.1) {
                        assert!(Instant::now() < deadline, "timed out: {got:?}");
                        b938_round(&mut hp, &mut rs, 0, &mut got).await;
                    }
                    assert_eq!(got[&small].0, len);
                    let waited = total(&got) - had - len;
                    if waited > B938_LONG / 4 {
                        late.push((longs, kind, waited));
                    }
                }
            }
            assert!(
                late.is_empty(),
                "a short response waited for long bodies (long, short, bytes): {late:?}"
            );
        });
    }

    /// クライアントが信号を出したストリームは、本文の長さに依らず値のとおり（既定と同じ `u=3` でも、途中の PRIORITY_UPDATE
    /// でも）: incremental でない長い本文は、同じ urgency の後の応答より先に終わり、incremental なら後の応答が追い越す
    #[cfg(unix)]
    #[test]
    fn b938_h3_signalled_bodies_follow_the_signal() {
        use B938Kind::*;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let file = b938_file(B938_LONG);
            let mut wrong = Vec::new();
            for kind in [File, Whole, Relay] {
                // (見出しの `priority`, 途中の PRIORITY_UPDATE, 後の応答が長い本文の終わりを待つ)
                for (prio, update, waits) in [
                    (&[][..], None, false),
                    (&["u=3"][..], None, true),
                    (&["u=3, i"][..], None, false),
                    (&[][..], Some((3, false)), true),
                    (&[][..], Some((3, true)), false),
                    (&["u=1"][..], Some((3, false)), true),
                    (&["u=3"][..], Some((3, true)), false),
                ] {
                    if waits && matches!(kind, Relay) {
                        // 中継は送る物が途切れて、後の応答が間に入ることがある
                        continue;
                    }
                    let mut hp = HandlerPair::new(BlockedPair::new(20 << 20));
                    let mut got = B938Got::new();
                    let mut rs = vec![B938Response::start(&mut hp, prio, kind, &file, B938_LONG)];
                    let long = rs[0].sid;
                    b938_lose(&mut hp, &mut rs, &mut got).await;
                    if let Some((u, i)) = update {
                        hp.ch3
                            .send_priority_update_for_request(
                                &mut hp.client,
                                long,
                                &h3::Priority::new(u, i),
                            )
                            .unwrap();
                        hp.deliver_client();
                        b938_round(&mut hp, &mut rs, 0, &mut got).await;
                    }
                    let had = got[&long].0;
                    rs.push(B938Response::start(&mut hp, &[], Whole, &file, 5));
                    let small = rs[1].sid;
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !got.get(&small).is_some_and(|g| g.1) {
                        assert!(Instant::now() < deadline, "timed out: {got:?}");
                        b938_round(&mut hp, &mut rs, 0, &mut got).await;
                    }
                    let waited = got[&long].0 - had;
                    if (waited > (B938_LONG - had) / 2) != waits {
                        wrong.push((kind, prio, update, waited));
                    }
                }
            }
            assert!(
                wrong.is_empty(),
                "not sent as signalled (long, priority, PRIORITY_UPDATE, bytes before the later response): {wrong:?}"
            );
        });
    }

    /// 長い本文の送り残しが quiche に在っても、後から始まった長い応答の見出しは、次の送り出しの最初のパケットに載る
    #[cfg(unix)]
    #[test]
    fn b938_h3_head_of_a_long_response_goes_first() {
        use B938Kind::*;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let file = b938_file(B938_LONG);
            for kind in [File, Whole] {
                let mut hp = HandlerPair::new(BlockedPair::new(20 << 20));
                let mut got = B938Got::new();
                let mut rs = Vec::new();
                for _ in 0..3 {
                    rs.push(B938Response::start(&mut hp, &[], Whole, &file, B938_LONG));
                }
                b938_lose(&mut hp, &mut rs, &mut got).await;
                let last = B938Response::start(&mut hp, &[], kind, &file, B938_LONG).sid;
                let mut rounds = 0;
                loop {
                    // 送り出しの間に駆動は 1 回（メインループと同じ）
                    hp.turn();
                    if hp.h.proxy_streams[&last].resp_started {
                        break;
                    }
                    rounds += 1;
                    assert!(rounds < 20, "the head was not accepted");
                    b938_flight(&mut hp, 0);
                    b938_receive(&mut hp, &mut got);
                }
                let mut before = 0;
                let mut buf = [0u8; 1500];
                let (c, s) = (hp.c, hp.s);
                while !hp.client.readable().any(|id| id == last) {
                    let (len, _) = hp.h.conn.send(&mut buf).expect("the head was not sent");
                    let info = quiche::RecvInfo { from: s, to: c };
                    let _ = hp.client.recv(&mut buf[..len], info);
                    before += 1;
                }
                assert_eq!(
                    before, 1,
                    "{kind:?}: the head was sent behind the bodies of other responses"
                );
                let sent = hp.h.conn.stats().sent;
                b938_flight(&mut hp, 0);
                assert!(
                    hp.h.conn.stats().sent > sent + 3,
                    "precondition: nothing else was waiting"
                );
            }
        });
    }

    /// 表に載らない直接の応答（431）も、1 本だけの長い本文の終わりを待たない
    #[cfg(unix)]
    #[test]
    fn b938_h3_direct_response_passes_a_long_body() {
        use B938Kind::*;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let file = b938_file(B938_LONG);
            let mut late = Vec::new();
            for kind in [File, Whole, Relay] {
                let mut hp = HandlerPair::new(BlockedPair::new(20 << 20));
                let mut got = B938Got::new();
                let mut rs = vec![B938Response::start(&mut hp, &[], kind, &file, B938_LONG)];
                b938_lose(&mut hp, &mut rs, &mut got).await;
                let had = got[&rs[0].sid].0;
                let mut req = vec![
                    h3::Header::new(b":method", b"GET"),
                    h3::Header::new(b":scheme", b"https"),
                    h3::Header::new(b":authority", b"localhost"),
                    h3::Header::new(b":path", b"/"),
                ];
                req.resize(200, h3::Header::new(b"x-many", b"1"));
                let direct = hp.ch3.send_request(&mut hp.client, &req, true).unwrap();
                hp.deliver_client();
                let deadline = Instant::now() + Duration::from_secs(60);
                while !got.get(&direct).is_some_and(|g| g.1) {
                    assert!(Instant::now() < deadline, "timed out: {got:?}");
                    b938_round(&mut hp, &mut rs, 0, &mut got).await;
                    assert!(
                        hp.h.new_buffered.is_empty(),
                        "precondition: a direct response"
                    );
                }
                let waited = got[&rs[0].sid].0 - had;
                if waited > B938_LONG / 4 {
                    late.push((kind, waited));
                }
            }
            assert!(
                late.is_empty(),
                "a direct response waited for a long body (long, bytes): {late:?}"
            );
        });
    }

    /// 本文が長いと決まるのは、送れる量が足りずに残った時: 見出しで長さが分かっていれば最初から、分からなければ合計がしきい値を
    /// 超えた所で 1 回だけ。それまでの接続は表を 1 回回す駆動のまま。quiche のストリームは、ほかの応答が来るまで変えない
    #[test]
    fn b938_h3_a_body_becomes_long_past_the_threshold() {
        use crate::http3_stream::RespMsg;
        const WINDOW: u64 = 8 * 1024;
        const CHUNK: usize = 16 * 1024;
        for declared in [false, true] {
            let mut p = BlockedPair::with_limits(WINDOW, 0, Some(WINDOW));
            let (sid, other) = (p.request(), p.request());
            let mut hp = HandlerPair::new(p);
            let (_req_rx, tx) = hp.stream(sid);
            tx.side()
                .declare_length(if declared { LONG_BODY + 1 } else { LONG_BODY });
            let head = RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            };
            assert!(tx.try_send(head).is_ok());
            let mut queued = 0;
            while !hp.h.proxy_streams[&sid].in_turn {
                assert_eq!(
                    (hp.h.prio_levels.bits, hp.h.urgency_drives),
                    (0, 0),
                    "a short body left the single pass ({queued} bytes)"
                );
                if !hp.h.proxy_streams[&sid].body_pending.is_some() {
                    assert!(queued <= LONG_BODY as usize, "{queued} bytes are not long");
                    let body = Bytes::from(vec![b'r'; CHUNK]);
                    assert!(tx.try_send(RespMsg::Body(body)).is_ok());
                    queued += CHUNK;
                }
                hp.turn();
                hp.pump();
                hp.read_body(sid);
            }
            let expected = if declared {
                CHUNK
            } else {
                LONG_BODY as usize + CHUNK
            };
            assert_eq!(queued, expected, "declared = {declared}");
            assert_ne!(hp.h.prio_levels.bits & PRIO_LONG, 0);
            hp.turn();
            assert!(hp.h.proxy_streams[&sid].unshared, "changed without a peer");
            let (_other_rx, _other_tx) = hp.stream(other);
            hp.turn();
            assert!(!hp.h.proxy_streams[&sid].unshared);
            // 終われば、表を 1 回回す駆動へ戻る
            drop(tx);
            for _ in 0..20 {
                hp.turn();
                hp.pump();
                hp.read_body(sid);
            }
            let ps = hp.h.remove_proxy_stream(sid);
            assert!(ps.is_none_or(|ps| ps.resp_fin_sent));
            assert_eq!(hp.h.prio_levels.bits, 0);
        }
    }

    /// 大きいファイルの短い範囲は、長い本文の列の先頭で送る。信号が届けば、ほかのファイルと同じ順にする。incremental でない
    /// 信号の届いた中継は列を抜け、incremental の信号で戻る
    #[cfg(unix)]
    #[test]
    fn b938_h3_order_of_the_long_bodies() {
        use crate::http3_stream::RespMsg;
        const WINDOW: u64 = 4 * 1024;
        let file = b938_file(1 << 20);
        let mut p = BlockedPair::with_limits(WINDOW, 0, Some(WINDOW));
        let ids: Vec<u64> = (0..5).map(|_| p.request()).collect();
        let mut hp = HandlerPair::new(p);
        let (_req_rx, relay_tx) = hp.stream(ids[0]);
        let head = RespMsg::Head {
            status: 200,
            headers: Vec::new(),
            own_server: false,
        };
        assert!(relay_tx.try_send(head).is_ok());
        for (&sid, len) in ids[1..].iter().zip([1 << 20, 10_000, 1 << 20, 20_000]) {
            f408_respond(&mut hp, sid, &file, 0, len);
        }
        // 見出しだけを送る
        hp.turn();
        let mut order = hp.h.prio_levels.long.order();
        order[..2].sort_unstable();
        order[2..].sort_unstable();
        assert_eq!(order, [ids[2], ids[4], ids[1], ids[3]]);
        let update = |hp: &mut HandlerPair, sid, u, i| {
            hp.ch3
                .send_priority_update_for_request(&mut hp.client, sid, &h3::Priority::new(u, i))
                .unwrap();
            hp.deliver_client();
            hp.h.process_h3_events().unwrap();
            hp.h.prio_levels.long.order()
        };
        let order = update(&mut hp, ids[2], 3, false);
        assert_eq!((order[0], order[3]), (ids[4], ids[2]), "{order:?}");
        // 枠の残りより長い中継
        let body = Bytes::from(vec![b'r'; 1 << 20]);
        assert!(relay_tx.try_send(RespMsg::Body(body)).is_ok());
        hp.turn();
        assert!(hp.h.prio_levels.long.order().contains(&ids[0]));
        let order = update(&mut hp, ids[0], 3, false);
        assert!(!order.contains(&ids[0]), "{order:?}");
        assert!(!hp.h.proxy_streams[&ids[0]].in_turn);
        let order = update(&mut hp, ids[0], 3, true);
        assert_eq!(order.last(), Some(&ids[0]), "{order:?}");
        for sid in ids {
            assert!(hp.h.remove_proxy_stream(sid).is_some());
        }
        assert_eq!(hp.h.prio_levels.bits, 0);
        assert!(hp.h.prio_levels.long.order().is_empty());
    }

    /// ファイルが 1 回の駆動の読み量の予算（`LongRound::budget`）を使い切っても、後の urgency の回の長い中継は、応答の送りも
    /// 要求の本文の受け渡しも止まらない（予算はファイルだけが減らす。B-938）
    #[cfg(unix)]
    #[test]
    fn b938_h3_file_budget_does_not_stop_a_long_relay() {
        use crate::http3_stream::{RespMsg, TryRecv};
        use crate::runtime::io::chunk_reads::AllOffloaded;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            const UNIT: usize = crate::file_reads::PULL_UNIT;
            // どのファイルも offload で読ませる（読みを出す駆動と、塊を送る駆動が、どの OS でも分かれる）
            let _all = AllOffloaded::start();
            let file = b938_file(B938_LONG);
            let mut p = BlockedPair::new(40 << 20);
            let warm = p.request();
            let relay = p.request_with(b"POST", false);
            let urgent = p.request();
            let mut hp = HandlerPair::new(p);
            let head = || RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            };
            let mut got = B938Got::new();
            // 送った分を届けて ACK を返し、輻輳の窓を空ける（駆動はしない）
            let drain = |hp: &mut HandlerPair, got: &mut B938Got| {
                for _ in 0..20 {
                    b938_flight(hp, 0);
                    b938_receive(hp, got);
                }
            };
            // 先に 2 MiB を送って、輻輳の窓を広げる
            let (warm_tx, warm_rx) = crate::http3_stream::resp_channel(4);
            hp.h.insert_proxy_stream(warm, ProxyStream::new_buffered(warm_rx));
            assert!(warm_tx.try_send(head()).is_ok());
            let body = Bytes::from(vec![b'w'; 2 << 20]);
            assert!(warm_tx.try_send(RespMsg::Body(body)).is_ok());
            drop(warm_tx);
            let deadline = Instant::now() + Duration::from_secs(60);
            while !got.get(&warm).is_some_and(|g| g.1) {
                assert!(Instant::now() < deadline, "timed out: {got:?}");
                hp.turn();
                b938_flight(&mut hp, 0);
                b938_receive(&mut hp, &mut got);
            }
            // 長い中継: クライアントのストリームの窓より長い断片は、途中で止まって列に入る
            let (req_rx, relay_tx) = hp.stream(relay);
            assert!(relay_tx.try_send(head()).is_ok());
            let body = Bytes::from(vec![b'r'; 16 << 20]);
            assert!(relay_tx.try_send(RespMsg::Body(body)).is_ok());
            hp.turn();
            assert!(
                hp.h.proxy_streams[&relay].in_turn,
                "precondition: the relay is not waiting as a long body"
            );
            drain(&mut hp, &mut got);
            // 急ぐ（u=1）大きいファイル。1 回目の駆動は、見出しを送って最初の塊の読みを出す
            let (urgent_tx, urgent_rx) = crate::http3_stream::resp_channel(4);
            let mut ps = ProxyStream::new_buffered(urgent_rx);
            ps.upstream = false;
            ps.prio = h3_priority_sent(1);
            hp.h.insert_proxy_stream(urgent, ps);
            assert!(urgent_tx.try_send(head()).is_ok());
            let msg = RespMsg::File {
                file,
                start: 0,
                len: B938_LONG as u64,
            };
            assert!(urgent_tx.try_send(msg).is_ok());
            hp.turn();
            f408_settle(&hp, urgent).await;
            assert!(
                hp.h.proxy_streams[&urgent].body_pending.holds_unit(),
                "precondition: no unit was read"
            );
            drain(&mut hp, &mut got);
            hp.send_client_body(relay, b"ping", false);
            assert!(
                hp.h.conn.stream_capacity(relay).unwrap() > 2 * UNIT,
                "precondition: the send window is too small"
            );
            let sent = |hp: &HandlerPair, sid: u64| hp.h.proxy_streams[&sid].send_watch.sent;
            let (urgent_had, relay_had) = (sent(&hp, urgent), sent(&hp, relay));
            hp.turn();
            assert_eq!(
                sent(&hp, urgent) - urgent_had,
                UNIT as u64,
                "precondition: the file did not use up the budget"
            );
            assert!(
                sent(&hp, relay) > relay_had,
                "the response of the relay stopped behind the file"
            );
            assert!(
                matches!(req_rx.try_recv(), TryRecv::Item(b) if &b[..] == b"ping"),
                "the request body of the relay was not passed on"
            );
        });
    }

    /// 表を 1 回回す駆動の中で長い本文の列に入り、同じ駆動で終わったストリームは、列に残らない（B-938）
    #[cfg(unix)]
    #[test]
    fn b938_h3_a_stream_done_in_the_single_pass_leaves_the_order() {
        use crate::http3_stream::RespMsg;
        // 4 KiB を超える断片が途中で止まる、ストリームの窓
        let mut p = BlockedPair::with_stream_window(1 << 20, 0, None, 4 * 1024);
        let ids = [p.request(), p.request()];
        let mut hp = HandlerPair::new(p);
        let mut txs = HashMap::new();
        for sid in ids {
            let (tx, rx) = crate::http3_stream::resp_channel(4);
            hp.h.insert_proxy_stream(sid, ProxyStream::new_buffered(rx));
            let head = RespMsg::Head {
                status: 200,
                headers: Vec::new(),
                own_server: false,
            };
            assert!(tx.try_send(head).is_ok());
            txs.insert(sid, tx);
        }
        // 表を回す順の先のストリームが列に入って印を立て、後のストリームは列に入った後、同じ駆動で終わる
        let order: Vec<u64> = hp.h.proxy_streams.keys().copied().collect();
        let (stays, ends) = (order[0], order[1]);
        let long = Bytes::from(vec![b'r'; 2 * LONG_BODY as usize]);
        assert!(txs[&stays].try_send(RespMsg::Body(long)).is_ok());
        hp.h.proxy_streams.get_mut(&ends).unwrap().send_watch.sent = LONG_BODY + 1;
        let tx = txs.remove(&ends).unwrap();
        for _ in 0..2 {
            let part = Bytes::from_static(b"end");
            assert!(tx.try_send(RespMsg::Body(part)).is_ok());
        }
        drop(tx);
        hp.turn();
        assert_eq!(hp.h.urgency_drives, 0, "precondition: not the single pass");
        assert!(
            !hp.h.proxy_streams.contains_key(&ends),
            "precondition: the stream is not done"
        );
        assert_eq!(hp.h.prio_levels.long.order(), [stays]);
        assert_eq!(hp.h.prio_levels.long.others(), 1);
    }

    /// `sid` で 2 MiB を送って、輻輳の窓を広げる（送り終えて、表から外れる）
    #[cfg(unix)]
    fn b938_widen_window(hp: &mut HandlerPair, sid: u64, got: &mut B938Got) {
        use crate::http3_stream::RespMsg;
        let tx = b934_head(hp, sid, H3_PRIORITY_DEFAULT);
        let body = Bytes::from(vec![b'w'; 2 << 20]);
        assert!(tx.try_send(RespMsg::Body(body)).is_ok());
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(60);
        while !got.get(&sid).is_some_and(|g| g.1) {
            assert!(Instant::now() < deadline, "timed out: {got:?}");
            hp.turn();
            b938_flight(hp, 0);
            b938_receive(hp, got);
        }
        assert!(!hp.h.proxy_streams.contains_key(&sid));
    }

    /// 送った分を届けて ACK を返し、輻輳の窓を空ける（駆動はしない）。次の駆動が 2 塊より多く送れることを確かめる
    #[cfg(unix)]
    fn b938_drain(hp: &mut HandlerPair, sid: u64, got: &mut B938Got) {
        for _ in 0..20 {
            b938_flight(hp, 0);
            b938_receive(hp, got);
        }
        assert!(
            hp.h.conn.stream_capacity(sid).unwrap() > 2 * crate::file_reads::PULL_UNIT,
            "precondition: the send window is too small"
        );
    }

    /// ファイルだけの列は、読み量の予算を使い切った駆動で残りを見ない: 後ろのファイルは 1 バイトも進まず、順番は、送った
    /// 1 本が後ろへ回るだけ。表を引かないことは、列に残したまま表から外したストリームが、列から捨てられないことで見る（B-938）
    #[cfg(unix)]
    #[test]
    fn b938_h3_files_only_stop_at_the_budget() {
        use crate::runtime::io::chunk_reads::AllOffloaded;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            const UNIT: u64 = crate::file_reads::PULL_UNIT as u64;
            let _all = AllOffloaded::start();
            let file = b938_file(B938_LONG);
            let mut p = BlockedPair::new(40 << 20);
            let warm = p.request();
            let ids = [p.request(), p.request(), p.request()];
            let mut hp = HandlerPair::new(p);
            let mut got = B938Got::new();
            b938_widen_window(&mut hp, warm, &mut got);
            for sid in ids {
                f408_respond(&mut hp, sid, &file, 0, B938_LONG as u64);
            }
            // 見出しと、列の先頭の 2 本の読み
            hp.turn();
            hp.turn();
            let order = hp.h.prio_levels.long.order();
            let &[first, second, third] = &order[..] else {
                panic!("precondition: {order:?}");
            };
            for sid in [first, second] {
                f408_settle(&hp, sid).await;
                assert!(
                    hp.h.proxy_streams[&sid].body_pending.holds_unit(),
                    "precondition: no unit was read"
                );
            }
            b938_drain(&mut hp, first, &mut got);
            let sent = |hp: &HandlerPair, sid: u64| hp.h.proxy_streams[&sid].send_watch.sent;
            let (first_had, second_had) = (sent(&hp, first), sent(&hp, second));
            // 表を引けば捨てられる要素
            assert!(hp.h.proxy_streams.remove(&third).is_some());
            hp.turn();
            assert_eq!(
                sent(&hp, first) - first_had,
                UNIT,
                "precondition: the first file did not use up the budget"
            );
            assert_eq!(sent(&hp, second), second_had);
            assert_eq!(
                hp.h.prio_levels.long.order(),
                [second, third, first],
                "the files behind the budget were looked up"
            );
            assert_eq!(hp.h.prio_levels.long.others(), 0);
        });
    }

    /// ファイルでない長い本文が列に在れば、予算を使い切った後も駆動し、ファイルは表を引かずに飛ばして順番を保つ。数えは、
    /// ストリームを表から外すと戻る（B-938）
    #[cfg(unix)]
    #[test]
    fn b938_h3_files_behind_the_budget_are_skipped_around_a_relay() {
        use crate::http3_stream::RespMsg;
        use crate::runtime::io::chunk_reads::AllOffloaded;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            const UNIT: u64 = crate::file_reads::PULL_UNIT as u64;
            const PART: u64 = 4 * 1024;
            let _all = AllOffloaded::start();
            let file = b938_file(B938_LONG);
            let mut p = BlockedPair::new(40 << 20);
            let warm = p.request();
            let relay = p.request();
            let ids = [p.request(), p.request(), p.request()];
            let mut hp = HandlerPair::new(p);
            let mut got = B938Got::new();
            b938_widen_window(&mut hp, warm, &mut got);
            // 中継を先に列へ入れる（送る量は、渡す断片の大きさで決める）
            let tx = b934_head(&mut hp, relay, H3_PRIORITY_DEFAULT);
            let ps = hp.h.proxy_streams.get_mut(&relay).unwrap();
            hp.h.prio_levels.take_turns(relay, ps);
            let part = || RespMsg::Body(Bytes::from(vec![b'r'; PART as usize]));
            for sid in ids {
                f408_respond(&mut hp, sid, &file, 0, B938_LONG as u64);
            }
            hp.turn();
            hp.turn();
            let order = hp.h.prio_levels.long.order();
            let &[head, first, second, third] = &order[..] else {
                panic!("precondition: {order:?}");
            };
            assert_eq!(head, relay, "precondition: the relay is not first");
            assert_eq!(hp.h.prio_levels.long.others(), 1);
            for sid in [first, second] {
                f408_settle(&hp, sid).await;
                assert!(
                    hp.h.proxy_streams[&sid].body_pending.holds_unit(),
                    "precondition: no unit was read"
                );
            }
            b938_drain(&mut hp, first, &mut got);
            let sent = |hp: &HandlerPair, sid: u64| hp.h.proxy_streams[&sid].send_watch.sent;
            let had = [sent(&hp, relay), sent(&hp, first), sent(&hp, second)];
            // 表を引けば捨てられる要素
            assert!(hp.h.proxy_streams.remove(&third).is_some());
            assert!(tx.try_send(part()).is_ok());
            hp.turn();
            assert_eq!(sent(&hp, relay) - had[0], PART);
            assert_eq!(sent(&hp, first) - had[1], UNIT);
            assert_eq!(sent(&hp, second), had[2]);
            assert_eq!(
                hp.h.prio_levels.long.order(),
                [first, second, third, relay],
                "the files behind the budget were looked up"
            );
            // 予算を使い切ったファイルより後ろの中継も進む
            b938_drain(&mut hp, second, &mut got);
            let had = [sent(&hp, relay), sent(&hp, second)];
            assert!(tx.try_send(part()).is_ok());
            hp.turn();
            assert_eq!(sent(&hp, second) - had[1], UNIT);
            assert_eq!(sent(&hp, relay) - had[0], PART);
            assert_eq!(
                hp.h.prio_levels.long.order(),
                [first, third, relay, second],
                "the files behind the budget were looked up"
            );
            for sid in [relay, first, second, third] {
                let _ = hp.h.remove_proxy_stream(sid);
            }
            assert!(hp.h.prio_levels.long.order().is_empty());
            assert_eq!(hp.h.prio_levels.long.others(), 0);
            assert_eq!(hp.h.prio_levels.bits, 0);
        });
    }
}

//! 待ち受け（リスナー）1 個のワーカー群を起動する（F-260）
//!
//! `entry.rs` は正規化したリスナーの列（`config::ListenerSpec`）を順に渡すだけにし、TCP のリスナー（TLS・平文）と
//! HTTP/3 のリスナーのワーカーの起動はここにまとめる。リスナーごとに `threads` 本のスレッドを持つ作り（今までの
//! `[server] listen`・`listen_cleartext` と同じ）で、暗黙のリスナー 2 個の設定は今までと同じスレッド数・同じ経路になる。

use crate::metrics::*;
use crate::system::*;

use crate::config::{
    drain_connections, ListenerSpec, ReuseportBalancing, CURRENT_CONNECTIONS, SHUTDOWN_FLAG,
};
use crate::runtime::tcp::{TcpListener, TcpStream};
use crate::runtime::time::timeout_tick;
use crate::server::create_listener;
use ftlog::{debug, error, info, warn};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// TLS のアクセプタ（kTLS の有無でビルドごとに 1 つ）
#[cfg(veil_ktls)]
pub(crate) type TlsAcceptor = crate::ktls_rustls::RustlsAcceptor;
/// TLS のアクセプタ（kTLS の有無でビルドごとに 1 つ）
#[cfg(not(veil_ktls))]
pub(crate) type TlsAcceptor = crate::simple_tls::SimpleTlsAcceptor;

/// I/O ワーカースレッド（per-core io_uring executor）を 8MB スタックで起動する。
///
/// `std::thread::spawn` の既定スタックは 2MB と小さく、接続ハンドラの async future は
/// 深いネスト（TLS read/write → HTTP/2 フレーム処理 → ストリーミング転送 → 応答リレー）で
/// 大きくなり得る。spawn 時に future はスタック上で構築されてからボックス化されるため、
/// 既定 2MB では大きな接続でスタックオーバーフローし得る。十分なスタックを確保して防ぐ。
fn spawn_worker_thread<F>(f: F) -> thread::JoinHandle<()>
where
    F: FnOnce() + Send + 'static,
{
    thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            // F-361: このスレッドは静的配信のキャッシュの索引を持つ（データプレーンのワーカーだけ）
            #[cfg(feature = "cache")]
            crate::cache::local::enter_worker();
            f()
        })
        .expect("failed to spawn I/O worker thread")
}

// ====================
// F-164: TCP / UDS 共通のワーカーリスナー取得
// ====================

/// リスナーのワーカーがそれぞれ自分専用の `runtime::TcpListener` を得る手段（F-164）。
///
/// - TCP: 起動のスレッドが特権の降格の前に、ワーカーの順に `SO_REUSEPORT` で bind・listen したリスナー
///   （[`bind_tcp_workers`]）を 1 本ずつ受け取る（B-507。降格の後では 1024 未満のポートを開けない）。
/// - UDS（`cfg(unix)` のみ）: AF_UNIX に `SO_REUSEPORT` は無いため、ワーカー spawn 前に
///   `server::bind_unix_listener` で 1 度だけ bind し、各ワーカーはその fd を
///   `dup(2)` して使う（カーネルが accept を分散する）。ソケットのファイルの持ち主を降格後の利用者に
///   するため、こちらは降格の後に bind する。
enum WorkerListenerSource {
    /// ワーカーの順に並んだ bind 済みのリスナー（添字 = reuseport グループの添字）
    Tcp(Vec<TcpListener>),
    #[cfg(unix)]
    Unix(Arc<crate::server::OwnedListenerFd>),
}

/// ワーカー 1 本に渡すリスナー
enum WorkerListener {
    /// 起動のスレッドが作った TCP のリスナー
    Bound(TcpListener),
    /// ワーカーが `dup(2)` して使う UDS のリスナー
    #[cfg(unix)]
    Unix(Arc<crate::server::OwnedListenerFd>),
}

impl WorkerListenerSource {
    /// `ListenAddr` から、ワーカー spawn 前の準備（UDS の場合は bind）まで済ませて作る。
    /// `unix_socket_permissions` はリスナーの UDS のパーミッション（8 進数表記の文字列）。
    /// `bound` は TCP のリスナーの bind 済みのソケット（[`bind_tcp_workers`] の結果。UDS では空）。
    fn prepare(
        addr: &crate::listen_addr::ListenAddr,
        #[cfg_attr(not(unix), allow(unused_variables))] unix_socket_permissions: &str,
        bound: Vec<TcpListener>,
        workers: usize,
    ) -> std::io::Result<Self> {
        match addr {
            crate::listen_addr::ListenAddr::Tcp(_) => {
                // 起動の配線の誤りを黙って縮退させない（ワーカーの数だけ bind 済みのはず）
                if bound.len() != workers {
                    return Err(std::io::Error::other(format!(
                        "{} listening sockets were prepared for {} workers",
                        bound.len(),
                        workers
                    )));
                }
                Ok(Self::Tcp(bound))
            }
            #[cfg(unix)]
            crate::listen_addr::ListenAddr::Unix(path) => {
                let mode = crate::config::parse_unix_socket_permissions(unix_socket_permissions)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
                let fd = crate::server::bind_unix_listener(path, mode)?;
                Ok(Self::Unix(Arc::new(fd)))
            }
        }
    }

    /// UDS の場合、bind したソケットファイルのパスを返す（グレースフルシャットダウン時の
    /// unlink 用）。
    #[cfg(unix)]
    fn unix_socket_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::Tcp(_) => None,
            Self::Unix(fd) => Some(fd.path()),
        }
    }

    /// ワーカーごとのリスナーの列にする（添字 = ワーカーの番号）。`workers` は UDS（`cfg(unix)`）だけが使う
    /// （TCP は bind 済みの列の長さがワーカーの数）
    fn into_workers(
        self,
        #[cfg_attr(not(unix), allow(unused_variables))] workers: usize,
    ) -> Vec<WorkerListener> {
        match self {
            Self::Tcp(bound) => bound.into_iter().map(WorkerListener::Bound).collect(),
            #[cfg(unix)]
            Self::Unix(fd) => (0..workers)
                .map(|_| WorkerListener::Unix(Arc::clone(&fd)))
                .collect(),
        }
    }
}

impl WorkerListener {
    /// このワーカー専用の `runtime::TcpListener` にする（UDS は共有の fd を複製する）。
    fn obtain(self) -> std::io::Result<TcpListener> {
        match self {
            Self::Bound(listener) => Ok(listener),
            #[cfg(unix)]
            Self::Unix(fd) => fd.dup_listener(),
        }
    }
}

/// TCP のリスナー 1 個の `workers` 本のソケットを、ワーカーの順に bind・listen する（B-507）。
///
/// 起動のスレッドが特権の降格の前に呼ぶ（root で起動して降格する構成でも 1024 未満のポートを開ける。
/// reuseport のグループの持ち主も降格の前の利用者になる）。ワーカーの順に作るので、グループの添字と
/// ワーカーの番号が一致する（接続の集約の前提。F-303）。1 本でも失敗したら、作った分を閉じてエラーを返す
/// （一部のワーカーだけで黙って動かさない）。UDS のリスナーは降格の後に bind するので空を返す。
pub(crate) fn bind_tcp_workers(
    spec: &ListenerSpec,
    workers: usize,
    balancing: ReuseportBalancing,
) -> std::io::Result<Vec<TcpListener>> {
    let addr = match &spec.addr {
        crate::listen_addr::ListenAddr::Tcp(addr) => *addr,
        #[cfg(unix)]
        crate::listen_addr::ListenAddr::Unix(_) => return Ok(Vec::new()),
    };
    let mut listeners = Vec::with_capacity(workers);
    for thread_id in 0..workers {
        listeners.push(create_listener(addr, balancing, workers, thread_id)?);
    }
    Ok(listeners)
}

/// 全リスナーのワーカーで共有する起動時の値
#[derive(Clone)]
pub(crate) struct WorkerEnv {
    /// CPU アフィニティのコア（リスナーごとに先頭のコアから割り当てる。今までと同じ）
    pub core_ids: Option<Vec<core_affinity::CoreId>>,
    /// 接続を負荷に見合う本数のワーカーへ集約する（Linux の TCP リスナーのみ。F-303・B-363）
    #[cfg(target_os = "linux")]
    pub concentrate_connections: bool,
    /// 同時接続数の上限（プロセス全体。0 = 無制限）
    pub max_conn: usize,
    /// capability mode・pledge・sandbox_init のバリア（bind を終えたワーカーの数。B-163）
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "macos"))]
    pub listeners_ready: Arc<std::sync::atomic::AtomicUsize>,
}

impl WorkerEnv {
    fn core_for(&self, thread_id: usize) -> Option<core_affinity::CoreId> {
        // コア数よりスレッド数が多い場合はモジュロ演算でラップアラウンド
        self.core_ids
            .as_ref()
            .filter(|ids| !ids.is_empty())
            .map(|ids| ids[thread_id % ids.len()])
    }
}

/// `[performance] cpu_affinity` に従って、ワーカーを固定する CPU の一覧を返す（固定しないなら `None`。F-310）。
/// ワーカー i は `ids[i % ids.len()]` に固定する
pub(crate) fn worker_core_ids(
    affinity: crate::config::CpuAffinity,
) -> Option<Vec<core_affinity::CoreId>> {
    match affinity {
        crate::config::CpuAffinity::Off => None,
        crate::config::CpuAffinity::Cores => {
            core_affinity::get_core_ids().filter(|ids| !ids.is_empty())
        }
    }
}

/// 起動時に CPU の固定の方針を記録する（F-310）
pub(crate) fn log_cpu_affinity(
    label: &str,
    affinity: crate::config::CpuAffinity,
    core_ids: Option<&[core_affinity::CoreId]>,
    workers: usize,
) {
    match (core_ids, affinity) {
        (Some(ids), _) => info!(
            "{}CPU Affinity: {} cores available, pinning {} worker threads",
            label,
            ids.len(),
            workers
        ),
        (None, crate::config::CpuAffinity::Cores) => warn!(
            "{}CPU Affinity: could not detect core IDs, workers will not be pinned",
            label
        ),
        (None, crate::config::CpuAffinity::Off) => {
            info!("{}CPU Affinity: workers are not pinned to CPU cores", label)
        }
    }
}

/// スレッド開始直後にCPUアフィニティを設定する。
/// これによりL1/L2キャッシュミスを削減し、レイテンシのジッターを安定化
pub(crate) fn pin_to_core(label: &str, thread_id: usize, core: Option<core_affinity::CoreId>) {
    if let Some(core_id) = core {
        if core_affinity::set_for_current(core_id) {
            info!("[{} {}] Pinned to CPU core {:?}", label, thread_id, core_id);
        } else if cfg!(target_os = "macos") {
            // B-328: macOS（Apple silicon）は thread_policy_set のアフィニティに対応せず毎回失敗する。
            // 起動のたびにワーカーの数だけ WARN を出さない（ピン留め無しで動くのは仕様）。
            debug!(
                "[{} {}] CPU pinning is not supported on this platform, running unpinned",
                label, thread_id
            );
        } else {
            warn!(
                "[{} {}] Failed to pin to CPU core {:?}, running unpinned",
                label, thread_id, core_id
            );
        }
    }
}

/// 待ち受けを用意し終えた TCP のリスナー 1 個（TLS か平文）。[`prepare_tcp_listener`] が作り、
/// [`spawn_tcp_listener`] がワーカーへ配る（B-560）。落とすと待ち受けを閉じる（UDS のソケットファイルは消さない。
/// 消すのは、パス〈[`PreparedListener::unix_socket_path`]〉を控えた起動の側）。
pub(crate) struct PreparedListener {
    source: WorkerListenerSource,
}

impl PreparedListener {
    /// UDS なら、bind したソケットファイルのパス（停止・起動の失敗のときに消す。F-164）
    #[cfg(unix)]
    pub(crate) fn unix_socket_path(&self) -> Option<&std::path::Path> {
        self.source.unix_socket_path()
    }
}

/// TCP のリスナー 1 個（TLS か平文）の待ち受けを、ワーカーを起動する前に用意する（B-560）。
///
/// `bound` は [`bind_tcp_workers`] が作った bind 済みのソケット（UDS では空）。TCP はそれを受け取るだけで、UDS は
/// ここで `server::bind_unix_listener` で 1 度だけ bind する（F-164。AF_UNIX には SO_REUSEPORT が無い）。ソケットの
/// ファイルの持ち主を降格後の利用者にするため、特権の降格の後に呼ぶ（B-507）。
///
/// 起動のスレッドは全リスナーをこれで用意してから最初のワーカーを起動する（[`spawn_tcp_listener`] は失敗しない）。
/// 以前は [`spawn_tcp_listener`] の中でリスナーごとに UDS を bind していたので、後ろのリスナーの bind に失敗すると、
/// 前のリスナーのワーカーが動いたまま起動が止まった（ライブラリでは `Err` の後も要求に答えた）。
pub(crate) fn prepare_tcp_listener(
    spec: &ListenerSpec,
    workers: usize,
    bound: Vec<TcpListener>,
) -> std::io::Result<PreparedListener> {
    // 平文のリスナーは http2 feature が要る（設定の検証で止めている。UDS を bind する前に断る）
    #[cfg(not(feature = "http2"))]
    if !spec.tls {
        return Err(std::io::Error::other(
            "plaintext listeners need a build with the http2 feature",
        ));
    }
    let source =
        WorkerListenerSource::prepare(&spec.addr, &spec.unix_socket_permissions, bound, workers)?;
    Ok(PreparedListener { source })
}

/// TCP のリスナー 1 個（TLS か平文）の `workers` 本のワーカーを、[`prepare_tcp_listener`] で用意した待ち受けで起動する。
/// 失敗しない（起動を止め得る準備は全部 [`prepare_tcp_listener`] で済ませてある。B-560）。
///
/// `id` はリスナーの id（`RuntimeConfig::cleartext` の添字）。`acceptor` は TLS のリスナーのとき
/// （そのリスナーの ALPN のプロファイルのもの）。
pub(crate) fn spawn_tcp_listener(
    id: usize,
    spec: &ListenerSpec,
    workers: usize,
    prepared: PreparedListener,
    acceptor: Option<TlsAcceptor>,
    env: &WorkerEnv,
    handles: &mut Vec<thread::JoinHandle<()>>,
) {
    let source = prepared.source;
    info!("{}", spec.describe(workers));
    let label: Arc<str> = Arc::from(spec.name.as_str());
    match acceptor {
        Some(acceptor) => spawn_workers(
            &label,
            None,
            workers,
            source,
            env,
            handles,
            move |stream: TcpStream, peer_addr: SocketAddr| {
                // handle_connection 内で CURRENT_CONFIG から最新の設定を取得
                // これによりホットリロード時に新しい設定が即座に反映される
                crate::proxy::handle_connection(stream, acceptor.clone(), peer_addr)
            },
        ),
        None => {
            #[cfg(feature = "http2")]
            spawn_workers(
                &label,
                Some(id),
                workers,
                source,
                env,
                handles,
                move |stream: TcpStream, peer_addr: SocketAddr| {
                    serve_cleartext(stream, peer_addr, id)
                },
            );
            // 平文のリスナーは http2 feature が要る（`prepare_tcp_listener` が断るので、ここへは来ない）
            #[cfg(not(feature = "http2"))]
            {
                let _ = (id, source);
                unreachable!("plaintext listeners are refused before the workers start");
            }
        }
    }
}

/// `workers` 本のワーカーを起動する。`serve` は受理した 1 接続を処理する Future を作る
/// （リスナーの種類ごとに単相化されるので、TLS と平文の経路はそれぞれ今までと同じ型の Future になる）。
/// `cleartext` は平文のリスナーの id（TLS なら `None`）。
fn spawn_workers<S, Fut>(
    label: &Arc<str>,
    cleartext: Option<usize>,
    workers: usize,
    source: WorkerListenerSource,
    env: &WorkerEnv,
    handles: &mut Vec<thread::JoinHandle<()>>,
    serve: S,
) where
    S: Fn(TcpStream, SocketAddr) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    // Linux の TCP リスナーは接続を負荷に見合う本数のワーカーへ集約する（UDS は SO_REUSEPORT が無い。F-303）
    #[cfg(target_os = "linux")]
    let active_set = match &source {
        WorkerListenerSource::Tcp(bound) if env.concentrate_connections => {
            let set = crate::active_workers::ActiveSet::new(label, workers);
            // グループの全部のソケットはワーカーの順に作ってある（`bind_tcp_workers`）。先頭のソケットで
            // グループへ振り分けを付ける（F-303。ワーカーを起こす前に 1 回）
            if let (Some(set), Some(first)) = (set, bound.first()) {
                use crate::runtime::handle::AsRawFd as _;
                set.register_group(first.as_raw_fd());
            }
            set
        }
        _ => None,
    };
    for (thread_id, worker_listener) in source.into_workers(workers).into_iter().enumerate() {
        let serve = serve.clone();
        let label = label.clone();
        let max_conn = env.max_conn;
        let assigned_core = env.core_for(thread_id);
        #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "macos"))]
        let listeners_ready = Arc::clone(&env.listeners_ready);

        let handle = spawn_worker_thread(move || {
            pin_to_core(&label, thread_id, assigned_core);

            crate::runtime::block_on(async move {
                // TCP は起動のスレッドが bind 済み（B-507）。ここで失敗し得るのは UDS の fd の複製だけ
                let listener = match worker_listener.obtain() {
                    Ok(l) => l,
                    Err(e) => {
                        error!("[{} {}] Bind error: {}", label, thread_id, e);
                        return;
                    }
                };
                // アクティブセットはグループの先頭の N 本（F-303。添字 = ワーカーの番号）
                #[cfg(target_os = "linux")]
                if let Some(set) = active_set {
                    set.attach_current_worker(thread_id);
                }
                // capability mode・pledge・sandbox_init のバリア: リスナーを受け取ったことを通知（コールドパス。B-163）
                #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "macos"))]
                listeners_ready.fetch_add(1, std::sync::atomic::Ordering::Release);

                info!("[{} {}] Worker started", label, thread_id);
                // F-267: ライブラリの `App::on_worker_start`（登録が無ければ空の確認だけ）
                #[cfg(feature = "handler")]
                crate::api::app::run_worker_start(&label, thread_id);
                crate::upstream::keep_worker_instances(cleartext);

                // F-46: 接続ハンドラの型付きタスクプール（spawn ごとの Box 確保を排除）
                let conn_pool = crate::runtime::TaskPool::new();
                let mut backoff = AcceptBackoff::new();
                // B-475: 停止の確認のために 1 秒で待ちを区切っても、受理の要求は取り消さずに次の周回へ持ち越す。
                // io_uring では取り消しとカーネルの受理が行き違うと、受理済みの接続を Accept の後始末が閉じていた
                // （区切りの直後に来た接続が応答無しで切られる）。ワーカーにつき 1 回の確保（停止の後に落とすため Box）
                let mut accept = Box::pin(listener.accept());

                loop {
                    // Shutdown チェック
                    if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                        info!("[{} {}] Shutting down...", label, thread_id);
                        break;
                    }

                    // タイムアウト付きaccept（Graceful Shutdown対応）
                    let accept_result = timeout_tick(Duration::from_secs(1), accept.as_mut()).await;
                    if accept_result.is_ok() {
                        // 終わった受理の次を用意する（提出は次に poll したとき）
                        accept.set(listener.accept());
                    }

                    let (stream, peer_addr) = match accept_result {
                        Ok(Ok(s)) => {
                            backoff.on_success();
                            s
                        }
                        Ok(Err(e)) => {
                            // B-181: すぐに accept し直さない（fd の上限で空回りして接続が進まない）
                            backoff.on_error(&e, &label, thread_id).await;
                            continue;
                        }
                        Err(_) => {
                            // タイムアウト - ループを継続してshutdownチェック。
                            // F-183: アイドル点でアロケータに空き領域を OS へ返させる。
                            crate::alloc_tune::idle_tick();
                            // F-321: リロードの後の古いルートの値を手放す
                            crate::upstream::release_stale_worker_routes();
                            crate::upstream::keep_worker_instances(cleartext);
                            continue;
                        }
                    };

                    // F-155: 1 周回で受理した接続数のローカルカウンタ。
                    // バッチ内で spawn したタスクはまだ `ConnectionGuard::new()` を
                    // 実行していない可能性があるため（spawn 直後はまだ poll されて
                    // いない）、`CURRENT_CONNECTIONS` のロード値だけでは同一バッチ内で
                    // 受理済みの分を勘定できない。`CURRENT_CONNECTIONS.load(..) +
                    // batch_accepted` で判定することで、バッチ受理中に同時接続数
                    // 上限を一時的に超えるのを防ぐ。
                    let mut batch_accepted: usize = 0;

                    // 1 件受理した接続の検証・処理ロジック（1 件目・バッチ内の残りで
                    // 共通のため、ローカルクロージャへまとめる）。
                    let mut handle_accepted = |stream: TcpStream, peer_addr: SocketAddr| {
                        // F-35: 最前線 IP ブロックリスト。ブロック対象 IP は TLS
                        // ハンドシェイク・プロトコル検出の前に切断する（stream は drop で閉じられる）。
                        if crate::config::is_ip_blocked(peer_addr.ip()) {
                            return;
                        }

                        // 同時接続数制限チェック（上の doc コメント参照）。
                        if max_conn > 0 {
                            let current =
                                CURRENT_CONNECTIONS.load(Ordering::Relaxed) + batch_accepted;
                            if current >= max_conn {
                                warn!(
                                    "[{} {}] Connection limit reached ({}/{}), rejecting connection from {}",
                                    label, thread_id, current, max_conn, peer_addr
                                );
                                drop(stream);
                                return;
                            }
                        }

                        let _ = stream.set_nodelay(true);
                        batch_accepted += 1;

                        let fut = serve(stream, peer_addr);
                        // パニックキャッチ + 型付きプール（F-46）でスレッド生存とゼロ確保を両立
                        spawn_pooled_with_panic_catch(&conn_pool, async move {
                            // ConnectionGuard がスコープ内で生存している間、接続がカウントされる
                            // パニック時も Drop が呼ばれるため、カウンターの整合性が保証される
                            let _guard = ConnectionGuard::new();
                            let _ticket = crate::active_workers::ConnectionTicket::new();
                            fut.await;
                        });
                    };

                    handle_accepted(stream, peer_addr);

                    // F-155/F-156: nginx の `multi_accept` 相当。1 件目に続けて、
                    // バックログに滞留している接続を合計最大 32 件（1 件目 + 31 件）まで
                    // 一気に受理・spawn する。B-497: io_uring でも行う（`Accept` は実行器の 1 周回に
                    // 1 件しか終わらず、接続の集約〈F-303〉が一度に来た 1024 接続を少数のワーカーへ寄せると、
                    // 忙しいワーカーで最後の接続の受理が約 5 秒遅れていた。HTTP/2 の最初の応答も同じだけ遅れる）。
                    //
                    // **効果は FreeBSD の既存ハーネスでは測定できない**（平文の h2c で測定を試みた記録）:
                    // `h2c_file_plain` は h2load が keep-alive で 64 接続を張りっぱなしにするため、
                    // accept は計測開始時の 64 回しか実行されず、15 秒間のスループットにはほぼ寄与しない。
                    // 有無を変えた交互 A/B を 2 回（計 8 ラウンド）取ったところ、結果は逆転し、
                    // 8 サンプルの平均はほぼ同一だった（＝差は測定ノイズ）。本最適化が効くのは
                    // 短命接続が支配的なワークロードで、評価するにはそれ用の負荷（接続確立レート）が要る。
                    if let Err(e) = listener.accept_batch(31, &mut handle_accepted) {
                        // B-181: 資源不足は次の accept が待ち方ごと扱う（ここで毎回ログを出さない）
                        if !is_resource_exhausted(&e) {
                            error!("[{} {}] Accept error: {}", label, thread_id, e);
                        }
                    }
                }
                // 停止の後は受理しない（待っている受理を取り消す。従来と同じく排出の間は受理の要求を出さない）
                drop(accept);

                // グレースフルシャットダウン: 既存接続の完了を待機
                drain_connections(&label, thread_id).await;

                info!("[{} {}] Worker stopped", label, thread_id);
            });
            // B-118: 待ちが切れて残った接続タスクをスレッドローカルが生きているうちに破棄する
            crate::runtime::shutdown_thread();
            // F-321: ワーカーのルートの表も同じ（Backend をスレッドローカルの破棄の中で落とさない）
            crate::upstream::release_worker_routes();
        });
        handles.push(handle);
    }
}

/// 平文のリスナーで受けた 1 接続（F-200）。HTTP/1.1 と h2c をプロトコル検出で判別し、
/// そのリスナーの方針（`allow_http`・`allow_h2c`・`secure_redirect`。接続ごとに CURRENT_CONFIG を
/// リスナーの id で引く。SIGHUP で変えられる）に従う。
#[cfg(feature = "http2")]
async fn serve_cleartext(mut stream: TcpStream, peer_addr: SocketAddr, id: usize) {
    use crate::config::CURRENT_CONFIG;
    use crate::proxy::{detect_protocol_with_buffer, handle_h2c_connection, ProtocolType};
    use ftlog::debug;
    // H7: `peer_addr.ip().to_string()` のヒープ確保を排除し、TLS のワーカー
    // （`handle_connection`）と同じスタック固定長バッファ（`IpStr`）を使う。
    let client_ip = crate::http_utils::IpStr::new(peer_addr.ip());
    // H2C専用リスナーでも、プロトコル検出を実行して初期データを取得
    // これにより、クライアントがまだプリフェースを送信していない場合でも
    // 正しく処理できる
    let (protocol_type, initial_data) = detect_protocol_with_buffer(&mut stream).await;

    // F-260: 方針はリスナーの id で引く（表はリスナーの列と同じ長さ。範囲外は起こらないが既定で受ける）
    let policy = CURRENT_CONFIG
        .load()
        .cleartext
        .get(id)
        .copied()
        .unwrap_or_default();

    match protocol_type {
        ProtocolType::H2C if policy.allow_h2c => {
            handle_h2c_connection(
                stream,
                client_ip.as_str(),
                peer_addr,
                initial_data,
                policy.redirect(),
            )
            .await;
        }
        ProtocolType::H2C => {
            // allow_h2c = false: GOAWAY(PROTOCOL_ERROR) で閉じる（B-102 の作法）
            debug!(
                "[Cleartext] h2c is not allowed (allow_h2c = false), rejecting {}",
                peer_addr
            );
            crate::proxy::reject_h2c_invalid_preface(stream).await;
        }
        ProtocolType::Http11 if policy.allow_http => {
            if policy.secure_redirect {
                crate::config::handle_http_redirect(
                    stream,
                    initial_data,
                    policy.redirect_port,
                    client_ip.as_str(),
                )
                .await;
            } else {
                crate::proxy::handle_plain_http1_connection(stream, initial_data, peer_addr).await;
            }
        }
        ProtocolType::Http11 => {
            // allow_http = false: 426 を返して閉じる
            debug!(
                "[Cleartext] plaintext HTTP/1.1 is not allowed (allow_http = false), rejecting {}",
                peer_addr
            );
            crate::proxy::reject_plain_http1(stream, client_ip.as_str()).await;
        }
        ProtocolType::TLS => {
            // 平文リスナーに TLS が来た（ポートの取り違え）
            debug!(
                "[Cleartext] TLS handshake on the cleartext listener from {}, closing",
                peer_addr
            );
        }
        ProtocolType::Closed => {
            // 何も送らずに閉じた・アイドルのまま満了（TCP のヘルスチェック等。B-122）
            debug!(
                "[Cleartext] connection from {} closed before sending any data",
                peer_addr
            );
        }
        ProtocolType::Unknown => {
            // 接続ごとのログなので debug（相手が任意に発生させられる。B-122）
            debug!(
                "[Cleartext] Unknown protocol from {}, closing connection",
                peer_addr
            );
            // RFC 9113 §3.4: GOAWAY(PROTOCOL_ERROR) を返して閉じる。
            crate::proxy::reject_h2c_invalid_preface(stream).await;
        }
    }
}

/// HTTP/3 のリスナー 1 個に起動するワーカーの数。
///
/// Windows には UDP の受信を複数のソケットへ分ける仕組み（Linux の `SO_REUSEPORT`・FreeBSD の
/// `SO_REUSEPORT_LB`）が無く、同じポートへの 2 本目からの `bind` は `WSAEADDRINUSE` で失敗する（各ワーカーが
/// `ERROR` を出して止まり、起動のたびに残りの全本数ぶんのログが出ていた。B-351）。QUIC の接続の状態はワーカーの
/// 中にあるので、`SO_REUSEADDR` で重ねて受信先が定まらないようにもできない。1 本にする。
#[cfg(feature = "http3")]
fn http3_worker_count(requested: usize) -> usize {
    if cfg!(windows) {
        requested.min(1)
    } else {
        requested
    }
}

/// HTTP/3 のリスナー 1 個の全ワーカーの UDP ソケットを、ワーカーの順に続けて bind する。
///
/// B-402: 全ワーカーのソケットは、ワーカーを起こす前に続けて bind する。UDP は SO_REUSEPORT の振り分けが受信の
/// たびに掛かり（TCP は確立した接続を振り分け直さない）、グループのソケットの数が変わるとフローの振り先が変わる。
/// 以前は各ワーカーが QUIC の設定を組んでから自分で bind していたので、その間に始まった QUIC の接続は、後から
/// 加わったソケットへ続きのパケットが振り分けられ、接続を知らないワーカーに捨てられて止まった。
///
/// B-507: 起動のスレッドが特権の降格の前に呼ぶ（降格の後では 1024 未満の UDP のポートを開けない）。1 本でも
/// 失敗したら、作った分を閉じてエラーを返す（以前は残りのソケットだけで動き続けた）。
#[cfg(feature = "http3")]
pub(crate) fn bind_http3_sockets(
    spec: &ListenerSpec,
    addr: SocketAddr,
    workers: usize,
    gso_gro_enabled: bool,
) -> std::io::Result<Vec<crate::udp::QuicUdpSocket>> {
    let requested = workers;
    let workers = http3_worker_count(requested);
    if workers != requested {
        info!(
            "listener \"{}\" HTTP/3 runs one worker on this platform ({} configured): a UDP port cannot be shared between sockets here",
            spec.name, requested
        );
    }
    let mut sockets = Vec::with_capacity(workers);
    for _ in 0..workers {
        sockets.push(crate::udp::QuicUdpSocket::bind_reuseport_with_gso(
            addr,
            gso_gro_enabled,
        )?);
    }
    // B-523: グループが揃う前に届いたデータグラムを捨てる
    if sockets.len() > 1 {
        let discarded = discard_pending_datagrams(&sockets);
        if discarded > 0 {
            info!(
                "listener \"{}\" HTTP/3 {} (UDP): discarded {} datagram(s) that arrived while the worker sockets were being bound",
                spec.name, addr, discarded
            );
        }
    }
    Ok(sockets)
}

/// B-523: SO_REUSEPORT のグループへソケットを足していく間に届いたデータグラムを読み捨て、捨てた数を返す。
///
/// カーネルは、データグラムが届いた時点でグループにいるソケットの数で振り分け先を決める。グループが揃う前に届いた
/// QUIC の Initial は、その時点のソケットのワーカーが受けて応答するが、同じ接続の続きのパケットは、揃った後の数で
/// 決まる別のソケットへ届くことがあり、接続を知らないワーカーに捨てられてハンドシェイクが止まる（クライアントは
/// 時間切れまで待つ）。bind の周回は短いが、起動のスレッドが途中で止められると窓が広がり、待ち受けの TCP の
/// ポートが開いた直後に HTTP/3 で繋ぐクライアントがここに落ちる。揃う前に届いた分を捨てておけば、クライアントは
/// PTO（1 秒ほど）で Initial を送り直し、それは揃ったグループで一貫して振り分けられる。
///
/// 全部のソケットを bind した後に呼ぶ（その後に届いた分は揃ったグループで振り分けられている。捨てても送り直しに
/// なるだけ）。ソケットは非ブロッキングなので、空になれば `WouldBlock` で終わる。
#[cfg(feature = "http3")]
fn discard_pending_datagrams(sockets: &[crate::udp::QuicUdpSocket]) -> usize {
    // 呼び出し全体の上限（個数と時間）。ワーカーが多く、UDP のポートへ送り続ける相手がいても、起動を数秒単位で
    // 遅らせない（受信バッファの分を読み切れば足りる）。起動時の処理なので、周回ごとに時刻を見てよい
    const MAX_TOTAL: usize = 65_536;
    const MAX_ELAPSED: std::time::Duration = std::time::Duration::from_millis(100);
    let started = std::time::Instant::now();
    // 読み捨てるだけなので、切り詰められてよい
    let mut buf = [0u8; 2048];
    let mut discarded = 0;
    'sockets: for socket in sockets {
        let mut errors = 0;
        loop {
            if discarded >= MAX_TOTAL || started.elapsed() >= MAX_ELAPSED {
                break 'sockets;
            }
            match socket.inner().recv_from(&mut buf) {
                Ok(_) => discarded += 1,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // 切り詰めをエラーで返す OS（Windows の WSAEMSGSIZE）でも、そのデータグラムは取り除かれている。
                // エラーが重なるなら読み進められていないので打ち切る
                Err(_) => {
                    errors += 1;
                    if errors > 16 {
                        break;
                    }
                }
            }
        }
    }
    discarded
}

/// HTTP/3（QUIC/UDP）のリスナー 1 個のワーカーを、bind 済みのソケット（[`bind_http3_sockets`]）の数だけ起動し、
/// 起動した本数を返す。
///
/// TCP 側と同様に thread-per-core: 各ワーカーが SO_REUSEPORT UDP ソケットを持ち、カーネルがフロー（5-tuple）
/// 単位でパケットを分散する。QUIC 状態はワーカー内で完結する（スレッドローカルの `H3_SEND_SCRATCH` 等は
/// 「1 スレッド 1 HTTP/3 サーバ」を前提にするので、リスナーごとに別スレッドにする）。
///
/// 証明書は memfd 経由で quiche に渡す（Landlock 下でもファイルを開かない）。各ワーカーは PEM を写したら
/// `copied` を 1 進めて `Arc` を手放す（呼び出し側は全員が写し終えたのを数えてから元の PEM を消す）。
#[cfg(feature = "http3")]
#[allow(clippy::too_many_arguments)] // 理由: 起動時に 1 回だけ呼ぶ配線（リスナー・証明書・設定・共有の値）
pub(crate) fn spawn_http3_listener(
    spec: &ListenerSpec,
    addr: SocketAddr,
    sockets: Vec<crate::udp::QuicUdpSocket>,
    base: &crate::http3_server::Http3ServerConfig,
    cert_pem: &Arc<Vec<u8>>,
    key_pem: &Arc<Vec<u8>>,
    copied: &Arc<std::sync::atomic::AtomicUsize>,
    env: &WorkerEnv,
    handles: &mut Vec<thread::JoinHandle<()>>,
) -> usize {
    let label = format!("{} HTTP/3", spec.name);
    info!(
        "listener \"{}\" HTTP/3 {} (UDP) workers={}",
        spec.name,
        addr,
        sockets.len()
    );
    let spawned = sockets.len();
    for (thread_id, socket) in sockets.into_iter().enumerate() {
        let cert_pem = cert_pem.clone();
        let key_pem = key_pem.clone();
        let copied = copied.clone();
        let mut worker_h3_config = base.clone();
        let assigned_core = env.core_for(thread_id);
        let label = label.clone();

        let handle = spawn_worker_thread(move || {
            pin_to_core(&label, thread_id, assigned_core);

            // memfd経由で証明書をロード（Landlock対応）
            // 事前読み込み済みのPEMデータをmemfdに書き込み、
            // /proc/self/fd/<fd>パス経由でquicheに渡す
            //
            // セキュリティ: Vec をクローンした後、Arc を即座にドロップして
            // メインスレッドでのゼロ化を可能にする
            let cert_data = (*cert_pem).clone();
            let key_data = (*key_pem).clone();

            // Arc 参照を即座にドロップ（参照カウントを減らす）してから写し終えたことを知らせる
            drop(cert_pem);
            drop(key_pem);
            copied.fetch_add(1, Ordering::Release);

            worker_h3_config.cert_path = String::new(); // memfd使用時は不要
            worker_h3_config.key_path = String::new(); // memfd使用時は不要
            worker_h3_config.cert_pem = Some(cert_data);
            worker_h3_config.key_pem = Some(key_data);

            info!("[{} {}] Starting...", label, thread_id);

            if let Err(e) = crate::http3_server::run_http3_server(addr, socket, worker_h3_config) {
                error!("[{} {}] Server error: {}", label, thread_id, e);
            }

            info!("[{} {}] Stopped", label, thread_id);
        });
        handles.push(handle);
    }
    spawned
}

// B-181: accept の失敗の後の待ち方。
//
// fd の上限（EMFILE・ENFILE）やカーネルのメモリ不足（ENOBUFS・ENOMEM）では、バックログに接続が残る
// 限りリスナーは読み取り可能のままなので、すぐに accept し直すと失敗し続ける。reactor では
// `Accept::poll` が Pending を返さずにループが回り続け、同じワーカーの接続（閉じる処理を含む）が
// 一切進まず、fd も空かない（OpenBSD の上限 1024 で 1000 本のアップグレード接続の E2E が固まった）。
// nginx と同じく、資源不足のときは受理を短く止めてワーカーの他のタスクを進める。ログは
// 資源不足が始まったときに 1 回だけ出す（受理に成功したら戻す）。
pub(crate) struct AcceptBackoff {
    exhausted: bool,
}

impl AcceptBackoff {
    pub(crate) const PAUSE: Duration = Duration::from_millis(100);

    pub(crate) fn new() -> Self {
        Self { exhausted: false }
    }

    /// 受理に成功した（次の資源不足をまた記録する）。
    #[inline]
    pub(crate) fn on_success(&mut self) {
        self.exhausted = false;
    }

    /// accept が `e` で失敗した後に呼ぶ。資源不足なら `PAUSE` だけ眠り、それ以外は 1 回だけ他のタスクへ譲る。
    pub(crate) async fn on_error(&mut self, e: &std::io::Error, label: &str, thread_id: usize) {
        const HINT: &str = "raise the open file limit or lower max_concurrent_connections";
        if self
            .pause_if_exhausted(e, label, thread_id, HINT)
            .await
            .is_none()
        {
            error!("[{} {}] Accept error: {}", label, thread_id, e);
            crate::runtime::yield_now().await;
        }
    }

    /// 資源不足なら `PAUSE` だけ眠る。資源不足でなければ何もせず `None`。`Some(true)` は不足の始まり（ログを 1 回出した）。
    /// `hint` はログに書く対処
    pub(crate) async fn pause_if_exhausted(
        &mut self,
        e: &std::io::Error,
        label: &str,
        thread_id: usize,
        hint: &str,
    ) -> Option<bool> {
        if !is_resource_exhausted(e) {
            return None;
        }
        let first = !std::mem::replace(&mut self.exhausted, true);
        if first {
            error!(
                "[{} {}] Accept error: {}; pausing accept for {} ms at a time until connections close ({})",
                label,
                thread_id,
                e,
                Self::PAUSE.as_millis(),
                hint
            );
        }
        crate::runtime::time::sleep(Self::PAUSE).await;
        Some(first)
    }
}

/// fd・メモリの不足による accept の失敗か。
pub(crate) fn is_resource_exhausted(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            e.raw_os_error(),
            Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
        )
    }
    #[cfg(windows)]
    {
        // WSAEMFILE・WSAENOBUFS
        matches!(e.raw_os_error(), Some(10024 | 10055))
    }
}

#[cfg(all(test, feature = "http3"))]
mod http3_worker_tests {
    use super::http3_worker_count;

    #[test]
    fn windows_runs_one_http3_worker_per_listener() {
        assert_eq!(http3_worker_count(8), if cfg!(windows) { 1 } else { 8 });
        assert_eq!(http3_worker_count(1), 1);
    }

    // B-523: グループが揃う前（ここでは 1 本目だけの間）に届いたデータグラムは読み捨てる。捨てた後に届いた分は残る
    #[cfg(unix)]
    #[test]
    fn datagrams_received_while_binding_are_discarded() {
        use super::discard_pending_datagrams;
        use crate::udp::QuicUdpSocket;
        use std::io::ErrorKind;
        use std::time::{Duration, Instant};

        let first =
            QuicUdpSocket::bind_reuseport_with_gso("127.0.0.1:0".parse().unwrap(), false).unwrap();
        let addr = first.inner().local_addr().unwrap();
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for i in 0..20u8 {
            client.send_to(&[i; 64], addr).unwrap();
        }
        let second = QuicUdpSocket::bind_reuseport_with_gso(addr, false).unwrap();
        let sockets = vec![first, second];

        // ループバックの配送は送信の呼び出しの中で終わるが、念のため届き切るまで待って数える
        let mut discarded = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while discarded < 20 && Instant::now() < deadline {
            discarded += discard_pending_datagrams(&sockets);
        }
        assert_eq!(discarded, 20);
        let mut buf = [0u8; 128];
        for s in &sockets {
            let e = s.inner().recv_from(&mut buf).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::WouldBlock);
        }

        client.send_to(b"after", addr).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let got = loop {
            let hit = sockets
                .iter()
                .find_map(|s| s.inner().recv_from(&mut buf).ok().map(|(n, _)| n));
            if hit.is_some() || Instant::now() >= deadline {
                break hit;
            }
            std::thread::yield_now();
        };
        assert_eq!(got, Some(5));
    }
}

// F-310: 既定（"off"）は固定しない。"cores" はプロセスが使える CPU の一覧
#[cfg(test)]
mod cpu_affinity_tests {
    use super::worker_core_ids;
    use crate::config::{CpuAffinity, PerformanceConfigSection};

    #[test]
    fn cpu_affinity_off_pins_nothing() {
        assert_eq!(CpuAffinity::default(), CpuAffinity::Off);
        assert!(worker_core_ids(CpuAffinity::Off).is_none());
        // CPU の一覧を取れない環境（macOS 等）では None
        if let Some(ids) = worker_core_ids(CpuAffinity::Cores) {
            assert!(!ids.is_empty());
        }
    }

    #[test]
    fn cpu_affinity_values() {
        let parse = |s: &str| toml::from_str::<PerformanceConfigSection>(s).map(|p| p.cpu_affinity);
        assert_eq!(parse("").unwrap(), CpuAffinity::Off);
        assert_eq!(parse(r#"cpu_affinity = "off""#).unwrap(), CpuAffinity::Off);
        assert_eq!(
            parse(r#"cpu_affinity = "cores""#).unwrap(),
            CpuAffinity::Cores
        );
        assert!(parse(r#"cpu_affinity = "pin""#).is_err());
        assert!(parse("cpu_affinity = true").is_err());
    }
}

#[cfg(test)]
mod accept_backoff_tests {
    use super::*;

    #[test]
    fn classifies_resource_exhaustion() {
        #[cfg(unix)]
        {
            assert!(is_resource_exhausted(&std::io::Error::from_raw_os_error(
                libc::EMFILE
            )));
            assert!(is_resource_exhausted(&std::io::Error::from_raw_os_error(
                libc::ENFILE
            )));
            assert!(!is_resource_exhausted(&std::io::Error::from_raw_os_error(
                libc::ECONNABORTED
            )));
        }
        assert!(!is_resource_exhausted(&std::io::Error::other("x")));
    }
}

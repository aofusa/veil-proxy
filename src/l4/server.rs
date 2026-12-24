//! L4 プロキシサーバー起動モジュール

use crate::config::{L4ListenerConfig, L4Protocol, L4TlsMode, SHUTDOWN_FLAG};
use crate::l4::health::{new_health_state, spawn_l4_health_checker};
use crate::l4::proxy::{
    handle_l4_connection, parse_upstream_targets, L4ConnectionCounter, RoundRobinState,
};
use crate::l4::udp::handle_l4_udp_listener;
use crate::runtime::tcp::TcpStream;
use crate::runtime::time::timeout_tick;
use ftlog::{error, info, warn};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// 起動のスレッドが特権の降格の前に作った、`[[l4]]` のリスナー 1 個ぶんのソケット（B-507）
pub enum L4Sockets {
    /// 起動しないリスナー（上流が無い）
    Skipped,
    /// TCP: ワーカーの順に並んだ `SO_REUSEPORT` のリスナー（添字 = ワーカーの番号）
    Tcp {
        addr: SocketAddr,
        listeners: Vec<crate::runtime::tcp::TcpListener>,
    },
    /// UDP: 1 本のソケット（受信は 1 スレッド）
    Udp {
        addr: SocketAddr,
        socket: crate::runtime::udp::UdpSocket,
    },
}

/// `[[l4]]` のリスナーのソケットを `listeners` の順に bind する（結果も同じ並び。B-507）。
///
/// 起動のスレッドが特権の降格の前に呼ぶ（降格の後では 1024 未満のポートを開けない）。listen の解析・bind の
/// 失敗はエラーで返す（以前は各スレッドがログを出すだけで、残りのリスナーで動き続けた）。エラーにはリスナーの
/// 名前とアドレスを付ける。
pub fn bind_l4_listeners(
    listeners: &[L4ListenerConfig],
    num_threads: usize,
    balancing: crate::config::ReuseportBalancing,
) -> std::io::Result<Vec<L4Sockets>> {
    let mut bound = Vec::with_capacity(listeners.len());
    for config in listeners {
        bound.push(
            bind_l4_listener(config, num_threads, balancing).map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!("L4 listener \"{}\" {}: {}", config.name, config.listen, e),
                )
            })?,
        );
    }
    Ok(bound)
}

fn bind_l4_listener(
    config: &L4ListenerConfig,
    num_threads: usize,
    balancing: crate::config::ReuseportBalancing,
) -> std::io::Result<L4Sockets> {
    // F-192: ネイティブハンドラのリスナーは上流を使わず、ソケットの種類はハンドラが決める
    #[cfg(feature = "l4-handler")]
    let (protocol, has_handler) = match &config.handler {
        Some(name) => match crate::api::l4::lookup(name) {
            Some(crate::api::l4::L4Handler::Udp(_)) => (L4Protocol::Udp, true),
            Some(crate::api::l4::L4Handler::Tcp(_)) => (L4Protocol::Tcp, true),
            None => return Err(std::io::Error::other(format!("unknown handler '{}'", name))),
        },
        None => (config.protocol, false),
    };
    #[cfg(not(feature = "l4-handler"))]
    let (protocol, has_handler) = (config.protocol, false);

    if !has_handler && config.upstreams.is_empty() {
        warn!("[L4:{}] no upstreams configured, skipping", config.name);
        return Ok(L4Sockets::Skipped);
    }
    let addr: SocketAddr = config.listen.parse().map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid listen address: {}", e),
        )
    })?;
    match protocol {
        L4Protocol::Udp => Ok(L4Sockets::Udp {
            addr,
            socket: crate::runtime::udp::UdpSocket::bind(addr)?,
        }),
        L4Protocol::Tcp => {
            // F-156: 全リスナー作成経路を `create_listener` に統一する（SO_REUSEPORT(_LB) の分散と
            // FreeBSD capsicum のリスナー fd の権利の制限を L4 にも適用する）。ワーカーの順に作る
            let mut listeners = Vec::with_capacity(num_threads);
            for thread_id in 0..num_threads {
                listeners.push(crate::server::create_listener(
                    addr,
                    balancing,
                    num_threads,
                    thread_id,
                )?);
            }
            Ok(L4Sockets::Tcp { addr, listeners })
        }
    }
}

/// L4（TCP/UDP）リスナー群を、bind 済みのソケット（[`bind_l4_listeners`] の結果）で起動する。
///
/// # マルチワーカー化（F-156）について
///
/// `num_threads` は `entry.rs` のメインワーカー（TLS/H2C）が使うワーカースレッド数と
/// 同じ値を渡すこと。TCP リスナーは `num_threads` 個のワーカースレッドで
/// [`crate::server::create_listener`] を用いて `SO_REUSEPORT`（FreeBSD は
/// `SO_REUSEPORT_LB`）でリスナーソケットを複製し、各ワーカーが独立した reactor/uring
/// イベントループ上で accept する。これにより FreeBSD 実測で L4 が 1 コアに拘束されていた
/// ボトルネック（`docs/artifacts/freebsd_h2c_l4_perf_analysis.md` H1）を解消するとともに、
/// 全リスナー作成経路を `create_listener` に統一することで FreeBSD capsicum 有効時の
/// リスナー fd 権利制限（`limit_listener_rights`）が L4 だけ漏れていた抜け（同ドキュメント
/// 背景節参照）も同時に塞ぐ。
///
/// ロードバランシング状態（`rr_state`/`conn_counters`/`listener_counter`）とヘルスチェッカー
/// はリスナーにつき 1 回だけスレッド生成ループの**外**で作成し、`Arc` で全ワーカーへ配る。
/// ワーカーごとに独立させると（1）ラウンドロビンが偏る、（2）LeastConn の最小接続選択が
/// 壊れる、（3）`max_connections` の上限がワーカー数倍に緩む、という 3 つの不具合が生じる。
///
/// UDP リスナーは本関数の対象外で、従来どおりシングルスレッドのまま変更しない。UDP の
/// reuseport 分散はセッション管理（`sessions`）がワーカーごとに分断される問題があり、
/// 別途設計（セッション共有かコンシステントハッシュ等）が必要なため、本チケットのスコープ
/// では見送る。
///
/// # 停止（B-518）
///
/// 起動した全スレッド（TCP のワーカー・UDP のスレッド・ネイティブハンドラ）の `JoinHandle` を `handles` へ積む
/// （`run_server` が HTTP のワーカーと一緒に join する。以前は捨てていて、HTTP のワーカーが終わるとプロセスごと
/// 終わり、開いている L4 の接続がその場で切れていた）。TCP のワーカーは停止で受理を止めてリスナーを閉じ、
/// リスナーの開いている接続が無くなるまで停止の猶予の期限（`graceful_shutdown_timeout_secs`、HTTP のワーカーと
/// 同じ期限）まで待つ。UDP はセッションを待たない（コネクションレス）。
pub fn spawn_l4_listeners(
    listeners: &[L4ListenerConfig],
    sockets: Vec<L4Sockets>,
    cpu_affinity: crate::config::CpuAffinity,
    handles: &mut Vec<thread::JoinHandle<()>>,
) {
    // CPU コアピン留め用のコア ID 一覧（HTTP のワーカーと同じ `[performance] cpu_affinity`。F-310）
    let core_ids = crate::listener_workers::worker_core_ids(cpu_affinity);

    for (config, sockets) in listeners.iter().zip(sockets) {
        // F-192: ネイティブハンドラのリスナーは上流を使わない（別ループで処理する）。
        #[cfg(feature = "l4-handler")]
        if let Some(name) = &config.handler {
            spawn_l4_handler_listener(config, name, sockets, handles);
            continue;
        }
        // 上流の無いリスナーは bind の段で飛ばしてある（警告も出してある）
        if matches!(sockets, L4Sockets::Skipped) {
            continue;
        }

        // 起動時に解決できる上流はキャッシュ、未解決ホスト名は接続時に解決（B-33）
        let upstream_targets = Arc::new(parse_upstream_targets(config));

        // F-124: UDP は DTLS 非対象。TLS 終端/パススルーを要求する UDP 構成は
        // 起動時に警告して none 扱いへ強制する（エラーで起動を止めるとオペレータの
        // 意図しない設定ミス 1 件で他リスナーまで巻き込むため、安全側の none 化 + 警告に留める）。
        let mut config = config.clone();
        if config.protocol == L4Protocol::Udp && config.tls != L4TlsMode::None {
            warn!(
                "[L4:{}] protocol=udp does not support TLS (DTLS unsupported); tls={:?} is ignored and treated as none",
                config.name, config.tls
            );
            config.tls = L4TlsMode::None;
        }
        let config = Arc::new(config);
        let n_upstreams = config.upstreams.len();

        // F-156: ロードバランシング状態はリスナーにつき 1 個だけ生成し、全ワーカーへ
        // Arc で共有する（ワーカーごとに独立させてはならない。上のドキュメントコメント参照）。
        let rr_state = Arc::new(RoundRobinState::new());
        let conn_counters: Arc<Vec<AtomicUsize>> =
            Arc::new((0..n_upstreams).map(|_| AtomicUsize::new(0)).collect());
        let listener_counter = Arc::new(L4ConnectionCounter::new());

        // ヘルスチェッカーもリスナーにつき 1 回だけ起動する（ワーカーごとに起動すると
        // 上流へのヘルスチェック要求がワーカー数倍になる）。
        let health_state = new_health_state(n_upstreams);
        spawn_l4_health_checker(config.clone(), health_state.clone());

        match sockets {
            L4Sockets::Skipped => {}
            L4Sockets::Udp {
                addr: listen_addr,
                socket,
            } => {
                // UDP は現状維持でシングルスレッドのまま（上のドキュメントコメント参照）。
                info!(
                    "[L4:{}] starting {:?} listener on {} ({} upstreams, lb={:?}, idle_timeout={}s)",
                    config.name,
                    config.protocol,
                    config.listen,
                    n_upstreams,
                    config.lb,
                    config.idle_timeout_secs
                );

                let config = config.clone();
                let upstream_targets = upstream_targets.clone();
                let rr_state = rr_state.clone();
                let conn_counters = conn_counters.clone();
                let listener_counter = listener_counter.clone();
                let health_state = health_state.clone();

                // B-518: join する（停止ではセッションを待たずに受信のループを抜ける）
                handles.push(thread::spawn(move || {
                    crate::runtime::block_on(async move {
                        handle_l4_udp_listener(
                            listen_addr,
                            socket,
                            config,
                            upstream_targets,
                            rr_state,
                            conn_counters,
                            listener_counter,
                            health_state,
                        )
                        .await;
                    });
                    // B-118: 残ったセッションのタスクをスレッドローカルが生きているうちに破棄する
                    crate::runtime::shutdown_thread();
                }));
            }
            L4Sockets::Tcp {
                addr: listen_addr,
                listeners: bound,
            } => {
                let num_threads = bound.len();

                info!(
                    "[L4:{}] starting {:?} listener on {} ({} upstreams, lb={:?}, idle_timeout={}s, {} workers)",
                    config.name,
                    config.protocol,
                    config.listen,
                    n_upstreams,
                    config.lb,
                    config.idle_timeout_secs,
                    num_threads
                );

                crate::listener_workers::log_cpu_affinity(
                    &format!("[L4:{}] ", config.name),
                    cpu_affinity,
                    core_ids.as_deref(),
                    num_threads,
                );

                for (thread_id, listener) in bound.into_iter().enumerate() {
                    let config = config.clone();
                    let upstream_targets = upstream_targets.clone();
                    let rr_state = rr_state.clone();
                    let conn_counters = conn_counters.clone();
                    let listener_counter = listener_counter.clone();
                    let health_state = health_state.clone();
                    let assigned_core = core_ids.as_ref().map(|ids| ids[thread_id % ids.len()]);

                    // spawn 失敗時のログ用にリスナー名だけ先に控える（`config` は
                    // スレッドクロージャへ move されるため、spawn 後には参照できない）。
                    // 起動時 1 回だけのコールドパスなので clone のコストは問題にならない。
                    let listener_name_for_err = config.name.clone();

                    // I/O ワーカースレッドと同じ 8MB スタックで起動する（`entry.rs` の
                    // `spawn_worker_thread` と同じ理由: 深いネストの接続ハンドラ future が
                    // 既定 2MB スタックを溢れさせ得るため）。`entry.rs` のヘルパーは
                    // private なので、ここでは同じ設定を自前で組み立てる。
                    let build_result =
                        thread::Builder::new()
                            .stack_size(8 * 1024 * 1024)
                            .spawn(move || {
                                crate::listener_workers::pin_to_core(
                                    &format!("L4:{} Worker", config.name),
                                    thread_id,
                                    assigned_core,
                                );

                                crate::runtime::block_on(async move {
                                    // リスナーは起動のスレッドが `create_listener` で bind 済み（B-507）
                                    info!(
                                        "[L4:{} Worker {}] listening on {}",
                                        config.name, thread_id, listen_addr
                                    );

                                    // F-46: L4 接続ハンドラの型付きタスクプール
                                    let conn_pool = crate::runtime::TaskPool::new();
                                    let mut backoff = crate::listener_workers::AcceptBackoff::new();
                                    let backoff_label = format!("L4:{} Worker", config.name);
                                    // B-475: 1 秒の区切りで受理の要求を取り消さない（HTTP のワーカーと同じ。
                                    // 取り消しと行き違って受理された接続を閉じていた）。B-518: 停止の後に
                                    // リスナーより先に落とすため Box（ワーカーにつき 1 回の確保）
                                    let mut accept = Box::pin(listener.accept());

                                    loop {
                                        if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                                            info!(
                                                "[L4:{} Worker {}] shutting down",
                                                config.name, thread_id
                                            );
                                            break;
                                        }

                                        let accept_result =
                                            timeout_tick(Duration::from_secs(1), accept.as_mut())
                                                .await;
                                        if accept_result.is_ok() {
                                            accept.set(listener.accept());
                                        }

                                        let (stream, peer_addr) = match accept_result {
                                            Ok(Ok(s)) => {
                                                backoff.on_success();
                                                s
                                            }
                                            Ok(Err(e)) => {
                                                // B-181: fd の上限で空回りしない
                                                backoff
                                                    .on_error(&e, &backoff_label, thread_id)
                                                    .await;
                                                continue;
                                            }
                                            Err(_) => continue,
                                        };

                                        // 同時接続数の上限判定は `handle_l4_connection`
                                        // （`src/l4/proxy.rs`）内で `listener_counter` を用いて
                                        // 行われ、accept ループ側では行わない。`listener_counter`
                                        // は全ワーカーで共有される `Arc` のため、TLS/H2C ワーカーの
                                        // ような `batch_accepted` ローカルカウンタは不要。
                                        let handle_accepted =
                                            |stream: TcpStream, peer_addr: SocketAddr| {
                                                // `[security] blocked_ips`（HTTP のリスナーと同じく accept の直後に
                                                // 断る。L4 は見ていなかった）
                                                if crate::config::is_ip_blocked(peer_addr.ip()) {
                                                    return;
                                                }
                                                let _ = stream.set_nodelay(true);

                                                let config_c = config.clone();
                                                let targets_c = upstream_targets.clone();
                                                let rr_c = rr_state.clone();
                                                let counters_c = conn_counters.clone();
                                                let listener_counter_c = listener_counter.clone();
                                                let health_c = health_state.clone();

                                                crate::system::spawn_pooled_with_panic_catch(
                                                    &conn_pool,
                                                    async move {
                                                        handle_l4_connection(
                                                            stream,
                                                            peer_addr,
                                                            config_c,
                                                            targets_c,
                                                            rr_c,
                                                            counters_c,
                                                            listener_counter_c,
                                                            health_c,
                                                        )
                                                        .await;
                                                    },
                                                );
                                            };

                                        handle_accepted(stream, peer_addr);

                                        // F-155 と同じ Burst Accept パターン（B-497: io_uring でも行う。
                                        // `Accept` は実行器の 1 周回に 1 件しか終わらない）。クロージャは
                                        // 捕捉状態を書き換えないため `Fn` として推論される（TLS/H2C
                                        // ワーカーの `batch_accepted` に相当する可変状態を持たない）ので、
                                        // 値渡しする（この周回での最後の使用）。
                                        if let Err(e) = listener.accept_batch(31, handle_accepted) {
                                            // B-181: 資源不足は次の accept が扱う
                                            if !crate::listener_workers::is_resource_exhausted(&e) {
                                                error!(
                                                    "[L4:{} Worker {}] accept error: {}",
                                                    config.name, thread_id, e
                                                );
                                            }
                                        }
                                    }

                                    // B-518: 停止では受理を止めてリスナーを閉じ（新しい接続は待たせずに断る。
                                    // 同じポートで待つ別のプロセスがあればそちらへ届く）、リスナーの開いている
                                    // 接続が無くなるまで、HTTP のワーカーと同じ停止の猶予の期限まで待つ。待つ間も
                                    // このワーカーの接続は動き続ける。期限を過ぎて残った接続は下の
                                    // `shutdown_thread` が閉じる
                                    drop(accept);
                                    drop(listener);
                                    crate::config::wait_for_connections(
                                        &backoff_label,
                                        thread_id,
                                        &listener_counter.current,
                                    )
                                    .await;

                                    info!("[L4:{} Worker {}] stopped", config.name, thread_id);
                                });
                                // B-118: 待ちが切れて残った接続のタスクを、スレッドローカルが生きているうちに
                                // 破棄する（HTTP のワーカーと同じ）
                                crate::runtime::shutdown_thread();
                            });

                    // B-518: `run_server` が join する
                    match build_result {
                        Ok(handle) => handles.push(handle),
                        Err(e) => error!(
                            "[L4:{}] failed to spawn worker thread {}: {}",
                            listener_name_for_err, thread_id, e
                        ),
                    }
                }
            }
        }
    }
}

/// ネイティブ L4 ハンドラのリスナーを起動する（F-192、`l4-handler` feature）。
///
/// TCP はワーカーごとに SO_REUSEPORT のリスナーを持ち（`create_listener`）、接続を登録した
/// ハンドラで処理する。UDP は従来の L4 UDP と同じく 1 スレッド。ソケットは起動のスレッドが bind 済み
/// （[`bind_l4_listeners`]。種類はハンドラの種類に合わせて作ってある）。
///
/// 停止は `[[l4]]` の中継と同じ（B-518）: スレッドの `JoinHandle` を `handles` へ積み、TCP は受理を止めてリスナーを
/// 閉じ、開いている接続を停止の猶予の期限まで待つ。
#[cfg(feature = "l4-handler")]
fn spawn_l4_handler_listener(
    config: &L4ListenerConfig,
    name: &str,
    sockets: L4Sockets,
    handles: &mut Vec<thread::JoinHandle<()>>,
) {
    use crate::api::l4::L4Handler;
    let Some(handler) = crate::api::l4::lookup(name) else {
        error!("[L4:{}] unknown handler '{}'", config.name, name);
        return;
    };
    let listener_name: Arc<str> = Arc::from(config.name.as_str());
    let idle = Duration::from_secs(config.idle_timeout_secs.max(1));
    let max_conn = config.max_connections;
    match (handler, sockets) {
        (
            L4Handler::Udp(h),
            L4Sockets::Udp {
                addr: listen_addr,
                socket,
            },
        ) => {
            info!(
                "[L4:{}] starting UDP native handler '{}' on {}",
                config.name, name, listen_addr
            );
            handles.push(thread::spawn(move || {
                crate::runtime::block_on(crate::api::l4::serve_udp(
                    h,
                    socket,
                    listen_addr,
                    listener_name,
                ));
                crate::runtime::shutdown_thread();
            }));
        }
        (
            L4Handler::Tcp(h),
            L4Sockets::Tcp {
                addr: listen_addr,
                listeners: bound,
            },
        ) => {
            let num_threads = bound.len();
            info!(
                "[L4:{}] starting TCP native handler '{}' on {} ({} workers)",
                config.name, name, listen_addr, num_threads
            );
            let counter = Arc::new(L4ConnectionCounter::new());
            for (thread_id, listener) in bound.into_iter().enumerate() {
                let h = h.clone();
                let listener_name = listener_name.clone();
                let counter = counter.clone();
                let spawned = thread::Builder::new()
                    .stack_size(8 * 1024 * 1024)
                    .spawn(move || {
                        crate::runtime::block_on(async move {
                            let conn_pool = crate::runtime::TaskPool::new();
                            let mut backoff = crate::listener_workers::AcceptBackoff::new();
                            let backoff_label = format!("L4:{} Worker", listener_name);
                            // B-475: 1 秒の区切りで受理の要求を取り消さない。B-518: 停止の後にリスナーより
                            // 先に落とすため Box（ワーカーにつき 1 回の確保）
                            let mut accept = Box::pin(listener.accept());
                            loop {
                                if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                                    info!(
                                        "[L4:{} Worker {}] shutting down",
                                        listener_name, thread_id
                                    );
                                    break;
                                }
                                let accept_result =
                                    timeout_tick(Duration::from_secs(1), accept.as_mut()).await;
                                if accept_result.is_ok() {
                                    accept.set(listener.accept());
                                }
                                let (stream, peer) = match accept_result {
                                    Ok(Ok(s)) => {
                                        backoff.on_success();
                                        s
                                    }
                                    Ok(Err(e)) => {
                                        // B-181: fd の上限で空回りしない
                                        backoff.on_error(&e, &backoff_label, thread_id).await;
                                        continue;
                                    }
                                    Err(_) => continue,
                                };
                                // `[security] blocked_ips`（HTTP のリスナーと同じく accept の直後に断る）
                                if crate::config::is_ip_blocked(peer.ip()) {
                                    continue;
                                }
                                if max_conn > 0
                                    && counter.current.load(Ordering::Relaxed) >= max_conn
                                {
                                    warn!(
                                        "[L4:{}] connection limit ({}) reached, rejecting {}",
                                        listener_name, max_conn, peer
                                    );
                                    continue;
                                }
                                let _ = stream.set_nodelay(true);
                                counter.current.fetch_add(1, Ordering::Relaxed);
                                counter.total.fetch_add(1, Ordering::Relaxed);
                                let (h, name, counter) =
                                    (h.clone(), listener_name.clone(), counter.clone());
                                crate::system::spawn_pooled_with_panic_catch(
                                    &conn_pool,
                                    async move {
                                        struct Guard(Arc<L4ConnectionCounter>);
                                        impl Drop for Guard {
                                            fn drop(&mut self) {
                                                self.0.current.fetch_sub(1, Ordering::Relaxed);
                                            }
                                        }
                                        let _g = Guard(counter);
                                        crate::api::l4::serve_tcp(h, stream, peer, name, idle)
                                            .await;
                                    },
                                );
                            }
                            // B-518: 受理を止めてリスナーを閉じ、開いている接続を停止の猶予の期限まで待つ
                            // （中継のワーカーと同じ）
                            drop(accept);
                            drop(listener);
                            crate::config::wait_for_connections(
                                &backoff_label,
                                thread_id,
                                &counter.current,
                            )
                            .await;
                            info!("[L4:{} Worker {}] stopped", listener_name, thread_id);
                        });
                        crate::runtime::shutdown_thread();
                    });
                // B-518: `run_server` が join する
                match spawned {
                    Ok(handle) => handles.push(handle),
                    Err(e) => error!(
                        "[L4:{}] failed to spawn worker thread {}: {}",
                        name, thread_id, e
                    ),
                }
            }
        }
        // bind の段はハンドラの種類に合わせてソケットを作るので、ここには来ない
        _ => error!(
            "[L4:{}] handler '{}' does not match the sockets prepared for the listener",
            config.name, name
        ),
    }
}

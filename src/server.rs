//! サーバーライフサイクル管理モジュール
//!
//! シグナルハンドラ、バックグラウンドスレッド、リスナーソケットの作成を担当します。

use crate::config::*;
use crate::runtime::io::AsyncWriteRentExt;
use crate::runtime::tcp::{TcpListener, TcpStream};
use crate::runtime::time::timeout;
use ftlog::{debug, error, info, warn};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
// Arc::clone は SIGHUP ハンドラ登録（Unix 専用）でのみ使う。Windows には SIGHUP が無い
// ため未使用 import 警告になる。
#[cfg(unix)]
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::http_utils::*;
use crate::metrics::*;
use crate::pool::*;
use crate::system::*;
use crate::upstream::*;

use crate::cache;
// AsRawFd は Linux（CBPF reuseport）・FreeBSD（capsicum rights 制限）の
// リスナー fd 取得に加え、F-164 の UDS リスナー（`OwnedListenerFd`）が
// `cfg(unix)` 全体で必要とする。Windows 等では未使用のため cfg でゲートする。
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

// log_ktls_status は crate::logging モジュールに移動しました。

/// capability mode（FreeBSD capsicum）セーフなスリープ。
///
/// FreeBSD の capability mode（`cap_enter(2)`）下では `std::thread::sleep` が内部で
/// 使う `clock_nanosleep(CLOCK_MONOTONIC)` が `ECAPMODE`（os error 94）で失敗し、
/// std 内部のアサーションで panic する（F-123 の VM 検証で発見）。設定/TLS リロード
/// 等の背景監視スレッドは capability mode 内でも周期スリープするため、capsicum セーフ
/// な `select(2)` タイムアウト（fd 集合なし = 権利不要）で代替する。他 OS では
/// `std::thread::sleep` に委譲し挙動を変えない。
// 理由付き allow: 非 FreeBSD 経路は従来どおり std スリープ（イベントループ外の
// 背景スレッド用ラッパ）。
#[allow(clippy::disallowed_methods)]
pub(crate) fn cap_safe_sleep(dur: Duration) {
    #[cfg(target_os = "freebsd")]
    {
        let mut tv = libc::timeval {
            tv_sec: dur.as_secs() as libc::time_t,
            tv_usec: dur.subsec_micros() as libc::suseconds_t,
        };
        loop {
            let ret = unsafe {
                libc::select(
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut tv,
                )
            };
            if ret >= 0 {
                break;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
            // EINTR: FreeBSD の select は tv に残余時間を書き戻すため、そのまま継続。
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        std::thread::sleep(dur);
    }
}

/// シグナルハンドラのセットアップ
pub fn setup_signal_handler() {
    // SIGINT, SIGTERM をキャッチしてシャットダウンフラグを設定。
    // unix は signal-hook の専用スレッドで受ける。以前は ctrlc を使っていたが、ctrlc は
    // termination feature が無いと SIGINT しか捕まえず、SIGTERM は既定動作のままだった
    // （ネイティブでは graceful shutdown せず即終了、コンテナの PID 1 では無視されて
    // `docker stop` が SIGKILL まで待つ）。termination を有効にすると SIGHUP（設定リロード）
    // でも終了するため使えない（B-115）。
    #[cfg(unix)]
    {
        use signal_hook::consts::{SIGINT, SIGTERM};
        let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])
            .expect("Failed to set signal handler");
        thread::Builder::new()
            .name("veil-signal".into())
            .spawn(move || {
                for sig in signals.forever() {
                    info!(
                        "Received shutdown signal ({}), initiating graceful shutdown...",
                        if sig == SIGTERM { "SIGTERM" } else { "SIGINT" }
                    );
                    SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
                    // B-518: 停止の猶予の期限（HTTP・HTTP/3・`[[l4]]` のワーカーが共有する）をシグナルの時刻から数える
                    crate::config::graceful_shutdown_deadline();
                }
            })
            .expect("Failed to spawn signal thread");
    }
    #[cfg(not(unix))]
    ctrlc::set_handler(move || {
        info!("Received shutdown signal, initiating graceful shutdown...");
        SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
        // B-518: 停止の猶予の期限をシグナルの時刻から数える（unix と同じ）
        crate::config::graceful_shutdown_deadline();
    })
    .expect("Failed to set signal handler");

    // SIGHUP をキャッチして設定リロードをトリガー（Linux/Unix）
    #[cfg(unix)]
    {
        use signal_hook::consts::SIGHUP;
        use signal_hook::flag as signal_flag;

        // SIGHUP で RELOAD_FLAG を true に設定
        // signal-hook はシグナルセーフな方法でフラグを更新
        if let Err(e) = signal_flag::register(SIGHUP, Arc::clone(&RELOAD_FLAG)) {
            warn!("Failed to register SIGHUP handler: {}", e);
        } else {
            info!("SIGHUP handler registered for configuration hot reload");
        }

        // F-03: SIGHUP で TLS_RELOAD_FLAG も立てる（証明書ホットリロード用）
        if let Err(e) = signal_flag::register(SIGHUP, Arc::clone(&TLS_RELOAD_FLAG)) {
            warn!("Failed to register SIGHUP handler for TLS reload: {}", e);
        }
    }
}

/// 起動を終えたか（B-696）。`run_server` が始めに下ろし（同じプロセスで起動し直すライブラリが、前の起動の印を
/// 見ない）、降格とサンドボックスの後に立てる（[`mark_startup_complete`]）。リロードのスレッドは、立つまで
/// リロードを始めない
static STARTUP_COMPLETE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 起動を始める（`run_server` の始め。B-696）
pub(crate) fn begin_startup() {
    STARTUP_COMPLETE.store(false, Ordering::SeqCst);
}

/// 起動を終えた（B-696）。これより後、リロードのスレッドはリロードの要求を処理する。起動の途中に届いた要求
/// （SIGHUP）は旗に残っていて、ここから後に 1 回処理する
pub(crate) fn mark_startup_complete() {
    STARTUP_COMPLETE.store(true, Ordering::Release);
}

/// リロードの要求を 1 つ取る（B-696）。起動を終えていなければ取らずに旗に残す（起動の途中に届いた要求を捨てずに、
/// 起動を終えてから 1 回処理する。いくつ届いても 1 回）
fn take_reload_request(
    startup_complete: &std::sync::atomic::AtomicBool,
    requested: &std::sync::atomic::AtomicBool,
) -> bool {
    startup_complete.load(Ordering::Acquire) && requested.swap(false, Ordering::SeqCst)
}

/// リロードのスレッドの 1 回分（B-696）: 起動の印（`STARTUP_COMPLETE`）と旗（`RELOAD_FLAG`）で要求を 1 つ取れたときだけ
/// `reload` を走らせる。取れたら true。起動を終えるまでは旗に残す。試験が配線（ループがこの関数を通ること）を確かめる
fn reload_tick(reload: impl FnOnce()) -> bool {
    if take_reload_request(&STARTUP_COMPLETE, &RELOAD_FLAG) {
        reload();
        true
    } else {
        false
    }
}

/// 設定リロードスレッドを起動
///
/// RELOAD_FLAG を監視し、シグナルを受け取ったら設定をリロードします。
/// ワーカースレッドは CURRENT_CONFIG を参照するため、
/// リロード後の新規リクエストは自動的に新しい設定を使用します。
///
/// B-696: 起動を終える（`mark_startup_complete`。降格とサンドボックスの後）までは、リロードを始めない。このスレッドは
/// 降格とサンドボックスの前に作るので、以前は起動の途中に届いた SIGHUP を root のまま処理し得た（VDS の手伝いの
/// スレッドが降格先の利用者として断ったファイルも、root として読めた）。
// 理由付き allow: 専用リロード監視スレッド上の待機（イベントループ外）。
#[allow(clippy::disallowed_methods)]
pub fn spawn_reload_thread() {
    thread::spawn(move || {
        info!("Configuration reload thread started");

        loop {
            cap_safe_sleep(Duration::from_millis(500));

            // シャットダウン中はリロードしない
            if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                break;
            }

            // リロードフラグをチェック（起動の途中は旗に残す。B-696）
            reload_tick(|| {
                info!("SIGHUP received, reloading configuration...");

                // グローバル変数から設定ファイルパスを取得
                let config_path = CONFIG_PATH.load();

                match reload_config(&config_path) {
                    Ok(()) => {
                        // アクセスログライタースレッドをホットリロード
                        // 新しいライタースレッドを起動し、旧スレッドは溜まった行を書き切って終わる（F-302）
                        #[cfg(feature = "access-log")]
                        {
                            let cfg = crate::config::CURRENT_CONFIG.load();
                            crate::access_log::reload_access_log_writer(&cfg.access_log_config);
                        }
                        info!("Configuration reloaded successfully");
                        info!("New requests will use updated routes");
                    }
                    Err(e) => {
                        error!("Failed to reload configuration: {}", e);
                        error!("Keeping previous configuration");
                    }
                }
            });
        }

        info!("Configuration reload thread stopped");
    });
}

/// TLS 証明書リロードスレッドを起動（F-03）
///
/// 以下のタイミングで証明書を再読み込みする:
/// - SIGHUP 受信時（TLS_RELOAD_FLAG）: 即座に reload_now()
/// - 定期チェック（interval_secs ごと。`periodic` のときだけ）: mtime 変化を検知して reload
///
/// リロードはグローバル ArcSwap を差し替えるため、既存接続は影響を受けず、
/// 新規ハンドシェイクのみが新しい証明書を使用する。
// 理由付き allow: 専用 TLS リロードスレッド上の待機（イベントループ外）。
#[allow(clippy::disallowed_methods)]
pub fn spawn_tls_reloader(
    mut reloader: crate::tls_reload::TlsCertReloader,
    interval_secs: u64,
    periodic: bool,
) {
    // B-511: 管理 API は、このスレッドがあるときだけ「読み直しを受け付けた」を返す
    crate::config::TLS_RELOADER_ACTIVE.store(true, Ordering::Release);
    thread::spawn(move || {
        info!("TLS certificate reload thread started");
        let mut elapsed: u64 = 0;
        loop {
            cap_safe_sleep(Duration::from_millis(500));
            if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                break;
            }

            // SIGHUP による即時リロード
            if TLS_RELOAD_FLAG.swap(false, Ordering::SeqCst) {
                info!("Reloading the TLS certificate (SIGHUP or admin API request)");
                match reloader.reload_now() {
                    Ok(()) => info!("TLS certificate reloaded"),
                    Err(e) => error!(
                        "TLS certificate reload failed, keeping the loaded certificate: {}",
                        e
                    ),
                }
                elapsed = 0;
                continue;
            }

            // 定期 mtime チェック（`auto_reload = true` か ACME のときだけ。B-511: それ以外は SIGHUP と管理 API の
            // 合図のときだけ読み直す）
            if !periodic {
                continue;
            }
            elapsed += 500;
            if elapsed >= interval_secs * 1000 {
                elapsed = 0;
                reloader.check_and_reload();
            }
        }
        crate::config::TLS_RELOADER_ACTIVE.store(false, Ordering::Release);
        info!("TLS certificate reload thread stopped");
    });
}

/// stale-while-revalidate: バックグラウンドでキャッシュを更新
///
/// staleキャッシュを返した後、バックグラウンドでバックエンドに再リクエストし、
/// レスポンスでキャッシュを更新します（HTTP/1.1・HTTP/2・HTTP/3 のクライアントで共有。F-257）。
///
/// ## Request Collapsing
///
/// 同一キャッシュキーに対して既に更新が進行中の場合、
/// 重複したリクエストをスキップしてバックエンド過負荷を防ぎます（設定・要求の写しはその判定の後で作る）。
#[allow(clippy::too_many_arguments)]
pub fn spawn_background_revalidation<'h, I>(
    cache_key: &cache::CacheKey,
    // ルートの `[route.cache]`（更新した応答を保存するかをこの設定で決める。B-491）
    route_cache: &std::sync::Arc<cache::CacheConfig>,
    upstream_group: &UpstreamGroup,
    security: &SecurityConfig,
    method: &[u8],
    req_path: &[u8],
    prefix: &[u8],
    // 要求ヘッダの (名前, 値) の組（HTTP/2・HTTP/3 の擬似ヘッダは送らない）
    headers: I,
    // B-371: 転送ヘッダ（X-Forwarded-For 等）に入れるクライアントの IP
    client_ip: &str,
) where
    I: Iterator<Item = (&'h [u8], &'h [u8])> + Clone,
{
    // B-322: 利用者の資格情報（Cookie・Authorization）の付いた要求は裏で送り直さない（共有のキャッシュの更新に
    // 利用者の資格情報を使わない。キーに Authorization があれば外して送ると別の利用者の応答になる）
    if headers.clone().any(|(n, _)| {
        n.eq_ignore_ascii_case(b"cookie")
            || n.eq_ignore_ascii_case(b"authorization")
            || n.eq_ignore_ascii_case(b"proxy-authorization")
    }) {
        debug!("Background revalidation skipped: request carries credentials");
        return;
    }
    let hash = cache_key.hash_value();

    // Request Collapsing: 同一キーに対して既に更新中であればスキップ
    if !cache::try_start_revalidation(hash) {
        debug!(
            "Background revalidation skipped (already in progress) for {:?}",
            cache_key.path()
        );
        return;
    }
    let cache_key = cache_key.clone();
    let route_cache = route_cache.clone();
    let upstream_group = upstream_group.clone();
    let security = security.clone();
    let method = method.to_vec();
    let req_path = req_path.to_vec();
    let prefix = prefix.to_vec();
    let headers: Vec<(bytes::Bytes, bytes::Bytes)> = headers
        .filter(|(n, _)| !n.starts_with(b":"))
        .map(|(n, v)| {
            (
                bytes::Bytes::copy_from_slice(n),
                bytes::Bytes::copy_from_slice(v),
            )
        })
        .collect();
    let client_ip = client_ip.to_string();

    // パニック耐性のあるspawn (stale-while-revalidate のバックグラウンドタスク)
    spawn_with_panic_catch(async move {
        debug!("Background revalidation started for {:?}", cache_key.path());

        // 完了時に必ず更新フラグをクリアするためのスコープガード
        // このクロージャはパニック時でも実行される（Drop trait）
        struct RevalidationGuard(u64);
        impl Drop for RevalidationGuard {
            fn drop(&mut self) {
                cache::finish_revalidation(self.0);
            }
        }
        let _guard = RevalidationGuard(hash);

        // サーバーを選択
        let server = match upstream_group.select("revalidation") {
            Some(s) => s,
            None => {
                debug!("No healthy server for background revalidation");
                return;
            }
        };

        let target = &server.target;
        // F-170: 接続先表記（UDS 対応、TCP は不変）。
        let addr = target.conn_addr();
        let addr = addr.as_str();

        // B-371: 生の転送と同じ組み立て（上流の Host・path_prefix・remove_request_headers・転送ヘッダの方針・
        // add_request_headers・Via）。以前はクライアントの Host と全ヘッダ（信頼しない送信元の X-Forwarded-For・
        // 削除を指定したヘッダを含む）をそのまま送り、その応答を共有のキャッシュへ保存していた
        let request = crate::proxy::build_revalidation_request(
            &method, &req_path, &prefix, target, &headers, &security, &client_ip,
        );
        let is_head = method == b"HEAD";

        // バックエンドに接続（B-322: TLS の上流へは TLS で送る。以前は平文で書いていたので TLS の上流を飛ばしていた。
        // F-257 で HTTPS の上流の応答も保存するようになったので、TLS でも取り直す）
        let connect_timeout = Duration::from_secs(security.backend_connect_timeout_secs);
        let fetched = if target.use_tls {
            match crate::proxy::connect_https_backend_fresh(
                target,
                connect_timeout,
                upstream_group.tls_profile(),
            )
            .await
            {
                Ok(mut stream) => revalidation_exchange(&mut stream, request, is_head).await,
                Err(_) => {
                    debug!("Background revalidation: failed to connect to {}", addr);
                    return;
                }
            }
        } else {
            match timeout(connect_timeout, TcpStream::connect_str(addr)).await {
                Ok(Ok(mut stream)) => {
                    let _ = stream.set_nodelay(true);
                    revalidation_exchange(&mut stream, request, is_head).await
                }
                _ => {
                    debug!("Background revalidation: failed to connect to {}", addr);
                    return;
                }
            }
        };
        let Some((status_code, response_headers, body)) = fetched else {
            debug!("Background revalidation: no complete response");
            return;
        };

        // キャッシュを更新（ルートのストア。B-494）
        if let Some(store) = route_cache.store.get() {
            if store
                .store_async(
                    &route_cache,
                    cache_key.clone(),
                    status_code,
                    response_headers,
                    body,
                    None,
                )
                .await
                .is_some()
            {
                debug!(
                    "Background revalidation: cache updated for {:?}",
                    cache_key.path()
                );
            }
        }

        debug!("Background revalidation completed (status={})", status_code);
        // _guard がドロップされて finish_revalidation(hash) が呼ばれる
    });
}

/// 裏の取り直しの 1 往復（平文・TLS の上流で共有）。本文を区切りどおりに読み切った応答だけを返す
/// （B-244。以前は途中で止まった本文・chunked の最初の読み込みだけ・接続の終わりまでの本文を 10MB で切ったものを
/// 保存していた）。B-245/B-246: HEAD・本文の無い応答・区切りの不正な応答・接続の終わりで区切る応答は返さない
async fn revalidation_exchange<S>(
    backend_stream: &mut S,
    request: Vec<u8>,
    is_head: bool,
) -> Option<(u16, Vec<(Box<[u8]>, Box<[u8]>)>, Vec<u8>)>
where
    S: crate::runtime::io::AsyncReadRent + AsyncWriteRentExt + Unpin,
{
    // リクエスト送信
    let write_result = timeout(WRITE_TIMEOUT, backend_stream.write_all(request)).await;
    if !matches!(write_result, Ok((Ok(_), _))) {
        debug!("Background revalidation: failed to send request");
        return None;
    }

    // レスポンス受信
    let mut accumulated = Vec::with_capacity(BUF_SIZE);
    loop {
        let read_buf = buf_get();
        let read_result = timeout(READ_TIMEOUT, backend_stream.read(read_buf)).await;

        let (res, mut returned_buf) = read_result.ok()?;

        let n = match res {
            Ok(0) | Err(_) => {
                buf_put(returned_buf);
                return None;
            }
            Ok(n) => n,
        };

        returned_buf.set_valid_len(n);
        accumulated.extend_from_slice(returned_buf.as_valid_slice());
        buf_put(returned_buf);

        // ヘッダー解析
        if let Some(parsed) = parse_http_response(&accumulated) {
            let header_len = parsed.header_len;
            let kind = parsed.body(is_head);
            if parsed.framing_invalid
                || !matches!(
                    kind,
                    crate::http_utils::ResponseBody::Length(_)
                        | crate::http_utils::ResponseBody::Chunked
                )
            {
                return None;
            }
            let (body, _extra) = crate::proxy::collect_response_body_raw(
                backend_stream,
                kind,
                &accumulated[header_len..],
            )
            .await?;

            // ヘッダー抽出
            let mut headers_storage = [httparse::EMPTY_HEADER; 64];
            let mut response = httparse::Response::new(&mut headers_storage);
            response.parse(&accumulated[..header_len]).ok()?;
            let response_headers: Vec<(Box<[u8]>, Box<[u8]>)> = response
                .headers
                .iter()
                .map(|h| (h.name.as_bytes().into(), h.value.into()))
                .collect();
            return Some((parsed.status_code, response_headers, body));
        }

        // ヘッダーが大きすぎる
        if accumulated.len() > MAX_HEADER_SIZE
            || crate::http_utils::response_head_invalid(&accumulated)
        {
            return None;
        }
    }
}

/// キャッシュクリーンアップスレッドを起動
///
/// 60 秒ごと（上限で保存を断ったストアがあれば 0.5 秒ほどで）に、動いている全部のストアで以下を実行:
/// - 期限切れエントリの削除
/// - LRU eviction（上限を超えた・保存を断ったストアを上限の 90 % まで）
/// - メトリクスの更新（全部のストアの合計）
// 理由付き allow: 専用キャッシュクリーンアップスレッド上の待機（イベントループ外）。
#[cfg(feature = "cache")]
#[allow(clippy::disallowed_methods)]
pub fn spawn_cache_cleanup_thread() {
    thread::spawn(move || {
        info!("Cache cleanup thread started (interval=60s)");

        loop {
            // 60秒ごとにクリーンアップを実行。待ちは 500ms ずつに区切って停止の印を見る（ほかの背景のスレッドと同じ。
            // 60 秒まとめて眠ると、停止・起動の失敗の後もライブラリのホストのプロセスに最大 60 秒残る。B-560）
            for i in 0..120 {
                if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                    break;
                }
                // 上限で保存を断ったストアがあれば待ちを切り上げてすぐ減らす（B-570。以前は 60 秒待ち、その間ストアの
                // 大きさに上限が無かった）。前の周回から最低 500ms は空ける（断り続ける間に周回を続けて回さない）
                if i > 0 && cache::take_eviction_request() {
                    break;
                }
                cap_safe_sleep(Duration::from_millis(500));
            }

            // シャットダウン中は終了
            if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                info!("Cache cleanup thread shutting down");
                break;
            }

            sweep_cache_stores();
        }
    });
}

/// 動いている全部のストアの掃除の 1 周回（掃除のスレッド）。ストアの表のロックは写しを取る間だけ持つ
#[cfg(feature = "cache")]
fn sweep_cache_stores() {
    let mut total = cache::CacheStats::default();
    for store in cache::live_stores() {
        // 0. 前回から上限で保存を断った応答（B-570）
        let rejected = store.take_rejected();
        if rejected > 0 {
            debug!(
                "Cache cleanup: {} responses were not stored because the store was full",
                rejected
            );
            record_cache_eviction("full", rejected as usize);
        }

        // 1. 期限切れエントリの削除
        let expired_count = store.evict_expired();
        if expired_count > 0 {
            debug!("Cache cleanup: evicted {} expired entries", expired_count);
            record_cache_eviction("expired", expired_count);
        }

        // 2. LRU eviction（上限を超えた・保存を断ったストア）
        let lru_count = store.evict_lru();
        if lru_count > 0 {
            debug!("Cache cleanup: evicted {} LRU entries", lru_count);
            record_cache_eviction("lru", lru_count);
        }

        // 3. ディスクキャッシュのクリーンアップ（データプレーンのストアはディスクの層を持たない。F-355）
        match store.evict_disk() {
            Ok(disk_count) if disk_count > 0 => {
                debug!("Cache cleanup: evicted {} disk entries", disk_count);
                record_cache_eviction("disk", disk_count);
            }
            Err(e) => {
                warn!("Cache disk cleanup error: {}", e);
            }
            _ => {}
        }

        total.accumulate(&store.stats());
    }

    // 4. メトリクスを更新（全部のストアの合計）
    update_cache_size_metrics(&total);
}

/// WASMタイマースレッドを起動
///
/// WASM モジュールの `on_tick` コールバックを定期的に呼び出します。
/// tick period は各モジュールの `proxy_set_tick_period` 設定に基づきます。
#[cfg(feature = "wasm")]
// 理由付き allow: 専用 WASM tick スレッド上の待機（イベントループ外）。
#[allow(clippy::disallowed_methods)]
pub fn spawn_wasm_tick_thread() {
    thread::spawn(move || {
        info!("WASM tick thread started");

        // 最小tick間隔を取得（デフォルト: 100ms）
        let tick_interval = {
            let config = CURRENT_CONFIG.load();
            if config.wasm_filter_engine.is_some() {
                // get_min_tick_period() returns Option<Duration>
                crate::wasm::get_min_tick_period().unwrap_or(Duration::from_millis(100))
            } else {
                Duration::from_secs(1) // WASM未設定時は1秒
            }
        };

        debug!("WASM tick interval: {:?}", tick_interval);

        loop {
            cap_safe_sleep(tick_interval);

            // B-219: ファイルを使わない制御プレーンのスレッドは、サンドボックスができたら自分にも Landlock を掛ける
            crate::security::landlock_restrict_current_thread();

            // シャットダウン中は終了
            if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                info!("WASM tick thread shutting down");
                break;
            }

            // WASM tick処理
            let config = CURRENT_CONFIG.load();
            if let Some(ref wasm_engine) = config.wasm_filter_engine {
                crate::wasm::process_ticks(wasm_engine);

                // キュー通知処理（P4: Queue Notification Integration）
                crate::wasm::process_pending_notifications(wasm_engine);

                // P3: Pending HTTP call processing
                // Take all globally registered pending calls and execute them
                let pending_calls = crate::wasm::take_global_pending_calls();
                for pending in pending_calls {
                    let upstream_name = &pending.call.upstream;

                    debug!(
                        "[wasm:http_call] Processing pending call: module='{}' token={} upstream='{}' timeout={}ms",
                        pending.module_name,
                        pending.token,
                        upstream_name,
                        pending.call.timeout_ms
                    );

                    // Look up the upstream in config.upstream_groups
                    let upstream_groups = &config.upstream_groups;
                    let response = if let Some(group) = upstream_groups.get(upstream_name) {
                        // Select a backend server
                        if let Some(server) = group.select("0.0.0.0") {
                            // Get connection info
                            let host = server.host();
                            let port = server.port();
                            let use_tls = server.use_tls();

                            debug!(
                                "[wasm:http_call] Connecting to upstream: {}:{} (tls={})",
                                host, port, use_tls
                            );

                            // Execute HTTP call using http_executor
                            crate::wasm::http_executor::execute_http_call_safe(
                                &pending, host, port, use_tls,
                            )
                        } else {
                            warn!("[wasm:http_call] No healthy servers in upstream '{}' for module '{}'",
                                upstream_name, pending.module_name);
                            crate::wasm::HttpCallResponse {
                                status_code: 503,
                                headers: vec![(
                                    b"x-wasm-error".to_vec(),
                                    b"no_healthy_servers".to_vec(),
                                )],
                                body: b"No healthy upstream servers available".to_vec(),
                                trailers: vec![],
                            }
                        }
                    } else {
                        warn!(
                            "[wasm:http_call] Upstream '{}' not found for module '{}'",
                            upstream_name, pending.module_name
                        );
                        crate::wasm::HttpCallResponse {
                            status_code: 502,
                            headers: vec![(
                                b"x-wasm-error".to_vec(),
                                b"upstream_not_found".to_vec(),
                            )],
                            body: format!("Upstream '{}' not found", upstream_name).into_bytes(),
                            trailers: vec![],
                        }
                    };

                    // Deliver response to WASM module.
                    // tick スレッド（io_uring ワーカーではない背景スレッド）上で
                    // 非同期 WASM 実行を完走させる。ホットパスではないため block_on で良い。
                    let _ = futures::executor::block_on(wasm_engine.on_http_call_response(
                        &pending.module_name,
                        pending.token,
                        response,
                    ));
                }

                // F-139: pending gRPC 呼び出しの実行は専用スレッド
                // （`spawn_wasm_grpc_thread`）へ一本化した。tick スレッド
                // （100ms 固定周期）で状態機械を駆動すると 1 ステップ 100ms に
                // なり、F-134 時点の「1 呼び出し 1 ブロッキング完結」より
                // レイテンシが悪化してしまうため、条件変数 / poll(2) 駆動の
                // 別スレッドに分離した。詳細は
                // `docs/artifacts/f139_wasm_grpc_nonblocking_design.md`。
            }
        }
    });
}

/// F-139: 専用 gRPC 実行スレッド。
///
/// WASM tick スレッド（100ms 固定周期）とは別に 1 本立て、gRPC 呼び出しの状態機械
/// （`crate::wasm::host::grpc_executor::GrpcRunner`）を条件変数 / poll(2) 駆動で
/// 進める。アクティブな呼び出しが無ければ新規登録があるまで条件変数で待ち
/// （ビジースピン禁止）、アクティブな呼び出しがあれば poll(2) で
/// 「いずれかのソケットが読み書き可能 or 最短デッドライン」まで待つ
/// （`GrpcRunner::poll_all` 内部）。
///
/// **ホットパス絶対規則との関係**: この処理はデータプレーン（io_uring イベント
/// ループ）とは完全に別のバックグラウンド専用スレッド上でのみ実行される。
/// したがってブロッキング `poll(2)` / 同期 I/O を使ってよい。
// `wasm` と `grpc` の**両方**が必要（本体が `crate::wasm` のレジストリ・エンジンを参照するため）。
// `--features grpc` 単独ビルドでも壊れないよう、呼び出し側（`entry.rs`）と同じ条件で切る。
#[cfg(all(feature = "wasm", feature = "grpc"))]
// 理由付き allow: 専用 gRPC 実行スレッド上の待機（イベントループ外）。
#[allow(clippy::disallowed_methods)]
pub fn spawn_wasm_grpc_thread() {
    thread::spawn(move || {
        info!("WASM gRPC executor thread started");

        let mut runner = crate::wasm::host::grpc_executor::GrpcRunner::new();

        loop {
            if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                info!("WASM gRPC executor thread shutting down");
                break;
            }
            // B-219: ファイルを使わない制御プレーンのスレッドは、サンドボックスができたら自分にも Landlock を掛ける
            crate::security::landlock_restrict_current_thread();

            // 新規登録（呼び出し開始・逐次送出・キャンセル）を取り込む。
            let new_calls = crate::wasm::host::grpc_executor::take_global_pending_grpc_calls();
            let new_sends = crate::wasm::host::grpc_executor::take_global_pending_grpc_sends();
            let cancels = crate::wasm::host::grpc_executor::take_global_pending_grpc_cancels();

            let config = CURRENT_CONFIG.load();
            let Some(ref wasm_engine) = config.wasm_filter_engine else {
                // WASM 未設定なら本来登録も発生しないはずだが、念のため待機する。
                crate::wasm::host::grpc_executor::wait_for_grpc_work();
                continue;
            };

            let ingest_events =
                runner.ingest(new_calls, new_sends, cancels, &config.upstream_groups);
            for ev in ingest_events {
                crate::wasm::host::grpc_executor::deliver_event(wasm_engine, ev);
            }

            if !runner.has_active_calls() {
                // アクティブな呼び出しが無い間は条件変数で待つ（ビジースピン禁止）。
                crate::wasm::host::grpc_executor::wait_for_grpc_work();
                continue;
            }

            // アクティブな呼び出しがある間は poll(2) で駆動する。
            let events = runner.poll_all();
            for ev in events {
                crate::wasm::host::grpc_executor::deliver_event(wasm_engine, ev);
            }
        }
    });
}

// 理由付き allow: 専用ヘルスチェックスレッド上の待機（イベントループ外）。
#[allow(clippy::disallowed_methods)]
pub fn spawn_health_check_thread() {
    thread::spawn(move || {
        info!("Health check thread started");

        loop {
            // B-219: ファイルを使わない制御プレーンのスレッドは、サンドボックスができたら自分にも Landlock を掛ける
            crate::security::landlock_restrict_current_thread();
            // シャットダウン中はチェックしない
            if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                break;
            }

            // 設定を取得
            let config = CURRENT_CONFIG.load();

            // 各 Upstream グループをチェック
            for (name, group) in config.upstream_groups.iter() {
                if let Some(ref hc_config) = group.health_check {
                    // 各サーバーをチェック
                    for server in &group.servers {
                        if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                            break;
                        }

                        let target = &server.target;
                        // F-170: 接続先表記（UDS 対応、TCP は不変）。
                        let addr = target.conn_addr();
                        let addr = addr.as_str();

                        // チェック種別に応じてヘルスチェックを実行（F-22）
                        let timeout_dur = Duration::from_secs(hc_config.timeout_secs);
                        let check_result = match hc_config.check_type {
                            HealthCheckType::Tcp => perform_tcp_health_check(addr, timeout_dur),
                            HealthCheckType::Grpc => perform_grpc_health_check(
                                addr,
                                &hc_config.path,
                                hc_config.use_tls,
                                hc_config.verify_cert,
                                timeout_dur,
                            ),
                            HealthCheckType::Http => perform_health_check(
                                addr,
                                &target.host,
                                &hc_config.path,
                                hc_config.use_tls,
                                hc_config.verify_cert,
                                timeout_dur,
                                &hc_config.healthy_statuses,
                            ),
                        };

                        // メトリクス: ヘルスチェック結果を更新
                        update_upstream_health(name, addr, check_result);

                        if check_result {
                            server.record_success(hc_config.healthy_threshold);
                        } else {
                            server.record_failure(hc_config.unhealthy_threshold);
                            ftlog::debug!("Health check failed for {} (upstream: {})", addr, name);
                        }
                    }
                }
            }

            // 次のチェックまで待機（最短間隔を使用）
            // シャットダウン時に迅速に終了するため、短い間隔で分割してスリープ
            let min_interval = config
                .upstream_groups
                .values()
                .filter_map(|g| g.health_check.as_ref())
                .map(|hc| hc.interval_secs)
                .min()
                .unwrap_or(10);

            // 500ms間隔でシャットダウンフラグをチェック
            let sleep_iterations = (min_interval * 2) as usize; // 500ms × 2 = 1秒
            for _ in 0..sleep_iterations {
                if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                    break;
                }
                cap_safe_sleep(Duration::from_millis(500));
            }
        }

        info!("Health check thread stopped");
    });
}

// SO_REUSEPORT CBPF ロードバランシング
// ====================

// create_reuseport_cbpf_program, attach_reuseport_cbpf は
// crate::system モジュールに移動しました。

/// リスナーソケットを作成する（SO_REUSEPORT + オプションのCBPF振り分け）
///
/// # 引数
/// * `addr` - バインドするアドレス
/// * `balancing` - 振り分け方式
/// * `num_workers` - ワーカースレッド数（CBPF使用時に必要）
/// * `worker_id` - このワーカーのID（0 のワーカーがリスナーごとにCBPFをアタッチ）
pub fn create_listener(
    addr: SocketAddr,
    #[allow(unused_variables)] balancing: ReuseportBalancing,
    #[allow(unused_variables)] num_workers: usize,
    #[allow(unused_variables)] worker_id: usize,
) -> io::Result<TcpListener> {
    // SO_REUSEPORT を有効にして listen する（カスタム io_uring 実装）
    let listener = TcpListener::bind_reuse_port(addr)?;

    // FreeBSD: capsicum が有効なら、このリスナー fd を最小権利へ制限する（F-120 Phase 4）。
    // 全リスナー作成経路（HTTP/H2C/L4）がこの関数を通るため、ここが単一の適用ポイント。
    #[cfg(target_os = "freebsd")]
    if CURRENT_CONFIG.load().global_security.enable_capsicum {
        if let Err(e) = crate::security::capsicum::limit_listener_rights(listener.as_raw_fd()) {
            warn!(
                "[Worker {}] capsicum: failed to limit listener rights for {}: {}",
                worker_id, addr, e
            );
        } else {
            debug!(
                "[Worker {}] capsicum: listener rights limited (CAP_ACCEPT|CAP_EVENT|...) for {}",
                worker_id, addr
            );
        }
    }

    // Linux環境でCBPF振り分けが有効な場合、リスナー（reuseport グループ）ごとに最初のワーカー
    // （worker_id == 0）だけがCBPFプログラムをアタッチする。後続のワーカーはグループに参加し、
    // 自動的にBPFプログラムを継承する。全呼び出し元は 0..num_workers を渡す。
    #[cfg(target_os = "linux")]
    if balancing == ReuseportBalancing::Cbpf && worker_id == 0 {
        let fd = listener.as_raw_fd();
        match attach_reuseport_cbpf(fd, num_workers) {
            Ok(()) => {
                info!(
                    "[Worker {}] CBPF reuseport load balancing enabled on {} (flow hash -> {} workers)",
                    worker_id, addr, num_workers
                );
            }
            Err(e) => {
                // CBPFアタッチに失敗した場合はカーネルデフォルトにフォールバック
                warn!(
                    "[Worker {}] CBPF attach failed on {}, falling back to kernel default: {}",
                    worker_id, addr, e
                );
            }
        }
    }

    Ok(listener)
}

// ====================
// Unix ドメインソケット（UDS）リスナー（F-164）
// ====================

/// AF_UNIX リスナー fd の所有権ラッパー。
///
/// `bind_unix_listener` が返す。TCP と異なり AF_UNIX には `SO_REUSEPORT` が無いため、
/// 各ワーカーが個別に bind するのではなく、この fd を 1 度だけ bind し、各ワーカーは
/// [`OwnedListenerFd::dup_listener`] で `dup(2)` した自分専用の `runtime::TcpListener`
/// を作る（カーネルが accept を分散する）。`Drop` はこの元 fd のみを close する
/// （dup 後の各ワーカーの fd は各自の `TcpListener::drop` で独立に close される）。
#[cfg(unix)]
pub struct OwnedListenerFd {
    fd: std::os::unix::io::RawFd,
    /// bind したソケットファイルのパス（グレースフルシャットダウン時の unlink 用）。
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl OwnedListenerFd {
    /// この fd を `dup(2)` して、ワーカー専用の `runtime::TcpListener` を作る。
    pub fn dup_listener(&self) -> io::Result<TcpListener> {
        let new_fd = unsafe { libc::dup(self.fd) };
        if new_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: dup(2) が返した新規 fd であり、この TcpListener が単独で所有する。
        Ok(unsafe { TcpListener::from_raw_fd_unix(new_fd) })
    }

    /// bind したソケットファイルのパス。
    pub fn path(&self) -> &std::path::Path {
        self.path.as_path()
    }
}

#[cfg(unix)]
impl AsRawFd for OwnedListenerFd {
    fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        self.fd
    }
}

#[cfg(unix)]
impl Drop for OwnedListenerFd {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

/// AF_UNIX ソケットにリッスンする（F-164、`[server].listen` / `[server].listen_cleartext` の
/// `unix:<path>` 形式向け）。
///
/// ワーカー spawn 前に **1 回だけ** 呼ぶ想定のコールドパス関数（起動時のみ）。
///
/// # 挙動
/// - 既存パスが**ソケットである場合に限り** `unlink` してから bind する
///   （stale socket 対応）。通常ファイル・ディレクトリの場合は安全側に倒し、
///   データを消さずにエラーを返す。
/// - ソケットファイルは bind(2) で作られた瞬間から `mode`（`unix_socket_permissions` 由来）より
///   緩くならない（`bind_socket_file`。Linux は bind の前のソケットへの `fchmod(2)`、他の Unix は
///   bind の間だけの umask）。bind 成功後、`chmod(path, mode)` で `mode` ちょうどにする（umask が
///   落としたビットを戻す）。bind の後の AF_UNIX ソケット fd への `fchmod(2)` はソケットの inode を
///   変えるだけでパスのファイルのパーミッションを変えないため、パス経由の `chmod` が必須である
///   （bind 直後〜listen 前に行うため、TOCTOU ウィンドウは他プロセスがまだこの
///   パスを知らない起動シーケンス内に限られる）。
/// - FreeBSD capsicum が有効なら `create_listener` と同じ `limit_listener_rights`
///   をこのリスナー fd にも適用する。
///
/// # 引数
/// * `path` - ソケットファイルパス。
/// * `mode` - bind 直後に設定するパーミッション（例: `0o660`）。
// 理由付き allow: 起動時に 1 度だけ呼ばれるコールドパス（ワーカー spawn 前の bind）。
// `std::fs`/`libc` の同期呼び出しはホットパス（accept 以降のデータプレーン）には
// 一切含まれない。stat/unlink/bind/chmod/listen はすべて libc 直呼びで完結させ、
// clippy::disallowed_methods の対象（std::fs::metadata/remove_file 等）を使わない。
#[cfg(unix)]
pub fn bind_unix_listener(path: &std::path::Path, mode: u32) -> io::Result<OwnedListenerFd> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    // 既存パスがソケットである場合に限り unlink する（stale socket 対応）。
    // 通常ファイル・ディレクトリなら安全側に倒してエラーにする。
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let stat_ret = unsafe { libc::stat(c_path.as_ptr(), &mut st) };
    if stat_ret == 0 {
        if st.st_mode & libc::S_IFMT == libc::S_IFSOCK {
            if unsafe { libc::unlink(c_path.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "refusing to bind unix socket: existing path is not a socket: {}",
                    path.display()
                ),
            ));
        }
    } else {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::NotFound {
            return Err(e);
        }
    }

    // macOS は `socket(2)` の type 引数に `SOCK_NONBLOCK`/`SOCK_CLOEXEC` を受け付けない
    // （libc にも定義が無い）。生の `SOCK_STREAM` で作成して `fcntl` で 2 段設定する
    // （`runtime::reactor::tcp::unix::create_nonblocking_socket` と同じ方針）。
    // 他 OS は 1 syscall で完結させる（挙動不変）。
    #[cfg(target_os = "macos")]
    let fd = {
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        fd
    };
    #[cfg(not(target_os = "macos"))]
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path_bytes = path.as_os_str().as_bytes();
    if path_bytes.len() >= addr.sun_path.len() {
        unsafe { libc::close(fd) };
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unix socket path too long: {}", path.display()),
        ));
    }
    for (i, &b) in path_bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    let addr_len =
        (std::mem::size_of::<libc::sa_family_t>() + path_bytes.len() + 1) as libc::socklen_t;

    // bind(2) が作るソケットファイルを **最初から** `mode` 以下のパーミッションで生成する
    // （bind → chmod の間に緩いパーミッションで見える窓を作らないため）。
    if let Err(e) = bind_socket_file(fd, &addr, addr_len, mode) {
        unsafe { libc::close(fd) };
        return Err(e);
    }

    // Linux では作られたファイルは `mode` から umask が落としたビットを欠くので、chmod で `mode` ちょうどにする。
    // bind の後の AF_UNIX ソケット fd への fchmod(2) はパスのパーミッションに反映されないため、パス経由で行う。
    // bind の後で失敗したら、この bind が作ったソケットファイルも消す（残すと、起動に失敗した後に veil の作った
    // ファイルが残る。B-560）
    if unsafe { libc::chmod(c_path.as_ptr(), mode as libc::mode_t) } != 0 {
        let e = io::Error::last_os_error();
        unsafe {
            libc::close(fd);
            libc::unlink(c_path.as_ptr());
        }
        return Err(e);
    }

    if unsafe { libc::listen(fd, 1024) } != 0 {
        let e = io::Error::last_os_error();
        unsafe {
            libc::close(fd);
            libc::unlink(c_path.as_ptr());
        }
        return Err(e);
    }

    // FreeBSD: capsicum が有効なら、このリスナー fd も最小権利へ制限する
    // （`create_listener` の TCP 経路と同じ適用ポイント）。
    #[cfg(target_os = "freebsd")]
    if CURRENT_CONFIG.load().global_security.enable_capsicum {
        if let Err(e) = crate::security::capsicum::limit_listener_rights(fd) {
            warn!(
                "capsicum: failed to limit unix listener rights for {}: {}",
                path.display(),
                e
            );
        } else {
            debug!(
                "capsicum: unix listener rights limited (CAP_ACCEPT|CAP_EVENT|...) for {}",
                path.display()
            );
        }
    }

    Ok(OwnedListenerFd {
        fd,
        path: path.to_path_buf(),
    })
}

/// 未 bind の AF_UNIX ソケット `fd` を `addr` へ bind する。bind(2) が作るソケットファイルは、作られた瞬間から
/// `mode` より緩くならない（`mode` ちょうどにするのは呼び出し側の `chmod(2)`）。失敗しても `fd` は閉じない。
/// プロセスの umask は Linux では変えず、他の Unix では bind(2) 1 回の間だけ変える。
#[cfg(unix)]
fn bind_socket_file(
    fd: libc::c_int,
    addr: &libc::sockaddr_un,
    addr_len: libc::socklen_t,
    mode: u32,
) -> io::Result<()> {
    let addr_ptr = addr as *const libc::sockaddr_un as *const libc::sockaddr;

    // Linux: bind(2) が作るファイルのモードは「ソケットの inode のモード & ~umask」（net/unix/af_unix.c の
    // unix_bind_bsd: `SOCK_INODE(sock)->i_mode & ~current_umask()`。inode の既定は 0777）。bind の前に
    // fchmod(2) で inode のモードを `mode` にしておけば、ファイルは最初から `mode & ~umask` で作られる。
    // B-541: プロセスの umask には触れない。umask はプロセス全体の値で、以前のように bind の間だけ狭めると、
    // その間に他のスレッド（ログ・ACME、ライブラリとして組み込んだアプリのスレッド）が作るファイル・
    // ディレクトリまで狭いモードになり、2 本が同時に狭めると片方が狭めた値を「元の値」として戻して狭いまま
    // 残った（以後に作るディレクトリには中にファイルを作れない）。umask(2) は seccomp の許可リストにも無く、
    // seccomp を掛けた後に UDS を bind する起動は strict で SIGSYS になっていた（fchmod(2) は許可リストにある）。
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fd` は呼び出し側が作った有効なソケット
        if unsafe { libc::fchmod(fd, mode as libc::mode_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `addr` は `addr_len` バイトまで初期化済みの sockaddr_un
        if unsafe { libc::bind(fd, addr_ptr, addr_len) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    // 他の Unix（FreeBSD・OpenBSD・NetBSD・macOS）: bind の前のソケットへの fchmod(2) がファイルのモードを決めるのは
    // Linux の実装で、移植性が無いので、bind の間だけ umask を `mode` の補集合へ狭める。保存・変更・
    // 復元をプロセス内のロックで 1 つにまとめ、同時に呼んでも狭めた値を残さない。ただし狭めている bind(2) 1 回の
    // 間に他のスレッドが作るファイル・ディレクトリは狭いモードになる（このロックを通らない umask(2) の呼び出し
    // とも並び得る）。
    #[cfg(not(target_os = "linux"))]
    {
        static UMASK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = UMASK_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: umask(2) は失敗しない。bind の直後に元の値へ戻す。`addr` は `addr_len` バイトまで初期化済み
        let old_umask = unsafe { libc::umask((0o777 & !mode) as libc::mode_t) };
        let bind_ret = unsafe { libc::bind(fd, addr_ptr, addr_len) };
        let bind_err = io::Error::last_os_error();
        unsafe { libc::umask(old_umask) };
        if bind_ret != 0 {
            return Err(bind_err);
        }
        Ok(())
    }
}

/// UDS ソケットファイルを unlink する（グレースフルシャットダウン用、F-164）。
///
/// 起動時に veil 自身が bind したソケットファイルのみを対象とする想定
/// （`entry.rs` がシャットダウン経路で呼ぶ）。失敗（既に存在しない等）は警告に留め、
/// シャットダウンを妨げない。
// 理由付き allow: シャットダウン時に高々数回呼ばれるコールドパス。
#[cfg(unix)]
pub fn unlink_unix_socket(path: &std::path::Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = match CString::new(path.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return,
    };
    if unsafe { libc::unlink(c_path.as_ptr()) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::NotFound {
            warn!(
                "failed to unlink unix socket {} during shutdown: {}",
                path.display(),
                e
            );
        }
    } else {
        debug!("unlinked unix socket {} during shutdown", path.display());
    }
}

#[cfg(test)]
#[cfg(unix)]
// 理由付き allow: テスト専用モジュール（起動/イベントループ外）。ソケットファイルの
// 後始末・パーミッション検証・stale ファイル準備に std::fs を使う。
#[allow(clippy::disallowed_methods)]
mod uds_tests {
    use super::*;

    /// F-164: `bind_unix_listener` で bind したソケットへ、各ワーカー相当の
    /// `dup_listener()` で作った `TcpListener` が accept できること。
    /// ランタイムドライバ（io_uring リング）が生成できるか。
    ///
    /// Docker のビルドサンドボックス・seccomp 制限下・古いカーネルでは
    /// `io_uring_setup(2)` が拒否され、`runtime::block_on` が panic する。
    /// 実 I/O を伴うテストはそのような環境ではスキップする
    /// （`runtime::uring::tcp` の `io_uring_available` と同じ方針。E2E で網羅する）。
    #[cfg(veil_rt_uring)]
    fn runtime_driver_available() -> bool {
        crate::runtime::IoUring::new(8, 0).is_ok()
    }

    /// reactor バックエンド（epoll/kqueue）は poller の生成に特別な権限を要さないため
    /// 常に利用可能。
    #[cfg(veil_rt_reactor)]
    fn runtime_driver_available() -> bool {
        true
    }

    #[test]
    fn test_bind_unix_listener_dup_and_accept() {
        if !runtime_driver_available() {
            eprintln!(
                "runtime driver unavailable; skipping test_bind_unix_listener_dup_and_accept"
            );
            return;
        }
        let mut path = std::env::temp_dir();
        path.push(format!("veil-f164-server-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let owned = bind_unix_listener(&path, 0o660).expect("bind_unix_listener");

        // パーミッションが反映されていること。
        let meta = std::fs::metadata(&path).expect("metadata");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o660);

        let listener = owned.dup_listener().expect("dup_listener");

        let connect_path = path.clone();
        let client = std::thread::spawn(move || {
            std::os::unix::net::UnixStream::connect(&connect_path).expect("client connect")
        });

        let peer_addr = crate::runtime::block_on(async move {
            let (_stream, peer_addr) = listener.accept().await.expect("accept");
            peer_addr
        });

        client.join().expect("client thread join");
        assert_eq!(peer_addr, std::net::SocketAddr::from(([127, 0, 0, 1], 0)));

        drop(owned);
        unlink_unix_socket(&path);
        assert!(!path.exists());
    }

    /// stale socket（前回起動が残した既存のソケットファイル）は再 bind 時に
    /// 自動的に unlink されて再利用できること。
    #[test]
    fn test_bind_unix_listener_replaces_stale_socket() {
        let mut path = std::env::temp_dir();
        path.push(format!("veil-f164-stale-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let first = bind_unix_listener(&path, 0o660).expect("first bind");
        drop(first);
        // 最初の bind_unix_listener は自分の fd を close するのみでファイルは
        // unlink しない（プロセス再起動を模すため、意図的にファイルを残す）。
        assert!(path.exists());

        let second = bind_unix_listener(&path, 0o660).expect("stale socket must be replaced");
        drop(second);
        unlink_unix_socket(&path);
    }

    /// 既存パスが通常ファイルの場合は安全側に倒してエラーになること
    /// （データを破壊しない）。
    #[test]
    fn test_bind_unix_listener_refuses_regular_file() {
        let mut path = std::env::temp_dir();
        path.push(format!("veil-f164-regular-{}.sock", std::process::id()));
        std::fs::write(&path, b"not a socket").expect("write regular file");

        let result = bind_unix_listener(&path, 0o660);
        assert!(result.is_err());

        let _ = std::fs::remove_file(&path);
    }

    /// 自分（この試験の実行ファイル）を子プロセスとして起動し、`test` だけを走らせる。umask・seccomp は
    /// プロセス全体に効くので、同じプロセスの他の試験と並べて走らせない（B-541）。子の標準エラーを返す。
    fn run_in_child(test: &str, child_env: &str) -> String {
        let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(child_env, "1")
            .output()
            .expect("spawn child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "child failed ({}): stdout: {stdout} stderr: {stderr}",
            out.status
        );
        // 名前を間違えると 0 件のまま成功する
        assert!(
            stdout.contains("1 passed"),
            "the child did not run {test}: {stdout}"
        );
        stderr.into_owned()
    }

    /// B-541: 複数のスレッドが同時に `bind_unix_listener` を呼んでも、プロセスの umask は元の値のまま残る。Linux では
    /// その間に他のスレッドが作るディレクトリも狭いモードにならない。以前は bind(2) の間だけ umask を狭めて戻して
    /// いたので、他のスレッドが狭めた値を「元の値」として保存して最後に戻すと狭い値が残り、それ以降に作る
    /// ディレクトリには中にファイルを作れなかった（単体試験が 40 回に 1 回、無関係な 44 件の EACCES で落ちた）。
    #[test]
    fn test_bind_unix_listener_keeps_the_process_umask() {
        const CHILD_ENV: &str = "VEIL_B541_UMASK_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            umask_race_body();
            return;
        }
        let report = run_in_child(
            "server::uds_tests::test_bind_unix_listener_keeps_the_process_umask",
            CHILD_ENV,
        );
        eprintln!("{report}");
    }

    /// B-541 の試験の本体（子プロセスで走る）。4 本のスレッドがそれぞれ違うモードで bind を繰り返す間、もう 1 本が
    /// ディレクトリを作ってはモードを確かめる。
    fn umask_race_body() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        const ORIGINAL: libc::mode_t = 0o022;
        const ROUNDS: usize = 1000;
        // SAFETY: 子プロセスの中で umask を決めるだけ
        unsafe { libc::umask(ORIGINAL) };
        let base = std::env::temp_dir().join(format!("veil-b541-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).expect("create the base directory");
        // 元の umask で作るディレクトリのモード（0755）
        let dir_mode = std::fs::metadata(&base)
            .expect("base directory metadata")
            .permissions()
            .mode()
            & 0o777;

        let done = Arc::new(AtomicBool::new(false));
        let creator = {
            let base = base.clone();
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let (mut made, mut narrowed, mut first) = (0usize, 0usize, None);
                while !done.load(Ordering::Relaxed) {
                    let dir = base.join(format!("d{made}"));
                    std::fs::create_dir(&dir).expect("create_dir");
                    let mode = std::fs::metadata(&dir)
                        .expect("directory metadata")
                        .permissions()
                        .mode()
                        & 0o777;
                    if mode != dir_mode {
                        narrowed += 1;
                        first.get_or_insert(mode);
                    }
                    std::fs::remove_dir(&dir).expect("remove_dir");
                    made += 1;
                }
                (made, narrowed, first)
            })
        };
        let binders: Vec<_> = [0o600u32, 0o640, 0o660, 0o700]
            .into_iter()
            .enumerate()
            .map(|(t, mode)| {
                let base = base.clone();
                std::thread::spawn(move || {
                    for i in 0..ROUNDS {
                        let path = base.join(format!("s{t}-{i}"));
                        let fd = bind_unix_listener(&path, mode).expect("bind_unix_listener");
                        let got = std::fs::metadata(&path)
                            .expect("socket metadata")
                            .permissions()
                            .mode()
                            & 0o777;
                        assert_eq!(got, mode, "socket file mode");
                        drop(fd);
                        std::fs::remove_file(&path).expect("remove the socket file");
                    }
                })
            })
            .collect();
        for binder in binders {
            binder.join().expect("binder thread");
        }
        done.store(true, Ordering::Relaxed);
        let (made, narrowed, first) = creator.join().expect("creator thread");
        // SAFETY: 今の値を読んで同じ値へ戻すだけ（子プロセス）
        let now = unsafe {
            let current = libc::umask(0);
            libc::umask(current);
            current
        };
        let _ = std::fs::remove_dir_all(&base);
        eprintln!(
            "directories created: {made}, created with a narrowed mode: {narrowed} (first: {}), umask at the end: {now:03o}",
            first.map_or_else(|| "-".to_string(), |m| format!("{m:03o}"))
        );
        assert_eq!(now, ORIGINAL, "the process umask was left narrowed");
        #[cfg(target_os = "linux")]
        assert_eq!(
            narrowed, 0,
            "directories created while another thread was binding got a narrowed mode"
        );
    }

    /// B-541: Linux ではソケットファイルは bind(2) で作られた瞬間から「`mode` & ~umask」で、`mode` より緩くならない
    /// （bind の前のソケットへの fchmod(2) が決める。プロセスの umask は変えない）。`bind_unix_listener` が返す時点では
    /// `mode` ちょうど。カーネルの振る舞いに頼る性質なので、umask と `mode` の組み合わせごとに確かめる。
    #[test]
    #[cfg(target_os = "linux")]
    fn test_socket_file_is_created_no_looser_than_mode() {
        const CHILD_ENV: &str = "VEIL_B541_MODE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            creation_mode_body();
            return;
        }
        run_in_child(
            "server::uds_tests::test_socket_file_is_created_no_looser_than_mode",
            CHILD_ENV,
        );
    }

    /// B-541 の試験の本体（子プロセスで走る。umask を変える）。
    #[cfg(target_os = "linux")]
    fn creation_mode_body() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("veil-b541-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).expect("create the base directory");
        let path = base.join("s");
        // SAFETY: sockaddr_un は全部 0 で有効な値
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_os_str().as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            addr.sun_path[i] = b as libc::c_char;
        }
        let addr_len =
            (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
        let file_mode = |p: &std::path::Path| {
            std::fs::metadata(p)
                .expect("socket metadata")
                .permissions()
                .mode()
                & 0o777
        };

        for umask in [0o022u32, 0o077, 0o002, 0o000] {
            // SAFETY: 子プロセスの中で umask を決めるだけ
            unsafe { libc::umask(umask) };
            for mode in [0o600u32, 0o640, 0o660, 0o666, 0o700, 0o777] {
                // bind の直後（chmod の前）
                // SAFETY: 引数だけの syscall。返った fd はこの後で閉じる
                let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
                assert!(fd >= 0, "socket: {}", io::Error::last_os_error());
                bind_socket_file(fd, &addr, addr_len, mode).expect("bind_socket_file");
                let created = file_mode(&path);
                // SAFETY: 上で作った fd を 1 度だけ閉じる
                unsafe { libc::close(fd) };
                std::fs::remove_file(&path).expect("remove the socket file");
                assert_eq!(
                    created,
                    mode & !umask,
                    "file mode right after bind(2) (umask {umask:03o}, mode {mode:03o})"
                );

                // 返す時点
                let owned = bind_unix_listener(&path, mode).expect("bind_unix_listener");
                assert_eq!(
                    file_mode(&path),
                    mode,
                    "file mode after bind_unix_listener (umask {umask:03o}, mode {mode:03o})"
                );
                drop(owned);
                std::fs::remove_file(&path).expect("remove the socket file");
            }
            // SAFETY: 今の値を読んで同じ値へ戻すだけ（子プロセス）
            let now = unsafe {
                let current = libc::umask(0);
                libc::umask(current);
                current
            };
            assert_eq!(now, umask, "the process umask changed");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// B-541: `seccomp_mode = "strict"` の下でも UDS のリスナーを bind できる（起動は seccomp を掛けてから UDS を
    /// bind する）。以前の bind は umask(2) を呼び、umask(2) は許可リストに無いので SIGSYS でプロセスごと落ちた。
    #[test]
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn test_bind_unix_listener_under_strict_seccomp() {
        const CHILD_ENV: &str = "VEIL_B541_SECCOMP_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let path =
                std::env::temp_dir().join(format!("veil-b541-sc-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let config = crate::security::SecurityConfig {
                enable_seccomp: true,
                seccomp_mode: crate::security::SeccompMode::Strict,
                enable_landlock: false,
                ..crate::security::SecurityConfig::default()
            };
            if let Err(e) = crate::security::apply_security_restrictions(&config) {
                eprintln!("seccomp unavailable ({e}); skipping");
                return;
            }
            let owned = bind_unix_listener(&path, 0o660).expect("bind_unix_listener");
            drop(owned);
            unlink_unix_socket(&path);
            eprintln!("bound a unix listener under the strict seccomp filter");
            return;
        }
        let report = run_in_child(
            "server::uds_tests::test_bind_unix_listener_under_strict_seccomp",
            CHILD_ENV,
        );
        eprintln!("{report}");
    }
}

// B-696: 起動の途中に届いたリロードの要求は、起動を終えるまで旗に残り、起動を終えてから 1 回だけ処理する
#[cfg(test)]
mod b696_reload_gate_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn reload_request_during_startup_waits_and_runs_once() {
        let started = AtomicBool::new(false);
        let requested = AtomicBool::new(false);
        // 起動の途中に要求が届く（SIGHUP を何度か）: リロードのスレッドが何度見ても取らず、旗に残る
        requested.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            assert!(
                !take_reload_request(&started, &requested),
                "a reload request was taken before the end of startup"
            );
            requested.store(true, Ordering::SeqCst);
        }
        assert!(
            requested.load(Ordering::SeqCst),
            "the request made during startup was dropped"
        );
        // 起動を終えた: 1 回だけ取る
        started.store(true, Ordering::SeqCst);
        assert!(
            take_reload_request(&started, &requested),
            "the request made during startup did not run after startup"
        );
        assert!(
            !take_reload_request(&started, &requested),
            "the request made during startup ran twice"
        );
        // 起動の後の要求は今までどおりすぐ取る
        requested.store(true, Ordering::SeqCst);
        assert!(take_reload_request(&started, &requested));
        assert!(!requested.load(Ordering::SeqCst));
    }

    const CHILD_ENV: &str = "VEIL_B696_TICK_CHILD";

    /// リロードのスレッドの 1 回分（`reload_tick`）が、実物の `STARTUP_COMPLETE`・`RELOAD_FLAG` で起動の印を守る
    /// （述語だけでなく配線を確かめる）。2 つの旗はプロセスに 1 つなので、子プロセスで確かめる
    #[test]
    fn reload_tick_is_gated_by_the_real_startup_flag() {
        if std::env::var_os(CHILD_ENV).is_some() {
            use std::sync::atomic::AtomicUsize;
            let runs = AtomicUsize::new(0);
            let run = || {
                runs.fetch_add(1, Ordering::SeqCst);
            };
            begin_startup();
            RELOAD_FLAG.store(true, Ordering::SeqCst);
            for _ in 0..3 {
                assert!(!reload_tick(run), "the tick ran before the end of startup");
            }
            assert_eq!(
                runs.load(Ordering::SeqCst),
                0,
                "the reload ran during startup"
            );
            assert!(
                RELOAD_FLAG.load(Ordering::SeqCst),
                "the request made during startup was dropped"
            );
            mark_startup_complete();
            assert!(reload_tick(run), "the request did not run after startup");
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            assert!(!RELOAD_FLAG.load(Ordering::SeqCst));
            assert!(!reload_tick(run), "the request ran twice");
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args([
                "--exact",
                "server::b696_reload_gate_tests::reload_tick_is_gated_by_the_real_startup_flag",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .expect("spawn child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "child failed ({}): stdout: {stdout} stderr: {stderr}",
            out.status
        );
        // 名前を間違えると 0 件のまま成功する
        assert!(
            stdout.contains("1 passed"),
            "the child did not run: {stdout}"
        );
    }
}

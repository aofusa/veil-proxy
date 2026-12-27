//! 読み込み済みの設定（LoadedConfig）・設定の読み込み・ホットリロード・load_backend
//!
//! F-233 で `src/config.rs` から移した（中身は変えていない）。

use super::*;

/// 設定読み込みの戻り値型（統一）
pub struct LoadedConfig {
    /// 正規化した待ち受けの列（F-260）。`[server] listen`・`listen_cleartext` は暗黙のリスナーとして先頭に入る。
    /// 添字がリスナーの id（`RuntimeConfig::cleartext` の添字）。UDS のパーミッションも各リスナーが持つ（F-164）。
    pub listeners: Vec<ListenerSpec>,
    /// 既定の ALPN のプロファイル（`[server] http2_enabled`）の TLS 設定。L4 の TLS 終端もこれを使う。
    pub tls_config: Arc<ServerConfig>,
    /// ALPN のプロファイルごとの TLS 設定（使うプロファイルだけ。`AlpnProfile::index` で引く。F-260）
    pub tls_profiles: [Option<Arc<ServerConfig>>; crate::tls_reload::ALPN_PROFILE_COUNT],
    /// TLS証明書パス（ログ・表示用）
    pub tls_cert_path: String,
    /// TLS秘密鍵パス（ログ・表示用）
    pub tls_key_path: String,
    /// 証明書の自動リロードを有効にするか（F-03）
    pub tls_auto_reload: bool,
    /// 証明書リロードチェック間隔（秒、F-03）
    pub tls_reload_interval_secs: u64,
    /// 設定された TLS 暗号スイート（F-50、リロード時の再構築用）
    pub tls_cipher_suites: Vec<String>,
    /// TLS証明書（PEM形式、事前読み込み済み）
    ///
    /// Landlock適用前に読み込まれた証明書データ。
    /// HTTP/3ではmemfd経由でquicheに渡すことで、
    /// Landlockによるファイルシステム制限下でも動作可能。
    pub tls_cert_pem: Arc<Vec<u8>>,
    /// TLS秘密鍵（PEM形式、事前読み込み済み）
    ///
    /// Landlock適用前に読み込まれた秘密鍵データ。
    /// HTTP/3ではmemfd経由でquicheに渡す。
    pub tls_key_pem: Arc<Vec<u8>>,
    /// 統合ルーティング（唯一のルーティング方式）
    pub route: Arc<Vec<Route>>,
    /// 最適化ルーター（Phase 1-4最適化適用）
    pub optimized_router: Arc<routing::OptimizedRouter>,
    pub ktls_config: KtlsConfig,
    pub reuseport_balancing: ReuseportBalancing,
    /// 接続を負荷に見合う本数のワーカーへ集約する（F-303）
    pub concentrate_connections: bool,
    pub num_threads: usize,
    /// Huge Pages (Large OS Pages) を有効化するかどうか
    pub huge_pages_enabled: bool,
    /// グローバルセキュリティ設定
    pub global_security: GlobalSecurityConfig,
    /// ログ設定
    pub logging: LoggingConfigSection,
    /// Prometheusメトリクス設定
    pub prometheus_config: PrometheusConfig,
    /// 管理 API 設定（F-20）
    #[cfg(feature = "admin")]
    pub admin_config: AdminConfig,
    /// 構造化アクセスログ設定（F-21）
    #[cfg(feature = "access-log")]
    pub access_log_config: crate::access_log::AccessLogConfig,
    /// OpenTelemetry 設定（F-10）
    pub opentelemetry: OpenTelemetryConfig,
    /// Upstream グループ（健康チェック用）
    pub upstream_groups: Arc<HashMap<String, Arc<UpstreamGroup>>>,
    /// HTTP/2 を有効化するかどうか（`[server] http2_enabled`。TLS のリスナーの `http2` の既定）
    #[cfg(feature = "http2")]
    pub http2_enabled: bool,
    /// HTTP/2 設定（詳細設定）
    #[cfg(feature = "http2")]
    pub http2_config: Http2ConfigSection,
    /// HTTP/3 設定（詳細設定）
    #[cfg(feature = "http3")]
    pub http3_config: Http3ConfigSection,
    /// WASM Filter Engine（WASM機能が有効な場合）
    #[cfg(feature = "wasm")]
    pub wasm_filter_engine: Option<Arc<crate::wasm::FilterEngine>>,
    /// パフォーマンス設定
    pub performance: PerformanceConfigSection,
    /// グレースフルシャットダウンタイムアウト（秒）
    pub graceful_shutdown_timeout_secs: u64,
    /// L4 プロキシリスナー設定（F-18）
    #[cfg(feature = "l4-proxy")]
    pub l4_listeners: Vec<L4ListenerConfig>,
}

// ====================
// ホットリロード対応のランタイム設定
// ====================
//
// ArcSwap を使用することで、設定変更時にロックフリーで
// 新しい設定に切り替えることができます。
//
// ## メリット
// - 読み込みはロックフリーで非常に高速（数ナノ秒）
// - 設定更新中もリクエスト処理を継続可能
// - 古い設定を参照中のリクエストは安全に完了
//
// ## 使用方法
// ```rust
// // 設定の読み込み（ロックフリー）
// let config = CURRENT_CONFIG.load();
//
// // 設定の更新（アトミック）
// CURRENT_CONFIG.store(Arc::new(new_config));
// ```

/// ランタイムで使用する設定（ホットリロード対応）
///
/// 一部のフィールドはホットリロード機能のために保持されているが、
/// 現在は読み取られていない（将来的にTLS再設定などで使用予定）
pub struct RuntimeConfig {
    /// 統合ルーティング（唯一のルーティング方式）
    pub route: Arc<Vec<Route>>,
    /// 最適化ルーター（Phase 1-4最適化適用）
    pub optimized_router: Arc<routing::OptimizedRouter>,
    /// TLS設定（ホットリロード時の参照用）
    pub tls_config: Option<Arc<ServerConfig>>,
    /// kTLS設定（ホットリロード時の参照用）
    pub ktls_config: Arc<KtlsConfig>,
    /// 平文のリスナーの受け入れ方（F-200）。リスナーの id で引く（TLS のリスナーの添字は使わない。F-260）。
    /// ホットリロード対象（リスナーの列が変わらないときだけ差し替える）。
    pub cleartext: Arc<[CleartextPolicy]>,
    /// グローバルセキュリティ設定（ホットリロード時の参照用）
    pub global_security: Arc<GlobalSecurityConfig>,
    /// Prometheusメトリクス設定
    pub prometheus_config: Arc<PrometheusConfig>,
    /// 管理 API 設定（F-20）
    #[cfg(feature = "admin")]
    pub admin_config: Arc<AdminConfig>,
    /// 構造化アクセスログ設定（F-21）
    #[cfg(feature = "access-log")]
    pub access_log_config: Arc<crate::access_log::AccessLogConfig>,
    /// Upstream グループ（健康チェック用）
    pub upstream_groups: Arc<HashMap<String, Arc<UpstreamGroup>>>,
    /// HTTP/2 有効化フラグ
    #[cfg(feature = "http2")]
    pub http2_enabled: bool,
    /// HTTP/2 設定（詳細設定）
    #[cfg(feature = "http2")]
    pub http2_config: Http2ConfigSection,
    /// HTTP/3 設定（圧縮設定の解決に使用）
    #[cfg(feature = "http3")]
    pub http3_config: Http3ConfigSection,
    /// WASM Filter Engine（WASM機能が有効な場合）
    #[cfg(feature = "wasm")]
    pub wasm_filter_engine: Option<Arc<crate::wasm::FilterEngine>>,
    /// パフォーマンス設定（Via header, chunk size等）
    pub performance: PerformanceConfigSection,
    /// L4 プロキシリスナー設定（F-18）
    #[cfg(feature = "l4-proxy")]
    pub l4_listeners: Arc<Vec<L4ListenerConfig>>,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            route: Arc::new(Vec::new()),
            optimized_router: Arc::new(routing::OptimizedRouter::new()),
            tls_config: None,
            ktls_config: Arc::new(KtlsConfig::default()),
            cleartext: Arc::new([]),
            global_security: Arc::new(GlobalSecurityConfig::default()),
            prometheus_config: Arc::new(PrometheusConfig::default()),
            #[cfg(feature = "admin")]
            admin_config: Arc::new(AdminConfig::default()),
            #[cfg(feature = "access-log")]
            access_log_config: Arc::new(crate::access_log::AccessLogConfig::default()),
            upstream_groups: Arc::new(HashMap::new()),
            #[cfg(feature = "http2")]
            http2_enabled: false,
            #[cfg(feature = "http2")]
            http2_config: Http2ConfigSection::default(),
            #[cfg(feature = "http3")]
            http3_config: Http3ConfigSection::default(),
            #[cfg(feature = "wasm")]
            wasm_filter_engine: None,
            performance: PerformanceConfigSection::default(),
            #[cfg(feature = "l4-proxy")]
            l4_listeners: Arc::new(Vec::new()),
        }
    }
}

/// グローバルな設定保持用（ホットリロード対応）
/// 読み込みはロックフリーで非常に高速
pub static CURRENT_CONFIG: Lazy<ArcSwap<RuntimeConfig>> =
    Lazy::new(|| ArcSwap::from_pointee(RuntimeConfig::default()));

/// unix の既定の設定ファイルのパス（F-247。ビルド時の `VEIL_DEFAULT_CONFIG_PATH` が無いとき）
#[cfg(not(windows))]
const UNIX_DEFAULT_CONFIG_PATH: &str = "/etc/veil/config.toml";

// F-247: ビルド時の環境変数 `VEIL_DEFAULT_CONFIG_PATH` があればその値（ソースからビルドする BSD の ports が、
// `/usr/local/etc` などその OS の prefix を入れる。build.rs が絶対パスであることを検査する）。
/// The configuration file read when neither `-c` nor `VEIL_CONFIG` is given.
///
/// This is `VEIL_DEFAULT_CONFIG_PATH` when it was set at build time, otherwise `/etc/veil/config.toml`
/// on unix and `%ProgramData%\veil\config.toml` on Windows.
pub fn default_config_path() -> PathBuf {
    if let Some(p) = option_env!("VEIL_DEFAULT_CONFIG_PATH") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    #[cfg(windows)]
    {
        // ProgramData が無い（サービスの特殊な環境など）ときは既定の場所に落とす
        let base = std::env::var_os("ProgramData")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("veil").join("config.toml")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(UNIX_DEFAULT_CONFIG_PATH)
    }
}

// F-247: 起動ログとエラーの文に出す
/// Where the configuration file path came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPathSource {
    /// `-c` / `--config`.
    CommandLine,
    /// The `VEIL_CONFIG` environment variable.
    Environment,
    /// [`default_config_path`].
    Default,
}

impl ConfigPathSource {
    /// A short label for logs and error messages.
    pub fn describe(self) -> &'static str {
        match self {
            ConfigPathSource::CommandLine => "-c",
            ConfigPathSource::Environment => "VEIL_CONFIG",
            ConfigPathSource::Default => "default path",
        }
    }
}

// F-247: 環境変数は引数で受け取る（試験で環境を書き換えないため）
/// Chooses the configuration file: `-c`, then `VEIL_CONFIG` (ignored when empty), then
/// [`default_config_path`].
pub fn resolve_config_path(
    cli: Option<PathBuf>,
    env_value: Option<std::ffi::OsString>,
) -> (PathBuf, ConfigPathSource) {
    if let Some(p) = cli {
        return (p, ConfigPathSource::CommandLine);
    }
    if let Some(v) = env_value.filter(|v| !v.is_empty()) {
        return (PathBuf::from(v), ConfigPathSource::Environment);
    }
    (default_config_path(), ConfigPathSource::Default)
}

/// グローバルな設定ファイルパス（ホットリロード用）
/// コマンドライン引数で指定されたパス、またはデフォルトパスを保持
pub static CONFIG_PATH: Lazy<ArcSwap<PathBuf>> =
    Lazy::new(|| ArcSwap::from_pointee(default_config_path()));

/// 設定を読み込んで入れ替える処理を 1 つずつにする錠（B-622）。
///
/// 握るのは、入れ替える読み込み（[`reload_config`]: 読み込み・`CURRENT_CONFIG` の入れ替え・静的配信のルートの
/// ハンドルの後片付け〈`cache::root::after_store`〉・監視の付け直し〈`cache::watch::after_reload`〉まで）と、VDS の
/// 手伝いのスレッドの適用（オーバーレイの差し替えから、読み直し、断ったときの戻しまで。`vds::apply_overlay_file_side`）。
/// 制御プレーンのスレッドだけが握り、要求の経路・ワーカーは握らない。以前は錠が無く、SIGHUP・管理 API のリロードと
/// VDS の適用が同時に走ると、(1) 読み込みの番号（`cache::root::begin_load`）が入れ違い、後に終わった読み込みの
/// 後片付けが、入れた設定のルートのハンドルを退かせた（その設定のキャッシュが効かない）・先に読み込んだ設定が後から
/// 入って、後から読み込んだ設定を上書きした。(2) 手伝いのスレッドが差し替えてから戻すまでの間の、まだ受け入れて
/// いないスナップショットを、別のスレッドの読み込みが拾えた。
/// 起動の読み込み（`load_config`）と、`veil -t`・ライブラリの事前の検査（`test_config_for_startup`・`test_config_file`）は
/// 入れ替えないので握らない。起動の入れ替え（`run_server` の `CURRENT_CONFIG.store`）は、VDS のスレッドとリロードの
/// スレッドを作る前に済む。
static CONFIG_INSTALL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 設定の入れ替えの錠（[`CONFIG_INSTALL`]）を握っている印。[`reload_config_locked`] へ渡す（錠を 2 度握らない）
pub(crate) struct ConfigInstallGuard {
    _held: std::sync::MutexGuard<'static, ()>,
}

/// 設定の入れ替えの錠を握る（B-622）。錠が守るのは、VDS の適用のオーバーレイの差し替えと戻し。読み込みの途中の panic で
/// 毒になった錠も、そのまま握る（適用の側の番人が巻き戻しの中でオーバーレイを戻すので、1 回の panic で後のリロードを
/// 全部止めない）
pub(crate) fn lock_config_install() -> ConfigInstallGuard {
    // 試験だけ: ほかのスレッドが握っていて待つことを、試験の差し込み口へ知らせる（試験の同期に使う。眠らずに待ち合わせる）
    #[cfg(test)]
    if matches!(
        CONFIG_INSTALL.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ) {
        install_test_hook::at("waiting");
    }
    ConfigInstallGuard {
        _held: CONFIG_INSTALL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    }
}

/// 設定の入れ替えの錠の試験の差し込み口（B-622）。置いたスレッドの読み込みだけに効く（同じプロセスで並んで走る
/// ほかの試験の読み込みには効かない）
#[cfg(test)]
pub(crate) mod install_test_hook {
    use std::cell::RefCell;

    type Hook = Box<dyn Fn(&'static str)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// このスレッドの差し込み口を置く。段は `"waiting"`（錠をほかのスレッドが握っていて、待つ前）・`"loaded"`（入れ替える
    /// 読み込みが読み込みを終え、入れ替える前）・`"swapped"`（VDS の適用がオーバーレイを差し替えた直後）。置く試験は
    /// 平文のリスナーの設定を子のプロセスで読み込む（Linux・http2）
    #[cfg(all(target_os = "linux", feature = "http2"))]
    pub(crate) fn set(hook: impl Fn(&'static str) + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    pub(crate) fn at(stage: &'static str) {
        HOOK.with(|h| {
            if let Some(hook) = h.borrow().as_ref() {
                hook(stage);
            }
        });
    }
}

/// 設定をホットリロードする
///
/// 実行中のリクエストは古い設定を参照し続け、
/// 新規リクエストは新しい設定を使用します。
///
/// 設定の入れ替えの錠（B-622）を握り、読み込みから入れ替えの後片付けまでを、ほかのリロード・VDS の適用と重ねずに行う。
///
/// ## TLS に関する注意
///
/// 設定のリロードは `[tls]` の**設定**を起動時のものから引き継ぎ、読み直しません。証明書・秘密鍵の**ファイル**は、
/// 証明書のリロードのスレッド（SIGHUP・管理 API・`auto_reload` / ACME のときは定期の確かめ）が読み直します。
/// このスレッドはサンドボックスの前に起動していて、Landlock の外で動きます。
pub fn reload_config(path: &Path) -> io::Result<()> {
    let held = lock_config_install();
    reload_config_locked(path, &held)
}

/// [`reload_config`] の本体。設定の入れ替えの錠を握って呼ぶ（VDS の手伝いのスレッドは、オーバーレイを差し替える前に
/// 錠を握り、差し替えたまま読み直す。B-622）
pub(crate) fn reload_config_locked(path: &Path, _held: &ConfigInstallGuard) -> io::Result<()> {
    let loaded = load_config_without_tls(path)?;
    #[cfg(test)]
    install_test_hook::at("loaded");

    // 現在のTLS設定を維持（ホットリロード対象外）
    let current = CURRENT_CONFIG.load();

    // キャッシュをクリア（設定変更時）
    loaded.optimized_router.clear_cache();

    let runtime_config = RuntimeConfig {
        route: loaded.route,
        optimized_router: loaded.optimized_router,
        // TLS設定は起動時のものを維持（セキュリティ上の理由）
        tls_config: current.tls_config.clone(),
        ktls_config: current.ktls_config.clone(),
        // F-260: 平文の方針の表はリスナーの id で引くので、リスナーの列が起動時と同じときだけ差し替える
        // （列が変わったリロードは警告済みで、待ち受けは起動時のまま）
        cleartext: if same_listener_set(&loaded.listeners) {
            cleartext_table(&loaded.listeners)
        } else {
            current.cleartext.clone()
        },
        global_security: Arc::new(loaded.global_security),
        prometheus_config: Arc::new(loaded.prometheus_config),
        #[cfg(feature = "admin")]
        admin_config: Arc::new(loaded.admin_config),
        #[cfg(feature = "access-log")]
        access_log_config: Arc::new(loaded.access_log_config),
        upstream_groups: loaded.upstream_groups,
        #[cfg(feature = "http2")]
        http2_enabled: loaded.http2_enabled,
        #[cfg(feature = "http2")]
        http2_config: loaded.http2_config,
        #[cfg(feature = "http3")]
        http3_config: loaded.http3_config,
        // B-383: リロードで作り直したエンジン（以前は起動時のものを使い続け、足した・変えたフィルタが黙って効かなかった）
        #[cfg(feature = "wasm")]
        wasm_filter_engine: loaded.wasm_filter_engine,
        performance: loaded.performance.clone(),
        // L4 リスナーはホットリロード対象外（再起動が必要）
        #[cfg(feature = "l4-proxy")]
        l4_listeners: current.l4_listeners.clone(),
    };

    // アトミックに設定を入れ替え
    // `[prometheus] enabled` を記録側の実行時スイッチへ反映する（以前は設定ロード時に
    // 一度も呼ばれておらず、無効設定・既定値でも毎リクエストのメトリクス記録が走っていた）。
    crate::metrics::set_metrics_runtime_enabled(runtime_config.prometheus_config.enabled);
    // B-289: リロードで作り直したサーキットブレーカー（Closed から始まる）の状態ゲージを出す
    #[cfg(feature = "metrics")]
    for group in runtime_config.upstream_groups.values() {
        group.export_circuit_state();
    }
    crate::l7::set_max_buffered_request_body(&runtime_config.route);
    crate::metrics::set_host_labels(&runtime_config.route);
    crate::path_norm::set_request_mode(
        runtime_config.global_security.path_normalization,
        runtime_config.global_security.escaped_slashes,
    );
    #[cfg(feature = "access-log")]
    crate::logging::set_access_log_enabled(runtime_config.access_log_config.enabled);
    crate::trust_store::commit_default(loaded.default_ca);
    // F-425: 使い回すモジュールの組の一覧を、入れる設定のものに替える（引き継いだエンジンも。ワーカーは、使わなくなった組の
    // インスタンスを手放す）。設定を入れ替える前に置く: 新しい設定の要求が、一覧に無い組を使うことは無い
    #[cfg(feature = "wasm")]
    if let Some(engine) = &runtime_config.wasm_filter_engine {
        engine.residents().adopt(loaded.wasm_residents);
    }
    // F-425: 作り直したリロードなら、替わるエンジン
    #[cfg(feature = "wasm")]
    let replaced = current.wasm_filter_engine.clone().filter(|old| {
        let new = runtime_config.wasm_filter_engine.as_ref();
        !new.is_some_and(|new| Arc::ptr_eq(old, new))
    });
    CURRENT_CONFIG.store(Arc::new(runtime_config));
    // 替わったエンジンの使い回すインスタンスを、どのワーカーも手放せるようにする（Wasm の要求の来ないワーカーは、先に作った
    // インスタンスを持ち続ける）。処理中の要求は、終わるまで前のインスタンスを使う
    #[cfg(feature = "wasm")]
    if let Some(old) = replaced {
        old.residents().retire();
    }
    // B-621: この読み込みで使わなくなった静的配信のルートのハンドルを退かせ、その id と落ちたハンドルの id のエントリを
    // キャッシュから除く（ルートの先が変わったリロードは新しいハンドル・新しい id なので、前の先のエントリは引かれない）
    crate::cache::root::after_store();
    // B-546: 開けなかった先を待っていたルートの監視を付け直す。N6（B-621 の 2 回目）: 読み込みが別のディレクトリの
    // ハンドルを持ったルートの監視を、そのディレクトリへ付け直す（読み込みの登録は記録するだけ。後の段で失敗した
    // 読み込みは、動いている設定が配るディレクトリから監視を外さない）
    #[cfg(feature = "cache")]
    crate::cache::watch::after_reload();

    // B-511: 証明書のファイルは、証明書のリロードのスレッドが SIGHUP・管理 API・定期の確かめで読み直す。ここで
    // 引き継ぐのは `[tls]` の設定（暗号・クライアント証明書など）だけ。以前の文（証明書は再起動まで替わらない）は、
    // リロードのスレッドのある構成では誤りだった
    if TLS_RELOADER_ACTIVE.load(std::sync::atomic::Ordering::Acquire) {
        info!("Configuration reloaded successfully ([tls] settings are kept from startup; certificate files are re-read on SIGHUP)");
    } else {
        info!("Configuration reloaded successfully");
    }
    Ok(())
}

/// ホットリロード用の設定（TLS証明書を除く）
///
/// `[tls]` の設定は起動時のものを引き継ぎ、証明書・鍵のファイルは証明書のリロードのスレッド
/// （Landlock の外）が読み直すため、ホットリロード時はルーティング設定等のみを更新します。
pub struct LoadedConfigWithoutTls {
    /// 解決済みの `[tls_client] ca`（`reload_config` が最後に反映する。F-259）
    pub default_ca: crate::trust_store::PendingDefault,
    /// 統合ルーティング（唯一のルーティング方式）
    pub route: Arc<Vec<Route>>,
    /// 最適化ルーター（Phase 1-4最適化適用）
    pub optimized_router: Arc<routing::OptimizedRouter>,
    pub global_security: GlobalSecurityConfig,
    pub prometheus_config: PrometheusConfig,
    #[cfg(feature = "admin")]
    pub admin_config: AdminConfig,
    /// 構造化アクセスログ設定（F-21）
    #[cfg(feature = "access-log")]
    pub access_log_config: crate::access_log::AccessLogConfig,
    pub upstream_groups: Arc<HashMap<String, Arc<UpstreamGroup>>>,
    #[cfg(feature = "http2")]
    pub http2_enabled: bool,
    #[cfg(feature = "http2")]
    pub http2_config: Http2ConfigSection,
    #[cfg(feature = "http3")]
    pub http3_config: Http3ConfigSection,
    /// 正規化した待ち受けの列（平文の方針の表の元。F-260）
    pub listeners: Vec<ListenerSpec>,
    pub performance: PerformanceConfigSection,
    /// リロードで作り直した WASM のエンジン（B-383）
    #[cfg(feature = "wasm")]
    pub wasm_filter_engine: Option<Arc<crate::wasm::FilterEngine>>,
    /// ルートが使う `instance_reuse` のモジュールの組の一覧（F-425。設定を入れ替えるときにエンジンへ置く）
    #[cfg(feature = "wasm")]
    pub wasm_residents: Arc<crate::wasm::ResidentSet>,
}

/// リロード時に設定ファイルを読む唯一の入口（F-178）。
///
/// FreeBSD の capability mode では絶対パスの `open` が `ECAPMODE` になるため、`cap_enter` 前に
/// 登録した親ディレクトリ fd から `openat` で読む（`security::capsicum::read_config_file`）。
/// 未登録（capability mode を使わない構成・他 OS）は従来どおり `fs::read_to_string`。
// 理由付き allow: リロード・設定検証時のみ実行されるコールドパス（データプレーン非経由）。
#[allow(clippy::disallowed_methods)]
pub(super) fn read_config_source(path: &Path) -> io::Result<String> {
    #[cfg(target_os = "freebsd")]
    if let Some(res) = crate::security::capsicum::read_config_file(path) {
        return res;
    }
    read_config_text(path)
}

/// 設定ファイルの本文を読む（起動・リロード・検証の全経路の入口）。
///
/// API ライブラリのモード（`handler` feature でフック設定済み）では、ファイルが無ければ
/// 空文字（= ライブラリ既定設定とコード側の上書きだけで起動する）を返す。
// 理由付き allow: 起動・リロード・設定検証時のみ実行されるコールドパス（データプレーン非経由）。
#[allow(clippy::disallowed_methods)]
pub(crate) fn read_config_text(path: &Path) -> io::Result<String> {
    #[cfg(feature = "handler")]
    if crate::config_override::library_mode() && !path.exists() {
        return Ok(String::new());
    }
    // B-463: Windows の既定のパスは特権の無い利用者も先に作れる場所（%ProgramData%）にあるので、所有者が管理者・
    // SYSTEM・veil を動かす利用者で、他に書き換えを許していないファイルだけを読む（起動・リロードのたびに）
    #[cfg(windows)]
    {
        super::win_trust::read_config(path, &default_config_path())
    }
    #[cfg(not(windows))]
    {
        fs::read_to_string(path)
    }
}

/// リロードでは反映できない待ち受け関連の設定の写し（起動時の値と比べる）。
#[derive(Clone, Debug, PartialEq, Default)]
pub(super) struct ListenerSettings {
    listen: Option<String>,
    listen_cleartext: Option<String>,
    threads: Option<usize>,
    http2_enabled: bool,
    http3_enabled: bool,
    http3_listen: Option<String>,
    /// `[[listener]]`（F-260。リロードで変えられるのは平文の方針だけなので、それ以外を比べる）
    listener: Vec<ListenerConfigSection>,
    /// `[[l4]]` の (name, listen, protocol, Wasm のフィルタ)
    l4: Vec<(String, String, String, L4Filters)>,
}

/// `[[l4]]` のリスナー 1 つの、Wasm のモジュールと解決した設定（`wasm` の無いビルドは空）
type L4Filters = Vec<(String, Option<Arc<[u8]>>)>;

impl ListenerSettings {
    pub(super) fn from_config(config: &Config) -> Self {
        Self {
            listen: config.server.listen.clone(),
            listen_cleartext: config.server.listen_cleartext.clone(),
            threads: config.server.threads,
            http2_enabled: config.server.http2_enabled,
            http3_enabled: config.http3.enabled,
            http3_listen: config.http3.listen.clone(),
            listener: config
                .listener
                .iter()
                .flatten()
                .map(|l| ListenerConfigSection {
                    allow_http: None,
                    allow_h2c: None,
                    secure_redirect: None,
                    redirect_to: None,
                    ..l.clone()
                })
                .collect(),
            #[cfg(feature = "l4-proxy")]
            l4: config
                .l4
                .iter()
                .flatten()
                .map(|l| {
                    // Wasm のフィルタと解決した設定の違いも、リロードでは反映されない（B-1182）
                    #[cfg(feature = "wasm")]
                    let filters = l4_wasm_modules(l, config.wasm.as_ref())
                        .into_iter()
                        .map(|m| (m.name, m.configuration))
                        .collect();
                    #[cfg(not(feature = "wasm"))]
                    let filters = Vec::new();
                    (
                        l.name.clone(),
                        l.listen.clone(),
                        format!("{:?}", l.protocol),
                        filters,
                    )
                })
                .collect(),
            #[cfg(not(feature = "l4-proxy"))]
            l4: Vec::new(),
        }
    }

    /// `self`（起動時）と `new`（リロード後）で違う項目名を返す。
    pub(super) fn changed_keys(&self, new: &Self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        if self.listen != new.listen {
            keys.push("server.listen");
        }
        if self.listen_cleartext != new.listen_cleartext {
            keys.push("server.listen_cleartext");
        }
        if self.threads != new.threads {
            keys.push("server.threads");
        }
        if self.http2_enabled != new.http2_enabled {
            keys.push("server.http2_enabled");
        }
        if self.http3_enabled != new.http3_enabled {
            keys.push("http3.enabled");
        }
        if self.http3_listen != new.http3_listen {
            keys.push("http3.listen");
        }
        if self.listener != new.listener {
            keys.push("listener");
        }
        if self.l4 != new.l4 {
            keys.push("l4");
        }
        keys
    }
}

/// 起動時に有効になった待ち受け関連の設定（リロードの比較の基準）
static STARTUP_LISTENERS: std::sync::OnceLock<ListenerSettings> = std::sync::OnceLock::new();

/// 起動時に開いたリスナーの列（F-260）。リロードで平文の方針の表を差し替えてよいかの判定と、
/// リロード後の Alt-Svc（実際に開いている HTTP/3 のポート）に使う。
static STARTUP_LISTENER_SPECS: std::sync::OnceLock<Vec<ListenerSpec>> = std::sync::OnceLock::new();

/// 起動時の、要求の段を走らせるスレッドの数（ワーカーはリロードで増減しない。F-425）
#[cfg(feature = "wasm")]
static STARTUP_WORKER_THREADS: std::sync::OnceLock<crate::wasm::WorkerThreads> =
    std::sync::OnceLock::new();

/// `config` で起動したときの、要求の段を走らせるスレッドの数
#[cfg(feature = "wasm")]
pub(super) fn worker_threads(
    config: &Config,
    listeners: &[ListenerSpec],
) -> crate::wasm::WorkerThreads {
    let default = server_threads(config);
    crate::wasm::WorkerThreads {
        requests: ListenerSpec::request_threads(listeners, default),
        instances: ListenerSpec::instance_threads(listeners, default),
    }
}

/// リロードのエンジンの枠を数えるスレッドの数。ワーカーは起動の時のまま。先に作る数は、平文のリスナーの方針がリロードで
/// 替わり得るので、少ない方で数える
#[cfg(feature = "wasm")]
fn reload_worker_threads(
    config: &Config,
    listeners: &[ListenerSpec],
) -> crate::wasm::WorkerThreads {
    let new = worker_threads(config, listeners);
    STARTUP_WORKER_THREADS
        .get()
        .map_or(new, |startup| crate::wasm::WorkerThreads {
            requests: startup.requests,
            instances: startup.instances.min(new.instances),
        })
}

/// `[server] threads`（未指定または 0 なら CPU の数）
fn server_threads(config: &Config) -> usize {
    match config.server.threads {
        Some(n) if n > 0 => n,
        _ => num_cpus::get(),
    }
}

/// リロードで読んだリスナーの列が、起動時に開いた列と同じ並び（名前・アドレス・TLS か）か
fn same_listener_set(new: &[ListenerSpec]) -> bool {
    STARTUP_LISTENER_SPECS
        .get()
        .is_none_or(|old| listener_identity(old) == listener_identity(new))
}

/// リロードした設定が起動時の待ち受け設定と違えば、再起動が要ることを 1 回警告する。
fn warn_listener_changes(config: &Config) {
    let Some(startup) = STARTUP_LISTENERS.get() else {
        return;
    };
    let keys = startup.changed_keys(&ListenerSettings::from_config(config));
    if !keys.is_empty() {
        warn!(
            "Listener settings changed ({}); these are not applied by reload, restart veil to apply them",
            keys.join(", ")
        );
    }
}

/// 起動時の `[vds] runtime_keys`（リロードの比較の基準。F-391）
#[cfg(feature = "vds")]
static STARTUP_VDS_RUNTIME_KEYS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// リロードした設定の `[vds] runtime_keys` が起動時と違えば、再起動が要ることを 1 回警告する（制御プレーンへの許しは
/// 起動時にだけ読む。F-391）。並びと重複は許しを変えないので比べない
#[cfg(feature = "vds")]
fn warn_vds_runtime_keys_change(config: &Config) {
    let Some(startup) = STARTUP_VDS_RUNTIME_KEYS.get() else {
        return;
    };
    let new = &config.vds.runtime_keys;
    if !startup.iter().all(|k| new.contains(k)) || !new.iter().all(|k| startup.contains(k)) {
        warn!(
            "[vds] runtime_keys changed; it is read only at startup and is not applied by reload, restart veil to apply it"
        );
    }
}

/// TLS証明書を除いた設定をロード（ホットリロード用）
///
/// 証明書・鍵のファイルは証明書のリロードのスレッド（Landlock の外）が読み直すため、
/// この関数ではTLS関連の読み込みをスキップします。
// 理由付き allow: 起動・リロード・設定検証時のみ実行されるコールドパス（データプレーン非経由）。
#[allow(clippy::disallowed_methods)]
pub(super) fn load_config_without_tls(path: &Path) -> io::Result<LoadedConfigWithoutTls> {
    // B-657: 読み込み 1 回の守り（戻る・誤り・panic で、クライアントへ返すファイルの限りを外す）。限るかは、この読み込みが
    // 当てたオーバーレイが決める（`config_override::apply_to_toml_str`）
    #[cfg(all(target_os = "linux", feature = "vds"))]
    let _served = super::ServedFileLoad::begin();
    let config_str = read_config_source(path)?;
    // ホットリロード時も --override は同じグローバル集合が適用される
    // （src/config_override.rs の単一チョークポイント経由）。
    let mut config: Config = crate::config_override::apply_to_toml_str_at(path, &config_str)?;

    // F-178: capability mode 中のリロードは、cap_enter 後でも動く変更だけを受け入れる
    // （グローバルな状態を書き換える処理より前に判定し、拒否時は何も変えずに前の設定を保つ）。
    // `validate_config` のパス存在チェックより先に行い、拒否の理由をそのままログに出す。
    #[cfg(target_os = "freebsd")]
    if crate::security::capsicum::is_capability_mode() {
        check_capability_mode_reload(&config)?;
    }

    // 設定ファイルのバリデーション
    validate_config(&config)?;
    warn_unbuilt_sections(&config);
    warn_listener_changes(&config);
    #[cfg(feature = "vds")]
    warn_vds_runtime_keys_change(&config);
    let listeners = normalize_listeners(&config)?;

    // F-259: 外向きの TLS の既定の信頼アンカーは先に解決するだけで公開しない。上流の `intern`
    // （`tls_ca` を書かない mTLS の設定が既定を使う）はこのスレッドの間だけ未反映の値を見て、
    // 反映（`commit_default`）は `reload_config` がリロードの最後まで通ったときだけ行う。
    // サンドボックス下で初めて `"system"` が現れたらここで拒否する
    let default_ca = crate::trust_store::resolve_default(&config.tls_client.ca)
        .map_err(|e| io::Error::new(e.kind(), format!("[tls_client] ca: {e}")))?;
    let _pending_ca = crate::trust_store::PendingGuard::new(&default_ca);

    // HTTP/2・HTTP/3・H2C 設定を読み込み
    #[cfg(feature = "http2")]
    let http2_enabled = config.server.http2_enabled;
    #[cfg(feature = "http2")]
    let http2_config = config.http2.clone();
    #[cfg(feature = "http3")]
    let http3_config = config.http3.clone();

    // 応答に付ける自分の見出し（Server・Via・Alt-Svc。Alt-Svc は HTTP/3 の広告、F-94）。B-682: ここでは値を作るだけで、
    // プロセス全体への反映は失敗し得る段（ルートの解決・Wasm のエンジンの作り直し）の後（下の `own_headers.commit()`）。
    // 以前はここで反映していて、断られたリロードの値が残った。その間のルートの解決（固定応答に Server・Alt-Svc を含める）
    // には、このスレッドだけに読み込んだ値を見せる（`_pending_ca` と同じ形）。広告するポートは起動時に開いた HTTP/3 の
    // リスナーのもの（リスナーはリロードで開き直さない。F-260）
    let own_headers = OwnHeaderSettings::from_config(
        &config,
        STARTUP_LISTENER_SPECS
            .get()
            .map_or(listeners.as_slice(), Vec::as_slice),
    );
    let _pending_headers = own_headers.show_to_this_load();

    // F-272: ルートの Backend の組み立てはディスク監視の既定値を読む。B-185: 既定値は引数で渡し、プロセス全体の
    // キャッシュ設定はルートの解決（失敗し得る）の後で書き換える（拒否されたリロードの値を残さない）
    let watch_defaults = WatchDefaults::from_config(&config);

    // Upstream グループと統合ルーティング（[[route]]）を組み立てる（起動と同じ関数。B-516）
    let ResolvedRoutes {
        upstream_groups,
        routes,
        #[cfg(feature = "wasm")]
            residents: wasm_residents,
    } = resolve_routes(&mut config, LoadStage::Reload, watch_defaults)?;

    // OptimizedRouter を構築（Phase 1-4 最適化）
    let optimized_router = build_optimized_router(&routes);

    // B-383: WASM のエンジンを新しい設定で作り直す（モジュールの `_start`・`proxy_on_configure` を走らせ、`data_files` も
    // 読み直す）。失敗したらリロードを断る（前の設定のまま）。プロセス全体の値を書き換える処理より前に置く
    #[cfg(feature = "wasm")]
    let wasm_filter_engine = reload_wasm_engine(
        config.wasm.as_ref(),
        &wasm_residents,
        reload_worker_threads(&config, &listeners),
    )?;

    // F-35: グローバル IP ブロックリストを適用（起動時・SIGHUP リロード時の両方で本関数が
    // 呼ばれるためここで一元的に適用する）。CIDR はパース済みで保持され accept ホットパスでは
    // 文字列解析を行わない。B-781: 読めない項目は誤りにするので、プロセス全体の値を書き換える最初に置く
    // （誤りのときは何も変わらない。B-185）
    set_global_blocked_ips(&config.security.blocked_ips)?;

    // B-682: 失敗し得る段を通った。応答に付ける自分の見出しをプロセス全体へ反映する
    own_headers.commit();

    // グローバルの open_file_cache・静的コンテンツキャッシュの設定を適用する（F-146・F-272）。B-185: この後に
    // 失敗する処理は無い（リロードで拒否された設定の値がプロセス全体に効かないよう、ルートの解決より後に置く）
    apply_global_cache_settings(
        &config.performance,
        &config.static_file_cache,
        &routes,
        watch_defaults,
    );

    // AdminConfig の事前計算フィールドを補完
    #[cfg(feature = "admin")]
    let admin_config = {
        let mut admin = config.admin;
        admin.compute_derived();
        admin
    };

    Ok(LoadedConfigWithoutTls {
        default_ca,
        route: routes,
        optimized_router,
        global_security: config.security,
        prometheus_config: config.prometheus,
        #[cfg(feature = "admin")]
        admin_config,
        #[cfg(feature = "access-log")]
        access_log_config: config.access_log,
        upstream_groups: Arc::new(upstream_groups),
        #[cfg(feature = "http2")]
        http2_enabled,
        #[cfg(feature = "http2")]
        http2_config,
        #[cfg(feature = "http3")]
        http3_config,
        listeners,
        performance: config.performance.clone(),
        #[cfg(feature = "wasm")]
        wasm_filter_engine,
        #[cfg(feature = "wasm")]
        wasm_residents,
    })
}

/// リロードの WASM のエンジン（B-383）。
///
/// FreeBSD の capability mode では `.wasm`・`data_files` を開けないので起動時のエンジンを使い続ける
/// （`[wasm]` が起動時と違うリロードは `check_capability_mode_reload` が先に断っている）。
///
/// B-404: seccomp を掛けた後は、モジュールをネイティブのコードへコンパイルすると `mprotect(PROT_EXEC)` が
/// 拒否される（`strict` ではプロセスごと落ちる）。今のエンジンが同じ `[wasm]`・同じファイルから作られていれば
/// それを使い続け（モジュールの `_start`・`proxy_on_configure` は走らせ直さない）、違えば `filter`・`strict` では
/// リロードを断る（前の設定のまま）。`log` は同じ判断をして、違うときはコンパイルを通して警告する（`log` の記録が
/// `filter`・`strict` で拒否されることだけを示すように）。
#[cfg(feature = "wasm")]
fn reload_wasm_engine(
    wasm: Option<&crate::wasm::WasmConfig>,
    residents: &Arc<crate::wasm::ResidentSet>,
    threads: crate::wasm::WorkerThreads,
) -> io::Result<Option<Arc<crate::wasm::FilterEngine>>> {
    use crate::security::ExecMemory;
    #[cfg(target_os = "freebsd")]
    if crate::security::capsicum::is_capability_mode() {
        let engine = CURRENT_CONFIG.load().wasm_filter_engine.clone();
        if let Some(Err(why)) = engine.as_ref().map(|e| e.residents().fits(residents)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "capability mode keeps the WASM modules loaded at startup ({why}); restart \
                     veil to apply this change"
                ),
            ));
        }
        if let Some(engine) = &engine {
            check_new_module_configurations(engine, residents)?;
        }
        return Ok(engine);
    }
    let exec_memory = crate::security::exec_memory();
    if exec_memory != ExecMemory::Allowed {
        match compiled_wasm_engine(
            CURRENT_CONFIG.load().wasm_filter_engine.as_ref(),
            wasm,
            residents,
        ) {
            Some(Ok(engine)) => {
                check_new_module_configurations(&engine, residents)?;
                return Ok(Some(engine));
            }
            Some(Err(change)) if exec_memory == ExecMemory::Denied => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "seccomp forbids executable memory after startup, so a reload cannot \
                         compile WASM modules ({change}); restart veil to apply this change, or \
                         set [wasm] interpreter = true"
                    ),
                ));
            }
            Some(Err(change)) => warn!(
                "this reload compiles WASM modules ({}), which needs executable memory: seccomp \
                 in log mode lets it through, but seccomp_mode = \"filter\" or \"strict\" \
                 rejects such a reload",
                change
            ),
            None => {}
        }
    }
    // 作り直すリロードは、動いているエンジンと新しいエンジンが並ぶ（B-1107）
    let running = CURRENT_CONFIG
        .load()
        .wasm_filter_engine
        .as_ref()
        .map(|e| e.pool_footprint())
        .unwrap_or_default();
    let load = crate::wasm::PoolLoad::Rebuild { running };
    build_wasm_engine(wasm, Arc::clone(residents), threads, load)
}

/// 引き継ぐエンジンで、新しい設定に初めて現れたモジュールの設定（ルート・L4 の `module_configuration`）を検査する（B-986）
#[cfg(feature = "wasm")]
fn check_new_module_configurations(
    engine: &crate::wasm::FilterEngine,
    residents: &crate::wasm::ResidentSet,
) -> io::Result<()> {
    engine.validate_new_configurations(residents).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("WASM module configuration rejected: {e:#}"),
        )
    })
}

/// リロードの間に並ぶ WASM のエンジンの数（B-1107）。エンジンを引き継ぐ構成（seccomp の `filter`・`strict` でネイティブの
/// コードを使う・FreeBSD の capability mode）は 1
#[cfg(feature = "wasm")]
pub(super) fn engines_during_reload(config: &Config) -> u32 {
    use crate::security::SeccompMode;
    let sec = &config.security;
    let native = config
        .wasm
        .as_ref()
        .is_some_and(|w| !crate::wasm::uses_pulley(w));
    let no_exec_memory = cfg!(target_os = "linux")
        && sec.enable_seccomp
        && matches!(
            SeccompMode::parse_str(&sec.seccomp_mode),
            SeccompMode::Filter | SeccompMode::Strict
        );
    let capability_mode = cfg!(target_os = "freebsd") && sec.capsicum_capability_mode;
    if (no_exec_memory && native) || capability_mode {
        1
    } else {
        2
    }
}

/// 今のエンジンを新しい `[wasm]` にそのまま使えるか（B-404）。ネイティブのコードが要らない（WASM を使わない・
/// Pulley）なら `None`（作り直してよい）。要るなら、今のエンジンが同じ `[wasm]`・同じモジュールと `data_files` の
/// ファイルから作られていて、ルートの使い回すモジュールの組（F-425）を起動時に足した枠で持てれば `Ok(そのエンジン)`、
/// 違えば `Err(違うところ)`（作り直すにはコンパイルが要る）
#[cfg(feature = "wasm")]
fn compiled_wasm_engine(
    current: Option<&Arc<crate::wasm::FilterEngine>>,
    wasm: Option<&crate::wasm::WasmConfig>,
    residents: &crate::wasm::ResidentSet,
) -> Option<Result<Arc<crate::wasm::FilterEngine>, String>> {
    let wasm = wasm.filter(|w| w.enabled && !crate::wasm::uses_pulley(w))?;
    Some(match current {
        Some(engine) => match engine.source_change(wasm) {
            None => engine.residents().fits(residents).map(|()| engine.clone()),
            Some(why) => Err(why),
        },
        None => Err("[wasm] was enabled".to_string()),
    })
}

/// `[wasm]` からフィルタのエンジンを作る（起動時とリロード。B-383）。無効なら `None`。`load` はプールの検査の仕方
#[cfg(feature = "wasm")]
pub(super) fn build_wasm_engine(
    wasm: Option<&crate::wasm::WasmConfig>,
    residents: Arc<crate::wasm::ResidentSet>,
    threads: crate::wasm::WorkerThreads,
    load: crate::wasm::PoolLoad,
) -> io::Result<Option<Arc<crate::wasm::FilterEngine>>> {
    let Some(wasm_config) = wasm.filter(|w| w.enabled) else {
        return Ok(None);
    };
    // バリデーション（validate_config で既に実行されているが、念のため）
    wasm_config.validate().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("WASM config validation failed: {}", e),
        )
    })?;
    info!("Initializing WASM Filter Engine...");
    let engine =
        crate::wasm::init_for_routes(wasm_config, residents, threads, load).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                // B-1010: 原因の連なりを出す（`{}` は一番外の文だけで、根の原因が落ちる）
                format!("Failed to initialize WASM Filter Engine: {:#}", e),
            )
        })?;
    info!("WASM Filter Engine initialized successfully");
    Ok(Some(Arc::new(engine)))
}

/// FreeBSD の capability mode のリロードで比べる、起動時の `[wasm]`（B-383）
#[cfg(all(feature = "wasm", target_os = "freebsd"))]
static STARTUP_WASM_SECTION: std::sync::OnceLock<Option<toml::Value>> = std::sync::OnceLock::new();

/// `[wasm]` を比べられる形にする（B-383）。書けない値は `None`（別物として扱う）。試験は全 OS で回す
#[cfg(all(feature = "wasm", any(test, target_os = "freebsd")))]
fn wasm_section_value(wasm: Option<&crate::wasm::WasmConfig>) -> Option<toml::Value> {
    wasm.and_then(|w| toml::Value::try_from(w).ok())
}

/// ルート配列から OptimizedRouter を構築
///
/// Phase 1: Host-based グループ化
/// Phase 2: Path Radix Tree (matchit)
/// Phase 3: CIDR Tree 最適化
/// Phase 4: LRU キャッシュ（構築時に初期化）
pub(super) fn build_optimized_router(routes: &[Route]) -> Arc<routing::OptimizedRouter> {
    let mut router = routing::OptimizedRouter::with_cache_capacity(10000);

    for (idx, route) in routes.iter().enumerate() {
        let conditions = &route.conditions;

        // host条件
        let host = conditions.host.as_deref();
        // path条件
        let path = conditions.path.as_deref();
        // source_ip条件
        let source_ip = conditions.source_ip.as_deref();

        router.add_route(idx, host, path, source_ip);
    }

    // CIDRマッチャーを最適化（ソート）
    router.finalize();

    info!(
        "Built OptimizedRouter: {} routes indexed (host groups: {} exact + {} wildcard, path patterns: {})",
        routes.len(),
        router.host_router.exact_count(),
        router.host_router.wildcard_count(),
        router.path_router.patterns_count()
    );

    Arc::new(router)
}

/// ルートの解決をどの読み込みから呼んだか（ログの文を分ける。B-516）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoadStage {
    /// 起動（`load_config`）
    Startup,
    /// リロード（`load_config_without_tls`。SIGHUP・管理 API・VDS）
    Reload,
    /// `veil -t`（`test_config_for_startup`）。ログを出さず、File のルートにディスクの監視を付けない
    Test,
}

/// 読み込み中の設定から組み立てた upstream の表とルート（[`resolve_routes`]）
pub(super) struct ResolvedRoutes {
    pub(super) upstream_groups: HashMap<String, Arc<UpstreamGroup>>,
    pub(super) routes: Arc<Vec<Route>>,
    /// ルートが使う `instance_reuse` のモジュールの組（F-425）
    #[cfg(feature = "wasm")]
    pub(super) residents: Arc<crate::wasm::ResidentSet>,
}

/// `[upstreams]` の表と `[[route]]`（モジュール・Backend・トラフィック制御・圧縮・パスの前置き）を組み立てる。
///
/// B-516: 起動（`load_config`）・リロード（`load_config_without_tls`）・`veil -t` で同じ関数を通す（以前は同じ形の
/// ループが起動とリロードに 2 つあり、`-t` はルートを組み立てなかった）。`config.route` は取り出す（呼び出し側は
/// この後ルートを読まない）。
pub(super) fn resolve_routes(
    config: &mut Config,
    stage: LoadStage,
    watch_defaults: WatchDefaults,
) -> io::Result<ResolvedRoutes> {
    // B-522: File のルートのパスは読み込みのたびに解決し直す（シンボリックリンクの付け替えをリロードで拾う）
    clear_file_root_memos();
    // B-621: File のルートのハンドルの登録簿の読み込みの番号を進める（同じパスは 1 回の読み込みで 1 回だけ開く。`veil -t` は
    // ハンドルを開かない）
    if !matches!(stage, LoadStage::Test) {
        cache::root::begin_load();
    }
    #[cfg(feature = "http2")]
    warn_narrow_connection_window(stage, config);
    // 上流の mTLS（`[upstreams]` とルート）の rustls の設定を、kTLS へ鍵を渡せるように作るか（B-520）。上流への接続のコネクタは
    // 動いている設定の kTLS の値で kTLS を試み、鍵を渡せない設定で試みると接続ごと失敗する（`KtlsEnableResult::Fatal`）ので、
    // その値に合わせる。kTLS の設定はリロードで変わらない（`reload_config` は起動時の `ktls_config` を持ち続ける）ので、起動と
    // `veil -t` は読み込み中の設定の値、リロードは動いている値（以前はルートは起動でも `CURRENT_CONFIG` の既定値、`[upstreams]` は
    // リロードでも読み込み中の値で、ファイルの `ktls_enabled` を変えたリロードの後に接続が全部失敗した）
    let ktls = match stage {
        LoadStage::Startup | LoadStage::Test => config.tls.ktls_enabled,
        LoadStage::Reload => CURRENT_CONFIG.load().ktls_config.enabled,
    };

    // Upstream グループを構築（ロードバランシング用）
    let mut upstream_groups: HashMap<String, Arc<UpstreamGroup>> = HashMap::new();
    if let Some(upstreams) = &config.upstreams {
        for (name, cfg) in upstreams {
            let algorithm = resolve_algorithm(&cfg.algorithm, &cfg.hash_key);
            if let Some(group) = UpstreamGroup::new(
                name.clone(),
                cfg.resolved_servers(),
                algorithm.clone(),
                cfg.health_check.clone(),
                cfg.tls_insecure,
            ) {
                let mut group = group.with_resilience(&cfg.circuit_breaker, &cfg.outlier_detection);
                if cfg.tls.is_set() {
                    // B-516: どの upstream の誤りかを前に付ける（ファイルのパスは `intern` が付ける）
                    let tls = crate::upstream_tls::intern(&cfg.tls, ktls)
                        .map_err(|e| upstream_tls_error(name, e))?;
                    group = group.with_tls_client(tls);
                }
                match stage {
                    LoadStage::Startup => {
                        info!(
                            "Loaded upstream '{}' with {} servers ({:?})",
                            shown(name),
                            group.len(),
                            algorithm
                        );
                        if cfg.health_check.is_some() {
                            info!("  Health check enabled for '{}'", shown(name));
                        }
                    }
                    LoadStage::Reload => info!(
                        "Reloaded upstream '{}' with {} servers ({:?})",
                        shown(name),
                        group.len(),
                        algorithm
                    ),
                    LoadStage::Test => {}
                }
                upstream_groups.insert(name.clone(), Arc::new(group));
            } else {
                // B-516: `validate_config` が「サーバーが 1 つ以上ある」「全ての URL が `ProxyTarget::parse` で読める」を
                // 先に保証し（起動・リロード・`veil -t` とも検査の後にここへ来る）、`UpstreamGroup::new` も同じ解析だけで
                // 落とすので、検査を通った設定ではここへ来ない。到達したらルートの誤りが「見つからない」になる
                // ので、検査と構築の条件を変えるときは `b516_validated_upstream_always_builds` も直す
                match stage {
                    LoadStage::Startup => {
                        warn!(
                            "Failed to load upstream '{}': no valid servers",
                            shown(name)
                        )
                    }
                    LoadStage::Reload => {
                        warn!(
                            "Failed to reload upstream '{}': no valid servers",
                            shown(name)
                        )
                    }
                    LoadStage::Test => {}
                }
            }
        }
    }

    let build_loaded = |r: &Route, g: &HashMap<String, Arc<UpstreamGroup>>| match stage {
        LoadStage::Startup | LoadStage::Reload => build_backend_loaded(r, g, ktls, watch_defaults),
        // `veil -t` はすぐ終わるプロセスなので、ディスクの監視（スレッド・fd）を付けない
        LoadStage::Test => build_backend(r, g, ktls),
    };

    // F-425: `instance_reuse` のモジュールの設定を中身で 1 つの `Arc` に揃える。リロードでは今のエンジンの一覧に揃える
    // （エンジンを引き継いでも、中身の変わらない組はインスタンスと状態を引き継ぐ）
    #[cfg(feature = "wasm")]
    let mut residents = {
        let previous = match stage {
            LoadStage::Reload => CURRENT_CONFIG
                .load()
                .wasm_filter_engine
                .as_ref()
                .and_then(|e| e.residents().set()),
            LoadStage::Startup | LoadStage::Test => None,
        };
        crate::wasm::ResidentSetBuilder::new(config.wasm.as_ref(), previous)
    };

    // 統合ルーティング（[[route]]）の読み込み
    let routes = if let Some(routes_config) = config.route.take() {
        let mut routes_vec = Vec::with_capacity(routes_config.len());
        for (i, mut route) in routes_config.into_iter().enumerate() {
            #[cfg(target_os = "macos")]
            absolutize_file_root(&mut route);
            // B-781: ルーターが読む前に、`source_ip` の項目を検査と同じ読み方の表記にそろえる
            if let Some(list) = &mut route.conditions.source_ip {
                super::net_policy::normalize_ip_list(
                    &format!("route[{i}] conditions.source_ip"),
                    list,
                )?;
            }
            #[cfg(feature = "wasm")]
            if route.modules.is_some() {
                residents.set_place(&route_label(i, &route));
            }
            // F-148: モジュール設定の合成は設定ロード時に 1 回だけ行い、`resolved_modules`
            // へ Arc 共有で持たせる（load_backend はリクエストごとに呼ばれるため）。
            resolve_route_modules(
                &mut route,
                #[cfg(feature = "wasm")]
                config.wasm.as_ref(),
                #[cfg(feature = "wasm")]
                &mut residents,
            );
            // F-159: Backend / 圧縮設定 / パスプレフィックスを設定ロード時に 1 回だけ
            // 構築し Route へ持たせる。ホットパス（load_backend / find_backend_unified）は
            // Arc clone のみになる。B-516: 組み立てられないルート（存在しない upstream・上流の mTLS のファイルの
            // 誤り・`mode = "memory"` で読めないファイル等）は設定の誤りにする（起動は止まり、リロードは前の設定の
            // まま拒まれる）。以前は `.ok()` で捨てて、要求は黙って次のルートへ流れていた
            let backend =
                build_loaded(&route, &upstream_groups).map_err(|e| route_error(i, &route, e))?;
            route.resolved_backend = Some(backend);
            warn_unused_cache_disk_path(stage, i, &route);
            // F-219: ルート単位のトラフィック制御（分割先の Backend・固定応答をここで作る）
            route.resolved_traffic =
                crate::route_traffic::resolve(&route, &upstream_groups, build_loaded)
                    .map_err(|e| route_error(i, &route, e))?;
            let compression = route.compression.clone().unwrap_or_default();
            compression.warn_if_unbuilt();
            route.resolved_compression = Some(Arc::new(compression));
            route.resolved_path_prefix = Some(crate::upstream::extract_path_prefix_arc(&route));
            routes_vec.push(route);
        }
        Arc::new(routes_vec)
    } else {
        Arc::new(Vec::new())
    };

    // B-986: L4 のリスナーのモジュールの設定も、起動の検査が見る
    #[cfg(all(feature = "wasm", feature = "l4-proxy"))]
    if matches!(stage, LoadStage::Reload) && std::hint::black_box(false) {
        note_running_l4(
            &CURRENT_CONFIG.load().l4_listeners,
            config.wasm.as_ref(),
            &mut residents,
        )?;
    } else {
        for l4 in config.l4.iter().flatten() {
            residents.set_place(&format!("the [[l4]] listener \"{}\"", shown(&l4.name)));
            for m in l4_wasm_modules(l4, config.wasm.as_ref()) {
                if let Some(configuration) = &m.configuration {
                    residents.note(&m.name, configuration);
                }
            }
        }
    }

    Ok(ResolvedRoutes {
        upstream_groups,
        routes,
        #[cfg(feature = "wasm")]
        residents: residents.finish(),
    })
}

/// リロードの検査の一覧に、動いている `[[l4]]` のモジュールの設定を入れる。`[[l4]]` はリロードで替わらないので、新しい
/// エンジンを使うのは起動の時のリスナーで、ファイルの `[[l4]]` は使われない。動いているリスナーのモジュールが新しい
/// `[wasm]` に無ければ断る（そのまま入れると、接続はフィルタを通らずに流れる）
#[cfg(all(feature = "wasm", feature = "l4-proxy"))]
fn note_running_l4(
    running: &[L4ListenerConfig],
    wasm: Option<&crate::wasm::WasmConfig>,
    residents: &mut crate::wasm::ResidentSetBuilder,
) -> io::Result<()> {
    let wasm = wasm.filter(|w| w.enabled);
    for l4 in running {
        let listener = shown(&l4.name);
        residents.set_place(&format!(
            "the running [[l4]] listener \"{listener}\" (a reload does not change [[l4]] listeners; \
             restart veil to apply [[l4]] changes)"
        ));
        for m in l4.resolved_wasm_modules.iter() {
            if !wasm.is_some_and(|w| w.modules.iter().any(|d| d.name == m.name)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the running [[l4]] listener \"{listener}\" uses the wasm module '{}', which \
                         the new [wasm] section does not define or enable; a reload does not change \
                         [[l4]] listeners, so its connections would pass without the filter. Restart \
                         veil to apply this change",
                        shown(&m.name)
                    ),
                ));
            }
            if let Some(configuration) = &m.configuration {
                residents.note(&m.name, configuration);
            }
        }
    }
    Ok(())
}

/// `[upstreams]` の TLS の組み立ての誤り（B-516）。元の誤り（PEM のパスを含む）は 1 行にする（B-806）
fn upstream_tls_error(name: &str, e: io::Error) -> io::Error {
    let what = load_text(&e.to_string());
    io::Error::new(e.kind(), format!("[upstreams.{}]: {what}", shown(name)))
}

/// 接続の受信ウィンドウがストリームのものの 2 倍より小さい設定を警告する（B-1038）。受け手へ渡していない本文の分は返さない
/// ので、受け手の遅い要求 1 本が接続のウィンドウの大半を占め、同じ接続のほかの要求の本文を待たせる。出し方は
/// [`warn_unused_cache_disk_path`] と同じ
#[cfg(feature = "http2")]
fn warn_narrow_connection_window(stage: LoadStage, config: &Config) {
    let Some(msg) = narrow_connection_window(&config.http2) else {
        return;
    };
    match stage {
        LoadStage::Startup | LoadStage::Reload => warn!("{}", msg),
        LoadStage::Test => eprintln!("veil: warning: {}", msg),
    }
}

/// [`warn_narrow_connection_window`] の文（警告が要らなければ `None`）。接続のウィンドウは、使う時と同じに丸めて比べる
#[cfg(feature = "http2")]
fn narrow_connection_window(h2: &Http2ConfigSection) -> Option<String> {
    let conn = crate::http2::connection::effective_connection_window(h2.connection_window_size);
    (u64::from(conn) < 2 * u64::from(h2.initial_window_size)).then(|| {
        format!(
            "[http2] connection_window_size ({conn}) is less than twice initial_window_size ({}): one request body \
             with a slow upstream or handler can hold back the other request bodies on the same connection; \
             raise connection_window_size to at least twice initial_window_size",
            h2.initial_window_size
        )
    })
}

/// `[route.cache] disk_path` を書いたルートを警告する（B-494。ディスクのキャッシュはまだ使えない。F-355）。起動・
/// リロードはログへ、`veil -t` は標準エラーへ（`-t` はログを作らない）。設定は拒まない（今まで読めた設定なので）
fn warn_unused_cache_disk_path(stage: LoadStage, i: usize, route: &Route) {
    let Some(dir) = route.cache.as_ref().and_then(|c| c.disk_path.as_ref()) else {
        return;
    };
    let msg = format!(
        "{}: [route.cache] disk_path \"{}\" is not used: the disk cache is not available in this version, \
         so cached responses stay in memory (up to max_memory_size)",
        route_label(i, route),
        // B-806: `disk_path` は VDS のスナップショットからも来る
        load_text(&dir.display().to_string())
    );
    match stage {
        LoadStage::Startup | LoadStage::Reload => warn!("{}", msg),
        LoadStage::Test => eprintln!("veil: warning: {}", msg),
    }
}

/// 組み立てられないルートの誤り（B-516）: `route[i] (host "…", path "…", method …): 元の誤り`。種類は元のまま。元の誤りは
/// 1 行にする（B-806。File のパスなど、VDS のスナップショット由来の文字列を含む）
fn route_error(i: usize, route: &Route, e: io::Error) -> io::Error {
    let what = load_text(&e.to_string());
    io::Error::new(e.kind(), format!("{}: {what}", route_label(i, route)))
}

/// 読み込みの文に出すルートの名前（`route[i] (host "…", path "…", method …)`。B-516）
fn route_label(i: usize, route: &Route) -> String {
    let c = &route.conditions;
    let mut parts = Vec::new();
    if let Some(h) = &c.host {
        // B-779: ルートは VDS のスナップショットからも来て、この文は NACK にも出る
        parts.push(format!("host \"{}\"", shown(h)));
    }
    if let Some(p) = &c.path {
        parts.push(format!("path \"{}\"", shown(p)));
    }
    if let Some(m) = &c.method {
        parts.push(format!("method {}", shown(&m.join("|"))));
    }
    let what = if parts.is_empty() {
        "any host, path and method".to_string()
    } else {
        parts.join(", ")
    };
    format!("route[{i}] ({what})")
}

// 理由付き allow: 起動・リロード・設定検証時のみ実行されるコールドパス（データプレーン非経由）。
#[allow(clippy::disallowed_methods)]
pub fn load_config(path: &Path) -> io::Result<LoadedConfig> {
    // B-657: 読み込み 1 回の守り（`load_config_without_tls` と同じ）
    #[cfg(all(target_os = "linux", feature = "vds"))]
    let _served = super::ServedFileLoad::begin();
    let config_str = read_config_text(path)?;
    let mut config: Config = crate::config_override::apply_to_toml_str_at(path, &config_str)?;

    // 設定ファイルのバリデーション
    validate_config(&config)?;
    warn_unbuilt_sections(&config);
    // F-344: Landlock の許可の下にある秘密鍵の警告、F-345: 制御プレーンの名前解決のファイルが許可に無い警告（起動だけ。
    // ruleset はリロードで変わらないので、リロードでは出さない）
    #[cfg(target_os = "linux")]
    for msg in landlock_config_warnings_in(&config_str, &config.security) {
        warn!("{}", msg);
    }
    let listeners = normalize_listeners(&config)?;
    // Wasm のプールの枠の検査が使う値は、起動の時に 1 回だけ読む（サンドボックスを掛ける前。B-1107）
    #[cfg(feature = "wasm")]
    crate::wasm::read_map_count_limit();
    // リロードの比較の基準（最初に読んだ設定を残す）
    let _ = STARTUP_LISTENERS.set(ListenerSettings::from_config(&config));
    let _ = STARTUP_LISTENER_SPECS.set(listeners.clone());
    #[cfg(feature = "vds")]
    let _ = STARTUP_VDS_RUNTIME_KEYS.set(config.vds.runtime_keys.clone());

    // F-259: 外向きの TLS の既定の信頼アンカー。上流の `intern` より先に決める。
    // `"system"` はここ（サンドボックスを掛ける前）で OS の信頼ストアを読む
    crate::trust_store::set_default(&config.tls_client.ca)
        .map_err(|e| io::Error::new(e.kind(), format!("[tls_client] ca: {e}")))?;

    // kTLS設定（TLS設定より先に読み込む）
    let ktls_config = KtlsConfig {
        enabled: config.tls.ktls_enabled,
        enable_tx: config.tls.ktls_enabled,
        enable_rx: config.tls.ktls_enabled,
        fallback_enabled: config.tls.ktls_fallback_enabled,
        tcp_cork_enabled: config.tls.tcp_cork_enabled,
    };

    // HTTP/2・HTTP/3・H2C 設定を読み込み
    // 有効化フラグは server セクションで管理、詳細設定は [http2]/[http3] セクション
    #[cfg(feature = "http2")]
    let http2_enabled = config.server.http2_enabled;
    #[cfg(feature = "http2")]
    let http2_config = config.http2.clone();
    // F-314: `[tls]` の暗号・セッション再開を HTTP/3 のワーカーへ渡す
    #[cfg(feature = "http3")]
    let http3_config = {
        let mut h = config.http3.clone();
        if config_has_http3(&config) {
            h.tls = h3_tls_settings(&config.tls)?;
        }
        h
    };

    // 応答に付ける自分の見出し（Server・Via・Alt-Svc。Alt-Svc は HTTP/3 の広告、F-94）。B-682: リロードと同じく、値を
    // 作るだけで、プロセス全体への反映はルートの解決の後（下の `own_headers.commit()`）。その間のルートの解決（固定応答）
    // には、このスレッドだけに読み込んだ値を見せる
    let own_headers = OwnHeaderSettings::from_config(&config, &listeners);
    let _pending_headers = own_headers.show_to_this_load();

    // バッファプール設定を初期化
    init_buffer_pool_config(config.buffer_pool.clone());

    // TLS設定（kTLS有効時はシークレット抽出を有効化、HTTP/2有効時はALPN設定）
    // F-260: ALPN のプロファイル（h2+http/1.1・http/1.1 のみ）ごとに作る。既定のプロファイル（`[server] http2_enabled`）は
    // L4 の TLS 終端・平文だけのサーバのアクセプタの型のために常に作り、ほかは TLS のリスナーが使うものだけ作る。
    let default_profile = crate::tls_reload::AlpnProfile::from_http2(config.server.http2_enabled);
    let mut tls_profiles: [Option<Arc<ServerConfig>>; crate::tls_reload::ALPN_PROFILE_COUNT] =
        Default::default();
    for profile in std::iter::once(default_profile)
        .chain(listeners.iter().filter_map(ListenerSpec::alpn_profile))
    {
        if tls_profiles[profile.index()].is_none() {
            tls_profiles[profile.index()] = Some(load_tls_config(
                &config.tls,
                ktls_config.enabled,
                profile.http2(),
            )?);
        }
    }
    let tls_config = tls_profiles[default_profile.index()]
        .clone()
        .expect("the default ALPN profile is always built");

    // F-272: ルートの Backend の組み立てはディスク監視の既定値を読む。B-185: 既定値は引数で渡し、プロセス全体の
    // キャッシュ設定はルートの解決（失敗し得る）の後で書き換える（拒否されたリロードの値を残さない）
    let watch_defaults = WatchDefaults::from_config(&config);

    // Upstream グループと統合ルーティング（[[route]]）を組み立てる（リロードと同じ関数。B-516）
    let ResolvedRoutes {
        upstream_groups,
        routes,
        #[cfg(feature = "wasm")]
            residents: wasm_residents,
    } = resolve_routes(&mut config, LoadStage::Startup, watch_defaults)?;

    // OptimizedRouter を構築（Phase 1-4 最適化）
    let optimized_router = build_optimized_router(&routes);

    // F-35: グローバル IP ブロックリストを適用（起動時・SIGHUP リロード時の両方で本関数が
    // 呼ばれるためここで一元的に適用する）。CIDR はパース済みで保持され accept ホットパスでは
    // 文字列解析を行わない。B-781: 読めない項目は起動の失敗にする
    set_global_blocked_ips(&config.security.blocked_ips)?;

    // B-682: 応答に付ける自分の見出しをプロセス全体へ反映する（リロードと同じく、ルートの解決の後）
    own_headers.commit();

    // グローバルの open_file_cache・静的コンテンツキャッシュの設定を適用する（F-146・F-272）。B-185: この後に
    // 失敗する処理は無い（リロードで拒否された設定の値がプロセス全体に効かないよう、ルートの解決より後に置く）
    apply_global_cache_settings(
        &config.performance,
        &config.static_file_cache,
        &routes,
        watch_defaults,
    );

    // スレッド数の決定: 未指定または0の場合はCPUコア数を使用
    let num_threads = server_threads(&config);

    // Prometheusメトリクス設定をログ出力
    // F-09: ランタイムトグルを設定（enabled=false で record_* がノーオップ・endpoint が 404）
    crate::metrics::set_metrics_runtime_enabled(config.prometheus.enabled);
    if config.prometheus.enabled {
        info!(
            "Prometheus metrics enabled at path: {}",
            config.prometheus.path
        );
        if !config.prometheus.allowed_ips.is_empty() {
            info!("  Allowed IPs: {:?}", config.prometheus.allowed_ips);
        }
    } else {
        info!("Prometheus metrics disabled");
    }

    // TLS証明書をバイト列として読み込み（HTTP/3用、Landlock適用前に読み込み）
    // これによりLandlock適用後も証明書ファイルへのアクセスなしで動作可能
    // 平文専用サーバ（`[tls]` 無し）では読まない（HTTP/3 は TLS 必須なので無効が保証されている）。
    let tls_cert_pem = if !config.tls.is_configured() {
        Vec::new()
    } else {
        fs::read(&config.tls.cert_path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("Failed to read TLS cert '{}': {}", config.tls.cert_path, e),
            )
        })?
    };
    let tls_key_pem = if !config.tls.is_configured() {
        Vec::new()
    } else {
        fs::read(&config.tls.key_path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("Failed to read TLS key '{}': {}", config.tls.key_path, e),
            )
        })?
    };

    info!(
        "TLS certificates pre-loaded for Landlock compatibility (cert: {} bytes, key: {} bytes)",
        tls_cert_pem.len(),
        tls_key_pem.len()
    );

    // WASM Filter Engineの初期化
    #[cfg(feature = "wasm")]
    let wasm_filter_engine = {
        let threads = worker_threads(&config, &listeners);
        let _ = STARTUP_WORKER_THREADS.set(threads);
        let load = crate::wasm::PoolLoad::Start {
            engines: engines_during_reload(&config),
        };
        build_wasm_engine(config.wasm.as_ref(), wasm_residents, threads, load)?
    };
    #[cfg(feature = "wasm")]
    if config.wasm.as_ref().is_some_and(|w| !w.enabled) {
        info!("WASM extensions disabled");
    }
    // B-383: capability mode のリロードは `[wasm]` が起動時と同じときだけ受ける（モジュールを読み直せない）
    #[cfg(all(feature = "wasm", target_os = "freebsd"))]
    let _ = STARTUP_WASM_SECTION.set(wasm_section_value(config.wasm.as_ref()));

    Ok(LoadedConfig {
        listeners,
        tls_config,
        tls_profiles,
        tls_cert_path: config.tls.cert_path.clone(),
        tls_key_path: config.tls.key_path.clone(),
        // 証明書が無い（平文専用サーバ）ならリロード対象も無い。
        tls_auto_reload: config.tls.auto_reload && config.tls.is_configured(),
        tls_reload_interval_secs: config.tls.reload_interval_secs,
        tls_cipher_suites: config.tls.cipher_suites.clone(),
        tls_cert_pem: Arc::new(tls_cert_pem),
        tls_key_pem: Arc::new(tls_key_pem),
        route: routes,
        optimized_router,
        ktls_config,
        reuseport_balancing: config.performance.reuseport_balancing,
        concentrate_connections: config.performance.concentrate_connections.unwrap_or(true),
        num_threads,
        huge_pages_enabled: config.performance.huge_pages_enabled,
        global_security: config.security,
        logging: config.logging,
        prometheus_config: config.prometheus,
        #[cfg(feature = "admin")]
        admin_config: {
            let mut a = config.admin;
            a.compute_derived();
            a
        },
        #[cfg(feature = "access-log")]
        access_log_config: config.access_log,
        opentelemetry: config.opentelemetry,
        upstream_groups: Arc::new(upstream_groups),
        #[cfg(feature = "http2")]
        http2_enabled,
        #[cfg(feature = "http2")]
        http2_config,
        #[cfg(feature = "http3")]
        http3_config,
        #[cfg(feature = "wasm")]
        wasm_filter_engine,
        performance: config.performance.clone(),
        graceful_shutdown_timeout_secs: config.server.graceful_shutdown_timeout_secs,
        #[cfg(feature = "l4-proxy")]
        l4_listeners: {
            let listeners = config.l4.unwrap_or_default();
            // F-148: L4 リスナーの WASM モジュール設定も HTTP ルートと同様、設定ロード時に
            // 1 回だけ合成する（コネクションごとの合成を避ける）。
            // `wasm` 無効ビルドでは合成対象が無く `mut` も不要になるため、
            // `mut` を伴うシャドーイングごと cfg の内側に閉じ込める（`#[allow(unused_mut)]`
            // を足さずに警告ゼロを保つ）。
            #[cfg(feature = "wasm")]
            let listeners = {
                let mut listeners = listeners;
                for l4 in &mut listeners {
                    resolve_l4_wasm_modules(l4, config.wasm.as_ref());
                }
                listeners
            };
            listeners
        },
    })
}

/// L4 リスナーの `wasm_modules` + `module_configuration` から
/// `resolved_wasm_modules` を構築する（F-148、設定ロード時のみのコールドパス）。
///
/// 呼び出し元は `load_config` の `l4_listeners` 構築部（`l4-proxy` feature 有効時のみ存在）
/// なので、`wasm` だけを有効にしたビルドで未使用関数にならないよう両方の feature で
/// ゲートする。
#[cfg(all(feature = "wasm", feature = "l4-proxy"))]
pub(super) fn resolve_l4_wasm_modules(
    l4: &mut L4ListenerConfig,
    wasm_config: Option<&crate::wasm::WasmConfig>,
) {
    l4.resolved_wasm_modules = Arc::new(l4_wasm_modules(l4, wasm_config));
}

/// L4 リスナーの `wasm_modules` に、合成した設定を付けたもの
#[cfg(all(feature = "wasm", feature = "l4-proxy"))]
fn l4_wasm_modules(
    l4: &L4ListenerConfig,
    wasm_config: Option<&crate::wasm::WasmConfig>,
) -> Vec<ModuleRef> {
    l4.wasm_modules
        .iter()
        .map(|name| {
            let base = wasm_config
                .and_then(|w| w.modules.iter().find(|m| &m.name == name))
                .map(|m| &m.configuration);
            let over = l4.module_configuration.as_ref().and_then(|mc| mc.get(name));
            match PluginConfiguration::merge_over(base, over) {
                Some(cfg) => ModuleRef::new(name.clone(), Some(cfg.to_bytes())),
                None => ModuleRef::from_name(name),
            }
        })
        .collect()
}

/// 起動の最初（ログの初期化・最初のスレッドより前）に要る設定
pub struct EarlySections {
    /// ログの設定（ログの初期化に使う）
    pub logging: LoggingConfigSection,
    /// `[security]`（サンドボックスの名前空間は、スレッドが 1 本のうちに作る）
    pub security: GlobalSecurityConfig,
}

impl EarlySections {
    /// サンドボックスの名前空間を起動の最初に作ってよいか（有効で、検証を通る組み合わせのとき）。
    /// 検証を通らない設定（`sandbox_unshare_user`・`sandbox_unshare_pid`）では作らず、後の `load_config` の
    /// 検証に設定の誤りとして報告させる（先に `unshare(2)` を試みると、権限のエラーが先に出てしまう）
    pub fn wants_sandbox_namespaces(&self) -> bool {
        self.security.enable_sandbox
            && super::validate::validate_sandbox_namespaces(&self.security).is_ok()
    }
}

/// 設定ファイルから、起動の最初に要る節（`[logging]`・`[security]`）だけを読む。
///
/// 設定の全体の読み込み（`load_config`）と検証はログの初期化の後に行う。ここでは解析できるかだけを見て、
/// 読めなければ呼び出し側が既定値で進む（誤りは後の `load_config` が報告する）。
// 理由付き allow: 起動・リロード・設定検証時のみ実行されるコールドパス（データプレーン非経由）。
#[allow(clippy::disallowed_methods)]
pub fn load_early_sections(path: &Path) -> io::Result<EarlySections> {
    let config_str = read_config_text(path)?;
    let config: Config = crate::config_override::apply_to_toml_str_at(path, &config_str)?;
    Ok(EarlySections {
        logging: config.logging,
        security: config.security,
    })
}

// JSON形式ログフォーマッタ（JsonLogFormat 等）と init_logging は
// crate::logging モジュールに移動しました。

/// `File` ルートの `is_dir` 判定をメモ化して返す（B-64）。
///
/// 以前は `load_backend` がリクエストごとに呼ばれ、`fs::metadata` を毎回叩くと 1 リクエスト 1 回の `fstatat` になった
/// （DTrace 実測で最多の syscall だった）。今は要求の経路から呼ばれず（B-516）、1 回の設定の読み込みの中で同じパスを
/// 1 回だけ解決する（`clear_file_root_memos`）。
///
/// エラーはメモしない（起動時にパスが存在しない運用を壊さないため、次回再試行する）。
/// 成功した時点でメモされ、以降 syscall は発生しない。
pub(super) fn is_dir_memoized<F>(path: &str, fetch: F) -> io::Result<bool>
where
    F: FnOnce() -> io::Result<bool>,
{
    if let Some(hit) = IS_DIR_MEMO.with(|m| m.borrow().get(path).copied()) {
        return Ok(hit);
    }
    let resolved = fetch()?;
    IS_DIR_MEMO.with(|m| m.borrow_mut().insert(path.to_string(), resolved));
    Ok(resolved)
}

// `is_dir_memoized` のメモ本体（スレッドローカル。設定の読み込みのスレッドだけが使う）。
thread_local! {
    static IS_DIR_MEMO: std::cell::RefCell<std::collections::HashMap<String, bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// File のルートの解決のメモ（`IS_DIR_MEMO`）を捨てる。設定の読み込み（`resolve_routes`）と chroot の後の解決し直しの
/// 最初に呼び、メモは 1 回の読み込みの中（同じパスの複数のルート）でだけ使う。
///
/// B-522: 以前は読み込みをまたいでメモが残り、リロードのスレッドは最初のリロードで解決した先を以後のリロードでも
/// 使った。B-621: ルートの先（開いたディレクトリ）は登録簿のスロットが読み込みのたびに確かめる（`cache::root`）
fn clear_file_root_memos() {
    IS_DIR_MEMO.with(|m| m.borrow_mut().clear());
}

/// macOS: File ルートの相対パスを、最初の設定ロード（サンドボックスの前）の作業ディレクトリからの
/// 絶対パスにする。Seatbelt の下では `getcwd` が拒否され、相対パスの `canonicalize()` が失敗して
/// 例の設定（`path = 'examples/www/'`）が全部 404 になっていた（`sandbox_init` は絶対パスの
/// `subpath` で許可しているので、絶対パスなら解決できる）。リロードは同じ作業ディレクトリを使う。
#[cfg(target_os = "macos")]
fn absolutize_file_root(route: &mut Route) {
    static STARTUP_CWD: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    if let BackendConfig::File { path, .. } = &mut route.action {
        if Path::new(path.as_str()).is_absolute() {
            return;
        }
        // 起動時の設定ロードで 1 回だけ（リロードはメモを使う）
        let cwd = STARTUP_CWD.get_or_init(|| std::env::current_dir().ok());
        if let Some(cwd) = cwd {
            *path = cwd.join(path.as_str()).to_string_lossy().into_owned();
        }
    }
}

/// chroot(2) 後にルートの `resolved_backend` を作り直す（NetBSD の `chroot_dir`。F-140/F-176）。
///
/// 設定ロードは chroot 前に行うため、読み込みで開いたルートのハンドルは chroot の外のパスで開いたディレクトリになる
/// （以前は正規化したパスが chroot 外の実体パスになり、静的配信がすべて 403 になっていた）。B-621: 登録簿を空にして、
/// chroot の中のパスでハンドルを開き直す（chroot の前に開いたディレクトリを使い続けない。起動時に 1 回だけ）。
///
/// B-516: chroot の中で組み立てられないルート（chroot の中に無いパスの File のルート等）は誤りを返す
/// （呼び出し側は起動を止める。以前は `.ok()` で捨てて、そのルートの要求は黙って次のルートへ流れていた）。
/// 組み立て直すのは File のルートだけ（パスの解決が chroot で変わるもの）。ほかのルートは chroot の前に組み立てたものを
/// そのまま使う（ルートの上流の mTLS を chroot の中で読み直さない。`[upstreams]` の mTLS も組み立て直さない）。
#[cfg(any(target_os = "netbsd", test))]
pub fn reresolve_routes_after_chroot(
    routes: &[Route],
    upstream_groups: &HashMap<String, Arc<UpstreamGroup>>,
) -> io::Result<Arc<Vec<Route>>> {
    clear_file_root_memos();
    cache::root::forget_registry();
    cache::root::begin_load();
    let routes = routes
        .iter()
        .enumerate()
        .map(|(i, route)| {
            let mut route = route.clone();
            if matches!(route.action, BackendConfig::File { .. }) {
                // File のルートは kTLS の値を使わない（上流の TLS を持たない）
                let backend =
                    build_backend_loaded(&route, upstream_groups, false, WatchDefaults::applied())
                        .map_err(|e| route_error(i, &route, e))?;
                route.resolved_backend = Some(backend);
            }
            Ok(route)
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(Arc::new(routes))
}

/// FreeBSD capsicum の capability mode（`cap_enter`）に入れない理由（F-178）。
///
/// capability mode では `connect(2)`・`bind(2)`・絶対パスの `open(2)` ができない。
/// `cap_enter` 後にリスナーの追加（`bind(2)`）を要する構成は対象外とし、起動時（入るかどうか）と
/// リロード時（受け入れるかどうか）で同じ判定を使う。上流への接続は接続ブローカー（F-182）が
/// 代行するので、プロキシ・`[upstreams]` は阻害要因ではない。
#[cfg(any(target_os = "freebsd", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapModeBlocker {
    /// `[[l4]]` リスナーがある
    L4,
    /// HTTP/3 が有効
    Http3,
}

#[cfg(any(target_os = "freebsd", test))]
impl CapModeBlocker {
    pub fn as_str(self) -> &'static str {
        match self {
            CapModeBlocker::L4 => "[[l4]] listeners require bind(2)/connect(2)",
            CapModeBlocker::Http3 => "HTTP/3 requires an extra UDP listener",
        }
    }
}

/// capability mode を要求されたときの起動時の扱い（F-181）。
#[cfg(any(target_os = "freebsd", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapModeDecision {
    /// 要求されていない
    NotRequested,
    /// capability mode に入る
    Enter,
    /// 条件を満たさないが `allow_security_failures = true` なので rights 制限のみで続行する
    RightsLimitedOnly(CapModeBlocker),
    /// 条件を満たさないので起動を中止する（既定。fail-closed）
    Abort(CapModeBlocker),
}

/// capability mode の起動時の扱いを決める（F-181）。
///
/// 要求したのに入れない構成は、他のサンドボックスと同じく既定で起動を中止する
/// （黙って弱いサンドボックスのまま動かさない）。`allow_security_failures = true` のときだけ続行する。
#[cfg(any(target_os = "freebsd", test))]
pub fn capability_mode_decision(
    requested: bool,
    blocker: Option<CapModeBlocker>,
    allow_security_failures: bool,
) -> CapModeDecision {
    match (requested, blocker) {
        (false, _) => CapModeDecision::NotRequested,
        (true, None) => CapModeDecision::Enter,
        (true, Some(b)) if allow_security_failures => CapModeDecision::RightsLimitedOnly(b),
        (true, Some(b)) => CapModeDecision::Abort(b),
    }
}

/// capability mode の適格判定の入力（ルート以外）。
#[cfg(any(target_os = "freebsd", test))]
pub struct CapModeFacts {
    pub has_l4: bool,
    // B-163: 平文のリスナー（listen_cleartext）は阻害要因ではない（そのワーカーの bind もバリアで待つ）
    pub http3: bool,
}

/// capability mode に入れない最初の理由を返す（入れるなら `None`）。
#[cfg(any(target_os = "freebsd", test))]
pub fn capability_mode_blocker(facts: &CapModeFacts) -> Option<CapModeBlocker> {
    if facts.has_l4 {
        return Some(CapModeBlocker::L4);
    }
    if facts.http3 {
        return Some(CapModeBlocker::Http3);
    }
    None
}

/// 上流ターゲットを接続ブローカーの許可リストのエントリにする（F-182）。
#[cfg(target_os = "freebsd")]
pub(super) fn connect_target_of(t: &ProxyTarget) -> crate::connect_broker::Target {
    use crate::connect_broker::Target;
    if let Some(p) = &t.unix_path {
        return Target::Unix(PathBuf::from(p.as_ref()));
    }
    match t.socket_addr {
        Some(a) => Target::Addr(a),
        None => Target::Host(t.conn_addr().as_str().to_string()),
    }
}

/// 読み込み済みの設定から、接続ブローカーの許可リストを作る（F-182）。
///
/// `[upstreams]` の全サーバ、`Proxy` ルートの URL（ルートごとの上流グループ）、OpenTelemetry の
/// エンドポイント。データプレーン・ヘルスチェック・WASM の外部呼び出しが接続するのはこの範囲だけ。
#[cfg(target_os = "freebsd")]
pub fn startup_connect_allowlist(cfg: &LoadedConfig) -> crate::connect_broker::Allowlist {
    let mut allow = crate::connect_broker::Allowlist::new();
    for group in cfg.upstream_groups.values() {
        for s in &group.servers {
            allow.insert(connect_target_of(&s.target));
        }
    }
    for route in cfg.route.iter() {
        if let Some(Backend::Proxy(group, ..)) = &route.resolved_backend {
            for s in &group.servers {
                allow.insert(connect_target_of(&s.target));
            }
        }
    }
    #[cfg(feature = "opentelemetry")]
    if cfg.opentelemetry.enabled {
        if let Some(a) = crate::otel::connect_addr(&cfg.opentelemetry.endpoint) {
            allow.insert(crate::connect_broker::Target::from_host_port(&a));
        }
    }
    allow
}

/// リロードする設定が接続する上流（F-182。許可リストに入っているかを確かめる）。
#[cfg(target_os = "freebsd")]
pub(super) fn config_connect_targets(config: &Config) -> Vec<crate::connect_broker::Target> {
    let mut out = Vec::new();
    if let Some(ups) = &config.upstreams {
        for u in ups.values() {
            for e in u.resolved_servers() {
                if let Some(t) = ProxyTarget::parse(&e.url) {
                    out.push(connect_target_of(&t));
                }
            }
        }
    }
    for route in config.route.as_deref().unwrap_or(&[]) {
        if let BackendConfig::Proxy { url, .. } = &route.action {
            if let Some(t) = ProxyTarget::parse(url) {
                out.push(connect_target_of(&t));
            }
        }
    }
    out
}

/// capability mode 中のリロードで、新しい設定が cap_enter 後でも動くかを確かめる（F-178）。
///
/// 拒否した場合はエラーを返し、呼び出し元（`reload_config`）は前の設定を保つ。
/// - 追加リスナーを要する構成（`capability_mode_blocker`）
/// - 接続ブローカーの許可リスト（起動時に確定）に無い上流（F-182）
/// - 起動時に登録していない静的ルート（cap_enter 後は新しいディレクトリを開けない）・`path`（または途中のリンク）が
///   登録したディレクトリの外へ出る静的ルート（B-621 の 5 回目）
/// - アクセスログの出力先の変更・新規有効化（新しいパスを開けず、スレッドも作り直さない）
#[cfg(target_os = "freebsd")]
pub(super) fn check_capability_mode_reload(config: &Config) -> io::Result<()> {
    let reject = |why: String| Err(capability_mode_refusal(&why));
    let routes: &[Route] = config.route.as_deref().unwrap_or(&[]);
    #[cfg(feature = "l4-proxy")]
    let has_l4 = config.l4.as_ref().is_some_and(|v| !v.is_empty());
    #[cfg(not(feature = "l4-proxy"))]
    let has_l4 = false;
    #[cfg(feature = "http3")]
    let http3 = config_has_http3(config);
    #[cfg(not(feature = "http3"))]
    let http3 = false;
    let facts = CapModeFacts { has_l4, http3 };
    if let Some(b) = capability_mode_blocker(&facts) {
        return reject(b.as_str().to_string());
    }
    // F-182: 上流は起動時に確定した接続ブローカーの許可リストに入っているものだけ。
    let allow = crate::connect_broker::client().map(|c| c.allowlist());
    for t in config_connect_targets(config) {
        let ok = allow.is_some_and(|a| match &t {
            crate::connect_broker::Target::Addr(x) => a.index_of_addr(x).is_some(),
            crate::connect_broker::Target::Host(h) => a.index_of_host(h).is_some(),
            crate::connect_broker::Target::Unix(p) => a.index_of_unix(p).is_some(),
        });
        if !ok {
            // B-806: 上流の URL の利用者名はホスト名の一部になる。誤りの文（ログ・NACK・管理 API）では伏せる
            let t = match t {
                crate::connect_broker::Target::Host(h) => crate::connect_broker::Target::Host(
                    crate::config::without_userinfo(&h).into_owned(),
                ),
                other => other,
            };
            return reject(format!(
                "upstream {:?} is not in the connect allowlist fixed at startup",
                t
            ));
        }
    }
    for route in routes {
        if let BackendConfig::File { path, mode, .. } = &route.action {
            if !crate::security::capsicum::is_registered_static_root(Path::new(path)) {
                return reject(format!(
                    "static root {:?} was not registered before cap_enter",
                    path
                ));
            }
            // B-621 の 5 回目: `path`（または途中のリンク）が登録したディレクトリの外へ出るなら、ここ（検証。グローバルな
            // 値を書き換える前）で断る。4 回目はルートの組み立て（Server・Via・Alt-Svc を反映した後）で断り、断った設定の
            // 値が残った（B-682）。ほかの誤り（無い等）は `validate_config` とルートの組み立てが扱う
            // 6 回目: 確かめた起動時のディレクトリ（`path` を含む最も深いもの）をメッセージに出す。途中に読めず検索だけ許す
            // ディレクトリがあってリンクをたどれないもの（ファイルそのものが読めないものも。7 回目）も、ここで断る（そのリンクの
            // 先も実体のパスも分からない。そうしたディレクトリの下では外へ出るリンクもこちらになる）
            if let Some(Err(e)) = crate::security::capsicum::stat_static(Path::new(path)) {
                if crate::cache::resolve::is_leaves_root(&e) {
                    let dir = crate::security::capsicum::startup_root_containing(Path::new(path))
                        .unwrap_or(Path::new("."));
                    return reject(capability_mode_leaves_reason(path, mode, dir));
                }
                if crate::security::capsicum::is_unreadable_on_the_way(&e) {
                    return reject(capability_mode_unreadable_reason(path));
                }
            }
        }
    }
    // B-383: `.wasm`・`data_files` は cap_enter の後に開けないので、`[wasm]` を変えたリロードは断る
    #[cfg(feature = "wasm")]
    if STARTUP_WASM_SECTION
        .get()
        .is_some_and(|start| *start != wasm_section_value(config.wasm.as_ref()))
    {
        return reject("the [wasm] section changed".to_string());
    }
    #[cfg(feature = "access-log")]
    {
        let current = CURRENT_CONFIG.load();
        let cur = &current.access_log_config;
        let new = &config.access_log;
        if new.enabled && (!cur.enabled || new.file_path != cur.file_path) {
            return reject(format!(
                "access log destination changed ({:?} -> {:?})",
                cur.enabled.then_some(&cur.file_path),
                new.file_path
            ));
        }
    }
    Ok(())
}

/// ルートの Backend（設定ロード時に組み立てたもの。F-159）を Arc の複製だけで返す。ワーカーのルートの表を作るとき
/// （F-321）にだけ呼ぶ。
///
/// B-516: 要求の時には組み立てない（以前は組み立て済みが無ければ組み立て、ワーカーのスレッドがファイル・PEM を同期で
/// 読み、全ワーカー共有のロックを握り、要求ごとにログを出していた）。読み込みは組み立てられないルートを設定の誤りに
/// するので、読み込んだルートには必ずある。無いのは読み込みを通さずに作ったルート（試験）だけで、誤りを返す
/// （呼び出し側はそのルートの要求を 502 で終える）。
pub fn load_backend(route: &Route) -> io::Result<Backend> {
    route.resolved_backend.clone().ok_or_else(|| {
        io::Error::other("the backend was not built when the configuration was loaded")
    })
}

/// 試験用: 読み込みと同じく `resolved_backend` を組み立てる（ルートを TOML から直接作る要求の経路の試験が、
/// 読み込んだルートと同じ形を使えるように。B-516）。upstream の表は空で、監視は付けない
#[cfg(test)]
pub(crate) fn resolve_route_for_test(route: &mut Route) {
    let backend = build_backend(route, &HashMap::new(), false).expect("the test route builds");
    route.resolved_backend = Some(backend);
}

/// 設定ロード時の Backend の組み立て（F-272: File のルートにディスクの監視を付ける）。
///
/// 監視を付けない組み立て（`build_backend`）は `veil -t` と試験だけが使う（監視の登録はロックと syscall を伴う。
/// 要求の経路からはどちらも呼ばない。B-516）。
pub(super) fn build_backend_loaded(
    route: &Route,
    upstream_groups: &HashMap<String, Arc<UpstreamGroup>>,
    ktls: bool,
    watch: WatchDefaults,
) -> io::Result<Backend> {
    let backend = bind_static_root(build_backend(route, upstream_groups, ktls)?);
    log_backend_features(route, &backend);
    #[cfg(feature = "cache")]
    let backend = attach_static_watch(backend, watch);
    #[cfg(not(feature = "cache"))]
    let _ = (
        watch.open_file_cache,
        watch.static_file_cache,
        watch.max_connections,
    );
    Ok(backend)
}

/// capability mode の中のリロードの断り（`check_capability_mode_reload` と同じ形: `capability mode: <理由>; restart veil
/// to apply this change`。利用者の文書〈running.md〉に書いた形）
#[cfg(target_os = "freebsd")]
fn capability_mode_refusal(why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("capability mode: {why}; restart veil to apply this change"),
    )
}

/// FreeBSD の capability mode の中の読み込み（リロード）で、File のルートの `path`（または途中のリンク）が、それを含む
/// 起動時のディレクトリ `dir`（確かめに使った最も深いもの）の外へ出るときの理由（B-621 の 4〜6 回目。
/// `capability_mode_refusal` に渡す）。
///
/// capability mode の中では外を開けないので、先の種類（ファイルかディレクトリか）も、1 つのファイルのルートの検査（名前が
/// ファイルのあるディレクトリの外へ出るリンクか）の結論も分からない。いつも capability mode の理由を返し、`mode = "memory"`
/// でなければ、1 つのファイルのルートなら起動でも断られる場合を条件つきで添える（5 回目: 4 回目は `mode = "memory"` で
/// ない全部のルートに 1 つのファイルのルートの検査の誤りを返したので、最後の段が外へのリンクのディレクトリのルートにも
/// 「`path` を先にせよ」と出し、従っても断られた）。確かめるのは `dir` の下だけなので、先が別の起動時のディレクトリの中でも
/// 断る（「起動時のディレクトリの外」とは言わず、`dir` を名指す。6 回目）
#[cfg(any(target_os = "freebsd", test))]
fn capability_mode_leaves_reason(path: &str, mode: &str, dir: &Path) -> String {
    let single_file = if mode == "memory" {
        ""
    } else {
        " (if this is a single-file route whose file is a link out of the directory that holds it, startup refuses it too)"
    };
    format!(
        "file route path '{path}' leads outside '{}', the static directory opened at startup that contains it: a reload in capability mode resolves the route only beneath that directory and follows only links that stay inside it{single_file}",
        dir.display()
    )
}

/// FreeBSD の capability mode の中の読み込み（リロード）で、File のルートの `path` が、カーネルの封じ込めが断るリンク（絶対
/// リンク・起動時のディレクトリより上へ `..` で出る相対リンク）を通り、それを 1 段ずつたどる経路が権限で断られたときの理由
/// （B-621 の 6 回目。`capability_mode_refusal` に渡す）。途中のディレクトリを読み取りで開いてたどるので、読めず検索だけ許す
/// ディレクトリの下では、外へ出るリンクもリンクを読む前に断られてこちらになる（「leads outside」の代わり）。ファイルそのものが
/// 読めないときも同じ（7 回目: どの段かは見分けないので、どれにも当てはまる文言にし、「相対リンクを使え」とは言わない。
/// 外へ出る相対リンクにも出るため）
#[cfg(any(target_os = "freebsd", test))]
fn capability_mode_unreadable_reason(path: &str) -> String {
    format!(
        "file route path '{path}' goes through a link that a reload in capability mode cannot follow, because a directory on the way, or the file itself, cannot be read by this process: below such a directory a reload follows only relative links that stay inside it"
    )
}

/// 1 つのファイルのルートの名前がディレクトリの外へ出る（[`check_file_route_stays_in_its_directory`] の断り）が、そのディレクトリ
/// を FreeBSD の capability mode の中のリロードで開いて実体のパスが分からなかった（途中に読めず検索だけ許すディレクトリ）
/// ときの誤りの文言（B-621 の 6 回目）。そのルートは絶対リンクをたどらないので、名前が絶対リンクでも、`..` で上へ出る相対
/// リンクでもここへ来る（どちらかは見分けない）
#[cfg(any(target_os = "freebsd", test))]
fn single_file_link_without_real_path(path: &str, dir: &Path) -> String {
    format!(
        "File route path '{path}' is a link that goes outside the directory that holds it ('{0}') or an absolute link: a single-file route follows only links that stay inside that directory, and in capability mode veil could not learn the real path of '{0}' because a directory on the way can be searched but not read, so this reload follows only relative links that do not climb above it with '..'. Use such a relative link, or restart veil to follow absolute links that start with the real path of '{0}'",
        dir.display()
    )
}

/// 1 つのファイルの File のルート（`mode = "sendfile"`）の `path` が、ファイルのあるディレクトリの外へ出るリンクでないか
/// 確かめる（B-621 の 2 回目。設定の読み込み・`veil -t`）。
///
/// 1 つのファイルのルートは、ファイルのあるディレクトリ（`path` の親。途中のリンクはたどる）を開き、そのディレクトリの
/// 下で設定に書いた名前を要求のたびに開く（ディレクトリの中にとどまるリンクはたどり、外へ出るリンクは開かない）。
/// 読み込みのときに外へ出るリンクなら、要求のたびに 404 にせず設定の誤りにする（v0.11.0 はリンクの先をそのまま配信した。
/// 破壊的な変更）。ここで開いたものは配信には使わない（確かめるだけ。後で付け替えられたら要求の open が断る）。
///
/// B-621 の 3 回目: 確かめるのは要求と同じ関数（ディレクトリを `RootDir` に開き、その下で名前を `RootDir::open_file`
/// で開く。カーネルの封じ込めが断ったリンクは fd からリンクを解決する経路で確かめ直す）なので、ここの結論は要求と同じ
/// （`..` でディレクトリの上へ出て戻るリンク・ディレクトリの正規化したパスで始まらない絶対リンクも、要求と同じく外へ
/// 出るものとして断る）。FreeBSD の capability mode の中（リロード）も同じ（ディレクトリは起動のときに登録したルートの
/// 下で開く）。誤りの文言に出すリンクの先だけは `canonicalize` で求める（表示だけ。結論には使わない）
// 理由付き allow: 設定の読み込みだけで呼ぶ（データプレーンの外）
#[allow(clippy::disallowed_methods)]
fn check_file_route_stays_in_its_directory(path: &str) -> io::Result<()> {
    let (dir, name) = cache::root::file_root_parts(Path::new(path))?;
    // ディレクトリを開けない（無い・読めない）ときはここでは断らない（無いことは `validate` が設定の誤りにし、あるが開けない
    // ルートは警告して 404 で応え、要求が開けるようになったら開く）
    let Ok(root) = cache::resolve::RootDir::open(&dir) else {
        return Ok(());
    };
    match root.open_file(&name) {
        Ok(_) => Ok(()),
        Err(e) if cache::resolve::is_leaves_root(&e) => {
            // B-621 の 6 回目: FreeBSD の capability mode の中のリロードがディレクトリを開き、途中に読めず検索だけ許す
            // ディレクトリがあって実体のパスが分からなかった（空）。そのルートは絶対リンクをたどらない
            #[cfg(target_os = "freebsd")]
            if root.canonical().as_os_str().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    single_file_link_without_real_path(path, &dir),
                ));
            }
            #[cfg(target_os = "freebsd")]
            let target = if crate::security::capsicum::is_capability_mode() {
                None
            } else {
                fs::canonicalize(path).ok()
            };
            #[cfg(not(target_os = "freebsd"))]
            let target = fs::canonicalize(path).ok();
            let target = target.map_or_else(String::new, |t| {
                format!(" (it resolves to '{}')", t.display())
            });
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "File route path '{}' is a link that goes outside the directory that holds it ('{}'){}: a single-file route serves only files inside that directory and follows only links that stay inside it: relative links that do not climb above it with '..', and absolute links that start with '{}'. Set `path` to the target, or make '{}' a file or such a link",
                    path,
                    dir.display(),
                    target,
                    root.canonical().display(),
                    name,
                ),
            ))
        }
        // 無い・ループ等は `validate`（無いこと）と要求（404）が扱う
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        // あるが読めない: 警告して続ける（要求は 404。読めるようになれば次の要求から配る）
        Err(e) => {
            ftlog::warn!(
                "static files: file route path {:?} cannot be read ({}); requests to it get 404 until it can be read",
                path,
                e
            );
            Ok(())
        }
    }
}

/// File のルートのハンドルのスロットを登録簿から取る（B-621。起動・リロードの読み込み）。同じ `path` が同じディレクトリを
/// 指していれば前の読み込みのスロットを使い続け（キャッシュのエントリを捨てない）、ここで開く。開けなければ開いていない
/// スロット（要求が開く。開けなければ 404）
fn bind_static_root(backend: Backend) -> Backend {
    match backend {
        Backend::SendFile(
            path,
            is_dir,
            index,
            security,
            cache_cfg,
            ofc,
            root,
            sfc,
            modules,
            pre,
        ) => {
            let slot = cache::root::slot_for_load(&path, root.slot().kind());
            Backend::SendFile(
                path,
                is_dir,
                index,
                security,
                cache_cfg,
                ofc,
                cache::RootBinding::new(slot),
                sfc,
                modules,
                pre,
            )
        }
        b => b,
    }
}

/// 組み立てた Backend で有効になった機能（H2C・圧縮・バッファリング・キャッシュ）をログに出す（起動・リロードの
/// 読み込みだけ）。B-516: 以前は `build_backend` の中にあり、要求の時の組み立てでも要求ごとに出ていた
fn log_backend_features(route: &Route, backend: &Backend) {
    for line in backend_feature_lines(route, backend) {
        info!("{}", line);
    }
}

/// [`log_backend_features`] が出す行（試験が文を確かめられるように分けた）。ルートは VDS のスナップショットからも来るので、
/// URL は利用者名・パスワードを伏せ、URL・upstream の名前は 1 行にして切り、パスは 1 行にする（B-806）
fn backend_feature_lines(route: &Route, backend: &Backend) -> Vec<String> {
    fn proxy(
        lines: &mut Vec<String>,
        kind: &str,
        name: &str,
        compression: &CompressionConfig,
        buffering: &buffering::BufferingConfig,
        cache: &cache::CacheConfig,
    ) {
        if compression.enabled {
            lines.push(format!(
                "Response compression enabled for {}: {} (gzip_level={}, brotli_level={})",
                kind, name, compression.gzip_level, compression.brotli_level
            ));
        }
        if buffering.is_enabled() {
            lines.push(format!(
                "Response buffering enabled for {}: {} (mode={:?}, max_memory={})",
                kind, name, buffering.mode, buffering.max_memory_buffer
            ));
        }
        if cache.enabled {
            lines.push(format!(
                "Proxy cache enabled for {}: {} (max_memory={}, ttl={}s)",
                kind, name, cache.max_memory_size, cache.default_ttl_secs
            ));
        }
    }
    let mut lines = Vec::new();
    match (&route.action, backend) {
        (
            BackendConfig::Proxy { url, use_h2c, .. },
            Backend::Proxy(group, _, compression, buffering, cache, _),
        ) => {
            let url = shown_url(url);
            if *use_h2c && !group.servers.first().is_some_and(|s| s.target.use_tls) {
                lines.push(format!(
                    "H2C (HTTP/2 over cleartext) enabled for backend: {url}"
                ));
            }
            proxy(&mut lines, "backend", &url, compression, buffering, cache);
        }
        (
            BackendConfig::ProxyUpstream { upstream, .. },
            Backend::Proxy(_, _, compression, buffering, cache, _),
        ) => proxy(
            &mut lines,
            "upstream",
            &shown(upstream),
            compression,
            buffering,
            cache,
        ),
        (BackendConfig::File { path, .. }, _) => {
            if let Some(cache) = route.cache.as_ref().filter(|c| c.enabled) {
                lines.push(format!(
                    "File cache enabled for path: {} (max_memory={}, ttl={}s)",
                    // 末尾が消えないように長く出し、Windows の `\` は重ねない
                    load_text(path),
                    cache.max_memory_size,
                    cache.default_ttl_secs
                ));
            }
        }
        _ => {}
    }
    lines
}

/// 読み込み中の設定のディスク監視の既定値（F-272）。B-185: プロセス全体の値（`cache::configure_global_*`）は
/// リロードが最後まで通ってから書き換えるので、ルートの解決にはこの写しを渡す
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct WatchDefaults {
    /// `[performance] open_file_cache_watch`
    open_file_cache: bool,
    /// `[static_file_cache] watch`
    static_file_cache: bool,
    /// `[security] max_concurrent_connections`（kqueue の監視が持つ fd の予算。B-191）
    max_connections: usize,
}

impl WatchDefaults {
    pub(super) fn from_config(config: &Config) -> Self {
        Self {
            open_file_cache: config.performance.open_file_cache_watch,
            static_file_cache: config.static_file_cache.watch,
            max_connections: config.security.max_concurrent_connections,
        }
    }
}

/// 最後に適用した設定のディスク監視の既定値（chroot 後のルートの解決し直しが使う）
static APPLIED_WATCH_DEFAULTS: std::sync::Mutex<WatchDefaults> =
    std::sync::Mutex::new(WatchDefaults {
        open_file_cache: false,
        static_file_cache: false,
        max_connections: 0,
    });

#[cfg(any(target_os = "netbsd", test))]
impl WatchDefaults {
    /// 最後に適用した設定の値
    fn applied() -> Self {
        *APPLIED_WATCH_DEFAULTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
}

/// グローバルの open_file_cache・静的コンテンツキャッシュの設定を書き換える（設定ロードの最後。B-185）
fn apply_global_cache_settings(
    performance_config: &PerformanceConfigSection,
    static_file_cache: &cache::StaticContentCacheConfig,
    routes: &[Route],
    watch: WatchDefaults,
) {
    cache::configure_global_open_file_cache(
        performance_config.open_file_cache_enabled,
        performance_config.open_file_cache_valid_duration_secs,
        performance_config.open_file_cache_max_entries,
    );
    cache::configure_global_static_content_cache(static_file_cache);
    // F-361 の見直し 4: ワーカーの索引（本体・圧縮結果）の上限は、読み込んだ設定のどのルートの上限よりも小さくしない
    // （ルートの上限はグローバルより大きくできる。引いた要求のルートの上限では索引を外さない）
    cache::configure_static_index_bounds(
        static_file_cache,
        routes
            .iter()
            .filter_map(|r| match r.resolved_backend.as_ref() {
                Some(Backend::SendFile(_, _, _, _, _, _, _, Some(sfc), _, _)) => Some(&**sfc),
                _ => None,
            }),
    );
    *APPLIED_WATCH_DEFAULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = watch;
}

/// File のルートが `watch = true` なら、ルートの `path` を監視して世代をキャッシュの設定に持たせる（F-272）
#[cfg(feature = "cache")]
fn attach_static_watch(backend: Backend, defaults: WatchDefaults) -> Backend {
    let Backend::SendFile(path, is_dir, index, security, cache_cfg, ofc, root, sfc, modules, pre) =
        backend
    else {
        return backend;
    };
    let want_ofc = cache::open_file_cache_watch_enabled(ofc.as_deref(), defaults.open_file_cache);
    let want_sfc =
        cache::static_file_cache_watch_enabled(sfc.as_deref(), defaults.static_file_cache);
    let gen = if want_ofc || want_sfc {
        cache::watch::register(&path, root.slot(), defaults.max_connections)
    } else {
        None
    };
    let (ofc, sfc) = match gen {
        Some(g) => (
            if want_ofc {
                let mut c = ofc.as_deref().cloned().unwrap_or_default();
                c.watch_gen = Some(g);
                Some(Arc::new(c))
            } else {
                ofc
            },
            if want_sfc {
                let mut c = sfc.as_deref().cloned().unwrap_or_default();
                c.watch_gen = Some(g);
                Some(Arc::new(c))
            } else {
                sfc
            },
        ),
        None => (ofc, sfc),
    };
    Backend::SendFile(
        path, is_dir, index, security, cache_cfg, ofc, root, sfc, modules, pre,
    )
}

/// ルートの JWT を `authorization` 以外のヘッダで読むなら、そのヘッダ（小文字。キャッシュはこのヘッダの付いた要求を
/// 共有しない。B-390）
fn route_credential_header(route: &Route) -> Option<Box<str>> {
    let h = route.jwt.as_ref()?.header.trim();
    (!h.is_empty() && !h.eq_ignore_ascii_case("authorization"))
        .then(|| h.to_ascii_lowercase().into_boxed_str())
}

/// ルートのキャッシュの名前空間（B-321）。条件とアクションから決める（再読み込み・再起動で同じルートなら同じ値。
/// HashMap の条件は並べ替えて書く）
fn route_cache_namespace(route: &Route) -> u64 {
    use std::fmt::Write as _;
    let c = &route.conditions;
    fn sorted(m: &Option<HashMap<String, String>>) -> Vec<(&String, &String)> {
        let mut v: Vec<_> = m.iter().flatten().collect();
        v.sort();
        v
    }
    let mut s = String::new();
    let _ = write!(
        s,
        "{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}",
        c.host,
        c.path,
        sorted(&c.header),
        c.method,
        sorted(&c.query),
        c.source_ip,
        route.action,
        route.traffic
    );
    xxhash_rust::xxh3::xxh3_64(s.as_bytes()).max(1)
}

/// ルートの Backend を組み立てる（エラーメッセージ・メモ化を含む）。
///
/// 設定ロード（`resolve_routes`・chroot の後の解決し直し。`build_backend_loaded` 経由）と `veil -t` から呼ぶ。
/// B-516: 要求の経路からは呼ばない（以前は `resolved_backend` の無いルートの安全網として要求ごとに呼ばれ得た）。
/// 有効になった機能のログは `build_backend_loaded` が出す。
///
/// 理由付き allow: `fs::metadata`（is_dir 判定）と `fs::read`（MemoryFile モードの
/// 事前読み込み）を使う。設定ロード時のコールドパス。B-64 で判明したコストの大きい
/// `metadata` は `is_dir_memoized` で 1 回の読み込みの中の設定パスごとに 1 回だけ実行する。
///
/// `ktls` はルートの上流の mTLS を kTLS へ鍵を渡せるように組み立てるか（B-520。値の決め方は [`resolve_routes`]。以前は
/// `CURRENT_CONFIG` から読み、起動では既定値〈kTLS 無効〉になって、kTLS を使う設定ではそのルートの接続が全部失敗した）。
#[allow(clippy::disallowed_methods)]
pub(super) fn build_backend(
    route: &Route,
    upstream_groups: &HashMap<String, Arc<UpstreamGroup>>,
    ktls: bool,
) -> io::Result<Backend> {
    // F-337: IP 制限の IpFilter をここで作る（要求の経路は読むだけにする。全ワーカーが共有する設定の `OnceLock` を
    // 最初の要求で作ると、同時に来たワーカーが待つ）。ルートの設定そのものに作るので、下の写し（File の分岐の写し・
    // トラフィック制御〈`route_traffic::resolve`〉の写し・CORS の写しを含む）は作った値ごと写る
    if let Some(sec) = &route.security {
        sec.ip_filter();
    }
    // Routeレベルの設定を取得（route直下の設定のみを使用）
    let security = route.security.clone().unwrap_or_default();
    let compression = route.compression.clone().unwrap_or_default();
    let buffering = route.buffering.clone().unwrap_or_default();
    let mut cache = route.cache.clone().unwrap_or_default();
    cache.route_ns = route_cache_namespace(route);
    cache.credential_header = route_credential_header(route);
    // F-148: 設定ロード時に解決済みの `resolved_modules` を Arc clone するだけ
    // （従来あった `Arc::new(m.clone())` = リクエストごとの `Vec<String>` ディープコピーを排除）。
    // `resolved_modules` が未設定（安全網）の場合のみ、名前のみの `ModuleRef` を都度組み立てる。
    let modules_arc = route.resolved_modules.clone().or_else(|| {
        route.modules.as_ref().map(|names| {
            Arc::new(ModuleList::new(
                names
                    .iter()
                    .map(|n| ModuleRef::from_name(n))
                    .collect::<Vec<_>>(),
            ))
        })
    });

    match &route.action {
        BackendConfig::Proxy {
            url,
            sni_name,
            use_h2c,
            http2,
            tls,
        } => {
            // 単一URLの場合は UpstreamGroup::single で単一サーバーのグループを作成
            let target = ProxyTarget::parse(url)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid proxy URL"))?
                .with_sni_name(sni_name.clone())
                .with_h2c(*use_h2c)
                .with_http2(*http2);

            let mut group = UpstreamGroup::single(target);
            if let Some(t) = tls {
                // 上流の mTLS（F-217）。同じ設定は作り直さない（設定のロード時にだけ作る）
                group = group.with_tls_client(crate::upstream_tls::intern(t, ktls)?);
            }
            // 除外パターンの組み立て（組み立てられなければ設定の誤り。B-573）とプロキシのキャッシュのストア
            // （同じ `max_memory_size` のルートで共有。B-494）
            cache.resolve_bypass()?;
            cache.resolve_store();
            Ok(Backend::Proxy(
                Arc::new(group),
                Arc::new(security.clone()),
                Arc::new(compression.clone()),
                Arc::new(buffering.clone()),
                Arc::new(cache.clone()),
                modules_arc.clone(),
            ))
        }
        BackendConfig::ProxyUpstream { upstream, use_h2c } => {
            // Upstream グループ参照
            let group = upstream_groups.get(upstream).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Upstream '{}' not found", upstream),
                )
            })?;

            // ルート設定で use_h2c が指定されている場合はオーバーライド
            let group = if *use_h2c {
                Arc::new(group.with_h2c(true))
            } else {
                group.clone()
            };

            // 除外パターンの組み立て（組み立てられなければ設定の誤り。B-573）とプロキシのキャッシュのストア
            // （同じ `max_memory_size` のルートで共有。B-494）
            cache.resolve_bypass()?;
            cache.resolve_store();
            Ok(Backend::Proxy(
                group.clone(),
                Arc::new(security.clone()),
                Arc::new(compression.clone()),
                Arc::new(buffering.clone()),
                Arc::new(cache.clone()),
                modules_arc.clone(),
            ))
        }
        BackendConfig::File {
            path,
            mode,
            index,
            precompressed,
        } => {
            // Routeレベルの設定のみを使用
            let security = route.security.clone().unwrap_or_default();
            let mut cache = route.cache.clone().unwrap_or_default();
            cache.route_ns = route_cache_namespace(route);
            cache.credential_header = route_credential_header(route);
            let access_err = |e: io::Error| {
                let error_msg = format!(
                    "Failed to access file '{}': {} (error code: {})",
                    path,
                    e,
                    e.raw_os_error().unwrap_or(-1)
                );
                io::Error::new(e.kind(), error_msg)
            };
            // B-657: memory のルートは、ルートが VDS のスナップショットから来る読み込みで Landlock の許可の外を、ファイルを
            // 調べる前に断る（在る・無いで文を変えない。`config::check_served_file`）
            if mode.as_str() == "memory" {
                super::check_served_file(Path::new(path), &|| format!("the memory file {path}"))?;
            }
            // F-123: FreeBSD capability mode 下では絶対パス `fs::metadata` が禁止される
            // ため、登録済みルート dirfd 相対の `fstatat` で is_dir を判定する
            // （File ルート自身は登録ルートなので rel="." で解決される）。
            //
            // `stat_static` は capability mode の中でだけ表を引く（外では `None` で、起動と同じく絶対パスの `metadata`。
            // B-621 の 5 回目）。登録したディレクトリの外へ出るもの（`LeavesRoot`）・読めず検索だけ許すディレクトリの下の
            // たどれないリンク（`UnreadableOnTheWay`。6 回目）は、ここへ来る前に `check_capability_mode_reload` が検証で断る
            // （5 回目。当時はルートの組み立てが Server・Via・Alt-Svc を反映した後で、ここで断ると断った設定の値が残った
            // ので、断りを検証へ移した。B-682 で値の反映をルートの組み立ての後へ移したので、今は反映の前に断れる）。
            // ここの腕は同じ断りを返す守りに過ぎない
            #[cfg(target_os = "freebsd")]
            let is_dir = is_dir_memoized(path, || {
                match crate::security::capsicum::stat_static(std::path::Path::new(path)) {
                    Some(Ok(st)) => Ok(st.is_dir),
                    Some(Err(e)) if cache::resolve::is_leaves_root(&e) => {
                        let dir =
                            crate::security::capsicum::startup_root_containing(Path::new(path))
                                .unwrap_or(Path::new("."));
                        Err(capability_mode_refusal(&capability_mode_leaves_reason(
                            path, mode, dir,
                        )))
                    }
                    Some(Err(e)) if crate::security::capsicum::is_unreadable_on_the_way(&e) => Err(
                        capability_mode_refusal(&capability_mode_unreadable_reason(path)),
                    ),
                    Some(Err(e)) => Err(access_err(e)),
                    None => Ok(fs::metadata(path).map_err(access_err)?.is_dir()),
                }
            })?;
            #[cfg(not(target_os = "freebsd"))]
            let is_dir = is_dir_memoized(path, || {
                Ok(fs::metadata(path).map_err(access_err)?.is_dir())
            })?;
            // インデックスファイル名を Arc<str> に変換（None = デフォルトで "index.html"）
            let index_file: Option<Arc<str>> = index.as_ref().map(|s| Arc::from(s.as_str()));
            let security = Arc::new(security.clone());
            let cache = Arc::new(cache.clone());
            let open_file_cache_arc = route.open_file_cache.as_ref().map(|c| Arc::new(c.clone()));
            let static_file_cache_arc = route
                .static_file_cache
                .as_ref()
                .map(|c| Arc::new(c.clone()));

            match mode.as_str() {
                "memory" => {
                    // B-516: 読み込みの誤りとして出るので、パスを付ける
                    if is_dir {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("Memory mode not supported for directories: '{}'", path),
                        ));
                    }
                    // F-178: FreeBSD の capability mode 中（リロード）は絶対パスの read が
                    // できないため、登録済み静的ルート配下なら dirfd 相対で読む。capability mode の外は
                    // 起動と同じく絶対パスで読む（`open_static_ro` が `None`。B-621 の 5 回目）。誤りには
                    // ほかの OS と同じくパスを付ける
                    #[cfg(target_os = "freebsd")]
                    let (data, modified) =
                        match crate::security::capsicum::open_static_ro(Path::new(path)) {
                            Some(f) => {
                                use std::io::Read;
                                let mut f = f.map_err(access_err)?;
                                let modified = f.metadata().and_then(|m| m.modified()).ok();
                                let mut v = Vec::new();
                                f.read_to_end(&mut v).map_err(access_err)?;
                                (v, modified)
                            }
                            None => (
                                fs::read(path).map_err(access_err)?,
                                fs::metadata(path).and_then(|m| m.modified()).ok(),
                            ),
                        };
                    // Last-Modified は読み込んだときのファイルの更新時刻（F-287）。B-657: クライアントへ返すファイルは
                    // `open_served_file` で開く（ルートが VDS のスナップショットから来る読み込みでは、Landlock の許可の外を断る）
                    #[cfg(not(target_os = "freebsd"))]
                    let (data, modified) = {
                        use std::io::Read;
                        let mut f = match super::open_served_file(Path::new(path), false, &|| {
                            format!("the memory file {path}")
                        }) {
                            Ok(f) => f,
                            Err(e) if e.outside => return Err(e.error),
                            Err(e) => return Err(access_err(e.error)),
                        };
                        let mut v = Vec::new();
                        f.read_to_end(&mut v).map_err(access_err)?;
                        (v, f.metadata().and_then(|m| m.modified()).ok())
                    };
                    let mime_type = mime_guess::from_path(path).first_or_octet_stream();

                    let mut content = crate::static_response::MemoryContent::new(
                        data,
                        modified,
                        mime_type.as_ref(),
                    );
                    // F-294: 事前圧縮した兄弟もロード時に読む（元より古い・通常のファイルでないものは使わない）
                    if !precompressed.is_empty() {
                        content.load_precompressed(*precompressed, Path::new(path), modified)?;
                    }
                    Ok(Backend::MemoryFile(
                        Arc::new(content),
                        Arc::from(mime_type.as_ref()),
                        security,
                        modules_arc.clone(),
                    ))
                }
                "sendfile" | "" => {
                    // B-621 の 2 回目: 1 つのファイルのルートは、ファイルのあるディレクトリの中だけを配信する。`path` が
                    // そのディレクトリの外へ出るリンクなら設定の誤り（要求のたびに 404 にするより、読み込みで知らせる）
                    if !is_dir {
                        check_file_route_stays_in_its_directory(path)?;
                    }
                    // B-621: ルートのハンドルのスロット。ここでは開かない（`veil -t`・試験）。起動・リロードの読み込みは
                    // `build_backend_loaded` が登録簿のスロット（読み込みのときに開いたハンドル）に替える
                    let kind = if is_dir {
                        cache::RootKind::Dir
                    } else {
                        cache::RootKind::File
                    };
                    let root =
                        cache::RootBinding::new(cache::RootSlot::unopened(Path::new(path), kind));
                    Ok(Backend::SendFile(
                        Arc::new(PathBuf::from(path)),
                        is_dir,
                        index_file,
                        security,
                        cache,
                        open_file_cache_arc,
                        root,
                        static_file_cache_arc,
                        modules_arc.clone(),
                        *precompressed,
                    ))
                }
                _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid mode")),
            }
        }
        BackendConfig::Respond {
            status,
            body,
            content_type,
        } => {
            let mut headers = Vec::with_capacity(1);
            if let Some(ct) = content_type {
                headers.push((
                    bytes::Bytes::from_static(b"content-type"),
                    bytes::Bytes::from(ct.clone()),
                ));
            }
            Ok(Backend::Respond(Arc::new(
                crate::route_traffic::FixedResponse::new(
                    *status,
                    headers,
                    bytes::Bytes::from(body.clone()),
                )
                .with_security(Arc::new(security))
                .with_modules(modules_arc.clone()),
            )))
        }
        BackendConfig::Redirect {
            redirect_url,
            redirect_status,
            preserve_path,
        } => Ok(Backend::Redirect(
            Arc::from(redirect_url.as_str()),
            *redirect_status,
            *preserve_path,
            modules_arc.clone(),
            Arc::new(security),
        )),
        #[cfg(feature = "handler")]
        BackendConfig::Handler { handler } => match crate::api::handler::lookup(handler) {
            Some(entry) => {
                // F-270: 応答の圧縮はロード時に解決する（無効なら None で、要求ごとの判定は Option の確認 1 回）
                let comp = (compression.enabled && entry.compress).then(|| Arc::new(compression));
                Ok(Backend::Handler(
                    entry,
                    Arc::new(security),
                    modules_arc.clone(),
                    comp,
                ))
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown handler '{}' (not registered)", handler),
            )),
        },
    }
}

#[cfg(test)]
mod config_path_tests {
    // F-247: 設定ファイルの決まり方（-c → VEIL_CONFIG → 既定のパス）と、--help に出る文
    use super::*;
    use clap::Parser;

    #[test]
    fn command_line_wins_over_environment() {
        let (p, src) = resolve_config_path(
            Some(PathBuf::from("/tmp/a.toml")),
            Some("/tmp/b.toml".into()),
        );
        assert_eq!(p, PathBuf::from("/tmp/a.toml"));
        assert_eq!(src, ConfigPathSource::CommandLine);
    }

    #[test]
    fn environment_wins_over_default() {
        let (p, src) = resolve_config_path(None, Some("/tmp/b.toml".into()));
        assert_eq!(p, PathBuf::from("/tmp/b.toml"));
        assert_eq!(src, ConfigPathSource::Environment);
    }

    #[test]
    fn empty_environment_falls_back_to_default() {
        let (p, src) = resolve_config_path(None, Some("".into()));
        assert_eq!(p, default_config_path());
        assert_eq!(src, ConfigPathSource::Default);
        let (p, src) = resolve_config_path(None, None);
        assert_eq!(p, default_config_path());
        assert_eq!(src, ConfigPathSource::Default);
    }

    #[test]
    fn default_path_per_platform() {
        let p = default_config_path();
        if let Some(built) = option_env!("VEIL_DEFAULT_CONFIG_PATH").filter(|s| !s.is_empty()) {
            assert_eq!(p, PathBuf::from(built));
            return;
        }
        #[cfg(windows)]
        assert!(p.ends_with(r"veil\config.toml"), "{}", p.display());
        #[cfg(not(windows))]
        assert_eq!(p, PathBuf::from("/etc/veil/config.toml"));
        assert!(p.is_absolute());
    }

    #[test]
    fn config_flag_is_optional() {
        let a = CliArgs::try_parse_from(["veil"]).unwrap();
        assert!(a.config.is_none());
        let a = CliArgs::try_parse_from(["veil", "-c", "/x/config.toml", "-t"]).unwrap();
        assert_eq!(a.config, Some(PathBuf::from("/x/config.toml")));
        assert!(a.test_config);
    }

    #[test]
    fn help_explains_the_configuration_file_in_english() {
        let help = match CliArgs::try_parse_from(["veil", "--help"]) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("--help should print the help"),
        };
        assert!(help.contains("VEIL_CONFIG"), "{}", help);
        assert!(
            help.contains(&default_config_path().display().to_string()),
            "{}",
            help
        );
        assert!(help.contains("create the file"), "{}", help);
        assert!(help.is_ascii(), "help must be English: {}", help);
    }
}

#[cfg(test)]
mod listener_settings_tests {
    use super::*;

    fn cfg(s: &str) -> ListenerSettings {
        ListenerSettings::from_config(&toml::from_str::<Config>(s).unwrap())
    }

    #[test]
    fn same_config_has_no_changes() {
        let a = cfg("[server]\nlisten = \"127.0.0.1:443\"\n");
        assert!(a.changed_keys(&a.clone()).is_empty());
    }

    #[test]
    fn detects_changed_keys() {
        let a = cfg("[server]\nlisten = \"127.0.0.1:443\"\nthreads = 2\n");
        let b = cfg(
            "[server]\nlisten = \"127.0.0.1:8443\"\nlisten_cleartext = \"127.0.0.1:80\"\nthreads = 4\nhttp2_enabled = true\n[http3]\nenabled = true\n",
        );
        assert_eq!(
            a.changed_keys(&b),
            vec![
                "server.listen",
                "server.listen_cleartext",
                "server.threads",
                "server.http2_enabled",
                "http3.enabled"
            ]
        );
    }

    #[cfg(feature = "l4-proxy")]
    #[test]
    fn detects_l4_identity_change() {
        let l4 = |listen: &str, proto: &str| {
            cfg(&format!(
                "[server]\n[[l4]]\nname = \"db\"\nlisten = \"{listen}\"\nprotocol = \"{proto}\"\n[[l4.upstreams]]\naddr = \"127.0.0.1:1\"\n"
            ))
        };
        let a = l4("0.0.0.0:5432", "tcp");
        assert!(a.changed_keys(&l4("0.0.0.0:5432", "tcp")).is_empty());
        assert_eq!(a.changed_keys(&l4("0.0.0.0:5433", "tcp")), vec!["l4"]);
        assert_eq!(a.changed_keys(&l4("0.0.0.0:5432", "udp")), vec!["l4"]);
    }

    /// `[[l4]]` が使うモジュール `m`（基本の設定 `base`）と `n`。`filters` はリスナーに足す行
    #[cfg(all(feature = "l4-proxy", feature = "wasm"))]
    fn l4_config(base: &str, filters: &str) -> Config {
        toml::from_str(&format!(
            "[server]\n[wasm]\nenabled = true\n[[wasm.modules]]\nname = \"m\"\npath = \"m.wasm\"\n\
             configuration = \"{base}\"\n[[wasm.modules]]\nname = \"n\"\npath = \"n.wasm\"\n\
             [[l4]]\nname = \"db\"\nlisten = \"0.0.0.0:5432\"\n{filters}[[l4.upstreams]]\n\
             addr = \"127.0.0.1:1\"\n"
        ))
        .unwrap()
    }

    /// `[[l4]]` の Wasm のモジュールと、解決した設定（基本の設定を含む）の違いも、再起動が要る変更（B-1182）
    #[cfg(all(feature = "l4-proxy", feature = "wasm"))]
    #[test]
    fn b1182_detects_l4_filter_changes() {
        const M: &str = "wasm_modules = [\"m\"]\n";
        let settings =
            |base, filters: &str| ListenerSettings::from_config(&l4_config(base, filters));
        let a = settings("a", M);
        let over = |c: &str| format!("{M}module_configuration = {{ m = \"{c}\" }}\n");
        // 上書きが基本の設定と同じ中身なら、違いは無い
        assert!(a.changed_keys(&settings("a", &over("a"))).is_empty());
        for (base, filters) in [
            ("a", "wasm_modules = [\"m\", \"n\"]\n".to_string()),
            ("a", String::new()),
            ("a", over("b")),
            ("b", M.to_string()),
        ] {
            let b = settings(base, &filters);
            assert_eq!(a.changed_keys(&b), vec!["l4"], "{base} {filters}");
        }
    }

    /// リロードの検査は、動いている `[[l4]]` の解決した設定を見る。そのモジュールが新しい `[wasm]` に無ければ断る
    #[cfg(all(feature = "l4-proxy", feature = "wasm"))]
    #[test]
    fn b1182_the_reload_check_uses_the_running_l4_listeners() {
        let startup = l4_config("a", "wasm_modules = [\"m\"]\n");
        let mut running = startup.l4.unwrap();
        resolve_l4_wasm_modules(&mut running[0], startup.wasm.as_ref());
        let note = |wasm: Option<&crate::wasm::WasmConfig>| {
            let mut residents = crate::wasm::ResidentSetBuilder::new(wasm, None);
            note_running_l4(&running, wasm, &mut residents).map(|()| residents.finish())
        };
        // ファイルの `[[l4]]` が何でも、見るのは動いている方の設定（新しい基本の設定は使われない）
        let new = l4_config("b", "").wasm.unwrap();
        let set = note(Some(&new)).unwrap();
        let seen: Vec<_> = set.uses("m").iter().map(|u| &*u.configuration).collect();
        assert_eq!(seen, [b"a"]);

        let mut disabled = new.clone();
        disabled.enabled = false;
        let mut removed = new.clone();
        removed.modules.retain(|m| m.name != "m");
        for wasm in [None, Some(&disabled), Some(&removed)] {
            let e = note(wasm)
                .err()
                .expect("the filter must not be dropped")
                .to_string();
            assert!(
                e.contains("the running [[l4]] listener \"db\" uses the wasm module 'm'"),
                "{e}"
            );
        }
    }
}

// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
// 理由付き allow: 一時ディレクトリへ試験用の設定・PEM を書く（データプレーン外のテスト）。
#[allow(clippy::disallowed_methods)]
mod f259_reload_tests {
    use super::*;

    /// F-259: リロードの後続の手順が失敗したら、`[tls_client] ca` の既定は何も変わらない。
    #[test]
    fn failed_reload_leaves_default_trust_unchanged() {
        let _l = crate::trust_store::DEFAULT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec![]).unwrap();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(p, key).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pem = dir.path().join("ca.pem");
        std::fs::write(&pem, ca.pem()).unwrap();
        let cfg = dir.path().join("config.toml");
        // [tls_client] ca は有効だが、上流の tls_ca が無いファイルを指すので後続の手順で失敗する
        std::fs::write(
            &cfg,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
                 [tls_client]\nca = [\"builtin\", {pem:?}]\n\
                 [upstreams.u]\nservers = [\"https://127.0.0.1:1\"]\ntls_ca = \"/nonexistent/veil-ca.pem\"\n\
                 [[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"Proxy\"\nupstream = \"u\"\n"
            ),
        )
        .unwrap();
        let before_roots = crate::trust_store::default_roots();
        let before_gen = crate::trust_store::generation();
        let before_tag = crate::trust_store::verify_tag();
        let e = reload_config(&cfg).unwrap_err();
        // 上流の tls_ca の読み込みで失敗する（[tls_client] ca の解決より後の手順）
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        assert!(Arc::ptr_eq(
            &before_roots,
            &crate::trust_store::default_roots()
        ));
        assert_eq!(before_gen, crate::trust_store::generation());
        assert_eq!(before_tag, crate::trust_store::verify_tag());
    }
}

// 平文のリスナーの設定で組むので http2 feature も要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "cache", feature = "http2"))]
// 理由付き allow: 一時ディレクトリへ試験用の設定を書く（データプレーン外のテスト）。
#[allow(clippy::disallowed_methods)]
mod b185_reload_tests {
    use super::*;

    /// B-185: ルートの解決で拒否されたリロードは、静的配信のキャッシュのグローバル設定を変えない。
    #[test]
    fn rejected_reload_leaves_global_cache_settings_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("www");
        std::fs::create_dir(&root).unwrap();
        let cfg = dir.path().join("config.toml");
        // キャッシュの値は他の試験が使わない値にする。CORS の `"*"` と credentials の組は
        // `route_traffic::resolve`（ルートの解決）で拒否される
        std::fs::write(
            &cfg,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
                 [performance]\nopen_file_cache_enabled = true\nopen_file_cache_max_entries = 4185\n\
                 [static_file_cache]\nenabled = true\nmax_entries = 4185\nwatch = true\n\
                 [[route]]\n[route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"File\"\npath = {root:?}\n\
                 [route.traffic.cors]\nallow_origins = [\"*\"]\nallow_credentials = true\n"
            ),
        )
        .unwrap();
        let e = reload_config(&cfg).unwrap_err();
        assert!(e.to_string().contains("allow_credentials"), "{e}");
        assert_ne!(cache::open_file_cache_global_max_entries(), 4185);
        let sfc = cache::effective_static_content_cache_config(None);
        assert_ne!(sfc.max_entries, 4185);
    }
}

// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
// 理由付き allow: 一時ディレクトリへ試験用の設定を書く（データプレーン外のテスト）。
#[allow(clippy::disallowed_methods)]
mod b682_reload_tests {
    use super::*;

    /// B-682: ルートの解決で拒否されたリロードは、応答に付ける自分の `Server`・`Via` を変えない（値はほかの試験が
    /// 使わないもの。`Alt-Svc` は HTTP/3 のリスナーが要るので E2E〈`b682_…`〉が確かめる）
    #[test]
    fn rejected_reload_leaves_server_and_via_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("www");
        std::fs::create_dir(&root).unwrap();
        let cfg = dir.path().join("config.toml");
        // CORS の `"*"` と credentials の組は `route_traffic::resolve`（ルートの解決）で拒否される（B-185 の試験と同じ）
        std::fs::write(
            &cfg,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
                 server_header_enabled = true\nserver_header_value = \"b682-rejected\"\n\
                 [performance]\nvia_header_enabled = true\nvia_header_hostname = \"b682-rejected\"\n\
                 [[route]]\n[route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"File\"\npath = {root:?}\n\
                 [route.traffic.cors]\nallow_origins = [\"*\"]\nallow_credentials = true\n"
            ),
        )
        .unwrap();
        let e = reload_config(&cfg).unwrap_err();
        assert!(e.to_string().contains("allow_credentials"), "{e}");
        let server = crate::pool::get_server_header_guard().map(|g| g.value().to_vec());
        assert_ne!(server.as_deref(), Some(&b"b682-rejected"[..]));
        let via = crate::pool::via_header_value(crate::pool::ViaProto::Http11);
        assert_ne!(via.as_deref(), Some(&b"1.1 b682-rejected"[..]));
    }
}

/// B-1038: 接続の受信ウィンドウがストリームのものの 2 倍より小さい設定だけを警告する
#[cfg(all(test, feature = "http2"))]
mod b1038_window_warning_tests {
    use super::*;

    fn warning(http2: &str) -> Option<String> {
        let config: Config = toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n{http2}"
        ))
        .unwrap();
        narrow_connection_window(&config.http2)
    }

    #[test]
    fn only_a_connection_window_below_twice_the_stream_window_warns() {
        for quiet in [
            // 既定（節が無い時も。メッシュの受け口も同じ値を使う）
            "",
            "[http2]\n",
            "[http2]\ninitial_window_size = 1048576\nconnection_window_size = 2097152\n",
            "[http2]\ninitial_window_size = 5242880\n",
            // 小さい値は 65,535 に丸めて使う
            "[http2]\ninitial_window_size = 32767\nconnection_window_size = 1\n",
        ] {
            assert_eq!(warning(quiet), None, "{quiet}");
        }
        for (narrow, conn, stream) in [
            ("connection_window_size = 1048576\n", 1048576, 1048576),
            ("connection_window_size = 2097151\n", 2097151, 1048576),
            ("initial_window_size = 5242881\n", 10485760, 5242881),
            (
                "initial_window_size = 2147483647\nconnection_window_size = 4294967295\n",
                2147483647,
                2147483647,
            ),
        ] {
            let msg = warning(&format!("[http2]\n{narrow}")).expect(narrow);
            assert!(
                msg.starts_with(&format!(
                    "[http2] connection_window_size ({conn}) is less than twice initial_window_size ({stream}): "
                )),
                "{msg}"
            );
        }
    }
}

/// B-806: 設定・VDS 由来の URL・名前・パスが、読み込みのログと誤りの文に 1 行で、URL の利用者名を伏せて出る
#[cfg(test)]
mod b806_load_text_tests {
    use super::*;

    const SECRET: &str = "veil-b806-secret";

    fn route(action: &str) -> Route {
        toml::from_str(&format!(
            "{action}\n[conditions]\npath = \"/*\"\n[compression]\nenabled = true\n\
             [buffering]\nmode = \"full\"\n[cache]\nenabled = true\n"
        ))
        .expect("the test route parses")
    }

    fn assert_one_line(text: &str) {
        assert!(!text.contains(['\n', '\r', '\u{1b}']), "{text:?}");
        assert!(!text.contains(SECRET), "{text}");
    }

    /// 「有効になった機能」のログの行（Proxy の URL・H2C・upstream の名前・File のパス）
    #[test]
    fn b806_backend_feature_lines_mask_escape_and_cut() {
        let long = "y".repeat(500);
        let proxy = route(&format!(
            "[action]\ntype = \"Proxy\"\nuse_h2c = true\n\
             url = \"http://{SECRET}@h:1/a\\nFAKE/{long}\""
        ));
        let backend = build_backend(&proxy, &HashMap::new(), false).expect("builds");
        let lines = backend_feature_lines(&proxy, &backend);
        assert_eq!(lines.len(), 4, "{lines:?}");
        for line in &lines {
            assert_one_line(line);
            assert!(line.contains("http://***@h:1/a\\nFAKE/yyy"), "{line}");
            assert!(line.contains("yyy...") && line.len() < 400, "{line}");
        }

        let name = format!("u\nFAKE{long}");
        let upstream = route(&format!(
            "[action]\ntype = \"Proxy\"\nupstream = \"u\\nFAKE{long}\""
        ));
        let target = ProxyTarget::parse("http://127.0.0.1:1").expect("parses");
        let groups = HashMap::from([(name, Arc::new(UpstreamGroup::single(target)))]);
        let group_backend = build_backend(&upstream, &groups, false).expect("builds");
        let lines = backend_feature_lines(&upstream, &group_backend);
        assert_eq!(lines.len(), 3, "{lines:?}");
        for line in &lines {
            assert_one_line(line);
            assert!(line.contains("upstream: u\\nFAKEyyy"), "{line}");
            assert!(line.contains("yyy...") && line.len() < 250, "{line}");
        }

        // File のルートの行は `[route.cache]` だけを見る（Backend は使わない）
        let file = route(&format!(
            "[action]\ntype = \"File\"\npath = \"/srv/a\\nFAKE/{long}\""
        ));
        let lines = backend_feature_lines(&file, &backend);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_one_line(&lines[0]);
        // パスは末尾まで出す
        assert!(
            lines[0].contains(&format!("path: /srv/a\\nFAKE/{long} (max_memory=")),
            "{lines:?}"
        );
        let windows = route("[action]\ntype = \"File\"\npath = 'C:\\www\\static'");
        let lines = backend_feature_lines(&windows, &backend);
        assert!(lines[0].contains("path: C:\\www\\static ("), "{lines:?}");
    }

    /// ルートと upstream の TLS の組み立ての誤りの包み: 種類は変えず、元の誤りを 1 行にする
    #[test]
    fn b806_build_error_wrappers_keep_the_kind_and_one_line() {
        let inner = || io::Error::new(io::ErrorKind::PermissionDenied, "file /a\nFAKE\u{1b}");
        let file = route("[action]\ntype = \"File\"\npath = \"/srv\"");
        for (e, prefix) in [
            (route_error(3, &file, inner()), "route[3] (path \"/*\"): "),
            (
                upstream_tls_error("u\nFAKE", inner()),
                "[upstreams.u\\nFAKE]: ",
            ),
        ] {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            let text = e.to_string();
            assert_one_line(&text);
            assert_eq!(text, format!("{prefix}file /a\\nFAKE\\u{{1b}}"));
        }
    }

    fn resolve_error(body: &str) -> String {
        let mut config: Config = toml::from_str(body).expect("the test config parses");
        match resolve_routes(&mut config, LoadStage::Test, WatchDefaults::default()) {
            Ok(_) => panic!("the routes were built"),
            Err(e) => e.to_string(),
        }
    }

    /// ルート・upstream の組み立ての誤り（起動・リロードのログ）は 1 行
    #[test]
    fn b806_build_errors_are_one_line() {
        let upstream = resolve_error(
            "[upstreams.\"u\\nFAKE\"]\nservers = [\"https://127.0.0.1:1\"]\n\
             tls_ca = \"/nonexistent/veil-b806\\nFAKE.pem\"\n",
        );
        assert_one_line(&upstream);
        assert!(
            upstream.starts_with("[upstreams.u\\nFAKE]: ") && upstream.contains("b806\\nFAKE.pem"),
            "{upstream}"
        );
        let file = resolve_error(
            "[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\n\
             path = \"/nonexistent/veil-b806\\nFAKE\"\n",
        );
        assert_one_line(&file);
        assert!(file.contains("veil-b806\\nFAKE"), "{file}");
    }

    /// 検査の誤り（起動・リロード・`veil -t`）: upstream の名前は切り、ファイルのパスの改行はエスケープする
    // 平文のリスナーの設定で組むので http2 feature が要る（B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn b806_validation_errors_are_one_line_with_cut_names() {
        let error = |body: &str| {
            let text = format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n{body}"
            );
            let config: Config = toml::from_str(&text).expect("the test config parses");
            validate_config(&config).expect_err("rejected").to_string()
        };
        let long = "y".repeat(500);
        for (body, want) in [
            (
                format!("[upstreams.\"u\\nFAKE{long}\"]\nservers = []\n"),
                "has no servers configured",
            ),
            (
                format!("[upstreams.\"u\\nFAKE{long}\"]\nservers = [\"http://{SECRET}@h:x\"]\n"),
                "Invalid server URL in upstream",
            ),
            (
                format!(
                    "[upstreams.\"u\\nFAKE{long}\"]\nservers = [\"http://127.0.0.1:1\"]\n\
                     [upstreams.\"u\\nFAKE{long}\".circuit_breaker]\nenabled = true\n\
                     half_open_probes = 0\n"
                ),
                "circuit_breaker.half_open_probes",
            ),
        ] {
            let e = error(&body);
            assert_one_line(&e);
            assert!(e.contains(want) && e.contains("u\\nFAKEyyy"), "{e}");
            assert!(e.contains("yyy...") && e.len() < 500, "{e}");
        }
        let e = error(
            "[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\n\
             path = \"/nonexistent/veil-b806\\nFAKE\"\n",
        );
        assert_one_line(&e);
        assert!(e.contains("veil-b806\\nFAKE"), "{e}");
    }
}

#[cfg(test)]
// 理由付き allow: 一時ディレクトリへ試験用の設定・PEM・ファイルを書く（データプレーン外のテスト）。
#[allow(clippy::disallowed_methods)]
mod b516_route_resolution_tests {
    use super::*;

    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    const BASE: &str =
        "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n";

    /// `/*` の受け皿のルート（前のルートを組み立てられないとき、以前は要求がここへ流れた）
    #[cfg(feature = "http2")]
    const FALLBACK: &str = "[[route]]\n[route.conditions]\npath = \"/*\"\n\
         [route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"fallback\"\n";

    // http2 の無いビルドでは unix の試験だけが使う
    #[cfg(any(unix, feature = "http2"))]
    fn toml_path(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    // http2 feature の無いビルドでは、使う試験が無い（B-607）
    #[cfg(feature = "http2")]
    fn write_config(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("config.toml");
        std::fs::write(&p, format!("{BASE}{body}{FALLBACK}")).unwrap();
        p
    }

    /// 起動（`load_config`）とリロード（`load_config_without_tls`）の両方が拒み、誤りの文に `want` が全部入る
    // http2 feature の無いビルドでは、使う試験が無い（B-607）
    #[cfg(feature = "http2")]
    fn assert_rejected(cfg: &Path, want: &[&str]) {
        // `load_config` は `[tls_client] ca` の既定を反映する（既定を見る試験と並ばないように）
        let _l = crate::trust_store::DEFAULT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let startup = match load_config(cfg) {
            Ok(_) => panic!("load_config accepted the configuration"),
            Err(e) => e.to_string(),
        };
        let reload = match load_config_without_tls(cfg) {
            Ok(_) => panic!("load_config_without_tls accepted the configuration"),
            Err(e) => e.to_string(),
        };
        for msg in [&startup, &reload] {
            for w in want {
                assert!(msg.contains(w), "{w:?} not in {msg:?}");
            }
        }
    }

    /// B-738: 固定応答（`type = "Respond"`）の `status` とフォルトの中断の `fault.abort_status` は最後の応答なので
    /// 200..=599。1xx・600 以上は起動とリロードの両方が拒み、誤りの文は鍵の名前と範囲を言う（`fault.abort_status` は値も。
    /// `status` の文は serde の読み込みの中の検査なので値を入れない。B-801）（以前は 100..=599 を受け、
    /// 本文の付いた 103 が HTTP/1.1 のクライアントの応答の列をずらした）。200・599 は通る
    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn final_local_statuses_are_200_to_599() {
        let dir = tempfile::tempdir().unwrap();
        let respond = |st: u16| {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/r\"\n\
                 [route.action]\ntype = \"Respond\"\nstatus = {st}\nbody = \"x\"\n"
            )
        };
        let abort = |st: u16| {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/f\"\n\
                 [route.action]\ntype = \"Respond\"\nstatus = 200\n\
                 [route.traffic.fault]\nabort_status = {st}\n"
            )
        };
        for st in [100u16, 103, 199, 600] {
            let n = st.to_string();
            let cfg = write_config(dir.path(), &respond(st));
            assert_rejected(&cfg, &["[route.action] status", "200..=599"]);
            let cfg = write_config(dir.path(), &abort(st));
            assert_rejected(&cfg, &["fault.abort_status", &n, "200..=599"]);
        }
        let _l = crate::trust_store::DEFAULT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for st in [200u16, 599] {
            for body in [respond(st), abort(st)] {
                let cfg = write_config(dir.path(), &body);
                load_config(&cfg).unwrap_or_else(|e| panic!("{st}: {e}"));
                load_config_without_tls(&cfg).unwrap_or_else(|e| panic!("{st}: {e}"));
            }
        }
    }

    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn unknown_upstream_is_a_load_error() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = write_config(
            dir.path(),
            "[upstreams.\"real-pool\"]\nservers = [\"http://127.0.0.1:1\"]\n\
             [[route]]\n[route.conditions]\npath = \"/api/*\"\n\
             [route.action]\ntype = \"Proxy\"\nupstream = \"real-pooll\"\n",
        );
        assert_rejected(&cfg, &["route[0]", "real-pooll"]);
    }

    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn route_tls_ca_missing_file_is_a_load_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-ca.pem");
        let cfg = write_config(
            dir.path(),
            &format!(
                "[[route]]\n[route.conditions]\npath = \"/secure/*\"\n\
                 [route.action]\ntype = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\ntls_ca = {:?}\n",
                toml_path(&missing)
            ),
        );
        assert_rejected(
            &cfg,
            &[
                "route[0] (path \"/secure/*\")",
                "tls_ca",
                &toml_path(&missing),
            ],
        );
    }

    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn route_tls_ca_that_is_not_pem_is_a_load_error() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad-ca.pem");
        std::fs::write(&bad, "this is not a certificate\n").unwrap();
        let cfg = write_config(
            dir.path(),
            &format!(
                "[[route]]\n[route.conditions]\npath = \"/secure/*\"\nmethod = [\"GET\", \"POST\"]\n\
                 [route.action]\ntype = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\ntls_ca = {:?}\n",
                toml_path(&bad)
            ),
        );
        assert_rejected(
            &cfg,
            &[
                "route[0] (path \"/secure/*\", method GET|POST)",
                &toml_path(&bad),
            ],
        );
    }

    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn memory_mode_on_a_directory_is_a_load_error() {
        let dir = tempfile::tempdir().unwrap();
        let www = dir.path().join("www");
        std::fs::create_dir(&www).unwrap();
        let cfg = write_config(
            dir.path(),
            &format!(
                "[[route]]\n[route.conditions]\nhost = \"static.example\"\npath = \"/\"\n\
                 [route.action]\ntype = \"File\"\npath = {:?}\nmode = \"memory\"\n",
                toml_path(&www)
            ),
        );
        assert_rejected(
            &cfg,
            &[
                "route[0] (host \"static.example\", path \"/\")",
                "Memory mode",
                &toml_path(&www),
            ],
        );
    }

    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[cfg(unix)]
    #[test]
    fn memory_mode_on_an_unreadable_file_is_a_load_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("page.html");
        std::fs::write(&file, "<html></html>").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&file).is_ok() {
            eprintln!("running with privileges that read a mode 000 file; skipping");
            return;
        }
        let cfg = write_config(
            dir.path(),
            &format!(
                "[[route]]\n[route.conditions]\npath = \"/page\"\n\
                 [route.action]\ntype = \"File\"\npath = {:?}\nmode = \"memory\"\n",
                toml_path(&file)
            ),
        );
        assert_rejected(&cfg, &["route[0] (path \"/page\")", &toml_path(&file)]);
    }

    /// `[upstreams.X]` の mTLS のファイルの誤りにも upstream の名前とファイルのパスが付く
    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn upstream_tls_errors_name_the_upstream_and_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-client.pem");
        let cfg = write_config(
            dir.path(),
            &format!(
                "[upstreams.mesh]\nservers = [\"https://127.0.0.1:1\"]\n\
                 tls_client_cert = {:?}\ntls_client_key = {:?}\n",
                toml_path(&missing),
                toml_path(&missing)
            ),
        );
        assert_rejected(
            &cfg,
            &["[upstreams.mesh]", "tls_client_cert", &toml_path(&missing)],
        );
    }

    /// リロードがルートの mTLS の誤りで拒まれたとき、`[tls_client] ca` の既定は何も変わらない（F-259 と同じ形）
    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn rejected_reload_leaves_default_trust_unchanged() {
        let _l = crate::trust_store::DEFAULT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec![]).unwrap();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(p, key).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pem = dir.path().join("ca.pem");
        std::fs::write(&pem, ca.pem()).unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "{BASE}[tls_client]\nca = [\"builtin\", {:?}]\n\
                 [[route]]\n[route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\n\
                 tls_ca = \"/nonexistent/veil-b516-ca.pem\"\n",
                toml_path(&pem)
            ),
        )
        .unwrap();
        let before_roots = crate::trust_store::default_roots();
        let before_gen = crate::trust_store::generation();
        let before_tag = crate::trust_store::verify_tag();
        let e = reload_config(&cfg).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        assert!(e.to_string().starts_with("route[0] "), "{e}");
        assert!(Arc::ptr_eq(
            &before_roots,
            &crate::trust_store::default_roots()
        ));
        assert_eq!(before_gen, crate::trust_store::generation());
        assert_eq!(before_tag, crate::trust_store::verify_tag());
    }

    /// リロードが組み立てられないルートで拒まれたとき、静的配信のキャッシュのグローバル設定は変わらない（B-185 と同じ形）
    // 平文のリスナーの設定（BASE）で組むので http2 feature も要る（B-607・B-660）
    #[cfg(all(feature = "cache", feature = "http2"))]
    #[test]
    fn rejected_reload_leaves_global_cache_settings_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let www = dir.path().join("www");
        std::fs::create_dir(&www).unwrap();
        let cfg = dir.path().join("config.toml");
        // キャッシュの値は他の試験が使わない値にする
        std::fs::write(
            &cfg,
            format!(
                "{BASE}[performance]\nopen_file_cache_enabled = true\nopen_file_cache_max_entries = 5160\n\
                 [static_file_cache]\nenabled = true\nmax_entries = 5160\n\
                 [[route]]\n[route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"File\"\npath = {:?}\nmode = \"memory\"\n",
                toml_path(&www)
            ),
        )
        .unwrap();
        let e = reload_config(&cfg).unwrap_err();
        assert!(e.to_string().contains("Memory mode"), "{e}");
        assert_ne!(cache::open_file_cache_global_max_entries(), 5160);
        let sfc = cache::effective_static_content_cache_config(None);
        assert_ne!(sfc.max_entries, 5160);
    }

    /// chroot の後の解決し直しで組み立てられないルートは誤りになる（呼び出し側は起動を止める）
    #[cfg(unix)]
    #[test]
    fn reresolve_after_chroot_reports_routes_that_no_longer_build() {
        let dir = tempfile::tempdir().unwrap();
        let www = dir.path().join("www");
        std::fs::create_dir(&www).unwrap();
        let mut route: Route = toml::from_str(&format!(
            "[conditions]\npath = \"/static/*\"\n[action]\ntype = \"File\"\npath = {:?}\n",
            toml_path(&www)
        ))
        .unwrap();
        let groups: HashMap<String, Arc<UpstreamGroup>> = HashMap::new();
        route.resolved_backend = Some(build_backend(&route, &groups, false).unwrap());
        // chroot の中にそのパスが無い（見え方が変わった）
        std::fs::remove_dir(&www).unwrap();
        let e = reresolve_routes_after_chroot(std::slice::from_ref(&route), &groups).unwrap_err();
        let msg = e.to_string();
        assert!(msg.starts_with("route[0] (path \"/static/*\"): "), "{msg}");
        assert!(msg.contains(&toml_path(&www)), "{msg}");
    }
}

#[cfg(test)]
// 理由付き allow: 一時ディレクトリへ試験用の設定・PEM を書く（データプレーン外のテスト）。
#[allow(clippy::disallowed_methods)]
mod b520_route_mtls_ktls_tests {
    use super::*;

    /// 読み込んだ設定の `route[0]`（ルートの mTLS）と `[upstreams.mesh]` の上流の TLS が、kTLS へ鍵を渡せる
    /// （`enable_secret_extraction`）か
    // http2 feature の無いビルドでは、使う試験が無い（B-607）
    #[cfg(feature = "http2")]
    fn secret_extraction(
        routes: &[Route],
        groups: &HashMap<String, Arc<UpstreamGroup>>,
    ) -> (bool, bool) {
        let custom = |g: &UpstreamGroup| match g.tls_profile() {
            crate::upstream_tls::TlsProfile::Custom(c) => c.h1.enable_secret_extraction,
            other => panic!("expected the upstream mTLS settings, got {other:?}"),
        };
        let route = match &routes[0].resolved_backend {
            Some(Backend::Proxy(g, ..)) => custom(g),
            other => panic!("expected a proxy backend, got {other:?}"),
        };
        (route, custom(&groups["mesh"]))
    }

    /// ルートに書いた上流の mTLS も `[upstreams]` に書いた同じキーも、起動では読み込み中の設定の `[tls] ktls_enabled`、
    /// リロードでは動いている設定の値（kTLS の設定はリロードで変わらない）で組み立てる。以前はルートは起動でも
    /// `CURRENT_CONFIG`（既定値）の値、`[upstreams]` はリロードでも読み込み中の値だった
    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    fn upstream_mtls_uses_the_ktls_setting_the_connector_uses() {
        let _l = crate::trust_store::DEFAULT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec![]).unwrap();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(p, key).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pem = dir.path().join("upstream-ca.pem");
        std::fs::write(&pem, ca.pem()).unwrap();
        let pem = pem.to_string_lossy().replace('\\', "/");
        let cfg = dir.path().join("config.toml");
        let current = CURRENT_CONFIG.load().ktls_config.enabled;
        // 今の設定（`CURRENT_CONFIG`）と違う値を読み込む
        for ktls in [!current, current] {
            std::fs::write(
                &cfg,
                format!(
                    "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
                     [tls]\nktls_enabled = {ktls}\n\
                     [upstreams.mesh]\nservers = [\"https://127.0.0.1:1\"]\ntls_ca = {pem:?}\n\
                     [[route]]\n[route.conditions]\npath = \"/\"\n\
                     [route.action]\ntype = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\ntls_ca = {pem:?}\n"
                ),
            )
            .unwrap();
            let loaded = load_config(&cfg).expect("the configuration loads");
            assert_eq!(
                secret_extraction(&loaded.route, &loaded.upstream_groups),
                (ktls, ktls),
                "startup with ktls_enabled = {ktls}"
            );
            // kTLS の設定はリロードで変わらないので、リロードは動いている設定（`CURRENT_CONFIG`）の値で作る
            let reloaded = load_config_without_tls(&cfg).expect("the configuration reloads");
            assert_eq!(
                secret_extraction(&reloaded.route, &reloaded.upstream_groups),
                (current, current),
                "reload with ktls_enabled = {ktls} while the running value is {current}"
            );
            assert_eq!(CURRENT_CONFIG.load().ktls_config.enabled, current);
        }
    }

    /// chroot の後の解決し直しは File のルートだけを組み立て直し、ルートの上流の mTLS は chroot の前に組み立てたものを
    /// 使い続ける（chroot の中に mTLS のファイルが無くても起動を止めない。`[upstreams]` の mTLS と同じ）
    #[test]
    fn reresolve_after_chroot_keeps_route_mtls_built_before() {
        let _l = crate::trust_store::DEFAULT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec![]).unwrap();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(p, key).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pem = dir.path().join("upstream-ca.pem");
        std::fs::write(&pem, ca.pem()).unwrap();
        let mut route: Route = toml::from_str(&format!(
            "[conditions]\npath = \"/\"\n[action]\ntype = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\ntls_ca = {:?}\n",
            pem.to_string_lossy().replace('\\', "/")
        ))
        .unwrap();
        let groups: HashMap<String, Arc<UpstreamGroup>> = HashMap::new();
        route.resolved_backend = Some(build_backend(&route, &groups, true).unwrap());
        let profile = |r: &Route| match &r.resolved_backend {
            Some(Backend::Proxy(g, ..)) => g.tls_profile(),
            other => panic!("expected a proxy backend, got {other:?}"),
        };
        // chroot の中にそのファイルが無い
        std::fs::remove_file(&pem).unwrap();
        let routes = reresolve_routes_after_chroot(std::slice::from_ref(&route), &groups)
            .expect("a proxy route is not built again");
        assert_eq!(profile(&routes[0]), profile(&route));
    }
}

// macOS: File ルートの相対パスはサンドボックスの前に絶対パスにする（Seatbelt の下では相対パスを解決できない）
#[cfg(all(test, target_os = "macos"))]
mod macos_file_root_tests {
    use super::*;

    fn file_route(path: &str) -> Route {
        toml::from_str(&format!(
            "[conditions]\npath = \"/\"\n[action]\ntype = \"File\"\npath = {path:?}\n"
        ))
        .unwrap()
    }

    fn root_of(route: &Route) -> &str {
        match &route.action {
            BackendConfig::File { path, .. } => path,
            _ => unreachable!(),
        }
    }

    #[test]
    fn relative_root_becomes_absolute_from_the_working_directory() {
        let mut r = file_route("examples/www/");
        absolutize_file_root(&mut r);
        let want = std::env::current_dir().unwrap().join("examples/www/");
        assert_eq!(root_of(&r), want.to_string_lossy());
    }

    #[test]
    fn absolute_root_is_unchanged() {
        let mut r = file_route("/srv/www/");
        absolutize_file_root(&mut r);
        assert_eq!(root_of(&r), "/srv/www/");
    }
}

// B-383: capability mode のリロードで `[wasm]` の変更を見つける比較
#[cfg(all(test, feature = "wasm"))]
mod b383_wasm_section_tests {
    use super::*;

    #[test]
    fn wasm_section_value_detects_changes() {
        let a: crate::wasm::WasmConfig =
            toml::from_str("enabled = true\n[[modules]]\nname = \"m\"\npath = \"/a.wasm\"\n")
                .unwrap();
        let mut b = a.clone();
        assert!(wasm_section_value(Some(&a)).is_some());
        assert_eq!(wasm_section_value(Some(&a)), wasm_section_value(Some(&b)));
        b.modules[0].path = "/b.wasm".to_string();
        assert_ne!(wasm_section_value(Some(&a)), wasm_section_value(Some(&b)));
        let mut c = a.clone();
        c.modules[0]
            .data_files
            .insert("deny".to_string(), "/deny.txt".to_string());
        assert_ne!(wasm_section_value(Some(&a)), wasm_section_value(Some(&c)));
        assert_ne!(wasm_section_value(Some(&a)), wasm_section_value(None));
    }

    /// B-404: seccomp を掛けた後のリロードは、同じ `[wasm]`・同じファイルなら今のエンジンを使い続けられ、
    /// 変わっていればコンパイルが要る。WASM を使わない・Pulley のリロードは作り直してよい
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn b404_compiled_engine_is_reused_only_without_changes() {
        let fixture = "tests/fixtures/wasm/header_filter.wasm";
        if !Path::new(fixture).exists() {
            eprintln!("wasm fixture missing; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("m.wasm");
        std::fs::copy(fixture, &module).unwrap();
        let parse = |extra: &str| -> crate::wasm::WasmConfig {
            toml::from_str(&format!(
                "enabled = true\n{extra}[[modules]]\nname = \"m\"\npath = {:?}\n",
                module.to_string_lossy()
            ))
            .unwrap()
        };
        let start = parse("");
        if crate::wasm::uses_pulley(&start) {
            eprintln!("this target always uses Pulley; skipping");
            return;
        }
        let current = Arc::new(crate::wasm::FilterEngine::new(&start).expect("engine"));
        let none = crate::wasm::ResidentSetBuilder::new(None, None).finish();
        let change = |cur: Option<&Arc<crate::wasm::FilterEngine>>, w: &crate::wasm::WasmConfig| {
            match compiled_wasm_engine(cur, Some(w), &none) {
                Some(Err(why)) => why,
                Some(Ok(_)) => panic!("expected a change, got the current engine"),
                None => panic!("expected a change, got a rebuild"),
            }
        };

        // 同じ設定・同じファイル: 今のエンジンを使い続ける
        match compiled_wasm_engine(Some(&current), Some(&start), &none) {
            Some(Ok(e)) => assert!(Arc::ptr_eq(&e, &current)),
            Some(Err(why)) => panic!("unexpected change: {why}"),
            None => panic!("expected the current engine, got a rebuild"),
        }
        // F-425: ルートの使い回すモジュールの組が、起動時に足した枠より多い
        let mut reused = start.clone();
        reused.modules[0].instance_reuse = true;
        let set = |configurations: &[&str]| {
            let mut set = crate::wasm::ResidentSetBuilder::new(Some(&reused), None);
            for c in configurations {
                set.share("m", Arc::from(c.as_bytes()));
            }
            set.finish()
        };
        let engine = crate::wasm::FilterEngine::with_residents(&reused, Some(set(&["a"])), 1);
        let engine = Arc::new(engine.expect("engine"));
        for (configurations, fits) in [(&["b"][..], true), (&["a", "b"][..], false)] {
            match compiled_wasm_engine(Some(&engine), Some(&reused), &set(configurations)) {
                Some(Ok(e)) => assert!(fits && Arc::ptr_eq(&e, &engine)),
                Some(Err(why)) => assert!(!fits && why.contains("2 configurations"), "{why}"),
                None => panic!("expected the current engine, got a rebuild"),
            }
        }
        // `[wasm]` が変わった・起動時に `[wasm]` が無かった
        let changed = parse("[defaults]\nmax_execution_time_ms = 7\n");
        assert!(change(Some(&current), &changed).contains("[wasm] section"));
        assert!(change(None, &changed).contains("[wasm] was enabled"));
        // モジュールのファイルを置き換えた（unix は inode で見分ける）。B-474: Windows の印は大きさと mtime だけで、
        // CopyFile は mtime を写すので同じ中身のコピーは見分けない。印を見るのは seccomp で実行可能なメモリを
        // 断った Linux のリロードだけ（`reload_wasm_engine`。Windows は毎回作り直す）
        #[cfg(unix)]
        {
            let tmp = dir.path().join("m.wasm.new");
            std::fs::copy(fixture, &tmp).unwrap();
            std::fs::rename(&tmp, &module).unwrap();
            assert!(change(Some(&current), &start).contains("m.wasm"));
        }
        // WASM を使わない・Pulley: 作り直してよい
        assert!(compiled_wasm_engine(Some(&current), None, &none).is_none());
        let mut disabled = start.clone();
        disabled.enabled = false;
        assert!(compiled_wasm_engine(Some(&current), Some(&disabled), &none).is_none());
        let mut pulley = start.clone();
        pulley.interpreter = true;
        assert!(compiled_wasm_engine(Some(&current), Some(&pulley), &none).is_none());
    }
}

#[cfg(test)]
mod f337_ip_filter_tests {
    use super::*;

    /// F-337: 読み込みの組み立て（`build_backend` → `route_traffic::resolve`。`resolve_routes` と同じ順）で IP 制限の
    /// IpFilter を作り終え、Backend・トラフィック制御の応答（フォルトの中断）・File の分岐の写しはどれも作った値を
    /// 持つ（要求の経路で作らない）
    #[test]
    fn ip_filter_is_resolved_when_routes_are_built() {
        let groups: HashMap<String, Arc<UpstreamGroup>> = HashMap::new();
        let dir = tempfile::tempdir().unwrap();
        let www = dir.path().to_string_lossy().replace('\\', "/");
        for action in [
            "type = \"Proxy\"\nurl = \"http://127.0.0.1:1/\"".to_string(),
            "type = \"Respond\"\nstatus = 200\nbody = \"x\"".to_string(),
            "type = \"Redirect\"\nredirect_url = \"https://example.com/\"\nredirect_status = 301"
                .to_string(),
            format!("type = \"File\"\npath = {www:?}\nmode = \"sendfile\""),
        ] {
            let mut route: Route = toml::from_str(&format!(
                "[conditions]\npath = \"/*\"\n[action]\n{action}\n\
                 [security]\nallowed_ips = [\"10.0.0.0/8\"]\ndenied_ips = [\"10.0.1.0/24\"]\n\
                 [traffic.fault]\nabort_status = 503\nabort_percent = 100.0\n"
            ))
            .unwrap();
            let backend = build_backend(&route, &groups, false).unwrap();
            let sec = backend.security();
            assert!(sec.ip_filter_resolved.get().is_some(), "{action}");
            assert!(sec.ip_filter().is_allowed("10.0.0.1"), "{action}");
            assert!(!sec.ip_filter().is_allowed("10.0.1.1"), "{action}");
            route.resolved_backend = Some(backend);
            let policy =
                crate::route_traffic::resolve(&route, &groups, |r, g| build_backend(r, g, false))
                    .unwrap()
                    .expect("the route has a traffic policy");
            let abort = policy
                .select(b"GET", &[], true)
                .expect("the fault aborts every request");
            assert!(
                abort.security().ip_filter_resolved.get().is_some(),
                "{action}"
            );
            assert!(
                !abort.security().ip_filter().is_allowed("11.0.0.1"),
                "{action}"
            );
        }
    }
}

// B-516: 検査を通った `[upstreams]` は必ずグループになる（`resolve_routes` の「no valid servers」の枝は検査を通った設定では
// 到達しない）。ルートが「Upstream not found」になる経路が無いことの確認
// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
mod b516_upstream_group_tests {
    use super::*;

    fn config(servers: &str) -> Config {
        toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [upstreams.pool]\nservers = {servers}\n\
             [[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"Proxy\"\nupstream = \"pool\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn b516_validated_upstream_always_builds() {
        let accepted = [
            r#"["http://127.0.0.1:1"]"#,
            r#"["https://backend.example.com:8443", "http://localhost:9000"]"#,
            r#"[{ url = "http://127.0.0.1:1", weight = 0, use_h2c = true }]"#,
            r#"["http://127.0.0.1:1", "http://127.0.0.1:2"]"#,
        ];
        for servers in accepted {
            let mut c = config(servers);
            validate_config(&c).unwrap_or_else(|e| panic!("{servers}: {e}"));
            let watch = WatchDefaults::from_config(&c);
            let r = resolve_routes(&mut c, LoadStage::Test, watch)
                .unwrap_or_else(|e| panic!("{servers}: {e}"));
            assert!(r.upstream_groups.contains_key("pool"), "{servers}");
        }
        // 組み立てられないものは検査が先に断る（グループを作る段まで来ない）
        for servers in [
            r#"[]"#,
            r#"["not a url"]"#,
            r#"["http://127.0.0.1:1", "ftp://x"]"#,
        ] {
            let c = config(servers);
            assert!(validate_config(&c).is_err(), "{servers}");
        }
    }
}

// B-522: File のルートの `path` がシンボリックリンクのとき、読み込みのたびにリンクの先を開き直す（同じスレッドで
// 続けて読み込んでも、前の読み込みのハンドルを使わない。以前はリロードのスレッドのメモが最初の解決を持ち続けた）。
// B-621: 読み込みが開いたルートのハンドルの指すディレクトリで確かめる
#[cfg(all(test, unix))]
mod b522_file_root_tests {
    use super::*;

    fn canonical_base(dir: &Path) -> Option<PathBuf> {
        let mut c: Config = toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
            dir.join("current").display()
        ))
        .unwrap();
        // 監視は付けない（監視のスレッドを起こさない）
        let r = resolve_routes(&mut c, LoadStage::Startup, WatchDefaults::default()).unwrap();
        match r.routes[0].resolved_backend.as_ref() {
            Some(Backend::SendFile(_, true, _, _, _, _, root, _, _, _)) => {
                root.slot().latest().map(|h| h.canonical().to_path_buf())
            }
            other => panic!("unexpected backend: {other:?}"),
        }
    }

    // 理由付き allow: 試験のフィクスチャ（リンクの付け替え）の同期 FS（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn b522_each_load_resolves_the_symlink_again() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for n in 1..=2 {
            std::fs::create_dir_all(dir.join("releases").join(n.to_string())).unwrap();
        }
        let link = dir.join("current");
        std::os::unix::fs::symlink("releases/1", &link).unwrap();
        let first = canonical_base(dir).expect("the root resolves");
        assert!(first.ends_with("releases/1"), "{first:?}");

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("releases/2", &link).unwrap();
        let second = canonical_base(dir).expect("the root resolves");
        assert!(second.ends_with("releases/2"), "{second:?}");
    }
}

#[cfg(all(test, feature = "cache"))]
mod b573_bypass_patterns_tests {
    use super::*;

    fn route(patterns: &str, enabled: bool) -> Route {
        toml::from_str(&format!(
            "[conditions]\npath = \"/x/*\"\n[action]\ntype = \"Proxy\"\nurl = \"http://127.0.0.1:1/\"\n\
             [cache]\nenabled = {enabled}\nbypass_patterns = {patterns}\n"
        ))
        .unwrap()
    }

    /// B-573: 除外パターンは読み込みで組み立て、組み立てられないパターンはルートの名前の付いた設定の誤りにする
    #[test]
    fn bypass_patterns_are_resolved_or_rejected_at_load() {
        let groups = HashMap::new();
        let good = route("[\"/x/skip/*\"]", true);
        let backend = build_backend(&good, &groups, false).unwrap();
        let Backend::Proxy(_, _, _, _, cache, _) = backend else {
            panic!("a Proxy route builds a Proxy backend");
        };
        assert!(cache.should_bypass("/x/skip/a?q=1"));
        assert!(!cache.should_bypass("/x/keep"));

        let bad = route("[\"/ok\", \"[z\"]", true);
        let e = build_backend(&bad, &groups, false).unwrap_err();
        let msg = route_error(3, &bad, e).to_string();
        assert!(
            msg.starts_with("route[3] (path \"/x/*\")")
                && msg.contains("bypass_patterns")
                && msg.contains("\"[z\""),
            "{msg}"
        );
        // キャッシュを使わないルートは、除外パターンを見ない（要求の経路が呼ばない）
        assert!(build_backend(&route("[\"[z\"]", false), &groups, false).is_ok());
    }
}

/// B-621 の 5 回目（S5-3）: capability mode の中で、登録したディレクトリの外へ出るルートの断りは、いつも capability mode の
/// 理由（起動時に開いたディレクトリの外へ出る。再起動で反映）にする。1 つのファイルのルートの説明は、`mode = "memory"` で
/// ないときに条件つきで添えるだけ（4 回目は `mode = "memory"` でない全部のルートに、1 つのファイルのルートの検査の誤り
/// 〈`outside the directory that holds it`〉を返し、ディレクトリのルートにも「`path` を先にせよ」と出した）。6 回目: 確かめた
/// 起動時のディレクトリを名指す（先が別の起動時のディレクトリの中でも断るので、「起動時のディレクトリの外」とは言わない）。
/// 読めず検索だけ許すディレクトリの下のたどれないリンク・実体のパスが分からない 1 つのファイルのルートの文言も見る
#[cfg(test)]
mod s5_capability_mode_leaves_message_tests {
    use super::*;

    #[test]
    fn the_refusal_names_capability_mode_and_only_qualifies_the_single_file_case() {
        const SINGLE: &str = " (if this is a single-file route whose file is a link out of the directory that holds it, startup refuses it too)";
        for (path, mode, dir) in [
            ("/var/www/files", "sendfile", "/var/www"),
            (
                "/var/www/current/robots.txt",
                "sendfile",
                "/var/www/current",
            ),
            ("/var/www/maint.html", "memory", "/var/www"),
        ] {
            let why = capability_mode_leaves_reason(path, mode, Path::new(dir));
            assert!(
                why.starts_with(&format!(
                    "file route path '{path}' leads outside '{dir}', the static directory opened at startup that contains it: "
                )),
                "{why}"
            );
            // 確かめたのは `dir` の下だけ（先が別の起動時のディレクトリの中でも断る）。起動時のディレクトリ全部の外とは言わない
            assert!(!why.contains("outside the static directories"), "{why}");
            // 先の種類は分からないので、起動の 1 つのファイルのルートの検査のメッセージ（先がファイルだと分かったときだけ
            // 言えること）を推して出さない
            assert!(
                !why.contains("goes outside the directory that holds it")
                    && !why.contains("Set `path` to the target"),
                "{why}"
            );
            // 1 つのファイルのルートの説明は条件つきで、`mode = "memory"`（起動でもリンクの先を読む）には添えない
            assert_eq!(why.ends_with(SINGLE), mode != "memory", "{why}");
        }
        // 読めず検索だけ許すディレクトリの下のたどれないリンク: ディレクトリかファイルそのものが読めないこと（どの段かは
        // 見分けない）・そこでは中にとどまる相対リンクだけをたどること。外へ出る相対リンクにも出るので「相対リンクを使え」とは
        // 言わない（7 回目）
        let why = capability_mode_unreadable_reason("/var/www/p711/site/abs.txt");
        assert!(
            why.starts_with("file route path '/var/www/p711/site/abs.txt' goes through a link that a reload in capability mode cannot follow, because ")
                && why.contains("a directory on the way, or the file itself, cannot be read by this process")
                && why.ends_with("below such a directory a reload follows only relative links that stay inside it"),
            "{why}"
        );
        assert!(
            !why.contains("use such a relative link") && !why.contains("searched but not read"),
            "{why}"
        );
        // 実体のパスが分からない 1 つのファイルのルート: 絶対リンクも `..` で上へ出る相対リンクも含む文言で、相対リンクか
        // 再起動を示す
        let msg = single_file_link_without_real_path(
            "/var/www/p711/site/robots.txt",
            Path::new("/var/www/p711/site"),
        );
        assert!(
            msg.starts_with("File route path '/var/www/p711/site/robots.txt' is a link that goes outside the directory that holds it ('/var/www/p711/site') or an absolute link: ")
                && msg.contains("could not learn the real path of '/var/www/p711/site' because a directory on the way can be searched but not read")
                && msg.contains("Use such a relative link, or restart veil"),
            "{msg}"
        );
        #[cfg(target_os = "freebsd")]
        {
            let e = capability_mode_refusal(&capability_mode_leaves_reason(
                "/var/www/files",
                "sendfile",
                Path::new("/var/www"),
            ));
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            let msg = e.to_string();
            assert!(
                msg.starts_with(
                    "capability mode: file route path '/var/www/files' leads outside '/var/www', "
                ),
                "{msg}"
            );
            assert!(
                msg.ends_with("; restart veil to apply this change"),
                "{msg}"
            );
        }
    }
}

/// B-621 の 3 回目（R3-A）: 設定の読み込みの検査（`check_file_route_stays_in_its_directory`）と要求の open（`RootDir` の
/// 下の `open_file`・1 段ずつの経路・fd からリンクを解決する経路）が、同じ形のリンクに同じ結論を出す。検査が断るのは、
/// 要求がルートの外へ出るとして断る（`LeavesRoot`）ものだけ。無い・ループは検査では断らない（`validate` と要求の 404 が扱う）
#[cfg(all(test, unix))]
#[allow(clippy::disallowed_methods)] // 理由: 試験のフィクスチャ
mod r3a_single_file_agreement_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Verdict {
        Serves,
        Leaves,
        Other,
    }

    fn resolver_verdicts(dir: &Path, name: &str) -> Vec<(&'static str, Verdict)> {
        let root = cache::resolve::RootDir::open(dir).unwrap();
        let of = |r: io::Result<(std::fs::File, std::fs::Metadata)>| match r {
            Ok(_) => Verdict::Serves,
            Err(e) if cache::resolve::is_leaves_root(&e) => Verdict::Leaves,
            Err(_) => Verdict::Other,
        };
        vec![
            ("open_file", of(root.open_file(name))),
            ("walk", of(root.open_walk(name))),
            ("resolve", of(root.open_resolved(name))),
        ]
    }

    #[test]
    fn load_time_check_agrees_with_the_request_open() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let site = base.join("site");
        fs::create_dir_all(site.join("sub")).unwrap();
        fs::create_dir_all(site.join("..ts1")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::write(site.join("plain.txt"), "p").unwrap();
        fs::write(site.join("sub/y.txt"), "y").unwrap();
        fs::write(site.join("..ts1/robots.txt"), "cm").unwrap();
        fs::write(base.join("outside/secret.txt"), "s").unwrap();
        symlink(&site, base.join("alias")).unwrap();
        let rel = |t: &str, n: &str| symlink(t, site.join(n)).unwrap();
        let abs = |t: &Path, n: &str| symlink(t, site.join(n)).unwrap();
        rel("plain.txt", "sibling.txt");
        rel("sub/y.txt", "into_sub.txt");
        rel("chain2.txt", "chain1.txt");
        rel("plain.txt", "chain2.txt");
        rel("..ts1", "..data");
        rel("..data/robots.txt", "cm.txt");
        rel("sub/../plain.txt", "up_inside.txt");
        rel("../site/plain.txt", "back.txt");
        rel("../outside/secret.txt", "esc.txt");
        abs(&site.join("plain.txt"), "abs_in.txt");
        abs(&base.join("outside/secret.txt"), "abs_out.txt");
        abs(&base.join("alias/plain.txt"), "abs_alias.txt");
        rel("loop_b.txt", "loop_a.txt");
        rel("loop_a.txt", "loop_b.txt");
        rel("nope.txt", "dangling.txt");
        use Verdict::*;
        for (name, want) in [
            ("plain.txt", Serves),
            ("sibling.txt", Serves),
            ("into_sub.txt", Serves),
            ("chain1.txt", Serves),
            ("cm.txt", Serves),
            ("up_inside.txt", Serves),
            ("back.txt", Leaves),
            ("esc.txt", Leaves),
            ("abs_in.txt", Serves),
            ("abs_out.txt", Leaves),
            ("abs_alias.txt", Leaves),
            ("loop_a.txt", Other),
            ("dangling.txt", Other),
        ] {
            for (how, got) in resolver_verdicts(&site, name) {
                assert_eq!(got, want, "{name} via {how}");
            }
            let path = site.join(name);
            let check = check_file_route_stays_in_its_directory(path.to_str().unwrap());
            assert_eq!(
                check.is_err(),
                want == Leaves,
                "{name}: the load-time check said {check:?}, the request open says {want:?}"
            );
            if let Err(e) = check {
                assert!(
                    e.to_string()
                        .contains("outside the directory that holds it"),
                    "{e}"
                );
            }
        }
    }
}

// B-622: 設定を入れ替える読み込み（SIGHUP・管理 API のリロード、VDS の適用）は 1 つずつ。`CURRENT_CONFIG`・静的配信の
// ルートの登録簿・読み込みの番号はプロセスで 1 つなので、子プロセスで確かめる（同じプロセスのほかの試験の読み込みが
// 番号を進めない）。待ち合わせは試験の差し込み口（`install_test_hook`）で行い、眠って待たない。平文のリスナーの設定で
// 組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, target_os = "linux", feature = "http2"))]
mod b622_install_lock_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    const CHILD_ENV: &str = "VEIL_B622_RELOAD_CHILD";
    const WAIT: Duration = Duration::from_secs(60);

    /// `dir` を配る File のルートだけの設定を `name` に書く
    // 理由付き allow: 試験の設定を書く（データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn write_config(base: &Path, name: &str, dir: &Path) -> PathBuf {
        let cfg = base.join(name);
        std::fs::write(
            &cfg,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
                 [[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = {:?}\n",
                dir.to_str().unwrap()
            ),
        )
        .unwrap();
        cfg
    }

    /// 動いている設定の File のルートのハンドル: 指すディレクトリと、まだ新しい要求に使うハンドルか
    fn installed_root() -> Option<(PathBuf, bool)> {
        let cfg = CURRENT_CONFIG.load();
        match cfg.route.first()?.resolved_backend.as_ref()? {
            Backend::SendFile(_, true, _, _, _, _, root, _, _, _) => {
                let h = root.slot().latest()?;
                Some((h.canonical().to_path_buf(), h.is_current()))
            }
            _ => None,
        }
    }

    /// 2 つのスレッドが同時にリロードする: 後のスレッドは先のスレッドの入れ替えの後片付けまで待ち、最後に読み込んだ
    /// 設定が入り、そのルートのハンドルは退いていない。読み込みの途中の panic で毒になった錠も、後のリロードを止めない
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn concurrent_reloads_install_one_after_another() {
        if let Ok(base) = std::env::var(CHILD_ENV) {
            std::process::exit(child(Path::new(&base)));
        }
        let base = std::env::temp_dir().join(format!("veil-b622-reload-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = crate::security::landlock_child::RemoveOnDrop(base.clone());
        crate::security::landlock_child::run(
            "config::loaded::b622_install_lock_tests::concurrent_reloads_install_one_after_another",
            (CHILD_ENV, &base),
            Duration::from_secs(120),
        );
    }

    // 理由付き allow: 試験の子プロセス（ファイルを作る）
    #[allow(clippy::disallowed_methods)]
    fn child(base: &Path) -> i32 {
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };
        for d in ["a", "b"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
            std::fs::write(base.join(d).join("index.html"), d).unwrap();
        }
        let canonical = |d: &str| base.join(d).canonicalize().unwrap();
        let cfg_a = write_config(base, "a.toml", &base.join("a"));
        let cfg_b = write_config(base, "b.toml", &base.join("b"));
        let cfg_a_again = cfg_a.clone();

        // 1 本目（A）: 読み込みを終えて入れ替える前で止まる（錠を握ったまま）
        let (loaded_tx, loaded_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let first = std::thread::spawn(move || {
            install_test_hook::set(move |stage| {
                if stage == "loaded" {
                    let _ = loaded_tx.send(());
                    let _ = go_rx.recv_timeout(WAIT);
                }
            });
            reload_config(&cfg_a).map_err(|e| e.to_string())
        });
        check(
            loaded_rx.recv_timeout(WAIT).is_ok(),
            "the first reload did not reach the point between its load and its install",
        );

        // 2 本目（B）: 1 本目が止まっている間に始める。錠を待つ（待つ前に "waiting" を知らせる）か、終わる（錠が無い）
        let (event_tx, event_rx) = mpsc::channel::<&'static str>();
        let second = std::thread::spawn(move || {
            let waiting_tx = event_tx.clone();
            install_test_hook::set(move |stage| {
                if stage == "waiting" {
                    let _ = waiting_tx.send("waiting");
                }
            });
            let r = reload_config(&cfg_b).map_err(|e| e.to_string());
            let _ = event_tx.send("done");
            r
        });
        let event = event_rx.recv_timeout(WAIT);
        check(
            event == Ok("waiting"),
            &format!(
                "the second reload did not wait for the first one (first event {event:?}; it must wait, \
                 not finish, while the first reload is between its load and its install)"
            ),
        );
        let _ = go_tx.send(());
        let r = first.join().unwrap();
        check(r.is_ok(), &format!("the first reload: {r:?}"));
        if event == Ok("waiting") {
            check(
                event_rx.recv_timeout(WAIT) == Ok("done"),
                "the second reload did not finish after the first one",
            );
        }
        let r = second.join().unwrap();
        check(r.is_ok(), &format!("the second reload: {r:?}"));

        // 最後に読み込んだ設定（B）が入り、そのルートのハンドルは退いていない（B-621 の後片付けが入れ違わない）
        let root = installed_root();
        check(
            root.as_ref().map(|(p, _)| p) == Some(&canonical("b")),
            &format!("the configuration loaded last is not the one installed: {root:?}"),
        );
        check(
            root.as_ref().is_some_and(|(_, current)| *current),
            &format!("the installed configuration's static root handle was retired: {root:?}"),
        );

        // 錠を握ったまま panic したスレッド（読み込みの途中の panic）: 錠は毒になるが、後のリロードは動く
        let panicked = std::thread::spawn(|| {
            let _held = lock_config_install();
            panic!("a reload panicked while holding the install lock");
        })
        .join();
        check(panicked.is_err(), "the panicking thread did not panic");
        let r = std::thread::spawn(move || reload_config(&cfg_a_again).map_err(|e| e.to_string()))
            .join();
        check(
            matches!(r, Ok(Ok(()))),
            &format!("a reload after a panic inside another reload: {r:?}"),
        );
        let root = installed_root();
        check(
            root.as_ref()
                .is_some_and(|(p, current)| *p == canonical("a") && *current),
            &format!("the reload after the panic did not install its configuration: {root:?}"),
        );
        fails
    }
}

// F-425: 設定の読み込みは、`instance_reuse` のモジュールの設定を中身で 1 つの `Arc` に揃える（要求の経路は番地で見分ける）
#[cfg(all(test, feature = "wasm"))]
mod f425_resident_set_tests {
    use super::*;

    #[test]
    fn f425_routes_share_equal_module_configurations() {
        let mut text = String::from(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [wasm]\nenabled = true\n\
             [[wasm.modules]]\nname = \"m\"\npath = \"m.wasm\"\ninstance_reuse = true\n\
             configuration = { limit = 1, tag = \"x\" }\n",
        );
        // 上書き無し・基本と同じ中身・違う中身が 2 つ
        for over in ["", "limit = 1", "limit = 2", "limit = 2"] {
            text.push_str(&format!(
                "[[route]]\nmodules = [\"m\"]\nmodule_configuration.m = {{ {over} }}\n\
                 [route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"ok\"\n"
            ));
        }
        let mut config: Config = toml::from_str(&text).unwrap();
        let loaded =
            resolve_routes(&mut config, LoadStage::Test, WatchDefaults::default()).unwrap();
        let configurations: Vec<_> = loaded
            .routes
            .iter()
            .map(|r| {
                let modules = r.resolved_modules.as_ref().unwrap();
                modules[0].configuration.clone().unwrap()
            })
            .collect();
        let same = |a: usize, b: usize| Arc::ptr_eq(&configurations[a], &configurations[b]);
        assert!(same(0, 1) && same(2, 3) && !same(1, 2));
        assert_eq!(loaded.residents.len(), 2);
        assert!(configurations
            .iter()
            .all(|c| loaded.residents.contains("m", c)));
        assert!(Arc::ptr_eq(
            loaded.residents.base("m").unwrap(),
            &configurations[0]
        ));
    }

    /// B-986: 起動の検査が見る一覧は、使い回さないモジュールと L4 のリスナーも含めて、設定の中身ごとに 1 つ（最初に使う所の名前）
    #[test]
    fn b986_every_module_configuration_is_listed_once() {
        let mut text = String::from(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [wasm]\nenabled = true\n\
             [[wasm.modules]]\nname = \"m\"\npath = \"m.wasm\"\nconfiguration = { limit = 1 }\n\
             [[wasm.modules]]\nname = \"unused\"\npath = \"m.wasm\"\n",
        );
        for over in ["", "limit = 2", "limit = 1", "limit = 2"] {
            text.push_str(&format!(
                "[[route]]\nmodules = [\"m\"]\nmodule_configuration.m = {{ {over} }}\n\
                 [route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"ok\"\n"
            ));
        }
        let mut places = vec!["route[0] (path \"/\")", "route[1] (path \"/\")"];
        if cfg!(feature = "l4-proxy") {
            for limit in [2, 3] {
                text.push_str(&format!(
                    "[[l4]]\nname = \"tcp{limit}\"\nlisten = \"127.0.0.1:0\"\n\
                     wasm_modules = [\"m\"]\nmodule_configuration.m = {{ limit = {limit} }}\n\
                     [[l4.upstreams]]\naddr = \"127.0.0.1:1\"\n"
                ));
            }
            places.push("the [[l4]] listener \"tcp3\"");
        }
        let mut config: Config = toml::from_str(&text).unwrap();
        let loaded =
            resolve_routes(&mut config, LoadStage::Test, WatchDefaults::default()).unwrap();
        let uses = loaded.residents.uses("m");
        assert_eq!(uses.iter().map(|u| &*u.place).collect::<Vec<_>>(), places);
        assert!(loaded.residents.uses("unused").is_empty());
        assert_eq!(loaded.residents.len(), 0, "instance_reuse = false");
    }

    /// B-1107: リロードでエンジンを引き継ぐ構成では、エンジンは並ばない
    #[test]
    fn b1107_a_kept_engine_is_counted_once() {
        for (security, interpreter, engines) in [
            ("", false, 2),
            ("enable_seccomp = true\nseccomp_mode = \"log\"", false, 2),
            (
                "enable_seccomp = false\nseccomp_mode = \"filter\"",
                false,
                2,
            ),
            ("enable_seccomp = true\nseccomp_mode = \"filter\"", false, 1),
            ("enable_seccomp = true\nseccomp_mode = \"strict\"", false, 1),
            ("enable_seccomp = true\nseccomp_mode = \"filter\"", true, 2),
        ] {
            let config: Config = toml::from_str(&format!(
                "[server]\nlisten = \"127.0.0.1:0\"\n[security]\n{security}\n\
                 [wasm]\nenabled = true\ninterpreter = {interpreter}\n"
            ))
            .unwrap();
            let native = !crate::wasm::uses_pulley(config.wasm.as_ref().unwrap());
            let expected = if cfg!(target_os = "linux") && native {
                engines
            } else {
                2
            };
            assert_eq!(engines_during_reload(&config), expected, "{security}");
        }
    }
}

//! バイナリエントリ（`main` から `veil::run()` で呼び出す）。

use crate::logging::*;
use crate::pool::*;
use crate::system::*;

use clap::Parser;
use ftlog::{debug, error, info, warn};
use rustls::crypto::CryptoProvider;
use std::sync::atomic::Ordering;
use std::sync::Arc;

// ktls_rustls（kTLS 対応）
#[cfg(veil_ktls)]
use crate::ktls_rustls::RustlsAcceptor;

pub use crate::config::*;
use crate::server::*;

/// OpenBSD pledge(2) の promise 集合（F-120 Phase 5）。
///
/// VM E2E での実証（`docs/backlog/features/F-120-cross-platform-epoll-kqueue-bsd.md`
/// の Phase 5 記録を参照）に基づく最小構成:
/// - `stdio`: 既に開いている fd への read/write（accept 済み接続・ログ出力）。
/// - `rpath`: TLS 証明書/鍵・静的ファイル・WASM モジュールの読み取り。
/// - `wpath`/`cpath`: アクセスログ/アプリログのローテーション・ディスクキャッシュの
///   新規ファイル作成。
/// - `inet`: TCP/UDP ソケット（bind/listen/accept/connect を含む）。
/// - `dns`: upstream ホスト名解決（`getaddrinfo`）。
/// - `flock`: ログライブラリ（ftlog）のファイルロック。
/// - `unix`: AF_UNIX ソケットの socket/connect/bind（F-164 の UDS リスナー・
///   F-170 の UDS バックエンド接続の両方に必要）。
#[cfg(target_os = "openbsd")]
const PLEDGE_PROMISES: &str = "stdio rpath wpath cpath inet dns flock unix";

// ====================
// メイン関数
// ====================

/// Runs the `veil` proxy binary: parses the command line (`-c`, `-t`, `--override`, ...), loads the
/// configuration and serves until SIGINT / SIGTERM. This is what `src/main.rs` calls; API servers use
/// [`serve`](crate::serve) instead.
pub fn run() {
    // F-237: io_uring が使えなければ（Docker の既定の seccomp・RuntimeDefault）、同じイメージの epoll 版へ
    // 切り替える（切り替え先が無ければ何もしない）。メッシュの起動（F-227）より前に行う。
    #[cfg(veil_rt_uring)]
    crate::runtime::fallback::exec_reactor_if_uring_unavailable();

    // F-182: capsicum の capability mode 用の接続ブローカーとして再実行された場合（隠し引数）。
    // 設定・ログ・ランタイムを一切初期化せずにブローカーのループへ入る。
    #[cfg(target_os = "freebsd")]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(crate::connect_broker::BROKER_ARG))
    {
        std::process::exit(crate::connect_broker::broker_main());
    }

    // F-222: Istio の pilot-agent から Envoy として起動された（argv[0] が envoy・`veil envoy ...`）
    #[cfg(feature = "mesh-istio")]
    if let Some(args) = crate::mesh::envoy_invocation() {
        std::process::exit(crate::mesh::envoy::main(args));
    }
    // Linkerd のプロキシ（イメージの /usr/lib/linkerd/linkerd2-proxy を veil にする。F-223）
    #[cfg(feature = "mesh-linkerd")]
    if crate::mesh::linkerd_invocation() {
        std::process::exit(crate::mesh::linkerd::main());
    }

    // コマンドライン引数を解析（--help, --version は clap が自動処理）
    let cli_args = CliArgs::parse();

    // -o/--override をパースしてグローバルへ確定させる（設定ファイルを読む前に行う）。
    // 起動時のみならずホットリロード（SIGHUP）・-t 検証も同じグローバル集合を通る
    // （src/config_override.rs の apply_to_toml_str が単一チョークポイント）。
    // F-179: 環境変数 `VEIL_OVERRIDE_<n>` も同じ書式で受ける。優先順位は
    // TOML < 環境変数 < CLI なので「環境変数（<n> の昇順）→ CLI」の順に連結する（後勝ち）。
    let mut overrides = crate::config_override::env_overrides_from(std::env::vars_os())
        .unwrap_or_else(|e| {
            eprintln!("veil: invalid environment override: {}", e);
            std::process::exit(1);
        });
    let cli_overrides = cli_args
        .overrides
        .iter()
        .enumerate()
        // B-779: 誤りの文は指定の中身を含まないので、何番目の指定かを添える
        .map(|(i, s)| {
            crate::config_override::ConfigOverride::parse(s).map_err(|e| format!("#{}: {e}", i + 1))
        })
        .collect::<Result<Vec<_>, String>>()
        .unwrap_or_else(|e| {
            eprintln!("veil: invalid --override: {}", e);
            std::process::exit(1);
        });
    overrides.extend(cli_overrides);
    crate::config_override::set_global_overrides(overrides);

    // F-247: 設定ファイルは -c → 環境変数 VEIL_CONFIG → 既定のパスの順で決める。設定は内蔵しない
    // （無ければ置き場所を示して止まる。パッケージは既定のパスに既定の設定を置く）。
    let (config_path, source) =
        crate::config::resolve_config_path(cli_args.config, std::env::var_os("VEIL_CONFIG"));
    if !config_path.exists() {
        eprintln!(
            "veil: configuration file not found: {} (from {})",
            config_path.display(),
            source.describe()
        );
        eprintln!(
            "veil: pass a file with -c FILE or set VEIL_CONFIG; packages install a default file at {}",
            crate::config::default_config_path().display()
        );
        eprintln!("veil: see {}", CONFIG_FILE_DOC_URL);
        std::process::exit(1);
    }
    let _ = CONFIG_PATH_SOURCE.set(source);

    let started = run_server(ServerOptions {
        config_path,
        test_config: cli_args.test_config,
    });
    // F-247: 起動の途中のエラー（設定の読み込み・bind など）で run_server から戻ったときは終了コード 1 にする
    // （今まで 0 で終わり、systemd の Restart=on-failure やスクリプトが失敗に気づけなかった）
    if !started {
        std::process::exit(1);
    }
}

/// 設定ファイルの決まり方の文書（F-247。エラーの文に出す）
const CONFIG_FILE_DOC_URL: &str =
    "https://github.com/aofusa/veil-proxy/blob/main/docs/guide/running.md#configuration-file";

/// 設定ファイルのパスがどこから決まったか（F-247。起動ログに出す。ライブラリからの起動では未設定）
static CONFIG_PATH_SOURCE: std::sync::OnceLock<crate::config::ConfigPathSource> =
    std::sync::OnceLock::new();

/// Startup options of the server (independent of CLI parsing; also used by the API library).
pub struct ServerOptions {
    /// Path of the configuration file (the same path is read again on a SIGHUP reload).
    pub config_path: std::path::PathBuf,
    /// Equivalent of `-t`: validate the configuration and exit.
    pub test_config: bool,
}

/// Loads the configuration file, starts the server and blocks until it stops (SIGINT / SIGTERM or
/// `server::request_shutdown`). The caller must settle `--override` and environment-variable
/// overrides beforehand with `config_override::set_global_overrides`.
///
/// Returns `true` when every listener and worker started and the server then stopped, and `false`
/// when the start was aborted (for example the configuration could not be loaded, a port could not
/// be bound, or the sandbox or the privilege drop failed). The reason for a failed start has been
/// written to the log or to standard error by then. After `false`, nothing of that server runs: no
/// worker has started, its listening sockets are closed, the Unix socket files it created are
/// removed, and the background threads it started have been asked to stop as after a shutdown.
///
/// It also returns `true` when a stop (SIGINT, SIGTERM or a shutdown request) comes while the start
/// waits for the first VDS snapshot (`[vds] initial_fetch_timeout_ms`): then no listener is opened, no
/// worker is started, and the server is cleaned up as after a failed start.
// B-517: 起動を終えたかは呼び出しごとの戻り値で返す。以前はプロセスで 1 個の静的な値（一度立てたら下ろさない）で、
// バイナリの run だけが見ており、ライブラリの App::run は起動に失敗しても成功を返していた。静的な値は持たないので、
// 同じプロセスの次の呼び出しが前の呼び出しの値を見ることもない
#[must_use = "`false` means that the server failed to start"]
pub fn run_server(opts: ServerOptions) -> bool {
    // B-696: 起動を終えるまでリロードを始めない（終えた印は下の「ここから先は起動を終えている」で立てる）
    crate::server::begin_startup();
    // 設定ファイルパスをグローバル変数に保存（ホットリロード用）
    CONFIG_PATH.store(Arc::new(opts.config_path.clone()));
    let config_path = opts.config_path;

    // -t オプション: 設定ファイルのテストのみ
    if opts.test_config {
        // B-409: 起動と同じく TLS の設定を組み立て、WASM のモジュールを読み込む
        match crate::config::test_config_for_startup(&config_path) {
            Ok(()) => {
                println!(
                    "veil: configuration file {} test is successful",
                    config_path.display()
                );
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!(
                    "veil: configuration file {} test failed",
                    config_path.display()
                );
                eprintln!("veil: {}", e);
                std::process::exit(1);
            }
        }
    }

    // プロセスレベルで暗号プロバイダーをインストール（aws-lc-rs使用）
    // F-122: OpenBSD は ring、他は aws_lc_rs（`crate::tls_provider` で選択）。
    // ライブラリとして組み込まれた場合はホスト側が先に入れていることがあるため、未設定のときだけ入れる。
    if CryptoProvider::get_default().is_none() {
        CryptoProvider::install_default(crate::tls_provider::provider::default_provider())
            .expect("Failed to install rustls crypto provider");
    }

    // ログの設定と [security] を先に読み込む（ログ初期化前）
    // 設定ファイルが読めない場合はデフォルト設定を使用（誤りは後の load_config が報告する）
    let early = load_early_sections(&config_path).ok();
    let logging_config = early
        .as_ref()
        .map(|e| e.logging.clone())
        .unwrap_or_default();

    // サンドボックスの名前空間は、最初のスレッド（下の init_logging が作るログのスレッド）より前に作る。
    // `unshare(2)` は呼んだスレッドにだけ効くので、スレッドを作った後では、先に作ったスレッド（ログ・リロード・
    // VDS・ACME・ヘルスチェック等）が名前空間の外に残る。マウントとホスト名は設定を読み込んだ後に行う
    // （既定の tmpfs の /tmp を、設定・証明書を読む前に掛けない）。ログの前なので、結果は控えておいて後で出す。
    #[cfg(target_os = "linux")]
    let early_namespaces = match early
        .as_ref()
        .filter(|e| e.wants_sandbox_namespaces())
        .map(|e| &e.security)
    {
        Some(sec) => {
            let requested = NamespaceRequest::from(sec);
            match crate::security::unshare_sandbox_namespaces(&build_namespace_only_config(sec)) {
                Ok(created) => EarlyNamespaces::Created { requested, created },
                Err(e) if sec.allow_security_failures => EarlyNamespaces::Failed(e.to_string()),
                Err(e) => {
                    use std::io::Write as _;
                    let mut err = std::io::stderr();
                    let _ = writeln!(err, "veil: failed to create the sandbox namespaces: {}", e);
                    let _ = writeln!(
                        err,
                        "veil: server startup aborted; to allow failures, set allow_security_failures = true in the [security] section"
                    );
                    return false;
                }
            }
        }
        _ => EarlyNamespaces::NotRequested,
    };

    // ftlogを設定に基づいて初期化
    // ftlogは内部でバックグラウンドスレッドとチャネルを使用した非同期ログライブラリ
    // 追加の非同期化層（tokio::sync::mpsc等）は不要
    // B-343: ログファイルを開けなければ理由を出して止める（以前は panic）。標準エラーが書けなくても
    // panic しないよう、書き込みの失敗は捨てる
    let _guard = match init_logging(&logging_config) {
        Ok(g) => g,
        Err(e) => {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "veil: {}", e);
            return false;
        }
    };

    // B-560: ここから後の起動の途中で false を返すときは、それまでに起こした背景のスレッドを停止と同じ手順で止める
    // （`StartupAbort`。最初のワーカーを起動する直前で外す）。ログのスレッドはプロセスで共有し、残す
    let startup_abort = StartupAbort::arm();

    // B-44 第4段: RLIMIT_NOFILE の soft limit を hard limit まで引き上げる
    // （nginx の worker_rlimit_nofile 相当。F-116 多重化後の同時 fd 需要 ~1100 が
    //   コンテナ既定 soft 1024 を超えるため。ワーカー起動・seccomp 適用より前に実行）
    crate::system::raise_nofile_limit();

    // F-05: ACME。証明書が無ければ仮の自己署名証明書を置き（設定の検証より前）、HTTP-01 の
    // 応答リスナーを bind する（特権降格・サンドボックスより前）。
    #[cfg(feature = "acme")]
    let acme_enabled = match crate::acme::bootstrap(&config_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("ACME setup error: {}", e);
            return false;
        }
    };
    #[cfg(not(feature = "acme"))]
    let acme_enabled = false;

    // B-192: 設定のロード（ルートの監視の登録）で監視スレッドを作らず、サンドボックスの後まで預ける
    #[cfg(feature = "cache")]
    crate::cache::watch::hold_threads();

    // http3: 証明書世代の初期化で、NetBSD: chroot 後のルート再解決で書き換える。
    // wasm: 起動のエンジンは、現在の設定へ移す（ここに残すと、リロードで替わった後も落ちず、プールが返らない。B-1107）
    #[cfg(any(feature = "http3", feature = "wasm", target_os = "netbsd"))]
    let mut loaded_config = match load_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Config load error: {}", e);
            return false;
        }
    };
    #[cfg(not(any(feature = "http3", feature = "wasm", target_os = "netbsd")))]
    let loaded_config = match load_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Config load error: {}", e);
            return false;
        }
    };

    // F-259: OS の信頼ストア（`"system"`）は load_config で読み終えた。以後（リロード）に初めて
    // `"system"` が現れても、サンドボックスの下では読めないので拒否する
    {
        let sec = &loaded_config.global_security;
        crate::trust_store::set_sandboxed(
            sec.enable_seccomp
                || sec.enable_landlock
                || sec.enable_capsicum
                || sec.capsicum_capability_mode
                || sec.enable_unveil
                || sec.enable_pledge
                || sec.enable_sandbox_macos
                || sec.chroot_dir.is_some(),
        );
    }

    // B-621: File のルートのハンドル（開いたディレクトリ）は設定の読み込み（`load_config`）が開いた（要求はその下だけを
    // 開く）。FreeBSD は、capability mode（`cap_enter`）の中のリロードで足したルートを開く土台として、起動時の File の
    // ルートのディレクトリの fd も登録する（F-123/F-178。`cap_enter` より前のここで 1 回だけ。リロードで足したルートは
    // この下にあるときだけ開ける）。1 つのファイルを `sendfile` で配るルートは、ファイルのあるディレクトリ（`path` の親）
    // を登録する（B-621 の 2 回目: そのルートはディレクトリのルートと同じに開き直す。以前は飛ばしたので、capability mode
    // の中では 1 つのファイルのルートを含むリロードを断った）。登録に失敗しても起動時のルートの配信は続く（警告だけ）
    #[cfg(target_os = "freebsd")]
    {
        let static_roots: Vec<std::path::PathBuf> = loaded_config
            .route
            .iter()
            .filter_map(|r| match &r.action {
                crate::config::BackendConfig::File { path, mode, .. } => {
                    let p = std::path::Path::new(path);
                    // 理由付き allow: 起動時に 1 回だけ（cap_enter の前。データプレーン非経由）
                    #[allow(clippy::disallowed_methods)]
                    let is_dir = std::fs::metadata(p).is_ok_and(|m| m.is_dir());
                    if is_dir || mode == "memory" {
                        Some(p.to_path_buf())
                    } else if crate::cache::root::file_root_dir_is_filesystem_root(p) {
                        // B-621 の 3 回目（R3-B）: ファイルシステムの根 `/` は登録しない（capability mode の中で根の fd を
                        // 持ち、どの絶対パスも「登録したルートの下」になる）。capability mode のあるときの読み込みはこの形を
                        // 設定の誤りにするので、ここは守りの二重化。警告は capability mode を使うときだけ（使わなければ
                        // 登録はリロードの土台にならない。B-621 の 4 回目）
                        if loaded_config.global_security.capsicum_capability_mode {
                            warn!(
                                "static files: the single-file route {:?} is directly in the filesystem root; its directory is not registered for capability mode",
                                p
                            );
                        }
                        None
                    } else {
                        crate::cache::root::file_root_parts(p)
                            .ok()
                            .map(|(dir, _)| dir)
                    }
                }
                _ => None,
            })
            .collect();
        if let Err(e) = crate::security::capsicum::init_static_dirfds(&static_roots) {
            warn!(
                "static files: failed to register the startup static roots for capability mode (routes added by a reload cannot be opened there): {}",
                e
            );
        }
    }

    // FreeBSD: jail_name が設定されていれば起動最初期に jail_attach する（F-120 Phase 4）。
    // root 前提・失敗は明確なエラーで起動中止する（サンドボックス/権限降格より前に行う:
    // jail 内へ移った後でこそ以降のセキュリティ処理が正しいコンテキストで動く）。
    #[cfg(target_os = "freebsd")]
    if let Some(jail_name) = loaded_config.global_security.jail_name.as_deref() {
        match crate::security::capsicum::attach_jail(jail_name) {
            Ok(()) => info!("attached to jail \"{}\"", jail_name),
            Err(e) => {
                error!("failed to attach to jail \"{}\": {}", jail_name, e);
                return false;
            }
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    if loaded_config.global_security.jail_name.is_some() {
        warn!("jail_name is set but this build does not target FreeBSD; ignoring");
    }

    // 降格先の利用者・グループ名は chroot・サンドボックスの前に ID へ解決しておく
    // （chroot 後は /etc/passwd・/etc/group を読めない。F-176）。
    let privilege_ids = match crate::system::resolve_privilege_ids(&loaded_config.global_security) {
        Ok(ids) => ids,
        Err(e) => {
            error!("Failed to drop privileges: {}", e);
            return false;
        }
    };
    // B-663: ここから後に起動をやめるとき（VDS の待ちの間の停止・bind の誤りなど）も、ACME の準備が root で作った物を
    // 降格先へ渡す（渡すのが降格の直前だけだと、root の持ち物のまま残り、次の起動の発行が書けない）
    #[cfg(all(unix, feature = "acme"))]
    startup_abort.set_acme_owner(privilege_ids.drop_target());

    // NetBSD: chroot(2)（F-140、オプトイン、root 前提）。
    //
    // NetBSD には pledge/unveil 相当のランタイム API が無いため
    // （`crate::security::netbsd` のモジュールコメント参照）、まず起動時ログで
    // 実際にサポートできる範囲（chroot + 特権降格 + rlimit）を正直に報告する。
    // chroot 自体は `drop_privileges`（setuid/setgid、entry.rs 後段）より
    // **前**に適用すること（先に setuid すると多くの実装で chroot(2) 自体が
    // `EPERM` になる）。
    #[cfg(target_os = "netbsd")]
    {
        crate::security::netbsd::report_security_support();
        if let Some(dir) = loaded_config.global_security.chroot_dir.as_deref() {
            match crate::security::netbsd::chroot_to(std::path::Path::new(dir)) {
                Ok(()) => {
                    info!("netbsd: chroot applied to \"{}\"", dir);
                    // 静的配信のベースパスを新しいルート基準で解決し直す（F-176）。B-516: chroot の中で
                    // 組み立てられないルートがあれば起動を止める（設定の誤りと同じ扱い。黙って次のルートへ流さない）
                    match crate::config::reresolve_routes_after_chroot(
                        &loaded_config.route,
                        &loaded_config.upstream_groups,
                    ) {
                        Ok(routes) => {
                            loaded_config.route = routes;
                            // B-621 の 2 回目: 監視を chroot の中で開き直したルートのハンドルのディレクトリへ付け直す
                            // （読み込みの登録は記録するだけで、付け直すのは設定を使うと決めた後）
                            #[cfg(feature = "cache")]
                            crate::cache::watch::after_reload();
                        }
                        Err(e) => {
                            error!("Config load error inside chroot(\"{}\"): {}", dir, e);
                            return false;
                        }
                    }
                }
                Err(e) => {
                    error!("netbsd: chroot(\"{}\") failed: {}", dir, e);
                    if !loaded_config.global_security.allow_security_failures {
                        return false;
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "netbsd"))]
    if loaded_config.global_security.chroot_dir.is_some() {
        warn!("chroot_dir is set but this build does not target NetBSD; ignoring");
    }

    // OpenBSD: unveil(2)（F-120 Phase 5）。
    //
    // 設定パスが確定した直後（TLS 証明書/鍵・WASM モジュールは load_config 内で既に
    // 読み込み済み・静的ファイルルートやログ/キャッシュディレクトリはこれから使う）に、
    // 設定から導出したパス集合のみへアクセスを制限する。unveil は最初の呼び出し以降
    // 明示的に unveil していないパスを ENOENT で拒否するため、最後に必ず
    // `unveil(NULL, NULL)` でロックする（ロードパスに漏れがあると以降の全アクセスが
    // 失敗し得るため、`allow_security_failures` に応じて起動可否を判断する）。
    #[cfg(target_os = "openbsd")]
    if loaded_config.global_security.enable_unveil {
        match crate::config::collect_unveil_paths(&config_path) {
            Ok(paths) => {
                // F-266: ライブラリのアップロードの一時ファイルの置き場
                #[cfg(feature = "handler")]
                let paths = {
                    let mut p = paths;
                    p.read_write_create
                        .push(crate::api::multipart::upload_tmp_dir());
                    p
                };
                let mut all_ok = true;
                for p in &paths.read_only {
                    if let Err(e) = crate::security::pledge_unveil::unveil_path(p, "r") {
                        warn!("unveil: failed to unveil '{}' (r): {}", p.display(), e);
                        all_ok = false;
                    }
                }
                for p in &paths.read_write_create {
                    // ディスクキャッシュ/ログディレクトリは初回書き込み時に自動作成される
                    // 実装だが、unveil は不存在パスに対する効果を保証しないため、
                    // ここで事前に作成しておく（起動時コールドパスの同期 fs 操作）。
                    // 理由付き allow: 起動時、unveil と権限を落とす前（データプレーン外）
                    #[allow(clippy::disallowed_methods)]
                    let created = std::fs::create_dir_all(p);
                    if let Err(e) = created {
                        warn!(
                            "unveil: failed to create directory '{}': {}",
                            p.display(),
                            e
                        );
                    }
                    if let Err(e) = crate::security::pledge_unveil::unveil_path(p, "rwc") {
                        warn!("unveil: failed to unveil '{}' (rwc): {}", p.display(), e);
                        all_ok = false;
                    }
                }
                match crate::security::pledge_unveil::lock_unveil() {
                    Ok(()) => info!(
                        "unveil: locked ({} read-only, {} read-write-create paths)",
                        paths.read_only.len(),
                        paths.read_write_create.len()
                    ),
                    Err(e) => {
                        error!("unveil: failed to lock: {}", e);
                        all_ok = false;
                    }
                }
                if !all_ok && !loaded_config.global_security.allow_security_failures {
                    error!("unveil: one or more steps failed; aborting startup (set allow_security_failures = true to continue)");
                    return false;
                }
            }
            Err(e) => {
                error!("unveil: failed to collect paths from config: {}", e);
                if !loaded_config.global_security.allow_security_failures {
                    return false;
                }
            }
        }
    }
    #[cfg(not(target_os = "openbsd"))]
    if loaded_config.global_security.enable_unveil {
        warn!("enable_unveil is set but this build does not target OpenBSD; ignoring");
    }

    // Huge Pages (Large OS Pages) 設定
    // mimallocでHuge Pagesを有効化し、TLBミスを削減
    // 注: グローバルアロケータは静的初期化されるため、
    //     この設定は以降の新規割り当てに影響する
    configure_huge_pages(loaded_config.huge_pages_enabled);

    // グレースフルシャットダウンタイムアウトを設定
    GRACEFUL_SHUTDOWN_TIMEOUT_SECS.store(
        loaded_config.graceful_shutdown_timeout_secs,
        Ordering::Relaxed,
    );

    // F-35: グローバル IP ブロックリスト（accept 段の最前線 DDoS 防御）は config の
    // ローダ内（build_loaded_config）で起動時・リロード時の両方に適用済み。
    if !loaded_config.global_security.blocked_ips.is_empty() {
        info!(
            "Front-line IP blocklist active: {} CIDR entr(ies)",
            loaded_config.global_security.blocked_ips.len()
        );
    }

    if loaded_config.graceful_shutdown_timeout_secs > 0 {
        info!(
            "Graceful shutdown timeout: {} seconds",
            loaded_config.graceful_shutdown_timeout_secs
        );
    } else {
        info!("Graceful shutdown timeout: disabled (immediate shutdown)");
    }

    // TLS アクセプターを作成（TLS のリスナーごとに、そのリスナーの ALPN のプロファイルへ `with_profile` する。F-260）
    #[cfg(veil_ktls)]
    let acceptor = RustlsAcceptor::new(loaded_config.tls_config.clone())
        .with_ktls(loaded_config.ktls_config.enabled)
        .with_fallback(loaded_config.ktls_config.fallback_enabled)
        .with_tcp_cork(loaded_config.ktls_config.tcp_cork_enabled);

    #[cfg(not(veil_ktls))]
    let acceptor = crate::simple_tls::SimpleTlsAcceptor::new(loaded_config.tls_config.clone())
        .with_ktls(loaded_config.ktls_config.enabled);

    // F-03: グローバル TLS 設定を初期化（アクセプタが毎ハンドシェイク参照）。F-260: 作った ALPN のプロファイルごと。
    let tls_profiles: Vec<crate::tls_reload::AlpnProfile> = crate::tls_reload::AlpnProfile::ALL
        .into_iter()
        .filter(|p| loaded_config.tls_profiles[p.index()].is_some())
        .collect();
    for p in &tls_profiles {
        if let Some(c) = &loaded_config.tls_profiles[p.index()] {
            crate::tls_reload::init_global_tls_config(*p, c.clone());
        }
    }

    // F-10: OpenTelemetry エクスポータを起動（feature 有効かつ enabled 時のみ）
    #[cfg(feature = "opentelemetry")]
    {
        let otel = &loaded_config.opentelemetry;
        if otel.enabled {
            crate::otel::init_global(crate::otel::OtelConfig {
                enabled: true,
                endpoint: otel.endpoint.clone(),
                service_name: otel.service_name.clone(),
                batch_interval_secs: otel.batch_interval_secs,
            });
            info!(
                "OpenTelemetry enabled: exporting to {} (interval: {}s)",
                // B-806: URL の利用者名・パスワードは伏せる
                crate::config::shown_url(&otel.endpoint),
                otel.batch_interval_secs
            );
        }
    }

    // F-03: 証明書ホットリロードスレッドを起動する。
    //
    // B-511: `[tls]` があれば必ず起こす（SIGHUP と管理 API の `POST …/tls/reload` で証明書を読み直す）。
    // `auto_reload` は定期の確かめ（ファイルの変更の検知）だけを切り替える。以前は `auto_reload = true` か ACME の
    // ときだけ起こしていたので、それ以外では SIGHUP でも管理 API でも証明書が替わらず、管理 API は成功を返していた。
    // ACME が証明書を差し替えるので、ACME 有効時は auto_reload の設定に関わらず定期の確かめも動かす。
    // このスレッドはサンドボックスより前に作るので Landlock の外で動く（証明書のディレクトリを許可に入れなくてよい）。
    let tls_reloader_enabled = (!loaded_config.tls_cert_path.is_empty()
        && !loaded_config.tls_key_path.is_empty())
        || acme_enabled;
    if tls_reloader_enabled {
        let cert_path = std::path::PathBuf::from(&loaded_config.tls_cert_path);
        let key_path = std::path::PathBuf::from(&loaded_config.tls_key_path);
        let interval = loaded_config.tls_reload_interval_secs.max(1);
        let periodic = loaded_config.tls_auto_reload || acme_enabled;
        let ktls_enabled = loaded_config.ktls_config.enabled;
        // F-50: リロード時も設定された暗号スイートを維持する
        let cipher_suites = loaded_config.tls_cipher_suites.clone();
        // F-260: 起動時に作った ALPN のプロファイルを全部作り直す（ACME の差し替えも同じ経路）
        let builder: crate::tls_reload::ServerConfigBuilder = Box::new(move |c, k, profile| {
            crate::config::build_server_config_from_paths(
                c,
                k,
                ktls_enabled,
                profile.http2(),
                &cipher_suites,
            )
        });
        match crate::tls_reload::TlsCertReloader::new_global(
            cert_path,
            key_path,
            builder,
            tls_profiles.clone(),
        ) {
            Ok(reloader) => {
                spawn_tls_reloader(reloader, interval, periodic);
                if periodic {
                    info!(
                        "TLS certificate auto-reload enabled (interval: {}s, SIGHUP supported)",
                        interval
                    );
                } else {
                    info!("TLS certificate reload on SIGHUP enabled (auto_reload is off: the files are not checked periodically)");
                }
            }
            Err(e) => {
                warn!("Failed to initialize TLS cert reloader: {}", e);
            }
        }
    }

    let ktls_config = Arc::new(loaded_config.ktls_config.clone());

    // CURRENT_CONFIG を初期化（ホットリロード対応）
    // ワーカースレッドは CURRENT_CONFIG.load() を使用して最新の設定を取得
    let runtime_config = RuntimeConfig {
        route: loaded_config.route.clone(),
        optimized_router: loaded_config.optimized_router.clone(),
        tls_config: Some(loaded_config.tls_config.clone()),
        ktls_config: ktls_config.clone(),
        // F-260: 平文の方針の表（リスナーの id で引く。リダイレクト先のポートも各リスナーが持つ）
        cleartext: loaded_config
            .listeners
            .iter()
            .map(|l| l.cleartext)
            .collect(),
        global_security: Arc::new(loaded_config.global_security.clone()),
        prometheus_config: Arc::new(loaded_config.prometheus_config.clone()),
        #[cfg(feature = "admin")]
        admin_config: Arc::new(loaded_config.admin_config.clone()),
        #[cfg(feature = "access-log")]
        access_log_config: Arc::new(loaded_config.access_log_config.clone()),
        upstream_groups: loaded_config.upstream_groups.clone(),
        #[cfg(feature = "http2")]
        http2_enabled: loaded_config.http2_enabled,
        #[cfg(feature = "http2")]
        http2_config: loaded_config.http2_config.clone(),
        #[cfg(feature = "http3")]
        http3_config: loaded_config.http3_config.clone(),
        #[cfg(feature = "wasm")]
        wasm_filter_engine: loaded_config.wasm_filter_engine.clone(),
        performance: loaded_config.performance.clone(),
        #[cfg(feature = "l4-proxy")]
        l4_listeners: Arc::new(loaded_config.l4_listeners.clone()),
    };
    // `[prometheus] enabled` を記録側の実行時スイッチへ反映する（config::reload と同じ）。
    crate::metrics::set_metrics_runtime_enabled(runtime_config.prometheus_config.enabled);
    // B-289: サーキットブレーカーの状態ゲージは状態が変わるまで出ないので、起動時の値を出しておく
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
    CURRENT_CONFIG.store(Arc::new(runtime_config));
    info!("Runtime configuration initialized (hot reload enabled via SIGHUP)");

    // Graceful Shutdown用のシグナルハンドラを設定。
    // B-597: VDS の最初のスナップショットの待ち（`initial_fetch_timeout_ms`）より前に置く。待ちの間の SIGTERM・SIGINT は
    // 停止の印を立てて待ちを抜け、下で起動をやめる。以前は待ちの後に置いていたので、待ちの間の SIGTERM・SIGINT・SIGHUP は
    // 既定の動作でプロセスを終わらせていた（シグナルによる終了で、停止の終了コード 0 にならない）。ここから下の
    // 「起動をやめる」までの間に false を返すのは、VDS の手伝いのスレッドが降格先の身元になれないとき（B-657）だけ
    // （シグナルのスレッドが起動の失敗の後に残るのは前と同じ。B-566）
    setup_signal_handler();

    // F-04: VDS（制御プレーンからの動的設定配信）。`[vds] enabled = true` のときだけ専用スレッドを起動する。
    // B-597: 最初のスナップショットの待ちの間に停止を求められたら、待ち受けを開かずに起動をやめる。後始末は起動の
    // 失敗と同じ `StartupAbort`（外さずに戻る）。停止なので true を返す（バイナリは終了コード 0、ライブラリは Ok）
    // B-657: スナップショットの適用は、降格の前でも降格先の利用者の身元で読む（Linux）。手伝いのスレッドが身元に
    // なれなければ起動の失敗（誤りは `spawn_if_enabled` がログに出した）
    #[cfg(all(feature = "vds", unix))]
    let vds_drop_to = privilege_ids.drop_target();
    #[cfg(all(feature = "vds", not(unix)))]
    let vds_drop_to = None;
    // B-657: Landlock を掛ける設定では、スナップショットからルートが来る設定の読み込み（どのスレッドでも）が
    // クライアントへ返すために読むファイルを、Landlock の許可の下に限る。根は Landlock を組むのと同じ起動の設定の
    // 許可で、手伝いのスレッドを作る前（最初のスナップショットの適用より前）に 1 回だけ置く
    #[cfg(all(target_os = "linux", feature = "vds"))]
    if loaded_config.global_security.enable_landlock {
        crate::config::set_served_file_allow_lists(&loaded_config.global_security);
    }
    #[cfg(feature = "vds")]
    match crate::vds::spawn_if_enabled(config_path.clone(), vds_drop_to) {
        crate::vds::InitialSnapshot::StopRequested => {
            info!("Stop requested while waiting for the initial VDS snapshot; startup abandoned without opening the listeners");
            return true;
        }
        crate::vds::InitialSnapshot::Failed => return false,
        crate::vds::InitialSnapshot::NotWaited
        | crate::vds::InitialSnapshot::Applied
        | crate::vds::InitialSnapshot::TimedOut
        | crate::vds::InitialSnapshot::ThreadStopped { .. } => {}
    }

    let hostname = hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "unknown".to_string());

    let num_threads = loaded_config.num_threads;

    info!("============================================");
    info!("High-Performance Reverse Proxy Server");
    match CONFIG_PATH_SOURCE.get() {
        Some(src) => info!(
            "Config File: {} (from {})",
            config_path.display(),
            src.describe()
        ),
        None => info!("Config File: {}", config_path.display()),
    }
    info!("Hostname: {}", hostname);
    info!("Threads: {} (CPU cores: {})", num_threads, num_cpus::get());
    info!(
        "Reuseport Balancing: {:?}",
        loaded_config.reuseport_balancing
    );
    info!("Read Timeout: {:?}", READ_TIMEOUT);
    info!("Write Timeout: {:?}", WRITE_TIMEOUT);
    info!("Connect Timeout: {:?}", CONNECT_TIMEOUT);
    info!("Idle Timeout: {:?}", IDLE_TIMEOUT);

    // ログ設定のログ出力
    info!(
        "Logging: level={}, channel_size={}, flush_interval={}ms",
        loaded_config.logging.level,
        loaded_config.logging.channel_size,
        loaded_config.logging.flush_interval_ms
    );
    match loaded_config.logging.resolved_app_path() {
        Some(p) => info!("Logging: app log (INFO/WARN/DEBUG) -> file '{}'", p),
        None => info!("Logging: app log (INFO/WARN/DEBUG) -> stdout"),
    }
    match loaded_config.logging.resolved_error_path() {
        Some(p) => info!("Logging: error log (ERROR) -> file '{}'", p),
        None => info!("Logging: error log (ERROR) -> stderr"),
    }

    // kTLS設定のログ出力
    log_ktls_status(&ktls_config);

    info!("============================================");

    // 構造化アクセスログライタースレッドを起動（access-log feature が有効な場合のみ）
    // ホットパスの stderr グローバルロックを排除し、専用スレッドで非同期書き込みする
    #[cfg(feature = "access-log")]
    {
        let cfg = CURRENT_CONFIG.load();
        crate::access_log::init_access_log_writer(&cfg.access_log_config);
    }

    // 設定リロードスレッドを起動（SIGHUP で設定を動的更新）
    spawn_reload_thread();

    // 健康チェックスレッドを起動（Upstream の健康状態を監視）
    spawn_health_check_thread();

    // キャッシュクリーンアップスレッドを起動（期限切れエントリの削除、LRU eviction）。プロキシのキャッシュのストアは
    // 設定ロードがルートごとに作る（B-494。以前はここで全ルート共有の 100 MB のマネージャーを 1 つ作った）
    #[cfg(feature = "cache")]
    spawn_cache_cleanup_thread();

    // WASMタイマースレッドを起動（on_tick コールバック処理）
    #[cfg(feature = "wasm")]
    spawn_wasm_tick_thread();

    // F-139: WASM gRPC 呼び出し専用の実行スレッドを起動（tick スレッドとは分離）。
    #[cfg(all(feature = "wasm", feature = "grpc"))]
    spawn_wasm_grpc_thread();

    let mut handles = Vec::with_capacity(num_threads);

    // CPU アフィニティ（F-310: 既定は固定しない。`[performance] cpu_affinity = "cores"` で固定する）
    let cpu_affinity = loaded_config.performance.cpu_affinity;
    let core_ids = crate::listener_workers::worker_core_ids(cpu_affinity);
    crate::listener_workers::log_cpu_affinity("", cpu_affinity, core_ids.as_deref(), num_threads);

    // SO_REUSEPORT振り分け設定
    let reuseport_balancing = loaded_config.reuseport_balancing;

    // ====================
    // サンドボックス適用（bubblewrap相当）
    // ====================
    //
    // Linuxのnamespace分離、bind mounts、capabilities制限を適用します。
    // 権限降格やseccomp/Landlockより先に適用します。
    //
    // 適用順序:
    // 1. サンドボックス setup（namespace分離、bind mounts）
    // 2. 権限降格（setuid/setgid）
    // 3. サンドボックス lockdown（PR_SET_NO_NEW_PRIVS、ケイパビリティ制限）
    // 4. Landlock（ファイルシステム制限）
    // 5. seccomp（システムコール制限）
    // ====================

    let sandbox_config = if loaded_config.global_security.enable_sandbox {
        // サンドボックスサポート状況をレポート
        crate::security::report_sandbox_support();
        Some(build_sandbox_config(&loaded_config.global_security))
    } else {
        None
    };

    // 名前空間は起動の最初に作ってある（`early_namespaces`）。ここではその中でマウントとホスト名を適用する。
    // 作れていない名前空間に対してマウント・ホスト名を適用すると、ホストの側を書き換えるので、作れたときだけ行う
    #[cfg(target_os = "linux")]
    let sandbox_setup_allowed = match (&sandbox_config, &early_namespaces) {
        (None, _) => false,
        (Some(_), EarlyNamespaces::Created { requested, created }) => {
            if *requested != NamespaceRequest::from(&loaded_config.global_security) {
                // 先読みと読み込みで設定が違う（起動の途中でファイルが差し替えられた等）
                error!("The [security] sandbox_unshare_* settings changed while veil was starting; restart veil");
                return false;
            }
            match created {
                Some(flags) => info!(
                    "Sandbox: namespaces created before any other thread started: {}",
                    flags
                ),
                None => info!("Sandbox: no namespace isolation was requested"),
            }
            if requested.net {
                warn!(
                    "Sandbox: the network namespace is isolated: listeners are not reachable from outside it, and \
                     upstreams, ACME, VDS and OpenTelemetry endpoints cannot be reached"
                );
            }
            true
        }
        (Some(_), EarlyNamespaces::Failed(e)) => {
            warn!(
                "Failed to create the sandbox namespaces: {} - continuing without namespaces, mounts and hostname",
                e
            );
            false
        }
        (Some(_), EarlyNamespaces::NotRequested) => {
            // 先読みでは無効・読めなかったのに、読み込みでは有効になっている
            if loaded_config.global_security.allow_security_failures {
                warn!("The sandbox was not enabled when veil started creating threads - continuing without namespaces, mounts and hostname");
                false
            } else {
                error!("The [security] enable_sandbox setting changed while veil was starting; restart veil");
                return false;
            }
        }
    };
    #[cfg(not(target_os = "linux"))]
    let sandbox_setup_allowed = sandbox_config.is_some();

    if let Some(sandbox_config) = sandbox_config.as_ref().filter(|_| sandbox_setup_allowed) {
        match crate::security::apply_sandbox_setup(sandbox_config) {
            Ok(()) => {
                info!("Sandbox restrictions applied successfully");
                if sandbox_config.unshare_mount {
                    info!("Sandbox: Mount namespace isolated");
                }
                if sandbox_config.unshare_uts {
                    info!(
                        "Sandbox: UTS namespace isolated (hostname: {})",
                        sandbox_config.hostname.as_deref().unwrap_or("default")
                    );
                }
                if sandbox_config.unshare_ipc {
                    info!("Sandbox: IPC namespace isolated");
                }
            }
            Err(e) => {
                if loaded_config.global_security.allow_security_failures {
                    warn!(
                        "Failed to apply sandbox restrictions: {} - continuing without sandbox",
                        e
                    );
                } else {
                    error!("Failed to apply sandbox restrictions: {}", e);
                    error!("Server startup aborted. To allow failures, set allow_security_failures = true in config.toml");
                    return false;
                }
            }
        }
    }

    // ====================
    // 乱数生成器の最初の利用（B-525）
    // ====================
    //
    // 待ち受けを開く前に、このスレッドで済ませる。AWS-LC はプロセスで最初に乱数を引くときに CPU のジッタから種を
    // 集め、空いた機械で約 150ms、CPU の混んだ機械では 1 秒ほど掛かる。TLS のセッションチケットの鍵を作る構成（既定）
    // では設定の読み込みの中で済んでいたが、`session_resumption = "off"` では、待ち受けを開いた後のワーカーの最初の
    // TLS ハンドシェイク（上流への TLS も同じ）で起き、その間ワーカーのイベントループが止まっていた。HTTP/3 の
    // ワーカーは接続 ID の鍵を作る所で止まり、UDP のポートが開いてから最初の応答まで待たせていた。
    let rng_warm_up = crate::tls_provider::warm_up_rng();
    info!(
        "Random number generator ready ({} ms)",
        rng_warm_up.as_millis()
    );
    // B-575: キャッシュのキーのハッシュのシードも、ワーカーを起こす前にここで決める
    #[cfg(feature = "cache")]
    crate::cache::init_key_seed();

    // ====================
    // INET のリスナーの bind（B-507）
    // ====================
    //
    // HTTP の TCP・HTTP/3 の UDP・`[[l4]]` の TCP と UDP は、特権の降格の前にこのスレッドで全部 bind する
    // （降格すると capability が消え、1024 未満のポートを開けない。以前は降格の後に各ワーカーが bind していた）。
    // ワーカーの順に作って渡すので、reuseport のグループの添字とワーカーの番号が一致する（F-303）。グループの
    // 持ち主は降格の前の利用者になり、降格後の利用者の別のプロセスは同じグループへ入れない。
    // 1 本でも失敗したら起動を止める（run_server は false を返し、バイナリは終了コード 1・ライブラリの App::run は
    // Err。一部のリスナーだけで黙って動かさない）。UDS は、ソケットのファイルの持ち主を降格後の利用者にするため、
    // 降格の後に bind する。
    let mut bound_tcp: Vec<Vec<crate::runtime::tcp::TcpListener>> =
        Vec::with_capacity(loaded_config.listeners.len());
    for spec in loaded_config.listeners.iter() {
        match crate::listener_workers::bind_tcp_workers(
            spec,
            spec.worker_count(num_threads),
            reuseport_balancing,
        ) {
            Ok(listeners) => bound_tcp.push(listeners),
            Err(e) => {
                error!(
                    "Bind error on listener \"{}\" {}: {}",
                    spec.name, spec.addr, e
                );
                return false;
            }
        }
    }
    #[cfg(feature = "http3")]
    let mut bound_http3: Vec<Vec<crate::udp::QuicUdpSocket>> = Vec::new();
    #[cfg(feature = "http3")]
    for spec in loaded_config.listeners.iter() {
        let Some(addr) = spec.http3 else { continue };
        match crate::listener_workers::bind_http3_sockets(
            spec,
            addr,
            spec.worker_count(num_threads),
            loaded_config.http3_config.gso_gro_enabled,
        ) {
            Ok(sockets) => bound_http3.push(sockets),
            Err(e) => {
                error!(
                    "Bind error on listener \"{}\" HTTP/3 {} (UDP): {}",
                    spec.name, addr, e
                );
                return false;
            }
        }
    }
    #[cfg(feature = "l4-proxy")]
    let bound_l4 = match crate::l4::server::bind_l4_listeners(
        &loaded_config.l4_listeners,
        num_threads,
        reuseport_balancing,
    ) {
        Ok(sockets) => sockets,
        Err(e) => {
            error!("Bind error on {}", e);
            return false;
        }
    };

    info!("Listening sockets bound");

    // ACME: 起動の準備（bootstrap）で root が作った置き場所・仮の証明書・目印を、降格先の利用者の持ち物にする
    // （降格しないなら控えを手放すだけ）。そのままだと、降格後の発行のスレッドが読めず・書けない
    #[cfg(all(unix, feature = "acme"))]
    if let Err(e) = crate::acme::hand_over_created(privilege_ids.drop_target()) {
        error!("ACME setup error: {}", e);
        return false;
    }

    // 権限降格（設定されている場合）。INET のリスナーは上で bind 済みなので、降格後の利用者に
    // CAP_NET_BIND_SERVICE は要らない（1024 未満のポートもそのまま使える）。
    if let Err(e) = drop_privileges(&privilege_ids) {
        error!("Failed to drop privileges: {}", e);
        return false;
    }

    // F-05: ACME の発行・更新は降格の後に始める（降格の前に始めると、root のまま発行を始めて、鍵・証明書・
    // アカウントの鍵を root の持ち物で書くことがあった）。F-345: ここでは、証明書と置き場所を読み書きする手伝いの
    // スレッドだけを作る（Landlock・seccomp より前なので、Landlock の外で動く）。CA と話す発行のスレッドは、
    // サンドボックスの後に作る（下の `acme::spawn`）
    #[cfg(feature = "acme")]
    if acme_enabled {
        crate::acme::spawn_file_thread();
    }

    if let Some(ref sandbox_config) = sandbox_config {
        match crate::security::apply_sandbox_lockdown(sandbox_config) {
            Ok(()) => {
                if !sandbox_config.keep_capabilities.is_empty() {
                    info!(
                        "Sandbox: Keeping only capabilities: {:?}",
                        sandbox_config.keep_capabilities
                    );
                } else if !sandbox_config.drop_capabilities.is_empty() {
                    info!(
                        "Sandbox: Dropped capabilities: {:?}",
                        sandbox_config.drop_capabilities
                    );
                }
            }
            Err(e) => {
                if loaded_config.global_security.allow_security_failures {
                    warn!(
                        "Failed to apply sandbox lockdown: {} - continuing without capability restriction",
                        e
                    );
                } else {
                    error!("Failed to apply sandbox lockdown: {}", e);
                    error!("Server startup aborted. To allow failures, set allow_security_failures = true in config.toml");
                    return false;
                }
            }
        }
    }

    // ====================
    // io_uring / seccomp セキュリティ制限
    // ====================
    //
    // 権限降格後、ワーカースレッド起動前にセキュリティ制限を適用します。
    // これにより、io_uringの悪用リスクを低減します。
    //
    // 注意: seccomp・Landlock は不可逆で、掛けたスレッド（このメインスレッド）と、その後に作るスレッド
    // （ワーカー等）にだけ効く（TSYNC を使わないので、既に動いている背景スレッドには効かない）。
    // 静的配信の監視スレッドは設定のロードでは作らずに預け、この後で作る（B-192）。
    // ====================

    // セキュリティ機能のサポート状況をレポート
    crate::security::report_security_status();

    // ログ出力先ファイルの親ディレクトリを Landlock 書き込み許可へ自動追加する。
    // （Landlock 有効時にログ書き込みが拒否されるのを防ぐ。日次ローテーションで生成される
    //   ファイルも同ディレクトリ配下のため、ファイル単体でなく親ディレクトリを許可する。）
    let mut landlock_write_paths = loaded_config.global_security.landlock_write_paths.clone();
    {
        let mut add_parent_dir = |file_path: Option<&str>| {
            if let Some(path) = file_path {
                let dir = std::path::Path::new(path)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ".".to_string());
                if !landlock_write_paths.contains(&dir) {
                    landlock_write_paths.push(dir);
                }
            }
        };
        add_parent_dir(loaded_config.logging.resolved_app_path());
        add_parent_dir(loaded_config.logging.resolved_error_path());
        #[cfg(feature = "access-log")]
        add_parent_dir(loaded_config.access_log_config.file_path.as_deref());
    }

    // F-170: UDS バックエンド（HTTP 上流・L4 上流）のソケットパスを Landlock 書き込み
    // 許可へ追加する（Landlock の FS 権限は UDS connect を仲介しないと考えられるが、
    // 将来の ABI 変更に備えた保守的措置）。
    #[cfg(feature = "l4-proxy")]
    let l4_listeners_for_uds = loaded_config.l4_listeners.as_slice();
    #[cfg(not(feature = "l4-proxy"))]
    let l4_listeners_for_uds: &[crate::config::L4ListenerConfig] = &[];
    for p in crate::config::collect_uds_backend_paths_from_loaded(
        &loaded_config.route,
        &loaded_config.upstream_groups,
        l4_listeners_for_uds,
    ) {
        let s = p.to_string_lossy().into_owned();
        if !landlock_write_paths.contains(&s) {
            landlock_write_paths.push(s);
        }
    }
    // F-266: ライブラリのアップロードの一時ファイルの置き場（[api] upload_tmp_dir）
    #[cfg(feature = "handler")]
    {
        let d = crate::api::multipart::upload_tmp_dir()
            .to_string_lossy()
            .into_owned();
        if !landlock_write_paths.contains(&d) {
            landlock_write_paths.push(d);
        }
    }

    // セキュリティ設定を構築
    let security_config = crate::security::SecurityConfig {
        enable_io_uring_restrictions: true, // カスタム io_uring 実装で IORING_REGISTER_RESTRICTIONS を適用
        enable_seccomp: loaded_config.global_security.enable_seccomp,
        seccomp_mode: crate::security::SeccompMode::parse_str(
            &loaded_config.global_security.seccomp_mode,
        ),
        enable_landlock: loaded_config.global_security.enable_landlock,
        landlock_read_paths: loaded_config.global_security.landlock_read_paths.clone(),
        landlock_write_paths,
    };

    // セキュリティ制限を適用
    if security_config.enable_seccomp || security_config.enable_landlock {
        match crate::security::apply_security_restrictions(&security_config) {
            Ok(()) => {
                info!("Security restrictions applied successfully");
                if security_config.enable_seccomp {
                    info!("seccomp: mode={:?}", security_config.seccomp_mode);
                }
                if security_config.enable_landlock {
                    info!(
                        "Landlock: read_paths={:?}, write_paths={:?}",
                        security_config.landlock_read_paths, security_config.landlock_write_paths
                    );
                }
            }
            Err(e) => {
                if loaded_config.global_security.allow_security_failures {
                    warn!(
                        "Failed to apply security restrictions: {} - continuing without them",
                        e
                    );
                } else {
                    error!("Failed to apply security restrictions: {}", e);
                    error!("Server startup aborted. To allow failures, set allow_security_failures = true in config.toml");

                    // より詳細なエラーメッセージ
                    if security_config.enable_seccomp {
                        error!("seccomp was enabled but failed to apply");
                    }
                    if security_config.enable_landlock {
                        error!("Landlock was enabled but failed to apply");
                    }
                    error!("Hint: Check kernel version requirements (seccomp: Linux 3.17+, Landlock: Linux 5.13+)");
                    error!("Hint: Ensure required privileges are available");

                    return false;
                }
            }
        }
    }

    // 設定のロードで預けた静的配信の監視スレッドを、サンドボックスの後で作る（B-192）
    #[cfg(feature = "cache")]
    crate::cache::watch::release_threads();

    // B-514: ACME の HTTP-01 の応答も、サンドボックスの後に始める（リスナーは起動の準備で bind 済み。インターネット
    // からの要求を読むスレッドを Landlock の中に置く。それまでに届いた接続はカーネルの待ち行列で待つ）
    #[cfg(feature = "acme")]
    if acme_enabled {
        crate::acme::serve_challenges();
        // F-345: 発行のスレッドもサンドボックスの後に作る（全体の Landlock を継ぎ、さらにファイルを何も開けなくする。
        // ファイルの仕事は上で作った手伝いのスレッドへ頼む）
        crate::acme::spawn();
    }

    // FreeBSD: capsicum（F-120 Phase 4）。
    //
    // リスナー fd の rights 制限（`enable_capsicum`）は `server::create_listener`
    // （各ワーカーの listener 作成経路）で個別に適用済み。
    //
    // capability mode（`capsicum_capability_mode`、オプトイン）はここでは適用**しない**:
    // `cap_enter(2)` はプロセス全体へ即時に効き、capability mode 中は `bind(2)` が
    // 禁止されるため、各ワーカースレッドが SO_REUSEPORT_LB listener を bind し終える
    // **前に** 入ると全ワーカーが Bind error で死ぬ（F-120 Phase 4 の VM 検証で発見）。
    // 適用は全 TLS ワーカーの listener bind 完了をバリアで待ってから行う（後段参照）。
    #[cfg(target_os = "freebsd")]
    let capsicum_capability_mode_requested = {
        let sec = &loaded_config.global_security;
        if sec.capsicum_capability_mode {
            #[cfg(feature = "l4-proxy")]
            let has_l4 = !loaded_config.l4_listeners.is_empty();
            #[cfg(not(feature = "l4-proxy"))]
            let has_l4 = false;
            #[cfg(feature = "http3")]
            let http3 = loaded_config.listeners.iter().any(|l| l.http3.is_some());
            #[cfg(not(feature = "http3"))]
            let http3 = false;
            // metrics（Prometheus）はメインリスナーのルートとして配信されるため
            // 追加リスナーは無く、capability mode の妨げにならない。
            // HTTP→HTTPS リダイレクトリスナーは cap_enter 後の bind になるため不可。
            // 判定はリロード時（F-178）と共用する。上流への接続は接続ブローカー（F-182）が
            // 代行するので、プロキシ・upstream は阻害要因ではない。
            let facts = crate::config::CapModeFacts { has_l4, http3 };
            // F-181: 要求したのに入れない構成は、既定で起動を中止する（fail-closed）。
            use crate::config::CapModeDecision;
            match crate::config::capability_mode_decision(
                true,
                crate::config::capability_mode_blocker(&facts),
                sec.allow_security_failures,
            ) {
                // F-182: 上流があれば、cap_enter より前（ここ。特権降格の後）に接続ブローカーを
                // 起動する。起動できなければ他の失敗と同じく既定で起動を中止する。
                CapModeDecision::Enter => {
                    let allow = crate::config::startup_connect_allowlist(&loaded_config);
                    if allow.is_empty() {
                        true
                    } else {
                        match crate::connect_broker::start(allow) {
                            Ok(()) => true,
                            Err(e) if sec.allow_security_failures => {
                                warn!(
                                    "capsicum: failed to start the connect broker ({}); continuing in \
                                     rights-limited mode because allow_security_failures = true",
                                    e
                                );
                                false
                            }
                            Err(e) => {
                                let msg = format!(
                                    "capsicum: failed to start the connect broker ({}); aborting startup \
                                     (set allow_security_failures = true to continue in rights-limited mode)",
                                    e
                                );
                                error!("{}", msg);
                                eprintln!("{}", msg);
                                std::process::exit(1);
                            }
                        }
                    }
                }
                CapModeDecision::NotRequested => false,
                CapModeDecision::RightsLimitedOnly(b) => {
                    warn!(
                        "capsicum: capability mode requested but {}; continuing in \
                         rights-limited mode because allow_security_failures = true",
                        b.as_str()
                    );
                    false
                }
                CapModeDecision::Abort(b) => {
                    let msg = format!(
                        "capsicum: capability mode requested but {}; aborting startup \
                         (set allow_security_failures = true to continue in rights-limited mode)",
                        b.as_str()
                    );
                    error!("{}", msg);
                    eprintln!("{}", msg);
                    std::process::exit(1);
                }
            }
        } else {
            false
        }
    };
    #[cfg(target_os = "freebsd")]
    if loaded_config.global_security.enable_capsicum {
        info!("capsicum: cap_rights_limit enforcement enabled for long-lived fds");
    }
    #[cfg(not(target_os = "freebsd"))]
    if loaded_config.global_security.enable_capsicum
        || loaded_config.global_security.capsicum_capability_mode
    {
        warn!("enable_capsicum / capsicum_capability_mode is set but this build does not target FreeBSD; ignoring");
    }
    #[cfg(not(target_os = "openbsd"))]
    if loaded_config.global_security.enable_pledge {
        warn!("enable_pledge is set but this build does not target OpenBSD; ignoring");
    }
    #[cfg(not(target_os = "macos"))]
    if loaded_config.global_security.enable_sandbox_macos {
        warn!("enable_sandbox_macos is set but this build does not target macOS; ignoring");
    }
    #[cfg(not(windows))]
    if loaded_config.global_security.enable_job_object_windows {
        warn!("enable_job_object_windows is set but this build does not target Windows; ignoring");
    }
    // Windows Job Object（best-effort、v0.6.0/F-125）: pledge/macOS sandbox と異なり
    // listener bind のバリアを必要としない（プロセス数/道連れ終了の粗粒度制限のため、
    // 早期に適用しても以降の bind/connect を妨げない）。起動直後のコールドパスで適用する。
    #[cfg(windows)]
    if loaded_config.global_security.enable_job_object_windows {
        match crate::security::windows_security::apply() {
            Ok(()) => {}
            Err(e) => {
                error!("windows job object: failed to apply: {}", e);
                if !loaded_config.global_security.allow_security_failures {
                    std::process::exit(1);
                }
            }
        }
    }

    // 同時接続数制限
    let max_connections = loaded_config.global_security.max_concurrent_connections;

    // FreeBSD capability mode 用の bind 完了バリア。
    // 各 TLS ワーカーが listener bind に成功したらカウントを進め、全ワーカー分
    // 揃ってから `cap_enter(2)` する（capability mode 中は bind 不可のため、
    // 先に入ると全ワーカーが Bind error で死ぬ）。
    #[cfg(target_os = "freebsd")]
    let listeners_ready = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // OpenBSD pledge(2) 用の bind 完了バリア。
    // pledge の "inet" promise は bind(2)/connect(2)/accept(2) を許すため FreeBSD の
    // capability mode ほど厳密なバリアは不要という見立てだが、適用順序を保守的に
    // 揃えるため FreeBSD と同じ「全ワーカー bind 完了後」に pledge する
    // （設計ドキュメント 4.3 節、E2E で実証の上 Phase 5 メモに記録）。
    #[cfg(target_os = "openbsd")]
    let listeners_ready = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // macOS sandbox_init(3) 用の bind 完了バリア（F-125）。プロファイルはネットワークを
    // 無条件許可するため FreeBSD/OpenBSD ほど bind 順序への依存は無いが、適用順序を
    // 保守的に揃えるため同じく「全ワーカー bind 完了後」に適用する。
    #[cfg(target_os = "macos")]
    let listeners_ready = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // 上の 3 つのバリアが待つ bind の数。TCP の全リスナー（TLS・平文）のワーカーを数える
    // （以前は TLS のワーカーだけで、待つスレッド自体も TLS のリスナーがあるときだけ起動していた。平文だけの設定
    // ＝パッケージの既定の設定では capability mode・pledge・sandbox_init が掛からず、FreeBSD は起動を中止していた。B-163）。
    // F-260: リスナーごとの `threads` の和（HTTP/3 は今までどおり数えない）。
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "macos"))]
    let barrier_expected: usize = loaded_config
        .listeners
        .iter()
        .map(|l| l.worker_count(num_threads))
        .sum();

    // TCP のリスナー（TLS・平文）を `[server] listen` → `listen_cleartext` → `[[listener]]` の順に起動する（F-260）。
    let worker_env = crate::listener_workers::WorkerEnv {
        core_ids: core_ids.clone(),
        #[cfg(target_os = "linux")]
        concentrate_connections: loaded_config.concentrate_connections,
        max_conn: max_connections,
        #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "macos"))]
        listeners_ready: std::sync::Arc::clone(&listeners_ready),
    };
    // veil 自身が bind した UDS のソケットファイル（グレースフルシャットダウン時に unlink する。F-164）
    #[cfg(unix)]
    let mut unix_socket_paths: Vec<std::path::PathBuf> = Vec::new();

    // ====================
    // UDS のリスナーの bind（B-560）
    // ====================
    //
    // 全リスナーの待ち受けを、どのリスナーのワーカーも起動する前に用意する。TCP は上で bind 済み（B-507）で、UDS は
    // ここで bind する（ソケットのファイルの持ち主を降格後の利用者にするため、降格・サンドボックスの後）。以前は
    // リスナーごとにワーカーを起動する中で UDS を bind していたので、後ろのリスナーの bind に失敗すると、前の
    // リスナーのワーカーを動かしたまま false を返していた（ライブラリでは Err の後も要求に答えた）。
    // 1 本でも失敗したら、用意した分を閉じ、この起動で作ったソケットファイル（停止で消すのと同じもの）を消して止める。
    // 失敗したパスは消さない（veil が作ったものではない。別のプロセスの物かもしれない）。
    let mut prepared_listeners = Vec::with_capacity(loaded_config.listeners.len());
    for (spec, bound) in loaded_config.listeners.iter().zip(bound_tcp) {
        match crate::listener_workers::prepare_tcp_listener(
            spec,
            spec.worker_count(num_threads),
            bound,
        ) {
            Ok(prepared) => {
                #[cfg(unix)]
                unix_socket_paths.extend(prepared.unix_socket_path().map(|p| p.to_path_buf()));
                prepared_listeners.push(prepared);
            }
            Err(e) => {
                error!(
                    "Bind error on listener \"{}\" {}: {}",
                    spec.name, spec.addr, e
                );
                // 停止と同じく、待ち受けを閉じてからソケットファイルを消す
                drop(prepared_listeners);
                #[cfg(unix)]
                for path in &unix_socket_paths {
                    crate::server::unlink_unix_socket(path);
                }
                return false;
            }
        }
    }

    // ====================
    // ここから先は false を返さない（B-560）
    // ====================
    //
    // 最初のワーカーを起動した後に起動を止めると、起動したワーカーが動いたまま残る（バイナリは終わるが、ライブラリの
    // App::run は Err を返した後もプロセスが続く）。起動を止め得る準備（bind・降格・サンドボックス）は全部この前に
    // 置き、ここから後で起きる失敗は、ワーカーの中のログか、プロセスの終了（FreeBSD の cap_enter 等の待ち）で扱う。
    startup_abort.disarm();

    // B-936: 静的配信が丸ごと読む枠（B-932）を分け合うワーカーの本数。最初のワーカーを起こす前に、全リスナーの合計を足す
    #[cfg(any(feature = "http2", feature = "http3"))]
    {
        #[cfg(feature = "http3")]
        let http3_workers = bound_http3.iter().map(Vec::len).sum();
        #[cfg(not(feature = "http3"))]
        let http3_workers = 0;
        let total = stream_workers(&loaded_config.listeners, num_threads, http3_workers);
        crate::cache::add_stream_workers(total);
    }

    for ((id, spec), prepared) in loaded_config
        .listeners
        .iter()
        .enumerate()
        .zip(prepared_listeners)
    {
        let workers = spec.worker_count(num_threads);
        let listener_acceptor = spec.alpn_profile().map(|p| {
            let config = loaded_config.tls_profiles[p.index()]
                .clone()
                .unwrap_or_else(|| loaded_config.tls_config.clone());
            acceptor.clone().with_profile(p, config)
        });
        crate::listener_workers::spawn_tcp_listener(
            id,
            spec,
            workers,
            prepared,
            listener_acceptor,
            &worker_env,
            &mut handles,
        );
    }
    if !loaded_config.listeners.iter().any(|l| l.tls) {
        info!("No TLS listener: plaintext-only server");
    }
    // 接続を負荷に見合う本数のワーカーへ集約する（F-303。対象のリスナーが無ければ何もしない）
    #[cfg(target_os = "linux")]
    crate::active_workers::spawn_controller();

    // B-696: プロセス全体に掛かるサンドボックス（下の FreeBSD の capability mode・OpenBSD の pledge・macOS の
    // sandbox_init）を掛けるスレッド。起動を終えた印（下の「ここから先は起動を終えている」）は、このスレッドが終わる
    // （掛け終えた・掛けられずに続けると決めた）のを待ってから立てる
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "macos"))]
    let mut process_sandbox_thread: Option<std::thread::JoinHandle<()>> = None;

    // FreeBSD capability mode（オプトイン）: 全リスナー（TLS・平文）のワーカーの bind 完了を待って
    // `cap_enter(2)` する。cap_enter はプロセス全体に即時に効くため、bind が
    // 終わる前に入ると全ワーカーが Bind error で死ぬ（バリアの根拠は前段コメント）。
    #[cfg(target_os = "freebsd")]
    if capsicum_capability_mode_requested {
        let listeners_ready = std::sync::Arc::clone(&listeners_ready);
        let expected = barrier_expected;
        // F-123/B-621: 静的ルートのハンドルは設定の読み込みで、リロード用の起動時のルートの dirfd の登録は
        // 設定ロード直後（この関数の先頭付近の `capsicum::init_static_dirfds`）で **cap_enter よりずっと前**
        // に完了済み（canonicalize/絶対パス open がまだ許可されているタイミングで実行される）。ここで二重に登録し直すと
        // `capsicum::STATIC_DIRS`（`OnceLock`）への 2 回目の `set` が黙って無視され、
        // 1 回目に open した fd がリークするため、ここでは登録し直さない。
        // F-136: capability mode 下でも TLS 証明書ホットリロードを動作させるため、
        // cert/key の親ディレクトリ fd を **cap_enter 前** に登録する。TLS のリロードのスレッドが
        // 無い構成（TLS 無し）では登録は不要（B-511: `[tls]` があればスレッドは必ずある）。
        let allow_failures = loaded_config.global_security.allow_security_failures;
        let tls_auto_reload = tls_reloader_enabled;
        let tls_cert_path = std::path::PathBuf::from(&loaded_config.tls_cert_path);
        let tls_key_path = std::path::PathBuf::from(&loaded_config.tls_key_path);
        // F-178: 設定ファイルとアクセスログの親ディレクトリ fd も cap_enter 前に登録し、
        // capability mode 下の SIGHUP でも設定を読み直し・ログを開き直せるようにする。
        let config_path = (**crate::config::CONFIG_PATH.load()).clone();
        #[cfg(feature = "access-log")]
        let access_log_path = {
            let cfg = &loaded_config.access_log_config;
            if cfg.enabled {
                cfg.file_path.clone().map(std::path::PathBuf::from)
            } else {
                None
            }
        };
        // B-344: `[logging]` のログファイル（app・error）の親ディレクトリ。日付が変わったときの新しいファイルを
        // capability mode の中で開けるよう、cap_enter 前に登録する
        let log_file_paths: Vec<std::path::PathBuf> = [
            loaded_config.logging.resolved_app_path(),
            loaded_config.logging.resolved_error_path(),
        ]
        .into_iter()
        .flatten()
        .map(std::path::PathBuf::from)
        .collect();
        let handle = std::thread::Builder::new()
            .name("veil-cap-enter".to_string())
            .spawn(move || {
                use std::sync::atomic::Ordering;
                // 起動時コールドパスの専用監視スレッド（イベントループ外）のため
                // ポーリング sleep でよい。最大 ~30 秒待つ。
                for _ in 0..3000 {
                    if listeners_ready.load(Ordering::Acquire) >= expected {
                        // cap_enter 後の初回オフロードでワーカースレッドを遅延生成
                        // すると、capability mode 下のスレッド生成がスタックガード設定
                        // 等で失敗し得る。cap_enter 前にプールを暖機しておく（F-123）。
                        crate::runtime::offload::warmup();
                        // F-123/B-621: 静的ルートの dirfd は既に `init_static_dirfds`
                        // （関数冒頭）で登録済み。
                        // F-136: TLS 証明書 dirfd の登録（リロードのスレッドがある構成）。
                        if tls_auto_reload {
                            match crate::security::capsicum::init_tls_cert_dirfds(
                                &tls_cert_path,
                                &tls_key_path,
                            ) {
                                Ok(()) => info!(
                                    "capsicum: TLS certificate hot-reload will remain functional under capability mode (dirfd relative openat/fstatat)"
                                ),
                                Err(e) => error!(
                                    "capsicum: failed to register the TLS certificate directory fds; \
                                     certificate hot reload may not work in capability mode: {}",
                                    e
                                ),
                            }
                        }
                        match crate::security::capsicum::init_config_dirfd(&config_path) {
                            Ok(()) => {}
                            Err(e) => error!(
                                "capsicum: failed to register the config file directory fd; \
                                 SIGHUP config reload will not work in capability mode: {}",
                                e
                            ),
                        }
                        #[cfg(feature = "access-log")]
                        if let Some(p) = &access_log_path {
                            if let Err(e) =
                                crate::security::capsicum::init_access_log_dirfd(p)
                            {
                                error!(
                                    "capsicum: failed to register the access log directory fd; \
                                     reopening the log on SIGHUP will not work in capability mode: {}",
                                    e
                                );
                            }
                        }
                        for p in &log_file_paths {
                            if let Err(e) = crate::security::capsicum::init_log_file_dirfd(p) {
                                error!(
                                    "capsicum: failed to register the directory fd of log file {:?}; \
                                     in capability mode the log keeps going to the current file when the date changes: {}",
                                    p, e
                                );
                            }
                        }
                        match crate::security::capsicum::enter_capability_mode() {
                            Ok(()) => info!(
                                "capsicum: capability mode active ({} listeners bound)",
                                expected
                            ),
                            Err(e) => {
                                error!("capsicum: cap_enter failed: {}", e);
                                // F-181: 要求した防御が効かないまま動かさない。
                                if !allow_failures {
                                    eprintln!("capsicum: cap_enter failed: {}; aborting", e);
                                    std::process::exit(1);
                                }
                            }
                        }
                        return;
                    }
                    // 理由付き allow: 起動時コールドパスの専用スレッド。イベントループを
                    // ブロックしない。
                    #[allow(clippy::disallowed_methods)]
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                error!(
                    "capsicum: timed out waiting for {} listeners; capability mode NOT applied",
                    expected
                );
                // F-181: 要求した防御が効かないまま動かさない。
                if !allow_failures {
                    eprintln!(
                        "capsicum: timed out waiting for {} listeners; aborting",
                        expected
                    );
                    std::process::exit(1);
                }
            })
            .expect("failed to spawn veil-cap-enter thread");
        process_sandbox_thread = Some(handle);
    }

    // OpenBSD pledge（オプトイン）: 全リスナー（TLS・平文）のワーカーの bind 完了を待って pledge する
    // （バリアの根拠は前段コメント。promise 集合は E2E で実証した最小構成
    //   — docs/backlog/features/F-120 の Phase 5 記録を参照）。
    #[cfg(target_os = "openbsd")]
    if loaded_config.global_security.enable_pledge {
        let listeners_ready = std::sync::Arc::clone(&listeners_ready);
        let expected = barrier_expected;
        let allow_failures = loaded_config.global_security.allow_security_failures;
        let handle = std::thread::Builder::new()
            .name("veil-pledge".to_string())
            .spawn(move || {
                use std::sync::atomic::Ordering;
                // 起動時コールドパスの専用監視スレッド（イベントループ外）のため
                // ポーリング sleep でよい。最大 ~30 秒待つ。
                for _ in 0..3000 {
                    if listeners_ready.load(Ordering::Acquire) >= expected {
                        match crate::security::pledge_unveil::pledge_promises(PLEDGE_PROMISES) {
                            Ok(()) => {
                                info!("pledge: promises restricted ({} listeners bound)", expected)
                            }
                            Err(e) => {
                                error!("pledge: failed to apply: {}", e);
                                if !allow_failures {
                                    std::process::exit(1);
                                }
                            }
                        }
                        return;
                    }
                    // 理由付き allow: 起動時コールドパスの専用スレッド。イベントループを
                    // ブロックしない。
                    #[allow(clippy::disallowed_methods)]
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                error!(
                    "pledge: timed out waiting for {} listeners; pledge NOT applied",
                    expected
                );
                // B-163: 要求した防御が効かないまま動かさない（FreeBSD の capability mode と同じく fail-closed）
                if !allow_failures {
                    eprintln!(
                        "pledge: timed out waiting for {} listeners; aborting",
                        expected
                    );
                    std::process::exit(1);
                }
            })
            .expect("failed to spawn veil-pledge thread");
        process_sandbox_thread = Some(handle);
    }

    // macOS sandbox_init（オプトイン）: 全リスナー（TLS・平文）のワーカーの bind 完了を待って適用する
    // （バリアの根拠は前段コメント。プロファイル生成は `crate::security::macos_sandbox`、
    // 設定から導出するパス集合は `crate::config::collect_macos_sandbox_paths`）。
    #[cfg(target_os = "macos")]
    if loaded_config.global_security.enable_sandbox_macos {
        let listeners_ready = std::sync::Arc::clone(&listeners_ready);
        let expected = barrier_expected;
        let allow_failures = loaded_config.global_security.allow_security_failures;
        let config_path_for_sandbox = config_path.clone();
        let handle = std::thread::Builder::new()
            .name("veil-macos-sandbox".to_string())
            .spawn(move || {
                use std::sync::atomic::Ordering;
                // 起動時コールドパスの専用監視スレッド（イベントループ外）のため
                // ポーリング sleep でよい。最大 ~30 秒待つ。
                for _ in 0..3000 {
                    if listeners_ready.load(Ordering::Acquire) >= expected {
                        let result =
                            crate::config::collect_macos_sandbox_paths(&config_path_for_sandbox)
                                .and_then(|paths| {
                                    let profile =
                                        crate::security::macos_sandbox::build_profile(&paths);
                                    crate::security::macos_sandbox::apply(&profile)
                                });
                        match result {
                            Ok(()) => info!(
                                "macos sandbox: sandbox_init applied ({} listeners bound)",
                                expected
                            ),
                            Err(e) => {
                                error!("macos sandbox: failed to apply: {}", e);
                                if !allow_failures {
                                    std::process::exit(1);
                                }
                            }
                        }
                        return;
                    }
                    // 理由付き allow: 起動時コールドパスの専用スレッド。イベントループを
                    // ブロックしない。
                    #[allow(clippy::disallowed_methods)]
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                error!(
                    "macos sandbox: timed out waiting for {} listeners; sandbox_init NOT applied",
                    expected
                );
                // B-163: 要求した防御が効かないまま動かさない（fail-closed）
                if !allow_failures {
                    eprintln!(
                        "macos sandbox: timed out waiting for {} listeners; aborting",
                        expected
                    );
                    std::process::exit(1);
                }
            })
            .expect("failed to spawn veil-macos-sandbox thread");
        process_sandbox_thread = Some(handle);
    }

    // HTTP/3 (QUIC/UDP) サーバー（`http3` のリスナーごと。F-260）
    // TCP側と同様に複数スレッドで並列起動し、CPUコアにピンニング
    //
    // 注意: quicheはファイルパスからの証明書読み込みのみサポートしているため、
    // 証明書は事前に読んだ PEM を memfd 経由で渡す（Landlock の許可パスに証明書を足さなくてよい）。
    // 証明書の PEM を写し終えた HTTP/3 のワーカーの数（全員が写してから元の PEM を消す）
    #[cfg(feature = "http3")]
    let http3_pem_copied = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    #[cfg(feature = "http3")]
    let http3_workers: usize = {
        let mut total = 0usize;
        let h3_listeners: Vec<(&crate::config::ListenerSpec, std::net::SocketAddr)> = loaded_config
            .listeners
            .iter()
            .filter_map(|l| l.http3.map(|a| (l, a)))
            .collect();
        if !h3_listeners.is_empty() {
            if loaded_config.global_security.enable_landlock {
                info!("[HTTP/3] Landlock enabled - using memfd for certificate loading");
                info!("[HTTP/3] No need to add certificate paths to landlock_read_paths");
            }
            info!(
                "[HTTP/3] TLS Cert: {} (pre-loaded, {} bytes), TLS Key: {} (pre-loaded, {} bytes)",
                loaded_config.tls_cert_path,
                loaded_config.tls_cert_pem.len(),
                loaded_config.tls_key_path,
                loaded_config.tls_key_pem.len()
            );
            // [http3] セクションの quiche 輸送パラメータ・GSO/GRO・バッチ幅などをワーカーへ渡す（全リスナー共通）。
            // 証明書は memfd 経由で渡すため cert_path/key_path は空のまま、PEM バイトを差し込む。
            let http3_server_base = loaded_config
                .http3_config
                .to_http3_config(&loaded_config.tls_cert_path, &loaded_config.tls_key_path);
            // ソケットは降格の前に bind 済み（`bound_http3` は HTTP/3 を持つリスナーの順。B-507）
            for ((spec, addr), sockets) in h3_listeners.into_iter().zip(bound_http3) {
                total += crate::listener_workers::spawn_http3_listener(
                    spec,
                    addr,
                    sockets,
                    &http3_server_base,
                    &loaded_config.tls_cert_pem,
                    &loaded_config.tls_key_pem,
                    &http3_pem_copied,
                    &worker_env,
                    &mut handles,
                );
            }
        }
        total
    };
    #[cfg(not(feature = "http3"))]
    if loaded_config.listeners.iter().any(|l| l.http3.is_some()) {
        warn!("HTTP/3 is configured but this build does not include the http3 feature; ignoring");
    }

    // L4 (TCP/UDP) ストリームプロキシリスナーを起動（F-18）
    #[cfg(feature = "l4-proxy")]
    {
        if !loaded_config.l4_listeners.is_empty() {
            info!("============================================");
            info!("L4 Stream Proxy");
            info!("Listeners: {}", loaded_config.l4_listeners.len());
            info!("============================================");
            // ソケットは降格の前に bind 済み（B-507）。L4 のスレッドも下で HTTP のワーカーと一緒に join する
            // （B-518。停止では開いている L4 の接続を、HTTP と同じ停止の猶予の期限まで待つ）
            crate::l4::server::spawn_l4_listeners(
                &loaded_config.l4_listeners,
                bound_l4,
                loaded_config.performance.cpu_affinity,
                &mut handles,
            );
        }
    }

    // HTTP/3 の全ワーカーが証明書データを写し終えるのを数えてから、LoadedConfig の証明書データを
    // セキュアにゼロ化する（F-260: 複数の HTTP/3 リスナーの全員が写すまで消さない）
    #[cfg(feature = "http3")]
    if http3_workers > 0 {
        // 起動直後に一度だけの待ち（ワーカーの PEM の複製と Arc の解放待ち）。最大 ~5 秒。
        for _ in 0..500 {
            if http3_pem_copied.load(Ordering::Acquire) >= http3_workers {
                break;
            }
            // 理由付き allow: メインスレッドで一度だけ実行する起動後の待機（ワーカーの Arc ドロップ待ち）。イベントループ外。
            #[allow(clippy::disallowed_methods)]
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // LoadedConfig の証明書データをセキュアにゼロ化
        secure_clear_arc_vec(
            &mut loaded_config.tls_cert_pem,
            "TLS certificate (LoadedConfig)",
        );
        secure_clear_arc_vec(
            &mut loaded_config.tls_key_pem,
            "TLS private key (LoadedConfig)",
        );
    }

    // ここから先は起動を終えている（停止の後に true を返す）
    //
    // B-696: 起動を終えた印を立てる。これより前に届いたリロードの要求（SIGHUP。管理 API はワーカーが受けるので待ち受けを
    // 開いた後）は、リロードのスレッドが旗に残していて、ここから後に 1 回処理する。降格・サンドボックスの lockdown・
    // Landlock・seccomp（メインスレッドに掛けた。リロードのスレッドはその前に作ったので Landlock・seccomp の外で、後の
    // リロードと同じ）は上で済んでいる。プロセス全体に掛かるサンドボックス（FreeBSD の capability mode・OpenBSD の
    // pledge・macOS の sandbox_init）は、掛けるスレッドの終わりを待つ（ワーカーの bind を待って掛けるので、最長で
    // その待ちの上限〈約 30 秒〉）。こうすると、最初のリロードも、後のリロードと同じ身元・同じサンドボックスの中で読む。
    // バイナリもライブラリ（`App::run`）もこの関数を通るので、どちらも同じ点
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "macos"))]
    let allow_security_failures = loaded_config.global_security.allow_security_failures;
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "macos"))]
    if let Some(handle) = process_sandbox_thread {
        // 掛けるスレッドが panic したら、掛かったか分からない: 要求した防御が効かないまま動かさない（3 つのスレッドの
        // 失敗と同じく fail-closed。`allow_security_failures` のときだけ続ける）
        if handle.join().is_err() {
            error!("The thread applying the process sandbox panicked");
            if !allow_security_failures {
                eprintln!("The thread applying the process sandbox panicked; aborting");
                std::process::exit(1);
            }
            warn!("allow_security_failures is set: continuing without a confirmed process sandbox");
        }
    }
    crate::server::mark_startup_complete();

    for (index, handle) in handles.into_iter().enumerate() {
        match handle.join() {
            Ok(()) => {
                debug!("Worker thread {} exited normally", index);
            }
            Err(e) => {
                error!("Worker thread {} panicked: {:?}", index, e);
            }
        }
    }

    // F-164: veil 自身が bind した UDS ソケットファイルを unlink する
    // （全ワーカー join 後 = accept ループが抜けて fd が close された後）。
    #[cfg(unix)]
    for path in &unix_socket_paths {
        crate::server::unlink_unix_socket(path);
    }

    // B-628 の見直し 2: 投げたまま待たない後片付け（退避したファイルの削除と、静的配信のキャッシュの索引から外した最後の
    // 参照の解放〈F-361〉。FS のプール）が終わるのを待つ（最長 2 秒）。待たずに抜けるとプロセスが終わり、列に残った削除が
    // 走らずにファイルが残る（全ワーカーが抜けた後なので、もう足されない）。B-628 の見直し 3: 2 ミリ秒ずつ `cap_safe_sleep` で眠って数を見る
    // （FreeBSD の capability mode では `std::thread::sleep` が ECAPMODE で panic する。F-123。待つループは `runtime` に
    // 置かない: `runtime` は `server` に依存しない）
    let cleanup_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while crate::runtime::offload::detached_jobs() != 0 {
        if std::time::Instant::now() >= cleanup_deadline {
            warn!(
                "Shutdown did not wait for all pending background cleanups (spill file removals, cache releases); some spill files may remain"
            );
            break;
        }
        crate::server::cap_safe_sleep(std::time::Duration::from_millis(2));
    }

    // B-341: アクセスログの溜まった行を書き切ってから終わる（全ワーカーが抜けた後なので、もう行は足されない）
    #[cfg(feature = "access-log")]
    crate::access_log::shutdown_access_log_writer();

    // F-10: OpenTelemetry エクスポータをクリーンに停止（最終 flush 込み）
    #[cfg(feature = "opentelemetry")]
    crate::otel::shutdown_global();

    info!("Server shutdown complete");
    true
}

/// 起動の途中で `run_server` が false を返すときの後始末（B-560）。
///
/// ログを始めた直後に作り、最初のワーカーを起動する直前に [`StartupAbort::disarm`] で外す。外す前に落ちる
/// （起動の途中で false を返す）と、停止の要求（`veil::shutdown()`・SIGTERM）と同じく停止の印を立て、それまでに起こした
/// 背景のスレッド（リロード・証明書の監視・ヘルスチェック・キャッシュの掃除・Proxy-Wasm の tick と gRPC・VDS・ACME の
/// 発行）を抜けさせる。停止の最後と同じく、アクセスログのライターと OpenTelemetry のエクスポータ（最後の送り出しは
/// しない）も止め、まだ応答を始めていない ACME の HTTP-01 のリスナーを閉じる。バイナリはこの後すぐ終わるが、ライブラリ（`App::run` 等）は
/// `Err` の後もホストのプロセスが続くので、起動に失敗したサーバが何も動かしていない状態にする。
///
/// 待ち受けのソケット（INET は降格の前に bind 済み・UDS はワーカーの前に bind する）は `run_server` の局所変数で、
/// このガードより後に作るので、ガードより先に落ちて閉じる。
///
/// VDS の最初のスナップショットの待ちの間に停止を求められて起動をやめるとき（B-597）も、外さずに戻る（true を返す）ので、
/// 同じ後始末が走る（停止の印は既に立っている）。
///
/// ACME の準備（`acme::bootstrap`）が root で作ったディレクトリ・ファイルは、降格先が分かっていれば降格先へ渡す（B-663）。
struct StartupAbort {
    armed: bool,
    /// 降格先（解決した後だけ `Some`。中の `None` は降格しない）
    #[cfg(all(unix, feature = "acme"))]
    acme_owner: std::cell::Cell<Option<Option<crate::acme::DropTarget>>>,
}

impl StartupAbort {
    fn arm() -> Self {
        Self {
            armed: true,
            #[cfg(all(unix, feature = "acme"))]
            acme_owner: std::cell::Cell::new(None),
        }
    }

    /// 起動をやめるときに ACME の準備で作った物を渡す先（降格先を解決したら呼ぶ）
    #[cfg(all(unix, feature = "acme"))]
    fn set_acme_owner(&self, owner: Option<crate::acme::DropTarget>) {
        self.acme_owner.set(Some(owner));
    }

    /// ここから先は false を返さない（起動の後始末は停止の経路が行う）
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for StartupAbort {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // `veil::shutdown()` と同じ停止の要求（背景のスレッドはこの印を見て抜ける）
        SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
        // B-663: ACME の準備が root で作った物を降格先へ渡す（降格の直前に渡した後なら控えが無く、何もしない）
        #[cfg(all(unix, feature = "acme"))]
        crate::acme::hand_over_on_abandoned_start(self.acme_owner.take());
        #[cfg(feature = "acme")]
        crate::acme::close_unserved_challenges();
        #[cfg(feature = "access-log")]
        crate::access_log::shutdown_access_log_writer();
        // OpenTelemetry は最後の送り出しをせずに止める（要求を受けていないので送る値が無い）
        #[cfg(feature = "opentelemetry")]
        crate::otel::abandon_global();
    }
}

/// 静的配信を塊で送るワーカーの、全リスナーの合計（TCP のワーカーは HTTP/2 があるビルドだけ。`http3_workers` は HTTP/3 の
/// ソケットの数 = そのワーカーの数。B-936）
#[cfg(any(feature = "http2", feature = "http3"))]
fn stream_workers(
    listeners: &[crate::config::ListenerSpec],
    num_threads: usize,
    http3_workers: usize,
) -> usize {
    let tcp: usize = if cfg!(feature = "http2") {
        listeners.iter().map(|l| l.worker_count(num_threads)).sum()
    } else {
        0
    };
    tcp + http3_workers
}

#[cfg(all(test, any(feature = "http2", feature = "http3")))]
mod tests {
    use super::*;

    /// 静的配信の枠を分ける本数は、リスナーごとの本数（指定が無い・0 なら既定）と HTTP/3 のワーカーの合計
    #[test]
    fn b948_stream_workers_are_the_total_of_all_listeners() {
        let spec = |threads| crate::config::ListenerSpec {
            name: "l".into(),
            listen: "127.0.0.1:0".into(),
            addr: crate::listen_addr::ListenAddr::Tcp(([127, 0, 0, 1], 0).into()),
            tls: false,
            http2: true,
            http3: None,
            cleartext: Default::default(),
            unix_socket_permissions: String::new(),
            threads,
        };
        let listeners = [spec(None), spec(Some(3)), spec(Some(0))];
        let tcp = if cfg!(feature = "http2") {
            4 + 3 + 4
        } else {
            0
        };
        assert_eq!(stream_workers(&listeners, 4, 0), tcp);
        assert_eq!(stream_workers(&listeners, 4, 5), tcp + 5);
        assert_eq!(stream_workers(&[], 4, 2), 2);
    }
}

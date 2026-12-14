//! サンドボックス（UDS・OpenBSD の unveil・macOS の sandbox）の対象パスの収集
//!
//! F-233 で `src/config.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// UDS ソケットパス収集（F-164 リスナー・F-170 バックエンド、OpenBSD/macOS 共通）
// ====================

/// 生の `Config`（unveil/Seatbelt 専用の再パース結果）から UDS ソケットパスを収集する。
///
/// - `[server].listen` / `[server].listen_cleartext`・`[[listener]]` の `listen` の `unix:<path>`
///   （F-164。リスナー側はこれまで収集漏れだった。`[[listener]]` は F-260）。
/// - `[[route]]` の Proxy URL（`http(s)://unix:<path>[:<prefix>]`）・
///   `[upstreams.*.servers]` の URL（F-170、単一 URL プロキシと Upstream グループの両方）。
/// - `[[l4]].upstreams` の `addr`（`unix:<path>`、F-170、上流のみ。`[[l4]].listen` は
///   対象外）。
///
/// ソケットファイル自体は `bind`/`connect` 時点では存在するとは限らない
/// （リスナー側は自分で作成、バックエンド側は先方プロセスが作成）ため、
/// `push_unveil_parent_dir`/`push_sandbox_parent_dir` と同じ「ファイル単体を渡す」
/// 方針をそのまま踏襲する（`unveil_path`/Seatbelt 側が不存在パスを無害にスキップする、
/// または `connect(2)` 時点でのみ意味を持つため親ディレクトリ限定は不要）。
#[cfg(any(target_os = "openbsd", target_os = "macos"))]
pub(super) fn collect_uds_socket_paths(config: &Config) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    // F-260: `[[listener]]` の `listen` も全部集める
    for listen in [
        config.server.listen.as_ref(),
        config.server.listen_cleartext.as_ref(),
    ]
    .into_iter()
    .flatten()
    .chain(config.listener.iter().flatten().map(|l| &l.listen))
    {
        if let Some(path) = listen.strip_prefix("unix:") {
            if !path.is_empty() {
                paths.push(PathBuf::from(path));
            }
        }
    }

    if let Some(routes) = &config.route {
        for route in routes {
            if let BackendConfig::Proxy { url, .. } = &route.action {
                if let Some(target) = ProxyTarget::parse(url) {
                    if let Some(p) = &target.unix_path {
                        paths.push(PathBuf::from(p.as_ref()));
                    }
                }
            }
        }
    }

    if let Some(upstreams) = &config.upstreams {
        for group in upstreams.values() {
            for server in &group.servers {
                if let Some(target) = ProxyTarget::parse(&server.url) {
                    if let Some(p) = &target.unix_path {
                        paths.push(PathBuf::from(p.as_ref()));
                    }
                }
            }
        }
    }

    #[cfg(feature = "l4-proxy")]
    if let Some(l4_listeners) = &config.l4 {
        for l4 in l4_listeners {
            for u in &l4.upstreams {
                if let Some(path) = u.addr.strip_prefix("unix:") {
                    paths.push(PathBuf::from(path));
                }
            }
        }
    }

    paths
}

/// `LoadedConfig` から UDS バックエンドのソケットパスを収集する（F-170: Linux Landlock 用）。
///
/// `collect_uds_socket_paths`（OpenBSD/macOS、生の TOML 再パース）と異なり、こちらは
/// 起動時に既に構築済みの `Route::resolved_backend` / `upstream_groups` をそのまま
/// 辿る（ロード時に一度だけ実行するコールドパスであり、`entry.rs` の Landlock 適用箇所
/// から呼ぶ）。Landlock の FS アクセス権限は UDS への `connect(2)` を仲介しないと
/// 考えられるが、将来の ABI 変更に備えた保守的措置として書き込み許可へ追加する。
pub(crate) fn collect_uds_backend_paths_from_loaded(
    routes: &[Route],
    upstream_groups: &HashMap<String, Arc<UpstreamGroup>>,
    l4_listeners: &[L4ListenerConfig],
) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    let mut push_group = |group: &UpstreamGroup| {
        for server in &group.servers {
            if let Some(p) = &server.target.unix_path {
                paths.push(PathBuf::from(p.as_ref()));
            }
        }
    };

    for route in routes {
        if let Some(Backend::Proxy(group, ..)) = &route.resolved_backend {
            push_group(group);
        }
    }
    for group in upstream_groups.values() {
        push_group(group);
    }

    for l4 in l4_listeners {
        for u in &l4.upstreams {
            if let Some(path) = u.addr.strip_prefix("unix:") {
                paths.push(PathBuf::from(path));
            }
        }
    }

    paths
}

// ====================
// OpenBSD: unveil 対象パス収集（F-120 Phase 5）
// ====================

/// OpenBSD unveil(2) に渡すパス集合。
#[cfg(target_os = "openbsd")]
pub struct UnveilPaths {
    /// 読み取り専用で unveil するパス（"r"）: 設定ファイル・TLS証明書/鍵・静的ファイル
    /// ルート・WASM モジュール。
    pub read_only: Vec<PathBuf>,
    /// 読み書き・作成を伴う unveil するパス（"rwc"）: アクセスログ/アプリログの
    /// ディレクトリ・ディスクキャッシュディレクトリ。
    pub read_write_create: Vec<PathBuf>,
}

/// 設定ファイルを軽量に再パースし、unveil(2) に必要なパス集合を導出する（OpenBSD 専用）。
///
/// `load_config` が返す `LoadedConfig` は WASM エンジン構築・TLS 証明書読み込み等で
/// 個々のパス文字列を消費済みで再取得できないフィールドがあるため、unveil 専用に
/// 設定ファイルをもう一度パースする（起動時コールドパスで 1 回のみ・ホットパス無関係）。
#[cfg(target_os = "openbsd")]
// 起動時コールドパス（unveil 前に 1 回だけ設定を読み直す）。データプレーン非経由。
#[allow(clippy::disallowed_methods)]
pub fn collect_unveil_paths(config_path: &Path) -> io::Result<UnveilPaths> {
    let config_str = read_config_text(config_path)?;
    let config: Config = crate::config_override::apply_to_toml_str(&config_str)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let mut read_only = vec![config_path.to_path_buf()];
    let mut read_write_create = Vec::new();

    if config.tls.is_configured() {
        read_only.push(PathBuf::from(&config.tls.cert_path));
        read_only.push(PathBuf::from(&config.tls.key_path));
    }

    // プロキシ経路の名前解決（getaddrinfo）と upstream TLS 検証に必要なシステムファイル。
    // 静的配信のみの構成では未使用だが、存在すれば読み取り許可しておく（unveil_path は
    // 不存在パスをスキップするため、無害）。Landlock のデフォルト読み取りパスと同方針。
    for sys_path in [
        "/etc/resolv.conf",
        "/etc/hosts",
        "/etc/ssl/cert.pem", // OpenBSD のシステム信頼ストア
        "/etc/ssl",
    ] {
        read_only.push(PathBuf::from(sys_path));
    }

    if let Some(routes) = &config.route {
        for route in routes {
            if let BackendConfig::File { path, .. } = &route.action {
                read_only.push(PathBuf::from(path));
            }
            if let Some(cache_cfg) = &route.cache {
                if let Some(disk_path) = &cache_cfg.disk_path {
                    read_write_create.push(disk_path.clone());
                }
            }
        }
    }

    #[cfg(feature = "wasm")]
    if let Some(wasm_cfg) = &config.wasm {
        for module in &wasm_cfg.modules {
            read_only.push(PathBuf::from(&module.path));
        }
    }

    #[cfg(feature = "access-log")]
    if let Some(file_path) = &config.access_log.file_path {
        push_unveil_parent_dir(&mut read_write_create, file_path);
    }

    if let Some(file_path) = &config.logging.app_file_path {
        push_unveil_parent_dir(&mut read_write_create, file_path);
    }
    if let Some(file_path) = &config.logging.error_file_path {
        push_unveil_parent_dir(&mut read_write_create, file_path);
    }

    // F-164/F-170: UDS リスナー・UDS バックエンドのソケットパス（`unix` promise で
    // socket/connect/bind が必要）。socket/connect/bind はいずれもパス自体を対象と
    // するため（親ディレクトリではなく）、`read_write_create` にそのまま追加する。
    read_write_create.extend(collect_uds_socket_paths(&config));

    Ok(UnveilPaths {
        read_only,
        read_write_create,
    })
}

// ====================
// macOS: sandbox_init 対象パス収集（F-125）
// ====================

/// 設定ファイルを軽量に再パースし、`sandbox_init(3)`（Seatbelt）の SBPL プロファイル生成に
/// 必要なパス集合を導出する（macOS 専用）。`collect_unveil_paths`（OpenBSD）と同じ理由
/// （`LoadedConfig` はパス文字列を消費済みで再取得できないフィールドがある）で、起動時
/// コールドパスにおいて設定ファイルをもう一度パースする。
#[cfg(target_os = "macos")]
// 起動時コールドパス（sandbox_init 前に 1 回だけ設定を読み直す）。データプレーン非経由。
#[allow(clippy::disallowed_methods)]
pub fn collect_macos_sandbox_paths(
    config_path: &Path,
) -> io::Result<crate::security::macos_sandbox::SandboxPaths> {
    use crate::security::macos_sandbox::SandboxPaths;

    let config_str = read_config_text(config_path)?;
    let config: Config = crate::config_override::apply_to_toml_str(&config_str)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let mut static_roots = Vec::new();
    // 平文専用サーバ（`[tls]` 無し）では証明書パスが空なので含めない。
    let mut read_only: Vec<PathBuf> = [&config.tls.cert_path, &config.tls.key_path]
        .into_iter()
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    let mut read_write = Vec::new();

    if let Some(routes) = &config.route {
        for route in routes {
            if let BackendConfig::File { path, .. } = &route.action {
                static_roots.push(PathBuf::from(path));
            }
            if let Some(cache_cfg) = &route.cache {
                if let Some(disk_path) = &cache_cfg.disk_path {
                    read_write.push(disk_path.clone());
                }
            }
        }
    }

    #[cfg(feature = "wasm")]
    if let Some(wasm_cfg) = &config.wasm {
        for module in &wasm_cfg.modules {
            read_only.push(PathBuf::from(&module.path));
        }
    }

    #[cfg(feature = "access-log")]
    if let Some(file_path) = &config.access_log.file_path {
        push_sandbox_parent_dir(&mut read_write, file_path);
    }

    if let Some(file_path) = &config.logging.app_file_path {
        push_sandbox_parent_dir(&mut read_write, file_path);
    }
    if let Some(file_path) = &config.logging.error_file_path {
        push_sandbox_parent_dir(&mut read_write, file_path);
    }

    // F-164/F-170: UDS リスナー・UDS バックエンドのソケットパス。既存プロファイルは
    // `(allow system-socket)` 済みだが、パス指定の `connect`/`bind` にはファイルシステム
    // パーミッションも必要なため読み書き許可へ追加する。
    read_write.extend(collect_uds_socket_paths(&config));

    // F-282 SB-12: 読み取りを無条件に許さなくなったので、リロードで読み直す設定ファイル自体と、
    // 設定の中のファイルのパスを表すキー（CA・クライアント証明書・JWKS・トークン等。ネストした
    // `[[listener]]`・SNI のものも）を全部集める。
    read_only.push(config_path.to_path_buf());
    let raw: toml::Value = crate::config_override::apply_to_toml_str(&config_str)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    collect_sandbox_file_keys(&raw, &mut read_only, &mut read_write);

    let cwd = std::env::current_dir()?;
    let abs = |v: Vec<PathBuf>| v.into_iter().map(|p| cwd.join(p)).collect();
    Ok(SandboxPaths {
        static_roots: abs(static_roots),
        read_only: abs(read_only),
        read_write: abs(read_write),
    })
}

/// 読み取りを許すファイルのパスを値に持つキー（文字列 1 個か配列）。
#[cfg(any(target_os = "macos", test))]
const SANDBOX_READ_KEYS: &[&str] = &[
    "cert_path",
    "key_path",
    "client_ca",
    "ca",
    "ca_cert",
    "client_cert",
    "client_key",
    "directory_ca_cert",
    "jwks_path",
    "tls_ca",
    "tls_client_cert",
    "tls_client_key",
    "token_file",
];

/// 書き込みも許すディレクトリを値に持つキー。
#[cfg(any(target_os = "macos", test))]
const SANDBOX_WRITE_KEYS: &[&str] = &["storage_dir", "upload_tmp_dir"];

/// 生の設定（上書きの合成後）を辿り、ファイルのパスを表すキーの値を集める（macOS の Seatbelt 用）。
/// `"system"`・`"builtin"`（信頼ストアの指定）と空文字は除く。`[acme]` があると証明書・鍵を
/// 書き換えるので、`[tls]` の `cert_path`・`key_path` の親ディレクトリは書き込みも許す。
#[cfg(any(target_os = "macos", test))]
fn collect_sandbox_file_keys(
    raw: &toml::Value,
    read_only: &mut Vec<PathBuf>,
    read_write: &mut Vec<PathBuf>,
) {
    fn walk(v: &toml::Value, ro: &mut Vec<PathBuf>, rw: &mut Vec<PathBuf>) {
        match v {
            toml::Value::Table(t) => {
                for (k, v) in t {
                    let target = if SANDBOX_READ_KEYS.contains(&k.as_str()) {
                        Some(&mut *ro)
                    } else if SANDBOX_WRITE_KEYS.contains(&k.as_str()) {
                        Some(&mut *rw)
                    } else {
                        None
                    };
                    match target {
                        Some(out) => push_path_values(v, out),
                        None => walk(v, ro, rw),
                    }
                }
            }
            toml::Value::Array(a) => {
                for v in a {
                    walk(v, ro, rw);
                }
            }
            _ => {}
        }
    }
    fn push_path_values(v: &toml::Value, out: &mut Vec<PathBuf>) {
        match v {
            toml::Value::String(s) => {
                if !s.is_empty() && s != "system" && s != "builtin" && !s.contains('\n') {
                    out.push(PathBuf::from(s));
                }
            }
            toml::Value::Array(a) => {
                for v in a {
                    push_path_values(v, out);
                }
            }
            _ => {}
        }
    }
    walk(raw, read_only, read_write);

    if raw.get("acme").is_some() {
        if let Some(tls) = raw.get("tls") {
            for key in ["cert_path", "key_path"] {
                if let Some(toml::Value::String(s)) = tls.get(key) {
                    if let Some(parent) = Path::new(s).parent() {
                        if !parent.as_os_str().is_empty() {
                            read_write.push(parent.to_path_buf());
                        }
                    }
                }
            }
        }
    }
}

/// ログ/アクセスログファイルパスの親ディレクトリ（ローテーション・新規作成に必要）を
/// 書き込み許可対象へ追加する。親ディレクトリが取得できない場合はファイルパス自体を
/// 追加する（`push_unveil_parent_dir` と同じロジック。OpenBSD/macOS で cfg が異なるため
/// 個別に定義する）。
#[cfg(target_os = "macos")]
pub(super) fn push_sandbox_parent_dir(paths: &mut Vec<PathBuf>, file_path: &str) {
    let p = Path::new(file_path);
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => paths.push(parent.to_path_buf()),
        _ => paths.push(p.to_path_buf()),
    }
}

/// ログ/アクセスログファイルパスの親ディレクトリ（ローテーション・新規作成に必要）を
/// rwc 対象へ追加する。親ディレクトリが取得できない場合はファイルパス自体を追加する。
#[cfg(target_os = "openbsd")]
pub(super) fn push_unveil_parent_dir(paths: &mut Vec<PathBuf>, file_path: &str) {
    let p = Path::new(file_path);
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => paths.push(parent.to_path_buf()),
        _ => paths.push(p.to_path_buf()),
    }
}

// ====================
// Linux: Landlock の許可の下にある秘密鍵の警告（F-344）
// ====================
//
// 証明書と鍵は、起動ではサンドボックスの前に main が読み、リロード・ACME の発行では Landlock の外のスレッドが読む
// （B-508・B-514）。ワーカーが鍵を開くことは無いので、`landlock_read_paths`・`landlock_write_paths`（読み取りも許す）に
// 鍵のあるディレクトリを入れると、ワーカーに鍵を読ませる許可だけが残る。Landlock は許可したディレクトリの子だけを
// 除けないので、設定のロード（起動・`veil -t`）で鍵のディレクトリごとに 1 回だけ警告する（誤りにはしない）。
// リロードでは出さない（ruleset は起動時に決まり、リロードで変わらない）。要求の経路には何も載せない。

/// 設定が指す秘密鍵（または秘密鍵を置くディレクトリ）
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct PrivateKeyRef {
    /// 設定のキー（`tls.key_path`・`upstreams.api.tls_client_key`・`route[0].action.tls_client_key` など）
    label: String,
    /// 設定に書かれたパス（相対なら起動時のカレントディレクトリから）
    path: PathBuf,
    /// ディレクトリそのもの（`[acme] storage_dir` のアカウント鍵の置き場所）
    is_dir: bool,
}

/// 生の設定（上書きの合成後）から秘密鍵のパスを集める。
///
/// `[tls] key_path`・任意の深さの `tls_client_key`（`[upstreams.*]`・ルートの Proxy）・`[vds] client_key`・
/// `[acme] enabled = true` のときの `storage_dir`（アカウント鍵。ACME が書く証明書の鍵は `[tls] key_path`）。
/// 空文字は除く。メッシュのデータプレーンの鍵は環境変数と制御プレーンから来るので対象外。
#[cfg(target_os = "linux")]
fn collect_private_key_refs(raw: &toml::Value) -> Vec<PrivateKeyRef> {
    fn push(out: &mut Vec<PrivateKeyRef>, label: String, v: Option<&toml::Value>, is_dir: bool) {
        if let Some(s) = v.and_then(|v| v.as_str()) {
            if !s.is_empty() {
                out.push(PrivateKeyRef {
                    label,
                    path: PathBuf::from(s),
                    is_dir,
                });
            }
        }
    }
    fn walk(v: &toml::Value, at: &str, out: &mut Vec<PrivateKeyRef>) {
        match v {
            toml::Value::Table(t) => {
                for (k, v) in t {
                    let label = if at.is_empty() {
                        k.clone()
                    } else {
                        format!("{at}.{k}")
                    };
                    if k == "tls_client_key" {
                        push(out, label, Some(v), false);
                    } else {
                        walk(v, &label, out);
                    }
                }
            }
            toml::Value::Array(a) => {
                for (i, v) in a.iter().enumerate() {
                    walk(v, &format!("{at}[{i}]"), out);
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    push(
        &mut out,
        "tls.key_path".into(),
        raw.get("tls").and_then(|t| t.get("key_path")),
        false,
    );
    walk(raw, "", &mut out);
    push(
        &mut out,
        "vds.client_key".into(),
        raw.get("vds").and_then(|t| t.get("client_key")),
        false,
    );
    #[cfg(feature = "acme")]
    if let Some(acme) = raw.get("acme") {
        if acme.get("enabled").and_then(|v| v.as_bool()) == Some(true) {
            let default_dir = toml::Value::String(crate::acme::AcmeConfig::default().storage_dir);
            push(
                &mut out,
                "acme.storage_dir".into(),
                Some(acme.get("storage_dir").unwrap_or(&default_dir)),
                true,
            );
        }
    }
    out
}

/// Landlock が規則を付けるのと同じ実体のパス（相対パスは `cwd` から。シンボリックリンクと `..` を解決する）。
///
/// Landlock の規則は、許可のパスを開いた先（シンボリックリンクを辿った先）の inode に付き、ワーカーが開くファイルも
/// 辿った先の実体で判定されるので、両方を実体のパスで比べる。まだ無いパス（作られる前の ACME の置き場所など）は、
/// 在る一番深い祖先を実体にして、残りを足す。
#[cfg(target_os = "linux")]
fn landlock_real_path(p: &Path, cwd: &Path) -> PathBuf {
    use std::path::Component;
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    let comps: Vec<Component> = abs.components().collect();
    for n in (1..=comps.len()).rev() {
        let prefix: PathBuf = comps[..n].iter().collect();
        // 理由付き allow: 設定のロード（起動・`veil -t`）のときだけ呼ぶコールドパス
        #[allow(clippy::disallowed_methods)]
        let Ok(mut out) = std::fs::canonicalize(&prefix) else {
            continue;
        };
        for c in &comps[n..] {
            match c {
                Component::ParentDir => {
                    out.pop();
                }
                Component::Normal(s) => out.push(s),
                _ => {}
            }
        }
        return out;
    }
    abs
}

/// Landlock を掛ける設定で、ワーカーが読める場所に秘密鍵があれば、鍵のディレクトリごとに 1 つ警告の文を返す。
///
/// `raw` は上書きの合成後の生の設定、`security` は解析済みの `[security]`（省略時の既定の許可を含む）、`cwd` は
/// 相対パスの基準。Landlock を掛けない設定では空。ログの行・`veil -t` の `warning:` は呼び出し側が出す。
#[cfg(target_os = "linux")]
pub(super) fn landlock_private_key_warnings(
    raw: &toml::Value,
    security: &GlobalSecurityConfig,
    cwd: &Path,
) -> Vec<String> {
    if !security.enable_landlock {
        return Vec::new();
    }
    let keys = collect_private_key_refs(raw);
    if keys.is_empty() {
        return Vec::new();
    }
    let section = raw.get("security");
    let is_default = |name: &str| section.and_then(|s| s.get(name)).is_none();
    // (設定のキー, 書かれた値, 実体のパス, 覆う名前解決のファイル)。読み書きの許可も読み取りを許す
    let mut entries = Vec::new();
    for (name, list) in [
        ("landlock_read_paths", &security.landlock_read_paths),
        ("landlock_write_paths", &security.landlock_write_paths),
    ] {
        for e in list.iter().filter(|e| !e.is_empty()) {
            let real = landlock_real_path(Path::new(e), cwd);
            let lexical = cwd.join(e);
            // 名前解決（offload のプール・ヘルスチェック・制御プレーンの名前解決のスレッド。どれも Landlock の中）が読む
            // ファイルをこの項目が覆うか。
            // 書かれたとおりの祖先（利用者から見た形）か、実体の祖先なら覆うと見る
            let resolver: Vec<&'static str> = NAME_RESOLUTION_FILES
                .iter()
                .copied()
                .filter(|f| {
                    Path::new(f).starts_with(&lexical)
                        || landlock_real_path(Path::new(f), cwd).starts_with(&real)
                })
                .collect();
            entries.push((name, e.as_str(), real, resolver));
        }
    }

    // 鍵のディレクトリ（書かれたとおりのパスで。利用者が見て分かる形）ごとに、鍵のキーと、それを覆う許可と、
    // その許可が覆う名前解決のファイルをまとめる
    let mut by_dir: Vec<KeyDirWarning> = Vec::new();
    for key in &keys {
        let abs = if key.path.is_absolute() {
            key.path.clone()
        } else {
            cwd.join(&key.path)
        };
        let dir = if key.is_dir {
            abs.clone()
        } else {
            abs.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| abs.clone())
        };
        let real = landlock_real_path(&abs, cwd);
        let covering: Vec<_> = entries
            .iter()
            .filter(|(_, _, r, _)| real.starts_with(r))
            .collect();
        if covering.is_empty() {
            continue;
        }
        let slot = match by_dir.iter().position(|w| w.dir == dir) {
            Some(i) => i,
            None => {
                by_dir.push(KeyDirWarning {
                    dir,
                    labels: Vec::new(),
                    covers: Vec::new(),
                    resolver: Vec::new(),
                });
                by_dir.len() - 1
            }
        };
        let w = &mut by_dir[slot];
        if !w.labels.contains(&key.label) {
            w.labels.push(key.label.clone());
        }
        for &(name, e, _, ref files) in covering {
            let c = if is_default(name) {
                format!("\"{e}\" in {name} (the default list)")
            } else {
                format!("\"{e}\" in {name}")
            };
            if !w.covers.contains(&c) {
                w.covers.push(c);
            }
            for &f in files {
                if !w.resolver.contains(&f) {
                    w.resolver.push(f);
                }
            }
        }
    }

    by_dir
        .into_iter()
        .map(|KeyDirWarning { dir, labels, covers, mut resolver }| {
            // 既定の許可の "/etc" を外せという助言だけだと、名前解決のファイルまで外して、ホスト名の上流が全部引けなくなる
            let keep = if resolver.is_empty() {
                String::new()
            } else {
                resolver.sort_by_key(|f| NAME_RESOLUTION_FILES.iter().position(|g| g == f));
                format!(
                    ", and keep {} listed because name resolution reads {} inside the sandbox",
                    join_and(&resolver),
                    if resolver.len() == 1 { "it" } else { "them" }
                )
            };
            format!(
                "Landlock: workers can read the private key in {} ({}) through {}. veil reads certificates and \
                 keys before the sandbox and reloads them outside it, so they do not need to be listed: replace \
                 that entry with only the paths workers need (such as the directories they serve files from and \
                 the cache and temporary directories){}, or keep the keys in a directory that is not listed",
                dir.display(),
                labels.join(", "),
                covers.join(" and "),
                keep
            )
        })
        .collect()
}

/// 鍵のディレクトリ 1 つ分の警告の材料（[`landlock_private_key_warnings`]）
#[cfg(target_os = "linux")]
struct KeyDirWarning {
    /// 鍵のディレクトリ（書かれたとおり）
    dir: PathBuf,
    /// その下の鍵の設定のキー
    labels: Vec<String>,
    /// 鍵を覆う許可（`"<項目>" in <キー>`）
    covers: Vec<String>,
    /// 覆う許可がまとめて許している名前解決のファイル
    resolver: Vec<&'static str>,
}

/// Landlock の中の名前解決（`getaddrinfo`。offload のプール・ヘルスチェック・制御プレーンの名前解決のスレッド）が読むファイル
#[cfg(target_os = "linux")]
const NAME_RESOLUTION_FILES: [&str; 3] = ["/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf"];

/// "a"・"a and b"・"a, b and c"
#[cfg(target_os = "linux")]
fn join_and(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {}", rest.join(", "), last),
    }
}

/// 設定の本文から、起動と `veil -t` が出す Landlock の許可の警告を求める（相対パスはカレントディレクトリから）。
/// 秘密鍵（[`landlock_private_key_warnings`]。F-344）と、制御プレーンの名前解決のファイル
/// （`landlock_name_resolution_warning`。F-345）。解析できない設定は空（設定の誤りは呼び出し側の解析が報告する）
#[cfg(target_os = "linux")]
pub(super) fn landlock_config_warnings_in(
    config_str: &str,
    security: &GlobalSecurityConfig,
) -> Vec<String> {
    if !security.enable_landlock {
        return Vec::new();
    }
    let Ok(raw) = crate::config_override::apply_to_toml_str::<toml::Value>(config_str) else {
        return Vec::new();
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    #[allow(unused_mut)]
    let mut out = landlock_private_key_warnings(&raw, security, &cwd);
    #[cfg(any(feature = "vds", feature = "acme"))]
    out.extend(landlock_name_resolution_warning(&raw, security, &cwd));
    out
}

/// Landlock を掛ける設定で、制御プレーンがホスト名を引く（ACME の `directory_url`・VDS のサーバ）のに、名前解決の
/// ファイル（`/etc/resolv.conf`・`/etc/hosts`）が許可の下に無ければ、警告の文を 1 つ返す（F-345）。
///
/// 制御プレーンの名前解決は Landlock の中のスレッドが行う。F-345 より前は、REST の VDS と ACME の発行は Landlock の
/// 外で引いていたので、許可を絞ってこのファイルを外した設定（ホスト名の上流の無い静的なサイトに ACME など）は、
/// 上げた後に発行・更新が毎回失敗し、気付けるのは更新のときの誤りの行だけになる。許可が覆うかの見方は鍵の警告と同じ
/// （書かれたとおりの祖先か、実体の祖先）。
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
fn landlock_name_resolution_warning(
    raw: &toml::Value,
    security: &GlobalSecurityConfig,
    cwd: &Path,
) -> Option<String> {
    if !security.enable_landlock {
        return None;
    }
    // URL のホストが名前なら、その名前（IP の文字列・解析できない URL は引かない）
    let host_name = |url: &str| -> Option<String> {
        let u = crate::ctrl_http::parse_url(url).ok()?;
        u.host
            .parse::<std::net::IpAddr>()
            .is_err()
            .then_some(u.host)
    };
    let enabled =
        |section: &toml::Value| section.get("enabled").and_then(|v| v.as_bool()) == Some(true);
    let mut uses: Vec<String> = Vec::new();
    #[cfg(feature = "acme")]
    if let Some(acme) = raw.get("acme").filter(|s| enabled(s)) {
        let default_url = crate::acme::AcmeConfig::default().directory_url;
        let url = acme
            .get("directory_url")
            .and_then(|v| v.as_str())
            .unwrap_or(&default_url);
        if let Some(h) = host_name(url) {
            uses.push(format!("the ACME directory_url ({h})"));
        }
    }
    #[cfg(feature = "vds")]
    if let Some(vds) = raw.get("vds").filter(|s| enabled(s)) {
        let servers: Vec<&str> = match vds.get("servers").and_then(|v| v.as_array()) {
            Some(a) if !a.is_empty() => a.iter().filter_map(|v| v.as_str()).collect(),
            _ => vds
                .get("server")
                .and_then(|v| v.as_str())
                .into_iter()
                .collect(),
        };
        let mut hosts: Vec<String> = Vec::new();
        for h in servers.into_iter().filter_map(host_name) {
            if !hosts.contains(&h) {
                hosts.push(h);
            }
        }
        if !hosts.is_empty() {
            uses.push(format!(
                "the VDS server{} ({})",
                if hosts.len() == 1 { "" } else { "s" },
                hosts.join(", ")
            ));
        }
    }
    if uses.is_empty() {
        return None;
    }
    let entries: Vec<(PathBuf, PathBuf)> = security
        .landlock_read_paths
        .iter()
        .chain(security.landlock_write_paths.iter())
        .filter(|e| !e.is_empty())
        .map(|e| (cwd.join(e), landlock_real_path(Path::new(e), cwd)))
        .collect();
    let covered = |f: &str| {
        let real = landlock_real_path(Path::new(f), cwd);
        entries
            .iter()
            .any(|(lexical, r)| Path::new(f).starts_with(lexical) || real.starts_with(r))
    };
    let missing: Vec<&str> = ["/etc/resolv.conf", "/etc/hosts"]
        .into_iter()
        .filter(|f| !covered(f))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let uses: Vec<&str> = uses.iter().map(String::as_str).collect();
    Some(format!(
        "Landlock: veil looks up the host name of {} inside the sandbox, but landlock_read_paths does not cover {}, \
         so those lookups will fail (and with them ACME issuance and renewal, or the VDS connection); add \
         \"/etc/resolv.conf\", \"/etc/hosts\" and \"/etc/nsswitch.conf\" to landlock_read_paths",
        join_and(&uses),
        join_and(&missing)
    ))
}

/// スナップショットを差し替える前の B-657 の確かめ（VDS のファイルの手伝いのスレッド）。スナップショットが `route` を
/// 持てば、設定の読み込みと同じ順で設定のファイルに当てた後のルートを [`vds_memory_files_outside_landlock`] で見る
/// （環境変数・CLI の上書きは VDS の上に当たるので、スナップショットの sendfile のルートを上書きが memory に変えることが
/// ある。`route` は丸ごと置き換わるので、当てた後のルートは全部スナップショットから来たもの）。持たなければ、ルートは
/// ローカルの設定のものなので見ない。Landlock を掛けない設定・Linux 以外では何もしない。
#[cfg(feature = "vds")]
pub(crate) fn vds_snapshot_files_outside_landlock(
    config_path: &Path,
    overlay: &toml::Value,
    security: &GlobalSecurityConfig,
    cwd: &Path,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if !security.enable_landlock || overlay.get("route").is_none() {
            return Ok(());
        }
        let text = super::loaded::read_config_source(config_path)
            .map_err(|e| format!("{}: {}", config_path.display(), e))?;
        let merged = crate::config_override::value_with_vds_overlay(&text, overlay)?;
        vds_memory_files_outside_landlock(&merged, security, cwd)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config_path, overlay, security, cwd);
        Ok(())
    }
}

/// Landlock を掛ける設定で、VDS のスナップショットのルートのうち `mode = "memory"` の File のファイル（と、在れば
/// 事前圧縮した兄弟）が、ワーカーの読める場所（`landlock_read_paths`・`landlock_write_paths`）の外にあれば誤り（B-657）。
///
/// memory のルートは、設定の読み込み（VDS では Landlock の外の手伝いのスレッド）で本体を読んでワーカーへ渡すので、
/// 以前は制御プレーンが、Landlock の守る外のファイル（許可から外した秘密鍵など）を読ませて配信させられた。
/// sendfile のルートはワーカーが Landlock の中で開くので見ない。`overlay` はスナップショットから作ったオーバーレイで、
/// `route` 配列を持たなければ、ルートはローカルの設定のものなので何もしない。比べるのは Landlock と同じく実体のパス
/// （シンボリックリンクを辿った先）。Landlock を掛けない設定・Linux 以外では何もしない。
#[cfg(feature = "vds")]
pub(crate) fn vds_memory_files_outside_landlock(
    overlay: &toml::Value,
    security: &GlobalSecurityConfig,
    cwd: &Path,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if !security.enable_landlock {
            return Ok(());
        }
        let Some(routes) = overlay.get("route").and_then(|r| r.as_array()) else {
            return Ok(());
        };
        let allowed: Vec<PathBuf> = security
            .landlock_read_paths
            .iter()
            .chain(security.landlock_write_paths.iter())
            .filter(|p| !p.is_empty())
            .map(|p| landlock_real_path(Path::new(p), cwd))
            .collect();
        for (i, route) in routes.iter().enumerate() {
            // 読み込みと同じ解析で見る（解析できないルートは、この後の読み込みが誤りにする）
            let Some(Ok(BackendConfig::File {
                path,
                mode,
                precompressed,
                ..
            })) = route
                .get("action")
                .map(|a| a.clone().try_into::<BackendConfig>())
            else {
                continue;
            };
            if mode != "memory" {
                continue;
            }
            let file = Path::new(&path);
            let outside = |f: &Path| {
                let real = landlock_real_path(f, cwd);
                !allowed.iter().any(|a| real.starts_with(a))
            };
            if outside(file) {
                return Err(format!(
                    "route[{i}]: the memory file {path} is outside landlock_read_paths; with Landlock enabled, a \
                     VDS snapshot may only name memory files that the workers can read"
                ));
            }
            for enc in precompressed.iter() {
                let Some(ext) = Precompressed::extension(enc) else {
                    continue;
                };
                let mut sibling = file.as_os_str().to_owned();
                sibling.push(ext);
                let sibling = PathBuf::from(sibling);
                // 兄弟は在るときだけ読む
                // 理由付き allow: VDS のスナップショットの適用（制御のスレッド。データプレーン外）
                #[allow(clippy::disallowed_methods)]
                let exists = std::fs::symlink_metadata(cwd.join(&sibling)).is_ok();
                if exists && outside(&sibling) {
                    return Err(format!(
                        "route[{i}]: the precompressed file {} of the memory file {path} is outside \
                         landlock_read_paths; with Landlock enabled, a VDS snapshot may only name memory files \
                         that the workers can read",
                        sibling.display()
                    ));
                }
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (overlay, security, cwd);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // F-282 SB-12: Seatbelt の読み取り許可に入れるファイルのキーをネストも含めて集める
    #[test]
    fn sandbox_file_keys_are_collected_from_nested_tables() {
        let raw: toml::Value = toml::from_str(
            r#"
            [tls]
            cert_path = "/etc/veil/cert.pem"
            key_path = "/etc/veil/key.pem"
            client_ca = "/etc/veil/client-ca.pem"
            [tls_client]
            ca = ["system", "/etc/veil/internal-ca.pem"]
            [[listener]]
            listen = "0.0.0.0:8443"
            [listener.tls]
            cert_path = "/srv/l2/cert.pem"
            [[route]]
            [route.action]
            type = "Proxy"
            tls_ca = "builtin"
            tls_client_cert = "/etc/veil/up.pem"
            [route.auth]
            jwks_path = "jwks.json"
            [acme]
            storage_dir = "/var/lib/veil/acme"
            directory_ca_cert = ""
            "#,
        )
        .unwrap();
        let (mut ro, mut rw) = (Vec::new(), Vec::new());
        collect_sandbox_file_keys(&raw, &mut ro, &mut rw);
        for p in [
            "/etc/veil/cert.pem",
            "/etc/veil/key.pem",
            "/etc/veil/client-ca.pem",
            "/etc/veil/internal-ca.pem",
            "/srv/l2/cert.pem",
            "/etc/veil/up.pem",
            "jwks.json",
        ] {
            assert!(ro.contains(&PathBuf::from(p)), "{p} missing from {ro:?}");
        }
        assert!(!ro
            .iter()
            .any(|p| p == Path::new("system") || p == Path::new("builtin")));
        assert!(!ro.iter().any(|p| p.as_os_str().is_empty()));
        assert!(rw.contains(&PathBuf::from("/var/lib/veil/acme")));
        // [acme] があると証明書のディレクトリは書き換える
        assert!(rw.contains(&PathBuf::from("/etc/veil")));
    }
}

// F-344: Landlock の許可の下にある秘密鍵の警告と、同梱の設定に鍵のディレクトリを戻させない試験
#[cfg(all(test, target_os = "linux"))]
mod landlock_key_tests {
    use super::*;

    /// 設定の本文（`[security]` を含む）から警告を求める
    fn warnings(text: &str, cwd: &Path) -> Vec<String> {
        let raw: toml::Value = toml::from_str(text).unwrap();
        let security: GlobalSecurityConfig = raw
            .get("security")
            .cloned()
            .unwrap_or_else(|| toml::Value::Table(Default::default()))
            .try_into()
            .unwrap();
        landlock_private_key_warnings(&raw, &security, cwd)
    }

    fn mkdir(p: &Path) {
        std::fs::create_dir_all(p).unwrap();
    }

    #[test]
    fn key_under_an_entry_is_reported_once_per_directory() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        mkdir(&base.join("conf/tls"));
        mkdir(&base.join("www"));
        let text = format!(
            r#"
            [security]
            enable_landlock = true
            landlock_read_paths = ["{b}/www", "{b}/conf", "/usr"]
            landlock_write_paths = []
            [tls]
            cert_path = "{b}/conf/tls/cert.pem"
            key_path = "{b}/conf/tls/key.pem"
            [upstreams.api]
            tls_client_cert = "{b}/conf/tls/up.pem"
            tls_client_key = "{b}/conf/tls/up.key"
            [[route]]
            [route.action]
            type = "Proxy"
            url = "https://127.0.0.1:9443"
            tls_client_key = "{b}/elsewhere/route.key"
            "#,
            b = base.display()
        );
        let w = warnings(&text, base);
        // 同じディレクトリの 2 個の鍵は 1 つの警告にまとまり、許可の外の鍵は出ない
        assert_eq!(w.len(), 1, "{w:?}");
        let dir = base.join("conf/tls");
        assert!(
            w[0].contains(&format!("in {} (", dir.display())),
            "{}",
            w[0]
        );
        assert!(w[0].contains("tls.key_path"), "{}", w[0]);
        assert!(w[0].contains("upstreams.api.tls_client_key"), "{}", w[0]);
        assert!(
            w[0].contains(&format!(
                "\"{}/conf\" in landlock_read_paths",
                base.display()
            )),
            "{}",
            w[0]
        );
        assert!(!w[0].contains("(the default list)"), "{}", w[0]);
        assert!(!w[0].contains("route[0]"), "{}", w[0]);

        // 許可の外へ出した鍵・Landlock を掛けない設定は何も出さない
        let off = text.replace("enable_landlock = true", "enable_landlock = false");
        assert!(warnings(&off, base).is_empty());
        let moved = text.replace(&format!("\"{}/conf\", ", base.display()), "");
        assert!(
            warnings(&moved, base).is_empty(),
            "{:?}",
            warnings(&moved, base)
        );
    }

    #[test]
    fn route_keys_write_paths_and_the_default_list_are_reported() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        mkdir(&base.join("rw"));
        let text = format!(
            r#"
            [security]
            enable_landlock = true
            landlock_write_paths = ["{b}/rw"]
            [[route]]
            [route.action]
            type = "Proxy"
            url = "https://127.0.0.1:9443"
            tls_client_key = "{b}/rw/route.key"
            [vds]
            client_key = "/etc/veil-test-not-there/vds.key"
            "#,
            b = base.display()
        );
        let w = warnings(&text, base);
        assert_eq!(w.len(), 2, "{w:?}");
        let route = w
            .iter()
            .find(|m| m.contains("route[0].action.tls_client_key"))
            .unwrap();
        assert!(
            route.contains(&format!(
                "\"{}/rw\" in landlock_write_paths",
                base.display()
            )),
            "{route}"
        );
        // 書いていない landlock_read_paths は既定（/etc を含む）。まだ無いディレクトリでも在る祖先から判定する
        let vds = w.iter().find(|m| m.contains("vds.client_key")).unwrap();
        assert!(
            vds.contains("\"/etc\" in landlock_read_paths (the default list)"),
            "{vds}"
        );
        // 既定の "/etc" を外す助言には、名前解決のファイルを残すことが付く（外すとホスト名の上流が引けない）
        assert!(
            vds.contains(
                "replace that entry with only the paths workers need (such as the directories they serve \
                 files from and the cache and temporary directories), and keep /etc/resolv.conf, /etc/hosts \
                 and /etc/nsswitch.conf listed because name resolution reads them inside the sandbox, or keep \
                 the keys in a directory that is not listed"
            ),
            "{vds}"
        );
        // 名前解決のファイルを覆わない許可（書き込みの許可の一時ディレクトリ）では付かない
        assert!(!route.contains("resolv.conf"), "{route}");
        assert!(route.contains("the paths workers need"), "{route}");
    }

    /// 名前解決のファイルを覆うかは、許可の項目ごとに、書かれたとおりの祖先か実体の祖先かで決める。名前は覆うものだけ出す
    #[test]
    fn the_name_resolution_hint_names_only_the_covered_files() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        mkdir(&base.join("keys"));
        let text = |read: &str| {
            format!(
                r#"
                [security]
                enable_landlock = true
                landlock_read_paths = [{read}]
                landlock_write_paths = []
                [tls]
                cert_path = "{b}/keys/cert.pem"
                key_path = "{b}/keys/key.pem"
                "#,
                b = base.display()
            )
        };
        // 鍵の許可と別に /etc を許していても、鍵を覆う許可が名前解決のファイルを覆わなければ付かない
        let w = warnings(&text(&format!("\"{}\", \"/etc\"", base.display())), base);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(!w[0].contains("keep /etc"), "{}", w[0]);
        // "/" は全部を覆う
        let w = warnings(&text("\"/\""), base);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains(
                "keep /etc/resolv.conf, /etc/hosts and /etc/nsswitch.conf listed because name resolution \
                 reads them inside the sandbox"
            ),
            "{}",
            w[0]
        );
        assert_eq!(join_and(&["a"]), "a");
        assert_eq!(join_and(&["a", "b"]), "a and b");
        assert_eq!(join_and(&["a", "b", "c"]), "a, b and c");
    }

    /// F-345: 制御プレーンがホスト名を引く（ACME・VDS）のに、名前解決のファイルが Landlock の許可に無ければ警告する
    #[cfg(all(feature = "acme", feature = "vds"))]
    #[test]
    fn name_resolution_files_must_be_readable_for_control_plane_host_names() {
        let t = tempfile::tempdir().unwrap();
        let warn = |text: &str| {
            let raw: toml::Value = toml::from_str(text).unwrap();
            let security: GlobalSecurityConfig = raw
                .get("security")
                .cloned()
                .unwrap_or_else(|| toml::Value::Table(Default::default()))
                .try_into()
                .unwrap();
            landlock_name_resolution_warning(&raw, &security, t.path())
        };
        let narrow =
            "[security]\nenable_landlock = true\nlandlock_read_paths = [\"/var/www\", \"/usr\"]\n";
        // ACME（既定の directory_url は名前）
        let w = warn(&format!("{narrow}[acme]\nenabled = true\n")).unwrap();
        assert!(
            w.contains("the ACME directory_url (acme-v02.api.letsencrypt.org)"),
            "{w}"
        );
        assert!(
            w.contains("does not cover /etc/resolv.conf and /etc/hosts"),
            "{w}"
        );
        assert!(w.contains("\"/etc/nsswitch.conf\""), "{w}");
        // VDS（名前のサーバだけ。IP は引かない）
        let w = warn(&format!(
            "{narrow}[vds]\nenabled = true\nservers = [\"http://cp.example:18000\", \"http://127.0.0.1:1\", \"https://cp.example\"]\n"
        ))
        .unwrap();
        assert!(w.contains("the VDS server (cp.example)"), "{w}");
        // 片方だけ覆う
        let w = warn("[security]\nenable_landlock = true\nlandlock_read_paths = [\"/etc/hosts\"]\n[acme]\nenabled = true\n").unwrap();
        assert!(w.contains("does not cover /etc/resolv.conf,"), "{w}");
        // 既定の許可（/etc を含む）・書き込みの許可・Landlock を掛けない・IP の宛先・無効な節は警告しない
        assert_eq!(
            warn("[security]\nenable_landlock = true\n[acme]\nenabled = true\n"),
            None
        );
        assert_eq!(
            warn("[security]\nenable_landlock = true\nlandlock_read_paths = []\nlandlock_write_paths = [\"/etc\"]\n[acme]\nenabled = true\n"),
            None
        );
        assert_eq!(warn("[acme]\nenabled = true\n"), None);
        assert_eq!(
            warn(&format!(
                "{narrow}[acme]\nenabled = true\ndirectory_url = \"https://127.0.0.1:14000/dir\"\n"
            )),
            None
        );
        assert_eq!(
            warn(&format!(
                "{narrow}[acme]\nenabled = false\n[vds]\nserver = \"http://cp.example\"\n"
            )),
            None
        );
    }

    #[test]
    fn entries_and_keys_are_compared_as_real_paths() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        mkdir(&base.join("real/tls"));
        mkdir(&base.join("other"));
        mkdir(&base.join("srv/veil"));
        mkdir(&base.join("srv/veil-tls"));
        // 許可がシンボリックリンク（Landlock はリンク先に規則を付ける）
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        // 鍵のディレクトリがシンボリックリンク（Kubernetes の Secret の ..data と同じ）
        std::os::unix::fs::symlink(base.join("real/tls"), base.join("other/tls")).unwrap();
        let cfg = |entry: &str, key: &str| {
            format!(
                "[security]\nenable_landlock = true\nlandlock_read_paths = [\"{entry}\"]\n\
                 landlock_write_paths = []\n[tls]\nkey_path = \"{key}\"\n"
            )
        };
        let b = base.display();
        // 許可のリンクの先に鍵がある
        assert_eq!(
            warnings(
                &cfg(&format!("{b}/link"), &format!("{b}/real/tls/k.pem")),
                base
            )
            .len(),
            1
        );
        // 許可の外のパスから、リンクを辿ると許可の下にある鍵
        assert_eq!(
            warnings(
                &cfg(&format!("{b}/real"), &format!("{b}/other/tls/k.pem")),
                base
            )
            .len(),
            1
        );
        // リンクを辿ると許可の外になる鍵（other/tls → real/tls。許可は other だけ）は出ない
        assert!(warnings(
            &cfg(&format!("{b}/other"), &format!("{b}/other/tls/k.pem")),
            base
        )
        .is_empty());
        // 名前の接頭辞が同じだけの別のディレクトリは下ではない
        assert!(warnings(
            &cfg(&format!("{b}/srv/veil"), &format!("{b}/srv/veil-tls/k.pem")),
            base
        )
        .is_empty());
        // 相対パスは基準のディレクトリから。`..` も実体で解決する
        let w = warnings(&cfg("real", "other/../real/tls/k.pem"), base);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("\"real\" in landlock_read_paths"), "{}", w[0]);
        assert!(warnings(&cfg("srv/veil", "srv/veil/../veil-tls/k.pem"), base).is_empty());
    }

    #[cfg(feature = "acme")]
    #[test]
    fn acme_storage_dir_is_a_key_directory() {
        let text = |storage: &str, enabled: bool| {
            format!(
                "[security]\nenable_landlock = true\nlandlock_read_paths = [\"/var/lib\"]\n\
                 [acme]\nenabled = {enabled}\n{storage}\n"
            )
        };
        let cwd = Path::new("/");
        // 書かなければ既定の置き場所（/var/lib/veil/acme）
        let w = warnings(&text("", true), cwd);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("acme.storage_dir"), "{}", w[0]);
        assert!(warnings(&text("", false), cwd).is_empty());
        assert!(warnings(&text("storage_dir = \"/srv/acme\"", true), cwd).is_empty());
    }

    /// 同梱の Linux の設定の `[security]`（パッケージの断片は `[security]` の中身だけで、`@WWW_PATH@` を含む）
    fn bundled_security(rel: &str) -> Option<String> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        // 理由: 試験。コンテナのビルドの文脈（.dockerignore のホワイトリスト）には deploy/・examples/container/ が無い
        #[allow(clippy::disallowed_methods)]
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if !rel.starts_with("packaging/") => {
                eprintln!("skipped {rel}: {e}");
                return None;
            }
            Err(e) => panic!("{rel}: {e}"),
        };
        Some(if rel.starts_with("packaging/defaults/security/") {
            format!(
                "[security]\n{}",
                text.replace("@WWW_PATH@", "/var/www/veil")
            )
        } else if rel.ends_with(".tpl") {
            // Helm の既定の設定の [security]（テンプレートの命令を含まない部分）
            let start = text
                .find("\n[security]\n")
                .expect("[security] in the chart");
            let end = start
                + text[start..]
                    .find("\n[performance]")
                    .expect("[performance]");
            text[start..end].to_string()
        } else {
            let raw: toml::Value = toml::from_str(&text).unwrap();
            let mut t = toml::map::Map::new();
            t.insert("security".into(), raw.get("security").unwrap().clone());
            toml::to_string(&toml::Value::Table(t)).unwrap()
        })
    }

    // 同梱の設定の Landlock の許可に、その配置で秘密鍵を置くディレクトリを入れない（ワーカーに鍵を読ませない）。
    // 鍵の置き場所は各配置の文書と設定にあるもの
    #[test]
    fn bundled_linux_configs_do_not_let_workers_read_private_keys() {
        let package_keys: &[&str] = &[
            "/etc/veil/ssl/key.pem",
            "/etc/veil/tls/key.pem",
            "/etc/veil/key.pem",
        ];
        let container_keys: &[&str] = &[
            "/etc/veil/ssl/key.pem",
            "/etc/veil/tls/tls.key",
            "/run/secrets/tls_key",
        ];
        let bundles: &[(&str, &[&str])] = &[
            (
                "packaging/defaults/security/linux-package.toml",
                package_keys,
            ),
            ("packaging/defaults/security/linux-user.toml", package_keys),
            (
                "packaging/defaults/security/linux-container.toml",
                container_keys,
            ),
            ("packaging/container/config.toml", container_keys),
            ("examples/container/config.toml", container_keys),
            ("deploy/kubernetes/base/config.toml", container_keys),
            ("deploy/helm/veil/templates/_helpers.tpl", container_keys),
        ];
        let cwd = Path::new("/");
        let mut checked = 0;
        for (rel, keys) in bundles {
            let Some(security) = bundled_security(rel) else {
                continue;
            };
            for key in *keys {
                let text = format!(
                    "{security}\n[tls]\nkey_path = \"{key}\"\n[upstreams.u]\ntls_client_key = \"{key}\"\n"
                );
                let w = warnings(&text, cwd);
                assert!(w.is_empty(), "{rel}: {w:?}");
            }
            // ACME の既定の置き場所（アカウント鍵）
            #[cfg(feature = "acme")]
            assert!(
                warnings(&format!("{security}\n[acme]\nenabled = true\n"), cwd).is_empty(),
                "{rel}: ACME storage_dir"
            );
            checked += 1;
        }
        assert!(
            checked >= 4,
            "only {checked} bundled configurations were found"
        );

        // 試験が空振りしていない: 鍵のディレクトリを戻すと警告が出る
        let back = bundled_security("packaging/defaults/security/linux-package.toml")
            .unwrap()
            .replace(
                "landlock_read_paths = [",
                "landlock_read_paths = [\n  \"/etc/veil\",",
            );
        let w = warnings(
            &format!("{back}\n[tls]\nkey_path = \"/etc/veil/ssl/key.pem\"\n"),
            cwd,
        );
        assert_eq!(w.len(), 1, "{w:?}");
    }
}

// B-657: VDS のスナップショットの memory のルートは、Landlock を掛ける設定ではワーカーの読める場所の下だけ
#[cfg(all(test, target_os = "linux", feature = "vds"))]
mod vds_memory_route_tests {
    use super::*;

    fn security(enable: bool, read: &[&str], write: &[&str]) -> GlobalSecurityConfig {
        let mut t = toml::Table::new();
        t.insert("enable_landlock".into(), toml::Value::Boolean(enable));
        let list = |l: &[&str]| {
            toml::Value::Array(
                l.iter()
                    .map(|p| toml::Value::String(p.to_string()))
                    .collect(),
            )
        };
        t.insert("landlock_read_paths".into(), list(read));
        t.insert("landlock_write_paths".into(), list(write));
        toml::Value::Table(t).try_into().unwrap()
    }

    fn overlay(actions: &[String]) -> toml::Value {
        let routes: String = actions
            .iter()
            .map(|a| format!("[[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\n{a}\n"))
            .collect();
        toml::from_str(&routes).unwrap()
    }

    // 理由付き allow: 試験のファイルを作る
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn memory_files_must_be_readable_by_the_workers() {
        let t = tempfile::tempdir().unwrap();
        let b = t.path().to_str().unwrap().to_string();
        for d in ["www", "secret", "cache"] {
            std::fs::create_dir_all(t.path().join(d)).unwrap();
        }
        std::fs::write(t.path().join("www/index.html"), "ok").unwrap();
        std::fs::write(t.path().join("secret/key.pem"), "key").unwrap();
        std::fs::write(t.path().join("cache/page.html"), "c").unwrap();
        std::os::unix::fs::symlink(t.path().join("secret/key.pem"), t.path().join("www/link"))
            .unwrap();
        std::fs::write(t.path().join("www/page.html"), "p").unwrap();
        std::os::unix::fs::symlink(
            t.path().join("secret/key.pem"),
            t.path().join("www/page.html.gz"),
        )
        .unwrap();
        let www = format!("{b}/www");
        let cache = format!("{b}/cache");
        let on = security(true, &[www.as_str(), "/usr"], &[cache.as_str()]);
        let check = |actions: &[String], sec: &GlobalSecurityConfig| {
            vds_memory_files_outside_landlock(&overlay(actions), sec, t.path())
        };
        let memory = |p: &str| format!("type = \"File\"\npath = \"{p}\"\nmode = \"memory\"");

        // 許可の下（読み取り・書き込みの許可。相対パスは cwd から）
        assert_eq!(check(&[memory(&format!("{www}/index.html"))], &on), Ok(()));
        assert_eq!(check(&[memory("www/index.html")], &on), Ok(()));
        assert_eq!(check(&[memory(&format!("{cache}/page.html"))], &on), Ok(()));
        // 外（在っても無くても同じ文。何番目のルートかを示す）
        for p in [format!("{b}/secret/key.pem"), format!("{b}/secret/missing")] {
            let e = check(&[memory(&format!("{www}/index.html")), memory(&p)], &on).unwrap_err();
            assert!(
                e.starts_with(&format!(
                    "route[1]: the memory file {p} is outside landlock_read_paths"
                )),
                "{e}"
            );
        }
        // 許可の下のシンボリックリンクが外を指す（Landlock と同じく辿った先で見る）
        assert!(check(&[memory(&format!("{www}/link"))], &on).is_err());
        // `..` で外へ出る
        assert!(check(&[memory(&format!("{www}/../secret/key.pem"))], &on).is_err());
        // 種類を書かないルートは File（既定）
        let e = check(
            &[format!("path = \"{b}/secret/key.pem\"\nmode = \"memory\"")],
            &on,
        );
        assert!(e.is_err(), "{e:?}");
        // 事前圧縮した兄弟が外を指す。使わない設定・無い兄弟は見ない
        let page = format!("{www}/page.html");
        let e = check(
            &[format!("{}\nprecompressed = [\"gzip\"]", memory(&page))],
            &on,
        )
        .unwrap_err();
        assert!(
            e.contains(&format!("{page}.gz")) && e.contains("precompressed"),
            "{e}"
        );
        assert_eq!(check(&[memory(&page)], &on), Ok(()));
        assert_eq!(
            check(
                &[format!("{}\nprecompressed = [\"br\"]", memory(&page))],
                &on
            ),
            Ok(())
        );
        // sendfile のルートはワーカーが Landlock の中で開くので見ない
        let sendfile = format!("type = \"File\"\npath = \"{b}/secret/key.pem\"");
        assert_eq!(check(&[sendfile], &on), Ok(()));
        // Landlock を掛けない設定では何もしない
        let off = security(false, &[www.as_str()], &[]);
        assert_eq!(
            check(&[memory(&format!("{b}/secret/key.pem"))], &off),
            Ok(())
        );
        // ルートを持たないスナップショット（upstream だけ）はローカルのルートのまま
        let upstreams: toml::Value =
            toml::from_str("[upstreams.a]\nservers = [\"http://127.0.0.1:1\"]").unwrap();
        assert_eq!(
            vds_memory_files_outside_landlock(&upstreams, &on, t.path()),
            Ok(())
        );
    }

    /// 環境変数・CLI の上書きは VDS の上に当たるので、スナップショットの sendfile のルートを memory に変えられる。
    /// 確かめは上書きを当てた後のルートで行う（スナップショットだけを見ると通っていた）
    // 理由付き allow: 試験のファイルを作る
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn overrides_applied_on_top_of_the_snapshot_are_checked() {
        let t = tempfile::tempdir().unwrap();
        let b = t.path().to_str().unwrap().to_string();
        std::fs::create_dir_all(t.path().join("www")).unwrap();
        std::fs::create_dir_all(t.path().join("secret")).unwrap();
        std::fs::write(t.path().join("secret/key.pem"), "key").unwrap();
        let www = format!("{b}/www");
        let on = security(true, &[www.as_str()], &[]);
        let snapshot = overlay(&[format!("type = \"File\"\npath = \"{b}/secret/key.pem\"")]);
        // スナップショットだけなら sendfile のルートで、通る
        assert_eq!(
            vds_memory_files_outside_landlock(&snapshot, &on, t.path()),
            Ok(())
        );
        let file = "[server]\nthreads = 1\n[[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"Respond\"\nstatus = 200\n";
        let to_memory = crate::config_override::env_overrides_from(vec![(
            "VEIL_OVERRIDE_1",
            r#"route.0.action.mode = "memory""#,
        )])
        .unwrap();
        let merged =
            crate::config_override::value_with_vds_overlay_and(file, &snapshot, &to_memory)
                .unwrap();
        assert_eq!(
            merged["route"][0]["action"]["mode"].as_str(),
            Some("memory")
        );
        let e = vds_memory_files_outside_landlock(&merged, &on, t.path()).unwrap_err();
        assert!(
            e.starts_with(&format!(
                "route[0]: the memory file {b}/secret/key.pem is outside landlock_read_paths"
            )),
            "{e}"
        );
        // 上書きが無ければ当てた後も sendfile のまま
        let merged =
            crate::config_override::value_with_vds_overlay_and(file, &snapshot, &[]).unwrap();
        assert_eq!(
            vds_memory_files_outside_landlock(&merged, &on, t.path()),
            Ok(())
        );
        // 設定のファイルを読んで当てる入口（上書きはプロセスの全体のもの。試験では空）
        let cfg = t.path().join("config.toml");
        std::fs::write(&cfg, file).unwrap();
        assert_eq!(
            vds_snapshot_files_outside_landlock(&cfg, &snapshot, &on, t.path()),
            Ok(())
        );
        let memory_snapshot = overlay(&[format!(
            "type = \"File\"\npath = \"{b}/secret/key.pem\"\nmode = \"memory\""
        )]);
        assert!(
            vds_snapshot_files_outside_landlock(&cfg, &memory_snapshot, &on, t.path()).is_err()
        );
    }
}

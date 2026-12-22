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
            if let BackendConfig::File { path, mode, .. } = &route.action {
                read_only.push(static_route_scope(path, mode));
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
            if let BackendConfig::File { path, mode, .. } = &route.action {
                static_roots.push(static_route_scope(path, mode));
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

/// File のルートのうちサンドボックスで読めるようにする範囲（B-621 の 2 回目）。1 つのファイルを `sendfile` で配る
/// ルートは、ファイルのあるディレクトリ（`path` の親。字句のまま）: そのルートはディレクトリを開き、その下で名前を開く
/// （遅れて開く・監視が開き直す・名前がディレクトリの中の別の名前へのリンク、はどれもサンドボックスの後に起きる）。
/// ディレクトリのルートと `mode = "memory"`（読み込みのときにファイルを読む）は `path` のまま。
///
/// ファイルシステムの根 `/` の直下の 1 つのファイルのルート（親を解決して比べる: `/./x`・`/` へのリンクの下の名前・
/// 作業ディレクトリが `/` のときの裸の名前も）は、根を返さない（全体の許可になる）: ファイルそのものだけを返す。
/// サンドボックスのあるときの読み込みはこの形を設定の誤りにするので、ここは守りの二重化（B-621 の 3 回目。R3-B）
#[cfg(any(target_os = "openbsd", target_os = "macos", all(test, unix)))]
// 理由付き allow: 起動時に 1 回だけ（サンドボックスを掛ける前。データプレーン非経由）
#[allow(clippy::disallowed_methods)]
fn static_route_scope(path: &str, mode: &str) -> PathBuf {
    let p = Path::new(path);
    if mode == "memory" || std::fs::metadata(p).is_ok_and(|m| m.is_dir()) {
        return p.to_path_buf();
    }
    if crate::cache::root::file_root_dir_is_filesystem_root(p) {
        return p.to_path_buf();
    }
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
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
            // 名前解決（offload のプール・ヘルスチェック。どれも全体の Landlock の中）が読むファイルをこの項目が覆うか。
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

/// Landlock の全体の ruleset の中の名前解決（`getaddrinfo`。offload のプール・ヘルスチェック）が読むファイル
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
/// 秘密鍵（[`landlock_private_key_warnings`]。F-344）。解析できない設定は空（設定の誤りは呼び出し側の解析が報告する）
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
    landlock_private_key_warnings(&raw, security, &cwd)
}

// ===================== B-657: クライアントへ返すために設定が読むファイル =====================

/// Landlock の許可（起動の設定の `landlock_read_paths`・`landlock_write_paths`。Landlock と同じく実体のパス）。Landlock を
/// 掛ける設定で、起動が VDS の手伝いのスレッドを作る前に 1 回だけ置く（[`set_served_file_allow_lists`]）。置かれて
/// いなければ限らない（Landlock を掛けない設定）
#[cfg(all(target_os = "linux", feature = "vds"))]
static SERVED_FILE_ALLOW: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();

#[cfg(all(target_os = "linux", feature = "vds"))]
thread_local! {
    /// このスレッドの設定の読み込みが、スナップショットの `route` を当てた設定を組んでいる間の根（`SERVED_FILE_ALLOW`）。
    /// `None` は限らない
    static SERVED_FILE_ROOTS: std::cell::Cell<Option<&'static [PathBuf]>> =
        const { std::cell::Cell::new(None) };
    /// このスレッドで設定の読み込み（[`ServedFileLoad`]）が開いているか
    static SERVED_FILE_LOAD_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 起動: Landlock を掛ける設定で、Landlock の許可を、スナップショットのルートが読ませるファイルの根として置く（B-657）。
///
/// 起動の設定（`load_config`）の `landlock_read_paths`・`landlock_write_paths` を、Landlock を組むのと同じ値から、
/// VDS の手伝いのスレッドを作る前（最初のスナップショットの適用より前）に 1 回だけ置く（2 回目は何もしない）。veil が
/// 書き込みの許可へ自分で足すディレクトリ（ログ・Unix ソケット・アップロードの置き場）は根にしない（配信のための
/// 許可でない）。Landlock は掛けた後に変えられないので、リロードが `[security]` を変えても根は変わらない
#[cfg(all(target_os = "linux", feature = "vds"))]
pub(crate) fn set_served_file_allow_lists(security: &GlobalSecurityConfig) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let _ = SERVED_FILE_ALLOW.set(served_file_roots_of(security, &cwd));
}

/// 許可の実体のパスの列（相対パスは `cwd` から）
#[cfg(all(target_os = "linux", feature = "vds"))]
fn served_file_roots_of(security: &GlobalSecurityConfig, cwd: &Path) -> Vec<PathBuf> {
    security
        .landlock_read_paths
        .iter()
        .chain(security.landlock_write_paths.iter())
        .filter(|p| !p.is_empty())
        .map(|p| landlock_real_path(Path::new(p), cwd))
        .collect()
}

/// 設定の読み込み 1 回（ファイルを読んでから、検証・ルートの組み立てでクライアントへ返すファイルを読み終えるまで）の
/// 守り（B-657）。
///
/// 読み込みを始める関数（`load_config`・`load_config_without_tls`・`test_config_file`・`test_config_for_startup`）が
/// 始めに作る。作るときと、落とすとき（戻る・誤り・panic のどれでも）にこのスレッドの限りを外すので、限るかどうかは
/// その読み込み自身が当てたオーバーレイだけが決める（[`limit_served_files_in_this_load`]）。入れ子の守りは何もしない
/// （外側の守りが持つ）
#[cfg(all(target_os = "linux", feature = "vds"))]
#[must_use]
pub(crate) struct ServedFileLoad {
    outer: bool,
}

#[cfg(all(target_os = "linux", feature = "vds"))]
impl ServedFileLoad {
    pub(crate) fn begin() -> ServedFileLoad {
        let outer = !SERVED_FILE_LOAD_OPEN.with(|o| o.replace(true));
        if outer {
            SERVED_FILE_ROOTS.with(|r| r.set(None));
        }
        ServedFileLoad { outer }
    }
}

#[cfg(all(target_os = "linux", feature = "vds"))]
impl Drop for ServedFileLoad {
    fn drop(&mut self) {
        if self.outer {
            SERVED_FILE_ROOTS.with(|r| r.set(None));
            SERVED_FILE_LOAD_OPEN.with(|o| o.set(false));
        }
    }
}

/// 設定の読み込みが当てた VDS のオーバーレイが `route` を持つ（ルートがスナップショットから来る）: この読み込みの残りで、
/// このスレッドがクライアントへ返すために読むファイルを Landlock の許可の下に限る（B-657。許可が置かれていなければ
/// 何もしない）。
///
/// オーバーレイを当てる唯一の所（`config_override::apply_to_toml_str`）だけが呼ぶ。読み込むスレッドがどれでも
/// （スナップショットの適用・その間の SIGHUP や管理 API のリロード・受け入れた後のローカルのリロード）同じく限る。外すのは
/// 読み込みの守り（[`ServedFileLoad`]）。上書き（環境変数・CLI・ライブラリのフック）はオーバーレイの後に当たるので、
/// それらがスナップショットのルートを `memory` に変えても、読む所（[`open_served_file`]）で断る
#[cfg(all(target_os = "linux", feature = "vds"))]
pub(crate) fn limit_served_files_in_this_load() {
    if let Some(roots) = SERVED_FILE_ALLOW.get() {
        limit_served_files_to(roots);
    }
}

#[cfg(all(target_os = "linux", feature = "vds"))]
fn limit_served_files_to(roots: &'static [PathBuf]) {
    SERVED_FILE_ROOTS.with(|r| r.set(Some(roots)));
}

/// [`open_served_file`] の誤り
pub(crate) struct ServedFileError {
    /// 根（[`limit_served_files_in_this_load`]）の外。文（`error`）はそのまま読み込みの誤り（NACK の文）になる。偽なら
    /// 開けなかった
    pub(crate) outside: bool,
    pub(crate) error: io::Error,
}

/// クライアントへ返すために設定が読むファイル `path` の実体が、このスレッドの根（[`limit_served_files_in_this_load`]）の
/// 外なら誤り（B-657。根が無ければ何もしない）。ファイルを調べる（`stat`）前に呼ぶ: 在る・無い・ディレクトリかで文を変えない
/// （根の外のファイルの有無を、断りの文から知られない）。`what` は誤りの文のファイルの呼び方（`the memory file …` など）
pub(crate) fn check_served_file(path: &Path, what: &dyn Fn() -> String) -> io::Result<()> {
    #[cfg(all(target_os = "linux", feature = "vds"))]
    if SERVED_FILE_ROOTS.with(|r| {
        r.get().is_some_and(|roots| {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            let real = landlock_real_path(path, &cwd);
            !roots.iter().any(|root| real.starts_with(root))
        })
    }) {
        return Err(served_file_outside(what));
    }
    #[cfg(not(all(target_os = "linux", feature = "vds")))]
    let _ = (path, what);
    Ok(())
}

/// 根の外の誤り（NACK の文・ローカルのリロードの誤り）
#[cfg(all(target_os = "linux", feature = "vds"))]
fn served_file_outside(what: &dyn Fn() -> String) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} is outside landlock_read_paths; with Landlock enabled, a VDS snapshot may only name memory files \
             that the workers can read",
            what()
        ),
    )
}

/// クライアントへ返すために設定が読むファイルを開く、唯一の入口（memory のルートの本体と事前圧縮した兄弟。B-657）。
///
/// このスレッドの読み込みが限られていれば（ルートがスナップショットから来る読み込み。[`limit_served_files_in_this_load`]）、
/// パスの実体が根の外なら開かずに断り（[`check_served_file`]）、開いた後も記述子の実体（`/proc/self/fd`）で確かめる
/// （確かめと開くの間にリンクを付け替えられても外を読まない。実体が分からなければ断る）。限られていないとき（ルートが
/// ローカルの設定から来る読み込み・Landlock を掛けない設定・Linux 以外）は開くだけ。`nonblocking` は unix で `O_NONBLOCK` で開く（FIFO で止まらない）。
///
/// 設定の値のうち、ファイルの中身をクライアントへ返すのはこの 2 つだけ（`Respond` の本文は設定に直に書く。
/// `jwks_path`・上流の CA と mTLS の PEM・Proxy-Wasm のモジュールは読むが、中身をクライアントへ返さない）。
// 理由付き allow: 起動・リロード時の設定の読み込み（データプレーン外）
#[allow(clippy::disallowed_methods)]
pub(crate) fn open_served_file(
    path: &Path,
    nonblocking: bool,
    what: &dyn Fn() -> String,
) -> Result<std::fs::File, ServedFileError> {
    check_served_file(path, what).map_err(|error| ServedFileError {
        outside: true,
        error,
    })?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    if nonblocking {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    let _ = nonblocking;
    let file = options.open(path).map_err(|error| ServedFileError {
        outside: false,
        error,
    })?;
    #[cfg(all(target_os = "linux", feature = "vds"))]
    if SERVED_FILE_ROOTS.with(|r| {
        r.get().is_some_and(|roots| {
            use std::os::unix::io::AsRawFd;
            !std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
                .is_ok_and(|real| roots.iter().any(|root| real.starts_with(root)))
        })
    }) {
        return Err(ServedFileError {
            outside: true,
            error: served_file_outside(what),
        });
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-621 の 3 回目（R3-B。見直しの single-file-containment-2）: ファイルシステムの根 `/` の直下の 1 つのファイルの
    /// ルートでも、サンドボックスで読めるようにする範囲は `/`（全体）にならない。`/./x`・`/` へのリンクの下の名前も同じ
    /// （親を解決してから比べる）
    // 理由付き allow: 試験のフィクスチャ
    #[allow(clippy::disallowed_methods)]
    #[cfg(unix)]
    #[test]
    fn single_file_scope_is_never_the_filesystem_root() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("rootlink");
        std::os::unix::fs::symlink("/", &link).unwrap();
        let via_link = link.join("veil-no-such-file.txt");
        for path in [
            "/veil-no-such-file.txt",
            "/./veil-no-such-file.txt",
            via_link.to_str().unwrap(),
        ] {
            let scope = static_route_scope(path, "sendfile");
            let resolved = std::fs::canonicalize(&scope).unwrap_or_else(|_| scope.clone());
            assert!(
                scope != Path::new("/") && resolved != Path::new("/"),
                "{path}: the sandbox scope {scope:?} is the filesystem root"
            );
        }
        // 根でないディレクトリの下はそのディレクトリ
        let file = tmp.path().join("robots.txt");
        assert_eq!(
            static_route_scope(file.to_str().unwrap(), "sendfile"),
            tmp.path()
        );
    }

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

    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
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

// B-657: VDS のスナップショットの適用で、クライアントへ返すために読むファイルを Landlock の許可の下に限る（読む所で）
#[cfg(all(test, target_os = "linux", feature = "vds"))]
// 理由付き allow: 試験のファイルを作る
#[allow(clippy::disallowed_methods)]
mod served_file_tests {
    use super::*;

    fn security(read: &[&str], write: &[&str]) -> GlobalSecurityConfig {
        let list = |l: &[&str]| {
            l.iter()
                .map(|p| format!("{p:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        toml::from_str(&format!(
            "enable_landlock = true\nlandlock_read_paths = [{}]\nlandlock_write_paths = [{}]\n",
            list(read),
            list(write)
        ))
        .unwrap()
    }

    /// 試験の木: www（許可）・cache（書き込みの許可）・secret（外）。www/link と www/page.html.gz は外を指す
    fn tree() -> (tempfile::TempDir, String) {
        let t = tempfile::tempdir().unwrap();
        let b = t.path().to_str().unwrap().to_string();
        for d in ["www", "secret", "cache"] {
            std::fs::create_dir_all(t.path().join(d)).unwrap();
        }
        std::fs::write(t.path().join("www/index.html"), "ok").unwrap();
        std::fs::write(t.path().join("www/page.html"), "p").unwrap();
        std::fs::write(t.path().join("secret/key.pem"), "key").unwrap();
        std::fs::write(t.path().join("cache/page.html"), "c").unwrap();
        std::os::unix::fs::symlink(t.path().join("secret/key.pem"), t.path().join("www/link"))
            .unwrap();
        std::os::unix::fs::symlink(
            t.path().join("secret/key.pem"),
            t.path().join("www/page.html.gz"),
        )
        .unwrap();
        (t, b)
    }

    fn open(p: &str) -> Result<(), (bool, String)> {
        open_served_file(Path::new(p), false, &|| format!("the memory file {p}"))
            .map(drop)
            .map_err(|e| (e.outside, e.error.to_string()))
    }

    /// 根（試験では漏らした列。本物は起動が 1 回だけ置く）
    fn roots(sec: &GlobalSecurityConfig, cwd: &Path) -> &'static [PathBuf] {
        Box::leak(served_file_roots_of(sec, cwd).into_boxed_slice())
    }

    #[test]
    fn served_files_must_be_below_the_landlock_paths_while_the_load_is_limited() {
        let (t, b) = tree();
        let roots = roots(
            &security(&[&format!("{b}/www"), "/usr"], &[&format!("{b}/cache")]),
            t.path(),
        );
        let outside_text = |p: &str| {
            format!(
                "the memory file {p} is outside landlock_read_paths; with Landlock enabled, a VDS snapshot \
                 may only name memory files that the workers can read"
            )
        };
        // 限られていない（ルートがローカルの設定から来る読み込み）: 開くだけ
        assert_eq!(open(&format!("{b}/secret/key.pem")), Ok(()));
        {
            let _load = ServedFileLoad::begin();
            assert_eq!(open(&format!("{b}/secret/key.pem")), Ok(()));
            limit_served_files_to(roots);
            // 許可の下（読み取り・書き込みの許可）
            assert_eq!(open(&format!("{b}/www/index.html")), Ok(()));
            assert_eq!(open(&format!("{b}/cache/page.html")), Ok(()));
            // 外。在っても無くても同じ文（ファイルを調べる前に断る）
            for p in [format!("{b}/secret/key.pem"), format!("{b}/secret/missing")] {
                assert_eq!(open(&p), Err((true, outside_text(&p))));
                let e = check_served_file(Path::new(&p), &|| format!("the memory file {p}"))
                    .unwrap_err();
                assert_eq!(e.to_string(), outside_text(&p));
            }
            // 許可の下のシンボリックリンクが外を指す（Landlock と同じく辿った先で見る）・`..` で外へ出る
            for p in [
                format!("{b}/www/link"),
                format!("{b}/www/../secret/key.pem"),
            ] {
                assert!(open(&p).is_err_and(|(outside, _)| outside), "{p}");
            }
            // 許可の下で無いファイルは、開けない誤り（根の外ではない）
            assert!(open(&format!("{b}/www/missing")).is_err_and(|(outside, _)| !outside));
            // 入れ子の守りは外さない（外側の読み込みが持つ）
            drop(ServedFileLoad::begin());
            assert!(open(&format!("{b}/secret/key.pem")).is_err_and(|(outside, _)| outside));
        }
        // 読み込みが終わったら外れる
        assert_eq!(open(&format!("{b}/secret/key.pem")), Ok(()));
        // panic でも外れる
        let r = std::panic::catch_unwind(|| {
            let _load = ServedFileLoad::begin();
            limit_served_files_to(roots);
            panic!("inside");
        });
        assert!(r.is_err());
        assert_eq!(open(&format!("{b}/secret/key.pem")), Ok(()));
        // 守りの外に残った限り（読み込みでない所の解析）は、次の読み込みが始めに外す: 限るかはその読み込みが決める
        limit_served_files_to(roots);
        {
            let _load = ServedFileLoad::begin();
            assert_eq!(open(&format!("{b}/secret/key.pem")), Ok(()));
        }
        assert_eq!(open(&format!("{b}/secret/key.pem")), Ok(()));
        // 限りはスレッドごと: 別のスレッドの読み込みには及ばない（及ぶのは、そのスレッドの読み込みが当てたオーバーレイ）
        let _load = ServedFileLoad::begin();
        limit_served_files_to(roots);
        let p = format!("{b}/secret/key.pem");
        let other = std::thread::spawn(move || open(&p)).join().unwrap();
        assert_eq!(other, Ok(()));
    }
}

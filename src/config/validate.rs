//! 設定の検証（Alt-Svc・ルート・リスナー・TLS の項目・平文の待ち受け）
//!
//! F-233 で `src/config.rs` から移した（中身は変えていない）。

use super::*;

/// 応答に付ける自分の見出し（`Server`・`Via`・`Alt-Svc`）の、読み込んだ設定の値（B-682。コールドパス）。
///
/// 読み込みは値を作るだけで、プロセス全体への反映（[`OwnHeaderSettings::commit`]）は失敗し得る段（ルートの解決・Wasm の
/// エンジンの作り直し）の後で行う（断られたリロードの値を残さない。B-185 のキャッシュの設定と同じ）。その間のルートの
/// 解決（固定応答の HTTP/1.1 の応答全体に `Server`・`Alt-Svc` を含める）には、[`OwnHeaderSettings::show_to_this_load`] で
/// このスレッドだけに見せる。
pub(super) struct OwnHeaderSettings {
    server_enabled: bool,
    server_value: String,
    via_enabled: bool,
    via_hostname: String,
    alt_svc_enabled: bool,
    alt_svc_value: String,
}

impl OwnHeaderSettings {
    /// `Alt-Svc`（HTTP/3 の広告、F-94）: HTTP/3 のリスナーがあり `[http3].alt_svc_enabled` のとき、`[http3].alt_svc` の
    /// 明示値、または HTTP/3 の最初のリスナーの UDP ポートから自動生成した値。Alt-Svc 関連キーはすべて `[http3]` に集約する。
    pub(super) fn from_config(config: &Config, listeners: &[ListenerSpec]) -> Self {
        #[cfg(feature = "http3")]
        let (alt_svc_enabled, alt_svc_value) = {
            // F-260: 広告するのは HTTP/3 の最初のリスナーの UDP ポート（同じ証明書・同じルートなので 1 個で足りる）
            let first_h3 = listeners.iter().find_map(|l| l.http3);
            let enabled = first_h3.is_some() && config.http3.alt_svc_enabled;
            let value = match (enabled, &config.http3.alt_svc, first_h3) {
                (false, _, _) => String::new(),
                (true, Some(explicit), _) => explicit.clone(),
                (true, None, Some(udp)) => {
                    crate::pool::build_alt_svc_value(&udp.to_string(), config.http3.alt_svc_ma_secs)
                }
                (true, None, None) => String::new(),
            };
            (enabled, value)
        };
        #[cfg(not(feature = "http3"))]
        let (alt_svc_enabled, alt_svc_value) = {
            let _ = listeners;
            (false, String::new())
        };
        Self {
            server_enabled: config.server.server_header_enabled,
            server_value: config.server.server_header_value.clone(),
            via_enabled: config.performance.via_header_enabled,
            via_hostname: config
                .performance
                .via_header_hostname
                .clone()
                .unwrap_or_else(|| "veil".to_string()),
            alt_svc_enabled,
            alt_svc_value,
        }
    }

    /// 読み込みの間、このスレッドの固定応答の組み立てに `Server`・`Alt-Svc` の値を見せる（落とすまで）
    pub(super) fn show_to_this_load(&self) -> crate::pool::LoadingOwnHeadersGuard {
        crate::pool::LoadingOwnHeadersGuard::new(
            self.server_enabled,
            &self.server_value,
            self.alt_svc_enabled,
            &self.alt_svc_value,
        )
    }

    /// プロセス全体へ反映する（読み込みの失敗し得る段の後）
    pub(super) fn commit(self) {
        crate::pool::init_server_header(self.server_enabled, &self.server_value);
        // Via（B-484。上流への要求に付ける値を作っておき、要求ごとに設定を読まない）
        crate::pool::init_via_header(self.via_enabled, &self.via_hostname);
        crate::pool::init_alt_svc(self.alt_svc_enabled, &self.alt_svc_value);
    }
}

/// 上流 URL のパース失敗理由を説明するメッセージ（F-170）。
///
/// `ProxyTarget::parse` は非 unix プラットフォームで `http(s)://unix:<path>` を常に
/// `None` にする（`parse_unix` が `#[cfg(not(unix))]` で `None` を返す）ため、素の
/// "invalid url" だけでは原因（UDS 非対応）が分からない。`unix:` 表記かつ非 unix
/// ビルドの場合はその旨を明示する。
pub(super) fn proxy_url_invalid_reason(url: &str) -> String {
    // B-779: 利用者名・パスワードは伏せ、長い URL は切る（この文は VDS の NACK にも出る）
    let url = &shown_url(url);
    #[cfg(not(unix))]
    {
        let rest = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"));
        if rest.is_some_and(|r| r.starts_with("unix:")) {
            return format!(
                "{} (unix domain socket backends are not supported on this platform)",
                url
            );
        }
    }
    url.to_string()
}

#[cfg(test)]
pub(super) mod proxy_url_invalid_reason_tests {
    use super::proxy_url_invalid_reason;

    #[test]
    fn plain_invalid_url_is_unchanged() {
        assert_eq!(
            proxy_url_invalid_reason("not a url"),
            "not a url".to_string()
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn unix_notation_on_non_unix_explains_platform_reason() {
        let msg = proxy_url_invalid_reason("http://unix:/run/app.sock");
        assert!(msg.contains("not supported on this platform"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_notation_on_unix_is_unchanged_since_parse_would_succeed() {
        // unix ビルドでは `unix:` 表記自体は有効なため、ここに到達するのは
        // 別の理由（空パス等）でパースに失敗した場合のみ。特別なメッセージ拡張はしない。
        let msg = proxy_url_invalid_reason("http://unix:");
        assert_eq!(msg, "http://unix:".to_string());
    }
}

/// File ルートのパスが存在するか。
///
/// F-178: FreeBSD の capability mode 中（リロード時）は絶対パスの stat ができないため、
/// 登録済み静的ルートの dirfd 相対で確かめる（登録外のルートはリロード前に拒否済み）。
///
/// 登録したディレクトリの外へ出るリンク・読めず検索だけ許すディレクトリの下のたどれないリンク（ファイルそのものが読めない
/// ものも）は、ここでは「ある」とする（先は確かめられない）。そのルートは、この検証より前に `check_capability_mode_reload` が capability mode の断りで断る
/// （B-621 の 4〜6 回目: 3 回目は「無い」として `File/directory not found` で断った）
pub(super) fn file_route_path_exists(path: &Path) -> bool {
    #[cfg(target_os = "freebsd")]
    if crate::security::capsicum::is_capability_mode() {
        return match crate::security::capsicum::stat_static(path) {
            Some(Ok(_)) => true,
            Some(Err(e)) => {
                crate::cache::resolve::is_leaves_root(&e)
                    || crate::security::capsicum::is_unreadable_on_the_way(&e)
            }
            None => false,
        };
    }
    path.exists()
}

/// `validate_config` の証明書ファイル存在チェックを省くか（F-178: FreeBSD の capability mode 中）。
pub(super) fn tls_file_check_suppressed() -> bool {
    #[cfg(target_os = "freebsd")]
    {
        crate::security::capsicum::is_capability_mode()
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        false
    }
}

impl TlsConfigSection {
    /// 証明書・秘密鍵が設定されているか（どちらか一方でも書かれていれば「設定あり」として検査する）。
    pub fn is_configured(&self) -> bool {
        !self.cert_path.is_empty() || !self.key_path.is_empty()
    }
}

/// `[tls]` を省略したときの既定値（証明書無し = TLS 無し）。
pub(super) fn default_tls_section() -> TlsConfigSection {
    toml::from_str("").expect("TlsConfigSection must deserialize from an empty table")
}

/// 平文のリスナー（`[server].listen_cleartext`・`tls = false` の `[[listener]]`）の受け入れ方（F-200・F-260）。
/// リロードで変えられる（接続ごとに `RuntimeConfig::cleartext` をリスナーの id で引く）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleartextPolicy {
    /// 平文 HTTP/1.1 を受ける
    pub allow_http: bool,
    /// h2c（prior knowledge）を受ける
    pub allow_h2c: bool,
    /// 受けた要求を https へ 301 でリダイレクトする
    pub secure_redirect: bool,
    /// リダイレクト先のポート（`redirect_to` の TLS のリスナーのポート。443 なら URL に書かない。F-260）
    pub redirect_port: u16,
}

impl Default for CleartextPolicy {
    fn default() -> Self {
        CleartextPolicy {
            allow_http: true,
            allow_h2c: true,
            secure_redirect: true,
            redirect_port: 443,
        }
    }
}

impl CleartextPolicy {
    pub(super) fn from_server(server: &ServerConfigSection) -> CleartextPolicy {
        CleartextPolicy {
            allow_http: server.allow_http,
            allow_h2c: server.allow_h2c,
            secure_redirect: server.enable_secure_redirect,
            redirect_port: 443,
        }
    }

    /// https へ返すならリダイレクト先のポート（`handle_h2c_connection` に渡す形）
    #[inline]
    pub fn redirect(&self) -> Option<u16> {
        self.secure_redirect.then_some(self.redirect_port)
    }
}

/// F-200 で削除したキーを、移行先を示すエラーにする。
pub(super) fn validate_removed_keys(server: &ServerConfigSection) -> io::Result<()> {
    let removed: [(&str, bool, &str); 6] = [
        (
            "[server].http",
            server.removed_http.is_some(),
            "use [server].listen_cleartext (HTTPS redirect is [server].enable_secure_redirect, default true)",
        ),
        (
            "[server].tls_only",
            server.removed_tls_only.is_some(),
            "[server].listen is always TLS-only now; serve plaintext on [server].listen_cleartext",
        ),
        (
            "[server].h2c_enabled",
            server.removed_h2c_enabled.is_some(),
            "use [server].listen_cleartext with allow_h2c = true (default)",
        ),
        (
            "[server].h2c_listen",
            server.removed_h2c_listen.is_some(),
            "use [server].listen_cleartext",
        ),
        (
            "[server].h2c_http1",
            server.removed_h2c_http1.is_some(),
            "use [server].listen_cleartext with allow_http = true (default)",
        ),
        (
            "[server].http3_enabled",
            server.removed_http3_enabled.is_some(),
            "use [http3].enabled",
        ),
    ];
    // F-200 で廃止したキー。エラーの文にはチケット番号を入れず、移行先を hint で示す。
    for (key, present, hint) in removed {
        if present {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} was removed: {}", key, hint),
            ));
        }
    }
    Ok(())
}

/// 待ち受けの規則（F-200・F-260）と、TLS の有無の検査（規則は `normalize_listeners` が持つ）。
pub(super) fn validate_listeners(config: &Config) -> io::Result<()> {
    normalize_listeners(config).map(|_| ())
}

/// ビルドに含まれていない feature の設定セクションが書かれていたら、無視することを警告する
/// （キーを拒否すると、同じ設定ファイルを feature の違うビルドで使えなくなる）。
pub(super) fn warn_unbuilt_sections(_config: &Config) {
    #[cfg(not(feature = "http2"))]
    if _config.http2.is_some() {
        warn!("[config] [http2] is ignored: this build does not include the http2 feature");
    }
    // B-274: ルートの client_header_timeout_secs は使えない（ヘッダを受け取るまでルートが決まらない）
    if _config.route.iter().flatten().any(|r| {
        r.security
            .as_ref()
            .is_some_and(|s| s.client_header_timeout_secs.is_some())
    }) {
        warn!(
            "[config] [route.security] client_header_timeout_secs is ignored: the route is not known until the headers arrive; request headers are bounded by the listener's idle timeout"
        );
    }
}

/// 名前空間のサンドボックスの設定のうち、veil の作りでは働かないものを止める（Linux で `enable_sandbox = true` の
/// とき。ほかの OS はサンドボックスのキーを警告して無視する）。
///
/// - `sandbox_unshare_user`: uid の対応付けを書かないので、名前空間に入った時点で root でなくなる。権限の降格が
///   黙って飛ばされ、/proc のマウントと 1024 未満の bind は失敗する。
/// - `sandbox_unshare_pid`: `unshare(CLONE_NEWPID)` を呼んだスレッドは、その後スレッドを作れない（新しい PID の
///   名前空間に入るのは fork した子だけ）。veil は起動の後でワーカーのスレッドを作る。
///
/// 以前はどちらも検証を通り、起動の途中の `unshare(2)` の EINVAL（「root か CAP_SYS_ADMIN が要る」という的外れな
/// 文）や、スレッドを作れない panic になっていた。
pub(super) fn validate_sandbox_namespaces(security: &GlobalSecurityConfig) -> io::Result<()> {
    if !cfg!(target_os = "linux") || !security.enable_sandbox {
        return Ok(());
    }
    if security.sandbox_unshare_user {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "[security] sandbox_unshare_user = true is not supported: veil does not map user IDs into a new user \
             namespace, so it would stop being root there before it can mount, bind ports below 1024 or drop \
             privileges; for a user namespace, run veil in a container or under a tool such as bubblewrap",
        ));
    }
    if security.sandbox_unshare_pid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "[security] sandbox_unshare_pid = true is not supported: a process cannot create threads after it \
             unshares its PID namespace, and veil starts its worker threads later; for a PID namespace, start \
             veil as the first process of one (a container, or `unshare --pid --fork`)",
        ));
    }
    Ok(())
}

/// 静的配信の読める範囲をパスで限るサンドボックスのうち、この OS で効くもの（設定のキーの名前）。OpenBSD の unveil・
/// macOS の Seatbelt・FreeBSD の capability mode（B-621 の 3 回目。R3-B）。FreeBSD は `cap_enter` を決めるのと同じ
/// `capsicum_capability_mode` だけを見る（`enable_capsicum` だけでは読める範囲を限らない。B-621 の 4 回目: 以前は
/// `enable_capsicum` だけの設定も断った）
fn static_file_sandbox(security: &GlobalSecurityConfig) -> Option<&'static str> {
    #[cfg(target_os = "openbsd")]
    if security.enable_unveil {
        return Some("enable_unveil = true");
    }
    #[cfg(target_os = "macos")]
    if security.enable_sandbox_macos {
        return Some("enable_sandbox_macos = true");
    }
    #[cfg(target_os = "freebsd")]
    if security.capsicum_capability_mode {
        return Some("capsicum_capability_mode = true");
    }
    let _ = security;
    None
}

/// 1 つのファイルを `sendfile` で配るルートのファイルが、ファイルシステムの根 `/` の直下にあるなら誤りの文言
/// （`sandbox` はそのときのサンドボックスの名前）。そのルートはファイルのあるディレクトリを開くので、サンドボックスが
/// 根全体を読めるようにすることになる（B-621 の 3 回目。R3-B）。ディレクトリのルート・`mode = "memory"` は対象外
// 理由付き allow: 設定の読み込みだけで呼ぶ（データプレーンの外）
#[allow(clippy::disallowed_methods)]
pub(super) fn single_file_route_in_filesystem_root(
    path: &str,
    mode: &str,
    sandbox: &str,
) -> Option<String> {
    let p = Path::new(path);
    if mode == "memory" || std::fs::metadata(p).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    if !crate::cache::root::file_root_dir_is_filesystem_root(p) {
        return None;
    }
    Some(format!(
        "File route path '{}' is a file directly in the filesystem root '/'. With {} a single-file route makes the \
         directory that holds the file readable, which here would be the whole filesystem. Move the file into a \
         directory (for example /srv/www/) and set `path` to it there, or set mode = \"memory\"",
        path, sandbox
    ))
}

/// [`single_file_route_in_filesystem_root`] を全ルートに（サンドボックスの効くときだけ）
fn validate_single_file_routes_under_sandbox(config: &Config) -> io::Result<()> {
    let Some(sandbox) = static_file_sandbox(&config.security) else {
        return Ok(());
    };
    // FreeBSD の capability mode の中（リロード）はパスを解決できない。根は登録しないので、そこへのルートはリロードの
    // 検査（起動のときに登録したルートの下か）が断る
    if tls_file_check_suppressed() {
        return Ok(());
    }
    for route in config.route.iter().flatten() {
        if let BackendConfig::File { path, mode, .. } = &route.action {
            if let Some(msg) = single_file_route_in_filesystem_root(path, mode, sandbox) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, msg));
            }
        }
    }
    Ok(())
}

/// 設定の検査。誤りの文は 1 行（B-806。File のルートのパスなど、VDS のスナップショット由来の文字列を含み得て、起動・
/// リロードのログと `veil -t` に出る）
pub(super) fn validate_config(config: &Config) -> io::Result<()> {
    validate_config_sections(config)
        .map_err(|e| io::Error::new(e.kind(), load_text(&e.to_string())))
}

fn validate_config_sections(config: &Config) -> io::Result<()> {
    validate_listeners(config)?;
    validate_blocked_ips(&config.security.blocked_ips)?;
    validate_sandbox_namespaces(&config.security)?;
    // B-822: メトリクス・管理の口の許可の一覧も、読めない項目は誤り（無効の節でも）
    validate_ip_list(
        "[prometheus] allowed_ips",
        config.prometheus.allowed_ips.entries(),
    )?;
    #[cfg(feature = "admin")]
    validate_ip_list("[admin] allowed_ips", config.admin.allowed_ips.entries())?;
    // F-391: 配れないキーを許す設定は誤り
    #[cfg(feature = "vds")]
    crate::vds::validate_runtime_keys(&config.vds.runtime_keys)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // B-322: OTLP のエクスポータは TLS を持たない（https:// を平文で送らない。F37）
    if config.opentelemetry.enabled
        && config
            .opentelemetry
            .endpoint
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "[opentelemetry] endpoint: https:// is not supported (the OTLP exporter sends plain HTTP); \
             use http:// to a local collector or sidecar",
        ));
    }

    // B-484: `Via` の received-by は token か host[:port]（RFC 9110 §7.6.3）。ヘッダの値に入るので、区切り・空白・
    // 制御文字を入れさせない
    if let Some(h) = &config.performance.via_header_hostname {
        let ok = !h.is_empty()
            && h.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~:[]".contains(&b));
        if !ok {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "[performance] via_header_hostname: {h:?} must be a token or host[:port] \
                     (letters, digits and !#$%&'*+-.^_`|~:[])"
                ),
            ));
        }
    }

    // F-220: SAN の許可リストはクライアント証明書を要求するときだけ意味がある（黙って無視しない）
    if !config.tls.client_allowed_sans.is_empty() && config.tls.client_auth == ClientAuthMode::None
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "[tls] client_allowed_sans requires client_auth = \"optional\" or \"require\"",
        ));
    }
    // F-314: `[tls] cipher_suites`・`session_resumption` を HTTP/3 にも効かせる（効かせられない一覧は拒否する）
    #[cfg(feature = "http3")]
    if config_has_http3(config) {
        h3_tls_settings(&config.tls)?;
    }

    // F-217: クライアント証明書には `client_ca` が要る（HTTP/3 も同じ検証器で確かめる。F-312）
    if config.tls.client_auth != ClientAuthMode::None && config.tls.client_ca.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "[tls] client_auth requires client_ca",
        ));
    }

    // TLS証明書ファイルの存在チェック
    //
    // F-178: capability mode 中（＝リロード時）は絶対パスの stat ができず常に「無い」と判定
    // されるため省く。リロードは TLS 設定を引き継ぐので証明書の存在は結果に影響しない
    // （証明書の差し替えは証明書のリロードのスレッドが扱う。SIGHUP・管理 API・定期の確かめ。F-136）。
    if !tls_file_check_suppressed() && config.tls.is_configured() {
        let cert_path = Path::new(&config.tls.cert_path);
        if !cert_path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("TLS certificate file not found: {}", config.tls.cert_path),
            ));
        }

        let key_path = Path::new(&config.tls.key_path);
        if !key_path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("TLS key file not found: {}", config.tls.key_path),
            ));
        }
    }

    // UDS ソケットパーミッションの妥当性チェック（F-164）
    if let Err(e) = parse_unix_socket_permissions(&config.server.unix_socket_permissions) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, e));
    }

    // F-164: HTTP/3（QUIC/UDP）は UDS に載せられない。`[server].listen` が
    // `unix:<path>` のとき `[http3].listen` が未指定だと、HTTP/3 リスナーが
    // `[server].listen` を継承して起動時に失敗するため、設定エラーとして先に弾く。
    #[cfg(feature = "http3")]
    if config.http3.enabled
        && config.http3.listen.is_none()
        && config
            .server
            .listen
            .as_deref()
            .and_then(|l| crate::listen_addr::ListenAddr::parse(l).ok())
            .map(|a| a.is_unix())
            .unwrap_or(false)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTTP/3 cannot listen on a unix socket: set [http3].listen to a host:port address \
             when [server].listen is a unix:<path> address",
        ));
    }

    // Upstream設定の妥当性チェック
    if let Some(ref upstreams) = config.upstreams {
        for (name, upstream) in upstreams {
            if upstream.servers.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Upstream '{}' has no servers configured", shown(name)),
                ));
            }

            // B-698: 1 回分のプローブで閉じられないサーキットブレーカー（成功の閾値がプローブの数より多い・プローブが 0）は
            // 誤り。v0.11.0 までは受け付け、一度開いたサーバは戻らなかった（HalfOpen の時計〈B-651〉の後も、閉じるまで
            // `open_duration_secs` の待ちを余計に重ねる）
            let cb = &upstream.circuit_breaker;
            if cb.enabled
                && (cb.half_open_probes == 0 || cb.success_threshold > cb.half_open_probes)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Upstream '{}': circuit_breaker.success_threshold ({}) must be at most \
                         circuit_breaker.half_open_probes ({}), and half_open_probes must be at least 1 \
                         (otherwise one round of probes cannot close an open breaker)",
                        shown(name),
                        cb.success_threshold,
                        cb.half_open_probes
                    ),
                ));
            }

            for entry in &upstream.servers {
                if ProxyTarget::parse(&entry.url).is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Invalid server URL in upstream '{}': {}",
                            shown(name),
                            proxy_url_invalid_reason(&entry.url)
                        ),
                    ));
                }
            }
        }
    }

    // F-192: ネイティブ L4 ハンドラの検査（登録済み・プロトコル一致・併用できない設定）。
    #[cfg(feature = "l4-handler")]
    for l4 in config.l4.iter().flatten() {
        if let Some(name) = &l4.handler {
            let proto = match l4.protocol {
                L4Protocol::Tcp => "tcp",
                L4Protocol::Udp => "udp",
            };
            match crate::api::l4::protocol_of(name) {
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("L4 listener '{}': unknown handler '{}'", l4.name, name),
                    ))
                }
                Some(p) if p != proto => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "L4 listener '{}': handler '{}' is a {} handler but protocol = \"{}\"",
                            l4.name, name, p, proto
                        ),
                    ))
                }
                Some(_) => {}
            }
            if l4.tls != L4TlsMode::None {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "L4 listener '{}': a native handler requires tls = \"none\"",
                        l4.name
                    ),
                ));
            }
            #[cfg(feature = "wasm")]
            if !l4.wasm_modules.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "L4 listener '{}': wasm_modules cannot be combined with a native handler",
                        l4.name
                    ),
                ));
            }
        }
    }

    // L4 上流の妥当性チェック（F-170: `unix:<path>` の非対応プラットフォームでの
    // 使用を明確なエラーにする）。
    #[cfg(feature = "l4-proxy")]
    for l4 in config.l4.iter().flatten() {
        #[cfg(unix)]
        for u in &l4.upstreams {
            if let Some(path) = u.addr.strip_prefix("unix:") {
                if path.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "L4 listener '{}' upstream '{}': empty unix socket path",
                            l4.name, u.addr
                        ),
                    ));
                }
            }
        }
        #[cfg(not(unix))]
        for u in &l4.upstreams {
            if u.addr.starts_with("unix:") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "L4 listener '{}' upstream '{}': unix domain socket backends are not supported on this platform",
                        l4.name, u.addr
                    ),
                ));
            }
        }
        // F-170: UDP 上流は UDS 非対応（QUIC/UDP は AF_UNIX に載らない）。
        if l4.protocol == L4Protocol::Udp {
            // B-399: Proxy-Wasm のネットワークフィルタは TCP だけで走る。UDP のリスナーに並べたものは黙って
            // 素通りしていた（送信元の許可リスト等が効かない）ので、設定の段階で断る
            #[cfg(feature = "wasm")]
            if !l4.wasm_modules.is_empty() || l4.module_configuration.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "L4 listener '{}': wasm_modules are not supported for UDP (WASM network filters run only on TCP)",
                        l4.name
                    ),
                ));
            }
            for u in &l4.upstreams {
                if u.addr.starts_with("unix:") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "L4 listener '{}' upstream '{}': unix domain socket backends are not supported for UDP",
                            l4.name, u.addr
                        ),
                    ));
                }
            }
        }
    }

    // 統合ルーティング（[[route]]）の妥当性チェック
    if let Some(ref routes) = config.route {
        for (i, route) in routes.iter().enumerate() {
            let route_name = format!("route[{}]", i);
            validate_route_config(
                route,
                &route_name,
                config.upstreams.as_ref(),
                #[cfg(feature = "wasm")]
                config.wasm.as_ref(),
            )?;
        }
    }
    validate_single_file_routes_under_sandbox(config)?;

    // WASM設定のバリデーション
    #[cfg(feature = "wasm")]
    if let Some(wasm_cfg) = &config.wasm {
        if wasm_cfg.enabled {
            wasm_cfg.validate().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("WASM config validation failed: {}", e),
                )
            })?;
        }
    }

    // B-383: `[wasm]` が無い・無効なのに `wasm_modules` を並べた L4 リスナーは断る（フィルタが黙って走らない）
    #[cfg(all(feature = "wasm", feature = "l4-proxy"))]
    if !config.wasm.as_ref().is_some_and(|w| w.enabled) {
        if let Some(l4) = config
            .l4
            .iter()
            .flatten()
            .find(|l| !l.wasm_modules.is_empty())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "L4 listener '{}' lists WASM modules but [wasm] is not enabled",
                    l4.name
                ),
            ));
        }
    }

    // L4 リスナーの WASM モジュール参照チェック（F-133）
    #[cfg(all(feature = "wasm", feature = "l4-proxy"))]
    if let Some(ref wasm_cfg) = config.wasm {
        for l4 in config.l4.iter().flatten() {
            for module_name in &l4.wasm_modules {
                if !wasm_cfg.modules.iter().any(|m| &m.name == module_name) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "L4 listener '{}' references unknown WASM module: {}",
                            l4.name, module_name
                        ),
                    ));
                }
            }

            // F-148: module_configuration のキーが wasm_modules に含まれているかチェック
            if let Some(ref module_configuration) = l4.module_configuration {
                for key in module_configuration.keys() {
                    if !l4.wasm_modules.iter().any(|m| m == key) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "L4 listener '{}' has module_configuration for module '{}' which is not listed in its wasm_modules",
                                l4.name, key
                            ),
                        ));
                    }
                }
            }
        }
    }

    Ok(())
}

/// `[security] blocked_ips` に書ける項目の数の上限
// B-780: VDS の応答の大きさのほかに上限が無かった
pub(super) const MAX_BLOCKED_IPS: usize = 1_000_000;

/// `[security] blocked_ips` の件数と全部の項目を確かめる。起動・リロード・制御プレーンの適用・`veil -t` が通る。
/// 件数の誤りの文は件数と上限だけ
fn validate_blocked_ips(list: &[String]) -> io::Result<()> {
    if list.len() > MAX_BLOCKED_IPS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "[security] blocked_ips: {} entries exceed the limit of {MAX_BLOCKED_IPS}",
                list.len()
            ),
        ));
    }
    validate_ip_list("[security] blocked_ips", list)
}

/// ルート設定の妥当性チェック
/// IP・CIDR のリストの全要素が読めるか（B-322: 読めない要素は黙って捨てていて、`allowed_ips` が全部読めないと
/// 空＝全許可になっていた。F46）。読み方は適用の側と同じ
fn validate_ip_list(what: &str, list: &[String]) -> io::Result<()> {
    super::net_policy::parse_ip_list(what, list).map(drop)
}

pub(super) fn validate_route_config(
    route: &Route,
    route_name: &str,
    upstreams: Option<&HashMap<String, UpstreamConfig>>,
    #[cfg(feature = "wasm")] wasm_config: Option<&crate::wasm::WasmConfig>,
) -> io::Result<()> {
    // B-516: 参照する upstream は `[upstreams]` に無ければ誤り（I/O の無い検査なので、ライブラリが起動の前に呼ぶ
    // `test_config_file` にも効く。組み立ての誤り〈mTLS のファイル等〉は読み込みと `veil -t` が見る）
    let known_upstream = |name: &str| upstreams.is_some_and(|u| u.contains_key(name));
    if let Some(sec) = &route.security {
        for (key, list) in [
            ("allowed_ips", &sec.allowed_ips),
            ("denied_ips", &sec.denied_ips),
            ("trusted_proxies", &sec.trusted_proxies),
        ] {
            validate_ip_list(&format!("route '{route_name}' security.{key}"), list)?;
        }
    }
    // B-422: ルートの条件の source_ip も読めない項目を断る（以前はルーターが黙って捨て、設定の全部の source_ip が
    // 読めないとルーターが IP の条件を丸ごと飛ばして、IP を絞ったルートがどのクライアントにも一致した）
    if let Some(list) = &route.conditions.source_ip {
        validate_ip_list(&format!("route '{route_name}' conditions.source_ip"), list)?;
    }
    // B-550: 疑似ヘッダ（`:method`・`:path`・`:authority`・`:scheme` 等）はどのプロトコルでもルートの照合にヘッダとして
    // 渡らないので、その名前の header 条件はどの要求にも当たらない。警告でなく誤りにする（黙って当たらない条件は
    // 気付かれない。以前は HTTP/2 の下見だけが疑似ヘッダを渡していて、下見と本番が別のルートを選び、本番のルートの
    // `[route.security]` を飛ばしていた）
    if let Some(name) = route
        .conditions
        .header
        .as_ref()
        .and_then(|h| h.keys().find(|k| k.starts_with(':')))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "route '{route_name}' conditions.header: {name:?} is a pseudo-header, which never matches; \
                 header conditions see regular request headers only (use conditions.method, conditions.path \
                 or conditions.host instead)"
            ),
        ));
    }
    // B-715: 206（部分の応答）は要求した範囲だけを持つ。保存したエントリは Range の無い要求にもそのまま返るので、全体の
    // 代わりに一部を返してしまう。読み込み（起動・リロード・`veil -t`）で断る（以前は黙って保存した）
    if route
        .cache
        .as_ref()
        .is_some_and(|c| c.cacheable_statuses.contains(&206))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{route_name}: [route.cache] cacheable_statuses contains 206; partial responses cannot be cached \
                 (a 206 holds only the requested range, and a cached entry is also served to requests without Range)"
            ),
        ));
    }
    match &route.action {
        BackendConfig::Proxy { url, .. } => {
            if ProxyTarget::parse(url).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Invalid proxy URL for route '{}': {}",
                        route_name,
                        proxy_url_invalid_reason(url)
                    ),
                ));
            }
        }
        BackendConfig::ProxyUpstream { upstream, .. } => {
            if upstream.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Empty upstream name for route '{}'", route_name),
                ));
            }
            if !known_upstream(upstream) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Unknown upstream '{}' for route '{}' (no such entry in [upstreams])",
                        shown(upstream),
                        route_name
                    ),
                ));
            }
        }
        BackendConfig::File { path, mode, .. } => {
            // B-657: ルートが VDS のスナップショットから来る読み込みでは、memory のルートの Landlock の許可の外は、在るかを
            // 調べる前に断る（在る・無いで文を変えない。`config::check_served_file`。限られていなければ何もしない）
            if mode.as_str() == "memory" {
                super::check_served_file(Path::new(path), &|| format!("the memory file {path}"))
                    .map_err(|e| {
                        io::Error::new(e.kind(), format!("route '{}': {}", route_name, e))
                    })?;
            }
            if !file_route_path_exists(Path::new(path)) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "File/directory not found for route '{}': {}",
                        route_name, path
                    ),
                ));
            }

            if !["sendfile", "memory", ""].contains(&mode.as_str()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Invalid mode for route '{}': {} (expected 'sendfile' or 'memory')",
                        route_name,
                        shown(mode)
                    ),
                ));
            }
        }
        BackendConfig::Respond { .. } => {}
        #[cfg(feature = "handler")]
        BackendConfig::Handler { handler } => {
            if crate::api::handler::lookup(handler).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Unknown handler '{}' for route '{}' (register it with #[veil::route] or App::route)",
                        shown(handler),
                        route_name
                    ),
                ));
            }
        }
        BackendConfig::Redirect {
            redirect_url,
            redirect_status,
            ..
        } => {
            if redirect_url.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Empty redirect_url for route '{}'", route_name),
                ));
            }
            if !matches!(*redirect_status, 301 | 302 | 303 | 307 | 308) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Invalid redirect_status for route '{}': {} (expected 301, 302, 303, 307, or 308)", route_name, redirect_status)
                ));
            }
        }
    }

    // B-516: `[route.traffic] split` の分割先の upstream も `[upstreams]` に無ければ誤り（重みが 0 の分割先も）
    if let Some(t) = &route.traffic {
        for (i, e) in t.split.iter().enumerate() {
            if let Some(u) = e.upstream.as_deref().filter(|u| !known_upstream(u)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Unknown upstream '{}' in [route.traffic] split[{}] for route '{}' (no such entry in [upstreams])",
                        shown(u),
                        i,
                        route_name
                    ),
                ));
            }
        }
    }

    // B-383: `[wasm]` が無い・無効なのにモジュールを並べたルートは断る（エンジンが無くフィルタが黙って走らない）
    #[cfg(feature = "wasm")]
    if route.modules.as_ref().is_some_and(|m| !m.is_empty())
        && !wasm_config.is_some_and(|w| w.enabled)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Route '{}' lists WASM modules but [wasm] is not enabled",
                route_name
            ),
        ));
    }

    // WASMモジュールの参照チェック（route直下のmodulesを使用）
    #[cfg(feature = "wasm")]
    if let Some(wasm_cfg) = wasm_config {
        if let Some(ref modules) = route.modules {
            for module_name in modules {
                if !wasm_cfg.modules.iter().any(|m| &m.name == module_name) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Route '{}' references unknown WASM module: {}",
                            route_name,
                            shown(module_name)
                        ),
                    ));
                }
            }
        }
    }

    // F-148: module_configuration のキーが route.modules に含まれているかチェック
    // （modules に無いモジュールへ設定を書いても絶対に適用されないため、設定ミスとして拒否）。
    #[cfg(feature = "wasm")]
    if let Some(ref module_configuration) = route.module_configuration {
        let modules = route.modules.as_deref().unwrap_or(&[]);
        for key in module_configuration.keys() {
            if !modules.iter().any(|m| m == key) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Route '{}' has module_configuration for module '{}' which is not listed in its modules",
                        route_name,
                        shown(key)
                    ),
                ));
            }
        }
    }

    Ok(())
}

/// `route.modules` + `route.module_configuration` から `resolved_modules` を構築する
/// （F-148、設定ロード時のみ実行するコールドパス。合成結果は `Arc` で共有し、
/// `load_backend`（リクエストごとに呼ばれる、B-64）は clone のみで済ませる）。
///
/// - `wasm` feature 無効ビルドではモジュール定義（`WasmConfig`）自体が存在しないため、
///   `route.module_configuration` の上書きは適用できず、名前のみの `ModuleRef` を作る
///   （既存の「モジュール名だけ持ち回る」挙動と 1 バイトも変わらない）。
/// - `wasm` feature 有効ビルドでは `[[wasm.modules]]` の `configuration` を base、
///   `route.module_configuration[name]` を override として `PluginConfiguration::merge_over`
///   で合成し、`to_bytes()`（TOML→JSON エンコード、コールドパス専用）した結果を持つ。
pub(super) fn resolve_route_modules(
    route: &mut Route,
    #[cfg(feature = "wasm")] wasm_config: Option<&crate::wasm::WasmConfig>,
    #[cfg(feature = "wasm")] residents: &mut crate::wasm::ResidentSetBuilder,
) {
    let Some(names) = route.modules.clone() else {
        route.resolved_modules = None;
        return;
    };

    // B-562・B-563・B-564: ルートのどれかのモジュールが読める属性の群（要求の経路はほかの群の値を作らない）
    #[cfg(feature = "wasm")]
    let mut attrs = 0u8;
    #[cfg(feature = "wasm")]
    let resolved: Vec<ModuleRef> = names
        .iter()
        .map(|name| {
            let def = wasm_config.and_then(|w| w.modules.iter().find(|m| &m.name == name));
            if let Some(def) = def {
                attrs |= def.capabilities.attr_groups();
            }
            let base = def.map(|m| &m.configuration);
            let over = route
                .module_configuration
                .as_ref()
                .and_then(|mc| mc.get(name));
            match PluginConfiguration::merge_over(base, over) {
                // F-425: `instance_reuse` のモジュールは、同じ中身の設定を 1 つの `Arc` に揃える
                Some(cfg) => ModuleRef::new(
                    name.clone(),
                    Some(if crate::wasm::mutant(71) {
                        cfg.to_bytes()
                    } else {
                        residents.share(name, cfg.to_bytes())
                    }),
                ),
                None => ModuleRef::from_name(name),
            }
        })
        .collect();
    #[cfg(feature = "wasm")]
    let resolved = ModuleList::with_attrs(resolved, attrs);

    #[cfg(not(feature = "wasm"))]
    let resolved = ModuleList::new(names.iter().map(|n| ModuleRef::from_name(n)).collect());

    route.resolved_modules = Some(Arc::new(resolved));
}

// B-383: `[wasm]` が無い・無効なのにモジュールを並べたルートは断る
// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "wasm", feature = "http2"))]
mod b383_tests {
    use super::*;

    fn config(extra: &str) -> Config {
        toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n{extra}"
        ))
        .unwrap()
    }

    const ROUTE: &str = "[[route]]\nmodules = [\"m\"]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"ok\"\n";

    #[test]
    fn route_modules_require_enabled_wasm() {
        let e = validate_config(&config(ROUTE)).unwrap_err();
        assert!(
            e.to_string()
                .contains("lists WASM modules but [wasm] is not enabled"),
            "{e}"
        );
        let disabled = format!(
            "[wasm]\nenabled = false\n[[wasm.modules]]\nname = \"m\"\npath = \"/nonexistent.wasm\"\n{ROUTE}"
        );
        let e = validate_config(&config(&disabled)).unwrap_err();
        assert!(
            e.to_string()
                .contains("lists WASM modules but [wasm] is not enabled"),
            "{e}"
        );
        // モジュールを並べないルートは [wasm] が無くても通る
        validate_config(&config(&ROUTE.replace("modules = [\"m\"]\n", ""))).unwrap();
    }

    // B-399: UDP の L4 リスナーには WASM のネットワークフィルタを並べられない（TCP だけで走る）
    #[cfg(feature = "l4-proxy")]
    #[test]
    fn udp_l4_rejects_wasm_modules() {
        let l4 = |extra: &str| {
            format!(
                "[[l4]]\nname = \"dns\"\nlisten = \"127.0.0.1:15353\"\nprotocol = \"udp\"\n{extra}[[l4.upstreams]]\naddr = \"127.0.0.1:53\"\n"
            )
        };
        validate_config(&config(&l4(""))).unwrap();
        let e = validate_config(&config(&l4("wasm_modules = [\"m\"]\n"))).unwrap_err();
        assert!(
            e.to_string()
                .contains("wasm_modules are not supported for UDP"),
            "{e}"
        );
    }
}

// B-562・B-563・B-564: ルートのモジュールの並びは、どれかのモジュールが `allowed_properties` で読める属性の群を持つ。群は
// 設定を読み込むたびにその設定の `[wasm]` から求めて新しいルートの並びに置く（リロードは新しい並びに入れ替えるので、
// `allowed_properties` を変えたリロードは、リロードの後の要求から効く）
#[cfg(all(test, feature = "wasm"))]
mod attr_group_tests {
    use super::*;
    use crate::wasm::attr_group::{ALL, DESTINATION, DETAILS, SIZES, SOURCE};

    /// `m1`・`m2` の `allowed_properties` を置いた設定の、ルート `[m1]`・`[m2]`・`[m1, m2]`・`[未定義]` の群
    fn groups(m1: &str, m2: &str) -> Vec<u8> {
        let mut text = format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [wasm]\nenabled = true\n\
             [[wasm.modules]]\nname = \"m1\"\npath = \"m1.wasm\"\n\
             [wasm.modules.capabilities]\nallowed_properties = {m1}\n\
             [[wasm.modules]]\nname = \"m2\"\npath = \"m2.wasm\"\n\
             [wasm.modules.capabilities]\nallowed_properties = {m2}\n"
        );
        for modules in [r#"["m1"]"#, r#"["m2"]"#, r#"["m1", "m2"]"#, r#"["other"]"#] {
            text.push_str(&format!(
                "[[route]]\nmodules = {modules}\n[route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"ok\"\n"
            ));
        }
        let mut config: Config = toml::from_str(&text).unwrap();
        let wasm = config.wasm.as_ref();
        let mut residents = crate::wasm::ResidentSetBuilder::new(wasm, None);
        config
            .route
            .as_mut()
            .unwrap()
            .iter_mut()
            .map(|route| {
                resolve_route_modules(route, wasm, &mut residents);
                route.resolved_modules.as_ref().unwrap().attrs()
            })
            .collect()
    }

    #[test]
    fn route_modules_carry_the_groups_their_modules_may_read() {
        // 既定（空）はどの群も作らない
        assert_eq!(groups("[]", "[]"), [0, 0, 0, 0]);
        // 群の無いプロパティだけを許すモジュールも作らない
        assert_eq!(
            groups(r#"["request.path", "plugin_data.*"]"#, "[]"),
            [0, 0, 0, 0]
        );
        // `"*"` は全部。並びはどれかのモジュールが読める群の和
        assert_eq!(groups("[]", r#"["*"]"#), [0, ALL, ALL, 0]);
        // 接頭辞と完全一致
        assert_eq!(
            groups(
                r#"["source.*"]"#,
                r#"["request.size", "response.code_details"]"#
            ),
            [SOURCE, SIZES | DETAILS, SOURCE | SIZES | DETAILS, 0]
        );
        assert_eq!(
            groups(
                r#"["destination.port"]"#,
                r#"["request.*", "plugin_data.*"]"#
            ),
            [DESTINATION, SIZES, DESTINATION | SIZES, 0]
        );
        // 設定を読み直すと（リロード）、同じルートの並びは新しい設定の群を持つ
        assert_eq!(groups(r#"["source.address"]"#, "[]")[0], SOURCE);
        assert_eq!(groups(r#"["response.*"]"#, "[]")[0], DETAILS);
    }
}

// B-422: ルートの条件の source_ip の読めない項目は設定の誤り（以前はルーターが黙って捨て、全部が読めないと IP の
// 条件が丸ごと外れた）
// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
mod b422_tests {
    use super::*;

    #[test]
    fn route_source_ip_entries_must_parse() {
        let cfg = |ips: &str| -> Config {
            toml::from_str(&format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
                 [[route]]\n[route.conditions]\npath = \"/admin/*\"\nsource_ip = {ips}\n\
                 [route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"ok\"\n"
            ))
            .unwrap()
        };
        validate_config(&cfg(r#"["10.0.0.0/8", "192.0.2.1", "2001:db8::/32"]"#)).unwrap();
        for bad in [
            r#"["192.168.1.*"]"#,
            r#"["10.0.0.0/40"]"#,
            r#"["example.com"]"#,
        ] {
            let e = validate_config(&cfg(bad)).unwrap_err();
            assert!(e.to_string().contains("conditions.source_ip"), "{bad}: {e}");
        }
    }
}

// B-781: 読み手で解釈が割れる書き方は、どの IP の一覧でも読み込みの誤り。誤りの文は値を写さず、何番目の項目かを言う
// 平文のリスナーの設定で組むので http2 feature が要る
#[cfg(all(test, feature = "http2"))]
mod b781_tests {
    use super::*;

    fn cfg(security: &str, conditions: &str, route_security: &str) -> Config {
        toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [security]\n{security}\n\
             [[route]]\n[route.conditions]\npath = \"/*\"\n{conditions}\n\
             [route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"ok\"\n\
             [route.security]\n{route_security}\n"
        ))
        .unwrap()
    }

    #[test]
    fn b822_metrics_and_admin_allowed_ips_entries_are_validated() {
        let tables: &[&str] = if cfg!(feature = "admin") {
            &["prometheus", "admin"]
        } else {
            &["prometheus"]
        };
        for table in tables {
            let with = |list: &str| {
                let mut config = cfg("", "", "");
                let ips: AllowedIps =
                    toml::from_str::<HashMap<String, AllowedIps>>(&format!("allowed_ips = {list}"))
                        .unwrap()
                        .remove("allowed_ips")
                        .unwrap();
                match *table {
                    "prometheus" => config.prometheus.allowed_ips = ips,
                    #[cfg(feature = "admin")]
                    _ => config.admin.allowed_ips = ips,
                    #[cfg(not(feature = "admin"))]
                    _ => unreachable!(),
                }
                validate_config(&config)
            };
            with(r#"[]"#).unwrap();
            with(r#"["10.0.0.0/8", " 192.0.2.1 ", "2001:db8::/32", "::ffff:10.0.0.0/104"]"#)
                .unwrap();
            for bad in [
                "not-an-ip",
                "10.0.0.0/33",
                "10.0.0.0/08",
                "2001:db8::/129",
                "10.0.0.0 /8",
                "",
                "10.0.0.0/+8",
                "010.0.0.1",
                "fe80::1%eth0",
            ] {
                let e = with(&format!(r#"["192.0.2.1", "{bad}"]"#))
                    .expect_err(bad)
                    .to_string();
                let want = format!(
                    "[{table}] allowed_ips: invalid IP address or CIDR range at entry 2 \
                     (plain decimal octets and prefix length; no leading zeros or signs)"
                );
                assert_eq!(e, want, "{bad:?}");
            }
        }
    }

    #[test]
    fn b822_allowed_ips_matches_ipv4_mapped_clients() {
        let list = |entries: &[&str]| {
            AllowedIps::from(entries.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        for entries in [
            &["127.0.0.1"][..],
            &[" 127.0.0.0/8 "],
            &["::ffff:127.0.0.1"],
            &["::ffff:127.0.0.0/104"],
            &["::ffff:0:0/96"],
        ] {
            let allowed = list(entries);
            assert!(allowed.allows("127.0.0.1"), "{entries:?}");
            assert!(allowed.allows("::ffff:127.0.0.1"), "{entries:?}");
        }
        assert!(!list(&["127.0.0.1"]).allows("::ffff:127.0.0.2"));
        // /96 より短い IPv6 の項目は、射影の接続元（IPv4 のクライアント）に当たらない
        for entries in [&["::/0"][..], &["::/80"]] {
            assert!(!list(entries).allows("::ffff:127.0.0.1"), "{entries:?}");
        }
        // 空の一覧は loopback だけ
        let empty = list(&[]);
        assert!(empty.allows("::1") && empty.allows("::ffff:127.0.0.1"));
        assert!(!empty.allows("192.0.2.1"));
    }

    // 閉じる側の境界（検査を通らない経路でも、読めない項目が許可を広げない）
    #[test]
    fn b822_allowed_ips_closed_side_boundaries() {
        let check = |entries: &[&str], allowed: &[&str], denied: &[&str]| {
            let list = AllowedIps::from(entries.iter().map(|s| s.to_string()).collect::<Vec<_>>());
            for ip in allowed {
                assert!(list.allows(ip), "{entries:?} must allow {ip:?}");
            }
            for ip in denied {
                assert!(!list.allows(ip), "{entries:?} must deny {ip:?}");
            }
        };
        // 読めない項目だけの一覧は、空の一覧（loopback）の扱いにならない
        check(&["bogus"], &[], &["127.0.0.1", "::1"]);
        check(
            &["bogus", "10.0.0.0/8"],
            &["10.0.0.1"],
            &["127.0.0.1", "192.0.2.1"],
        );
        check(&["0.0.0.0/0", "::/0"], &[], &["", "not-an-ip"]);
        check(&["0.0.0.0/0"], &[], &["2001:db8::1"]);
        check(&["::/0"], &[], &["192.0.2.1"]);
        check(
            &["::ffff:10.0.0.0/104"],
            &["10.1.2.3", "::ffff:10.1.2.3"],
            &["11.0.0.1", "::ffff:11.0.0.1"],
        );
        // IPv4 互換の表記は IPv6 の項目のまま
        check(&["::192.0.2.1"], &[], &["192.0.2.1"]);
    }

    #[test]
    fn b780_blocked_ips_entry_limit() {
        let mut config = cfg("", "", "");
        config.security.blocked_ips = vec!["192.0.2.1".to_string(); MAX_BLOCKED_IPS];
        validate_config(&config).unwrap();
        config.security.blocked_ips.push("192.0.2.1".to_string());
        let e = validate_config(&config).expect_err("over the limit");
        assert_eq!(
            e.to_string(),
            "[security] blocked_ips: 1000001 entries exceed the limit of 1000000"
        );
    }

    #[test]
    fn every_ip_list_rejects_ambiguous_entries_without_echoing_them() {
        // 直す前は 10 進の 10.231.7.9 として読めていた（`blocked_ips` 以外は効いていた）
        for bad in ["010.231.7.9", "+10.231.7.9", "10.231.7.9/255"] {
            let list = format!("[\"192.0.2.1\", \"{bad}\"]");
            for (what, config) in [
                (
                    "[security] blocked_ips",
                    cfg(&format!("blocked_ips = {list}"), "", ""),
                ),
                (
                    "route 'route[0]' conditions.source_ip",
                    cfg("", &format!("source_ip = {list}"), ""),
                ),
                (
                    "route 'route[0]' security.allowed_ips",
                    cfg("", "", &format!("allowed_ips = {list}")),
                ),
                (
                    "route 'route[0]' security.denied_ips",
                    cfg("", "", &format!("denied_ips = {list}")),
                ),
                (
                    "route 'route[0]' security.trusted_proxies",
                    cfg("", "", &format!("trusted_proxies = {list}")),
                ),
            ] {
                let e = validate_config(&config).expect_err(what).to_string();
                assert_eq!(
                    e,
                    format!(
                        "{what}: invalid IP address or CIDR range at entry 2 \
                         (plain decimal octets and prefix length; no leading zeros or signs)"
                    ),
                    "{bad}"
                );
            }
        }
        // 対照: 読める書き方は通る
        let ok = "[\"192.0.2.1\", \" ::ffff:10.0.0.0/104 \"]";
        validate_config(&cfg(
            &format!("blocked_ips = {ok}"),
            &format!("source_ip = {ok}"),
            &format!("allowed_ips = {ok}\ndenied_ips = {ok}\ntrusted_proxies = {ok}"),
        ))
        .unwrap();
    }
}

// B-550: 疑似ヘッダの名前の header 条件は設定の誤り（どの要求にも当たらない）
// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
mod b550_tests {
    use super::*;

    fn cfg(header: &str) -> Config {
        toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [[route]]\n[route.conditions]\npath = \"/api/*\"\n[route.conditions.header]\n{header}\n\
             [route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"ok\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn pseudo_header_names_in_header_conditions_are_rejected() {
        validate_config(&cfg("\"X-Version\" = \"v2\"")).unwrap();
        for name in [":method", ":path", ":authority", ":scheme", ":protocol"] {
            let e = validate_config(&cfg(&format!("\"X-Version\" = \"v2\"\n\"{name}\" = \"*\"")))
                .unwrap_err();
            let msg = e.to_string();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{msg}");
            assert!(msg.contains("route[0]"), "{msg}");
            assert!(msg.contains(&format!("\"{name}\"")), "{msg}");
            assert!(msg.contains("pseudo-header"), "{msg}");
        }
    }
}

// B-512: 働かない名前空間の設定は検証で止める（Linux で enable_sandbox = true のとき）
// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
mod sandbox_namespace_tests {
    use super::*;

    fn cfg(security: &str) -> Config {
        toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [security]\n{security}\n\
             [[route]]\n[route.conditions]\npath = \"/*\"\n\
             [route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"ok\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn default_namespaces_pass() {
        validate_config(&cfg("enable_sandbox = true")).unwrap();
        validate_config(&cfg("enable_sandbox = true\nsandbox_unshare_net = true")).unwrap();
    }

    // サンドボックスが無効なら、キーは使われないので止めない
    #[test]
    fn unused_keys_pass_when_the_sandbox_is_disabled() {
        validate_config(&cfg(
            "enable_sandbox = false\nsandbox_unshare_user = true\nsandbox_unshare_pid = true",
        ))
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn user_and_pid_namespaces_are_rejected() {
        for (key, word) in [
            ("sandbox_unshare_user", "user namespace"),
            ("sandbox_unshare_pid", "PID namespace"),
        ] {
            let e =
                validate_config(&cfg(&format!("enable_sandbox = true\n{key} = true"))).unwrap_err();
            let msg = e.to_string();
            assert!(
                msg.contains(&format!("[security] {key} = true is not supported")),
                "{msg}"
            );
            assert!(msg.contains(word), "{msg}");
        }
    }

    // Linux 以外はサンドボックスのキーを警告して無視するので、検証では止めない
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn user_and_pid_namespaces_are_ignored_off_linux() {
        validate_config(&cfg(
            "enable_sandbox = true\nsandbox_unshare_user = true\nsandbox_unshare_pid = true",
        ))
        .unwrap();
    }
}

// B-516: ルートが参照する upstream・ハンドラが無い設定は検査の誤り（I/O の無い検査。`veil -t` とライブラリの起動前の
// 検査にも効く。以前は空の名前だけを見ていて、要求は黙って次のルートへ流れた）
// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
mod b516_tests {
    use super::*;

    fn config(extra: &str) -> Config {
        toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [upstreams.\"real-pool\"]\nservers = [\"http://127.0.0.1:1\"]\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn route_upstream_must_exist() {
        let route = |name: &str| {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/api/*\"\n\
                 [route.action]\ntype = \"Proxy\"\nupstream = \"{name}\"\n"
            )
        };
        validate_config(&config(&route("real-pool"))).unwrap();
        let e = validate_config(&config(&route("real-pooll"))).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("'real-pooll'"), "{msg}");
        assert!(msg.contains("route[0]"), "{msg}");
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn split_upstream_must_exist() {
        let route = |name: &str, weight: u32| {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"Proxy\"\nupstream = \"real-pool\"\n\
                 [route.traffic]\nsplit = [{{ upstream = \"real-pool\", weight = 9 }}, \
                 {{ upstream = \"{name}\", weight = {weight} }}]\n"
            )
        };
        validate_config(&config(&route("real-pool", 1))).unwrap();
        for weight in [1, 0] {
            let e = validate_config(&config(&route("canary", weight))).unwrap_err();
            let msg = e.to_string();
            assert!(msg.contains("'canary'"), "{msg}");
            assert!(msg.contains("split[1]"), "{msg}");
            assert!(msg.contains("route[0]"), "{msg}");
        }
        // url の分割先は名前を引かない
        let by_url = "[[route]]\n[route.conditions]\npath = \"/\"\n\
             [route.action]\ntype = \"Proxy\"\nupstream = \"real-pool\"\n\
             [route.traffic]\nsplit = [{ url = \"http://127.0.0.1:2\", weight = 1 }]\n";
        validate_config(&config(by_url)).unwrap();
    }

    #[cfg(feature = "handler")]
    #[test]
    fn route_handler_must_be_registered() {
        let e = validate_config(&config(
            "[[route]]\n[route.conditions]\npath = \"/h\"\n\
             [route.action]\ntype = \"Handler\"\nhandler = \"b516-not-registered\"\n",
        ))
        .unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("'b516-not-registered'"), "{msg}");
        assert!(msg.contains("route[0]"), "{msg}");
    }
}

/// B-621 の 3 回目（R3-B。見直しの single-file-containment-2）: unveil・Seatbelt・Capsicum のあるとき、ファイルシステムの
/// 根 `/` の直下のファイルを `sendfile` で配る 1 つのファイルのルートは設定の誤り（そのルートはファイルのあるディレクトリを
/// 読めるようにする。根なら全体）。`/./x`・`/` へのリンクの下の名前も同じ（親を解決して比べる）。ディレクトリのルート・
/// `mode = "memory"`・根でないディレクトリのファイルは対象外。サンドボックスの無いときは何も変わらない（どの OS でも、
/// 効かない OS のキーは見ない）
#[cfg(all(test, unix))]
#[allow(clippy::disallowed_methods)] // 理由: 試験のフィクスチャ
mod r3b_single_file_root_tests {
    use super::*;

    #[test]
    fn single_file_route_directly_in_the_filesystem_root_is_an_error_under_a_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("rootlink");
        std::os::unix::fs::symlink("/", &link).unwrap();
        let via_link = link.join("veil-no-such-file.txt");
        for path in [
            "/veil-no-such-file.txt",
            "/./veil-no-such-file.txt",
            via_link.to_str().unwrap(),
        ] {
            let msg =
                single_file_route_in_filesystem_root(path, "sendfile", "enable_unveil = true")
                    .unwrap_or_else(|| panic!("{path}: want a configuration error"));
            assert!(
                msg.contains("filesystem root") && msg.contains("mode = \"memory\""),
                "{msg}"
            );
            assert!(single_file_route_in_filesystem_root(path, "", "x").is_some());
            assert!(single_file_route_in_filesystem_root(path, "memory", "x").is_none());
        }
        // 根でないディレクトリのファイル・ディレクトリのルート
        let file = tmp.path().join("robots.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(
            single_file_route_in_filesystem_root(file.to_str().unwrap(), "sendfile", "x").is_none()
        );
        assert!(single_file_route_in_filesystem_root("/", "sendfile", "x").is_none());
        // サンドボックスの無いとき（既定の [security]）は全ルートを見ない
        let config: Config = toml::from_str(
            r#"
            [server]
            listen_cleartext = "127.0.0.1:18080"
            enable_secure_redirect = false
            [[route]]
            [route.conditions]
            path = "/robots.txt"
            [route.action]
            type = "File"
            path = "/veil-no-such-file.txt"
            "#,
        )
        .unwrap();
        assert!(static_file_sandbox(&config.security).is_none());
        assert!(validate_single_file_routes_under_sandbox(&config).is_ok());
    }

    /// B-621 の 4 回目（R4-5）: FreeBSD で読める範囲を限るのは capability mode（`capsicum_capability_mode`。`cap_enter`
    /// を決めるのと同じキー）だけ。`enable_capsicum` だけの設定は、根の直下の 1 つのファイルのルートを断らない
    #[test]
    fn only_capability_mode_limits_static_files_on_freebsd() {
        let parse = |security: &str| -> Config {
            toml::from_str(&format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
                 [security]\n{security}\n[[route]]\n[route.conditions]\npath = \"/robots.txt\"\n\
                 [route.action]\ntype = \"File\"\npath = \"/veil-no-such-file.txt\"\n"
            ))
            .unwrap()
        };
        let capsicum_only = parse("enable_capsicum = true");
        assert!(static_file_sandbox(&capsicum_only.security).is_none());
        assert!(validate_single_file_routes_under_sandbox(&capsicum_only).is_ok());
        let capability_mode = parse("enable_capsicum = true\ncapsicum_capability_mode = true");
        let got = static_file_sandbox(&capability_mode.security);
        if cfg!(target_os = "freebsd") {
            assert_eq!(got, Some("capsicum_capability_mode = true"));
            let err = validate_single_file_routes_under_sandbox(&capability_mode).unwrap_err();
            assert!(
                err.to_string().contains("capsicum_capability_mode = true"),
                "{err}"
            );
        } else {
            assert!(got.is_none());
        }
    }
}

// B-698: 1 回分のプローブで閉じられないサーキットブレーカーの値は断る（無効なブレーカーの値は見ない）。全部の OS で回る
// （自己完結型 E2E は SIGHUP のリロードも見るので Unix だけ）
// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
mod b698_tests {
    use super::*;

    fn config(breaker: &str) -> Config {
        toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [upstreams.\"b698\"]\nservers = [\"http://127.0.0.1:1\"]\ncircuit_breaker = {{ {breaker} }}\n"
        ))
        .unwrap()
    }

    #[test]
    fn breaker_that_one_round_of_probes_cannot_close_is_refused() {
        for bad in [
            "enabled = true, half_open_probes = 1, success_threshold = 2",
            "enabled = true, half_open_probes = 0, success_threshold = 0",
        ] {
            let e = validate_config(&config(bad)).unwrap_err().to_string();
            assert!(
                e.contains("must be at most circuit_breaker.half_open_probes")
                    && e.contains("'b698'"),
                "{bad}: {e}"
            );
        }
        for good in [
            "enabled = true, half_open_probes = 2, success_threshold = 2",
            "enabled = true, half_open_probes = 3, success_threshold = 1",
            "enabled = false, half_open_probes = 1, success_threshold = 5",
        ] {
            validate_config(&config(good)).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
    }
}

// B-715: `cacheable_statuses` に 206 を並べた設定は検査の誤り（I/O の無い検査。起動・リロード・`veil -t`・ライブラリの
// 起動前の検査が同じ文を返す）
// 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
#[cfg(all(test, feature = "http2"))]
mod b715_tests {
    use super::*;

    fn config(statuses: &str) -> Config {
        toml::from_str(&format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"Respond\"\nstatus = 200\n\
             body = \"ok\"\n[route.cache]\nenabled = true\ncacheable_statuses = {statuses}\n"
        ))
        .unwrap()
    }

    #[test]
    fn cacheable_statuses_reject_206() {
        let e = validate_config(&config("[200, 206]")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            e.to_string(),
            "route[0]: [route.cache] cacheable_statuses contains 206; partial responses cannot be cached \
             (a 206 holds only the requested range, and a cached entry is also served to requests without Range)"
        );
        validate_config(&config("[200, 301, 302, 304]")).unwrap();
        validate_config(&config("[200, 203, 204, 300, 404, 410]")).unwrap();
    }
}

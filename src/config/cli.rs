//! コマンドライン引数・HTTP から HTTPS へのリダイレクト
//!
//! F-233 で `src/config.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// コマンドライン引数パース
// ====================

// ====================
// HTTP to HTTPS リダイレクトハンドラー
// ====================
//
// HTTPアクセスをHTTPSにリダイレクトするための軽量ハンドラー。
// セキュリティ上の理由から、HTTPではリダイレクトのみを行い、
// コンテンツは一切配信しません。
//
// 301 Moved Permanently を使用することで、ブラウザがリダイレクト先を
// キャッシュし、以降のアクセスでは直接HTTPSに接続します。

// HTTP_301_REDIRECT_TEMPLATE, HTTP_301_REDIRECT_SUFFIX は
// crate::constants モジュールに移動しました

/// HTTPS へのリダイレクト先 URL（F-200）。`port` はリダイレクト先の TLS のリスナーのポート（443 なら省略。F-260）。
pub fn https_redirect_url(host: &str, path: &str, port: u16) -> String {
    // Host からポートを外す（`[v6]:port` は `]` まで残す）
    let host = match host.find(']') {
        Some(i) if host.starts_with('[') => &host[..=i],
        _ => host.split(':').next().unwrap_or(host),
    };
    let host = if host.is_empty() { "localhost" } else { host };
    let path = if path.starts_with('/') { path } else { "/" };
    if port == 443 {
        format!("https://{}{}", host, path)
    } else {
        format!("https://{}:{}{}", host, port, path)
    }
}

/// 平文リスナー（`listen_cleartext`、`enable_secure_redirect = true`）の HTTP/1.1 を https へ 301 で返す。
///
/// `initial` はプロトコル検出で既に読んだ先頭バイト列。要求ヘッダが揃うまで（4KiB まで）読み足す。
/// `port` はリダイレクト先の TLS のリスナーのポート（F-260）。`client_ip` はアクセスログ用（B-591）。
pub async fn handle_http_redirect(
    mut stream: TcpStream,
    initial: Vec<u8>,
    port: u16,
    client_ip: &str,
) {
    let start = crate::logging::request_start_instant();
    let mut buffer = initial;
    while !buffer.windows(4).any(|w| w == b"\r\n\r\n") && buffer.len() < 4096 {
        let read_result = timeout(Duration::from_secs(5), stream.read(vec![0u8; 4096])).await;
        match read_result {
            Ok((Ok(n), buf)) if n > 0 => buffer.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = Request::new(&mut headers);
    // 見出しの長さ（読み終えていなければ `None`。B-599: 後ろに未読のバイトが続き得るかを見る）
    let (path, head_len) = match req.parse(&buffer) {
        Ok(Status::Complete(n)) => (req.path.unwrap_or("/"), Some(n)),
        Ok(Status::Partial) => (req.path.unwrap_or("/"), None),
        Err(_) => ("/", None),
    };
    let host = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("Host"))
        .map(|h| std::str::from_utf8(h.value).unwrap_or(""))
        .unwrap_or("");
    let redirect_url = https_redirect_url(host, path, port);

    // 301レスポンスを構築
    let mut response = Vec::with_capacity(
        HTTP_301_REDIRECT_TEMPLATE.len() + redirect_url.len() + HTTP_301_REDIRECT_SUFFIX.len(),
    );
    response.extend_from_slice(HTTP_301_REDIRECT_TEMPLATE);
    response.extend_from_slice(redirect_url.as_bytes());
    response.extend_from_slice(HTTP_301_REDIRECT_SUFFIX);

    // レスポンスを送信
    let _ = timeout(Duration::from_secs(5), stream.write_all(response)).await;

    // B-591: アクセスログ・メトリクスに記録する（HTTP/2 の平文の 301 と同じ項目。以前は記録しなかった）。
    // 平文の要求ごとに通る経路なので、足すのはこの 1 回の呼び出しだけ（User-Agent は出力先があるときだけ探す）
    let ua: &[u8] = if crate::logging::access_outputs_active() {
        req.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("User-Agent"))
            .map_or(&b""[..], |h| h.value)
    } else {
        b""
    };
    crate::logging::log_access(
        req.method.unwrap_or("").as_bytes(),
        host.as_bytes(),
        path.as_bytes(),
        ua,
        0,
        301,
        0,
        start,
        client_ip,
        "",
    );

    // B-599: 本文・4KiB を超えた見出しの残り・次の要求が続き得るなら、送信側を閉じてから読み捨てて閉じる（未読のまま
    // 閉じると RST になり、301 が相手に届かないことがある。B-102。426 の `reject_plain_http1` と同じ作法）。本文の無い
    // 要求はヘッダを見るだけ
    if redirect_leftover_may_follow(head_len, buffer.len(), req.headers) {
        let _ = stream.shutdown(std::net::Shutdown::Write);
        drain_redirected_request(&stream, buffer).await;
    }
}

/// 301 を返した平文の要求の後ろに、まだ読んでいないバイトが続き得るか（B-599）。見出しを読み終えていない（4KiB で
/// 読むのをやめた）・`Transfer-Encoding` がある・`Content-Length` が読めない値か食い違う・宣言した本文の長さ
/// （`Content-Length` が無ければ 0）が見出しの後ろの読み取り済みのバイト数と違う（少なければ本文の残り、多ければ
/// 次の要求）とき `true`
fn redirect_leftover_may_follow(
    head_len: Option<usize>,
    buffered: usize,
    headers: &[httparse::Header<'_>],
) -> bool {
    let Some(head_len) = head_len else {
        return true;
    };
    let mut declared: Option<u64> = None;
    for h in headers {
        if h.name.eq_ignore_ascii_case("Transfer-Encoding") {
            return true;
        }
        if h.name.eq_ignore_ascii_case("Content-Length") {
            match crate::http_utils::parse_content_length(h.value) {
                Some(n) if declared.is_none_or(|d| d == n) => declared = Some(n),
                _ => return true,
            }
        }
    }
    declared.unwrap_or(0) != buffered.saturating_sub(head_len) as u64
}

/// 301 を返した平文の接続へ送られてくるバイトを読み捨てる（B-599）。無通信 200ms・全体 2 秒で打ち切る
/// （HTTP/1.1 の断りの `lingering_drain_before_close` と同じ上限。平文の読み取りは 1 回ごとに完了を待つので、
/// 読み捨ての間もワーカーはほかの接続を進める）。`buf` は要求を読んだバッファ（使い回す）
async fn drain_redirected_request(stream: &TcpStream, mut buf: Vec<u8>) {
    const IDLE: Duration = Duration::from_millis(200);
    const OVERALL: Duration = Duration::from_secs(2);
    buf.clear();
    buf.reserve(16 * 1024);
    let start = std::time::Instant::now();
    while start.elapsed() < OVERALL {
        match timeout(IDLE, stream.read(buf)).await {
            Ok((Ok(n), b)) if n > 0 => buf = b,
            // 相手が閉じた・読み取りの誤り・無通信
            _ => break,
        }
    }
}

// F-247: `--help` は利用者に見える文なので英語にする（F-241/F-242）。設定ファイルは
// `-c` → 環境変数 `VEIL_CONFIG` → 既定のパス（`default_config_path`）の順で決まる。
/// High-performance reverse proxy server.
#[derive(Parser, Debug)]
#[command(name = "veil")]
#[command(author, version, about, long_about = None)]
#[command(after_help = config_file_help())]
pub struct CliArgs {
    /// Configuration file [default: $VEIL_CONFIG, then the default path below]
    #[arg(short, long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Check the configuration file and exit (like `nginx -t`)
    #[arg(short = 't', long = "test")]
    pub test_config: bool,

    /// Override a configuration value, e.g. -o "server.threads = 1" (repeatable)
    ///
    /// `<path>` is a dotted key path (`server.threads`, `l4.0.listen`, `"a.b"` for a key with a dot,
    /// `[server].threads`); `<toml-value>` is parsed as TOML and falls back to a string. Also applied on
    /// a SIGHUP reload and with -t.
    #[arg(short = 'o', long = "override", value_name = "KEY=VALUE")]
    pub overrides: Vec<String>,
}

/// `--help` の末尾に出す、設定ファイルの決まり方（F-247）。既定のパスはビルドごとに違うので実際の値を出す。
fn config_file_help() -> String {
    format!(
        "Configuration file:\n  \
         veil reads -c FILE, otherwise $VEIL_CONFIG, otherwise {}.\n  \
         Packages (deb, rpm, Homebrew, winget, BSD ports) install a default file and page there.\n  \
         A plain binary (release archive, cargo install, cargo binstall) does not: create the file\n  \
         yourself (the release archive has an example in examples/). See\n  \
         https://github.com/aofusa/veil-proxy/blob/main/docs/guide/running.md#configuration-file",
        default_config_path().display()
    )
}

/// 設定ファイルを検証（読み込みとバリデーションのみ、起動しない）
///
/// nginx -t 相当の機能を提供します。
/// - TOML構文のパース
/// - 設定値のバリデーション
/// - TLS証明書・秘密鍵の存在確認
// 理由付き allow: 起動・リロード・設定検証時のみ実行されるコールドパス（データプレーン非経由）。
#[allow(clippy::disallowed_methods)]
pub fn test_config_file(path: &Path) -> io::Result<()> {
    // B-657: 読み込み 1 回の守り（`load_config_without_tls` と同じ。検証が memory のルートを確かめる）
    #[cfg(all(target_os = "linux", feature = "vds"))]
    let _served = super::ServedFileLoad::begin();
    check_config_file(path).map(|_| ())
}

/// `veil -t`: [`test_config_file`] の検査に加えて、起動時と同じく TLS の証明書と鍵から TLS の設定を組み立て、
/// `[wasm]` のモジュールを読み込んで起動時のコールバック（`_start`・`proxy_on_vm_start`・`proxy_on_configure`）を
/// 走らせる（B-409）。以前は壊れた PEM・鍵の不一致・起動時に失敗するモジュールのある設定も「successful」と報告し、
/// その設定で起動すると止まっていた。モジュールのコンパイルは AOT キャッシュを書く（起動と同じ）。
/// 起動が拒否しない失敗（`fail_open` のモジュール）は、警告として標準エラーへ出して成功にする。
///
/// TLS の設定の組み立てはプロセスで共有する値（クライアント認証・セッション再開の方式）を記録するので、すぐ終わる
/// `-t` のプロセスだけで使う（ライブラリが起動の前に呼ぶ [`test_config_file`] は従来どおり）。
///
/// B-516: 起動と同じ関数（`resolve_routes`）で `[upstreams]`・`[[route]]`（Backend・`[route.traffic]`・`[route.jwt]`）を
/// 組み立て、`[tls_client] ca` も解決する（反映はしない）。以前は組み立てず、存在しない upstream・上流の mTLS の
/// ファイルの誤り・`mode = "memory"` で読めないファイルのある設定も「successful」と報告していた。
pub fn test_config_for_startup(path: &Path) -> io::Result<()> {
    // B-657: 読み込み 1 回の守り（`load_config_without_tls` と同じ。検証からルートの組み立てまで）
    #[cfg(all(target_os = "linux", feature = "vds"))]
    let _served = super::ServedFileLoad::begin();
    let mut config = check_config_file(path)?;
    // 起動と同じ枠の検査（B-1107）のための値
    #[cfg(feature = "wasm")]
    crate::wasm::read_map_count_limit();
    // 起動と同じ Landlock の許可の警告（F-344 の秘密鍵・F-345 の制御プレーンの名前解決のファイル。誤りにはしない）
    #[cfg(target_os = "linux")]
    if config.security.enable_landlock {
        let text = read_config_text(path)?;
        for msg in super::landlock_config_warnings_in(&text, &config.security) {
            eprintln!("veil: warning: {}", msg);
        }
    }
    // 起動と同じ順（`[tls_client] ca` → `[tls]` → ルート → `[wasm]`）。`[tls_client] ca` は上流の mTLS の既定の
    // 信頼アンカーになるので、このスレッドの間だけ未反映の値を見せる（`"system"` はここで OS の信頼ストアを読む）
    let default_ca = crate::trust_store::resolve_default(&config.tls_client.ca)
        .map_err(|e| io::Error::new(e.kind(), format!("[tls_client] ca: {e}")))?;
    let _pending_ca = crate::trust_store::PendingGuard::new(&default_ca);
    if config.tls.is_configured() {
        super::tls_server::load_tls_config(
            &config.tls,
            config.tls.ktls_enabled,
            config.server.http2_enabled,
        )
        .map_err(|e| io::Error::new(e.kind(), format!("[tls]: {}", e)))?;
    }
    let watch_defaults = super::loaded::WatchDefaults::from_config(&config);
    let resolved =
        super::loaded::resolve_routes(&mut config, super::loaded::LoadStage::Test, watch_defaults)?;
    #[cfg(not(feature = "wasm"))]
    drop(resolved);
    #[cfg(feature = "wasm")]
    if let Some(engine) = super::loaded::build_wasm_engine(
        config.wasm.as_ref(),
        resolved.residents,
        super::loaded::worker_threads(&config, &normalize_listeners(&config)?),
        crate::wasm::PoolLoad::Start {
            engines: super::loaded::engines_during_reload(&config),
        },
    )? {
        // B-974: 拒否しなかった失敗（`fail_open`）の `error!` と読み込みの警告は、`-t` ではロガーの前なので出ない。
        // 標準エラーへ出す
        for message in engine.startup_warnings() {
            eprintln!("veil: warning: {message}");
        }
    }
    Ok(())
}

/// 設定ファイルを読み、検証して返す（[`test_config_file`] の本体）
fn check_config_file(path: &Path) -> io::Result<Config> {
    // ファイル存在確認
    // API ライブラリのモードではファイルが無くてもよい（既定設定のみで起動する）。
    #[cfg(feature = "handler")]
    let file_required = !crate::config_override::library_mode();
    #[cfg(not(feature = "handler"))]
    let file_required = true;
    if file_required && !path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("configuration file not found: {}", path.display()),
        ));
    }

    // TOMLパース（--override 適用込み。src/config_override.rs の単一チョークポイント）
    let config_str = read_config_text(path)?;
    let config: Config = crate::config_override::apply_to_toml_str_at(path, &config_str)?;

    // 設定バリデーション
    validate_config(&config)?;

    // TLS証明書の存在確認（平文専用サーバで `[tls]` が無い場合は対象外）
    if !config.tls.is_configured() {
        return Ok(config);
    }
    let cert_path = Path::new(&config.tls.cert_path);
    if !cert_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("TLS certificate not found: {}", config.tls.cert_path),
        ));
    }

    // TLS秘密鍵の存在確認
    let key_path = Path::new(&config.tls.key_path);
    if !key_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("TLS key not found: {}", config.tls.key_path),
        ));
    }

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-409: `veil -t` は起動と同じく TLS の設定を組み立てるので、壊れた PEM を起動前に見つける
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    fn b409_startup_test_rejects_unparsable_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        std::fs::write(
            &cert,
            "-----BEGIN CERTIFICATE-----\nnot base64 !!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        std::fs::write(
            &key,
            "-----BEGIN PRIVATE KEY-----\nnot base64 !!\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        let path = dir.path().join("config.toml");
        let toml_path = |p: &Path| p.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &path,
            format!(
                "[server]\nlisten = \"127.0.0.1:8443\"\n[tls]\ncert_path = \"{}\"\nkey_path = \"{}\"\n",
                toml_path(&cert),
                toml_path(&key)
            ),
        )
        .unwrap();
        // ファイルがあるかだけを見る検査は通る
        test_config_file(&path).unwrap();
        let err = test_config_for_startup(&path).unwrap_err();
        assert!(err.to_string().starts_with("[tls]: "), "{err}");
    }

    /// B-409: `veil -t` は起動と同じく WASM のモジュールを読み込み、起動時のコールバックを走らせる
    // 平文のリスナーの設定で組むので http2 feature も要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(all(feature = "wasm", feature = "http2"))]
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    fn b409_startup_test_runs_wasm_module_startup() {
        let dir = tempfile::tempdir().unwrap();
        let module = |configure: i32| {
            format!(
                r#"(module
  (memory (export "memory") 1)
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const {configure}))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) (i32.const 0))
)"#
            )
        };
        let path = dir.path().join("config.toml");
        let wasm = dir.path().join("m.wasm");
        std::fs::write(
            &path,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:8080\"\nenable_secure_redirect = false\n\
                 [wasm]\nenabled = true\n\
                 [[wasm.modules]]\nname = \"m\"\npath = \"{}\"\n",
                wasm.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        std::fs::write(&wasm, module(1)).unwrap();
        test_config_for_startup(&path).unwrap();
        // `proxy_on_configure` が失敗するモジュール: 起動は止まるので -t も失敗にする
        std::fs::write(&wasm, module(0)).unwrap();
        test_config_file(&path).unwrap();
        let err = test_config_for_startup(&path).unwrap_err();
        assert!(err.to_string().contains("WASM"), "{err}");
    }

    /// B-1010: モジュールの読み込みの失敗は、根の原因まで出す（起動・`-t`・リロードは同じ文を使う）。例外の tag を持つ
    /// モジュール（B-1000）で確かめる
    #[cfg(all(feature = "wasm", feature = "http2"))]
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    fn b1010_a_module_load_error_shows_its_root_cause() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let wasm = dir.path().join("m.wasm");
        std::fs::write(&wasm, "(module (tag (param i32)))").unwrap();
        std::fs::write(
            &path,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:8080\"\nenable_secure_redirect = false\n\
                 [wasm]\nenabled = true\n\
                 [[wasm.modules]]\nname = \"m\"\npath = \"{}\"\n",
                wasm.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        let err = test_config_for_startup(&path).unwrap_err().to_string();
        assert!(
            err.contains("failed to parse WebAssembly module")
                && err.contains("exceptions proposal not enabled"),
            "{err}"
        );
    }

    /// B-516: `veil -t` は起動と同じ関数で upstream の表・ルート・`[tls_client] ca` を組み立て、組み立てられない設定を
    /// 起動の前に見つける（以前は「successful」と報告し、その設定で起動するとルートが黙って外れた）
    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    fn b516_startup_test_builds_routes_and_upstreams() {
        let dir = tempfile::tempdir().unwrap();
        let tp = |p: &Path| p.to_string_lossy().replace('\\', "/");
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(params, key).unwrap();
        let ca_pem = dir.path().join("ca.pem");
        std::fs::write(&ca_pem, ca.pem()).unwrap();
        let not_pem = dir.path().join("not-pem.pem");
        std::fs::write(&not_pem, "this is not a certificate\n").unwrap();
        let missing = dir.path().join("missing.pem");
        let www = dir.path().join("www");
        std::fs::create_dir(&www).unwrap();
        let path = dir.path().join("config.toml");
        let check = |body: String| {
            std::fs::write(
                &path,
                format!(
                    "[server]\nlisten_cleartext = \"127.0.0.1:8080\"\nenable_secure_redirect = false\n\
                     [upstreams.\"real-pool\"]\nservers = [\"http://127.0.0.1:1\"]\n{body}"
                ),
            )
            .unwrap();
            test_config_for_startup(&path)
        };
        let proxy_route = |extra: &str| {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/secure/*\"\n\
                 [route.action]\ntype = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\n{extra}"
            )
        };

        // 組み立てられる設定は通る
        check(proxy_route(&format!("tls_ca = {:?}\n", tp(&ca_pem)))).unwrap();
        check(
            "[[route]]\n[route.conditions]\npath = \"/api/*\"\n\
             [route.action]\ntype = \"Proxy\"\nupstream = \"real-pool\"\n"
                .to_string(),
        )
        .unwrap();

        let cases = [
            // 存在しない upstream（validate が先に見つける）
            (
                "[[route]]\n[route.conditions]\npath = \"/api/*\"\n\
                 [route.action]\ntype = \"Proxy\"\nupstream = \"real-pooll\"\n"
                    .to_string(),
                vec!["route[0]".to_string(), "real-pooll".to_string()],
            ),
            // ルートの tls_ca が無い・PEM でない
            (
                proxy_route(&format!("tls_ca = {:?}\n", tp(&missing))),
                vec!["route[0] (path \"/secure/*\")".to_string(), tp(&missing)],
            ),
            (
                proxy_route(&format!("tls_ca = {:?}\n", tp(&not_pem))),
                vec!["route[0] (path \"/secure/*\")".to_string(), tp(&not_pem)],
            ),
            // mode = "memory" のディレクトリ
            (
                format!(
                    "[[route]]\n[route.conditions]\npath = \"/\"\n\
                     [route.action]\ntype = \"File\"\npath = {:?}\nmode = \"memory\"\n",
                    tp(&www)
                ),
                vec![
                    "route[0] (path \"/\")".to_string(),
                    "Memory mode".to_string(),
                ],
            ),
            // [upstreams.X] の mTLS のファイルの誤り
            (
                format!(
                    "[upstreams.mesh]\nservers = [\"https://127.0.0.1:1\"]\ntls_ca = {:?}\n",
                    tp(&missing)
                ),
                vec!["[upstreams.mesh]".to_string(), tp(&missing)],
            ),
            // [route.traffic] の分割先の組み立ての誤り
            (
                "[[route]]\n[route.conditions]\npath = \"/\"\n\
                 [route.action]\ntype = \"Proxy\"\nupstream = \"real-pool\"\n\
                 [route.traffic]\nsplit = [{ url = \"not a url\", weight = 1 }]\n"
                    .to_string(),
                vec!["route[0] (path \"/\")".to_string(), "split[0]".to_string()],
            ),
            // [tls_client] ca のファイルが無い
            (
                format!("[tls_client]\nca = {:?}\n", tp(&missing)),
                vec!["[tls_client] ca".to_string(), tp(&missing)],
            ),
        ];
        for (body, want) in cases {
            let e = check(body.clone()).expect_err(&body);
            let msg = e.to_string();
            for w in &want {
                assert!(msg.contains(w.as_str()), "{w:?} not in {msg:?} for\n{body}");
            }
        }

        // ファイルを読まない検査（ライブラリが起動の前に呼ぶ）は、名前の誤りだけを見る
        std::fs::write(
            &path,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:8080\"\nenable_secure_redirect = false\n{}",
                proxy_route(&format!("tls_ca = {:?}\n", tp(&missing)))
            ),
        )
        .unwrap();
        test_config_file(&path).unwrap();
    }

    /// B-516: `veil -t` は `[tls_client] ca` を解決するだけで、プロセスの既定には反映しない
    // 平文のリスナーの設定で組むので http2 feature が要る（無いビルドは平文のリスナーを拒む。B-607・B-660）
    #[cfg(feature = "http2")]
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    fn b516_startup_test_does_not_commit_default_trust() {
        let _l = crate::trust_store::DEFAULT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(params, key).unwrap();
        let ca_pem = dir.path().join("ca.pem");
        std::fs::write(&ca_pem, ca.pem()).unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:8080\"\nenable_secure_redirect = false\n\
                 [tls_client]\nca = [\"builtin\", {:?}]\n",
                ca_pem.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        let before_roots = crate::trust_store::default_roots();
        let before_gen = crate::trust_store::generation();
        test_config_for_startup(&path).unwrap();
        assert!(Arc::ptr_eq(
            &before_roots,
            &crate::trust_store::default_roots()
        ));
        assert_eq!(before_gen, crate::trust_store::generation());
    }

    /// B-599: 301 を返した平文の要求の後ろに未読のバイトが続き得るか（本文の残り・次の要求・読み終えていない見出し）
    #[test]
    fn redirect_leftover_may_follow_sees_the_body_and_pipelined_requests() {
        let check = |raw: &[u8]| {
            let mut headers = [httparse::EMPTY_HEADER; 32];
            let mut req = Request::new(&mut headers);
            let head_len = match req.parse(raw) {
                Ok(Status::Complete(n)) => Some(n),
                _ => None,
            };
            redirect_leftover_may_follow(head_len, raw.len(), req.headers)
        };
        assert!(!check(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n"));
        assert!(!check(b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\nab"));
        // 本文の残り・次の要求・読み終えていない見出し・長さの決まらない本文
        assert!(check(b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nab"));
        assert!(check(b"GET / HTTP/1.1\r\nHost: a\r\n\r\nGET /next"));
        assert!(check(b"GET / HTTP/1.1\r\nHost: a\r\nX-Long: aaaa"));
        assert!(check(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"
        ));
        assert!(check(b"POST / HTTP/1.1\r\nContent-Length: x\r\n\r\n"));
        assert!(check(
            b"POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\na"
        ));
    }
}

//! ACME（RFC 8555）による証明書の自動発行・更新（F-05、`acme` feature）。
//!
//! - 起動時（`bootstrap`）: `[acme] enabled = true` なら、証明書が無ければ自己署名の仮証明書を
//!   `[tls]` のパスに置いて TLS リスナーを起動できるようにし、HTTP-01 の応答リスナーを bind する
//!   （特権降格・サンドボックスより前）。
//! - 専用スレッド（`spawn`）: 仮証明書・期限が `renew_before_days` 日以内なら発行し、`[tls]` の
//!   パスへ原子的に書き込んで既存の証明書ホットリロード（F-03）で無停止に差し替える。
//!   以後 `check_interval_secs` ごとに確認する。データプレーンには一切触れない。
//! - F-345: 発行のスレッド（`veil-acme`）は CA の応答（HTTP/1.1・JSON・PEM・DER）を解析するので、サンドボックスの後に
//!   作り、Landlock でファイルを何も開けないようにする。ファイルの仕事（目印と証明書の期限の確かめ・CA の証明書・
//!   アカウントの鍵・発行した鍵と証明書の書き込み）は、サンドボックスの前に作る手伝いのスレッド（`veil-acme-files`。
//!   Landlock の外）へ決まった頼みで渡す（`spawn_file_thread`）。

mod challenge;
mod client;
pub mod jws;
pub mod x509;

use ftlog::{error, info, warn};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::Duration;

/// `[acme]` セクション。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AcmeConfig {
    pub enabled: bool,
    pub directory_url: String,
    /// `mailto:` の連絡先。
    pub contact: Vec<String>,
    /// 証明書に入れるドメイン（1 個目が CN）。
    pub domains: Vec<String>,
    /// アカウント鍵などの保存先（書き込み可能であること）。
    pub storage_dir: String,
    /// CA の利用規約への同意（true が必須）。
    pub accept_terms_of_service: bool,
    /// HTTP-01 の応答用の平文リスナー（空なら起動しない。別の方法でポート 80 を中継する場合）。
    pub challenge_listen: String,
    pub renew_before_days: u64,
    pub check_interval_secs: u64,
    /// ACME サーバ（ディレクトリ）を検証する追加 CA（テスト用の Pebble 等）。
    pub directory_ca_cert: String,
    /// 1 回の発行の制限時間（秒）。
    pub order_timeout_secs: u64,
}

impl Default for AcmeConfig {
    fn default() -> Self {
        AcmeConfig {
            enabled: false,
            directory_url: "https://acme-v02.api.letsencrypt.org/directory".into(),
            contact: Vec::new(),
            domains: Vec::new(),
            storage_dir: "/var/lib/veil/acme".into(),
            accept_terms_of_service: false,
            challenge_listen: "0.0.0.0:80".into(),
            renew_before_days: 30,
            check_interval_secs: 43_200,
            directory_ca_cert: String::new(),
            order_timeout_secs: 300,
        }
    }
}

#[derive(Deserialize, Default)]
struct TlsPaths {
    #[serde(default)]
    cert_path: String,
    #[serde(default)]
    key_path: String,
}

#[derive(Deserialize, Default)]
struct Root {
    #[serde(default)]
    acme: AcmeConfig,
    #[serde(default)]
    tls: TlsPaths,
}

struct State {
    cfg: AcmeConfig,
    cert_path: PathBuf,
    key_path: PathBuf,
}

static STATE: OnceLock<State> = OnceLock::new();

const PLACEHOLDER: &str = "placeholder";

/// 仮の自己署名証明書の有効期間（秒）。既定の `renew_before_days` より短くして、目印（`placeholder`）を読めなくても
/// 期限の確かめだけで発行に入るようにする（以前は rcgen の既定で 4096 年まで有効で、目印を読めないと発行に入らなかった）
const PLACEHOLDER_VALIDITY_SECS: i64 = 7 * 86_400;

/// 起動の準備（`bootstrap`。root のまま動く）の間に veil が作ったディレクトリとファイル。`None` は控えていない
/// （準備の外）。降格する構成では、降格の直前に降格先の持ち物にする（[`hand_over_created`]）。fd で持つので、
/// 後でパスを辿り直さない（置き換えられたシンボリックリンクの先を root が chown しない。B-398 と同じ考え方）
#[cfg(unix)]
static CREATED: std::sync::Mutex<Option<Vec<std::fs::File>>> = std::sync::Mutex::new(None);

/// 準備の間に作った物を控える（準備の外では何もしない）
#[cfg(unix)]
fn track_created(f: std::fs::File) {
    if let Some(list) = CREATED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        list.push(f);
    }
}

/// 降格先の（uid, gid）。`None` の要素は変えない
#[cfg(unix)]
pub type DropTarget = (Option<libc::uid_t>, Option<libc::gid_t>);

/// 起動をやめるとき（`run_server` の `StartupAbort`）に、準備で作ったディレクトリとファイルを降格先へ渡す（B-663）。
///
/// 以前は降格の直前（[`hand_over_created`]）でしか渡さず、その前に起動をやめる（VDS の最初のスナップショットの待ちの間の
/// 停止・bind の誤りなど）と root の持ち物のまま残った。次の起動は既にあるので控えず、降格後の発行のスレッドが読めず・
/// 書けずに、手で chown するまで発行が EACCES で失敗し続けた。`owner` は降格先を解決した後なら `Some`（中の `None` は
/// 降格しない）。解決する前にやめたとき（設定の誤り・降格先の名前を引けない）は渡す先が分からないので、控えを手放し、
/// root で作った物があれば持ち主を直すよう警告する。
#[cfg(unix)]
pub fn hand_over_on_abandoned_start(owner: Option<Option<DropTarget>>) {
    match owner {
        Some(owner) => {
            if let Err(e) = hand_over_created(owner) {
                error!("ACME setup error: {}", e);
            }
        }
        None => {
            let created = CREATED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap_or_default();
            // SAFETY: 引数の無い読み取りだけの呼び出し
            if !created.is_empty() && unsafe { libc::geteuid() } == 0 {
                warn!(
                    "ACME: the start ended before the user to drop privileges to was known, so the directories and \
                     files it created under [acme] storage_dir and for [tls] cert_path and key_path stay owned by \
                     root; if veil drops privileges, change their owner to that user before the next start"
                );
            }
        }
    }
}

/// 起動の準備で veil が作ったディレクトリとファイルを、降格先の利用者・グループの持ち物にして、控えを手放す。
///
/// root で起動して `drop_privileges_user` で降格する構成では、`bootstrap` が root で作った `storage_dir`・証明書の
/// ディレクトリ・仮の証明書・目印が root の持ち物（0700・0600）のまま残り、降格後の発行のスレッドが読めず・書けずに、
/// 黙って仮の証明書のまま動き続けていた。`owner` は降格先の（uid, gid）。降格しないなら `None`（控えを手放すだけ）。
/// 既にあったディレクトリ・ファイルは控えていないので、持ち主は変わらない。特権の降格の直前に 1 回呼ぶ。
#[cfg(unix)]
pub fn hand_over_created(owner: Option<DropTarget>) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    let created = CREATED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    let Some((uid, gid)) = owner else {
        return Ok(());
    };
    for f in &created {
        // SAFETY: f は生きている File の fd。uid・gid の「変えない」は -1（全ビット 1）
        let ret = unsafe {
            libc::fchown(
                f.as_raw_fd(),
                uid.unwrap_or(libc::uid_t::MAX),
                gid.unwrap_or(libc::gid_t::MAX),
            )
        };
        if ret != 0 {
            return Err(format!(
                "cannot hand the ACME files created at startup over to the user veil drops to: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

/// 起動時の準備。ACME が有効なら `Ok(true)`（呼び出し側は証明書ホットリロードを必ず有効にする）。
pub fn bootstrap(config_path: &Path) -> Result<bool, String> {
    let text = crate::config::read_config_text(config_path).map_err(|e| e.to_string())?;
    let root: Root = crate::config_override::apply_to_toml_str_at(config_path, &text)
        .map_err(|e| e.to_string())?;
    let cfg = root.acme;
    if !cfg.enabled {
        return Ok(false);
    }
    if cfg.domains.is_empty() {
        return Err("[acme] domains must not be empty".into());
    }
    if !cfg.accept_terms_of_service {
        return Err("[acme] accept_terms_of_service must be true to use ACME".into());
    }
    if root.tls.cert_path.is_empty() || root.tls.key_path.is_empty() {
        return Err("[acme] requires [tls] cert_path and key_path (the issued certificate is written there)".into());
    }
    let cert_path = PathBuf::from(&root.tls.cert_path);
    let key_path = PathBuf::from(&root.tls.key_path);
    // ここから作るディレクトリ・ファイルを控える（降格する構成では、降格の直前に降格先の持ち物にする）
    #[cfg(unix)]
    {
        *CREATED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    }
    create_dir(Path::new(&cfg.storage_dir))?;
    if !cert_path.exists() || !key_path.exists() {
        let (cert_pem, key_pem) = placeholder_certificate(&cfg.domains)?;
        write_atomic(&cert_path, cert_pem.as_bytes(), false)?;
        write_atomic(&key_path, key_pem.as_bytes(), true)?;
        write_atomic(&Path::new(&cfg.storage_dir).join(PLACEHOLDER), b"1", false)?;
        info!(
            "[ACME] wrote a temporary self-signed certificate for {:?} until the first issuance",
            cfg.domains
        );
    }
    // bind だけを先に行う（1024 未満のポート）。応答は、サンドボックスを掛けた後に `serve_challenges` で始める
    if !cfg.challenge_listen.is_empty() {
        challenge::bind(&cfg.challenge_listen)?;
    }
    let _ = STATE.set(State {
        cfg,
        cert_path,
        key_path,
    });
    Ok(true)
}

/// 最初の発行までの仮の自己署名証明書（証明書の PEM, 鍵の PEM）。有効期間は [`PLACEHOLDER_VALIDITY_SECS`]
fn placeholder_certificate(domains: &[String]) -> Result<(String, String), String> {
    let mut params = rcgen::CertificateParams::new(domains.to_vec()).map_err(|e| e.to_string())?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, domains[0].clone());
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::hours(1);
    params.not_after = now + time::Duration::seconds(PLACEHOLDER_VALIDITY_SECS);
    let key = rcgen::KeyPair::generate().map_err(|e| e.to_string())?;
    let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// HTTP-01 の応答を始める（`bootstrap` がリスナーを bind していれば）。サンドボックスを掛けた後に、掛けた
/// スレッドから呼ぶ（B-514。応答のスレッドを Landlock の中に置く）。
pub fn serve_challenges() {
    if let Err(e) = challenge::serve() {
        error!(
            "[ACME] failed to start the HTTP-01 challenge responder: {}",
            e
        );
    }
}

/// `bootstrap` が bind し、まだ応答を始めていない HTTP-01 のリスナーを閉じる（起動が `serve_challenges` の前で
/// 止まったとき。ライブラリではプロセスが続くので、ポートを開けたままにしない。B-560）。
pub fn close_unserved_challenges() {
    challenge::close_unserved();
}

/// 発行のスレッドがファイルの仕事を頼む先（[`spawn_file_thread`] が置き、[`spawn`] が取る）
static FILE_JOBS: std::sync::Mutex<Option<std::sync::mpsc::Sender<FileJob>>> =
    std::sync::Mutex::new(None);

/// 発行のスレッドから手伝いのスレッドへの頼み。読み書きするパスは手伝いの側が持つ（発行のスレッドは選べない）
enum FileJob {
    /// 発行が要るか（目印・証明書の期限）
    NeedsIssue(std::sync::mpsc::SyncSender<bool>),
    /// CA への TLS の設定（`directory_ca_cert` を読む）
    TlsConfig(std::sync::mpsc::SyncSender<Result<std::sync::Arc<rustls::ClientConfig>, String>>),
    /// アカウントの鍵（PKCS#8。無ければ作って書く）
    AccountKey(std::sync::mpsc::SyncSender<Result<Vec<u8>, String>>),
    /// 発行した鍵と証明書を書き、目印を消してリロードを求める
    Install {
        key_pem: String,
        chain: String,
        reply: std::sync::mpsc::SyncSender<Result<(), String>>,
    },
}

/// 手伝いのスレッドが止まっている（頼みを受けない）ときの誤り
const FILE_THREAD_GONE: &str = "the ACME file thread has stopped";

/// ACME のファイルの仕事を引き受けるスレッド（`veil-acme-files`）を作る（F-345。`bootstrap` が `Ok(true)` のときだけ）。
///
/// 特権の降格の後・サンドボックスの前に呼ぶ（Landlock は作るスレッドへ継がれるので、後で作ると証明書・置き場所に
/// 書けない）。発行のスレッド（[`spawn`]）が窓口を持ち去るまでは停止の印で抜け、持ち去った後は発行のスレッドが
/// 終わる（窓口を落とす）まで頼みを受ける。
pub fn spawn_file_thread() {
    let Some(st) = STATE.get() else { return };
    // 発行のスレッドが CA の名前を引く、制御プレーンの名前解決のスレッドも、ここ（サンドボックスの前）で作る
    crate::ctrl_http::start_resolver();
    let (tx, rx) = std::sync::mpsc::channel::<FileJob>();
    let r = std::thread::Builder::new()
        .name("veil-acme-files".into())
        .spawn(move || serve_file_jobs(st, rx));
    match r {
        Ok(_) => *FILE_JOBS.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx),
        Err(e) => error!("[ACME] failed to spawn the ACME file thread: {}", e),
    }
}

fn serve_file_jobs(st: &'static State, rx: std::sync::mpsc::Receiver<FileJob>) {
    loop {
        let job = match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(job) => job,
            // 発行のスレッドが作られずに起動が終わった（窓口は静的に残る）ときだけ、停止の印で抜ける。窓口を持ち去った
            // 発行のスレッドは、停止の印を見ても進めている発行を終えてから抜ける（CA が発行した証明書を書く頼みが、
            // この後に来る。ライブラリの `veil::shutdown()` が発行の途中に来たとき、ここで抜けると証明書を捨てて、次の
            // 起動でまた発注していた）。抜けるときは窓口を取り除くので、後から持ち去られることも無い
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed)
                    && FILE_JOBS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .is_some()
                {
                    return;
                }
                continue;
            }
            // 発行のスレッドが終わった
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        };
        match job {
            FileJob::NeedsIssue(reply) => {
                let _ = reply.send(needs_issue(st));
            }
            FileJob::TlsConfig(reply) => {
                let _ = reply.send(crate::ctrl_http::client_config(
                    &crate::ctrl_http::TlsOptions {
                        ca_cert: Some(st.cfg.directory_ca_cert.clone()),
                        ..Default::default()
                    },
                ));
            }
            FileJob::AccountKey(reply) => {
                let _ = reply.send(account_key(st));
            }
            FileJob::Install {
                key_pem,
                chain,
                reply,
            } => {
                let _ = reply.send(install(st, &key_pem, &chain));
            }
        }
    }
}

/// 発行のスレッドの、手伝いのスレッドへの窓口
struct FileThread(std::sync::mpsc::Sender<FileJob>);

impl FileThread {
    fn ask<T>(
        &self,
        job: impl FnOnce(std::sync::mpsc::SyncSender<T>) -> FileJob,
    ) -> Result<T, String> {
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        self.0
            .send(job(reply))
            .map_err(|_| FILE_THREAD_GONE.to_string())?;
        rx.recv().map_err(|_| FILE_THREAD_GONE.to_string())
    }
}

/// 発行・更新の専用スレッドを起動する（`bootstrap` が `Ok(true)` のときだけ呼ぶ）。
///
/// F-345: サンドボックスの後に呼ぶ（スレッドは全体の Landlock を継ぎ、さらにファイルを何も開けなくする）。先に
/// [`spawn_file_thread`] で手伝いのスレッドを作っておく。
pub fn spawn() {
    if STATE.get().is_none() {
        return;
    }
    let Some(tx) = FILE_JOBS.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        error!("[ACME] the ACME file thread is not running; certificates will not be issued");
        return;
    };
    let files = FileThread(tx);
    let r = std::thread::Builder::new()
        .name("veil-acme".into())
        .spawn(move || run_loop(files));
    if let Err(e) = r {
        error!("[ACME] failed to spawn the ACME thread: {}", e);
    }
}

// 理由付き allow: ACME 専用スレッド・起動時のファイル操作（データプレーン外）。
#[allow(clippy::disallowed_methods)]
fn create_dir(p: &Path) -> Result<(), String> {
    create_missing_dirs(p)?;
    // B-398: 権限は O_NOFOLLOW で開いたディレクトリへ付ける（パスで chmod するとシンボリックリンクを辿り、置き換えた
    // 先のファイルの権限を root が変えた）。シンボリックリンクのディレクトリ（運用で置いたもの）はそのまま使う
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if let Ok(d) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(p)
        {
            let _ = d.set_permissions(std::fs::Permissions::from_mode(0o700));
        }
    }
    // B-325: Windows は親の DACL を継承して Users が読めることがあるので、SYSTEM・Administrators・所有者だけにする
    #[cfg(windows)]
    restrict_to_owner(p)?;
    Ok(())
}

/// `p` までの無いディレクトリを上から 1 段ずつ作る（`create_dir_all` と同じ結果）。作った段だけを控える
/// （[`hand_over_created`]。既にあった段の持ち主は変えない）。
// 理由付き allow: ACME 専用スレッド・起動時のファイル操作（データプレーン外）。
#[allow(clippy::disallowed_methods)]
fn create_missing_dirs(p: &Path) -> Result<(), String> {
    let mut missing: Vec<&Path> = Vec::new();
    let mut cur = p;
    loop {
        if cur.as_os_str().is_empty() {
            break;
        }
        match std::fs::symlink_metadata(cur) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur);
                match cur.parent() {
                    Some(parent) => cur = parent,
                    None => break,
                }
            }
            Err(e) => return Err(format!("create {}: {}", p.display(), e)),
        }
    }
    for dir in missing.into_iter().rev() {
        match std::fs::create_dir(dir) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    // 作った段を fd で控える（開けなければ控えないだけ。起動は止めない）
                    if let Ok(d) = std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                        .open(dir)
                    {
                        track_created(d);
                    }
                }
            }
            // 並行して作られた
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("create {}: {}", dir.display(), e)),
        }
    }
    Ok(())
}

/// 継承を切った DACL（SYSTEM・Administrators・所有者のフルアクセスだけ）を付ける（B-325）。
/// unix の 0600 / 0700 に当たる。
#[cfg(windows)]
fn restrict_to_owner(p: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    let err = |what: &str| {
        format!(
            "restrict permissions of {} ({}): {}",
            p.display(),
            what,
            std::io::Error::last_os_error()
        )
    };
    let sddl: Vec<u16> = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let path: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: sddl は NUL 終端の UTF-16。成功時の sd は LocalFree で解放する
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(err("security descriptor"));
    }
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: sd は上で得た有効な記述子。dacl は sd の中を指し、sd を解放するまでだけ使う
    let r = unsafe {
        if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0 {
            Err(err("dacl"))
        } else {
            let e = SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            );
            if e == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(format!(
                    "restrict permissions of {}: {}",
                    p.display(),
                    std::io::Error::from_raw_os_error(e as i32)
                ))
            }
        }
    };
    // SAFETY: Convert… が LocalAlloc した記述子
    unsafe { LocalFree(sd as _) };
    r
}

/// 同じディレクトリの一時ファイルに書いて rename する（読み手が半端な内容を見ないように）。
// 理由付き allow: ACME 専用スレッド・起動時のファイル操作（データプレーン外）。
#[allow(clippy::disallowed_methods)]
fn write_atomic(path: &Path, data: &[u8], secret: bool) -> Result<(), String> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    if !dir.as_os_str().is_empty() {
        create_missing_dirs(dir)?;
    }
    let (tmp, mut f) = create_temp(dir, path, secret)?;
    // B-325: 秘密は書く前に所有者だけの DACL にする（unix は create_temp の 0600）
    #[cfg(windows)]
    if secret {
        restrict_to_owner(&tmp)?;
    }
    f.write_all(data)
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("write {}: {}", tmp.display(), e))?;
    // B-462: Windows では共有しないハンドル（create_temp）なので、閉じてから rename する
    #[cfg(not(unix))]
    drop(f);
    std::fs::rename(&tmp, path).map_err(|e| format!("rename to {}: {}", path.display(), e))?;
    // 起動の準備の間に書いたファイルは控える（rename の後も fd は同じファイルを指す）
    #[cfg(unix)]
    track_created(f);
    Ok(())
}

/// `path` の隣に一時ファイルを新しく作る。
///
/// B-398: 毎回新しい名前で O_EXCL（既にあれば作らない。シンボリックリンクも辿らない。unix は O_NOFOLLOW も）で
/// 作る。以前は `.<名前>.tmp<pid>` を O_TRUNC で開いていたので、ディレクトリに書き込める特権の無い利用者が置いた
/// シンボリックリンクを、権限を落とす前の root が辿って任意のファイルを書き換えた。名前が埋まっていれば別の名前で
/// やり直す。
// 理由付き allow: ACME 専用スレッド・起動時のファイル操作（データプレーン外）。
#[allow(clippy::disallowed_methods)]
fn create_temp(dir: &Path, path: &Path, secret: bool) -> Result<(PathBuf, std::fs::File), String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("veil");
    let mut last = String::new();
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let tmp = dir.join(format!(
            ".{}.tmp{}.{}.{:08x}",
            name,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            nanos
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(if secret { 0o600 } else { 0o644 })
                .custom_flags(libc::O_NOFOLLOW);
        }
        // B-462: Windows では他のハンドルと共有しない。作った直後のファイルは親ディレクトリから継承した DACL
        // （ProgramData 等では Users に読める）で、所有者だけの DACL にするまでの間に開かれたハンドルは、その後も
        // 鍵を読めた（アクセスはハンドルを開いたときに検査する）。共有しなければ、このハンドルを閉じるまで誰も
        // データを読み書きするハンドルを開けず、閉じる前に DACL を絞る（write_atomic）
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
            let _ = secret;
        }
        #[cfg(not(any(unix, windows)))]
        let _ = secret;
        match opts.open(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last = format!("write {}: {}", tmp.display(), e);
            }
            Err(e) => return Err(format!("write {}: {}", tmp.display(), e)),
        }
    }
    Err(last)
}

// 理由付き allow: ACME 専用スレッドのファイル読み込み（データプレーン外）。
#[allow(clippy::disallowed_methods)]
fn read(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path).ok()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 発行が必要か（仮証明書・証明書が読めない・期限が近い）。
fn needs_issue(st: &State) -> bool {
    let placeholder = Path::new(&st.cfg.storage_dir).join(PLACEHOLDER);
    match placeholder_state(&placeholder) {
        PlaceholderState::Present => return true,
        PlaceholderState::Absent => {}
        PlaceholderState::Unreadable(e) => {
            // 目印があるかを確かめられない（置き場所を読めない）。無いと見なすと、仮の証明書のまま黙って動き続ける
            warn!(
                "[ACME] cannot check {}: {}; treating the certificate as not issued yet",
                placeholder.display(),
                e
            );
            return true;
        }
    }
    match read(&st.cert_path).and_then(|p| x509::pem_not_after(&p)) {
        Some(na) => na - now_secs() < (st.cfg.renew_before_days as i64) * 86_400,
        None => true,
    }
}

/// 目印（`placeholder`）の有無
enum PlaceholderState {
    Present,
    Absent,
    /// 確かめられない（権限が無い等。`Path::exists` はこれを「無い」と答える）
    Unreadable(std::io::Error),
}

// 理由付き allow: ACME 専用スレッドのファイル操作（データプレーン外）。
#[allow(clippy::disallowed_methods)]
fn placeholder_state(placeholder: &Path) -> PlaceholderState {
    match std::fs::symlink_metadata(placeholder) {
        Ok(_) => PlaceholderState::Present,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PlaceholderState::Absent,
        Err(e) => PlaceholderState::Unreadable(e),
    }
}

/// アカウントの鍵（PKCS#8）。無ければ作って置き場所へ書く（手伝いのスレッド）
fn account_key(st: &State) -> Result<Vec<u8>, String> {
    let path = Path::new(&st.cfg.storage_dir).join("account.key");
    if let Some(der) = read(&path) {
        return Ok(der);
    }
    let k = jws::AccountKey::generate()?;
    write_atomic(&path, k.pkcs8(), true)?;
    Ok(k.pkcs8().to_vec())
}

/// 発行した鍵と証明書を書く（手伝いのスレッド）
fn install(st: &State, key_pem: &str, chain: &str) -> Result<(), String> {
    // 鍵 → 証明書の順に書く（リローダーは両方の変化を見て読み直す）
    write_atomic(&st.key_path, key_pem.as_bytes(), true)?;
    write_atomic(&st.cert_path, chain.as_bytes(), false)?;
    let _ = remove(&Path::new(&st.cfg.storage_dir).join(PLACEHOLDER));
    // 即座に差し替える（定期確認を待たない）
    crate::config::TLS_RELOAD_FLAG.store(true, Ordering::SeqCst);
    Ok(())
}

/// 1 回の発行（発行のスレッド。ファイルは手伝いのスレッドに頼む）
fn issue_once(st: &State, files: &FileThread) -> Result<(), String> {
    let tls = files.ask(FileJob::TlsConfig)??;
    let http = crate::ctrl_http::HttpClient::with_tls_config(tls, Duration::from_secs(30));
    let key = jws::AccountKey::from_pkcs8(&files.ask(FileJob::AccountKey)??)?;
    let mut c = client::AcmeClient::new(&http, &key, &st.cfg.directory_url)?;
    c.account(&st.cfg.contact, st.cfg.accept_terms_of_service)?;
    let (chain, key_pem) = c.issue(
        &st.cfg.domains,
        Duration::from_secs(st.cfg.order_timeout_secs.max(30)),
    )?;
    files.ask(|reply| FileJob::Install {
        key_pem,
        chain,
        reply,
    })?
}

// 理由付き allow: ACME 専用スレッドのファイル操作（データプレーン外）。
#[allow(clippy::disallowed_methods)]
fn remove(p: &Path) -> std::io::Result<()> {
    std::fs::remove_file(p)
}

fn sleep_interruptible(d: Duration) {
    let mut left = d.as_millis() as u64;
    while left > 0 && !crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        let step = left.min(500);
        crate::server::cap_safe_sleep(Duration::from_millis(step));
        left -= step;
    }
}

fn run_loop(files: FileThread) {
    let Some(st) = STATE.get() else { return };
    // F-345: CA の応答を解析するので、ファイルを何も開けなくする（Landlock の無いときは何もしない）
    crate::security::landlock_deny_files_current_thread("ACME issuance");
    info!(
        "[ACME] managing a certificate for {:?} via {}",
        st.cfg.domains,
        // B-806: URL の利用者名・パスワードは伏せる
        crate::config::shown_url(&st.cfg.directory_url)
    );
    let mut retry = Duration::from_secs(5);
    while !crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        // 手伝いのスレッドが止まっていれば、発行を試みて同じ誤りを出す（間隔を空けて繰り返す）
        if files.ask(FileJob::NeedsIssue).unwrap_or(true) {
            match issue_once(st, &files) {
                Ok(()) => {
                    info!("[ACME] certificate installed: {}", st.cert_path.display());
                    retry = Duration::from_secs(5);
                }
                Err(e) => {
                    // B-806: CA の応答の URL・値を含み得るので 1 行にする
                    warn!(
                        "[ACME] issuance failed (retry in {:?}): {}",
                        retry,
                        crate::config::bounded_line(&e, crate::config::MAX_ERROR_DETAIL_BYTES)
                    );
                    sleep_interruptible(retry);
                    retry = (retry * 2).min(Duration::from_secs(3600));
                    continue;
                }
            }
        }
        sleep_interruptible(Duration::from_secs(st.cfg.check_interval_secs.max(60)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // B-325: 秘密は所有者だけ（unix は 0600、Windows は継承を切った DACL）で書く
    // 理由付き allow: 試験でファイルのモードを読む（データプレーン外）
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn secret_files_are_owner_only() {
        let _guard = created_lock();
        let dir = std::env::temp_dir().join(format!("veil-acme-b325-{}", std::process::id()));
        create_dir(&dir).unwrap();
        let key = dir.join("key.pem");
        write_atomic(&key, b"secret", true).unwrap();
        assert_eq!(read(&key).as_deref(), Some(&b"secret"[..]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let dmode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(dmode & 0o777, 0o700);
        }
        // 書き直せる（所有者が DACL で締め出されない）
        write_atomic(&key, b"secret2", true).unwrap();
        assert_eq!(read(&key).as_deref(), Some(&b"secret2"[..]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // B-462: Windows では一時ファイルを他のハンドルと共有しない（DACL を絞って閉じるまで、誰もデータを読めるハンドルを
    // 開けない）
    // 理由付き allow: 試験でファイルを作る（データプレーン外）
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn temp_files_are_not_shared_on_windows() {
        let _guard = created_lock();
        let dir = std::env::temp_dir().join(format!("veil-acme-b462-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        create_dir(&dir).unwrap();
        let (tmp, f) = create_temp(&dir, &dir.join("key.pem"), true).unwrap();
        let e = std::fs::File::open(&tmp).expect_err("a second handle must not open the temp file");
        // ERROR_SHARING_VIOLATION
        assert_eq!(e.raw_os_error(), Some(32), "{e}");
        drop(f);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // B-398: 一時ファイルの名前に置いたシンボリックリンクを辿らない（毎回新しい名前を O_EXCL で作る）
    // 理由付き allow: 試験でファイルを作る（データプレーン外）
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn temp_files_do_not_follow_planted_symlinks() {
        let _guard = created_lock();
        let dir = std::env::temp_dir().join(format!("veil-acme-b398-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        create_dir(&dir).unwrap();
        let victim = dir.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        // 以前の名前（.<名前>.tmp<pid>）に置いた罠
        let planted = dir.join(format!(".cert.pem.tmp{}", std::process::id()));
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        let cert = dir.join("cert.pem");
        write_atomic(&cert, b"new cert", false).unwrap();
        assert_eq!(read(&cert).as_deref(), Some(&b"new cert"[..]));
        assert_eq!(read(&victim).as_deref(), Some(&b"keep"[..]));
        // 一時ファイルは残らない（罠のリンクだけが残る）
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert_eq!(
            left,
            vec![planted.file_name().unwrap().to_string_lossy().into_owned()]
        );
        // ディレクトリへのシンボリックリンクの権限は変えない（辿らない）
        let other = dir.join("other");
        std::fs::create_dir(&other).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
            let link = dir.join("link");
            std::os::unix::fs::symlink(&other, &link).unwrap();
            create_dir(&link).unwrap();
            let mode = std::fs::metadata(&other).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- B-513: 降格する構成で、起動の準備が作った物を降格先へ渡す ----

    /// ディレクトリ・ファイルを作る試験を直列にする。`CREATED`（準備の間に作った物の控え。プロセスに 1 つ）を使う
    /// 試験の間に、ほかの試験が `create_dir`・`write_atomic` を呼ぶと、その分まで控えに入って数が合わなくなる
    /// （並列に回すコンテナのビルドの中の単体試験で落ちた）
    static CREATED_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn created_lock() -> std::sync::MutexGuard<'static, ()> {
        CREATED_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(unix)]
    fn tracked_count() -> Option<usize> {
        CREATED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|v| v.len())
    }

    // 作った段と書いたファイルだけを控え、降格先（ここでは自分自身）へ渡したら控えを手放す
    // 理由付き allow: 試験でディレクトリを作る（データプレーン外）
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn created_dirs_and_files_are_tracked_and_handed_over() {
        let _guard = created_lock();
        let base = std::env::temp_dir().join(format!("veil-acme-b513-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        *CREATED.lock().unwrap() = Some(Vec::new());

        // base は既にある。その下の 3 段だけを作る
        let storage = base.join("a").join("b").join("storage");
        create_dir(&storage).unwrap();
        assert_eq!(tracked_count(), Some(3));
        // もう一度呼んでも、既にある段は控えない
        create_dir(&storage).unwrap();
        assert_eq!(tracked_count(), Some(3));
        // 証明書のディレクトリ（新しく 1 段）とファイル 1 つ
        let cert = base.join("tls").join("cert.pem");
        write_atomic(&cert, b"pem", false).unwrap();
        assert_eq!(tracked_count(), Some(5));
        assert_eq!(read(&cert).as_deref(), Some(&b"pem"[..]));

        // SAFETY: 引数の無い読み取りだけの呼び出し
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        hand_over_created(Some((Some(uid), Some(gid)))).unwrap();
        assert_eq!(tracked_count(), None);
        // 準備の外で書いたファイルは控えない
        write_atomic(&base.join("tls").join("key.pem"), b"key", true).unwrap();
        assert_eq!(tracked_count(), None);
        // 降格しないときは控えを手放すだけ
        *CREATED.lock().unwrap() = Some(Vec::new());
        create_dir(&base.join("c")).unwrap();
        hand_over_created(None).unwrap();
        assert_eq!(tracked_count(), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    // B-663: 起動をやめるときも、控えた物を降格先（ここでは自分自身）へ渡して控えを手放す。降格先を解決する前に
    // やめたときは控えを手放すだけ。root でない試験では持ち主は自分のまま（root での確かめは nightly の
    // privileged_acme_files_are_handed_over_when_the_start_is_abandoned）
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn an_abandoned_start_hands_the_created_files_over() {
        use std::os::unix::fs::MetadataExt;
        let _guard = created_lock();
        let base = std::env::temp_dir().join(format!("veil-acme-b663-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        // SAFETY: 引数の無い読み取りだけの呼び出し
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };

        // 降格先を解決した後にやめた
        *CREATED.lock().unwrap() = Some(Vec::new());
        create_dir(&base.join("storage")).unwrap();
        write_atomic(&base.join("tls").join("key.pem"), b"key", true).unwrap();
        assert_eq!(tracked_count(), Some(3));
        hand_over_on_abandoned_start(Some(Some((Some(uid), Some(gid)))));
        assert_eq!(tracked_count(), None);
        let m = std::fs::metadata(base.join("tls").join("key.pem")).unwrap();
        assert_eq!((m.uid(), m.gid()), (uid, gid));

        // 降格しない構成でやめた・降格先を解決する前にやめた: 控えを手放すだけ
        for owner in [Some(None), None] {
            *CREATED.lock().unwrap() = Some(Vec::new());
            create_dir(&base.join(format!("c{}", owner.is_some()))).unwrap();
            assert_eq!(tracked_count(), Some(1));
            hand_over_on_abandoned_start(owner);
            assert_eq!(tracked_count(), None);
        }
        // 降格の直前に渡した後でやめても（控えが無い）何もしない
        hand_over_on_abandoned_start(Some(Some((Some(uid), Some(gid)))));
        assert_eq!(tracked_count(), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    // 持ち主を変えられないとき（root でない利用者が他人の uid へ）は、起動の失敗にできるようエラーを返す
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn hand_over_reports_a_failed_chown() {
        // SAFETY: 引数の無い読み取りだけの呼び出し
        if unsafe { libc::geteuid() } == 0 {
            return; // root は chown できる
        }
        let _guard = created_lock();
        let base = std::env::temp_dir().join(format!("veil-acme-b513c-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        *CREATED.lock().unwrap() = Some(Vec::new());
        create_dir(&base.join("storage")).unwrap();
        let e = hand_over_created(Some((Some(1), None))).unwrap_err();
        assert!(e.contains("cannot hand the ACME files"), "{e}");
        assert_eq!(tracked_count(), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    // 仮の証明書は短い期限で作る（目印を読めなくても、期限の確かめで発行に入る）
    #[test]
    fn placeholder_certificate_expires_within_the_renewal_window() {
        let (cert_pem, key_pem) = placeholder_certificate(&["veil.example".to_string()]).unwrap();
        assert!(key_pem.contains("PRIVATE KEY"));
        let not_after = x509::pem_not_after(cert_pem.as_bytes()).unwrap();
        let left = not_after - now_secs();
        assert!(
            (PLACEHOLDER_VALIDITY_SECS - 120..=PLACEHOLDER_VALIDITY_SECS + 120).contains(&left),
            "not_after is {left}s away"
        );
        // 既定の更新の猶予（30 日）より短い
        assert!(left < (AcmeConfig::default().renew_before_days as i64) * 86_400);
    }

    // 目印を確かめられない（置き場所を読めない）ときは「発行が要る」と見る。以前は `Path::exists` が「無い」と答え、
    // 期限の遠い仮の証明書のまま、発行に入らなかった
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn unreadable_placeholder_means_issue_is_needed() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: 引数の無い読み取りだけの呼び出し
        if unsafe { libc::geteuid() } == 0 {
            return; // root は権限の無いディレクトリも読める
        }
        let base = std::env::temp_dir().join(format!("veil-acme-b513p-{}", std::process::id()));
        let storage = base.join("storage");
        std::fs::create_dir_all(&storage).unwrap();
        // 期限の遠い証明書（rcgen の既定）と、読めない置き場所
        let params = rcgen::CertificateParams::new(vec!["veil.example".to_string()]).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let cert_path = base.join("cert.pem");
        std::fs::write(&cert_path, cert.pem()).unwrap();
        let st = State {
            cfg: AcmeConfig {
                storage_dir: storage.display().to_string(),
                ..Default::default()
            },
            cert_path,
            key_path: base.join("key.pem"),
        };
        // 目印が無く、証明書の期限が遠い → 発行は要らない
        assert!(matches!(
            placeholder_state(&storage.join(PLACEHOLDER)),
            PlaceholderState::Absent
        ));
        assert!(!needs_issue(&st));
        // 置き場所を読めない → 確かめられないので、発行が要る
        std::fs::set_permissions(&storage, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(matches!(
            placeholder_state(&storage.join(PLACEHOLDER)),
            PlaceholderState::Unreadable(_)
        ));
        assert!(needs_issue(&st));
        std::fs::set_permissions(&storage, std::fs::Permissions::from_mode(0o700)).unwrap();
        // 目印がある → 発行が要る
        std::fs::write(storage.join(PLACEHOLDER), b"1").unwrap();
        assert!(needs_issue(&st));
        let _ = std::fs::remove_dir_all(&base);
    }
}

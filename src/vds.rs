//! VDS（Veil Discovery Service）: 制御プレーンからのルート・アップストリームの動的配信（F-04）。
//!
//! Envoy の xDS の REST-JSON / State-of-the-World と同じ意味論の最小サブセット:
//!
//! - クライアント（veil）は `POST {server}/v1/discovery` に `DiscoveryRequest` を送る
//!   （`version_info`・`node`・`type_url`・`response_nonce`・`error_detail`）。
//! - 制御プレーンは `version_info` が手元と同じなら変化があるまで保留し（長輪詢）、
//!   タイムアウトしたら `304 Not Modified`。変化があれば `200` で `DiscoveryResponse`
//!   （`version_info`・`nonce`・`resources[]`）を返す。
//! - 適用に成功したら次の要求で新しい `version_info` を送る（ACK）。失敗したら前の
//!   `version_info` と `error_detail` を送る（NACK）。前の設定はそのまま残る。
//!
//! 受け取ったリソース（`type.veil.dev/veil.v1.Route` = `[[route]]`、`type.veil.dev/veil.v1.Upstream` =
//! `[upstreams.<name>]`）は 1 個のスナップショットとして「VDS オーバーレイ」に置き、設定ロードの単一
//! チョークポイント（`config_override::apply_to_toml_str`）で `route` 配列・`upstreams` 表を置き換える。
//! 既存のリロード経路（検証 → ArcSwap）をそのまま使うので、SIGHUP リロードでも同じオーバーレイが当たる。
//! 優先順位: config.toml < VDS < 環境変数 `VEIL_OVERRIDE_<n>` < CLI `--override`。
//! listen・TLS・L4 は対象外（再起動が必要なため）。
//!
//! 転送は 2 種類（`[vds] transport`）:
//!
//! - `"grpc"`（既定、F-199）: `veil.vds.v1.VeilDiscoveryService/StreamSnapshots` の双方向ストリーム
//!   （`proto/veil/vds/v1/vds.proto`、`src/vds_grpc.rs`）。サーバが版を押し出すので長輪詢の待ちが無い。
//! - `"rest"`: 上の `POST /v1/discovery` の長輪詢。
//!
//! 適用・ACK/NACK・状態は両者で共通（`apply_snapshot`・`record_applied`・`record_rejected`）。
//!
//! 通信は専用スレッドで行い、データプレーン（ワーカーのイベントループ）には一切触れない。
//!
//! F-345: 通信のスレッド（`veil-vds`）は制御プレーンの応答を解析するので、サンドボックスができたら Landlock でファイルを
//! 開けなくする。ファイルの仕事（`token_file` の読み直し・スナップショットの適用＝設定の読み直し）は、同時に作る
//! 手伝いのスレッド（`veil-vds-files`。Landlock の外）へ決まった頼みで渡す（`FileHelper`）。

use crate::config::SHUTDOWN_FLAG;
use ftlog::{error, info, warn};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// スナップショット全体の型（xDS の ADS 相当で、ルートとアップストリームを 1 回で配信する）。
pub const TYPE_SNAPSHOT: &str = "type.veil.dev/veil.v1.Snapshot";
/// `[[route]]` 1 件。
pub const TYPE_ROUTE: &str = "type.veil.dev/veil.v1.Route";
/// `[upstreams.<name>]` 1 件（`name` キーが表の名前）。
pub const TYPE_UPSTREAM: &str = "type.veil.dev/veil.v1.Upstream";

/// `[vds]` セクション。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct VdsConfig {
    pub enabled: bool,
    /// 制御プレーンの URL（`http://host:port[/base]` / `https://...`）。
    pub server: String,
    /// 制御プレーンを複数（冗長化、F-211）。指定すると `server` より優先し、つながらない・ストリームが
    /// 失敗したら次を試す（全部を 1 周したらバックオフ）。
    pub servers: Vec<String>,
    /// ノード ID（空ならホスト名）。
    pub node_id: String,
    pub cluster: String,
    /// Bearer トークンを読むファイル（要求ごとに読み直す。空なら送らない）。
    pub token_file: String,
    /// https の追加の信頼 CA（PEM、空なら `[tls_client] ca` のみ）。
    pub ca_cert: String,
    /// mTLS のクライアント証明書・鍵（PEM、両方指定したときだけ使う）。
    pub client_cert: String,
    pub client_key: String,
    /// 転送（`"grpc"` = gRPC の双方向ストリーム、`"rest"` = REST の長輪詢）。
    pub transport: String,
    /// gRPC の接続の TCP キープアライブ（秒、0 で無効）。応答が来ない長寿命のストリームで死活を見る。
    pub keepalive_secs: u64,
    /// 長輪詢の保留時間の上限（秒、制御プレーンへ伝える。REST）。
    pub poll_timeout_secs: u64,
    pub retry_initial_ms: u64,
    pub retry_max_ms: u64,
    /// 応答本文の上限（バイト）。
    pub max_response_bytes: usize,
    /// リソース数の上限。
    pub max_resources: usize,
    /// 起動時に最初のスナップショットを適用するまでリスナーを開かずに待つ上限（ミリ秒、0 = 待たない。F-211）。
    /// 期限を過ぎたらファイルの設定で開始する（Envoy の `initial_fetch_timeout` 相当）。
    pub initial_fetch_timeout_ms: u64,
}

impl Default for VdsConfig {
    fn default() -> Self {
        VdsConfig {
            enabled: false,
            server: String::new(),
            servers: Vec::new(),
            node_id: String::new(),
            cluster: String::new(),
            token_file: String::new(),
            ca_cert: String::new(),
            client_cert: String::new(),
            client_key: String::new(),
            transport: "grpc".into(),
            keepalive_secs: 30,
            poll_timeout_secs: 30,
            retry_initial_ms: 500,
            retry_max_ms: 30_000,
            max_response_bytes: 16 * 1024 * 1024,
            max_resources: 10_000,
            initial_fetch_timeout_ms: 0,
        }
    }
}

impl VdsConfig {
    /// 試す制御プレーンの一覧（`servers`、無ければ `server`）。
    pub fn server_list(&self) -> Vec<String> {
        if !self.servers.is_empty() {
            return self.servers.clone();
        }
        if self.server.is_empty() {
            return Vec::new();
        }
        vec![self.server.clone()]
    }
}

/// 制御プレーンの一覧を順に試す位置（失敗したら次へ。1 周したらバックオフする）。
pub(crate) struct ServerRotation {
    len: usize,
    idx: usize,
    fails: usize,
}

impl ServerRotation {
    pub(crate) fn new(len: usize) -> Self {
        ServerRotation {
            len: len.max(1),
            idx: 0,
            fails: 0,
        }
    }

    pub(crate) fn current(&self) -> usize {
        self.idx
    }

    /// 応答を受け取れた（1 周の数え直し）。
    pub(crate) fn succeeded(&mut self) {
        self.fails = 0;
    }

    /// 今の制御プレーンで失敗した。次へ進め、1 周したら `true`（バックオフしてから試す）。
    pub(crate) fn failed(&mut self) -> bool {
        self.idx = (self.idx + 1) % self.len;
        self.fails += 1;
        if self.fails >= self.len {
            self.fails = 0;
            return true;
        }
        false
    }
}

#[derive(Deserialize, Default)]
struct VdsRoot {
    #[serde(default)]
    vds: VdsConfig,
}

/// 設定ファイル（上書き込み）から `[vds]` を読む。
pub fn load_vds_config(path: &std::path::Path) -> std::io::Result<VdsConfig> {
    let text = crate::config::read_config_text(path)?;
    let root: VdsRoot = crate::config_override::apply_to_toml_str(&text)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(root.vds)
}

// ===================== オーバーレイ =====================

/// 受け取ったスナップショットを、設定の `route` 配列・`upstreams` 表へ当てる値に変換する。
///
/// 戻り値は `{ route = [...], upstreams = { name = {...} } }`（スナップショットに含まれる種類だけ）。
pub fn resources_to_overlay(resources: &[Value], max: usize) -> Result<toml::Value, String> {
    if resources.len() > max {
        return Err(format!(
            "too many resources: {} (max_resources = {})",
            resources.len(),
            max
        ));
    }
    let mut routes = Vec::new();
    let mut upstreams = toml::Table::new();
    let mut has_routes = false;
    let mut has_upstreams = false;
    for (i, r) in resources.iter().enumerate() {
        let obj = r
            .as_object()
            .ok_or_else(|| format!("resource[{}] must be an object", i))?;
        let ty = obj.get("@type").and_then(|t| t.as_str()).unwrap_or("");
        let mut body = obj.clone();
        body.remove("@type");
        match ty {
            TYPE_ROUTE => {
                has_routes = true;
                body.remove("name");
                routes.push(
                    json_to_toml(Value::Object(body))
                        .map_err(|e| format!("resource[{}]: {}", i, e))?,
                );
            }
            TYPE_UPSTREAM => {
                has_upstreams = true;
                let name = body
                    .remove("name")
                    .and_then(|n| n.as_str().map(|s| s.to_string()))
                    .ok_or_else(|| format!("resource[{}]: upstream requires a 'name'", i))?;
                upstreams.insert(
                    name,
                    json_to_toml(Value::Object(body))
                        .map_err(|e| format!("resource[{}]: {}", i, e))?,
                );
            }
            other => return Err(format!("resource[{}]: unknown @type '{}'", i, other)),
        }
    }
    let mut overlay = toml::Table::new();
    // 空のスナップショット（resources = []）は「ルート・アップストリームとも空」を意味する（SotW）。
    if has_routes || resources.is_empty() {
        overlay.insert("route".into(), toml::Value::Array(routes));
    }
    if has_upstreams || resources.is_empty() {
        overlay.insert("upstreams".into(), toml::Value::Table(upstreams));
    }
    Ok(toml::Value::Table(overlay))
}

/// JSON 値を TOML 値に変換する（`null` は取り除く。TOML に null は無い）。
fn json_to_toml(v: Value) -> Result<toml::Value, String> {
    Ok(match v {
        Value::Null => return Err("null is not allowed".into()),
        Value::Bool(b) => toml::Value::Boolean(b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                toml::Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                toml::Value::Float(f)
            } else {
                return Err(format!("number out of range: {}", n));
            }
        }
        Value::String(s) => toml::Value::String(s),
        Value::Array(a) => toml::Value::Array(
            a.into_iter()
                .filter(|x| !x.is_null())
                .map(json_to_toml)
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(o) => {
            let mut t = toml::Table::new();
            for (k, v) in o {
                if v.is_null() {
                    continue;
                }
                t.insert(k, json_to_toml(v)?);
            }
            toml::Value::Table(t)
        }
    })
}

/// オーバーレイを設定の値木へ当てる（`config_override::apply_to_toml_str` から呼ばれる）。
pub fn apply_overlay(root: &mut toml::Value, overlay: &toml::Value) {
    let (Some(root), Some(ov)) = (root.as_table_mut(), overlay.as_table()) else {
        return;
    };
    for key in ["route", "upstreams"] {
        if let Some(v) = ov.get(key) {
            root.insert(key.into(), v.clone());
        }
    }
}

// ===================== 状態・ループ =====================

/// 現在の VDS の状態（ログ・管理用）。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct VdsStatus {
    pub connected: bool,
    /// 今つないでいる（最後に試した）制御プレーン。
    pub server: String,
    pub version_info: String,
    pub last_error: Option<String>,
    pub updates_acked: u64,
    pub updates_nacked: u64,
    /// 最後に適用・拒否した時刻（UNIX 秒）。
    pub last_update_unix: Option<u64>,
}

static STATUS: std::sync::Mutex<Option<VdsStatus>> = std::sync::Mutex::new(None);

/// 現在の状態（VDS 無効なら `None`）。
pub fn status() -> Option<VdsStatus> {
    STATUS.lock().unwrap().clone()
}

/// 管理エンドポイント（`GET {path_prefix}/vds`）の JSON。VDS が無効なら `{"enabled":false}`。
pub fn status_json() -> String {
    match status() {
        Some(s) => {
            let mut v = serde_json::to_value(&s).unwrap_or_else(|_| json!({}));
            v["enabled"] = json!(true);
            v.to_string()
        }
        None => "{\"enabled\":false}".into(),
    }
}

fn update_status(f: impl FnOnce(&mut VdsStatus)) {
    let mut g = STATUS.lock().unwrap();
    f(g.get_or_insert_with(VdsStatus::default));
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 最初のスナップショットを適用したか（`initial_fetch_timeout_ms` の待ち）。
static INITIAL: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// The way the start-up wait for the first snapshot (`initial_fetch_timeout_ms`) ended, as returned by
/// [`spawn_if_enabled`].
// B-597: 「適用した」「期限を過ぎた」「停止を求められた」を分ける（以前は適用したかの bool だけで、停止で待ちを
// 抜けたときも期限切れの警告を出し、待ち受けを開いてから止まっていた）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialSnapshot {
    /// There was no wait: VDS is disabled, `initial_fetch_timeout_ms` is 0, or VDS did not start (the reason
    /// has been logged).
    NotWaited,
    /// The first snapshot was applied in time.
    Applied,
    /// The time limit passed without a snapshot; the server starts with the file configuration.
    TimedOut,
    /// A stop (SIGINT, SIGTERM or a shutdown request) came during the wait; the caller must end the start
    /// without opening the listeners.
    StopRequested,
}

/// 最初のスナップショットの適用を `timeout` まで待つ（起動時だけ）。
fn wait_initial(timeout: Duration) -> InitialSnapshot {
    wait_initial_on(&INITIAL, &SHUTDOWN_FLAG, timeout)
}

/// `wait_initial` の本体。単体試験はプロセスで共有の状態と停止の印の代わりを渡す（`SHUTDOWN_FLAG` を立てると
/// 同じプロセスのほかの試験が止まる）。
fn wait_initial_on(
    initial: &(std::sync::Mutex<bool>, std::sync::Condvar),
    stop: &std::sync::atomic::AtomicBool,
    timeout: Duration,
) -> InitialSnapshot {
    let deadline = std::time::Instant::now() + timeout;
    let mut done = initial.0.lock().unwrap();
    while !*done && !stop.load(Ordering::Relaxed) {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        // 停止を見逃さないよう短い間隔で起きる
        let step = (deadline - now).min(Duration::from_millis(200));
        done = initial.1.wait_timeout(done, step).unwrap().0;
    }
    // B-597: 停止の要求を先に見る（同じ時に適用していても、止めるサーバの待ち受けは開かない）
    if stop.load(Ordering::Relaxed) {
        InitialSnapshot::StopRequested
    } else if *done {
        InitialSnapshot::Applied
    } else {
        InitialSnapshot::TimedOut
    }
}

/// Starts the subscription to the control plane on a dedicated thread when `[vds] enabled = true`.
///
/// With `initial_fetch_timeout_ms` > 0 it then blocks until the first snapshot is applied, the time limit
/// passes or a stop is requested, and returns which of these happened (the listeners are not open yet).
// 待ちの終わり方（B-597 で確かめた）:
// - 設定の誤り（`[vds]` を読めない・server が無い・URL の誤り・transport の誤り）、REST の TLS の準備の失敗、
//   スレッドを作れない: error を出して VDS を始めず、待たない（`NotWaited`。ファイルの設定ですぐ起動を続ける）。
// - 待ちの間に VDS のスレッドが終わる（gRPC の TLS の準備の失敗〈`vds_grpc::run_async`〉・panic）: 待ちは期限まで
//   続き、`TimedOut`（期限切れの警告を出してファイルの設定で始める）。スレッドの終わりは待ちを起こさない。
// - 制御プレーンに繋がらない・スナップショットを拒否した（NACK）: 適用するまで待つので、期限までに適用が無ければ `TimedOut`。
// - 停止の合図（SIGTERM・SIGINT・`veil::shutdown()`）: `StopRequested`（200ms 以内に抜ける）。
//
// `security` は起動の `[security]`（Landlock を掛ける設定なら、スナップショットの memory のルートを許可の下に限る。B-657）。
// `drop_to` は特権の降格先（`system::PrivilegeIds::drop_target`。降格しないなら `None`）。Linux では、スナップショットの
// 適用は降格の前（最初のスナップショットの待ちの間）でも降格先のファイルの身元で読む（B-657）。
pub fn spawn_if_enabled(
    config_path: PathBuf,
    security: &crate::config::GlobalSecurityConfig,
    drop_to: Option<DropTarget>,
) -> InitialSnapshot {
    let cfg = match load_vds_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            error!("[VDS] failed to read [vds]: {}", e);
            return InitialSnapshot::NotWaited;
        }
    };
    if !cfg.enabled {
        return InitialSnapshot::NotWaited;
    }
    let servers = cfg.server_list();
    if servers.is_empty() {
        error!("[VDS] vds.server (or vds.servers) is required");
        return InitialSnapshot::NotWaited;
    }
    for s in &servers {
        if let Err(e) = crate::ctrl_http::parse_url(s) {
            error!("[VDS] vds.server '{}': {}", s, e);
            return InitialSnapshot::NotWaited;
        }
    }
    let wait = Duration::from_millis(cfg.initial_fetch_timeout_ms);
    if cfg.transport != "grpc" && cfg.transport != "rest" {
        error!(
            "[VDS] vds.transport must be \"grpc\" or \"rest\" (got \"{}\")",
            cfg.transport
        );
        return InitialSnapshot::NotWaited;
    }
    // F-345: ファイルの仕事を引き受けるスレッド（VDS のスレッドと同じく、サンドボックスの前に作るので Landlock の外）
    let files = match FileHelper::spawn(
        cfg.token_file.clone(),
        config_path,
        security.clone(),
        drop_to,
    ) {
        Ok(f) => f,
        Err(e) => {
            error!("[VDS] failed to spawn the VDS file thread: {}", e);
            return InitialSnapshot::NotWaited;
        }
    };
    // F-345: 制御プレーンの名前解決のスレッドも、ここ（サンドボックスの前・ファイルを開けなくする前）で作る
    crate::ctrl_http::start_resolver();
    if cfg.transport == "grpc" {
        start_status(&servers[0]);
        let spawned = std::thread::Builder::new()
            .name("veil-vds".into())
            .spawn(move || crate::vds_grpc::run(cfg, files));
        if let Err(e) = spawned {
            error!("[VDS] failed to spawn the VDS thread: {}", e);
            return InitialSnapshot::NotWaited;
        }
        return wait_initial_snapshot(wait);
    }
    let tls = crate::ctrl_http::TlsOptions {
        ca_cert: Some(cfg.ca_cert.clone()),
        client_cert: Some(cfg.client_cert.clone()),
        client_key: Some(cfg.client_key.clone()),
    };
    let client = match crate::ctrl_http::HttpClient::new(
        &tls,
        Duration::from_secs(cfg.poll_timeout_secs.max(1) + 15),
    ) {
        Ok(c) => c,
        Err(e) => {
            error!("[VDS] TLS setup failed: {}", e);
            return InitialSnapshot::NotWaited;
        }
    };
    start_status(&servers[0]);
    let spawned = std::thread::Builder::new()
        .name("veil-vds".into())
        .spawn(move || run_loop(cfg, client, files));
    if let Err(e) = spawned {
        error!("[VDS] failed to spawn the VDS thread: {}", e);
        return InitialSnapshot::NotWaited;
    }
    wait_initial_snapshot(wait)
}

fn start_status(server: &str) {
    update_status(|s| s.server = server.to_string());
    #[cfg(feature = "metrics")]
    crate::metrics::vds_set_connected(false);
}

/// `initial_fetch_timeout_ms` > 0 なら、最初のスナップショットを適用するまで起動を止める（リスナーはまだ開いていない）。
fn wait_initial_snapshot(wait: Duration) -> InitialSnapshot {
    if wait.is_zero() {
        return InitialSnapshot::NotWaited;
    }
    info!(
        "[VDS] waiting up to {} ms for the initial snapshot before opening listeners",
        wait.as_millis()
    );
    let outcome = wait_initial(wait);
    match outcome {
        InitialSnapshot::Applied => info!("[VDS] initial snapshot applied; starting"),
        InitialSnapshot::TimedOut => warn!(
            "[VDS] no snapshot within initial_fetch_timeout_ms ({} ms); starting with the file configuration",
            wait.as_millis()
        ),
        // B-597: 期限は過ぎていないので上の警告は出さない（起動をやめたことは呼び出し側の run_server が出す）
        InitialSnapshot::StopRequested | InitialSnapshot::NotWaited => {}
    }
    outcome
}

pub(crate) fn node_id(cfg: &VdsConfig) -> String {
    if !cfg.node_id.is_empty() {
        return cfg.node_id.clone();
    }
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "veil".into())
}

fn run_loop(cfg: VdsConfig, client: crate::ctrl_http::HttpClient, files: FileHelper) {
    let node = node_id(&cfg);
    let servers = cfg.server_list();
    let mut rot = ServerRotation::new(servers.len());
    info!(
        "[VDS] subscribing to {} as node '{}'",
        servers.join(", "),
        node
    );
    let mut version_info = String::new();
    let mut nonce = String::new();
    let mut error_detail: Option<String> = None;
    let mut backoff = cfg.retry_initial_ms.max(50);
    while !SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        // F-345: 制御プレーンの応答を解析するので、サンドボックスができたらファイルを何も開けなくする（起動の待ちの間は
        // まだ ruleset が無いので外のまま。掛けた後は印を見るだけ）
        crate::security::landlock_deny_files_current_thread("VDS");
        let mut req = json!({
            "version_info": version_info,
            "node": {
                "id": node,
                "cluster": cfg.cluster,
                "user_agent_name": "veil",
                "user_agent_version": env!("CARGO_PKG_VERSION"),
            },
            "type_url": TYPE_SNAPSHOT,
            "response_nonce": nonce,
            "poll_timeout_secs": cfg.poll_timeout_secs,
        });
        if let Some(msg) = &error_detail {
            req["error_detail"] = json!({ "code": 3, "message": msg });
        }
        let token = files.token();
        let body = serde_json::to_vec(&req).unwrap_or_default();
        // NACK は 1 回だけ伝える（制御プレーンは拒否された版を内容が変わるまで送り直さない）
        error_detail = None;
        let server = &servers[rot.current()];
        let url = format!("{}/v1/discovery", server.trim_end_matches('/'));
        let auth = token.as_ref().map(|t| format!("Bearer {}", t));
        let mut headers: Vec<(&str, &str)> = vec![
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ];
        if let Some(a) = &auth {
            headers.push(("Authorization", a.as_str()));
        }
        match client.request("POST", &url, &headers, &body, cfg.max_response_bytes) {
            Ok(r) if r.status == 304 => {
                backoff = cfg.retry_initial_ms.max(50);
                rot.succeeded();
                record_connection_to(server);
            }
            Ok(r) if r.status == 200 => {
                backoff = cfg.retry_initial_ms.max(50);
                rot.succeeded();
                record_connection_to(server);
                match handle_response(&r.body, &cfg, &files) {
                    Ok((v, n)) => {
                        record_applied(&v);
                        version_info = v;
                        nonce = n;
                        error_detail = None;
                    }
                    Err((n, e)) => {
                        // NACK: 前の version_info のまま error_detail を返す（前の設定は残る）
                        record_rejected(&version_info, &e);
                        nonce = n;
                        error_detail = Some(e);
                    }
                }
                // ACK/NACK はすぐ次の要求で伝える
                continue;
            }
            Ok(r) => {
                warn!(
                    "[VDS] control plane returned {}: {}",
                    r.status,
                    String::from_utf8_lossy(&r.body[..r.body.len().min(200)])
                );
                record_connection(false, Some(format!("HTTP {}", r.status)));
                // 制御プレーンが替わったら nonce は意味を持たない（版は SotW なのでそのまま伝える）
                nonce.clear();
                if rot.failed() {
                    sleep_backoff(&mut backoff, cfg.retry_max_ms);
                }
            }
            Err(e) => {
                warn!("[VDS] request to {} failed: {}", server, e);
                record_connection(false, Some(e));
                nonce.clear();
                if rot.failed() {
                    sleep_backoff(&mut backoff, cfg.retry_max_ms);
                }
            }
        }
    }
    info!("[VDS] stopped");
}

/// 適用に成功した版を記録する（ACK の前）。
pub(crate) fn record_applied(version_info: &str) {
    info!("[VDS] applied snapshot version '{}'", version_info);
    let now = unix_now();
    update_status(|s| {
        s.connected = true;
        s.version_info = version_info.to_string();
        s.last_error = None;
        s.updates_acked += 1;
        s.last_update_unix = Some(now);
    });
    #[cfg(feature = "metrics")]
    crate::metrics::vds_record_update(Some(version_info), now);
    let mut done = INITIAL.0.lock().unwrap();
    if !*done {
        *done = true;
        INITIAL.1.notify_all();
    }
}

/// 拒否した版を記録する（NACK の前）。
pub(crate) fn record_rejected(kept_version: &str, error: &str) {
    warn!(
        "[VDS] rejected snapshot (keeping version '{}'): {}",
        kept_version, error
    );
    let now = unix_now();
    update_status(|s| {
        s.last_error = Some(error.to_string());
        s.updates_nacked += 1;
        s.last_update_unix = Some(now);
    });
    #[cfg(feature = "metrics")]
    crate::metrics::vds_record_update(None, now);
}

/// 接続状態を記録する。
pub(crate) fn record_connection(connected: bool, error: Option<String>) {
    update_status(|s| {
        s.connected = connected;
        if error.is_some() {
            s.last_error = error;
        }
    });
    #[cfg(feature = "metrics")]
    crate::metrics::vds_set_connected(connected);
}

/// `server` から応答を受け取れた（接続中）。
pub(crate) fn record_connection_to(server: &str) {
    update_status(|s| {
        s.connected = true;
        if s.server != server {
            s.server = server.to_string();
        }
    });
    #[cfg(feature = "metrics")]
    crate::metrics::vds_set_connected(true);
}

fn sleep_backoff(backoff: &mut u64, max: u64) {
    let mut left = *backoff;
    while left > 0 && !SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        let step = left.min(200);
        crate::server::cap_safe_sleep(Duration::from_millis(step));
        left -= step;
    }
    *backoff = (*backoff * 2).min(max.max(100));
}

#[derive(Deserialize)]
struct DiscoveryResponse {
    version_info: String,
    #[serde(default)]
    nonce: String,
    #[serde(default)]
    type_url: String,
    #[serde(default)]
    resources: Vec<Value>,
}

/// スナップショットを検証・適用する。成功は (version_info, nonce)、失敗は (nonce, 理由)。
fn handle_response(
    body: &[u8],
    cfg: &VdsConfig,
    files: &FileHelper,
) -> Result<(String, String), (String, String)> {
    let resp: DiscoveryResponse = serde_json::from_slice(body)
        .map_err(|e| (String::new(), format!("invalid DiscoveryResponse: {}", e)))?;
    apply_snapshot(
        resp.version_info,
        resp.nonce,
        &resp.type_url,
        &resp.resources,
        cfg,
        files,
    )
}

/// スナップショットを検証・適用する（REST・gRPC 共通）。`resources` は REST 版の形
/// （`@type`・`name` と本体のキーを持つオブジェクト）。成功は (version_info, nonce)、失敗は (nonce, 理由)。
/// オーバーレイを作るまでは VDS のスレッド、適用（設定の読み直し）は手伝いのスレッドで行う（F-345）。
pub(crate) fn apply_snapshot(
    version_info: String,
    nonce: String,
    type_url: &str,
    resources: &[Value],
    cfg: &VdsConfig,
    files: &FileHelper,
) -> Result<(String, String), (String, String)> {
    if !type_url.is_empty() && type_url != TYPE_SNAPSHOT {
        return Err((nonce, format!("unexpected type_url '{}'", type_url)));
    }
    let overlay =
        resources_to_overlay(resources, cfg.max_resources).map_err(|e| (nonce.clone(), e))?;
    files.apply(overlay).map_err(|e| (nonce.clone(), e))?;
    Ok((version_info, nonce))
}

// ===================== ファイルの手伝い（F-345） =====================

/// VDS のスレッドの、ファイルの仕事を引き受けるスレッド（`veil-vds-files`。Landlock の外）への窓口。
///
/// VDS のスレッドは制御プレーンの応答（HTTP/1.1・HTTP/2・JSON・protobuf）を解析するので、サンドボックスができたら
/// ファイルを何も開けなくする（`security::landlock_deny_files_current_thread`）。頼めるのは `token_file` の読み直しと
/// スナップショットの適用の 2 つだけで、読むパス（`token_file`・設定のファイル）は手伝いの側が持つ。適用で読む
/// ファイルはスナップショットが決めるので、Landlock を掛ける設定では memory のルートをワーカーの読める場所に限る（B-657）。
pub(crate) struct FileHelper {
    tx: std::sync::mpsc::Sender<FileJob>,
    /// `token_file` が空（読まない）
    no_token: bool,
}

enum FileJob {
    Token(std::sync::mpsc::SyncSender<Option<String>>),
    Apply(toml::Value, std::sync::mpsc::SyncSender<Result<(), String>>),
}

/// 手伝いのスレッドが止まっている（頼みを受けない）ときの誤り
const FILE_THREAD_GONE: &str = "the VDS file thread has stopped";

/// 特権の降格先（uid, gid）。`None` の要素は変えない（`system::PrivilegeIds::drop_target` と同じ形）
pub type DropTarget = (Option<u32>, Option<u32>);

impl FileHelper {
    /// 手伝いのスレッドを作る。VDS のスレッドを作る所（サンドボックスの前）から呼ぶ（Landlock は作るスレッドへ継がれる
    /// ので、後で作ると設定・鍵を読めない）。VDS のスレッドが窓口を落とすと終わる。
    ///
    /// B-657: 降格する構成（`drop_to`）では、Linux の手伝いは始めに降格先のファイルの身元（fsuid・fsgid・補助グループ
    /// 無し）になる。最初のスナップショットの待ちは降格の前なので、以前は root のままスナップショットを適用し、
    /// 制御プレーンが降格先の読めないファイル（root だけが読める鍵など）を memory のルートで読ませて配信させられた。
    /// 身元になれなければスナップショットを適用せずに拒む（NACK）。
    fn spawn(
        token_file: String,
        config_path: PathBuf,
        security: crate::config::GlobalSecurityConfig,
        drop_to: Option<DropTarget>,
    ) -> std::io::Result<FileHelper> {
        let (tx, rx) = std::sync::mpsc::channel::<FileJob>();
        let no_token = token_file.is_empty();
        std::thread::Builder::new()
            .name("veil-vds-files".into())
            .spawn(move || {
                let identity = take_drop_file_identity(drop_to);
                if let Err(e) = &identity {
                    error!("[VDS] {}; snapshots will be rejected", e);
                }
                for job in rx {
                    match job {
                        FileJob::Token(reply) => {
                            let _ = reply.send(read_token(&token_file));
                        }
                        FileJob::Apply(overlay, reply) => {
                            let applied = match &identity {
                                Ok(()) => apply_overlay_file_side(overlay, &config_path, &security),
                                Err(e) => Err(e.clone()),
                            };
                            let _ = reply.send(applied);
                        }
                    }
                }
            })?;
        Ok(FileHelper { tx, no_token })
    }

    /// `token_file` を読み直す（空の設定・読めないときは `None`）。要求ごと（REST）・接続ごと（gRPC）に呼ぶ
    pub(crate) fn token(&self) -> Option<String> {
        if self.no_token {
            return None;
        }
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        if self.tx.send(FileJob::Token(reply)).is_err() {
            warn!("[VDS] cannot read token_file: {}", FILE_THREAD_GONE);
            return None;
        }
        rx.recv().ok().flatten()
    }

    /// オーバーレイを当てて設定を読み直す（失敗したら前のオーバーレイへ戻す）。誤りは NACK の文になる
    pub(crate) fn apply(&self, overlay: toml::Value) -> Result<(), String> {
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        self.tx
            .send(FileJob::Apply(overlay, reply))
            .map_err(|_| FILE_THREAD_GONE.to_string())?;
        rx.recv().map_err(|_| FILE_THREAD_GONE.to_string())?
    }
}

/// `token_file` を読む（手伝いのスレッド。Kubernetes の Secret の `..data` の付け替えも、毎回パスから開くので追う）
fn read_token(token_file: &str) -> Option<String> {
    match crate::ctrl_http::read_file(token_file) {
        Ok(t) => Some(String::from_utf8_lossy(&t).trim().to_string()),
        Err(e) => {
            warn!("[VDS] cannot read token_file {}: {}", token_file, e);
            None
        }
    }
}

/// 手伝いのスレッドを、降格先のファイルの身元にする（B-657。Linux）。
///
/// fsuid・fsgid と補助グループはスレッドごとの資格なので、このスレッドだけが変わる（プロセスの uid は変えず、
/// ほかのスレッドは root のまま起動を続ける）。fsuid を 0 以外にすると、カーネルはこのスレッドの実効のファイルの
/// 権限（`CAP_DAC_OVERRIDE`・`CAP_DAC_READ_SEARCH` 等）も外すので、読めるのは降格先が読めるものだけになる。降格
/// （`system::drop_privileges`）は後で全スレッドの uid・gid・補助グループを同じ値にする（glibc・musl は全スレッドへ広げる）
/// ので、降格の後も変わらない。グループだけを指定した構成は降格の後も uid 0 なので、fsuid は変えない（同じ）。
#[cfg(target_os = "linux")]
fn take_drop_file_identity(drop_to: Option<DropTarget>) -> Result<(), String> {
    let Some((uid, gid)) = drop_to else {
        return Ok(());
    };
    let fail = |what: &str, e: std::io::Error| {
        format!("the VDS file thread cannot take the file identity of the privilege drop target ({what}: {e})")
    };
    // 補助グループを外す。libc の setgroups は全スレッドへ広げるので、syscall を直に呼ぶ（このスレッドだけ）
    #[cfg(any(target_arch = "x86", target_arch = "arm"))]
    let setgroups = libc::SYS_setgroups32;
    #[cfg(not(any(target_arch = "x86", target_arch = "arm")))]
    let setgroups = libc::SYS_setgroups;
    // SAFETY: 0 個のグループ（null の配列）を渡すだけ。呼んだスレッドの資格だけが変わる
    if unsafe { libc::syscall(setgroups, 0, std::ptr::null::<libc::gid_t>()) } != 0 {
        return Err(fail(
            "clearing the supplementary groups",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: 引数の無い読み取り（0 個なら配列を読まない）
    if unsafe { libc::getgroups(0, std::ptr::null_mut()) } != 0 {
        return Err(fail(
            "clearing the supplementary groups",
            std::io::Error::other("groups are still set"),
        ));
    }
    // setfsgid・setfsuid は誤りを返さない（前の値を返す）。無効な値（-1）を渡すと変えずに今の値を返すので、それで確かめる
    if let Some(gid) = gid {
        // SAFETY: 値を渡すだけ。呼んだスレッドの fsgid だけが変わる
        let now = unsafe {
            libc::setfsgid(gid);
            libc::setfsgid(libc::gid_t::MAX)
        };
        if now as libc::gid_t != gid {
            return Err(fail(
                "setfsgid",
                std::io::Error::other(format!("fsgid is {now}, not {gid}")),
            ));
        }
    }
    if let Some(uid) = uid {
        // SAFETY: 値を渡すだけ。呼んだスレッドの fsuid だけが変わる
        let now = unsafe {
            libc::setfsuid(uid);
            libc::setfsuid(libc::uid_t::MAX)
        };
        if now as libc::uid_t != uid {
            return Err(fail(
                "setfsuid",
                std::io::Error::other(format!("fsuid is {now}, not {uid}")),
            ));
        }
    }
    Ok(())
}

/// Linux 以外にはスレッドごとのファイルの身元が無いので何もしない（最初のスナップショットの待ちの間の適用は、降格の前の
/// 利用者で読む。B-664）
#[cfg(not(target_os = "linux"))]
fn take_drop_file_identity(_drop_to: Option<DropTarget>) -> Result<(), String> {
    Ok(())
}

/// オーバーレイの適用（手伝いのスレッド）: B-657 の確かめ → 差し替え → 設定の読み直し（失敗したら戻す）
fn apply_overlay_file_side(
    overlay: toml::Value,
    config_path: &std::path::Path,
    security: &crate::config::GlobalSecurityConfig,
) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    // B-657: 環境変数・CLI の上書きは VDS の上に当たるので、当てた後のルートで確かめる
    crate::config::vds_snapshot_files_outside_landlock(config_path, &overlay, security, &cwd)?;
    let previous = crate::config_override::swap_vds_overlay(Some(Arc::new(overlay)));
    if let Err(e) = crate::config::reload_config(config_path) {
        // 失敗: オーバーレイを戻す（現在の設定は reload 失敗で変わっていない）
        crate::config_override::swap_vds_overlay(previous);
        return Err(e.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Condvar, Mutex};

    /// B-657: 降格しない構成では何もしない。降格先のファイルの身元になれないとき（root でなく補助グループを外せない）は
    /// 誤りを返す（手伝いはスナップショットを適用せずに拒む）。root で回すと資格が変わるので、root では後半を確かめない
    /// （root での動きは自己完結型 E2E `privileged_b657_…` が確かめる）
    #[cfg(target_os = "linux")]
    #[test]
    fn drop_file_identity_fails_closed_without_privileges() {
        assert_eq!(take_drop_file_identity(None), Ok(()));
        // SAFETY: 引数の無い読み取り
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        // SAFETY: 引数の無い読み取り
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        // 資格はスレッドごとなので、別のスレッドで試す
        let r = std::thread::spawn(move || take_drop_file_identity(Some((Some(uid), Some(gid)))))
            .join()
            .unwrap();
        let e = r.unwrap_err();
        assert!(e.contains("supplementary groups"), "{e}");
    }

    /// B-597: 最初のスナップショットの待ちは、適用・期限切れ・停止の要求を分けて返す。停止は適用より先に見る。
    #[test]
    // 理由付き allow: 試験の中で、印を立てる側のスレッドを少し遅らせる
    #[allow(clippy::disallowed_methods)]
    fn initial_wait_distinguishes_applied_timeout_and_stop() {
        // 期限切れ
        let state = (Mutex::new(false), Condvar::new());
        let stop = AtomicBool::new(false);
        let t = std::time::Instant::now();
        assert_eq!(
            wait_initial_on(&state, &stop, Duration::from_millis(50)),
            InitialSnapshot::TimedOut
        );
        assert!(t.elapsed() >= Duration::from_millis(50));

        // 適用済み
        let state = (Mutex::new(true), Condvar::new());
        assert_eq!(
            wait_initial_on(&state, &stop, Duration::from_secs(30)),
            InitialSnapshot::Applied
        );

        // 待ちの途中で適用される（別のスレッドが印を立てて起こす）
        let state = std::sync::Arc::new((Mutex::new(false), Condvar::new()));
        let s2 = std::sync::Arc::clone(&state);
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            *s2.0.lock().unwrap() = true;
            s2.1.notify_all();
        });
        assert_eq!(
            wait_initial_on(&state, &stop, Duration::from_secs(30)),
            InitialSnapshot::Applied
        );
        setter.join().unwrap();

        // 待ちの途中で停止を求められる: 期限（30 秒）を待たずに抜ける
        let state = (Mutex::new(false), Condvar::new());
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = std::sync::Arc::clone(&stop);
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            stop2.store(true, Ordering::SeqCst);
        });
        let t = std::time::Instant::now();
        assert_eq!(
            wait_initial_on(&state, &stop, Duration::from_secs(30)),
            InitialSnapshot::StopRequested
        );
        assert!(t.elapsed() < Duration::from_secs(5));
        stopper.join().unwrap();

        // 停止の要求は適用より先に見る（止めるサーバの待ち受けを開かない）
        let state = (Mutex::new(true), Condvar::new());
        let stop = AtomicBool::new(true);
        assert_eq!(
            wait_initial_on(&state, &stop, Duration::from_secs(30)),
            InitialSnapshot::StopRequested
        );
    }

    #[test]
    fn resources_become_overlay() {
        let res = vec![
            json!({"@type": TYPE_ROUTE, "name": "r1",
                   "conditions": {"path": "/a"}, "action": {"type": "Proxy", "upstream": "pool"}}),
            json!({"@type": TYPE_UPSTREAM, "name": "pool", "servers": ["127.0.0.1:1"], "x": null}),
        ];
        let ov = resources_to_overlay(&res, 10).unwrap();
        assert_eq!(ov["route"][0]["conditions"]["path"].as_str(), Some("/a"));
        assert!(ov["route"][0].get("name").is_none());
        assert_eq!(
            ov["upstreams"]["pool"]["servers"][0].as_str(),
            Some("127.0.0.1:1")
        );
        assert!(ov["upstreams"]["pool"].get("x").is_none());

        let mut root: toml::Value = toml::from_str(
            "[server]\nlisten = \"x\"\n[[route]]\naction = { type = \"File\", path = \"/\" }\n",
        )
        .unwrap();
        apply_overlay(&mut root, &ov);
        assert_eq!(root["route"].as_array().unwrap().len(), 1);
        assert_eq!(root["route"][0]["conditions"]["path"].as_str(), Some("/a"));
        assert_eq!(root["server"]["listen"].as_str(), Some("x"));
    }

    #[test]
    fn server_list_and_rotation() {
        let mut c = VdsConfig {
            server: "http://a".into(),
            ..Default::default()
        };
        assert_eq!(c.server_list(), vec!["http://a".to_string()]);
        c.servers = vec!["http://b".into(), "http://c".into()];
        assert_eq!(
            c.server_list(),
            vec!["http://b".to_string(), "http://c".to_string()]
        );
        c.servers.clear();
        c.server.clear();
        assert!(c.server_list().is_empty());

        // 失敗したら次へ。全部を 1 周したらバックオフ（true）
        let mut r = ServerRotation::new(3);
        assert_eq!(r.current(), 0);
        assert!(!r.failed());
        assert_eq!(r.current(), 1);
        r.succeeded();
        assert!(!r.failed());
        assert!(!r.failed());
        assert!(r.failed());
        assert_eq!(r.current(), 1);
        let mut one = ServerRotation::new(1);
        assert!(one.failed());
        assert_eq!(one.current(), 0);
    }

    #[test]
    fn overlay_limits_and_errors() {
        let res = vec![json!({"@type": TYPE_ROUTE}); 3];
        assert!(resources_to_overlay(&res, 2)
            .unwrap_err()
            .contains("too many"));
        assert!(resources_to_overlay(&[json!({"@type": "x"})], 5).is_err());
        assert!(resources_to_overlay(&[json!({"@type": TYPE_UPSTREAM})], 5).is_err());
        // 空のスナップショットは「全部空」
        let ov = resources_to_overlay(&[], 5).unwrap();
        assert_eq!(ov["route"].as_array().unwrap().len(), 0);
    }
}

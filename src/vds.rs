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
//! `[upstreams.<name>]`、`type.veil.dev/veil.v1.Runtime` = 実行時の値〈F-391〉）は 1 個のスナップショットとして
//! 「VDS オーバーレイ」に置き、設定ロードの単一チョークポイント（`config_override::apply_to_toml_str`）で `route` 配列・
//! `upstreams` 表を置き換え、実行時の値は葉のキーごとに上書きする（配れるキーは `RUNTIME_KEYS` ∩ `[vds] runtime_keys`）。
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

use crate::config::{
    bounded_line, shown, shown_url, single_line, truncate_with_ellipsis, without_userinfo,
    ConfigTextError, MAX_ERROR_DETAIL_BYTES, MAX_SHOWN_BYTES, SHUTDOWN_FLAG,
};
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
/// 実行時の値（F-391。1 スナップショットに 1 つまで。本体は設定と同じ入れ子の JSON で、配れるキーだけを書く）。
pub const TYPE_RUNTIME: &str = "type.veil.dev/veil.v1.Runtime";
/// この veil が解釈できるリソースの種類（`Node.supported_types` で制御プレーンへ伝える。F-391）。知らない種類は
/// スナップショットの全体を拒否するので、制御プレーンはこれを見て送り分ける。種類を足したらここにも足す
pub const SUPPORTED_TYPES: &[&str] = &[TYPE_ROUTE, TYPE_UPSTREAM, TYPE_RUNTIME];

/// `Runtime` で配れるキーの表（F-391）。ローカルの `[vds] runtime_keys` に書いたものだけが実際に配れる（2 段の守り）。
///
/// 足してよいのは、リロードで本当に効き、サンドボックス・権限・待ち受け・TLS・制御の境界（`[vds]`・`[admin]` など）・
/// ファイルのパスに関わらないキーだけ（`runtime_key_table_is_fixed_and_safe` が禁じたキーを断る）。足したら
/// `every_runtime_key_takes_effect_on_apply_and_reverts` に、効いたことの確かめを足す（無いと落ちる）。
pub const RUNTIME_KEYS: &[&str] = &[
    "prometheus.enabled",
    "security.blocked_ips",
    "security.escaped_slashes",
    "security.path_normalization",
];

/// オーバーレイの中で実行時の値を置く表の名前（中のキーは [`RUNTIME_KEYS`] の綴りのまま）
const OVERLAY_RUNTIME: &str = "runtime";
/// 断ったキーを誤りの文に並べる数の上限（文は NACK とログに出る）
const MAX_NAMED_KEYS: usize = 10;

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
    /// 制御プレーンが `Runtime` で配ってよいキー（[`RUNTIME_KEYS`] の部分集合。空 = 何も配れない。F-391）。
    pub runtime_keys: Vec<String>,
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
            runtime_keys: Vec::new(),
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
    let root: VdsRoot = crate::config_override::apply_to_toml_str_at(path, &text)?;
    Ok(root.vds)
}

/// `[vds] runtime_keys` の検査（起動・リロード・`veil -t`。F-391）。表に無いキーは誤り（許したつもりのキーが配れない
/// ことを、NACK が出るまで気づかない設定にしない）
pub(crate) fn validate_runtime_keys(keys: &[String]) -> Result<(), String> {
    match keys.iter().find(|k| !RUNTIME_KEYS.contains(&k.as_str())) {
        Some(bad) => Err(format!(
            "[vds] runtime_keys: {:?} is not a key that VDS can deliver (the keys are {})",
            bad,
            RUNTIME_KEYS.join(", ")
        )),
        None => Ok(()),
    }
}

// ===================== オーバーレイ =====================

/// `Runtime` の本体（設定と同じ入れ子の JSON）を、[`RUNTIME_KEYS`] の綴りをキーにした平らな表にする（F-391）。
///
/// 表に無いキー・`allowed`（`[vds] runtime_keys`）に無いキーが 1 つでもあれば、名前を挙げて全体を断る。値の型は、当てた
/// 後の設定の読み込みが確かめる。`null` はほかのリソースと同じく「書いていない」とみなす。
fn runtime_values(
    body: serde_json::Map<String, Value>,
    allowed: &[String],
) -> Result<toml::Table, String> {
    #[derive(Default)]
    struct Refused {
        names: Vec<String>,
        more: usize,
    }
    impl Refused {
        fn push(&mut self, path: &[String]) {
            if self.names.len() == MAX_NAMED_KEYS {
                self.more += 1;
                return;
            }
            // 裸のキーに使えない文字を含むもの（"a.b" など）は引用符で囲む（入れ子の a.b と区別し、制御文字も出さない）
            let bare = |s: &String| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            };
            let name: Vec<String> = path
                .iter()
                .map(|s| if bare(s) { s.clone() } else { format!("{s:?}") })
                .collect();
            let mut name = name.join(".");
            // 制御プレーンが送った巨大な名前をそのまま出さない
            truncate_with_ellipsis(&mut name, MAX_SHOWN_BYTES);
            self.names.push(name);
        }
        fn list(&self) -> String {
            match self.more {
                0 => self.names.join(", "),
                n => format!("{} and {} more", self.names.join(", "), n),
            }
        }
    }
    struct Walk<'a> {
        allowed: &'a [String],
        path: Vec<String>,
        values: toml::Table,
        unknown: Refused,
        not_allowed: Refused,
    }
    impl Walk<'_> {
        fn visit(&mut self, v: Value) -> Result<(), String> {
            let key = RUNTIME_KEYS
                .iter()
                .find(|k| k.split('.').eq(self.path.iter().map(String::as_str)));
            match (key, v) {
                (None, Value::Object(o)) => {
                    for (k, v) in o {
                        self.path.push(k);
                        self.visit(v)?;
                        self.path.pop();
                    }
                }
                (None, _) => self.unknown.push(&self.path),
                (Some(key), _) if !self.allowed.iter().any(|a| a == key) => {
                    self.not_allowed.push(&self.path)
                }
                (Some(_), Value::Null) => {}
                (Some(key), v) => {
                    let v = json_to_toml(v).map_err(|e| format!("{key}: {e}"))?;
                    self.values.insert(key.to_string(), v);
                }
            }
            Ok(())
        }
    }
    let mut walk = Walk {
        allowed,
        path: Vec::new(),
        values: toml::Table::new(),
        unknown: Refused::default(),
        not_allowed: Refused::default(),
    };
    walk.visit(Value::Object(body))?;
    if !walk.unknown.names.is_empty() {
        return Err(format!(
            "these keys cannot be delivered by VDS: {}",
            walk.unknown.list()
        ));
    }
    if !walk.not_allowed.names.is_empty() {
        return Err(format!(
            "these keys are not listed in [vds] runtime_keys of this node: {}",
            walk.not_allowed.list()
        ));
    }
    Ok(walk.values)
}

/// 受け取ったスナップショットを、設定の `route` 配列・`upstreams` 表・実行時の値へ当てる値に変換する。`runtime_keys` は
/// ローカルが許した実行時の値のキー（`[vds] runtime_keys`）。
///
/// 戻り値は `{ route = [...], upstreams = { name = {...} }, runtime = { "security.blocked_ips" = [...] } }`
/// （スナップショットに含まれる種類だけ）。
pub fn resources_to_overlay(
    resources: &[Value],
    max: usize,
    runtime_keys: &[String],
) -> Result<toml::Value, String> {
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
    let mut runtime: Option<toml::Table> = None;
    for (i, r) in resources.iter().enumerate() {
        let obj = r
            .as_object()
            .ok_or_else(|| format!("resource[{}] must be an object", i))?;
        let ty = obj.get("@type").and_then(|t| t.as_str()).unwrap_or("");
        let mut body = obj.clone();
        body.remove("@type");
        // B-779: 名前は設定の読み込みのログや誤りの文に出るので、制御文字（偽の行を足せる）を受けない
        if body
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.chars().any(char::is_control))
        {
            return Err(format!(
                "resource[{}]: the resource name contains control characters",
                i
            ));
        }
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
            TYPE_RUNTIME => {
                if runtime.is_some() {
                    return Err(format!(
                        "resource[{}]: a snapshot can have only one Runtime resource",
                        i
                    ));
                }
                body.remove("name");
                runtime = Some(
                    runtime_values(body, runtime_keys)
                        .map_err(|e| format!("resource[{}]: Runtime: {}", i, e))?,
                );
            }
            other => return Err(format!("resource[{}]: unknown @type '{}'", i, shown(other))),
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
    if let Some(values) = runtime.filter(|t| !t.is_empty()) {
        overlay.insert(OVERLAY_RUNTIME.into(), toml::Value::Table(values));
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

/// オーバーレイを設定の値木へ当てる（`config_override::apply_to_toml_str` から呼ばれる）。当てるのは `route`・
/// `upstreams`（表ごと置き換え）と、[`RUNTIME_KEYS`] の実行時の値（葉のキーごとの上書き。同じ表のほかのキーはファイルの
/// まま。F-391）だけで、`[security]` などほかの表は、オーバーレイに書かれていても当てない。スナップショットから消えた値は、
/// 当てないのでファイルの値へ戻る。`route` を当てたら真（設定のルートがスナップショットから来る。B-657）。
pub fn apply_overlay(root: &mut toml::Value, overlay: &toml::Value) -> bool {
    let (Some(root), Some(ov)) = (root.as_table_mut(), overlay.as_table()) else {
        return false;
    };
    let mut routes = false;
    for key in ["route", "upstreams"] {
        if let Some(v) = ov.get(key) {
            root.insert(key.into(), v.clone());
            routes |= key == "route";
        }
    }
    for (key, v) in overlay_runtime(overlay) {
        set_key(root, key, v.clone());
    }
    routes
}

/// オーバーレイの実行時の値（[`RUNTIME_KEYS`] にあるものだけ）
fn overlay_runtime(overlay: &toml::Value) -> impl Iterator<Item = (&'static str, &toml::Value)> {
    let values = overlay.get(OVERLAY_RUNTIME).and_then(|v| v.as_table());
    RUNTIME_KEYS
        .iter()
        .filter_map(move |&key| Some((key, values?.get(key)?)))
}

/// ドット区切りの `key` の葉だけを `value` にする（途中の表が無ければ作る）。途中が表でない設定（`security = 1` など）は
/// 触らず、後の読み込みに設定の誤りとして報告させる
fn set_key(root: &mut toml::Table, key: &str, value: toml::Value) {
    let (parents, name) = match key.rsplit_once('.') {
        Some((p, n)) => (Some(p), n),
        None => (None, key),
    };
    let mut table = root;
    for p in parents.into_iter().flat_map(|p| p.split('.')) {
        let next = table
            .entry(p.to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let Some(next) = next.as_table_mut() else {
            return;
        };
        table = next;
    }
    table.insert(name.to_string(), value);
}

/// 配られた実行時の値のうち、効いているキーと、ローカルの上書きに隠れて効いていないキー（管理 API の表示。F-391）
#[derive(Debug, Default, Clone, PartialEq)]
struct RuntimeEffect {
    runtime: Vec<&'static str>,
    overridden: Vec<&'static str>,
}

thread_local! {
    /// このスレッドの最後の設定の読み込みでの [`RuntimeEffect`]（適用した手伝いのスレッドが、読み直しの後に取り出す）
    static RUNTIME_EFFECT: std::cell::RefCell<RuntimeEffect> = std::cell::RefCell::new(RuntimeEffect::default());
}

/// 全部の層（環境変数・CLI・ライブラリのインラインとビルダ）を当てた後の設定 `root` と配られた値を比べて、効いているかを
/// 控える（`config_override::apply_to_toml_str` から）。値で比べるので、上書きの書き方（表ごと・配列の要素だけ・ライブラリの
/// 設定）によらない
pub(crate) fn note_runtime_effect(root: &toml::Value, overlay: &toml::Value) {
    let mut effect = RuntimeEffect::default();
    for (key, delivered) in overlay_runtime(overlay) {
        let current = key.split('.').try_fold(root, |v, k| v.get(k));
        if current == Some(delivered) {
            effect.runtime.push(key);
        } else {
            effect.overridden.push(key);
        }
    }
    RUNTIME_EFFECT.with(|e| *e.borrow_mut() = effect);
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
    /// 適用中のスナップショットの実行時の値のうち、効いているキー（F-391）。
    pub runtime: Vec<&'static str>,
    /// 配られたが、ローカルの上書き（`VEIL_OVERRIDE_<n>`・`--override`・ライブラリの設定）に隠れて効いていないキー（F-391）。
    pub overridden: Vec<&'static str>,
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

/// 最初のスナップショットの待ち（`initial_fetch_timeout_ms`）が見る状態（適用したか・VDS のスレッドが終わったか）。
static INITIAL: (std::sync::Mutex<InitialState>, std::sync::Condvar) = (
    std::sync::Mutex::new(InitialState::new()),
    std::sync::Condvar::new(),
);

/// [`INITIAL`] の中身
#[derive(Debug)]
struct InitialState {
    /// 最初のスナップショットを適用した
    applied: bool,
    /// VDS のスレッドが終わった（B-658。`Some(true)` は panic）
    thread_ended: Option<bool>,
    /// 何番目に作った VDS のスレッドか（同じプロセスの前の起動〈ライブラリ〉のスレッドの終わりを、後の起動の待ちが見ない）
    generation: u64,
}

impl InitialState {
    const fn new() -> Self {
        Self {
            applied: false,
            thread_ended: None,
            generation: 0,
        }
    }
}

/// VDS のスレッドの終わりを、最初のスナップショットの待ちへ知らせる（B-658）。スレッドの本体の始めに作り、本体が
/// 返っても panic で巻き戻っても `Drop` で知らせる。以前はスレッドが終わっても待ちは起きず、`initial_fetch_timeout_ms`
/// いっぱい待ってから期限切れを出した
struct ThreadEndNotice {
    initial: &'static (std::sync::Mutex<InitialState>, std::sync::Condvar),
    generation: u64,
}

impl Drop for ThreadEndNotice {
    fn drop(&mut self) {
        let mut state = self.initial.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation == self.generation {
            state.thread_ended = Some(std::thread::panicking());
            self.initial.1.notify_all();
        }
    }
}

/// VDS のスレッドを作る（本体の終わりを最初のスナップショットの待ちへ知らせる。B-658）
fn spawn_vds_thread(body: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    spawn_vds_thread_on(&INITIAL, body)
}

/// `spawn_vds_thread` の本体。単体試験はプロセスで共有の状態の代わりを渡す
fn spawn_vds_thread_on(
    initial: &'static (std::sync::Mutex<InitialState>, std::sync::Condvar),
    body: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    // 同じプロセスの前の起動（ライブラリ）のスレッドの終わりを、この起動の待ちが見ない
    let generation = {
        let mut state = initial.0.lock().unwrap_or_else(|e| e.into_inner());
        state.generation += 1;
        state.thread_ended = None;
        state.generation
    };
    std::thread::Builder::new()
        .name("veil-vds".into())
        .spawn(move || {
            let _end = ThreadEndNotice {
                initial,
                generation,
            };
            body();
        })
        .map(drop)
}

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
    /// The VDS thread stopped during the wait (`panicked` tells whether it panicked); the server starts with
    /// the file configuration at once instead of waiting for the time limit.
    ThreadStopped {
        /// The thread panicked (otherwise it ended after logging why).
        panicked: bool,
    },
    /// A stop (SIGINT, SIGTERM or a shutdown request) came during the wait; the caller must end the start
    /// without opening the listeners.
    StopRequested,
    /// VDS is enabled and veil drops privileges, but the thread that applies snapshots could not take the
    /// identity of the user it drops to (the reason has been logged); the caller must fail the start.
    Failed,
}

/// 最初のスナップショットの適用を `timeout` まで待つ（起動時だけ）。
fn wait_initial(timeout: Duration) -> InitialSnapshot {
    wait_initial_on(&INITIAL, &SHUTDOWN_FLAG, timeout)
}

/// `wait_initial` の本体。単体試験はプロセスで共有の状態と停止の印の代わりを渡す（`SHUTDOWN_FLAG` を立てると
/// 同じプロセスのほかの試験が止まる）。
fn wait_initial_on(
    initial: &(std::sync::Mutex<InitialState>, std::sync::Condvar),
    stop: &std::sync::atomic::AtomicBool,
    timeout: Duration,
) -> InitialSnapshot {
    let deadline = std::time::Instant::now() + timeout;
    let mut state = initial.0.lock().unwrap_or_else(|e| e.into_inner());
    while !state.applied && state.thread_ended.is_none() && !stop.load(Ordering::Relaxed) {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        // 停止を見逃さないよう短い間隔で起きる
        let step = (deadline - now).min(Duration::from_millis(200));
        state = initial
            .1
            .wait_timeout(state, step)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    // B-597: 停止の要求を先に見る（同じ時に適用していても、止めるサーバの待ち受けは開かない）。B-658: 適用してから
    // 終わったスレッドは適用を返す
    if stop.load(Ordering::Relaxed) {
        InitialSnapshot::StopRequested
    } else if state.applied {
        InitialSnapshot::Applied
    } else if let Some(panicked) = state.thread_ended {
        InitialSnapshot::ThreadStopped { panicked }
    } else {
        InitialSnapshot::TimedOut
    }
}

/// Starts the subscription to the control plane on a dedicated thread when `[vds] enabled = true`.
///
/// With `initial_fetch_timeout_ms` > 0 it then blocks until the first snapshot is applied, the time limit
/// passes, the VDS thread stops or a stop is requested, and returns which of these happened (the listeners
/// are not open yet).
// 待ちの終わり方（B-597 で確かめた。B-658 で直した）:
// - 設定の誤り（`[vds]` を読めない・server が無い・URL の誤り・transport の誤り）、TLS の準備（CA・クライアント証明書・鍵の
//   読み込み）の失敗（REST・gRPC とも。B-658 の前は gRPC だけ VDS のスレッドの中で行い、待ちが期限まで続いた）、
//   スレッドを作れない: error を出して VDS を始めず、待たない（`NotWaited`。ファイルの設定ですぐ起動を続ける）。
// - 待ちの間に VDS のスレッドが終わる（panic、または理由をログに出して終わった）: すぐに抜けて `ThreadStopped`
//   （原因をログに出してファイルの設定で始める。B-658 の前は期限まで待って期限切れの警告を出した）。
// - 制御プレーンに繋がらない・スナップショットを拒否した（NACK）: 適用するまで待つので、期限までに適用が無ければ `TimedOut`。
// - 停止の合図（SIGTERM・SIGINT・`veil::shutdown()`）: `StopRequested`（200ms 以内に抜ける）。
//
// `drop_to` は特権の降格先（`system::PrivilegeIds::drop_target`。降格しないなら `None`）。Linux では、スナップショットの
// 適用は降格の前（最初のスナップショットの待ちの間）でも降格先の利用者の身元で読む（B-657）。手伝いのスレッドが身元に
// なれなければ、起動を失敗にする（`Failed`）。
pub fn spawn_if_enabled(config_path: PathBuf, drop_to: Option<DropTarget>) -> InitialSnapshot {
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
    let mut any_tls = false;
    for s in &servers {
        match crate::ctrl_http::parse_url(s) {
            Ok(u) => any_tls |= u.tls,
            Err(e) => {
                error!("[VDS] vds.server '{}': {}", shown_url(s), e);
                return InitialSnapshot::NotWaited;
            }
        }
    }
    let wait = Duration::from_millis(cfg.initial_fetch_timeout_ms);
    if cfg.transport != "grpc" && cfg.transport != "rest" {
        error!(
            "[VDS] vds.transport must be \"grpc\" or \"rest\" (got \"{}\")",
            shown(&cfg.transport)
        );
        return InitialSnapshot::NotWaited;
    }
    // F-345: ファイルの仕事を引き受けるスレッド（VDS のスレッドと同じく、サンドボックスの前に作るので Landlock の外）
    let files = match FileHelper::spawn(cfg.token_file.clone(), config_path, drop_to) {
        Ok(f) => f,
        Err(FileHelperError::Spawn(e)) => {
            error!("[VDS] failed to spawn the VDS file thread: {}", e);
            return InitialSnapshot::NotWaited;
        }
        Err(FileHelperError::Identity(e)) => {
            error!(
                "[VDS] VDS is enabled and veil drops privileges, but {}; veil does not start",
                e
            );
            return InitialSnapshot::Failed;
        }
    };
    // F-345: 制御プレーンの名前解決のスレッドも、ここ（サンドボックスの前・ファイルを開けなくする前）で作る
    crate::ctrl_http::start_resolver();
    if cfg.transport == "grpc" {
        // B-658: TLS の準備（CA・クライアント証明書・鍵を読む）は REST と同じく、ここ（main・VDS のスレッドを作る前・
        // 降格とサンドボックスの前）で行う。失敗したら error を出して待たずに起動を続ける（以前は VDS のスレッドの
        // 始めで行い、失敗するとスレッドが warn を出して終わったまま、起動は `initial_fetch_timeout_ms` いっぱい待った）
        let tls = if any_tls {
            match crate::vds_grpc::connector(&cfg) {
                Ok(c) => Some(c),
                Err(e) => {
                    error!("[VDS] TLS setup failed: {}", e);
                    return InitialSnapshot::NotWaited;
                }
            }
        } else {
            None
        };
        start_status(&servers[0]);
        let spawned = spawn_vds_thread(move || crate::vds_grpc::run(cfg, files, tls));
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
    let spawned = spawn_vds_thread(move || run_loop(cfg, client, files));
    if let Err(e) = spawned {
        error!("[VDS] failed to spawn the VDS thread: {}", e);
        return InitialSnapshot::NotWaited;
    }
    wait_initial_snapshot(wait)
}

/// 制御プレーンの一覧をログに出す形（B-806。`vds.server` の URL は利用者名・パスワードを含み得る）
pub(crate) fn server_list_text(servers: &[String]) -> String {
    servers
        .iter()
        .map(|s| shown_url(s))
        .collect::<Vec<_>>()
        .join(", ")
}

fn start_status(server: &str) {
    // B-806: 状態は管理 API に出るので、URL の利用者名・パスワードを伏せて持つ
    update_status(|s| s.server = without_userinfo(server).into_owned());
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
        // B-658: 期限を待たずに、原因を示して始める
        InitialSnapshot::ThreadStopped { panicked: true } => error!(
            "[VDS] the VDS thread panicked before the initial snapshot; starting with the file configuration without VDS"
        ),
        InitialSnapshot::ThreadStopped { panicked: false } => error!(
            "[VDS] the VDS thread stopped before the initial snapshot (see the log above); starting with the file configuration without VDS"
        ),
        // B-597: 期限は過ぎていないので上の警告は出さない（起動をやめたことは呼び出し側の run_server が出す）
        InitialSnapshot::StopRequested | InitialSnapshot::NotWaited | InitialSnapshot::Failed => {}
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

/// REST の `DiscoveryRequest.node`
fn rest_node(id: &str, cluster: &str) -> Value {
    json!({
        "id": id,
        "cluster": cluster,
        "user_agent_name": "veil",
        "user_agent_version": env!("CARGO_PKG_VERSION"),
        "supported_types": SUPPORTED_TYPES,
    })
}

fn run_loop(cfg: VdsConfig, client: crate::ctrl_http::HttpClient, files: FileHelper) {
    let node = node_id(&cfg);
    let servers = cfg.server_list();
    let mut rot = ServerRotation::new(servers.len());
    info!(
        "[VDS] subscribing to {} as node '{}'",
        server_list_text(&servers),
        shown(&node)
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
            "node": rest_node(&node, &cfg.cluster),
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
                        error_detail = Some(record_rejected(&version_info, &e));
                        nonce = n;
                    }
                }
                // ACK/NACK はすぐ次の要求で伝える
                continue;
            }
            Ok(r) => {
                warn!(
                    "[VDS] control plane returned {}: {}",
                    r.status,
                    response_body_text(&r.body)
                );
                record_connection(false, Some(format!("HTTP {}", r.status)));
                // 制御プレーンが替わったら nonce は意味を持たない（版は SotW なのでそのまま伝える）
                nonce.clear();
                if rot.failed() {
                    sleep_backoff(&mut backoff, cfg.retry_max_ms);
                }
            }
            Err(e) => {
                warn!(
                    "[VDS] request to {} failed: {}",
                    shown_url(server),
                    error_detail_text(&e)
                );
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
    info!("[VDS] applied snapshot version '{}'", shown(version_info));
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
    let mut state = INITIAL.0.lock().unwrap_or_else(|e| e.into_inner());
    if !state.applied {
        state.applied = true;
        INITIAL.1.notify_all();
    }
}

/// 誤りの文を、ログ・NACK・管理 API へ出す形にする（B-779。1 行・全体で `MAX_ERROR_DETAIL_BYTES` まで。制御プレーンや
/// 設定の値を含み得る）
fn error_detail_text(error: &str) -> String {
    // `...` を足しても上限を超えない位置で切る
    bounded_line(error, MAX_ERROR_DETAIL_BYTES - 3)
}

/// 200・304 でない応答の本文の先頭を、ログの 1 行にする（B-779）
fn response_body_text(body: &[u8]) -> String {
    single_line(&String::from_utf8_lossy(&body[..body.len().min(200)]), 200)
}

/// 拒否した版を記録し、NACK の `error_detail` に載せる文を返す。
pub(crate) fn record_rejected(kept_version: &str, error: &str) -> String {
    let detail = error_detail_text(error);
    warn!(
        "[VDS] rejected snapshot (keeping version '{}'): {}",
        shown(kept_version),
        detail
    );
    let now = unix_now();
    update_status(|s| {
        s.last_error = Some(detail.clone());
        s.updates_nacked += 1;
        s.last_update_unix = Some(now);
    });
    #[cfg(feature = "metrics")]
    crate::metrics::vds_record_update(None, now);
    detail
}

/// 接続状態を記録する。
pub(crate) fn record_connection(connected: bool, error: Option<String>) {
    let error = error.map(|e| error_detail_text(&e));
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
    let server = without_userinfo(server);
    update_status(|s| {
        s.connected = true;
        if s.server != server {
            s.server = server.into_owned();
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

// B-801: serde_json の誤りの文は値を含むので、除いてから NACK とログへ出す
fn parse_discovery_response(body: &[u8]) -> Result<DiscoveryResponse, String> {
    serde_json::from_slice(body).map_err(|e| {
        format!(
            "invalid DiscoveryResponse: {}",
            crate::config::json_without_values(&e)
        )
    })
}

/// スナップショットを検証・適用する。成功は (version_info, nonce)、失敗は (nonce, 理由)。
fn handle_response(
    body: &[u8],
    cfg: &VdsConfig,
    files: &FileHelper,
) -> Result<(String, String), (String, String)> {
    let resp = parse_discovery_response(body).map_err(|e| (String::new(), e))?;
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
        return Err((nonce, format!("unexpected type_url '{}'", shown(type_url))));
    }
    let overlay = resources_to_overlay(resources, cfg.max_resources, &cfg.runtime_keys)
        .map_err(|e| (nonce.clone(), e))?;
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

/// 手伝いのスレッドが降格先の身元になれたかを待つ上限（身元を取るのは syscall だけなので、すぐ返る）
const IDENTITY_WAIT: Duration = Duration::from_secs(10);

/// `FileHelper::spawn` の誤り
enum FileHelperError {
    /// スレッドを作れない
    Spawn(std::io::Error),
    /// 降格先の身元になれない（B-657）
    Identity(String),
}

impl FileHelper {
    /// 手伝いのスレッドを作る。VDS のスレッドを作る所（サンドボックスの前）から呼ぶ（Landlock は作るスレッドへ継がれる
    /// ので、後で作ると設定・鍵を読めない）。VDS のスレッドが窓口を落とすと終わる。
    ///
    /// B-657: 降格する構成（`drop_to`）では、Linux の手伝いは始めに降格先の利用者の実効の身元（`take_drop_identity`）に
    /// なり、なれたかを待ってから返す（`IDENTITY_WAIT` まで）。最初のスナップショットの待ちは降格の前なので、以前は
    /// root のままスナップショットを適用し、制御プレーンが降格先の読めないファイル（root だけが読める鍵など）を memory の
    /// ルートで読ませて配信させられた。なれなければスレッドを終えて誤り（`Identity`）を返し、呼び出し側は起動を失敗に
    /// する（NACK し続けて動き続けない）。
    fn spawn(
        token_file: String,
        config_path: PathBuf,
        drop_to: Option<DropTarget>,
    ) -> Result<FileHelper, FileHelperError> {
        let (tx, rx) = std::sync::mpsc::channel::<FileJob>();
        let (identity_tx, identity_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let no_token = token_file.is_empty();
        std::thread::Builder::new()
            .name("veil-vds-files".into())
            .spawn(move || {
                let identity = take_drop_identity(drop_to);
                let failed = identity.is_err();
                let _ = identity_tx.send(identity);
                if failed {
                    return;
                }
                for job in rx {
                    match job {
                        FileJob::Token(reply) => {
                            let _ = reply.send(read_token(&token_file));
                        }
                        FileJob::Apply(overlay, reply) => {
                            let _ = reply.send(apply_overlay_file_side(overlay, &config_path));
                        }
                    }
                }
            })
            .map_err(FileHelperError::Spawn)?;
        match identity_rx.recv_timeout(IDENTITY_WAIT) {
            Ok(Ok(())) => Ok(FileHelper { tx, no_token }),
            Ok(Err(e)) => Err(FileHelperError::Identity(e)),
            Err(_) => Err(FileHelperError::Identity(
                "the VDS file thread did not report whether it took the identity of the privilege drop target"
                    .into(),
            )),
        }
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

/// 手伝いのスレッドを、降格先の利用者の実効の身元にする（B-657。Linux）。
///
/// 順に、補助グループを外し（`setgroups(0, NULL)`）、実効の gid（`setresgid(-1, gid, -1)`）、実効の uid
/// （`setresuid(-1, uid, -1)`）を降格先にし、実効のケイパビリティを `CAP_SETUID`・`CAP_SETGID`（許可の中にあるもの）
/// だけにする（`capset`。許可・継承は変えない）。各段は読み返して確かめ、違えば誤り。資格はスレッドごとなので、この
/// スレッドだけが変わる。
///
/// - ファイルの身元（fsuid・fsgid）は実効の id に付いて変わる。fsuid・fsgid だけでは足りない: `/proc/sys` の 0600 の
///   エントリは実効の uid・gid で、`/proc/<pid>/maps` などは `CAP_SYS_PTRACE`、`/proc/kallsyms` などは `CAP_SYSLOG` で
///   判定するので、root のままの実効の uid とケイパビリティで読めた。実効の uid が 0 でなくなると、カーネルは実効の
///   ケイパビリティを全部外す。
/// - 実の uid・gid と保存の uid・gid は 0 のまま、`CAP_SETUID`・`CAP_SETGID` を実効に残す。後の降格
///   （`system::drop_privileges`）の libc の `setgroups`・`setgid`・`setuid` は全スレッドへ広げ、1 本でも失敗すると
///   glibc は abort、musl はプロセスを止めるので、このスレッドでも成り立つようにする（`setgroups` と `setgid` は
///   `CAP_SETGID`、`setuid` は `CAP_SETUID` で通り、4 つの uid・gid が降格先になってケイパビリティは全部外れる）。
/// - libc の資格の関数は全スレッドへ広げるので、syscall を直に呼ぶ（32 ビットの id の番号があればそちら）。
/// - 降格先の uid が無い（グループだけ）か 0 のときは、降格の後も uid 0 のままなので、uid とケイパビリティは変えない。
#[cfg(target_os = "linux")]
fn take_drop_identity(drop_to: Option<DropTarget>) -> Result<(), String> {
    let Some((uid, gid)) = drop_to else {
        return Ok(());
    };
    let fail = |what: &str, e: String| {
        format!("the VDS file thread cannot take the identity of the privilege drop target ({what}: {e})")
    };
    let os_error = || std::io::Error::last_os_error().to_string();
    #[cfg(any(target_arch = "x86", target_arch = "arm"))]
    let (sys_setgroups, sys_getgroups, sys_setresgid, sys_getresgid, sys_setresuid, sys_getresuid) = (
        libc::SYS_setgroups32,
        libc::SYS_getgroups32,
        libc::SYS_setresgid32,
        libc::SYS_getresgid32,
        libc::SYS_setresuid32,
        libc::SYS_getresuid32,
    );
    #[cfg(not(any(target_arch = "x86", target_arch = "arm")))]
    let (sys_setgroups, sys_getgroups, sys_setresgid, sys_getresgid, sys_setresuid, sys_getresuid) = (
        libc::SYS_setgroups,
        libc::SYS_getgroups,
        libc::SYS_setresgid,
        libc::SYS_getresgid,
        libc::SYS_setresuid,
        libc::SYS_getresuid,
    );
    #[cfg(any(target_arch = "x86", target_arch = "arm"))]
    let (sys_setfsgid, sys_setfsuid) = (libc::SYS_setfsgid32, libc::SYS_setfsuid32);
    #[cfg(not(any(target_arch = "x86", target_arch = "arm")))]
    let (sys_setfsgid, sys_setfsuid) = (libc::SYS_setfsgid, libc::SYS_setfsuid);
    // 変えない id（-1）
    const KEEP: libc::c_long = -1;
    // 実・実効・保存の id（getresuid・getresgid。どちらも 3 つの u32 の書き先を取る）
    let get_res = |nr: libc::c_long| -> Result<[u32; 3], String> {
        let mut ids = [0u32; 3];
        let [r, e, v] = &mut ids;
        // SAFETY: 3 つの uid_t・gid_t（u32）の書き先を渡す
        let got = unsafe { libc::syscall(nr, r as *mut u32, e as *mut u32, v as *mut u32) };
        if got == 0 {
            Ok(ids)
        } else {
            Err(os_error())
        }
    };
    // ファイルの身元（setfsuid・setfsgid に変えられない値 -1 を渡すと、変えずに今の値を返す）
    let fs_id = |nr: libc::c_long| -> u32 {
        // SAFETY: id を渡すだけ（-1 は変えない）
        let id = unsafe { libc::syscall(nr, KEEP) };
        id as u32
    };

    // 1. 補助グループを外す
    // SAFETY: 0 個のグループ（null の配列）を渡すだけ。呼んだスレッドの資格だけが変わる
    if unsafe {
        libc::syscall(
            sys_setgroups,
            0 as libc::c_long,
            std::ptr::null::<libc::gid_t>(),
        )
    } != 0
    {
        return Err(fail("clearing the supplementary groups", os_error()));
    }
    // SAFETY: 0 個を問う（配列を読み書きしない）
    let groups = unsafe {
        libc::syscall(
            sys_getgroups,
            0 as libc::c_long,
            std::ptr::null_mut::<libc::gid_t>(),
        )
    };
    if groups != 0 {
        return Err(fail(
            "clearing the supplementary groups",
            format!("{groups} groups are still set"),
        ));
    }
    // 2. 実効の gid（fsgid も付いて変わる。実と保存は変えない）
    if let Some(gid) = gid {
        let before = get_res(sys_getresgid).map_err(|e| fail("getresgid", e))?;
        // SAFETY: id を渡すだけ。呼んだスレッドの資格だけが変わる
        if unsafe { libc::syscall(sys_setresgid, KEEP, gid as libc::c_long, KEEP) } != 0 {
            return Err(fail("setresgid", os_error()));
        }
        let after = get_res(sys_getresgid).map_err(|e| fail("getresgid", e))?;
        let fsgid = fs_id(sys_setfsgid);
        if after != [before[0], gid, before[2]] || fsgid != gid {
            return Err(fail(
                "setresgid",
                format!(
                    "the real, effective, saved and file gids are {:?} and {fsgid}, not effective and file {gid}",
                    after
                ),
            ));
        }
    }
    // 3. 実効の uid（fsuid も付いて変わる。実と保存は変えない。0 から外れると、カーネルが実効のケイパビリティを
    //    全部外す）
    let Some(uid) = uid.filter(|&u| u != 0) else {
        return Ok(());
    };
    let before = get_res(sys_getresuid).map_err(|e| fail("getresuid", e))?;
    // SAFETY: id を渡すだけ。呼んだスレッドの資格だけが変わる
    if unsafe { libc::syscall(sys_setresuid, KEEP, uid as libc::c_long, KEEP) } != 0 {
        return Err(fail("setresuid", os_error()));
    }
    let after = get_res(sys_getresuid).map_err(|e| fail("getresuid", e))?;
    let fsuid = fs_id(sys_setfsuid);
    if after != [before[0], uid, before[2]] || fsuid != uid {
        return Err(fail(
            "setresuid",
            format!(
                "the real, effective, saved and file uids are {:?} and {fsuid}, not effective and file {uid}",
                after
            ),
        ));
    }
    // 4. 実効のケイパビリティを CAP_SETUID・CAP_SETGID だけにする（後の降格を全スレッドで通すため）
    #[repr(C)]
    struct Header {
        version: u32,
        pid: libc::c_int,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
    const KEEP_CAPS: u32 = (1 << 6) | (1 << 7); // CAP_SETGID・CAP_SETUID
    let capget = |data: &mut [Data; 2]| {
        let mut hdr = Header {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        // SAFETY: v3 のヘッダ 1 個とデータ 2 個（pid 0 = 呼んだスレッド）
        unsafe { libc::syscall(libc::SYS_capget, &mut hdr as *mut Header, data.as_mut_ptr()) }
    };
    let mut before = [Data::default(); 2];
    if capget(&mut before) != 0 {
        return Err(fail("capget", os_error()));
    }
    let mut want = before;
    want[0].effective = KEEP_CAPS & before[0].permitted;
    want[1].effective = 0;
    let mut hdr = Header {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    // SAFETY: v3 のヘッダ 1 個とデータ 2 個。呼んだスレッドの実効のケイパビリティだけが変わる
    if unsafe { libc::syscall(libc::SYS_capset, &mut hdr as *mut Header, want.as_ptr()) } != 0 {
        return Err(fail("capset", os_error()));
    }
    let mut after = [Data::default(); 2];
    if capget(&mut after) != 0 {
        return Err(fail("capget", os_error()));
    }
    if after != want {
        return Err(fail(
            "capset",
            format!(
                "the effective capabilities are {:#x}:{:#x}, not {:#x}:0",
                after[1].effective, after[0].effective, want[0].effective
            ),
        ));
    }
    Ok(())
}

/// Linux 以外にはスレッドごとの身元が無いので何もしない（最初のスナップショットの待ちの間の適用は、降格の前の
/// 利用者で読む。B-664）
#[cfg(not(target_os = "linux"))]
fn take_drop_identity(_drop_to: Option<DropTarget>) -> Result<(), String> {
    Ok(())
}

/// オーバーレイの適用（手伝いのスレッド）: 差し替え → 設定の読み直し（失敗したら戻す）。
///
/// B-657: ここは何も切り替えない。クライアントへ返すために読むファイル（memory のルートの本体と事前圧縮した兄弟）を
/// Landlock の許可の下に限るのは、設定の読み込みそのもの（当てたオーバーレイが `route` を持てば、その読み込みの残りを
/// 限る。`config_override::apply_to_toml_str`）。差し替えた後は、どのスレッドの読み込みも同じく限られる: この読み直し、
/// 受け入れた後のローカルのリロード（SIGHUP・管理 API）。外なら読み込みの誤りで、何も差し替えない（NACK）。`route` を
/// 持たないスナップショットのルートはローカルの設定のもの。
///
/// B-622: 差し替えから、読み直し、断ったときの戻しまでを、設定の入れ替えの錠（`config::lock_config_install`）を
/// 握ったまま行う。SIGHUP・管理 API のリロードは錠を待つので、まだ受け入れていないスナップショット（差し替えてから
/// 戻すまでの間のオーバーレイ）で読み込むことは無い。上の限りは、錠を握らずにオーバーレイを差し替える試験
/// （`every_load_is_limited_while_the_overlay_supplies_routes`）の窓でも、どのスレッドの読み込みにも効く。
fn apply_overlay_file_side(
    overlay: toml::Value,
    config_path: &std::path::Path,
) -> Result<(), String> {
    /// 差し替える前のオーバーレイを戻す番人。受け入れる（読み直しが成功する）まで外さない。断ったときも、読み直しの途中で
    /// panic したときも、巻き戻しの中で戻す（断ったスナップショットを残すと、後のリロードが読んでしまう）。錠の番人
    /// （`held`）より後に宣言するので、錠を放す前に戻る
    struct RestoreOverlay {
        previous: Option<Option<Arc<toml::Value>>>,
    }
    impl Drop for RestoreOverlay {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.take() {
                crate::config_override::swap_vds_overlay(previous);
            }
        }
    }

    let held = crate::config::lock_config_install();
    let mut restore = RestoreOverlay {
        previous: Some(crate::config_override::swap_vds_overlay(Some(Arc::new(
            overlay,
        )))),
    };
    #[cfg(test)]
    crate::config::install_test_hook::at("swapped");
    match crate::config::reload_config_locked(config_path, &held) {
        Ok(()) => {
            // 受け入れた: オーバーレイはそのまま
            restore.previous = None;
            // F-391: 効いている実行時の値を状態へ（読み直しは同じスレッドなので、控えはこの適用のもの）
            let effect = RUNTIME_EFFECT.with(|e| e.take());
            update_status(|s| {
                s.runtime = effect.runtime;
                s.overridden = effect.overridden;
            });
            Ok(())
        }
        // 失敗: 番人がオーバーレイを戻す（現在の設定は reload 失敗で変わっていない）
        Err(e) => Err(apply_error_text(&e)),
    }
}

/// 適用の誤りのうち、VDS の外（NACK・管理 API）へ返す文。
///
/// B-779: 設定ファイルの toml の誤りは、位置と種類だけを返す（`message()` はファイルの値を含み得る）。運用者には、
/// ここでパスと `message()` をログへ出す
fn apply_error_text(e: &std::io::Error) -> String {
    match e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ConfigTextError>())
    {
        Some(text) => {
            warn!("[VDS] cannot load the configuration: {}", text);
            text.external()
        }
        None => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Condvar, Mutex};

    /// B-657: 降格しない構成では何もしない。降格先の身元になれないとき（root でなく補助グループを外せない）は誤りを
    /// 返し、手伝いのスレッドを作る `FileHelper::spawn` はそれを待って誤り（`Identity`）を返す（起動を失敗にする）。
    /// root で回すと資格が変わるので、root では後半を確かめない（root での動きは下の
    /// `drop_identity_as_root_keeps_the_later_drop_working` と自己完結型 E2E `privileged_b657_…` が確かめる）
    #[cfg(target_os = "linux")]
    #[test]
    fn drop_identity_fails_closed_without_privileges() {
        assert_eq!(take_drop_identity(None), Ok(()));
        // SAFETY: 引数の無い読み取り
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        // SAFETY: 引数の無い読み取り
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        // 資格はスレッドごとなので、別のスレッドで試す
        let r = std::thread::spawn(move || take_drop_identity(Some((Some(uid), Some(gid)))))
            .join()
            .unwrap();
        let e = r.unwrap_err();
        assert!(e.contains("supplementary groups"), "{e}");
        let started = FileHelper::spawn(
            String::new(),
            PathBuf::from("/nonexistent/config.toml"),
            Some((Some(uid), Some(gid))),
        );
        match started {
            Err(FileHelperError::Identity(e)) => assert!(e.contains("supplementary groups"), "{e}"),
            Err(FileHelperError::Spawn(e)) => panic!("spawn failed: {e}"),
            Ok(_) => panic!("the file thread started without the drop identity"),
        }
        // 降格しない構成は今までどおり
        assert!(FileHelper::spawn(
            String::new(),
            PathBuf::from("/nonexistent/config.toml"),
            None
        )
        .is_ok());
    }

    /// `/proc/thread-self/status` の `key` の行の値
    #[cfg(target_os = "linux")]
    // 理由付き allow: 試験
    #[allow(clippy::disallowed_methods)]
    fn thread_status(key: &str) -> String {
        std::fs::read_to_string("/proc/thread-self/status")
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string()))
            .unwrap_or_default()
    }

    /// B-657: root で回すとき: 身元を取ったスレッドは、実効の uid・gid（と fsuid・fsgid）が降格先、補助グループ無し、
    /// 実効のケイパビリティは CAP_SETUID・CAP_SETGID だけ（実と保存は 0 のまま）で、root の 0600 のファイルを読めない。
    /// 後の降格が全スレッドで行う syscall（libc の `setgroups`・`setgid`・`setuid` が各スレッドで呼ぶもの）も、この
    /// スレッドで通り、通った後は 4 つの uid・gid が降格先でケイパビリティは無い。root でなければ飛ばす
    #[cfg(target_os = "linux")]
    // 理由付き allow: 試験
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn drop_identity_as_root_keeps_the_later_drop_working() {
        // SAFETY: 引数の無い読み取り
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: not root");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "root only").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (uid, gid) = (65534u32, 65534u32);
        let r = std::thread::spawn(move || -> Result<(), String> {
            take_drop_identity(Some((Some(uid), Some(gid))))?;
            let check = |what: &str, ok: bool| if ok { Ok(()) } else { Err(what.to_string()) };
            check(
                "Uid",
                thread_status("Uid:").split_whitespace().collect::<Vec<_>>()
                    == ["0", "65534", "0", "65534"],
            )?;
            check(
                "Gid",
                thread_status("Gid:").split_whitespace().collect::<Vec<_>>()
                    == ["0", "65534", "0", "65534"],
            )?;
            check("Groups", thread_status("Groups:").is_empty())?;
            check("CapEff", thread_status("CapEff:") == "00000000000000c0")?;
            check(
                "reads a 0600 root file",
                std::fs::read(&secret)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied),
            )?;
            // 降格が各スレッドで呼ぶ syscall（glibc・musl は 1 本でも失敗すると abort・強制終了）
            #[cfg(any(target_arch = "x86", target_arch = "arm"))]
            let (setgroups, setgid, setuid) = (
                libc::SYS_setgroups32,
                libc::SYS_setgid32,
                libc::SYS_setuid32,
            );
            #[cfg(not(any(target_arch = "x86", target_arch = "arm")))]
            let (setgroups, setgid, setuid) =
                (libc::SYS_setgroups, libc::SYS_setgid, libc::SYS_setuid);
            // SAFETY: このスレッドの資格だけが変わる
            unsafe {
                check(
                    "setgroups",
                    libc::syscall(
                        setgroups,
                        0 as libc::c_long,
                        std::ptr::null::<libc::gid_t>(),
                    ) == 0,
                )?;
                check("setgid", libc::syscall(setgid, gid as libc::c_long) == 0)?;
                check("setuid", libc::syscall(setuid, uid as libc::c_long) == 0)?;
            }
            check(
                "Uid after",
                thread_status("Uid:")
                    .split_whitespace()
                    .all(|v| v == "65534"),
            )?;
            check(
                "Gid after",
                thread_status("Gid:")
                    .split_whitespace()
                    .all(|v| v == "65534"),
            )?;
            check(
                "CapEff after",
                thread_status("CapEff:") == "0000000000000000",
            )?;
            check(
                "CapPrm after",
                thread_status("CapPrm:") == "0000000000000000",
            )?;
            Ok(())
        })
        .join()
        .unwrap();
        assert_eq!(r, Ok(()));
    }

    /// B-622: VDS の適用がオーバーレイを差し替えてから、読み直し、断って戻すまでの間、別のスレッドのリロード（SIGHUP・
    /// 管理 API）は始まらない（設定の入れ替えの錠を待つ）。待ったリロードは、戻した後のオーバーレイ（ここでは無し）で
    /// 読み込む。以前は差し替えてから戻すまでの、まだ受け入れていないスナップショットで読み込めた。オーバーレイと動いて
    /// いる設定はプロセスで 1 つなので、子プロセスで確かめる。待ち合わせは試験の差し込み口で行い、眠って待たない
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn reload_waits_while_a_snapshot_is_being_applied() {
        const CHILD_ENV: &str = "VEIL_B622_APPLY_CHILD";
        if let Ok(base) = std::env::var(CHILD_ENV) {
            std::process::exit(apply_window_child(std::path::Path::new(&base)));
        }
        let base = std::env::temp_dir().join(format!("veil-b622-apply-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = crate::security::landlock_child::RemoveOnDrop(base.clone());
        crate::security::landlock_child::run(
            "vds::tests::reload_waits_while_a_snapshot_is_being_applied",
            (CHILD_ENV, &base),
            Duration::from_secs(120),
        );
    }

    // 理由付き allow: 試験の子プロセス（設定のファイルを書く）
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[allow(clippy::disallowed_methods)]
    fn apply_window_child(base: &std::path::Path) -> i32 {
        use std::sync::mpsc;
        const WAIT: Duration = Duration::from_secs(60);
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };
        let cfg = base.join("config.toml");
        std::fs::write(
            &cfg,
            "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
             [[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"local\"\n",
        )
        .unwrap();
        // 断られるスナップショット: 無いファイルを指す memory のルート（読み込みが開けずに誤り）
        let missing = base.join("missing.html");
        let snapshot: toml::Value = toml::from_str(&format!(
            "[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = {:?}\nmode = \"memory\"\n",
            missing.to_str().unwrap()
        ))
        .unwrap();

        // 適用（手伝いのスレッドと同じ関数）: 差し替えた直後で止まる
        let (swapped_tx, swapped_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let path = cfg.clone();
        let applying = std::thread::spawn(move || {
            crate::config::install_test_hook::set(move |stage| {
                if stage == "swapped" {
                    let _ = swapped_tx.send(());
                    let _ = go_rx.recv_timeout(WAIT);
                }
            });
            apply_overlay_file_side(snapshot, &path)
        });
        check(
            swapped_rx.recv_timeout(WAIT).is_ok(),
            "the apply did not reach the point right after its swap",
        );

        // その間に別のスレッドがリロードする: 錠を待つ（待つ前に "waiting" を知らせる）か、終わる（錠を握らない適用）
        let (event_tx, event_rx) = mpsc::channel::<&'static str>();
        let path = cfg.clone();
        let reloading = std::thread::spawn(move || {
            let waiting_tx = event_tx.clone();
            crate::config::install_test_hook::set(move |stage| {
                if stage == "waiting" {
                    let _ = waiting_tx.send("waiting");
                }
            });
            let r = crate::config::reload_config(&path).map_err(|e| e.to_string());
            let _ = event_tx.send("done");
            r
        });
        let event = event_rx.recv_timeout(WAIT);
        check(
            event == Ok("waiting"),
            &format!(
                "a reload on another thread did not wait while the apply was between its swap and its swap back \
                 (first event {event:?})"
            ),
        );
        let _ = go_tx.send(());
        let applied = applying.join().unwrap();
        check(
            applied.is_err(),
            &format!("the snapshot naming a missing file was not refused: {applied:?}"),
        );
        if event == Ok("waiting") {
            check(
                event_rx.recv_timeout(WAIT) == Ok("done"),
                "the waiting reload did not finish after the apply",
            );
        }
        let r = reloading.join().unwrap();
        check(
            r.is_ok(),
            &format!(
                "the reload on another thread loaded the snapshot that was being refused: {r:?}"
            ),
        );
        // 断ったスナップショットは戻してある
        let current = crate::config_override::swap_vds_overlay(None);
        check(current.is_none(), "the refused snapshot was left in place");
        fails
    }

    /// B-622: 適用が差し替えた後に panic しても、番人が巻き戻しの中で前のオーバーレイを戻す。断られたスナップショットが
    /// 残ると、錠が毒から戻った後のリロードがそれを読んでしまう。オーバーレイと動いている設定はプロセスで 1 つなので、
    /// 子プロセスで確かめる
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn a_panicking_apply_restores_the_overlay() {
        const CHILD_ENV: &str = "VEIL_B622_PANIC_CHILD";
        if let Ok(base) = std::env::var(CHILD_ENV) {
            std::process::exit(panicking_apply_child(std::path::Path::new(&base)));
        }
        let base = std::env::temp_dir().join(format!("veil-b622-panic-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = crate::security::landlock_child::RemoveOnDrop(base.clone());
        crate::security::landlock_child::run(
            "vds::tests::a_panicking_apply_restores_the_overlay",
            (CHILD_ENV, &base),
            Duration::from_secs(120),
        );
    }

    // 理由付き allow: 試験の子プロセス（設定のファイルを書く）
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[allow(clippy::disallowed_methods)]
    fn panicking_apply_child(base: &std::path::Path) -> i32 {
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };
        let cfg = base.join("config.toml");
        std::fs::write(
            &cfg,
            "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
             [[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"local\"\n",
        )
        .unwrap();
        // 断られる（読み込めば誤りになる）スナップショット: 無いファイルを指す memory のルート
        let missing = base.join("missing.html");
        let snapshot: toml::Value = toml::from_str(&format!(
            "[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = {:?}\nmode = \"memory\"\n",
            missing.to_str().unwrap()
        ))
        .unwrap();
        // 差し替える前に入っているオーバーレイ（害の無い空の表）。panic の後もこれが残る
        let before = Arc::new(toml::Value::Table(toml::map::Map::new()));
        let none_before = crate::config_override::swap_vds_overlay(Some(before.clone()));
        check(
            none_before.is_none(),
            "an overlay was installed before the test",
        );

        // 差し替えた直後（"swapped"）に panic する適用
        let path = cfg.clone();
        let applying = std::thread::spawn(move || {
            crate::config::install_test_hook::set(|stage| {
                if stage == "swapped" {
                    panic!("the apply panicked right after its swap");
                }
            });
            apply_overlay_file_side(snapshot, &path)
        });
        check(
            applying.join().is_err(),
            "the applying thread did not panic",
        );
        let current = crate::config_override::swap_vds_overlay(Some(before.clone()));
        check(
            current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &before)),
            "the previous overlay was not restored after the apply panicked",
        );

        // 毒になった錠でも、次のリロードは動き、断られたスナップショットを見ない
        let path = cfg.clone();
        let r = std::thread::spawn(move || {
            crate::config::reload_config(&path).map_err(|e| e.to_string())
        })
        .join();
        check(
            matches!(r, Ok(Ok(()))),
            &format!("a reload after the panicking apply: {r:?}"),
        );
        let _ = crate::config_override::swap_vds_overlay(None);
        fails
    }

    /// B-657 の子プロセスの試験の共通: 試験の木（www は許可・secret は外。www/link は www/index.html を、
    /// www/page.html.gz は外を指す）と、Respond のルートだけを持つ設定のファイル
    #[cfg(all(target_os = "linux", feature = "http2"))]
    // 理由付き allow: 試験のファイルを作る
    #[allow(clippy::disallowed_methods)]
    fn served_file_tree(base: &std::path::Path) -> (String, PathBuf) {
        let b = base.to_str().unwrap().to_string();
        for d in ["www", "secret"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        std::fs::write(base.join("www/index.html"), "public").unwrap();
        std::fs::write(base.join("www/page.html"), "page").unwrap();
        std::fs::write(base.join("secret/key.pem"), "KEY").unwrap();
        std::os::unix::fs::symlink(base.join("www/index.html"), base.join("www/link")).unwrap();
        std::os::unix::fs::symlink(base.join("secret/key.pem"), base.join("www/page.html.gz"))
            .unwrap();
        let cfg = base.join("config.toml");
        std::fs::write(
            &cfg,
            "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
             [[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"Respond\"\nstatus = 200\nbody = \"file\"\n",
        )
        .unwrap();
        (b, cfg)
    }

    /// 起動と同じく、Landlock の許可（`{b}/www` だけ）を根として置く
    #[cfg(all(target_os = "linux", feature = "http2"))]
    fn set_allow_lists(b: &str) {
        let security: crate::config::GlobalSecurityConfig = toml::from_str(&format!(
            "enable_landlock = true\nlandlock_read_paths = [\"{b}/www\"]\nlandlock_write_paths = []\n"
        ))
        .unwrap();
        crate::config::set_served_file_allow_lists(&security);
    }

    /// 別のスレッドで読み込む（SIGHUP・管理 API のリロードのスレッドと同じく、スナップショットの適用の外）
    #[cfg(all(target_os = "linux", feature = "http2"))]
    fn on_another_thread(
        f: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> Result<(), String> {
        std::thread::spawn(move || f().map_err(|e| e.to_string()))
            .join()
            .unwrap()
    }

    /// B-657: クライアントへ返すために読むファイル（memory のルート）を Landlock の許可の下に限るのは、設定の読み込みそのもの
    /// （当てたオーバーレイが `route` を持つ読み込み）で、読む所（`config::open_served_file`）で、上書きを全部当てた後の値で
    /// 行う。ライブラリのフック（アプリの上書き。`compose()` の `set_override`・`set_value`）と環境変数・CLI の上書きが、
    /// スナップショットの sendfile のルートを memory に変えても断る: スナップショットの適用（NACK。何も差し替えない）でも、
    /// 適用の差し替えから戻すまでの間に別のスレッドが行うリロード（SIGHUP・管理 API）でも。Landlock を掛けない設定
    /// （許可を置かない）は限らない。フックと上書きはプロセスで 1 回しか置けないので、子プロセスで確かめる（Landlock
    /// そのものは要らない）。フックの場合は handler feature のときだけ走る（`full` に入っていないので、CI は
    /// `--features full,api` でこの試験を回す）
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn overrides_and_the_library_hook_cannot_bypass_the_served_file_roots() {
        const CHILD_ENV: &str = "VEIL_B657_HOOK_CHILD";
        if let Ok(base) = std::env::var(CHILD_ENV) {
            std::process::exit(served_file_roots_child(std::path::Path::new(&base)));
        }
        let base = std::env::temp_dir().join(format!("veil-b657-hook-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = crate::security::landlock_child::RemoveOnDrop(base.clone());
        crate::security::landlock_child::run(
            "vds::tests::overrides_and_the_library_hook_cannot_bypass_the_served_file_roots",
            (CHILD_ENV, &base),
            Duration::from_secs(120),
        );
    }

    #[cfg(all(target_os = "linux", feature = "http2"))]
    fn served_file_roots_child(base: &std::path::Path) -> i32 {
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };
        let (b, cfg) = served_file_tree(base);
        // ライブラリのフック（アプリの上書き）は route[0]、環境変数の上書きは route[1] を memory にする
        crate::config_override::set_global_overrides(
            crate::config_override::env_overrides_from(vec![(
                "VEIL_OVERRIDE_1",
                r#"route.1.action.mode = "memory""#,
            )])
            .unwrap(),
        );
        #[cfg(feature = "handler")]
        crate::config_override::set_library_hook(Box::new(|root: &mut toml::Value| {
            if let Some(action) = root
                .get_mut("route")
                .and_then(|r| r.get_mut(0))
                .and_then(|r| r.get_mut("action"))
                .and_then(|a| a.as_table_mut())
            {
                action.insert("mode".into(), toml::Value::String("memory".into()));
            }
            Ok(())
        }))
        .unwrap();
        let snapshot = |first: &str, second: &str| -> toml::Value {
            toml::from_str(&format!(
                "[[route]]\n[route.conditions]\npath = \"/a\"\n[route.action]\ntype = \"File\"\npath = \"{first}\"\n\
                 [[route]]\n[route.conditions]\npath = \"/b\"\n[route.action]\ntype = \"File\"\npath = \"{second}\"\n"
            ))
            .unwrap()
        };
        let inside = format!("{b}/www/index.html");
        let outside = format!("{b}/secret/key.pem");
        let outside_text = format!("the memory file {outside} is outside landlock_read_paths");

        // Landlock を掛けない設定（起動が許可を置かない）は限らない
        let r = apply_overlay_file_side(snapshot(&outside, &outside), &cfg);
        check(r.is_ok(), &format!("refused without Landlock: {r:?}"));
        crate::config_override::swap_vds_overlay(None);
        // ここから Landlock を掛ける設定（起動が許可を置いた後）
        set_allow_lists(&b);

        // 両方とも許可の下: 通る
        let r = apply_overlay_file_side(snapshot(&inside, &inside), &cfg);
        check(r.is_ok(), &format!("both inside: {r:?}"));
        // ライブラリのフック（アプリの上書き）が memory にした route[0] が外
        #[cfg(feature = "handler")]
        {
            let r = apply_overlay_file_side(snapshot(&outside, &inside), &cfg);
            check(
                r.as_ref()
                    .is_err_and(|e| e.contains("route[0]") && e.contains(&outside_text)),
                &format!("the library hook made route[0] a memory route outside: {r:?}"),
            );
        }
        // 環境変数の上書きが memory にした route[1] が外
        let r = apply_overlay_file_side(snapshot(&inside, &outside), &cfg);
        check(
            r.as_ref()
                .is_err_and(|e| e.contains("route[1]") && e.contains(&outside_text)),
            &format!("the override made route[1] a memory route outside: {r:?}"),
        );
        // 断ったときはオーバーレイを戻す（前の成功したスナップショットのまま）
        let current = crate::config_override::swap_vds_overlay(None);
        check(
            current.as_deref() == Some(&snapshot(&inside, &inside)),
            "the rejected snapshot was left in place",
        );
        crate::config_override::swap_vds_overlay(current);

        // 適用が外のスナップショットを差し替えてから戻すまでの間に、別のスレッドが読み込む（SIGHUP・管理 API の
        // リロード）: 上書き・フックが memory にしたルートも、そのスレッドの読み込みが断り、動いている設定を替えない
        // フックの場合は handler feature のときだけ（フックを置いたとき）
        let cases = [
            Some((snapshot(&inside, &outside), "route[1]")),
            cfg!(feature = "handler").then(|| (snapshot(&outside, &inside), "route[0]")),
        ];
        for (snap, route) in cases.into_iter().flatten() {
            let running = crate::config::CURRENT_CONFIG.load_full();
            let previous = crate::config_override::swap_vds_overlay(Some(Arc::new(snap)));
            let path = cfg.clone();
            let r = on_another_thread(move || crate::config::reload_config(&path));
            crate::config_override::swap_vds_overlay(previous);
            check(
                r.as_ref()
                    .is_err_and(|e| e.contains(route) && e.contains(&outside_text)),
                &format!("a reload on another thread loaded {route} turned into an outside memory route: {r:?}"),
            );
            check(
                Arc::ptr_eq(&running, &crate::config::CURRENT_CONFIG.load_full()),
                "a refused reload on another thread replaced the running configuration",
            );
        }
        fails
    }

    /// B-657: スナップショットからルートが来る設定の読み込みは、読み込むスレッドがどれでも、クライアントへ返すために読む
    /// ファイルを Landlock の許可の下に限る。以前は適用の手伝いのスレッドだけが限ったので、適用が外のスナップショットを
    /// 差し替えてから戻すまでの間に、SIGHUP・管理 API のリロードのスレッドが同じオーバーレイで読み込むと、限られずに外を
    /// 読んで動いている設定を替えた。受け入れたスナップショットのルートのリンクを外へ付け替えた後のローカルのリロードも
    /// 限られなかった。オーバーレイ・許可はプロセスで 1 つなので、子プロセスで確かめる（Landlock そのものは要らない）
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn every_load_is_limited_while_the_overlay_supplies_routes() {
        const CHILD_ENV: &str = "VEIL_B657_LOAD_CHILD";
        if let Ok(base) = std::env::var(CHILD_ENV) {
            std::process::exit(served_file_load_child(std::path::Path::new(&base)));
        }
        let base = std::env::temp_dir().join(format!("veil-b657-load-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = crate::security::landlock_child::RemoveOnDrop(base.clone());
        crate::security::landlock_child::run(
            "vds::tests::every_load_is_limited_while_the_overlay_supplies_routes",
            (CHILD_ENV, &base),
            Duration::from_secs(120),
        );
    }

    // 理由付き allow: 試験の子プロセス（ファイルを作り、リンクを付け替える）
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[allow(clippy::disallowed_methods)]
    fn served_file_load_child(base: &std::path::Path) -> i32 {
        use crate::config_override::swap_vds_overlay;
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };
        let (b, cfg) = served_file_tree(base);
        set_allow_lists(&b);
        // オーバーレイ（スナップショット）のルート。`actions` の i 番目が route[i]
        let overlay = |actions: &[String]| -> toml::Value {
            let routes: String = actions
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    format!(
                        "[[route]]\n[route.conditions]\npath = \"/r{i}\"\n[route.action]\n{a}\n"
                    )
                })
                .collect();
            toml::from_str(&routes).unwrap()
        };
        let memory = |p: &str| format!("type = \"File\"\npath = \"{p}\"\nmode = \"memory\"");
        let outside_text = |p: &str| format!("the memory file {p} is outside landlock_read_paths");
        let key = format!("{b}/secret/key.pem");
        let missing = format!("{b}/secret/missing");
        let link = format!("{b}/www/link");
        let running = || crate::config::CURRENT_CONFIG.load_full();

        // 適用が外のスナップショットを差し替えてから戻すまでの間（オーバーレイが入っている）に、別のスレッドが読み込む:
        // そのスレッドの読み込みが断り、動いている設定を替えない。外のファイルが無くても同じ文
        for p in [&key, &missing] {
            let before = running();
            let previous = swap_vds_overlay(Some(Arc::new(overlay(&[memory(p)]))));
            let path = cfg.clone();
            let r = on_another_thread(move || crate::config::reload_config(&path));
            // 起動の読み込み・`veil -t` とライブラリの確かめも同じ（どれも同じ関数で当てる）
            let path = cfg.clone();
            let startup = on_another_thread(move || crate::config::load_config(&path).map(drop));
            let path = cfg.clone();
            let test = on_another_thread(move || crate::config::test_config_file(&path));
            let path = cfg.clone();
            let test_startup =
                on_another_thread(move || crate::config::test_config_for_startup(&path));
            swap_vds_overlay(previous);
            for (what, r) in [
                ("reload_config", &r),
                ("load_config", &startup),
                ("test_config_file", &test),
                ("test_config_for_startup", &test_startup),
            ] {
                check(
                    r.as_ref().is_err_and(|e| e.contains(&outside_text(p))),
                    &format!("{what} on another thread with the outside overlay installed: {r:?}"),
                );
            }
            check(
                Arc::ptr_eq(&before, &running()),
                "a refused reload on another thread replaced the running configuration",
            );
        }

        // 受け入れたスナップショット（許可の下を指すリンク）の後、リンクを外へ付け替えてからのローカルのリロード（SIGHUP・
        // 管理 API）も断る。戻せば通る
        let r = apply_overlay_file_side(overlay(&[memory(&link)]), &cfg);
        check(
            r.is_ok(),
            &format!("the snapshot under the allowed path: {r:?}"),
        );
        let accepted = running();
        let repoint = |to: &str| {
            let tmp = format!("{link}.tmp");
            std::os::unix::fs::symlink(to, &tmp).unwrap();
            std::fs::rename(&tmp, &link).unwrap();
        };
        repoint(&key);
        let path = cfg.clone();
        let r = on_another_thread(move || crate::config::reload_config(&path));
        check(
            r.as_ref().is_err_and(|e| e.contains(&outside_text(&link))),
            &format!(
                "a local reload after the accepted snapshot's link was repointed outside: {r:?}"
            ),
        );
        let r = crate::config::reload_config(&cfg).map_err(|e| e.to_string());
        check(
            r.as_ref().is_err_and(|e| e.contains(&outside_text(&link))),
            &format!("the same reload on this thread: {r:?}"),
        );
        check(
            Arc::ptr_eq(&accepted, &running()),
            "a refused local reload replaced the running configuration",
        );
        repoint(&format!("{b}/www/index.html"));
        let path = cfg.clone();
        let r = on_another_thread(move || crate::config::reload_config(&path));
        check(
            r.is_ok(),
            &format!("the local reload with the link back inside: {r:?}"),
        );

        // `route` を持たないオーバーレイ: ルートはローカルの設定のもので、限らない（このスレッドで直前に断った読み込みの
        // 限りも残らない）
        let local = base.join("local.toml");
        std::fs::write(
            &local,
            format!(
                "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
                 [[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\n{}\n",
                memory(&key)
            ),
        )
        .unwrap();
        let previous = swap_vds_overlay(Some(Arc::new(toml::Value::Table(Default::default()))));
        let r = crate::config::reload_config(&local).map_err(|e| e.to_string());
        swap_vds_overlay(previous);
        check(
            r.is_ok(),
            &format!("an overlay without routes limited the local routes: {r:?}"),
        );

        // 読み込みが確かめるもの: memory のルートの本体と事前圧縮した兄弟（何番目のルートかが付く）。使わない兄弟・無い
        // 兄弟・sendfile のルート（ワーカーが Landlock の中で開く）は見ない
        let load = |actions: &[String]| -> Result<(), String> {
            let previous = swap_vds_overlay(Some(Arc::new(overlay(actions))));
            let r = crate::config::reload_config(&cfg).map_err(|e| e.to_string());
            swap_vds_overlay(previous);
            r
        };
        let page = format!("{b}/www/page.html");
        let r = load(&[memory(&format!("{b}/www/index.html"))]);
        check(r.is_ok(), &format!("inside: {r:?}"));
        for p in [&key, &missing] {
            let r = load(&[memory(&format!("{b}/www/index.html")), memory(p)]);
            check(
                r.as_ref()
                    .is_err_and(|e| e.contains("route[1]") && e.contains(&outside_text(p))),
                &format!("route[1] outside: {r:?}"),
            );
        }
        // 種類を書かないルートは File（既定）
        let r = load(&[format!("path = \"{key}\"\nmode = \"memory\"")]);
        check(r.is_err(), &format!("the default File type: {r:?}"));
        // 事前圧縮した兄弟が外を指す
        let r = load(&[format!("{}\nprecompressed = [\"gzip\"]", memory(&page))]);
        check(
            r.as_ref().is_err_and(|e| {
                e.contains(&format!(
                    "the precompressed file {page}.gz of the memory file {page} is outside landlock_read_paths"
                ))
            }),
            &format!("the precompressed sibling outside: {r:?}"),
        );
        // 使わない兄弟・無い兄弟は見ない
        let r = load(&[memory(&page)]);
        check(r.is_ok(), &format!("an unused sibling: {r:?}"));
        let r = load(&[format!("{}\nprecompressed = [\"br\"]", memory(&page))]);
        check(r.is_ok(), &format!("a missing sibling: {r:?}"));
        // sendfile のルートはワーカーが Landlock の中で開くので見ない
        let r = load(&[format!("type = \"File\"\npath = \"{key}\"")]);
        check(r.is_ok(), &format!("a sendfile route: {r:?}"));
        fails
    }

    /// 「期限を待たずに抜けた」を見る待ちの期限。B-808: 期限を過ぎて抜けても同じ種類が返り得るので、種類に加えて
    /// 「期限より前に戻った」を見る。期限は、機械が数秒止まっても届かない長さにする（短い上限を置かない）
    const FAR_DEADLINE: Duration = Duration::from_secs(120);

    /// B-597: 最初のスナップショットの待ちは、適用・期限切れ・停止の要求を分けて返す。停止は適用より先に見る。
    #[test]
    fn initial_wait_distinguishes_applied_timeout_and_stop() {
        // B-808: 「すぐ抜ける」の上限（5 秒）は、待ちの刻みが延びる退行を見る。1 秒以上の止まりを見た試行だけやり直す
        crate::test_timing::retry_on_stall(Duration::from_secs(1), initial_wait_cases);
    }

    /// [`initial_wait_distinguishes_applied_timeout_and_stop`] の 1 回分（状態とスレッドを毎回作る）
    // 理由付き allow: 試験の中で、印を立てる側のスレッドを少し遅らせる
    #[allow(clippy::disallowed_methods)]
    fn initial_wait_cases() {
        /// 待ちの途中の適用・停止に気付いて戻るまでの上限
        const PROMPT: Duration = Duration::from_secs(5);
        // 期限切れ
        let state = (Mutex::new(InitialState::new()), Condvar::new());
        let stop = AtomicBool::new(false);
        let t = std::time::Instant::now();
        assert_eq!(
            wait_initial_on(&state, &stop, Duration::from_millis(50)),
            InitialSnapshot::TimedOut
        );
        assert!(t.elapsed() >= Duration::from_millis(50));

        // 適用済み
        let applied = || InitialState {
            applied: true,
            ..InitialState::new()
        };
        let state = (Mutex::new(applied()), Condvar::new());
        assert_eq!(
            wait_initial_on(&state, &stop, Duration::from_secs(30)),
            InitialSnapshot::Applied
        );

        // 待ちの途中で適用される（別のスレッドが印を立てて起こす）
        let state = std::sync::Arc::new((Mutex::new(InitialState::new()), Condvar::new()));
        let s2 = std::sync::Arc::clone(&state);
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            s2.0.lock().unwrap().applied = true;
            s2.1.notify_all();
        });
        let t = std::time::Instant::now();
        assert_eq!(
            wait_initial_on(&state, &stop, FAR_DEADLINE),
            InitialSnapshot::Applied
        );
        assert!(t.elapsed() < PROMPT, "{:?}", t.elapsed());
        setter.join().unwrap();

        // 待ちの途中で停止を求められる: 期限を待たずに抜ける
        let state = (Mutex::new(InitialState::new()), Condvar::new());
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = std::sync::Arc::clone(&stop);
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            stop2.store(true, Ordering::SeqCst);
        });
        let t = std::time::Instant::now();
        assert_eq!(
            wait_initial_on(&state, &stop, FAR_DEADLINE),
            InitialSnapshot::StopRequested
        );
        assert!(t.elapsed() < PROMPT, "{:?}", t.elapsed());
        stopper.join().unwrap();

        // 停止の要求は適用より先に見る（止めるサーバの待ち受けを開かない）
        let state = (Mutex::new(applied()), Condvar::new());
        let stop = AtomicBool::new(true);
        assert_eq!(
            wait_initial_on(&state, &stop, Duration::from_secs(30)),
            InitialSnapshot::StopRequested
        );
    }

    /// B-658: 待ちの間に VDS のスレッドが終わったら（panic も）、期限を待たずに抜け、終わり方を返す。適用して
    /// から終わったスレッドは適用を返し、停止の要求はどれより先に見る。以前はスレッドの終わりが待ちを起こさず、期限まで
    /// 待った。スレッドは本番と同じく `spawn_vds_thread_on` で作る（状態はこの試験のもの）
    #[test]
    fn initial_wait_ends_when_the_vds_thread_stops() {
        static PANICKED: (Mutex<InitialState>, Condvar) =
            (Mutex::new(InitialState::new()), Condvar::new());
        static RETURNED: (Mutex<InitialState>, Condvar) =
            (Mutex::new(InitialState::new()), Condvar::new());
        static APPLIED: (Mutex<InitialState>, Condvar) =
            (Mutex::new(InitialState::new()), Condvar::new());
        let stop = AtomicBool::new(false);
        for (state, panics) in [(&PANICKED, true), (&RETURNED, false)] {
            // スレッドは待ちが始まる前にも後にも終わり得る（後なら待ちの中で起こされ、前なら待ちがすぐに見る）。どちらも同じ結果
            let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
            spawn_vds_thread_on(state, move || {
                let _ = go_rx.recv();
                if panics {
                    panic!("a test panic in the VDS thread");
                }
            })
            .unwrap();
            let t = std::time::Instant::now();
            go_tx.send(()).unwrap();
            assert_eq!(
                wait_initial_on(state, &stop, FAR_DEADLINE),
                InitialSnapshot::ThreadStopped { panicked: panics }
            );
            assert!(t.elapsed() < FAR_DEADLINE, "{:?}", t.elapsed());
        }
        // 適用してから終わった: 適用
        APPLIED.0.lock().unwrap().applied = true;
        spawn_vds_thread_on(&APPLIED, || {}).unwrap();
        assert_eq!(
            wait_initial_on(&APPLIED, &stop, Duration::from_secs(30)),
            InitialSnapshot::Applied
        );
        // 停止の要求が先
        let stopping = AtomicBool::new(true);
        assert_eq!(
            wait_initial_on(&RETURNED, &stopping, Duration::from_secs(30)),
            InitialSnapshot::StopRequested
        );
        // 前に作ったスレッドの終わりは、後に作ったスレッドの待ちに数えない（後のスレッドは動いている）
        let (old_tx, old_rx) = std::sync::mpsc::channel::<()>();
        let (new_tx, new_rx) = std::sync::mpsc::channel::<()>();
        let (old_done_tx, old_done_rx) = std::sync::mpsc::channel::<()>();
        spawn_vds_thread_on(&RETURNED, move || {
            let _ = old_rx.recv();
            // 本体の終わりの印。スレッドの終わりの知らせ（`Drop`）はこの直後で、下の待ち（300ms）の間に届く
            drop(old_done_tx);
        })
        .unwrap();
        spawn_vds_thread_on(&RETURNED, move || {
            let _ = new_rx.recv();
        })
        .unwrap();
        old_tx.send(()).unwrap();
        let _ = old_done_rx.recv();
        assert_eq!(
            wait_initial_on(&RETURNED, &stop, Duration::from_millis(300)),
            InitialSnapshot::TimedOut
        );
        new_tx.send(()).unwrap();
        assert_eq!(
            wait_initial_on(&RETURNED, &stop, Duration::from_secs(30)),
            InitialSnapshot::ThreadStopped { panicked: false }
        );
    }

    #[test]
    fn resources_become_overlay() {
        let res = vec![
            json!({"@type": TYPE_ROUTE, "name": "r1",
                   "conditions": {"path": "/a"}, "action": {"type": "Proxy", "upstream": "pool"}}),
            json!({"@type": TYPE_UPSTREAM, "name": "pool", "servers": ["127.0.0.1:1"], "x": null}),
        ];
        let ov = resources_to_overlay(&res, 10, &[]).unwrap();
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
        assert!(apply_overlay(&mut root, &ov));
        assert_eq!(root["route"].as_array().unwrap().len(), 1);
        assert_eq!(root["route"][0]["conditions"]["path"].as_str(), Some("/a"));
        assert_eq!(root["server"]["listen"].as_str(), Some("x"));

        // B-657: `route` と `upstreams` のほかは当てない（スナップショットは `[security]` を変えられない）。`route` を
        // 持たないオーバーレイは、ルートを差し替えない（偽）
        let ov: toml::Value = toml::from_str(
            "[security]\nenable_landlock = false\nlandlock_read_paths = [\"/\"]\n[upstreams.pool]\nservers = [\"127.0.0.1:2\"]\n",
        )
        .unwrap();
        assert!(!apply_overlay(&mut root, &ov));
        assert!(root.get("security").is_none());
        assert_eq!(root["route"][0]["conditions"]["path"].as_str(), Some("/a"));
        assert_eq!(
            root["upstreams"]["pool"]["servers"][0].as_str(),
            Some("127.0.0.1:2")
        );
    }

    fn all_runtime_keys() -> Vec<String> {
        RUNTIME_KEYS.iter().map(|k| k.to_string()).collect()
    }

    fn runtime_resource(body: Value) -> Value {
        let mut r = body;
        r["@type"] = json!(TYPE_RUNTIME);
        r
    }

    /// F-391: 配れるキーの表は固定で、サンドボックス・権限・待ち受け・TLS・制御の境界・ファイルのパスのキーを含まない。
    /// キーを足すときは、リロードで本当に効くことを確かめてから、下の一覧と
    /// `every_runtime_key_takes_effect_on_apply_and_reverts` を一緒に直す
    #[test]
    fn runtime_key_table_is_fixed_and_safe() {
        assert_eq!(
            RUNTIME_KEYS,
            [
                "prometheus.enabled",
                "security.blocked_ips",
                "security.escaped_slashes",
                "security.path_normalization",
            ]
        );
        const FORBIDDEN_SECTIONS: &[&str] = &[
            "server",
            "listener",
            "l4",
            "http3",
            "tls",
            "tls_client",
            "vds",
            "acme",
            "admin",
            "api",
            "wasm",
            "route",
            "upstreams",
        ];
        const FORBIDDEN_WORDS: &[&str] = &[
            "seccomp",
            "landlock",
            "sandbox",
            "capsicum",
            "jail",
            "unveil",
            "pledge",
            "job_object",
            "privileges",
            "chroot",
            "allow_security_failures",
        ];
        for key in RUNTIME_KEYS {
            let (section, _) = key.split_once('.').expect("a key inside a table");
            assert!(!FORBIDDEN_SECTIONS.contains(&section), "{key}");
            for w in FORBIDDEN_WORDS {
                assert!(!key.contains(w), "{key} contains {w}");
            }
            // ファイルのパスを取るキー（この設定では `path`・`*_path(s)`・`*_dir`・`*_file` の名前）
            let last = key.rsplit('.').next().unwrap();
            for suffix in ["path", "paths", "dir", "file", "cert", "key"] {
                assert!(!last.ends_with(suffix), "{key} ends with {suffix}");
            }
        }
    }

    /// F-391: 表に無いキー・`[vds] runtime_keys` に無いキーは、名前を挙げてスナップショットの全体を断る
    #[test]
    fn runtime_keys_outside_the_table_or_the_local_list_are_refused() {
        let build = |body: Value, allowed: &[String]| {
            resources_to_overlay(&[runtime_resource(body)], 10, allowed)
        };
        let all = all_runtime_keys();

        // 表に無いキー: 全部の名前が出る。ローカルが許しても（検査を通らない設定だが）配れない
        let mut wide = all.clone();
        wide.extend(["security.enable_landlock".into(), "server.threads".into()]);
        let e = build(
            json!({"security": {"blocked_ips": ["192.0.2.1"], "enable_landlock": false}, "server": {"threads": 1}}),
            &wide,
        )
        .unwrap_err();
        assert!(
            e.contains("cannot be delivered by VDS")
                && e.contains("security.enable_landlock")
                && e.contains("server.threads")
                && !e.contains("blocked_ips"),
            "{e}"
        );
        // 表の値・表の途中の値もキーとして断る（表ごとの置き換えはできない）
        for (body, name) in [
            (json!({"security": null}), "security"),
            (json!({"security": []}), "security"),
            (json!({"vds": {"runtime_keys": ["x"]}}), "vds.runtime_keys"),
            // ドットを含む 1 個のキーは入れ子の security.blocked_ips ではない
            (
                json!({"security.blocked_ips": []}),
                r#""security.blocked_ips""#,
            ),
        ] {
            let e = build(body, &all).unwrap_err();
            assert!(e.ends_with(&format!("by VDS: {name}")), "{name}: {e}");
        }
        // 並べる名前の数には上限がある
        let many: serde_json::Map<String, Value> =
            (0..13).map(|i| (format!("k{i:02}"), json!(1))).collect();
        let e = build(Value::Object(many), &all).unwrap_err();
        assert!(e.contains("k09") && e.ends_with("and 3 more"), "{e}");

        // 表にあるがローカルが許していないキー（既定は何も許さない）
        let body = json!({"security": {"blocked_ips": ["192.0.2.1"], "path_normalization": "off"}});
        let e = build(body.clone(), &["security.blocked_ips".into()]).unwrap_err();
        assert!(
            e.contains("[vds] runtime_keys")
                && e.contains("security.path_normalization")
                && !e.contains("blocked_ips"),
            "{e}"
        );
        assert!(VdsConfig::default().runtime_keys.is_empty());
        let e = build(body.clone(), &VdsConfig::default().runtime_keys).unwrap_err();
        assert!(e.contains("security.blocked_ips"), "{e}");
        assert!(build(body, &all).is_ok());

        // 1 スナップショットに 1 つまで
        let one = runtime_resource(json!({}));
        let e = resources_to_overlay(&[one.clone(), one], 10, &all).unwrap_err();
        assert!(e.contains("resource[1]") && e.contains("only one"), "{e}");
    }

    /// F-391: 実行時の値は葉のキーだけを上書きし、消えたキーはファイルの値へ戻る。ルートと上流には触れない
    #[test]
    fn runtime_values_overwrite_only_their_leaf() {
        let file = || -> toml::Value {
            toml::from_str(
                "[security]\nenable_landlock = true\nblocked_ips = [\"192.0.2.1\"]\n\
                 [[route]]\naction = { type = \"File\", path = \"/\" }\n",
            )
            .unwrap()
        };
        let overlay = |body: Value| {
            resources_to_overlay(&[runtime_resource(body)], 10, &all_runtime_keys()).unwrap()
        };
        let mut root = file();
        let ov = overlay(json!({
            "name": "ignored",
            "security": {"blocked_ips": ["203.0.113.0/24"], "escaped_slashes": null},
            "prometheus": {"enabled": true},
        }));
        assert!(
            !apply_overlay(&mut root, &ov),
            "a Runtime resource supplies no routes"
        );
        assert_eq!(
            root["security"]["blocked_ips"],
            toml::Value::Array(vec!["203.0.113.0/24".into()])
        );
        assert_eq!(root["security"]["enable_landlock"].as_bool(), Some(true));
        assert!(root["security"].get("escaped_slashes").is_none());
        // ファイルに無い表は作る
        assert_eq!(root["prometheus"]["enabled"].as_bool(), Some(true));
        assert_eq!(root["route"], file()["route"]);
        assert!(root.get("upstreams").is_none() && root.get(OVERLAY_RUNTIME).is_none());

        // 値の無い Runtime は何も当てない（「空のスナップショット」ではないので、ルートも空にしない）
        for body in [json!({}), json!({"security": {}})] {
            let mut root = file();
            assert!(!apply_overlay(&mut root, &overlay(body)));
            assert_eq!(root, file());
        }

        // オーバーレイに表の外のキーが紛れても当てない
        let ov: toml::Value =
            toml::from_str("[runtime]\n\"security.enable_landlock\" = false\n").unwrap();
        let mut root = file();
        apply_overlay(&mut root, &ov);
        assert_eq!(root, file());
    }

    /// F-391: NACK・ログに出すキーの名前は 1 つ 64 バイトまで（UTF-8 の境界で切り、省略の印を付ける）
    #[test]
    fn refused_key_names_are_truncated() {
        let long = "x".repeat(10_000);
        // 引用符で囲む名前。64 バイト目が 3 バイトの文字の途中になる
        let wide = format!("a{}", "あ".repeat(100));
        let mut body = serde_json::Map::new();
        body.insert(long, json!(1));
        body.insert(
            "security".into(),
            Value::Object([(wide, json!(1))].into_iter().collect()),
        );
        let e = resources_to_overlay(
            &[runtime_resource(Value::Object(body))],
            10,
            &all_runtime_keys(),
        )
        .unwrap_err();
        for name in [
            format!("{}...", "x".repeat(MAX_SHOWN_BYTES)),
            format!("security.\"a{}...", "あ".repeat(17)),
        ] {
            assert!(e.contains(&name), "{name}: {e}");
        }
        assert!(e.len() < 250, "{}: {e}", e.len());
    }

    /// F-391: 「配られていない種類は、ファイルの値」。ルートを含むスナップショットの後で、ルートの無い（実行時の値だけの）
    /// スナップショットが来ると、ファイルのルートに戻る。ルート無しになるのは、空のスナップショットだけ
    #[test]
    fn a_snapshot_without_routes_falls_back_to_the_file_routes() {
        let file: toml::Value = toml::from_str(
            "[[route]]\n[route.conditions]\npath = \"/file\"\n\
             [route.action]\ntype = \"Respond\"\nstatus = 200\n",
        )
        .unwrap();
        let runtime = runtime_resource(json!({"prometheus": {"enabled": true}}));
        let route = json!({"@type": TYPE_ROUTE, "conditions": {"path": "/vds"},
                           "action": {"type": "Respond", "status": 404}});
        // スナップショットは毎回、ファイルの設定へ当て直す（前のスナップショットの上には重ねない）
        let load = |resources: &[Value]| {
            let overlay = resources_to_overlay(resources, 10, &all_runtime_keys()).unwrap();
            let mut root = file.clone();
            let routes = apply_overlay(&mut root, &overlay);
            (routes, root)
        };

        let (routes, root) = load(&[route, runtime.clone()]);
        assert!(routes);
        assert_eq!(
            root["route"][0]["conditions"]["path"].as_str(),
            Some("/vds")
        );
        assert_eq!(root["prometheus"]["enabled"].as_bool(), Some(true));

        let (routes, root) = load(&[runtime]);
        assert!(!routes);
        assert_eq!(root["route"], file["route"]);
        assert_eq!(root["prometheus"]["enabled"].as_bool(), Some(true));

        let (routes, root) = load(&[]);
        assert!(routes);
        assert_eq!(root["route"].as_array().map(Vec::len), Some(0));
    }

    /// F-391: 表に無いキーを `[vds] runtime_keys` に書いた設定は、起動・`veil -t` が誤りにする
    #[test]
    // 理由付き allow: 試験のフィクスチャの作成
    #[allow(clippy::disallowed_methods)]
    fn unknown_runtime_keys_are_a_configuration_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let check = |keys: &str| {
            std::fs::write(
                &path,
                format!(
                    "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
                     [vds]\nruntime_keys = {keys}\n"
                ),
            )
            .unwrap();
            crate::config::test_config_file(&path).map_err(|e| e.to_string())
        };
        assert_eq!(check("[]"), Ok(()));
        assert_eq!(check(&format!("{:?}", all_runtime_keys())), Ok(()));
        for bad in [
            "security.enable_seccomp",
            "vds.server",
            "security",
            "blocked_ips",
        ] {
            let e = check(&format!("[\"security.blocked_ips\", {bad:?}]")).unwrap_err();
            assert!(
                e.contains("[vds] runtime_keys") && e.contains(&format!("{bad:?}")),
                "{bad}: {e}"
            );
        }
        assert!(check("\"security.blocked_ips\"").is_err());
        assert_eq!(
            load_vds_config(&path).map(|_| ()).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    /// F-391: 要求は、解釈できるリソースの種類を制御プレーンへ伝える（gRPC の側は `vds_grpc` の試験）
    #[test]
    fn rest_node_lists_the_supported_types() {
        let n = rest_node("n1", "c1");
        assert_eq!(n["id"], "n1");
        assert_eq!(n["cluster"], "c1");
        assert_eq!(
            n["supported_types"],
            json!([TYPE_ROUTE, TYPE_UPSTREAM, TYPE_RUNTIME])
        );
    }

    /// F-391: 表の全部のキーが、スナップショットの適用（リロードの経路）で実際に効き、消すとファイルの値へ戻る。誤りの
    /// あるスナップショットは何も変えない。ローカルの上書きは勝ち、`overridden` に出る。設定・上書き・ライブラリのフックは
    /// プロセスで 1 つなので、子プロセスで確かめる
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[test]
    fn every_runtime_key_takes_effect_on_apply_and_reverts() {
        const CHILD_ENV: &str = "VEIL_F391_RUNTIME_CHILD";
        if let Ok(base) = std::env::var(CHILD_ENV) {
            std::process::exit(runtime_values_child(std::path::Path::new(&base)));
        }
        let base = std::env::temp_dir().join(format!("veil-f391-runtime-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = crate::security::landlock_child::RemoveOnDrop(base.clone());
        crate::security::landlock_child::run(
            "vds::tests::every_runtime_key_takes_effect_on_apply_and_reverts",
            (CHILD_ENV, &base),
            Duration::from_secs(120),
        );
    }

    // 理由付き allow: 試験の子プロセス（設定のファイルを書く）
    #[cfg(all(target_os = "linux", feature = "http2"))]
    #[allow(clippy::disallowed_methods)]
    fn runtime_values_child(base: &std::path::Path) -> i32 {
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };
        let blocked = |ip: &str| crate::config::is_ip_blocked(ip.parse().unwrap());
        // キーごとの、配る値と、それが効いているか（ワーカーが読む所で確かめる）
        let sample = |key: &str| -> Option<(Value, bool)> {
            use crate::path_norm::normalize_request_path;
            Some(match key {
                "prometheus.enabled" => (
                    json!({"prometheus": {"enabled": true}}),
                    crate::config::CURRENT_CONFIG
                        .load()
                        .prometheus_config
                        .enabled
                        && crate::metrics::metrics_runtime_enabled(),
                ),
                "security.blocked_ips" => (
                    json!({"security": {"blocked_ips": ["203.0.113.0/24"]}}),
                    blocked("203.0.113.7") && !blocked("192.0.2.1"),
                ),
                "security.escaped_slashes" => (
                    json!({"security": {"escaped_slashes": "reject"}}),
                    normalize_request_path(b"/a%2Fb").is_err(),
                ),
                "security.path_normalization" => (
                    json!({"security": {"path_normalization": "merge_slashes"}}),
                    matches!(normalize_request_path(b"/a//b"), Ok(Some(p)) if p == b"/a/b"),
                ),
                _ => return None,
            })
        };
        let in_effect = |key: &str| sample(key).is_some_and(|(_, on)| on);
        let cfg = base.join("config.toml");
        std::fs::write(
            &cfg,
            "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n\
             [security]\nblocked_ips = [\"192.0.2.1\"]\n",
        )
        .unwrap();
        let files = match FileHelper::spawn(String::new(), cfg.clone(), None) {
            Ok(f) => f,
            Err(_) => panic!("cannot start the file thread"),
        };
        let apply_with = |body: Value, runtime_keys: Vec<String>| -> Result<(), String> {
            let vds = VdsConfig {
                runtime_keys,
                ..Default::default()
            };
            apply_snapshot(
                "v".into(),
                "n".into(),
                TYPE_SNAPSHOT,
                &[runtime_resource(body)],
                &vds,
                &files,
            )
            .map(|_| ())
            .map_err(|(_, e)| e)
        };
        let apply = |body: Value| apply_with(body, all_runtime_keys());
        let shown = || status().map(|s| (s.runtime, s.overridden));

        for &key in RUNTIME_KEYS {
            let Some((body, _)) = sample(key) else {
                check(
                    false,
                    &format!("{key}: no check that the delivered value takes effect"),
                );
                continue;
            };
            let r = apply(json!({}));
            check(
                r.is_ok() && !in_effect(key) && blocked("192.0.2.1"),
                &format!("{key}: not the file value before the delivery: {r:?}"),
            );
            let r = apply(body);
            check(
                r.is_ok() && in_effect(key),
                &format!("{key}: the delivered value is not in effect: {r:?}"),
            );
            check(
                shown() == Some((vec![key], vec![])),
                &format!("{key}: status {:?}", shown()),
            );
            // ローカルのリロード（SIGHUP）でも配られた値のまま
            let r = crate::config::reload_config(&cfg).map_err(|e| e.to_string());
            check(
                r.is_ok() && in_effect(key),
                &format!("{key}: lost by a local reload: {r:?}"),
            );
            // 消したらファイルの値へ戻る
            let r = apply(json!({}));
            check(
                r.is_ok() && !in_effect(key) && blocked("192.0.2.1"),
                &format!("{key}: not back to the file value after its removal: {r:?}"),
            );
            check(
                shown() == Some((vec![], vec![])),
                &format!("{key}: status after its removal {:?}", shown()),
            );
        }

        // B-781: 前後の空白の付いた項目も、配られたら効く（検査と適用で同じ読み方）
        let r =
            apply(json!({"security": {"blocked_ips": [" 203.0.113.0/24\t", "\n2001:db8::7 "]}}));
        check(
            r.is_ok() && blocked("203.0.113.7") && blocked("2001:db8::7"),
            &format!("padded blocked_ips entries are not in effect: {r:?}"),
        );

        // 誤りが 1 つでもあれば何も変わらない（正しい値も入らず、前に配られた値が残る）
        let r = apply(json!({"security": {"escaped_slashes": "reject"}}));
        check(r.is_ok(), &format!("escaped_slashes: {r:?}"));
        for (body, keys, name) in [
            // 型の違う値・読めない値（リロードの検証が断る）
            (
                json!({"prometheus": {"enabled": true}, "security": {"blocked_ips": "203.0.113.7"}}),
                all_runtime_keys(),
                "security.blocked_ips",
            ),
            (
                json!({"prometheus": {"enabled": true}, "security": {"blocked_ips": ["not an address"]}}),
                all_runtime_keys(),
                "[security] blocked_ips",
            ),
            // B-781: 読み手で解釈が割れる書き方（先頭の 0）の項目
            (
                json!({"prometheus": {"enabled": true},
                       "security": {"blocked_ips": ["203.0.113.0/24", "010.0.0.1"]}}),
                all_runtime_keys(),
                "[security] blocked_ips: invalid IP address or CIDR range at entry 2",
            ),
            // B-780: 件数の上限を超える一覧
            (
                json!({"prometheus": {"enabled": true},
                       "security": {"blocked_ips": vec!["203.0.113.9"; 1_000_001]}}),
                all_runtime_keys(),
                "[security] blocked_ips: 1000001 entries exceed the limit of 1000000",
            ),
            (
                json!({"prometheus": {"enabled": true}, "security": {"path_normalization": "sometimes"}}),
                all_runtime_keys(),
                "security.path_normalization",
            ),
            // 表の外・許しの外
            (
                json!({"prometheus": {"enabled": true}, "security": {"enable_seccomp": false}}),
                all_runtime_keys(),
                "security.enable_seccomp",
            ),
            (
                json!({"prometheus": {"enabled": true}, "security": {"blocked_ips": []}}),
                vec!["prometheus.enabled".into()],
                "security.blocked_ips",
            ),
        ] {
            let r = apply_with(body, keys);
            check(
                r.as_ref().is_err_and(|e| e.contains(name)),
                &format!("{name}: not refused by name: {r:?}"),
            );
            check(
                !in_effect("prometheus.enabled")
                    && in_effect("security.escaped_slashes")
                    && blocked("192.0.2.1"),
                &format!("{name}: the refused snapshot changed something"),
            );
            check(
                shown() == Some((vec!["security.escaped_slashes"], vec![])),
                &format!("{name}: status after the refusal {:?}", shown()),
            );
        }

        // ルートで断られるスナップショットの blocked_ips は効かない（プロセス全体への反映は、ルートの組み立ての後）。
        // 2 つ目は設定の検査を通り、ルートの組み立て（上流の TLS のファイルの読み込み）で失敗する
        let missing_ca = base.join("missing-ca.pem");
        for (upstream, route_to, name) in [
            (json!(null), "nowhere", "Unknown upstream 'nowhere'"),
            (
                json!({"@type": TYPE_UPSTREAM, "name": "bad", "servers": ["https://127.0.0.1:1"],
                       "tls_ca": missing_ca.to_string_lossy()}),
                "bad",
                "[upstreams.bad]",
            ),
        ] {
            let mut resources = vec![
                runtime_resource(json!({"security": {"blocked_ips": ["203.0.113.0/24"]}})),
                json!({"@type": TYPE_ROUTE, "conditions": {"path": "/*"},
                       "action": {"type": "Proxy", "upstream": route_to}}),
            ];
            if !upstream.is_null() {
                resources.push(upstream);
            }
            let vds = VdsConfig {
                runtime_keys: all_runtime_keys(),
                ..Default::default()
            };
            let r = apply_snapshot(
                "v".into(),
                "n".into(),
                TYPE_SNAPSHOT,
                &resources,
                &vds,
                &files,
            );
            check(
                r.as_ref().is_err_and(|(_, e)| e.contains(name)),
                &format!("{name}: not refused: {r:?}"),
            );
            check(
                blocked("192.0.2.1")
                    && !blocked("203.0.113.7")
                    && in_effect("security.escaped_slashes"),
                &format!("{name}: the refused snapshot changed a runtime value"),
            );
        }

        // 環境変数・CLI の上書きが勝つ（表ごとの上書きも）。隠れたキーは overridden に出る
        let mut overrides = crate::config_override::env_overrides_from(vec![(
            "VEIL_OVERRIDE_1",
            r#"security.blocked_ips = ["198.51.100.1"]"#,
        )])
        .unwrap();
        overrides.push(
            crate::config_override::ConfigOverride::parse("prometheus = { path = \"/m\" }")
                .unwrap(),
        );
        crate::config_override::set_global_overrides(overrides);
        let body = json!({
            "prometheus": {"enabled": true},
            "security": {"blocked_ips": ["203.0.113.0/24"], "escaped_slashes": "reject"},
        });
        let r = apply(body.clone());
        check(
            r.is_ok()
                && blocked("198.51.100.1")
                && !blocked("203.0.113.7")
                && !in_effect("prometheus.enabled")
                && in_effect("security.escaped_slashes"),
            &format!("the local overrides did not win: {r:?}"),
        );
        check(
            shown()
                == Some((
                    vec!["security.escaped_slashes"],
                    vec!["prometheus.enabled", "security.blocked_ips"],
                )),
            &format!("status under overrides {:?}", shown()),
        );
        // ライブラリの設定（インライン・ビルダ）も勝つ
        #[cfg(feature = "handler")]
        {
            crate::config_override::set_library_hook(Box::new(|root: &mut toml::Value| {
                crate::config_override::ConfigOverride::parse("security.escaped_slashes = keep")?
                    .apply(root)
            }))
            .unwrap();
            let r = apply(body);
            check(
                r.is_ok()
                    && !in_effect("security.escaped_slashes")
                    && shown().is_some_and(|(on, hidden)| on.is_empty() && hidden.len() == 3),
                &format!("the library configuration did not win: {r:?} {:?}", shown()),
            );
        }
        fails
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
        assert!(resources_to_overlay(&res, 2, &[])
            .unwrap_err()
            .contains("too many"));
        assert!(resources_to_overlay(&[json!({"@type": "x"})], 5, &[]).is_err());
        assert!(resources_to_overlay(&[json!({"@type": TYPE_UPSTREAM})], 5, &[]).is_err());
        // 空のスナップショットは「全部空」
        let ov = resources_to_overlay(&[], 5, &[]).unwrap();
        assert_eq!(ov["route"].as_array().unwrap().len(), 0);
    }

    /// B-801: 応答そのものの型の誤りの文も値を含まない（位置と期待する型は残す）
    #[test]
    fn b801_discovery_response_errors_carry_no_values() {
        for (body, want) in [
            (
                r#"{"version_info": "1", "resources": "veil-b801-marker"}"#,
                "invalid type: string, expected a sequence at line 1 column ",
            ),
            (
                r#"{"version_info": "1", "nonce": ["veil-b801-marker"]}"#,
                "invalid type: sequence, expected a string at line 1 column ",
            ),
            (
                r#"{"version_info": null, "x": "veil-b801-marker"}"#,
                "invalid type: null, expected a string at line 1 column ",
            ),
            (
                r#"{"nonce": "veil-b801-marker"}"#,
                "missing field `version_info` at line 1 column ",
            ),
            (r#"{"version_info": "veil-b801-marker"#, "EOF while parsing"),
        ] {
            let e = parse_discovery_response(body.as_bytes()).err().expect(body);
            assert!(!e.contains("veil-b801"), "{body}: {e}");
            assert!(
                e.starts_with("invalid DiscoveryResponse: ") && e.contains(want),
                "{body}: {e}"
            );
        }
    }

    /// B-801: 制御プレーンが配った値の型・値の誤りは、NACK・管理 API・ログのどの文にも値を出さない。オーバーレイと管理
    /// API の状態はプロセスで 1 つなので、子プロセスで確かめる
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    #[cfg(target_os = "linux")]
    #[test]
    fn b801_snapshot_values_stay_out_of_every_error_text() {
        const CHILD_ENV: &str = "VEIL_B801_CHILD";
        if let Ok(base) = std::env::var(CHILD_ENV) {
            b801_child(std::path::Path::new(&base));
            return;
        }
        let base = std::env::temp_dir().join(format!("veil-b801-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = crate::security::landlock_child::RemoveOnDrop(base.clone());
        crate::security::landlock_child::run(
            "vds::tests::b801_snapshot_values_stay_out_of_every_error_text",
            (CHILD_ENV, &base),
            Duration::from_secs(120),
        );
    }

    // 理由付き allow: 試験の子プロセス（設定のファイルを書く）
    #[allow(clippy::disallowed_methods)]
    #[cfg(target_os = "linux")]
    fn b801_child(base: &std::path::Path) {
        const MARKER: &str = "veil-b801-marker";
        let path = base.join("config.toml");
        std::fs::write(
            &path,
            "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n",
        )
        .unwrap();
        let cases = [
            (
                json!({"@type": TYPE_RUNTIME, "security": {"blocked_ips": MARKER}}),
                "invalid type: string, expected a sequence",
            ),
            (
                json!({"@type": TYPE_UPSTREAM, "name": "u", "algorithm": MARKER,
                       "servers": ["http://127.0.0.1:1"]}),
                "unknown load balance algorithm, expected ",
            ),
            (
                json!({"@type": TYPE_ROUTE, "conditions": {"path": "/a"},
                       "action": {"type": "Redirect", "redirect_url": "/", "redirect_status": MARKER}}),
                "invalid type: string, expected u16",
            ),
        ];
        for (resource, want) in cases {
            let overlay = resources_to_overlay(&[resource], 10, &all_runtime_keys()).unwrap();
            // ログの文（適用の間のリロードの誤りの `Display`）
            let previous =
                crate::config_override::swap_vds_overlay(Some(Arc::new(overlay.clone())));
            let log = crate::config::reload_config(&path).unwrap_err().to_string();
            crate::config_override::swap_vds_overlay(previous);
            assert!(!log.contains(MARKER), "log: {log}");
            assert!(log.contains(want), "log: {log}");
            // NACK と管理 API の文
            let nack = apply_overlay_file_side(overlay, &path).unwrap_err();
            assert!(!nack.contains(MARKER), "NACK: {nack}");
            assert!(nack.contains(want), "NACK: {nack}");
            record_rejected("v1", &nack);
            let admin = status_json();
            assert!(!admin.contains(MARKER), "admin: {admin}");
        }
    }

    /// B-779: 設定ファイルが壊れている間の適用の誤りは、ファイルの中身（目印）を、NACK・管理 API・ログのどの文にも
    /// 出さない。以前は toml の `Display`（誤りの行の原文つき）や serde の文（値つき）がそのまま出た。スナップショットの値
    /// だけが原因の誤りは理由を返し、制御プレーンが送った文字列は切り詰めて 1 行にする。オーバーレイと管理 API の状態は
    /// プロセスで 1 つ（適用の途中のオーバーレイは、同じプロセスのほかの読み込みからも見える）なので、子プロセスで確かめる
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    #[cfg(target_os = "linux")]
    #[test]
    fn b779_error_texts_carry_no_file_content_and_bounded_remote_strings() {
        const CHILD_ENV: &str = "VEIL_B779_CHILD";
        if let Ok(base) = std::env::var(CHILD_ENV) {
            b779_child(std::path::Path::new(&base));
            return;
        }
        let base = std::env::temp_dir().join(format!("veil-b779-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = crate::security::landlock_child::RemoveOnDrop(base.clone());
        crate::security::landlock_child::run(
            "vds::tests::b779_error_texts_carry_no_file_content_and_bounded_remote_strings",
            (CHILD_ENV, &base),
            Duration::from_secs(120),
        );
    }

    // 理由付き allow: 試験の子プロセス（設定のファイルを書く）
    #[allow(clippy::disallowed_methods)]
    #[cfg(target_os = "linux")]
    fn b779_child(base: &std::path::Path) {
        const MARKER: &str = "veil-b779-marker";
        let path = base.join("config.toml");
        let empty = || toml::Value::Table(toml::Table::new());
        // (設定ファイル, ログの文も確かめるか, NACK の文の始まり)
        let cases = [
            // 構文: 閉じ忘れの文字列
            (
                format!("[admin]\nsecret = \"{MARKER}\n"),
                true,
                "config file parse error at line 2 column ",
            ),
            // 型: 誤りの行のコメントに目印
            (
                format!("[server]\nenable_secure_redirect = 5 # {MARKER}\n"),
                true,
                "config file is invalid at line 2 column 26",
            ),
            // 型: 値そのものが目印（B-801: ログの文にも値を出さない）
            (
                format!("[server]\nenable_secure_redirect = \"{MARKER}\"\n"),
                true,
                "config file is invalid at line 2 column 26",
            ),
        ];
        for (text, check_log, want) in cases {
            std::fs::write(&path, &text).unwrap();
            // NACK の文（手伝いのスレッドの適用と同じ関数。空のオーバーレイは何も差し替えない）
            let nack = apply_overlay_file_side(empty(), &path).unwrap_err();
            assert!(!nack.contains(MARKER), "NACK: {nack}");
            assert!(nack.starts_with(want), "NACK: {nack}");
            // 管理 API の文
            record_rejected("v1", &nack);
            let admin = status_json();
            assert!(!admin.contains(MARKER), "admin: {admin}");
            assert!(admin.contains(want), "admin: {admin}");
            if !check_log {
                continue;
            }
            // ログの文（SIGHUP のリロード・`veil -t`・`[vds]` の読み込み。起動も同じ読み込み）
            let prefix = format!("{}:2:", path.display());
            let mut logs = vec![
                crate::config::reload_config(&path).unwrap_err().to_string(),
                crate::config::test_config_file(&path)
                    .unwrap_err()
                    .to_string(),
            ];
            // `[vds]` の読み込みは `[server]` の型を見ないので、構文の誤りでだけ失敗する
            match load_vds_config(&path) {
                Err(e) => logs.push(e.to_string()),
                Ok(_) => assert!(!want.contains("parse"), "[vds] was read from a broken file"),
            }
            for log in logs {
                assert!(!log.contains(MARKER), "log: {log}");
                assert!(log.starts_with(&prefix), "log: {log}");
                assert!(!log.contains('\n'), "log: {log:?}");
            }
        }

        // 制御プレーンが送った文字列: 長さを切り、制御文字をエスケープする（ログの行を増やさせない）
        std::fs::write(
            &path,
            "[server]\nlisten_cleartext = \"127.0.0.1:0\"\nenable_secure_redirect = false\n",
        )
        .unwrap();
        let evil = format!("x\nFAKE LOG LINE\u{1b}[31m{}", "y".repeat(5000));
        let bounded = |what: &str, e: &str| {
            assert!(
                !e.contains('\n') && !e.contains('\u{1b}'),
                "{what}: control characters: {e:?}"
            );
            assert!(e.len() < 300, "{what}: {} bytes", e.len());
        };
        let e = resources_to_overlay(&[json!({"@type": evil})], 10, &[]).unwrap_err();
        assert!(e.contains("unknown @type 'x\\nFAKE"), "{e}");
        bounded("@type", &e);
        // 検査の誤り（設定の読み直しを通る）: IP の一覧（B-781: 値は写さず、何番目の項目かだけ）とルートの上流の URL
        for (snapshot, shows_value) in [
            (
                json!({"@type": TYPE_RUNTIME, "security": {"blocked_ips": [evil.clone()]}}),
                false,
            ),
            (
                json!({"@type": TYPE_ROUTE, "conditions": {"path": evil.clone()},
                       "action": {"type": "Proxy", "url": evil.clone()}}),
                true,
            ),
        ] {
            let overlay = resources_to_overlay(&[snapshot], 10, &all_runtime_keys()).unwrap();
            let e = apply_overlay_file_side(overlay, &path).unwrap_err();
            assert_eq!(e.contains("FAKE LOG LINE"), shows_value, "{e}");
            assert!(shows_value || e.contains("at entry 1 ("), "{e}");
            bounded("validation", &e);
        }
        // NACK と管理 API の全体の上限（gRPC の相手の文のような、そのほかの長い文）
        record_rejected("v1", &format!("a\nb{}", "z".repeat(5000)));
        let last = status().unwrap().last_error.unwrap();
        assert!(last.len() <= 1024, "{} bytes", last.len());
        assert!(last.starts_with("a\\nb") && last.ends_with("..."), "{last}");
        record_connection(false, Some(format!("c\nd{}", "w".repeat(5000))));
        let last = status().unwrap().last_error.unwrap();
        assert!(last.len() <= 1024, "{} bytes", last.len());
        assert!(last.starts_with("c\\nd"), "{last}");

        // スナップショットの値だけが原因の型・値の誤り: 理由と、何番目のルートかを返す。ファイルのせいにしない
        let respond = json!({"@type": TYPE_ROUTE, "conditions": {"path": "/a"},
                             "action": {"type": "Respond", "status": 200, "body": "a"}});
        let no_url = json!({"@type": TYPE_ROUTE, "conditions": {"path": "/b"},
                            "action": {"type": "Proxy"}});
        let bad_route =
            || resources_to_overlay(&[respond.clone(), no_url.clone()], 10, &[]).unwrap();
        let nack = apply_overlay_file_side(bad_route(), &path).unwrap_err();
        assert!(
            nack.starts_with("snapshot is invalid (in `route[1].action`): ")
                && nack.contains("url or upstream"),
            "{nack}"
        );
        record_rejected("v1", &nack);
        assert_eq!(status().unwrap().last_error.as_deref(), Some(nack.as_str()));
        let runtime = resources_to_overlay(
            &[json!({"@type": TYPE_RUNTIME, "security": {"blocked_ips": "203.0.113.7"}})],
            10,
            &all_runtime_keys(),
        )
        .unwrap();
        let nack = apply_overlay_file_side(runtime, &path).unwrap_err();
        assert!(
            nack.starts_with("snapshot is invalid (in `security.blocked_ips`): invalid type: "),
            "{nack}"
        );

        // ファイルの型の誤りは、スナップショットを当てても理由を返さない（message はファイルの値を含む）
        std::fs::write(&path, format!("[security]\nblocked_ips = \"{MARKER}\"\n")).unwrap();
        let good = resources_to_overlay(std::slice::from_ref(&respond), 10, &[]).unwrap();
        let nack = apply_overlay_file_side(good, &path).unwrap_err();
        assert_eq!(nack, "config file is invalid at line 2 column 15");
        // ファイルとスナップショットの両方に誤りがあっても、ファイルの値は外向きの文に出ない（どちらが先に読まれても）
        for text in [
            format!("[server]\nenable_secure_redirect = \"{MARKER}\"\n"),
            format!("[admin]\nenabled = \"{MARKER}\"\n"),
        ] {
            std::fs::write(&path, text).unwrap();
            let nack = apply_overlay_file_side(bad_route(), &path).unwrap_err();
            assert!(!nack.contains(MARKER), "{nack}");
        }
    }

    /// B-806: 購読の開始などのログに出す制御プレーンの一覧は、利用者名を伏せて 1 行にして切る
    #[test]
    fn b806_server_list_in_logs_is_masked_and_one_line() {
        let servers = [
            "https://veil-b806-token@cp:1/a\nFAKE".to_string(),
            format!("http://cp2/{}", "y".repeat(500)),
        ];
        let text = server_list_text(&servers);
        assert!(
            !text.contains("veil-b806") && !text.contains('\n'),
            "{text:?}"
        );
        assert!(
            text.starts_with("https://***@cp:1/a\\nFAKE, http://cp2/yyy"),
            "{text}"
        );
        assert!(text.ends_with("...") && text.len() < 400, "{text}");
    }

    /// B-806: 管理 API の状態の `server` は URL の利用者名・パスワードを出さない。状態はプロセスで 1 つなので、子プロセスで
    /// 確かめる
    #[cfg(target_os = "linux")]
    #[test]
    fn b806_status_server_has_no_userinfo() {
        const CHILD_ENV: &str = "VEIL_B806_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let server = || {
                let json: Value = serde_json::from_str(&status_json()).unwrap();
                json["server"].as_str().unwrap().to_string()
            };
            start_status("https://veil-b806-token@cp:1");
            assert_eq!(server(), "https://***@cp:1");
            record_connection_to("https://veil-b806-u:p/w@cp2");
            assert_eq!(server(), "https://***@cp2");
            record_connection_to("http://cp3:2");
            assert_eq!(server(), "http://cp3:2");
            return;
        }
        crate::security::landlock_child::run(
            "vds::tests::b806_status_server_has_no_userinfo",
            (CHILD_ENV, std::path::Path::new("1")),
            Duration::from_secs(120),
        );
    }

    /// B-779: 資源の名前の制御文字は断る（名前は読み込みのログに出るので、偽の行を足せた）
    #[test]
    fn b779_resource_names_with_control_characters_are_rejected() {
        for ty in [TYPE_UPSTREAM, TYPE_ROUTE] {
            let e = resources_to_overlay(
                &[json!({"@type": ty, "name": "a\nFAKE LOG LINE", "servers": ["127.0.0.1:1"]})],
                10,
                &[],
            )
            .unwrap_err();
            assert_eq!(
                e,
                "resource[0]: the resource name contains control characters"
            );
        }
    }

    /// B-779: 制御プレーンの応答の本文に改行があっても、ログは 1 行
    #[test]
    fn b779_rest_response_body_is_one_log_line() {
        let text = response_body_text(b"a\r\nFAKE LOG LINE\n\x1b[31m");
        assert_eq!(text, "a\\r\\nFAKE LOG LINE\\n\\u{1b}[31m");
        assert!(response_body_text(&[b'x'; 1000]).len() <= 203);
    }
}

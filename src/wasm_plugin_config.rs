//! Proxy-Wasm プラグイン設定（F-148）。
//!
//! `[[wasm.modules]]` の `configuration` は TOML では「文字列」（従来互換、多くは
//! JSON をそのまま渡す）または「テーブル」（JSON オブジェクトへ変換してから渡す）
//! のいずれかで書ける。ここではその型 `PluginConfiguration` と、
//! ルート単位の上書きを合成する `merge_over`、TOML → JSON への変換
//! (`PluginConfiguration::to_bytes`) を提供する。
//!
//! `feature = "wasm"` に依存せず常にコンパイルされる（`src/config.rs` が
//! `wasm` 無効ビルドでも `Route::module_configuration` の型として使うため）。
//!
//! 合成・TOML→JSON 変換は設定ロード時（起動・ホットリロード）のみ実行される
//! コールドパス専用（AGENTS.md のホットパス絶対規則）。`serde_json` は依存に
//! 追加せず、TOML→JSON エンコーダは本ファイルに自前実装する。

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Proxy-Wasm プラグイン設定値。TOML では「文字列」または「テーブル」で書ける。
///
/// untagged の順序は `Raw` を先に置く。これにより既存の
/// `configuration = '{"k":"v"}'`（文字列）は必ず `Raw` として解釈され、後方互換性が
/// 保たれる（`Table` を先に置くと serde が先にテーブルとして解釈を試みてしまう
/// ことはないが、意図を明示するため順序を固定する）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum PluginConfiguration {
    /// 従来互換: 文字列（多くは JSON）をそのままバイト列としてモジュールへ渡す
    Raw(String),
    /// TOML テーブル: JSON オブジェクトへ変換してから渡す
    Table(toml::value::Table),
}

impl Default for PluginConfiguration {
    fn default() -> Self {
        PluginConfiguration::Raw(String::new())
    }
}

/// 共有される空バイト列。`configuration` 未設定のモジュール・ルートで使うことで
/// 毎回のアロケーションを避ける。
static EMPTY_CONFIGURATION: Lazy<Arc<[u8]>> = Lazy::new(|| Arc::from(Vec::<u8>::new()));

/// 空設定の共有インスタンスを返す（`clone()` は `Arc` の参照カウント増加のみ）。
pub fn empty_configuration() -> Arc<[u8]> {
    EMPTY_CONFIGURATION.clone()
}

impl PluginConfiguration {
    /// この設定値を Proxy-Wasm モジュールへ渡すバイト列へ変換する。
    ///
    /// `Raw` はそのままバイト列化、`Table` は TOML → JSON エンコーダで JSON
    /// オブジェクトへ変換する。設定ロード時（コールドパス）専用。
    pub fn to_bytes(&self) -> Arc<[u8]> {
        match self {
            PluginConfiguration::Raw(s) => {
                if s.is_empty() {
                    empty_configuration()
                } else {
                    Arc::from(s.as_bytes())
                }
            }
            PluginConfiguration::Table(table) => {
                let mut out = String::new();
                encode_table_as_json(table, &mut out);
                Arc::from(out.into_bytes())
            }
        }
    }

    /// モジュール定義の設定（`base`）にルート単位の上書き（`over`）を合成する。
    ///
    /// 合成規則（ルート優先）:
    /// - どちらも `None` → `None`（呼び出し側で空バイト列扱いにする）
    /// - 片方だけ `Some` → その値
    /// - 両方 `Table` → ディープマージ（同名キーはルート優先、ネストしたテーブルは
    ///   再帰マージ、配列は置換）
    /// - それ以外の組み合わせ（片方でも `Raw`）→ `over` で完全置換
    pub fn merge_over(
        base: Option<&PluginConfiguration>,
        over: Option<&PluginConfiguration>,
    ) -> Option<PluginConfiguration> {
        match (base, over) {
            (None, None) => None,
            (Some(b), None) => Some(b.clone()),
            (None, Some(o)) => Some(o.clone()),
            (Some(PluginConfiguration::Table(b)), Some(PluginConfiguration::Table(o))) => {
                Some(PluginConfiguration::Table(deep_merge_table(b, o)))
            }
            (Some(_), Some(o)) => Some(o.clone()),
        }
    }
}

/// テーブルのディープマージ。`over` の値が `base` を上書きする。
/// ネストしたテーブルは再帰的にマージし、配列（およびその他の値）は `over` で置換する。
fn deep_merge_table(base: &toml::value::Table, over: &toml::value::Table) -> toml::value::Table {
    let mut result = base.clone();
    for (key, over_value) in over {
        match (result.get(key), over_value) {
            (Some(toml::Value::Table(base_nested)), toml::Value::Table(over_nested)) => {
                result.insert(
                    key.clone(),
                    toml::Value::Table(deep_merge_table(base_nested, over_nested)),
                );
            }
            _ => {
                result.insert(key.clone(), over_value.clone());
            }
        }
    }
    result
}

/// TOML テーブルを JSON オブジェクトとして `out` へエンコードする。
fn encode_table_as_json(table: &toml::value::Table, out: &mut String) {
    out.push('{');
    let mut first = true;
    for (key, value) in table {
        if !first {
            out.push(',');
        }
        first = false;
        encode_json_string(key, out);
        out.push(':');
        encode_value_as_json(value, out);
    }
    out.push('}');
}

/// TOML 値を JSON 値として `out` へエンコードする。
///
/// 変換規則: String→string, Integer/Float→number（Float の NaN/Inf は null）,
/// Boolean→bool, Datetime→RFC3339 相当の string, Array→array, Table→object。
fn encode_value_as_json(value: &toml::Value, out: &mut String) {
    match value {
        toml::Value::String(s) => encode_json_string(s, out),
        toml::Value::Integer(i) => out.push_str(&i.to_string()),
        toml::Value::Float(f) => {
            if f.is_finite() {
                out.push_str(&f.to_string());
            } else {
                out.push_str("null");
            }
        }
        toml::Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        toml::Value::Datetime(dt) => encode_json_string(&dt.to_string(), out),
        toml::Value::Array(arr) => {
            out.push('[');
            for (i, v) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                encode_value_as_json(v, out);
            }
            out.push(']');
        }
        toml::Value::Table(t) => encode_table_as_json(t, out),
    }
}

/// 文字列を JSON 文字列リテラルとして `out` へエンコードする（クォート・エスケープ込み）。
fn encode_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// ルート（バックエンド）に並べた Proxy-Wasm のモジュールの参照と、そのどれかが読める属性の群（B-562・B-563・B-564）。
///
/// 群（[`crate::wasm::attr_group`]）は設定のロードでモジュールの `allowed_properties` から 1 回だけ求める
/// （`config::validate::resolve_route_modules`）。要求の経路は要求の並び（[`WasmModules::for_request`]）を作るときにこれを
/// 1 回読み、どのモジュールも読めない群の値を作らない。設定のリロードは新しい並び（と新しい群）を作るので、変えた
/// `allowed_properties` はリロードの後の要求から効く
#[derive(Debug, Clone, Default)]
pub struct ModuleList {
    refs: Vec<ModuleRef>,
    /// どれかのモジュールが読める属性の群（[`crate::wasm::attr_group`] のビット）
    #[cfg(feature = "wasm")]
    attrs: u8,
}

impl ModuleList {
    /// 属性の群を全部とする並び（設定のロードで群を求めない並び〈試験・メッシュ・L4〉。要求の属性をすべて作る）
    pub fn new(refs: Vec<ModuleRef>) -> Self {
        Self {
            refs,
            #[cfg(feature = "wasm")]
            attrs: crate::wasm::attr_group::ALL,
        }
    }

    /// 設定のロードで求めた属性の群を持つ並び
    #[cfg(feature = "wasm")]
    pub fn with_attrs(refs: Vec<ModuleRef>, attrs: u8) -> Self {
        Self { refs, attrs }
    }

    /// どれかのモジュールが読める属性の群（[`crate::wasm::attr_group`] のビット）
    #[cfg(feature = "wasm")]
    #[inline]
    pub fn attrs(&self) -> u8 {
        self.attrs
    }
}

impl From<Vec<ModuleRef>> for ModuleList {
    fn from(refs: Vec<ModuleRef>) -> Self {
        Self::new(refs)
    }
}

impl std::ops::Deref for ModuleList {
    type Target = Vec<ModuleRef>;

    fn deref(&self) -> &Vec<ModuleRef> {
        &self.refs
    }
}

/// 1 つの要求に適用する WASM モジュールの並びと、その要求の HTTP context（B-177）。
///
/// 要求の始めにルートのモジュールから [`WasmModules::for_request`] で作り、各フェーズ（要求ヘッダ・本文・
/// 応答ヘッダ・本文・`on_log`）に同じもの（の clone）を渡す。`instance_reuse` のモジュールはこれを手がかりに、
/// 要求の間ずっと同じインスタンスの同じ http context でコールバックを呼ぶ（Envoy と同じ寿命）。
/// モジュールの無いルートでは確保しない。
///
/// 要求の並びは、モジュールを走らせるエンジン（要求の入口で設定から取ったワーカーの写し）も持つ。各フェーズは
/// 設定を読み直さずに [`WasmModules::engine`] から借りる（設定の Guard を Wasm の呼び出しの `.await` をまたいで
/// 持つと、arc_swap のスレッドの速いスロットが埋まる。B-501）。
#[derive(Clone, Default)]
pub struct WasmModules {
    modules: Arc<ModuleList>,
    #[cfg(feature = "wasm")]
    sessions: Option<std::rc::Rc<crate::wasm::RequestSessions>>,
    #[cfg(feature = "wasm")]
    engine: Option<std::rc::Rc<crate::wasm::WorkerEngine>>,
}

impl WasmModules {
    /// 要求ごとの状態を持たない並び（フェーズごとに context を作る。テスト・要求に紐づかない呼び出し用）
    pub fn shared(modules: Arc<ModuleList>) -> Self {
        Self {
            modules,
            #[cfg(feature = "wasm")]
            sessions: None,
            #[cfg(feature = "wasm")]
            engine: None,
        }
    }

    /// 1 つの要求の並び（モジュールがあるときだけ要求ごとの状態を 1 つ確保する）。`engine` は要求の入口で
    /// 設定から取ったエンジン（[`crate::wasm::worker_engine`] のワーカーの写し）。要求ごとの状態にルートの属性の群を置く
    /// （B-562・B-563・B-564: 群の無い属性の値は要求の経路が作らない）
    #[cfg(feature = "wasm")]
    pub fn for_request(
        modules: Arc<ModuleList>,
        engine: std::rc::Rc<crate::wasm::WorkerEngine>,
    ) -> Self {
        let any = !modules.is_empty();
        Self {
            sessions: any.then(|| {
                let s = crate::wasm::RequestSessions::take();
                s.set_attrs(modules.attrs);
                s
            }),
            engine: any.then_some(engine),
            modules,
        }
    }

    /// 呼び出し元が持つ要求の状態を付けた並び（メッシュ。エンジンは呼び出し元が持つ。B-646）。最後の参照を手放すところで
    /// 要求の状態を使い回しに戻す（[`Drop`]）
    #[cfg(feature = "wasm")]
    pub fn with_sessions(
        modules: Arc<ModuleList>,
        sessions: std::rc::Rc<crate::wasm::RequestSessions>,
    ) -> Self {
        Self {
            modules,
            sessions: Some(sessions),
            engine: None,
        }
    }

    /// モジュールの並び
    pub fn modules(&self) -> &Arc<ModuleList> {
        &self.modules
    }

    /// ルートのモジュールのどれかが読める属性の群（[`crate::wasm::attr_group`]。要求ごとの状態の無い並びは 0）
    #[cfg(feature = "wasm")]
    #[inline]
    pub fn attrs(&self) -> u8 {
        self.sessions
            .as_deref()
            .map_or(0, crate::wasm::RequestSessions::attrs)
    }

    /// 要求のモジュールを走らせるエンジン（[`Self::for_request`] で置いたもの。要求に紐づかない並びは `None`）
    #[cfg(feature = "wasm")]
    pub fn engine(&self) -> Option<&Arc<crate::wasm::FilterEngine>> {
        self.engine
            .as_deref()
            .map(crate::wasm::WorkerEngine::engine)
    }

    /// 応答ヘッダの段のフィルタが `connection: close` を書いて、応答の後に接続を閉じるよう求めたか（B-746）
    #[cfg(feature = "wasm")]
    pub fn close_requested(&self) -> bool {
        self.sessions
            .as_deref()
            .is_some_and(crate::wasm::RequestSessions::close_requested)
    }

    /// 要求ごとの状態
    #[cfg(feature = "wasm")]
    pub fn sessions(&self) -> Option<&crate::wasm::RequestSessions> {
        self.sessions.as_deref()
    }

    /// クライアントの要求が HEAD か（要求ヘッダの段が置いた元のメソッド。大文字小文字は区別する〈B-417〉）
    #[cfg(all(feature = "wasm", feature = "http2"))]
    pub(crate) fn request_is_head(&self) -> bool {
        self.sessions
            .as_deref()
            .and_then(crate::wasm::RequestSessions::request_line)
            .is_some_and(|(method, _)| &**method == "HEAD")
    }

    /// ゲストに見せる要求の属性（`:authority`・`:scheme`・プロトコル。B-408）を置く。要求ごとの状態が無い並び
    /// （モジュールが無い・[`Self::shared`]）では何もしない
    ///
    /// インライン化する: 呼び出し元が組み立てた値をそのまま要求の並びへ置く（呼び出しにすると値をスタックに組み立ててから
    /// 写し直す。base はインライン化されていて、属性の群の分岐が足されて外に出たときに要求あたり約 30 命令増えた。B-562）
    #[cfg(feature = "wasm")]
    #[inline]
    pub fn set_request_info(&self, info: crate::wasm::RequestInfo) {
        if let Some(s) = &self.sessions {
            s.set_request_info(info);
        }
    }

    /// 要求の属性と大きさ（B-563。`request.size`・`request.total_size`）を置く。ルートのモジュールのどれかが大きさを
    /// 読めるとき（[`crate::wasm::attr_group::SIZES`]）だけ呼ぶ（読めないルートは [`Self::set_request_info`]）
    #[cfg(feature = "wasm")]
    pub fn set_request_info_and_sizes(
        &self,
        info: crate::wasm::RequestInfo,
        sizes: crate::wasm::RequestSizes,
    ) {
        if let Some(s) = &self.sessions {
            s.set_request_info_and_sizes(info, sizes);
        }
    }

    /// 応答ヘッダの段に入る応答の出どころを置く（B-564。`response.code_details`。`upstream` は上流の応答で `via_upstream`、
    /// そうでなければ veil 自身の応答〈ファイル・静的な応答〉で `direct_response`）。ほかの値（ローカル応答）が先に
    /// 置かれていれば変えない。Wasm のルートの応答ヘッダの段からだけ呼ぶ
    /// どのモジュールも `response.code_details` を読めないルートでは何もしない（印を置かない）
    #[cfg(feature = "wasm")]
    #[inline]
    pub(crate) fn set_response_origin(&self, upstream: bool) {
        use crate::wasm::code_details::{DIRECT_RESPONSE, VIA_UPSTREAM};
        if let Some(s) = &self.sessions {
            if s.attrs() & crate::wasm::attr_group::DETAILS != 0 {
                s.set_code_details_if_unset(if upstream {
                    VIA_UPSTREAM
                } else {
                    DIRECT_RESPONSE
                });
            }
        }
    }
}

/// 要求の終わりに要求ごとの状態を次の要求に使い回す（最後の参照のとき。F-331）
#[cfg(feature = "wasm")]
impl Drop for WasmModules {
    fn drop(&mut self) {
        if let Some(s) = self.sessions.take() {
            crate::wasm::RequestSessions::give_back(s);
        }
    }
}

impl std::ops::Deref for WasmModules {
    type Target = Vec<ModuleRef>;

    fn deref(&self) -> &Vec<ModuleRef> {
        &self.modules.refs
    }
}

impl std::fmt::Debug for WasmModules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.modules.refs.fmt(f)
    }
}

/// ルート / L4 リスナーに適用する WASM モジュールの参照。
#[derive(Debug, Clone)]
pub struct ModuleRef {
    pub name: String,
    /// ルート単位で解決済みの実効 plugin configuration。
    /// `None` の場合はモジュール定義側の設定をそのまま使う。
    pub configuration: Option<Arc<[u8]>>,
}

impl ModuleRef {
    /// モジュール名のみを持つ参照を作る（設定上書きなし）。
    pub fn from_name(name: &str) -> Self {
        Self {
            name: name.to_string(),
            configuration: None,
        }
    }

    /// 名前と解決済み設定から参照を作る。
    pub fn new(name: String, configuration: Option<Arc<[u8]>>) -> Self {
        Self {
            name,
            configuration,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_from_toml(s: &str) -> toml::value::Table {
        let value: toml::Value = toml::from_str(s).unwrap();
        match value {
            toml::Value::Table(t) => t,
            _ => panic!("not a table"),
        }
    }

    #[derive(Deserialize)]
    struct Wrapper {
        configuration: PluginConfiguration,
    }

    #[test]
    fn raw_is_used_for_plain_string() {
        // 既存の `configuration = '{"k":"v"}'` は Raw として解釈され続ける
        let wrapper: Wrapper = toml::from_str(r#"configuration = '{"k":"v"}'"#).unwrap();
        let cfg = wrapper.configuration;
        assert!(matches!(cfg, PluginConfiguration::Raw(_)));
        if let PluginConfiguration::Raw(s) = &cfg {
            assert_eq!(s, r#"{"k":"v"}"#);
        }
        assert_eq!(&*cfg.to_bytes(), br#"{"k":"v"}"#);
    }

    #[test]
    fn table_configuration_parses_from_toml_wrapper() {
        // `[wasm.modules.configuration]` 相当のテーブル記法が Table として解釈される
        let doc = r#"
[configuration]
mode = "block"
max_body_size = 65536
patterns = ["union select", "<script"]
"#;
        let wrapper: Wrapper = toml::from_str(doc).unwrap();
        assert!(matches!(
            wrapper.configuration,
            PluginConfiguration::Table(_)
        ));
    }

    #[test]
    fn table_is_parsed_as_table_variant() {
        let doc = r#"
mode = "block"
max_body_size = 65536
"#;
        let table = table_from_toml(doc);
        let cfg = PluginConfiguration::Table(table);
        assert!(matches!(cfg, PluginConfiguration::Table(_)));
    }

    #[test]
    fn to_bytes_encodes_string() {
        let table = table_from_toml(r#"name = "hello \"world\"\n""#);
        let cfg = PluginConfiguration::Table(table);
        let bytes = cfg.to_bytes();
        let json = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(json, r#"{"name":"hello \"world\"\n"}"#);
    }

    #[test]
    fn to_bytes_encodes_integer_float_bool() {
        let table = table_from_toml(
            r#"
count = 42
ratio = 1.5
enabled = true
disabled = false
"#,
        );
        let cfg = PluginConfiguration::Table(table);
        let bytes = cfg.to_bytes();
        let json = std::str::from_utf8(&bytes).unwrap();
        assert!(json.contains(r#""count":42"#));
        assert!(json.contains(r#""ratio":1.5"#));
        assert!(json.contains(r#""enabled":true"#));
        assert!(json.contains(r#""disabled":false"#));
    }

    #[test]
    fn to_bytes_encodes_array_and_nested_table() {
        let table = table_from_toml(
            r#"
patterns = ["union select", "<script"]
[nested]
inner = "value"
"#,
        );
        let cfg = PluginConfiguration::Table(table);
        let bytes = cfg.to_bytes();
        let json = std::str::from_utf8(&bytes).unwrap();
        assert!(json.contains(r#""patterns":["union select","<script"]"#));
        assert!(json.contains(r#""nested":{"inner":"value"}"#));
    }

    #[test]
    fn to_bytes_encodes_datetime_as_string() {
        let table = table_from_toml(r#"ts = 2024-01-01T00:00:00Z"#);
        let cfg = PluginConfiguration::Table(table);
        let bytes = cfg.to_bytes();
        let json = std::str::from_utf8(&bytes).unwrap();
        assert!(json.starts_with(r#"{"ts":""#));
        assert!(json.ends_with("\"}"));
    }

    #[test]
    fn escapes_control_characters_as_unicode_escape() {
        let mut out = String::new();
        encode_json_string("a\u{0001}b", &mut out);
        assert_eq!(out, "\"a\\u0001b\"");
    }

    #[test]
    fn deep_merge_merges_nested_tables_route_priority() {
        let base = table_from_toml(
            r#"
mode = "block"
max_body_size = 65536
[nested]
a = 1
b = 2
"#,
        );
        let over = table_from_toml(
            r#"
mode = "log_only"
[nested]
b = 20
c = 30
"#,
        );
        let merged = deep_merge_table(&base, &over);
        assert_eq!(
            merged.get("mode").unwrap().as_str(),
            Some("log_only"),
            "route value should win"
        );
        assert_eq!(
            merged.get("max_body_size").unwrap().as_integer(),
            Some(65536)
        );
        let nested = merged.get("nested").unwrap().as_table().unwrap();
        assert_eq!(nested.get("a").unwrap().as_integer(), Some(1));
        assert_eq!(nested.get("b").unwrap().as_integer(), Some(20));
        assert_eq!(nested.get("c").unwrap().as_integer(), Some(30));
    }

    #[test]
    fn deep_merge_replaces_arrays_instead_of_concatenating() {
        let base = table_from_toml(r#"patterns = ["a", "b"]"#);
        let over = table_from_toml(r#"patterns = ["c"]"#);
        let merged = deep_merge_table(&base, &over);
        let arr = merged.get("patterns").unwrap().as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].as_str(), Some("c"));
    }

    #[test]
    fn merge_over_both_none_is_none() {
        assert!(PluginConfiguration::merge_over(None, None).is_none());
    }

    #[test]
    fn merge_over_only_base_returns_base() {
        let base = PluginConfiguration::Raw("base".to_string());
        let merged = PluginConfiguration::merge_over(Some(&base), None).unwrap();
        assert!(matches!(merged, PluginConfiguration::Raw(s) if s == "base"));
    }

    #[test]
    fn merge_over_only_route_returns_route() {
        let over = PluginConfiguration::Raw("over".to_string());
        let merged = PluginConfiguration::merge_over(None, Some(&over)).unwrap();
        assert!(matches!(merged, PluginConfiguration::Raw(s) if s == "over"));
    }

    #[test]
    fn merge_over_table_table_deep_merges() {
        let base = PluginConfiguration::Table(table_from_toml(r#"mode = "block""#));
        let over = PluginConfiguration::Table(table_from_toml(r#"mode = "log_only""#));
        let merged = PluginConfiguration::merge_over(Some(&base), Some(&over)).unwrap();
        match merged {
            PluginConfiguration::Table(t) => {
                assert_eq!(t.get("mode").unwrap().as_str(), Some("log_only"));
            }
            _ => panic!("expected table"),
        }
    }

    #[test]
    fn merge_over_raw_and_table_mix_replaces_completely() {
        let base = PluginConfiguration::Raw("raw-base".to_string());
        let over = PluginConfiguration::Table(table_from_toml(r#"mode = "log_only""#));
        let merged = PluginConfiguration::merge_over(Some(&base), Some(&over)).unwrap();
        assert!(matches!(merged, PluginConfiguration::Table(_)));

        let base2 = PluginConfiguration::Table(table_from_toml(r#"mode = "block""#));
        let over2 = PluginConfiguration::Raw("raw-over".to_string());
        let merged2 = PluginConfiguration::merge_over(Some(&base2), Some(&over2)).unwrap();
        assert!(matches!(merged2, PluginConfiguration::Raw(s) if s == "raw-over"));
    }

    #[test]
    fn empty_configuration_is_shared_and_empty() {
        let a = empty_configuration();
        let b = empty_configuration();
        assert_eq!(a.len(), 0);
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn default_is_raw_empty_string() {
        let cfg = PluginConfiguration::default();
        assert!(matches!(cfg, PluginConfiguration::Raw(ref s) if s.is_empty()));
    }

    #[test]
    fn module_ref_from_name_has_no_configuration() {
        let r = ModuleRef::from_name("mymod");
        assert_eq!(r.name, "mymod");
        assert!(r.configuration.is_none());
    }
}

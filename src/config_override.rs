//! コマンドライン引数（`-o`/`--override`）による config.toml 値の上書き（F-143）。
//!
//! `veil -o "server.threads = 1" -o 'tls.cert_path = /etc/veil/cert.pem'` のように、
//! config.toml をロードする直前に任意のキーを上書きする。起動時のみならず
//! ホットリロード（SIGHUP）・`-t` 検証にも同じオーバーライドが適用される
//! （後述の [`apply_to_toml_str`] を通じて設定ロード経路が一本化されているため）。
//!
//! ## 構文
//!
//! 1 個の `--override` 引数は `<path> = <toml-value>` の形（`=` 前後の空白は任意）。
//!
//! - `<path>` はドット区切りのキーパス（例: `server.threads`、`tls.cert_path`、
//!   `http3.mmsg_batch_size`）。各セグメントは次のいずれか:
//!   - 裸のキー: `[A-Za-z0-9_-]+`
//!   - クオート文字列（`"..."` または `'...'`）: キーにドットを含む場合に使う
//!   - 10 進数の配列インデックス（親が配列である場合のみ有効。例: `l4.0.listen`）
//!   - 利便性のため、セグメントを TOML のセクション記法風に `[ ]` で囲んでよい
//!     （例: `[server].threads = 1` は `server.threads = 1` と等価）。解釈前に
//!     セグメント先頭の `[` と末尾の `]` を 1 個だけ取り除く。
//! - `<toml-value>` は `toml` クレートで TOML 値としてパースする（`1`、`"str"`、
//!   `true`、`1.5`、`[1, 2]`、`{ a = 1 }` などがそのまま使える）。裸のトークンが
//!   TOML 値としてパースできない場合は原則エラーだが、利便性のため **クオート・
//!   角括弧・波括弧のいずれも含まない場合に限り** 1 回だけ文字列リテラルとして
//!   再解釈する（`--override 'tls.cert_path = /etc/veil/cert.pem'` のようなパスを
//!   クオート無しで書けるようにするため）。これらの文字を含みながら TOML として
//!   不正な値は曖昧さを避けるためハードエラーにする。
//!
//! ## 適用規則
//!
//! パスを辿りながら存在しない中間テーブルは自動生成する。中間ノードが既に存在し
//! テーブル/配列以外の種類だった場合はパスを含む明確なエラーにする。配列インデックス
//! は親が配列であることと、インデックスが範囲内であることを要求する（範囲外は
//! エラー。配列の自動拡張はしない）。

use crate::config::{single_line, without_values, ConfigTextError, MAX_ERROR_DETAIL_BYTES};
use std::path::Path;
use std::sync::OnceLock;

/// パスの 1 セグメント。
#[derive(Debug, Clone, PartialEq)]
enum Segment {
    /// テーブルのキー（裸のキーまたはクオート文字列由来）。
    Key(String),
    /// 配列のインデックス（10 進数の裸セグメント由来）。
    Index(usize),
}

/// 1 個の `--override` 引数をパースした結果。
#[derive(Debug, Clone)]
pub struct ConfigOverride {
    path: Vec<Segment>,
    value: toml::Value,
    /// エラーメッセージ用に元の引数文字列を保持する。
    raw: String,
}

/// 起動時に一度だけ確定するオーバーライド集合。
///
/// `--override` は CLI 引数解析直後、設定ファイルを読む前に確定するため
/// `OnceLock` で十分（実行中に再設定する必要はない）。
static GLOBAL_OVERRIDES: OnceLock<Vec<ConfigOverride>> = OnceLock::new();

/// グローバルなオーバーライド集合を確定させる。
///
/// `src/entry.rs::run()` の冒頭、`CliArgs::parse()` の直後・最初の設定ファイル読み込み
/// より前に一度だけ呼ぶ。2 回目以降の呼び出しは無視される（起動時に一度だけ呼ばれる
/// 想定のため、テスト以外では通常発生しない）。
pub fn set_global_overrides(overrides: Vec<ConfigOverride>) {
    let _ = GLOBAL_OVERRIDES.set(overrides);
}

/// 現在有効なオーバーライド集合を返す（未設定なら空スライス）。
pub fn global_overrides() -> &'static [ConfigOverride] {
    GLOBAL_OVERRIDES.get().map(|v| v.as_slice()).unwrap_or(&[])
}

/// VDS（F-04、`vds` feature）で配信されたスナップショット（`route` 配列・`upstreams` 表・実行時の値〈F-391〉）。
/// 設定ファイルの上、環境変数・CLI の上書きの下に当てる。
#[cfg(feature = "vds")]
static VDS_OVERLAY: once_cell::sync::Lazy<arc_swap::ArcSwapOption<toml::Value>> =
    once_cell::sync::Lazy::new(|| arc_swap::ArcSwapOption::from(None));

/// VDS オーバーレイを差し替え、前の値を返す（失敗時に戻すため）。
///
/// 本番で呼ぶのは VDS の手伝いのスレッドの適用（`vds::apply_overlay_file_side`）だけで、設定の入れ替えの錠
/// （`config::lock_config_install`。B-622）を握って差し替え、読み直し、断ったら戻す。錠を握らない呼び出しは試験だけ
/// （差し替えから戻すまでの窓を作って、ほかのスレッドの読み込みを確かめる）。
#[cfg(feature = "vds")]
pub fn swap_vds_overlay(
    overlay: Option<std::sync::Arc<toml::Value>>,
) -> Option<std::sync::Arc<toml::Value>> {
    VDS_OVERLAY.swap(overlay)
}

/// API ライブラリ（`handler` feature）の設定フック。`--override`・環境変数を当てた後の TOML 値木に
/// ライブラリ既定設定のマージ・ビルダの上書き・ハンドラルートの注入を行う（`api::config` が設定する）。
#[cfg(feature = "handler")]
pub type LibraryHook = Box<dyn Fn(&mut toml::Value) -> Result<(), String> + Send + Sync>;

#[cfg(feature = "handler")]
static LIBRARY_HOOK: OnceLock<LibraryHook> = OnceLock::new();

/// ライブラリモードのフックを設定する（プロセスで 1 回だけ。2 回目は `Err`）。
#[cfg(feature = "handler")]
pub fn set_library_hook(hook: LibraryHook) -> Result<(), String> {
    LIBRARY_HOOK.set(hook).map_err(|_| {
        "veil library hook is already installed (serve can run once per process)".to_string()
    })
}

/// ライブラリモード（フック設定済み）か。設定ファイルが無くても既定設定で起動できる。
#[cfg(feature = "handler")]
pub fn library_mode() -> bool {
    LIBRARY_HOOK.get().is_some()
}

#[cfg(feature = "handler")]
impl ConfigOverride {
    /// パス文字列（`--override` と同じ構文）と値から作る（ビルダの型付き上書き用）。
    pub fn from_parts(path: &str, value: toml::Value) -> Result<ConfigOverride, String> {
        let raw_segments = tokenize_path(path.trim())?;
        let mut segs = Vec::with_capacity(raw_segments.len());
        for (text, was_quoted) in &raw_segments {
            segs.push(to_segment(text, *was_quoted)?);
        }
        Ok(ConfigOverride {
            path: segs,
            value,
            raw: path.to_string(),
        })
    }

    /// 上書きするキーのパスが `keys`（添字を含まないキーの列）と同じか（ライブラリの既定の扱いの判定。F-260）。
    pub fn targets(&self, keys: &[&str]) -> bool {
        self.path.len() == keys.len()
            && self
                .path
                .iter()
                .zip(keys)
                .all(|(seg, k)| matches!(seg, Segment::Key(s) if s == k))
    }

    /// TOML 値木へ適用する（ライブラリのビルダが使う）。
    pub fn apply(&self, root: &mut toml::Value) -> Result<(), String> {
        apply_override(root, self).map_err(|e| override_error(&e, self))
    }
}

/// `__veil_override = <value>` という 1 行ドキュメントとしてパースするための
/// 中間ラッパー。トップレベルの値としてでなくフィールド値として TOML 値パーサを
/// 呼び出すことで、整数・文字列・配列・インラインテーブルなど任意の値表現を
/// 単一の経路で受け付けられる。
#[derive(serde::Deserialize)]
struct ValueWrapper {
    __veil_override: toml::Value,
}

/// `<toml-value>` 側の文字列を `toml::Value` にパースする。
///
/// 通常は TOML 値としてパースする。失敗し、かつ入力にクオート・角括弧・波括弧の
/// いずれも含まれない場合に限り、文字列リテラルとして再解釈する（利便性のための
/// フォールバック。曖昧さを避けるため対象を「記号を含まない裸のトークン」に限定する）。
fn parse_value(raw: &str) -> Result<toml::Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("value is empty".to_string());
    }
    let doc = format!("__veil_override = {}", trimmed);
    match toml::from_str::<ValueWrapper>(&doc) {
        Ok(w) => Ok(w.__veil_override),
        Err(e) => {
            let has_symbol = trimmed
                .chars()
                .any(|c| matches!(c, '"' | '\'' | '[' | ']' | '{' | '}'));
            if has_symbol {
                // B-779: 値（秘密を含み得る）と、値の行を含む toml の `Display` は出さない
                Err(format!(
                    "invalid TOML value: {}",
                    single_line(&without_values(e.message()), MAX_ERROR_DETAIL_BYTES)
                ))
            } else {
                // クオート無しの裸トークン（記号を含まない）は文字列リテラルとして扱う。
                Ok(toml::Value::String(trimmed.to_string()))
            }
        }
    }
}

/// `s` の中で最初に現れる「クオートの外にある」`=` の位置で `(path, value)` に分割する。
///
/// パス側のクオートされたセグメント内に `=` が含まれていても split 対象にしない
/// ようにするため、クオート状態を追跡しながら走査する。
fn split_top_level_eq(s: &str) -> Result<(&str, &str), String> {
    let mut in_quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match in_quote {
            Some(q) => {
                if c == q {
                    in_quote = None;
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    in_quote = Some(c);
                } else if c == '=' {
                    return Ok((&s[..i], &s[i + 1..]));
                }
            }
        }
    }
    // B-779: 指定の全体は値（秘密を含み得る）を持つので出さない
    Err("missing '=' in override: expected '<path> = <value>'".to_string())
}

/// パス文字列をドット区切りの生セグメント（テキスト、クオート由来かどうか）に分解する。
fn tokenize_path(path: &str) -> Result<Vec<(String, bool)>, String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut in_quote: Option<char> = None;

    for c in path.chars() {
        match in_quote {
            Some(q) => {
                if c == q {
                    in_quote = None;
                } else {
                    current.push(c);
                }
            }
            None => match c {
                '"' | '\'' => {
                    in_quote = Some(c);
                    quoted = true;
                }
                '.' => {
                    segments.push((current.clone(), quoted));
                    current.clear();
                    quoted = false;
                }
                _ => current.push(c),
            },
        }
    }

    if in_quote.is_some() {
        return Err(format!("unterminated quote in path '{}'", path));
    }
    segments.push((current, quoted));
    Ok(segments)
}

/// セグメント先頭の `[` と末尾の `]` を 1 個だけ取り除く（TOML セクション記法風の
/// 利便性シンタックス）。
fn strip_brackets(s: &str) -> &str {
    let s = s.strip_prefix('[').unwrap_or(s);
    s.strip_suffix(']').unwrap_or(s)
}

/// 生セグメント（テキスト・クオート由来かどうか）を [`Segment`] に変換する。
fn to_segment(text: &str, was_quoted: bool) -> Result<Segment, String> {
    if was_quoted {
        if text.is_empty() {
            return Err("empty quoted path segment".to_string());
        }
        return Ok(Segment::Key(text.to_string()));
    }

    let stripped = strip_brackets(text);
    if stripped.is_empty() {
        return Err("empty path segment".to_string());
    }
    if stripped.chars().all(|c| c.is_ascii_digit()) {
        let idx: usize = stripped
            .parse()
            .map_err(|_| format!("invalid array index '{}'", stripped))?;
        return Ok(Segment::Index(idx));
    }
    if stripped
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Ok(Segment::Key(stripped.to_string()));
    }
    Err(format!(
        "invalid path segment '{}': must be [A-Za-z0-9_-]+, a quoted string, or a decimal index",
        text
    ))
}

impl ConfigOverride {
    /// 1 個の `--override` 引数文字列をパースする。
    pub fn parse(s: &str) -> Result<ConfigOverride, String> {
        let (path_str, value_str) = split_top_level_eq(s)?;
        let path_str = path_str.trim();
        if path_str.is_empty() {
            return Err("empty path in override: expected '<path> = <value>'".to_string());
        }

        // B-779: `=` の前は値を含み得る（`admin.secret: c2VjcmV0=` の形）ので、誤りの文にキーの部分を写さない
        let bad_path = |_: String| {
            "invalid path in override: each segment must be [A-Za-z0-9_-]+, a quoted string or a decimal \
             index"
                .to_string()
        };
        let raw_segments = tokenize_path(path_str).map_err(bad_path)?;
        let mut path = Vec::with_capacity(raw_segments.len());
        for (text, was_quoted) in &raw_segments {
            path.push(to_segment(text, *was_quoted).map_err(bad_path)?);
        }

        let value = parse_value(value_str).map_err(|e| format!("{}: {}", path_str, e))?;

        Ok(ConfigOverride {
            path,
            value,
            raw: s.to_string(),
        })
    }
}

/// 環境変数による上書きの名前の接頭辞（F-179）。`VEIL_OVERRIDE_<n>` の `<n>` は 10 進の正整数。
pub const ENV_OVERRIDE_PREFIX: &str = "VEIL_OVERRIDE_";

/// 環境変数の一覧から `VEIL_OVERRIDE_<n>` を集め、`<n>` の数値の昇順に並べてパースする（F-179）。
///
/// 値の書式は `--override` と同じ（`<path> = <toml-value>`）。名前が規則に合わない
/// （`<n>` が空・10 進数でない・0）・値が不正な場合はエラー（起動を止める）。
/// 優先順位は TOML < 環境変数 < CLI の `--override` なので、呼び出し側は戻り値の後ろに
/// CLI の上書きを連結して [`set_global_overrides`] に渡す（後勝ち）。
pub fn env_overrides_from<I, K, V>(vars: I) -> Result<Vec<ConfigOverride>, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<std::ffi::OsStr>,
    V: AsRef<std::ffi::OsStr>,
{
    let mut found: Vec<(u64, ConfigOverride)> = Vec::new();
    for (k, v) in vars {
        let Some(name) = k.as_ref().to_str() else {
            continue;
        };
        let Some(suffix) = name.strip_prefix(ENV_OVERRIDE_PREFIX) else {
            continue;
        };
        let n: u64 = if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            suffix
                .parse()
                .map_err(|_| format!("invalid environment variable name '{}'", name))?
        } else {
            return Err(format!(
                "invalid environment variable name '{}': expected {}<n> with a positive decimal <n>",
                name, ENV_OVERRIDE_PREFIX
            ));
        };
        if n == 0 {
            return Err(format!(
                "invalid environment variable name '{}': <n> must be a positive integer",
                name
            ));
        }
        let value = v
            .as_ref()
            .to_str()
            .ok_or_else(|| format!("environment variable '{}' is not valid UTF-8", name))?;
        let ov = ConfigOverride::parse(value).map_err(|e| format!("{}: {}", name, e))?;
        found.push((n, ov));
    }
    found.sort_by_key(|(n, _)| *n);
    Ok(found.into_iter().map(|(_, ov)| ov).collect())
}

/// パスを 1 段階たどり、次のノードへの可変参照を返す（最終セグメントより前段用）。
/// 存在しない中間テーブルはここで生成する。
fn navigate<'a>(
    node: &'a mut toml::Value,
    segment: &Segment,
    path_so_far: &str,
) -> Result<&'a mut toml::Value, String> {
    match segment {
        Segment::Key(key) => match node {
            toml::Value::Table(table) => Ok(table
                .entry(key.clone())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))),
            other => Err(format!(
                "'{}' is not a table (found {}), cannot descend into key '{}'",
                path_so_far,
                other.type_str(),
                key
            )),
        },
        Segment::Index(idx) => match node {
            toml::Value::Array(arr) => {
                let len = arr.len();
                arr.get_mut(*idx).ok_or_else(|| {
                    format!(
                        "index {} out of bounds for array '{}' (len {})",
                        idx, path_so_far, len
                    )
                })
            }
            other => Err(format!(
                "'{}' is not an array (found {}), cannot index with {}",
                path_so_far,
                other.type_str(),
                idx
            )),
        },
    }
}

/// 1 個のオーバーライドを TOML 値木へ適用する。
fn apply_override(root: &mut toml::Value, ov: &ConfigOverride) -> Result<(), String> {
    let mut node = root;
    let mut path_so_far = String::new();

    for (i, seg) in ov.path.iter().enumerate() {
        if i > 0 {
            path_so_far.push('.');
        }
        match seg {
            Segment::Key(k) => path_so_far.push_str(k),
            Segment::Index(n) => path_so_far.push_str(&n.to_string()),
        }

        let is_last = i == ov.path.len() - 1;
        if !is_last {
            node = navigate(node, seg, &path_so_far)?;
            continue;
        }

        // 最終セグメント: 既存の値を上書き（テーブルなら insert、配列なら要素置換）。
        match seg {
            Segment::Key(key) => match node {
                toml::Value::Table(table) => {
                    table.insert(key.clone(), ov.value.clone());
                }
                other => {
                    return Err(format!(
                        "'{}' is not a table (found {}), cannot set key '{}'",
                        path_so_far,
                        other.type_str(),
                        key
                    ));
                }
            },
            Segment::Index(idx) => match node {
                toml::Value::Array(arr) => {
                    let len = arr.len();
                    if *idx >= len {
                        return Err(format!(
                            "index {} out of bounds for array '{}' (len {})",
                            idx, path_so_far, len
                        ));
                    }
                    arr[*idx] = ov.value.clone();
                }
                other => {
                    return Err(format!(
                        "'{}' is not an array (found {}), cannot set index {}",
                        path_so_far,
                        other.type_str(),
                        idx
                    ));
                }
            },
        }
    }

    Ok(())
}

/// 上書きを当てられなかった誤りの文。添えるのはキーの道筋だけ（B-779。値は秘密を含み得て、この文は VDS の NACK にも
/// 出る）
fn override_error(e: &str, ov: &ConfigOverride) -> String {
    let key = split_top_level_eq(&ov.raw).map_or(ov.raw.as_str(), |(k, _)| k.trim());
    format!("config override error: {} (from '{}')", e, key)
}

/// [`load_toml`] の誤り
enum LoadError {
    /// 設定の文字列の toml の誤り（位置つき。原文は持たない。B-779）
    Text(Box<ConfigTextError>),
    /// 上書き・ライブラリのフックの誤り
    Other(String),
}

/// TOML 文字列を [`global_overrides`] を適用した上で `T` にデシリアライズする。
///
/// 誤りの文は位置と toml の `message()` で作り、原文の行を含まない（B-779）。ファイルから読んだ設定には
/// `apply_to_toml_str_at` を使う（パスが付き、VDS が外へ返す形を取り出せる）。
pub fn apply_to_toml_str<T>(s: &str) -> Result<T, String>
where
    T: serde::de::DeserializeOwned,
{
    load_toml(s).map_err(|e| match e {
        LoadError::Text(e) => e.to_string(),
        LoadError::Other(e) => e,
    })
}

/// [`apply_to_toml_str`] の、ファイル `path` から読んだ設定の版。誤りは `InvalidData` で、toml の誤りなら中身が
/// [`ConfigTextError`]（`<パス>:<行>:<列>: <message>`）。
pub(crate) fn apply_to_toml_str_at<T>(path: &Path, s: &str) -> std::io::Result<T>
where
    T: serde::de::DeserializeOwned,
{
    use std::io::{Error, ErrorKind};
    load_toml(s).map_err(|e| match e {
        LoadError::Text(e) => Error::new(ErrorKind::InvalidData, (*e).in_file(path)),
        LoadError::Other(e) => Error::new(ErrorKind::InvalidData, e),
    })
}

/// 設定の読み込みの **単一チョークポイント**（起動時・ホットリロード・`-t` 検証すべて）。オーバーライドが 0 件の
/// ときは `toml::Value` への中間変換を経ない高速経路（従来どおり `toml::from_str` 直呼び）を通る。
fn load_toml<T>(s: &str) -> Result<T, LoadError>
where
    T: serde::de::DeserializeOwned,
{
    let overrides = global_overrides();
    #[cfg(feature = "handler")]
    let hook = LIBRARY_HOOK.get();
    #[cfg(not(feature = "handler"))]
    let hook: Option<&()> = None;
    #[cfg(feature = "vds")]
    let vds = VDS_OVERLAY.load_full();
    #[cfg(not(feature = "vds"))]
    let vds: Option<()> = None;
    if overrides.is_empty() && hook.is_none() && vds.is_none() {
        return toml::from_str::<T>(s)
            .map_err(|e| LoadError::Text(Box::new(ConfigTextError::parse(s, &e))));
    }

    let mut root: toml::Value =
        toml::from_str(s).map_err(|e| LoadError::Text(Box::new(ConfigTextError::parse(s, &e))))?;

    // 優先順位: ファイル < VDS < 環境変数 < CLI（< ライブラリのビルダ上書き）
    #[cfg(feature = "vds")]
    if let Some(ov) = vds.as_deref() {
        let supplies_routes = crate::vds::apply_overlay(&mut root, ov);
        // B-657: ルートがスナップショットから来る読み込みは、読み込むスレッドがどれでも（適用・その間の SIGHUP や
        // 管理 API のリロード・受け入れた後のローカルのリロード）、この読み込みの残りでクライアントへ返すファイルを
        // Landlock の許可の下に限る。決めるのは、この読み込みが当てたオーバーレイ（上で 1 回だけ読んだもの）。外すのは
        // 読み込みを始めた関数の守り（`config::ServedFileLoad`）
        #[cfg(target_os = "linux")]
        if supplies_routes {
            crate::config::limit_served_files_in_this_load();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = supplies_routes;
    }

    for ov in overrides {
        apply_override(&mut root, ov).map_err(|e| LoadError::Other(override_error(&e, ov)))?;
    }

    #[cfg(feature = "handler")]
    if let Some(hook) = hook {
        hook(&mut root).map_err(LoadError::Other)?;
    }

    // F-391: 配られた実行時の値が、上の層に隠れずに効いているか（管理 API の表示）
    #[cfg(feature = "vds")]
    if let Some(ov) = vds.as_deref() {
        crate::vds::note_runtime_effect(&root, ov);
    }

    root.try_into::<T>().map_err(|e| {
        let error = ConfigTextError::merged::<T>(s, &e);
        #[cfg(feature = "vds")]
        let error = match vds.as_deref() {
            Some(overlay) => error.check_snapshot::<T>(overlay, &e),
            None => error,
        };
        LoadError::Text(Box::new(error))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[test]
    fn parse_bare_path_and_integer_value() {
        let ov = ConfigOverride::parse("server.threads = 1").unwrap();
        assert_eq!(
            ov.path,
            vec![
                Segment::Key("server".into()),
                Segment::Key("threads".into())
            ]
        );
        assert_eq!(ov.value, toml::Value::Integer(1));
    }

    #[test]
    fn parse_no_surrounding_spaces() {
        let ov = ConfigOverride::parse("server.threads=1").unwrap();
        assert_eq!(ov.value, toml::Value::Integer(1));
    }

    #[test]
    fn parse_bracket_form_first_segment() {
        let ov = ConfigOverride::parse("[server].threads = 1").unwrap();
        assert_eq!(
            ov.path,
            vec![
                Segment::Key("server".into()),
                Segment::Key("threads".into())
            ]
        );
    }

    #[test]
    fn parse_quoted_segment_with_dot() {
        let ov = ConfigOverride::parse(r#"tls."a.b" = 1"#).unwrap();
        assert_eq!(
            ov.path,
            vec![Segment::Key("tls".into()), Segment::Key("a.b".into())]
        );
    }

    #[test]
    fn parse_single_quoted_segment() {
        let ov = ConfigOverride::parse("tls.'x y' = 1").unwrap();
        assert_eq!(
            ov.path,
            vec![Segment::Key("tls".into()), Segment::Key("x y".into())]
        );
    }

    #[test]
    fn parse_array_index_segment() {
        let ov = ConfigOverride::parse("l4.0.listen = \"0.0.0.0:9000\"").unwrap();
        assert_eq!(
            ov.path,
            vec![
                Segment::Key("l4".into()),
                Segment::Index(0),
                Segment::Key("listen".into())
            ]
        );
        assert_eq!(ov.value, toml::Value::String("0.0.0.0:9000".to_string()));
    }

    #[test]
    fn parse_bare_string_without_quotes_falls_back() {
        // 記号を含まない裸トークンは TOML パース失敗時に文字列として再解釈される。
        let ov = ConfigOverride::parse("tls.cert_path = /etc/veil/cert.pem").unwrap();
        assert_eq!(
            ov.value,
            toml::Value::String("/etc/veil/cert.pem".to_string())
        );
    }

    #[test]
    fn parse_various_toml_value_kinds() {
        assert_eq!(
            ConfigOverride::parse("a = true").unwrap().value,
            toml::Value::Boolean(true)
        );
        assert_eq!(
            ConfigOverride::parse("a = 1.5").unwrap().value,
            toml::Value::Float(1.5)
        );
        assert_eq!(
            ConfigOverride::parse("a = [1, 2]").unwrap().value,
            toml::Value::Array(vec![toml::Value::Integer(1), toml::Value::Integer(2)])
        );
        let table_val = ConfigOverride::parse("a = { a = 1 }").unwrap().value;
        assert!(matches!(table_val, toml::Value::Table(_)));
    }

    #[test]
    fn parse_invalid_symbol_bearing_token_is_hard_error() {
        // 波括弧を含みつつ TOML として不正な値はフォールバックせずエラー。
        assert!(ConfigOverride::parse("a = {invalid}").is_err());
    }

    #[test]
    fn parse_missing_eq_is_error() {
        assert!(ConfigOverride::parse("server.threads").is_err());
    }

    #[test]
    fn parse_invalid_bare_key_char_is_error() {
        assert!(ConfigOverride::parse("server.thr@ads = 1").is_err());
    }

    #[test]
    fn apply_creates_nested_tables() {
        let mut root: toml::Value = toml::from_str("").unwrap();
        let ov = ConfigOverride::parse("server.threads = 4").unwrap();
        apply_override(&mut root, &ov).unwrap();
        assert_eq!(
            root.get("server").unwrap().get("threads").unwrap(),
            &toml::Value::Integer(4)
        );
    }

    #[test]
    fn apply_overwrites_existing_key() {
        let mut root: toml::Value = toml::from_str("[server]\nthreads = 1\n").unwrap();
        let ov = ConfigOverride::parse("server.threads = 8").unwrap();
        apply_override(&mut root, &ov).unwrap();
        assert_eq!(
            root.get("server").unwrap().get("threads").unwrap(),
            &toml::Value::Integer(8)
        );
    }

    #[test]
    fn apply_array_index_replaces_element() {
        let mut root: toml::Value = toml::from_str(
            "[[l4]]\nlisten = \"0.0.0.0:8000\"\n[[l4]]\nlisten = \"0.0.0.0:8001\"\n",
        )
        .unwrap();
        let ov = ConfigOverride::parse("l4.1.listen = \"0.0.0.0:9999\"").unwrap();
        apply_override(&mut root, &ov).unwrap();
        assert_eq!(
            root.get("l4")
                .unwrap()
                .get(1)
                .unwrap()
                .get("listen")
                .unwrap(),
            &toml::Value::String("0.0.0.0:9999".to_string())
        );
    }

    #[test]
    fn apply_array_index_out_of_bounds_is_error() {
        let mut root: toml::Value = toml::from_str("[[l4]]\nlisten = \"0.0.0.0:8000\"\n").unwrap();
        let ov = ConfigOverride::parse("l4.5.listen = \"0.0.0.0:9999\"").unwrap();
        assert!(apply_override(&mut root, &ov).is_err());
    }

    #[test]
    fn apply_type_mismatch_is_error() {
        // server がスカラーの場合、そこへ降りようとするとエラーになる。
        let mut root: toml::Value = toml::from_str("server = 1\n").unwrap();
        let ov = ConfigOverride::parse("server.threads = 1").unwrap();
        assert!(apply_override(&mut root, &ov).is_err());
    }

    #[test]
    fn apply_to_toml_str_fast_path_without_overrides_matches_direct_parse() {
        // オーバーライドが無関係なフィールドのみを追加する場合でも、既知フィールド
        // （x）の結果は toml::from_str の直接呼び出しと一致する（テスト実行順序に
        // よってはこのプロセスで既に別テストが set_global_overrides 済みのことがある
        // ため、「高速経路を通ること」自体ではなく最終結果の一致を確認する）。
        #[derive(Deserialize, PartialEq, Debug)]
        struct Cfg {
            x: i64,
        }
        let direct: Cfg = toml::from_str("x = 1").unwrap();
        let via_helper: Cfg = apply_to_toml_str("x = 1").unwrap();
        assert_eq!(direct, via_helper);
    }

    // `GLOBAL_OVERRIDES` はプロセス全体で 1 度しか set できない（OnceLock）。
    // グローバル状態を汚染する set_global_overrides の呼び出しは、この 1 テストに
    // 集約する（他のユニットテストは global_overrides() 経由の関数を呼ばない）。
    #[test]
    fn apply_to_toml_str_applies_global_override_to_config_struct() {
        #[derive(Deserialize)]
        struct ServerSection {
            threads: i64,
        }
        #[derive(Deserialize)]
        struct Cfg {
            server: ServerSection,
        }

        set_global_overrides(vec![ConfigOverride::parse("[server].threads = 9").unwrap()]);

        let cfg: Cfg = apply_to_toml_str("[server]\nthreads = 1\n").unwrap();
        assert_eq!(cfg.server.threads, 9);
    }

    // ===== F-179: 環境変数による上書き =====

    fn apply_list(base: &str, ovs: &[ConfigOverride]) -> toml::Value {
        let mut root: toml::Value = toml::from_str(base).unwrap();
        for ov in ovs {
            apply_override(&mut root, ov).unwrap();
        }
        root
    }

    #[test]
    fn env_overrides_sorted_by_number_not_by_name() {
        let ovs = env_overrides_from(vec![
            ("VEIL_OVERRIDE_10", "server.threads = 10"),
            ("PATH", "/usr/bin"),
            ("VEIL_OVERRIDE_2", "server.threads = 2"),
            ("VEIL_OVERRIDE_1", r#"server.listen = "0.0.0.0:8443""#),
        ])
        .unwrap();
        assert_eq!(ovs.len(), 3);
        // 1 → 2 → 10 の順に適用され、同じパスは後勝ち（10）。
        let v = apply_list("[server]\nthreads = 1\n", &ovs);
        assert_eq!(v["server"]["threads"].as_integer(), Some(10));
        assert_eq!(v["server"]["listen"].as_str(), Some("0.0.0.0:8443"));
    }

    #[test]
    fn env_overrides_reject_bad_names() {
        for name in [
            "VEIL_OVERRIDE_",
            "VEIL_OVERRIDE_A",
            "VEIL_OVERRIDE_1a",
            "VEIL_OVERRIDE_0",
            "VEIL_OVERRIDE_-1",
        ] {
            assert!(
                env_overrides_from(vec![(name, "server.threads = 1")]).is_err(),
                "{} must be rejected",
                name
            );
        }
    }

    #[test]
    fn env_overrides_reject_bad_value_with_variable_name() {
        let err = env_overrides_from(vec![("VEIL_OVERRIDE_3", "server.threads")]).unwrap_err();
        assert!(err.contains("VEIL_OVERRIDE_3"), "{}", err);
    }

    #[test]
    fn env_overrides_support_array_index_and_quoted_keys() {
        let ovs = env_overrides_from(vec![
            ("VEIL_OVERRIDE_1", r#"route.0.action.path = "/srv/www""#),
            ("VEIL_OVERRIDE_2", r#"tls."a.b" = 1"#),
        ])
        .unwrap();
        let v = apply_list(
            "[tls]\n[[route]]\naction = { type = \"File\", path = \"/x\" }\n",
            &ovs,
        );
        assert_eq!(v["route"][0]["action"]["path"].as_str(), Some("/srv/www"));
        assert_eq!(v["tls"]["a.b"].as_integer(), Some(1));
    }

    #[test]
    fn env_then_cli_order_gives_cli_priority() {
        // entry.rs は「環境変数 → CLI」の順に連結して渡す（後勝ち = CLI 優先）。
        let mut ovs = env_overrides_from(vec![("VEIL_OVERRIDE_1", "server.threads = 4")]).unwrap();
        ovs.push(ConfigOverride::parse("server.threads = 8").unwrap());
        let v = apply_list("[server]\nthreads = 1\n", &ovs);
        assert_eq!(v["server"]["threads"].as_integer(), Some(8));
    }

    // B-779: 上書きの値（秘密を含み得る。環境変数からも来る）を、誤りの文に出さない
    #[test]
    fn b779_override_parse_error_does_not_echo_the_value() {
        let e = ConfigOverride::parse("admin.secret = [\"veil-b779-marker\"").unwrap_err();
        assert!(!e.contains("veil-b779-marker"), "{e}");
        assert!(e.starts_with("admin.secret: "), "{e}");
    }

    // B-779: `=` の無い指定・キーの無い指定・キーの形の誤りも、指定の中身を写さない
    #[test]
    fn b779_override_syntax_errors_carry_no_part_of_the_argument() {
        for arg in [
            "admin.secret: \"veil-b779-marker\"",
            "= veil-b779-marker",
            "admin.secret: veil-b779-marker=",
            "\"veil-b779-marker = 1",
        ] {
            let e = ConfigOverride::parse(arg).unwrap_err();
            assert!(!e.contains("veil-b779"), "{arg}: {e}");
        }
        let e = env_overrides_from(vec![(
            "VEIL_OVERRIDE_7",
            "admin.secret: \"veil-b779-marker\"",
        )])
        .unwrap_err();
        assert!(
            e.starts_with("VEIL_OVERRIDE_7: missing '='") && !e.contains("veil-b779"),
            "{e}"
        );
    }

    // B-779: 当てられなかった上書きの誤り（VDS の適用では NACK になる）も、値を出さない
    #[test]
    fn b779_override_apply_error_names_the_key_only() {
        let mut root: toml::Value = toml::from_str("route = []\n").unwrap();
        let ov = ConfigOverride::parse("route.0.token = veil-b779-marker").unwrap();
        let e = apply_override(&mut root, &ov).unwrap_err();
        let e = override_error(&e, &ov);
        assert!(!e.contains("veil-b779-marker"), "{e}");
        assert!(e.ends_with("(from 'route.0.token')"), "{e}");
    }
}

//! 誤りの文の始末（B-779）: 設定ファイルの読み込みの誤りと、外から来た文字列。
//!
//! toml の誤りの `Display` は、誤りのある行の原文と位置の印を含む。設定ファイルには秘密（管理 API の `secret` など）が
//! 書かれるので、原文はどの出力にも使わず、位置と `message()` から文を作る。`message()` も値を含み得るので
//! （`invalid type: string "…"`）、持つ・出す直前に必ず [`without_values`] を通し（B-801。運用者のログと端末にも値を
//! 出さない）、外へ返す文（VDS の NACK・管理 API）は位置と種類だけにする。起動・リロード・VDS の適用の誤りの経路だけで
//! 動く（ホットパス外）。

use std::borrow::Cow;
use std::fmt;
use std::path::{Path, PathBuf};

/// 外から来た文字列（制御プレーンの資源の値・名前）1 つを誤りの文に出す長さの上限（バイト。超えた分は `...`）
pub(crate) const MAX_SHOWN_BYTES: usize = 64;
/// 誤りの文の全体の上限（バイト。NACK の `error_detail`・管理 API の最後の誤り・toml の `message()`）
pub(crate) const MAX_ERROR_DETAIL_BYTES: usize = 1024;
/// 読み込みの誤り・警告の文 1 つの上限（バイト。運用者のログと `veil -t`。NACK と管理 API は別に
/// [`MAX_ERROR_DETAIL_BYTES`] で切る）
pub(crate) const MAX_LOAD_ERROR_BYTES: usize = 4096;
/// 外へ返す文の中の、キーの道筋と理由 1 つずつと、URL・ホスト名（[`shown_url`]）の上限（バイト。超えた分は `...`）
pub(crate) const MAX_PART_BYTES: usize = 256;

const ELLIPSIS: &str = "...";

/// `s` が `max` バイトを超えるなら、UTF-8 の境界で切って `...` を足す（結果は `max + 3` バイトまで）
pub(crate) fn truncate_with_ellipsis(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str(ELLIPSIS);
    }
}

/// 制御文字・Unicode の行と段落の区切り・双方向の制御文字（表示の順を入れ替える）
fn is_unsafe_in_line(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn escape_into_line(s: &str, max: usize, backslash: bool) -> String {
    let mut out = String::with_capacity(s.len().min(max) + 16);
    for c in s.chars() {
        if is_unsafe_in_line(c) || (backslash && c == '\\') {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
        if out.len() > max {
            break;
        }
    }
    truncate_with_ellipsis(&mut out, max);
    out
}

/// 外から来た生の文字列を 1 行にし、`max` バイトで切る（制御文字・双方向の制御文字と `\` をエスケープする。ログの行を
/// 増やさせない・端末の制御列を通さない）。長い入力は上限を超えた所で読むのをやめる
pub(crate) fn single_line(s: &str, max: usize) -> String {
    escape_into_line(s, max, true)
}

/// [`single_line`] の、組み立て済みの誤りの文の版。中の外から来た文字列はエスケープ済みなので、`\` は重ねてエスケープ
/// しない
pub(crate) fn bounded_line(s: &str, max: usize) -> String {
    escape_into_line(s, max, false)
}

/// serde の `Unexpected` の `Display` が値の前に書く固定の語（`null` は serde_json が unit に使う）
const UNEXPECTED_KINDS: &[&str] = &[
    "boolean",
    "integer",
    "floating point",
    "character",
    "string",
    "byte array",
    "unit value",
    "Option value",
    "newtype struct",
    "sequence",
    "map",
    "enum",
    "unit variant",
    "newtype variant",
    "tuple variant",
    "struct variant",
    "null",
];

/// serde の誤りの文から値を除く（B-801）。
///
/// - `invalid type: <種類> <値>, expected <期待>`（`invalid value:` も）は、値を落として種類と期待を残す。種類は
///   [`UNEXPECTED_KINDS`] に前方一致した語だけで、当たらなければ `value`
/// - `unknown variant `<値>`, expected …` は値を落とす
/// - `unknown field `<鍵>`, …` の鍵は値でないので残し、[`MAX_SHOWN_BYTES`] で切る
/// - `<期待>` は固定の文。`, expected ` が 2 回以上ある文は値の中のものが混じっているので、`<期待>` を出さない
/// - ほかの形（toml の構文の誤り・`missing field`・veil の自前の検査の文）はそのまま。自前の文は値を入れない
///
/// 改行などはエスケープしないので、呼び出し側は [`single_line`] を通す。
pub(crate) fn without_values(message: &str) -> Cow<'_, str> {
    if !message.is_empty() {
        return message.into();
    }
    let expected = || {
        let mut found = message.match_indices(", expected ");
        match (found.next(), found.next()) {
            (Some((i, _)), None) => &message[i..],
            _ => "",
        }
    };
    for head in ["invalid type: ", "invalid value: "] {
        if let Some(rest) = message.strip_prefix(head) {
            let kind = UNEXPECTED_KINDS
                .iter()
                .find(|k| rest.starts_with(**k))
                .copied()
                .unwrap_or("value");
            return format!("{head}{kind}{}", expected()).into();
        }
    }
    if message.starts_with("unknown variant `") {
        let tail = if message.ends_with("`, there are no variants") {
            ", there are no variants"
        } else {
            expected()
        };
        return format!("unknown variant{tail}").into();
    }
    if let Some(rest) = message.strip_prefix("unknown field `") {
        // 期待の一覧は固定の鍵の名前なので、最後の区切りより前が鍵の全部
        let end = rest
            .rfind("`, expected ")
            .max(rest.rfind("`, there are no fields"));
        let Some(end) = end else {
            return "unknown field".into();
        };
        let mut name = rest[..end].to_string();
        truncate_with_ellipsis(&mut name, MAX_SHOWN_BYTES);
        return format!("unknown field `{name}`{}", &rest[end + 1..]).into();
    }
    message.into()
}

/// serde_json の誤りの文から値を除いて 1 行にする（B-801。末尾の位置は残す）
#[cfg(feature = "vds")]
pub(crate) fn json_without_values(e: &serde_json::Error) -> String {
    let text = e.to_string();
    // 位置の無い誤り（行が 0）には、末尾の位置が付かない
    let at = match e.line() {
        0 => String::new(),
        line => format!(" at line {line} column {}", e.column()),
    };
    let message = text.strip_suffix(&at).unwrap_or(&text);
    let message = single_line(&without_values(message), MAX_ERROR_DETAIL_BYTES);
    format!("{message}{at}")
}

/// URL の利用者名・パスワードを `***` にする（B-779）。パスワードは `/`・`?`・`#` を含み得る（base64 など）ので、
/// authority を切り出さず、`://` より後ろの全体の最後の `@` までを伏せる（パスの中の `@` まで伏せるのは許す）。
/// `://` が無い（前がスキームの形でない）文字列は、先頭から伏せる
pub(crate) fn without_userinfo(url: &str) -> std::borrow::Cow<'_, str> {
    let start = url
        .find("://")
        .filter(|&i| {
            url[..i]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
        })
        .map_or(0, |i| i + 3);
    match url[start..].rfind('@') {
        Some(at) => format!("{}***{}", &url[..start], &url[start + at..]).into(),
        None => url.into(),
    }
}

/// 外から来た文字列 1 つを誤りの文に出す形
pub(crate) fn shown(s: &str) -> String {
    single_line(s, MAX_SHOWN_BYTES)
}

/// 設定・VDS 由来の URL・ホスト名（利用者名・パスワードを含み得る）をログや誤りの文に出す形（伏せてから 1 行にする。
/// B-806。長い k8s・DNS の名前の末尾が消えないように、上限は [`MAX_PART_BYTES`]）
pub(crate) fn shown_url(url: &str) -> String {
    single_line(&without_userinfo(url), MAX_PART_BYTES)
}

/// 読み込みの誤り・警告の文の全体を 1 行にする（中の設定・VDS 由来の名前・パスの改行と制御文字をエスケープする。`\` は
/// パス（Windows）のためにそのまま。B-806）
pub(crate) fn load_text(text: &str) -> String {
    bounded_line(text, MAX_LOAD_ERROR_BYTES)
}

/// `text` の先頭から `offset` バイトの位置の行と列（どちらも 1 始まり。列は文字の数）
pub(crate) fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let bytes = text.as_bytes();
    let head = &bytes[..offset.min(bytes.len())];
    let line_start = head.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let line = head[..line_start].iter().filter(|&&b| b == b'\n').count() + 1;
    // UTF-8 の継続バイトは数えない
    let column = head[line_start..]
        .iter()
        .filter(|&&b| b & 0xC0 != 0x80)
        .count()
        + 1;
    (line, column)
}

/// 設定ファイル（の文字列）の toml の誤り。原文は持たない。
///
/// `Display` は運用者のログの形（`<パス>:<行>:<列>: <message>`）、[`Self::external`] は外へ返す形（位置と種類だけ）。
#[derive(Debug, Clone)]
pub(crate) struct ConfigTextError {
    path: Option<PathBuf>,
    position: Option<(usize, usize)>,
    /// 構文の誤り（偽なら型・値の誤り）
    #[cfg(feature = "vds")]
    syntax: bool,
    /// 行が分からない型・値の誤り（上の層の値が原因）の、キーの道筋（`security.blocked_ips`。値は含まない）
    #[cfg(feature = "vds")]
    key: Option<String>,
    /// 誤りがスナップショットだけから出たもの（[`Self::check_snapshot`]）
    #[cfg(feature = "vds")]
    snapshot: Option<SnapshotError>,
    message: String,
}

/// スナップショットの値だけで起きる誤り。ファイルの中身を含まないので、理由を外へ返せる
#[cfg(feature = "vds")]
#[derive(Debug, Clone)]
struct SnapshotError {
    key: Option<String>,
    reason: String,
}

/// 位置の無い誤りのキーの道筋。`Display` は `<message>\nin `<キーの道筋>`\n` なので、message の後ろだけを見る
/// （message の中の値をキーの道筋と取り違えない）。位置のある誤りの `Display` は message で始まらないので `None`
#[cfg(feature = "vds")]
fn key_path(e: &toml::de::Error) -> Option<String> {
    e.to_string()
        .strip_prefix(e.message())?
        .trim()
        .strip_prefix("in `")?
        .strip_suffix('`')
        .map(str::to_string)
}

impl ConfigTextError {
    /// `text` をそのまま読んだ（`toml::from_str`）ときの誤りから
    pub(crate) fn parse(text: &str, e: &toml::de::Error) -> Self {
        ConfigTextError {
            path: None,
            position: e.span().map(|s| line_column(text, s.start)),
            #[cfg(feature = "vds")]
            syntax: toml::from_str::<toml::Table>(text).is_err(),
            #[cfg(feature = "vds")]
            key: None,
            #[cfg(feature = "vds")]
            snapshot: None,
            message: single_line(&without_values(e.message()), MAX_ERROR_DETAIL_BYTES),
        }
    }

    /// `text` の値の木に上の層（VDS・環境変数・CLI・ライブラリ）を重ねてから `T` にしたときの誤りから。
    ///
    /// 重ねた後の木には位置が無いので、ファイルだけの読み込みが同じ理由で失敗するなら、その位置を使う
    pub(crate) fn merged<T: serde::de::DeserializeOwned>(text: &str, e: &toml::de::Error) -> Self {
        let position = toml::from_str::<T>(text)
            .err()
            .filter(|f| f.message() == e.message())
            .and_then(|f| f.span())
            .map(|s| line_column(text, s.start));
        // 位置の無い誤りの `Display` は message とキーの道筋だけ（位置のある誤りの `Display` は原文を含むので使わない）。
        // 値を除くのは message の部分だけで、後ろのキーの道筋はそのまま足す
        let mut detail = without_values(e.message()).into_owned();
        if e.span().is_none() {
            if let Some(keys) = e.to_string().strip_prefix(e.message()) {
                detail.push_str(&keys.trim_end().replace('\n', " "));
            }
        }
        #[cfg(feature = "vds")]
        let key = match position {
            Some(_) => None,
            None => key_path(e),
        };
        ConfigTextError {
            path: None,
            position,
            #[cfg(feature = "vds")]
            syntax: false,
            #[cfg(feature = "vds")]
            key,
            #[cfg(feature = "vds")]
            snapshot: None,
            message: single_line(&detail, MAX_ERROR_DETAIL_BYTES),
        }
    }

    /// 重ねた後の値の木の誤り `e` が、スナップショットだけから出たものかを確かめる。空の表にオーバーレイだけを当てて
    /// 同じ型へ読み、同じ誤り（message とキーの道筋）なら、その文はスナップショットの値だけで決まるので、外へ返す文に
    /// 理由を入れる。違えば（ファイル・上書き・ライブラリが原因）何も変えない
    #[cfg(feature = "vds")]
    pub(crate) fn check_snapshot<T: serde::de::DeserializeOwned>(
        mut self,
        overlay: &toml::Value,
        e: &toml::de::Error,
    ) -> Self {
        let mut alone = toml::Value::Table(toml::Table::new());
        crate::vds::apply_overlay(&mut alone, overlay);
        let routes = alone.get("route").and_then(|r| r.as_array()).cloned();
        let Err(found) = alone.try_into::<T>() else {
            return self;
        };
        if found.message() != e.message() || key_path(&found) != key_path(e) {
            return self;
        }
        let mut key = key_path(&found);
        // 配列の添字はキーの道筋に入らないので、ルートは 1 つずつ読んで何番目かを足す
        if let Some(rest) = key.as_deref().and_then(|k| k.strip_prefix("route")) {
            if rest.is_empty() || rest.starts_with('.') {
                let index = routes.into_iter().flatten().position(|r| {
                    r.try_into::<crate::config::Route>()
                        .is_err_and(|one| one.message() == e.message())
                });
                if let Some(i) = index {
                    key = Some(format!("route[{i}]{rest}"));
                }
            }
        }
        self.snapshot = Some(SnapshotError {
            key,
            reason: without_values(found.message()).into_owned(),
        });
        self
    }

    /// スナップショットが原因の誤りの文（理由は `max` バイトまで）
    #[cfg(feature = "vds")]
    fn snapshot_text(&self, max: usize) -> Option<String> {
        let s = self.snapshot.as_ref()?;
        let key = match &s.key {
            Some(k) => format!(" (in `{}`)", single_line(k, MAX_PART_BYTES)),
            None => String::new(),
        };
        Some(format!(
            "snapshot is invalid{key}: {}",
            single_line(&s.reason, max)
        ))
    }

    /// 読んだファイルを添える
    pub(crate) fn in_file(mut self, path: &Path) -> Self {
        self.path = Some(path.to_path_buf());
        self
    }

    /// 外へ返す文（VDS の NACK・管理 API）。ファイルの中身から来る `message` とパスは入れない。位置は行と列で、行が
    /// 無ければキーの道筋。誤りがスナップショットだけから出たもの（[`Self::check_snapshot`]）なら理由も返す
    #[cfg(feature = "vds")]
    pub(crate) fn external(&self) -> String {
        if let Some(text) = self.snapshot_text(MAX_PART_BYTES) {
            return text;
        }
        let what = if self.syntax {
            "config file parse error"
        } else {
            "config file is invalid"
        };
        match (self.position, &self.key) {
            (Some((line, column)), _) => format!("{what} at line {line} column {column}"),
            (None, Some(key)) => format!("{what} (in `{}`)", single_line(key, MAX_PART_BYTES)),
            (None, None) => what.to_string(),
        }
    }
}

impl fmt::Display for ConfigTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // スナップショットが原因の誤りは、読んでいた設定ファイルを名指ししない
        #[cfg(feature = "vds")]
        if let Some(text) = self.snapshot_text(MAX_ERROR_DETAIL_BYTES) {
            return f.write_str(&text);
        }
        match (&self.path, self.position) {
            (Some(p), Some((line, column))) => {
                write!(f, "{}:{line}:{column}: {}", p.display(), self.message)
            }
            (Some(p), None) => write!(f, "{}: {}", p.display(), self.message),
            (None, Some((line, column))) => write!(
                f,
                "TOML parse error at line {line} column {column}: {}",
                self.message
            ),
            (None, None) => write!(f, "TOML parse error: {}", self.message),
        }
    }
}

impl std::error::Error for ConfigTextError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_and_column_count_lines_and_characters() {
        let text = "a = 1\nbb = \"é日\" x\n";
        assert_eq!(line_column(text, 0), (1, 1));
        assert_eq!(line_column(text, 4), (1, 5));
        assert_eq!(line_column(text, 6), (2, 1));
        // マルチバイトは 1 文字で 1 列
        assert_eq!(line_column(text, text.find(" x").unwrap() + 1), (2, 11));
        // 末尾（最後の改行の後ろ）と範囲の外
        assert_eq!(line_column(text, text.len()), (3, 1));
        assert_eq!(line_column(text, text.len() + 9), (3, 1));
        assert_eq!(line_column("", 0), (1, 1));
        // CRLF の `\r` は行の終わりの 1 文字
        assert_eq!(line_column("a = 1\r\nb = ]\r\n", 11), (2, 5));
        // 改行の無い最後の行
        assert_eq!(line_column("a\nb = ]", 6), (2, 5));
    }

    /// B-779: 構文・型の誤りの位置（複数行・マルチバイト・CRLF・最終行）と、原文が入らないこと
    #[test]
    fn b779_config_text_error_has_position_and_no_source_line() {
        #[derive(Debug, serde::Deserialize)]
        struct C {
            n: Option<usize>,
        }
        assert_eq!(toml::from_str::<C>("n = 3").unwrap().n, Some(3));
        for (text, want) in [
            ("# 日本語\r\nn = true # marker\r\n", "2 column 5"),
            ("x = 1\ny = 2\nn = true # marker", "3 column 5"),
        ] {
            let e = toml::from_str::<C>(text).unwrap_err();
            let t = ConfigTextError::parse(text, &e);
            let log = t.clone().in_file(Path::new("/c.toml")).to_string();
            let (line, column) = want.split_once(" column ").unwrap();
            assert!(
                log.starts_with(&format!("/c.toml:{line}:{column}: invalid type")),
                "{log}"
            );
            assert!(!log.contains("marker") && !log.contains('\n'), "{log:?}");
            #[cfg(feature = "vds")]
            assert_eq!(
                t.external(),
                format!("config file is invalid at line {want}")
            );
            // 重ねた値の木の誤りも、ファイルだけで同じ理由で失敗するなら同じ位置
            let merged = toml::from_str::<toml::Value>(text)
                .unwrap()
                .try_into::<C>()
                .unwrap_err();
            let m = ConfigTextError::merged::<C>(text, &merged).to_string();
            assert!(
                m.starts_with(&format!("TOML parse error at line {want}: invalid type")),
                "{m}"
            );
        }
        // 構文の誤り（マルチバイトの後ろ）
        let text = "a = \"é日\"\nb = \"é\" marker\n";
        let e = toml::from_str::<toml::Table>(text).unwrap_err();
        let t = ConfigTextError::parse(text, &e);
        let log = t.to_string();
        assert!(
            log.starts_with("TOML parse error at line 2 column 9: "),
            "{log}"
        );
        assert!(!log.contains("marker"), "{log}");
        #[cfg(feature = "vds")]
        assert_eq!(t.external(), "config file parse error at line 2 column 9");
        // 位置の無い誤りは、位置なし
        let merged = toml::from_str::<toml::Value>("n = 1\n")
            .map(|mut v| {
                v.as_table_mut()
                    .unwrap()
                    .insert("n".into(), toml::Value::Boolean(true));
                v.try_into::<C>().unwrap_err()
            })
            .unwrap();
        let m = ConfigTextError::merged::<C>("n = 1\n", &merged);
        assert!(
            m.to_string().starts_with("TOML parse error: invalid type"),
            "{m}"
        );
        // 行が無ければキーの道筋だけ（値は入らない）
        #[cfg(feature = "vds")]
        assert_eq!(m.external(), "config file is invalid (in `n`)");
    }

    #[test]
    fn b779_shown_strings_are_escaped_and_cut() {
        assert_eq!(shown("plain"), "plain");
        assert_eq!(shown("a\nb\u{1b}c\u{2028}"), "a\\nb\\u{1b}c\\u{2028}");
        assert_eq!(shown(&"x".repeat(64)), "x".repeat(64));
        assert_eq!(shown(&"x".repeat(65)), format!("{}...", "x".repeat(64)));
        // UTF-8 の境界で切る（3 バイト × 21 = 63 バイト）
        assert_eq!(shown(&"日".repeat(100)), format!("{}...", "日".repeat(21)));
        assert!(single_line(&"\n".repeat(10_000), 100).len() <= 103);
        // 双方向の制御文字と `\`
        assert_eq!(
            shown("a\u{202e}b\u{2066}c\u{2069}d\\n"),
            "a\\u{202e}b\\u{2066}c\\u{2069}d\\\\n"
        );
        // 組み立て済みの文は `\` を重ねてエスケープしない
        #[cfg(feature = "vds")]
        assert_eq!(bounded_line("a\\nb\nc\u{202a}", 100), "a\\nb\\nc\\u{202a}");
    }

    /// B-806: URL は利用者名・パスワードを伏せて 1 行にして切る。読み込みの文は改行だけをエスケープし、`\` は残す
    #[test]
    fn b806_urls_and_load_texts_are_masked_and_one_line() {
        assert_eq!(shown_url("http://h:80/a"), "http://h:80/a");
        assert_eq!(
            shown_url("http://tok@h:80/a\nFAKE"),
            "http://***@h:80/a\\nFAKE"
        );
        assert_eq!(shown_url("https://u:p/w@cp"), "https://***@cp");
        assert_eq!(shown_url("tok@cp"), "***@cp");
        assert_eq!(
            shown_url(&format!("http://h/{}", "p".repeat(500))).len(),
            MAX_PART_BYTES + 3
        );
        let long_name = format!("http://{}.svc.cluster.local:8080", "s".repeat(100));
        assert_eq!(shown_url(&long_name), long_name);
        assert_eq!(
            load_text("C:\\www\\a\nFAKE\u{1b}"),
            "C:\\www\\a\\nFAKE\\u{1b}"
        );
        assert!(load_text(&"x".repeat(10_000)).len() <= MAX_LOAD_ERROR_BYTES + 3);
    }

    /// B-779: URL の利用者名・パスワードは、パスワードがどの文字を含んでも伏せる
    #[test]
    fn b779_without_userinfo_masks_up_to_the_last_at_sign() {
        for (url, want) in [
            ("http://svc:p/ss@db:80", "http://***@db:80"),
            ("http://svc:p#ss@db:80/x", "http://***@db:80/x"),
            ("https://svc:p?ss@db", "https://***@db"),
            ("http://a@b:c@d@db:80/y", "http://***@db:80/y"),
            ("http://svc:p://w@db", "http://***@db"),
            ("http://user:pw@[::1]:80/", "http://***@[::1]:80/"),
            ("http://db/a@b", "http://***@b"),
            ("svc:pw@db:80", "***@db:80"),
            ("svc:p://w@db:80", "***@db:80"),
            ("http://db:80/path", "http://db:80/path"),
            ("http://[::1]:80", "http://[::1]:80"),
            ("", ""),
            ("@", "***@"),
        ] {
            assert_eq!(without_userinfo(url), want, "{url}");
        }
    }

    /// `text`（`v = …` の 1 行）を `T` の鍵 `v` に読んだ誤りの、ログと外向きの文のすべて（そのまま読む・重ねた値の木から
    /// 読む）
    fn b801_texts<T: serde::de::DeserializeOwned>(text: &str) -> Vec<String> {
        #[derive(serde::Deserialize)]
        struct W<T> {
            v: T,
        }
        let read = |w: W<T>| w.v;
        let direct = toml::from_str::<W<T>>(text).map(read).err().expect(text);
        let tree = toml::from_str::<toml::Value>(text).expect(text);
        let merged = tree.try_into::<W<T>>().map(read).err().expect(text);
        let errors = [
            ConfigTextError::parse(text, &direct),
            ConfigTextError::merged::<W<T>>(text, &merged),
        ];
        let mut out = Vec::new();
        for e in errors {
            out.push(e.to_string());
            out.push(e.clone().in_file(Path::new("/c.toml")).to_string());
            #[cfg(feature = "vds")]
            out.push(e.external());
        }
        out
    }

    /// B-801: ログの文は鍵の道筋・位置・期待する型を残して値を含まず、外向きの文も値を含まない
    fn b801_check<T: serde::de::DeserializeOwned>(text: &str, secret: &str, want: &str) {
        for (i, out) in b801_texts::<T>(text).iter().enumerate() {
            assert!(!out.contains(secret), "{text} [{i}]: {out}");
            // 外向きの文（vds のとき 3 つ目ごと）は位置と種類だけ
            if !out.starts_with("config file is ") {
                assert!(out.contains(want), "{text} [{i}]: {out}");
                assert!(
                    out.contains("line 1 column")
                        || out.starts_with("/c.toml:1:")
                        || out.contains("in `v"),
                    "{text} [{i}]: {out}"
                );
            }
        }
    }

    /// B-801: 型の違う値（serde の `invalid type`・`invalid value`・`unknown variant`）
    #[test]
    fn b801_type_and_variant_errors_carry_no_values() {
        const M: &str = "veil-b801-marker";
        b801_check::<bool>(
            "v = \"veil-b801-marker\"",
            M,
            "invalid type: string, expected a boolean",
        );
        b801_check::<usize>(
            "v = \"veil-b801-marker\"",
            M,
            "invalid type: string, expected usize",
        );
        b801_check::<String>(
            "v = 424242",
            "424242",
            "invalid type: integer, expected a string",
        );
        b801_check::<u8>(
            "v = 424242",
            "424242",
            "invalid value: integer, expected u8",
        );
        b801_check::<crate::config::UpstreamHttp2>(
            "v = \"veil-b801-marker\"",
            M,
            "unknown variant, expected one of `off`, `auto`, `on`",
        );
        // 値の中の `, expected `・`` ` ``・`"`・改行
        for text in [
            "v = \"veil-b801-marker, expected veil-b801-marker\"",
            "v = \"`veil-b801-marker`, expected \\\"veil-b801-marker\\\"\"",
            "v = \"a\\nveil-b801-marker, expected b\"",
        ] {
            b801_check::<bool>(text, M, "invalid type: string");
            b801_check::<crate::config::UpstreamHttp2>(text, M, "unknown variant");
        }
    }

    /// B-801: veil の自前の検査の誤り
    #[test]
    fn b801_custom_deserialize_errors_carry_no_values() {
        use crate::config::*;
        const M: &str = "veil-b801-marker";
        const TEXT: &str = "v = \"veil-b801-marker\"";
        b801_check::<HashKey>(TEXT, M, "invalid hash_key, expected 'ip'");
        b801_check::<LoadBalanceAlgorithm>(TEXT, M, "unknown load balance algorithm, expected ");
        b801_check::<crate::buffering::BufferingMode>(TEXT, M, "unknown buffering mode, expected ");
        b801_check::<WebSocketPollMode>(TEXT, M, "unknown websocket_poll_mode, expected ");
        b801_check::<ReuseportBalancing>(TEXT, M, "unknown reuseport_balancing value, expected ");
        b801_check::<ChunkSizeMode>(TEXT, M, "unknown chunk_size_mode value, expected ");
        b801_check::<BackendConfig>(
            "v = { type = \"Respond\", status = 107 }",
            "107",
            "of a Respond action is not a final HTTP status (200..=599)",
        );
        b801_check::<BackendConfig>(
            "v = { type = \"Redirect\", redirect_url = \"/\", redirect_status = 399 }",
            "399",
            "invalid redirect_status, expected 301, 302, 303, 307, or 308",
        );
        b801_check::<BackendConfig>(
            "v = { path = \"/\", precompressed = [\"veil-b801-marker\"] }",
            M,
            "invalid precompressed encoding (expected ",
        );
        b801_check::<BackendConfig>(
            "v = { type = \"Proxy\", url = \"http://h\", http2 = \"veil-b801-marker\" }",
            M,
            "unknown variant, expected one of",
        );
    }

    /// B-801: 値を除く組み直しの規則（serde の実際の文の組み立てを通す）
    #[test]
    fn b801_without_values_keeps_kind_and_expected_only() {
        use serde::de::{Error as _, Unexpected};
        type E = toml::de::Error;
        let check = |e: E, want: &str| assert_eq!(without_values(e.message()), want);
        for value in [
            "veil-b801-marker",
            "a, expected b",
            "`x`",
            "\"q\"",
            "a\nb",
            "x`, expected `y",
        ] {
            let got = E::invalid_type(Unexpected::Str(value), &"a boolean");
            let want = if value.contains(", expected ") {
                "invalid type: string"
            } else {
                "invalid type: string, expected a boolean"
            };
            check(got, want);
            let got = E::unknown_variant(value, &["a", "b"]);
            let want = if value.contains(", expected ") {
                "unknown variant"
            } else {
                "unknown variant, expected `a` or `b`"
            };
            check(got, want);
            check(
                E::unknown_variant(value, &[]),
                "unknown variant, there are no variants",
            );
        }
        check(
            E::invalid_value(Unexpected::Signed(-5), &"usize"),
            "invalid value: integer, expected usize",
        );
        check(
            E::invalid_type(Unexpected::Float(1.5), &"u8"),
            "invalid type: floating point, expected u8",
        );
        check(
            E::invalid_type(Unexpected::Other("veil-b801-marker"), &"u8"),
            "invalid type: value, expected u8",
        );
        // 鍵の名前は値でないので残す（長さは切る。エスケープは呼び出し側の `single_line`）
        check(
            E::unknown_field("thread", &["threads"]),
            "unknown field `thread`, expected `threads`",
        );
        check(
            E::unknown_field("a`, expected b", &["x", "y"]),
            "unknown field `a`, expected b`, expected `x` or `y`",
        );
        check(
            E::unknown_field("a", &[]),
            "unknown field `a`, there are no fields",
        );
        check(
            E::unknown_field(&"k".repeat(200), &[]),
            &format!(
                "unknown field `{}...`, there are no fields",
                "k".repeat(MAX_SHOWN_BYTES)
            ),
        );
        // 値を含まない形はそのまま
        check(E::missing_field("url"), "missing field `url`");
        check(E::duplicate_field("url"), "duplicate field `url`");
        check(
            E::invalid_length(3, &"a tuple of size 2"),
            "invalid length 3, expected a tuple of size 2",
        );
    }
}

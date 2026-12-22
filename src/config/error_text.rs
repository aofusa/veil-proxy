//! 誤りの文の始末（B-779）: 設定ファイルの読み込みの誤りと、外から来た文字列。
//!
//! toml の誤りの `Display` は、誤りのある行の原文と位置の印を含む。設定ファイルには秘密（管理 API の `secret` など）が
//! 書かれるので、原文はどの出力にも使わず、位置と `message()` から文を作る。`message()` も値を含み得るので
//! （`invalid type: string "…"`）、外へ返す文（VDS の NACK・管理 API）は位置と種類だけにする。起動・リロード・VDS の
//! 適用の誤りの経路だけで動く（ホットパス外）。

use std::fmt;
use std::path::{Path, PathBuf};

/// 外から来た文字列（制御プレーンの資源の値・名前）1 つを誤りの文に出す長さの上限（バイト。超えた分は `...`）
pub(crate) const MAX_SHOWN_BYTES: usize = 64;
/// 誤りの文の全体の上限（バイト。NACK の `error_detail`・管理 API の最後の誤り・toml の `message()`）
pub(crate) const MAX_ERROR_DETAIL_BYTES: usize = 1024;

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

/// 制御文字（と Unicode の行・段落の区切り）をエスケープして 1 行にし、`max` バイトで切る（ログの行を増やさせない・
/// 端末の制御列を通さない）。長い入力は上限を超えた所で読むのをやめる
pub(crate) fn single_line(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max) + 16);
    for c in s.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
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

/// 外から来た文字列 1 つを誤りの文に出す形
pub(crate) fn shown(s: &str) -> String {
    single_line(s, MAX_SHOWN_BYTES)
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
    message: String,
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
            message: single_line(e.message(), MAX_ERROR_DETAIL_BYTES),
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
        // 位置の無い誤りの `Display` は message とキーの道筋だけ（位置のある誤りの `Display` は原文を含むので使わない）
        let detail = match e.span() {
            None => e.to_string().trim_end().replace('\n', " "),
            Some(_) => e.message().to_string(),
        };
        // 位置の無い誤りの `Display` は `<message>\nin `<キーの道筋>`\n`。message の後ろだけを見る（message の中の値を
        // キーの道筋と取り違えない）
        #[cfg(feature = "vds")]
        let key = match position {
            Some(_) => None,
            None => e
                .to_string()
                .strip_prefix(e.message())
                .and_then(|rest| rest.trim().strip_prefix("in `"))
                .and_then(|rest| rest.strip_suffix('`'))
                .map(shown),
        };
        ConfigTextError {
            path: None,
            position,
            #[cfg(feature = "vds")]
            syntax: false,
            #[cfg(feature = "vds")]
            key,
            message: single_line(&detail, MAX_ERROR_DETAIL_BYTES),
        }
    }

    /// 読んだファイルを添える
    pub(crate) fn in_file(mut self, path: &Path) -> Self {
        self.path = Some(path.to_path_buf());
        self
    }

    /// 外へ返す文（VDS の NACK・管理 API）。ファイルの中身から来る `message` とパスは入れない。位置は行と列で、行が
    /// 無ければキーの道筋（スナップショットの値の型の誤りは、どのキーかが制御プレーンに分かる）
    #[cfg(feature = "vds")]
    pub(crate) fn external(&self) -> String {
        let what = if self.syntax {
            "config file parse error"
        } else {
            "config file is invalid"
        };
        match (self.position, &self.key) {
            (Some((line, column)), _) => format!("{what} at line {line} column {column}"),
            (None, Some(key)) => format!("{what} (in `{key}`)"),
            (None, None) => what.to_string(),
        }
    }
}

impl fmt::Display for ConfigTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
            #[allow(dead_code)]
            n: Option<usize>,
        }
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
    }
}

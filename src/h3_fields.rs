//! HTTP/3 のリクエストのフィールドセクションの検査（RFC 9114 §4.3.1。B-100）と、要求の優先度（RFC 9218 の
//! `priority` ヘッダ・PRIORITY_UPDATE の値。F-360）の読み取り。
//!
//! `http3_server` の要求ごとの経路から呼ぶ（確保なし・1 回の走査）。quiche に依らずコンパイルし（`http2` だけでも）、
//! fuzz（`fuzz_api::h3_field_section_smoke`・`fuzz_api::h3_priority_smoke`。F-279・F-360）から quiche 無しで呼べるように
//! してある。

/// HTTP/3 のフィールドセクション（HEADERS フレーム）の検査結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum H3FieldSection {
    /// 疑似ヘッダを持ち、リクエストの必須要件を満たす（新規リクエスト）。`content_length` は `content-length` の値
    /// （無ければ `None`。B-556）
    Request { content_length: Option<u64> },
    /// 疑似ヘッダを 1 つも持たない（既存ストリームなら trailers、新規ストリームなら malformed）。
    NoPseudo,
    /// リクエストの必須要件は満たすが、`content-length` が不正（`1*DIGIT` でない・食い違う重複・u64 を超える。
    /// RFC 9114 §4.1.2・RFC 9110 §8.6）。新規リクエストなら呼び出し側がストリームのエラー（H3_MESSAGE_ERROR）で断る
    /// （B-556）
    BadContentLength,
}

/// RFC 9114 §4.1.2 / §4.2 / §4.3.1 に従ってフィールドセクションを検査する。
///
/// `Err` は malformed（呼び出し側が H3_MESSAGE_ERROR で扱う）。検査するのは
/// 疑似ヘッダの重複・未知/禁止（`:status`、拡張 CONNECT を広告していない（`extended_connect` が false）なら `:protocol` も）・
/// 通常フィールドの後ろの疑似ヘッダ・大文字のフィールド名・接続固有フィールド・
/// リクエストの必須疑似ヘッダ（CONNECT とそれ以外で異なる）。
///
/// F-288: `extended_connect`（`SETTINGS_ENABLE_CONNECT_PROTOCOL` を広告した）なら `:protocol` を CONNECT にだけ許し、
/// 拡張 CONNECT には `:scheme`・`:path`・`:authority` を求める（RFC 9220 §3・RFC 8441 §4）。
///
/// quiche の h3 層はこれらを検査しないため、無ければ `:method` 欠落を GET と見なす等で
/// malformed なリクエストに 200 を返していた（h3spec で検出）。
///
/// B-556: 同じ走査で `content-length` も読む（値は `1*DIGIT`。同じ数の重複・並びは 1 つの数）。読めない・食い違う
/// 値は、ほかの検査を全部通ったときに [`H3FieldSection::BadContentLength`] になる（ほかの malformed が先。trailers
/// の `content-length` は見ない）。
///
/// ホットパス（リクエストごと）: 確保なし・フィールド列を 1 回走査するだけ。
pub(crate) fn h3_check_field_section<'a, I>(
    fields: I,
    extended_connect: bool,
) -> Result<H3FieldSection, &'static str>
where
    I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
{
    const METHOD: u8 = 1;
    const SCHEME: u8 = 2;
    const AUTHORITY: u8 = 4;
    const PATH: u8 = 8;
    const PROTOCOL: u8 = 16;
    let mut seen: u8 = 0;
    let mut regular_seen = false;
    let mut is_connect = false;
    let mut host_seen = false;
    let mut scheme_needs_authority = false;
    let mut content_length: Option<u64> = None;
    let mut content_length_bad = false;
    for (name, value) in fields {
        // F-236（F2）: 値に CR・LF・NUL・前後の空白があれば malformed（RFC 9114 §4.2）
        if !crate::http_utils::is_valid_h2_field_value(value) {
            return Err("invalid field value");
        }
        if let Some(pseudo) = name.strip_prefix(b":") {
            if regular_seen {
                return Err("pseudo-header after regular field");
            }
            let bit = match pseudo {
                b"method" => METHOD,
                b"scheme" => SCHEME,
                b"authority" => AUTHORITY,
                b"path" => PATH,
                b"protocol" if extended_connect => PROTOCOL,
                _ => return Err("unknown or prohibited pseudo-header"),
            };
            if seen & bit != 0 {
                return Err("duplicated pseudo-header");
            }
            seen |= bit;
            if bit == METHOD {
                if !crate::http_utils::is_valid_method(value) {
                    return Err("invalid :method");
                }
                is_connect = value == b"CONNECT";
            } else if bit == SCHEME {
                scheme_needs_authority = value == b"https" || value == b"http";
            } else if bit == PROTOCOL && !crate::http_utils::is_valid_header_name(value) {
                // `:protocol` の値は token（RFC 8441 §4。上流へ `Upgrade` として渡し得る）
                return Err("invalid :protocol");
            } else if bit == PATH && value.is_empty() {
                return Err("empty :path");
            } else if bit == PATH
                && (!crate::http_utils::is_valid_request_target(value)
                    || (value[0] != b'/' && value != b"*"))
            {
                // origin 形式か `*` だけ（RFC 9114 §4.3.1。絶対形式はルートの照合を素通りする）
                return Err("invalid :path");
            }
        } else {
            regular_seen = true;
            if name.iter().any(u8::is_ascii_uppercase) {
                return Err("uppercase field name");
            }
            if !crate::http_utils::is_valid_header_name(name) {
                return Err("invalid field name");
            }
            match name {
                b"connection" | b"keep-alive" | b"proxy-connection" | b"transfer-encoding"
                | b"upgrade" => return Err("connection-specific field"),
                b"te" if value != b"trailers" => return Err("te other than trailers"),
                b"host" => host_seen = true,
                b"content-length" => match crate::http_utils::parse_content_length_field(value) {
                    Some(n) if content_length.is_none_or(|prev| prev == n) => {
                        content_length = Some(n)
                    }
                    _ => content_length_bad = true,
                },
                _ => {}
            }
        }
    }
    if seen == 0 {
        return Ok(H3FieldSection::NoPseudo);
    }
    if seen & METHOD == 0 {
        return Err("missing :method");
    }
    if seen & PROTOCOL != 0 {
        // 拡張 CONNECT（RFC 9220 §3・RFC 8441 §4）: CONNECT だけで、:scheme・:path・:authority が要る
        if !is_connect {
            return Err(":protocol without CONNECT");
        }
        if seen & (SCHEME | PATH | AUTHORITY) != (SCHEME | PATH | AUTHORITY) {
            return Err("extended CONNECT without :scheme, :path or :authority");
        }
    } else if is_connect {
        // §4.4: CONNECT は :scheme と :path を省き、:authority を必須とする。
        if seen & (SCHEME | PATH) != 0 {
            return Err("CONNECT with :scheme or :path");
        }
        if seen & AUTHORITY == 0 {
            return Err("CONNECT without :authority");
        }
    } else if seen & (SCHEME | PATH) != (SCHEME | PATH) {
        return Err("missing :scheme or :path");
    } else if scheme_needs_authority && seen & AUTHORITY == 0 && !host_seen {
        // §4.3.1: http/https は authority 成分が必須 → :authority か Host のどちらかが要る。
        return Err("missing :authority and host");
    }
    if content_length_bad {
        return Ok(H3FieldSection::BadContentLength);
    }
    Ok(H3FieldSection::Request { content_length })
}

// ====================
// F-360: 要求の優先度（RFC 9218）
// ====================

/// 優先度の信号の無い要求の優先度: urgency 3・incremental なし（RFC 9218 §4.1・§4.2。§4: 信号の無い要求は既定の値を
/// 指定したものとして扱う。長い本文だけは、サーバの裁量〈§10〉で incremental として送る。`http3_server` の `LongStreams`）。
/// 既定と同じ値の信号を送った要求は [`H3_PRIORITY_SENT`] を足した値になる。
///
/// 優先度は 1 バイトに詰めて持つ: 下位 3 ビットが urgency（0〜7。小さいほど先）、[`H3_PRIORITY_INCREMENTAL`] が
/// incremental。この値の要求は quiche の `send_response` で応答を送る（以前と同じ）
pub(crate) const H3_PRIORITY_DEFAULT: u8 = 3;

/// 優先度のバイトの incremental のビット（RFC 9218 §4.2）
pub(crate) const H3_PRIORITY_INCREMENTAL: u8 = 8;

/// 優先度のバイトの、既定と同じ値（`u=3`）の信号が届いた印（[`h3_priority_sent`]。ほかの値は、既定と違うことで信号が
/// 届いたと分かるので付けない）。この印の付いた要求は「信号あり」なので、短い応答でも urgency ごとに回す駆動と
/// `send_response_with_priority` を通る
pub(crate) const H3_PRIORITY_SENT: u8 = 16;

/// 信号で届いた優先度 `prio` を、信号の無い要求の値（[`H3_PRIORITY_DEFAULT`]）と見分けられる値にする
#[inline]
pub(crate) const fn h3_priority_sent(prio: u8) -> u8 {
    if prio == H3_PRIORITY_DEFAULT {
        prio | H3_PRIORITY_SENT
    } else {
        prio
    }
}

/// 優先度のバイトの urgency の部分
pub(crate) const H3_PRIORITY_URGENCY: u8 = 7;

/// RFC 9218 §4 の Priority Field Value（`priority` ヘッダの 1 行、PRIORITY_UPDATE フレームの値）を読み、`base` に重ねた
/// 優先度を返す（形は [`H3_PRIORITY_DEFAULT`]）。
///
/// 値は Structured Fields の Dictionary（RFC 8941 §3.2）。読むのは `u`（urgency。Integer の 0〜7。RFC 9218 §4.1）と `i`
/// （incremental。Boolean。値の無い `i` は真。§4.2）だけで、知らない鍵・メンバーのパラメータは無視する（§4）。範囲の外・
/// Integer でない urgency、Boolean でない incremental はその鍵が無いもの（既定の値）として扱う（§4）。同じ鍵が 2 度あれば
/// 後のものが勝つ（RFC 8941 §4.2.2）。`base` は前の行までの値（`priority` の複数の行は `, ` でつないだ 1 つの値。RFC 8941
/// §4.2）。1 行目と PRIORITY_UPDATE（優先度を丸ごと置き換える。RFC 9218 §7）は [`H3_PRIORITY_DEFAULT`] を渡す。
///
/// 値全体が Dictionary として読めなければ `None`（RFC 8941 §4.2: 値ごと無視する。呼び出し側が既定の値にする）。値の検査は
/// RFC 8941 §4.2 の解析の手順どおり（Byte Sequence は文字の種類だけを見て base64 の詰め物は問わない。§4.2.7 は詰め物の
/// 誤りで失敗しないことを勧める）。
///
/// 確保なし・値を 1 回走査するだけ（`priority` を送る要求だけが呼ぶ）。要求の分類（`classify`）の命令の並びを変えない
/// ように、呼び出し側へ展開しない
#[inline(never)]
pub(crate) fn h3_priority_parse(value: &[u8], base: u8) -> Option<u8> {
    let mut p = SfCursor { s: value, i: 0 };
    let mut urgency = base & H3_PRIORITY_URGENCY;
    let mut incremental = base & H3_PRIORITY_INCREMENTAL != 0;
    // RFC 8941 §4.2: 先頭の SP を捨てて Dictionary を読む（§4.2.2）。末尾の SP は Dictionary の OWS として読み捨てる
    p.skip_sp();
    while !p.at_end() {
        let key = p.key()?;
        let member = if p.eat(b'=') {
            p.item_or_inner_list()?
        } else {
            p.parameters()?;
            SfValue::Bool(true)
        };
        match key {
            b"u" => {
                urgency = match member {
                    SfValue::Integer(n @ 0..=7) => n as u8,
                    _ => H3_PRIORITY_DEFAULT & H3_PRIORITY_URGENCY,
                }
            }
            b"i" => incremental = matches!(member, SfValue::Bool(true)),
            _ => {}
        }
        p.skip_ows();
        if p.at_end() {
            break;
        }
        if !p.eat(b',') {
            return None;
        }
        p.skip_ows();
        if p.at_end() {
            // 末尾のカンマ
            return None;
        }
    }
    Some(urgency | (u8::from(incremental) * H3_PRIORITY_INCREMENTAL))
}

/// 要求の `priority` の行（フィールドの行。複数あり得る）を重ねて、1 つの値として読む（RFC 9218 §4）。
///
/// 複数の行は `, ` でつないだ 1 つの値（RFC 9110 §5.3・RFC 8941 §4.2）。つないだ値と同じ結果にする:
/// - 各行は前の行までの値に重ねて読む（[`h3_priority_parse`] の `base`。同じ鍵は後の行が勝つ）。
/// - どれかの行が読めなければ値ごと無視して既定（[`H3_PRIORITY_DEFAULT`]）にし、後の行は読まない。
/// - メンバーの無い行（空・SP だけ）は、1 行だけなら空の Dictionary（既定）、2 行以上の中にあればつないだ値に空のメンバー
///   （先頭・末尾・続けてのカンマ）ができて読めないので、値ごと既定。
///
/// `Copy` の 4 バイトで、行を重ねる [`Self::line`] は値渡し・値返し（レジスタに載る）。`priority` の無い要求は
/// [`Self::new`] と [`Self::value`] だけを通る
#[derive(Clone, Copy, Debug)]
pub(crate) struct H3PriorityLines {
    /// 今までの行をつないだ値の優先度（読めなければ既定）
    value: u8,
    /// どれかの行が読めなかった（値ごと既定。後の行は読まない）
    bad: bool,
    /// 行を 1 つ以上読んだ
    seen: bool,
    /// メンバーの無い行があった
    empty: bool,
}

impl H3PriorityLines {
    /// 行がまだ無い（優先度の信号の無い要求の値 = 既定）
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            value: H3_PRIORITY_DEFAULT,
            bad: false,
            seen: false,
            empty: false,
        }
    }

    /// 重ねた値（形は [`H3_PRIORITY_DEFAULT`]。読める信号が在れば [`h3_priority_sent`] の値）
    #[inline]
    pub(crate) const fn value(self) -> u8 {
        self.value
    }

    /// 行 `line` を重ねる（`priority` の行がある要求だけが呼ぶ。呼び出し側へ展開しない）
    #[inline(never)]
    #[must_use]
    pub(crate) fn line(mut self, line: &[u8]) -> Self {
        if self.bad {
            return self;
        }
        let ok = if line.iter().all(|&b| b == b' ') {
            // メンバーの無い行: 前に行があれば、つないだ値の末尾にカンマが残る
            self.empty = true;
            !self.seen
        } else if self.empty {
            // 前にメンバーの無い行があった: つないだ値の先頭・途中にカンマが続く
            false
        } else {
            match h3_priority_parse(line, self.value) {
                Some(p) => {
                    self.value = h3_priority_sent(p);
                    true
                }
                None => false,
            }
        };
        self.seen = true;
        if !ok {
            self.value = H3_PRIORITY_DEFAULT;
            self.bad = true;
        }
        self
    }
}

/// Dictionary のメンバーの値のうち、優先度が見る型（RFC 8941 §3.3）
enum SfValue {
    Integer(i64),
    Bool(bool),
    /// Decimal・String・Token・Byte Sequence・Inner List（優先度には使わない）
    Other,
}

/// RFC 8941 §4.2 の解析の位置（確保しない）。各メソッドは解析の手順の名前の節に対応し、`None` は解析の失敗
struct SfCursor<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> SfCursor<'a> {
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    #[inline]
    fn at_end(&self) -> bool {
        self.i >= self.s.len()
    }

    #[inline]
    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        self.i += usize::from(hit);
        hit
    }

    fn skip_sp(&mut self) {
        while self.peek() == Some(b' ') {
            self.i += 1;
        }
    }

    /// OWS（SP・HTAB。RFC 8941 §4.2.2 が Dictionary のメンバーの間で捨てる）
    fn skip_ows(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.i += 1;
        }
    }

    /// §4.2.3.3 Parsing a Key
    fn key(&mut self) -> Option<&'a [u8]> {
        let start = self.i;
        if !matches!(self.peek()?, b'a'..=b'z' | b'*') {
            return None;
        }
        self.i += 1;
        while matches!(
            self.peek(),
            Some(b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'.' | b'*')
        ) {
            self.i += 1;
        }
        Some(&self.s[start..self.i])
    }

    /// §4.2.1.1 Parsing an Item or Inner List
    fn item_or_inner_list(&mut self) -> Option<SfValue> {
        if self.peek() == Some(b'(') {
            self.inner_list()?;
            return Some(SfValue::Other);
        }
        self.item()
    }

    /// §4.2.1.2 Parsing an Inner List
    fn inner_list(&mut self) -> Option<()> {
        // "(" は呼び出し側が見た
        self.i += 1;
        loop {
            self.skip_sp();
            if self.eat(b')') {
                return self.parameters();
            }
            self.item()?;
            if !matches!(self.peek()?, b' ' | b')') {
                return None;
            }
        }
    }

    /// §4.2.3 Parsing an Item
    fn item(&mut self) -> Option<SfValue> {
        let v = self.bare_item()?;
        self.parameters()?;
        Some(v)
    }

    /// §4.2.3.1 Parsing a Bare Item
    fn bare_item(&mut self) -> Option<SfValue> {
        match self.peek()? {
            b'-' | b'0'..=b'9' => self.number(),
            b'"' => self.string(),
            b'A'..=b'Z' | b'a'..=b'z' | b'*' => {
                self.token();
                Some(SfValue::Other)
            }
            b':' => self.byte_sequence(),
            b'?' => self.boolean(),
            _ => None,
        }
    }

    /// §4.2.3.2 Parsing Parameters（値は使わない）
    fn parameters(&mut self) -> Option<()> {
        while self.eat(b';') {
            self.skip_sp();
            self.key()?;
            if self.eat(b'=') {
                self.bare_item()?;
            }
        }
        Some(())
    }

    /// §4.2.4 Parsing an Integer or Decimal（Integer は 15 桁まで、Decimal は整数部 12 桁・小数部 1〜3 桁・全体 16 文字まで）
    fn number(&mut self) -> Option<SfValue> {
        let neg = self.eat(b'-');
        if !self.peek()?.is_ascii_digit() {
            return None;
        }
        let mut n: i64 = 0;
        // 読んだ文字の数（"." を含む）と、"." の前の文字の数
        let mut len = 0usize;
        let mut dot: Option<usize> = None;
        while let Some(c) = self.peek() {
            match c {
                b'0'..=b'9' => {
                    if dot.is_none() {
                        n = n * 10 + i64::from(c - b'0');
                    }
                }
                b'.' if dot.is_none() => {
                    if len > 12 {
                        return None;
                    }
                    dot = Some(len);
                }
                _ => break,
            }
            self.i += 1;
            len += 1;
            let max = if dot.is_none() { 15 } else { 16 };
            if len > max {
                return None;
            }
        }
        match dot {
            None => Some(SfValue::Integer(if neg { -n } else { n })),
            // "." で終わる・小数部が 4 桁以上の Decimal は失敗
            Some(d) => {
                let frac = len - d - 1;
                (1..=3).contains(&frac).then_some(SfValue::Other)
            }
        }
    }

    /// §4.2.5 Parsing a String
    fn string(&mut self) -> Option<SfValue> {
        // DQUOTE は呼び出し側が見た
        self.i += 1;
        loop {
            let c = self.peek()?;
            self.i += 1;
            match c {
                b'\\' => {
                    if !matches!(self.peek()?, b'"' | b'\\') {
                        return None;
                    }
                    self.i += 1;
                }
                b'"' => return Some(SfValue::Other),
                0x20..=0x7e => {}
                _ => return None,
            }
        }
    }

    /// §4.2.6 Parsing a Token（最初の文字は呼び出し側が見た）
    fn token(&mut self) {
        self.i += 1;
        while matches!(
            self.peek(),
            Some(
                b'!'
                | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
                | b':'
                | b'/'
                | b'0'..=b'9'
                | b'A'..=b'Z'
                | b'a'..=b'z',
            )
        ) {
            self.i += 1;
        }
    }

    /// §4.2.7 Parsing a Byte Sequence（base64 の文字だけを見る）
    fn byte_sequence(&mut self) -> Option<SfValue> {
        // ":" は呼び出し側が見た
        self.i += 1;
        loop {
            match self.peek()? {
                b':' => {
                    self.i += 1;
                    return Some(SfValue::Other);
                }
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'=' => self.i += 1,
                _ => return None,
            }
        }
    }

    /// §4.2.8 Parsing a Boolean
    fn boolean(&mut self) -> Option<SfValue> {
        // "?" は呼び出し側が見た
        self.i += 1;
        let v = match self.peek()? {
            b'1' => true,
            b'0' => false,
            _ => return None,
        };
        self.i += 1;
        Some(SfValue::Bool(v))
    }
}

#[cfg(test)]
mod f360_priority_tests {
    use super::*;

    const I: u8 = H3_PRIORITY_INCREMENTAL;

    /// 1 行目（`base` は既定）として読んだ値
    fn parse(v: &str) -> Option<u8> {
        h3_priority_parse(v.as_bytes(), H3_PRIORITY_DEFAULT)
    }

    /// RFC 9218 §4.1: urgency は Integer の 0〜7（小さいほど先）。§4.2: incremental は Boolean で、値の無い鍵は真
    /// （RFC 8941 §4.2.2）。`?0` は偽
    #[test]
    fn f360_priority_reads_urgency_and_incremental() {
        for u in 0..=7u8 {
            assert_eq!(parse(&format!("u={u}")), Some(u), "u={u}");
        }
        assert_eq!(parse("i"), Some(3 | I));
        assert_eq!(parse("i=?1"), Some(3 | I));
        assert_eq!(parse("i=?0"), Some(3));
        assert_eq!(parse("u=5, i"), Some(5 | I));
        assert_eq!(parse("u=1,i"), Some(1 | I));
        // RFC 8941 §4.2.2: メンバーの間の OWS（SP・HTAB）。§4.2: 先頭・末尾の SP
        assert_eq!(parse("u=1 ,\t i"), Some(1 | I));
        assert_eq!(parse("  u=2  "), Some(2));
        // -0 も Integer の 0（§4.2.4）
        assert_eq!(parse("u=-0"), Some(0));
    }

    /// RFC 9218 §4: 信号の無い要求は既定（urgency 3・incremental なし）。空の値・SP だけの値は空の Dictionary
    /// （RFC 8941 §4.2.2）で、何も変えない
    #[test]
    fn f360_priority_absent_means_defaults() {
        assert_eq!(H3_PRIORITY_DEFAULT, 3);
        assert_eq!(parse(""), Some(H3_PRIORITY_DEFAULT));
        assert_eq!(parse("   "), Some(H3_PRIORITY_DEFAULT));
        assert_eq!(h3_priority_parse(b"", 6 | I), Some(6 | I));
    }

    /// RFC 9218 §4: 知らない鍵（パラメータ）は無視する。メンバーに付いたパラメータ（RFC 8941 §3.1.2）も使わない
    #[test]
    fn f360_priority_ignores_unknown_members_and_parameters() {
        assert_eq!(parse("x=1, u=2, y"), Some(2));
        assert_eq!(parse("foo=bar"), Some(H3_PRIORITY_DEFAULT));
        assert_eq!(parse("*a=\"s\", u=4;a;b=?0, i;c=:AA==:"), Some(4 | I));
        assert_eq!(parse("u=1;x=2"), Some(1));
        assert_eq!(parse("i=?1;x"), Some(3 | I));
        assert_eq!(parse("p=(1 2 \"x\");q, u=6"), Some(6));
        assert_eq!(parse("t=tok:en/x, d=1.25, n=-17, u=0"), Some(0));
    }

    /// RFC 9218 §4: 範囲の外・型の違う値は無視する（その鍵は既定の値）。urgency の Decimal・Boolean・String・
    /// Token・Inner List・値の無い `u`、incremental の Integer は既定に戻る
    #[test]
    fn f360_priority_ignores_out_of_range_and_wrong_types() {
        for v in [
            "u=8", "u=-1", "u=100", "u=1.5", "u=?1", "u=\"1\"", "u=one", "u=(1)", "u", "u=:AQ==:",
        ] {
            assert_eq!(parse(v), Some(H3_PRIORITY_DEFAULT), "{v}");
        }
        assert_eq!(parse("u=2, i=1"), Some(2));
        assert_eq!(parse("i=\"?1\""), Some(3));
        // 無視した鍵は前の行の値も消す（その鍵が既定の値になる）
        assert_eq!(h3_priority_parse(b"u=9", 1 | I), Some(3 | I));
        assert_eq!(h3_priority_parse(b"i=1", 1 | I), Some(1));
    }

    /// RFC 8941 §4.2.2: 同じ鍵は後のものが勝つ（後のものが範囲の外なら、その鍵は無視して既定。RFC 9218 §4）
    #[test]
    fn f360_priority_last_duplicate_wins() {
        assert_eq!(parse("u=2, u=6"), Some(6));
        assert_eq!(parse("u=2, u=9"), Some(H3_PRIORITY_DEFAULT));
        assert_eq!(parse("i, i=?0"), Some(3));
    }

    /// RFC 8941 §4.2: 複数の行は `, ` でつないだ 1 つの値。前の行の値を `base` に渡して重ねる（PRIORITY_UPDATE は値を
    /// 丸ごと置き換えるので既定から読む。RFC 9218 §7）
    #[test]
    fn f360_priority_lines_combine() {
        let first = parse("u=2").unwrap();
        assert_eq!(h3_priority_parse(b"i", first), Some(2 | I));
        assert_eq!(h3_priority_parse(b"u=5", 2 | I), Some(5 | I));
    }

    /// `priority` の行を [`H3PriorityLines`] で重ねた値
    fn lines(ls: &[&str]) -> u8 {
        ls.iter()
            .fold(H3PriorityLines::new(), |acc, l| acc.line(l.as_bytes()))
            .value()
    }

    /// RFC 9110 §5.3・RFC 8941 §4.2: 複数の行は `, ` でつないだ 1 つの値。読める行は重ね（後の行の鍵が勝つ）、どれかの行が
    /// 読めなければ値ごと既定（`["u=1", "u=2,"]` は `u=1, u=2,`、`["u=2,", "u=1"]` は `u=2,, u=1` で、どちらも読めない。
    /// 読めない行の後に読める行が来ても既定のまま）
    #[test]
    fn f360_priority_lines_fold_like_the_joined_value() {
        assert_eq!(lines(&[]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["u=1", "i"]), 1 | I);
        assert_eq!(lines(&["u=2", "u=5", "i=?0"]), 5);
        assert_eq!(lines(&["u=1", "u=2,"]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["u=2,", "u=1"]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["u=1", "u=9x", "i"]), H3_PRIORITY_DEFAULT);
    }

    /// B-938: 既定と同じ値の信号は、信号の無い要求と見分けられ、urgency・incremental は同じ
    #[test]
    fn b938_priority_default_signal_differs_from_no_signal() {
        for sent in [&["u=3"][..], &["i=?0"], &["u=1", "u=3"], &["foo=bar"]] {
            let p = lines(sent);
            assert_eq!(p, H3_PRIORITY_DEFAULT | H3_PRIORITY_SENT, "{sent:?}");
            assert_eq!(p & H3_PRIORITY_URGENCY, 3);
            assert_eq!(p & I, 0);
        }
        // 印は次の行の値に残らない
        assert_eq!(lines(&["u=3", "u=5"]), 5);
        assert_eq!(lines(&["u=3", "i"]), 3 | I);
        for unsent in [&[][..], &[""], &["u=3,"]] {
            assert_eq!(lines(unsent), H3_PRIORITY_DEFAULT, "{unsent:?}");
        }
    }

    /// RFC 8941 §4.2: メンバーの無い行は、1 行だけなら空の Dictionary（既定）、ほかの行とつなぐと空のメンバー（`u=0, `・
    /// `, u=0`・`u=0, , i`）ができて読めない（値ごと既定）
    #[test]
    fn f360_priority_empty_line_joins_like_the_joined_value() {
        assert_eq!(lines(&[""]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["  "]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["u=0", ""]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["", "u=0"]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["u=0", " ", "i"]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["", ""]), H3_PRIORITY_DEFAULT);
        assert_eq!(lines(&["u=0"]), 0);
    }

    /// RFC 8941 §4.2: Dictionary として読めない値は値ごと無視する（`None`。呼び出し側が既定にする。RFC 9218 §4 の
    /// 信号の無い要求と同じ）
    #[test]
    fn f360_priority_rejects_invalid_dictionaries() {
        for v in [
            // 末尾・先頭・続けてのカンマ、カンマの無い並び（§4.2.2）
            "u=1,",
            "u=1, ",
            ",u=1",
            "u=1,,i",
            "u=1 i",
            "u=1x",
            // 鍵（§4.2.3.3）: 大文字・数字・記号で始まる・空
            "U=1",
            "1=2",
            "-a",
            "=1",
            "u=1, I",
            // 先頭の HTAB（§4.2 が捨てるのは SP だけ）・ASCII でない文字
            "\tu=1",
            "u=1, \u{e9}",
            // Integer・Decimal（§4.2.4）: 16 桁の Integer、整数部 13 桁、小数部 4 桁・0 桁、数字の無い符号
            "u=0123456789012345",
            "u=1234567890123.5",
            "u=1.1234",
            "u=1.",
            "u=-",
            "u=--1",
            "u=",
            // String（§4.2.5）: 閉じない・許されないエスケープ・制御文字
            "x=\"abc",
            "x=\"a\\x\"",
            "x=\"a\u{7f}\"",
            // Byte Sequence（§4.2.7）: 閉じない・base64 の外の文字
            "x=:AA==",
            "x=:a*b:",
            // Boolean（§4.2.8）
            "i=?2",
            "i=?",
            "i=?true",
            // Inner List（§4.2.1.2）: 閉じない・項目の後に SP も ")" も無い
            "x=(1 2",
            "x=(1;a=2\"s\")",
            // パラメータ（§4.2.3.2）: 鍵が無い・値が不正
            "u=1;",
            "u=1;=2",
            "u=1;a=?3",
        ] {
            assert_eq!(parse(v), None, "{v:?}");
        }
        // 読めない値は前の行の上に重ねない
        assert_eq!(h3_priority_parse(b"u=1,", 2 | I), None);
    }

    /// 走査は値の外を読まない（どの長さで切っても panic せず、結果は 4 ビットに収まる）
    #[test]
    fn f360_priority_prefixes_stay_in_range() {
        let v = b"u=7;a=\"b\\\"c\";d=:QQ==:, i=?1, e=(1 2.5 tok);f, z=-12.345";
        for n in 0..=v.len() {
            if let Some(p) = h3_priority_parse(&v[..n], H3_PRIORITY_DEFAULT) {
                assert!(p < 16, "{n}: {p}");
            }
        }
        assert_eq!(h3_priority_parse(v, H3_PRIORITY_DEFAULT), Some(7 | I));
    }
}

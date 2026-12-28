//! 制御プレーンのメッセージのワイヤ形式を 1 回歩き、veil の型が読まない欄を見つける（F-431）。
//!
//! prost は、型に定義の無い番号の欄を黙って捨てる。認可・TLS・ルートの条件がそこに在ると、受け取った設定より緩く動く。
//! `#[derive(WireKnown)]`（`crates/veil-macros/src/wire.rs`）が prost と同じ属性から「知っている番号」の表
//! （[`Spec`]）を作り、[`unread`] が元のバイト列をその表と比べる。型に無い番号・範囲の外の enum の値を、
//! 断る（[`Level::Refuse`]）・警告（[`Level::Warn`]）・変換が閉じる（[`Level::Close`]）の重さと、道つきで返す。
//!
//! - 呼ぶのは制御のスレッド（xDS・SDS・Linkerd の制御）だけ。要求の経路から呼ばない。
//! - バイト列は外からの入力。壊れた列は [`Unreadable`]（呼ぶ側が断る）で、panic しない。入れ子の深さは [`DEPTH`] まで、
//!   集める指摘は重さごとに [`MAX_FOUND`] まで。仕事はバイト数に比例し、指摘が無ければ確保をしない。
//! - **定義が在る欄は「読んでいる」とみなす。** 使わない欄を型に定義すると、ここでは見つからない。定義を消して
//!   `#[wire(...)]` で宣言する。

use super::xds::proto::Any;
use ftlog::warn;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fmt;

/// 断る欄を、断る側の指摘として返すか。`false` の間は警告に落とす（F-431 の U4 で消す）。試験は、切り替えた後の動きを見る。
const ENFORCE: bool = cfg!(test);

/// 入れ子の上限。prost の復号の上限（`RECURSION_LIMIT`）と同じ値。
const DEPTH: u32 = 100;

/// 1 回の走査・1 回の [`collect`] で、道つきで残す指摘の数（重さごと）。超えた分は数だけ。
pub const MAX_FOUND: usize = 64;

/// 道に写す map のキーの長さの上限。k8s の名前から作るキー（`ns[…]-policy[…]-rule[…]`）は収まる。
const MAX_KEY_BYTES: usize = 512;

/// 誤りの文に書く、読まない欄の種類の数。
const MAX_TOLD: usize = 8;

/// 警告を出して覚える数の上限（制御のスレッドごと。欄の種類と、欄でない行は別の枠）。超えた後は、新しい物を出さない。
const MAX_LOGGED: usize = 1024;

/// 読まない欄を見つけた時の重さ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// 資源を断る
    Refuse,
    /// 警告して使う
    Warn,
    /// 変換が、その欄の在るメッセージ（認可の規則の葉）だけを安全な側へ閉じる。[`Unreads::take_to_close`] で受け取って
    /// 閉じる変換が無ければ、断る欄として扱う
    Close,
}

/// 型 1 つの表（`#[derive(WireKnown)]` が作る）。
pub struct Spec {
    pub name: &'static str,
    /// 宣言の無い番号の重さ
    pub level: Level,
    /// 中を見ない（自由な形の値・`Any`）
    pub opaque: bool,
    pub fields: &'static [Field],
    /// oneof の枝（欄の番号は `fields` と同じ並びの中に在る）
    pub oneofs: &'static [&'static [Field]],
    /// 型に無い番号の扱いの宣言
    pub rules: &'static [Rule],
}

/// 型が読む欄 1 つ。
pub struct Field {
    pub tag: u32,
    pub name: &'static str,
    pub repeated: bool,
    pub kind: Kind,
}

/// 欄の中の見方。
pub enum Kind {
    /// 数・文字列・バイト列。中を見ない
    Scalar,
    /// enum の値として読む `int32`: 読める範囲（両端を含む）と、範囲の外の重さ（`None` = 型の既定）
    Values(&'static [(i32, i32)], Option<Level>),
    /// 入れ子のメッセージ（自分を含む型でも作れるように、関数で持つ）
    Message(fn() -> &'static Spec),
    /// キーが文字列の map。値がメッセージなら、その型
    Map(Option<fn() -> &'static Spec>),
}

/// 型に無い番号の扱いの宣言 1 つ。
pub struct Rule {
    pub tag: u32,
    pub name: &'static str,
    pub act: Act,
}

/// 宣言した番号が来た時の動き。
pub enum Act {
    /// 出さない（理由は `#[wire(ignore(...))]` に書く）
    Ignore,
    /// 既定値（0・空）なら出さない。ほかは、この重さで出す
    IgnoreDefault(Level),
    Report(Level),
}

/// 知っている番号の表を持つ prost のメッセージ。`#[derive(WireKnown)]` で付ける。
pub trait WireKnown {
    fn spec() -> &'static Spec;
}

/// 知っている番号の表を持つ prost の oneof。`#[derive(WireKnown)]` で付ける。
pub trait WireOneof {
    const VARIANTS: &'static [Field];
}

/// oneof の欄の `tags` と、enum の枝の番号が同じか（derive がコンパイルの時に確かめる）。
pub const fn same_tags(tags: &[u32], variants: &[Field]) -> bool {
    if tags.len() != variants.len() {
        return false;
    }
    // どちらにも同じ番号は 2 度無い（derive が断る）ので、片方の向きだけ見る
    let mut i = 0;
    while i < tags.len() {
        let mut j = 0;
        while j < variants.len() && variants[j].tag != tags[i] {
            j += 1;
        }
        if j == variants.len() {
            return false;
        }
        i += 1;
    }
    true
}

impl Spec {
    fn field(&self, tag: u32) -> Option<&'static Field> {
        let (fields, oneofs) = (self.fields, self.oneofs);
        fields
            .iter()
            .chain(oneofs.iter().copied().flatten())
            .find(|f| f.tag == tag)
    }

    fn rule(&self, tag: u32) -> Option<&'static Rule> {
        let rules = self.rules;
        rules.iter().find(|r| r.tag == tag)
    }
}

/// 歩けないバイト列。呼ぶ側は資源を断る。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreadable {
    Malformed,
    TooDeep,
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Unreadable::Malformed => "malformed protobuf",
            Unreadable::TooDeep => "nested too deeply",
        })
    }
}

/// 道の 1 段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seg {
    Field(&'static str),
    /// 繰り返しの欄の何番目か
    Index(usize),
    /// map のキー
    Key(String),
    /// 長さの上限を超えたか、文字列でないか、値が 2 つ在る項の map のキー（名前で取り分ける呼ぶ側が、別の物と取り違えない）
    LongKey,
    /// 繰り返しでない欄に 2 度目に書かれたメッセージ。prost は前の物へ混ぜるので、この下の番目は復号した値と合わない
    /// （道で取り分ける呼ぶ側が、別の物と取り違えない）
    Merged,
}

/// 読まない欄 1 つ。
#[derive(Clone)]
pub struct Unread {
    /// 走査を始めた型の名前
    pub root: &'static str,
    /// 根から、欄を含むメッセージ（か map の項）までの道
    pub path: Vec<Seg>,
    /// 欄を含む型
    pub owner: &'static Spec,
    /// map の項の中の、キーでも値でもない番号なら、その map の欄の名前
    pub entry: Option<&'static str>,
    pub tag: u32,
    /// 宣言か定義が在れば、その名前
    pub name: Option<&'static str>,
    /// enum の範囲の外の値
    pub value: Option<i32>,
    pub level: Level,
    /// 同じ種類（型と番号）の数。警告だけをまとめる（断る欄は、道ごとに別の指摘）
    pub count: usize,
}

impl Unread {
    fn same_kind(&self, o: &Unread) -> bool {
        std::ptr::eq(self.owner, o.owner) && self.tag == o.tag && self.entry == o.entry
    }

    /// 型と欄だけの短い形（`RouteAction.internal_redirect_policy (34)`）。並びの番号と map のキーを含まない
    /// （同じ種類の指摘を 1 行にまとめる鍵。外から来た文字列も含まない）。
    pub fn kind(&self) -> String {
        let mut s = self.owner.name.to_string();
        if let Some(map) = self.entry {
            s.push('.');
            s.push_str(map);
        }
        s.push('.');
        s.push_str(&self.leaf());
        s
    }

    /// 型の宣言に無い番号か、範囲の外の enum の値か。制御プレーンが veil より新しい時に出る（正しい設定でも在り得るので、
    /// 当てた版が在れば、それを残す）
    fn undeclared(&self) -> bool {
        self.name.is_none() || self.value.is_some()
    }

    fn leaf(&self) -> String {
        match (self.name, self.value) {
            (Some(n), Some(v)) => format!("{n} = {v}"),
            (Some(n), None) => format!("{n} ({})", self.tag),
            (None, _) => self.tag.to_string(),
        }
    }
}

/// 根からの道の全部（`Listener.filter_chains[3].filters[0].17`）。map のキーは 1 行に直して短く切る。
impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.root)?;
        for s in &self.path {
            match s {
                Seg::Field(n) => write!(f, ".{n}")?,
                Seg::Index(i) => write!(f, "[{i}]")?,
                Seg::Key(k) => write!(f, "[\"{}\"]", crate::config::shown(k))?,
                Seg::LongKey => f.write_str("[<long key>]")?,
                Seg::Merged => f.write_str("[<repeated>]")?,
            }
        }
        write!(f, ".{}", self.leaf())
    }
}

impl fmt::Debug for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} {self} x{}", self.level, self.count)
    }
}

/// 走査の結果。重さごとに [`MAX_FOUND`] 件まで（警告が多くても、断る欄は隠れない）。
#[derive(Clone, Debug, Default)]
pub struct Unreads {
    /// 断る欄。同じ種類でも、道ごとに 1 件
    pub refused: Vec<Unread>,
    /// `refused` に入らなかった、断る欄の数。0 でなければ、道で取り分けずに全体を断る
    pub more_refused: usize,
    /// 警告の欄。同じ種類は 1 件（道は最初の物）
    pub warned: Vec<Unread>,
    /// `warned` に入らなかった警告の数
    pub more_warned: usize,
    /// 変換が閉じる欄。同じ種類でも、道ごとに 1 件
    pub to_close: Vec<Unread>,
    /// `to_close` に入らなかった、閉じる欄の数（中身の無いメッセージの分も足す）
    pub more_to_close: usize,
    /// 変換が安全な側へ閉じた所と、その欄と、向きの文（`policy "…": Permission.uri_template (13): the rule never
    /// matches (ALLOW)`）。同じ文は 1 件
    pub closed: Vec<String>,
    /// `closed` に入らなかった文の数
    pub more_closed: usize,
    /// 当てた版が在れば、それを残すべき欄の種類（[`MAX_TOLD`] 種類まで）: 断って片付けた欄のうち、型の宣言に無い番号と
    /// 範囲の外の値。無ければ、断った所だけを閉じた版を当てる
    pub keep: Vec<String>,
    /// 変換の失敗が、資源のバイト列でなく環境（ファイル）に依る
    pub environment: bool,
}

impl Unreads {
    pub fn is_empty(&self) -> bool {
        self.refused.is_empty()
            && self.warned.is_empty()
            && self.count_to_close() == 0
            && self.closed.is_empty()
            && self.keep.is_empty()
            && !self.environment
    }

    fn count_to_close(&self) -> usize {
        self.to_close.len().saturating_add(self.more_to_close)
    }

    /// 変換が閉じる欄を取り出す: 残した指摘と、全部の数。受け取った側は、閉じた葉の数と比べる
    pub fn take_to_close(&mut self) -> (Vec<Unread>, usize) {
        let n = self.count_to_close();
        self.more_to_close = 0;
        (std::mem::take(&mut self.to_close), n)
    }

    /// 道が `at` で始まる断る欄を取り出し、道の頭から `at` を外す。断る欄が多すぎて数だけの物が在る間は、取り出さない
    /// （どこの物か分からないので、残りを見る外側が全体を断る）。
    pub fn take_under(&mut self, at: &[Seg]) -> Unreads {
        let refused = match self.more_refused {
            0 => take_under(&mut self.refused, at),
            _ => Vec::new(),
        };
        Unreads {
            refused,
            ..Default::default()
        }
    }

    /// 繰り返しの欄 `list` の中の物でない断る欄が在れば、その文（[`Self::refusal`] と同じ形）
    pub fn refusal_outside(&self, list: &'static str) -> Option<String> {
        let inside = |u: &&Unread| {
            u.path.first() == Some(&Seg::Field(list))
                && matches!(u.path.get(1), Some(Seg::Index(_)))
        };
        if self.more_refused > 0 {
            return self.refusal();
        }
        let outside = self.refused.iter().filter(|u| !inside(u));
        Unreads {
            refused: outside.cloned().collect(),
            more_to_close: self.count_to_close(),
            ..Default::default()
        }
        .refusal()
    }

    /// 断る欄を片付けた（断ったか閉じた）後に、外側へ渡す分だけにする: 断る欄は消し、[`Self::keep`] に種類を残す。
    pub fn handled(mut self) -> Unreads {
        for u in std::mem::take(&mut self.refused) {
            if u.undeclared() {
                self.keep_kind(u.kind());
            }
        }
        self.more_refused = 0;
        self.to_close = Vec::new();
        self.more_to_close = 0;
        self
    }

    /// 断る欄の全部を、[`Self::keep`] に残す（取り分けた先に、閉じた形でなく前の版が要る時）
    pub fn keep_refused(&mut self) {
        for u in std::mem::take(&mut self.refused) {
            self.keep_kind(u.kind());
        }
    }

    fn keep_kind(&mut self, kind: String) {
        if self.keep.len() < MAX_TOLD && !self.keep.contains(&kind) {
            self.keep.push(kind);
        }
    }

    /// 閉じた所の文を足す
    pub fn add_closed(&mut self, line: String) {
        if self.closed.contains(&line) {
            return;
        }
        if self.closed.len() < MAX_FOUND {
            self.closed.push(line);
        } else {
            self.more_closed = self.more_closed.saturating_add(1);
        }
    }

    /// `u` を足す。道は、残す時だけ `path` で作る。
    fn add(&mut self, mut u: Unread, path: impl FnOnce() -> Vec<Seg>) {
        let (list, more) = match u.level {
            Level::Refuse => (&mut self.refused, &mut self.more_refused),
            Level::Close => (&mut self.to_close, &mut self.more_to_close),
            Level::Warn => {
                if let Some(w) = self.warned.iter_mut().find(|w| w.same_kind(&u)) {
                    w.count = w.count.saturating_add(u.count);
                    return;
                }
                (&mut self.warned, &mut self.more_warned)
            }
        };
        if list.len() < MAX_FOUND {
            u.path = path();
            list.push(u);
        } else {
            *more = more.saturating_add(u.count);
            if u.level == Level::Refuse && u.undeclared() {
                self.keep_kind(u.kind());
            }
        }
    }

    /// 別の走査の結果を足す。
    pub fn absorb(&mut self, other: Unreads) {
        for mut u in other
            .refused
            .into_iter()
            .chain(other.warned)
            .chain(other.to_close)
        {
            let path = std::mem::take(&mut u.path);
            self.add(u, || path);
        }
        for line in other.closed {
            self.add_closed(line);
        }
        for kind in other.keep {
            self.keep_kind(kind);
        }
        self.environment |= other.environment;
        self.more_to_close = self.more_to_close.saturating_add(other.more_to_close);
        self.more_closed = self.more_closed.saturating_add(other.more_closed);
        self.more_refused = self.more_refused.saturating_add(other.more_refused);
        self.more_warned = self.more_warned.saturating_add(other.more_warned);
    }

    /// 断る欄（閉じる変換が受け取らなかった `to_close` を含む）が在れば、その文（種類ごとに 1 回・[`MAX_TOLD`] 種類まで）。
    pub fn refusal(&self) -> Option<String> {
        if self.refused.is_empty() && self.more_refused == 0 && self.count_to_close() == 0 {
            return None;
        }
        let mut told: Vec<String> = Vec::new();
        let mut rest = self.more_refused.saturating_add(self.more_to_close);
        for u in self.refused.iter().chain(&self.to_close) {
            let kind = u.kind();
            if told.contains(&kind) {
                continue;
            }
            if told.len() < MAX_TOLD {
                told.push(kind);
            } else {
                rest = rest.saturating_add(1);
            }
        }
        let more = match rest {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        Some(format!("unsupported fields: {}{more}", told.join(", ")))
    }
}

/// `list` から、道が `at` で始まる物を取り出し、道の頭から `at` を外す（[`Unreads::take_under`]）
pub fn take_under(list: &mut Vec<Unread>, at: &[Seg]) -> Vec<Unread> {
    if list.is_empty() {
        return Vec::new();
    }
    let (mut under, rest): (Vec<Unread>, Vec<Unread>) = std::mem::take(list)
        .into_iter()
        .partition(|u| u.path.starts_with(at));
    *list = rest;
    for u in &mut under {
        u.path.drain(..at.len());
    }
    under
}

/// `bytes`（`spec` の型のメッセージ 1 つ）を歩き、型が読まない欄を集める。
///
/// 使うのは、同じバイト列を prost が復号できた後。prost が受け入れる列は、ここでも読める（例外は、ワイヤの種類が違う
/// map の欄だけ。prost は map の種類を見ないので、決まりに合わない列を受け入れる。ここでは断る）。
pub fn unread(spec: &'static Spec, bytes: &[u8]) -> Result<Unreads, Unreadable> {
    let mut walk = Walk {
        root: spec.name,
        out: Unreads::default(),
    };
    if !spec.opaque {
        walk.message(spec, bytes, DEPTH, None)?;
    }
    Ok(walk.out)
}

/// 入れ子の途中の場所。スタックの上の一方向のリストで持ち、道の文字列は指摘が在った時だけ作る。
struct Place<'a> {
    up: Option<&'a Place<'a>>,
    field: &'static Field,
    /// 同じメッセージの、この欄より前のバイト列（繰り返しの何番目かを、指摘の時に数える）
    before: &'a [u8],
    /// map なら項の中身（キーを、指摘の時に取り出す）
    entry: Option<&'a [u8]>,
}

impl Place<'_> {
    fn segs(&self, out: &mut Vec<Seg>) {
        out.push(Seg::Field(self.field.name));
        if let Some(entry) = self.entry {
            out.push(map_key(entry));
        } else {
            match (self.field.repeated, count(self.before, self.field.tag)) {
                (true, n) => out.push(Seg::Index(n)),
                (false, 0) => {}
                (false, _) => out.push(Seg::Merged),
            }
        }
    }
}

fn path(at: Option<&Place<'_>>) -> Vec<Seg> {
    let up: Vec<&Place<'_>> = std::iter::successors(at, |p| p.up).collect();
    let mut out = Vec::new();
    for p in up.iter().rev() {
        p.segs(&mut out);
    }
    out
}

struct Walk {
    root: &'static str,
    out: Unreads,
}

impl Walk {
    /// メッセージ 1 つ。`left` は、あと何段入れるか（prost の `DecodeContext` と同じ数え方）。
    fn message(
        &mut self,
        spec: &'static Spec,
        bytes: &[u8],
        left: u32,
        at: Option<&Place<'_>>,
    ) -> Result<(), Unreadable> {
        let mut r = Reader { rest: bytes };
        if bytes.is_empty() && spec.level == Level::Close {
            // 中身の無い葉も、変換は読めない葉として閉じる。閉じた葉の数と合うように 1 件と数える（数えないと、その葉が、
            // 読める枝と読めない枝の両方を持つ葉の、閉じ忘れを隠す）
            self.out.more_to_close = self.out.more_to_close.saturating_add(1);
        }
        loop {
            let before = bytes
                .get(..bytes.len().saturating_sub(r.rest.len()))
                .unwrap_or_default();
            let Some((tag, raw)) = r.next(left)? else {
                return Ok(());
            };
            let Some(field) = spec.field(tag) else {
                self.unknown(spec, tag, &raw, at);
                continue;
            };
            let place = Place {
                up: at,
                field,
                before,
                entry: None,
            };
            match (&field.kind, raw) {
                // 知っている欄の group は、prost も断る
                (_, Raw::Group) => return Err(Unreadable::Malformed),
                (Kind::Scalar, _) => {}
                (Kind::Values(ranges, level), raw) => {
                    if let Some(v) = out_of_range(raw, ranges)? {
                        let level = level.unwrap_or(spec.level);
                        self.hit(spec, None, tag, Some(field.name), Some(v), level, at);
                    }
                }
                (Kind::Message(next), Raw::Len(b)) => {
                    let next = next();
                    if !next.opaque {
                        self.message(next, b, down(left)?, Some(&place))?;
                    }
                }
                (Kind::Map(value), Raw::Len(entry)) => {
                    let place = Place {
                        entry: Some(entry),
                        ..place
                    };
                    self.map_entry(spec, *value, entry, down(left)?, &place)?;
                }
                (Kind::Message(_) | Kind::Map(_), _) => return Err(Unreadable::Malformed),
            }
        }
    }

    /// map の項。1 = キー、2 = 値（既定値の項も、書き方に依らず読めている）。ほかの番号は prost が捨てる。
    fn map_entry(
        &mut self,
        spec: &'static Spec,
        value: Option<fn() -> &'static Spec>,
        entry: &[u8],
        left: u32,
        at: &Place<'_>,
    ) -> Result<(), Unreadable> {
        let mut r = Reader { rest: entry };
        while let Some((tag, raw)) = r.next(left)? {
            match (tag, value, raw) {
                (1 | 2, _, Raw::Group) => return Err(Unreadable::Malformed),
                (2, Some(next), Raw::Len(b)) => {
                    let next = next();
                    if !next.opaque {
                        self.message(next, b, down(left)?, Some(at))?;
                    }
                }
                (2, Some(_), _) => return Err(Unreadable::Malformed),
                (1 | 2, _, _) => {}
                // 型の宣言（`rules`）は型の番号の物なので、項の中の番号には当てない
                _ => {
                    let map = Some(at.field.name);
                    self.hit(spec, map, tag, None, None, spec.level, Some(at));
                }
            }
        }
        Ok(())
    }

    /// 型に無い番号。
    fn unknown(&mut self, spec: &'static Spec, tag: u32, raw: &Raw<'_>, at: Option<&Place<'_>>) {
        let (name, level) = match spec.rule(tag) {
            None => (None, spec.level),
            Some(rule) => match rule.act {
                Act::Ignore => return,
                Act::IgnoreDefault(_) if raw.is_default() => return,
                Act::IgnoreDefault(level) | Act::Report(level) => (Some(rule.name), level),
            },
        };
        self.hit(spec, None, tag, name, None, level, at);
    }

    fn hit(
        &mut self,
        owner: &'static Spec,
        entry: Option<&'static str>,
        tag: u32,
        name: Option<&'static str>,
        value: Option<i32>,
        level: Level,
        at: Option<&Place<'_>>,
    ) {
        let u = Unread {
            root: self.root,
            path: Vec::new(),
            owner,
            entry,
            tag,
            name,
            value,
            level,
            count: 1,
        };
        self.out.add(u, || path(at));
    }
}

fn down(left: u32) -> Result<u32, Unreadable> {
    left.checked_sub(1).ok_or(Unreadable::TooDeep)
}

/// enum の範囲の外の値（最初の 1 つ）。繰り返しの欄は、詰めた形（packed）でも来る。
fn out_of_range(raw: Raw<'_>, ranges: &[(i32, i32)]) -> Result<Option<i32>, Unreadable> {
    // `int32` は、下の 32 ビットを値として読む（prost と同じ）
    let bad =
        |v: u64| Some(v as i32).filter(|v| !ranges.iter().any(|(lo, hi)| (*lo..=*hi).contains(v)));
    match raw {
        Raw::Varint(v) => Ok(bad(v)),
        Raw::Len(b) => {
            let mut r = Reader { rest: b };
            while !r.rest.is_empty() {
                if let Some(v) = bad(r.varint()?) {
                    return Ok(Some(v));
                }
            }
            Ok(None)
        }
        Raw::Fixed(_) | Raw::Group => Err(Unreadable::Malformed),
    }
}

/// `before` の中の、番号 `tag` の欄の数。
fn count(before: &[u8], tag: u32) -> usize {
    let mut r = Reader { rest: before };
    let mut n = 0usize;
    while let Ok(Some((t, _))) = r.next(DEPTH) {
        n = n.saturating_add(usize::from(t == tag));
    }
    n
}

/// map の項のキー。無ければ既定値（空）、2 つ在れば後の物（prost と同じ）。値が 2 つ在れば、prost は混ぜるので名前を返さない。
fn map_key(entry: &[u8]) -> Seg {
    let mut r = Reader { rest: entry };
    let mut key: &[u8] = &[];
    let mut values = 0usize;
    while let Ok(Some((tag, raw))) = r.next(DEPTH) {
        match (tag, raw) {
            (1, Raw::Len(k)) => key = k,
            (2, _) => values += 1,
            _ => {}
        }
    }
    match std::str::from_utf8(key) {
        Ok(k) if values <= 1 && k.len() <= MAX_KEY_BYTES => Seg::Key(k.to_string()),
        _ => Seg::LongKey,
    }
}

/// 欄 1 つの値。
#[derive(Clone, Copy)]
enum Raw<'a> {
    Varint(u64),
    Fixed(&'a [u8]),
    Len(&'a [u8]),
    /// 中を読み飛ばした group（今の proto では使わない）
    Group,
}

impl Raw<'_> {
    /// 0 か空（group は、中身が在り得るので既定値とみなさない）。
    ///
    /// 空のメッセージも既定値とみなすので、`BoolValue{false}` のように「在る事」にも意味の在る欄は `ignore_default` に
    /// できない（`false` と「無い」が veil の動きで同じ欄だけに使う。例 `require_sni`）。
    fn is_default(&self) -> bool {
        match self {
            Raw::Varint(v) => *v == 0,
            Raw::Fixed(b) => b.iter().all(|x| *x == 0),
            Raw::Len(b) => b.is_empty(),
            Raw::Group => false,
        }
    }
}

const WIRE_VARINT: u8 = 0;
const WIRE_64: u8 = 1;
const WIRE_LEN: u8 = 2;
const WIRE_GROUP: u8 = 3;
const WIRE_END_GROUP: u8 = 4;
const WIRE_32: u8 = 5;

/// 欄を前から 1 つずつ取り出す。どの読み取りも、残りのバイト列を必ず短くするか、終わるか、誤りになる。
struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    /// 次の欄。`left` は group の入れ子に使う残りの段。
    fn next(&mut self, left: u32) -> Result<Option<(u32, Raw<'a>)>, Unreadable> {
        if self.rest.is_empty() {
            return Ok(None);
        }
        let (tag, wire) = self.key()?;
        Ok(Some((tag, self.value(tag, wire, left)?)))
    }

    fn key(&mut self) -> Result<(u32, u8), Unreadable> {
        let key = u32::try_from(self.varint()?).map_err(|_| Unreadable::Malformed)?;
        let tag = key >> 3;
        if tag == 0 {
            return Err(Unreadable::Malformed);
        }
        Ok((tag, (key & 7) as u8))
    }

    fn value(&mut self, tag: u32, wire: u8, left: u32) -> Result<Raw<'a>, Unreadable> {
        Ok(match wire {
            WIRE_VARINT => Raw::Varint(self.varint()?),
            WIRE_64 => Raw::Fixed(self.take(8)?),
            WIRE_LEN => {
                let n = self.varint()?;
                Raw::Len(self.take(n)?)
            }
            WIRE_GROUP => {
                self.skip_group(tag, down(left)?)?;
                Raw::Group
            }
            WIRE_32 => Raw::Fixed(self.take(4)?),
            // 始まりの無い group の終わりと、無い種類（6・7）
            _ => return Err(Unreadable::Malformed),
        })
    }

    fn skip_group(&mut self, tag: u32, left: u32) -> Result<(), Unreadable> {
        loop {
            let (t, wire) = self.key()?;
            if wire == WIRE_END_GROUP {
                return if t == tag {
                    Ok(())
                } else {
                    Err(Unreadable::Malformed)
                };
            }
            self.value(t, wire, left)?;
        }
    }

    fn varint(&mut self) -> Result<u64, Unreadable> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&b, rest) = self.rest.split_first().ok_or(Unreadable::Malformed)?;
            self.rest = rest;
            // 10 バイト目に入るのは 1 ビットだけ
            if shift == 63 && b > 1 {
                return Err(Unreadable::Malformed);
            }
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(v);
            }
        }
        Err(Unreadable::Malformed)
    }

    fn take(&mut self, n: u64) -> Result<&'a [u8], Unreadable> {
        let (a, rest) = usize::try_from(n)
            .ok()
            .and_then(|n| self.rest.split_at_checked(n))
            .ok_or(Unreadable::Malformed)?;
        self.rest = rest;
        Ok(a)
    }
}

/// `any` を型 URL `url` の `M` として復号し、読まない欄を調べる。
///
/// 型が違う・復号できない・断る欄が在る時は `Err`（呼ぶ側が、置かれた所を閉じる）。警告は、外側の [`collect`] へ入る。
pub fn decode_any<M>(any: &Any, url: &str) -> Result<M, String>
where
    M: prost::Message + Default + WireKnown,
{
    let (m, found) = decode_any_lossy::<M>(any, url)?;
    settle_found::<M>(found)?;
    Ok(m)
}

/// [`decode_any`] の、読まない欄の扱いを呼ぶ側が決める形。取り分けた後の残りは [`settle_found`] へ渡す。
pub fn decode_any_lossy<M>(any: &Any, url: &str) -> Result<(M, Unreads), String>
where
    M: prost::Message + Default + WireKnown,
{
    if any.type_url != url {
        return Err(format!(
            "expected {}, got \"{}\"",
            M::spec().name,
            crate::config::shown(&any.type_url)
        ));
    }
    decode_lossy(&any.value)
}

/// `M` を復号した時の指摘の始末: 断る欄が在れば `Err`。ほかは、外側の [`collect`] へ渡す（断った欄は、片付けた物として
/// [`Unreads::keep`] の印だけを渡す）。
pub fn settle_found<M: WireKnown>(found: Unreads) -> Result<(), String> {
    let refusal = found.refusal();
    match refusal {
        Some(text) => {
            note(found.handled());
            Err(format!("{}: {text}", M::spec().name))
        }
        None => {
            note(found);
            Ok(())
        }
    }
}

/// `bytes` を `M` として復号し、読まない欄と一緒に返す。断る欄が在っても値を返す（どう扱うかを呼ぶ側が決める所 =
/// 最上位の資源・HCM・RBAC）。[`collect`] には入れない。歩けない列は `Err`（`ENFORCE` が `false` の間は警告して、指摘なしで
/// 値を返す）。
pub fn decode_lossy<M>(bytes: &[u8]) -> Result<(M, Unreads), String>
where
    M: prost::Message + Default + WireKnown,
{
    let spec = M::spec();
    let m = M::decode(bytes).map_err(|e| format!("cannot decode {}: {e}", spec.name))?;
    let found = checked(spec.name, unread(spec, bytes), ENFORCE)?;
    Ok((m, found))
}

/// 走査の結果の扱い。歩けなかった列（map の欄のワイヤの種類が違う物だけ）は断る。`enforce` でなければ、断る欄も歩けない列も
/// 警告にする。
fn checked(
    name: &str,
    walked: Result<Unreads, Unreadable>,
    enforce: bool,
) -> Result<Unreads, String> {
    match walked {
        Ok(found) if enforce => Ok(found),
        Ok(mut found) => {
            for mut u in std::mem::take(&mut found.refused) {
                u.level = Level::Warn;
                let path = std::mem::take(&mut u.path);
                found.add(u, || path);
            }
            found.more_warned = found.more_warned.saturating_add(found.more_refused);
            found.more_refused = 0;
            found.keep = Vec::new();
            Ok(found)
        }
        Err(e) if enforce => Err(format!("cannot check {name}: {e}")),
        Err(e) => {
            tell_once(format!(
                "[mesh] cannot check {name} for unsupported fields: {e}"
            ));
            Ok(Unreads::default())
        }
    }
}

/// 今の変換の失敗が、資源のバイト列でなく環境（ファイル）に依る事を、外側の [`collect`] へ伝える。
pub fn note_environment() {
    note(Unreads {
        environment: true,
        ..Default::default()
    });
}

/// 型に定義が在って読むが、その値の指定どおりには veil が動けない欄を、断る指摘として [`note`] へ渡す（値の条件は
/// `#[wire(...)]` の宣言で表せない）。[`decode_any`] の後に呼ぶので、断るかは、最上位の資源の指摘を見る側が決める。
pub fn refuse_value<M: WireKnown>(tag: u32) {
    note_value::<M>(tag, Level::Refuse);
}

/// [`refuse_value`] の警告の側: 指定どおりには動けないが、安全上の意味が無い値。
pub fn warn_value<M: WireKnown>(tag: u32) {
    note_value::<M>(tag, Level::Warn);
}

fn note_value<M: WireKnown>(tag: u32, level: Level) {
    let owner = M::spec();
    let mut found = Unreads::default();
    let u = Unread {
        root: owner.name,
        path: Vec::new(),
        owner,
        entry: None,
        tag,
        name: owner.field(tag).map(|f| f.name),
        value: None,
        level,
        count: 1,
    };
    found.add(u, Vec::new);
    note(found);
}

/// 応答 1 つ分の読まない欄を、種類（型と欄）ごとにまとめる。変換が閉じた所の文（[`Unreads::closed`]）は、閉じた変換が
/// 自分で警告に書くので、ここには入れない。
#[derive(Default)]
pub struct Report {
    /// 種類 → (最初の資源の名前, その欄の在る資源の数)
    kinds: BTreeMap<String, (String, usize)>,
    /// 数だけが残り、名前の分からない指摘
    hidden: usize,
}

impl Report {
    /// 資源 1 つの指摘の全部を足す（資源ごとに 1 回だけ呼ぶ）。名前が無ければ空。
    pub fn add(&mut self, resource: &str, found: Unreads) {
        self.hidden = self
            .hidden
            .saturating_add(found.more_refused)
            .saturating_add(found.more_warned)
            .saturating_add(found.more_to_close);
        let kinds: HashSet<String> = found
            .refused
            .iter()
            .chain(&found.warned)
            .chain(&found.to_close)
            .map(Unread::kind)
            .collect();
        for kind in kinds {
            self.kinds
                .entry(kind)
                .and_modify(|(_, n)| *n = n.saturating_add(1))
                .or_insert_with(|| (resource.to_string(), 1));
        }
    }

    /// まだ出していない種類を、警告として書く。
    pub fn emit(self, source: &str) {
        let lines = TOLD.with(|t| t.borrow_mut().lines(source, self));
        for line in lines {
            warn!("{line}");
        }
    }
}

/// 試験: このスレッドが警告に出した種類を取り出して、忘れる。
#[cfg(test)]
pub(crate) fn take_told() -> std::collections::BTreeSet<String> {
    TOLD.with(|t| {
        let told = std::mem::take(&mut *t.borrow_mut());
        told.seen.into_iter().chain(told.seen_lines).collect()
    })
}

/// 欄でない読み飛ばし（型の違う `Any` など）の警告。同じ行は 2 度出さない。
pub fn tell_once(line: String) {
    if let Some(line) = TOLD.with(|t| t.borrow_mut().once(&line)) {
        warn!("{line}");
    }
}

/// 出した種類。同じ種類は 2 度出さない。
#[derive(Default)]
pub struct Told {
    seen: HashSet<String>,
    /// 欄でない行。行には外からの文字列（型 URL）が入るので、枠を欄の種類と分ける
    seen_lines: HashSet<String>,
    hidden: bool,
    full: bool,
    lines_full: bool,
}

impl Told {
    /// まだ出していない `line` なら、書く行を返して覚える。枠が尽きた最初の 1 回は、以後は出さないという行を返す。
    pub fn once(&mut self, line: &str) -> Option<String> {
        if self.seen_lines.contains(line) {
            return None;
        }
        if self.seen_lines.len() >= MAX_LOGGED {
            return (!std::mem::replace(&mut self.lines_full, true)).then(|| {
                format!(
                    "[mesh] more than {MAX_LOGGED} distinct warnings; further ones are not logged"
                )
            });
        }
        self.seen_lines.insert(line.to_string());
        Some(line.to_string())
    }

    /// `report` のうち、まだ出していない分の行。
    pub fn lines(&mut self, source: &str, report: Report) -> Vec<String> {
        let mut out = Vec::new();
        for (kind, (resource, n)) in report.kinds {
            if self.seen.contains(&kind) {
                continue;
            }
            if self.seen.len() >= MAX_LOGGED {
                if !self.full {
                    self.full = true;
                    out.push(format!(
                        "{source} more than {MAX_LOGGED} kinds of unsupported fields; further ones are not logged"
                    ));
                }
                break;
            }
            let mut line = format!("{source} ignoring unsupported field {kind}");
            if !resource.is_empty() {
                line.push_str(&format!(" in \"{}\"", crate::config::shown(&resource)));
            }
            if n > 1 {
                line.push_str(&format!(" and {} more", n - 1));
            }
            if kind.ends_with(".watched_directory (5)") || kind.ends_with(".watched_directory (7)")
            {
                line.push_str(
                    ": veil does not watch that directory; changed files are read again on a new SDS response or a restart",
                );
            }
            out.push(line);
            self.seen.insert(kind);
        }
        if report.hidden > 0 && !self.hidden {
            self.hidden = true;
            out.push(format!(
                "{source} a resource has more unsupported fields than are listed ({} not named)",
                report.hidden
            ));
        }
        out
    }
}

thread_local! {
    /// [`collect`] の間に見つかった、読まない欄（制御のスレッドだけ）
    static FOUND: RefCell<Option<Unreads>> = const { RefCell::new(None) };
    /// このスレッドが警告に出した種類
    static TOLD: RefCell<Told> = RefCell::new(Told::default());
}

/// 見つけた欄を、外側の [`collect`] へ渡す。外側が無ければ、黙って落とさずにその場で警告する。
pub fn note(found: Unreads) {
    if found.is_empty() {
        return;
    }
    let left = FOUND.with(|c| match c.borrow_mut().as_mut() {
        Some(all) => {
            all.absorb(found);
            None
        }
        None => Some(found),
    });
    if let Some(found) = left {
        let mut report = Report::default();
        report.add("", found);
        report.emit("[mesh]");
    }
}

/// `f`（資源 1 つの変換）の間に [`decode_any`] が見つけた欄を集める。
pub fn collect<T>(f: impl FnOnce() -> T) -> (T, Unreads) {
    let prev = FOUND.with(|c| c.replace(Some(Unreads::default())));
    let out = f();
    let found = FOUND.with(|c| c.replace(prev)).unwrap_or_default();
    (out, found)
}

/// `M` の表が、prost の復号が知っている番号・種類と同じ事を確かめる（1〜`up_to` の番号と、宣言した番号の全部）。
///
/// 知っている欄は種類の違う値を断り、知らない欄はどの種類でも読み飛ばされる、という prost の動きで見分ける。
#[cfg(test)]
pub(crate) fn assert_matches_prost<M>(up_to: u32)
where
    M: prost::Message + Default + WireKnown,
{
    use prost::encoding::{encode_key, WireType};
    let accepts = |tag: u32, wire: WireType, value: &[u8]| {
        let mut b = Vec::new();
        encode_key(tag, wire, &mut b);
        b.extend_from_slice(value);
        M::decode(&b[..]).is_ok()
    };
    let spec = M::spec();
    let declared = spec.rules.iter().map(|r| r.tag);
    for tag in (1..=up_to).chain(declared) {
        let skipped = accepts(tag, WireType::Varint, &[0])
            && accepts(tag, WireType::SixtyFourBit, &[0; 8])
            && accepts(tag, WireType::LengthDelimited, &[0])
            && accepts(tag, WireType::ThirtyTwoBit, &[0; 4]);
        let field = spec.field(tag);
        assert_eq!(field.is_some(), !skipped, "{}.{tag}", spec.name);
        assert!(
            field.is_none() || spec.rule(tag).is_none(),
            "{}.{tag} is both defined and declared",
            spec.name
        );
        // 中身が「番号 0 の欄」の列は、メッセージと map の項だけが断る
        let nested = accepts(tag, WireType::LengthDelimited, &[0])
            && !accepts(tag, WireType::LengthDelimited, &[1, 0]);
        if let Some(f) = field {
            assert_eq!(
                matches!(f.kind, Kind::Message(_) | Kind::Map(_)),
                nested,
                "{}.{} is not the kind that prost reads",
                spec.name,
                f.name
            );
        }
    }
}

#[cfg(test)]
mod tests;

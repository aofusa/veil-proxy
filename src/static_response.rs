//! 静的配信（`type = "File"`・`mode = "memory"`）の応答の決め方（HTTP/1.1・HTTP/2・HTTP/3 で共有）
//!
//! 以前は 3 つのプロトコルがそれぞれ応答を組み立てており、HEAD に本文を付ける（B-266）・HTTP/1.1 だけ圧縮しない
//! （B-269）・HTTP/1.1 だけ Range に応える（F-286）・どこも `ETag` を返さない（F-287）と、同じ設定で挙動が違った。
//! ここでは「どの応答を返すか」（[`plan`]）と「どのヘッダを付けるか」（[`emit_headers`]）だけを決め、
//! 送り方（`sendfile`・HTTP/2 の DATA・HTTP/3 のストリーム）は各プロトコルに任せる。
//!
//! 要求ごとの経路は確保しない: 検証子（`ETag`・`Last-Modified`）はファイル情報のキャッシュを作るときに
//! 1 回だけ組み立てた `Bytes` を参照カウントで渡し、要求ヘッダは借用のまま見る。

use bytes::Bytes;
use std::io::Write as _;
use std::time::SystemTime;

use crate::config::{AcceptedEncoding, CompressionConfig};

/// 応答の検証子（RFC 9110 §8.8）。ファイル情報・memory の内容を作るときに 1 回だけ組み立てる。
#[derive(Clone, Debug)]
pub struct Validators {
    /// 強い ETag（引用符付き。nginx と同じ `"<mtime の 16 進>-<大きさの 16 進>"`）
    pub etag: Bytes,
    /// 圧縮した表現の弱い ETag（`W/"…-zstd"`・`-br`・`-gzip`・`-deflate` の順）。表現が違うので強い ETag は使えず、
    /// 方式ごとに変える（共有キャッシュが方式を取り違えない。B-304）
    pub weak_etags: [Bytes; 4],
    /// `Last-Modified`（IMF-fixdate）。更新時刻が分からなければ空
    pub last_modified: Bytes,
    /// 更新時刻（UNIX 秒）。`If-Modified-Since` の比較に使う
    pub mtime_secs: Option<u64>,
    /// `content-type` の値（HTTP/2・HTTP/3 で要求ごとに複製しない）
    pub content_type: Bytes,
    /// 全体の長さの 10 進（200 の `content-length`。同上）
    pub full_length: Bytes,
    /// 事前圧縮した兄弟ファイルの表現なら、その方式（`content-encoding` を付ける。F-294）
    pub content_encoding: Option<AcceptedEncoding>,
}

impl Validators {
    /// ファイルの大きさと更新時刻から作る。
    pub fn for_file(size: u64, modified: Option<SystemTime>, mime: &str) -> Self {
        let mtime_secs = modified
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        Self::build(
            |out| {
                let _ = write!(out, "{:x}-{:x}", mtime_secs.unwrap_or(0), size);
            },
            mtime_secs,
            mime,
            size,
        )
    }

    /// ファイル情報のキャッシュに載せる形（`Arc`）で作る。
    ///
    /// open_file_cache の無いルートは要求ごとに（offload のスレッドで）ここを通るので、スレッドごとの小さな表で
    /// 同じ大きさ・更新時刻・型の検証子を使い回す（参照カウントだけ。表に無ければ作る）。表は 1 組に 2 つ置くので、
    /// 2 つのファイルを交互に求めても（元のファイルと事前圧縮の兄弟）、同じ組に当たっていても追い出し合わない（B-968）。
    pub fn shared_for_file(
        size: u64,
        modified: Option<SystemTime>,
        mime: &str,
    ) -> std::sync::Arc<Self> {
        let mtime_secs = modified
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        let key = (size, mtime_secs);
        let index = validator_set(size, mtime_secs, mime);
        VALIDATOR_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            let set = &mut c[index];
            for (k, v) in set.iter().flatten() {
                if *k == key && &v.content_type[..] == mime.as_bytes() {
                    return v.clone();
                }
            }
            let v = std::sync::Arc::new(Self::for_file(size, modified, mime));
            // 新しく作ったものを 1 つ目に置き、1 つ目だったものを 2 つ目へ下げる（2 つ目だったものを捨てる）
            set[1] = set[0].replace((key, v.clone()));
            v
        })
    }

    /// memory の内容から作る（設定のロード時に 1 回）。内容のハッシュを ETag にする（再読み込みで内容が
    /// 変わらなければ同じ ETag のまま）。
    pub fn for_memory(body: &[u8], modified: Option<SystemTime>, mime: &str) -> Self {
        let mtime_secs = modified
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        let h = fnv1a(body);
        Self::build(
            |out| {
                let _ = write!(out, "m{:x}-{:x}", h, body.len());
            },
            mtime_secs,
            mime,
            body.len() as u64,
        )
    }

    /// 値をすべて 1 つのバッファに書き、`slice` で切り分ける。open_file_cache が無いルートでは要求ごとに作るので、
    /// 確保はバッファ・`Bytes` の共有部分・呼び出し側の `Arc` だけにする（値ごとに `String` を作らない）。
    fn build<F>(write_tag: F, mtime_secs: Option<u64>, mime: &str, size: u64) -> Self
    where
        F: Fn(&mut Vec<u8>),
    {
        // content-type + 長さ（最大 20）+ 強い ETag（最大 36）+ 弱い ETag 4 つ（各 最大 2 + 36 + 8）+ IMF-fixdate（29）
        let mut buf: Vec<u8> = Vec::with_capacity(mime.len() + 20 + 36 + 4 * 46 + 29);
        buf.extend_from_slice(mime.as_bytes());
        let ct_end = buf.len();
        buf.extend_from_slice(itoa::Buffer::new().format(size).as_bytes());
        let len_end = buf.len();
        buf.push(b'"');
        write_tag(&mut buf);
        buf.push(b'"');
        let etag_end = buf.len();
        let mut weak = [(0usize, 0usize); 4];
        for (i, suffix) in [&b"-zstd"[..], b"-br", b"-gzip", b"-deflate"]
            .iter()
            .enumerate()
        {
            let start = buf.len();
            buf.extend_from_slice(b"W/\"");
            write_tag(&mut buf);
            buf.extend_from_slice(suffix);
            buf.push(b'"');
            weak[i] = (start, buf.len());
        }
        let weak_end = buf.len();
        if let Some(s) = mtime_secs {
            write_http_date(&mut buf, s);
        }
        let buf = Bytes::from(buf);
        Self {
            content_type: buf.slice(..ct_end),
            full_length: buf.slice(ct_end..len_end),
            etag: buf.slice(len_end..etag_end),
            weak_etags: weak.map(|(a, b)| buf.slice(a..b)),
            last_modified: buf.slice(weak_end..),
            mtime_secs,
            content_encoding: None,
        }
    }

    /// 事前圧縮した兄弟ファイル（F-294）。ETag は兄弟の更新時刻・大きさと方式の強い ETag
    /// （`"<mtime>-<size>-br"`）、`Last-Modified`・`If-Modified-Since` は元のファイルの更新時刻、型は元のファイルの型。
    pub fn for_sibling(
        size: u64,
        modified: Option<SystemTime>,
        original_mtime_secs: Option<u64>,
        mime: &str,
        encoding: AcceptedEncoding,
    ) -> Self {
        let sib_secs = modified
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let suffix = encoding.as_header_value();
        let mut v = Self::build(
            |out| {
                let _ = write!(out, "{:x}-{:x}-", sib_secs, size);
                out.extend_from_slice(suffix);
            },
            original_mtime_secs,
            mime,
            size,
        );
        v.content_encoding = Some(encoding);
        v
    }

    /// memory の兄弟（F-294）。内容のハッシュと方式の強い ETag
    pub fn for_memory_sibling(
        body: &[u8],
        original_mtime_secs: Option<u64>,
        mime: &str,
        encoding: AcceptedEncoding,
    ) -> Self {
        let h = fnv1a(body);
        let suffix = encoding.as_header_value();
        let mut v = Self::build(
            |out| {
                let _ = write!(out, "m{:x}-{:x}-", h, body.len());
                out.extend_from_slice(suffix);
            },
            original_mtime_secs,
            mime,
            body.len() as u64,
        );
        v.content_encoding = Some(encoding);
        v
    }

    /// 表現（圧縮の方式。`None` は圧縮しない）の ETag
    pub fn etag_for(&self, encoding: Option<AcceptedEncoding>) -> &Bytes {
        match encoding {
            Some(AcceptedEncoding::Zstd) => &self.weak_etags[0],
            Some(AcceptedEncoding::Brotli) => &self.weak_etags[1],
            Some(AcceptedEncoding::Gzip) => &self.weak_etags[2],
            Some(AcceptedEncoding::Deflate) => &self.weak_etags[3],
            Some(AcceptedEncoding::Identity) | None => &self.etag,
        }
    }
}

/// 通常のファイルを読む（設定のロード時。F-294）。開いた fd で種類を確かめる（FIFO で止まらないよう
/// unix では `O_NONBLOCK` で開く）。FreeBSD の capability mode 中（リロード）は登録済みルートの dirfd 相対で開く。
/// 開けない・通常のファイルでない・読めないときは `Ok(None)`。クライアントへ返すファイルなので
/// `config::open_served_file` で開き、ルートが VDS のスナップショットから来る読み込みで Landlock の許可の外なら誤り
/// （B-657。`what` はその文のファイルの呼び方）
fn read_regular_file(
    path: &std::path::Path,
    what: &dyn Fn() -> String,
) -> std::io::Result<Option<(Vec<u8>, std::fs::Metadata)>> {
    use std::io::Read;
    let open = || match crate::config::open_served_file(path, true, what) {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.outside => Err(e.error),
        Err(_) => Ok(None),
    };
    #[cfg(target_os = "freebsd")]
    let opened = match crate::security::capsicum::open_static_ro(path) {
        Some(f) => f.ok(),
        None => open()?,
    };
    #[cfg(not(target_os = "freebsd"))]
    let opened = open()?;
    let Some(mut f) = opened else {
        return Ok(None);
    };
    let Ok(meta) = f.metadata() else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let mut v = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    if f.read_to_end(&mut v).is_err() {
        return Ok(None);
    }
    Ok(Some((v, meta)))
}

/// 圧縮しない設定（事前圧縮した兄弟を返すときに `plan` へ渡す。F-294）
pub fn no_compression() -> &'static CompressionConfig {
    static NONE: std::sync::OnceLock<CompressionConfig> = std::sync::OnceLock::new();
    NONE.get_or_init(CompressionConfig::default)
}

/// 内容のハッシュ（FNV-1a。memory の ETag 用。ロード時だけ）
fn fnv1a(body: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in body {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// [`Validators::shared_for_file`] のスレッドごとの表の組の数（2 のべき）の指数。1 組に 2 つ置くので、表は 512 個
/// （16 KiB）。検証子そのもの（1 つ 600 バイトほど）は、使ったファイルの分だけスレッドごとに持つ
const VALIDATOR_SET_BITS: u32 = 8;

type ValidatorSlot = Option<((u64, Option<u64>), std::sync::Arc<Validators>)>;

/// 表の 1 組
type ValidatorSet = [ValidatorSlot; 2];

/// 鍵（大きさ・更新時刻・型）の置き場の組の番号。鍵のどの部分も番号に効くようにする（B-968: 大きさと更新時刻を排他的論理和
/// して下位ビットを取っていた形は、更新時刻が効かず、大きさが 64 の倍数だけ違うファイルが追い出し合った）。掛け算の積の
/// 上位ビットは、掛ける前の値のそれより下の全部のビットで決まる。型は長さだけを混ぜる（文字列は読まない。長さの違う型は
/// 必ず違う組になり、同じ長さの型は 1 組の 2 つに置ける）
#[inline]
fn validator_set(size: u64, mtime_secs: Option<u64>, mime: &str) -> usize {
    let key = size ^ mtime_secs.unwrap_or(0).rotate_left(32) ^ ((mime.len() as u64) << 56);
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - VALIDATOR_SET_BITS)) as usize
}

thread_local! {
    static VALIDATOR_CACHE: std::cell::RefCell<[ValidatorSet; 1 << VALIDATOR_SET_BITS]> =
        const { std::cell::RefCell::new([const { [None, None] }; 1 << VALIDATOR_SET_BITS]) };
    static MIME_INTERN: std::cell::RefCell<Vec<std::sync::Arc<str>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// MIME の型の文字列を共有の `Arc<str>` にする（スレッドごとに型 1 つにつき 1 回だけ確保する）。
/// ファイル情報を要求ごとに作る経路（open_file_cache の無いルート）で型の文字列を毎回確保しない。
pub fn intern_mime(mime: &str) -> std::sync::Arc<str> {
    // 型の種類は少ない（配信するファイルの拡張子の数）。上限を超えたら表に置かずに作る
    const MAX: usize = 64;
    MIME_INTERN.with(|t| {
        let mut t = t.borrow_mut();
        if let Some(m) = t.iter().find(|m| &***m == mime) {
            return m.clone();
        }
        let m: std::sync::Arc<str> = mime.into();
        if t.len() < MAX {
            t.push(m.clone());
        }
        m
    })
}

/// `mode = "memory"` の内容（設定のロード時に読む。B-266・F-286・F-287）
pub struct MemoryContent {
    pub body: Bytes,
    pub validators: Validators,
    /// 圧縮した本体と、そのときのレベル（方式ごとに 2 つ。初回に作る）。同じ内容を使うレベルは、ルートのものと HTTP/3 の設定の
    /// ものの 2 つまで（B-303。B-903: 以前は 1 つだけ持ち、違うレベルの要求は毎回圧縮して、送り終えるまで別の写しを持った）
    compressed: [once_cell::sync::OnceCell<(i32, Bytes)>; 8],
    /// 事前圧縮した兄弟（br・gzip・zstd の順。ロード時に読む。F-294）
    siblings: [Option<MemorySibling>; 3],
    /// 事前圧縮の兄弟を使うルート（`Vary` を常に付ける）
    precompressed: crate::config::Precompressed,
}

/// `mode = "memory"` の事前圧縮した兄弟（F-294）
pub struct MemorySibling {
    pub body: Bytes,
    pub validators: Validators,
}

impl MemoryContent {
    pub fn new(data: Vec<u8>, modified: Option<SystemTime>, mime: &str) -> Self {
        let validators = Validators::for_memory(&data, modified, mime);
        Self {
            body: Bytes::from(data),
            validators,
            compressed: Default::default(),
            siblings: Default::default(),
            precompressed: crate::config::Precompressed::default(),
        }
    }

    /// 事前圧縮した兄弟（`path` + `.br` 等）を読む（設定のロード時。F-294）。元のファイルより古い兄弟・通常の
    /// ファイルでない兄弟・開けない兄弟は使わない（古い内容を返さない）。誤りは、ルートが VDS のスナップショットから来る
    /// 読み込みで兄弟が Landlock の許可の外にあるときだけ（B-657。`config::open_served_file`）
    pub fn load_precompressed(
        &mut self,
        pre: crate::config::Precompressed,
        path: &std::path::Path,
        modified: Option<SystemTime>,
    ) -> std::io::Result<()> {
        self.precompressed = pre;
        let mime = std::str::from_utf8(&self.validators.content_type)
            .unwrap_or("application/octet-stream")
            .to_owned();
        for enc in pre.iter() {
            let (Some(ext), Some(slot)) = (
                crate::config::Precompressed::extension(enc),
                crate::config::Precompressed::slot(enc),
            ) else {
                continue;
            };
            let mut sib = path.as_os_str().to_owned();
            sib.push(ext);
            let sib = std::path::PathBuf::from(sib);
            let what = || {
                format!(
                    "the precompressed file {} of the memory file {}",
                    sib.display(),
                    path.display()
                )
            };
            let Some((data, meta)) = read_regular_file(&sib, &what)? else {
                continue;
            };
            let sib_mtime = meta.modified().ok();
            if let (Some(o), Some(s)) = (modified, sib_mtime) {
                if s < o {
                    // B-806: パスは VDS のスナップショット由来にもなる
                    ftlog::warn!(
                        "Ignoring precompressed file older than the original: {}",
                        crate::config::load_text(&sib.display().to_string())
                    );
                    continue;
                }
            }
            let validators =
                Validators::for_memory_sibling(&data, self.validators.mtime_secs, &mime, enc);
            self.siblings[slot] = Some(MemorySibling {
                body: Bytes::from(data),
                validators,
            });
        }
        Ok(())
    }

    /// 事前圧縮の兄弟を使うルートか
    #[inline]
    pub fn uses_precompressed(&self) -> bool {
        !self.precompressed.is_empty()
    }

    /// この要求に返す事前圧縮の兄弟（無ければ None。F-294）
    pub fn select_sibling(
        &self,
        accept_encoding: Option<&[u8]>,
        compression: &CompressionConfig,
    ) -> Option<&MemorySibling> {
        if self.precompressed.is_empty() {
            return None;
        }
        let mime = std::str::from_utf8(&self.validators.content_type).unwrap_or("");
        precompressed_candidates(
            accept_encoding,
            self.precompressed,
            compression,
            mime,
            self.len(),
        )
        .into_iter()
        .map_while(|e| e)
        .find_map(|e| crate::config::Precompressed::slot(e).and_then(|i| self.siblings[i].as_ref()))
    }

    #[inline]
    pub fn len(&self) -> u64 {
        self.body.len() as u64
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
    }

    /// `encoding` で圧縮した本体（初回だけ圧縮し、以後は参照カウントだけ）。`None` は圧縮器の失敗（覚えない）
    // B-1235: `OnceLock` は失敗を覚えずに初期化できないので `OnceCell::get_or_try_init` を使う
    pub fn compressed(
        &self,
        encoding: AcceptedEncoding,
        compression: &CompressionConfig,
    ) -> Option<Bytes> {
        let slot = match encoding {
            AcceptedEncoding::Zstd => 0,
            AcceptedEncoding::Brotli => 1,
            AcceptedEncoding::Gzip => 2,
            AcceptedEncoding::Deflate => 3,
            AcceptedEncoding::Identity => return Some(self.body.clone()),
        };
        let level = crate::cache::compressed::compression_level(encoding, compression);
        let compress = || compress_body(&self.body, encoding, compression).map(Bytes::from);
        for slot in [slot, slot + 4] {
            let (cached_level, body) = self.compressed[slot]
                .get_or_try_init(|| compress().map(|body| (level, body)).ok_or(()))
                .ok()?;
            if *cached_level == level {
                return Some(body.clone());
            }
        }
        // 3 つ目のレベルは無い
        compress()
    }

    /// `plan` の本文（206 は切り出し、圧縮は圧縮した全体。304・416 は空）。圧縮器が失敗したら、`plan` を圧縮しない全体の応答に
    /// 直して、元の本体を返す（ヘッダは直した `plan` から作る）
    pub fn body_for(&self, plan: &mut Plan, compression: &CompressionConfig) -> Bytes {
        match *plan {
            Plan::Full {
                encoding: Some(enc),
            } => self.compressed(enc, compression).unwrap_or_else(|| {
                *plan = Plan::Full { encoding: None };
                self.body.clone()
            }),
            Plan::Full { encoding: None } => self.body.clone(),
            Plan::Partial { start, end } => self.body.slice(start as usize..=end as usize),
            Plan::NotModified { .. } | Plan::Unsatisfiable => Bytes::new(),
        }
    }
}

/// 圧縮しない表現の `plan` の本文（206 は切り出し。304・416 は空。参照カウントだけ）
pub fn slice_for_plan(body: &Bytes, plan: &Plan) -> Bytes {
    match *plan {
        Plan::Full { .. } => body.clone(),
        Plan::Partial { start, end } => body.slice(start as usize..=end as usize),
        Plan::NotModified { .. } | Plan::Unsatisfiable => Bytes::new(),
    }
}

/// 静的配信が見る要求ヘッダ（借用。走査は 1 回）
#[derive(Clone, Copy, Debug)]
pub struct StaticRequest<'a> {
    /// HEAD（本文を送らない）
    pub head: bool,
    pub range: Option<&'a [u8]>,
    pub if_range: Option<&'a [u8]>,
    pub if_none_match: Option<&'a [u8]>,
    pub if_modified_since: Option<&'a [u8]>,
    /// `Accept-Encoding` の生の値（圧縮が有効なルートでだけ解釈する。解釈は小文字化で確保するため）
    pub accept_encoding: Option<&'a [u8]>,
}

impl<'a> StaticRequest<'a> {
    /// 要求のメソッドとヘッダから作る。
    pub fn from_headers<I>(method: &[u8], headers: I) -> Self
    where
        I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    {
        let mut r = StaticRequest {
            // B-417: メソッドは大文字小文字を区別する（`head` を HEAD と見て本文を省くと、区別する前段は本文を待ち続ける）
            head: method == b"HEAD",
            range: None,
            if_range: None,
            if_none_match: None,
            if_modified_since: None,
            accept_encoding: None,
        };
        for (n, v) in headers {
            // 名前の長さで先に振り分ける（ほとんどのヘッダは比較 1 回で外れる）
            match n.len() {
                5 if n.eq_ignore_ascii_case(b"range") => r.range = Some(v),
                8 if n.eq_ignore_ascii_case(b"if-range") => r.if_range = Some(v),
                13 if n.eq_ignore_ascii_case(b"if-none-match") => r.if_none_match = Some(v),
                15 if n.eq_ignore_ascii_case(b"accept-encoding") => r.accept_encoding = Some(v),
                17 if n.eq_ignore_ascii_case(b"if-modified-since") => r.if_modified_since = Some(v),
                _ => {}
            }
        }
        r
    }

    /// 200 で全体を送ることになりそうか（HTTP/2・HTTP/3 が、ファイルを開く前に要求だけから見込む。B-936）。`pre`・
    /// `compression` はルートの事前圧縮とその場の圧縮の設定、`rel` は開くファイルの名前。
    ///
    /// 応答そのものは開いた後に [`plan`] が決めるので、外れても読む順が変わるだけ
    // B-970: 事前圧縮の無いルートは、要求の見出しの有無の確かめだけで決まる。呼び出し側の「丸ごと読む条件」へ必ず展開し、
    // 兄弟の方式を決める部分（大きい）は展開させない
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[inline(always)]
    pub fn body_need(
        &self,
        pre: crate::config::Precompressed,
        compression: &CompressionConfig,
        rel: &str,
    ) -> BodyNeed {
        if self.head
            || self.range.is_some()
            || self.if_none_match.is_some()
            || self.if_modified_since.is_some()
        {
            return BodyNeed::Unlikely;
        }
        match self.accept_encoding.filter(|_| !pre.is_empty()) {
            Some(ae) => sibling_need(ae, pre, compression, rel),
            None => BodyNeed::Likely,
        }
    }
}

/// [`StaticRequest::body_need`] の、事前圧縮のあるルートで `Accept-Encoding` を持つ要求の部分
#[cfg(any(feature = "http2", feature = "http3"))]
#[inline(never)]
fn sibling_need(
    accept_encoding: &[u8],
    pre: crate::config::Precompressed,
    compression: &CompressionConfig,
    rel: &str,
) -> BodyNeed {
    let client = crate::config::ClientAccept::parse(accept_encoding);
    let mut siblings = order_candidates(client, pre, 0);
    // B-948: その場の圧縮の方が好まれる方式の兄弟は、有っても使わないので開かない。q に差のある要求だけで見る（型を引くのは
    // その時だけ）。大きさは、見込みを使う一番小さいもの（64 KiB の次）で見る: それで圧縮するなら、256 KiB まで必ず圧縮する。
    // `min_size` がそれより大きい設定では外さず、見つけた後の比べ（`precompressed::accept_found`）に任せる
    if compression.enabled && siblings.iter().flatten().any(|&e| client.q(e) < 1000) {
        // 応答の型（`FileEntry` の `mime_type`）と同じ決め方
        let mime = mime_guess::from_path(rel)
            .first_raw()
            .unwrap_or("application/octet-stream");
        let smallest = crate::pool::BUF_SIZE as u64 + 1;
        let fly_q = on_the_fly_q(client, compression, mime, smallest);
        siblings = order_candidates(client, pre, fly_q);
    }
    if siblings[0].is_some() {
        BodyNeed::UnlessSibling(siblings)
    } else {
        BodyNeed::Likely
    }
}

/// 静的ファイルの全体を、開くのと同じ仕事の中で読んでおくか（[`StaticRequest::body_need`]）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyNeed {
    /// 要らないかもしれない（HEAD・範囲つき・条件つき）
    Unlikely,
    /// 要りそう
    Likely,
    /// 事前圧縮の兄弟（クライアントが受ける方式を、試す順に）が無ければ要りそう。有ればその兄弟が要る（B-948）
    UnlessSibling([Option<AcceptedEncoding>; 3]),
}

/// 返す応答の種類
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// 304（本文なし）。`encoding` は 200 なら返したはずの表現（その ETag を返す。B-304）
    NotModified { encoding: Option<AcceptedEncoding> },
    /// 416（`Content-Range: bytes */<size>`）
    Unsatisfiable,
    /// 206（`start..=end`）
    Partial { start: u64, end: u64 },
    /// 200。`encoding` があればその方式で圧縮した全体を返す
    Full { encoding: Option<AcceptedEncoding> },
}

impl Plan {
    /// ステータスコード
    #[inline]
    pub fn status(&self) -> u16 {
        match self {
            Plan::NotModified { .. } => 304,
            Plan::Unsatisfiable => 416,
            Plan::Partial { .. } => 206,
            Plan::Full { .. } => 200,
        }
    }
}

/// その場で圧縮する静的ファイルの大きさの上限（B-283）。圧縮には全体を読み込むので、これより大きいファイルは
/// 圧縮せず（`sendfile` のまま）送る（並行する要求ごとに大きいファイルを読み込み・圧縮させない）
pub const MAX_STATIC_COMPRESS_SIZE: u64 = 8 * 1024 * 1024;

/// 返す応答を決める（RFC 9110 §13.2.2 の順: `If-None-Match` → `If-Modified-Since` → `Range`/`If-Range`）。
///
/// 先に返す表現（圧縮の方式）を決め、その表現の検証子で条件付き要求を評価する（304 は 200 で送ったはずの ETag を
/// 返す。以前は圧縮した 200 が弱い ETag、304 が強い ETag で食い違っていた。B-304）。
/// 圧縮する応答には Range を当てない（nginx の gzip と同じ。表現ごとの範囲を持たない）。
pub fn plan(
    req: &StaticRequest<'_>,
    size: u64,
    mime: &str,
    validators: Option<&Validators>,
    compression: &CompressionConfig,
) -> Plan {
    let encoding = match req.accept_encoding {
        Some(ae) if compression.enabled && size <= MAX_STATIC_COMPRESS_SIZE => compression
            // 静的配信は自分がオリジンで、ここで決めるのは 200 の表現の形（上流のヘッダは無い）
            .should_compress(
                crate::config::ClientAccept::parse(ae),
                Some(mime.as_bytes()),
                usize::try_from(size).ok(),
                None,
                200,
                [],
            ),
        _ => None,
    };
    if let Some(v) = validators {
        if let Some(inm) = req.if_none_match {
            if etag_list_matches_weak(inm, v.etag_for(encoding)) {
                return Plan::NotModified { encoding };
            }
        } else if let (Some(ims), Some(mtime)) = (req.if_modified_since, v.mtime_secs) {
            if parse_http_date(ims).is_some_and(|t| mtime <= t) {
                return Plan::NotModified { encoding };
            }
        }
    }

    if encoding.is_some() {
        return Plan::Full { encoding };
    }

    if let Some(range) = req.range {
        if if_range_allows(req.if_range, validators) {
            if let Some(parsed) = crate::http_utils::parse_range_header(range) {
                if let Some(first) = parsed.ranges.first() {
                    return match crate::http_utils::normalize_range(first, size) {
                        Some((start, end)) => Plan::Partial { start, end },
                        None => Plan::Unsatisfiable,
                    };
                }
            }
        }
    }
    Plan::Full { encoding: None }
}

/// `If-Range` が無いか、検証子と一致するか（強い比較。日付は `Last-Modified` と完全一致）
fn if_range_allows(if_range: Option<&[u8]>, validators: Option<&Validators>) -> bool {
    let Some(ir) = if_range else {
        return true;
    };
    let Some(v) = validators else {
        return false;
    };
    let ir = trim_ows(ir);
    if ir.first() == Some(&b'"') {
        return ir == &v.etag[..];
    }
    !v.last_modified.is_empty() && ir == &v.last_modified[..]
}

/// `If-None-Match` の値のどれかが `etag` と弱い比較で一致するか（`*` は常に一致）
fn etag_list_matches_weak(list: &[u8], etag: &[u8]) -> bool {
    let opaque = |t: &[u8]| -> Option<usize> {
        // `W/` を外した引用符付きの部分の位置
        let t = trim_ows(t);
        let off = if t.len() >= 2 && t[..2].eq_ignore_ascii_case(b"W/") {
            2
        } else {
            0
        };
        (t.len() >= off + 2 && t[off] == b'"' && t[t.len() - 1] == b'"').then_some(off)
    };
    let Some(eoff) = opaque(etag) else {
        return false;
    };
    let ours = &trim_ows(etag)[eoff..];
    for item in list.split(|&b| b == b',') {
        let item = trim_ows(item);
        if item == b"*" {
            return true;
        }
        if let Some(off) = opaque(item) {
            if &item[off..] == ours {
                return true;
            }
        }
    }
    false
}

#[inline]
fn trim_ows(v: &[u8]) -> &[u8] {
    let start = v
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(v.len());
    let end = v
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |i| i + 1);
    &v[start..end]
}

/// 事前圧縮した兄弟を試す順（F-294）。クライアントの q が高い順（同点は設定の順）で、その場の圧縮の方が q が
/// 厳密に高い方式は除く（その場の圧縮に任せる）。`Accept-Encoding` が無ければ空
pub fn precompressed_candidates(
    accept_encoding: Option<&[u8]>,
    pre: crate::config::Precompressed,
    compression: &CompressionConfig,
    mime: &str,
    size: u64,
) -> [Option<AcceptedEncoding>; 3] {
    let Some(ae) = accept_encoding.filter(|_| !pre.is_empty()) else {
        return [None; 3];
    };
    let client = crate::config::ClientAccept::parse(ae);
    order_candidates(client, pre, on_the_fly_q(client, compression, mime, size))
}

/// その場の圧縮で返すならその方式の q（圧縮しないなら 0）
fn on_the_fly_q(
    client: crate::config::ClientAccept,
    compression: &CompressionConfig,
    mime: &str,
    size: u64,
) -> u16 {
    if compression.enabled && size <= MAX_STATIC_COMPRESS_SIZE {
        compression
            .should_compress(
                client,
                Some(mime.as_bytes()),
                usize::try_from(size).ok(),
                None,
                200,
                [],
            )
            .map_or(0, |e| client.q(e))
    } else {
        0
    }
}

/// `pre` の方式を q の高い順に並べる（同点は設定の順。受けない方式と、q が `fly_q` より低い方式は除く）
fn order_candidates(
    client: crate::config::ClientAccept,
    pre: crate::config::Precompressed,
    fly_q: u16,
) -> [Option<AcceptedEncoding>; 3] {
    let mut out = [None; 3];
    let mut n = 0usize;
    for enc in pre.iter() {
        let q = client.q(enc);
        if q == 0 || q < fly_q {
            continue;
        }
        // q の降順に挿入（同点は先に来た方＝設定の順を前に）
        let mut i = n;
        while i > 0 && out[i - 1].is_some_and(|p| client.q(p) < q) {
            out[i] = out[i - 1];
            i -= 1;
        }
        out[i] = Some(enc);
        n += 1;
    }
    out
}

/// `compression` がこの型・大きさの応答を圧縮し得るか（`Vary: Accept-Encoding` を付けるか）
#[inline]
pub fn compression_applies(compression: &CompressionConfig, mime: &str, size: u64) -> bool {
    compression.enabled
        && size <= MAX_STATIC_COMPRESS_SIZE
        && compression
            .should_compress(
                crate::config::ClientAccept::ALL,
                Some(mime.as_bytes()),
                usize::try_from(size).ok(),
                None,
                200,
                [],
            )
            .is_some()
}

/// [`emit_headers`] が渡すヘッダの値（HTTP/2・HTTP/3 が `Bytes` にするときに複製を減らす）
#[derive(Clone, Copy, Debug)]
pub enum HVal<'a> {
    Static(&'static [u8]),
    /// 検証子（参照カウントだけで `Bytes` にできる）
    Shared(&'a Bytes),
    Borrowed(&'a [u8]),
}

impl HVal<'_> {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            HVal::Static(s) => s,
            HVal::Shared(b) => b,
            HVal::Borrowed(s) => s,
        }
    }

    #[inline]
    pub fn to_bytes(self) -> Bytes {
        match self {
            HVal::Static(s) => Bytes::from_static(s),
            HVal::Shared(b) => b.clone(),
            HVal::Borrowed(s) => Bytes::copy_from_slice(s),
        }
    }
}

/// 応答ヘッダを `push(name, value)` で渡す（名前は小文字。`Content-Length` は送り方で決まるので呼び出し側）。
///
/// 付けるもの: `content-type`（304 以外）、`accept-ranges`（圧縮しない表現）、`content-range`（206・416）、
/// `etag`・`last-modified`、`content-encoding`、`vary`（圧縮し得る型）。
pub fn emit_headers<F>(
    plan: &Plan,
    size: u64,
    mime: &str,
    validators: Option<&Validators>,
    vary: bool,
    mut push: F,
) where
    F: FnMut(&'static [u8], HVal<'_>),
{
    let (encoding, rep_encoding) = match plan {
        Plan::Full { encoding } => (*encoding, *encoding),
        Plan::NotModified { encoding } => (None, *encoding),
        _ => (None, None),
    };
    if !matches!(plan, Plan::NotModified { .. }) {
        match validators {
            Some(v) => push(b"content-type", HVal::Shared(&v.content_type)),
            None => push(b"content-type", HVal::Borrowed(mime.as_bytes())),
        }
    }
    match plan {
        Plan::Partial { start, end } => {
            let mut v = [0u8; CONTENT_RANGE_MAX];
            let n = write_content_range(&mut v, Some((*start, *end)), size);
            push(b"accept-ranges", HVal::Static(b"bytes"));
            push(b"content-range", HVal::Borrowed(&v[..n]));
        }
        Plan::Unsatisfiable => {
            let mut v = [0u8; CONTENT_RANGE_MAX];
            let n = write_content_range(&mut v, None, size);
            push(b"content-range", HVal::Borrowed(&v[..n]));
        }
        Plan::Full { encoding: None } => push(b"accept-ranges", HVal::Static(b"bytes")),
        _ => {}
    }
    if let Some(v) = validators {
        if !matches!(plan, Plan::Unsatisfiable) {
            push(b"etag", HVal::Shared(v.etag_for(rep_encoding)));
            if !v.last_modified.is_empty() {
                push(b"last-modified", HVal::Shared(&v.last_modified));
            }
        }
    }
    if let Some(enc) = encoding {
        push(b"content-encoding", HVal::Static(enc.as_header_value()));
    } else if let (Some(enc), Plan::Full { .. } | Plan::Partial { .. }) =
        (validators.and_then(|v| v.content_encoding), plan)
    {
        // 事前圧縮した兄弟（F-294。範囲も圧縮した表現のバイト範囲）
        push(b"content-encoding", HVal::Static(enc.as_header_value()));
    }
    // 416 も表現の選び方は同じ（B-304）
    if vary {
        push(b"vary", HVal::Static(b"Accept-Encoding"));
    }
}

/// HTTP/2・HTTP/3 の静的配信の応答ヘッダ（小文字の名前の `Bytes`）を `out` に足す。`emit_headers` のヘッダに
/// `content-length`（304 以外）・`remove_response_headers`・`add_response_headers`・CORS をかける。
/// `server`・`alt-svc` はプロトコルごとに呼び出し側が足す。
#[allow(clippy::too_many_arguments)]
pub fn push_bytes_headers(
    out: &mut Vec<(Bytes, Bytes)>,
    plan: &Plan,
    size: u64,
    content_length: u64,
    mime: &str,
    validators: Option<&Validators>,
    vary: bool,
    security: &crate::config::SecurityConfig,
) {
    let removes = !security.remove_response_headers.is_empty();
    emit_headers(plan, size, mime, validators, vary, |n, v| {
        if !removes || !security.removes_response_header(n) {
            out.push((Bytes::from_static(n), v.to_bytes()));
        }
    });
    if !matches!(plan, Plan::NotModified { .. }) {
        let value = match validators {
            Some(v) if content_length == size => v.full_length.clone(),
            _ => Bytes::copy_from_slice(itoa::Buffer::new().format(content_length).as_bytes()),
        };
        out.push((Bytes::from_static(b"content-length"), value));
    }
    if !security.add_response_headers.is_empty() {
        out.extend(security.add_response_header_bytes().iter().cloned());
    }
    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273。CORS の無いルートは分岐だけ）
    crate::route_cors::apply_bytes(out, security);
}

/// The file a static response body was read from, used to cache the compressed body.
#[derive(Clone, Copy)]
pub struct StaticCtx<'a> {
    /// The static root handle and the name below it the body was read from (the cache key).
    pub at: crate::cache::At<'a>,
    /// The route's static content cache settings (the compressed bodies follow them).
    pub cfg: &'a crate::cache::StaticContentCacheConfig,
    /// Which file the body was read from (device and inode).
    pub id: crate::cache::FileId,
    /// The route's watch generation, read before the file was opened.
    pub read: crate::cache::ReadStamp,
}

/// HTTP/2・HTTP/3 の静的配信の応答（ステータス・ヘッダ・本文）を決める。`data` はファイル全体（参照カウント共有）で、
/// 206 は `slice`、圧縮しないときはそのまま返す（ディープコピーしない。F-157）。
///
/// 圧縮した本体は `memory` があればそこに持たせ、`static_ctx`（静的配信のルートのハンドルとその下の名前・静的コンテンツキャッシュの設定・どの
/// ファイルか・開く前に読んだ監視の世代。F-169・B-584）があれば `cache::compressed` でキャッシュする（設定が無効なら
/// 毎回圧縮する）。圧縮した結果を持つ場所が無いか、圧縮器が失敗すれば、`data` を圧縮せずに返す（B-903・B-1235）。`server`・
/// `alt-svc` は呼び出し側が足す。
#[allow(clippy::too_many_arguments)]
pub fn build_bytes_response(
    sreq: &StaticRequest<'_>,
    data: Bytes,
    mime: &str,
    validators: &Validators,
    security: &crate::config::SecurityConfig,
    compression: &CompressionConfig,
    static_ctx: Option<StaticCtx<'_>>,
    memory: Option<&MemoryContent>,
    // 事前圧縮の兄弟を使うルート（`Accept-Encoding` で表現が変わるので常に `Vary` を付ける。F-294）
    force_vary: bool,
) -> (u16, Vec<(Bytes, Bytes)>, Bytes) {
    // memory の事前圧縮した兄弟（F-294）
    let (data, validators, compression, memory, force_vary) = match memory {
        Some(m) if m.uses_precompressed() => {
            match m.select_sibling(sreq.accept_encoding, compression) {
                Some(sib) => (
                    sib.body.clone(),
                    &sib.validators,
                    no_compression(),
                    None,
                    true,
                ),
                None => (data, validators, compression, memory, true),
            }
        }
        _ => (data, validators, compression, memory, force_vary),
    };
    let size = data.len() as u64;
    let mut plan = plan(sreq, size, mime, Some(validators), compression);
    let vary = force_vary || compression_applies(compression, mime, size);
    let body = match plan {
        Plan::Full {
            encoding: Some(enc),
        } => {
            let compressed = match (memory, static_ctx) {
                (Some(m), _) => m.compressed(enc, compression),
                (None, Some(ctx)) => {
                    let level = crate::cache::compressed::compression_level(enc, compression);
                    let ident =
                        crate::cache::compressed::file_ident(size, validators.mtime_secs, ctx.id);
                    crate::cache::compressed::get_or_compress(
                        ctx.at,
                        enc,
                        level,
                        ident,
                        ctx.read,
                        ctx.cfg,
                        || compress_body(&data, enc, compression),
                    )
                }
                (None, None) => compress_body(&data, enc, compression).map(Bytes::from),
            };
            compressed.unwrap_or_else(|| {
                plan = Plan::Full { encoding: None };
                data
            })
        }
        Plan::Full { encoding: None } => data,
        Plan::Partial { start, end } => data.slice(start as usize..=end as usize),
        Plan::NotModified { .. } | Plan::Unsatisfiable => Bytes::new(),
    };
    let mut out: Vec<(Bytes, Bytes)> = Vec::with_capacity(12);
    push_bytes_headers(
        &mut out,
        &plan,
        size,
        body.len() as u64,
        mime,
        Some(validators),
        vary,
        security,
    );
    (plan.status(), out, body)
}

/// 応答のステータス・ヘッダ・本文
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) type WholeResponse = (u16, Vec<(Bytes, Bytes)>, Bytes);

/// 開いただけのファイル（`size` バイト）を、`plan`（圧縮した全体の 200）の方式で圧縮した応答（ステータス・ヘッダ・本文。`server`・
/// `alt-svc` は呼び出し側が足す）。`Ok(None)` は、結果を持つ場所か、読む量の枠が尽きているか、圧縮器が失敗した（呼び出し側は、
/// 圧縮せずに塊で送る）。
///
/// 圧縮結果のキャッシュに在れば読まない。無ければ、読む前に結果の場所を取り、読んだ後にもう 1 度引く。読む量の枠は圧縮し終える
/// までだけ持つ（B-903）
#[cfg(any(feature = "http2", feature = "http3"))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn compress_open_file(
    file: &std::sync::Arc<std::fs::File>,
    size: u64,
    mime: &str,
    validators: &Validators,
    plan: &Plan,
    compression: &CompressionConfig,
    security: &crate::config::SecurityConfig,
    ctx: Option<StaticCtx<'_>>,
) -> std::io::Result<Option<WholeResponse>> {
    use crate::cache::compressed::{compression_level, file_ident, Found, Wanted};
    let (
        Plan::Full {
            encoding: Some(encoding),
        },
        Some(ctx),
    ) = (*plan, ctx)
    else {
        return Ok(None);
    };
    let of = Wanted {
        at: ctx.at,
        encoding,
        level: compression_level(encoding, compression),
        ident: file_ident(size, validators.mtime_secs, ctx.id),
        read: ctx.read,
        cfg: ctx.cfg,
    };
    let body = match of.find() {
        #[cfg(feature = "cache")]
        Found::Stored(body) => Some(body),
        Found::Make(place) => crate::cache::read_whole_file(file, size)
            .await?
            .and_then(|data| {
                place.fill_after_read(&of, || compress_body(&data, encoding, compression))
            }),
        Found::Full => None,
    };
    let Some(body) = body else {
        return Ok(None);
    };
    let mut headers = Vec::with_capacity(12);
    let len = body.len() as u64;
    // 圧縮し得る応答なので `Vary` は必ず付く
    push_bytes_headers(
        &mut headers,
        plan,
        size,
        len,
        mime,
        Some(validators),
        true,
        security,
    );
    Ok(Some((plan.status(), headers, body)))
}

/// `bytes <u64>-<u64>/<u64>` の最大の長さ（6 + 20 + 1 + 20 + 1 + 20 = 68）
const CONTENT_RANGE_MAX: usize = 80;

/// `bytes <start>-<end>/<size>`（範囲が無ければ `bytes */<size>`）をスタックの配列へ書く
fn write_content_range(
    out: &mut [u8; CONTENT_RANGE_MAX],
    range: Option<(u64, u64)>,
    size: u64,
) -> usize {
    let mut n = 0usize;
    let mut put = |s: &[u8]| {
        out[n..n + s.len()].copy_from_slice(s);
        n += s.len();
    };
    let mut num = itoa::Buffer::new();
    put(b"bytes ");
    match range {
        Some((start, end)) => {
            put(num.format(start).as_bytes());
            put(b"-");
            put(num.format(end).as_bytes());
        }
        None => put(b"*"),
    }
    put(b"/");
    put(num.format(size).as_bytes());
    n
}

/// brotli のウィンドウ（`lgwin`）。本文を全部覆う最小の大きさにしてリングバッファを抑える。
///
/// リングバッファは入力が 1 ブロックに収まらないと `2^lgwin` の 2 倍まで伸び、既定の 22 では 8 MiB になる
/// （要求ごとの mmap/munmap とページフォールト。B-331）。本文より大きいウィンドウは圧縮率に効かない。
/// q5 以上で 17 未満にすると別のハッシャが選ばれて極端に遅くなるので下限を 18 にする。
#[cfg(feature = "compression")]
fn brotli_window(len: usize) -> i32 {
    const DEFAULT: i32 = 22;
    let bits = usize::BITS as i32 - len.saturating_sub(1).leading_zeros() as i32;
    bits.clamp(18, DEFAULT)
}

/// `body` の全量を brotli で圧縮する（`None` なら圧縮できなかった）。
///
/// `brotli::BrotliCompress` は入力を 4096 バイトずつ流すので、2 回目でリングバッファが全量へ伸びて要求ごとに
/// 数 MiB の領域を取る。全量を 1 回で渡すとリングバッファは本文の大きさで済み、同じバイト列を 3 倍以上速く出す（B-331）。
#[cfg(feature = "compression")]
pub(crate) fn brotli_compress_all(body: &[u8], quality: i32) -> Option<Vec<u8>> {
    use brotli::enc::backward_references::BrotliEncoderParams;
    use brotli::enc::encode::{BrotliEncoderOperation, BrotliEncoderStateStruct};
    use brotli::enc::StandardAlloc;

    let mut state = BrotliEncoderStateStruct::new(StandardAlloc::default());
    state.params = BrotliEncoderParams {
        quality,
        lgwin: brotli_window(body.len()),
        size_hint: body.len(),
        ..Default::default()
    };
    let mut out = vec![0u8; body.len() / 2 + 1024];
    let (mut in_off, mut avail_in, mut out_off) = (0usize, body.len(), 0usize);
    let mut no_metablock_callback =
        |_: &mut brotli::interface::PredictionModeContextMap<brotli::InputReferenceMut>,
         _: &mut [brotli::interface::StaticCommand],
         _: brotli::InputPair,
         _: &mut StandardAlloc| ();
    loop {
        let mut avail_out = out.len() - out_off;
        if !state.compress_stream(
            BrotliEncoderOperation::BROTLI_OPERATION_FINISH,
            &mut avail_in,
            body,
            &mut in_off,
            &mut avail_out,
            &mut out,
            &mut out_off,
            &mut None,
            &mut no_metablock_callback,
        ) {
            return None;
        }
        if state.is_finished() {
            out.truncate(out_off);
            return Some(out);
        }
        if avail_out == 0 {
            out.resize(out.len() * 2, 0);
        }
    }
}

/// 本文を圧縮する（HTTP/1.1・HTTP/2・HTTP/3 の静的配信とプロキシで共有）。`None` は圧縮器の失敗で、呼び出し側は
/// `Content-Encoding` を付けずに元の本文を送り、結果をどこにも持たない。
// B-1235: 以前は失敗すると元の本文を返し、呼び出し側はそれに `Content-Encoding` を付けた（結果のキャッシュにも入った）
#[cfg(feature = "compression")]
pub fn compress_body(
    body: &[u8],
    encoding: AcceptedEncoding,
    compression: &CompressionConfig,
) -> Option<Vec<u8>> {
    use flate2::write::{DeflateEncoder as ZlibEncoder, GzEncoder};
    use flate2::Compression;
    use std::io::Write;

    observe_compression(match encoding {
        AcceptedEncoding::Zstd => zstd_compress_reused(body, compression.zstd_level),
        AcceptedEncoding::Gzip => {
            let level = Compression::new(compression.gzip_level);
            let mut encoder = GzEncoder::new(Vec::with_capacity(body.len()), level);
            encoder.write_all(body).and_then(|()| encoder.finish()).ok()
        }
        AcceptedEncoding::Brotli => brotli_compress_all(body, compression.brotli_level as i32),
        AcceptedEncoding::Deflate => {
            // B-1269: `deflate` の content coding は zlib の形（RFC 9110 §8.4.1.2）
            let level = Compression::new(compression.gzip_level);
            let mut encoder = ZlibEncoder::new(Vec::with_capacity(body.len()), level);
            encoder.write_all(body).and_then(|()| encoder.finish()).ok()
        }
        AcceptedEncoding::Identity => None,
    })
}

/// compression feature 無効時のスタブ（圧縮できないので、いつも失敗）
#[cfg(not(feature = "compression"))]
#[inline]
pub fn compress_body(
    _body: &[u8],
    _encoding: AcceptedEncoding,
    _compression: &CompressionConfig,
) -> Option<Vec<u8>> {
    None
}

/// 圧縮器の結果をそのまま返す（試験のビルドだけは、`compress_hooks` が回数を数えて失敗を起こす）
#[cfg(all(feature = "compression", not(test)))]
#[inline(always)]
fn observe_compression(out: Option<Vec<u8>>) -> Option<Vec<u8>> {
    out
}

#[cfg(all(feature = "compression", test))]
use compress_hooks::observe as observe_compression;

/// スレッドローカルの zstd 圧縮コンテキストを使い回して `body` を圧縮する（F-169 Part B・B-99）。
/// 失敗したら `None`。HTTP/1.1・HTTP/2・HTTP/3 で 1 スレッド 1 個を共有する。
#[cfg(feature = "compression")]
pub(crate) fn zstd_compress_reused(body: &[u8], level: i32) -> Option<Vec<u8>> {
    use std::cell::RefCell;

    thread_local! {
        static ZSTD_COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> =
            const { RefCell::new(None) };
    }

    ZSTD_COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        let compressor = match slot.as_mut() {
            Some(c) => c,
            None => slot.get_or_insert(zstd::bulk::Compressor::new(level).ok()?),
        };
        compressor.set_compression_level(level).ok()?;
        compressor.compress(body).ok()
    })
}

const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// UNIX 秒を IMF-fixdate（`Sun, 06 Nov 1994 08:49:37 GMT`）にする
pub fn http_date(secs: u64) -> String {
    let mut out = Vec::with_capacity(29);
    write_http_date(&mut out, secs);
    String::from_utf8(out).unwrap_or_default()
}

/// IMF-fixdate（29 バイト）を `out` に足す
fn write_http_date(out: &mut Vec<u8>, secs: u64) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let _ = write!(
        out,
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[(days.rem_euclid(7)) as usize],
        d,
        MONTHS[(m - 1) as usize],
        y,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    );
}

/// IMF-fixdate を UNIX 秒にする（RFC 850・asctime の形は受け付けない＝条件が無いのと同じ扱い）
pub fn parse_http_date(v: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(trim_ows(v)).ok()?;
    // "Sun, 06 Nov 1994 08:49:37 GMT"
    let rest = s.get(5..)?;
    let mut it = rest.split(' ');
    let day: u32 = it.next()?.parse().ok()?;
    let mon = it.next()?;
    let year: i64 = it.next()?.parse().ok()?;
    let time = it.next()?;
    if it.next()? != "GMT" || s.as_bytes().get(3) != Some(&b',') {
        return None;
    }
    let month = MONTHS.iter().position(|m| *m == mon)? as u32 + 1;
    let mut t = time.split(':');
    let hh: u64 = t.next()?.parse().ok()?;
    let mm: u64 = t.next()?.parse().ok()?;
    let ss: u64 = t.next()?.parse().ok()?;
    if day == 0 || day > 31 || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    Some(days as u64 * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// 1970-01-01 からの日数 → (年, 月, 日)（H. Hinnant の civil_from_days）
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (年, 月, 日) → 1970-01-01 からの日数（H. Hinnant の days_from_civil）
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 試験の道具: このスレッドの [`compress_body`] の回数を数える・圧縮器の失敗を起こす
#[cfg(all(feature = "compression", test))]
pub(crate) mod compress_hooks {
    use std::cell::Cell;

    thread_local! {
        static CALLS: Cell<u32> = const { Cell::new(0) };
        static FAILING: Cell<bool> = const { Cell::new(false) };
    }

    /// 在る間、このスレッドの圧縮は失敗する
    pub(crate) struct Failing(());

    impl Failing {
        pub(crate) fn start() -> Self {
            FAILING.with(|f| f.set(true));
            Self(())
        }
    }

    impl Drop for Failing {
        fn drop(&mut self) {
            FAILING.with(|f| f.set(false));
        }
    }

    pub(crate) fn calls() -> u32 {
        CALLS.with(Cell::get)
    }

    pub(super) fn observe(out: Option<Vec<u8>>) -> Option<Vec<u8>> {
        CALLS.with(|c| c.set(c.get() + 1));
        out.filter(|_| !FAILING.with(Cell::get))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // B-331: 全量を 1 回で渡す圧縮。圧縮できない入力では出力の領域を伸ばす経路も通る
    #[cfg(feature = "compression")]
    #[test]
    fn brotli_compress_all_round_trips() {
        use std::io::Read as _;
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let noise = |n: usize, x: &mut u64| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    *x ^= *x << 13;
                    *x ^= *x >> 7;
                    *x ^= *x << 17;
                    *x as u8
                })
                .collect()
        };
        for len in [0usize, 1, 100, 4096, 4097, 70_000, 300_000, 2_000_000] {
            let repeated: Vec<u8> = b"{\"id\":1,\"name\":\"Alpha\"},"
                .iter()
                .copied()
                .cycle()
                .take(len)
                .collect();
            for (body, q) in [
                (repeated, 4),
                (noise(len, &mut x), 4),
                (noise(len.min(70_000), &mut x), 5),
            ] {
                let out = brotli_compress_all(&body, q).expect("compressed");
                let mut back = Vec::new();
                brotli::Decompressor::new(&out[..], 4096)
                    .read_to_end(&mut back)
                    .expect("valid brotli stream");
                assert_eq!(back, body, "len {}", body.len());
            }
        }
    }

    // 既定のウィンドウ（22）に比べて出力が大きくならない（本文より大きいウィンドウは効かない）
    #[cfg(feature = "compression")]
    #[test]
    fn brotli_window_covers_the_body() {
        assert_eq!(brotli_window(0), 18);
        assert_eq!(brotli_window(6_000), 18);
        assert_eq!(brotli_window((1 << 18) + 1), 19);
        assert_eq!(brotli_window(1 << 20), 20);
        assert_eq!(brotli_window(100 << 20), 22);
    }

    fn comp(enabled: bool) -> CompressionConfig {
        CompressionConfig {
            enabled,
            ..Default::default()
        }
    }

    fn req<'a>(hs: &'a [(&'a [u8], &'a [u8])], method: &[u8]) -> StaticRequest<'a> {
        StaticRequest::from_headers(method, hs.iter().copied())
    }

    #[test]
    fn http_date_round_trip() {
        assert_eq!(http_date(784_111_777), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(
            parse_http_date(b"Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        for s in [0u64, 951_782_400, 1_700_000_000, 4_102_444_800] {
            assert_eq!(parse_http_date(http_date(s).as_bytes()), Some(s), "{s}");
        }
        assert_eq!(parse_http_date(b"Sunday, 06-Nov-94 08:49:37 GMT"), None);
        assert_eq!(parse_http_date(b"garbage"), None);
    }

    /// B-968: 2 つのファイルを交互に求めても、どちらの検証子も作り直さない。大きさが 64 の倍数だけ違う組（元のファイルと
    /// 事前圧縮の兄弟）・大きさと更新時刻が同じで型だけ違う組でも、表の同じ所を追い出し合わない
    #[test]
    fn b968_two_files_asked_in_turn_keep_their_validators() {
        let time = |s| Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s));
        let js = "application/javascript";
        let t = 1_700_000_000;
        // 同じ組に当たる 2 つ（どんな決め方でも、当たる組は作れる。2 つ置けるので追い出し合わない）
        let set = |size| validator_set(size, Some(t), js);
        let same_set = (100 * 1024 + 1..)
            .find(|&size| set(size) == set(100 * 1024))
            .unwrap();
        for (a, b) in [
            ((100 * 1024, t, js), (same_set, t, js)),
            ((100 * 1024, t, js), (90 * 1024, t, js)),
            ((100 * 1024, t, js), (90 * 1024, t + 7, js)),
            ((4096, t, "image/png"), (4096, t, "image/gif")),
            ((4096, t, "text/css"), (4096, t, "text/html")),
        ] {
            let ask = |(size, secs, mime): (u64, u64, &str)| {
                Validators::shared_for_file(size, time(secs), mime)
            };
            let first = (ask(a), ask(b));
            #[cfg(feature = "alloc-stats")]
            let allocs = crate::alloc_stats::allocs_here();
            for _ in 0..4 {
                assert!(
                    std::sync::Arc::ptr_eq(&first.0, &ask(a)),
                    "{a:?} with {b:?}"
                );
                assert!(
                    std::sync::Arc::ptr_eq(&first.1, &ask(b)),
                    "{b:?} with {a:?}"
                );
            }
            #[cfg(feature = "alloc-stats")]
            assert_eq!(
                crate::alloc_stats::allocs_here() - allocs,
                0,
                "{a:?} with {b:?}"
            );
        }
    }

    /// B-968: 表の組は、鍵の大きさ・更新時刻・型（の長さ）の全部で決まる。大きさだけ・更新時刻だけが違う 256 個は、256 組の
    /// 半分より多くに散る
    #[test]
    fn b968_the_validator_set_depends_on_every_part_of_the_key() {
        let t = 1_700_000_000u64;
        let spread = |key: &dyn Fn(u64) -> (u64, u64)| {
            (0..256)
                .map(|i| {
                    let (size, secs) = key(i);
                    validator_set(size, Some(secs), "text/css")
                })
                .collect::<std::collections::HashSet<_>>()
                .len()
        };
        for step in [1, 64, 4096, 1 << 16, 1 << 20] {
            assert!(spread(&|i| (i * step, t)) > 128, "size step {step}");
            assert!(
                spread(&|i| (i * step, 0)) > 128,
                "size step {step}, mtime 0"
            );
        }
        for step in [1, 3600, 86_400] {
            assert!(spread(&|i| (4096, t + i * step)) > 128, "mtime step {step}");
        }
        assert_ne!(
            validator_set(4096, Some(t), "text/css"),
            validator_set(4096, Some(t), "text/html")
        );
    }

    /// 検証子の鍵（大きさ・更新時刻の秒・型）
    type ValidatorKey = (u64, Option<u64>, &'static str);

    fn validator_set_of((size, secs, mime): ValidatorKey) -> usize {
        validator_set(size, secs, mime)
    }

    /// 表から引き、返った検証子が表を通さない作り方（`for_file`）と中身で同じことを確かめる
    fn ask_validators(key: ValidatorKey, history: &str) -> std::sync::Arc<Validators> {
        let (size, secs, mime) = key;
        let time = secs.map(|s| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s));
        let got = Validators::shared_for_file(size, time, mime);
        let want = Validators::for_file(size, time, mime);
        let fields = |v: &Validators| {
            (
                v.etag.clone(),
                v.weak_etags.clone(),
                v.last_modified.clone(),
                v.mtime_secs,
                v.content_type.clone(),
                v.full_length.clone(),
                v.content_encoding.is_some(),
            )
        };
        assert_eq!(fields(&got), fields(&want), "{key:?}: {history}");
        got
    }

    /// B-968: 表の同じ組に当たる別の鍵（大きさ・更新時刻・型のどれか 1 つだけが違う）に、前の鍵の検証子を返さない。
    /// 1 組の 2 つの枠のどちらで当たっても同じ
    #[test]
    fn b968_a_key_in_the_same_set_gets_its_own_validators() {
        let (t, png) = (1_700_000_000u64, "image/png");
        let base: ValidatorKey = (4096, Some(t), png);
        let set = validator_set_of(base);
        let other_size = (4097..)
            .find(|&n| validator_set_of((n, Some(t), png)) == set)
            .unwrap();
        let other_secs = (t + 1..)
            .find(|&s| validator_set_of((4096, Some(s), png)) == set)
            .unwrap();
        for (a, b) in [
            (base, (other_size, Some(t), png)),
            (base, (4096, Some(other_secs), png)),
            // 型は長さだけを混ぜるので、同じ長さの型は同じ組
            (base, (4096, Some(t), "image/gif")),
            // 更新時刻の無い鍵と 0 の鍵は、決め方の上で同じ組
            ((4096, None, png), (4096, Some(0), png)),
        ] {
            assert_eq!(validator_set_of(a), validator_set_of(b), "{a:?} {b:?}");
            // 表はスレッドごとで、追い出しは入れた順。組の中身が前の対に左右されないよう、対ごとに空の表から始める
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let history = format!("{a:?} and {b:?}");
                    let first_a = ask_validators(a, &history);
                    let first_b = ask_validators(b, &history);
                    assert!(!std::sync::Arc::ptr_eq(&first_a, &first_b), "{history}");
                    // 2 つとも表に残る（2 つ目の枠、1 つ目の枠の順に当たる）
                    assert!(
                        std::sync::Arc::ptr_eq(&first_a, &ask_validators(a, &history)),
                        "{history}"
                    );
                    assert!(
                        std::sync::Arc::ptr_eq(&first_b, &ask_validators(b, &history)),
                        "{history}"
                    );
                });
            });
        }
    }

    /// B-968: 同じ組の 3 つ目の鍵で追い出された鍵を引き直しても、残っている鍵の検証子を返さない
    #[test]
    fn b968_an_evicted_key_gets_its_own_validators_again() {
        let (t, css) = (1_700_000_000u64, "text/css");
        let set = validator_set_of((4096, Some(t), css));
        let mut sizes = (4096..).filter(|&n| validator_set_of((n, Some(t), css)) == set);
        let [a, b, c] = std::array::from_fn(|_| (sizes.next().unwrap(), Some(t), css));
        let history = format!("{a:?}, {b:?}, {c:?}");
        let first_a = ask_validators(a, &history);
        let first_b = ask_validators(b, &history);
        let first_c = ask_validators(c, &history);
        // c が入ると a が追い出される。引き直した a は、残っている b・c の物ではない
        let again_a = ask_validators(a, &history);
        assert!(!std::sync::Arc::ptr_eq(&again_a, &first_a), "{history}");
        assert!(!std::sync::Arc::ptr_eq(&again_a, &first_b), "{history}");
        assert!(!std::sync::Arc::ptr_eq(&again_a, &first_c), "{history}");
        assert!(
            std::sync::Arc::ptr_eq(&first_c, &ask_validators(c, &history)),
            "{history}"
        );
        // a を入れ直すと b が追い出されている
        let again_b = ask_validators(b, &history);
        assert!(!std::sync::Arc::ptr_eq(&again_b, &first_b), "{history}");
    }

    /// 同じ大きさ・更新時刻・型の検証子はスレッドの表から使い回し、どれかが違えば作り直す。型の文字列は共有する
    #[test]
    fn shared_validators_and_mime_are_reused_per_thread() {
        let t = Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(5000));
        let a = Validators::shared_for_file(77, t, "text/css");
        let b = Validators::shared_for_file(77, t, "text/css");
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        let other_type = Validators::shared_for_file(77, t, "text/html");
        assert_eq!(&other_type.content_type[..], b"text/html");
        let other_size = Validators::shared_for_file(78, t, "text/css");
        assert_eq!(&other_size.full_length[..], b"78");
        let other_time = Validators::shared_for_file(77, None, "text/css");
        assert!(other_time.last_modified.is_empty());
        assert_eq!(&a.etag[..], b"\"1388-4d\"");
        assert!(std::sync::Arc::ptr_eq(
            &intern_mime("image/png"),
            &intern_mime("image/png")
        ));
        assert_eq!(&*intern_mime("image/webp"), "image/webp");
    }

    #[test]
    fn conditional_requests() {
        let v = Validators::for_file(
            10,
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000)),
            "text/plain",
        );
        assert_eq!(&v.etag[..], b"\"3e8-a\"");
        // 1 つのバッファから切り分けた値がそれぞれ正しいこと
        assert_eq!(&v.weak_etags[0][..], b"W/\"3e8-a-zstd\"");
        assert_eq!(&v.weak_etags[2][..], b"W/\"3e8-a-gzip\"");
        assert_eq!(&v.weak_etags[3][..], b"W/\"3e8-a-deflate\"");
        assert_eq!(&v.content_type[..], b"text/plain");
        assert_eq!(&v.full_length[..], b"10");
        assert_eq!(&v.last_modified[..], b"Thu, 01 Jan 1970 00:16:40 GMT");
        let no_mtime = Validators::for_file(0, None, "a/b");
        assert_eq!(&no_mtime.etag[..], b"\"0-0\"");
        assert!(no_mtime.last_modified.is_empty());
        assert_eq!(&no_mtime.full_length[..], b"0");
        let c = comp(false);
        let etag = v.etag.clone();
        let weak = b"W/\"3e8-a\"".to_vec();
        let lm = v.last_modified.clone();
        let cases: [(&[(&[u8], &[u8])], Plan); 7] = [
            (
                &[(b"If-None-Match", &etag)],
                Plan::NotModified { encoding: None },
            ),
            (
                &[(b"if-none-match", &weak)],
                Plan::NotModified { encoding: None },
            ),
            (
                &[(b"if-none-match", b"\"x\", *")],
                Plan::NotModified { encoding: None },
            ),
            (
                &[(b"if-none-match", b"\"other\"")],
                Plan::Full { encoding: None },
            ),
            (
                &[(b"if-modified-since", &lm)],
                Plan::NotModified { encoding: None },
            ),
            (
                &[(b"if-modified-since", b"Thu, 01 Jan 1970 00:00:00 GMT")],
                Plan::Full { encoding: None },
            ),
            // If-None-Match があれば If-Modified-Since は見ない
            (
                &[
                    (b"if-none-match", b"\"other\""),
                    (b"if-modified-since", &lm),
                ],
                Plan::Full { encoding: None },
            ),
        ];
        for (hs, want) in cases {
            assert_eq!(plan(&req(hs, b"GET"), 10, "text/plain", Some(&v), &c), want);
        }
    }

    /// B-304: 表現を先に決め、その表現の ETag で条件付き要求を評価する（圧縮した表現を作るので `compression` が要る。B-607）
    #[cfg(feature = "compression")]
    #[test]
    fn conditional_requests_use_the_representation_etag() {
        let v = Validators::for_file(4096, None, "text/plain");
        let c = comp(true);
        let gz = v.weak_etags[2].clone();
        let p = |hs: &[(&[u8], &[u8])]| plan(&req(hs, b"GET"), 4096, "text/plain", Some(&v), &c);
        assert_eq!(
            p(&[(b"accept-encoding", b"gzip"), (b"if-none-match", &gz)]),
            Plan::NotModified {
                encoding: Some(AcceptedEncoding::Gzip)
            }
        );
        // 別の方式の ETag では 304 にしない
        assert_eq!(
            p(&[(b"accept-encoding", b"br"), (b"if-none-match", &gz)]),
            Plan::Full {
                encoding: Some(AcceptedEncoding::Brotli)
            }
        );
        // 圧縮しない表現の ETag は圧縮した表現と一致しない
        let strong = v.etag.clone();
        assert_eq!(
            p(&[(b"accept-encoding", b"gzip"), (b"if-none-match", &strong)]),
            Plan::Full {
                encoding: Some(AcceptedEncoding::Gzip)
            }
        );
        assert_eq!(
            p(&[(b"if-none-match", &strong)]),
            Plan::NotModified { encoding: None }
        );
    }

    #[test]
    fn ranges_and_if_range() {
        let v = Validators::for_file(100, None, "text/plain");
        let c = comp(false);
        let p = |hs: &[(&[u8], &[u8])]| plan(&req(hs, b"GET"), 100, "text/plain", Some(&v), &c);
        assert_eq!(
            p(&[(b"range", b"bytes=0-9")]),
            Plan::Partial { start: 0, end: 9 }
        );
        assert_eq!(
            p(&[(b"range", b"bytes=-10")]),
            Plan::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            p(&[(b"range", b"bytes=95-")]),
            Plan::Partial { start: 95, end: 99 }
        );
        assert_eq!(p(&[(b"range", b"bytes=200-300")]), Plan::Unsatisfiable);
        assert_eq!(
            p(&[(b"range", b"items=0-1")]),
            Plan::Full { encoding: None }
        );
        let etag = v.etag.clone();
        assert_eq!(
            p(&[(b"range", b"bytes=0-9"), (b"if-range", &etag)]),
            Plan::Partial { start: 0, end: 9 }
        );
        assert_eq!(
            p(&[(b"range", b"bytes=0-9"), (b"if-range", b"\"stale\"")]),
            Plan::Full { encoding: None }
        );
    }

    // 圧縮が効くことを前提にする（B-607）
    #[cfg(feature = "compression")]
    #[test]
    fn compression_wins_over_range() {
        let c = comp(true);
        let hs: &[(&[u8], &[u8])] = &[(b"range", b"bytes=0-9"), (b"accept-encoding", b"gzip")];
        let got = plan(&req(hs, b"GET"), 4096, "text/plain", None, &c);
        assert_eq!(
            got,
            Plan::Full {
                encoding: Some(AcceptedEncoding::Gzip)
            }
        );
        // 圧縮しない型は Range に応える
        let got = plan(&req(hs, b"GET"), 4096, "image/png", None, &c);
        assert_eq!(got, Plan::Partial { start: 0, end: 9 });
        assert!(compression_applies(&c, "text/plain", 4096));
        assert!(!compression_applies(&c, "text/plain", 10));
        assert!(!compression_applies(&comp(false), "text/plain", 4096));
        // B-283: その場で圧縮する上限を超えるファイルは圧縮せず、Range にも応える
        let big = MAX_STATIC_COMPRESS_SIZE + 1;
        let got = plan(&req(hs, b"GET"), big, "text/plain", None, &c);
        assert_eq!(got, Plan::Partial { start: 0, end: 9 });
        assert!(!compression_applies(&c, "text/plain", big));
        assert!(compression_applies(
            &c,
            "text/plain",
            MAX_STATIC_COMPRESS_SIZE
        ));
    }

    #[test]
    fn headers_per_plan() {
        let v = Validators::for_file(100, Some(SystemTime::UNIX_EPOCH), "text/plain");
        let collect = |p: Plan, vary: bool| {
            let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            emit_headers(&p, 100, "text/plain", Some(&v), vary, |n, val| {
                out.push((n.to_vec(), val.as_slice().to_vec()))
            });
            out
        };
        let partial = collect(Plan::Partial { start: 0, end: 9 }, false);
        assert!(partial.contains(&(b"content-range".to_vec(), b"bytes 0-9/100".to_vec())));
        let unsat = collect(Plan::Unsatisfiable, true);
        assert!(unsat.contains(&(b"content-range".to_vec(), b"bytes */100".to_vec())));
        assert!(!unsat.iter().any(|(n, _)| n == b"etag"));
        // 416 にも Vary（B-304）
        assert!(unsat.contains(&(b"vary".to_vec(), b"Accept-Encoding".to_vec())));
        let gz = collect(
            Plan::Full {
                encoding: Some(AcceptedEncoding::Gzip),
            },
            true,
        );
        assert!(gz.contains(&(b"etag".to_vec(), v.weak_etags[2].to_vec())));
        assert!(gz.contains(&(b"content-encoding".to_vec(), b"gzip".to_vec())));
        assert!(gz.contains(&(b"vary".to_vec(), b"Accept-Encoding".to_vec())));
        assert!(!gz.iter().any(|(n, _)| n == b"accept-ranges"));
        let nm = collect(Plan::NotModified { encoding: None }, false);
        assert!(!nm.iter().any(|(n, _)| n == b"content-type"));
        assert!(nm.contains(&(b"etag".to_vec(), v.etag.to_vec())));
        // 圧縮した表現の 304 は 200 と同じ弱い ETag（B-304）
        let nm_gz = collect(
            Plan::NotModified {
                encoding: Some(AcceptedEncoding::Gzip),
            },
            true,
        );
        assert!(nm_gz.contains(&(b"etag".to_vec(), v.weak_etags[2].to_vec())));
        assert!(!nm_gz.iter().any(|(n, _)| n == b"content-encoding"));
        assert!(nm_gz.contains(&(b"vary".to_vec(), b"Accept-Encoding".to_vec())));
    }

    #[test]
    fn head_flag() {
        assert!(req(&[], b"HEAD").head);
        assert!(!req(&[], b"GET").head);
        // B-417: メソッドは大文字小文字を区別する
        assert!(!req(&[], b"head").head);
    }

    #[test]
    fn memory_validators_follow_content() {
        let a = Validators::for_memory(b"abc", None, "text/plain");
        let b = Validators::for_memory(b"abc", None, "text/plain");
        let c = Validators::for_memory(b"abd", None, "text/plain");
        assert_eq!(a.etag, b.etag);
        assert_ne!(a.etag, c.etag);
        assert!(a.last_modified.is_empty());
    }

    fn pre(names: &[&str]) -> crate::config::Precompressed {
        crate::config::Precompressed::parse(names).unwrap()
    }

    #[test]
    fn precompressed_candidates_follow_client_q() {
        let off = comp(false);
        // q の高い順、同点は設定の順
        let c = precompressed_candidates(
            Some(b"gzip;q=0.5, br"),
            pre(&["gzip", "br"]),
            &off,
            "text/css",
            100,
        );
        assert_eq!(
            c,
            [
                Some(AcceptedEncoding::Brotli),
                Some(AcceptedEncoding::Gzip),
                None
            ]
        );
        let c = precompressed_candidates(
            Some(b"gzip, br"),
            pre(&["gzip", "br"]),
            &off,
            "text/css",
            100,
        );
        assert_eq!(c[0], Some(AcceptedEncoding::Gzip));
        // 受け付けない方式・Accept-Encoding 無し・設定無しは空
        let c = precompressed_candidates(Some(b"br;q=0"), pre(&["br"]), &off, "text/css", 1);
        assert_eq!(c, [None; 3]);
        let c = precompressed_candidates(None, pre(&["br"]), &off, "text/css", 1);
        assert_eq!(c, [None; 3]);
        let c = precompressed_candidates(
            Some(b"br"),
            crate::config::Precompressed::default(),
            &off,
            "text/css",
            1,
        );
        assert_eq!(c, [None; 3]);
    }

    /// B-936・B-948: 本体の要りそうさは要求だけから決まる
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn b948_body_need_follows_the_request() {
        let need = |method: &[u8], headers: &[(&[u8], &[u8])], p: &[&str]| {
            StaticRequest::from_headers(method, headers.iter().copied()).body_need(
                pre(p),
                no_compression(),
                "a.js",
            )
        };
        let ae: (&[u8], &[u8]) = (b"accept-encoding", b"gzip;q=0.5, br");
        assert_eq!(need(b"GET", &[], &["br"]), BodyNeed::Likely);
        assert_eq!(need(b"GET", &[ae], &[]), BodyNeed::Likely);
        // 受ける方式が 1 つも無い
        assert_eq!(need(b"GET", &[ae], &["zstd"]), BodyNeed::Likely);
        assert_eq!(
            need(b"GET", &[ae], &["gzip", "br"]),
            BodyNeed::UnlessSibling([
                Some(AcceptedEncoding::Brotli),
                Some(AcceptedEncoding::Gzip),
                None
            ])
        );
        assert_eq!(need(b"HEAD", &[ae], &["br"]), BodyNeed::Unlikely);
        for name in [&b"range"[..], b"if-none-match", b"if-modified-since"] {
            assert_eq!(
                need(b"GET", &[(name, b"x"), ae], &["br"]),
                BodyNeed::Unlikely
            );
            assert_eq!(need(b"GET", &[(name, b"x")], &[]), BodyNeed::Unlikely);
        }
    }

    /// B-948: その場の圧縮の方をクライアントが好む方式の兄弟は、開く前に外す。圧縮するか開くまで分からない・圧縮しない型なら
    /// 外さない
    #[cfg(all(feature = "compression", any(feature = "http2", feature = "http3")))]
    #[test]
    fn b948_siblings_that_lose_to_on_the_fly_compression_are_not_looked_for() {
        use AcceptedEncoding::{Brotli, Gzip};
        let mut on = comp(true);
        on.preferred_encodings = vec!["gzip".into()];
        let need = |ae: &[u8], p: &[&str], on: &CompressionConfig, rel: &str| {
            let headers: [(&[u8], &[u8]); 1] = [(b"accept-encoding", ae)];
            StaticRequest::from_headers(b"GET", headers).body_need(pre(p), on, rel)
        };
        let less = b"gzip, br;q=0.5";
        let br = BodyNeed::UnlessSibling([Some(Brotli), None, None]);
        assert_eq!(need(less, &["br"], &on, "a.js"), BodyNeed::Likely);
        // 同点の方式は残す
        assert_eq!(
            need(less, &["br", "gzip"], &on, "a.js"),
            BodyNeed::UnlessSibling([Some(Gzip), None, None])
        );
        assert_eq!(need(b"gzip, br", &["br"], &on, "a.js"), br);
        assert_eq!(need(b"gzip;q=0.1, br;q=0.5", &["br"], &on, "a.js"), br);
        // 圧縮しない型・圧縮の無いルート
        assert_eq!(need(less, &["br"], &on, "a.png"), br);
        assert_eq!(need(less, &["br"], no_compression(), "a.js"), br);
        // 大きさしだいで圧縮しない
        on.min_size = crate::pool::BUF_SIZE + 1;
        assert_eq!(need(less, &["br"], &on, "a.js"), BodyNeed::Likely);
        on.min_size += 1;
        assert_eq!(need(less, &["br"], &on, "a.js"), br);
    }

    #[test]
    fn precompressed_yields_to_higher_q_on_the_fly() {
        // その場の圧縮（zstd q=1）の方が q が高ければ兄弟（gzip q=0.5）は使わない
        let mut on = comp(true);
        on.preferred_encodings = vec!["zstd".into(), "gzip".into()];
        on.min_size = 0;
        let c = precompressed_candidates(
            Some(b"zstd, gzip;q=0.5"),
            pre(&["gzip"]),
            &on,
            "text/css",
            100,
        );
        if cfg!(feature = "compression") {
            assert_eq!(c, [None; 3]);
        }
        // 同点なら兄弟を使う
        let c = precompressed_candidates(Some(b"zstd, gzip"), pre(&["gzip"]), &on, "text/css", 100);
        assert_eq!(c[0], Some(AcceptedEncoding::Gzip));
    }

    #[test]
    fn sibling_validators_carry_content_encoding() {
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let v = Validators::for_sibling(
            42,
            Some(t),
            Some(1_600_000_000),
            "text/css",
            AcceptedEncoding::Brotli,
        );
        // 強い ETag（方式を含む）。Last-Modified は元のファイルの時刻
        assert!(v.etag.starts_with(b"\"") && v.etag.ends_with(b"-br\""));
        assert_eq!(v.mtime_secs, Some(1_600_000_000));
        assert_eq!(&v.content_type[..], b"text/css");
        let collect = |p: Plan| {
            let mut out = Vec::new();
            emit_headers(&p, 42, "text/css", Some(&v), true, |n, val| {
                out.push((n.to_vec(), val.as_slice().to_vec()));
            });
            out
        };
        let full = collect(Plan::Full { encoding: None });
        assert!(full.contains(&(b"content-encoding".to_vec(), b"br".to_vec())));
        assert!(full.contains(&(b"etag".to_vec(), v.etag.to_vec())));
        assert!(full.contains(&(b"accept-ranges".to_vec(), b"bytes".to_vec())));
        let part = collect(Plan::Partial { start: 0, end: 9 });
        assert!(part.contains(&(b"content-encoding".to_vec(), b"br".to_vec())));
        // 304・416 には付けない
        let nm = collect(Plan::NotModified { encoding: None });
        assert!(!nm.iter().any(|(n, _)| n == b"content-encoding"));
        let un = collect(Plan::Unsatisfiable);
        assert!(!un.iter().any(|(n, _)| n == b"content-encoding"));
    }

    /// B-903: 同じ内容を 2 つのレベル（ルートと HTTP/3）で使っても、結果は方式とレベルごとに 1 つ（以前は後のレベルの要求が
    /// 毎回圧縮して、送り終えるまで別の写しを持った）
    #[cfg(feature = "compression")]
    #[test]
    fn b903_memory_keeps_one_result_for_each_of_two_levels() {
        let m = MemoryContent::new(b"body{color:red}".repeat(100), None, "text/css");
        let at = |gzip_level| CompressionConfig {
            gzip_level,
            ..comp(true)
        };
        let get = |level| {
            m.compressed(AcceptedEncoding::Gzip, &at(level))
                .expect("compressed")
        };
        let (one, nine) = (get(1), get(9));
        assert_ne!(one.as_ptr(), nine.as_ptr());
        for _ in 0..2 {
            assert_eq!(get(1).as_ptr(), one.as_ptr());
            assert_eq!(get(9).as_ptr(), nine.as_ptr());
        }
    }

    /// ディスクの上の 1 つのファイルを、ルートの下の名前で求める（[`compress_open_file`] の引数）
    #[cfg(all(
        feature = "compression",
        feature = "cache",
        any(feature = "http2", feature = "http3")
    ))]
    struct OnDisk {
        _dir: tempfile::TempDir,
        file: std::sync::Arc<std::fs::File>,
        root: std::sync::Arc<crate::cache::StaticRoot>,
        cfg: crate::cache::StaticContentCacheConfig,
        size: u64,
    }

    #[cfg(all(
        feature = "compression",
        feature = "cache",
        any(feature = "http2", feature = "http3")
    ))]
    impl OnDisk {
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        fn new(size: usize, enabled: bool, max_total_bytes: u64) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.js");
            std::fs::write(&path, vec![b'd'; size]).unwrap();
            Self {
                file: std::sync::Arc::new(std::fs::File::open(&path).unwrap()),
                root: crate::cache::StaticRoot::open_dir_for_test(dir.path()),
                cfg: crate::cache::StaticContentCacheConfig {
                    enabled,
                    valid_duration_secs: 60,
                    max_entries: usize::MAX,
                    max_total_bytes,
                    ..Default::default()
                },
                size: size as u64,
                _dir: dir,
            }
        }

        async fn compress(&self) -> std::io::Result<Option<WholeResponse>> {
            let plan = Plan::Full {
                encoding: Some(AcceptedEncoding::Gzip),
            };
            let ctx = StaticCtx {
                at: crate::cache::At::new(&self.root, "app.js"),
                cfg: &self.cfg,
                id: Default::default(),
                read: Default::default(),
            };
            compress_open_file(
                &self.file,
                self.size,
                "application/javascript",
                &Validators::for_file(self.size, None, "application/javascript"),
                &plan,
                &comp(true),
                &crate::config::SecurityConfig::default(),
                Some(ctx),
            )
            .await
        }
    }

    /// B-903: 読みを待った同時の外れは、圧縮を 1 回だけする（待った後に結果を引き直し、同じ結果を分け合う）
    #[cfg(all(feature = "compression", feature = "cache", feature = "http3", unix))]
    #[test]
    #[serial_test::serial(compress_budget)]
    fn b903_misses_that_waited_for_the_read_compress_once() {
        use crate::runtime::io::chunk_reads::{AllOffloaded, Pausing};
        use std::future::Future;
        use std::task::{Context, Poll};
        let files = OnDisk::new(300 * 1024, true, 1 << 40);
        let _offloaded = AllOffloaded::start();
        let _pausing = Pausing::start();
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let before = compress_hooks::calls();
        let mut one = std::pin::pin!(files.compress());
        let mut two = std::pin::pin!(files.compress());
        assert!(one.as_mut().poll(&mut cx).is_pending());
        assert!(two.as_mut().poll(&mut cx).is_pending(), "both have missed");
        let Poll::Ready(Ok(Some((_, _, one)))) = one.as_mut().poll(&mut cx) else {
            panic!("the first response");
        };
        let Poll::Ready(Ok(Some((_, _, two)))) = two.as_mut().poll(&mut cx) else {
            panic!("the second response");
        };
        assert_eq!(compress_hooks::calls() - before, 1);
        assert_eq!(one.as_ptr(), two.as_ptr());
    }

    /// B-1235: 圧縮器が失敗したら、どの持ち方でも圧縮しない版の応答を返し（`Vary` は付ける）、失敗した結果を覚えない
    #[cfg(feature = "compression")]
    #[test]
    #[serial_test::serial(compress_budget)]
    fn b1235_a_failed_compression_sends_the_body_as_it_is() {
        let data = Bytes::from(b"body{color:red}".repeat(300));
        let dir = tempfile::tempdir().unwrap();
        let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
        let cfg = crate::cache::StaticContentCacheConfig {
            enabled: true,
            valid_duration_secs: 60,
            max_entries: usize::MAX,
            max_total_bytes: 1 << 40,
            ..Default::default()
        };
        let memory = MemoryContent::new(data.to_vec(), None, "text/css");
        let validators = Validators::for_file(data.len() as u64, None, "text/css");
        let compression = comp(true);
        let sec = crate::config::SecurityConfig::default();
        let headers: &[(&[u8], &[u8])] = &[(b"accept-encoding", b"gzip")];
        let sreq = req(headers, b"GET");
        for (from, cached, held) in [
            ("cache", true, false),
            ("memory", false, true),
            ("none", false, false),
        ] {
            let ask = || {
                let ctx = cached.then(|| StaticCtx {
                    at: crate::cache::At::new(&root, "app.css"),
                    cfg: &cfg,
                    id: Default::default(),
                    read: Default::default(),
                });
                build_bytes_response(
                    &sreq,
                    data.clone(),
                    "text/css",
                    &validators,
                    &sec,
                    &compression,
                    ctx,
                    held.then_some(&memory),
                    false,
                )
            };
            let value = |headers: &[(Bytes, Bytes)], name: &str| {
                headers
                    .iter()
                    .find(|(n, _)| &n[..] == name.as_bytes())
                    .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
            };
            {
                let _failing = compress_hooks::Failing::start();
                let (status, headers, body) = ask();
                assert_eq!(status, 200, "{from}");
                assert_eq!(value(&headers, "content-encoding"), None, "{from}");
                assert!(value(&headers, "vary").is_some(), "{from}");
                let length = value(&headers, "content-length");
                assert_eq!(length, Some(data.len().to_string()), "{from}");
                let etag = value(&headers, "etag").expect("an etag");
                assert!(!etag.starts_with("W/"), "{from}: {etag}");
                assert!(body == data, "{from}");
            }
            let (_, headers, body) = ask();
            let encoding = value(&headers, "content-encoding");
            assert_eq!(encoding.as_deref(), Some("gzip"), "{from}");
            assert!(body.len() < data.len(), "{from}: the failure was kept");
        }

        // HTTP/1.1 の `mode = "memory"`
        let memory = MemoryContent::new(data.to_vec(), None, "text/css");
        let _failing = compress_hooks::Failing::start();
        let mut plan = Plan::Full {
            encoding: Some(AcceptedEncoding::Gzip),
        };
        assert!(memory.body_for(&mut plan, &compression) == data);
        assert_eq!(plan, Plan::Full { encoding: None });
    }

    /// B-1235: ファイルを開いただけの道は、失敗を「圧縮せずに塊で送る」にし、結果を表に入れず、取った場所を戻す
    #[cfg(all(
        feature = "compression",
        feature = "cache",
        any(feature = "http2", feature = "http3")
    ))]
    #[test]
    #[serial_test::serial(compress_budget)]
    fn b1235_a_failed_compression_keeps_no_result_and_no_room() {
        use futures::executor::block_on;
        // 表に入る結果
        let stored = OnDisk::new(300 * 1024, true, 1 << 40);
        // 表の外の結果。場所は 1 つ分しか無いので、戻らなければ次が取れない
        let outside = OnDisk::new(300 * 1024, false, 400 * 1024);
        for files in [stored, outside] {
            {
                let _failing = compress_hooks::Failing::start();
                assert!(block_on(files.compress()).unwrap().is_none());
            }
            let before = compress_hooks::calls();
            assert!(block_on(files.compress()).unwrap().is_some());
            assert_eq!(compress_hooks::calls() - before, 1, "nothing was kept");
        }
    }

    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn memory_sibling_selected_and_varies() {
        let dir = std::env::temp_dir().join(format!("veil-pre-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let orig = dir.join("app.css");
        #[allow(clippy::disallowed_methods)] // テスト
        {
            std::fs::write(&orig, b"body{color:red}").unwrap();
            std::fs::write(dir.join("app.css.br"), b"BROTLI").unwrap();
        }
        #[allow(clippy::disallowed_methods)] // テスト
        let modified = std::fs::metadata(&orig).unwrap().modified().ok();
        let mut m = MemoryContent::new(b"body{color:red}".to_vec(), modified, "text/css");
        m.load_precompressed(pre(&["br", "gzip"]), &orig, modified)
            .unwrap();
        let off = comp(false);
        let sib = m
            .select_sibling(Some(b"gzip, br"), &off)
            .expect("br sibling");
        assert_eq!(&sib.body[..], b"BROTLI");
        assert!(m.select_sibling(Some(b"gzip"), &off).is_none());
        assert!(m.select_sibling(None, &off).is_none());

        let sreq = StaticRequest {
            head: false,
            range: None,
            if_range: None,
            if_none_match: None,
            if_modified_since: None,
            accept_encoding: Some(b"br"),
        };
        let sec = crate::config::SecurityConfig::default();
        let (st, hs, body) = build_bytes_response(
            &sreq,
            m.body.clone(),
            "text/css",
            &m.validators,
            &sec,
            &off,
            None,
            Some(&m),
            false,
        );
        assert_eq!(st, 200);
        assert_eq!(&body[..], b"BROTLI");
        assert!(hs
            .iter()
            .any(|(n, v)| &n[..] == b"content-encoding" && &v[..] == b"br"));
        // 兄弟を返さない要求にも Vary を付ける
        let sreq_id = StaticRequest {
            accept_encoding: None,
            ..sreq
        };
        let (_, hs, body) = build_bytes_response(
            &sreq_id,
            m.body.clone(),
            "text/css",
            &m.validators,
            &sec,
            &off,
            None,
            Some(&m),
            false,
        );
        assert_eq!(&body[..], b"body{color:red}");
        assert!(hs
            .iter()
            .any(|(n, v)| &n[..] == b"vary" && &v[..] == b"Accept-Encoding"));
        assert!(!hs.iter().any(|(n, _)| &n[..] == b"content-encoding"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

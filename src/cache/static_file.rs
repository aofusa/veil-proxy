//! 静的配信のメタデータ+本体を 1 回の offload で取得する複合 API（B-65）
//!
//! 従来の静的配信（`h2_sendfile`・HTTP/3 の `handle_sendfile`）は 1 リクエストあたり `runtime::offload` を 2 回
//! （メタデータと本体）呼んでいた。ファイルを開いて fstat したその fd から本体まで読めば、往復は 1 回で済む。
//!
//! ## 経路
//!
//! 1. **両キャッシュヒット**（`open_file_cache` のメタデータ + `static_file_cache` の本体）: offload を 1 回も呼ばず
//!    `Bytes::clone()`（参照カウント）のみで返す。
//! 2. **どちらか欠けている**: ルートのハンドルの下で開き、同じ fd から属性と本体を読んで両方のキャッシュへ入れる。
//!    Linux は経路・属性・本体がカーネルのキャッシュにあればワーカーの上で（F-304）、無ければ 1 回の offload で。
//!    開いて版が分かった後、読む前に本体のキャッシュを見る（B-1198）: 同じ版が在ればそれを送り、空きが在れば場所を取ってから
//!    読んで入れ、応答はその本体を分け合う。入らなければ、キャッシュの無い時と同じに、64 KiB を超える本体を数える（か塊で送る）。
//!
//! ## 封じ込め（B-621）
//!
//! 要求が開くのは、そのルートのハンドル（設定の読み込みで開いたディレクトリの fd。`cache::root`）の下だけ。Linux は
//! `openat2(RESOLVE_BENEATH)`、FreeBSD は `O_RESOLVE_BENEATH`、ほかの unix は 1 段ずつ `O_NOFOLLOW` で開く
//! （`cache::resolve`）。開けたこと自体がそのルートの中である証明なので、開いた後でパスを比べ直す検査は無い。
//! パスでルートを選ぶ表（以前の「登録済みルート」）も無い。キャッシュのエントリはハンドルの id で分かれる
//! （別のルート・付け替える前のディレクトリで開いたエントリを引かない）。

// `std::io::Read`（`take`・`read_to_end`）は offload の経路（`read_into_bytes`）で使う
use std::io::{Read, Seek};
use std::sync::Arc;

use bytes::Bytes;

use super::compressed::FileIdent;
use super::content_cache::{self, Room, StaticContentCacheConfig};
use super::file_cache::{self, CachedFileInfo, FileEntry, OpenFileCacheConfig};
use super::inflight::{read_mode, Hold, ReadMode, StreamBudget, WholeRead};
use super::local::{LocalAccess, ThisThread};
use super::precompressed::{self, Encodings, FoundSibling};
use super::root::At;

/// 丸ごと読む条件（`WholeRead`）と、それを兄弟の表の知識で決めたか。真なら、引いた同一性の版にだけ有効（B-948）
type WholeWhen = (WholeRead, bool);

/// 静的配信の解決結果（B-65 続き: ディレクトリルート対応）。
pub enum StaticFileOutcome {
    /// 通常ファイル: メタデータ + 本体。
    File(CachedFileInfo, Bytes),
    /// 本体のキャッシュと分け合えず、1 単位（256 KiB）より大きい（か、丸ごと読む枠が尽きている・本体が要らないかもしれない要求の
    /// 64 KiB 超の）通常ファイル:
    /// メタデータだけ（本体は読んでいない。必ず開いた fd を持つので、呼び出し側はそれから読む。F-408・B-932・B-936）
    Open(CachedFileInfo),
    /// `File` と同じで、クライアントが受ける方式の事前圧縮の兄弟が無いことも、同じ仕事の中で確かめた（呼び出し側は探さない。
    /// B-948）
    Alone(CachedFileInfo, Bytes),
    /// `Open` と同じ（元のファイルは開いただけ）で、返す候補の兄弟も同じ仕事の中で開いた（`precompressed::accept_found` へ
    /// 渡す。B-948）
    Sibling(CachedFileInfo, Box<FoundSibling>),
    /// ディレクトリだった: index 解決が必要（本体は読んでいない）。
    Directory(CachedFileInfo),
}

/// 本体のキャッシュの側の条件（ルートの設定と、開く前に読んだ監視の世代）
#[derive(Clone, Copy)]
struct Content {
    cfg: StaticContentCacheConfig,
    stamp: Option<super::watch::Stamp>,
}

/// 開いたファイルの本体の用意の仕方（B-1198）
enum BodyPlan {
    /// キャッシュに同じ版が在った（読まない）
    Stored(Bytes),
    /// 場所を取った。読んで [`Hold::finish`] へ渡す
    Read(Hold),
    /// 読まずに、開いた fd を返す
    Open,
}

/// 開いたファイル（版は `version`、名前は `at`）の本体を、読む前にどう用意するか決める。
///
/// キャッシュと分け合える（在る・今入る）ならそれを、分け合えなければ [`read_mode`] の決まりで、数えて読むか開くだけにする。
/// `budget` は [`read_mode`] と同じ（分け合える時は呼ばない）。`same` は、開いたファイルの中身が、期限の切れた（か監視の世代の
/// 変わった）同じ版の本体と同じかを読んで答える（B-1220。`None` は、ここでは読めない = この関数も `None`）
// B-1198: 以前はキャッシュに入る大きさなら、満杯などで入らない時も数えずに丸ごと読み、応答ごとに別の本体を持った（読まない
// クライアントが、1 接続で 256 ストリーム × 1 MiB を抱えられた）
fn plan_body(
    at: At<'_>,
    content: &Content,
    version: super::FileVersion,
    same: impl FnOnce(&[u8]) -> Option<bool>,
    budget: impl FnOnce() -> Option<StreamBudget>,
) -> Option<BodyPlan> {
    let room = match content_cache::room(at, &content.cfg, version, true) {
        Ok(room) => room,
        Err(stale) => {
            let same = same(stale.body())?;
            stale.settle(same, at, &content.cfg, content.stamp, version)
        }
    };
    Some(match room {
        Room::Stored(data) => BodyPlan::Stored(data),
        Room::Reserved(place) => BodyPlan::Read(Hold::Cache(place, content.stamp)),
        Room::Full => match read_mode(version.len, budget) {
            ReadMode::Whole(reserved) => BodyPlan::Read(Hold::Counted(reserved)),
            ReadMode::Open => BodyPlan::Open,
        },
    })
}

/// 静的配信用: ルートのハンドルの下の名前 `at`（インデックス解決を終えた配信対象そのもの）のメタデータと本体を取る（B-65）。
///
/// - 両方のキャッシュがヒットする場合は offload を 1 回も呼ばない。
/// - どちらか欠けている場合、ハンドルの下で開いて同じ fd から属性と本体を読み（Linux はワーカーの上で済めばそこで、
///   済まなければ 1 回の offload）、両方のキャッシュへ登録する。
/// - 開けない（無い・ルートの外へ出る・読めない）ときは `None`（404）。
/// - 本体のキャッシュと分け合えず（無効・大きすぎる・満杯）1 単位（256 KiB）より大きいファイルは、読まずに
///   [`StaticFileOutcome::Open`] を返す（呼び出し側が塊で読んで送る。F-408）。64 KiB を超えて 1 単位までは、このワーカーの枠が
///   取れれば丸ごと読み、尽きていれば `Open`（B-932）。
///
/// `need` は、要求と名前だけから決めた「200 で本体を送りそうか」（`StaticRequest::body_need`。渡すのは `at` の名前）。`Unlikely` なら、64 KiB を超えて
/// 1 単位までのファイルも読まずに `Open` を返す（呼び出し側が応答を決めてから、要る分だけ読む。B-936）。`UnlessSibling` なら、
/// その大きさのファイルの兄弟を、開くのと同じ仕事の中で探す（B-948。無ければ元のファイルを読んで `Alone`、有れば兄弟を読んで
/// `Sibling`）。キャッシュと分け合える時・64 KiB 以下では呼ばない（ディスクを待つときは大きさが分かる前に 1 度呼ぶ）
pub async fn open_static_file(
    at: At<'_>,
    ofc: Option<&OpenFileCacheConfig>,
    content_cfg: &StaticContentCacheConfig,
    need: impl Fn(&str) -> crate::static_response::BodyNeed,
) -> Option<StaticFileOutcome> {
    use crate::static_response::BodyNeed;
    let whole = |original: Option<FileIdent>| {
        let (siblings, by_table) = match need(at.rel) {
            BodyNeed::Unlikely => return None,
            BodyNeed::Likely => (Encodings::default(), false),
            // 兄弟の有無を覚える表の無いルート（既定）: 同じ仕事の中で探す
            BodyNeed::UnlessSibling(s) if file_cache::effective_params(ofc).is_none() => (s, false),
            // 表のあるルート: 全部「無い」と分かっていれば読む。まだ調べていない・有るなら開くだけにして、`select` に任せる。
            // 分かっているのは `original` の版についてだけ（offload の道は開く前に前の版の同一性を渡すので、開いたファイルが
            // 違えば `open_and_read` が開くだけにする）
            BodyNeed::UnlessSibling(s) => {
                if !absent_by_table(at, original?, s, ofc) {
                    return None;
                }
                (Encodings::default(), true)
            }
        };
        Some((
            (super::inflight::worker_stream_budget(), siblings),
            by_table,
        ))
    };
    get_static_file_in(ThisThread, at, ofc, content_cfg, whole).await
}

/// `open_static_file` の、表のあるルートの兄弟の確かめ。
// B-970: 展開させると「丸ごと読む条件」の閉包が大きくなって呼び出しになり、事前圧縮の無いルートにも費用が載る
#[inline(never)]
fn absent_by_table(
    at: At<'_>,
    original: FileIdent,
    encodings: Encodings,
    ofc: Option<&OpenFileCacheConfig>,
) -> bool {
    precompressed::known_absent(ThisThread, at, original, encodings, ofc)
}

/// [`open_static_file`] の、使う索引を選べる版（F-361。試験は自分で作った索引を渡す）。`whole` は、枠の要る大きさの
/// ファイルを丸ごと読む条件（要る時だけ、このスレッドで呼ぶ。渡すのは
/// 分かっている元のファイルの同一性: ワーカーの上の道は開いたファイル、offload の道は前のエントリ）
async fn get_static_file_in<L, W>(
    l: L,
    at: At<'_>,
    ofc: Option<&OpenFileCacheConfig>,
    content_cfg: &StaticContentCacheConfig,
    whole: W,
) -> Option<StaticFileOutcome>
where
    L: LocalAccess,
    W: Fn(Option<FileIdent>) -> Option<WholeWhen>,
{
    // 本体だけ読み直すときに前のエントリの MIME・検証子を引き継ぐ（作り直さない）
    let mut reuse: Option<file_cache::ReusableFileInfo> = None;
    if let Some(meta) = file_cache::get_file_cache().peek_in(l, at, ofc) {
        if !meta.is_file {
            return Some(StaticFileOutcome::Directory(meta));
        }
        // 本体キャッシュもヒットしていれば offload ゼロ（ホットパス絶対規則: ワーカーの索引の本体の複製のみ。F-361:
        // ワーカーの索引に当たれば、共有の参照カウント・錠に触れない）。
        // B-349: 本体はこのエントリと同じ版のときだけ使う（違えば下で開き直して両方を揃える）
        if let Some(data) = content_cache::get_cached_in(l, at, content_cfg, meta.version()).await {
            return Some(StaticFileOutcome::File(meta, data));
        }
        reuse = Some(meta.reusable());
    }

    // F-272: 開く前に監視の世代を読む（読み込み中の差し替えを新しい世代で残さない）
    let meta_stamp = super::watch::stamp(ofc.and_then(|c| c.watch_gen));
    let content = Content {
        cfg: *content_cfg,
        stamp: super::watch::stamp(content_cfg.watch_gen),
    };
    // B-348: open_file_cache へ入れるエントリには開いた fd も持たせる（HTTP/1.1 はその fd で送る）
    let keep_fd = file_cache::effective_params(ofc).is_some();
    // F-304: 経路・属性・本体がカーネルのキャッシュにあれば、ワーカーの上でブロックせずに開いて読む（offload の往復と、
    // HTTP/3 で応答が 1 周回遅れるのを無くす）。ディスクを待つときだけ下の offload で読む
    #[cfg(target_os = "linux")]
    let on_worker = open_and_read_cached(l, at, reuse.as_ref(), &content, keep_fd, &whole);
    #[cfg(not(target_os = "linux"))]
    let on_worker: Option<Option<Loaded>> = None;
    let loaded = match on_worker {
        Some(loaded) => loaded,
        None => {
            let (root, rel) = at.owned();
            // B-932: 枠はこのワーカーのもの（offload のスレッドのものではない）
            let whole = whole(reuse.as_ref().map(file_cache::ReusableFileInfo::ident));
            // offload 専用ワーカースレッド内で開いて読む（イベントループをブロックしない）
            let loaded = crate::runtime::offload::offload(move || {
                let at = At::new(&root, &rel);
                open_and_read(at, reuse.as_ref(), &content, keep_fd, whole)
            })
            .await;
            loaded
        }
    }?;

    match loaded {
        Loaded::File(mut meta, data, alone) => {
            // 本体は、読んだ所でキャッシュに入れた（入る時だけ）
            meta.set_stamp(meta_stamp);
            let meta = file_cache::get_file_cache().insert_in(l, at, meta, ofc);
            Some(if alone {
                StaticFileOutcome::Alone(meta, data)
            } else {
                StaticFileOutcome::File(meta, data)
            })
        }
        Loaded::Open(mut meta) => {
            meta.set_stamp(meta_stamp);
            let meta = file_cache::get_file_cache().insert_in(l, at, meta, ofc);
            Some(StaticFileOutcome::Open(meta))
        }
        // open_file_cache の無いルートだけ（エントリはどこにも入れない）
        Loaded::Sibling(meta, found) => Some(StaticFileOutcome::Sibling(
            CachedFileInfo::owned(meta),
            found,
        )),
        Loaded::Directory(mut meta) => {
            meta.set_stamp(meta_stamp);
            let meta = file_cache::get_file_cache().insert_in(l, at, meta, ofc);
            Some(StaticFileOutcome::Directory(meta))
        }
    }
}

/// 開いて読んだ結果
enum Loaded {
    /// 最後の値は、事前圧縮の兄弟を探して無かったか（探していなければ偽）
    File(FileEntry, Bytes, bool),
    /// 開いただけ（呼び出し側がエントリの fd から塊で読む。F-408）
    Open(FileEntry),
    /// 開いただけの元のファイルと、その兄弟（B-948）
    Sibling(FileEntry, Box<FoundSibling>),
    Directory(FileEntry),
}

/// offload 専用ワーカースレッド内で実行する同期関数: ルートのハンドルの下の名前 `at` を開き、同じ fd から fstat と本体
/// 読み込みの両方を行う（開けなければ `None` = 404）。
///
/// **名前で開き直してはならない**（fd を捨てて open し直すと 1 回の offload で完結させる意味が無くなり、開いたものと
/// 読んだものが別のファイルになり得る）。
// offload 専用ワーカースレッド内から呼ばれる同期 FS 操作（呼び出し元が offload で包む）
fn open_and_read(
    at: At<'_>,
    prev: Option<&file_cache::ReusableFileInfo>,
    content: &Content,
    keep_fd: bool,
    whole: Option<WholeWhen>,
) -> Option<Loaded> {
    let (root, rel) = (at.root, at.rel);
    let (file, meta) = root.open_file(rel).ok()?;
    let mut info = FileEntry::from_open_metadata(rel, &meta, prev);
    if !info.is_file {
        return Some(Loaded::Directory(info));
    }
    // 前のエントリが同じ版の fd を持っていればそれを引き継ぎ、開いた fd はここ（offload）で閉じる
    let share = |info: &mut FileEntry, file: std::fs::File| {
        let fd = prev
            .and_then(|p| {
                p.fd_of_same_version(meta.len(), meta.modified().ok(), super::FileId::of(&meta))
            })
            .unwrap_or_else(|| Arc::new(file));
        info.set_shared_file(fd);
    };

    // B-321・B-1198: 読む前に、キャッシュの中の場所か、読む量を予約する
    let mut look = None;
    let version = info.version();
    let plan = plan_body(at, content, version, same_as_read(&file), || {
        let ((budget, siblings), by_table) = whole?;
        // B-948: 表の知識で決めた丸ごと読みは、引いた版（`prev`）にだけ有効。開いたファイルが違えば、分からない時と同じに
        // 開くだけにする（`select` が新しい版の兄弟を探す）。予約の前に決めるので、返す予約は無い
        if by_table && prev.map(file_cache::ReusableFileInfo::ident) != Some(info.ident()) {
            return None;
        }
        look = siblings[0].map(|_| (budget, siblings));
        Some(budget)
    })?;
    let hold = match plan {
        BodyPlan::Read(hold) => hold,
        BodyPlan::Stored(data) => {
            if keep_fd {
                share(&mut info, file);
            }
            return Some(Loaded::File(info, data, false));
        }
        BodyPlan::Open => {
            share(&mut info, file);
            return Some(Loaded::Open(info));
        }
    };
    if let Some((budget, siblings)) = look {
        let mtime = info.validators.mtime_secs;
        if let Some((enc, (sib, sib_meta))) =
            precompressed::find_beside_blocking(root, rel, siblings, mtime)
        {
            // 元のファイルは読まない
            drop(hold);
            share(&mut info, file);
            // 型は元のファイルの名前から決める（兄弟の応答の型は元のファイルの型）
            let entry = FileEntry::from_open_metadata(rel, &sib_meta, None);
            let read = |file: &std::fs::File| read_into_bytes(file, sib_meta.len());
            let same = |file: &std::fs::File, body: &[u8]| same_as_read(file)(body);
            return Some(
                match read_sibling(at, enc, entry, sib, content, budget, same, read) {
                    Some(found) => Loaded::Sibling(info, Box::new(found)),
                    // 兄弟が読めない: 開いただけにして、呼び出し側に任せる
                    None => Loaded::Open(info),
                },
            );
        }
    }
    let data = hold.finish(
        at,
        read_into_bytes(&file, meta.len())?,
        &content.cfg,
        version,
    );
    // B-348: open_file_cache のエントリには配信に使う fd も持たせる（読み取りはオフセット指定だけなので、読んで位置が
    // 進んだ fd も共有できる）。本体キャッシュの無いルートは要求ごとにここを通るので、毎回新しい fd に替えると、前の fd を
    // 閉じる close(2) がワーカーで走る
    if keep_fd {
        share(&mut info, file);
    }
    Some(Loaded::File(info, data, look.is_some()))
}

/// 見つけた兄弟（元のファイルは `original`）を、`open_static_file` と同じ分かれ目で、丸ごと読むか（`read`）開いただけにする。
/// 読んだ本体は、入るなら兄弟の名前でキャッシュに入れる（`select` の後で開いた時・HTTP/1.1 と同じ鍵）。読めなければ `None`。
/// `same` は [`plan_body`] と同じ
// 理由付き allow: ワーカーの上の道と offload の道で違うのは、比べ方と読み方の 2 つだけ
#[allow(clippy::too_many_arguments)]
fn read_sibling(
    original: At<'_>,
    encoding: crate::config::AcceptedEncoding,
    mut entry: FileEntry,
    file: std::fs::File,
    content: &Content,
    budget: StreamBudget,
    same: impl FnOnce(&std::fs::File, &[u8]) -> Option<bool>,
    read: impl FnOnce(&std::fs::File) -> Option<Bytes>,
) -> Option<FoundSibling> {
    let version = entry.version();
    let body = |at: At<'_>| {
        let same = |body: &[u8]| same(&file, body);
        Some(
            match plan_body(at, content, version, same, || Some(budget))? {
                BodyPlan::Stored(data) => Some(data),
                BodyPlan::Read(hold) => Some(hold.finish(at, read(&file)?, &content.cfg, version)),
                BodyPlan::Open => None,
            },
        )
    };
    let data = if content.cfg.admits(version.len) {
        precompressed::with_sibling_at(original, encoding, body)??
    } else {
        // キャッシュには入らない（名前は使わないので作らない）
        body(original)?
    };
    if data.is_none() {
        entry.set_shared_file(Arc::new(file));
    }
    Some(FoundSibling {
        encoding,
        file: entry,
        data,
    })
}

/// [`open_and_read`] をワーカーの上で行う（F-304）。経路と属性（`openat2(RESOLVE_CACHED)` と `statx`）と本体
/// （`preadv2(RWF_NOWAIT)`）がカーネルのキャッシュにあるときだけ結果を返し（`Some`。中身は `open_and_read` と同じ意味）、
/// ディスクを待つ・使えないときは `None`（呼び出し側は offload で `open_and_read` を呼ぶ。開いた fd はここで閉じる）
#[cfg(target_os = "linux")]
fn open_and_read_cached<L: LocalAccess>(
    l: L,
    at: At<'_>,
    prev: Option<&file_cache::ReusableFileInfo>,
    content: &Content,
    keep_fd: bool,
    whole: impl FnOnce(Option<FileIdent>) -> Option<WholeWhen>,
) -> Option<Option<Loaded>> {
    let (file, st) = match at.root.open_cached(at.rel)? {
        Ok(v) => v,
        // 無い・ルートの外へ出る（404。`open_and_read` と同じ）
        Err(_) => return Some(None),
    };
    let mut info = FileEntry::from_open_attrs(at.rel, st.len, st.modified, st.is_file, st.id, prev);
    if !info.is_file {
        return Some(Some(Loaded::Directory(info)));
    }
    let share = |info: &mut FileEntry, file: std::fs::File| {
        let fd = prev
            .and_then(|p| p.fd_of_same_version(st.len, st.modified, st.id))
            .unwrap_or_else(|| Arc::new(file));
        info.set_shared_file(fd);
    };
    let version = info.version();
    // B-1198: 開いたファイルの情報のキャッシュを引けなかった（無いルート・期限切れ）なら、本体のキャッシュはまだ引いていない。
    // このワーカーの索引から引く（表の参照カウントに触れない）
    let hit = match prev {
        None => content_cache::hit_opened(l, at, &content.cfg, version),
        Some(_) => None,
    };
    // B-321・B-1198: 読む前に、キャッシュの中の場所か、読む量を予約する（読めずに offload へ回すときは戻す）
    let mut look = None;
    let plan = match hit {
        Some(data) => BodyPlan::Stored(data),
        None => {
            let same = |body: &[u8]| crate::runtime::io::same_as_cached(&file, body);
            plan_body(at, content, version, same, || {
                // 開いたファイルの同一性で引くので、表の知識で決めたものも確かめ直さない
                let ((budget, siblings), _) = whole(Some(info.ident()))?;
                look = siblings[0].map(|_| (budget, siblings));
                Some(budget)
            })?
        }
    };
    let hold = match plan {
        BodyPlan::Read(hold) => hold,
        BodyPlan::Stored(data) => {
            if keep_fd {
                share(&mut info, file);
            }
            return Some(Some(Loaded::File(info, data, false)));
        }
        BodyPlan::Open => {
            share(&mut info, file);
            return Some(Some(Loaded::Open(info)));
        }
    };
    // B-960: `RWF_NOWAIT` を使えないプロセスでは、下の読みは必ず失敗して offload で開き直す。捨てるだけの支度（兄弟を開く・
    // 本体の大きさのバッファの確保）をしない（予約はここで戻る）。長さ 0 は読まずに空を返せるので、ここで回さない
    if st.len != 0 && crate::runtime::io::read_cached_unsupported() {
        return None;
    }
    // B-948: 兄弟の有無も本体もここで決まれば、往復は 0。1 つでも決まらなければ、開き直しも含めて全部を 1 回の offload で行う
    if let Some((budget, siblings)) = look {
        let mtime = info.validators.mtime_secs;
        let found = precompressed::find_beside(at.rel, siblings, mtime, |name| {
            let opened = at.root.open_cached(name)?;
            Some(
                opened
                    .ok()
                    .map(|(file, st)| ((file, st), st.is_file, st.modified)),
            )
        })?;
        if let Some((enc, (sib, sib_st))) = found {
            // 元のファイルは読まない
            drop(hold);
            let entry = FileEntry::from_open_attrs(
                at.rel,
                sib_st.len,
                sib_st.modified,
                true,
                sib_st.id,
                None,
            );
            let len = usize::try_from(sib_st.len).ok()?;
            let read = |file: &std::fs::File| read_cached(file, len);
            let same = crate::runtime::io::same_as_cached;
            let found = read_sibling(at, enc, entry, sib, content, budget, same, read)?;
            share(&mut info, file);
            return Some(Some(Loaded::Sibling(info, Box::new(found))));
        }
    }
    let data = read_cached(&file, usize::try_from(st.len).ok()?)?;
    let data = hold.finish(at, data, &content.cfg, version);
    if keep_fd {
        share(&mut info, file);
    }
    Some(Some(Loaded::File(info, data, look.is_some())))
}

/// ファイルの全体（大きさは `len`）を、カーネルのキャッシュからだけ読む
#[cfg(target_os = "linux")]
fn read_cached(file: &std::fs::File, len: usize) -> Option<Bytes> {
    #[cfg(all(test, any(feature = "http2", feature = "http3")))]
    super::test_hooks::count_worker_read();
    #[cfg(all(test, any(feature = "http2", feature = "http3")))]
    if super::test_hooks::unreadable(len as u64) {
        return None;
    }
    crate::runtime::io::read_cached_exact(file, len).map(Bytes::from)
}

/// 既に開いている `File` の先頭から、開いた時の長さ `len` までを読む（新規 open を発生させない）。
// B-1200: 開いた後に伸びた分は読まない（見出しの長さ・予約した量と食い違わせない）
fn read_into_bytes(file: &std::fs::File, len: u64) -> Option<Bytes> {
    #[cfg(all(test, any(feature = "http2", feature = "http3")))]
    if super::test_hooks::unreadable(len) {
        return None;
    }
    // `len` で 1 回だけ確保し、リサイズの繰り返しを避ける。
    let mut buf: Vec<u8> = Vec::with_capacity(usize::try_from(len).ok()?);
    file.take(len).read_to_end(&mut buf).ok()?;
    // Vec<u8> -> Bytes はムーブ（memcpy 無し）。
    Some(Bytes::from(buf))
}

/// 開いたばかりの（まだ読んでいない）`file` の先頭が、渡した本体と同じ中身かを比べる（B-1220。offload のスレッドで動かす。読み先は
/// 64 KiB までのバッファ 1 本）。違えば（短い時も）、続けて全体を読めるように先頭へ戻す。`None` は読めない
fn same_as_read(mut file: &std::fs::File) -> impl FnOnce(&[u8]) -> Option<bool> + '_ {
    move |body| {
        let mut buf = vec![0; body.len().min(crate::pool::BUF_SIZE)];
        for part in body.chunks(crate::pool::BUF_SIZE) {
            let got = &mut buf[..part.len()];
            match file.read_exact(got) {
                Ok(()) if *got == *part => {}
                Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => return None,
                _ => {
                    file.rewind().ok()?;
                    return Some(false);
                }
            }
        }
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::StaticRoot;
    use crate::runtime::offload::{offload_call_count, reset_offload_call_count};
    use crate::static_response::BodyNeed;
    use std::io::Write;
    use std::path::Path;
    use tempfile::tempdir;

    fn test_ofc() -> OpenFileCacheConfig {
        OpenFileCacheConfig {
            enabled: Some(true),
            valid_duration_secs: Some(60),
            max_entries: Some(1024),
            watch: None,
            watch_gen: None,
        }
    }

    fn test_content_cfg() -> StaticContentCacheConfig {
        StaticContentCacheConfig {
            enabled: true,
            valid_duration_secs: 60,
            max_entries: 1024,
            max_file_size_bytes: 1024 * 1024,
            max_total_bytes: 64 * 1024 * 1024,
            revalidate_mtime: false,
            watch: false,
            watch_gen: None,
        }
    }

    /// 本体のキャッシュが無効なルートの条件（どの大きさも入らない）
    #[cfg(any(feature = "http2", feature = "http3"))]
    fn uncached() -> Content {
        let mut cfg = test_content_cfg();
        cfg.enabled = false;
        Content { cfg, stamp: None }
    }

    fn write_file_in(dir: &Path, name: &str, content: &[u8]) -> std::path::PathBuf {
        let path = dir.join(name);
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content).unwrap();
        path
    }

    /// 一時ディレクトリとそのハンドル（ハンドルごとにキャッシュのキーが分かれる。ただし本体キャッシュはプロセスに 1 つで、
    /// 全体を空にする試験があればここで入れたエントリも消える。入れたエントリが残っていることに頼る試験は
    /// `#[serial_test::serial]` にする。B-621 の 6・7 回目）
    fn test_root() -> (tempfile::TempDir, Arc<StaticRoot>) {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        (dir, root)
    }

    /// `content_cache.rs`/`file_cache.rs` のテストと同じ方針: 新規スレッド上で
    /// `futures::executor::block_on` する。新規スレッドはランタイムドライバ未初期化が
    /// 保証されるため `offload()` は同期インライン実行に落ち、`block_on` が即座に
    /// 完了する（詳細は `content_cache.rs` の `block_on_fresh_thread` doc 参照）。
    /// 本体のキャッシュの時計は 60 秒進めて止める: 作ったばかりのファイルも落ち着いたものとして扱う（遅い機械で 2 秒の期限が
    /// 切れない。B-1220）。
    fn block_on_fresh_thread<T, F>(fut_fn: F) -> T
    where
        F: FnOnce() -> T + Send,
        T: Send,
    {
        let run = || {
            content_cache::advance_clock(std::time::Duration::from_secs(60));
            fut_fn()
        };
        std::thread::scope(|s| s.spawn(run).join().expect("test thread panicked"))
    }

    /// 新しいスレッドで得た結果（F-361: 索引を持たないスレッドの結果は共有の表の参照か表に入れなかったエントリだけなので、
    /// 試験のスレッドへ渡せる形にする）
    enum Got {
        File(Arc<FileEntry>, Bytes),
        Directory(Arc<FileEntry>),
    }

    /// F-408・B-932: 塊で送る呼び出し側は、本体のキャッシュに入る大きさ・1 単位（256 KiB）までは本体を、それより大きければ
    /// 開いた fd を受け取る。キャッシュの上限を超えた本体は、丸ごと読んでもキャッシュに入れない。開いたファイルのキャッシュが
    /// 同じ版の fd を持っていれば、その fd を使い回す
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn f408_open_static_file_boundaries_and_fd_reuse() {
        const CHUNK: usize = crate::pool::BUF_SIZE;
        const UNIT: usize = 256 * 1024;
        let (dir, root) = test_root();
        write_file_in(dir.path(), "limit.bin", &vec![1u8; 200_000]);
        write_file_in(dir.path(), "over.bin", &vec![2u8; 200_001]);
        write_file_in(dir.path(), "unit.bin", &vec![5u8; UNIT]);
        write_file_in(dir.path(), "unit1.bin", &vec![6u8; UNIT + 1]);
        write_file_in(dir.path(), "chunk.bin", &vec![3u8; CHUNK]);
        write_file_in(dir.path(), "chunk1.bin", &vec![4u8; CHUNK + 1]);
        let mut on = test_content_cfg();
        on.max_file_size_bytes = 200_000;
        let mut off = test_content_cfg();
        off.enabled = false;
        // 本体の長さか、開いた fd（の番地）
        let get =
            |name: &str, cfg: &StaticContentCacheConfig, ofc: Option<&OpenFileCacheConfig>| {
                block_on_fresh_thread(|| {
                    let at = At::new(&root, name);
                    match futures::executor::block_on(open_static_file(at, ofc, cfg, |_| {
                        BodyNeed::Likely
                    }))
                    .unwrap()
                    {
                        StaticFileOutcome::File(info, data) => {
                            assert_eq!(info.file_size, data.len() as u64);
                            Ok(data.len())
                        }
                        StaticFileOutcome::Open(info) => {
                            Err(Arc::as_ptr(info.shared_file().expect("an open fd")) as usize)
                        }
                        _ => panic!("unexpected outcome"),
                    }
                })
            };
        assert_eq!(get("limit.bin", &on, None), Ok(200_000));
        assert_eq!(get("over.bin", &on, None), Ok(200_001));
        assert!(!content_cache::is_cached(At::new(&root, "over.bin")));
        assert_eq!(get("chunk.bin", &off, None), Ok(CHUNK));
        assert_eq!(get("chunk1.bin", &off, None), Ok(CHUNK + 1));
        assert_eq!(get("unit.bin", &off, None), Ok(UNIT));
        assert!(get("unit1.bin", &off, None).is_err());
        let ofc = test_ofc();
        let first = get("unit1.bin", &on, Some(&ofc));
        assert!(first.is_err());
        assert_eq!(first, get("unit1.bin", &on, Some(&ofc)));
    }

    /// F-408: `max_file_size_bytes` に収まっても、合計の上限より大きい・件数の上限が 0 で、本体のキャッシュに入ることのないファイルは、
    /// キャッシュの無い時と同じに扱う（要求ごとに丸ごと読んで捨てない）。合計の上限ちょうどまでは今までどおり読んで入れる
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn f408_files_the_cache_can_never_hold_are_only_opened() {
        const LEN: usize = 300 * 1024;
        let (dir, root) = test_root();
        write_file_in(dir.path(), "never.bin", &vec![8u8; LEN]);
        let at = At::new(&root, "never.bin");
        // 本体を読んだか
        let read = |max_total_bytes: u64, max_entries: usize| {
            block_on_fresh_thread(|| {
                let cfg = StaticContentCacheConfig {
                    max_total_bytes,
                    max_entries,
                    ..test_content_cfg()
                };
                match futures::executor::block_on(load(at, None, &cfg)).unwrap() {
                    StaticFileOutcome::File(_, data) => data.len() == LEN,
                    StaticFileOutcome::Open(info) => {
                        assert!(info.shared_file().is_some());
                        false
                    }
                    _ => panic!("unexpected outcome"),
                }
            })
        };
        assert!(!read(LEN as u64 - 1, 1024), "larger than the whole cache");
        assert!(!read(u64::MAX, 0), "the cache holds no entry");
        // 入る場所が在るか（ちょうどの境は `b1198_admits_up_to_both_limits`。表はプロセスに 1 つで、ほかの試験の分も数える）
        assert!(read(u64::MAX, usize::MAX), "fits");
    }

    /// B-1198: `open_file_cache` の無いルートでも、開いたファイルと同じ版の本体がキャッシュに在れば、読まずにそれを分け合う。
    /// ファイルが変われば読み直す
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    #[serial_test::serial]
    fn b1198_a_route_without_the_file_cache_shares_the_cached_body() {
        const LEN: usize = 300 * 1024;
        let (dir, root) = test_root();
        write_file_in(dir.path(), "shared.bin", &vec![1u8; LEN]);
        let at = At::new(&root, "shared.bin");
        let cfg = test_content_cfg();
        // `readable` が偽なら、この大きさの読みは失敗する
        let get = |readable: bool| {
            block_on_fresh_thread(|| {
                crate::cache::test_hooks::fail_reads_of((!readable).then_some(LEN as u64));
                match futures::executor::block_on(load(at, None, &cfg)) {
                    Some(StaticFileOutcome::File(info, data)) => {
                        assert_eq!(info.file_size, data.len() as u64);
                        Some(data)
                    }
                    Some(_) => panic!("unexpected outcome"),
                    None => None,
                }
            })
        };
        assert!(get(false).is_none(), "nothing is stored yet");
        let first = get(true).unwrap();
        let second = get(false).expect("the stored body is used without a read");
        assert_eq!(first.as_ptr(), second.as_ptr(), "one body in memory");
        write_file_in(dir.path(), "shared.bin", &vec![2u8; LEN + 1]);
        let third = get(true).unwrap();
        assert_eq!((third.len(), third[0]), (LEN + 1, 2));
    }

    /// B-1198: 両方のキャッシュに当たる要求は、何も確保せず、offload もしない（読む前の見極めは、当たらなかった道だけ）
    #[cfg(feature = "alloc-stats")]
    #[test]
    #[serial_test::serial]
    fn b1198_a_hit_in_both_caches_allocates_nothing() {
        let (dir, root) = test_root();
        write_file_in(dir.path(), "hot.bin", &[1u8; 100 * 1024]);
        let at = At::new(&root, "hot.bin");
        let (ofc, cfg) = (test_ofc(), test_content_cfg());
        block_on_fresh_thread(|| {
            let mut costs = Vec::with_capacity(4);
            for _ in 0..4 {
                reset_offload_call_count();
                let before = crate::alloc_stats::allocs_here();
                let got = futures::executor::block_on(load(at, Some(&ofc), &cfg));
                let allocs = crate::alloc_stats::allocs_here() - before;
                assert!(
                    matches!(&got, Some(StaticFileOutcome::File(_, d)) if d.len() == 100 * 1024)
                );
                costs.push((allocs, offload_call_count()));
            }
            assert!(
                costs[0].0 > 0,
                "the first request reads the file: {costs:?}"
            );
            assert_eq!(costs[2..], [(0, 0), (0, 0)], "{costs:?}");
        });
    }

    /// B-1198: 満杯の本体のキャッシュに入らないファイルは、キャッシュに入る大きさでも、キャッシュの無い時と同じに扱う: 256 KiB
    /// までは枠で数えて読み（尽きれば開くだけ）、それより大きければ開くだけ。ワーカーの上の道（Linux）と offload の道の両方
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    #[serial_test::serial]
    fn b1198_files_a_full_cache_cannot_take_are_counted_or_only_opened() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static C: AtomicU64 = AtomicU64::new(0);
        const MID: usize = 200 * 1024;
        const BIG: usize = 1024 * 1024;
        const SMALL: usize = 64 * 1024;
        let (dir, root) = test_root();
        for (name, len) in [
            ("in.bin", 10),
            ("mid.bin", MID),
            ("big.bin", BIG),
            ("small.bin", SMALL),
        ] {
            write_file_in(dir.path(), name, &vec![3u8; len]);
        }
        // 1 件入っているので、件数の上限が 1 のルートには何も入らない
        let get_in = |cfg: &StaticContentCacheConfig, name: &str| {
            block_on_fresh_thread(|| {
                let whole = |_| Some((((&C, MID as u64), Encodings::default()), false));
                let at = At::new(&root, name);
                let f = get_static_file_in(ThisThread, at, None, cfg, whole);
                match futures::executor::block_on(f).unwrap() {
                    StaticFileOutcome::File(_, data) => Some(data),
                    StaticFileOutcome::Open(info) => {
                        assert!(info.shared_file().is_some());
                        None
                    }
                    _ => panic!("unexpected outcome"),
                }
            })
        };
        assert!(get_in(&test_content_cfg(), "in.bin").is_some());
        assert!(content_cache::is_cached(At::new(&root, "in.bin")));
        let full = StaticContentCacheConfig {
            max_entries: 1,
            ..test_content_cfg()
        };
        let get = |name: &str| get_in(&full, name);
        assert!(get("big.bin").is_none(), "only opened");
        let held = get("mid.bin").expect("the budget is free");
        assert_eq!(C.load(Ordering::Relaxed), MID as u64, "counted");
        assert!(get("mid.bin").is_none(), "the budget is used up");
        assert_eq!(get("small.bin").map(|d| d.len()), Some(SMALL));
        assert_eq!(C.load(Ordering::Relaxed), MID as u64, "not counted");
        drop(held);
        assert_eq!(C.load(Ordering::Relaxed), 0);
        for name in ["mid.bin", "big.bin", "small.bin"] {
            assert!(!content_cache::is_cached(At::new(&root, name)), "{name}");
        }

        let content = Content {
            cfg: full,
            stamp: None,
        };
        let blocking = |name: &str| {
            let whole = Some((((&C, MID as u64), Encodings::default()), false));
            open_and_read(At::new(&root, name), None, &content, false, whole).unwrap()
        };
        assert!(matches!(blocking("big.bin"), Loaded::Open(_)));
        let held = blocking("mid.bin");
        assert!(matches!(&held, Loaded::File(_, d, false) if d.len() == MID));
        assert!(matches!(blocking("mid.bin"), Loaded::Open(_)));
        drop(held);
        assert_eq!(C.load(Ordering::Relaxed), 0);
    }

    /// B-1220: 同じ版（大きさ・時刻・inode）でも、有効期限が切れたら読み直して比べる。上書きの途中で読んだ本体は、その後の
    /// 要求で完成した中身に替わり、そこから作った圧縮結果も捨てる。時刻の新しいファイルの期限は 2 秒。中身が同じなら、同じ本体を
    /// 使い続ける。ワーカーの上の道（Linux）と offload の道の両方
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    #[serial_test::serial]
    // 理由付き allow: テストのフィクスチャの属性を読むだけ（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b1220_an_expired_body_of_the_same_version_is_read_again() {
        use crate::cache::compressed;
        use std::time::Duration;
        const LEN: usize = 200 * 1024;
        let (dir, root) = test_root();
        let cfg = test_content_cfg();
        for on_worker in [true, false] {
            let name = if on_worker { "worker.js" } else { "offload.js" };
            // 塊 1 つを超えた所だけが違う（書きかけ）
            let done: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
            let mut partial = done.clone();
            partial[LEN - 1] ^= 0xff;
            let path = write_file_in(dir.path(), name, &done);
            block_on_fresh_thread(|| {
                #[cfg(target_os = "linux")]
                if !on_worker {
                    crate::runtime::io::assume_nowait_unsupported();
                }
                let at = At::new(&root, name);
                let version =
                    FileEntry::from_open_metadata(name, &std::fs::metadata(&path).unwrap(), None)
                        .version();
                content_cache::stop_clock_at(
                    version
                        .modified
                        .max(version.id.changed_at())
                        .expect("the file has a time"),
                );
                // 書きかけを読んだ要求が、今のファイルと同じ版で入れた
                let Ok(Room::Reserved(place)) = content_cache::room(at, &cfg, version, true) else {
                    panic!("nothing is stored yet");
                };
                place.fill(at, Bytes::from(partial.clone()), &cfg, None, version);
                let compress = |out: &'static [u8]| {
                    compressed::get_or_compress(
                        at,
                        crate::config::AcceptedEncoding::Gzip,
                        6,
                        Default::default(),
                        Default::default(),
                        &cfg,
                        || out.to_vec(),
                    )
                    .expect("there is room")
                };
                assert_eq!(&compress(b"of partial")[..], b"of partial");
                let get = || match futures::executor::block_on(load(at, None, &cfg)) {
                    Some(StaticFileOutcome::File(_, data)) => data,
                    _ => panic!("the file is served from memory"),
                };
                assert!(get() == partial, "within two seconds the body is reused");
                assert_eq!(&compress(b"again")[..], b"of partial");

                // 変わったばかりのファイルなので、60 秒の設定でも 2 秒で読み直す
                content_cache::advance_clock(Duration::from_secs(2));
                let new = get();
                assert!(new == done, "{name}: the finished file is served");
                assert_eq!(&compress(b"of done")[..], b"of done", "{name}");

                // 中身が違ったので、版が落ち着いていても 2 秒でもう 1 度比べる。同じなら、次は設定の 60 秒。その後も同じ中身なら、
                // 本体も圧縮結果もそのまま
                content_cache::advance_clock(Duration::from_secs(2));
                assert_eq!(get().as_ptr(), new.as_ptr(), "{name}: compared again");
                content_cache::advance_clock(Duration::from_secs(59));
                assert_eq!(get().as_ptr(), new.as_ptr(), "{name}: still valid");
                content_cache::advance_clock(Duration::from_secs(2));
                assert_eq!(get().as_ptr(), new.as_ptr(), "{name}: confirmed");
                assert_eq!(&compress(b"again")[..], b"of done", "{name}");
            });
        }
    }

    /// B-1200: 開いた後に伸びた分は読まない
    #[test]
    fn b1200_a_file_that_grew_is_read_up_to_the_opened_length() {
        let (dir, root) = test_root();
        write_file_in(dir.path(), "grow.bin", b"0123456789");
        let (file, _) = root.open_file("grow.bin").unwrap();
        assert_eq!(read_into_bytes(&file, 4).as_deref(), Some(&b"0123"[..]));
    }

    /// B-932: 枠が尽きている間、64 KiB を超えるファイルは開いた fd で返る。抱えていた本文を落とすと、次は本体で
    /// 返る。ワーカーの上で読む道（Linux）と offload の道の両方を通す
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn b932_an_exhausted_budget_opens_the_file_until_a_body_is_dropped() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static C: AtomicU64 = AtomicU64::new(0);
        const LEN: usize = 200 * 1024;
        let (dir, root) = test_root();
        write_file_in(dir.path(), "band.bin", &vec![7u8; LEN]);
        let mut off = test_content_cfg();
        off.enabled = false;
        let whole = |_| Some((((&C, LEN as u64 + 1), Encodings::default()), false));
        // 本体か、開いた fd だけか
        let get = || {
            block_on_fresh_thread(|| {
                let at = At::new(&root, "band.bin");
                let f = get_static_file_in(ThisThread, at, None, &off, whole);
                match futures::executor::block_on(f).unwrap() {
                    StaticFileOutcome::File(_, data) => Some(data),
                    StaticFileOutcome::Open(info) => {
                        assert!(info.shared_file().is_some());
                        None
                    }
                    _ => panic!("unexpected outcome"),
                }
            })
        };
        let held = get().expect("the budget is free");
        assert_eq!(held.len(), LEN);
        assert_eq!(C.load(Ordering::Relaxed), LEN as u64);
        assert!(get().is_none(), "the budget is used up");
        drop(held);
        assert_eq!(C.load(Ordering::Relaxed), 0);
        assert!(get().is_some(), "the budget came back");

        let blocking = || {
            let at = At::new(&root, "band.bin");
            open_and_read(at, None, &uncached(), false, whole(None)).expect("the file opens")
        };
        let held = blocking();
        assert!(matches!(&held, Loaded::File(_, d, false) if d.len() == LEN));
        assert!(matches!(blocking(), Loaded::Open(_)));
        drop(held);
        assert!(matches!(blocking(), Loaded::File(..)));
    }

    /// B-936: 本体が要らないかもしれない要求では、64 KiB 超〜256 KiB のファイルを読まずに開く。見込みで変わるのはその大きさだけで、
    /// 本体のキャッシュに入る大きさ・64 KiB 以下は読み、256 KiB 超は開く
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn b936_only_midsize_files_follow_the_expectation() {
        const CHUNK: usize = crate::pool::BUF_SIZE;
        const UNIT: usize = 256 * 1024;
        let (dir, root) = test_root();
        for len in [CHUNK, CHUNK + 1, UNIT, UNIT + 1] {
            write_file_in(dir.path(), &format!("{len}.bin"), &vec![1u8; len]);
        }
        let mut off = test_content_cfg();
        off.enabled = false;
        let mut on = test_content_cfg();
        on.max_file_size_bytes = CHUNK as u64 + 1;
        // 本体を読んだか
        let read = |len: usize, cfg: &StaticContentCacheConfig, expected: bool| {
            block_on_fresh_thread(|| {
                let name = format!("{len}.bin");
                let need = if expected {
                    BodyNeed::Likely
                } else {
                    BodyNeed::Unlikely
                };
                let f = open_static_file(At::new(&root, &name), None, cfg, |_| need);
                match futures::executor::block_on(f).unwrap() {
                    StaticFileOutcome::File(_, data) => {
                        assert_eq!(data.len(), len);
                        true
                    }
                    StaticFileOutcome::Open(info) => {
                        assert!(info.shared_file().is_some());
                        false
                    }
                    _ => panic!("unexpected outcome"),
                }
            })
        };
        for (len, cfg, plain, unlikely) in [
            (CHUNK, &off, true, true),
            (CHUNK + 1, &off, true, false),
            (UNIT, &off, true, false),
            (UNIT + 1, &off, false, false),
            (CHUNK + 1, &on, true, true),
            (UNIT, &on, true, false),
        ] {
            assert_eq!(read(len, cfg, true), plain, "{len} expected");
            assert_eq!(read(len, cfg, false), unlikely, "{len} not expected");
        }
        // offload の道（枠を渡さない）
        let name = format!("{UNIT}.bin");
        let opened = open_and_read(At::new(&root, &name), None, &uncached(), false, None);
        assert!(matches!(opened, Some(Loaded::Open(_))));
    }

    /// B-948: 兄弟の表のあるルートは、受ける方式の兄弟が全部「無い」と分かるまでは開くだけにし（調べるのは `select`）、分かれば
    /// 元のファイルを開くのと一緒に読む。元のファイルが変わったら、前の結果を使わない
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    #[serial_test::serial]
    fn b948_a_route_with_the_table_reads_once_the_siblings_are_known_to_be_absent() {
        use crate::cache::ReadStamp;
        use crate::config::{AcceptedEncoding, Precompressed};
        const LEN: usize = 100 * 1024;
        let (dir, root) = test_root();
        write_file_in(dir.path(), "b948.js", &vec![1u8; LEN]);
        let mut off = test_content_cfg();
        off.enabled = false;
        let ofc = test_ofc();
        let need = BodyNeed::UnlessSibling([
            Some(AcceptedEncoding::Brotli),
            Some(AcceptedEncoding::Gzip),
            None,
        ]);
        // 本体を読んだか。開くだけなら、呼び出し側と同じく兄弟を選ぶ
        let read = |need: BodyNeed, accept: &[u8]| {
            block_on_fresh_thread(|| {
                let at = At::new(&root, "b948.js");
                let f = open_static_file(at, Some(&ofc), &off, |_| need);
                match futures::executor::block_on(f).unwrap() {
                    StaticFileOutcome::File(_, data) => Some(data.len()),
                    StaticFileOutcome::Open(info) => {
                        let sib = futures::executor::block_on(precompressed::select(
                            at,
                            info.file_size,
                            &info.validators,
                            info.version().id,
                            ReadStamp::default(),
                            &info.mime_type,
                            Some(accept),
                            Precompressed::parse(&["br", "gzip"]).unwrap(),
                            crate::static_response::no_compression(),
                            Some(&ofc),
                        ));
                        assert!(sib.is_none());
                        None
                    }
                    _ => panic!("unexpected outcome"),
                }
            })
        };
        // `br` だけを調べた表では、`gzip` も受ける要求はまだ分からない
        let br_only = BodyNeed::UnlessSibling([Some(AcceptedEncoding::Brotli), None, None]);
        assert_eq!(read(br_only, b"br"), None);
        assert_eq!(read(br_only, b"br"), Some(LEN));
        assert_eq!(read(need, b"br, gzip"), None);
        assert_eq!(read(need, b"br, gzip"), Some(LEN));
        write_file_in(dir.path(), "b948.js", &vec![2u8; LEN + 1]);
        assert_eq!(read(need, b"br, gzip"), None);
        assert_eq!(read(need, b"br, gzip"), Some(LEN + 1));
    }

    /// B-948: 兄弟の表の知識で決めた丸ごと読みは、引いた版にだけ有効（offload の道は開く前に前の版の同一性で引くので、開いた
    /// ファイルが違えば開くだけにする）。ほかの理由で決めた丸ごと読みは版によらない。Linux 以外は常に通る道を、どの OS でも通す
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn b948_a_whole_read_decided_by_the_table_holds_only_for_that_version() {
        use crate::config::AcceptedEncoding;
        use std::sync::atomic::{AtomicU64, Ordering};
        static C: AtomicU64 = AtomicU64::new(0);
        const LEN: usize = 100 * 1024;
        let (dir, root) = test_root();
        write_file_in(dir.path(), "b948v.js", &vec![1u8; LEN]);
        let at = At::new(&root, "b948v.js");
        let Some(Loaded::Open(entry)) = open_and_read(at, None, &uncached(), false, None) else {
            panic!("without a budget the file is only opened");
        };
        let prev = entry.reusable();
        let open = |siblings: Encodings, by_table: bool| {
            let whole = (((&C, u64::MAX), siblings), by_table);
            open_and_read(at, Some(&prev), &uncached(), false, Some(whole)).expect("the file opens")
        };
        let none = Encodings::default();
        let gzip: Encodings = [Some(AcceptedEncoding::Gzip), None, None];
        // 同じ版: どれも丸ごと
        assert!(matches!(open(none, true), Loaded::File(_, d, false) if d.len() == LEN));
        write_file_in(dir.path(), "b948v.js", &vec![2u8; LEN + 1]);
        let Loaded::Open(info) = open(none, true) else {
            panic!("the table was asked about the previous version");
        };
        assert!(info.shared_file().is_some());
        assert_eq!(C.load(Ordering::Relaxed), 0, "nothing stays reserved");
        assert!(matches!(open(none, false), Loaded::File(_, d, false) if d.len() == LEN + 1));
        assert!(matches!(open(gzip, false), Loaded::File(_, d, true) if d.len() == LEN + 1));
    }

    /// B-948: 兄弟が本体のキャッシュに入る大きさなら入れる（元のファイルは入らない大きさ）。監視の世代が進んでいたら、見つけた兄弟を
    /// 使わない（B-584）
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    #[serial_test::serial]
    fn b948_a_found_sibling_is_cached_and_checked_against_the_route() {
        use crate::cache::ReadStamp;
        use crate::config::{AcceptedEncoding, Precompressed};
        let (dir, root) = test_root();
        write_file_in(dir.path(), "b948s.js", &vec![1u8; 100 * 1024]);
        write_file_in(dir.path(), "b948s.js.br", &vec![2u8; 1000]);
        let gen = crate::cache::watch::WatchGen::for_test();
        let cfg = StaticContentCacheConfig {
            max_file_size_bytes: 80 * 1024,
            watch: true,
            watch_gen: Some(gen),
            ..test_content_cfg()
        };
        // 使う兄弟の本体の長さ
        let take = |bump: bool| {
            block_on_fresh_thread(|| {
                let at = At::new(&root, "b948s.js");
                let read = ReadStamp::of_route(None, &cfg);
                let need = BodyNeed::UnlessSibling([Some(AcceptedEncoding::Brotli), None, None]);
                let f = open_static_file(at, None, &cfg, |_| need);
                let Some(StaticFileOutcome::Sibling(info, found)) = futures::executor::block_on(f)
                else {
                    panic!("the sibling is found");
                };
                assert!(info.shared_file().is_some());
                if bump {
                    gen.bump_for_test();
                }
                let pre = Precompressed::parse(&["br"]).unwrap();
                let none = crate::static_response::no_compression();
                match precompressed::accept_found(&info, read, Some(b"br"), pre, none, *found) {
                    Some(precompressed::SiblingContent::Whole(data, sib)) => {
                        assert!(sib.validators().etag.ends_with(b"-br\""));
                        assert_eq!(&sib.validators().full_length[..], b"1000");
                        Some(data.len())
                    }
                    Some(_) => panic!("a small sibling is read whole"),
                    None => None,
                }
            })
        };
        assert_eq!(take(false), Some(1000));
        assert!(content_cache::is_cached(At::new(&root, "b948s.js.br")));
        assert!(!content_cache::is_cached(At::new(&root, "b948s.js")));
        assert_eq!(take(true), None);
    }

    fn sent(o: Option<StaticFileOutcome>) -> Option<Got> {
        Some(match o? {
            StaticFileOutcome::File(info, data) => Got::File(info.into_entry(), data),
            StaticFileOutcome::Directory(info) => Got::Directory(info.into_entry()),
            StaticFileOutcome::Open(..)
            | StaticFileOutcome::Alone(..)
            | StaticFileOutcome::Sibling(..) => {
                panic!("the body is read, and no sibling is looked for")
            }
        })
    }

    /// 本体の要る要求（ふつうの GET）として開いて読む
    async fn load(
        at: At<'_>,
        ofc: Option<&OpenFileCacheConfig>,
        content_cfg: &StaticContentCacheConfig,
    ) -> Option<StaticFileOutcome> {
        open_static_file(at, ofc, content_cfg, |_| BodyNeed::Likely).await
    }

    fn get(
        at: At<'_>,
        ofc: &OpenFileCacheConfig,
        content_cfg: &StaticContentCacheConfig,
    ) -> Option<Got> {
        block_on_fresh_thread(|| {
            sent(futures::executor::block_on(load(
                at,
                Some(ofc),
                content_cfg,
            )))
        })
    }

    /// open_file_cache だけ（本体キャッシュ無し）のルートで本体を読み直すとき、前のエントリの MIME・検証子を
    /// 作り直さずに引き継ぎ、大きさが変われば検証子だけ作り直すこと（要求ごとの組み立てを増やさない）
    #[test]
    fn reread_reuses_mime_and_validators_until_file_changes() {
        let (dir, root) = test_root();
        write_file_in(dir.path(), "reuse-validators.txt", b"one");
        let at = At::new(&root, "reuse-validators.txt");
        let ofc = test_ofc();
        let content_cfg = StaticContentCacheConfig {
            enabled: false,
            ..test_content_cfg()
        };
        let info = |o: Option<Got>| match o {
            Some(Got::File(info, _)) => info,
            _ => panic!("expected a file"),
        };
        let first = info(get(at, &ofc, &content_cfg));
        let second = info(get(at, &ofc, &content_cfg));
        assert!(Arc::ptr_eq(&first.validators, &second.validators));
        assert!(Arc::ptr_eq(&first.mime_type, &second.mime_type));
        assert_eq!(&first.validators.full_length[..], b"3");

        write_file_in(dir.path(), "reuse-validators.txt", b"longer");
        let third = info(get(at, &ofc, &content_cfg));
        assert!(!Arc::ptr_eq(&first.validators, &third.validators));
        assert!(Arc::ptr_eq(&first.mime_type, &third.mime_type));
        assert_eq!(&third.validators.full_length[..], b"6");
        assert_eq!(&third.validators.content_type[..], b"text/plain");
    }

    /// 本体キャッシュに無い本体は、メタデータと同じ fd から読み、メタデータと本体が同じ版になること（B-349）。
    /// 差し替え（`mv`）でも、同じ inode のままの上書き（`cp`）でも、返す大きさと中身が揃う
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn content_miss_reopens_and_returns_one_version() {
        let (dir, root) = test_root();
        let ofc = test_ofc();
        let content_cfg = test_content_cfg();
        let fetch = |rel: &str| match get(At::new(&root, rel), &ofc, &content_cfg) {
            Some(Got::File(meta, data)) => {
                assert_eq!(meta.file_size, data.len() as u64, "{rel}: one version");
                data
            }
            _ => panic!("expected a file"),
        };

        // `mv` での差し替え: 本体キャッシュから消えると、開き直して新しい版のメタデータと本体を一緒に返す
        let path = write_file_in(dir.path(), "b349.txt", b"AAAA");
        assert_eq!(&fetch("b349.txt")[..], b"AAAA");
        let tmp = write_file_in(dir.path(), ".b349.tmp", b"BBBBBBBB");
        std::fs::rename(&tmp, &path).unwrap();
        content_cache::invalidate(At::new(&root, "b349.txt"));
        assert_eq!(&fetch("b349.txt")[..], b"BBBBBBBB");

        // 同じ inode のままの上書き（`cp`）
        write_file_in(dir.path(), "b349-inplace.txt", b"CCCC");
        assert_eq!(&fetch("b349-inplace.txt")[..], b"CCCC");
        write_file_in(dir.path(), "b349-inplace.txt", b"DDDDDD");
        content_cache::invalidate(At::new(&root, "b349-inplace.txt"));
        assert_eq!(&fetch("b349-inplace.txt")[..], b"DDDDDD");
    }

    /// B-624: 消して同じ名前で作り直したファイルが前の inode の番号を受け継ぎ、大きさと更新時刻も同じでも、前のファイルとは
    /// 別のファイルとして扱う（監視の無いルート）。以前はどのファイルかが装置と inode だけだったので、open_file_cache の
    /// 有効期限が切れて開き直した後も、本体キャッシュは同じ版とみなして前の本体を残し（B-496 の近道）、圧縮結果のキャッシュは
    /// 前の圧縮結果を返した。
    ///
    /// inode の番号を使い回すかはファイルシステムによる（tmpfs・btrfs は使い回さない）。一時ディレクトリで使い回されなければ
    /// ソースの木の下でもう 1 度試し、どちらでも使い回されなければ確かめずに終わる（その旨を出力する）
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_file_recreated_with_the_same_inode_size_and_mtime_is_another_file() {
        let in_tmp = tempdir().unwrap();
        if recreated_file_is_another_file(in_tmp.path()) {
            return;
        }
        let in_tree = tempfile::Builder::new()
            .prefix(".b624-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        if !recreated_file_is_another_file(in_tree.path()) {
            eprintln!("B-624: not exercised: no file system gave the inode number back");
        }
    }

    /// `a_file_recreated_with_the_same_inode_size_and_mtime_is_another_file` の本体。`dir` で inode の番号が使い回されて
    /// 確かめられたら真
    #[cfg(unix)]
    // 理由付き allow: 試験のフィクスチャ（ファイルを消して作り直し、属性を読む。時計の刻みを待つ）。データプレーンではない
    #[allow(clippy::disallowed_methods)]
    fn recreated_file_is_another_file(dir: &Path) -> bool {
        use crate::cache::{compressed, FileId, ReadStamp};
        use crate::config::AcceptedEncoding;
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, SystemTime};

        let root = StaticRoot::open_dir_for_test(dir);
        let name = "b624.js";
        let at = At::new(&root, name);
        let ofc = test_ofc();
        let cfg = test_content_cfg();
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // 書いて更新時刻を `t` に揃え、属性を返す
        let put = |rel: &str, content: &[u8]| {
            let path = write_file_in(dir, rel, content);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(t)
                .unwrap();
            std::fs::metadata(&path).unwrap()
        };
        let body = |o: Option<Got>| match o {
            Some(Got::File(_, data)) => String::from_utf8_lossy(&data).into_owned(),
            _ => panic!("expected a file"),
        };
        let compress = |ident, out: &'static [u8]| {
            compressed::get_or_compress(
                at,
                AcceptedEncoding::Gzip,
                1,
                ident,
                ReadStamp::default(),
                &cfg,
                || out.to_vec(),
            )
            .expect("there is room")
        };
        let ident = |m: &std::fs::Metadata| {
            let secs = m
                .modified()
                .unwrap()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            compressed::file_ident(m.len(), Some(secs), FileId::of(m))
        };

        let old = put(name, b"old-content-1");
        assert_eq!(body(get(at, &ofc, &cfg)), "old-content-1");
        assert_eq!(
            &compress(ident(&old), b"compressed-old")[..],
            b"compressed-old"
        );

        // open_file_cache のエントリが外れる（有効期限が切れたのを無効化で代える）と開いた fd が閉じ、消せば inode の番号が
        // 空く（fd が開いている間は番号は空かない）
        file_cache::invalidate_file_cache(at);
        // 消して、前の inode の番号を受け継ぐまで作る（受け継がなかったファイルは残して、空いた番号の小さい方を埋める）
        std::fs::remove_file(dir.join(name)).unwrap();
        // 変更時刻はカーネルの時計の刻み（数 ms）で進むので、刻みをまたぐ（同じ刻みの中の作り直しは見分けない。票に書いた）
        std::thread::sleep(Duration::from_millis(20));
        let mut new = None;
        for i in 0..256 {
            let filler = format!("b624-filler-{i}");
            let m = put(&filler, b"new-content-2");
            if m.ino() == old.ino() {
                std::fs::rename(dir.join(&filler), dir.join(name)).unwrap();
                new = Some(std::fs::metadata(dir.join(name)).unwrap());
                break;
            }
        }
        let Some(new) = new else {
            return false;
        };
        assert_eq!(
            (new.ino(), new.len(), new.modified().unwrap()),
            (old.ino(), old.len(), old.modified().unwrap()),
            "the same inode number, size and modification time"
        );
        // 開き直すと新しい本体を読み、以後も本体キャッシュから新しい本体を返す（以前は同じ版とみなして前の本体を
        // 返し続けた）
        assert_eq!(
            body(get(at, &ofc, &cfg)),
            "new-content-2",
            "the re-created file is read, not the old body"
        );
        assert_eq!(
            body(get(at, &ofc, &cfg)),
            "new-content-2",
            "the content cache keeps the body of the re-created file"
        );
        // 圧縮結果のキャッシュ: 前のファイルの圧縮結果を返さない
        assert_eq!(
            String::from_utf8_lossy(&compress(ident(&new), b"compressed-new")),
            "compressed-new"
        );
        assert_ne!(
            FileId::of(&old),
            FileId::of(&new),
            "a re-created file is another file"
        );
        true
    }

    /// HTTP/1.1 の配信（open_file_cache のエントリの fd で送る）と HTTP/2・HTTP/3 の経路が同じファイルを使っても、
    /// エントリの fd と大きさが同じ版のままであること（B-348）
    #[cfg(unix)]
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn content_path_keeps_an_fd_in_the_open_file_cache_entry() {
        use std::os::unix::fs::FileExt;
        let (dir, root) = test_root();
        let ofc = test_ofc();
        // 本体キャッシュの無いルート（要求ごとに開いて読む）
        let content_cfg = StaticContentCacheConfig {
            enabled: false,
            ..test_content_cfg()
        };
        let entry = |rel: &str| {
            block_on_fresh_thread(|| {
                futures::executor::block_on(file_cache::get_file_info_with_config(
                    At::new(&root, rel),
                    Some(&ofc),
                ))
                .map(CachedFileInfo::into_entry)
            })
            .expect("an open_file_cache entry")
        };
        let fast = |rel: &str| match get(At::new(&root, rel), &ofc, &content_cfg) {
            Some(Got::File(_, data)) => data,
            _ => panic!("expected a file"),
        };
        // エントリの fd から読む（HTTP/1.1 と同じくオフセット指定）
        let body = |info: &FileEntry| {
            let f = info.shared_file().expect("the entry holds an fd");
            let mut buf = vec![0u8; info.file_size as usize + 8];
            let n = f.read_at(&mut buf, 0).unwrap();
            buf.truncate(n);
            buf
        };

        // HTTP/2・HTTP/3 が先: エントリは開いた fd を持つ
        write_file_in(dir.path(), "b348-fast-first.txt", b"one");
        assert_eq!(&fast("b348-fast-first.txt")[..], b"one");
        assert_eq!(body(&entry("b348-fast-first.txt")), b"one");

        // HTTP/1.1 が先: 同じ版を読み直す経路は、エントリを作り直しても HTTP/1.1 が開いた fd を引き継ぐ
        let path = write_file_in(dir.path(), "b348.txt", b"AAAA");
        let h1 = entry("b348.txt");
        assert_eq!(&fast("b348.txt")[..], b"AAAA");
        assert!(Arc::ptr_eq(
            h1.shared_file().expect("the entry holds an fd"),
            entry("b348.txt")
                .shared_file()
                .expect("the entry holds an fd")
        ));

        // `mv` での差し替え（inode が変わる）: 有効期限内のエントリは古い版のまま、大きさと中身が揃う
        let tmp = write_file_in(dir.path(), ".b348.tmp", b"BBBBBBBB");
        std::fs::rename(&tmp, &path).unwrap();
        let stale = entry("b348.txt");
        assert_eq!(stale.file_size, 4);
        assert_eq!(body(&stale), b"AAAA");
        // 本体を読む経路は新しい版を読み、新しい版の fd でエントリを置き換える
        assert_eq!(&fast("b348.txt")[..], b"BBBBBBBB");
        let fresh = entry("b348.txt");
        assert_eq!(fresh.file_size, 8);
        assert_eq!(body(&fresh), b"BBBBBBBB");
    }

    /// 内容とサイズを正しく返すこと。
    #[test]
    fn returns_correct_content_and_size() {
        let (dir, root) = test_root();
        write_file_in(dir.path(), "hello.txt", b"hello, world");
        match get(
            At::new(&root, "hello.txt"),
            &test_ofc(),
            &test_content_cfg(),
        )
        .expect("既存ファイルは取得できるべき")
        {
            Got::File(meta, data) => {
                assert_eq!(meta.file_size, 12);
                assert_eq!(data.as_ref(), b"hello, world");
            }
            _ => panic!("通常ファイルは File を返すべき"),
        }
    }

    /// 存在しないファイルは `None` になること。
    #[test]
    fn nonexistent_file_returns_none() {
        let (_dir, root) = test_root();
        assert!(get(
            At::new(&root, "does_not_exist.txt"),
            &test_ofc(),
            &test_content_cfg()
        )
        .is_none());
    }

    /// 本改修の肝: 両方のキャッシュがヒットしている場合、`open_static_file`
    /// は `runtime::offload::offload` を **1 回も**呼ばないこと。
    ///
    /// 当たったことは本体で確かめる（1 回目の後にディスクの中身を書き換え、2 回目はキャッシュの中身が返る）。Linux は
    /// キャッシュに無くてもワーカーの上で開いて読む（F-304）ので、offload の回数だけでは外れても 0 回のまま。
    // 本体キャッシュはプロセスに 1 つで、全体を空にする試験が 1 回目と 2 回目の間に走ると 2 回目は本体を読み直す（Linux 以外は
    // offload 1 回。B-621 の 6 回目: `content_cache` の `public_api_smoke_test` が空にして、NetBSD の `cargo test --lib` で
    // 1 度落ちた。7 回目にその試験は自分の写しを空にするようにした）。全体を空にするしかない試験と同じ既定グループ
    // （引数なし `#[serial]`）で直列にする
    #[test]
    #[serial_test::serial]
    fn both_cache_hit_calls_offload_zero_times() {
        let (dir, root) = test_root();
        write_file_in(dir.path(), "cached.txt", b"cached payload");
        let at = At::new(&root, "cached.txt");
        let ofc = test_ofc();
        let content_cfg = test_content_cfg();

        // 1 回目の取得で両方のキャッシュへ入る
        let warmup = block_on_fresh_thread(|| {
            reset_offload_call_count();
            let r = futures::executor::block_on(load(at, Some(&ofc), &content_cfg));
            (sent(r), offload_call_count())
        });
        assert!(warmup.0.is_some());
        // Linux はカーネルのキャッシュにあればワーカーの上で開いて読む（0 回）。ほかの OS は 1 回
        #[cfg(not(target_os = "linux"))]
        assert_eq!(warmup.1, 1, "初回アクセスは offload 1 回");
        // 同じ大きさの別の中身にする（2 回目に読み直せばこちらが返る）
        write_file_in(dir.path(), "cached.txt", b"edited payload");

        // 2 回目: 両方のキャッシュがヒットするので offload は一切呼ばれないはず。
        let (result, call_count) = block_on_fresh_thread(|| {
            reset_offload_call_count();
            let r = futures::executor::block_on(load(at, Some(&ofc), &content_cfg));
            (sent(r), offload_call_count())
        });
        match result.expect("キャッシュヒットでも値は返るべき") {
            Got::File(meta, data) => {
                assert_eq!(
                    data.as_ref(),
                    b"cached payload",
                    "2 回目は本体キャッシュから返す（ディスクを読み直していない。offload {call_count} 回）"
                );
                assert_eq!(meta.file_size, 14);
            }
            _ => panic!("通常ファイルは File を返すべき"),
        }
        assert_eq!(
            call_count, 0,
            "両キャッシュヒット時は offload を 1 回も呼んではならない"
        );
    }

    /// `static_file_cache` の上限（`max_file_size_bytes`）を超える場合、本体は
    /// キャッシュされないがレスポンス自体は正しく返ること。
    #[test]
    fn oversized_file_not_cached_but_response_correct() {
        let (dir, root) = test_root();
        let payload = vec![0xABu8; 4096];
        write_file_in(dir.path(), "big.bin", &payload);
        let at = At::new(&root, "big.bin");
        let ofc = test_ofc();
        let mut content_cfg = test_content_cfg();
        content_cfg.max_file_size_bytes = 1024; // ファイルより小さい上限

        for _ in 0..2 {
            let (meta, data) = match get(at, &ofc, &content_cfg)
                .expect("上限超過でも読み込み自体は成功するべき")
            {
                Got::File(meta, data) => (meta, data),
                _ => panic!("通常ファイルは File を返すべき"),
            };
            assert_eq!(meta.file_size, 4096);
            assert_eq!(data.as_ref(), payload.as_slice());
            // 版を問わずにエントリの有無を見る（B-349 の版の照合で見落とさない）
            assert!(
                !content_cache::is_cached(at),
                "max_file_size_bytes を超えるファイルは本体キャッシュへ挿入されない"
            );
        }
    }

    /// B-621: 要求はそのルートのハンドルの下だけを開く。隣のルートのファイルへ `..`・絶対シンボリックリンク・
    /// 相対シンボリックリンクで出ようとしても開かず、本体を読まない（キャッシュにも入らない）。ルートの中を指す
    /// リンクは開ける（絶対リンクはルートの実体のパスで書いたもの。一時ディレクトリの別名〈macOS の `/var/...` と
    /// `/private/var/...`〉・ルートを指すリンクを通るパスで書いたものは断る。B-621 の 4 回目）
    #[cfg(unix)]
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn a_route_never_opens_outside_its_own_root() {
        let dir = tempdir().unwrap();
        // ルートの実体のパス（中を指す絶対リンクはこれで書く）
        let base = dir.path().canonicalize().unwrap();
        let a = base.join("a");
        let b = base.join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let secret = write_file_in(&b, "secret.txt", b"route b secret");
        write_file_in(&a, "inside.txt", b"inside");
        std::os::unix::fs::symlink(&secret, a.join("abs_link")).unwrap();
        std::os::unix::fs::symlink("../b/secret.txt", a.join("rel_link")).unwrap();
        std::os::unix::fs::symlink(a.join("inside.txt"), a.join("abs_inside")).unwrap();
        std::os::unix::fs::symlink("inside.txt", a.join("rel_inside")).unwrap();
        // ルートの別名（ルートを指すリンク）を通る絶対リンク: 先はルートの中のファイルでも、実体のパスで始まらない
        std::os::unix::fs::symlink(&a, base.join("alias_a")).unwrap();
        std::os::unix::fs::symlink(base.join("alias_a/inside.txt"), a.join("abs_alias")).unwrap();
        let root_a = StaticRoot::open_dir_for_test(&a);
        let ofc = test_ofc();
        let content_cfg = test_content_cfg();
        for rel in [
            "../b/secret.txt",
            "abs_link",
            "rel_link",
            "/b/secret.txt",
            "abs_alias",
        ] {
            let at = At::new(&root_a, rel);
            assert!(
                get(at, &ofc, &content_cfg).is_none(),
                "{rel} must not open outside the route's root"
            );
            assert!(!content_cache::is_cached(at), "{rel}");
        }
        for rel in ["abs_inside", "rel_inside"] {
            match get(At::new(&root_a, rel), &ofc, &content_cfg) {
                Some(Got::File(_, data)) => assert_eq!(&data[..], b"inside"),
                _ => panic!("{rel}: a link inside the root opens"),
            }
        }
    }

    /// B-305・B-621: 入れ子のルート（外側 `outer`・内側 `outer/nested`）では、内側のルートの相対シンボリックリンクで
    /// 外側のルートのファイル（内側の外）を開けない。外側のルートの中のファイルは外側のハンドルで開ける。同じファイルでも
    /// ハンドルごとに別のエントリになる
    #[cfg(unix)]
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn nested_root_link_cannot_escape_through_outer_root() {
        let (dir, outer) = test_root();
        let nested_dir = dir.path().join("nested");
        std::fs::create_dir(&nested_dir).unwrap();
        write_file_in(dir.path(), "outer_secret.txt", b"outer secret");
        write_file_in(&nested_dir, "page.txt", b"page");
        std::os::unix::fs::symlink("../outer_secret.txt", nested_dir.join("link")).unwrap();
        let nested = StaticRoot::open_dir_for_test(&nested_dir);
        let ofc = test_ofc();
        let content_cfg = test_content_cfg();
        assert!(get(At::new(&nested, "link"), &ofc, &content_cfg).is_none());
        assert!(matches!(
            get(At::new(&outer, "outer_secret.txt"), &ofc, &content_cfg),
            Some(Got::File(..))
        ));
        // 外側のハンドルで開いた nested/page.txt は内側のハンドルのエントリにならない
        assert!(matches!(
            get(At::new(&outer, "nested/page.txt"), &ofc, &content_cfg),
            Some(Got::File(..))
        ));
        assert!(!content_cache::is_cached(At::new(&nested, "page.txt")));
        assert!(file_cache::get_file_cache()
            .peek_with_config(At::new(&nested, "page.txt"), Some(&ofc))
            .is_none());
    }

    /// T2（B-621。C2）: 外側のルート（`site`）のハンドルで開いて 4 つのキャッシュ（open_file_cache・静的コンテンツキャッシュ・
    /// 圧縮結果・事前圧縮の兄弟の表）へ入れた `public/x` を、後から作った内側のルート（`site/public`）のハンドルの `x` は
    /// 引かない（キャッシュのキーはハンドルの id。設定の読み込みの片付けと要求の入れる順に依らない）。
    ///
    /// 以前（取り下げた表の方式）は、内側のルートが表に入る前に外側の要求が入れたエントリを、内側のルートの要求が引けた
    // 外側のハンドルで入れた本体が残っていることを確かめるので、本体キャッシュを空にする試験と直列にする（上の
    // `both_cache_hit_calls_offload_zero_times` と同じ。B-621 の 6 回目）
    #[test]
    #[serial_test::serial]
    // 理由付き allow: テストのフィクスチャ（兄弟のファイルを消す）であり、データプレーンではない
    #[allow(clippy::disallowed_methods)]
    fn entries_opened_through_an_outer_handle_are_not_seen_by_an_inner_handle() {
        use crate::config::{AcceptedEncoding, Precompressed};
        let (dir, site) = test_root();
        let public = dir.path().join("public");
        std::fs::create_dir(&public).unwrap();
        write_file_in(&public, "x.js", b"outer-opened");
        write_file_in(&public, "x.js.br", b"outer-br");
        let ofc = test_ofc();
        let content_cfg = test_content_cfg();
        let outer = At::new(&site, "public/x.js");
        let Some(Got::File(info, data)) = get(outer, &ofc, &content_cfg) else {
            panic!("the outer handle opens public/x.js");
        };
        assert_eq!(&data[..], b"outer-opened");
        let ident = super::super::compressed::file_ident(
            info.file_size,
            info.validators.mtime_secs,
            info.version().id,
        );
        let read = super::super::ReadStamp::of_route(Some(&ofc), &content_cfg);
        let compressed = |at: At<'_>, body: &'static [u8]| {
            super::super::compressed::get_or_compress(
                at,
                AcceptedEncoding::Gzip,
                1,
                ident,
                read,
                &content_cfg,
                || body.to_vec(),
            )
            .expect("there is room")
        };
        assert_eq!(&compressed(outer, b"outer-gzip")[..], b"outer-gzip");
        let pre = Precompressed::parse(&["br"]).unwrap();
        let compression = crate::config::CompressionConfig::default();
        let select = |at: At<'_>| {
            block_on_fresh_thread(|| {
                futures::executor::block_on(super::super::precompressed::select(
                    at,
                    info.file_size,
                    &info.validators,
                    info.version().id,
                    read,
                    &info.mime_type,
                    Some(b"br"),
                    pre,
                    &compression,
                    Some(&ofc),
                ))
                .is_some()
            })
        };
        assert!(select(outer), "the outer handle finds the sibling");
        assert!(content_cache::is_cached(outer));

        // 内側のルートのハンドルを作る（同じディレクトリ・同じファイル）
        let inner_root = StaticRoot::open_dir_for_test(&public);
        let inner = At::new(&inner_root, "x.js");
        assert!(!content_cache::is_cached(inner), "static content cache");
        assert!(
            file_cache::get_file_cache()
                .peek_with_config(inner, Some(&ofc))
                .is_none(),
            "open_file_cache"
        );
        assert_eq!(
            &compressed(inner, b"inner-gzip")[..],
            b"inner-gzip",
            "compressed cache"
        );
        // 兄弟を消しても外側の表のエントリを使わない（内側のハンドルで探し直して、無い）
        std::fs::remove_file(public.join("x.js.br")).unwrap();
        assert!(!select(inner), "precompressed table");
    }

    /// ディレクトリを指す名前を渡すと `Directory` が返り、本体は読まれないこと。
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn directory_returns_without_reading_body() {
        let (dir, root) = test_root();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        let at = At::new(&root, "subdir");
        match get(at, &test_ofc(), &test_content_cfg())
            .expect("ディレクトリも解決自体は成功するべき")
        {
            Got::Directory(meta) => assert!(!meta.is_file),
            _ => panic!("ディレクトリは Directory を返すべき"),
        }
        assert!(
            !content_cache::is_cached(at),
            "ディレクトリの場合は本体を読んでいないので content cache にも入らない"
        );
        // ルートそのもの（空の名前）もディレクトリ
        assert!(matches!(
            get(At::new(&root, ""), &test_ofc(), &test_content_cfg()),
            Some(Got::Directory(_))
        ));
    }

    /// ディレクトリルートの下の通常ファイルへのアクセスは offload が 1 回以内で済むこと（B-65 続き）。
    #[test]
    fn directory_route_file_access_calls_offload_once() {
        let (dir, root) = test_root();
        write_file_in(dir.path(), "page.html", b"<html>ok</html>");
        let ofc = test_ofc();
        let content_cfg = test_content_cfg();

        let (result, call_count) = block_on_fresh_thread(|| {
            reset_offload_call_count();
            let r = futures::executor::block_on(load(
                At::new(&root, "page.html"),
                Some(&ofc),
                &content_cfg,
            ));
            (sent(r), offload_call_count())
        });
        match result.expect("ルートの下のファイルは取得できるべき") {
            Got::File(_, data) => assert_eq!(data.as_ref(), b"<html>ok</html>"),
            Got::Directory(_) => panic!("ファイルのはずが Directory になった"),
        }
        // F-304: Linux は経路・属性・本体がカーネルのキャッシュにあればワーカーの上で開いて読むので 0 回
        // （RESOLVE_CACHED・RWF_NOWAIT の無いカーネル・ファイルシステムでは 1 回）
        #[cfg(target_os = "linux")]
        assert!(call_count <= 1, "{call_count}");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(call_count, 1);
    }

    /// F-304: ルートの下の（キャッシュにある）ファイルはワーカーの上で開け、属性が `metadata` と一致し、
    /// 返す fd は `O_NONBLOCK` を外してあること。`RESOLVE_CACHED` の無いカーネル（5.12 未満）では `None`（offload の経路）
    #[cfg(target_os = "linux")]
    #[test]
    fn open_cached_opens_a_file_with_matching_attributes() {
        use std::os::unix::io::AsRawFd;
        let (dir, root) = test_root();
        let path = write_file_in(dir.path(), "f304_cached.txt", b"cached open");
        // 理由付き allow: テストの比較対象（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        let meta = std::fs::metadata(&path).unwrap();
        let Some(res) = root.open_cached("f304_cached.txt") else {
            eprintln!("skip: RESOLVE_CACHED is not available on this kernel");
            return;
        };
        let (file, st) = res.expect("a cached file under the root opens");
        assert!(st.is_file);
        assert_eq!(st.len, 11);
        assert_eq!(st.modified, meta.modified().ok());
        // SAFETY: 開いている fd の状態フラグを読むだけ
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(
            flags & libc::O_NONBLOCK,
            0,
            "regular files keep blocking semantics"
        );
        let mut buf = [0u8; 11];
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut buf, 0).unwrap();
        assert_eq!(&buf, b"cached open");
    }

    /// F-304: HTTP/2・HTTP/3 の静的配信（本体キャッシュ無し）は、ページキャッシュにある本体をワーカーの上で読み
    /// （offload 0 回）、ページキャッシュを捨てた後は offload で同じ中身を読むこと
    #[cfg(target_os = "linux")]
    #[test]
    fn content_path_reads_on_worker_and_falls_back_after_page_cache_drop() {
        use std::os::unix::io::AsRawFd;
        let (dir, root) = test_root();
        let payload: Vec<u8> = (0..70_000u32).map(|i| (i % 253) as u8).collect();
        let file_path = write_file_in(dir.path(), "f304_body.bin", &payload);
        let ofc = test_ofc();
        let content_cfg = StaticContentCacheConfig {
            enabled: false,
            ..test_content_cfg()
        };
        let fetch = || {
            block_on_fresh_thread(|| {
                reset_offload_call_count();
                let r = futures::executor::block_on(load(
                    At::new(&root, "f304_body.bin"),
                    Some(&ofc),
                    &content_cfg,
                ));
                (sent(r), offload_call_count())
            })
        };
        let body = |r: Option<Got>| match r {
            Some(Got::File(_, data)) => data,
            _ => panic!("a regular file under the route must be served"),
        };
        let (r, worker_calls) = fetch();
        assert_eq!(body(r).as_ref(), payload.as_slice());
        // 理由付き allow: テストのフィクスチャ（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        let f = std::fs::File::open(&file_path).unwrap();
        f.sync_all().unwrap();
        // SAFETY: 開いている fd への助言だけ（書き戻し済みのページは特権なしで捨てられる）
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
        let (r, _) = fetch();
        assert_eq!(body(r).as_ref(), payload.as_slice());
        // ページキャッシュにある本体はワーカーの上で読む（RESOLVE_CACHED・RWF_NOWAIT の無い環境は 1 回）
        assert!(worker_calls <= 1, "{worker_calls}");
    }

    /// F-304: 名前付きパイプは相手を待たずに開け（ワーカーを止めない）、通常ファイルとして扱わないこと
    #[cfg(target_os = "linux")]
    #[test]
    fn open_cached_does_not_block_on_fifo() {
        let (dir, root) = test_root();
        let fifo = dir.path().join("f304_fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: NUL 終端のパスで名前付きパイプを作るだけ
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let r2 = Arc::clone(&root);
        std::thread::spawn(move || {
            let r = r2
                .open_cached("f304_fifo")
                .map(|r| r.map(|(_, st)| st.is_file));
            let _ = tx.send(r.map(|r| r.ok()));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("opening a FIFO must not wait for a writer");
        // 開けたなら通常ファイルではない（RESOLVE_CACHED の無いカーネルでは None）
        assert!(matches!(got, None | Some(Some(false))), "{got:?}");
    }
}

//! 静的配信のキャッシュのワーカーごとの索引（F-361）。
//!
//! 静的配信の 4 つのキャッシュ（open_file_cache・静的コンテンツキャッシュ・圧縮結果のキャッシュ・事前圧縮の兄弟の表）は、
//! エントリの実体をプロセスに 1 つの共有の表（ストア。ミスの経路・掃除・統計だけが触る）に置き、各データプレーンの
//! ワーカーは自分のスレッドの索引（ここ）にエントリへの参照を 1 つずつ持つ。キャッシュに当たる要求が触るのは、この
//! スレッドの索引と、エントリの変わらない中身の読み取り・エントリの `dead` の読み取り（1 回）・監視しているルートの
//! 世代の読み取りだけで、ロック・全ワーカーが共有する原子的な書き込み（参照カウントの増減を含む）は無い。
//!
//! - **鍵**: ルートのハンドルの id と名前のハッシュ（[`KeyHash`]。このスレッドの種で求める）。索引は鍵の u64 だけを持ち、
//!   当たったエントリが本当にその名前のものかは、エントリが持つ鍵のバイト列と比べて確かめる（ワーカーごとに鍵を写さない）。
//!   同じ u64 の別の名前を入れると前のものを置き換える（前のものはどの鍵でも引けなくなる）。
//! - **手放す**: 共有の表がエントリを除く（置き換え・上限・無効化・掃除・空にする）と、錠の中でエントリの `dead` を立て、
//!   [`note_death`] で死んだ数を進める。ワーカーは (i) その名前を次に引いたとき、(ii) 1 秒ごとの見回り（死んだ数が
//!   進んでいたときだけ、引く要求ごとに [`SCAN_STEP`] 件ずつ）、(iii) アイドル点（[`release_dead`]。1 回に [`IDLE_STEP`]
//!   件まで。残りは次のアイドル点・引く要求が続ける）、(iv) 索引が上限に達したときに手放す。静的配信をしない・アイドルにも
//!   ならないワーカーは、手放すまで上限（共有の表と同じ件数・大きさ）までを持ち続け得る。
//! - **データプレーンのワーカーだけ**: 索引を作るのは [`enter_worker`] を呼んだスレッド（`listener_workers` のワーカー。
//!   HTTP/1.1・HTTP/2・HTTP/3）だけ。ほかのスレッド（offload・監視・リロード・試験）は共有の表だけを使い、エントリを
//!   スレッドに残さない。
//! - **解放はワーカーでしない**: 索引から外した参照が最後の参照なら、エントリの中身（fd・本体・FreeBSD の共有メモリ）を
//!   [`Grave`] へ移し、まとめて 1 つの閉包で FS のプールへ渡す（`offload_detached`）。渡すのは、見回りが終わったとき
//!   （見回りの途中でなければ 1 秒ごとの [`Local::tick`]）・アイドル点・移したものが [`GRAVE_FLUSH`] 件に達したときだけ
//!   （見回りの 1 歩ごとには渡さない）。N 件の最後の参照を外す見回りが渡すのは ⌊N / [`GRAVE_FLUSH`]⌋ + 1 回まで。
//!   最後の参照かは `Rc::try_unwrap`・`Arc::into_inner` で決める（ほかのワーカー・要求が同時に手放しても 1 つだけが取る）。
//!   要求が持っている間に外れたエントリは、その要求が終わって手放したときに、そのスレッドで解放される（前と同じ）。
//!   事前圧縮の兄弟の表のエントリ（小さい `Arc` の数個）は渡さずにその場で落とす。
//! - **上限**: 索引の件数・大きさの上限はプロセス全体の値（open_file_cache と兄弟の表は `open_file_cache_max_entries`、
//!   本体と圧縮結果は全ルートと `[static_file_cache]` の上限の大きい方。設定の読み込みで決める）で、引いた要求のルートの
//!   上限では外さない。要求のルートの上限が 0 なら索引に入れない。入れるときに外すのは 1 回に [`EVICT_STEP`] 件まで
//!   （リロードで上限が下がった後の残りは、見回りと同じ予算で [`Local::tick`] とアイドル点が削る）。
//! - **借用**: 索引の `RefCell` の借用は、`.await`・キャッシュのほかの関数の呼び出し・エントリの破棄（fd を閉じる・
//!   最後の参照を手放す）をまたがない。除いたエントリは借用を終えてから [`Local::retire`] に渡す。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{BuildHasher, BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::root::At;
use super::KeyHash;

/// 見回りの間隔
const TICK: Duration = Duration::from_secs(1);

/// 見回りが 1 回の引きで確かめるエントリの数（aofish で冷えた 256 件が約 5 µs。1 回の引きに足すのはそれまで。F-361）
pub(crate) const SCAN_STEP: usize = 256;

/// アイドル点（[`release_dead`]）が 1 回に確かめるエントリの数（冷えたエントリで 0.1 ms 程度まで。アイドル点は受理が 1 秒
/// 来なかったときに走り、ほかの接続の要求を処理している最中でもあるので、索引の全部を 1 度に見ない）
pub(crate) const IDLE_STEP: usize = 16 * SCAN_STEP;

/// 索引に 1 つ入れるときに外す数の上限（ふだん要るのは 1 件。大きい本体を入れるときに小さいものを数件。上限が下がった
/// 後の残りは [`Local::tick`] とアイドル点が削る。F-361 の 3 回目のレビュー c2-2）
pub(crate) const EVICT_STEP: usize = 16;

/// 移した中身がこの数に達したら、見回りの途中でも FS のプールへ渡す（見回りの 1 歩ごとには渡さない。c2-4）
pub(crate) const GRAVE_FLUSH: usize = IDLE_STEP;

/// 共有の表がエントリを除いた（`dead` を立てた）回数。除く側（ミスの経路・掃除・空にする。冷たい経路）だけが足し、
/// ワーカーは見回りで 1 秒に 1 回読む
static DEATHS: AtomicU64 = AtomicU64::new(0);

/// 共有の表がエントリを除いたことを知らせる（`dead` を立てた後に呼ぶ。見回りが数を読んだ後の `dead` の読み取りは、
/// 数を進める前に立てた印を見る）
#[inline]
pub(crate) fn note_death() {
    DEATHS.fetch_add(1, Ordering::Release);
    #[cfg(test)]
    NOTED_HERE.with(|n| n.set(n.get() + 1));
}

#[cfg(test)]
thread_local! {
    /// 試験用: このスレッドが [`note_death`] を呼んだ回数（死んだ数はほかの試験も並行して進めるので、試験はこれを見る）
    static NOTED_HERE: Cell<u64> = const { Cell::new(0) };
}

/// 試験用: このスレッドが [`note_death`] を呼んだ回数
#[cfg(test)]
pub(crate) fn deaths_noted_here() -> u64 {
    NOTED_HERE.with(Cell::get)
}

#[cfg(test)]
thread_local! {
    /// 試験用: 真の間、このスレッドの [`Local::flush`] は渡さずに持ち続ける（移した中身がまだこのスレッドで解放されて
    /// いないことを確かめる）
    static HOLD_RELEASES: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// 試験用: このスレッドの [`Local::flush`] が FS のプールへ渡した回数
    static FLUSHES_HERE: Cell<u64> = const { Cell::new(0) };
}

/// 試験用: このスレッドの [`Local::flush`] が FS のプールへ渡した回数
#[cfg(test)]
pub(crate) fn flushes_here() -> u64 {
    FLUSHES_HERE.with(Cell::get)
}

/// 試験用: このスレッドの [`Local::flush`] を止める・戻す
#[cfg(test)]
pub(crate) fn hold_releases_for_test(on: bool) {
    HOLD_RELEASES.with(|h| h.set(on));
}

/// 試験用: 持っている間だけ、このスレッドの [`Local::flush`] を止める
#[cfg(test)]
pub(crate) struct HoldReleasesGuard;

#[cfg(test)]
impl HoldReleasesGuard {
    pub(crate) fn on() -> Self {
        hold_releases_for_test(true);
        HoldReleasesGuard
    }
}

#[cfg(test)]
impl Drop for HoldReleasesGuard {
    fn drop(&mut self) {
        hold_releases_for_test(false);
    }
}

/// 共有の表のエントリの印（共有の表から除いた。除く側が表の錠の中で 1 回だけ立てる）
#[derive(Default)]
pub(crate) struct Dead(std::sync::atomic::AtomicBool);

impl Dead {
    #[inline]
    pub(crate) fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    /// 立てる（表の錠の中で。呼び出し側は錠を出た後に [`note_death`] を呼ぶ）
    #[inline]
    pub(crate) fn set(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl std::fmt::Debug for Dead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(f)
    }
}

/// ワーカーが持つ、共有の表のエントリへの参照 1 つ（`Rc` で包んで要求に貸す。要求ごとの複製はこのスレッドの
/// 参照カウントだけで、表のエントリの参照カウントには触れない）
pub(crate) struct Hold<T>(pub(crate) std::sync::Arc<T>);

impl<T> std::ops::Deref for Hold<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

/// 鍵の u64 をそのまま使うハッシャ（鍵は既にハッシュ）
#[derive(Default)]
pub(crate) struct PassThrough(u64);

impl Hasher for PassThrough {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // 使わない（鍵は u64 だけ）。来ても値を混ぜる
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
    }
    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

/// 索引に置くもの（共有の表のエントリへの、このワーカーの参照）
pub(crate) trait Held: Sized {
    /// 共有の表から除かれたか（エントリの `dead` の読み取り 1 回）
    fn dead(&self) -> bool;
    /// 持っている本体の大きさ（索引の大きさの上限に数える。本体の無いものは 0）
    fn bytes(&self) -> u64 {
        0
    }
    /// 索引から外したこの参照を手放す。最後の参照なら、エントリの中身を `grave` へ移す（このスレッドでは解放しない）
    fn retire(self, grave: &mut Grave);
}

/// 索引から外した参照が最後の参照だったエントリの中身（F-361 の見直し）。落とすと解放の仕事（fd を閉じる・本体を返す・
/// FreeBSD の共有メモリの解除）が走るので、ワーカーでは落とさず、[`Local::flush`] がまとめて FS のプールへ渡す
/// （事前圧縮の兄弟の表のエントリは小さいので、渡さずにその場で落とす）
pub(crate) struct Grave {
    pub(crate) files: Vec<super::file_cache::FileEntry>,
    pub(crate) contents: Vec<super::content_cache::CachedContent>,
    pub(crate) variants: Vec<super::compressed::StoredVariant>,
    /// 試験の中身
    #[cfg(test)]
    pub(crate) others: Vec<Box<dyn Send>>,
}

impl Grave {
    const fn new() -> Self {
        Self {
            files: Vec::new(),
            contents: Vec::new(),
            variants: Vec::new(),
            #[cfg(test)]
            others: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 持っている中身の数
    pub(crate) fn len(&self) -> usize {
        #[cfg(test)]
        let others = self.others.len();
        #[cfg(not(test))]
        let others = 0;
        self.files.len() + self.contents.len() + self.variants.len() + others
    }
}

struct Item<E> {
    hash: u64,
    e: E,
}

/// 1 つのキャッシュの、このワーカーの索引（鍵の u64 → 詰めた並びの添字。並びは見回りが位置で進める）
pub(crate) struct Index<E> {
    slots: HashMap<u64, u32, BuildHasherDefault<PassThrough>>,
    items: Vec<Item<E>>,
    bytes: u64,
    /// 上限に達したときに次に外す位置
    evict_at: usize,
    /// 最後に入れたときの上限（件数・大きさ。上限が下がった後の残りを [`Local::tick`]・アイドル点が削る目安）
    max_entries: usize,
    max_bytes: u64,
}

impl<E: Held> Index<E> {
    pub(crate) const fn new() -> Self {
        Self {
            slots: HashMap::with_hasher(BuildHasherDefault::new()),
            items: Vec::new(),
            bytes: 0,
            evict_at: 0,
            max_entries: usize::MAX,
            max_bytes: u64::MAX,
        }
    }

    #[inline]
    pub(crate) fn get(&self, h: KeyHash) -> Option<&E> {
        let i = *self.slots.get(&h.0)?;
        Some(&self.items[i as usize].e)
    }

    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    /// 持っている本体の大きさの和
    #[cfg(test)]
    pub(crate) fn held_bytes(&self) -> u64 {
        self.bytes
    }

    /// 入れる（同じ u64 のものがあれば置き換えて返す。呼び出し側は借用を終えてから落とす）
    pub(crate) fn insert(&mut self, h: KeyHash, e: E) -> Option<E> {
        self.bytes += e.bytes();
        match self.slots.get(&h.0) {
            Some(&i) => {
                let old = std::mem::replace(&mut self.items[i as usize].e, e);
                self.bytes -= old.bytes();
                Some(old)
            }
            None => {
                self.slots.insert(h.0, self.items.len() as u32);
                self.items.push(Item { hash: h.0, e });
                None
            }
        }
    }

    /// 除く（呼び出し側は借用を終えてから落とす）
    pub(crate) fn remove(&mut self, h: KeyHash) -> Option<E> {
        let i = self.slots.remove(&h.0)? as usize;
        Some(self.take_at(i))
    }

    /// 位置 `i` のものを除く（最後のものを `i` へ移す）
    fn remove_at(&mut self, i: usize) -> E {
        self.slots.remove(&self.items[i].hash);
        self.take_at(i)
    }

    fn take_at(&mut self, i: usize) -> E {
        let it = self.items.swap_remove(i);
        if let Some(moved) = self.items.get(i) {
            if let Some(slot) = self.slots.get_mut(&moved.hash) {
                *slot = i as u32;
            }
        }
        self.bytes -= it.e.bytes();
        it.e
    }

    /// これから `add` バイトのものを 1 つ入れるのに、件数 `max_entries`・大きさ `max_bytes` に収まるまで外す（外したものを
    /// `out` へ。死んだものも生きているものも、決まった順で外す。生きているものは共有の表に残るので、次に引けば
    /// 入れ直せる）。外すのは 1 回に [`EVICT_STEP`] 件まで（リロードで上限が下がった後の残りを 1 つの要求で外さない）で、
    /// 収まらなかったら偽を返す（呼び出し側は [`Local::make_room`]。残りは [`Self::trim`] が削る）。上限を覚える
    pub(crate) fn make_room(
        &mut self,
        max_entries: usize,
        max_bytes: u64,
        add: u64,
        out: &mut Vec<E>,
    ) -> bool {
        self.max_entries = max_entries;
        self.max_bytes = max_bytes;
        let mut n = 0;
        while !self.items.is_empty()
            && (self.items.len() >= max_entries || self.bytes.saturating_add(add) > max_bytes)
        {
            if n == EVICT_STEP {
                return false;
            }
            n += 1;
            self.evict_one(out);
        }
        true
    }

    /// 覚えた上限を超えているか
    #[inline]
    pub(crate) fn over(&self) -> bool {
        self.items.len() > self.max_entries || self.bytes > self.max_bytes
    }

    /// 覚えた上限に収まるまで、最大 `budget` 件外す（`out` へ）。外した数を返す
    pub(crate) fn trim(&mut self, budget: usize, out: &mut Vec<E>) -> usize {
        let mut n = 0;
        while n < budget && !self.items.is_empty() && self.over() {
            n += 1;
            self.evict_one(out);
        }
        n
    }

    fn evict_one(&mut self, out: &mut Vec<E>) {
        let i = self.evict_at % self.items.len();
        out.push(self.remove_at(i));
        self.evict_at = i.wrapping_add(1);
    }

    /// 位置 `end` より前を後ろから最大 `budget` 件確かめ、死んだものを `out` へ外す。まだ確かめていない先頭の長さを返す
    /// （0 なら終わり）。後ろから見るので、見回りの途中で外れたもの（最後のものが空いた位置へ来る）・足したもの（最後に
    /// 来る）があっても、確かめていないものを飛ばさない
    pub(crate) fn sweep_down(&mut self, end: usize, budget: usize, out: &mut Vec<E>) -> usize {
        let mut i = end.min(self.items.len());
        let mut n = 0;
        while i > 0 && n < budget {
            n += 1;
            i -= 1;
            if self.items[i].e.dead() {
                // 最後のもの（確かめ済み）が `i` へ来る
                out.push(self.remove_at(i));
            }
        }
        i
    }
}

/// 見回りの途中（どの索引のどの位置まで確かめたか）
#[derive(Clone, Copy)]
struct Scan {
    /// 見回りを始めたときの死んだ数（終われば、ここまでは確かめたことになる）
    target: u64,
    which: u8,
    /// その索引のまだ確かめていない先頭の長さ（`usize::MAX` は索引の長さから始める）
    pos: usize,
}

/// このスレッドの 4 つの索引と見回りの状態
pub(crate) struct Local {
    worker: Cell<bool>,
    seed: Cell<u64>,
    pub(crate) files: RefCell<Index<super::file_cache::LocalFile>>,
    pub(crate) contents: RefCell<Index<super::content_cache::LocalContent>>,
    pub(crate) variants: RefCell<Index<super::compressed::LocalVariant>>,
    pub(crate) siblings: RefCell<Index<super::precompressed::LocalTable>>,
    next_tick: Cell<Option<Instant>>,
    /// 最後に終えた見回りが確かめた死んだ数
    seen: Cell<u64>,
    scan: Cell<Option<Scan>>,
    /// 索引のどれかが覚えた上限を超えている（入れるときに外しきれなかった。[`Self::tick`]・アイドル点が削る）
    trimming: Cell<bool>,
    /// 外した参照が最後の参照だったエントリの中身（見回りの終わり・アイドル点・[`GRAVE_FLUSH`] 件で FS のプールへ渡す）
    grave: RefCell<Grave>,
}

thread_local! {
    static LOCAL: Local = const { Local::new() };
}

impl Local {
    pub(crate) const fn new() -> Self {
        Self {
            worker: Cell::new(false),
            seed: Cell::new(0),
            files: RefCell::new(Index::new()),
            contents: RefCell::new(Index::new()),
            variants: RefCell::new(Index::new()),
            siblings: RefCell::new(Index::new()),
            next_tick: Cell::new(None),
            seen: Cell::new(0),
            scan: Cell::new(None),
            trimming: Cell::new(false),
            grave: RefCell::new(Grave::new()),
        }
    }

    /// 索引を使うスレッド（データプレーンのワーカー）にする。種を決め、見回りの起点を今の死んだ数にする
    pub(crate) fn make_worker(&self, seed: u64) {
        self.seed.set(seed);
        self.seen.set(DEATHS.load(Ordering::Acquire));
        self.worker.set(true);
    }

    /// 索引を使うスレッドか
    #[inline]
    pub(crate) fn is_worker(&self) -> bool {
        self.worker.get()
    }

    /// `at` の鍵のハッシュ（この索引の種）
    #[inline]
    pub(crate) fn hash(&self, at: At<'_>) -> KeyHash {
        KeyHash(
            foldhash::quality::FixedState::with_seed(self.seed.get())
                .hash_one((at.root.id(), at.rel)),
        )
    }

    /// 引くときの鍵（要求が求めたハッシュ。無ければここで求める）
    #[inline]
    pub(crate) fn key_of(&self, at: At<'_>) -> KeyHash {
        if at.h.0 != 0 {
            at.h
        } else {
            self.hash(at)
        }
    }

    /// 1 秒ごとの見回り（索引を引く前に呼ぶ。借用を持っていないこと）。ふだんはこのスレッドの時刻の比べ 1 回だけ
    #[inline]
    pub(crate) fn tick(&self, now: Instant) {
        if self.next_tick.get().is_some_and(|t| now < t) {
            return;
        }
        self.tick_slow(now);
    }

    /// 1 回の引きが払うのは、上限まで削る（[`Self::trim`]）と見回りを合わせて [`SCAN_STEP`] 件と、渡す（[`Self::flush`]）
    /// 0 回か 1 回（見回りが終わったとき・見回りの途中でないとき・移したものが [`GRAVE_FLUSH`] 件に達したとき）
    #[cold]
    #[inline(never)]
    fn tick_slow(&self, now: Instant) {
        let mut budget = SCAN_STEP;
        if self.trimming.get() {
            budget -= self.trim(budget);
        }
        let scanning = self.tick_scan(now, budget);
        let trimming = self.trimming.get();
        if trimming {
            // 上限まで削り終えていない: 続きは次に引くとき
            self.next_tick.set(Some(now));
        }
        if (!scanning && !trimming) || self.grave.borrow().len() >= GRAVE_FLUSH {
            self.flush();
        }
    }

    /// 見回り（死んだ数が動いていれば `budget` 件まで）。見回りの途中なら真
    fn tick_scan(&self, now: Instant, budget: usize) -> bool {
        let scan = match self.scan.get() {
            Some(s) => s,
            None => {
                let d = DEATHS.load(Ordering::Acquire);
                if d == self.seen.get() {
                    self.next_tick.set(Some(now + TICK));
                    return false;
                }
                Scan {
                    target: d,
                    which: 0,
                    pos: usize::MAX,
                }
            }
        };
        match self.scan_step(scan, budget) {
            Some(next) => {
                // 続きは次に引くとき
                self.scan.set(Some(next));
                self.next_tick.set(Some(now));
                true
            }
            None => {
                self.seen.set(scan.target);
                self.scan.set(None);
                self.next_tick.set(Some(now + TICK));
                false
            }
        }
    }

    /// 覚えた上限を超えている索引を、合わせて最大 `budget` 件まで外す（リロードで上限が下がった後。外した数を返す）
    fn trim(&self, budget: usize) -> usize {
        let mut left = budget;
        let mut over = trim_one(&self.files, &self.grave, &mut left);
        over |= trim_one(&self.contents, &self.grave, &mut left);
        over |= trim_one(&self.variants, &self.grave, &mut left);
        over |= trim_one(&self.siblings, &self.grave, &mut left);
        self.trimming.set(over);
        budget - left
    }

    /// 索引に 1 つ入れる場所を作る（[`Index::make_room`]。借用している索引を渡す）。外しきれなかった（上限が下がった後）
    /// なら、残りは次に引く要求の [`Self::tick`] とアイドル点が削る
    pub(crate) fn make_room<E: Held>(
        &self,
        idx: &mut Index<E>,
        max_entries: usize,
        max_bytes: u64,
        add: u64,
        out: &mut Vec<E>,
    ) {
        if !idx.make_room(max_entries, max_bytes, add, out) {
            self.trimming.set(true);
            self.next_tick.set(None);
        }
    }

    /// 見回りを最大 `budget` 件だけ進める（終われば None）
    fn scan_step(&self, mut s: Scan, budget: usize) -> Option<Scan> {
        let mut left = budget;
        while left > 0 {
            let (pos, used, done) = match s.which {
                0 => step(&self.files, &self.grave, s.pos, left),
                1 => step(&self.contents, &self.grave, s.pos, left),
                2 => step(&self.variants, &self.grave, s.pos, left),
                3 => step(&self.siblings, &self.grave, s.pos, left),
                _ => return None,
            };
            left = left.saturating_sub(used);
            if done {
                s.which += 1;
                s.pos = usize::MAX;
            } else {
                s.pos = pos;
            }
        }
        (s.which < 4).then_some(s)
    }

    /// 試験用: 次に引くときに見回りの時刻を過ぎたことにする
    #[cfg(test)]
    pub(crate) fn expire_tick_for_test(&self) {
        self.next_tick.set(None);
    }

    /// 死んだ数が進んでいれば（または見回りの途中なら）見回りを最大 [`IDLE_STEP`] 件進める（アイドル点）。終わらなければ、
    /// 続きは次のアイドル点と、次に引く要求（1 秒を待たずに見回りを続ける）
    pub(crate) fn sweep_idle(&self) {
        let mut budget = IDLE_STEP;
        if self.trimming.get() {
            budget -= self.trim(budget);
            if self.trimming.get() {
                self.next_tick.set(None);
            }
        }
        let scan = match self.scan.get() {
            Some(s) => Some(s),
            None => {
                let d = DEATHS.load(Ordering::Acquire);
                (d != self.seen.get()).then_some(Scan {
                    target: d,
                    which: 0,
                    pos: usize::MAX,
                })
            }
        };
        if let Some(scan) = scan {
            match self.scan_step(scan, budget) {
                Some(next) => {
                    self.scan.set(Some(next));
                    self.next_tick.set(None);
                }
                None => {
                    self.seen.set(scan.target);
                    self.scan.set(None);
                }
            }
        }
        // アイドル点は要求の引きの外: 移したもの（見回り・要求の引きが外したもの）を全部渡す
        self.flush();
    }

    /// 索引から外したもの（借用を終えた後）を手放す。最後の参照なら中身を [`Grave`] へ移す（渡すのは次の見回りの終わり・
    /// アイドル点・[`GRAVE_FLUSH`] 件に達したとき）
    pub(crate) fn retire<E: Held>(&self, e: E) {
        e.retire(&mut self.grave.borrow_mut());
        self.after_retire();
    }

    /// [`Self::retire`] をまとめて
    pub(crate) fn retire_all<E: Held>(&self, es: impl IntoIterator<Item = E>) {
        {
            let mut g = self.grave.borrow_mut();
            for e in es {
                e.retire(&mut g);
            }
        }
        self.after_retire();
    }

    #[inline]
    fn after_retire(&self) {
        // ふだんは次の見回り（1 秒ごと）かアイドル点が渡す。溜まったら今渡す（[`GRAVE_FLUSH`] 件に 1 回）
        if self.grave.borrow().len() >= GRAVE_FLUSH {
            self.flush();
        }
    }

    /// 移した中身を 1 つの閉包で FS のプールへ渡す（このスレッドでは解放しない。fd を閉じる・本体を返すのはプールの
    /// スレッド）。渡す 1 回の費用は、閉包の `Box` 1 つ・プロセスに 1 つの数（`DETACHED_JOBS`）の加算・プールの列の
    /// `Mutex`・`Condvar::notify_one`（Linux の std は待っているスレッドが無くても futex の起こしを 1 回呼ぶ）
    pub(crate) fn flush(&self) {
        #[cfg(test)]
        if HOLD_RELEASES.with(Cell::get) {
            return;
        }
        let g = {
            let mut g = self.grave.borrow_mut();
            if g.is_empty() {
                return;
            }
            std::mem::replace(&mut *g, Grave::new())
        };
        #[cfg(test)]
        FLUSHES_HERE.with(|n| n.set(n.get() + 1));
        crate::runtime::offload::offload_detached(move || drop(g));
    }

    /// 試験用: 移したがまだ渡していない中身の数
    #[cfg(test)]
    pub(crate) fn graved(&self) -> usize {
        self.grave.borrow().len()
    }
}

/// 1 つの索引を覚えた上限まで、残りの予算 `left` の中で削る（外したものは借用を終えてから `grave` へ手放す）。まだ上限を
/// 超えていれば真
fn trim_one<E: Held>(cell: &RefCell<Index<E>>, grave: &RefCell<Grave>, left: &mut usize) -> bool {
    let mut out = Vec::new();
    let over = {
        let mut idx = cell.borrow_mut();
        *left -= idx.trim(*left, &mut out);
        idx.over()
    };
    if !out.is_empty() {
        let mut g = grave.borrow_mut();
        for e in out {
            e.retire(&mut g);
        }
    }
    over
}

/// 1 つの索引の先頭 `pos` 件を後ろから最大 `budget` 件見回る（死んだものは借用を終えてから `grave` へ手放す。ここでは
/// 解放しない）。(まだ確かめていない先頭の長さ, 確かめた数, 終わったか)
fn step<E: Held>(
    cell: &RefCell<Index<E>>,
    grave: &RefCell<Grave>,
    pos: usize,
    budget: usize,
) -> (usize, usize, bool) {
    let mut dead = Vec::new();
    let (start, next) = {
        let mut idx = cell.borrow_mut();
        let start = pos.min(idx.len());
        (start, idx.sweep_down(start, budget, &mut dead))
    };
    if !dead.is_empty() {
        let mut g = grave.borrow_mut();
        for e in dead {
            e.retire(&mut g);
        }
    }
    (next, (start - next).max(1), next == 0)
}

/// 索引を使う関数が、どのスレッドの索引を使うか（ふだんはこのスレッドの索引。試験は自分で作った索引を渡す）
pub(crate) trait LocalAccess: Copy {
    fn with<R>(self, f: impl FnOnce(&Local) -> R) -> R;
}

/// このスレッドの索引
#[derive(Clone, Copy)]
pub(crate) struct ThisThread;

impl LocalAccess for ThisThread {
    #[inline]
    fn with<R>(self, f: impl FnOnce(&Local) -> R) -> R {
        // スレッドの終わりの破棄の中から呼ばれたら、索引を使わないスレッドとして扱う
        let mut f = Some(f);
        match LOCAL.try_with(|l| (f.take().expect("called once"))(l)) {
            Ok(r) => r,
            Err(_) => (f.take().expect("not called"))(&Local::new()),
        }
    }
}

impl LocalAccess for &Local {
    #[inline]
    fn with<R>(self, f: impl FnOnce(&Local) -> R) -> R {
        f(self)
    }
}

/// このスレッドの状態で `f` を呼ぶ（スレッドの終わりの後は None）
#[inline]
pub(crate) fn with<R>(f: impl FnOnce(&Local) -> R) -> Option<R> {
    LOCAL.try_with(f).ok()
}

/// このスレッドの鍵のハッシュ（索引を使わないスレッドでは 0。値はこのスレッドの中だけで使う）
#[inline]
pub(crate) fn hash(at: At<'_>) -> KeyHash {
    with(|l| {
        if l.is_worker() {
            l.hash(at)
        } else {
            KeyHash(0)
        }
    })
    .unwrap_or_default()
}

/// このスレッドを、静的配信のキャッシュの索引を持つデータプレーンのワーカーにする（ワーカーのスレッドの最初に 1 回）
pub fn enter_worker() {
    let seed = std::collections::hash_map::RandomState::new().hash_one(std::thread::current().id());
    let _ = with(|l| l.make_worker(seed));
}

/// ワーカーのアイドル点: 共有の表が除いたエントリへの、このワーカーの参照を手放す（1 回に [`IDLE_STEP`] 件まで見る）
pub fn release_dead() {
    let _ = with(|l| {
        if l.is_worker() {
            l.sweep_idle();
        }
    });
}

/// 圧縮結果の鍵（元の名前のハッシュに符号化と圧縮レベルを混ぜる。同じスレッドの種のまま）
#[inline]
pub(crate) fn mix(h: KeyHash, a: u64) -> KeyHash {
    let x = (h.0 ^ a.wrapping_mul(0x9E37_79B9_7F4A_7C15)).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    KeyHash(x ^ (x >> 32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    /// 試験の索引の中身（鍵のバイト列と死んだ印）
    struct T {
        key: &'static [u8],
        dead: Arc<AtomicBool>,
        len: u64,
    }

    impl Held for T {
        fn dead(&self) -> bool {
            self.dead.load(Ordering::Relaxed)
        }
        fn bytes(&self) -> u64 {
            self.len
        }
        fn retire(self, grave: &mut Grave) {
            grave.others.push(Box::new(self.dead));
        }
    }

    fn t(key: &'static [u8], len: u64) -> (T, Arc<AtomicBool>) {
        let dead = Arc::new(AtomicBool::new(false));
        (
            T {
                key,
                dead: dead.clone(),
                len,
            },
            dead,
        )
    }

    /// 引くときに鍵のバイト列を確かめる（キャッシュの各関数と同じ形）
    fn lookup<'a>(idx: &'a Index<T>, h: KeyHash, key: &[u8]) -> Option<&'a T> {
        idx.get(h).filter(|e| e.key == key)
    }

    /// 同じ u64 になった 2 つの鍵: 後から入れたものが前のものを置き換え、前のものはどの鍵でも引けない。違う鍵で引いても
    /// 当たらない
    #[test]
    fn a_hash_collision_never_returns_the_other_key() {
        let mut idx = Index::<T>::new();
        let h = KeyHash(42);
        let (a, _) = t(b"a", 1);
        let (b, _) = t(b"b", 2);
        assert!(idx.insert(h, a).is_none());
        assert!(lookup(&idx, h, b"a").is_some());
        assert!(lookup(&idx, h, b"b").is_none(), "b is not a");
        let old = idx.insert(h, b).expect("a is replaced");
        assert_eq!(old.key, b"a");
        assert!(
            lookup(&idx, h, b"a").is_none(),
            "a is not reachable any more"
        );
        assert_eq!(lookup(&idx, h, b"b").map(|e| e.key), Some(&b"b"[..]));
        assert_eq!((idx.len(), idx.held_bytes()), (1, 2));
    }

    /// 見回りは死んだものだけを外し、外すと最後のものが空いた位置へ来ても飛ばさない。途中で外れた・足したものが
    /// あっても、確かめていないものを飛ばさない。除いた後も引ける
    #[test]
    fn sweep_removes_only_dead_entries_and_keeps_the_rest_reachable() {
        let mut idx = Index::<T>::new();
        let keys: [&'static [u8]; 6] = [b"0", b"1", b"2", b"3", b"4", b"5"];
        let mut flags = Vec::new();
        for (i, k) in keys.iter().enumerate() {
            let (e, d) = t(k, 10);
            idx.insert(KeyHash(i as u64 + 100), e);
            flags.push(d);
        }
        for i in [0, 4, 5] {
            flags[i].store(true, Ordering::Relaxed);
        }
        let mut out = Vec::new();
        // 2 件ずつ進める。1 回目の後に、まだ確かめていない先頭の 1 件（"1"）を外し（最後のもの "3" が来る）、"6" を足す
        let mut pos = idx.sweep_down(usize::MAX, 2, &mut out);
        assert_eq!((pos, out.len()), (4, 2));
        drop(idx.remove(KeyHash(101)));
        idx.insert(KeyHash(106), t(b"6", 10).0);
        while pos > 0 {
            pos = idx.sweep_down(pos, 2, &mut out);
        }
        // "0"・"4"・"5" を外した（"0" は "3" が前へ移った後も確かめた）
        assert_eq!(out.len(), 3);
        assert_eq!((idx.len(), idx.held_bytes()), (3, 30));
        for (i, k) in keys.iter().enumerate() {
            let found = lookup(&idx, KeyHash(i as u64 + 100), k).is_some();
            assert_eq!(found, [2, 3].contains(&i), "key {i}");
        }
        assert!(lookup(&idx, KeyHash(106), b"6").is_some());
    }

    /// 上限に達したら件数と大きさに収まるまで外す
    #[test]
    fn make_room_keeps_the_count_and_the_size_under_the_caps() {
        let mut idx = Index::<T>::new();
        let keys: [&'static [u8]; 4] = [b"a", b"b", b"c", b"d"];
        for (i, k) in keys.iter().enumerate() {
            idx.insert(KeyHash(i as u64), t(k, 10).0);
        }
        let mut out = Vec::new();
        idx.make_room(3, u64::MAX, 10, &mut out);
        assert_eq!((idx.len(), out.len()), (2, 2));
        idx.make_room(10, 25, 10, &mut out);
        assert_eq!((idx.len(), idx.held_bytes()), (1, 10));
    }

    /// 上限が大きく下がった後に入れるとき、外すのは [`EVICT_STEP`] 件まで（収まらなかったと返す）。残りは
    /// [`Index::trim`] が予算の中で覚えた上限まで削る（件数でも大きさでも。F-361 の 3 回目のレビュー c2-2）
    #[test]
    fn make_room_evicts_a_bounded_number_and_trim_reaches_the_lowered_bound() {
        let mut idx = Index::<T>::new();
        for i in 0..100u64 {
            idx.insert(KeyHash(i + 1), t(b"k", 10).0);
        }
        let mut out = Vec::new();
        assert!(
            idx.make_room(1000, u64::MAX, 10, &mut out),
            "under the bound"
        );
        assert!(out.is_empty());
        // 件数の上限が 1,000 → 10 に下がった
        assert!(!idx.make_room(10, u64::MAX, 10, &mut out));
        assert_eq!((out.len(), idx.len()), (EVICT_STEP, 100 - EVICT_STEP));
        assert!(idx.over());
        out.clear();
        assert_eq!(idx.trim(20, &mut out), 20, "the budget holds");
        assert_eq!(idx.len(), 100 - EVICT_STEP - 20);
        let left = idx.len();
        assert_eq!(idx.trim(usize::MAX, &mut out), left - 10);
        assert_eq!(idx.len(), 10);
        assert!(!idx.over());
        assert_eq!(idx.trim(usize::MAX, &mut out), 0, "nothing more");
        // 大きさの上限（100 バイト → 30 バイト）
        out.clear();
        assert!(idx.make_room(usize::MAX, 100, 0, &mut out));
        assert!(
            idx.make_room(usize::MAX, 30, 0, &mut out),
            "seven small ones"
        );
        assert_eq!((idx.len(), idx.held_bytes(), out.len()), (3, 30, 7));
    }

    /// 上限が大きく下がった後（入れるときに外しきれなかった）、引く要求の見回りの点は 1 回に `SCAN_STEP` 件まで削り、
    /// アイドル点は `IDLE_STEP` 件まで削って、覚えた上限まで戻す（fd を持たない索引の中身で、大きな件数を見る。
    /// F-361 の 3 回目のレビュー c2-2）
    #[test]
    fn a_lowered_bound_is_trimmed_within_the_lookup_and_idle_budgets() {
        use super::super::compressed::LocalVariant;
        const BOUND: usize = 10;
        let n = 3 * SCAN_STEP + 100;
        let l = Local::new();
        l.make_worker(1);
        let fill = |base: u64| {
            let mut out = Vec::new();
            let mut idx = l.variants.borrow_mut();
            for i in 0..n {
                l.make_room(&mut idx, usize::MAX, u64::MAX, 0, &mut out);
                idx.insert(KeyHash(base + i as u64), LocalVariant::for_test());
            }
            assert!(out.is_empty());
        };
        let lower = || {
            let mut out = Vec::new();
            l.make_room(&mut l.variants.borrow_mut(), BOUND, u64::MAX, 0, &mut out);
            assert_eq!(out.len(), EVICT_STEP, "the insert evicts EVICT_STEP");
            assert!(l.trimming.get());
        };
        // 引く要求の見回りの点
        fill(1);
        lower();
        let mut len = l.variants.borrow().len();
        assert_eq!(len, n - EVICT_STEP);
        let mut ticks = 0;
        while l.trimming.get() {
            l.tick(Instant::now());
            let now = l.variants.borrow().len();
            assert!(len - now <= SCAN_STEP, "one lookup trimmed {}", len - now);
            len = now;
            ticks += 1;
            assert!(ticks <= n / SCAN_STEP + 1);
        }
        assert_eq!(len, BOUND);
        assert!(ticks >= 3, "it took several lookups");
        // アイドル点（1 回に IDLE_STEP 件まで。この件数なら 1 回で戻る）
        fill(100_000);
        lower();
        l.sweep_idle();
        assert_eq!(l.variants.borrow().len(), BOUND);
        assert!(!l.trimming.get());
    }

    /// 見回りは死んだ数が動いていなければ何も見ない（ふだんの 1 秒ごとの費用は読み取り 1 回）
    #[test]
    fn tick_scans_only_after_a_death() {
        let l = Local::new();
        l.make_worker(1);
        let now = Instant::now();
        l.tick(now);
        assert!(l.scan.get().is_none());
        assert_eq!(l.next_tick.get(), Some(now + TICK));
    }

    /// アイドル点は 1 回に [`IDLE_STEP`] 件までを見て、続きは次のアイドル点か次に引く要求（1 秒を待たない）が続ける。
    /// 死んだものは全部外れる
    #[test]
    fn the_idle_point_scans_a_bounded_number_and_the_next_lookup_continues() {
        let l = Local::new();
        l.make_worker(1);
        let n = IDLE_STEP + IDLE_STEP / 2 + 3 * SCAN_STEP;
        {
            let mut idx = l.variants.borrow_mut();
            for i in 0..n {
                let v = super::super::compressed::LocalVariant::for_test();
                v.kill_for_test();
                idx.insert(KeyHash(i as u64 + 1), v);
            }
        }
        note_death();
        l.sweep_idle();
        // 空の索引（前の 2 つ）もそれぞれ 1 件と数える
        let left = l.variants.borrow().len();
        assert!(
            (IDLE_STEP - 2..=IDLE_STEP).contains(&(n - left)),
            "one idle point looked at {} entries",
            n - left
        );
        assert!(l.scan.get().is_some(), "the scan goes on");
        assert_eq!(l.next_tick.get(), None, "the next lookup continues at once");
        // 次に引く要求の見回りが SCAN_STEP 件ずつ続ける
        l.tick(Instant::now());
        assert_eq!(l.variants.borrow().len(), left - SCAN_STEP);
        l.sweep_idle();
        assert_eq!(l.variants.borrow().len(), 0);
        assert!(l.scan.get().is_none());
    }

    /// 見回りが外した最後の参照の中身は、このスレッドでは落とさず（fd を閉じる・本体を返すのはプール）、まとめて 1 つの
    /// 閉包で FS のプールへ渡す（F-361 の見直し 5）
    #[test]
    // 理由付き allow: 単体テストのみ（ホットパス外）。プールが落とすのを待つ
    #[allow(clippy::disallowed_methods)]
    fn a_sweep_hands_the_last_references_to_the_pool() {
        type Seen = Arc<std::sync::Mutex<Vec<std::thread::ThreadId>>>;
        struct Probe(Seen);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.0.lock().unwrap().push(std::thread::current().id());
            }
        }
        struct P {
            dead: bool,
            probe: Probe,
        }
        impl Held for P {
            fn dead(&self) -> bool {
                self.dead
            }
            fn retire(self, grave: &mut Grave) {
                grave.others.push(Box::new(self.probe));
            }
        }
        let l = Local::new();
        l.make_worker(1);
        let seen: Seen = Arc::default();
        let idx = RefCell::new(Index::<P>::new());
        for i in 0..10u64 {
            idx.borrow_mut().insert(
                KeyHash(i + 1),
                P {
                    dead: i % 2 == 0,
                    probe: Probe(Arc::clone(&seen)),
                },
            );
        }
        let hold = HoldReleasesGuard::on();
        let (_, _, done) = step(&idx, &l.grave, usize::MAX, SCAN_STEP);
        assert!(done);
        assert_eq!((idx.borrow().len(), l.graved()), (5, 5));
        l.flush();
        assert_eq!(l.graved(), 5, "held while the hook is on");
        assert!(seen.lock().unwrap().is_empty(), "nothing was dropped here");
        drop(hold);
        l.flush();
        assert_eq!(l.graved(), 0);
        let end = Instant::now() + Duration::from_secs(10);
        while seen.lock().unwrap().len() < 5 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        let ids = seen.lock().unwrap().clone();
        assert_eq!(ids.len(), 5);
        assert!(ids.iter().all(|t| *t != std::thread::current().id()));
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            1,
            "one closure"
        );
    }

    /// 見回りの時間を測る（F-361 の票の表。既定では走らせない:
    /// `cargo test --release --lib --features full -- --ignored scan_time --nocapture`）。
    ///
    /// エントリは実物と同じ形（このスレッドの `Rc` → 共有の `Arc` → 160 バイトほどのエントリの `dead`）で、確保の間に
    /// ほかの確保を挟んで散らす。冷たい: 測る前に 128 MiB を書いてキャッシュを追い出す。暖かい: 続けてもう 1 回
    #[test]
    #[ignore]
    fn scan_time() {
        use std::rc::Rc;
        struct Big {
            _pad: [u64; 20],
            dead: AtomicBool,
        }
        struct E(Rc<Hold<Big>>);
        impl Held for E {
            fn dead(&self) -> bool {
                self.0.dead.load(Ordering::Relaxed)
            }
            fn retire(self, _: &mut Grave) {}
        }
        let flush = || {
            let mut v = vec![0u8; 128 << 20];
            for (i, b) in v.iter_mut().enumerate().step_by(64) {
                *b = i as u8;
            }
            std::hint::black_box(&v);
        };
        let median = |mut v: Vec<Duration>| {
            v.sort();
            v[v.len() / 2]
        };
        for n in [1_024usize, 10_000, 100_000] {
            let mut idx = Index::<E>::new();
            let mut junk = Vec::with_capacity(n);
            for i in 0..n {
                junk.push(vec![0u8; 64 + (i % 7) * 32]);
                let e = Big {
                    _pad: [0; 20],
                    dead: AtomicBool::new(false),
                };
                idx.insert(KeyHash(i as u64 + 1), E(Rc::new(Hold(Arc::new(e)))));
            }
            let mut out = Vec::new();
            let mut run = |budget: usize, cold: bool| {
                let mut v = Vec::new();
                for _ in 0..7 {
                    if cold {
                        flush();
                    }
                    let t = Instant::now();
                    let left = idx.sweep_down(usize::MAX, budget, &mut out);
                    v.push(t.elapsed());
                    std::hint::black_box(left);
                }
                median(v)
            };
            let full_cold = run(usize::MAX, true);
            let full_warm = run(usize::MAX, false);
            let step_cold = run(SCAN_STEP, true);
            let step_warm = run(SCAN_STEP, false);
            let idle_cold = run(IDLE_STEP, true);
            let idle_warm = run(IDLE_STEP, false);
            assert!(out.is_empty());
            eprintln!(
                "scan_time entries={n} full: cold {full_cold:?} warm {full_warm:?} / one step ({SCAN_STEP}): cold {step_cold:?} warm {step_warm:?} / one idle point ({IDLE_STEP}): cold {idle_cold:?} warm {idle_warm:?}"
            );
            drop(junk);
        }
    }
}

//! 使い回すインスタンス（[`super::resident`]）の組の一覧と、インスタンスの枠（F-425）。
//!
//! 使い回すインスタンスは（モジュール, 設定）の組ごと・ワーカーのスレッドごとに 1 つ住み続ける。数を設定だけで決めるために:
//!
//! - **組は中身で 1 つに揃える**（[`ResidentSetBuilder`]）。設定の読み込みで、同じモジュール・同じ中身の設定を同じ `Arc` に
//!   する。要求の経路は `Arc` の番地で見分け、中身を比べない。リロードでは、今のエンジンの一覧の `Arc` に揃えるので、エンジンを
//!   引き継ぐリロード（seccomp・capability mode）で中身の変わらない組は、インスタンスも root の状態も残る。
//! - **枠を足しておく**（[`ResidentSet::reserve`]）。1 つの組に、スレッドごとに 2 つ（生きているもの + 交代したもの 1 つ）。
//! - **枠を足したエンジンでは、使い回さないインスタンスは設定の値までしか作れない**（[`InstanceQuota`]）。埋め尽くしても、
//!   使い回すインスタンスの作り直しが枠切れで失敗しない（失敗すると、`fail_open` のフィルタを外から外せる）。枠を足して
//!   いないエンジン（使い回すインスタンスを使うルートが無い・一覧を渡さない・OpenBSD）は数えない。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::slot_turns::SlotHold;
use super::types::{PoolingConfig, WasmConfig};

static NEXT_SET_ID: AtomicU64 = AtomicU64::new(1);

/// 1 つのスレッドが 1 つの組に持つインスタンスの上限（生きているもの + 交代したもの）
const PER_THREAD: usize = 2;

/// 1 つのモジュールの組
struct ModuleSet {
    /// モジュールの基本の設定（`[[wasm.modules]] configuration`）
    base: Arc<[u8]>,
    /// ルートが使う設定
    used: HashSet<Arc<[u8]>>,
}

impl ModuleSet {
    /// 同じ中身の設定
    fn get(&self, configuration: &[u8]) -> Option<&Arc<[u8]>> {
        if *self.base == *configuration {
            return Some(&self.base);
        }
        self.used.get(configuration)
    }
}

/// 設定（ルート・L4 のリスナー）に現れる、モジュールの設定の 1 つ（使い回さないモジュールも。中身ごとに 1 つ）
pub(crate) struct ConfigurationUse {
    pub(crate) configuration: Arc<[u8]>,
    /// 最初に使う所（起動の検査の文に出す。設定の中身は秘密を含み得るので出さない）
    pub(crate) place: Arc<str>,
}

impl ConfigurationUse {
    /// ログと誤りの文に足す、設定を上書きしている所（モジュールの基本の設定 `base` のままなら空）
    pub(crate) fn override_place(&self, base: &[u8]) -> String {
        if *self.configuration == *base {
            return String::new();
        }
        format!(" with the module_configuration of {}", self.place)
    }
}

/// 1 回の設定の読み込みの、使い回すモジュールの組の一覧（作った後は変えない）
pub struct ResidentSet {
    /// 一覧ごとに違う番号（ワーカーが、一覧が替わったことを見分ける。0 は使わない）
    id: u64,
    modules: HashMap<String, ModuleSet>,
    /// モジュールごとの、設定に現れる設定（起動の検査が 1 つずつ見る。B-986）
    uses: HashMap<String, Vec<ConfigurationUse>>,
}

impl ResidentSet {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// 組の数
    pub(crate) fn len(&self) -> usize {
        self.modules.values().map(|m| m.used.len()).sum()
    }

    /// 組（モジュール, 設定）の全部（ワーカーが先に作る。F-425）
    pub(crate) fn pairs(&self) -> impl Iterator<Item = (&str, &Arc<[u8]>)> {
        self.modules
            .iter()
            .flat_map(|(name, m)| m.used.iter().map(move |c| (name.as_str(), c)))
    }

    /// 設定に現れる、`module` の設定（どこも使わなければ空）
    pub(crate) fn uses(&self, module: &str) -> &[ConfigurationUse] {
        self.uses.get(module).map_or(&[], Vec::as_slice)
    }

    /// 組の [`ConfigurationUse::override_place`]
    pub(crate) fn override_place(&self, module: &str, configuration: &[u8]) -> String {
        let mut uses = self.uses(module).iter();
        let used = uses.find(|u| *u.configuration == *configuration);
        used.zip(self.base(module))
            .map_or_else(String::new, |(u, base)| u.override_place(base))
    }

    /// `threads` 本のスレッドのために足す枠の数
    pub(crate) fn reserve(&self, threads: usize) -> usize {
        self.len()
            .saturating_mul(threads)
            .saturating_mul(PER_THREAD)
    }

    /// ルートのどれかが、この `Arc` の設定で `module` を使うか（要求ごとには呼ばない）
    pub(crate) fn contains(&self, module: &str, configuration: &Arc<[u8]>) -> bool {
        self.modules
            .get(module)
            .and_then(|m| m.used.get(&**configuration))
            .is_some_and(|c| Arc::ptr_eq(c, configuration))
    }

    /// `module` の基本の設定（使い回すモジュールだけ）
    pub(crate) fn base(&self, module: &str) -> Option<&Arc<[u8]>> {
        self.modules.get(module).map(|m| &m.base)
    }
}

/// [`ResidentSet`] を作る（設定の読み込みの間だけ）
pub struct ResidentSetBuilder {
    /// 今のエンジンの一覧
    previous: Option<Arc<ResidentSet>>,
    modules: HashMap<String, ModuleSet>,
    uses: HashMap<String, Vec<ConfigurationUse>>,
    /// `uses` に在る設定（ルートの数だけ来るので、列を先頭から探さない）
    seen: HashMap<String, HashSet<Arc<[u8]>>>,
    /// 今読んでいるルート・リスナー
    place: Arc<str>,
}

impl ResidentSetBuilder {
    /// `previous`: リロードで、今のエンジンの一覧（中身の同じ組は、その `Arc` を使い続ける）
    pub fn new(config: Option<&WasmConfig>, previous: Option<Arc<ResidentSet>>) -> Self {
        let mut builder = Self {
            previous,
            modules: HashMap::new(),
            uses: HashMap::new(),
            seen: HashMap::new(),
            place: Arc::from(""),
        };
        let modules = config.filter(|c| c.enabled).map(|c| &c.modules);
        for m in modules.into_iter().flatten().filter(|m| m.instance_reuse) {
            let base = builder.known(&m.name, m.configuration.to_bytes());
            builder.modules.insert(
                m.name.clone(),
                ModuleSet {
                    base,
                    used: HashSet::new(),
                },
            );
        }
        builder
    }

    /// 今のエンジンの一覧の、同じ中身の `Arc`（無ければ `configuration` のまま）
    fn known(&self, module: &str, configuration: Arc<[u8]>) -> Arc<[u8]> {
        self.previous
            .as_ref()
            .and_then(|p| p.modules.get(module))
            .and_then(|m| m.get(&configuration))
            .map_or(configuration, Arc::clone)
    }

    /// この後の [`Self::share`]・[`Self::note`] のルート・リスナーの名前（起動の検査の文に出す）
    pub fn set_place(&mut self, place: &str) {
        self.place = Arc::from(place);
    }

    /// `module` を `configuration` で使う所が在る（起動の検査が見る。B-986）
    pub fn note(&mut self, module: &str, configuration: &Arc<[u8]>) {
        let known = self.seen.entry(module.to_string()).or_default();
        if known.insert(Arc::clone(configuration)) {
            let uses = self.uses.entry(module.to_string()).or_default();
            uses.push(ConfigurationUse {
                configuration: Arc::clone(configuration),
                place: Arc::clone(&self.place),
            });
        }
    }

    /// ルートが `module` を `configuration` で使う。使い回すモジュールなら、同じ中身で 1 つの `Arc` を返す
    pub fn share(&mut self, module: &str, configuration: Arc<[u8]>) -> Arc<[u8]> {
        self.note(module, &configuration);
        let shared = match self.modules.get(module) {
            // 使い回さないモジュールは `Arc` で見分けない
            None => return configuration,
            Some(m) => match m.get(&configuration) {
                Some(c) => Arc::clone(c),
                None => self.known(module, configuration),
            },
        };
        if let Some(m) = self.modules.get_mut(module) {
            m.used.insert(Arc::clone(&shared));
        }
        shared
    }

    pub fn finish(self) -> Arc<ResidentSet> {
        Arc::new(ResidentSet {
            id: NEXT_SET_ID.fetch_add(1, Ordering::Relaxed),
            modules: self.modules,
            uses: self.uses,
        })
    }
}

/// wasmtime が 1 つのメモリの枠に予約する番地の広さ（64 ビットの既定。`Tunables::default_u64` の `memory_reservation`）
const MEMORY_RESERVATION: u128 = 1 << 32;

/// 枠ごとに後ろへ置く守りの広さ（同じく `memory_guard_size`。番地の割り込みを使わないインタープリタでは数えない）
const MEMORY_GUARD: u128 = 32 << 20;

/// プロセスが使える番地の広さ（ビットの数）。小さい値で動く核もあるので、これより広くは使えない値を置く。分からない
/// アーキテクチャは検査しない
const ADDRESS_BITS: Option<u32> = if cfg!(target_os = "openbsd") {
    // プールを使わない
    None
} else if cfg!(any(
    target_arch = "x86_64",
    all(
        target_arch = "aarch64",
        any(target_os = "macos", target_os = "windows")
    )
)) {
    Some(47)
} else if cfg!(target_arch = "aarch64") {
    Some(48)
} else {
    None
};

/// プールのスタック 1 本が作る写像（VMA）の数: 守りのページと本体（wasmtime の `unix_stack_pool.rs` が、エンジンを作るときに
/// 1 本ずつ守りのページを `mprotect` する）
const VMAS_PER_STACK: u64 = 2;

/// 生きているインスタンス 1 つが足す写像の数の下限: メモリの枠の予約（アクセス不可）の中に、使う分の区画が 1 つできて、
/// 予約が前後に割れる。表のプールは全体が読み書き可能で、割れない
const VMAS_PER_RESIDENT: u64 = 2;

/// プール以外の写像（実行ファイル・スレッドのスタックと守り・アロケータの区画）のために、`vm.max_map_count` から引く数。
/// 動いている veil は確かにこれ以上を使うので、見積もりは多すぎない
const OTHER_MAPPINGS: u64 = 128;

/// プールの枠 1 つにつき足す写像の数の上限（多めの見積もり）。メモリの枠の予約が、像の前・像・像の後・残り（アクセス不可）に
/// 割れる。プールはモジュールごとにメモリも表も 1 つまで（`max_memories_per_module`・`max_tables_per_module` の既定）で、表の
/// プールは全体が 1 つの区画なので割れない。枠を返しても割れた形は残る（`MemoryImageSlot` は写像を戻さない）ので、今生きている
/// インスタンスでなく、全部の枠を数える（温かい空きの無い作り直しは、まだ使っていない枠を取るので、時間がたてば全部が割れ得る）
const VMAS_PER_INSTANCE_MAX: u64 = 4;

/// 多めの見積もりの「プール以外の写像」: 固定の分（実行ファイル・モジュールのコード・起動時のアロケータの区画など）と、
/// 要求の段のスレッド 1 本ごとの分（スタックと守り・シグナルのスタック・io_uring・アロケータの区画）
const OTHER_MAPPINGS_MAX_BASE: u64 = 512;
const OTHER_MAPPINGS_MAX_PER_THREAD: u64 = 32;

/// [`OTHER_MAPPINGS_MAX_BASE`] と、`threads` 本の分
pub(crate) fn other_mappings_max(threads: usize) -> u64 {
    OTHER_MAPPINGS_MAX_BASE
        .saturating_add((threads as u64).saturating_mul(OTHER_MAPPINGS_MAX_PER_THREAD))
}

/// `vm.max_map_count`。起動の時に 1 回だけ読む（[`read_map_count_limit`]）。読んでいなければ、この検査はしない
static MAP_COUNT_LIMIT: OnceLock<Option<u64>> = OnceLock::new();

/// `vm.max_map_count` を読んで持っておく。起動（と `veil -t`）の設定の読み込みの中で、サンドボックスを掛ける前に呼ぶ
/// （リロードでは読まない）。Linux 以外は何もしない
pub(crate) fn read_map_count_limit() {
    if cfg!(target_os = "linux") {
        MAP_COUNT_LIMIT.get_or_init(|| {
            // 理由付き allow: 起動の時の 1 回だけ（ワーカーを起こす前。データプレーン非経由）
            #[allow(clippy::disallowed_methods)]
            let text = std::fs::read_to_string("/proc/sys/vm/max_map_count");
            parse_map_count(text)
        });
    }
}

/// `/proc/sys/vm/max_map_count` の読みの結果（読めない・数でないなら `None`）
pub(crate) fn parse_map_count(read: std::io::Result<String>) -> Option<u64> {
    read.ok()?.trim().parse().ok()
}

/// 要求の段を走らせるワーカーのスレッドの数
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkerThreads {
    /// 全部（枠を足す数）
    pub(crate) requests: usize,
    /// そのうち、使い回すインスタンスを先に作る数（受けた要求を全部 https へ返す平文のリスナーは作らない）
    pub(crate) instances: usize,
}

/// 1 つのエンジンのプールが使う番地の広さと写像の数。番地と `mappings` は少なめに数える（ページへの丸め・表・ほかの割り当てを
/// 数えない）ので、起動を断るのに使う。`mappings_max` は多め（全部の枠が割れたと数える）で、起動の警告と作り直すリロードの
/// 拒否に使う（断っても前の設定で動き続けるので、間違えるなら断る側。B-1107）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PoolFootprint {
    /// インスタンスの枠の数（`total_memories` + 使い回すインスタンスの分）
    pub(crate) slots: u64,
    /// そのうち、使い回すインスタンスのために足した枠
    pub(crate) reserved: u64,
    /// 番地の広さ（バイト）
    pub(crate) address: u128,
    /// 写像の数（少なめ）
    pub(crate) mappings: u64,
    /// 写像の数（多め。プール以外の写像は [`other_mappings_max`]）
    pub(crate) mappings_max: u64,
}

impl PoolFootprint {
    /// `extra`: 使い回すインスタンスのために足す枠。`residents`: 起動の後、全ワーカーで生きている使い回すインスタンスの数
    /// （少なめの写像の数だけが使う）。OpenBSD はプールを使わないので 0
    pub(crate) fn new(
        pooling: &PoolingConfig,
        extra: usize,
        residents: usize,
        pulley: bool,
    ) -> Self {
        if cfg!(target_os = "openbsd") {
            return Self::default();
        }
        let slots = u64::from(pooling.total_memories).saturating_add(extra as u64);
        let stacks = slots.max(u64::from(super::registry::DEFAULT_TOTAL_INSTANCES));
        let guard = if pulley { 0 } else { MEMORY_GUARD };
        let memory = MEMORY_RESERVATION.max(pooling.max_memory_size as u128) + guard;
        let stack = super::registry::STACK_SLOT_SIZE as u128;
        let residents = residents as u64;
        let stack_mappings = stacks.saturating_mul(VMAS_PER_STACK);
        Self {
            slots,
            reserved: extra as u64,
            address: u128::from(slots)
                .saturating_mul(memory)
                .saturating_add(u128::from(stacks).saturating_mul(stack)),
            mappings: stack_mappings.saturating_add(residents.saturating_mul(VMAS_PER_RESIDENT)),
            mappings_max: stack_mappings
                .saturating_add(slots.saturating_mul(VMAS_PER_INSTANCE_MAX)),
        }
    }

    /// 2 つが並ぶとき
    pub(crate) fn plus(self, other: Self) -> Self {
        Self {
            slots: self.slots.saturating_add(other.slots),
            reserved: self.reserved.saturating_add(other.reserved),
            address: self.address.saturating_add(other.address),
            mappings: self.mappings.saturating_add(other.mappings),
            mappings_max: self.mappings_max.saturating_add(other.mappings_max),
        }
    }
}

/// 生きているエンジンのプール（B-1107）。印は wasmtime のエンジンの弱い参照: ストア（インスタンス）・モジュールがエンジンを持つ
/// ので、引けなくなった時が、プールの番地と写像が返る時。長い要求や接続が持つ前のエンジンは、作り直しを何度しても数に残る。
/// 触るのはエンジンの作成とリロードの検査だけ（要求の道では触らない）
#[derive(Default)]
pub(crate) struct LivePools(Mutex<Vec<(wasmtime::EngineWeak, PoolFootprint)>>);

impl LivePools {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(wasmtime::EngineWeak, PoolFootprint)>> {
        // 読み込みのときだけ通る。毒されていても、表はそのまま使える
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 作ったエンジンを足す
    pub(crate) fn add(&self, engine: &wasmtime::Engine, pool: PoolFootprint) {
        self.lock().push((engine.weak(), pool));
    }

    /// 生きているエンジンの合計（落ちたものは表から外す）
    pub(crate) fn total(&self) -> PoolFootprint {
        let mut pools = self.lock();
        pools.retain(|(engine, _)| engine.upgrade().is_some());
        pools
            .iter()
            .fold(PoolFootprint::default(), |sum, (_, p)| sum.plus(*p))
    }
}

/// 設定ファイルのルートから作ったエンジン（メッシュと試験のエンジンは数えない）
pub(crate) static LIVE_POOLS: LivePools = LivePools(Mutex::new(Vec::new()));

/// プールが収まるべき上限
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpaceLimits {
    /// 番地の空間（分からないアーキテクチャと OpenBSD は `None`）
    pub(crate) address: Option<u128>,
    /// `vm.max_map_count`（Linux で、起動の時に読めたときだけ）
    pub(crate) map_count: Option<u64>,
}

impl SpaceLimits {
    pub(crate) fn current() -> Self {
        Self {
            address: ADDRESS_BITS.map(|bits| 1u128 << bits),
            map_count: MAP_COUNT_LIMIT.get().copied().flatten(),
        }
    }

    /// `need` が収まらなければ、足りないものと、写像の数が足りないか。`other`: 写像の数の、プール以外の分（`estimate`）
    fn shortage(&self, need: PoolFootprint, estimate: Estimate) -> Option<(String, bool)> {
        let address = self.address.filter(|limit| need.address > *limit);
        let (count, other) = match estimate {
            Estimate::Least => (need.mappings, OTHER_MAPPINGS),
            Estimate::Most { threads } => (need.mappings_max, other_mappings_max(threads)),
        };
        let mappings = self
            .map_count
            .filter(|limit| count > limit.saturating_sub(other));
        let what: Vec<String> = [
            address.map(|limit| {
                format!(
                    "about {} TiB of address space (a process can use at most {} TiB)",
                    need.address.div_ceil(1 << 40),
                    limit >> 40
                )
            }),
            mappings.map(|limit| match estimate {
                Estimate::Least => format!(
                    "at least {count} memory mappings (vm.max_map_count is {limit}, and the rest \
                     of the process needs some of them)"
                ),
                Estimate::Most { .. } => format!(
                    "up to {count} memory mappings (vm.max_map_count is {limit}, and the rest of \
                     the process needs about {other} of them)"
                ),
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!what.is_empty()).then(|| (what.join(" and "), mappings.is_some()))
    }
}

/// 写像の数の数え方
#[derive(Clone, Copy, Debug)]
enum Estimate {
    /// 少なめ（起動を断る）
    Least,
    /// 多め（警告・リロードの拒否）。`threads`: 要求の段を走らせるスレッドの数
    Most { threads: usize },
}

/// どの読み込みでエンジンを作るか
#[derive(Clone, Copy, Debug)]
pub(crate) enum PoolLoad {
    /// 起動と `veil -t`。`engines` はリロードの間に並ぶエンジンの数（エンジンを引き継ぐ構成は 1）
    Start { engines: u32 },
    /// エンジンを作り直すリロード。`live` は生きているエンジンの合計（[`LivePools::total`]）
    Rebuild { live: PoolFootprint },
}

/// エンジンを作る前の、プールの検査（B-1107）。`Err` は作らない。`Ok` の文は警告する。使い回すインスタンスの枠を足さない構成
/// （生きているエンジンにも無い）は見ない
///
/// - 1 つ分が、少なめの見積もりで収まらなければ断る。
/// - 起動: 1 つ分が収まれば断らない。多めの見積もりで 1 つ分が収まらなければ、インスタンスを作れないことがあると警告する。
///   作り直すリロードの間の 2 つ分が、多めの見積もりで収まらなければ警告する。
/// - リロード: 生きているエンジンと新しいエンジンが、多めの見積もりで収まらなければ、作る前に断る。
///
/// `threads`: 要求の段を走らせるスレッドの数（プール以外の写像の見積もり）
pub(crate) fn check_pool_space(
    new: PoolFootprint,
    load: PoolLoad,
    limits: SpaceLimits,
    threads: usize,
) -> Result<Vec<String>, String> {
    let live = match load {
        PoolLoad::Rebuild { live } => live,
        PoolLoad::Start { .. } => PoolFootprint::default(),
    };
    if new.reserved == 0 && live.reserved == 0 {
        return Ok(Vec::new());
    }
    let configured = new.slots.saturating_sub(new.reserved);
    let head = if new.reserved == 0 {
        format!(
            "{} WASM instances ([wasm.defaults.pooling] total_memories)",
            new.slots
        )
    } else {
        format!(
            "{} WASM instances ({configured} from [wasm.defaults.pooling] total_memories and {} \
             for instance_reuse modules: 2 per configuration and worker thread)",
            new.slots, new.reserved
        )
    };
    // 値は起動の時に 1 回だけ読むので、上げた後は再起動が要る
    let advice = |mappings: bool| {
        let raise = if mappings {
            ", or raise vm.max_map_count and restart veil"
        } else {
            ""
        };
        format!(
            "lower total_memories, the number of worker threads or the number of \
             module_configuration values of instance_reuse modules{raise}"
        )
    };
    if let Some((what, mappings)) = limits.shortage(new, Estimate::Least) {
        return Err(format!("{head} need {what}; {}", advice(mappings)));
    }
    let most = Estimate::Most { threads };
    match load {
        PoolLoad::Start { engines } => {
            let mut warnings = Vec::new();
            if let Some((what, mappings)) = limits.shortage(new, most) {
                warnings.push(format!(
                    "{head} may need {what}, so some instances may fail to be created; {}",
                    advice(mappings)
                ));
            }
            if engines > 1 {
                if let Some((what, mappings)) = limits.shortage(new.plus(new), most) {
                    warnings.push(format!(
                        "{head}: a reload that rebuilds the WASM engine holds the old and the new \
                         instances at the same time, which needs {what}: veil will refuse such a \
                         reload, so restart it to apply a change. To make reloads possible, {}",
                        advice(mappings)
                    ));
                }
            }
            Ok(warnings)
        }
        PoolLoad::Rebuild { .. } => match limits.shortage(live.plus(new), most) {
            // 生きているエンジンが無ければ、新しいエンジンだけの話
            Some((what, mappings)) if live.slots == 0 => {
                Err(format!("{head} need {what}; {}", advice(mappings)))
            }
            Some((what, mappings)) => Err(format!(
                "a reload holds the {} instances of the WASM engines still loaded (a replaced \
                 engine stays until the requests and connections using it end) and {head} at the \
                 same time, which needs {what}; restart veil to apply this change, or {}",
                live.slots,
                advice(mappings)
            )),
            None => Ok(Vec::new()),
        },
    }
}

/// 使い回さないインスタンス（既定のモジュール・L4・要求の外のコールバック）の数の上限。枠を足したエンジンに 1 つ（全ワーカーで合わせて
/// 数える。スレッドごとに分けると、1 つのワーカーに要求が寄る構成で早く尽きる）。
///
/// 数えは `Arc` の参照の数そのもの（インスタンス 1 つに、足す 1 回と引く 1 回だけ。別に数えると、ストアが数えを指すための
/// 参照の増減が要る）
pub(crate) struct InstanceQuota {
    slots: Arc<()>,
    limit: usize,
}

/// 使い回さないインスタンス 1 つの枠（ストアが持ち、落ちると返る。数えないエンジンでは、枠を待つ人への知らせだけ）。
///
/// ストアの `data` に在り、wasmtime は `data` をプールの枠より先に落とす。その間は、ほかのワーカーが数えの上では空いた枠を取って、
/// 使い回すインスタンスのために足した枠をほんの一瞬使い得る。上限を超えたまま残ることは無く、使い回すインスタンスの作成は
/// 枠切れを約 130 ミリ秒の間やり直すので、作り直しは失敗しない
pub(crate) struct InstancePermit {
    _slot: Option<Arc<()>>,
    /// 枠を待つ人（B-1067）が見る
    hold: SlotHold,
}

impl InstancePermit {
    pub(super) fn new(slot: Option<Arc<()>>) -> Self {
        Self {
            _slot: slot,
            hold: SlotHold::new(),
        }
    }

    /// プールの枠を取れなかった: 数えを返す（枠が空いた事にはしない）
    pub(super) fn cancel(self) {
        self.hold.cancel();
    }
}

impl InstanceQuota {
    fn new(limit: usize) -> Self {
        Self {
            slots: Arc::new(()),
            limit,
        }
    }

    /// 上限
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    /// 待っても枠が空かなかった（[`Self::take`]）
    pub(crate) fn exhausted(&self) -> anyhow::Error {
        anyhow::anyhow!(
            "all {} instances are in use ([wasm.defaults.pooling] total_memories, total_tables)",
            self.limit
        )
    }

    /// 使っている数
    pub(crate) fn used(&self) -> usize {
        Arc::strong_count(&self.slots) - 1
    }

    /// 枠を 1 つ取る（尽きていれば `None`）。上限を超えて渡すことは無い: 足した後の数を見るので、同時に最後の 1 つを取り合った
    /// 後の方は、先の方の分も見える。取り合いになったら返してやり直す（空いているのに `None` を返さない）
    pub(crate) fn take(&self) -> Option<InstancePermit> {
        while self.used() < self.limit {
            let slot = Arc::clone(&self.slots);
            if self.used() <= self.limit {
                return Some(InstancePermit::new(Some(slot)));
            }
            drop(slot);
            std::hint::spin_loop();
        }
        None
    }
}

/// 1 つのエンジンの、使い回すインスタンスの組と枠
pub(crate) struct EngineResidents {
    /// 今の設定の組（設定のルートから作っていないエンジン〈メッシュ・試験〉は `None` = どの組も使い、枠は足さない）
    set: arc_swap::ArcSwapOption<ResidentSet>,
    /// エンジンを作ったときの組の数（枠を足した数。エンジンを引き継ぐリロードでも増やせない）
    reserved: Option<usize>,
    /// 足した枠の数
    extra: usize,
    /// 使い回さないインスタンスの数の上限。プールを使う OS（OpenBSD 以外）で枠を足したときだけ `Some`（足していなければ
    /// プールの大きさは設定の値のままで、上限はプールが守る）。エンジンを作るときに決まり、エンジンを引き継ぐリロードでも変わらない
    pub(crate) quota: Option<InstanceQuota>,
    /// ワーカー 1 つの、使い回さないインスタンスの枠の取り分（1 以上。[`super::slot_turns`]）
    share: usize,
    /// リロードで別のエンジンに替わった（[`Self::retire`]）
    retired: AtomicBool,
}

impl EngineResidents {
    /// `threads`: 要求の段を走らせるワーカーのスレッドの数
    pub(crate) fn new(
        pooling: &PoolingConfig,
        set: Option<Arc<ResidentSet>>,
        threads: usize,
    ) -> Self {
        let extra = set.as_ref().map_or(0, |s| s.reserve(threads));
        // 数えは全ワーカーが同じ番地を書くので、要るときだけ持つ。OpenBSD はプールを使わず、枠も上限も無い
        let counted = cfg!(not(target_os = "openbsd")) && extra > 0;
        let slots = pooling.total_memories.min(pooling.total_tables) as usize;
        Self {
            reserved: set.as_ref().map(|s| s.len()),
            extra,
            set: arc_swap::ArcSwapOption::from(set),
            // Rust 等のモジュールはメモリと表を 1 つずつ使う。少ない方で止めないと、使い回すインスタンスの分の枠を使う
            quota: counted.then(|| InstanceQuota::new(slots)),
            share: (slots / threads.max(1)).max(1),
            retired: AtomicBool::new(false),
        }
    }

    /// ワーカー 1 つの、使い回さないインスタンスの枠の取り分
    pub(super) fn share(&self) -> usize {
        self.share
    }

    /// 使い回さないインスタンスを 1 つ作る前に取る枠。数えの上で尽きていれば `Err`（数えないエンジンでは、尽きているかは
    /// 作ってみて分かる）
    pub(super) fn permit(&self) -> Result<InstancePermit, &InstanceQuota> {
        match &self.quota {
            Some(quota) => quota.take().ok_or(quota),
            None => Ok(InstancePermit::new(None)),
        }
    }

    /// `configured`（`[wasm.defaults.pooling]` の値）に、使い回すインスタンスの分を足した枠の数
    #[cfg_attr(target_os = "openbsd", allow(dead_code))]
    pub(crate) fn with_reserve(&self, configured: u32) -> u32 {
        configured.saturating_add(u32::try_from(self.extra).unwrap_or(u32::MAX))
    }

    /// 今の設定の組
    pub(crate) fn set(&self) -> Option<Arc<ResidentSet>> {
        self.set.load_full()
    }

    /// 今の一覧の番号（一覧が無ければ 0）
    pub(crate) fn set_id(&self) -> u64 {
        self.set.load().as_ref().map_or(0, |s| s.id())
    }

    /// リロードで別のエンジンに替わった: どの組も、新しい要求は使わない。ワーカーは [`super::resident::release_unused`] で
    /// インスタンスを手放し、処理中の要求が使うものは、その要求が終わると無くなる。一覧の無いエンジンでは何もしない
    pub(crate) fn retire(&self) {
        if self.set_id() == 0 {
            return;
        }
        self.retired.store(true, Ordering::Release);
        self.set
            .store(Some(ResidentSetBuilder::new(None, None).finish()));
    }

    /// [`Self::retire`] の後か。新しいインスタンスは作らないので、交代したインスタンスの数を限らない（限ると、処理中の要求の
    /// インスタンスを捨てる）
    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    /// 次の設定の組に替える（設定を入れ替える直前。ワーカーは [`super::resident::release_unused`] で古い組を手放す）
    pub(crate) fn adopt(&self, set: Arc<ResidentSet>) {
        self.set.store(Some(set));
    }

    /// `set` の組を、足してある枠で持てるか。持てなければ理由
    pub(crate) fn fits(&self, set: &ResidentSet) -> Result<(), String> {
        match self.reserved {
            Some(reserved) if set.len() > reserved => Err(format!(
                "the routes use {} configurations of instance_reuse modules, and the running \
                 WASM engine has room for {reserved}",
                set.len()
            )),
            _ => Ok(()),
        }
    }

    /// 1 つのスレッドに残してよい、交代したインスタンスの数
    pub(crate) fn max_retired(&self) -> usize {
        self.reserved.map_or(usize::MAX, |n| n.max(1))
    }
}

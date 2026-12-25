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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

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
        if *self.base == *configuration && !crate::wasm::mutant(54) {
            return Some(&self.base);
        }
        self.used.get(configuration)
    }
}

/// 1 回の設定の読み込みの、使い回すモジュールの組の一覧（作った後は変えない）
pub struct ResidentSet {
    /// 一覧ごとに違う番号（ワーカーが、一覧が替わったことを見分ける）
    id: u64,
    modules: HashMap<String, ModuleSet>,
}

impl ResidentSet {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// 組の数
    pub(crate) fn len(&self) -> usize {
        self.modules.values().map(|m| m.used.len()).sum()
    }

    /// `threads` 本のスレッドのために足す枠の数
    fn reserve(&self, threads: usize) -> usize {
        self.len()
            .saturating_mul(threads)
            .saturating_mul(PER_THREAD)
    }

    /// ルートのどれかが、この `Arc` の設定で `module` を使うか（要求ごとには呼ばない）
    pub(crate) fn contains(&self, module: &str, configuration: &Arc<[u8]>) -> bool {
        if crate::wasm::mutant(52) {
            return true;
        }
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
}

impl ResidentSetBuilder {
    /// `previous`: リロードで、今のエンジンの一覧（中身の同じ組は、その `Arc` を使い続ける）
    pub fn new(config: Option<&WasmConfig>, previous: Option<Arc<ResidentSet>>) -> Self {
        let mut builder = Self {
            previous,
            modules: HashMap::new(),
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
        if crate::wasm::mutant(53) {
            return configuration;
        }
        self.previous
            .as_ref()
            .and_then(|p| p.modules.get(module))
            .and_then(|m| m.get(&configuration))
            .map_or(configuration, Arc::clone)
    }

    /// ルートが `module` を `configuration` で使う。使い回すモジュールなら、同じ中身で 1 つの `Arc` を返す
    pub fn share(&mut self, module: &str, configuration: Arc<[u8]>) -> Arc<[u8]> {
        if crate::wasm::mutant(52) {
            return configuration;
        }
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
        })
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

/// 使い回さないインスタンス 1 つの枠（ストアが持ち、落ちると返る）。
///
/// ストアの `data` に在り、wasmtime は `data` をプールの枠より先に落とす。その間は、ほかのワーカーが数えの上では空いた枠を取って、
/// 使い回すインスタンスのために足した枠をほんの一瞬使い得る。上限を超えたまま残ることは無く、使い回すインスタンスの作成は
/// 枠切れを約 130 ミリ秒の間やり直すので、作り直しは失敗しない
pub(crate) struct InstancePermit {
    _slot: Arc<()>,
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

    /// 使っている数
    pub(crate) fn used(&self) -> usize {
        Arc::strong_count(&self.slots) - 1
    }

    /// 枠を 1 つ取る（尽きていれば `None`）。上限を超えて渡すことは無い: 足した後の数を見るので、同時に最後の 1 つを取り合った
    /// 後の方は、先の方の分も見える。取り合いになったら返してやり直す（空いているのに `None` を返さない）
    pub(crate) fn take(&self) -> Option<InstancePermit> {
        while self.used() < self.limit || crate::wasm::mutant(57) {
            if crate::wasm::mutant(57) {
                return Some(InstancePermit {
                    _slot: Arc::new(()),
                });
            }
            let slot = Arc::clone(&self.slots);
            if self.used() <= self.limit || crate::wasm::mutant(68) {
                if crate::wasm::mutant(64) {
                    std::mem::forget(Arc::clone(&slot));
                }
                return Some(InstancePermit { _slot: slot });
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
        // 変異 76 = いつも数える・77 = いつも数えない
        let counted = (cfg!(not(target_os = "openbsd")) && extra > 0 || crate::wasm::mutant(76))
            && !crate::wasm::mutant(77);
        Self {
            reserved: set.as_ref().map(|s| s.len()),
            extra,
            set: arc_swap::ArcSwapOption::from(set),
            // Rust 等のモジュールはメモリと表を 1 つずつ使う。少ない方で止めないと、使い回すインスタンスの分の枠を使う
            quota: counted.then(|| {
                InstanceQuota::new(if crate::wasm::mutant(66) {
                    pooling.total_memories
                } else {
                    pooling.total_memories.min(pooling.total_tables)
                } as usize)
            }),
        }
    }

    /// `configured`（`[wasm.defaults.pooling]` の値）に、使い回すインスタンスの分を足した枠の数
    #[cfg_attr(target_os = "openbsd", allow(dead_code))]
    pub(crate) fn with_reserve(&self, configured: u32) -> u32 {
        if crate::wasm::mutant(60) {
            return configured;
        }
        configured.saturating_add(u32::try_from(self.extra).unwrap_or(u32::MAX))
    }

    /// 今の設定の組
    pub(crate) fn set(&self) -> Option<Arc<ResidentSet>> {
        self.set.load_full()
    }

    /// 次の設定の組に替える（設定を入れ替える直前。ワーカーは [`super::resident::release_unused`] で古い組を手放す）
    pub(crate) fn adopt(&self, set: Arc<ResidentSet>) {
        self.set.store(Some(set));
    }

    /// `set` の組を、足してある枠で持てるか。持てなければ理由
    pub(crate) fn fits(&self, set: &ResidentSet) -> Result<(), String> {
        match self.reserved {
            Some(reserved) if set.len() > reserved && !crate::wasm::mutant(61) => Err(format!(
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

//! 使い回すインスタンス（[`super::resident`]）を、要求を待たずに作っておく係（F-425）。
//!
//! ワーカーは、受け付けを始める前・ルートの表が新しい設定のものに替わった最初の要求・受け付けの輪が 1 秒ごとに起きるアイドル点で
//! [`keep_residents`] を呼ぶ。組の一覧（[`super::resident_set::ResidentSet`]）の番号が前に見たものと同じなら、何もしない。
//! 替わっていたら、ワーカーのタスクが組を 1 つずつ作る。このためのタイマーも、常に動いているタスクも無い。
//!
//! 作る途中に来た要求は、要求が作り始めたときと同じに、同じ 1 回を待つ。作れなかった組は、次に使う要求がまた試す。

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use super::engine::FilterEngine;
use super::resident_set::ResidentSet;
use crate::system::CatchUnwindFuture;

struct Keeper {
    /// 前に見た組の一覧の番号（無ければ 0）
    seen: Cell<u64>,
    /// これから組を作るエンジン
    next: RefCell<Option<Arc<FilterEngine>>>,
    /// 作るタスクが在る（1 つのスレッドに 1 つまで: 替わる前の設定のものを作り終えてから、次の設定のものを作る）
    running: Cell<bool>,
}

thread_local! {
    static KEEPER: Keeper = const {
        Keeper {
            seen: Cell::new(0),
            next: RefCell::new(None),
            running: Cell::new(false),
        }
    };
}

/// このワーカーに、`current`（今の設定のエンジン）の組のインスタンスを作っておく。前に見た組の一覧のままなら何もしない（使い回す
/// インスタンスを使わない設定では、番号 1 つの比べだけ）
pub fn keep_residents(current: Option<&Arc<FilterEngine>>) {
    let id = current.map_or(0, |e| e.residents().set_id());
    let _ = KEEPER.try_with(|k| {
        if k.seen.get() != id {
            follow(k, id, current);
        }
    });
}

#[cold]
fn follow(k: &Keeper, id: u64, current: Option<&Arc<FilterEngine>>) {
    let engine = current.filter(|e| e.residents().set().is_some_and(|s| s.len() > 0));
    if engine.is_some() && !crate::runtime::has_driver() {
        return;
    }
    k.seen.set(id);
    let start = engine.is_some() && !k.running.get();
    let old = k.next.replace(engine.map(Arc::clone));
    drop(old);
    if start {
        k.running.set(true);
        let running = Running;
        crate::runtime::spawn_or_drop(async move {
            let _running = running;
            while let Some(engine) = take_next() {
                start_all(&engine).await;
            }
        });
    }
}

/// タスクが終わった・落ちた（ワーカーの終わり・panic）
struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        let _ = KEEPER.try_with(|k| k.running.set(false));
    }
}

fn take_next() -> Option<Arc<FilterEngine>> {
    KEEPER.with(|k| k.next.borrow_mut().take())
}

/// まだ始めていない分のエンジンを手放す（ワーカーのスレッドの終わりで、ランタイムが生きているうちに呼ぶ。スレッドローカルの
/// 破棄の中でエンジンを落とさない。B-118 と同じ）
#[allow(dead_code)]
pub(super) fn release_local() {
    let old = KEEPER
        .try_with(|k| {
            k.seen.set(0);
            k.next.borrow_mut().take()
        })
        .unwrap_or_default();
    drop(old);
}

/// 作るタスクが在るか（試験用）
#[cfg(test)]
pub(super) fn is_running() -> bool {
    KEEPER.with(|k| k.running.get())
}

/// `engine` の今の組を 1 つずつ作る。途中でリロードが一覧を替えたらやめる（次の一覧は、ワーカーが見つけたときに始める）
async fn start_all(engine: &Arc<FilterEngine>) {
    let residents = engine.residents();
    let Some(set) = residents.set() else { return };
    for (module, configuration) in set.pairs() {
        if residents.set_id() != set.id() {
            return;
        }
        let (engine, set) = (Arc::clone(engine), Arc::clone(&set));
        let (module, configuration) = (module.to_string(), Arc::clone(configuration));
        // B-1180: 接続の外のタスクの panic は、ワーカーのスレッドを（全部の接続ごと）止める。接続のタスクと同じに受けて、残りの
        // 組へ進む（作りかけは捨てられ、待っている要求は失敗する。`resident::Resident::interrupted`）
        CatchUnwindFuture::new(start_one(engine, set, module, configuration)).await;
        crate::runtime::yield_now().await;
    }
}

async fn start_one(
    engine: Arc<FilterEngine>,
    set: Arc<ResidentSet>,
    module: String,
    configuration: Arc<[u8]>,
) {
    if let Err(e) = engine.start_resident(&module, &configuration).await {
        crate::logging::log_throttled!(
            warn,
            "[wasm:{}] could not start an instance{} before the first request; the next request of \
             this worker that uses the module tries again: {:#}",
            module,
            set.override_place(&module, &configuration),
            e
        );
    }
}

//! アロケーション計測（F-165 Phase 1: `alloc-stats` feature）。
//!
//! 「1 リクエストあたりのヒープアロケーション回数」を**実測**するための診断専用
//! ビルドを提供する。内側のアロケータ（mimalloc / jemalloc / システムアロケータ）
//! を [`CountingAllocator`] で包み、`alloc` / `dealloc` / `realloc` の呼び出し回数と
//! 確保バイト数を [`AtomicU64`] でカウントする。
//!
//! この feature はデフォルトビルドに含まれない（`default` 不変・opt-in）。
//! 無効時はモジュール自体がコンパイルされないため、通常ビルドへの影響はゼロ
//! （コード生成・実行時オーバーヘッドとも無し）。
//!
//! ## なぜ `Ordering::Relaxed` で良いか
//!
//! カウンタは負荷試験時に「大まかな傾向」を掴むための**参考値**であり、他のメモリ
//! 操作との happens-before 関係を必要としない。アロケータ呼び出し自体は各スレッドが
//! 独立して行うため、カウンタ間の順序性・可視性の即時性を保証する必要はなく、
//! `SeqCst`/`AcqRel` によるメモリバリアコストを払う理由がない。合計値は
//! `snapshot()` 呼び出し時点までに各 CPU から見えているインクリメントを集計した
//! 近似値になるが、計測用途では十分な精度である。
//!
//! ## 使い方
//!
//! ```ignore
//! use veil::alloc_stats;
//!
//! // ウォームアップ（ワーカー起動・設定ロードなどのコールドパス分を除外）後に
//! // カウンタをゼロクリアしてから負荷をかける
//! alloc_stats::reset();
//!
//! // 例: h2load -n 10000 ... で 10000 リクエストを打つ
//!
//! let snap = alloc_stats::snapshot();
//! println!("allocs/req = {}", snap.allocs as f64 / 10000.0);
//! ```
//!
//! `metrics` feature も同時に有効な場合は `veil_alloc_allocs_total` 等の
//! Prometheus ゲージとしてスクレイプ時点のスナップショットが公開される
//! （[`crate::metrics`] を参照）。

use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicU64, Ordering};

/// アロケーション回数（`alloc` + `alloc_zeroed`）
static ALLOCS: AtomicU64 = AtomicU64::new(0);
/// 解放回数（`dealloc`）
static DEALLOCS: AtomicU64 = AtomicU64::new(0);
/// 再確保回数（`realloc`）
static REALLOCS: AtomicU64 = AtomicU64::new(0);
/// 確保した合計バイト数（`alloc`/`alloc_zeroed` は要求サイズ、`realloc` は新サイズを加算）
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
/// 解放した合計バイト数（`dealloc` は解放サイズ、`realloc` は旧サイズを加算）。
/// `ALLOC_BYTES - FREED_BYTES` が生存バイト数になる（F-185: リーク試験で使う）
static FREED_BYTES: AtomicU64 = AtomicU64::new(0);

/// 内側のアロケータ `A` に処理を委譲しつつ、呼び出し回数・バイト数を計測する
/// `#[global_allocator]`。
///
/// カウンタ自体はモジュールレベルの `static AtomicU64`（本プロセス内で唯一の
/// グローバルアロケータを想定）で保持するため、`CountingAllocator` 自体は
/// ゼロサイズラッパーとして振る舞う。
pub struct CountingAllocator<A>(pub A);

#[cfg(test)]
thread_local! {
    /// 試験用: このスレッドの確保の回数（確保し直しを含む。ほかの試験の確保が混ざらない）
    static HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    static TRACING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static BUSY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TRACES: std::cell::RefCell<Vec<std::backtrace::Backtrace>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn trace_start() {
    BUSY.set(true);
    TRACES.with(|t| t.borrow_mut().clear());
    BUSY.set(false);
    TRACING.set(true);
}

#[cfg(test)]
pub(crate) fn trace_stop() -> String {
    TRACING.set(false);
    let mut out = String::new();
    TRACES.with(|t| {
        for (i, bt) in t.borrow().iter().enumerate() {
            let text = format!("{bt}");
            let lines: Vec<&str> = text.lines().collect();
            out.push_str(&format!("--- alloc {i}:"));
            let mut kept = 0;
            let mut n = 0;
            while n < lines.len() && kept < 5 {
                let sym = lines[n].trim();
                if sym.contains("veil::") && !sym.contains("alloc_stats") {
                    let at = lines.get(n + 1).map(|l| l.trim()).unwrap_or("");
                    let prev = if kept == 0 && n >= 2 {
                        lines[n - 2].trim()
                    } else {
                        ""
                    };
                    if kept == 0 {
                        out.push_str(&format!(" [from {prev}]"));
                    }
                    out.push_str(&format!(
                        " | {sym} {}",
                        at.rsplit("src/").next().unwrap_or("")
                    ));
                    kept += 1;
                }
                n += 1;
            }
            out.push('\n');
        }
    });
    out
}

#[cfg(test)]
fn count_here() {
    if BUSY.try_with(|b| b.get()).unwrap_or(false) {
        return;
    }
    if TRACING.try_with(|b| b.get()).unwrap_or(false) {
        BUSY.set(true);
        let bt = std::backtrace::Backtrace::force_capture();
        TRACES.with(|t| t.borrow_mut().push(bt));
        BUSY.set(false);
    }
    // スレッドの終わりの破棄の中の確保は数えない
    let _ = HERE.try_with(|n| n.set(n.get() + 1));
}

/// 試験用: このスレッドの確保の回数
#[cfg(test)]
pub(crate) fn allocs_here() -> u64 {
    HERE.get()
}

// SAFETY: `alloc`/`dealloc`/`realloc`/`alloc_zeroed` は全て内側の `A` の実装へ
// そのまま委譲しており、カウンタ更新（`Relaxed` の `AtomicU64::fetch_add`）は
// メモリ安全性に影響しない副作用のみを持つ。`Layout` はそのまま渡すため、
// `A: GlobalAlloc` の安全性契約をそのまま引き継ぐ。
unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAllocator<A> {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        #[cfg(test)]
        count_here();
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { self.0.alloc(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        DEALLOCS.fetch_add(1, Ordering::Relaxed);
        FREED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { self.0.dealloc(ptr, layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        #[cfg(test)]
        count_here();
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { self.0.alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        #[cfg(test)]
        count_here();
        REALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        FREED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { self.0.realloc(ptr, layout, new_size) }
    }
}

/// ある時点でのアロケーションカウンタのスナップショット。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocSnapshot {
    /// `alloc` + `alloc_zeroed` の呼び出し回数
    pub allocs: u64,
    /// `dealloc` の呼び出し回数
    pub deallocs: u64,
    /// `realloc` の呼び出し回数
    pub reallocs: u64,
    /// 確保した合計バイト数
    pub alloc_bytes: u64,
    /// 解放した合計バイト数（`realloc` の旧サイズを含む）
    pub freed_bytes: u64,
}

impl AllocSnapshot {
    /// 生存しているアロケーションの数（`allocs - deallocs`）
    pub fn live_allocs(&self) -> i64 {
        self.allocs as i64 - self.deallocs as i64
    }

    /// 生存しているバイト数（`alloc_bytes - freed_bytes`）。アロケータの保持・返却の揺れを
    /// 含まない「生きているヒープ」の量で、リークの判定に使う（F-185）
    pub fn live_bytes(&self) -> i64 {
        self.alloc_bytes as i64 - self.freed_bytes as i64
    }
}

/// 現在のアロケーションカウンタを読み取る。
///
/// 負荷試験では `reset()` 直後から `snapshot()` までの間に処理したリクエスト数で
/// `allocs` を割ることで「1 リクエストあたりのアロケーション回数」を求める。
pub fn snapshot() -> AllocSnapshot {
    AllocSnapshot {
        allocs: ALLOCS.load(Ordering::Relaxed),
        deallocs: DEALLOCS.load(Ordering::Relaxed),
        reallocs: REALLOCS.load(Ordering::Relaxed),
        alloc_bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        freed_bytes: FREED_BYTES.load(Ordering::Relaxed),
    }
}

/// 全カウンタをゼロクリアする。
///
/// ワーカー起動・設定ロードなど計測対象外のコールドパスで発生したアロケーションを
/// 除外するため、負荷試験のウォームアップ完了後に呼び出す想定。
pub fn reset() {
    ALLOCS.store(0, Ordering::Relaxed);
    DEALLOCS.store(0, Ordering::Relaxed);
    REALLOCS.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    FREED_BYTES.store(0, Ordering::Relaxed);
}

/// 現在のスナップショットを `tag` 付きでログ出力する。
///
/// テストやツールから任意のタイミングで手軽に呼べる補助関数。定期的な
/// バックグラウンドポーリングは行わない（呼び出し側が明示的にトリガーする）。
pub fn log_snapshot(tag: &str) {
    let snap = snapshot();
    ftlog::info!(
        "alloc-stats[{}]: allocs={} deallocs={} reallocs={} alloc_bytes={} live_bytes={}",
        tag,
        snap.allocs,
        snap.deallocs,
        snap.reallocs,
        snap.alloc_bytes,
        snap.live_bytes(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // グローバルカウンタを共有するため、テストを直列化する。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn counters_increase_across_vec_allocation() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset();
        let before = snapshot();

        let mut v: Vec<u64> = Vec::with_capacity(4);
        for i in 0..1024u64 {
            v.push(i);
        }
        // ドロップして dealloc を発生させる
        drop(v);

        let after = snapshot();
        assert!(after.allocs > before.allocs, "alloc count should increase");
        assert!(
            after.deallocs > before.deallocs,
            "dealloc count should increase"
        );
        assert!(
            after.alloc_bytes > before.alloc_bytes,
            "alloc bytes should increase"
        );
    }

    #[test]
    fn reset_zeroes_all_counters() {
        let _guard = TEST_LOCK.lock().unwrap();

        // 何かしらアロケーションを発生させてからリセットする
        let v: Vec<u8> = vec![1, 2, 3, 4];
        drop(v);

        reset();
        let snap = snapshot();
        assert_eq!(
            snap,
            AllocSnapshot {
                allocs: 0,
                deallocs: 0,
                reallocs: 0,
                alloc_bytes: 0,
                freed_bytes: 0,
            }
        );
    }

    #[test]
    fn live_bytes_return_after_free() {
        let _guard = TEST_LOCK.lock().unwrap();
        // 他のテストスレッドのアロケーションも数えるため、差は自分の確保量より十分小さいかで見る
        let before = snapshot();
        let mut v: Vec<u8> = Vec::with_capacity(1 << 20);
        v.reserve(4 << 20); // realloc（旧サイズの解放も数える）
        let mid = snapshot();
        assert!(mid.live_bytes() - before.live_bytes() >= (4 << 20));
        assert!(mid.live_allocs() - before.live_allocs() >= 1);
        drop(v);
        let after = snapshot();
        assert!((after.live_bytes() - before.live_bytes()).abs() < (1 << 20));
    }
}

//! 試験用: スレッドの終わりのスレッドローカルの破棄の順を、どの環境でも両方とも作る（B-729）。
//!
//! std はネイティブのスレッドローカル（Linux・FreeBSD・NetBSD・macOS・Windows）を、そのスレッドで初めて使った順の逆に
//! 破棄する（glibc の `__cxa_thread_atexit_impl`・それの無い musl などで使う std 自身の表。どちらも後から登録したものを
//! 先に）。値を持つスレッドローカル（保持）と、値の drop が触るランタイムのスレッドローカルのどちらを先に使ったかで、
//! 破棄の順が決まる:
//!
//! - [`Order::HolderFirst`] は保持を先に使う。ランタイムのスレッドローカルが先に破棄され、値の drop はその後に走る
//!   （直す前の `with` はここで panic し、破棄の中の panic はプロセスを abort する）
//! - [`Order::HolderLast`] は保持を後に使う。値が先に落ち、ランタイムのスレッドローカルはまだ生きている
//! - `Order::InMake` は `make` の中で `touch_holder` を呼んだところで保持を使う（ほかのスレッドローカルとの間に
//!   挟む、手で決めた順。今は io_uring と Wasm の試験だけが使うので、そのビルドだけにある）
//!
//! どちらの順も実際のプログラムで起きる（プールが先に使われるか、ランタイムが先に使われるか）ので、試験は両方を見る。
//! OpenBSD（ネイティブのスレッドローカルが無く、pthread のキーで持つ）は破棄の後の `with` が値を作り直すので、これらの
//! 試験は abort を見ない（`docs/dev/runtime-and-platforms.md` の B-729 の規則）。

use std::any::Any;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

thread_local! {
    static HOLDER: RefCell<Vec<Box<dyn Any>>> = const { RefCell::new(Vec::new()) };
}

/// 保持するスレッドローカルを、値を作る前に使うか後に使うか（`make` の中で使うか）
#[derive(Clone, Copy, Debug)]
pub(crate) enum Order {
    HolderFirst,
    HolderLast,
    /// 使うのは今は io_uring の試験（`runtime::uring::executor` の `DEFERRED_GUARDS` の順）と、Wasm の使い回す
    /// インスタンスの試験（実行器だけが先に破棄される順。B-1152）だけ
    #[cfg(any(veil_rt_uring, feature = "wasm"))]
    InMake,
}

/// 保持するスレッドローカルを今使う（[`Order::InMake`] の `make` が、ほかのスレッドローカルとの間で呼ぶ）
#[cfg(any(veil_rt_uring, feature = "wasm"))]
pub(crate) fn touch_holder() {
    HOLDER.with(|_| ());
}

/// 値が落ちたことを知らせる印（スレッドの終わりの破棄の中で値の drop まで進んだことを確かめる）
struct Dropped<T> {
    value: Option<T>,
    flag: Arc<AtomicBool>,
}

impl<T> Drop for Dropped<T> {
    fn drop(&mut self) {
        drop(self.value.take());
        self.flag.store(true, Ordering::SeqCst);
    }
}

/// 新しいスレッドで `make` を呼び、返した値をスレッドローカルに持たせたままスレッドを終える。スレッドが普通に終わり
/// （join が `Ok`）、値の drop まで進んだことを確かめる。直す前の drop が破棄済みのスレッドローカルに `with` で触ると、
/// ここへ戻らずにプロセスが abort する（`fatal runtime error: thread local panicked on drop`）。
///
/// `name` は試験の名前（`exit_order_tests!` は `module_path!()` と順の名前を渡す）で、スレッドの名前にする。abort の
/// 直前の panic の行（`thread '<name>' panicked at`）が試験を名指す
pub(crate) fn leave_at_thread_exit<T: 'static>(
    name: &'static str,
    order: Order,
    make: impl FnOnce() -> T + Send + 'static,
) {
    let flag = Arc::new(AtomicBool::new(false));
    let f = flag.clone();
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            if matches!(order, Order::HolderFirst) {
                HOLDER.with(|_| ());
            }
            let value = make();
            HOLDER.with(|h| {
                h.borrow_mut().push(Box::new(Dropped {
                    value: Some(value),
                    flag: f,
                }))
            });
        })
        .unwrap()
        .join()
        .expect("the thread ends normally");
    assert!(
        flag.load(Ordering::SeqCst),
        "the value was dropped while the thread-locals were destroyed"
    );
}

/// drop で `f` を呼ぶ値（drop の経路の関数〈プールへ返す・ドライバの有無を見る〉を、スレッドの終わりの破棄の中で
/// 呼ばせる）
pub(crate) struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnDrop<F> {
    pub(crate) fn new(f: F) -> Self {
        Self(Some(f))
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// 破棄の順の 2 つの試験（モジュール `$name` の `holder_first`・`holder_last`）を作る。`$make` は値を作る閉包で、
/// 呼び出したモジュールの名前を使える（生成するモジュールは `use super::*`）。スレッドの名前は試験の名前
/// （`module_path!()` は生成したモジュール `…::$name` を指す）
macro_rules! exit_order_tests {
    ($name:ident, $make:expr) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            #[test]
            fn holder_first() {
                $crate::runtime::exit_order::leave_at_thread_exit(
                    concat!(module_path!(), "::holder_first"),
                    $crate::runtime::exit_order::Order::HolderFirst,
                    $make,
                );
            }

            #[test]
            fn holder_last() {
                $crate::runtime::exit_order::leave_at_thread_exit(
                    concat!(module_path!(), "::holder_last"),
                    $crate::runtime::exit_order::Order::HolderLast,
                    $make,
                );
            }
        }
    };
}
pub(crate) use exit_order_tests;

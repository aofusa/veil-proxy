//! 時間に敏感な単体試験の、止まりの見張りとやり直し（B-808。試験のビルドだけ）。
//!
//! 仮想マシンのゲストは全体が数秒止まることがあり、実時間の余裕に頼る試験はそのとき落ちる。[`retry_on_stall`] は試験の
//! 本体を新しいスレッドで走らせ、その間 20ms ごとに時刻を測る。本体が panic し、**しかも閾値以上の間隔を見たときだけ**
//! やり直す（最大 3 回）。止まりを見ていない失敗はやり直さずにそのまま落とす（本物の退行を隠さない）。
//!
//! 使うのは、実時間の余裕がどうしても要る試験だけ。閾値はその余裕の半分を目安にする。本体は試行のたびにソケット・
//! ランタイム・エンジンを作り直す（スレッドも新しいので、スレッドローカルは前の試行の残りを持たない）。

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 見張りが時刻を測る間隔
const SAMPLE_INTERVAL: Duration = Duration::from_millis(20);

/// 試行の回数の上限
const MAX_ATTEMPTS: u32 = 3;

/// やり直しの行に添える panic の文の長さの上限（バイト）
const MAX_PANIC_TEXT: usize = 300;

/// 1 回の試行の間の止まりの見張り（試験は読みを差し替える）
trait StallProbe {
    /// 見張りを終え、試行の間に見た最も広い間隔を返す
    fn finish(self) -> Duration;
}

struct Watcher {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Duration>,
}

impl Watcher {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        // 起点はスレッドを作る前に取る（スレッドが走り出すまでの止まりも数える）
        let started = Instant::now();
        let thread = std::thread::spawn(move || {
            let mut last = started;
            let mut widest = Duration::ZERO;
            loop {
                // 理由付き allow: 試験の見張りのスレッドの刻み（ホットパス外）
                #[allow(clippy::disallowed_methods)]
                std::thread::sleep(SAMPLE_INTERVAL);
                let now = Instant::now();
                widest = widest.max(now - last);
                last = now;
                // 測ってから終わりを見る（終わりを求められる直前の止まりを落とさない）
                if stopped.load(Ordering::Acquire) {
                    return widest;
                }
            }
        });
        Self { stop, thread }
    }
}

impl StallProbe for Watcher {
    fn finish(self) -> Duration {
        self.stop.store(true, Ordering::Release);
        self.thread.join().expect("the stall watcher panicked")
    }
}

/// `body` を走らせる。panic し、その試行の間に `threshold` 以上の止まりを見たら、やり直す（合わせて 3 回まで）。
pub(crate) fn retry_on_stall<T: Send>(threshold: Duration, body: impl Fn() -> T + Sync) -> T {
    retry_with_probe(
        threshold,
        Watcher::start,
        // `eprintln!` は成功した試験では libtest が捕まえて出さないので、標準エラーへ直接書く
        |line| {
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        },
        body,
    )
}

/// 失敗した試行の panic の文を 1 行にして返す（`grep` で行ごと拾えるように改行は空白にし、長い文は文字の境界で切る）
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic>");
    let mut end = text.len().min(MAX_PANIC_TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].replace('\n', " ")
}

fn retry_with_probe<T: Send, P: StallProbe>(
    threshold: Duration,
    mut watch: impl FnMut() -> P,
    mut report: impl FnMut(&str),
    body: impl Fn() -> T + Sync,
) -> T {
    let name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned();
    let limit = threshold.as_millis();
    let mut attempt = 1;
    loop {
        let probe = watch();
        let result = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name(name.clone())
                .spawn_scoped(scope, &body)
                .expect("spawn the thread of a test attempt")
                .join()
        });
        let widest = probe.finish();
        let payload = match result {
            Ok(value) => return value,
            Err(payload) => payload,
        };
        let gap = widest.as_millis();
        if widest < threshold {
            report(&format!(
                "{name}: timing-sensitive test failed without a stall (widest gap {gap} ms, \
                 threshold {limit} ms); not retrying"
            ));
            std::panic::resume_unwind(payload);
        }
        if attempt == MAX_ATTEMPTS {
            report(&format!(
                "{name}: timing-sensitive test failed {MAX_ATTEMPTS} times, the last one after a \
                 stall of {gap} ms; giving up"
            ));
            std::panic::resume_unwind(payload);
        }
        // やり直して成功すると libtest は試行の出力（断言の文）を出さないので、この行に残す
        report(&format!(
            "{name}: timing-sensitive test retried after a stall of {gap} ms \
             (attempt {attempt} of {MAX_ATTEMPTS} failed: {})",
            panic_text(payload.as_ref())
        ));
        attempt += 1;
    }
}

mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    const THRESHOLD: Duration = Duration::from_millis(500);

    /// 眠らずに決まった読みを返す見張り
    struct Injected(Duration);

    impl StallProbe for Injected {
        fn finish(self) -> Duration {
            self.0
        }
    }

    /// 最初の `failures` 回だけ panic する本体を、試行ごとの止まりの読み `stalls` で走らせる。
    /// (結果〈成功した試行の番号〉, 本体を呼んだ回数, 出した行)
    fn run(failures: u32, stalls: &[Duration]) -> (std::thread::Result<u32>, u32, Vec<String>) {
        let calls = AtomicU32::new(0);
        let mut stalls = stalls.iter().copied();
        let mut lines = Vec::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            retry_with_probe(
                THRESHOLD,
                || Injected(stalls.next().expect("more attempts than expected")),
                |line| lines.push(line.to_owned()),
                || {
                    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    assert!(call > failures, "injected failure of attempt {call}");
                    call
                },
            )
        }));
        (result, calls.load(Ordering::SeqCst), lines)
    }

    #[test]
    fn a_failure_without_a_stall_is_not_retried() {
        let (result, calls, lines) = run(1, &[THRESHOLD - Duration::from_millis(1)]);
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("without a stall (widest gap 499 ms"));
    }

    #[test]
    fn a_failure_with_a_stall_is_retried() {
        let (result, calls, lines) = run(1, &[THRESHOLD, Duration::ZERO]);
        assert_eq!(result.ok(), Some(2));
        assert_eq!(calls, 2);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("retried after a stall of 500 ms"));
    }

    #[test]
    fn the_retry_line_carries_the_panic_of_the_failed_attempt() {
        let calls = AtomicU32::new(0);
        let mut lines = Vec::new();
        retry_with_probe(
            THRESHOLD,
            || Injected(THRESHOLD),
            |line| lines.push(line.to_owned()),
            || match calls.fetch_add(1, Ordering::SeqCst) {
                0 => panic!("first attempt\nsecond line"),
                // 301 バイト目が文字の途中になる長い文
                1 => panic!("x{}", "あ".repeat(200)),
                _ => {}
            },
        );
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].contains("failed: first attempt second line)"),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].ends_with(&format!("failed: x{})", "あ".repeat(99))),
            "{}",
            lines[1]
        );
        assert_eq!(panic_text(&7u8), "<non-string panic>");
    }

    #[test]
    fn a_success_runs_once() {
        let calls = AtomicU32::new(0);
        let value = retry_on_stall(THRESHOLD, || calls.fetch_add(1, Ordering::SeqCst) + 1);
        assert_eq!(value, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn three_stalled_failures_fail() {
        let (result, calls, lines) = run(3, &[THRESHOLD; 3]);
        assert!(result.is_err());
        assert_eq!(calls, 3);
        assert_eq!(lines.len(), 3);
        assert!(lines[2].contains("giving up"));
    }

    #[test]
    fn the_watcher_measures_at_least_one_interval() {
        assert!(Watcher::start().finish() >= SAMPLE_INTERVAL);
    }
}

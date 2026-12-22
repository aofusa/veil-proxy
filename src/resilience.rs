//! レジリエンス機構（F-06）
//!
//! - サーキットブレーカー（Closed -> Open -> HalfOpen -> Closed）
//! - スライディングウィンドウ（失敗率の計測）
//! - リトライポリシーは未実装（旧 RetryPolicy 構造体は dead code のため F-51 で削除）
//! - パッシブ異常検知（Outlier Detection、config.rs の UpstreamServer で実装）
//!
//! データプレーン上で動作するため tokio に依存しない。
//! 状態は `std::sync::Mutex` と Atomic で保護する（ハンドシェイク後の
//! ホットパスでは可能な限り Atomic のみで判定する）。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::CircuitBreakerConfig;

/// 一定時間ウィンドウ内の成功/失敗を記録するリングバッファ
///
/// `(timestamp, success)` を保持し、ウィンドウ外の古いエントリは
/// 集計時に破棄する。
#[derive(Debug)]
pub struct SlidingWindow {
    window: Duration,
    /// (記録時刻, 成功か)
    entries: VecDeque<(Instant, bool)>,
}

impl SlidingWindow {
    /// 指定したウィンドウ幅で作成
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            entries: VecDeque::new(),
        }
    }

    /// ウィンドウ外の古いエントリを削除
    fn evict_old(&mut self, now: Instant) {
        while let Some((ts, _)) = self.entries.front() {
            if now.duration_since(*ts) > self.window {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }

    /// 結果を記録する
    pub fn record(&mut self, success: bool) {
        let now = Instant::now();
        self.evict_old(now);
        self.entries.push_back((now, success));
    }

    /// ウィンドウ内の合計サンプル数
    pub fn total(&self) -> usize {
        let now = Instant::now();
        self.entries
            .iter()
            .filter(|(ts, _)| now.duration_since(*ts) <= self.window)
            .count()
    }

    /// ウィンドウ内の失敗数
    pub fn failures(&self) -> usize {
        let now = Instant::now();
        self.entries
            .iter()
            .filter(|(ts, s)| now.duration_since(*ts) <= self.window && !*s)
            .count()
    }

    /// 全エントリをクリア
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// サーキットブレーカーの状態
#[derive(Debug)]
pub enum CircuitState {
    /// 通常稼働。失敗をスライディングウィンドウで計測する。
    Closed {
        failures: u32,
        recent_window: SlidingWindow,
    },
    /// 遮断中。一定時間経過後に HalfOpen へ遷移する。
    Open { opened_at: Instant },
    /// 試験稼働中。限られたプローブのみ許可する。`last_probe_at` は最後にプローブを許した時刻（B-651: プローブを使い切って
    /// から `open_duration_secs` の間に結論〈記録された成功・失敗〉が出なければ、HalfOpen のまま新しいプローブを配る）
    HalfOpen {
        probe_count: u32,
        successes: u32,
        last_probe_at: Instant,
    },
}

/// サーキットブレーカーの統計（メトリクス用）
#[derive(Debug, Default)]
pub struct CircuitBreakerStats {
    /// Open へ遷移した累計回数
    pub open_count: AtomicU64,
    /// 成功累計
    pub success_count: AtomicU64,
    /// 失敗累計
    pub failure_count: AtomicU64,
    /// 現在の状態（0=Closed, 1=Open, 2=HalfOpen）メトリクスゲージ用
    pub state_code: AtomicU64,
}

/// サーキットブレーカー（アップストリームサーバー単位）
#[derive(Clone)]
pub struct CircuitBreaker {
    state: Arc<Mutex<CircuitState>>,
    config: CircuitBreakerConfig,
    stats: Arc<CircuitBreakerStats>,
}

impl std::fmt::Debug for CircuitBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CircuitBreaker")
            .field("config", &self.config)
            .finish()
    }
}

impl CircuitBreaker {
    /// 設定からサーキットブレーカーを作成
    pub fn new(config: CircuitBreakerConfig) -> Self {
        let window = SlidingWindow::new(Duration::from_secs(config.failure_window_secs));
        Self {
            state: Arc::new(Mutex::new(CircuitState::Closed {
                failures: 0,
                recent_window: window,
            })),
            config,
            stats: Arc::new(CircuitBreakerStats::default()),
        }
    }

    /// 統計への参照
    pub fn stats(&self) -> &Arc<CircuitBreakerStats> {
        &self.stats
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, CircuitState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    fn set_state_code(&self, code: u64) {
        self.stats.state_code.store(code, Ordering::Relaxed);
    }

    /// 選んだサーバへ要求を送ると決めたときに呼ぶ（要求の結果を記録する経路だけ。`UpstreamServer::admit`）。許すか。
    ///
    /// Open で待機時間を過ぎていれば HalfOpen へ遷移してプローブを許可する。HalfOpen ではプローブを 1 つ使う。使った
    /// プローブは、結果を記録するか、記録しないで終わったら [`Self::release_probe`] で返す（B-651）。選ぶ前の候補の絞り込みは
    /// 使わずに見る [`Self::would_allow`]（以前は候補の絞り込みがこれを全部のサーバに呼び、選ばれなかったサーバのプローブも使った）
    pub fn allow_request(&self) -> bool {
        let mut state = self.lock_state();
        match &mut *state {
            CircuitState::Closed { .. } => true,
            CircuitState::Open { opened_at } => {
                let elapsed = opened_at.elapsed();
                if elapsed >= Duration::from_secs(self.config.open_duration_secs) {
                    // HalfOpen へ遷移し、最初のプローブを許可
                    *state = CircuitState::HalfOpen {
                        probe_count: 1,
                        successes: 0,
                        last_probe_at: Instant::now(),
                    };
                    self.set_state_code(2);
                    true
                } else {
                    false
                }
            }
            CircuitState::HalfOpen { .. } => self.half_open(&mut state, true),
        }
    }

    /// 選んだサーバへ要求を送ると決めた（[`crate::config::UpstreamServer::admit`]）。Closed なら何もしない（状態のコードを
    /// 1 回読むだけ。錠を取らない）。ほかは [`Self::allow_request`] でプローブを使う（Open で待機時間を過ぎていれば HalfOpen
    /// へ移す。B-651）。状態のコードは遷移のたびに錠の中で書く。古い 0 を読んだ要求はプローブにならないだけ（記録は今の
    /// 状態に数える）
    #[inline]
    pub fn admit(&self) {
        if self.stats.state_code.load(Ordering::Relaxed) != 0 {
            self.admit_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn admit_slow(&self) {
        let _ = self.allow_request();
    }

    /// 要求を許すかを、プローブを使わずに見る（サーバを選ぶ前の候補の絞り込み。B-651）。Open は待機時間を過ぎていれば許す
    /// （HalfOpen へ移すのは選ばれたサーバの [`Self::allow_request`]）。HalfOpen はプローブが残っていれば許す。
    ///
    /// Closed は状態のコードを 1 回読むだけで許す（錠を取らない。[`Self::admit`] と同じ。W17a の 7 段目: 錠を取る判定を候補の
    /// 絞り込みのループへ展開すると、ブレーカーの無いグループの要求でもループの変数がスタックへ退避され、`select_with_key` が
    /// 要求あたり 3〜5 命令増えた）。状態のコードは遷移のたびに錠の中で書くので、Closed 以外はいつも錠を取る道へ行く。遷移と
    /// 同時に読んだ古い 0 は、遷移の直前に見たのと同じ（錠を取っても、取った直後に遷移し得る）
    #[inline]
    pub fn would_allow(&self) -> bool {
        self.stats.state_code.load(Ordering::Relaxed) == 0 || self.would_allow_slow()
    }

    #[cold]
    #[inline(never)]
    fn would_allow_slow(&self) -> bool {
        let mut state = self.lock_state();
        match &mut *state {
            CircuitState::Closed { .. } => true,
            CircuitState::Open { opened_at } => {
                opened_at.elapsed() >= Duration::from_secs(self.config.open_duration_secs)
            }
            CircuitState::HalfOpen { .. } => self.half_open(&mut state, false),
        }
    }

    /// HalfOpen の判定（まれな枝なので Closed の速い道へ展開させない。B-651）。プローブが残っていれば許し、`take` なら 1 つ
    /// 使う。使い切っていて、最後に許してから `open_duration_secs` の間に結論が出ていなければ、HalfOpen のまま新しいプローブを
    /// 配る（`probe_count = 0`。それまでの成功の数は残す）。許したプローブが記録も返しもされずに終わった〈要求のフューチャが
    /// 落とされた等〉ときの安全網（以前は HalfOpen に時計が無く、そのまま二度と許さなかった）。
    ///
    /// Open へは戻さない: 応答が `open_duration_secs` より長い要求（SSE・ロングポーリング・遅いクライアントへの大きな応答）の
    /// プローブはまだ走っているだけかもしれず、Open へ戻すと後から届く成功が Open の枝で捨てられ、ブレーカーが閉じなくなる
    /// （W17a の見直し）。後から届いた成功はそのまま数え、失敗はいつもどおり Open へ移す
    #[cold]
    #[inline(never)]
    fn half_open(&self, state: &mut CircuitState, take: bool) -> bool {
        let CircuitState::HalfOpen {
            probe_count,
            last_probe_at,
            ..
        } = state
        else {
            return false;
        };
        if *probe_count >= self.config.half_open_probes {
            if last_probe_at.elapsed() < Duration::from_secs(self.config.open_duration_secs) {
                return false;
            }
            // 結論が出ないまま待ちが過ぎた: 新しいプローブを配る（成功の数は残す）
            *probe_count = 0;
            *last_probe_at = Instant::now();
        }
        if take {
            *probe_count += 1;
            *last_probe_at = Instant::now();
        }
        true
    }

    /// 許したプローブ（[`Self::allow_request`]）の要求が結果を記録しないで終わったら、そのプローブを返す（クライアントが
    /// 去った・要求の本文がクライアントの側で終わった等。上流の成否ではない。B-651）。HalfOpen でなければ何もしない
    /// （Closed で許した要求の終わりは数えない）
    #[cold]
    #[inline(never)]
    pub fn release_probe(&self) {
        let mut state = self.lock_state();
        if let CircuitState::HalfOpen { probe_count, .. } = &mut *state {
            *probe_count = probe_count.saturating_sub(1);
        }
    }

    /// 現在 Open（遮断中）かどうか（純粋な参照、状態遷移はしない）
    pub fn is_open(&self) -> bool {
        matches!(&*self.lock_state(), CircuitState::Open { .. })
    }

    /// リクエスト成功を記録
    pub fn record_success(&self) {
        self.stats.success_count.fetch_add(1, Ordering::Relaxed);
        let mut state = self.lock_state();
        match &mut *state {
            CircuitState::Closed {
                failures,
                recent_window,
            } => {
                *failures = 0;
                recent_window.record(true);
            }
            CircuitState::HalfOpen { successes, .. } => {
                *successes += 1;
                if *successes >= self.config.success_threshold {
                    // Closed へ復帰
                    *state = CircuitState::Closed {
                        failures: 0,
                        recent_window: SlidingWindow::new(Duration::from_secs(
                            self.config.failure_window_secs,
                        )),
                    };
                    self.set_state_code(0);
                }
            }
            CircuitState::Open { .. } => {
                // Open 中の成功は通常発生しないが無視
            }
        }
    }

    /// リクエスト失敗を記録
    pub fn record_failure(&self) {
        self.stats.failure_count.fetch_add(1, Ordering::Relaxed);
        let mut state = self.lock_state();
        match &mut *state {
            CircuitState::Closed {
                failures,
                recent_window,
            } => {
                recent_window.record(false);
                *failures += 1;
                // ウィンドウ内失敗数が閾値を超えたら Open
                let window_failures = recent_window.failures() as u32;
                if *failures >= self.config.failure_threshold
                    || window_failures >= self.config.failure_threshold
                {
                    *state = CircuitState::Open {
                        opened_at: Instant::now(),
                    };
                    self.stats.open_count.fetch_add(1, Ordering::Relaxed);
                    self.set_state_code(1);
                }
            }
            CircuitState::HalfOpen { .. } => {
                // HalfOpen 中の失敗は即 Open へ
                *state = CircuitState::Open {
                    opened_at: Instant::now(),
                };
                self.stats.open_count.fetch_add(1, Ordering::Relaxed);
                self.set_state_code(1);
            }
            CircuitState::Open { .. } => {}
        }
    }

    /// 現在の状態コード（0=Closed,1=Open,2=HalfOpen）
    pub fn state_code(&self) -> u64 {
        match &*self.lock_state() {
            CircuitState::Closed { .. } => 0,
            CircuitState::Open { .. } => 1,
            CircuitState::HalfOpen { .. } => 2,
        }
    }
}

#[cfg(test)]
mod tests {
    // 理由付き allow: テストコードは同期 I/O・sleep を使用してよい（データプレーン非経由）。
    #![allow(clippy::disallowed_methods)]
    use super::*;

    fn test_config() -> CircuitBreakerConfig {
        CircuitBreakerConfig {
            enabled: true,
            failure_threshold: 3,
            failure_window_secs: 60,
            open_duration_secs: 1,
            half_open_probes: 2,
            success_threshold: 2,
            trip_on_timeout: true,
        }
    }

    #[test]
    fn sliding_window_counts() {
        let mut w = SlidingWindow::new(Duration::from_secs(10));
        w.record(true);
        w.record(false);
        w.record(false);
        assert_eq!(w.total(), 3);
        assert_eq!(w.failures(), 2);
        w.clear();
        assert_eq!(w.total(), 0);
    }

    #[test]
    fn closed_to_open_on_threshold() {
        let cb = CircuitBreaker::new(test_config());
        assert!(cb.allow_request());
        assert_eq!(cb.state_code(), 0);
        cb.record_failure();
        cb.record_failure();
        assert_eq!(cb.state_code(), 0); // まだ閾値未満
        cb.record_failure();
        assert_eq!(cb.state_code(), 1); // Open
        assert!(!cb.allow_request()); // 遮断中
    }

    #[test]
    fn open_to_halfopen_to_closed() {
        let cb = CircuitBreaker::new(test_config());
        cb.record_failure();
        cb.record_failure();
        cb.record_failure();
        assert!(cb.is_open());
        // open_duration_secs=1 経過を待つ
        std::thread::sleep(Duration::from_millis(1100));
        // allow_request で HalfOpen へ遷移
        assert!(cb.allow_request());
        assert_eq!(cb.state_code(), 2);
        // success_threshold=2 の成功で Closed
        cb.record_success();
        cb.record_success();
        assert_eq!(cb.state_code(), 0);
    }

    #[test]
    fn halfopen_failure_reopens() {
        let cb = CircuitBreaker::new(test_config());
        cb.record_failure();
        cb.record_failure();
        cb.record_failure();
        std::thread::sleep(Duration::from_millis(1100));
        assert!(cb.allow_request()); // HalfOpen
        cb.record_failure(); // 即 Open
        assert!(cb.is_open());
    }

    /// B-651: HalfOpen で許したプローブが記録されずに終わっても、返せば後でまた許し、成功で閉じられる。候補の絞り込み
    /// （`would_allow`）はプローブを使わない
    #[test]
    fn halfopen_probe_given_back_is_allowed_again_and_can_close() {
        // 待ちの時計は試験の中で進める（`age`。`open_duration_secs = 1` で眠ると、遅いホストでは途中で HalfOpen の時計が
        // 切れて試験が別の理由で落ちる）
        let cb = CircuitBreaker::new(long_config());
        cb.record_failure();
        cb.record_failure();
        cb.record_failure();
        age(&cb);
        // 待機時間の後: 見るだけでは HalfOpen へ移らず、プローブも使わない
        for _ in 0..10 {
            assert!(cb.would_allow());
        }
        assert!(cb.is_open());
        // half_open_probes = 2 を使い切る
        assert!(cb.allow_request());
        assert!(cb.allow_request());
        assert!(!cb.allow_request());
        assert!(!cb.would_allow());
        // どちらも記録されずに終わった: 返す
        cb.release_probe();
        cb.release_probe();
        for _ in 0..10 {
            assert!(cb.would_allow());
        }
        assert!(cb.allow_request());
        assert!(cb.allow_request());
        assert!(!cb.allow_request());
        // success_threshold = 2 の成功で Closed
        cb.record_success();
        cb.record_success();
        assert_eq!(cb.state_code(), 0);
        // Closed での返しは何もしない
        cb.release_probe();
        assert_eq!(cb.state_code(), 0);
        assert!(cb.allow_request());
    }

    /// 待ちの長い設定（試験の中では [`age`] で時計を進める）
    fn long_config() -> CircuitBreakerConfig {
        CircuitBreakerConfig {
            open_duration_secs: 30,
            ..test_config()
        }
    }

    /// 眠る代わりに、今の状態の時刻（Open の `opened_at`・HalfOpen の `last_probe_at`）を `open_duration_secs`（30 秒）より
    /// 前へずらす
    fn age(cb: &CircuitBreaker) {
        let past = Instant::now()
            .checked_sub(Duration::from_secs(31))
            .expect("monotonic clock older than 31 s");
        match &mut *cb.lock_state() {
            CircuitState::Open { opened_at } => *opened_at = past,
            CircuitState::HalfOpen { last_probe_at, .. } => *last_probe_at = past,
            CircuitState::Closed { .. } => {}
        }
    }

    /// B-651: 使い切ったプローブの結論が `open_duration_secs` の間に出なければ（返されもしなければ）、HalfOpen のまま新しい
    /// プローブを配り（見るだけの呼び出しでも）、その成功で閉じる。W17a の見直しの前は Open へ戻していた
    #[test]
    fn halfopen_without_conclusion_hands_out_new_probes_after_open_duration() {
        let cb = CircuitBreaker::new(long_config());
        cb.record_failure();
        cb.record_failure();
        cb.record_failure();
        age(&cb);
        assert!(cb.allow_request());
        assert!(cb.allow_request());
        assert!(!cb.allow_request());
        assert!(!cb.would_allow());
        assert_eq!(cb.state_code(), 2);
        age(&cb);
        // 結論が出ないまま待機時間が過ぎた: HalfOpen のまま新しいプローブを配る
        assert!(cb.would_allow());
        assert!(!cb.is_open());
        assert_eq!(cb.state_code(), 2);
        assert!(cb.allow_request());
        assert!(cb.allow_request());
        assert!(!cb.allow_request());
        cb.record_success();
        cb.record_success();
        assert_eq!(cb.state_code(), 0);
    }

    /// W17a の見直し: 応答が `open_duration_secs` より長いプローブ（SSE・ロングポーリング・大きなダウンロード）の成功は、
    /// 時計が切れた後に届いても数え、ブレーカーを閉じる。時計が切れても Open へ戻さないので、成功が Open の枝で捨てられない。
    /// 時計が切れる前に数えた成功は、新しいプローブを配っても残る（W17a の 6 段目）。遅れて届いた失敗はいつもどおり Open へ移す
    #[test]
    fn halfopen_slow_probes_still_close_after_the_clock_runs_out() {
        let config = CircuitBreakerConfig {
            half_open_probes: 3,
            success_threshold: 3,
            ..long_config()
        };
        let cb = CircuitBreaker::new(config.clone());
        cb.record_failure();
        cb.record_failure();
        cb.record_failure();
        age(&cb);
        // 3 つのプローブが走り始める
        assert!(cb.allow_request());
        assert!(cb.allow_request());
        assert!(cb.allow_request());
        assert!(!cb.would_allow());
        // 1 つ目のプローブの成功は時計が切れる前に届く
        cb.record_success();
        assert_eq!(cb.state_code(), 2);
        // 残りがまだ走っている間に時計が切れ、次の選択が状態を見る（新しいプローブを配る。数えた成功は残す）
        age(&cb);
        let handed_out = cb.would_allow();
        // 残り 2 つのプローブの成功が後から届く: 2 つで閉じる（時計で Open へ戻していたら、成功は Open の枝で捨てられて
        // 閉じない。配り直しで成功の数を 0 に戻していたら、2 つでは閉じない）
        cb.record_success();
        assert_eq!(cb.state_code(), 2);
        cb.record_success();
        assert_eq!(cb.state_code(), 0);
        assert!(handed_out);

        // 遅れて届いた失敗は Open へ移す
        let cb = CircuitBreaker::new(config);
        cb.record_failure();
        cb.record_failure();
        cb.record_failure();
        age(&cb);
        assert!(cb.allow_request());
        assert!(cb.allow_request());
        assert!(cb.allow_request());
        age(&cb);
        assert!(cb.would_allow());
        cb.record_success();
        cb.record_failure();
        assert!(cb.is_open());
        assert_eq!(cb.state_code(), 1);
    }

    #[test]
    fn stats_tracked() {
        let cb = CircuitBreaker::new(test_config());
        cb.record_success();
        cb.record_failure();
        cb.record_failure();
        cb.record_failure();
        assert_eq!(cb.stats().success_count.load(Ordering::Relaxed), 1);
        assert!(cb.stats().failure_count.load(Ordering::Relaxed) >= 3);
        assert_eq!(cb.stats().open_count.load(Ordering::Relaxed), 1);
    }
}

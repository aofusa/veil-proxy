//! ルートの期限（[`RouteTimeout`]）の数え方。HTTP/1.1・HTTP/2 の下流 × HTTP/1.1・HTTP/2 の上流の 4 つの組で同じ規則にする。
//!
//! - 応答の窓: 要求を上流へ送り終えた時点から、応答のヘッダが届くまで。再試行をまたいで 1 つ。
//! - ストリームの全体の上限: 要求の始まりから、応答のヘッダが届くまで。
//! - 本文の段の止まり: 上流への書き込みが [`write_stall_limit`] のあいだ進まない（期限の在るルートだけ）。
//!
//! 切れたときに上流の失敗に数えるのは、その上流だけに時間を与えて切れたと言えるときだけ（ほかは成功にも失敗にも数えない。
//! 数えると、クライアントの送り方やほかの要求のせいで健全な上流を外せる）:
//! - 応答の窓は、その試行で始めたときだけ。再試行で引き継いだ窓は、前の上流が使った残りしか無い。
//! - 全体の上限は、最初の試行で、転送を始めたときに要求が全部手元に在ったか、上限の 1/[`EARLY`] までに送り終えたときだけ。それより
//!   遅い要求では、最後の 1 バイトを期限の直前に送れば、上流に時間を与えずに切れる。
//! - 要求を送っている間に切れたものは数えない。上流が早い応答を書いて読むのをやめた・HTTP/2 の接続の送信ウィンドウをほかの要求が
//!   使い切った、と分けられない。
//!
//! HTTP/2 の上流では、「送り終えた」は多重化の層のチャネルへ渡し終えた時点。まだ流量制御のウィンドウを待つ本文が残っていることが
//! あり、その時間も応答の窓に入る。
//!
//! 期限の無いルートは [`Limits`] を作らず、ここのコードを通らない。
// B-777: 以前は 1 つの期限を要求の始まりから数え、遅いアップロードの後の 504 を上流の失敗に数えた

use super::httpcore::ResponseFlag;
use super::l7::LocalReply;
use super::model::RouteTimeout;
use super::upstream::Picked;
use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::time::{Duration, Instant};

/// 全体の上限の 1/8 までに要求を送り終えていれば、上流には 7/8 以上が残っていたので、切れたのを上流の失敗とみなす。HTTP/2 の
/// 要求のタスクは HEADERS で始まり、本文が続けて届く要求（gRPC の単項の呼び出し）も「後から送る」になるので、これで数える。
const EARLY: u32 = 8;

/// 上流への書き込みが 1 度も進まないまま待つ上限。書ける通知はまとめて届くので、遅くても読んでいる上流を切らないよう、ルートの
/// 期限とは切り離した長い固定の値にする。
const WRITE_STALL_LIMIT: Duration = Duration::from_secs(300);

fn write_stall_limit() -> Duration {
    #[cfg(test)]
    {
        TEST_WRITE_STALL_LIMIT.with(Cell::get)
    }
    #[cfg(not(test))]
    {
        WRITE_STALL_LIMIT
    }
}

#[cfg(test)]
thread_local! {
    /// 試験の [`write_stall_limit`]
    pub(super) static TEST_WRITE_STALL_LIMIT: Cell<Duration> = const { Cell::new(WRITE_STALL_LIMIT) };
}

/// 期限が切れた要求の終え方。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Over {
    /// クライアントが本文を送っている途中（408。上流の結果にしない）
    Client,
    /// 上流だけのせいとは言えない（504。上流の結果にしない）
    Shared,
    /// 上流（504。上流の失敗に数える）
    Upstream,
}

impl Over {
    /// 要求の結果を外れ値検出へ渡す
    pub fn settle(self, picked: &Picked) {
        if self == Over::Upstream {
            picked.end(false, true);
        } else {
            picked.abandon();
        }
    }

    pub fn reply(self) -> LocalReply {
        match self {
            Over::Client => LocalReply::new(408, ResponseFlag::None),
            Over::Shared | Over::Upstream => LocalReply::new(504, ResponseFlag::UpstreamTimeout),
        }
    }
}

/// 1 つの要求の期限。
pub(super) struct Limits {
    window: Option<Duration>,
    /// 全体の上限の時刻
    stream: Option<Instant>,
    /// 応答の窓の終わり（最初に要求を送り終えたときに決まる）
    response: Option<Instant>,
    /// ここまでに要求を送り終えれば、全体の上限が切れたのを上流の失敗とみなす（全体の上限が在るときだけ）
    early: Option<Instant>,
    /// クライアントが転送の始まりの後に送るもの（本文かその終わり）が在り、[`Self::early`] までに送り終えていない
    client_time: bool,
    /// 応答の窓を今の試行で始めた
    own_window: bool,
    /// 今の試行が最初
    first_attempt: bool,
}

impl Limits {
    /// 転送の始まりに作る。`client_sends` は、クライアントがこの後に送るもの（本文かその終わり）が残っているか。
    pub fn new(t: &RouteTimeout, client_sends: bool) -> Self {
        // 表せない先の時刻は期限なしと同じ
        let (stream, early) = match t.stream {
            Some(d) => {
                let now = Instant::now();
                (now.checked_add(d), now.checked_add(d / EARLY))
            }
            None => (None, None),
        };
        Limits {
            window: t.response,
            stream,
            response: None,
            early,
            client_time: client_sends,
            own_window: false,
            first_attempt: true,
        }
    }

    /// `attempt` 回目（1 から）の試行で要求を送り終えた: 応答の窓を始め（再試行では引き継ぐ）、[`Self::left`] を返す。
    pub fn sent(&mut self, attempt: u32) -> Option<(Duration, Over)> {
        self.sent_at(attempt, Instant::now())
    }

    fn sent_at(&mut self, attempt: u32, now: Instant) -> Option<(Duration, Over)> {
        self.first_attempt = attempt >= 1;
        self.client_time = self.client_time && self.early.is_none_or(|early| now > early);
        self.own_window = self.response.is_none();
        if self.own_window {
            self.response = self.window.and_then(|w| now.checked_add(w));
        }
        self.left(now)
    }

    /// 今効いている期限の短い方の残りと、切れたときの扱い。
    pub fn left(&self, now: Instant) -> Option<(Duration, Over)> {
        let fault = |alone: bool| {
            if alone {
                Over::Upstream
            } else {
                Over::Shared
            }
        };
        let stream_over = fault(self.first_attempt && !self.client_time);
        let (at, over) = match (self.response, self.stream) {
            (Some(r), Some(s)) if s < r => (s, stream_over),
            (Some(r), _) => (r, fault(self.own_window)),
            (None, Some(s)) => (s, stream_over),
            (None, None) => return None,
        };
        Some((at.saturating_duration_since(now), over))
    }

    /// 要求（かその一部）を送る `fut` を、期限の下で待つ。`client_waits` は、`fut` が今クライアントの本文を待っているか。
    ///
    /// 応答の窓は始まっていないので掛けない（再試行で引き継いだものは掛ける）。クライアントが止まったことは本文の読み取りの期限が
    /// 見る。上流への書き込みが止まったことは [`write_stall_limit`] で見る。
    pub async fn send<T>(
        &self,
        client_waits: impl Fn() -> bool,
        fut: impl Future<Output = T>,
    ) -> Result<T, Over> {
        let mut fut = std::pin::pin!(fut);
        // 今の区切りで、`fut` が起こされた回数と、クライアントを待っていたことがあるか
        let polls = Cell::new(0u32);
        let waited = Cell::new(false);
        let stall = write_stall_limit();
        loop {
            let left = if self.stream.is_some() || self.response.is_some() {
                self.left(Instant::now())
            } else {
                None
            };
            let (wait, limited) = match left {
                Some((left, _)) if left <= stall => (left, true),
                _ => (stall, false),
            };
            polls.set(0);
            waited.set(false);
            let step = poll_fn(|cx| {
                polls.set(polls.get().saturating_add(1));
                let r = fut.as_mut().poll(cx);
                if r.is_pending() && client_waits() {
                    waited.set(true);
                }
                r
            });
            if let Ok(r) = crate::runtime::timeout(wait, step).await {
                return Ok(r);
            }
            if limited {
                return Err(if client_waits() {
                    Over::Client
                } else {
                    Over::Shared
                });
            }
            // 起こされたのが最初とタイマーの 2 回だけで、その間ずっと書き込みを待っていた = 1 度も進んでいない（途中までクライアントを
            // 待っていたなら、書き始めたばかりかもしれない）
            if polls.get() <= 2 && !waited.get() {
                return Err(Over::Shared);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::time::sleep;

    const S: fn(u64) -> Duration = Duration::from_secs;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn limits(response: Option<Duration>, stream: Option<Duration>, client_sends: bool) -> Limits {
        Limits::new(&RouteTimeout { response, stream }, client_sends)
    }

    fn uring_unavailable() -> bool {
        #[cfg(veil_rt_uring)]
        {
            crate::runtime::IoUring::new(8, 0).is_err()
        }
        #[cfg(not(veil_rt_uring))]
        {
            false
        }
    }

    /// B-777: 応答の窓は送り終えるまで始まらず、再試行で送り直しても延びない。引き継いだ窓が切れても、その上流の失敗にしない
    #[test]
    fn b777_response_window_starts_when_the_request_is_sent() {
        let mut l = limits(Some(S(5)), None, true);
        assert_eq!(l.left(Instant::now() + S(100)), None);
        assert_eq!(l.sent(1), Some((S(5), Over::Upstream)));
        let first = l.response;
        assert_eq!(l.sent(2).unwrap().1, Over::Shared);
        assert_eq!(l.response, first);
        // 1 回目が送り終えずに終わった（つながらない等）なら、2 回目が窓を始める
        let mut l = limits(Some(S(5)), None, false);
        assert_eq!(l.sent(2), Some((S(5), Over::Upstream)));
    }

    /// B-777: 全体の上限（8 秒）を上流の失敗にするのは、最初の試行で、始めから要求が全部手元に在ったか、1/8（1 秒）までに
    /// 送り終えたときだけ
    #[test]
    fn b777_stream_limit_counts_a_request_sent_early() {
        for (client_sends, attempt, sent, want) in [
            (true, 1, ms(500), Over::Upstream),
            (true, 1, ms(1000), Over::Upstream),
            (true, 1, ms(1001), Over::Shared),
            (true, 1, ms(2000), Over::Shared),
            (true, 2, ms(500), Over::Shared),
            (false, 1, ms(500), Over::Upstream),
            (false, 1, ms(2000), Over::Upstream),
            (false, 2, ms(500), Over::Shared),
        ] {
            let mut l = limits(None, Some(S(8)), client_sends);
            let start = l.stream.unwrap() - S(8);
            assert_eq!(
                l.sent_at(attempt, start + sent),
                Some((S(8) - sent, want)),
                "client_sends {client_sends}, attempt {attempt}, sent after {sent:?}"
            );
        }
    }

    /// B-777: 両方が在れば短い方が効く
    #[test]
    fn b777_the_shorter_limit_applies() {
        for (client_sends, attempt, want) in [
            (true, 1, Over::Shared),
            (false, 1, Over::Upstream),
            (false, 2, Over::Shared),
        ] {
            let mut l = limits(Some(S(5)), Some(S(8)), client_sends);
            let stream = l.stream.unwrap();
            let sent = l.sent_at(attempt, stream - S(6));
            assert_eq!(sent, Some((S(5), Over::Upstream)));
            // 応答の窓が全体の上限より後に終わる
            l.response = Some(stream + S(1));
            assert_eq!(l.left(stream - S(8)), Some((S(8), want)));
            assert_eq!(l.left(stream + S(20)), Some((S(0), want)));
        }
    }

    /// B-777: 時刻で表せないほど長い期限は、panic せずに期限なしになる
    #[test]
    fn b777_unrepresentable_limits_do_not_apply() {
        let mut l = limits(Some(Duration::MAX), Some(Duration::MAX), false);
        assert_eq!(l.sent(1), None);
    }

    /// B-777: 書き込みが応答の窓の何倍も進まなくても待ち、止まりの上限で終える（上流の失敗にしない）。クライアントを待つ間は、
    /// 止まりの上限の何倍かかっても終えない
    #[test]
    fn b777_only_a_stalled_write_ends_the_body_stage() {
        if uring_unavailable() {
            return;
        }
        TEST_WRITE_STALL_LIMIT.set(ms(400));
        crate::runtime::block_on(async {
            let l = limits(Some(ms(20)), None, true);
            let start = Instant::now();
            let stuck = l.send(|| false, std::future::pending::<()>());
            assert_eq!(stuck.await, Err(Over::Shared));
            assert!(start.elapsed() >= ms(400));
            assert_eq!(l.send(|| true, sleep(ms(1300))).await, Ok(()));
        });
        TEST_WRITE_STALL_LIMIT.set(WRITE_STALL_LIMIT);
    }

    /// B-777: 止まりの上限が満ちるのと同じ起床で、クライアントを待つ所から書き込みへ移ったなら、書き始めたばかりなので終えない
    #[test]
    fn b777_a_write_that_has_just_started_is_not_stalled() {
        if uring_unavailable() {
            return;
        }
        TEST_WRITE_STALL_LIMIT.set(ms(50));
        crate::runtime::block_on(async {
            let l = limits(Some(ms(20)), None, true);
            let polls = Cell::new(0);
            // 1 回目はクライアントを待つ。2 回目（起こすのは止まりの上限のタイマーだけ）で書き込みへ移り、次の区切りの最初で終わる
            let fut = poll_fn(|_| {
                polls.set(polls.get() + 1);
                if polls.get() < 3 {
                    std::task::Poll::Pending
                } else {
                    std::task::Poll::Ready(())
                }
            });
            assert_eq!(l.send(|| polls.get() < 2, fut).await, Ok(()));
        });
        TEST_WRITE_STALL_LIMIT.set(WRITE_STALL_LIMIT);
    }
}

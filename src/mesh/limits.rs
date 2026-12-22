//! ルートの期限（[`RouteTimeout`]）の数え方。HTTP/1.1・HTTP/2 の下流 × HTTP/1.1・HTTP/2 の上流の 4 つの組で同じ規則にする。
//!
//! - 応答の窓: 要求を上流へ送り終えた時点から、応答のヘッダが届くまで。再試行をまたいで 1 つ。上流は必ず窓の全部を与えられて
//!   いるので、切れたら上流の失敗に数える。
//! - ストリームの全体の上限: 要求の始まりから、応答のヘッダが届くまで。クライアントが本文を送る時間を含むので、本文の在った
//!   要求では上流の失敗に数えない（数えると、本文の最後の 1 バイトを期限の直前に送るだけで、健全な上流を外せる）。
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

/// 期限が切れたのは誰を待っている間か。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Over {
    /// クライアントが本文を送っている途中（408。上流の結果にしない）
    Client,
    /// 本文の在る要求の全体の上限（504。クライアントの使った時間と分けられないので、上流の結果にしない）
    Stream,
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
            Over::Stream | Over::Upstream => LocalReply::new(504, ResponseFlag::UpstreamTimeout),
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
    has_body: bool,
}

impl Limits {
    /// 要求の始まりに作る。`has_body` は、クライアントがヘッダの後に本文（か、その終わり）を送る要求か。
    pub fn new(t: &RouteTimeout, has_body: bool) -> Self {
        Limits {
            window: t.response,
            stream: t.stream.map(|d| Instant::now() + d),
            response: t.response.map(|d| Instant::now() + d),
            has_body,
        }
    }

    /// 要求を送り終えた: 応答の窓を始め（再試行では最初のまま）、[`Self::left`] を返す。
    pub fn sent(&mut self) -> Option<(Duration, Over)> {
        let now = Instant::now();
        if self.response.is_none() {
            self.response = self.window.map(|w| now + w);
        }
        self.left(now)
    }

    /// 今効いている期限の短い方の残りと、切れたときの扱い。
    pub fn left(&self, now: Instant) -> Option<(Duration, Over)> {
        let over = if self.has_body {
            Over::Stream
        } else {
            Over::Upstream
        };
        let (at, over) = match (self.response, self.stream) {
            (Some(r), Some(s)) if s < r => (s, over),
            (Some(r), _) => (r, Over::Upstream),
            (None, Some(s)) => (s, over),
            (None, None) => return None,
        };
        Some((at.saturating_duration_since(now), over))
    }

    /// 要求（かその一部）を送る `fut` を、期限の下で待つ。`client_waits` は、`fut` が今クライアントの本文を待っているか。
    ///
    /// 応答の窓はまだ始まっていないので、本文の段には掛けない。クライアントが止まったことは本文の読み取りの期限が見る。
    /// 上流が読まずに止まったことを見る期限はほかに無いので、上流への書き込みが窓の長さのあいだ 1 度も進まなければ、上流の
    /// 失敗として終える。
    pub async fn send<T>(
        &self,
        client_waits: impl Fn() -> bool,
        fut: impl Future<Output = T>,
    ) -> Result<T, Over> {
        let mut fut = std::pin::pin!(fut);
        let polls = Cell::new(0u32);
        let stall = self.window.filter(|_| self.response.is_none());
        loop {
            let fixed = if self.stream.is_some() || self.response.is_some() {
                self.left(Instant::now())
            } else {
                None
            };
            let (wait, over) = match (fixed, stall) {
                (Some((left, _)), Some(w)) if w < left => (w, None),
                (Some((left, over)), _) => (left, Some(over)),
                (None, Some(w)) => (w, None),
                (None, None) => return Ok(fut.await),
            };
            polls.set(0);
            let step = poll_fn(|cx| {
                polls.set(polls.get().saturating_add(1));
                fut.as_mut().poll(cx)
            });
            if let Ok(r) = crate::runtime::timeout(wait, step).await {
                return Ok(r);
            }
            match over {
                Some(_) if client_waits() => return Err(Over::Client),
                Some(over) => return Err(over),
                // `fut` が起こされたのは最初とタイマーの 2 回だけ = 書き込みはその間 1 度も進んでいない
                None if polls.get() <= 2 && !client_waits() => return Err(Over::Upstream),
                None => {}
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

    fn limits(response: Option<u64>, stream: Option<u64>, has_body: bool) -> (Limits, Instant) {
        let now = Instant::now();
        let l = Limits {
            window: response.map(S),
            stream: stream.map(|s| now + S(s)),
            response: None,
            has_body,
        };
        (l, now)
    }

    /// B-777: 応答の窓は送り終えるまで始まらず、再試行で送り直しても延びない
    #[test]
    fn b777_response_window_starts_when_the_request_is_sent() {
        let (mut l, now) = limits(Some(5), None, true);
        assert_eq!(l.left(now + S(100)), None);
        let (left, over) = l.sent().unwrap();
        assert_eq!((left, over), (S(5), Over::Upstream));
        let first = l.response;
        l.sent();
        assert_eq!(l.response, first);
    }

    /// B-777: 両方が在れば短い方が効く。全体の上限は、本文の在った要求では上流の失敗にしない
    #[test]
    fn b777_the_shorter_limit_applies() {
        for (has_body, stream_over) in [(true, Over::Stream), (false, Over::Upstream)] {
            let (mut l, now) = limits(Some(5), Some(8), has_body);
            // 本文の段は全体の上限だけ
            assert_eq!(l.left(now), Some((S(8), stream_over)));
            // 1 秒で送り終えた: 応答の窓（6 秒の所）が先
            l.response = Some(now + S(6));
            assert_eq!(l.left(now), Some((S(6), Over::Upstream)));
            // 4 秒で送り終えた: 全体の上限（8 秒の所）が先
            l.response = Some(now + S(9));
            assert_eq!(l.left(now), Some((S(8), stream_over)));
            assert_eq!(l.left(now + S(20)), Some((S(0), stream_over)));
        }
    }

    /// B-777: 本文の段では、上流への書き込みが窓の長さのあいだ進まないときだけ終える。クライアントを待つ間・少しずつでも進む
    /// 間は、窓の何倍かかっても終えない
    #[test]
    fn b777_only_a_stalled_write_ends_the_body_stage() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let window = || Limits {
            window: Some(ms(100)),
            stream: None,
            response: None,
            has_body: true,
        };
        crate::runtime::block_on(async move {
            let l = window();
            let stuck = l.send(|| false, std::future::pending::<()>());
            assert_eq!(stuck.await, Err(Over::Upstream));
            let client = l.send(|| true, sleep(ms(450)));
            assert_eq!(client.await, Ok(()));
        });
        crate::test_timing::retry_on_stall(ms(40), || {
            crate::runtime::block_on(async move {
                let l = window();
                let steps = async {
                    for _ in 0..30 {
                        sleep(ms(15)).await;
                    }
                };
                assert_eq!(l.send(|| false, steps).await, Ok(()));
            });
        });
    }
}

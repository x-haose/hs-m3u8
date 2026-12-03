//! 下载限速：引擎的（所有任务合计）与任务自己的各一个 [`SpeedLimit`]，请求读响应体时按它们等（见 [`SpeedLimits`]）。
//!
//! 限速靠晚一点读：不读时 TCP 的接收窗口满了，服务器就停下来等。等太久服务器会断开，所以限得低时同时传的连接也少
//! （见 [`SpeedLimits::admit`]），每次读也最多等 [`MAX_WAIT`]。

use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

/// 限速时每个连接至少分到的速度，字节每秒：HTTP 库一次最多读约 400 KiB，分到这么多时几秒读一次，远短于服务器断开不动
/// 的连接的时限（nginx 默认 60 秒）。
const MIN_CONNECTION_SPEED: u64 = 64 << 10;

/// 读一块之前最多等这么久，到了就读一次：留够余地，不让服务器断开（见 [`MIN_CONNECTION_SPEED`]）。在这些时候速度会超过上
/// 限：上限突然调低而在途的连接还多，直播占满了引擎的上限，或上限低到十几 KB/s 以下。欠的额度也最多算这么久。
const MAX_WAIT: Duration = Duration::from_secs(30);

/// 空闲时最多攒下这么久的额度：抵掉定时器醒晚的几毫秒，又不会歇一会儿就突发一段。
const BURST: f64 = 0.1;

/// 不等的请求（见 [`Pace`]）最多让额度欠这么久：直播一口气下几 GB 的回看时，其他任务不为它停很久。
const UNPACED_DEBT: Duration = Duration::from_secs(1);

/// 一个下载速度上限，可随时改。
pub(crate) struct SpeedLimit {
    state: Mutex<State>,
    /// 上限改了，或有请求读完
    changed: Notify,
}

struct State {
    /// 字节每秒；None 不限
    rate: Option<NonZeroU64>,
    /// 还能读的字节数，负数为欠的；算到 `updated` 为止，不限时不用
    balance: f64,
    updated: Instant,
    /// 在途的、按限速等的请求数
    transfers: u64,
}

impl State {
    /// 把额度算到 `now`。
    fn refill(&mut self, now: Instant) {
        if let Some(rate) = self.rate {
            let rate = rate.get() as f64;
            let earned = rate * now.duration_since(self.updated).as_secs_f64();
            self.balance = (self.balance + earned).min(rate * BURST);
        }
        self.updated = now;
    }

    /// 再多一个请求时，每个连接还分得到 [`MIN_CONNECTION_SPEED`]。
    fn has_room(&self) -> bool {
        self.rate
            .is_none_or(|rate| (self.transfers + 1) * MIN_CONNECTION_SPEED <= rate.get())
    }
}

impl SpeedLimit {
    pub(crate) fn new(rate: Option<NonZeroU64>) -> Arc<SpeedLimit> {
        Arc::new(SpeedLimit {
            state: Mutex::new(State {
                rate,
                balance: 0.0,
                updated: Instant::now(),
                transfers: 0,
            }),
            changed: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("持锁期间只算额度，不会 panic")
    }

    /// 改上限，对在途的请求立即生效。已欠的额度照旧（按新的上限最多欠 [`MAX_WAIT`]），从不限改成有限时从 0 算起。
    pub(crate) fn set(&self, rate: Option<NonZeroU64>) {
        {
            let mut state = self.lock();
            state.refill(Instant::now());
            if state.rate.is_none() {
                state.balance = 0.0;
            }
            if let Some(rate) = rate {
                state.balance = state.balance.max(-owed(rate, MAX_WAIT));
            }
            state.rate = rate;
        }
        self.changed.notify_waiters();
    }

    /// 等到不欠额度。
    async fn ready(&self) {
        loop {
            let mut changed = std::pin::pin!(self.changed.notified());
            // 先登记再看额度：之后的改动不会错过
            changed.as_mut().enable();
            let wait = {
                let mut state = self.lock();
                state.refill(Instant::now());
                match state.rate {
                    Some(rate) if state.balance < 0.0 => {
                        Duration::from_secs_f64(-state.balance / rate.get() as f64)
                    }
                    _ => return,
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = changed => {}
            }
        }
    }

    /// 记下读了 `len` 字节；`paced` 为这个请求按限速等。等的最多欠 [`MAX_WAIT`]，不等的最多欠 [`UNPACED_DEBT`]。
    fn charge(&self, len: usize, paced: bool) {
        let mut state = self.lock();
        let Some(rate) = state.rate else { return };
        state.refill(Instant::now());
        let most = owed(rate, if paced { MAX_WAIT } else { UNPACED_DEBT });
        state.balance = (state.balance - len as f64).max(state.balance.min(-most));
    }
}

/// 上限 `rate` 下欠 `time` 的字节数。
fn owed(rate: NonZeroU64, time: Duration) -> f64 {
    rate.get() as f64 * time.as_secs_f64()
}

/// 一个请求按哪些上限等；不等的照样计入速度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pace {
    /// 都不等：播放列表、key、init 段与不属于下载的请求。它们很小，等了会拖慢直播的刷新
    Free,
    /// 只按任务自己的等：直播的分片，等久了会滑出窗口、永久缺失
    Job,
    /// 引擎的与任务的都等
    Both,
}

/// 一个任务的请求用的限速。
#[derive(Clone)]
pub(crate) struct SpeedLimits {
    engine: Arc<SpeedLimit>,
    job: Arc<SpeedLimit>,
}

impl SpeedLimits {
    pub(crate) fn new(engine: Arc<SpeedLimit>, job: Arc<SpeedLimit>) -> Self {
        SpeedLimits { engine, job }
    }

    /// 发请求之前等到可以多传一个：任务的第一个总是可以；之后的要再多一个时每个连接仍分得到
    /// [`MIN_CONNECTION_SPEED`]。
    pub(super) async fn admit(&self, pace: Pace) -> Transfer {
        if pace != Pace::Free {
            loop {
                let mut engine = std::pin::pin!(self.engine.changed.notified());
                let mut job = std::pin::pin!(self.job.changed.notified());
                engine.as_mut().enable();
                job.as_mut().enable();
                if self.try_admit(pace) {
                    break;
                }
                tokio::select! {
                    _ = engine => {}
                    _ = job => {}
                }
            }
        }
        Transfer {
            limits: self.clone(),
            pace,
        }
    }

    fn try_admit(&self, pace: Pace) -> bool {
        // 两把锁总按先任务、后引擎的顺序拿
        let mut job = self.job.lock();
        let mut engine = self.engine.lock();
        let room = job.has_room() && (pace != Pace::Both || engine.has_room());
        if job.transfers > 0 && !room {
            return false;
        }
        job.transfers += 1;
        if pace == Pace::Both {
            engine.transfers += 1;
        }
        true
    }
}

/// 一个在途的请求，丢弃即结束。
pub(super) struct Transfer {
    limits: SpeedLimits,
    pace: Pace,
}

impl Transfer {
    /// 读下一块之前等到不欠额度，最多等 [`MAX_WAIT`]。
    pub(super) async fn ready(&self) {
        let paid = async {
            if self.pace != Pace::Free {
                self.limits.job.ready().await;
            }
            if self.pace == Pace::Both {
                self.limits.engine.ready().await;
            }
        };
        tokio::select! {
            _ = paid => {}
            _ = tokio::time::sleep(MAX_WAIT) => {}
        }
    }

    /// 读到了 `len` 字节。
    pub(super) fn charge(&self, len: usize) {
        self.limits.job.charge(len, self.pace != Pace::Free);
        self.limits.engine.charge(len, self.pace == Pace::Both);
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if self.pace == Pace::Free {
            return;
        }
        self.limits.job.lock().transfers -= 1;
        self.limits.job.changed.notify_waiters();
        if self.pace == Pace::Both {
            self.limits.engine.lock().transfers -= 1;
            self.limits.engine.changed.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    fn rate(bytes: u64) -> Option<NonZeroU64> {
        NonZeroU64::new(bytes)
    }

    /// 等到能读 `limit` 的时间，毫秒。
    async fn waited(limit: &SpeedLimit) -> u128 {
        let start = Instant::now();
        limit.ready().await;
        start.elapsed().as_millis()
    }

    #[tokio::test(start_paused = true)]
    async fn reading_waits_until_the_bytes_are_paid_for() {
        let limit = SpeedLimit::new(rate(MB));
        assert_eq!(waited(&limit).await, 0);
        limit.charge(2 * MB as usize, true);
        assert!((1990..=2010).contains(&waited(&limit).await));
        // 歇得再久也只攒 BURST 的额度
        tokio::time::sleep(Duration::from_secs(60)).await;
        limit.charge(MB as usize, true);
        assert!((890..=910).contains(&waited(&limit).await));
    }

    #[tokio::test(start_paused = true)]
    async fn changing_the_limit_applies_at_once_and_keeps_the_debt() {
        let limit = SpeedLimit::new(rate(MB));
        limit.charge(10 * MB as usize, true);
        let other = limit.clone();
        let waiting = tokio::spawn(async move { waited(&other).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        // 还欠 9 MB，提到 9 MB/s 后再等一秒；反复设同一个值不清掉欠的额度、也不突发
        for _ in 0..3 {
            limit.set(rate(9 * MB));
        }
        assert!((1990..=2010).contains(&waiting.await.unwrap()));
        limit.charge(100 * MB as usize, true);
        limit.set(None);
        assert_eq!(waited(&limit).await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn requests_that_do_not_wait_owe_at_most_a_second() {
        let limit = SpeedLimit::new(rate(MB));
        limit.charge(1000 * MB as usize, false);
        assert!((990..=1010).contains(&waited(&limit).await));
        // 等的请求欠下的不因此减免
        limit.charge(5 * MB as usize, true);
        limit.charge(MB as usize, false);
        assert!((4990..=5010).contains(&waited(&limit).await));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_are_never_held_back_for_long() {
        let engine = SpeedLimit::new(rate(100 * MB));
        let limits = SpeedLimits::new(engine.clone(), SpeedLimit::new(None));
        let transfer = limits.admit(Pace::Both).await;
        let held_back = async || {
            let start = Instant::now();
            transfer.ready().await;
            start.elapsed().as_secs_f64().round()
        };
        // 欠着额度时调低上限，只按新上限欠 30 秒
        engine.charge(100 * MB as usize, true);
        engine.set(rate(1000));
        assert_eq!(held_back().await, 30.0);
        assert_eq!(held_back().await, 0.0);
        // 直播一直占满上限时也轮得到
        let live = tokio::spawn({
            let engine = engine.clone();
            async move {
                loop {
                    engine.charge(MB as usize, false);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        });
        tokio::task::yield_now().await;
        assert_eq!(held_back().await, 30.0);
        live.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn slow_limits_allow_fewer_connections_but_one_per_job() {
        let engine = SpeedLimit::new(rate(2 * MIN_CONNECTION_SPEED));
        let job = || SpeedLimits::new(engine.clone(), SpeedLimit::new(None));
        let (a, b) = (job(), job());
        let first = a.admit(Pace::Both).await;
        let _second = a.admit(Pace::Both).await;
        assert!(!a.try_admit(Pace::Both));
        // 别的任务至少有一个；播放列表与直播不受引擎的限制
        let _other = b.admit(Pace::Both).await;
        let _playlist = a.admit(Pace::Free).await;
        let _live = b.admit(Pace::Job).await;
        // 提高上限后等着的立即放行
        let waiting = {
            let a = a.clone();
            tokio::spawn(async move { a.admit(Pace::Both).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        engine.set(rate(MB));
        drop(waiting.await.unwrap());
        drop(first);
    }
}

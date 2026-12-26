//! 按需刷新的观测缓存。K8s 的申请空间（PVC 容量）和 Compose 的宿主机文件系统统计共用它，
//! 规则只有一套：
//!
//! ```text
//! 返回值：   有写入不到 hard_expiry 的成功记录 → 返回它；否则 None
//! 需要刷新： 没有成功记录，或记录已写入满 refresh_after
//! 允许刷新： 需要刷新，且不在失败退避里，且这个键没有在途任务，
//!            且能不排队拿到后台名额，且服务没有在关闭
//! ```
//!
//! 请求路径（[`ObservationCache::get`]）只做有界的内存操作：不发 I/O，也不等
//! 后台任务。所有查询都在后台任务里做，结果写回缓存，之后的请求自然读到。所以
//! 拿到 `None` 只说明"这一轮还没有"，下一次就有了。
//!
//! "允许刷新"的判断以登记那一刻为准，不以调用方手里的快照为准：调用方读到的
//! 是几微秒前的缓存，等它走到登记时，这个键可能刚被另一个任务刷新过。所以复查
//! （退避、成功记录的年龄、关闭状态）和登记在同一个临界区里完成。
//!
//! 一份成功记录可以和一条失败退避同时存在：提前刷新失败时旧值照常返回，直到它
//! 自己硬过期；这段时间不重查。硬过期之后即使后台还没完成也返回 `None`，不会
//! 无限期沿用旧值。
//!
//! 在途登记跟着真实任务走：任务登记上，结束时（成功、失败、panic 展开）由 RAII
//! guard 摘掉。它**不是**可以过期、可以被容量驱逐的缓存条目——那样的条目可能
//! 在任务还没结束时先消失，同一个键就会同时跑两个任务。
//!
//! 后台任务体异常退出（panic）时不会发布结果，由看着它的那个任务替它记一次失败：
//! 这个键进入退避，而不是下一次读原样重来。在途登记和后台名额也从头到尾由看着的
//! 那个任务拿着，记完这一次才放：查询自己退出（包括 panic）不会让它们提前空出来。

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use moka::sync::Cache;
use tokio::sync::{Semaphore, watch};
use tracing::warn;

/// 后台刷新失败后，同一个缓存多久最多告警一次。
const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// 刷新节奏和容量上限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefreshPolicy {
    /// 成功记录写入多久之后不再返回。
    pub(crate) hard_expiry: Duration,
    /// 成功记录写入多久之后开始触发后台刷新；刷新期间继续返回旧值。
    pub(crate) refresh_after: Duration,
    /// 失败之后多久之内不再重试。
    pub(crate) retry_after: Duration,
    /// 成功记录、退避标记各自最多保留多少条。
    pub(crate) max_entries: u64,
    /// 同时在跑的后台任务上限。拿不到名额的这一轮不刷新，也不排队。
    pub(crate) max_concurrent_refreshes: usize,
}

impl RefreshPolicy {
    /// 标准节奏：300 秒硬过期、240 秒起提前刷新、失败退避 60 秒、每类最多 4096 条。
    /// 后台并发上限按后端给。
    pub(crate) const fn standard(max_concurrent_refreshes: usize) -> Self {
        Self {
            hard_expiry: Duration::from_secs(300),
            refresh_after: Duration::from_secs(240),
            retry_after: Duration::from_secs(60),
            max_entries: 4096,
            max_concurrent_refreshes,
        }
    }
}

/// 时间源。规则逻辑都从它取"现在"，测试换成可以拨动的假时钟后，就不用靠真实
/// 等待去验证过期和退避。
trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// 值和它的写入时刻。年龄必须用单调时钟算，不能用系统时间的差。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Timed<T> {
    pub(crate) value: T,
    pub(crate) written_at: Instant,
}

impl<T> Timed<T> {
    fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.written_at)
    }
}

/// 一次后台查询的输出：成功值，或者说明失败原因的文字。
pub(crate) type LoadFuture<T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send>>;

/// 后台查询。拿到键和关闭信号。
///
/// 关闭由查询自己处理：查询收到信号后要尽快返回；它手里没法中断的工作（比如一次
/// 还没返回的文件系统读取）由查询自己收尾——给它一个有界的名额，让它占到真正
/// 结束为止。缓存这边不会把查询的 future 半路丢弃：那会让在途登记和后台名额在
/// 查询自己的收尾代码运行之前就释放。所以查询要么交出资源之后才返回，要么内部
/// 还有一层自己的上限兜着。
pub(crate) type Loader<T> = dyn Fn(String, Closing) -> LoadFuture<T> + Send + Sync;

/// 关闭信号。
#[derive(Clone)]
pub(crate) struct Closing {
    receiver: watch::Receiver<bool>,
}

impl Closing {
    pub(super) fn channel() -> (watch::Sender<bool>, Self) {
        let (sender, receiver) = watch::channel(false);
        (sender, Self { receiver })
    }

    fn subscribe(sender: &watch::Sender<bool>) -> Self {
        Self {
            receiver: sender.subscribe(),
        }
    }

    /// 是否已经关闭。
    pub(crate) fn is_closed(&self) -> bool {
        *self.receiver.borrow()
    }

    /// 等到关闭信号。发送端没了也算关闭。
    pub(crate) async fn wait(&mut self) {
        loop {
            if *self.receiver.borrow_and_update() {
                return;
            }
            if self.receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

/// 在途登记的 RAII guard。登记成功时拿到，离开作用域时摘掉登记——正常返回、
/// `?` 提前返回、panic 展开都算。
struct InFlight {
    in_flight: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl InFlight {
    /// 在同一个短临界区里复查并登记。`blocked` 为真（比如这个键还在退避里）就不
    /// 登记。返回 `None`：已有同键任务在跑，或者被挡住。
    ///
    /// `blocked` 也是在这个临界区里求值的：它只做内存判断，这样才能保证"复查时看到
    /// 的状态"和"登记"之间没有别人插进来改。
    fn register(
        in_flight: &Arc<Mutex<HashSet<String>>>,
        key: &str,
        blocked: impl FnOnce() -> bool,
    ) -> Option<Self> {
        let mut registered = lock_recovering_from_poison(in_flight);
        if registered.contains(key) || blocked() {
            return None;
        }
        registered.insert(key.to_string());
        Some(Self {
            in_flight: Arc::clone(in_flight),
            key: key.to_string(),
        })
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        lock_recovering_from_poison(&self.in_flight).remove(&self.key);
    }
}

/// 锁中毒的恢复只在日志里留一次痕（整个进程一次）。
static LOCK_RECOVERY_LOGGED: AtomicBool = AtomicBool::new(false);

/// 取回锁。锁中毒时（持锁的线程 panic 了）取回内部状态继续用，并留一次痕。
///
/// 这些临界区里只有内存判断和插入/删除，不会留下改了一半的状态；真丢掉的只是
/// "有线程 panic 过"这个事实，所以用日志补上，而不是让读缓存的请求跟着 panic。
fn lock_recovering_from_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    let guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
    if mutex.is_poisoned() && !LOCK_RECOVERY_LOGGED.swap(true, AtomicOrdering::Relaxed) {
        warn!(
            event = "workspace_observation.lock_recovered",
            "a thread panicked while holding a lock that guards observation state; the recovered state is used as is"
        );
    }
    guard
}

/// 后台刷新失败的告警。同一个缓存全局限频：apiserver 故障时每个用户都会失败，
/// 不去重会刷屏。
struct FailureLog {
    last_reported: Mutex<Option<Instant>>,
}

impl FailureLog {
    fn new() -> Self {
        Self {
            last_reported: Mutex::new(None),
        }
    }

    fn record(&self, clock: &dyn Clock, key: &str, reason: &str) {
        let now = clock.now();
        let mut last_reported = lock_recovering_from_poison(&self.last_reported);
        let should_report = last_reported
            .is_none_or(|at| now.saturating_duration_since(at) >= FAILURE_LOG_INTERVAL);
        if should_report {
            *last_reported = Some(now);
            warn!(
                event = "workspace_observation.refresh_failed",
                key,
                reason,
                "background refresh failed; the next attempt waits for the backoff window"
            );
        }
    }
}

/// 缓存的可写部分。后台任务只拿它，不拿 [`Inner`]：任务攥着 `Inner` 的话，
/// 最后一个句柄被放掉时 `Inner` 不会析构，关闭信号也就发不出去。
#[derive(Clone)]
struct Store<T> {
    policy: RefreshPolicy,
    successes: Cache<String, Timed<T>>,
    /// 失败之后最早可以重试的时刻。判断"还在不在退避里"用注入的时钟；
    /// moka 自带的过期只负责事后清理这些条目。
    backoff: Cache<String, Instant>,
    clock: Arc<dyn Clock>,
    failure_log: Arc<FailureLog>,
}

impl<T: Clone + Send + Sync + 'static> Store<T> {
    fn publish(&self, key: &str, result: Result<T, String>) {
        match result {
            Ok(value) => {
                self.successes.insert(
                    key.to_string(),
                    Timed {
                        value,
                        written_at: self.clock.now(),
                    },
                );
                self.backoff.invalidate(key);
            }
            Err(reason) => {
                // 不碰成功记录：还没硬过期的旧值继续返回，过期时刻也不变。
                let retry_not_before = self.clock.now() + self.policy.retry_after;
                self.backoff.insert(key.to_string(), retry_not_before);
                self.failure_log.record(self.clock.as_ref(), key, &reason);
            }
        }
    }

    fn in_backoff(&self, key: &str) -> bool {
        self.backoff
            .get(key)
            .is_some_and(|retry_not_before| self.clock.now() < retry_not_before)
    }

    /// 此刻还要不要为这个键发起刷新。登记前的复查用：重新读成功记录，不看调用方
    /// 手里的旧快照。
    fn needs_refresh(&self, key: &str) -> bool {
        freshness_of(
            self.successes.get(key).as_ref(),
            self.policy,
            self.clock.now(),
        )
        .1
    }
}

/// 一条成功记录此刻还能不能返回、要不要刷新。
fn freshness_of<T>(timed: Option<&Timed<T>>, policy: RefreshPolicy, now: Instant) -> (bool, bool) {
    match timed {
        Some(timed) => {
            let age = timed.age(now);
            (age < policy.hard_expiry, age >= policy.refresh_after)
        }
        None => (false, true),
    }
}

struct Inner<T> {
    store: Store<T>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    limiter: Arc<Semaphore>,
    loader: Arc<Loader<T>>,
    closing: watch::Sender<bool>,
}

impl<T> Inner<T> {
    fn close(&self) {
        // 用 `send_replace`：没有接收者时它也不报错，只是没有任务需要通知。
        self.closing.send_replace(true);
    }
}

impl<T> Drop for Inner<T> {
    /// 最后一个句柄被放掉时通知后台任务收尾。运行时随之释放，缓存也就关了。
    fn drop(&mut self) {
        self.close();
    }
}

impl<T: Clone + Send + Sync + 'static> Inner<T> {
    fn try_refresh(&self, key: &str) -> bool {
        if *self.closing.borrow() {
            return false;
        }
        // 请求路径可能出现在没有异步运行时的上下文里（比如同步的单测），
        // 那里起不了后台任务。
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        // 名额不排队：拿不到说明已经有足够多的后台任务在跑，这一轮放弃，
        // 之后的请求会再触发。
        let Ok(permit) = Arc::clone(&self.limiter).try_acquire_owned() else {
            return false;
        };
        // 复查和登记在同一个临界区里：调用方是拿着旧快照来的，等它走到这里，这个键
        // 可能刚被另一个任务刷新过（成功发布在摘登记之前，所以这里一定看得到新值），
        // 也可能刚好进了退避、或者服务刚好开始关闭。
        let store = &self.store;
        let closing = &self.closing;
        let Some(registration) = InFlight::register(&self.in_flight, key, || {
            store.in_backoff(key) || !store.needs_refresh(key) || *closing.borrow()
        }) else {
            return false;
        };

        let store = self.store.clone();
        let loader = Arc::clone(&self.loader);
        let closing = Closing::subscribe(&self.closing);
        let attempt = {
            let key = key.to_string();
            runtime.spawn(async move { loader(key, closing).await })
        };
        // 登记和名额由看着查询的这个任务拿着，结果发布之后才放。任务体 panic 展开时
        // 它们不会跟着提前放掉：否则退避写进去之前，同键的请求还能再放一个任务进去。
        // 看着它的这个任务只拿可写的 `Store`，不拿 `Inner`。
        let watched = (store, key.to_string());
        runtime.spawn(async move {
            // 两个 guard 都活到这个任务体结束。
            let _registration = registration;
            let _permit = permit;
            let (store, key) = watched;
            let result = match attempt.await {
                Ok(result) => result,
                Err(error) => Err(format!("the background load did not complete: {error}")),
            };
            // 成功值和退避都在摘登记之前写：之后来的请求在同一个临界区里复查，一定看得到。
            store.publish(&key, result);
        });
        true
    }
}

/// 一个后端的观测缓存。克隆出来的句柄共享同一份缓存和后台名额。
pub(crate) struct ObservationCache<T> {
    inner: Arc<Inner<T>>,
}

impl<T: Clone + Send + Sync + 'static> ObservationCache<T> {
    pub(crate) fn new(policy: RefreshPolicy, loader: Arc<Loader<T>>) -> Self {
        Self::with_clock(policy, loader, Arc::new(SystemClock))
    }

    /// 没有接后端的缓存：读永远是 `None`，也不发起任何后台任务。测试里构造
    /// 运行时用。
    pub(crate) fn inactive() -> Self {
        let loader: Arc<Loader<T>> = Arc::new(|_key, _closing| {
            Box::pin(async { Err("observation is not configured for this runtime".to_string()) })
        });
        Self::new(RefreshPolicy::standard(0), loader)
    }

    fn with_clock(policy: RefreshPolicy, loader: Arc<Loader<T>>, clock: Arc<dyn Clock>) -> Self {
        debug_assert!(
            policy.refresh_after < policy.hard_expiry,
            "refresh_after must leave a window before hard_expiry"
        );
        let (closing, _receiver) = Closing::channel();
        Self {
            inner: Arc::new(Inner {
                store: Store {
                    successes: Cache::builder()
                        .max_capacity(policy.max_entries)
                        .time_to_live(policy.hard_expiry)
                        .build(),
                    backoff: Cache::builder()
                        .max_capacity(policy.max_entries)
                        .time_to_live(policy.retry_after)
                        .build(),
                    clock,
                    failure_log: Arc::new(FailureLog::new()),
                    policy,
                },
                in_flight: Arc::new(Mutex::new(HashSet::new())),
                limiter: Arc::new(Semaphore::new(policy.max_concurrent_refreshes)),
                loader,
                closing,
            }),
        }
    }

    /// 请求路径：读缓存，按规则触发一次后台刷新。只做内存操作。
    pub(crate) fn get(&self, key: &str) -> Option<T> {
        let inner = &self.inner;
        let store = &inner.store;
        let cached = store.successes.get(key);
        let (still_fresh, needs_refresh) =
            freshness_of(cached.as_ref(), store.policy, store.clock.now());
        if needs_refresh {
            inner.try_refresh(key);
        }
        cached.filter(|_| still_fresh).map(|timed| timed.value)
    }

    /// 不再启动新的后台任务，并通知已经在跑的收尾。可以重复调用。
    ///
    /// 生产里由运行时释放时的 `Drop` 触发，没有谁需要手动调它；留着是给测试
    /// 验证关闭语义。
    #[cfg(test)]
    pub(crate) fn close(&self) {
        self.inner.close();
    }

    #[cfg(test)]
    fn in_flight(&self, key: &str) -> bool {
        lock_recovering_from_poison(&self.inner.in_flight).contains(key)
    }

    #[cfg(test)]
    fn in_flight_count(&self) -> usize {
        lock_recovering_from_poison(&self.inner.in_flight).len()
    }

    /// 只读成功记录，不触发刷新。
    #[cfg(test)]
    fn peek(&self, key: &str) -> Option<T> {
        self.inner.store.successes.get(key).map(|timed| timed.value)
    }

    #[cfg(test)]
    fn in_backoff(&self, key: &str) -> bool {
        self.inner.store.in_backoff(key)
    }
}

impl<T> Clone for ObservationCache<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Default for ObservationCache<T>
where
    T: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::inactive()
    }
}

impl<T> fmt::Debug for ObservationCache<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObservationCache")
            .field("policy", &self.inner.store.policy)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;

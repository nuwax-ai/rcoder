use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::sync::Semaphore;

use super::*;

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

/// 可以拨动的时钟。规则逻辑全从它取"现在"，测试不用真的等。
struct TestClock(Mutex<Instant>);

impl TestClock {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Instant::now())))
    }

    fn advance(&self, by: Duration) {
        let mut now = self.0.lock().unwrap();
        *now += by;
    }
}

impl Clock for TestClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

/// 记录每次调用、可以按需卡住的测试后端。
struct TestLoader {
    calls: Arc<Mutex<Vec<String>>>,
    /// 初始没有许可：每次调用都停在这里，测试放行一个才往下走一个。
    gate: Arc<Semaphore>,
    /// 放行时按调用顺序取的结果；取完之后一律成功。
    outcomes: Arc<Mutex<VecDeque<Result<u64, String>>>>,
    panics: Arc<AtomicBool>,
}

impl TestLoader {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            gate: Arc::new(Semaphore::new(0)),
            outcomes: Arc::new(Mutex::new(VecDeque::new())),
            panics: Arc::new(AtomicBool::new(false)),
        })
    }

    fn loader(self: &Arc<Self>) -> Arc<Loader<u64>> {
        let probe = Arc::clone(self);
        Arc::new(move |key, _closing| {
            let probe = Arc::clone(&probe);
            Box::pin(async move {
                probe.calls.lock().unwrap().push(key.clone());
                // 拿到许可就一直持有到这个 future 结束：测试放行的是"可以往下走"。
                if let Ok(permit) = probe.gate.acquire().await {
                    permit.forget();
                }
                if probe.panics.load(Ordering::SeqCst) {
                    panic!("loader failure injected by the test");
                }
                probe
                    .outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Ok(u64::try_from(key.len()).unwrap_or(0)))
            })
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn release(&self, loads: usize) {
        self.gate.add_permits(loads);
    }

    fn will_fail_with(&self, reason: &str) {
        self.outcomes
            .lock()
            .unwrap()
            .push_back(Err(reason.to_string()));
    }

    fn will_return(&self, value: u64) {
        self.outcomes.lock().unwrap().push_back(Ok(value));
    }
}

struct Fixture {
    cache: ObservationCache<u64>,
    loader: Arc<TestLoader>,
    clock: Arc<TestClock>,
}

fn fixture(max_concurrent_refreshes: usize) -> Fixture {
    let loader = TestLoader::new();
    let clock = TestClock::new();
    let cache = ObservationCache::with_clock(
        RefreshPolicy::standard(max_concurrent_refreshes),
        loader.loader(),
        clock.clone(),
    );
    Fixture {
        cache,
        loader,
        clock,
    }
}

/// 后台任务什么时候跑起来、跑完都没有通知，只能等到条件成立。上限放得宽：
/// 这台机器上经常有别的会话在构建。
async fn until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    true
}

/// 让已经起起来的后台任务有机会跑到加载器。
async fn settle() {
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// 等到加载器被调用了 `count` 次。
async fn dispatched_to(loader: &TestLoader, count: usize, because: &str) {
    assert!(
        until(|| loader.call_count() == count).await,
        "{because}: expected {count} load(s), saw {}",
        loader.call_count()
    );
}

/// 给后台任务机会跑之后，加载器的调用记录应当仍然恰好是 `expected`。
async fn assert_calls_stay(loader: &TestLoader, expected: &[&str], because: &str) {
    settle().await;
    assert_eq!(
        loader.calls(),
        expected,
        "{because}: no further load should have been dispatched"
    );
}

fn published<'a>(
    cache: &'a ObservationCache<u64>,
    key: &'a str,
    value: u64,
) -> impl Fn() -> bool + 'a {
    let key = key.to_string();
    move || cache.peek(&key) == Some(value)
}

async fn load_successfully(f: &Fixture, key: &str, value: u64) {
    assert_eq!(f.cache.get(key), None);
    dispatched_to(&f.loader, 1, "cold read dispatches a load").await;
    f.loader.release(1);
    assert!(
        until(published(&f.cache, key, value)).await,
        "the loaded value should be published"
    );
}

#[tokio::test]
async fn a_cold_read_returns_none_and_fills_in_the_background() {
    let f = fixture(4);
    assert_eq!(f.cache.get("a"), None);
    dispatched_to(&f.loader, 1, "cold read").await;
    assert!(f.cache.in_flight("a"));

    // 后台还没完成：这一轮仍然是空，也不会再起一个任务。
    assert_eq!(f.cache.get("a"), None);
    assert_calls_stay(&f.loader, &["a"], "load already in flight").await;

    f.loader.release(1);
    assert!(until(published(&f.cache, "a", 1)).await);
    assert!(!f.cache.in_flight("a"));
    assert_eq!(f.cache.get("a"), Some(1));
    // 新鲜值不需要刷新。
    assert_calls_stay(&f.loader, &["a"], "fresh value").await;
}

#[tokio::test]
async fn concurrent_cold_reads_share_one_background_load() {
    let f = fixture(4);
    for _ in 0..5 {
        assert_eq!(f.cache.get("a"), None);
    }
    dispatched_to(&f.loader, 1, "five concurrent cold reads").await;
    assert_calls_stay(&f.loader, &["a"], "one load for one key").await;
}

#[tokio::test]
async fn refresh_ahead_keeps_serving_the_old_value_while_reloading() {
    let f = fixture(4);
    load_successfully(&f, "a", 1).await;

    // 写入满 240 秒：返回旧值，同时起一次后台刷新。
    f.clock.advance(MINUTE * 4);
    f.loader.will_return(2);
    assert_eq!(f.cache.get("a"), Some(1));
    dispatched_to(&f.loader, 2, "refresh-ahead at 240s").await;
    // 刷新在途：还是旧值，也没有第三个任务。
    assert_eq!(f.cache.get("a"), Some(1));
    assert_calls_stay(&f.loader, &["a", "a"], "refresh already in flight").await;

    f.loader.release(1);
    assert!(until(published(&f.cache, "a", 2)).await);
    assert_eq!(f.cache.get("a"), Some(2));
}

#[tokio::test]
async fn nothing_refreshes_before_the_refresh_ahead_threshold() {
    let f = fixture(4);
    load_successfully(&f, "a", 1).await;

    f.clock.advance(MINUTE * 4 - SECOND);
    assert_eq!(f.cache.get("a"), Some(1));
    assert_calls_stay(&f.loader, &["a"], "still inside the fresh window").await;
}

#[tokio::test]
async fn a_value_is_not_served_after_its_hard_expiry_even_if_a_refresh_is_running() {
    let f = fixture(4);
    load_successfully(&f, "a", 1).await;

    f.clock.advance(MINUTE * 5);
    // 刷新被起了，但此刻没有可返回的值：不无限期沿用旧值。
    assert_eq!(f.cache.get("a"), None);
    dispatched_to(&f.loader, 2, "hard expiry dispatches a refresh").await;
    assert_eq!(f.cache.get("a"), None);
    assert_calls_stay(&f.loader, &["a", "a"], "refresh already in flight").await;

    f.loader.will_return(4);
    f.loader.release(1);
    assert!(
        until(published(&f.cache, "a", 4)).await,
        "the refreshed value should be published"
    );
    assert_eq!(f.cache.get("a"), Some(4));
}

#[tokio::test]
async fn a_failed_refresh_keeps_the_old_value_until_hard_expiry_and_then_backs_off() {
    let f = fixture(4);
    load_successfully(&f, "a", 1).await;

    // t=240：提前刷新失败。
    f.clock.advance(MINUTE * 4);
    f.loader.will_fail_with("api server unavailable");
    assert_eq!(f.cache.get("a"), Some(1));
    dispatched_to(&f.loader, 2, "refresh-ahead at 240s").await;
    f.loader.release(1);
    assert!(
        until(|| f.cache.in_backoff("a")).await,
        "the failed refresh should start the backoff"
    );

    // t=242：旧值照常返回（它自己还没到 300 秒），退避里不重查。
    f.clock.advance(SECOND * 2);
    assert_eq!(f.cache.get("a"), Some(1));
    assert!(f.cache.in_backoff("a"));
    assert_calls_stay(
        &f.loader,
        &["a", "a"],
        "old value is still fresh and the key is backing off",
    )
    .await;

    // t=302：旧值硬过期，没有值可返回。退避到 t=300 为止，这时已经过去，
    // 所以这次读会重新起一个任务。
    f.clock.advance(MINUTE);
    assert_eq!(
        f.cache.get("a"),
        None,
        "the old value must not outlive its hard expiry"
    );
    assert!(!f.cache.in_backoff("a"));
    f.loader.will_return(3);
    dispatched_to(&f.loader, 3, "retry after the backoff window").await;
    f.loader.release(1);
    assert!(until(published(&f.cache, "a", 3)).await);
    assert_eq!(f.cache.get("a"), Some(3));
    assert!(!f.cache.in_backoff("a"), "a success clears the backoff");
}

#[tokio::test]
async fn a_cold_failure_backs_off_before_retrying() {
    let f = fixture(4);
    f.loader.will_fail_with("not found");
    assert_eq!(f.cache.get("a"), None);
    dispatched_to(&f.loader, 1, "cold read").await;
    f.loader.release(1);
    assert!(until(|| f.cache.in_backoff("a")).await);

    for _ in 0..3 {
        assert_eq!(f.cache.get("a"), None);
    }
    assert_calls_stay(&f.loader, &["a"], "no retry inside the backoff window").await;

    f.clock.advance(MINUTE);
    assert_eq!(f.cache.get("a"), None);
    dispatched_to(&f.loader, 2, "retry once the backoff window is over").await;
}

#[tokio::test]
async fn background_refreshes_are_capped_and_never_queued() {
    let f = fixture(2);
    for key in ["a", "b", "c", "d", "e", "f"] {
        assert_eq!(f.cache.get(key), None);
    }
    // 六个键同时到，只有名额允许的两个真的起了任务，其余没有排队。
    dispatched_to(&f.loader, 2, "concurrency cap").await;
    assert_calls_stay(&f.loader, &["a", "b"], "keys beyond the cap are skipped").await;
    assert_eq!(f.cache.in_flight_count(), 2);

    f.loader.release(2);
    assert!(until(|| f.cache.in_flight_count() == 0).await);
    assert_eq!(
        f.loader.calls(),
        ["a", "b"],
        "skipped keys are not queued for later"
    );

    // 被跳过的键在下一次读到时才会再试。
    assert_eq!(f.cache.get("c"), None);
    dispatched_to(&f.loader, 3, "a skipped key retries on its next read").await;
}

#[tokio::test]
async fn a_different_key_is_not_blocked_by_one_key_in_backoff() {
    let f = fixture(4);
    f.loader.will_fail_with("boom");
    assert_eq!(f.cache.get("a"), None);
    dispatched_to(&f.loader, 1, "cold read").await;
    f.loader.release(1);
    assert!(until(|| f.cache.in_backoff("a")).await);
    assert!(!f.cache.in_backoff("b"));

    assert_eq!(f.cache.get("b"), None);
    dispatched_to(&f.loader, 2, "another key is not backed off").await;
}

#[tokio::test]
async fn closing_stops_new_refreshes() {
    let f = fixture(4);
    f.cache.close();
    f.cache.close();
    assert_eq!(f.cache.get("a"), None);
    settle().await;
    assert!(
        f.loader.calls().is_empty(),
        "no background work after close"
    );
}

#[tokio::test]
async fn the_closing_signal_reaches_a_running_load_which_finishes_on_its_own() {
    let started = Arc::new(AtomicUsize::new(0));
    let closing_seen = Arc::new(AtomicBool::new(false));
    let cache = ObservationCache::<u64>::with_clock(
        RefreshPolicy::standard(4),
        {
            let started = Arc::clone(&started);
            let closing_seen = Arc::clone(&closing_seen);
            Arc::new(
                move |_key: String, mut closing: Closing| -> LoadFuture<u64> {
                    let started = Arc::clone(&started);
                    let closing_seen = Arc::clone(&closing_seen);
                    Box::pin(async move {
                        started.fetch_add(1, Ordering::SeqCst);
                        // 模拟持有本地资源的加载器：收到信号后自己收尾，然后才返回。
                        closing.wait().await;
                        closing_seen.store(true, Ordering::SeqCst);
                        Err("closed before the load finished".to_string())
                    })
                },
            )
        },
        TestClock::new(),
    );
    assert_eq!(cache.get("a"), None);
    assert!(until(|| started.load(Ordering::SeqCst) == 1).await);
    assert!(cache.in_flight("a"));
    assert!(!closing_seen.load(Ordering::SeqCst), "not closed yet");

    cache.close();
    assert!(
        until(|| closing_seen.load(Ordering::SeqCst) && !cache.in_flight("a")).await,
        "the load should return after the signal and release its registration"
    );
    assert!(
        cache.in_backoff("a"),
        "the aborted load is reported as a failure"
    );
    assert_eq!(cache.get("a"), None);
    settle().await;
    assert_eq!(
        started.load(Ordering::SeqCst),
        1,
        "a closed cache does not start another load"
    );
}

#[tokio::test]
async fn dropping_the_last_handle_closes_the_cache() {
    let started = Arc::new(AtomicUsize::new(0));
    let closing_seen = Arc::new(AtomicBool::new(false));
    let loader: Arc<Loader<u64>> = {
        let started = Arc::clone(&started);
        let closing_seen = Arc::clone(&closing_seen);
        Arc::new(
            move |_key: String, mut closing: Closing| -> LoadFuture<u64> {
                let started = Arc::clone(&started);
                let closing_seen = Arc::clone(&closing_seen);
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    closing.wait().await;
                    closing_seen.store(true, Ordering::SeqCst);
                    Err("closed".to_string())
                })
            },
        )
    };
    let cache = ObservationCache::<u64>::new(RefreshPolicy::standard(1), loader);
    assert_eq!(cache.get("a"), None);
    assert!(until(|| started.load(Ordering::SeqCst) == 1).await);

    // 还有一个句柄在：不算关闭。
    let last_handle = cache.clone();
    drop(cache);
    settle().await;
    assert!(
        !closing_seen.load(Ordering::SeqCst),
        "a surviving handle keeps the cache open"
    );

    drop(last_handle);
    assert!(
        until(|| closing_seen.load(Ordering::SeqCst)).await,
        "dropping the last handle must tell running loads to wind down"
    );
}

/// 加载器 panic：登记和名额随 guard 释放，这个键进入退避——下一次读不会原样
/// 再来、再 panic 一次；退避结束才重试。
#[tokio::test]
async fn a_panicking_load_gives_up_its_registration_and_permit_and_backs_off() {
    let f = fixture(1);
    f.loader.panics.store(true, Ordering::SeqCst);
    assert_eq!(f.cache.get("a"), None);
    dispatched_to(&f.loader, 1, "cold read").await;
    f.loader.release(1);
    assert!(
        until(|| f.cache.in_flight_count() == 0).await,
        "a panic unwinds through the guard and clears the in-flight set"
    );
    assert!(
        until(|| f.cache.in_backoff("a")).await,
        "the task watching the load records the panic as a failure"
    );

    // 退避里：读多少次都不重来。
    for _ in 0..3 {
        assert_eq!(f.cache.get("a"), None);
    }
    assert_calls_stay(
        &f.loader,
        &["a"],
        "a panicking load must not be retried on every read",
    )
    .await;

    // 名额只有 1 个，它随 guard 还回来了：退避结束后这个键能重新加载，这次正常。
    f.loader.panics.store(false, Ordering::SeqCst);
    f.clock.advance(MINUTE);
    assert_eq!(f.cache.get("a"), None);
    dispatched_to(&f.loader, 2, "retry once the backoff window is over").await;
    f.loader.release(1);
    assert!(until(|| f.cache.peek("a") == Some(1)).await);
    assert!(!f.cache.in_backoff("a"));
}

/// 取"现在"的时候可以停一次的时钟：把看护任务卡在写退避的中途，看这个时候同键的
/// 请求还能不能再放一个任务进去。
struct PausingClock {
    now: Mutex<Instant>,
    /// 置位后第一次取"现在"停住，放行之后不再停。
    armed: Mutex<bool>,
    /// 停住时发一个信号。
    paused: std::sync::mpsc::Sender<()>,
    /// 放行的信号。
    released: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl PausingClock {
    /// 时钟、"已停住"的接收端、放行的发送端。
    fn new() -> (
        Arc<Self>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (paused, seen) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let clock = Arc::new(Self {
            now: Mutex::new(Instant::now()),
            armed: Mutex::new(false),
            paused,
            released: Mutex::new(released),
        });
        (clock, seen, release)
    }

    fn pause_next_now(&self) {
        *self.armed.lock().unwrap() = true;
    }
}

impl Clock for PausingClock {
    fn now(&self) -> Instant {
        let pause = std::mem::replace(&mut *self.armed.lock().unwrap(), false);
        if pause {
            let _ = self.paused.send(());
            // 停住的是看护任务所在的线程，所以这条用例要跑在多线程运行时上。
            let _ = self.released.lock().unwrap().recv();
        }
        *self.now.lock().unwrap()
    }
}

/// 加载器 panic 之后、看护任务把这次失败记成退避之前，这个键仍然算在途、名额仍然占着。
/// 两件事之间若先放了登记，同键的请求就能趁退避还没写进去再放一个任务进去，再 panic 一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_panicking_load_stays_registered_until_its_failure_is_recorded() {
    let loader = TestLoader::new();
    let (clock, seen, release) = PausingClock::new();
    let cache =
        ObservationCache::with_clock(RefreshPolicy::standard(1), loader.loader(), clock.clone());
    loader.panics.store(true, Ordering::SeqCst);

    assert_eq!(cache.get("a"), None);
    dispatched_to(&loader, 1, "cold read").await;
    // 接下来取"现在"的是看护任务在写退避，把它停在那里。
    clock.pause_next_now();
    loader.release(1);
    seen.recv_timeout(Duration::from_secs(10))
        .expect("the watching task should stop while recording the failure");

    assert!(
        !cache.in_backoff("a"),
        "the failure has not been recorded yet"
    );
    assert!(
        cache.in_flight("a"),
        "the key stays registered until its failure is recorded"
    );
    assert!(
        !cache.inner.try_refresh("a"),
        "no second load may be admitted before the failure is recorded"
    );

    let _ = release.send(());
    assert!(until(|| cache.in_backoff("a")).await);
    assert!(until(|| cache.in_flight_count() == 0).await);
    assert_eq!(loader.calls(), ["a"]);
}

/// 调用方读到的快照已经够旧（该刷新了），但它在登记之前，另一个任务刚好把这个键
/// 刷新完：登记时的复查要看得到新值，不再多查一次。
#[tokio::test]
async fn a_caller_holding_a_stale_snapshot_does_not_refresh_a_key_that_was_just_refreshed() {
    let f = fixture(4);
    load_successfully(&f, "a", 1).await;

    // 快照够旧了：照这个快照，该刷新。
    f.clock.advance(MINUTE * 4);
    assert_eq!(f.cache.peek("a"), Some(1));

    // 在它登记之前，另一个任务的成功刷新落了地。
    f.cache.inner.store.publish("a", Ok(2));
    assert_eq!(f.cache.peek("a"), Some(2));

    // `get` 读完快照后做的就是这一步：现在不该再起任务。
    assert!(
        !f.cache.inner.try_refresh("a"),
        "the freshly published value must not be refreshed again"
    );
    assert_calls_stay(
        &f.loader,
        &["a"],
        "a value written just now needs no refresh",
    )
    .await;
    assert!(!f.cache.in_flight("a"));

    // 对照：没有新值、快照确实够旧时，这一步会起任务。
    f.clock.advance(MINUTE * 4);
    assert!(f.cache.inner.try_refresh("a"));
    dispatched_to(&f.loader, 2, "a genuinely stale value is refreshed").await;
}

#[tokio::test]
async fn clones_share_one_cache() {
    let f = fixture(4);
    let clone = f.cache.clone();
    assert_eq!(f.cache.get("a"), None);
    assert_eq!(clone.get("a"), None);
    dispatched_to(&f.loader, 1, "one in-flight registration across handles").await;
    f.loader.release(1);
    assert!(until(|| clone.peek("a") == Some(1)).await);
    assert_eq!(f.cache.get("a"), Some(1));
}

#[test]
fn an_inactive_cache_never_loads_and_reads_fine_outside_a_runtime() {
    // 请求路径只做内存操作：没有异步运行时也起不了后台任务，但读本身不能出事。
    let cache = ObservationCache::<u64>::default();
    assert_eq!(cache.get("a"), None);
    assert_eq!(cache.get("a"), None);
}

#[tokio::test]
async fn an_inactive_cache_never_loads_inside_a_runtime_either() {
    let cache = ObservationCache::<u64>::default();
    assert_eq!(cache.get("a"), None);
    settle().await;
    assert_eq!(cache.in_flight_count(), 0);
    assert!(!cache.in_backoff("a"));
}

#[tokio::test]
async fn a_tiny_capacity_still_reads_correctly() {
    let loader = TestLoader::new();
    let cache = ObservationCache::<u64>::new(
        RefreshPolicy {
            max_entries: 2,
            ..RefreshPolicy::standard(1)
        },
        loader.loader(),
    );
    for key in ["a", "b", "c", "d"] {
        cache.get(key);
    }
    // 后台名额只有 1 个：先到的先查，其余的等下一次读。
    dispatched_to(&loader, 1, "the concurrency cap still holds").await;
    loader.release(1);
    assert!(until(|| cache.in_flight_count() == 0).await);

    // 容量只有 2，早先的条目会被挤掉。挤掉之后的键再读会重新加载，读到的值仍然对。
    loader.release(8);
    for key in ["a", "b", "c", "d"] {
        assert!(
            until(|| cache.get(key) == Some(1)).await,
            "key {key} should be readable again after eviction"
        );
    }
}

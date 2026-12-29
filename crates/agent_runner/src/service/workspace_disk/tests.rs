use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::{Condvar, Mutex as ParkingMutex};
#[cfg(unix)]
use tempfile::TempDir;

use super::*;

/// 读者会一直卡着，直到测试放行；用来模拟卡在内核里的 `statvfs`。
struct BlockingGate {
    released: ParkingMutex<bool>,
    changed: Condvar,
    finished: AtomicUsize,
}

impl BlockingGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            released: ParkingMutex::new(false),
            changed: Condvar::new(),
            finished: AtomicUsize::new(0),
        })
    }

    fn reader(self: &Arc<Self>) -> impl FnOnce() -> ReadOutcome + Send + 'static {
        let gate = Arc::clone(self);
        move || {
            let mut released = gate.released.lock();
            while !*released {
                gate.changed.wait(&mut released);
            }
            drop(released);
            gate.finished.fetch_add(1, Ordering::SeqCst);
            Ok(ready_sample())
        }
    }

    fn release(&self) {
        *self.released.lock() = true;
        self.changed.notify_all();
    }

    fn finished(&self) -> usize {
        self.finished.load(Ordering::SeqCst)
    }
}

fn ready_sample() -> WorkspaceFilesystemSample {
    WorkspaceFilesystemSample {
        total_bytes: 100,
        used_bytes: 40,
        available_bytes: 58,
        sampled_at_unix_ms: 1_700_000_000_000,
    }
}

/// 轮询到条件成立或超时。阻塞线程什么时候把名额还回来没有通知，只能等。
async fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

// ---- 换算 ----

#[test]
fn bytes_use_frsize_and_match_the_df_definitions() {
    let counts = FsCounts {
        blocks: 1000,
        blocks_free: 600,
        // 普通用户可用比空闲少：差的是保留块
        blocks_available: 590,
        frsize: 4096,
    };
    assert_eq!(
        filesystem_bytes(&counts).ok(),
        Some(FilesystemBytes {
            total: 4_096_000,
            used: 1_638_400,
            available: 2_416_640,
        })
    );
}

#[test]
fn zero_used_and_zero_available_are_valid() {
    let empty = FsCounts {
        blocks: 10,
        blocks_free: 10,
        blocks_available: 10,
        frsize: 512,
    };
    assert_eq!(filesystem_bytes(&empty).unwrap().used, 0);
    let full = FsCounts {
        blocks: 10,
        blocks_free: 2,
        blocks_available: 0,
        frsize: 512,
    };
    let full = filesystem_bytes(&full).unwrap();
    assert_eq!(full.available, 0);
    assert_eq!(full.used, 8 * 512);
}

#[test]
fn inconsistent_counters_are_rejected_as_a_whole() {
    let base = FsCounts {
        blocks: 10,
        blocks_free: 4,
        blocks_available: 3,
        frsize: 4096,
    };
    let rejected = |counts: FsCounts, detail: &'static str| {
        assert!(
            matches!(
                filesystem_bytes(&counts),
                Err(SampleError::Inconsistent { detail: actual }) if actual == detail
            ),
            "counters {counts:?} should be rejected as {detail}"
        );
    };
    rejected(FsCounts { frsize: 0, ..base }, "f_frsize is zero");
    rejected(
        FsCounts {
            blocks_free: 11,
            ..base
        },
        "f_bfree exceeds f_blocks",
    );
    rejected(
        FsCounts {
            blocks_available: 5,
            ..base
        },
        "f_bavail exceeds f_bfree",
    );
    rejected(
        FsCounts {
            blocks: 0,
            blocks_free: 0,
            blocks_available: 0,
            ..base
        },
        "filesystem reports zero blocks",
    );
    rejected(
        FsCounts {
            blocks: u64::MAX,
            ..base
        },
        "byte count overflows u64",
    );
}

// ---- 真实文件系统（只在类 Unix 上有 statvfs）----

#[cfg(unix)]
#[test]
fn a_real_directory_yields_self_consistent_numbers() {
    let directory = TempDir::new().unwrap();
    let stat = rustix::fs::statvfs(directory.path()).unwrap();
    let bytes = filesystem_bytes(&FsCounts::from(stat)).unwrap();
    assert!(bytes.total > 0);
    assert!(bytes.used <= bytes.total);
    assert!(bytes.available <= bytes.total - bytes.used);
}

#[cfg(unix)]
#[test]
fn workspace_on_the_root_device_is_rejected_before_any_numbers_are_read() {
    let directory = TempDir::new().unwrap();
    // 同一个目录当作"工作区"和"根"：设备号必然相同，等于卷没挂上。
    assert!(matches!(
        read_filesystem_at(directory.path(), directory.path()),
        Err(SampleError::NotMounted)
    ));
}

#[cfg(unix)]
#[test]
fn a_symlinked_workspace_path_is_rejected() {
    let directory = TempDir::new().unwrap();
    let real = directory.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(
        matches!(
            read_filesystem_at(&link, directory.path()),
            Err(SampleError::NotDirectory)
        ),
        "the workspace must be opened without following the final symlink"
    );
}

#[cfg(unix)]
#[test]
fn a_regular_file_as_workspace_is_rejected() {
    let directory = TempDir::new().unwrap();
    let file = directory.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(matches!(
        read_filesystem_at(&file, directory.path()),
        Err(SampleError::NotDirectory)
    ));
}

#[cfg(unix)]
#[test]
fn a_missing_path_is_an_io_error() {
    let directory = TempDir::new().unwrap();
    let missing = directory.path().join("missing");
    assert!(matches!(
        read_filesystem_at(&missing, directory.path()),
        Err(SampleError::Io(_))
    ));
    assert!(matches!(
        read_filesystem_at(directory.path(), &missing),
        Err(SampleError::Io(_))
    ));
}

// ---- 门控 ----

#[tokio::test]
async fn nothing_is_read_unless_requested_and_bound_to_a_user() {
    let sampler = Sampler::new(1, Duration::from_secs(1), Duration::ZERO);
    let read_ran = Arc::new(AtomicBool::new(false));
    for (requested, bound_user) in [(false, Some("u_1")), (true, None), (true, Some(""))] {
        let read_ran = Arc::clone(&read_ran);
        assert_eq!(
            sampler
                .sample(requested, bound_user, move || {
                    read_ran.store(true, Ordering::SeqCst);
                    Ok(ready_sample())
                },)
                .await,
            None,
            "requested={requested} bound_user={bound_user:?}"
        );
    }
    assert!(!read_ran.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_requested_sample_on_a_per_agent_container_is_returned() {
    let sampler = Sampler::new(1, Duration::from_secs(1), Duration::ZERO);
    assert_eq!(
        sampler
            .sample(true, Some("u_1"), || Ok(ready_sample()))
            .await,
        Some(ready_sample())
    );
    assert_eq!(sampler.available_permits(), 1);
}

// ---- 名额跟着真实读取走 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_out_read_keeps_its_permit_until_it_actually_returns() {
    let sampler = Arc::new(Sampler::new(2, Duration::from_millis(60), Duration::ZERO));
    let gate = BlockingGate::new();

    let mut samples = Vec::new();
    for _ in 0..3 {
        let sampler = Arc::clone(&sampler);
        let reader = gate.reader();
        samples.push(tokio::spawn(async move {
            sampler.sample(true, Some("u_1"), reader).await
        }));
    }
    for sample in samples {
        assert_eq!(sample.await.unwrap(), None);
    }
    // 两个读卡在闸门后面，第三个拿不到名额直接跳过。超时已经发生，但名额一个都没还回来。
    assert_eq!(gate.finished(), 0);
    assert_eq!(
        sampler.available_permits(),
        0,
        "timing out must not release a permit that a running read still owns"
    );

    gate.release();
    assert!(
        wait_until(|| sampler.available_permits() == 2).await,
        "permits must come back once the reads return"
    );
    assert_eq!(gate.finished(), 2);

    // 名额恢复后采样重新可用。
    assert_eq!(
        sampler
            .sample(true, Some("u_1"), || Ok(ready_sample()))
            .await,
        Some(ready_sample())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn more_readers_than_permits_never_pile_up() {
    let sampler = Arc::new(Sampler::new(3, Duration::from_millis(80), Duration::ZERO));
    let gate = BlockingGate::new();

    let mut samples = Vec::new();
    for _ in 0..12 {
        let sampler = Arc::clone(&sampler);
        let reader = gate.reader();
        samples.push(tokio::spawn(async move {
            sampler.sample(true, Some("u_1"), reader).await
        }));
    }
    for sample in samples {
        assert_eq!(sample.await.unwrap(), None);
    }
    // 十二个请求同时到，真正进了阻塞线程的只有名额那么多。
    assert_eq!(sampler.available_permits(), 0);
    assert_eq!(gate.finished(), 0);

    gate.release();
    assert!(wait_until(|| sampler.available_permits() == 3).await);
    assert_eq!(
        gate.finished(),
        3,
        "requests beyond the permit count are skipped, not queued"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_reader_gives_its_permit_back() {
    let sampler = Arc::new(Sampler::new(1, Duration::from_secs(2), Duration::ZERO));
    assert_eq!(
        sampler
            .sample(true, Some("u_1"), || -> ReadOutcome {
                panic!("reader failure")
            })
            .await,
        None
    );
    assert!(wait_until(|| sampler.available_permits() == 1).await);
    assert_eq!(
        sampler
            .sample(true, Some("u_1"), || Ok(ready_sample()))
            .await,
        Some(ready_sample())
    );
}

#[tokio::test]
async fn a_failed_read_is_reported_through_its_kind() {
    let sampler = Sampler::new(1, Duration::from_secs(1), Duration::ZERO);
    assert_eq!(
        sampler
            .sample(true, Some("u_1"), || Err(SampleError::Inconsistent {
                detail: "test"
            }),)
            .await,
        None
    );
    assert_eq!(sampler.available_permits(), 1);
}

// ---- 告警限频 ----

#[test]
fn repeated_failures_of_one_kind_are_reported_once_per_interval() {
    let limiter = WarnLimiter::new(Duration::from_millis(150));
    assert!(limiter.allow(WarnKind::NotMounted));
    assert!(!limiter.allow(WarnKind::NotMounted), "within the interval");
    // 不同类别互不影响
    assert!(limiter.allow(WarnKind::Timeout));
    assert!(!limiter.allow(WarnKind::Timeout));
    std::thread::sleep(Duration::from_millis(200));
    assert!(limiter.allow(WarnKind::NotMounted), "after the interval");
}

#[test]
fn failure_kinds_map_to_distinct_slots() {
    let limiter = WarnLimiter::new(Duration::from_secs(60));
    for kind in [
        WarnKind::NotMounted,
        WarnKind::Read,
        WarnKind::Timeout,
        WarnKind::Task,
    ] {
        assert!(limiter.allow(kind), "{kind:?}");
    }
}

#[test]
fn sample_errors_report_the_kind_that_explains_them() {
    let io = SampleError::Io(io::Error::other("boom"));
    for (error, kind) in [
        (SampleError::NotMounted, WarnKind::NotMounted),
        (SampleError::NotDirectory, WarnKind::Read),
        (SampleError::Inconsistent { detail: "x" }, WarnKind::Read),
        #[cfg(not(unix))]
        (SampleError::Unsupported, WarnKind::Read),
        (io, WarnKind::Read),
    ] {
        assert!(error.kind() == kind, "{error:?}");
    }
}

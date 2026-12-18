use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::watch;

use super::*;

fn an_open_closing_signal() -> (watch::Sender<bool>, Closing) {
    Closing::channel()
}

/// 卡住直到测试放行的元数据读取。
type BlockingRead<T> = Box<dyn FnOnce(PathBuf) -> T + Send>;

/// 一个一直不返回的读取，直到测试放行。返回（读取函数，放行端，"被调用过"的标记）。
fn hanging_read<T, F>(
    make: F,
) -> (
    BlockingRead<T>,
    std::sync::mpsc::Sender<()>,
    Arc<AtomicBool>,
)
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let called = Arc::new(AtomicBool::new(false));
    let read = {
        let called = Arc::clone(&called);
        Box::new(move |_path: PathBuf| {
            called.store(true, Ordering::SeqCst);
            // 放行端还在就一直等；它放行（或者被丢掉）之后才返回。
            let _ = blocked.recv();
            make()
        })
    };
    (read, release, called)
}

/// 等到条件成立，最多 10 秒（后台任务和阻塞线程什么时候跑起来没有通知）。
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

/// 后台任务什么时候跑起来、跑完都没有通知：给它一点机会。
async fn settle() {
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

const BYTES: FilesystemBytes = FilesystemBytes {
    total: 300,
    used: 120,
    available: 170,
};

/// 这几个用例看的是全局的元数据名额，彼此要串行（`cargo test` 会把它们放在同一个
/// 进程里跑）。
static PERMIT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---- 换算 ----

#[test]
fn counts_scale_by_the_fragment_size_and_match_the_df_definitions() {
    let bytes = bytes_from_counts(100, 60, 55, 4096).unwrap();
    assert_eq!(bytes.total, 100 * 4096);
    assert_eq!(
        bytes.used,
        40 * 4096,
        "used is everything the filesystem counts as taken"
    );
    assert_eq!(
        bytes.available,
        55 * 4096,
        "available is what an ordinary user can still write, excluding reserved blocks"
    );
    assert_ne!(
        bytes.total - bytes.used,
        bytes.available,
        "the reserved blocks are the difference"
    );
}

#[test]
fn nonsense_counts_are_an_error_rather_than_a_number() {
    for (counts, because) in [
        ((100, 60, 55, 0), "fragment size is zero"),
        ((100, 101, 55, 4096), "more free blocks than blocks"),
        ((0, 0, 0, 4096), "no space at all"),
        ((u64::MAX, 1, 1, 2), "byte count overflows u64"),
        ((10, 1, u64::MAX, 4096), "available overflows u64"),
    ] {
        assert!(
            bytes_from_counts(counts.0, counts.1, counts.2, counts.3).is_err(),
            "{because}"
        );
    }
}

#[test]
fn each_way_of_not_getting_a_result_has_its_own_failure_message() {
    let closed = read_failure_message("/w/u_1", ReadFailure::Closed);
    let timed_out = read_failure_message("/w/u_1", ReadFailure::TimedOut);
    let not_observed = read_failure_message(
        "/w/u_1",
        ReadFailure::NotObserved("too many file-system reads are still running"),
    );
    assert!(closed.contains("shutting down"), "{closed}");
    assert!(
        timed_out.contains("did not return within the budget"),
        "{timed_out}"
    );
    assert!(
        not_observed.contains("was not observed: too many file-system reads"),
        "{not_observed}"
    );
    assert!(
        !closed.contains("/w/u_1"),
        "closing is not about one directory"
    );
    assert!(timed_out.contains("/w/u_1") && not_observed.contains("/w/u_1"));
}

// ---- 真实的文件系统 ----

#[cfg(unix)]
#[test]
fn a_real_directory_yields_the_same_numbers_as_df() {
    let root = TempDir::new().unwrap();
    let bytes = filesystem_bytes(root.path()).expect("a real directory has a filesystem");

    // `df -P`：1024 字节为单位的总量、已用、可用。
    let output = std::process::Command::new("df")
        .args(["-Pk", "--"])
        .arg(root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "df must succeed on a real directory"
    );
    let text = String::from_utf8(output.stdout).unwrap();
    let fields: Vec<&str> = text.lines().last().unwrap().split_whitespace().collect();
    assert!(fields.len() >= 4, "unexpected df output: {text}");
    let kib = |index: usize| fields[index].parse::<u64>().unwrap() * 1024;

    // 两次读取之间文件系统可能被别人写过：允许很小的相对差异。
    let close = |ours: u64, theirs: u64| ours.abs_diff(theirs) <= (theirs / 100).max(64 * 1024);
    assert!(
        close(bytes.total, kib(1)),
        "total {} vs df {}",
        bytes.total,
        kib(1)
    );
    assert!(
        close(bytes.available, kib(3)),
        "available {} vs df {}",
        bytes.available,
        kib(3)
    );
    // "已用 = 总量减空闲"与 Linux 上 df 的 Used 是同一个口径（生产只跑 Linux）。
    // macOS 的 APFS 不适用：同一个容器里的多个卷共用空闲空间，df 显示的是单个卷
    // 的已用，而 f_bfree 是整个容器的空闲，两者差着别的卷的占用。
    if cfg!(target_os = "linux") {
        assert!(
            close(bytes.used, kib(2)),
            "used {} vs df {}",
            bytes.used,
            kib(2)
        );
    } else {
        assert!(bytes.used <= bytes.total);
    }
}

#[tokio::test]
async fn a_missing_directory_has_no_usage() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let missing = root.path().join("never-created");
    let (_open, mut closing) = an_open_closing_signal();
    let sampled = sample_filesystem(
        &missing,
        &mut closing,
        tokio::time::Instant::now() + Duration::from_secs(2),
        |path| filesystem_bytes(&path),
    )
    .await;
    assert!(
        matches!(sampled, Ok(Err(_))),
        "a directory that does not exist cannot be sampled"
    );
    assert!(
        !missing.exists(),
        "sampling must never create the directory"
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_directory_reports_the_filesystem_it_points_to() {
    // 不再有"拒绝符号链接"这一步：报的是目录所在文件系统，跟过去才是对的。
    let root = TempDir::new().unwrap();
    let real = root.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let through_the_link = filesystem_bytes(&link).unwrap();
    let directly = filesystem_bytes(&real).unwrap();
    // 总量不变；已用和可用是实时的，两次读取之间会有很小的差别。
    assert_eq!(through_the_link.total, directly.total);
    assert!(through_the_link.used.abs_diff(directly.used) <= directly.total / 1000);
    assert!(through_the_link.available.abs_diff(directly.available) <= directly.total / 1000);
}

#[cfg(unix)]
#[test]
fn a_regular_file_where_the_workspace_should_be_is_not_a_workspace() {
    let root = TempDir::new().unwrap();
    let file = root.path().join("u_1");
    std::fs::write(&file, b"not a directory").unwrap();

    let error = filesystem_bytes(&file)
        .expect_err("a regular file has a filesystem, but it is not the workspace");

    assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory, "{error}");
}

/// 用户目录的位置上是个普通文件：`statvfs` 对它同样读得到所在文件系统的数，但那不是工作区，
/// 不能当成一次成功的采样交出去。
#[tokio::test]
async fn a_regular_file_in_place_of_the_user_directory_never_publishes_a_sample() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    std::fs::write(root.path().join("u_1"), b"not a directory").unwrap();
    let cache = cache_over(root.path(), Duration::from_secs(2));

    // 一次成功的采样几毫秒就发布；这里盯的时间远多于它。
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        assert_eq!(
            usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner).unwrap(),
            None,
            "a regular file must be an absent value, like a missing directory"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---- 读取卡住 ----

#[tokio::test]
async fn a_hanging_read_gives_up_at_its_deadline_and_keeps_its_permit() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let (read, release, called) = hanging_read(|| Ok(BYTES));
    let (_open, mut closing) = an_open_closing_signal();
    let started = Instant::now();
    let sampled = tokio::time::timeout(
        Duration::from_secs(10),
        sample_filesystem(
            root.path(),
            &mut closing,
            tokio::time::Instant::now() + Duration::from_millis(50),
            read,
        ),
    )
    .await
    .expect("a read that never returns must not hold the round forever");
    assert!(matches!(sampled, Err(ReadFailure::TimedOut)), "{sampled:?}");
    assert!(
        // 预算是 50 毫秒；外面那层保险是 10 秒。远小于 10 秒才说明是到点放弃的。
        started.elapsed() < Duration::from_secs(5),
        "the caller stops waiting at the deadline, not at the outer safety net"
    );
    assert!(called.load(Ordering::SeqCst));
    assert_eq!(
        FS_READ_PERMITS.available_permits(),
        MAX_CONCURRENT_FS_READS - 1,
        "the stuck read keeps its permit"
    );

    drop(release);
    assert!(
        until(|| FS_READ_PERMITS.available_permits() == MAX_CONCURRENT_FS_READS).await,
        "the permit comes back once the read actually returns"
    );
}

#[tokio::test]
async fn a_closing_signal_abandons_a_hanging_read() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let (read, release, called) = hanging_read(|| Ok(BYTES));
    let (sender, mut closing) = an_open_closing_signal();
    let directory = root.path().to_path_buf();
    let sampling = tokio::spawn(async move {
        sample_filesystem(
            &directory,
            &mut closing,
            tokio::time::Instant::now() + Duration::from_secs(60),
            read,
        )
        .await
    });
    assert!(
        until(|| called.load(Ordering::SeqCst)).await,
        "the read started"
    );

    sender.send_replace(true);
    let sampled = tokio::time::timeout(Duration::from_secs(10), sampling)
        .await
        .expect("closing ends the wait long before the 60 second deadline")
        .unwrap();
    assert!(matches!(sampled, Err(ReadFailure::Closed)), "{sampled:?}");
    assert_eq!(
        FS_READ_PERMITS.available_permits(),
        MAX_CONCURRENT_FS_READS - 1,
        "giving up the wait does not free the permit of a read that is still running"
    );

    drop(release);
    assert!(until(|| FS_READ_PERMITS.available_permits() == MAX_CONCURRENT_FS_READS).await);
}

#[tokio::test]
async fn stuck_file_system_reads_are_capped() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let mut releases = Vec::new();
    let mut calls = Vec::new();
    for _ in 0..MAX_CONCURRENT_FS_READS {
        let (read, release, called) = hanging_read(|| Ok(BYTES));
        releases.push(release);
        calls.push(called);
        let (keep_open, mut closing) = an_open_closing_signal();
        let path = root.path().to_path_buf();
        tokio::spawn(async move {
            let _keep_open = keep_open;
            sample_filesystem(
                &path,
                &mut closing,
                tokio::time::Instant::now() + Duration::from_secs(60),
                read,
            )
            .await
        });
    }
    assert!(
        until(|| {
            FS_READ_PERMITS.available_permits() == 0
                && calls.iter().all(|called| called.load(Ordering::SeqCst))
        })
        .await,
        "every permit is held by a read that has started and not returned"
    );

    // 名额用完：再来一次读取，它不会被启动，立刻得到"没观察到结果"。
    let (read, _release, called) = hanging_read(|| Ok(BYTES));
    let (_open, mut closing) = an_open_closing_signal();
    let skipped = tokio::time::timeout(
        Duration::from_secs(10),
        sample_filesystem(
            root.path(),
            &mut closing,
            tokio::time::Instant::now() + Duration::from_secs(60),
            read,
        ),
    )
    .await
    .expect("a read without a permit returns at once instead of waiting for the deadline");
    assert!(
        matches!(skipped, Err(ReadFailure::NotObserved(_))),
        "the caller learns that nobody even started the read: {skipped:?}"
    );
    tokio::task::yield_now().await;
    assert!(!called.load(Ordering::SeqCst), "the read was never started");

    for release in releases {
        drop(release);
    }
    assert!(
        until(|| FS_READ_PERMITS.available_permits() == MAX_CONCURRENT_FS_READS).await,
        "all permits come back once the reads return"
    );
}

// ---- 整轮：缓存 + 后台统计 ----

fn cache_over(root: &Path, budget: Duration) -> ObservationCache<WorkspaceFilesystemUsage> {
    Sampler {
        root: WorkspaceRoot::Given(root.to_path_buf()),
        budget,
    }
    .cache()
}

// ---- 用户目录从哪个根算起 ----

#[test]
fn the_user_directory_is_found_under_the_root_containers_are_created_with() {
    let deployed = |root: Option<&str>| WorkspaceRoot::Deployed(root.map(PathBuf::from));
    assert_eq!(
        deployed(Some("/app/alternate-computer-workspace")).container_dir("u_1"),
        Path::new("/app/alternate-computer-workspace/u_1")
    );
    assert_eq!(
        deployed(None).container_dir("u_1"),
        Path::new("/app/computer-project-workspace/u_1"),
        "without a configured root the built-in default is used"
    );
    assert_eq!(
        WorkspaceRoot::Given(PathBuf::from("/tmp/workspaces")).container_dir("u_1"),
        Path::new("/tmp/workspaces/u_1")
    );
}

#[test]
fn the_root_comes_from_the_computer_service_configuration() {
    let mut images = shared_types::create_default_multi_image_config();
    assert_eq!(
        computer_workspace_root(&images),
        Some(PathBuf::from(
            images
                .get_service_config(&ServiceType::ComputerAgentRunner)
                .expect("the default configuration has the computer service")
                .effective_workspace_resolution_path()
        ))
    );

    let mut computer = images
        .get_service_config(&ServiceType::ComputerAgentRunner)
        .cloned()
        .expect("the default configuration has the computer service");
    computer.workspace_resolution_path = Some("/app/alternate-computer-workspace".into());
    images.set_service_config(ServiceType::ComputerAgentRunner, computer);
    assert_eq!(
        computer_workspace_root(&images),
        Some(PathBuf::from("/app/alternate-computer-workspace"))
    );

    let without_computer = shared_types::MultiImageConfig {
        services: images
            .services
            .iter()
            .filter(|(key, _)| {
                key.as_str() != ServiceType::ComputerAgentRunner.container_family_key()
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        ..images
    };
    assert_eq!(computer_workspace_root(&without_computer), None);
}

/// 建容器用的工作区根配置在别处时，统计的也是那个位置（deploy-host 形态下容器路径还要
/// 换成宿主机路径，那条映射不在这条用例里）。
#[cfg(not(feature = "deploy-host"))]
#[tokio::test]
async fn the_deployed_root_decides_which_filesystem_is_reported() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("u_1")).unwrap();
    let cache = usage_cache(Some(root.path().to_path_buf()));

    assert_eq!(
        usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner).unwrap(),
        None
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner)
        .unwrap()
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "the sample taken under the configured root should be published"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn the_cache_fills_in_the_background_and_keeps_serving_the_result() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("u_1")).unwrap();
    let cache = cache_over(root.path(), Duration::from_secs(2));

    // 冷缓存：这一轮是空，后台去采样。
    assert_eq!(
        usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner).unwrap(),
        None
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let sample = loop {
        if let Some(sample) = usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner).unwrap() {
            break sample;
        }
        assert!(
            Instant::now() < deadline,
            "the background sample should be published"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(sample.total_bytes > 0);
    assert!(sample.used_bytes <= sample.total_bytes);
    assert!(
        sample.available_bytes <= sample.total_bytes - sample.used_bytes,
        "the three numbers come from one read of one filesystem"
    );
    assert!(sample.sampled_at <= Utc::now());

    // computer 族的另一种叫法指向同一个用户目录：读的是同一条缓存。
    assert_eq!(
        usage_for(&cache, "u_1", &ServiceType::ComputerNormalProject).unwrap(),
        Some(sample)
    );
    // 别的容器族不适用；标识符不合法是调用方的错误。
    assert_eq!(
        usage_for(&cache, "u_1", &ServiceType::WebAgentRunner).unwrap(),
        None
    );
    assert!(
        usage_for(&cache, "../etc", &ServiceType::ComputerAgentRunner).is_err(),
        "an invalid identifier is a caller bug"
    );
}

#[tokio::test]
async fn a_user_without_a_directory_is_an_absent_value_and_no_error_reaches_the_caller() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let cache = cache_over(root.path(), Duration::from_secs(2));
    assert_eq!(
        usage_for(&cache, "nobody", &ServiceType::ComputerAgentRunner).unwrap(),
        None
    );
    settle().await;
    assert_eq!(
        usage_for(&cache, "nobody", &ServiceType::ComputerAgentRunner).unwrap(),
        None,
        "a failed sample is an absent value, not an error on the resource endpoint"
    );
    assert!(!root.path().join("nobody").exists());
}

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::watch;

use super::*;

/// 很短的预算：测试里"卡住"的 `du` 不用真等 10 秒。
const QUICK: Duration = Duration::from_millis(400);

/// 在临时目录里放一个可执行的假 `du` 脚本，返回它的路径。
fn fake_du(body: &str) -> PathBuf {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("du");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // 临时目录不能在返回前被清理：把所有者交给一个全局的仓库，进程退出时再删。
    LEAKED.lock().unwrap().push(dir);
    path
}

static LEAKED: std::sync::Mutex<Vec<TempDir>> = std::sync::Mutex::new(Vec::new());

fn an_open_closing_signal() -> (watch::Sender<bool>, Closing) {
    Closing::channel()
}

/// 进程还在不在（僵尸也算在：没被回收的子进程会留在这个状态）。
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("kill -0 {pid}"))
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// 测试里的入口：和生产同一串步骤（确认目录形态、`du` 以及它的重试），预算从这里算起。
async fn run_du(
    directory: &Path,
    closing: &mut Closing,
    du_program: &str,
    budget: Duration,
) -> Result<u64, DuFailure> {
    measure_directory(
        directory,
        closing,
        du_program,
        tokio::time::Instant::now() + budget,
    )
    .await
}

/// 只跑一次 `du`，不重试。
async fn run_du_once(
    directory: &Path,
    closing: &mut Closing,
    du_program: &str,
    budget: Duration,
) -> Result<u64, DuFailure> {
    run_du_until(
        directory,
        closing,
        du_program,
        tokio::time::Instant::now() + budget,
    )
    .await
}

/// 假 `du`，并在 `dir` 里记下它被调用了几次。返回（脚本路径，计数文件路径）。
fn counting_du(dir: &Path, body: &str) -> (PathBuf, PathBuf) {
    let script = dir.join("du");
    let counter = dir.join("calls");
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho x >> '{}'\n{body}\n", counter.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, counter)
}

fn calls(counter: &Path) -> usize {
    std::fs::read_to_string(counter)
        .map(|log| log.lines().count())
        .unwrap_or(0)
}

/// 卡住直到测试放行的元数据读取。
type BlockingRead<T> = Box<dyn FnOnce(PathBuf) -> T + Send>;

/// 一个一直不返回的元数据读取，直到测试放行。返回（读取函数，放行端，"被调用过"的标记）。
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

/// 这几个用例看的是全局的元数据名额，彼此要串行（`cargo test` 会把它们放在同一个
/// 进程里跑）。
static PERMIT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---- 解析 ----

#[test]
fn the_byte_count_is_the_first_field_of_a_single_line() {
    for (output, expected) in [
        ("123456\t/some/dir\n", 123_456),
        ("0\t/dir\n", 0),
        ("4096 /dir with spaces\n", 4096),
        ("7", 7),
    ] {
        assert_eq!(
            parse_du_output(output.as_bytes()),
            Ok(expected),
            "{output:?}"
        );
    }
}

#[test]
fn output_that_is_not_one_byte_count_is_rejected() {
    for (output, because) in [
        ("", "nothing printed"),
        ("\n", "an empty line"),
        ("1\n2\n", "two lines"),
        ("abc\t/dir\n", "not a number"),
        ("-5\t/dir\n", "negative"),
        ("1.5\t/dir\n", "fractional"),
        ("18446744073709551616\t/dir\n", "does not fit u64"),
        ("\t/dir\n", "no count"),
    ] {
        assert!(
            parse_du_output(output.as_bytes()).is_err(),
            "{because}: {output:?}"
        );
    }
    assert!(parse_du_output(&[0xff, 0xfe]).is_err(), "not UTF-8");
}

// ---- 真实目录的形态检查 ----

#[tokio::test]
async fn a_missing_directory_is_reported_and_not_created() {
    let missing = TempDir::new().unwrap().path().join("never-created");
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du("echo 1");
    let error = run_du(&missing, &mut closing, &du.to_string_lossy(), QUICK)
        .await
        .expect_err("a missing directory cannot be measured");
    assert!(error.to_string().contains("cannot be inspected"), "{error}");
    assert!(
        !missing.exists(),
        "measuring must never create the directory"
    );
}

#[tokio::test]
async fn a_symlinked_workspace_is_rejected_before_du_runs() {
    let root = TempDir::new().unwrap();
    let real = root.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let marker = root.path().join("du-was-called");
    let du = fake_du(&format!("touch '{}'; echo 1", marker.display()));
    let (_open, mut closing) = an_open_closing_signal();
    let error = run_du(&link, &mut closing, &du.to_string_lossy(), QUICK)
        .await
        .expect_err("a symlinked workspace must be refused");
    assert!(error.to_string().contains("is a symbolic link"), "{error}");
    assert!(
        !marker.exists(),
        "du must not run for a symlinked workspace"
    );
}

#[tokio::test]
async fn a_regular_file_is_refused() {
    let root = TempDir::new().unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du("echo 1");
    let error = run_du(&file, &mut closing, &du.to_string_lossy(), QUICK)
        .await
        .expect_err("a file is not a workspace");
    assert!(error.to_string().contains("is not a directory"), "{error}");
}

#[tokio::test]
async fn a_du_that_cannot_be_started_is_reported() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let error = run_du(
        root.path(),
        &mut closing,
        root.path().join("no-such-du").to_str().unwrap(),
        QUICK,
    )
    .await
    .expect_err("a missing du program cannot measure anything");
    assert!(error.to_string().contains("start "), "{error}");
}

/// 目录的元数据读取卡住：到点就放弃，这一轮以失败结束，不会一直挂在 `du` 之前；
/// 那次读取自己占着的名额要等它真的返回才还回来。
#[tokio::test]
async fn a_hanging_directory_inspection_gives_up_at_the_deadline() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let (read, release, called) =
        hanging_read(|| Err::<std::fs::Metadata, _>(std::io::Error::other("released")));
    let (_open, mut closing) = an_open_closing_signal();
    let started = Instant::now();
    // 外面再包一层超时：形态检查要是不再受 deadline 约束，这里会以失败结束，而不是挂住。
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        check_directory_shape(
            root.path(),
            &mut closing,
            tokio::time::Instant::now() + QUICK,
            read,
        ),
    )
    .await
    .expect("an inspection that never returns must not hold the round forever")
    .expect_err("a round that cannot inspect the directory in time is a failed round");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the caller stops waiting at the deadline"
    );
    assert!(
        error.to_string().contains("could not be inspected in time"),
        "{error}"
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

/// 运行时关闭时不再等目录的元数据读取。
#[tokio::test]
async fn a_closing_signal_abandons_a_hanging_directory_inspection() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let (read, release, called) =
        hanging_read(|| Err::<std::fs::Metadata, _>(std::io::Error::other("released")));
    let (sender, mut closing) = an_open_closing_signal();
    let directory = root.path().to_path_buf();
    let inspecting = tokio::spawn(async move {
        check_directory_shape(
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
    let error = tokio::time::timeout(Duration::from_secs(10), inspecting)
        .await
        .expect("closing ends the wait long before the 60 second deadline")
        .unwrap()
        .expect_err("an abandoned inspection is a failed round");
    assert!(error.to_string().contains("shutting down"), "{error}");
    assert_eq!(
        FS_READ_PERMITS.available_permits(),
        MAX_CONCURRENT_FS_READS - 1,
        "giving up the wait does not free the permit of a read that is still running"
    );

    drop(release);
    assert!(until(|| FS_READ_PERMITS.available_permits() == MAX_CONCURRENT_FS_READS).await);
}

// ---- 假 du：各种进程行为 ----

#[tokio::test]
async fn a_well_behaved_du_yields_its_byte_count() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du("printf '123456\\t/some/dir\\n'");
    let measured = run_du(root.path(), &mut closing, &du.to_string_lossy(), QUICK).await;
    assert_eq!(
        measured.as_ref().ok().copied(),
        Some(123_456),
        "measuring failed: {:?}",
        measured.as_ref().err()
    );
}

#[tokio::test]
async fn a_non_zero_exit_discards_the_total_and_keeps_the_stderr_tail() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du("echo 99999; echo 'du: cannot read x: Permission denied' >&2; exit 1");
    let error = run_du(root.path(), &mut closing, &du.to_string_lossy(), QUICK)
        .await
        .expect_err("a failed du must not report a total");
    let message = error.to_string();
    assert!(message.contains("exited with"), "{message}");
    assert!(message.contains("Permission denied"), "{message}");
    assert!(
        !error.vanished_entries,
        "a permission failure is not worth an immediate retry"
    );
}

/// 工作区正在被增删文件时，`du` 走到某个条目它刚好没了：报"文件不存在"、以 1 退出。
/// coreutils 9.7 实测：根目录持续增删 300 个文件时 441 轮里 128 轮如此。总量照样
/// 作废（子目录被整体改名时它会漏算还在盘上的内容），但这次失败被标成"转瞬即逝"。
#[tokio::test]
async fn entries_vanishing_mid_walk_void_the_total_but_are_marked_transient() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du(
        "printf '123456\\t/some/dir\\n'\n\
         i=0\n\
         while [ $i -lt 50 ]; do echo \"du: cannot access '/w/.npm/$i': No such file or directory\" >&2; i=$((i+1)); done\n\
         exit 1",
    );
    let error = run_du_once(root.path(), &mut closing, &du.to_string_lossy(), QUICK)
        .await
        .expect_err("a non-zero exit voids the total, whatever its output says");
    assert!(error.to_string().contains("exited with"), "{error}");
    assert!(
        error.vanished_entries,
        "this failure is over as soon as the walk is tried again"
    );
}

/// 其它任何一种失败都是普通失败：作废，也不重试。
#[tokio::test]
async fn any_other_kind_of_failed_exit_is_ordinary_and_not_retried() {
    let root = TempDir::new().unwrap();
    let total = "printf '123456\\t/some/dir\\n'";
    let vanished = "echo \"du: cannot access '/w/.npm/1': No such file or directory\" >&2";
    for (index, (body, because)) in [
        (
            format!(
                "{total}; echo \"du: cannot read directory '/w/sub': Permission denied\" >&2; exit 1"
            ),
            "a subdirectory that cannot be read: its contents still occupy space",
        ),
        (
            format!(
                "{total}; {vanished}; echo \"du: cannot access '/w/a': Input/output error\" >&2; exit 1"
            ),
            "another system error next to vanished entries",
        ),
        (format!("{total}; exit 1"), "exit 1 without saying why"),
        (format!("{total}; {vanished}; exit 2"), "a usage error"),
    ]
    .into_iter()
    .enumerate()
    {
        // 每个用例一套自己的脚本和计数文件。
        let case = root.path().join(format!("case-{index}"));
        std::fs::create_dir(&case).unwrap();
        let (du, counter) = counting_du(&case, &body);
        let (_open, mut closing) = an_open_closing_signal();
        let error = run_du(root.path(), &mut closing, &du.to_string_lossy(), QUICK)
            .await
            .expect_err(because);
        assert!(
            error.to_string().contains("exited with"),
            "{because}: {error}"
        );
        assert!(!error.vanished_entries, "{because}");
        assert_eq!(
            calls(&counter),
            1,
            "{because}: an ordinary failure is not retried"
        );
    }
}

/// 归类看的是整段标准错误，不是留给日志的尾巴：第一行的权限错误早被后面的
/// "文件没了"冲出了尾巴，这次失败照样是普通的。
#[tokio::test]
async fn a_permission_error_buried_under_a_flood_of_vanished_entries_is_ordinary() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du(
        "echo \"du: cannot read directory '/w/sub': Permission denied\" >&2\n\
         i=0\n\
         while [ $i -lt 3000 ]; do echo \"du: cannot access '/w/f-$i': No such file or directory\" >&2; i=$((i+1)); done\n\
         printf '123456\\t/some/dir\\n'\n\
         exit 1",
    );
    let error = run_du_once(
        root.path(),
        &mut closing,
        &du.to_string_lossy(),
        Duration::from_secs(20),
    )
    .await
    .expect_err("a flood of vanished entries must not hide the permission error");
    assert!(error.to_string().contains("exited with"), "{error}");
    assert!(!error.vanished_entries);
}

/// 只有"文件没了"这一种诊断时，失败是转瞬即逝的，哪怕它刷了几千行。
#[tokio::test]
async fn a_flood_of_vanished_entries_alone_is_marked_transient() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du(
        "i=0\n\
         while [ $i -lt 3000 ]; do echo \"du: cannot access '/w/f-$i': No such file or directory\" >&2; i=$((i+1)); done\n\
         printf '123456\\t/some/dir\\n'\n\
         exit 1",
    );
    let error = run_du_once(
        root.path(),
        &mut closing,
        &du.to_string_lossy(),
        Duration::from_secs(20),
    )
    .await
    .expect_err("a non-zero exit voids the total");
    assert!(error.to_string().contains("exited with"), "{error}");
    assert!(error.vanished_entries);
}

// ---- 同一轮里的重试 ----

/// 第一次撞上"文件没了"：在同一轮、同一个预算里再跑一次，第二次成功就用它的总量。
#[tokio::test]
async fn a_vanished_entries_failure_is_retried_within_the_same_round() {
    let root = TempDir::new().unwrap();
    let state = root.path().join("state");
    let (du, counter) = counting_du(
        root.path(),
        &format!(
            "n=$(cat '{state}' 2>/dev/null || echo 0)\nn=$((n+1))\necho $n > '{state}'\n\
             if [ \"$n\" -lt 2 ]; then echo \"du: cannot access '/w/.npm/1': No such file or directory\" >&2; exit 1; fi\n\
             printf '123456\\t/some/dir\\n'",
            state = state.display()
        ),
    );
    let (_open, mut closing) = an_open_closing_signal();
    assert_eq!(
        run_du(root.path(), &mut closing, &du.to_string_lossy(), QUICK)
            .await
            .ok(),
        Some(123_456),
        "the second walk's total is used"
    );
    assert_eq!(calls(&counter), 2);
}

/// 一直撞上就只试到次数上限，然后按失败处理。
#[tokio::test]
async fn retries_stop_at_the_attempt_limit() {
    let root = TempDir::new().unwrap();
    let (du, counter) = counting_du(
        root.path(),
        "echo \"du: cannot access '/w/.npm/1': No such file or directory\" >&2\nexit 1",
    );
    let (_open, mut closing) = an_open_closing_signal();
    let error = run_du(root.path(), &mut closing, &du.to_string_lossy(), QUICK)
        .await
        .expect_err("a workspace that keeps changing under du is reported as a failed round");
    assert!(error.vanished_entries, "{error}");
    assert_eq!(
        calls(&counter),
        3,
        "three attempts in total, then the round gives up"
    );
}

/// 各次尝试分摊同一个 deadline：预算快用完时不再起新的一次，跑着的那次到点照样终止。
#[tokio::test]
async fn attempts_share_the_rounds_deadline() {
    let root = TempDir::new().unwrap();
    // 每次尝试先耗掉 250 毫秒再报"文件没了"。
    let (du, counter) = counting_du(
        root.path(),
        "sleep 0.25\necho \"du: cannot access '/w/.npm/1': No such file or directory\" >&2\nexit 1",
    );
    let (_open, mut closing) = an_open_closing_signal();
    let budget = Duration::from_millis(400);
    let started = Instant::now();
    let error = run_du(root.path(), &mut closing, &du.to_string_lossy(), budget)
        .await
        .expect_err("the budget runs out before a walk can succeed");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the caller stops waiting at the deadline"
    );
    assert!(
        error.to_string().contains("did not finish within"),
        "{error}"
    );
    assert!(
        !error.vanished_entries,
        "running out of budget is an ordinary failure"
    );
    assert_eq!(
        calls(&counter),
        2,
        "the second attempt is cut off by the deadline and no third one starts"
    );
}

#[test]
fn a_diagnostic_is_about_a_vanished_entry_only_when_that_is_its_reason() {
    let mut classifier = StderrClassifier::default();
    assert_eq!(classifier.kind, StderrKind::Empty);

    classifier.push(b"du: cannot access '/w/.npm/1': No such file or directory\n");
    assert_eq!(classifier.kind, StderrKind::OnlyVanished);
    // 目录整个没了：措辞不同，原因相同。
    classifier.push(b"du: cannot read directory '/w/gone': No such file or directory\n");
    assert_eq!(classifier.kind, StderrKind::OnlyVanished);

    // 一行分几次到达，最后没有换行：读到最后一个字节才下结论。
    classifier.push(b"du: cannot access '/w/a\\'");
    assert_eq!(classifier.kind, StderrKind::OnlyVanished);
    classifier.push(b"'b': No such file or directory");
    classifier.finish_line();
    assert_eq!(classifier.kind, StderrKind::OnlyVanished);

    classifier.push(b"du: cannot access '/w/c': Permission denied\n");
    assert_eq!(classifier.kind, StderrKind::Other);
}

#[test]
fn once_any_other_diagnostic_appears_the_stream_stays_other() {
    let mut classifier = StderrClassifier::default();
    classifier.push(b"du: cannot access '/w/c': Permission denied\n");
    classifier.push(b"du: cannot access '/w/d': No such file or directory\n");
    assert_eq!(classifier.kind, StderrKind::Other);
}

#[test]
fn blank_and_absurdly_long_lines_are_not_evidence_of_vanished_entries() {
    let mut classifier = StderrClassifier::default();
    classifier.push(b"\n\n\n");
    assert_eq!(
        classifier.kind,
        StderrKind::Empty,
        "blank lines say nothing"
    );

    let mut line = vec![b'x'; MAX_DIAGNOSTIC_LINE + 4096];
    line.extend_from_slice(b": No such file or directory\n");
    classifier.push(&line);
    assert_eq!(
        classifier.kind,
        StderrKind::Other,
        "a line too long to inspect is not trusted"
    );
}

#[tokio::test]
async fn a_hanging_du_is_killed_and_reaped_at_its_deadline() {
    let root = TempDir::new().unwrap();
    let pid_file = root.path().join("du.pid");
    let du = fake_du(&format!(
        "echo $$ > '{}'; exec sleep 60",
        pid_file.display()
    ));
    let (_open, mut closing) = an_open_closing_signal();
    let started = Instant::now();
    let error = run_du(root.path(), &mut closing, &du.to_string_lossy(), QUICK)
        .await
        .expect_err("a hanging du must not report a total");
    assert!(
        error.to_string().contains("did not finish within"),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the caller stops waiting at the deadline"
    );

    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        !process_exists(pid),
        "du (pid {pid}) must be terminated and reaped, not left behind"
    );
}

#[tokio::test]
async fn a_lot_of_stderr_is_drained_and_only_its_tail_is_kept() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    // 3000 行、每行 60 多字节：远超管道缓冲，不排空的话子进程会卡死在写上。
    let du = fake_du(
        "i=0\nwhile [ $i -lt 3000 ]; do echo \"du: cannot read 'dir/file-$i': Permission denied\" >&2; i=$((i+1)); done\necho 4096",
    );
    assert_eq!(
        run_du(
            root.path(),
            &mut closing,
            &du.to_string_lossy(),
            Duration::from_secs(20)
        )
        .await
        .ok(),
        Some(4096),
        "a chatty but successful du still reports its total"
    );
}

#[tokio::test]
async fn an_oversized_stdout_is_a_protocol_error_and_terminates_du() {
    let root = TempDir::new().unwrap();
    let pid_file = root.path().join("du.pid");
    let du = fake_du(&format!(
        "echo $$ > '{}'\nyes 1 | head -c 200000\nsleep 30",
        pid_file.display()
    ));
    let (_open, mut closing) = an_open_closing_signal();
    let error = run_du(
        root.path(),
        &mut closing,
        &du.to_string_lossy(),
        Duration::from_secs(20),
    )
    .await
    .expect_err("an oversized output is not a byte count");
    let message = error.to_string();
    assert!(
        message.contains("could not read its output")
            && message.contains("exceeded the size limit"),
        "an oversized output must be reported as such: {message}"
    );
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!process_exists(pid), "the runaway du must be terminated");
}

#[tokio::test]
async fn a_closing_signal_terminates_a_running_du() {
    let root = TempDir::new().unwrap();
    let pid_file = root.path().join("du.pid");
    let du = fake_du(&format!(
        "echo $$ > '{}'\nwhile [ ! -f '{}' ]; do sleep 0.02; done\nexec sleep 60",
        pid_file.display(),
        root.path().join("release").display()
    ));
    let (sender, mut closing) = an_open_closing_signal();
    let directory = root.path().to_path_buf();
    let program = du.to_string_lossy().into_owned();
    let run = tokio::spawn(async move {
        run_du(&directory, &mut closing, &program, Duration::from_secs(60)).await
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pid_file.exists() {
        assert!(Instant::now() < deadline, "du did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::write(root.path().join("release"), b"").unwrap();

    sender.send_replace(true);
    let error = run
        .await
        .unwrap()
        .expect_err("a closing runtime abandons the scan");
    assert!(error.to_string().contains("shutting down"), "{error}");
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        !process_exists(pid),
        "du must be terminated and reaped before the scan reports that it gave up"
    );
}

/// 持有 `du` 的任务 panic 展开：子进程不会变成没人管的孤儿——`Child` 被放掉时发终止
/// 请求，并由 tokio 回收。
#[tokio::test]
async fn a_panic_while_du_is_running_still_kills_and_reaps_it() {
    let root = TempDir::new().unwrap();
    let pid_file = root.path().join("du.pid");
    let du = fake_du(&format!(
        "echo $$ > '{}'; exec sleep 60",
        pid_file.display()
    ));
    let (child, stdout, stderr) = spawn_du(root.path(), &du.to_string_lossy()).expect("du starts");
    assert!(
        until(|| pid_file.exists()).await,
        "du started and recorded its pid"
    );
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(process_exists(pid));

    let owner = tokio::spawn(async move {
        let _owned = (child, stdout, stderr);
        panic!("the task that owns du panicked");
    });
    assert!(
        owner.await.expect_err("the task panics").is_panic(),
        "the panic is what drops du"
    );
    assert!(
        until(|| !process_exists(pid)).await,
        "du (pid {pid}) must be terminated and reaped when its owner panics"
    );
}

// ---- 可用空间 ----

#[cfg(unix)]
#[tokio::test]
async fn available_space_comes_from_the_filesystem_of_the_directory() {
    let root = TempDir::new().unwrap();
    let (_open, closing) = an_open_closing_signal();
    let bytes = sample_available_space(root.path(), closing)
        .await
        .expect("a real directory has a readable filesystem");
    assert!(bytes > 0);
}

#[tokio::test]
async fn available_space_is_absent_once_the_runtime_is_closing() {
    let root = TempDir::new().unwrap();
    let (sender, closing) = an_open_closing_signal();
    sender.send_replace(true);
    assert_eq!(sample_available_space(root.path(), closing).await, None);
}

#[cfg(unix)]
#[tokio::test]
async fn a_missing_directory_has_no_available_space() {
    let root = TempDir::new().unwrap();
    let (_open, closing) = an_open_closing_signal();
    assert_eq!(
        sample_available_space(&root.path().join("missing"), closing).await,
        None
    );
}

/// 可用空间的读取超时：这次没有可用空间，已用不受影响；那次读取自己占着的名额要等它
/// 真的返回才还回来——之后的轮次不会把它算成已经结束。
#[tokio::test]
async fn a_timed_out_available_space_read_keeps_its_permit_until_it_returns() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let (read, release, called) = hanging_read(|| Ok::<u64, std::io::Error>(42));
    let (_open, closing) = an_open_closing_signal();
    let budget = Duration::from_millis(50);
    let started = Instant::now();
    // 外面再包一层超时：读取要是不再受预算约束，这里会以失败结束，而不是挂住。
    let sampled = tokio::time::timeout(
        Duration::from_secs(10),
        sample_available_space_with(root.path(), closing, budget, read),
    )
    .await
    .expect("a read that never returns must not hold the round forever");
    assert_eq!(sampled, None);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the caller stops waiting at the budget"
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

/// 卡住的元数据读取有上限：名额用完之后新的读取直接跳过，不会越积越多。
#[tokio::test]
async fn stuck_file_system_reads_are_capped() {
    let _serial = PERMIT_TESTS.lock().await;
    let root = TempDir::new().unwrap();
    let mut releases = Vec::new();
    let mut reads = Vec::new();
    for _ in 0..MAX_CONCURRENT_FS_READS {
        let (read, release, called) = hanging_read(|| Ok::<(), std::io::Error>(()));
        releases.push(release);
        reads.push(called);
        let (keep_open, mut closing) = an_open_closing_signal();
        let path = root.path().to_path_buf();
        tokio::spawn(async move {
            let _keep_open = keep_open;
            bounded_fs_read(
                "test",
                &path,
                &mut closing,
                tokio::time::Instant::now() + Duration::from_secs(60),
                read,
            )
            .await
        });
    }
    assert!(
        until(|| FS_READ_PERMITS.available_permits() == 0
            && reads.iter().all(|called| called.load(Ordering::SeqCst)))
        .await,
        "every permit is held by a read that has started and not returned"
    );

    // 名额用完：再来一次读取，它不会被启动，立刻得到"没观察到结果"。
    let (read, _release, called) = hanging_read(|| Ok::<(), std::io::Error>(()));
    let (_open, mut closing) = an_open_closing_signal();
    let skipped = tokio::time::timeout(
        Duration::from_secs(10),
        bounded_fs_read(
            "test",
            root.path(),
            &mut closing,
            tokio::time::Instant::now() + Duration::from_secs(60),
            read,
        ),
    )
    .await
    .expect("a read without a permit returns at once instead of waiting for the deadline");
    assert!(skipped.is_none());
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

#[tokio::test]
async fn the_cache_fills_in_the_background_and_keeps_serving_the_result() {
    let root = TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("u_1")).unwrap();
    let du = fake_du("echo 4096");
    let cache = ScanSpec {
        workspace_root: Some(root.path().to_path_buf()),
        du_program: du.to_string_lossy().into_owned(),
        du_budget: QUICK,
    }
    .cache();

    // 冷缓存：这一轮是空，后台去统计。
    assert_eq!(
        disk_usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner).unwrap(),
        None
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let sample = loop {
        if let Some(sample) =
            disk_usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner).unwrap()
        {
            break sample;
        }
        assert!(
            Instant::now() < deadline,
            "the background scan should publish a sample"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(sample.used_bytes, 4096);
    assert!(
        sample.available_bytes.is_some(),
        "the host filesystem has a readable amount of free space"
    );

    // computer 族的另一种叫法指向同一个用户目录。
    assert_eq!(
        disk_usage_for(&cache, "u_1", &ServiceType::ComputerNormalProject).unwrap(),
        Some(sample.clone())
    );
    // 别的容器族不适用；标识符不合法是调用方的错误。
    assert_eq!(
        disk_usage_for(&cache, "u_1", &ServiceType::WebAgentRunner).unwrap(),
        None
    );
    assert!(
        disk_usage_for(&cache, "../etc", &ServiceType::ComputerAgentRunner).is_err(),
        "an invalid identifier is a caller bug"
    );
}

#[tokio::test]
async fn a_failing_scan_is_absent_and_does_not_leak_the_error_to_the_caller() {
    let root = TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("u_1")).unwrap();
    let du = fake_du("echo 'du: boom' >&2; exit 2");
    let cache = ScanSpec {
        workspace_root: Some(root.path().to_path_buf()),
        du_program: du.to_string_lossy().into_owned(),
        du_budget: QUICK,
    }
    .cache();
    assert_eq!(
        disk_usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner).unwrap(),
        None
    );
    // 让后台任务跑到失败。
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        disk_usage_for(&cache, "u_1", &ServiceType::ComputerAgentRunner).unwrap(),
        None,
        "a failed scan is an absent value, not an error on the resource endpoint"
    );
}

// ---- 真实的 GNU du：只在 Linux 上跑（macOS 自带的 du 没有 -B）----

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_real_du_matches_itself_and_counts_hard_links_once() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("user");
    std::fs::create_dir_all(workspace.join(".git").join("objects")).unwrap();
    std::fs::create_dir_all(workspace.join("node_modules").join("pkg")).unwrap();
    let block = vec![7_u8; 64 * 1024];
    std::fs::write(workspace.join("a.bin"), &block).unwrap();
    std::fs::write(workspace.join(".git").join("HEAD"), b"ref: refs/heads/main").unwrap();
    // 同一个 inode 的硬链接：只能算一次。
    std::fs::hard_link(workspace.join("a.bin"), workspace.join("b.bin")).unwrap();
    // 符号链接不跟随：只算链接本身。
    std::os::unix::fs::symlink("a.bin", workspace.join("link-to-a")).unwrap();
    // 稀疏文件：按实际占用的块算，不按逻辑大小。
    let sparse = workspace.join("sparse.bin");
    let file = std::fs::File::create(&sparse).unwrap();
    file.set_len(64 * 1024 * 1024).unwrap();
    drop(file);

    let (_open, mut closing) = an_open_closing_signal();
    let measured = run_du(&workspace, &mut closing, "du", Duration::from_secs(20))
        .await
        .unwrap();

    let reference = std::process::Command::new("du")
        .args(["-s", "-x", "-B1", "--"])
        .arg(&workspace)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(reference.status.success());
    assert_eq!(
        parse_du_output(&reference.stdout).unwrap(),
        measured,
        "measuring twice must agree"
    );

    // 硬链接只算一次、稀疏文件几乎不占：远小于"两份 64KiB + 64MiB 逻辑大小"。
    assert!(
        measured < 64 * 1024 * 1024,
        "hard links and sparse files must not be double counted: {measured} bytes"
    );
    // 隐藏目录确实算在内（至少有 .git/HEAD 的那一个块）。
    assert!(measured >= 4096, "at least one block: {measured}");
}

/// 真实的 GNU `du` 遇上正在被增删的工作区：会报"文件不存在"、以 1 退出。coreutils 9.7
/// 实测这个增删节奏下约三成的尝试如此。这里钉住三件事：这种失败被认成"转瞬即逝"
/// （同一轮里重试）；没有任何一次失败是别的原因；成功的总量不比安静时少。
///
/// 会不会撞上、撞上几次都看时序，所以次数只打印不断言——"哪些失败算转瞬即逝"这条
/// 规则本身由上面的假 `du` 用例钉住。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_real_du_under_concurrent_changes_only_fails_transiently_and_never_undercounts() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const BASE_FILES: usize = 2000;
    const SCRATCH_FILES: usize = 300;
    const ROUNDS: usize = 16;
    let block = vec![7_u8; 64 * 1024];

    let root = TempDir::new().unwrap();
    let workspace = root.path().join("user");
    std::fs::create_dir_all(&workspace).unwrap();
    for index in 0..BASE_FILES {
        std::fs::write(workspace.join(format!("base-{index}")), &block).unwrap();
    }

    // 另一个线程在工作区根目录里不停地写一批文件、再整批删掉，和 du 的遍历赛跑。
    let churning = Arc::new(AtomicBool::new(true));
    let finished_rounds = Arc::new(AtomicUsize::new(0));
    let churn = {
        let churning = Arc::clone(&churning);
        let finished_rounds = Arc::clone(&finished_rounds);
        let workspace = workspace.clone();
        std::thread::spawn(move || {
            while churning.load(Ordering::Relaxed) {
                for index in 0..SCRATCH_FILES {
                    std::fs::write(workspace.join(format!(".scratch-{index}")), b"x").unwrap();
                }
                for index in 0..SCRATCH_FILES {
                    std::fs::remove_file(workspace.join(format!(".scratch-{index}"))).unwrap();
                }
                finished_rounds.fetch_add(1, Ordering::Relaxed);
            }
        })
    };

    // 先让它完整跑一轮再开始：这批文件名第一次出现时目录自身会长出几个块，
    // 长完之后就不变了，基准和赛跑期间量的才是同一个目录。
    while finished_rounds.load(Ordering::Relaxed) < 1 {
        std::thread::sleep(Duration::from_millis(1));
    }

    let (_open, mut closing) = an_open_closing_signal();
    let budget = Duration::from_secs(20);
    let overall = Instant::now() + Duration::from_secs(120);
    let mut smallest = u64::MAX;

    // 先只看单次尝试：真实的 du 在这个节奏下到底会不会撞上"文件不存在"。
    let mut single_attempts = 0_u32;
    let mut single_attempts_that_hit_a_vanished_entry = 0_u32;
    for _ in 0..ROUNDS {
        if Instant::now() >= overall {
            break;
        }
        let deadline = tokio::time::Instant::now() + budget;
        single_attempts += 1;
        match run_du_until(&workspace, &mut closing, "du", deadline).await {
            Ok(measured) => smallest = smallest.min(measured),
            Err(failure) if failure.vanished_entries => {
                single_attempts_that_hit_a_vanished_entry += 1;
            }
            Err(failure) => {
                panic!("du failed for a reason other than vanished entries: {failure}")
            }
        }
    }

    // 再看整轮（带重试）：同样的节奏下，还有几轮把尝试次数用完、只好放弃。
    let mut rounds = 0_u32;
    let mut rounds_that_gave_up = 0_u32;
    for _ in 0..ROUNDS {
        if Instant::now() >= overall {
            break;
        }
        let deadline = tokio::time::Instant::now() + budget;
        match measure_directory(&workspace, &mut closing, "du", deadline).await {
            Ok(measured) => smallest = smallest.min(measured),
            Err(failure) if failure.vanished_entries => rounds_that_gave_up += 1,
            Err(failure) => {
                panic!("du failed for a reason other than vanished entries: {failure}")
            }
        }
        rounds += 1;
    }
    churning.store(false, Ordering::Relaxed);
    churn.join().unwrap();

    // 增删停了之后再量一次当基准：基准文件从头到尾没动过，所以赛跑期间每一次成功的
    // 总量都不该比它少（留出目录自身那几个块的余量）。
    let settled = measure_directory(
        &workspace,
        &mut closing,
        "du",
        tokio::time::Instant::now() + budget,
    )
    .await
    .expect("a quiet workspace is measured without trouble");
    assert!(rounds >= 2, "the scan must have run repeatedly: {rounds}");
    assert!(
        smallest + 64 * 1024 >= settled,
        "the base files are never removed: {smallest} bytes at the smallest, {settled} when quiet"
    );
    eprintln!(
        "single attempts: {single_attempts}, hit a vanished entry: {single_attempts_that_hit_a_vanished_entry}; rounds with retries: {rounds}, gave up: {rounds_that_gave_up}"
    );
}

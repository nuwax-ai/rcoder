use std::os::unix::fs::PermissionsExt;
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
}

/// 工作区正在被增删文件时，`du` 走到某个条目它刚好没了：报"文件不存在"、以 1
/// 退出，但总量照常给出。coreutils 9.7 实测：349 轮里 154 轮如此，每一轮都有总量。
#[tokio::test]
async fn entries_vanishing_mid_walk_do_not_void_the_total() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du(
        "printf '123456\\t/some/dir\\n'\n\
         i=0\n\
         while [ $i -lt 50 ]; do echo \"du: cannot access '/w/.npm/$i': No such file or directory\" >&2; i=$((i+1)); done\n\
         exit 1",
    );
    assert_eq!(
        run_du(root.path(), &mut closing, &du.to_string_lossy(), QUICK)
            .await
            .ok(),
        Some(123_456),
        "entries that disappeared during the walk are not a reason to throw the total away"
    );
}

#[tokio::test]
async fn any_other_kind_of_failed_exit_still_discards_the_total() {
    let root = TempDir::new().unwrap();
    let total = "printf '123456\\t/some/dir\\n'";
    let vanished = "echo \"du: cannot access '/w/.npm/1': No such file or directory\" >&2";
    for (body, because, expected) in [
        (
            format!(
                "{total}; echo \"du: cannot read directory '/w/sub': Permission denied\" >&2; exit 1"
            ),
            "a subdirectory that cannot be read: its contents still occupy space",
            "exited with",
        ),
        (
            format!(
                "{total}; {vanished}; echo \"du: cannot access '/w/a': Input/output error\" >&2; exit 1"
            ),
            "another system error next to vanished entries",
            "exited with",
        ),
        (
            format!("{total}; exit 1"),
            "exit 1 without saying why",
            "exited with",
        ),
        (
            format!("{total}; {vanished}; exit 2"),
            "a usage error",
            "exited with",
        ),
        (
            format!("{vanished}; exit 1"),
            "nothing on stdout: the workspace itself is gone",
            "nothing was printed",
        ),
    ] {
        let (_open, mut closing) = an_open_closing_signal();
        let du = fake_du(&body);
        let error = run_du(root.path(), &mut closing, &du.to_string_lossy(), QUICK)
            .await
            .expect_err(because);
        assert!(error.to_string().contains(expected), "{because}: {error}");
    }
}

/// 归类看的是整段标准错误，不是留给日志的尾巴：第一行的权限错误早被后面的
/// "文件没了"冲出了尾巴，这一轮照样作废。
#[tokio::test]
async fn a_permission_error_buried_under_a_flood_of_vanished_entries_still_voids_the_total() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du(
        "echo \"du: cannot read directory '/w/sub': Permission denied\" >&2\n\
         i=0\n\
         while [ $i -lt 3000 ]; do echo \"du: cannot access '/w/f-$i': No such file or directory\" >&2; i=$((i+1)); done\n\
         printf '123456\\t/some/dir\\n'\n\
         exit 1",
    );
    let error = run_du(
        root.path(),
        &mut closing,
        &du.to_string_lossy(),
        Duration::from_secs(20),
    )
    .await
    .expect_err("a flood of vanished entries must not hide the permission error");
    assert!(error.to_string().contains("exited with"), "{error}");
}

#[tokio::test]
async fn a_flood_of_vanished_entries_alone_keeps_the_total() {
    let root = TempDir::new().unwrap();
    let (_open, mut closing) = an_open_closing_signal();
    let du = fake_du(
        "i=0\n\
         while [ $i -lt 3000 ]; do echo \"du: cannot access '/w/f-$i': No such file or directory\" >&2; i=$((i+1)); done\n\
         printf '123456\\t/some/dir\\n'\n\
         exit 1",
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
        Some(123_456)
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

/// 真实的 GNU `du` 遇上正在被增删的工作区：会报"文件不存在"、以 1 退出，总量照常
/// 给出。统计不能因此作废——否则磁盘变化最剧烈的时候反而拿不到数。
///
/// coreutils 9.7 实测这个增删节奏下约三成的轮次如此（441 轮里 128 轮），所以
/// 这里只要还按失败处理，几乎必然在 5 秒内撞上一次。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_real_du_keeps_reporting_while_the_workspace_is_changing() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const BASE_FILES: usize = 2000;
    const SCRATCH_FILES: usize = 300;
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

    // 先让它完整跑一轮再开始计时：这批文件名第一次出现时目录自身会长出几个块，
    // 长完之后就不变了，基准和赛跑期间量的才是同一个目录。
    while finished_rounds.load(Ordering::Relaxed) < 1 {
        std::thread::sleep(Duration::from_millis(1));
    }

    let (_open, mut closing) = an_open_closing_signal();
    let budget = Duration::from_secs(20);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut rounds = 0_u32;
    let mut smallest = u64::MAX;
    while Instant::now() < deadline {
        let measured = run_du(&workspace, &mut closing, "du", budget)
            .await
            .expect("a concurrent create or delete must not void the scan");
        smallest = smallest.min(measured);
        rounds += 1;
    }
    churning.store(false, Ordering::Relaxed);
    churn.join().unwrap();

    // 增删停了之后再量一次当基准：基准文件从头到尾没动过，所以赛跑期间的每一轮
    // 都不该比它少（留出目录自身那几个块的余量）。
    let settled = run_du(&workspace, &mut closing, "du", budget)
        .await
        .expect("a quiet workspace is measured without trouble");
    assert!(rounds >= 2, "the scan must have run repeatedly: {rounds}");
    assert!(
        smallest + 64 * 1024 >= settled,
        "the base files are never removed: {smallest} bytes over {rounds} rounds, {settled} when quiet"
    );
}

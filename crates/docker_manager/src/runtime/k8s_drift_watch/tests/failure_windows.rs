use super::*;

fn pull_failure(uid: &str, name: &str) -> Pod {
    pod(serde_json::json!({
        "metadata": {"name": name, "uid": uid, "labels": {"rcoder.io/app-id": "9"}},
        "status": {"containerStatuses": [
            {"name": "app", "state": {"waiting": {"reason": "ImagePullBackOff"}}}
        ]}
    }))
}

fn running(uid: &str, name: &str) -> Pod {
    pod(serde_json::json!({
        "metadata": {"name": name, "uid": uid, "labels": {"rcoder.io/app-id": "9"}},
        "status": {"containerStatuses": [
            {"name": "app", "state": {"running": {"startedAt": "2026-01-01T00:00:00Z"}}}
        ]}
    }))
}

fn trigger(pod_name: &str) -> Option<Trigger> {
    Some(Trigger {
        app_id: "9".to_owned(),
        pod_name: pod_name.to_owned(),
    })
}

fn secs(n: u64) -> std::time::Duration {
    std::time::Duration::from_secs(n)
}

/// 复刻 31.45 上实测的事件序列（0.1.499，app rel499roll2）：旧 Pod 先开始拉取失败，
/// 40 秒后一次只改配置的滚动，新 Pod 按同一个镜像也失败；两个 Pod 的状态变化
/// 几乎同时发生、旧 Pod 的先到。窗口按 app 共用时，旧 Pod 每次被评估都会清掉
/// 窗口，新 Pod 永远凑不满 120 秒，这个 app 再也不会被对齐。
#[test]
fn the_current_revision_pod_matures_while_an_older_pod_keeps_being_evaluated() {
    let start = std::time::Instant::now();
    let at = |n| start + secs(n);
    let mut windows = FailureWindows::default();
    let window = secs(120);
    let older = pull_failure("uid-older", "older");
    let current = pull_failure("uid-current", "current");
    assert_eq!(
        windows.handle(watcher::Event::Apply(older.clone()), at(0), window),
        None
    );
    assert_eq!(
        windows.handle(watcher::Event::Apply(current.clone()), at(40), window),
        None
    );
    // 旧 Pod 先凑满：交出去评估（调用方按修订把它拒掉），它下一次失败事件从头计时。
    assert_eq!(
        windows.handle(watcher::Event::Apply(older.clone()), at(125), window),
        trigger("older")
    );
    assert_eq!(
        windows.handle(watcher::Event::Apply(older.clone()), at(135), window),
        None
    );
    // 新 Pod 按自己的起点满窗口，照样交得出去。
    assert_eq!(
        windows.handle(watcher::Event::Apply(current), at(160), window),
        trigger("current")
    );
}

#[test]
fn a_pod_triggers_once_per_matured_window_and_then_starts_over() {
    let start = std::time::Instant::now();
    let at = |n| start + secs(n);
    let mut windows = FailureWindows::default();
    let failing = pull_failure("uid-a", "a");
    assert_eq!(
        windows.handle(watcher::Event::Apply(failing.clone()), at(0), secs(120)),
        None
    );
    assert_eq!(
        windows.handle(watcher::Event::Apply(failing.clone()), at(119), secs(120)),
        None
    );
    assert_eq!(
        windows.handle(watcher::Event::Apply(failing.clone()), at(120), secs(120)),
        trigger("a")
    );
    // 交出去之后同一个 Pod 再失败要从头计时：第 121 秒重新开始，第 241 秒才再满窗口。
    assert_eq!(
        windows.handle(watcher::Event::Apply(failing.clone()), at(121), secs(120)),
        None
    );
    assert_eq!(
        windows.handle(watcher::Event::Apply(failing.clone()), at(240), secs(120)),
        None
    );
    assert_eq!(
        windows.handle(watcher::Event::Apply(failing), at(241), secs(120)),
        trigger("a")
    );
}

#[test]
fn a_pod_that_recovers_starts_over_when_it_fails_again() {
    let start = std::time::Instant::now();
    let at = |n| start + secs(n);
    let mut windows = FailureWindows::default();
    let window = secs(120);
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-a", "a")),
            at(0),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(running("uid-a", "a")),
            at(100),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-a", "a")),
            at(110),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-a", "a")),
            at(229),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-a", "a")),
            at(230),
            window
        ),
        trigger("a")
    );
}

#[test]
fn a_deleted_pod_is_forgotten_even_if_its_name_is_reused() {
    let start = std::time::Instant::now();
    let at = |n| start + secs(n);
    let mut windows = FailureWindows::default();
    let window = secs(120);
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-a", "a")),
            at(0),
            window
        ),
        None
    );
    assert_eq!(windows.started.len(), 1);
    assert_eq!(
        windows.handle(
            watcher::Event::Delete(pull_failure("uid-a", "a")),
            at(100),
            window
        ),
        None
    );
    assert!(
        windows.started.is_empty(),
        "被删掉的 Pod 不留下起点（它的 UID 不会再出现在事件里，只能在这里清）"
    );
    // 同名的新 Pod（UID 不同）在重新列举里出现：从这次列举开始计时，不继承旧 Pod 的起点。
    assert_eq!(
        windows.handle(
            watcher::Event::InitApply(pull_failure("uid-a2", "a")),
            at(110),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-a2", "a")),
            at(229),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-a2", "a")),
            at(230),
            window
        ),
        trigger("a")
    );
}

#[test]
fn a_relist_retires_pods_that_are_no_longer_listed() {
    let start = std::time::Instant::now();
    let at = |n| start + secs(n);
    let mut windows = FailureWindows::default();
    let window = secs(120);
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-gone", "gone")),
            at(0),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-kept", "kept")),
            at(30),
            window
        ),
        None
    );
    assert_eq!(windows.handle(watcher::Event::Init, at(60), window), None);
    assert_eq!(
        windows.handle(
            watcher::Event::InitApply(pull_failure("uid-kept", "kept")),
            at(60),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(watcher::Event::InitDone, at(60), window),
        None
    );
    // 列表里的 Pod 保住自己的起点（第 30 秒），第 150 秒凑满。
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-kept", "kept")),
            at(149),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-kept", "kept")),
            at(150),
            window
        ),
        trigger("kept")
    );
    // 列表外的 Pod 本该在第 120 秒凑满，但它的起点已经作废：再出现时从头计时。
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-gone", "gone")),
            at(160),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-gone", "gone")),
            at(279),
            window
        ),
        None
    );
    assert_eq!(
        windows.handle(
            watcher::Event::Apply(pull_failure("uid-gone", "gone")),
            at(280),
            window
        ),
        trigger("gone")
    );
}

/// 断连期间窗口不丢：重新列举拿到的是此刻的状态，早就满窗口的 Pod 直接交出去。
#[test]
fn a_relist_evaluates_a_pod_whose_window_has_already_matured() {
    let start = std::time::Instant::now();
    let at = |n| start + secs(n);
    let mut windows = FailureWindows::default();
    let failing = pull_failure("uid-a", "a");
    assert_eq!(
        windows.handle(watcher::Event::Apply(failing.clone()), at(0), secs(120)),
        None
    );
    assert_eq!(
        windows.handle(watcher::Event::Init, at(130), secs(120)),
        None
    );
    assert_eq!(
        windows.handle(watcher::Event::InitApply(failing), at(130), secs(120)),
        trigger("a")
    );
}

#[test]
fn pods_outside_the_managed_apps_are_not_tracked() {
    let start = std::time::Instant::now();
    let window = secs(120);
    let mut windows = FailureWindows::default();
    let mut unlabeled = pull_failure("uid-a", "a");
    unlabeled.metadata.labels = None;
    assert_eq!(
        windows.handle(watcher::Event::Apply(unlabeled.clone()), start, window),
        None
    );
    assert!(windows.started.is_empty());
    let mut uidless = pull_failure("uid-a", "a");
    uidless.metadata.uid = None;
    assert_eq!(
        windows.handle(watcher::Event::Apply(uidless), start, window),
        None
    );
    assert!(windows.started.is_empty());
    // 受管的 Pod 先记下起点，标签被摘掉后这条起点也不再留。
    let labeled = pull_failure("uid-b", "b");
    assert_eq!(
        windows.handle(watcher::Event::Apply(labeled.clone()), start, window),
        None
    );
    assert_eq!(windows.started.len(), 1);
    let mut b_unlabeled = labeled;
    b_unlabeled.metadata.labels = None;
    assert_eq!(
        windows.handle(watcher::Event::Apply(b_unlabeled), start + secs(5), window),
        None
    );
    assert!(windows.started.is_empty());
}

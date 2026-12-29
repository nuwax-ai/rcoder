//! 入口就绪等待（[`wait_entry_ready`]）的重试规则：只有可能自愈的失败才重试，
//! 对端明确拒绝和请求构造失败原样返回。
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use super::wait_entry_ready;
use crate::{
    CommandOutcome, ERR_CONTAINER_EXEC_FAILED, ERR_INTERNAL_SERVER_ERROR,
    ERR_RUNTIME_CONFIGURATION, ERR_RUNTIME_TIMEOUT, ERR_RUNTIME_UNAVAILABLE, ERR_VALIDATION,
    PgCommand, PgCommandDiagnostic, PgCommandError, PgCommandEvidence, PgCommandMode,
    PgCommandRunner,
};

/// 入口等待的某一轮派发得到的结果。
#[derive(Debug, Clone, Copy)]
enum Step {
    /// 探测成功：PostgreSQL 已就绪。
    Ready,
    /// 探测正常返回但容器侧等满了上限：退出码非 0。
    NotReady,
    /// 连接被拒：入口还没监听，命令没派发出去。
    Refused,
    /// 连接超时：地址可路由但没人应答，命令没派发出去。
    ConnectTimeout,
    /// 连接建立了但传输失败（连接重置、响应不完整）：结果未知。
    TransportFailure,
    /// 入口接受连接后迟迟不回应，到了命令超时：结果未知。
    TransportTimeout,
    /// 容器侧回了带诊断的失败信封（执行器故障等）：结果未知。
    PeerFailure,
    /// 请求没构造出来（基址、头部非法）：不会自愈。
    ConstructionError,
    /// 对端以 4xx 明确拒绝（老镜像没有这条路由）：命令没执行。
    DefinitiveRejection,
    /// 对端以输入校验失败的信封明确拒绝，带诊断：命令没执行。
    ValidationRejection,
    /// 这一轮探测自己先耗掉一段时间，然后连接被拒。
    SlowRefused(Duration),
}

/// 入口还没接住探测的失败：都会自愈，要重试。
const RETRIED: [Step; 5] = [
    Step::Refused,
    Step::ConnectTimeout,
    Step::TransportFailure,
    Step::TransportTimeout,
    Step::PeerFailure,
];

/// 不可能自愈的失败：原样返回。
const RETURNED: [Step; 3] = [
    Step::ConstructionError,
    Step::DefinitiveRejection,
    Step::ValidationRejection,
];

fn ready() -> CommandOutcome {
    CommandOutcome {
        exit_code: 0,
        stdout: String::new(),
        stderr: String::new(),
    }
}

/// `CommandOutcome` 不能整体比较：探测成功时退出码为 0、没有输出。
fn assert_ready(outcome: &CommandOutcome, step: &str) {
    assert_eq!(outcome.exit_code, 0, "{step}");
    assert!(
        outcome.stdout.is_empty() && outcome.stderr.is_empty(),
        "{step}"
    );
}

fn refused() -> PgCommandError {
    PgCommandError::new(
        ERR_RUNTIME_UNAVAILABLE,
        "PostgreSQL command was not dispatched",
        PgCommandEvidence::NotDispatched,
    )
}

fn not_dispatched(code: &'static str) -> PgCommandError {
    PgCommandError::new(
        code,
        "PostgreSQL command was not dispatched",
        PgCommandEvidence::NotDispatched,
    )
}

fn rejected() -> PgCommandError {
    PgCommandError::new(
        ERR_CONTAINER_EXEC_FAILED,
        "PostgreSQL command rejected",
        PgCommandEvidence::DefinitivelyRejected,
    )
}

/// 容器侧的失败信封：结果未知，带容器给出的诊断。
fn peer_failure() -> PgCommandError {
    PgCommandError::new(
        ERR_CONTAINER_EXEC_FAILED,
        "PostgreSQL command rejected",
        PgCommandEvidence::OutcomeUnknown,
    )
    .with_diagnostic(PgCommandDiagnostic {
        code: ERR_INTERNAL_SERVER_ERROR.to_owned(),
        operation_id: None,
        blocker: None,
        error_detail: None,
    })
}

/// 某一轮的结果。
fn outcome_for(step: Step) -> Result<CommandOutcome, PgCommandError> {
    match step {
        Step::Ready => Ok(ready()),
        Step::NotReady => Ok(CommandOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "PostgreSQL is not ready".to_owned(),
        }),
        Step::Refused | Step::SlowRefused(_) => Err(refused()),
        Step::ConnectTimeout => Err(not_dispatched(ERR_RUNTIME_TIMEOUT)),
        Step::TransportFailure => Err(PgCommandError::transport(
            PgCommandMode::ReadOnly,
            ERR_RUNTIME_UNAVAILABLE,
            "PostgreSQL command transport failed",
        )),
        Step::TransportTimeout => Err(PgCommandError::transport(
            PgCommandMode::ReadOnly,
            ERR_RUNTIME_TIMEOUT,
            "PostgreSQL command response body exceeded the request deadline",
        )),
        Step::PeerFailure => Err(peer_failure()),
        Step::ConstructionError => Err(not_dispatched(ERR_RUNTIME_CONFIGURATION)),
        Step::DefinitiveRejection => Err(rejected()),
        Step::ValidationRejection => Err(rejected().with_diagnostic(PgCommandDiagnostic {
            code: ERR_VALIDATION.to_owned(),
            operation_id: None,
            blocker: None,
            error_detail: None,
        })),
    }
}

/// 按脚本派发探测的替身；脚本按执行顺序写，每轮用掉一项，多用即 panic。
struct Scripted {
    steps: Mutex<std::collections::VecDeque<Step>>,
    calls: AtomicUsize,
    probe_timeout: Mutex<Option<usize>>,
}

impl Scripted {
    fn new(steps: &[Step]) -> Self {
        Self {
            steps: Mutex::new(steps.iter().copied().collect()),
            calls: AtomicUsize::new(0),
            probe_timeout: Mutex::new(None),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn probe_timeout(&self) -> Option<usize> {
        *self.probe_timeout.lock().expect("probe timeout")
    }

    fn next_step(&self) -> Step {
        self.steps
            .lock()
            .expect("script")
            .pop_front()
            .expect("no further attempt is allowed")
    }
}

#[async_trait]
impl PgCommandRunner for Scripted {
    async fn run(&self, _: &str, _: PgCommandMode) -> Result<CommandOutcome, PgCommandError> {
        panic!("the entry wait only dispatches the typed readiness probe");
    }

    async fn run_pg(&self, command: &PgCommand) -> Result<CommandOutcome, PgCommandError> {
        let PgCommand::WaitReady { timeout_secs } = command else {
            panic!("only the readiness probe belongs to the entry wait: {command:?}");
        };
        *self.probe_timeout.lock().expect("probe timeout") = Some(*timeout_secs);
        self.calls.fetch_add(1, Ordering::SeqCst);
        let step = self.next_step();
        if let Step::SlowRefused(delay) = step {
            tokio::time::sleep(delay).await;
        }
        outcome_for(step)
    }
}

/// 入口晚于容器 Running 才监听：连接被拒或连接超时后按间隔重试，直到入口接住就绪探测。
#[tokio::test(start_paused = true)]
async fn refused_and_timed_out_connections_are_retried_until_the_entry_listens() {
    for step in [Step::Refused, Step::ConnectTimeout] {
        let runner = Scripted::new(&[step, step, Step::Ready]);
        let started = tokio::time::Instant::now();
        let wait = wait_entry_ready(&runner, started + Duration::from_secs(10))
            .await
            .expect("the entry answers once it listens");
        assert_ready(&wait, "{step:?}");
        assert_eq!(runner.calls(), 3, "{step:?}");
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(2),
            "{step:?}: each retry must wait one second"
        );
    }
}

/// 宿主机形态下 docker-proxy 先接受连接、容器进程还没监听：拿到的是传输失败、超时，或
/// 容器侧的失败信封，而不是连接被拒——同样要重试到入口接住。
#[tokio::test(start_paused = true)]
async fn transport_failures_are_retried_until_the_entry_listens() {
    for step in [
        Step::TransportFailure,
        Step::TransportTimeout,
        Step::PeerFailure,
    ] {
        let runner = Scripted::new(&[step, Step::Ready]);
        let wait = wait_entry_ready(
            &runner,
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await
        .expect("a transport failure heals once the entry listens");
        assert_ready(&wait, "{step:?}");
        assert_eq!(runner.calls(), 2, "{step:?}");
    }
}

/// 一直失败：到预算为止——刚好够再等一轮时也等——带出最后一次的错误（连同信封里的
/// 诊断），不无限重试。
#[tokio::test(start_paused = true)]
async fn retries_stop_at_the_entry_deadline() {
    for step in RETRIED {
        let runner = Scripted::new(&[step; 3]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let error = wait_entry_ready(&runner, deadline)
            .await
            .expect_err("an entry that never answers must fail");
        assert_eq!(
            error,
            outcome_for(step).expect_err("a retried step fails"),
            "{step:?}"
        );
        assert_eq!(
            runner.calls(),
            3,
            "{step:?}: a retry starts when exactly one delay is left"
        );
    }
}

/// 不可能自愈的失败原样返回、不重试：请求构造失败；对端明确拒绝（4xx，或带诊断的输入
/// 校验失败信封）。
#[tokio::test(start_paused = true)]
async fn definitive_rejections_and_construction_errors_are_returned_immediately() {
    for step in RETURNED {
        let runner = Scripted::new(&[step]);
        let started = tokio::time::Instant::now();
        let error = wait_entry_ready(&runner, started + Duration::from_secs(10))
            .await
            .expect_err("not retried");
        assert_eq!(
            error,
            outcome_for(step).expect_err("an unhealing step fails"),
            "{step:?}"
        );
        assert_eq!(runner.calls(), 1, "{step:?}");
        assert!(
            started.elapsed().is_zero(),
            "{step:?}: the paused clock did not advance"
        );
    }
}

/// 预算不够再等一轮时不睡、不重试；入口和 PostgreSQL 一开始就绪时只探测一次。
#[tokio::test(start_paused = true)]
async fn a_deadline_shorter_than_one_retry_does_not_sleep() {
    let runner = Scripted::new(&[Step::Refused]);
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(999);
    assert_eq!(
        wait_entry_ready(&runner, deadline)
            .await
            .expect_err("not retried"),
        refused()
    );
    assert_eq!(runner.calls(), 1);
    assert!(
        started.elapsed().is_zero(),
        "the paused clock did not advance: no retry delay was consumed"
    );

    let runner = Scripted::new(&[Step::Ready]);
    assert!(
        wait_entry_ready(&runner, started + Duration::from_secs(10))
            .await
            .is_ok()
    );
    assert_eq!(runner.calls(), 1);
}

/// 容器侧等满上限 PostgreSQL 仍未就绪：探测本身正常返回、退出码非 0，原样交回调用方，
/// 不重试。
#[tokio::test(start_paused = true)]
async fn a_container_side_not_ready_is_returned_as_is() {
    let runner = Scripted::new(&[Step::NotReady]);
    let started = tokio::time::Instant::now();
    let wait = wait_entry_ready(&runner, started + Duration::from_secs(10))
        .await
        .expect("the probe itself completes");
    assert_eq!(
        wait.exit_code, 1,
        "the container-side verdict is passed through"
    );
    assert_eq!(wait.stderr, "PostgreSQL is not ready");
    assert_eq!(runner.calls(), 1);
    assert!(started.elapsed().is_zero());
}

/// 就绪探测自带容器内的等待上限，它要留在调用方单条命令的 HTTP 超时之内：改这个数
/// 得连同调用方的命令超时一起看。
#[tokio::test(start_paused = true)]
async fn the_probe_carries_the_container_side_wait_bound() {
    let runner = Scripted::new(&[Step::Ready]);
    assert!(
        wait_entry_ready(
            &runner,
            tokio::time::Instant::now() + Duration::from_secs(10)
        )
        .await
        .is_ok()
    );
    assert_eq!(runner.probe_timeout(), Some(60));
}

/// 一轮探测自己花掉的时间也算预算；预算用完后，已经在跑的那一轮照常跑完，只是不再开
/// 下一轮。
#[tokio::test(start_paused = true)]
async fn time_spent_inside_an_attempt_counts_against_the_budget() {
    let runner = Scripted::new(&[
        Step::Refused,
        Step::SlowRefused(Duration::from_millis(2_500)),
    ]);
    let started = tokio::time::Instant::now();
    let error = wait_entry_ready(&runner, started + Duration::from_secs(3))
        .await
        .expect_err("the budget is spent inside the second attempt");
    assert_eq!(error, refused());
    assert_eq!(runner.calls(), 2);
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(3_500),
        "the attempt that crossed the deadline still runs to its end"
    );
}

// ---------------------------------------------------------------------------
// "入口没有这条路由"的判定：老镜像不支持 pg-command 时，上层要能和"PG 未就绪"区分开。
// ---------------------------------------------------------------------------

fn wait_ready() -> PgCommand {
    PgCommand::WaitReady { timeout_secs: 1 }
}

fn run_sql_file() -> PgCommand {
    PgCommand::RunSqlFile {
        app_id: "app".to_owned(),
        path: "database/001.sql".to_owned(),
    }
}

#[test]
fn an_explicit_404_or_405_marks_the_route_as_missing_for_any_command() {
    for status in [404, 405] {
        assert!(
            super::route_missing(status, true, &wait_ready()),
            "{status}"
        );
        assert!(
            super::route_missing(status, true, &run_sql_file()),
            "{status}"
        );
    }
}

#[test]
fn other_client_errors_do_not_mean_a_missing_route() {
    // 401/403 是凭据问题，408/499 是超时：都不是"入口不认识这条路由"
    for status in [400, 401, 403, 408, 409, 413, 422, 499] {
        assert!(
            !super::route_missing(status, true, &wait_ready()),
            "{status}"
        );
        assert!(
            !super::route_missing(status, true, &run_sql_file()),
            "{status}"
        );
    }
}

#[test]
fn only_the_readiness_probe_treats_a_validation_envelope_as_a_missing_route() {
    // 就绪探测永远合法：它被当作无效输入拒绝，只能是入口不认识这条路由
    assert!(super::route_missing(200, true, &wait_ready()));
    // 其它命令的校验失败是调用方的问题
    assert!(!super::route_missing(200, true, &run_sql_file()));
    // 没有被明确拒绝的 2xx（执行器故障等）是结果未知，不是路由缺失
    assert!(!super::route_missing(200, false, &wait_ready()));
    assert!(!super::route_missing(500, true, &wait_ready()));
}

#[test]
fn unsupported_pg_channel_reports_only_a_missing_route() {
    let rejected = || {
        PgCommandError::new(
            ERR_CONTAINER_EXEC_FAILED,
            "PostgreSQL command rejected: HTTP 404 Not Found",
            PgCommandEvidence::DefinitivelyRejected,
        )
    };
    let failure =
        super::unsupported_pg_channel(&rejected().with_route_missing(), "database_readiness")
            .expect("a missing route is reported");
    assert_eq!(failure.code.as_ref(), crate::ERR_PROTOCOL_UNSUPPORTED);
    assert_eq!(failure.cause_code.as_ref(), crate::ERR_PROTOCOL_UNSUPPORTED);
    assert_eq!(failure.stage.as_ref(), "database_readiness");
    assert!(!failure.retryable);
    assert!(
        failure
            .message
            .contains("upgrade the application runtime image"),
        "{}",
        failure.message
    );
    assert!(super::unsupported_pg_channel(&rejected(), "database_readiness").is_none());
}

/// 写命令协议：绝对期限/command-id/实例身份进入请求，能力与回执可解析。
#[tokio::test]
async fn tracked_write_protocol_sends_identity_and_reads_receipts() {
    use crate::FileServerRequestCredentials;
    use crate::pg_command::{
        PgCommandCapabilities, PgCommandReceipt, PgCommandReceiptState, PgCommandTracking,
    };
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use std::sync::Arc;

    let captured = Arc::new(Mutex::new(Value::Null));
    let captured_for_route = captured.clone();
    let app = Router::new()
        .route(
            "/api/v1/userapp/pg-command",
            post(move |Json(body): Json<Value>| {
                let captured = captured_for_route.clone();
                async move {
                    *captured.lock().unwrap() = body;
                    Json(json!({
                        "success": true,
                        "code": "0000",
                        "data": {"exit_code": 0, "stdout": "", "stderr": ""}
                    }))
                }
            }),
        )
        .route(
            "/api/v1/userapp/pg-command/instance",
            get(|| async {
                Json(json!({
                    "success": true,
                    "code": "0000",
                    "data": {"instance_id": "instance-a", "protocol_version": 2}
                }))
            }),
        )
        .route(
            "/api/v1/userapp/pg-command/receipt/{command_id}",
            get(|| async {
                Json(json!({
                    "success": true,
                    "code": "0000",
                    "data": {
                        "command_id": "cmd-1",
                        "instance_id": "instance-a",
                        "state": "succeeded",
                        "started_at_unix_ms": 1,
                        "finished_at_unix_ms": 2,
                        "exit_code": 0,
                        "stderr": null
                    }
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let channel = crate::PgHttpChannel {
        client: &reqwest::Client::new(),
        base: &base,
        app_id: "app",
        credentials: &FileServerRequestCredentials::default(),
        command_timeout: Duration::from_secs(30),
    };
    let tracking = PgCommandTracking {
        command_id: "cmd-1".into(),
        deadline_unix_ms: 123_456,
        instance_id: "instance-a".into(),
    };
    let outcome = channel
        .dispatch_tracked(&PgCommand::CurrentDatabase, &tracking)
        .await
        .unwrap();
    assert_eq!(outcome.exit_code, 0);
    let body = captured.lock().unwrap().clone();
    assert_eq!(body["command_id"], "cmd-1");
    assert_eq!(body["deadline_unix_ms"], 123_456);
    assert_eq!(body["instance_id"], "instance-a");

    let capabilities: PgCommandCapabilities = channel.capabilities().await.unwrap();
    assert_eq!(capabilities.instance_id, "instance-a");
    assert_eq!(capabilities.protocol_version, 2);
    let receipt: Option<PgCommandReceipt> = channel.receipt("cmd-1").await.unwrap();
    let receipt = receipt.unwrap();
    assert_eq!(receipt.state, PgCommandReceiptState::Succeeded);
    assert_eq!(receipt.instance_id, "instance-a");
    server.abort();
}

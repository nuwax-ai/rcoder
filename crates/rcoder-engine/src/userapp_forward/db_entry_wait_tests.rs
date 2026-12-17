//! PG 命令通道的入口就绪等待（[`super::db::wait_entry_ready`]）：只有"连接未
//! 建立、命令未派发"才重试，其余结果原样返回。
use async_trait::async_trait;

use super::db::wait_entry_ready;
use shared_types::{
    CommandOutcome, PgCommand, PgCommandError, PgCommandEvidence, PgCommandMode, PgCommandRunner,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
enum Step {
    Refused,
    Ready,
    ConstructionError,
    DispatchedFailure,
}

struct Scripted {
    steps: Mutex<Vec<Step>>,
    calls: AtomicUsize,
}

impl Scripted {
    fn new(steps: &[Step]) -> Self {
        Self {
            steps: Mutex::new(steps.to_vec()),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl PgCommandRunner for Scripted {
    async fn run(&self, _: &str, _: PgCommandMode) -> Result<CommandOutcome, PgCommandError> {
        panic!("typed commands must not be rendered as shell text")
    }

    async fn run_pg(&self, command: &PgCommand) -> Result<CommandOutcome, PgCommandError> {
        assert!(
            matches!(command, PgCommand::WaitReady { .. }),
            "only the readiness probe belongs to the entry wait"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        let step = self
            .steps
            .lock()
            .expect("script")
            .pop()
            .expect("no further attempt is allowed");
        match step {
            Step::Ready => Ok(CommandOutcome {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }),
            Step::Refused => Err(PgCommandError::new(
                shared_types::ERR_RUNTIME_UNAVAILABLE,
                "PostgreSQL command was not dispatched",
                PgCommandEvidence::NotDispatched,
            )),
            Step::ConstructionError => Err(PgCommandError::new(
                shared_types::ERR_RUNTIME_CONFIGURATION,
                "PostgreSQL command was not dispatched",
                PgCommandEvidence::NotDispatched,
            )),
            Step::DispatchedFailure => Err(PgCommandError::new(
                shared_types::ERR_CONTAINER_EXEC_FAILED,
                "PostgreSQL command rejected",
                PgCommandEvidence::OutcomeUnknown,
            )),
        }
    }
}

/// 入口晚于容器 Running 才监听：被拒后按间隔重试，直到入口接住就绪探测。
#[tokio::test(start_paused = true)]
async fn refused_connections_are_retried_until_the_entry_listens() {
    let runner = Scripted::new(&[Step::Ready, Step::Refused, Step::Refused]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let wait = wait_entry_ready(&runner, deadline, DELAY)
        .await
        .expect("the entry answers once it listens");
    assert_eq!(wait.exit_code, 0);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
}

/// 一直连不上：到预算为止，带出最后一次未派发的错误，不无限重试。
#[tokio::test(start_paused = true)]
async fn retries_stop_at_the_entry_deadline() {
    let runner = Scripted::new(&[Step::Refused; 3]);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2_500);
    let error = wait_entry_ready(&runner, deadline, DELAY)
        .await
        .expect_err("an entry that never listens must fail");
    assert_eq!(error.code, shared_types::ERR_RUNTIME_UNAVAILABLE);
    assert_eq!(error.evidence, PgCommandEvidence::NotDispatched);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
}

/// 不重试的两类：请求构造错误不会自愈；已派发的结果可能是写操作。
#[tokio::test(start_paused = true)]
async fn construction_errors_and_dispatched_failures_are_returned_immediately() {
    for (step, code, evidence) in [
        (
            Step::ConstructionError,
            shared_types::ERR_RUNTIME_CONFIGURATION,
            PgCommandEvidence::NotDispatched,
        ),
        (
            Step::DispatchedFailure,
            shared_types::ERR_CONTAINER_EXEC_FAILED,
            PgCommandEvidence::OutcomeUnknown,
        ),
    ] {
        let runner = Scripted::new(&[Step::Ready, step]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let error = wait_entry_ready(&runner, deadline, DELAY)
            .await
            .expect_err("not retried");
        assert_eq!(error.code, code);
        assert_eq!(error.evidence, evidence);
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    }
}

/// 已过期/刚够不上的预算不再重试；入口一开始就在则只探测一次。
#[tokio::test(start_paused = true)]
async fn a_deadline_shorter_than_one_retry_does_not_sleep() {
    let runner = Scripted::new(&[Step::Refused]);
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(999);
    assert!(wait_entry_ready(&runner, deadline, DELAY).await.is_err());
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    assert!(
        started.elapsed().is_zero(),
        "the paused clock did not advance: no retry delay was consumed"
    );

    let runner = Scripted::new(&[Step::Ready]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    assert!(wait_entry_ready(&runner, deadline, DELAY).await.is_ok());
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
}

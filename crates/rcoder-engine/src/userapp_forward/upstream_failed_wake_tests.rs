//! 唤醒没等到就绪后的转发决策（[`super::failed_wake_setback`]）：运行容器在就
//! 继续转发（失败留到入口连不上再交回），容器不在就交回唤醒失败。
use super::*;

struct ScriptedRemoteState(Option<shared_types::RemoteWakeState>);

#[async_trait::async_trait]
impl shared_types::AppWakeControl for ScriptedRemoteState {
    fn is_stopped(&self, _: &str) -> bool {
        false
    }

    async fn ensure_running(&self, _: &str) -> shared_types::WakeOutcome {
        shared_types::WakeOutcome::AlreadyRunning
    }

    async fn remote_wake_state_fresh(&self, _: &str) -> shared_types::RemoteWakeState {
        self.0.unwrap_or(shared_types::RemoteWakeState::Unavailable)
    }
}

fn startup_failed() -> shared_types::WakeFailure {
    shared_types::WakeFailure::new(
        shared_types::ERR_BACKEND_ERROR,
        "wake",
        "Application startup failed",
    )
}

/// 容器在（启动中或已就绪）：失败留着，转发继续。
#[tokio::test]
async fn a_present_workload_keeps_the_failure_for_an_unreachable_entry() {
    for state in [
        shared_types::RemoteWakeState::Starting,
        shared_types::RemoteWakeState::Running,
    ] {
        let wake = ScriptedRemoteState(Some(state));
        let expected = startup_failed();
        let UnreadyWake::Running(failure) =
            failed_wake_setback(&wake, "app-1", expected.clone()).await
        else {
            panic!("{state:?}: a present workload must keep forwarding");
        };
        assert_eq!(failure, expected, "{state:?}");
    }
}

/// 容器不在（停、缺、查不到或核对不出结果）：交回唤醒失败。
#[tokio::test]
async fn an_absent_workload_returns_the_wake_failure() {
    for state in [
        Some(shared_types::RemoteWakeState::WakePending),
        Some(shared_types::RemoteWakeState::Missing),
        Some(shared_types::RemoteWakeState::Unavailable),
        None,
    ] {
        let wake = ScriptedRemoteState(state);
        let expected = startup_failed();
        let UnreadyWake::Absent(failure) =
            failed_wake_setback(&wake, "app-1", expected.clone()).await
        else {
            panic!("{state:?}: an absent workload must end with the wake failure");
        };
        assert_eq!(failure, expected, "{state:?}");
    }
}

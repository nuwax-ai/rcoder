//! 服务启动失败的结构化记录与业务就绪快照叠加。
//!
//! `SupervisordHost` 在服务拉起失败时收集退出码、错误与最近输出，写入
//! [`StartFailureRecord`]；server 循环把它转存到 `ServerState`。业务就绪
//! 观察器只在 `ServerPhase::Failed` 时叠加到探测结果上，把失败服务报
//! `failed / SERVICE_START_FAILED`，其余未就绪服务报 `stopped`；失败服务
//! 不在探测集合里时（worker 不参与业务就绪探测）补一条同形条目。

use shared_types::{
    UserAppReadinessReason, UserAppReadinessStatus, UserAppServiceFailure, UserAppServiceReadiness,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFailureRecord {
    pub service_id: String,
    pub failure: UserAppServiceFailure,
}

/// 把启动失败记录叠加到单轮服务探测结果：
/// - 失败服务（未就绪）→ `failed` + `SERVICE_START_FAILED` + `failure`；
/// - 其余未就绪服务 → `stopped`（失败编排后未启动/已清理，不再伪装成 starting）；
/// - 已就绪服务保持原样（旧版本仍在服务时不得误报失败）。
pub fn apply_start_failure(services: &mut [UserAppServiceReadiness], record: &StartFailureRecord) {
    for service in services {
        if service.ready {
            continue;
        }
        if service.service_id == record.service_id {
            service.status = UserAppReadinessStatus::Failed;
            service.reason_code = Some(UserAppReadinessReason::ServiceStartFailed);
            service.failure = Some(record.failure.clone());
        } else {
            service.status = UserAppReadinessStatus::Stopped;
            service.reason_code = None;
            service.failure = None;
        }
    }
}

/// 把不在探测集合里的失败服务补进服务列表（worker 不参与业务就绪探测，
/// 启动失败时探测结果里没有它）。调用方须先定顶层状态：worker 不参与
/// 可访问性聚合，补入的条目只作诊断列出。已在列表里的服务交由
/// [`apply_start_failure`] 处理，这里不动。
pub fn append_unprobed_start_failure(
    services: &mut Vec<UserAppServiceReadiness>,
    record: &StartFailureRecord,
) {
    if services
        .iter()
        .any(|service| service.service_id == record.service_id)
    {
        return;
    }
    services.push(UserAppServiceReadiness {
        service_id: record.service_id.clone(),
        ready: false,
        status: UserAppReadinessStatus::Failed,
        reason_code: Some(UserAppReadinessReason::ServiceStartFailed),
        failure: Some(record.failure.clone()),
    });
    services.sort_by(|a, b| a.service_id.cmp(&b.service_id));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(id: &str, ready: bool) -> UserAppServiceReadiness {
        UserAppServiceReadiness {
            service_id: id.into(),
            ready,
            status: if ready {
                UserAppReadinessStatus::Ready
            } else {
                UserAppReadinessStatus::Starting
            },
            reason_code: (!ready).then_some(UserAppReadinessReason::ServiceStarting),
            failure: None,
        }
    }

    #[test]
    fn overlays_failed_service_and_marks_remaining_unready_stopped() {
        let record = StartFailureRecord {
            service_id: "web".into(),
            failure: UserAppServiceFailure {
                exit_code: Some(1),
                attempts: None,
                fault: Some("SPAWN_ERROR: app-svc-web".into()),
                last_output: Some("Cannot find module './cjs/react.development.js'".into()),
            },
        };
        let mut services = vec![
            service("api", true),
            service("web", false),
            service("admin", false),
        ];
        apply_start_failure(&mut services, &record);
        assert_eq!(services[0].status, UserAppReadinessStatus::Ready);
        assert!(services[0].failure.is_none());
        assert_eq!(services[1].status, UserAppReadinessStatus::Failed);
        assert_eq!(
            services[1].reason_code,
            Some(UserAppReadinessReason::ServiceStartFailed)
        );
        assert_eq!(services[1].failure.as_ref(), Some(&record.failure));
        assert_eq!(services[2].status, UserAppReadinessStatus::Stopped);
        assert_eq!(services[2].reason_code, None);
        assert!(services[2].failure.is_none());
    }

    fn worker_record() -> StartFailureRecord {
        StartFailureRecord {
            service_id: "worker".into(),
            failure: UserAppServiceFailure {
                exit_code: None,
                attempts: None,
                fault: Some("SPAWN_ERROR: app-svc-worker".into()),
                last_output: Some("process probe worker exited".into()),
            },
        }
    }

    /// worker 不在探测集合里：补一条失败条目并保持按 service_id 排序。
    #[test]
    fn appends_a_failing_service_missing_from_the_probe_results() {
        let mut services = vec![service("web", true)];
        append_unprobed_start_failure(&mut services, &worker_record());
        assert_eq!(
            services
                .iter()
                .map(|s| s.service_id.as_str())
                .collect::<Vec<_>>(),
            ["web", "worker"]
        );
        assert!(services[0].ready, "probed services keep their own results");
        let added = &services[1];
        assert!(!added.ready);
        assert_eq!(added.status, UserAppReadinessStatus::Failed);
        assert_eq!(
            added.reason_code,
            Some(UserAppReadinessReason::ServiceStartFailed)
        );
        assert_eq!(added.failure, worker_record().failure.into());

        let mut sorted = vec![service("api", false), service("web", true)];
        append_unprobed_start_failure(&mut sorted, &worker_record());
        append_unprobed_start_failure(
            &mut sorted,
            &StartFailureRecord {
                service_id: "auth".into(),
                ..worker_record()
            },
        );
        assert_eq!(
            sorted
                .iter()
                .map(|s| s.service_id.as_str())
                .collect::<Vec<_>>(),
            ["api", "auth", "web", "worker"]
        );
    }

    /// 失败服务已在探测结果里：由叠加逻辑负责，这里不重复补。
    #[test]
    fn leaves_a_failing_service_already_probed_to_the_overlay() {
        let mut services = vec![service("web", false), service("worker", false)];
        let before = services.clone();
        append_unprobed_start_failure(&mut services, &worker_record());
        assert_eq!(services, before);
    }
}

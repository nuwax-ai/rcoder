//! 独占准入之下复核的纯逻辑：计划时的快照与重读到的现场对不对得上。

use std::collections::BTreeMap;

use chrono::Utc;
use container_runtime_api::ManagedWorkload;
use shared_types::ServiceType;

use super::execute::{
    ACTION_SKIP_ALIGNED, ACTION_SKIP_CHANGED, ACTION_SKIP_GONE, ACTION_SKIP_STOPPED,
};
use super::review::{Stale, verify};

fn workload() -> ManagedWorkload {
    ManagedWorkload {
        name: "rcoder-computer-agent-runner-7".into(),
        service_type: ServiceType::ComputerAgentRunner,
        identifier: "7".into(),
        replicas: 1,
        ready_replicas: 1,
        image: "runner:1".into(),
        desired_image: "runner:2".into(),
        limits: [
            ("cpu".to_string(), "2".to_string()),
            ("memory".to_string(), "8Gi".to_string()),
        ]
        .into_iter()
        .collect(),
        requests: [("memory".to_string(), "64Mi".to_string())]
            .into_iter()
            .collect(),
        identity_env: [("USER_ID".to_string(), "7".to_string())]
            .into_iter()
            .collect(),
        created_at: Some(Utc::now()),
    }
}

#[test]
fn an_unchanged_workload_passes() {
    let planned = workload();
    // requests 按平台当前策略重算，变了也不算规格变化。
    let mut current = planned.clone();
    current.requests = BTreeMap::new();
    assert_eq!(verify(&planned, Some(&current), true), Ok(()));
}

#[test]
fn a_workload_that_is_gone_stopped_or_replaced_is_left_alone() {
    let planned = workload();
    assert_eq!(verify(&planned, None, true), Err(Stale::Gone));

    let mut stopped = planned.clone();
    stopped.replicas = 0;
    assert_eq!(verify(&planned, Some(&stopped), true), Err(Stale::Stopped));

    for replaced in [
        ManagedWorkload {
            identifier: "8".into(),
            ..planned.clone()
        },
        ManagedWorkload {
            identity_env: [("USER_ID".to_string(), "8".to_string())]
                .into_iter()
                .collect(),
            ..planned.clone()
        },
        ManagedWorkload {
            service_type: ServiceType::WebAgentRunner,
            ..planned.clone()
        },
    ] {
        assert_eq!(
            verify(&planned, Some(&replaced), true),
            Err(Stale::Replaced)
        );
    }
}

#[test]
fn an_aligned_workload_is_skipped_only_when_only_drifted() {
    let planned = workload();
    let mut aligned = planned.clone();
    aligned.image = aligned.desired_image.clone();
    assert_eq!(verify(&planned, Some(&aligned), true), Err(Stale::Aligned));
    assert_eq!(verify(&planned, Some(&aligned), false), Ok(()));
}

#[test]
fn changed_limits_invalidate_the_rehearsed_resource_limits() {
    let planned = workload();
    let alternatives: [&[(&str, &str)]; 4] = [
        &[("cpu", "2"), ("memory", "4Gi")],
        &[("cpu", "2")],
        &[("memory", "8Gi")],
        &[
            ("cpu", "2"),
            ("memory", "8Gi"),
            ("ephemeral-storage", "10Gi"),
        ],
    ];
    for limits in alternatives {
        let mut current = planned.clone();
        current.limits = limits
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        assert_eq!(
            verify(&planned, Some(&current), true),
            Err(Stale::LimitsChanged),
            "{limits:?}"
        );
    }
    // 写法不同、数值相同不算变。
    let mut same = planned.clone();
    same.limits.insert("memory".to_string(), "8192Mi".into());
    assert_eq!(verify(&planned, Some(&same), true), Ok(()));
}

#[test]
fn every_stale_state_has_its_own_action_and_reason() {
    let described: Vec<(&'static str, String)> = [
        Stale::Gone,
        Stale::Replaced,
        Stale::Stopped,
        Stale::Aligned,
        Stale::LimitsChanged,
    ]
    .into_iter()
    .map(Stale::describe)
    .collect();
    assert_eq!(
        described,
        [
            (
                ACTION_SKIP_GONE,
                "the workload was removed after the plan was made; the next start applies the current template".to_string()
            ),
            (
                ACTION_SKIP_CHANGED,
                "the workload was replaced by a different identity after the plan was made; run again to pick up its current identity".to_string()
            ),
            (
                ACTION_SKIP_STOPPED,
                "scaled to 0 after the plan was made; the next start applies the current template".to_string()
            ),
            (
                ACTION_SKIP_ALIGNED,
                "aligned by another operation after the plan was made".to_string()
            ),
            (
                ACTION_SKIP_CHANGED,
                "the limits changed after the plan was made; run again to restart it with its current limits".to_string()
            ),
        ]
    );
}

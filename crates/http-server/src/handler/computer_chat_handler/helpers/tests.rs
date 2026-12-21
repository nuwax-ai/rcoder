use super::*;
use rcoder_engine::utils::ComputerVolumeOwnership;

/// 共享卷根（部署形态分叉与生产出口同源：deploy-host 下经映射，其余为容器常量）
fn shared_root() -> std::path::PathBuf {
    rcoder_engine::utils::workspace_root_path(shared_types::paths::COMPUTER_WORKSPACE_ROOT)
}

#[test]
fn single_segment_skips_host_precreate_for_per_agent_or_unknown_ownership() {
    // 反例（修复前）：per-agent 卷模式下单段 work_dir_id（普通 chat，缺省 =
    // project_id）仍会落到 Create({root}/{user_id}/{project_id})，在共享卷上留下空孤儿目录
    for ownership in [
        ComputerVolumeOwnership::PerAgent,
        ComputerVolumeOwnership::Unknown,
    ] {
        let plan = resolve_host_precreate_plan(ownership, None, None, None, "user_1", "proj_1")
            .expect("valid identifiers");
        let expected = if ownership.is_per_agent() {
            HostPrecreatePlan::SkipPerAgentVolume
        } else {
            HostPrecreatePlan::SkipUnknownOwnership
        };
        assert_eq!(plan, expected, "{ownership:?}");
    }
}

#[test]
fn single_segment_keeps_host_precreate_for_shared_volume_users() {
    let expected = HostPrecreatePlan::Create(shared_root().join("user_1").join("proj_1"));
    let plan = resolve_host_precreate_plan(
        ComputerVolumeOwnership::Shared,
        None,
        None,
        None,
        "user_1",
        "proj_1",
    )
    .expect("valid identifiers");
    assert_eq!(plan, expected);
}

#[test]
fn tenant_space_isolation_follows_same_ownership_decision() {
    let shared = HostPrecreatePlan::Create(
        shared_root()
            .join("tenant_1")
            .join("space_1")
            .join("proj_1"),
    );
    let plan = resolve_host_precreate_plan(
        ComputerVolumeOwnership::Shared,
        Some("tenant"),
        Some("tenant_1"),
        Some("space_1"),
        "user_1",
        "proj_1",
    )
    .unwrap();
    assert_eq!(plan, shared);

    for ownership in [
        ComputerVolumeOwnership::PerAgent,
        ComputerVolumeOwnership::Unknown,
    ] {
        let plan = resolve_host_precreate_plan(
            ownership,
            Some("tenant"),
            Some("tenant_1"),
            Some("space_1"),
            "user_1",
            "proj_1",
        )
        .unwrap();
        assert!(
            !matches!(plan, HostPrecreatePlan::Create(_)),
            "{ownership:?} must not create shared directories"
        );
    }
}

#[test]
fn non_shared_ownership_still_rejects_invalid_single_segment_identifiers() {
    // 跳过创建不等于跳过校验：非法标识符照旧返回验证错误
    for ownership in [
        ComputerVolumeOwnership::Shared,
        ComputerVolumeOwnership::PerAgent,
        ComputerVolumeOwnership::Unknown,
    ] {
        assert!(
            resolve_host_precreate_plan(ownership, None, None, None, "../bad", "proj_1").is_err(),
            "{ownership:?}"
        );
        assert!(
            resolve_host_precreate_plan(ownership, None, None, None, "user_1", "../bad").is_err(),
            "{ownership:?}"
        );
    }
}

#[test]
fn absolute_work_dir_plan_preserves_existing_mapping_and_skips() {
    // per-agent / unknown：绝对路径同样跳过（不向共享卷写入）
    for ownership in [
        ComputerVolumeOwnership::PerAgent,
        ComputerVolumeOwnership::Unknown,
    ] {
        let plan = resolve_host_precreate_plan(
            ownership,
            None,
            None,
            None,
            "user_1",
            "/home/user/web/proj_1",
        )
        .unwrap();
        assert!(
            !matches!(plan, HostPrecreatePlan::Create(_)),
            "{ownership:?}"
        );
    }

    // 共享卷用户：/home/user 前缀映射回主容器挂载卷
    let plan = resolve_host_precreate_plan(
        ComputerVolumeOwnership::Shared,
        None,
        None,
        None,
        "user_1",
        "/home/user/web/proj_1",
    )
    .unwrap();
    assert_eq!(
        plan,
        HostPrecreatePlan::Create(shared_root().join("user_1").join("web").join("proj_1"))
    );

    // 非 /home/user 前缀：主容器无可映射挂载点，跳过
    let plan = resolve_host_precreate_plan(
        ComputerVolumeOwnership::Shared,
        None,
        None,
        None,
        "user_1",
        "/srv/data/proj_1",
    )
    .unwrap();
    assert_eq!(plan, HostPrecreatePlan::SkipUnmappedAbsolute);
}

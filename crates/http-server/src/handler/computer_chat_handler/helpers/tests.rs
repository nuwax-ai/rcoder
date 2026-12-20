use super::*;

/// `kubernetes` = K8s 部署形态（feature 与 `CONTAINER_RUNTIME` 双判定）
fn mode(kubernetes: bool, per_agent_pvc: bool, per_agent_rbd: bool) -> HostPrecreateMode {
    HostPrecreateMode {
        kubernetes_deployment: kubernetes,
        per_agent_pvc,
        per_agent_rbd,
    }
}

/// 共享卷根（部署形态分叉与生产出口同源：deploy-host 下经映射，其余为容器常量）
fn shared_root() -> std::path::PathBuf {
    rcoder_engine::utils::workspace_root_path(shared_types::paths::COMPUTER_WORKSPACE_ROOT)
}

#[test]
fn single_segment_skips_host_precreate_in_per_agent_volume_mode() {
    // 反例（修复前）：K8s + per-agent PVC/RBD 开关下，单段 work_dir_id（普通 chat，
    // 缺省 = project_id）仍会落到 Create({root}/{user_id}/{project_id})，在共享卷上
    // 留下空孤儿目录
    for (pvc, rbd) in [(true, false), (false, true)] {
        let plan =
            resolve_host_precreate_plan(mode(true, pvc, rbd), None, None, None, "user_1", "proj_1")
                .expect("valid identifiers");
        assert_eq!(
            plan,
            HostPrecreatePlan::SkipPerAgentVolume,
            "kubernetes + per_agent_pvc={pvc} per_agent_rbd={rbd} must skip single-segment pre-create"
        );
    }
}

#[test]
fn single_segment_keeps_host_precreate_in_shared_volume_mode() {
    let expected = HostPrecreatePlan::Create(shared_root().join("user_1").join("proj_1"));
    // 开关未设/未知（false）或非 K8s（Compose/Docker）→ 保持旧行为：主容器侧预创建
    for m in [
        mode(false, false, false),
        mode(true, false, false),
        mode(false, true, false),
        mode(false, false, true),
    ] {
        let plan = resolve_host_precreate_plan(m, None, None, None, "user_1", "proj_1").unwrap();
        assert_eq!(plan, expected, "{m:?}");
    }
}

#[test]
fn tenant_space_isolation_follows_same_mode_decision() {
    let shared = HostPrecreatePlan::Create(
        shared_root()
            .join("tenant_1")
            .join("space_1")
            .join("proj_1"),
    );
    let plan = resolve_host_precreate_plan(
        mode(true, false, false),
        Some("tenant"),
        Some("tenant_1"),
        Some("space_1"),
        "user_1",
        "proj_1",
    )
    .unwrap();
    assert_eq!(plan, shared);

    for (pvc, rbd) in [(true, false), (false, true)] {
        let plan = resolve_host_precreate_plan(
            mode(true, pvc, rbd),
            Some("tenant"),
            Some("tenant_1"),
            Some("space_1"),
            "user_1",
            "proj_1",
        )
        .unwrap();
        assert_eq!(plan, HostPrecreatePlan::SkipPerAgentVolume);
    }
}

#[test]
fn per_agent_volume_still_rejects_invalid_single_segment_identifiers() {
    // 跳过创建不等于跳过校验：非法标识符照旧返回验证错误
    assert!(
        resolve_host_precreate_plan(
            mode(true, false, true),
            None,
            None,
            None,
            "../bad",
            "proj_1",
        )
        .is_err()
    );
    assert!(
        resolve_host_precreate_plan(
            mode(true, true, false),
            None,
            None,
            None,
            "user_1",
            "../bad"
        )
        .is_err()
    );
}

#[test]
fn absolute_work_dir_plan_preserves_existing_mapping_and_skips() {
    // per-agent 卷模式：绝对路径同样跳过（既有行为）
    let plan = resolve_host_precreate_plan(
        mode(true, false, true),
        None,
        None,
        None,
        "user_1",
        "/home/user/web/proj_1",
    )
    .unwrap();
    assert_eq!(plan, HostPrecreatePlan::SkipPerAgentVolume);

    // 共享卷模式：/home/user 前缀映射回主容器挂载卷
    let plan = resolve_host_precreate_plan(
        mode(false, false, false),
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
        mode(false, false, false),
        None,
        None,
        None,
        "user_1",
        "/srv/data/proj_1",
    )
    .unwrap();
    assert_eq!(plan, HostPrecreatePlan::SkipUnmappedAbsolute);
}

//! `userapp_builder_creation_needs_runtime_receipt` 的 checkpoint 窄门：
//! `creation_storage_captured` 只有携带属于本操作的 `retained_storage`
//! 才进入恢复范围；其余步骤保持原有空/前代 checkpoint 语义。

use crate::{
    AppResourceIdentity, AppResourceKind, BuilderControlTarget, BuilderCreationPredecessor,
    BuilderStartupMode, UserAppExecutionContext, UserAppOperationKind, UserAppOperationRecord,
    UserAppOperationScope, UserAppOperationState, userapp_builder_creation_needs_runtime_receipt,
};

fn record(step: &str, checkpoint: serde_json::Value) -> UserAppOperationRecord {
    UserAppOperationRecord {
        runtime_policy_on_success: None,
        command: None,
        admitted_metadata: None,
        operation_id: "op-ensure-54".into(),
        app_id: "54".into(),
        lifecycle_id: "life-54".into(),
        request_id: Some("req-ensure-54".into()),
        request_fingerprint: "ab".repeat(32),
        kind: UserAppOperationKind::EnsureBuilder,
        scope: UserAppOperationScope::Dev,
        state: UserAppOperationState::Running,
        revision: 3,
        executor_id: Some("executor-54".into()),
        step: step.into(),
        checkpoint,
        error_code: None,
        error_message: None,
        created_at: chrono::Utc::now(),
    }
}

fn workspace_volume() -> AppResourceIdentity {
    AppResourceIdentity {
        kind: AppResourceKind::PersistentVolumeClaim,
        name: "rcoder-app-builder-54-workspace".into(),
        uid: "pv-uid-54".into(),
        resource_version: Some("7".into()),
    }
}

fn retained_storage(app_id: &str, scope: &str, lifecycle: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "app_id": app_id,
        "scope": scope,
        "lifecycle_id": lifecycle,
        "volumes": [workspace_volume()],
        "services": [],
    })
}

fn predecessor() -> serde_json::Value {
    let context = UserAppExecutionContext {
        app_id: "54".into(),
        lifecycle_id: "life-54".into(),
        operation_id: "op-ensure-54".into(),
        executor_id: "executor-54".into(),
        request_fingerprint: "ab".repeat(32),
    };
    serde_json::to_value(BuilderCreationPredecessor {
        target: BuilderControlTarget {
            context: context.clone(),
            workload: Some(AppResourceIdentity {
                kind: AppResourceKind::StatefulSet,
                name: "rcoder-app-builder-54".into(),
                uid: "old-builder-uid".into(),
                resource_version: Some("3".into()),
            }),
            pod: None,
            resource_binding: None,
            restart_image: None,
            restart_runtime_workspace: None,
            builder_startup_mode: BuilderStartupMode::PreserveBusinessIntent,
        },
        volumes: vec![workspace_volume()],
    })
    .expect("predecessor fixture")
}

#[test]
fn storage_captured_with_matching_retained_storage_is_recoverable() {
    let op = record(
        "creation_storage_captured",
        serde_json::json!({"retained_storage": retained_storage("54", "Dev", Some("life-54"))}),
    );
    assert!(userapp_builder_creation_needs_runtime_receipt(&op));
    // 创建前代与存储捕获同时存在时同样接受。
    let op = record(
        "creation_storage_captured",
        serde_json::json!({
            "retained_storage": retained_storage("54", "Dev", Some("life-54")),
            "builder_creation_predecessor": predecessor(),
        }),
    );
    assert!(userapp_builder_creation_needs_runtime_receipt(&op));
    // 前代属于别的执行者时整体拒绝，而不是只信 retained_storage。
    let mut forged = predecessor();
    forged["target"]["context"]["executor_id"] = "other-executor".into();
    let op = record(
        "creation_storage_captured",
        serde_json::json!({
            "retained_storage": retained_storage("54", "Dev", Some("life-54")),
            "builder_creation_predecessor": forged,
        }),
    );
    assert!(!userapp_builder_creation_needs_runtime_receipt(&op));
}

#[test]
fn storage_captured_checkpoint_must_belong_to_this_operation() {
    for storage in [
        retained_storage("other-app", "Dev", Some("life-54")),
        retained_storage("54", "Prod", Some("life-54")),
        retained_storage("54", "Dev", Some("other-life")),
        retained_storage("54", "Dev", None),
        // 结构合法但没有任何存活卷：不是可信的存储捕获。
        serde_json::json!({"app_id": "54", "scope": "Dev", "lifecycle_id": "life-54", "volumes": [], "services": []}),
    ] {
        let op = record(
            "creation_storage_captured",
            serde_json::json!({"retained_storage": storage.clone()}),
        );
        assert!(
            !userapp_builder_creation_needs_runtime_receipt(&op),
            "must reject retained storage {storage}"
        );
    }
}

#[test]
fn storage_captured_requires_the_captured_storage_itself() {
    for checkpoint in [
        serde_json::Value::Null,
        serde_json::json!({"builder_creation_predecessor": predecessor()}),
        // creation_result 才会附带的失败证据不属于这个阶段。
        serde_json::json!({"retained_storage": retained_storage("54", "Dev", Some("life-54")),
            "creation_abort": {"failed_at": "storage_claim"}}),
    ] {
        let op = record("creation_storage_captured", checkpoint.clone());
        assert!(
            !userapp_builder_creation_needs_runtime_receipt(&op),
            "must reject checkpoint {checkpoint}"
        );
    }
}

#[test]
fn other_stages_keep_their_existing_checkpoint_shapes() {
    for (step, checkpoint, expected) in [
        ("claimed", serde_json::Value::Null, true),
        // 旧逻辑拒绝空对象；本批只扩 creation_storage_captured（独立评审 P2）。
        ("claimed", serde_json::json!({}), false),
        // 旧阶段不因记录里恰好带捕获存储而放宽。
        (
            "creation_source_captured",
            serde_json::json!({"retained_storage": retained_storage("54", "Dev", Some("life-54"))}),
            false,
        ),
        (
            "worker_interrupted",
            serde_json::json!({"retained_storage": retained_storage("54", "Dev", Some("life-54")),
                "creation_abort": {"failed_at": "storage_claim"}}),
            false,
        ),
        // 仅记录前代的单键对象仍被接受。
        (
            "creation_source_captured",
            serde_json::json!({"builder_creation_predecessor": predecessor()}),
            true,
        ),
        // 超时后保留的捕获 checkpoint 让该阶段优先进入回执恢复（独立评审 P2）。
        (
            "creation_confirmation_timed_out",
            serde_json::json!({"retained_storage": retained_storage("54", "Dev", Some("life-54"))}),
            true,
        ),
        (
            "creation_confirmation_timed_out",
            serde_json::json!({"retained_storage": retained_storage("54", "Dev", Some("life-54")),
                "creation_abort": {"failed_at": "storage_claim"}}),
            false,
        ),
    ] {
        let op = record(step, checkpoint);
        assert_eq!(
            userapp_builder_creation_needs_runtime_receipt(&op),
            expected,
            "step {step}"
        );
    }
}

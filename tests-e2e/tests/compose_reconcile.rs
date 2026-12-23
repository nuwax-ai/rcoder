//! Real isolated Compose rcoder image reconcile (`/computer/pod/restart-all`); no LLM.
//!
//! 前置：`E2E_RECONCILE_BUILD_RECEIPT` 指向 `reconcile_runtime_contract.py build` 产出的构建回执
//! （当前源码编译的 rcoder 镜像）。本机须有 `dev-master-rcoder`、`dev-rcoder-agent-runner` 和
//! `dev-app-runtime` 三个本地镜像。运行：`make test-e2e-reconcile`（严格启动器）。
use rcoder_e2e::common::report::JsonlReporter;

#[test]
fn sandbox_image_reconcile_contract() {
    if !rcoder_e2e::common::require_context_or_skip() {
        return;
    }
    let report = JsonlReporter::begin(
        "sandbox_image_reconcile_contract",
        "compose-docker",
        serde_json::json!({"isolated": true}),
    );
    let result = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tools/reconcile_runtime_contract.py"
        ))
        .arg("run")
        .status();
    report.assert_hard(
        "Reconcile contract process completed",
        result.is_ok_and(|status| status.success()),
        "see reconcile-runtime artifacts".into(),
    );
    let path = std::path::PathBuf::from(std::env::var_os("E2E_REPORT_DIR").unwrap())
        .join("reconcile-runtime/assertions.json");
    let assertions: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&path).expect("Reconcile assertions file"))
            .expect("Reconcile assertions JSON");
    for item in assertions {
        report.assert_hard(
            item["name"].as_str().expect("assertion name"),
            item["ok"] == true,
            item["detail"].to_string(),
        );
    }
    assert!(report.finish(), "reconcile image drift contract failed");
}
